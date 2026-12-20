//! Raft over a [`Transport`]: the application's (glidex: HTTPS with mutual
//! TLS, `cluster::net`), or an in-process router with fault injection in
//! tests ([`crate::testing`]).
//!
//! The messages are JSON, in openraft 0.9's layout, so that members of
//! either version work together while a cluster is upgraded one member at a
//! time: an append is answered with 0.9's `AppendEntriesResponse`, and a
//! peer's error is only reported, as text, since openraft's error types
//! changed shape (glidex-commons' `tests/openraft09.rs`).

use super::types::*;
use crate::store::Schema;
use openraft::BasicNode;
use openraft::error::{NetworkError, RPCError, ReplicationClosed, StreamingError, Unreachable};
use openraft::network::{RPCOption, RaftNetworkFactory, RaftNetworkV2};
use openraft::raft::{
    AppendEntriesRequest, AppendResult, SnapshotResponse, VoteRequest, VoteResponse,
};
use openraft_legacy::network_v1::AppendEntriesResponse;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::marker::PhantomData;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rpc {
    Append,
    Vote,
}

impl Rpc {
    pub fn path(self) -> &'static str {
        match self {
            Rpc::Append => "/raft/append",
            Rpc::Vote => "/raft/vote",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct TransportError(pub String);

/// How Raft messages reach another member.
#[async_trait::async_trait]
pub trait Transport: Send + Sync + 'static {
    /// Send one request; the reply is the peer's JSON-encoded result.
    async fn call(
        &self,
        target: RaftId,
        addr: &str,
        rpc: Rpc,
        body: Vec<u8>,
    ) -> Result<Vec<u8>, TransportError>;

    /// Send a snapshot: `header` (JSON, see [`SnapshotHeader`]) and the data file.
    async fn snapshot(
        &self,
        target: RaftId,
        addr: &str,
        header: Vec<u8>,
        data: PathBuf,
    ) -> Result<Vec<u8>, TransportError>;
}

#[derive(Serialize, Deserialize)]
pub struct SnapshotHeader {
    pub vote: Vote,
    pub meta: SnapshotMeta,
}

pub struct NetworkFactory<S: Schema> {
    pub transport: Arc<dyn Transport>,
    pub dir: PathBuf,
    pub schema: PhantomData<S>,
}

pub struct Peer<S: Schema> {
    transport: Arc<dyn Transport>,
    target: RaftId,
    addr: String,
    dir: PathBuf,
    schema: PhantomData<S>,
}

impl<S: Schema> RaftNetworkFactory<TypeConfig<S>> for NetworkFactory<S> {
    type Network = Peer<S>;

    async fn new_client(&mut self, target: RaftId, node: &BasicNode) -> Peer<S> {
        Peer {
            transport: self.transport.clone(),
            target,
            addr: node.addr.clone(),
            dir: self.dir.clone(),
            schema: PhantomData,
        }
    }
}

/// A peer's answer: `{"Ok": reply}` or `{"Err": error}`, as openraft 0.9
/// members send it. The error is taken as text, whatever its shape.
type Reply<T> = Result<T, serde_json::Value>;

/// What a peer's error is reported as: openraft 0.10 has a remote error
/// (a stopped or failed member) reported as unreachable, so that the
/// leader backs off from it.
fn remote(target: RaftId, e: serde_json::Value) -> String {
    format!("member {target} answered with an error: {e}")
}

impl<S: Schema> Peer<S> {
    async fn rpc<Req: Serialize, Resp: serde::de::DeserializeOwned>(
        &self,
        rpc: Rpc,
        req: &Req,
    ) -> Result<Resp, RPCError<TypeConfig<S>>> {
        let body = serde_json::to_vec(req).map_err(|e| RPCError::Network(NetworkError::new(&e)))?;
        let out = self
            .transport
            .call(self.target, &self.addr, rpc, body)
            .await
            .map_err(|e| RPCError::Unreachable(Unreachable::new(&e)))?;
        let reply: Reply<Resp> =
            serde_json::from_slice(&out).map_err(|e| RPCError::Network(NetworkError::new(&e)))?;
        reply.map_err(|e| RPCError::Unreachable(Unreachable::from_string(remote(self.target, e))))
    }
}

impl<S: Schema> RaftNetworkV2<TypeConfig<S>> for Peer<S> {
    type SnapshotData = SnapshotHandle<S>;

