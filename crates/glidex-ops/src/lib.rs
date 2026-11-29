//! Long operations (glidex spec/34-operations.md): imperative actions that
//! outlive their request, as records in a table of a glidex-raftstore
//! store, so every member answers for them, they survive restarts, and a
//! new leader resumes those still running.
//!
//! A record is `{meta, spec, status}` (D2). The API writes `spec`: the
//! work, and a cancel ([`Ops::cancel`], D5). The project's runner writes
//! `status`: phase, progress, retries and the end ([`Ops::update`]). Both
//! change a row in one transaction of the store, so neither undoes the
//! other. A start that does the same work as a running operation answers
//! that one ([`Ops::begin`], D6). Finished operations are pruned after a
//! while ([`Ops::prune`]).
//!
//! Each project brings its own kinds ([`Work`]) and its own runner; this
//! crate holds what they share (D11). Rows in a project's older shape are
//! read through a decoder given to [`Ops::with_legacy`], and written in
//! this shape the next time they change. While members of the release
//! before still read the table (a rolling upgrade), [`Ops::also_writing`]
//! puts the older shape's fields in each row too, beside this shape's.

use glidex_raftstore::store::{Db, Schema, StoreError, definition};
use redb::ReadableTable as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// What an operation does, with what it needs to run again. Implemented by
/// each project's enum of kinds.
pub trait Work: Serialize + DeserializeOwned + Clone + PartialEq + Send + Sync + 'static {
    /// The kind's name, as the API shows it (`"migrate"`, `"drain"`).
    fn kind(&self) -> &'static str;

    /// Whether `other` asks for what this does, so that a retried start is
    /// answered with the operation already running (D6). Equality unless a
    /// kind has fields that differ between two asks for the same work.
    fn same(&self, other: &Self) -> bool {
        self == other
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum State {
    Running,
    Done,
    Failed,
    Cancelled,
}

/// Who started it, when, and what the project keeps beside (`X`: a tenant,
/// a project).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta<X> {
    pub id: String,
    pub created_by: String,
    /// Unix milliseconds.
    pub created_ms: u64,
    pub scope: X,
}

/// A cancel asked for (D5).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cancel {
    pub by: String,
    pub at_ms: u64,
}

/// What was asked: written by the API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Spec<W> {
    pub work: W,
    /// What it acts on, as the API shows it (`"vm 7f…"`, `"node 3"`).
    pub target: String,
    /// When it gives up (D4), Unix milliseconds; `None`: never.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cancel: Option<Cancel>,
}

/// How it goes: written by the runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub state: State,
    /// The kind's own step name; empty until it has steps.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub phase: String,
    pub done: u64,
    pub total: u64,
    pub message: String,
    /// Tries that failed and will be tried again (D4).
    #[serde(default, skip_serializing_if = "is_zero_u32")]
    pub attempts: u32,
    /// When the next try is due, Unix milliseconds; 0: now.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub next_try_ms: u64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_error: String,
    /// Where a resumed step carries on; the kind's own, opaque here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub cursor: Vec<u8>,
    /// Operations it follows elsewhere, such as hyperstor's (D12).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub external: Vec<String>,
    /// Unix milliseconds; 0 while running.
    pub finished_ms: u64,
}

fn is_zero_u32(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// One operation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(bound(
    serialize = "W: Serialize, X: Serialize",
    deserialize = "W: DeserializeOwned, X: DeserializeOwned"
))]
pub struct Op<W, X = ()> {
    pub meta: Meta<X>,
    pub spec: Spec<W>,
    pub status: Status,
}

/// The first wait after a failed try (D4).
pub const FIRST_BACKOFF: Duration = Duration::from_secs(1);
/// The longest wait between tries (D4).
pub const MAX_BACKOFF: Duration = Duration::from_secs(300);

/// The wait before try `attempts + 1`: doubling from [`FIRST_BACKOFF`] up
/// to [`MAX_BACKOFF`], as glidex's work queue waits.
pub fn backoff(attempts: u32) -> Duration {
    FIRST_BACKOFF
        .saturating_mul(
            1u32.checked_shl(attempts.saturating_sub(1))
                .unwrap_or(u32::MAX),
        )
        .min(MAX_BACKOFF)
}

