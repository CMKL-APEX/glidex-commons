//! Members on openraft 0.9 and 0.10 work together, and 0.10 reads what 0.9
//! stored: a cluster is upgraded one member at a time, and each member
//! keeps its log (openraft 0.10.2's `upgrade-v09-v10.md`, "Data and wire
//! compatibility").
//!
//! Every message the transport carries is encoded with one version's types
//! and decoded with the other's, both ways, in the transport's own JSON
//! envelope; the 0.10 side goes through the real [`Peer`] and
//! [`RaftService`]. The log test writes rows as the 0.9 code did and starts
//! a member on them.

use glidex_raftstore::openraft;
use glidex_raftstore::openraft::async_runtime::WatchReceiver;
use glidex_raftstore::openraft::error::RPCError;
use glidex_raftstore::openraft::network::{RPCOption, RaftNetworkFactory, RaftNetworkV2};
use glidex_raftstore::openraft::storage::{RaftLogReader, RaftLogStorage};
use glidex_raftstore::raft::{
    ClusterNode, LeaderId, LogId, LogStore, NetworkFactory, Peer, RaftId, Rpc, SnapshotHandle,
    SnapshotHeader, Transport, TransportError, TypeConfig,
};
use glidex_raftstore::store::{
    Db, LAST_APPLIED, LAST_MEMBERSHIP, Op, Schema, StoreError, WRITE_SET_FORMAT, WriteSet,
    definition,
};
use glidex_raftstore::testing::{Mesh, Test, TestOrigin, TestTable, fast_settings};
use openraft_legacy::network_v1::AppendEntriesResponse;
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::marker::PhantomData;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

type C10 = TypeConfig<Test>;

/// The type configuration the 0.9 code used, written out as it was.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct C09;

impl openraft09::RaftTypeConfig for C09 {
    type D = WriteSet<Test>;
    type R = ();
    type NodeId = RaftId;
    type Node = openraft09::BasicNode;
    type Entry = openraft09::Entry<C09>;
    type SnapshotData = std::io::Cursor<Vec<u8>>;
    type AsyncRuntime = openraft09::TokioRuntime;
    type Responder = openraft09::impls::OneshotResponder<C09>;
}

/// The 0.9 code's snapshot header, field for field.
#[derive(serde::Serialize, serde::Deserialize)]
struct SnapshotHeader09 {
    vote: openraft09::Vote<RaftId>,
    meta: openraft09::SnapshotMeta<RaftId, openraft09::BasicNode>,
}

type Reply09<T> = Result<T, openraft09::error::RaftError<RaftId>>;

fn ws(key: &str) -> WriteSet<Test> {
    WriteSet {
        format: WRITE_SET_FORMAT,
        origin: TestOrigin::Api,
        ops: vec![Op::Put {
            table: TestTable::Data,
            key: key.as_bytes().to_vec(),
            value: b"v".to_vec(),
        }],
    }
}

fn lid09(term: u64, node: RaftId, index: u64) -> openraft09::LogId<RaftId> {
    openraft09::LogId::new(openraft09::CommittedLeaderId::new(term, node), index)
}

fn lid10(term: u64, node: RaftId, index: u64) -> LogId {
    LogId::new(
        LeaderId {
            term,
            node_id: node,
        },
        index,
    )
}

fn nodes09(ids: &[RaftId]) -> BTreeMap<RaftId, openraft09::BasicNode> {
    ids.iter()
        .map(|i| (*i, openraft09::BasicNode::new(format!("n{i}"))))
        .collect()
}

fn nodes10(ids: &[RaftId]) -> BTreeMap<RaftId, openraft::BasicNode> {
    ids.iter()
        .map(|i| (*i, openraft::BasicNode::new(format!("n{i}"))))
        .collect()
}