    async fn append_entries(
        &mut self,
        rpc: AppendEntriesRequest<TypeConfig<S>>,
        _option: RPCOption,
    ) -> Result<AppendResult<TypeConfig<S>>, RPCError<TypeConfig<S>>> {
        let (prev, last) = (rpc.prev_log_id, rpc.last_log_id());
        let reply: AppendEntriesResponse<TypeConfig<S>> = self.rpc(Rpc::Append, &rpc).await?;
        // A conflict at no previous entry can't be: every log matches
        // there. Refused rather than taken on trust.
        if reply.is_conflict() && prev.is_none() {
            return Err(RPCError::Network(NetworkError::from_string(format!(
                "member {} reported a conflict before its first entry",
                self.target
            ))));
        }
        Ok(reply.into_append_result(prev, last))
    }

    async fn vote(
        &mut self,
        rpc: VoteRequest<TypeConfig<S>>,
        _option: RPCOption,
    ) -> Result<VoteResponse<TypeConfig<S>>, RPCError<TypeConfig<S>>> {
        self.rpc(Rpc::Vote, &rpc).await
    }

    async fn full_snapshot(
        &mut self,
        vote: Vote,
        snapshot: Snapshot<S>,
        _cancel: impl Future<Output = ReplicationClosed> + openraft::OptionalSend + 'static,
        _option: RPCOption,
    ) -> Result<SnapshotResponse<TypeConfig<S>>, StreamingError<TypeConfig<S>>> {
        let view = snapshot.snapshot.view.ok_or_else(|| {
            StreamingError::Network(NetworkError::new(&TransportError(
                "snapshot has no data".into(),
            )))
        })?;
        let mut nonce = [0u8; 6];
        getrandom::fill(&mut nonce).expect("system randomness");
        // Unique per send: a retry must not trample a transfer still in flight.
        let at = snapshot.meta.last_log_id.map_or(0, |l| l.index);
        let path = self
            .dir
            .join(format!("send-{}-{at}-{}.snap", self.target, hex(&nonce)));
        let out = path.clone();
        // One read transaction, streamed to a file: bounded by disk, not memory.
        tokio::task::spawn_blocking(move || -> Result<(), std::io::Error> {
            std::fs::create_dir_all(out.parent().unwrap())?;
            let mut w = std::io::BufWriter::new(std::fs::File::create(&out)?);
            view.write_to(&mut w).map_err(std::io::Error::other)?;
            Ok(())
        })
        .await
        .map_err(|e| StreamingError::Network(NetworkError::new(&e)))?
        .map_err(|e| StreamingError::Network(NetworkError::new(&e)))?;
        let header = serde_json::to_vec(&SnapshotHeader {
            vote,
            meta: snapshot.meta,
        })
        .map_err(|e| StreamingError::Network(NetworkError::new(&e)))?;
        let reply = self
            .transport
            .snapshot(self.target, &self.addr, header, path.clone())
            .await;
        let _ = std::fs::remove_file(&path);
        let reply = reply.map_err(|e| StreamingError::Unreachable(Unreachable::new(&e)))?;
        let reply: Reply<SnapshotResponse<TypeConfig<S>>> = serde_json::from_slice(&reply)
            .map_err(|e| StreamingError::Network(NetworkError::new(&e)))?;
        reply.map_err(|e| {
            StreamingError::Unreachable(Unreachable::from_string(remote(self.target, e)))
        })
    }
}

/// The receiving side: what a peer's request is handed to.
pub struct RaftService<S: Schema> {
    pub raft: Raft<S>,
    pub dir: PathBuf,
}

impl<S: Schema> RaftService<S> {
    pub async fn handle(&self, rpc: Rpc, body: &[u8]) -> Result<Vec<u8>, TransportError> {
        let err = |e: serde_json::Error| TransportError(e.to_string());
        match rpc {
            Rpc::Append => {
                let req: AppendEntriesRequest<TypeConfig<S>> =
                    serde_json::from_slice(body).map_err(err)?;
                // Answered in openraft 0.9's layout, which members of
                // either version read.
                let reply = self
                    .raft
                    .append_entries(req)
                    .await
                    .map(AppendEntriesResponse::<TypeConfig<S>>::from);
                serde_json::to_vec(&reply).map_err(err)
            }
            Rpc::Vote => {
                let req: VoteRequest<TypeConfig<S>> = serde_json::from_slice(body).map_err(err)?;
                serde_json::to_vec(&self.raft.vote(req).await).map_err(err)
            }
        }
    }

    /// `data` is the received snapshot file; it is consumed.
    pub async fn handle_snapshot(
        &self,
        header: &[u8],
        data: PathBuf,
    ) -> Result<Vec<u8>, TransportError> {
        let err = |e: serde_json::Error| TransportError(e.to_string());
        let h: SnapshotHeader = serde_json::from_slice(header).map_err(err)?;
        let snapshot = Snapshot::<S> {
            meta: h.meta,
            snapshot: SnapshotHandle {
                view: None,
                file: Some(data),
            },
        };
        let res = self.raft.install_full_snapshot(h.vote, snapshot).await;
        serde_json::to_vec(&res).map_err(err)
    }
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