/// Now, in Unix milliseconds.
pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl<W: Work, X> Op<W, X> {
    /// A new running operation.
    pub fn new(
        id: String,
        work: W,
        target: String,
        created_by: String,
        scope: X,
        now_ms: u64,
    ) -> Op<W, X> {
        Op {
            meta: Meta {
                id,
                created_by,
                created_ms: now_ms,
                scope,
            },
            spec: Spec {
                work,
                target,
                deadline_ms: None,
                cancel: None,
            },
            status: Status {
                state: State::Running,
                phase: String::new(),
                done: 0,
                total: 0,
                message: String::new(),
                attempts: 0,
                next_try_ms: 0,
                last_error: String::new(),
                cursor: Vec::new(),
                external: Vec::new(),
                finished_ms: 0,
            },
        }
    }

    pub fn id(&self) -> &str {
        &self.meta.id
    }

    pub fn running(&self) -> bool {
        self.status.state == State::Running
    }

    /// Running, with a cancel asked for: the runner's to end (D5).
    pub fn cancelling(&self) -> bool {
        self.running() && self.spec.cancel.is_some()
    }

    /// Ends it as `state` with `message`, unless it has ended already: what
    /// a runner does once, at the end. Returns whether this ended it.
    pub fn finish(&mut self, state: State, message: impl Into<String>, now_ms: u64) -> bool {
        if !self.running() || state == State::Running {
            return false;
        }
        self.status.state = state;
        self.status.message = message.into();
        self.status.finished_ms = now_ms;
        if state == State::Done {
            self.status.done = self.status.total;
        }
        true
    }

    /// Records a failed try, to be tried again after [`backoff`] (D4).
    pub fn retry(&mut self, error: impl Into<String>, now_ms: u64) {
        self.status.attempts = self.status.attempts.saturating_add(1);
        self.status.last_error = error.into();
        self.status.next_try_ms =
            now_ms.saturating_add(backoff(self.status.attempts).as_millis() as u64);
    }

    /// Whether its deadline has passed (D4).
    pub fn past_deadline(&self, now_ms: u64) -> bool {
        self.spec.deadline_ms.is_some_and(|d| now_ms >= d)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("operation {id}: {why}")]
    Decode { id: String, why: String },
    #[error("operation {0}: {1}")]
    Encode(String, String),
}

impl From<redb::TransactionError> for Error {
    fn from(e: redb::TransactionError) -> Error {
        Error::Store(e.into())
    }
}

impl From<redb::TableError> for Error {
    fn from(e: redb::TableError) -> Error {
        Error::Store(e.into())
    }
}

impl From<redb::StorageError> for Error {
    fn from(e: redb::StorageError) -> Error {
        Error::Store(e.into())
    }
}

/// Reads a row in a project's older shape.
pub type Legacy<W, X> = fn(&[u8]) -> Option<Op<W, X>>;

/// An operation's fields in a project's older shape, written beside this
/// shape's in the same row.
pub type Older<W, X> = fn(&Op<W, X>) -> serde_json::Map<String, serde_json::Value>;

enum Rows<S: Schema> {
    Db {
        db: Arc<Db<S>>,
        table: S::Table,
        origin: S::Origin,
    },
    /// Encoded as in a store, so both behave alike.
    Memory(Mutex<BTreeMap<String, Vec<u8>>>),
}

/// The operations of one table.
pub struct Ops<S: Schema, W, X = ()> {
    rows: Rows<S>,
    legacy: Option<Legacy<W, X>>,
    older: Option<Older<W, X>>,
}