/// A joint configuration (1,2,3 → 2,3,4) with a learner (5).
fn membership09() -> openraft09::Membership<RaftId, openraft09::BasicNode> {
    openraft09::Membership::new(
        vec![BTreeSet::from([1, 2, 3]), BTreeSet::from([2, 3, 4])],
        nodes09(&[1, 2, 3, 4, 5]),
    )
}

fn membership10() -> glidex_raftstore::raft::Membership {
    openraft::Membership::new(
        vec![BTreeSet::from([1, 2, 3]), BTreeSet::from([2, 3, 4])],
        nodes10(&[1, 2, 3, 4, 5]),
    )
    .unwrap()
}

fn entries09() -> Vec<openraft09::Entry<C09>> {
    use openraft09::EntryPayload as P;
    vec![
        openraft09::Entry {
            log_id: lid09(3, 1, 7),
            payload: P::Blank,
        },
        openraft09::Entry {
            log_id: lid09(3, 1, 8),
            payload: P::Normal(ws("k8")),
        },
        openraft09::Entry {
            log_id: lid09(3, 1, 9),
            payload: P::Membership(membership09()),
        },
    ]
}

fn entries10() -> Vec<glidex_raftstore::raft::Entry<Test>> {
    use openraft::EntryPayload as P;
    vec![
        openraft::Entry {
            log_id: lid10(3, 1, 7),
            payload: P::Blank,
        },
        openraft::Entry {
            log_id: lid10(3, 1, 8),
            payload: P::Normal(ws("k8")),
        },
        openraft::Entry {
            log_id: lid10(3, 1, 9),
            payload: P::Membership(membership10()),
        },
    ]
}

