use super::*;
use glidex_raftstore::testing::{Test, TestOrigin, TestTable};
use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Job {
    Flatten {
        volume: u32,
    },
    /// The PGs are found when asked, so two drains of a node differ in them.
    Drain {
        node: u32,
        pgs: Vec<u32>,
    },
}

impl Work for Job {
    fn kind(&self) -> &'static str {
        match self {
            Job::Flatten { .. } => "flatten",
            Job::Drain { .. } => "drain",
        }
    }

    fn same(&self, other: &Job) -> bool {
        match (self, other) {
            (Job::Drain { node: a, .. }, Job::Drain { node: b, .. }) => a == b,
            (a, b) => a == b,
        }
    }
}

type TestOps = Ops<Test, Job, Option<u32>>;

fn op(id: &str, work: Job, created_ms: u64) -> Op<Job, Option<u32>> {
    Op::new(
        id.into(),
        work,
        "t".into(),
        "who".into(),
        Some(7),
        created_ms,
    )
}

/// Both kinds of rows, each test run on each.
fn each(test: impl Fn(Arc<TestOps>)) {
    test(Arc::new(TestOps::in_memory()));
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::<Test>::create(dir.path().join("ops.redb")).unwrap());
    test(Arc::new(TestOps::replicated(
        db,
        TestTable::Data,
        TestOrigin::Api,
    )));
}

#[test]
fn rows_are_kept_listed_updated_and_pruned() {
    each(|ops| {
        let now = now_ms();
        assert!(ops.get("a").unwrap().is_none());
        assert!(ops.list().unwrap().is_empty());
        let a = op("a", Job::Flatten { volume: 1 }, now - 3000);
        let b = op("b", Job::Flatten { volume: 2 }, now - 1000);
        assert!(ops.begin(&a).unwrap().1);
        assert!(ops.begin(&b).unwrap().1);
        assert_eq!(ops.get("a").unwrap().unwrap(), a, "survives encoding");
        let ids =
            |v: Vec<Op<Job, Option<u32>>>| v.into_iter().map(|o| o.meta.id).collect::<Vec<_>>();
        assert_eq!(ids(ops.list().unwrap()), ["b", "a"], "newest first");
        let u = ops
            .update("a", |o| {
                o.status.total = 4;
                assert!(o.finish(State::Done, "flattened", now - 2 * 86_400_000));
            })
            .unwrap()
            .unwrap();
        assert_eq!((u.status.state, u.status.done), (State::Done, 4));
        assert_eq!(ids(ops.running().unwrap()), ["b"]);
        assert!(ops.update("none", |_| {}).unwrap().is_none());
        assert_eq!(
            ops.prune(Duration::from_secs(86_400), now).unwrap(),
            1,
            "ended more than a day ago"
        );
        assert_eq!(ids(ops.list().unwrap()), ["b"]);
        assert_eq!(ops.prune(Duration::from_secs(86_400), now).unwrap(), 0);
    });
}

/// A cancel is the API's spec write (D5): asked once, kept while the
/// runner ends the operation, and never undone by a progress report.
#[test]
fn a_cancel_is_asked_then_ended_by_the_runner() {
    each(|ops| {
        let now = now_ms();
        ops.begin(&op("a", Job::Flatten { volume: 1 }, now))
            .unwrap();
        let c = ops.cancel("a", "alice", now).unwrap().unwrap();
        assert!(c.cancelling() && c.running(), "the runner ends it");
        assert_eq!(c.spec.cancel.as_ref().unwrap().by, "alice");
        let again = ops.cancel("a", "bob", now + 5).unwrap().unwrap();
        assert_eq!(again.spec.cancel.unwrap().by, "alice", "asked once");
        ops.update("a", |o| o.status.done = 3).unwrap();
        assert!(
            ops.get("a").unwrap().unwrap().cancelling(),
            "kept by progress"
        );
        let end = ops
            .update("a", |o| {
                assert!(o.finish(State::Cancelled, "cancelled", now + 9));
            })
            .unwrap()
            .unwrap();
        assert!(!end.running() && !end.cancelling());
        let late = ops.cancel("a", "bob", now + 10).unwrap().unwrap();
        assert_eq!(late.status.state, State::Cancelled, "an end stands");
        assert!(ops.cancel("none", "bob", now).unwrap().is_none());
    });
}