impl<S, W, X> Ops<S, W, X>
where
    S: Schema,
    W: Work,
    X: Serialize + DeserializeOwned + Clone,
{
    /// The operations in `table` of `db`, written as `origin`. Writes are
    /// the leader's: elsewhere they fail as the store's writes do.
    pub fn replicated(db: Arc<Db<S>>, table: S::Table, origin: S::Origin) -> Ops<S, W, X> {
        Ops {
            rows: Rows::Db { db, table, origin },
            legacy: None,
            older: None,
        }
    }

    /// Operations kept in memory: a service without a store, and tests.
    pub fn in_memory() -> Ops<S, W, X> {
        Ops {
            rows: Rows::Memory(Mutex::default()),
            legacy: None,
            older: None,
        }
    }

    /// Reads rows that aren't in this shape with `decode` (D2): a project's
    /// rows from before. They are written in this shape when they change.
    pub fn with_legacy(mut self, decode: Legacy<W, X>) -> Ops<S, W, X> {
        self.legacy = Some(decode);
        self
    }

    /// Also writes each row's fields in a project's older shape, from
    /// `fields`, beside `meta`, `spec` and `status`, so members of the
    /// release before, which read only those, still read every row. They
    /// ignore this shape's fields; a row one of them writes holds only the
    /// older shape, which [`Ops::with_legacy`]'s decoder reads (a cancel
    /// asked through `spec`, which they don't know, is lost then). Dropped
    /// in the release after.
    pub fn also_writing(mut self, fields: Older<W, X>) -> Ops<S, W, X> {
        self.older = Some(fields);
        self
    }

    fn decode(&self, id: &str, bytes: &[u8]) -> Result<Op<W, X>, Error> {
        match serde_json::from_slice(bytes) {
            Ok(o) => Ok(o),
            Err(e) => self.legacy.and_then(|l| l(bytes)).ok_or(Error::Decode {
                id: id.to_string(),
                why: e.to_string(),
            }),
        }
    }

    fn encode(&self, op: &Op<W, X>) -> Result<Vec<u8>, Error> {
        let err = |e: serde_json::Error| Error::Encode(op.meta.id.clone(), e.to_string());
        let Some(older) = self.older else {
            return serde_json::to_vec(op).map_err(err);
        };
        let serde_json::Value::Object(mut row) = serde_json::to_value(op).map_err(err)? else {
            unreachable!("an operation is an object");
        };
        for (k, v) in older(op) {
            row.entry(k).or_insert(v);
        }
        serde_json::to_vec(&row).map_err(err)
    }

    pub fn get(&self, id: &str) -> Result<Option<Op<W, X>>, Error> {
        match &self.rows {
            Rows::Memory(m) => {
                let m = m.lock().unwrap_or_else(|e| e.into_inner());
                m.get(id).map(|b| self.decode(id, b)).transpose()
            }
            Rows::Db { db, table, .. } => {
                let txn = db.begin_read()?;
                let Ok(t) = txn.open_table(definition::<S>(*table)) else {
                    return Ok(None);
                };
                let row = t.get(id)?;
                row.map(|v| self.decode(id, v.value())).transpose()
            }
        }
    }

    /// Every operation kept, newest first. A row that can't be read is
    /// left out.
    pub fn list(&self) -> Result<Vec<Op<W, X>>, Error> {
        let rows: Vec<(String, Vec<u8>)> = match &self.rows {
            Rows::Memory(m) => m
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            Rows::Db { db, table, .. } => {
                let txn = db.begin_read()?;
                let Ok(t) = txn.open_table(definition::<S>(*table)) else {
                    return Ok(Vec::new());
                };
                let mut v = Vec::new();
                for row in t.iter()? {
                    let (k, val) = row?;
                    v.push((k.value().to_string(), val.value().to_vec()));
                }
                v
            }
        };
        let mut out: Vec<Op<W, X>> = rows
            .iter()
            .filter_map(|(k, v)| self.decode(k, v).ok())
            .collect();
        out.sort_by(|a, b| {
            b.meta
                .created_ms
                .cmp(&a.meta.created_ms)
                .then(b.meta.id.cmp(&a.meta.id))
        });
        Ok(out)
    }

    /// The running operations: what a new leader resumes.
    pub fn running(&self) -> Result<Vec<Op<W, X>>, Error> {
        Ok(self.list()?.into_iter().filter(Op::running).collect())
    }

    /// Runs `f` on the rows in one transaction: of the store, or under the
    /// lock in memory. `f` gets a reader and a writer of rows.
    fn transact<R>(
        &self,
        f: impl FnOnce(
            &dyn Fn(&str) -> Result<Option<Vec<u8>>, Error>,
            &mut dyn FnMut(Option<(&str, &[u8])>, Option<&str>) -> Result<(), Error>,
            &dyn Fn() -> Result<Vec<(String, Vec<u8>)>, Error>,
        ) -> Result<R, Error>,
    ) -> Result<R, Error> {
        match &self.rows {
            Rows::Memory(m) => {
                let m = std::cell::RefCell::new(m.lock().unwrap_or_else(|e| e.into_inner()));
                let read = |id: &str| Ok(m.borrow().get(id).cloned());
                let all = || {
                    Ok(m.borrow()
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect())
                };
                let mut write = |put: Option<(&str, &[u8])>, remove: Option<&str>| {
                    let mut m = m.borrow_mut();
                    if let Some((k, v)) = put {
                        m.insert(k.to_string(), v.to_vec());
                    }
                    if let Some(k) = remove {
                        m.remove(k);
                    }
                    Ok(())
                };
                f(&read, &mut write, &all)
            }
            Rows::Db { db, table, origin } => db.write(*origin, |tx| -> Result<R, Error> {
                let t = std::cell::RefCell::new(tx.open_table(definition::<S>(*table))?);
                let read = |id: &str| -> Result<Option<Vec<u8>>, Error> {
                    let t = t.borrow();
                    let v = t.get(id)?.map(|v| v.value().to_vec());
                    Ok(v)
                };
                let all = || -> Result<Vec<(String, Vec<u8>)>, Error> {
                    let t = t.borrow();
                    let mut v = Vec::new();
                    for row in t.iter()? {
                        let (k, val) = row?;
                        v.push((k.value().to_string(), val.value().to_vec()));
                    }
                    Ok(v)
                };
                let mut write = |put: Option<(&str, &[u8])>, remove: Option<&str>| {
                    let mut t = t.borrow_mut();
                    if let Some((k, v)) = put {
                        t.insert(k, v)?;
                    }
                    if let Some(k) = remove {
                        t.remove(k)?;
                    }
                    Ok(())
                };
                f(&read, &mut write, &all)
            }),
        }
    }

    /// Records `op`, unless a running operation does the [same](Work::same)
    /// work: that one, and `false`. Checked and written in one transaction,
    /// so two retries of one start make one operation (D6).
    pub fn begin(&self, op: &Op<W, X>) -> Result<(Op<W, X>, bool), Error> {
        let bytes = self.encode(op)?;
        self.transact(|_, write, all| {
            for (k, v) in all()? {
                if let Ok(o) = self.decode(&k, &v)
                    && o.running()
                    && o.spec.work.same(&op.spec.work)
                {
                    return Ok((o, false));
                }
            }
            write(Some((&op.meta.id, &bytes)), None)?;
            Ok((op.clone(), true))
        })
    }

    /// Changes operation `id` with `f`: its new self, or `None` if there is
    /// none. Read and written in one transaction, so `f` sees what any
    /// other change wrote: a progress report read before a cancel doesn't
    /// undo it.
    pub fn update(
        &self,
        id: &str,
        f: impl FnOnce(&mut Op<W, X>),
    ) -> Result<Option<Op<W, X>>, Error> {
        self.transact(|read, write, _| {
            let Some(bytes) = read(id)? else {
                return Ok(None);
            };
            let mut o = self.decode(id, &bytes)?;
            f(&mut o);
            write(Some((id, &self.encode(&o)?)), None)?;
            Ok(Some(o))
        })
    }

    /// Asks running operation `id` to stop (D5): `spec.cancel`, which its
    /// runner acts on. Its new self, which is still running until the
    /// runner ends it; `None` if there is none. A cancel asked again, or of
    /// one that has ended, changes nothing.
    pub fn cancel(&self, id: &str, by: &str, now_ms: u64) -> Result<Option<Op<W, X>>, Error> {
        self.update(id, |o| {
            if o.running() && o.spec.cancel.is_none() {
                o.spec.cancel = Some(Cancel {
                    by: by.to_string(),
                    at_ms: now_ms,
                });
            }
        })
    }

    /// Removes operations that ended more than `keep` ago. The leader's.
    pub fn prune(&self, keep: Duration, now_ms: u64) -> Result<usize, Error> {
        let keep = keep.as_millis() as u64;
        self.transact(|_, write, all| {
            let mut n = 0;
            for (k, v) in all()? {
                let Ok(o) = self.decode(&k, &v) else { continue };
                if !o.running() && o.status.finished_ms.saturating_add(keep) < now_ms {
                    write(None, Some(&k))?;
                    n += 1;
                }
            }
            Ok(n)
        })
    }
}

#[cfg(test)]
mod tests;