/// Remove `keys`, the fields only one version has, from every object in `v`.
fn strip(v: &mut Value, keys: &[&str]) {
    match v {
        Value::Object(m) => {
            m.retain(|k, _| !keys.contains(&k.as_str()));
            for val in m.values_mut() {
                strip(val, keys);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(|x| strip(x, keys)),
        _ => {}
    }
}

/// Encode `a` as one version sends it, decode it as the other version, and
/// check that nothing was lost or changed: the decoded value encodes to the
/// same JSON, but for the fields in `extra` that only one version has.
fn cross<A: Serialize, B: Serialize + DeserializeOwned>(a: &A, extra: &[&str]) -> B {
    let bytes = serde_json::to_vec(a).unwrap();
    let b: B = serde_json::from_slice(&bytes)
        .unwrap_or_else(|e| panic!("{e}: {}", String::from_utf8_lossy(&bytes)));
    let (mut va, mut vb) = (
        serde_json::to_value(a).unwrap(),
        serde_json::to_value(&b).unwrap(),
    );
    strip(&mut va, extra);
    strip(&mut vb, extra);
    assert_eq!(va, vb, "decoded differently");
    b
}

const VOTE_EXTRA: &[&str] = &["leadership_transfer_from"];

#[test]
fn append_requests_cross_both_ways() {
    for prev in [None, Some((2, 1, 6))] {
        let req09 = openraft09::raft::AppendEntriesRequest::<C09> {
            vote: openraft09::Vote::new_committed(3, 1),
            prev_log_id: prev.map(|(t, n, i)| lid09(t, n, i)),
            entries: entries09(),
            leader_commit: Some(lid09(3, 1, 8)),
        };
        let req10: openraft::raft::AppendEntriesRequest<C10> = cross(&req09, &[]);
        assert_eq!(req10.vote, openraft::Vote::new_committed(3, 1));
        assert_eq!(req10.entries, entries10());
        assert_eq!(req10.leader_commit, Some(lid10(3, 1, 8)));

        let req10 = openraft::raft::AppendEntriesRequest::<C10> {
            vote: openraft::Vote::new_committed(3, 1),
            prev_log_id: prev.map(|(t, n, i)| lid10(t, n, i)),
            entries: entries10(),
            leader_commit: Some(lid10(3, 1, 8)),
        };
        let req09: openraft09::raft::AppendEntriesRequest<C09> = cross(&req10, &[]);
        assert_eq!(req09.entries, entries09());
    }
}

#[test]
fn append_replies_cross_both_ways() {
    use openraft09::raft::AppendEntriesResponse as R09;
    let replies09: Vec<Reply09<R09<RaftId>>> = vec![
        Ok(R09::Success),
        Ok(R09::PartialSuccess(Some(lid09(3, 1, 8)))),
        Ok(R09::PartialSuccess(None)),
        Ok(R09::Conflict),
        Ok(R09::HigherVote(openraft09::Vote::new(4, 2))),
    ];
    for r in &replies09 {
        // As the 0.10 side reads a reply: the error, if any, as text.
        let _: Result<AppendEntriesResponse<C10>, Value> = cross(r, &[]);
    }
    let replies10: Vec<Result<AppendEntriesResponse<C10>, openraft::error::RaftError<C10>>> = vec![
        Ok(AppendEntriesResponse::Success),
        Ok(AppendEntriesResponse::Conflict),
        Ok(AppendEntriesResponse::HigherVote(openraft::Vote::new(4, 2))),
    ];
    for r in &replies10 {
        let _: Reply09<R09<RaftId>> = cross(r, &[]);
    }
    // A 0.10 member's error: a stopped member reads the same in 0.9; one
    // with a storage error is a reply 0.9 can't decode. Either way 0.9
    // takes the call as failed (a remote or a network error).
    let stopped: Result<AppendEntriesResponse<C10>, openraft::error::RaftError<C10>> = Err(
        openraft::error::RaftError::Fatal(openraft::error::Fatal::Stopped),
    );
    let r09: Reply09<R09<RaftId>> = cross(&stopped, &[]);
    assert!(matches!(
        r09,
        Err(openraft09::error::RaftError::Fatal(
            openraft09::error::Fatal::Stopped
        ))
    ));
    let disk: Result<AppendEntriesResponse<C10>, openraft::error::RaftError<C10>> =
        Err(openraft::error::RaftError::Fatal(
            openraft::error::Fatal::StorageError(openraft::StorageError::write_vote(
                <openraft::impls::BoxedErrorSource as openraft::errors::ErrorSource>::from_string(
                    "disk",
                ),
            )),
        ));
    assert!(serde_json::from_slice::<Reply09<R09<RaftId>>>(&enc(&disk)).is_err());
}

#[test]
fn vote_requests_and_replies_cross_both_ways() {
    let req09 =
        openraft09::raft::VoteRequest::new(openraft09::Vote::new(4, 2), Some(lid09(3, 1, 9)));
    let req10: openraft::raft::VoteRequest<C10> = cross(&req09, VOTE_EXTRA);
    assert_eq!(req10.vote, openraft::Vote::new(4, 2));
    assert_eq!(req10.leadership_transfer_from, None);

    // A transfer's vote request: 0.9 reads it as an ordinary one.
    for from in [None, Some(openraft::Vote::new_committed(3, 1))] {
        let req10 = openraft::raft::VoteRequest::<C10> {
            vote: openraft::Vote::new(4, 2),
            last_log_id: Some(lid10(3, 1, 9)),
            leadership_transfer_from: from,
        };
        let req09: openraft09::raft::VoteRequest<RaftId> = cross(&req10, VOTE_EXTRA);
        assert_eq!(req09.vote, openraft09::Vote::new(4, 2));
    }

    for granted in [true, false] {
        let r09: Reply09<openraft09::raft::VoteResponse<RaftId>> =
            Ok(openraft09::raft::VoteResponse {
                vote: openraft09::Vote::new(4, 2),
                vote_granted: granted,
                last_log_id: Some(lid09(3, 1, 9)),
            });
        let r10: Result<openraft::raft::VoteResponse<C10>, Value> = cross(&r09, &[]);
        assert_eq!(r10.unwrap().vote_granted, granted);
        let r10: Result<openraft::raft::VoteResponse<C10>, openraft::error::RaftError<C10>> = Ok(
            openraft::raft::VoteResponse::new(openraft::Vote::new(4, 2), None, granted),
        );
        let r09: Reply09<openraft09::raft::VoteResponse<RaftId>> = cross(&r10, &[]);
        assert_eq!(r09.unwrap().vote_granted, granted);
    }
}

#[test]
fn snapshot_headers_and_replies_cross_both_ways() {
    let h09 = SnapshotHeader09 {
        vote: openraft09::Vote::new_committed(3, 1),
        meta: openraft09::SnapshotMeta {
            last_log_id: Some(lid09(3, 1, 9)),
            last_membership: openraft09::StoredMembership::new(
                Some(lid09(3, 1, 9)),
                membership09(),
            ),
            snapshot_id: "3-1-9".into(),
        },
    };
    let h10: SnapshotHeader = cross(&h09, &["snapshot_id"]);
    assert_eq!(h10.meta.last_log_id, Some(lid10(3, 1, 9)));
    assert_eq!(h10.meta.last_membership.membership(), &membership10());
    // 0.10 sends an empty snapshot id, which 0.9 reads.
    let h09: SnapshotHeader09 = cross(&h10, &["snapshot_id"]);
    assert_eq!(h09.meta.snapshot_id, "");
    assert_eq!(h09.meta.last_membership.membership(), &membership09());

    let r09: Result<openraft09::raft::SnapshotResponse<RaftId>, openraft09::error::Fatal<RaftId>> =
        Ok(openraft09::raft::SnapshotResponse {
            vote: openraft09::Vote::new_committed(3, 1),
        });
    let r10: Result<openraft::raft::SnapshotResponse<C10>, Value> = cross(&r09, &[]);
    assert_eq!(r10.unwrap().vote, openraft::Vote::new_committed(3, 1));
    let r10: Result<openraft::raft::SnapshotResponse<C10>, openraft::error::Fatal<C10>> = Ok(
        openraft::raft::SnapshotResponse::new(openraft::Vote::new_committed(3, 1)),
    );
    let _: Result<openraft09::raft::SnapshotResponse<RaftId>, openraft09::error::Fatal<RaftId>> =
        cross(&r10, &[]);
}

/// A 0.9 member at the other end of a 0.10 [`Peer`]: it decodes what it is
/// sent with 0.9's types, and answers as 0.9 did.
struct Member09 {
    /// The append reply to give, encoded.
    append: Vec<u8>,
    vote: Vec<u8>,
    snapshot: Vec<u8>,
    seen: Mutex<Vec<String>>,
}

#[async_trait::async_trait]
impl Transport for Member09 {
    async fn call(
        &self,
        _target: RaftId,
        _addr: &str,
        rpc: Rpc,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, TransportError> {
        match rpc {
            Rpc::Append => {
                let req: openraft09::raft::AppendEntriesRequest<C09> =
                    serde_json::from_slice(&body).unwrap();
                assert_eq!(req.entries, entries09());
                self.seen.lock().unwrap().push("append".into());
                Ok(self.append.clone())
            }
            Rpc::Vote => {
                let req: openraft09::raft::VoteRequest<RaftId> =
                    serde_json::from_slice(&body).unwrap();
                assert_eq!(req.vote, openraft09::Vote::new(4, 2));
                self.seen.lock().unwrap().push("vote".into());
                Ok(self.vote.clone())
            }
        }
    }

    async fn snapshot(
        &self,
        _target: RaftId,
        _addr: &str,
        header: Vec<u8>,
        data: PathBuf,
    ) -> Result<Vec<u8>, TransportError> {
        let h: SnapshotHeader09 = serde_json::from_slice(&header).unwrap();
        assert_eq!(h.meta.last_log_id, Some(lid09(1, 1, 1)));
        assert!(std::fs::metadata(&data).unwrap().len() > 0);
        self.seen.lock().unwrap().push("snapshot".into());
        Ok(self.snapshot.clone())
    }
}

fn enc<T: Serialize>(v: &T) -> Vec<u8> {
    serde_json::to_vec(v).unwrap()
}

async fn peer_to(member: Arc<Member09>, dir: &std::path::Path) -> Peer<Test> {
    let mut f = NetworkFactory::<Test> {
        transport: member,
        dir: dir.to_path_buf(),
        schema: PhantomData,
    };
    f.new_client(2, &openraft::BasicNode::new("n2")).await
}

fn opt() -> RPCOption {
    RPCOption::new(Duration::from_secs(1))
}

/// The 0.10 sending side, through the real [`Peer`], against 0.9 answers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_0_10_member_talks_to_a_0_9_member() {
    use openraft09::raft::AppendEntriesResponse as R09;
    let dir = tempfile::tempdir().unwrap();
    let stopped: Reply09<R09<RaftId>> = Err(openraft09::error::RaftError::Fatal(
        openraft09::error::Fatal::Stopped,
    ));
    let disk: Reply09<openraft09::raft::VoteResponse<RaftId>> =
        Err(openraft09::error::RaftError::Fatal(
            openraft09::error::Fatal::StorageError(openraft09::StorageError::IO {
                source: openraft09::StorageIOError::write_vote(&std::io::Error::other("disk")),
            }),
        ));
    let cases: Vec<(Vec<u8>, Vec<u8>)> = vec![
        (
            enc(&Ok::<_, ()>(R09::<RaftId>::Success)),
            enc(&Ok::<_, ()>(openraft09::raft::VoteResponse {
                vote: openraft09::Vote::new(4, 2),
                vote_granted: true,
                last_log_id: Some(lid09(3, 1, 9)),
            })),
        ),
        (enc(&Ok::<_, ()>(R09::<RaftId>::Conflict)), enc(&disk)),
        (
            enc(&Ok::<_, ()>(R09::<RaftId>::HigherVote(
                openraft09::Vote::new(5, 3),
            ))),
            enc(&disk),
        ),
        (
            enc(&Ok::<_, ()>(R09::<RaftId>::PartialSuccess(Some(lid09(
                3, 1, 8,
            ))))),
            enc(&disk),
        ),
        (enc(&stopped), enc(&disk)),
    ];
    for (i, (append, vote)) in cases.into_iter().enumerate() {
        let member = Arc::new(Member09 {
            append,
            vote,
            snapshot: Vec::new(),
            seen: Mutex::new(Vec::new()),
        });
        let mut peer = peer_to(member.clone(), dir.path()).await;
        let req = openraft::raft::AppendEntriesRequest::<C10> {
            vote: openraft::Vote::new_committed(3, 1),
            prev_log_id: Some(lid10(2, 1, 6)),
            entries: entries10(),
            leader_commit: Some(lid10(3, 1, 8)),
        };
        let appended = peer.append_entries(req, opt()).await;
        let voted = peer
            .vote(
                openraft::raft::VoteRequest::new(openraft::Vote::new(4, 2), Some(lid10(3, 1, 9))),
                opt(),
            )
            .await;
        use openraft::raft::AppendError;
        match i {
            0 => {
                assert_eq!(appended.unwrap(), Ok(Some(lid10(3, 1, 9))));
                assert!(voted.as_ref().unwrap().vote_granted);
            }
            1 => assert!(matches!(
                appended.unwrap(),
                Err(AppendError::Conflict { log_id, .. }) if log_id == lid10(2, 1, 6)
            )),
            2 => assert_eq!(
                appended.unwrap(),
                Err(AppendError::HigherVote(openraft::Vote::new(5, 3)))
            ),
            3 => assert_eq!(appended.unwrap(), Ok(Some(lid10(3, 1, 8)))),
            _ => assert!(
                matches!(appended, Err(RPCError::Unreachable(_))),
                "{appended:?}"
            ),
        }
        if i > 0 {
            // A 0.9 member's error: reported, as text, and taken as unreachable.
            match voted {
                Err(RPCError::Unreachable(e)) => assert!(e.to_string().contains("disk"), "{e}"),
                other => panic!("{other:?}"),
            }
        }
        assert_eq!(*member.seen.lock().unwrap(), vec!["append", "vote"]);
    }

    // A snapshot, from a view of a database.
    let db = Db::<Test>::create(dir.path().join("store.db")).unwrap();
    let member = Arc::new(Member09 {
        append: Vec::new(),
        vote: Vec::new(),
        snapshot: enc(&Ok::<_, ()>(openraft09::raft::SnapshotResponse {
            vote: openraft09::Vote::new_committed(3, 1),
        })),
        seen: Mutex::new(Vec::new()),
    });
    let mut peer = peer_to(member.clone(), dir.path()).await;
    let snapshot = glidex_raftstore::raft::Snapshot::<Test> {
        meta: glidex_raftstore::raft::SnapshotMeta {
            last_log_id: Some(lid10(1, 1, 1)),
            last_membership: openraft::StoredMembership::new(Some(lid10(1, 1, 1)), membership10()),
        },
        snapshot: SnapshotHandle {
            view: Some(db.snapshot_view().unwrap()),
            file: None,
        },
    };
    let reply = peer
        .full_snapshot(
            openraft::Vote::new_committed(3, 1),
            snapshot,
            std::future::pending(),
            opt(),
        )
        .await
        .unwrap();
    assert_eq!(reply.vote, openraft::Vote::new_committed(3, 1));
    assert_eq!(*member.seen.lock().unwrap(), vec!["snapshot"]);
}

/// The 0.10 receiving side, through the real [`RaftService`] of a running
/// member, against what a 0.9 leader or candidate sends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_0_10_member_answers_a_0_9_member() {
    let c = glidex_raftstore::testing::TestCluster::new(1).await;
    let n = c.by_id(1);
    let m = n.node.raft.metrics().borrow_watched().clone();
    let (term, last) = (m.current_term, m.last_log_index.unwrap());
    let last_id = m.last_applied.unwrap();
    let last09 = lid09(last_id.leader_id.term, last_id.leader_id.node_id, last);

    // A 0.9 candidate of an old term is refused, in 0.9's terms.
    let req = openraft09::raft::VoteRequest::new(openraft09::Vote::new(term, 2), Some(last09));
    let reply = n.node.service.handle(Rpc::Vote, &enc(&req)).await.unwrap();
    let reply: Reply09<openraft09::raft::VoteResponse<RaftId>> =
        serde_json::from_slice(&reply).unwrap();
    assert!(!reply.unwrap().vote_granted);

    // An append from a 0.9 leader of an old term is answered with its
    // higher vote.
    let req = openraft09::raft::AppendEntriesRequest::<C09> {
        vote: openraft09::Vote::new_committed(0, 2),
        prev_log_id: None,
        entries: Vec::new(),
        leader_commit: None,
    };
    let reply = n
        .node
        .service
        .handle(Rpc::Append, &enc(&req))
        .await
        .unwrap();
    let reply: Reply09<openraft09::raft::AppendEntriesResponse<RaftId>> =
        serde_json::from_slice(&reply).unwrap();
    assert!(matches!(
        reply.unwrap(),
        openraft09::raft::AppendEntriesResponse::HigherVote(_)
    ));

    // A 0.9 leader of a newer term: its entry is taken, committed and
    // applied, and the append answered with 0.9's `Success`.
    let leader = openraft09::Vote::new_committed(term + 1, 2);
    let req = openraft09::raft::AppendEntriesRequest::<C09> {
        vote: leader,
        prev_log_id: Some(last09),
        entries: vec![openraft09::Entry {
            log_id: lid09(term + 1, 2, last + 1),
            payload: openraft09::EntryPayload::Normal(ws("from-0.9")),
        }],
        leader_commit: Some(lid09(term + 1, 2, last + 1)),
    };
    let reply = n
        .node
        .service
        .handle(Rpc::Append, &enc(&req))
        .await
        .unwrap();
    let reply: Reply09<openraft09::raft::AppendEntriesResponse<RaftId>> =
        serde_json::from_slice(&reply).unwrap();
    assert!(reply.unwrap().is_success());
    n.node
        .raft
        .wait(Some(Duration::from_secs(10)))
        .applied_index_at_least(Some(last + 1), "the 0.9 leader's entry")
        .await
        .unwrap();
    let dump = n.db.dump().unwrap();
    assert!(
        dump.iter()
            .any(|(_, rows)| rows.iter().any(|(k, _)| k == "from-0.9"))
    );

    // A snapshot from that leader: a 0.9 header, with its snapshot id.
    let other = Db::<Test>::create(c.root.path().join("other.db")).unwrap();
    let file = c.root.path().join("incoming.snap");
    {
        let mut w = std::io::BufWriter::new(std::fs::File::create(&file).unwrap());
        other.snapshot_view().unwrap().write_to(&mut w).unwrap();
    }
    let at = lid09(term + 1, 2, last + 10);
    let header = SnapshotHeader09 {
        vote: leader,
        meta: openraft09::SnapshotMeta {
            last_log_id: Some(at),
            last_membership: openraft09::StoredMembership::new(
                Some(lid09(term + 1, 2, last + 1)),
                openraft09::Membership::new(vec![BTreeSet::from([1, 2])], nodes09(&[1, 2])),
            ),
            snapshot_id: format!("{}-{}", at.leader_id, at.index),
        },
    };
    let reply = n
        .node
        .service
        .handle_snapshot(&enc(&header), file)
        .await
        .unwrap();
    let reply: Result<
        openraft09::raft::SnapshotResponse<RaftId>,
        openraft09::error::Fatal<RaftId>,
    > = serde_json::from_slice(&reply).unwrap();
    assert_eq!(reply.unwrap().vote, leader);
    n.node
        .raft
        .wait(Some(Duration::from_secs(10)))
        .applied_index_at_least(Some(last + 10), "the 0.9 leader's snapshot")
        .await
        .unwrap();
}

/// A log and a state that the 0.9 code wrote: rows of 0.9's JSON in the
/// same tables. 0.10 reads them back, and a member starts on them: it
/// applies the committed entries the state missed, and leads again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_member_starts_on_what_0_9_stored() {
    use openraft09::EntryPayload as P;
    let root = tempfile::tempdir().unwrap();
    let raft_dir = root.path().join("raft");
    std::fs::create_dir_all(&raft_dir).unwrap();
    let log_path = raft_dir.join("log.redb");
    let state_path = root.path().join("store.db");

    let one = || openraft09::Membership::new(vec![BTreeSet::from([1])], nodes09(&[1]));
    // Entry 1 (the membership) was purged; 2 was applied; 3 to 5 are
    // committed but not applied yet.
    let entries: Vec<openraft09::Entry<C09>> = vec![
        openraft09::Entry {
            log_id: lid09(1, 1, 2),
            payload: P::Normal(ws("k2")),
        },
        openraft09::Entry {
            log_id: lid09(2, 1, 3),
            payload: P::Blank,
        },
        openraft09::Entry {
            log_id: lid09(2, 1, 4),
            payload: P::Membership(one()),
        },
        openraft09::Entry {
            log_id: lid09(2, 1, 5),
            payload: P::Normal(ws("k5")),
        },
    ];
    let vote = openraft09::Vote::new_committed(2, 1);
    {
        let db = redb::Database::create(&log_path).unwrap();
        let t = db.begin_write().unwrap();
        {
            let mut log = t
                .open_table(redb::TableDefinition::<u64, &[u8]>::new("log"))
                .unwrap();
            for e in &entries {
                log.insert(e.log_id.index, enc(e).as_slice()).unwrap();
            }
            let mut kv = t
                .open_table(redb::TableDefinition::<&str, &[u8]>::new("kv"))
                .unwrap();
            kv.insert("vote", enc(&vote).as_slice()).unwrap();
            kv.insert("committed", enc(&Some(lid09(2, 1, 5))).as_slice())
                .unwrap();
            kv.insert("last_purged", enc(&lid09(1, 1, 1)).as_slice())
                .unwrap();
        }
        t.commit().unwrap();
    }
    {
        // The state file, with its position as the 0.9 state machine wrote it.
        drop(Db::<Test>::create(&state_path).unwrap());
        let db = redb::Database::create(&state_path).unwrap();
        let t = db.begin_write().unwrap();
        {
            let mut local = t.open_table(definition::<Test>(Test::LOCAL)).unwrap();
            local
                .insert(LAST_APPLIED, enc(&lid09(1, 1, 2)).as_slice())
                .unwrap();
            let m = openraft09::StoredMembership::new(Some(lid09(1, 1, 1)), one());
            local.insert(LAST_MEMBERSHIP, enc(&m).as_slice()).unwrap();
        }
        t.commit().unwrap();
    }

    // The log reads back as 0.10's types.
    {
        let mut log = LogStore::<Test>::open(&log_path).unwrap();
        assert!(!log.is_fresh().unwrap());
        let state = log.get_log_state().await.unwrap();
        assert_eq!(state.last_purged_log_id, Some(lid10(1, 1, 1)));
        assert_eq!(state.last_log_id, Some(lid10(2, 1, 5)));
        assert_eq!(
            log.read_vote().await.unwrap(),
            Some(openraft::Vote::new_committed(2, 1))
        );
        assert_eq!(log.read_committed().await.unwrap(), Some(lid10(2, 1, 5)));
        let read = log.try_get_log_entries(2..6).await.unwrap();
        let back: Vec<openraft09::Entry<C09>> = read
            .iter()
            .map(|e| serde_json::from_slice(&enc(e)).unwrap())
            .collect();
        assert_eq!(back, entries);
        assert_eq!(
            read[2].payload,
            openraft::EntryPayload::Membership(
                openraft::Membership::new(vec![BTreeSet::from([1])], nodes10(&[1])).unwrap()
            )
        );
    }

    let db = Arc::new(Db::<Test>::create(&state_path).unwrap());
    let mesh = Mesh::<Test>::new();
    let node = ClusterNode::start(
        db.clone(),
        &raft_dir,
        1,
        &fast_settings(),
        mesh.transport(1),
    )
    .await
    .unwrap();
    mesh.register(1, node.service.clone());
    node.raft
        .wait(Some(Duration::from_secs(10)))
        .applied_index_at_least(Some(5), "the committed entries")
        .await
        .unwrap();
    let keys = |db: &Db<Test>| -> Vec<String> {
        db.dump()
            .unwrap()
            .into_iter()
            .flat_map(|(_, rows)| rows.into_iter().map(|(k, _)| k))
            .collect()
    };
    // Entry 2 was applied before: not again.
    assert_eq!(keys(&db), vec!["k5".to_string()]);
    node.wait_for_leader(Duration::from_secs(10)).await.unwrap();
    assert_eq!(node.leader(), Some(1));
    node.replicate();
    let d = db.clone();
    tokio::task::block_in_place(move || {
        d.write(TestOrigin::Api, |tx| -> Result<(), StoreError> {
            tx.open_table(definition::<Test>(TestTable::Data))?
                .insert("after", b"v".as_slice())?;
            Ok(())
        })
    })
    .unwrap();
    assert!(keys(&db).contains(&"after".to_string()), "{:?}", keys(&db));
    node.shutdown().await;
}