/// A runner's progress reports and its finish against a cancel and the
/// runner's own end for it, from other threads: whichever ends it first
/// stands, every change sees the others, and nothing starts it again.
#[test]
fn concurrent_changes_never_undo_each_other() {
    each(|ops| {
        for round in 0..20u64 {
            let id = format!("r{round}");
            ops.begin(&op(
                &id,
                Job::Flatten {
                    volume: round as u32,
                },
                now_ms(),
            ))
            .unwrap();
            let runner = {
                let (ops, id) = (ops.clone(), id.clone());
                std::thread::spawn(move || {
                    for n in 0..50 {
                        ops.update(&id, |o| {
                            if o.running() {
                                o.status.done = n;
                            }
                        })
                        .unwrap();
                    }
                    ops.update(&id, |o| {
                        if o.cancelling() {
                            o.finish(State::Cancelled, "cancelled", now_ms());
                        } else {
                            o.finish(State::Done, "done", now_ms());
                        }
                    })
                    .unwrap()
                    .unwrap()
                })
            };
            let canceller = {
                let (ops, id) = (ops.clone(), id.clone());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_micros(200 * round));
                    ops.cancel(&id, "alice", now_ms()).unwrap().unwrap()
                })
            };
            let ended = runner.join().unwrap();
            let asked = canceller.join().unwrap();
            let last = ops.get(&id).unwrap().unwrap();
            assert_ne!(last.status.state, State::Running, "round {round}");
            assert_eq!(ended.status.state, last.status.state, "round {round}");
            // A cancel that landed before the end ended it as cancelled; one
            // after found it done and changed nothing.
            match asked.status.state {
                State::Running => assert_eq!(last.status.state, State::Cancelled),
                s => assert_eq!(s, State::Done, "round {round}"),
            }
            // Every progress report landed: a cancelled one keeps the last,
            // a done one is all done.
            let want = match last.status.state {
                State::Cancelled => 49,
                _ => last.status.total,
            };
            assert_eq!(last.status.done, want, "round {round}");
        }
    });
}

/// Starts at random, up to four of the same at once, with operations
/// ending between them, against a model: at most one runs for each piece
/// of work, a start meeting it answers it, any other starts a new one.
#[test]
fn a_retried_start_answers_the_running_operation() {
    each(|ops| {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut rand = move |n: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed % n
        };
        let key = |w: &Job| match w {
            Job::Drain { node, .. } => format!("drain {node}"),
            w => serde_json::to_string(w).unwrap(),
        };
        let mut model: HashMap<String, String> = HashMap::new();
        let mut next = 0;
        for _ in 0..200 {
            if rand(4) == 0 && !model.is_empty() {
                let k = model
                    .keys()
                    .nth(rand(model.len() as u64) as usize)
                    .unwrap()
                    .clone();
                let id = model.remove(&k).unwrap();
                let s = [State::Done, State::Failed, State::Cancelled][rand(3) as usize];
                ops.update(&id, |o| {
                    o.finish(s, "", now_ms());
                })
                .unwrap()
                .unwrap();
                continue;
            }
            let work = match rand(2) {
                0 => Job::Flatten {
                    volume: rand(3) as u32,
                },
                _ => Job::Drain {
                    node: rand(2) as u32,
                    pgs: vec![rand(9) as u32],
                },
            };
            let n = 1 + rand(4) as usize;
            let starts: Vec<_> = (0..n)
                .map(|_| {
                    next += 1;
                    let o = op(&format!("s{next}"), work.clone(), now_ms());
                    let ops = ops.clone();
                    std::thread::spawn(move || ops.begin(&o).unwrap())
                })
                .collect();
            let got: Vec<_> = starts.into_iter().map(|t| t.join().unwrap()).collect();
            let k = key(&work);
            let new: Vec<_> = got.iter().filter(|(_, n)| *n).collect();
            match model.get(&k) {
                Some(id) => assert!(new.is_empty(), "{k} runs as {id}"),
                None => {
                    assert_eq!(new.len(), 1, "{k}: one new");
                    model.insert(k.clone(), new[0].0.meta.id.clone());
                }
            }
            for (o, _) in &got {
                assert_eq!(
                    o.meta.id, model[&k],
                    "{k}: every caller has the running one"
                );
            }
            assert_eq!(ops.running().unwrap().len(), model.len());
        }
    });
}

