//! openraft's own storage test suite, run against the log and the state
//! machine (openraft 0.10.2's `upgrade-v09-v10.md`, "Test suite"): the
//! boundaries of `purge`, `truncate_after` and the log state, reading the
//! initial state, and the state machine's applied position and membership.
//!
//! Every case of `Suite::test_store` but `transfer_snapshot`, which hands
//! a built snapshot straight to another state machine: here a built
//! snapshot is a view of the database, and only the transport turns it
//! into the file a member installs (`raft/network.rs`); the snapshot
//! transfer is tested through the transport in `tests/raft.rs`.

use glidex_raftstore::openraft::testing::log::Suite;
use glidex_raftstore::raft::{LogStore, StateMachine, TypeConfig};
use glidex_raftstore::store::Db;
use glidex_raftstore::testing::Test;
use std::sync::Arc;

type S = Suite<TypeConfig<Test>, LogStore<Test>, StateMachine<Test>, Builder, tempfile::TempDir>;

struct Builder;

impl
    glidex_raftstore::openraft::testing::log::StoreBuilder<
        TypeConfig<Test>,
        LogStore<Test>,
        StateMachine<Test>,
        tempfile::TempDir,
    > for Builder
{
    async fn build(
        &self,
    ) -> Result<
        (tempfile::TempDir, LogStore<Test>, StateMachine<Test>),
        glidex_raftstore::openraft::StorageError<TypeConfig<Test>>,
    > {
        unreachable!("the cases are run one by one, with `stores`")
    }
}

/// A fresh log and state machine, the state applied with or without a
/// flush (D31); the directory holds both.
fn stores(checkpointed: bool) -> (tempfile::TempDir, LogStore<Test>, StateMachine<Test>) {
    let dir = tempfile::tempdir().unwrap();
    let log = LogStore::open(&dir.path().join("raft/log.redb")).unwrap();
    let db = Arc::new(Db::create(dir.path().join("store.db")).unwrap());
    let sm = StateMachine::new(db, dir.path().join("snapshots"), checkpointed);
    (dir, log, sm)
}

macro_rules! cases {
    ($($name:ident)*) => {
        async fn run_all(checkpointed: bool) {
            $(
                let (_dir, log, sm) = stores(checkpointed);
                S::$name(log, sm)
                    .await
                    .unwrap_or_else(|e| panic!("{}: {e}", stringify!($name)));
            )*
        }
    };
}

cases!(
    last_membership_in_log_initial
    last_membership_in_log
    last_membership_in_log_multi_step
    get_membership_initial
    get_membership_from_log_and_empty_sm
    get_membership_from_empty_log_and_sm
    get_membership_from_log_le_sm_last_applied
    get_membership_from_log_gt_sm_last_applied_1
    get_membership_from_log_gt_sm_last_applied_2
    get_initial_state_without_init
    get_initial_state_membership_from_empty_log_and_sm
    get_initial_state_membership_from_sm_inlog_is_smaller
    get_initial_state_membership_from_log_insm_is_smaller
    get_initial_state_with_state
    get_initial_state_last_log_gt_sm
    get_initial_state_last_log_lt_sm
    get_initial_state_last_log_lt_sm_past_snapshot
    get_initial_state_sm_lt_purged
    get_initial_state_inverted_log_order
    get_initial_state_conflict_at_same_index
    get_initial_state_log_ids
    get_initial_state_re_apply_committed
    save_vote
    get_log_entries
    limited_get_log_entries
    leader_bounded_stream
    entries_stream
    try_get_log_entry
    log_reader_reads_new_entries
    initial_logs
    get_log_state
    get_log_id
    last_id_in_log
    last_applied_state
    purge_logs_upto_0
    purge_logs_upto_5
    purge_logs_upto_20
    delete_logs_after_11
    delete_logs_after_5
    delete_logs_after_0
    delete_logs_after_none
    append_to_log
    snapshot_meta
    snapshot_meta_optional
    apply_single
    apply_multiple
);

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stores_pass_openrafts_suite() {
    run_all(false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_stores_pass_openrafts_suite_with_checkpointed_applies() {
    run_all(true).await;
}
