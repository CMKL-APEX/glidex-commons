//! openraft's type configuration (glidex spec/14-clustering.md D1, §6.2), for
//! a store of schema `S`.

use crate::store::{Schema, SnapshotView, WriteSet};
use std::marker::PhantomData;
use std::path::PathBuf;

/// A Raft member's id (never zero).
pub type RaftId = u64;

/// openraft's type configuration for a store of schema `S`: entries are
/// [`WriteSet`]s, snapshots are views of the database. Written out rather
/// than with `declare_raft_types!`, which can't take a type parameter.
///
/// The types are openraft 0.10's defaults, which store and send what 0.9's
/// did: the leader id that lets a term have several candidates
/// (`leader_id_adv`, 0.9's default), the majority membership, and entries
/// and votes in 0.9's serde layout (glidex-commons' `tests/openraft09.rs`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct TypeConfig<S: Schema>(PhantomData<S>);

/// Who leads a term (openraft 0.9's `LeaderId<u64>`).
pub type LeaderId = openraft::impls::leader_id_adv::LeaderId<u64, RaftId>;
/// The leader id a log id carries; for `leader_id_adv` the leader id itself.
pub type CommittedLeaderId = openraft::vote::leader_id_adv::CommittedLeaderId<u64, RaftId>;
pub type Membership = openraft::Membership<RaftId, openraft::BasicNode>;
pub type StoredMembership = openraft::StoredMembership<CommittedLeaderId, Membership>;
/// A log entry of a store of schema `S`.
pub type Entry<S> = openraft::Entry<CommittedLeaderId, EntryPayload<S>>;
pub type EntryPayload<S> = openraft::EntryPayload<WriteSet<S>, Membership>;

impl<S: Schema> openraft::RaftTypeConfig for TypeConfig<S> {
    type D = WriteSet<S>;
    type R = ();
    type NodeId = RaftId;
    type Node = openraft::BasicNode;
    type Term = u64;
    type LeaderId = LeaderId;
    type Vote = Vote;
    type Membership = Membership;
    type MembershipEdit = openraft::ChangeMembers<RaftId, openraft::BasicNode>;
    type Payload = EntryPayload<S>;
    type Entry = Entry<S>;
    type AsyncRuntime = openraft_rt_tokio::TokioRuntime;
    type Responder<T>
        = openraft::impls::ProgressResponder<Self, T>
    where
        T: openraft::OptionalSend + 'static;
    type Batch<T>
        = openraft::impls::InlineBatch<T>
    where
        T: openraft::OptionalSend + 'static;
    type ErrorSource = openraft::impls::BoxedErrorSource;
}

pub type Raft<S> = openraft::Raft<TypeConfig<S>, super::StateMachine<S>>;
pub type Vote = openraft::Vote<LeaderId>;
pub type LogId = openraft::LogId<CommittedLeaderId>;
pub type SnapshotMeta = openraft::SnapshotMeta<CommittedLeaderId, Membership>;
/// A snapshot of a store of schema `S`: its position, and a view of the
/// database or the file it was received in.
pub type Snapshot<S> = openraft::Snapshot<CommittedLeaderId, Membership, SnapshotHandle<S>>;
/// What the log and the state machine fail with: openraft 0.10's storage
/// traits return `std::io::Error`, and openraft adds the context.
pub type StorageError = std::io::Error;

/// Snapshot data (§6.2): never a copy of the database held in memory.
///
/// A snapshot a member is *sending* is a read transaction over the
/// replicated tables, held open from the moment it was asked for, so its
/// contents match its `last_log_id`; it is streamed to a file only when a
/// follower needs it. A snapshot being *received* is a file.
pub struct SnapshotHandle<S: Schema> {
    pub view: Option<SnapshotView<S>>,
    pub file: Option<PathBuf>,
}

impl<S: Schema> Default for SnapshotHandle<S> {
    fn default() -> Self {
        SnapshotHandle {
            view: None,
            file: None,
        }
    }
}

impl<S: Schema> std::fmt::Debug for SnapshotHandle<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "SnapshotHandle {{ view: {}, file: {:?} }}",
            self.view.is_some(),
            self.file
        )
    }
}

pub fn io_err(e: impl std::fmt::Display) -> StorageError {
    std::io::Error::other(e.to_string())
}