/// A project's rows from before are read through its decoder, and written
/// in this shape when they change (D2).
#[test]
fn rows_of_an_older_shape_are_read_and_rewritten() {
    #[derive(Deserialize)]
    struct Flat {
        id: String,
        work: Job,
        state: State,
        done: u32,
        started_ms: u64,
        tenant: Option<u32>,
    }
    fn flat(b: &[u8]) -> Option<Op<Job, Option<u32>>> {
        let f: Flat = serde_json::from_slice(b).ok()?;
        let mut o = Op::new(
            f.id,
            f.work,
            "old".into(),
            "who".into(),
            f.tenant,
            f.started_ms,
        );
        o.status.state = f.state;
        o.status.done = f.done.into();
        Some(o)
    }
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::<Test>::create(dir.path().join("ops.redb")).unwrap());
    let old = br#"{"id":"f","work":{"kind":"flatten","volume":4},"state":"running","done":2,"started_ms":5,"tenant":3}"#;
    db.write(TestOrigin::Api, |tx| -> Result<(), StoreError> {
        tx.open_table(definition::<Test>(TestTable::Data))?
            .insert("f", old)?;
        Ok(())
    })
    .unwrap();
    let plain = TestOps::replicated(db.clone(), TestTable::Data, TestOrigin::Api);
    assert!(matches!(plain.get("f"), Err(Error::Decode { .. })));
    assert!(plain.list().unwrap().is_empty(), "unreadable rows left out");
    let ops = plain.with_legacy(flat);
    let o = ops.get("f").unwrap().unwrap();
    assert_eq!((o.status.done, o.meta.scope), (2, Some(3)));
    assert_eq!(ops.running().unwrap().len(), 1, "a new leader resumes it");
    assert!(
        !ops.begin(&op("g", Job::Flatten { volume: 4 }, 9))
            .unwrap()
            .1,
        "the same work as an old row's"
    );
    ops.cancel("f", "alice", 10).unwrap();
    let txn = db.begin_read().unwrap();
    let t = txn.open_table(definition::<Test>(TestTable::Data)).unwrap();
    let now: Op<Job, Option<u32>> =
        serde_json::from_slice(t.get("f").unwrap().unwrap().value()).unwrap();
    assert_eq!(
        now.spec.cancel.unwrap().by,
        "alice",
        "rewritten in this shape"
    );
}

#[test]
fn retries_back_off_and_deadlines_end() {
    assert_eq!(backoff(0), Duration::from_secs(1));
    assert_eq!(backoff(1), Duration::from_secs(1));
    assert_eq!(backoff(2), Duration::from_secs(2));
    assert_eq!(backoff(4), Duration::from_secs(8));
    assert_eq!(backoff(9), Duration::from_secs(256));
    assert_eq!(backoff(10), MAX_BACKOFF);
    assert_eq!(backoff(u32::MAX), MAX_BACKOFF);
    let mut o = op("a", Job::Flatten { volume: 1 }, 0);
    o.retry("unreachable", 1000);
    o.retry("unreachable", 2000);
    assert_eq!(o.status.attempts, 2);
    assert_eq!(o.status.next_try_ms, 4000);
    assert_eq!(o.status.last_error, "unreachable");
    assert!(!o.past_deadline(u64::MAX), "none: never");
    o.spec.deadline_ms = Some(5000);
    assert!(!o.past_deadline(4999));
    assert!(o.past_deadline(5000));
    assert!(o.finish(State::Failed, "past its deadline", 5000));
    assert!(!o.finish(State::Done, "late", 6000), "ended once");
    assert_eq!(o.status.state, State::Failed);
}

/// During a rolling upgrade (D2): rows written with the older shape's
/// fields beside are read by a member of the release before, through those
/// fields alone; a row such a member writes back, flat only, is read
/// through the decoder.
#[test]
fn rows_carry_the_older_shape_while_a_roll_needs_it() {
    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Flat {
        id: String,
        work: Job,
        state: State,
        done: u32,
        started_ms: u64,
        tenant: Option<u32>,
    }
    fn fields(o: &Op<Job, Option<u32>>) -> serde_json::Map<String, serde_json::Value> {
        let f = Flat {
            id: o.meta.id.clone(),
            work: o.spec.work.clone(),
            state: o.status.state,
            done: o.status.done as u32,
            started_ms: o.meta.created_ms,
            tenant: o.meta.scope,
        };
        match serde_json::to_value(f).unwrap() {
            serde_json::Value::Object(m) => m,
            _ => unreachable!(),
        }
    }
    fn flat(b: &[u8]) -> Option<Op<Job, Option<u32>>> {
        let f: Flat = serde_json::from_slice(b).ok()?;
        let mut o = Op::new(
            f.id,
            f.work,
            "old".into(),
            "who".into(),
            f.tenant,
            f.started_ms,
        );
        o.status.state = f.state;
        o.status.done = f.done.into();
        Some(o)
    }
    let dir = tempfile::tempdir().unwrap();
    let db = Arc::new(Db::<Test>::create(dir.path().join("ops.redb")).unwrap());
    let ops = TestOps::replicated(db.clone(), TestTable::Data, TestOrigin::Api)
        .with_legacy(flat)
        .also_writing(fields);
    let row = |id: &str| -> Vec<u8> {
        let txn = db.begin_read().unwrap();
        let t = txn.open_table(definition::<Test>(TestTable::Data)).unwrap();
        t.get(id).unwrap().unwrap().value().to_vec()
    };
    ops.begin(&op("a", Job::Flatten { volume: 4 }, 5)).unwrap();
    ops.update("a", |o| o.status.done = 2).unwrap();
    ops.cancel("a", "alice", 6).unwrap();
    // A member of the release before reads the older fields.
    let old: Flat = serde_json::from_slice(&row("a")).unwrap();
    assert_eq!(
        (old.state, old.done, old.tenant),
        (State::Running, 2, Some(7))
    );
    // This shape is there too, with what the older one can't hold.
    let new: Op<Job, Option<u32>> = serde_json::from_slice(&row("a")).unwrap();
    assert_eq!(new.spec.cancel.unwrap().by, "alice");
    // That member ends it and writes the row back flat.
    let ended = Flat {
        state: State::Done,
        done: 9,
        ..old
    };
    db.write(TestOrigin::Api, |tx| -> Result<(), StoreError> {
        tx.open_table(definition::<Test>(TestTable::Data))?
            .insert("a", &serde_json::to_vec(&ended).unwrap())?;
        Ok(())
    })
    .unwrap();
    let back = ops.get("a").unwrap().unwrap();
    assert_eq!((back.status.state, back.status.done), (State::Done, 9));
    assert!(back.spec.cancel.is_none(), "lost with the flat write");
    assert!(ops.running().unwrap().is_empty());
}
