use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use raft_core::{
    AppendResp, Index, InstallSnapshotReq, InstallSnapshotResp, NodeId, RaftMsg, Term, VoteResp,
};

use super::wire::{
    AppendEnvelope, CapableSnapEnvelope, CapableSnapshotResp, SnapEnvelope, TimeoutNowEnvelope,
    VoteEnvelope,
};
use crate::application::{take_reply, Shared, StorageFailed};

pub(crate) async fn request_vote(
    State(s): State<Arc<Shared>>,
    Json(env): Json<VoteEnvelope>,
) -> axum::response::Response {
    if env.group_id != s.group_id.as_str() {
        return (StatusCode::BAD_REQUEST, "group id mismatch").into_response();
    }
    let mut n = s.node.lock().await;
    n.handle(env.from, RaftMsg::Vote(env.req));
    if s.persist_in_async(&n).is_err() {
        return Json(VoteResp {
            term: Term::new(0),
            granted: false,
            pre_vote: false,
        })
        .into_response();
    }
    let resp = match take_reply(&mut n, env.from) {
        Some(RaftMsg::VoteResp(r)) => r,
        _ => VoteResp {
            term: Term::new(0),
            granted: false,
            pre_vote: false,
        },
    };
    tracing::info!(
        target: "raft_runtime::election",
        node = s.id.get(),
        group = s.group_id.as_str(),
        candidate = env.from.get(),
        term = resp.term.get(),
        granted = resp.granted,
        "raft: vote answered"
    );
    Json(resp).into_response()
}

impl Shared {
    pub(crate) async fn step_append_entries(
        self: &Arc<Self>,
        from: NodeId,
        req: raft_core::AppendReq,
    ) -> AppendResp {
        let mut n = self.node.lock().await;
        n.handle(from, RaftMsg::Append(req));
        if self.persist_in_async(&n).is_err() {
            return AppendResp {
                term: Term::new(0),
                success: false,
                match_index: Index::new(0),
                read_round: 0,
            };
        }
        self.apply_ready(&mut n);
        match take_reply(&mut n, from) {
            Some(RaftMsg::AppendResp(r)) => r,
            _ => AppendResp {
                term: Term::new(0),
                success: false,
                match_index: Index::new(0),
                read_round: 0,
            },
        }
    }
}

pub(crate) async fn append_entries(
    State(s): State<Arc<Shared>>,
    Json(env): Json<AppendEnvelope>,
) -> axum::response::Response {
    if env.group_id != s.group_id.as_str() {
        return (StatusCode::BAD_REQUEST, "group id mismatch").into_response();
    }
    Json(s.step_append_entries(env.from, env.req).await).into_response()
}

pub(crate) async fn install_snapshot(
    State(s): State<Arc<Shared>>,
    Json(env): Json<SnapEnvelope>,
) -> axum::response::Response {
    if env.group_id != s.group_id.as_str() {
        return (StatusCode::BAD_REQUEST, "group id mismatch").into_response();
    }
    Json(install_snapshot_response(&s, env.from, env.req).await).into_response()
}

pub(crate) async fn install_snapshot_capable(
    State(s): State<Arc<Shared>>,
    Json(env): Json<CapableSnapEnvelope>,
) -> axum::response::Response {
    if env.group_id != s.group_id.as_str() {
        return (StatusCode::BAD_REQUEST, "group id mismatch").into_response();
    }
    if env.snapshot_nonce == 0
        || s.sm.snapshot_capability() != Some(env.snapshot_capability.as_str())
    {
        return (
            StatusCode::CONFLICT,
            "snapshot capability is not supported by this voter",
        )
            .into_response();
    }
    let response = install_snapshot_response(&s, env.from, env.req).await;
    Json(CapableSnapshotResp {
        term: response.term.get(),
        accepted: response.accepted,
        snapshot_index: response.snapshot_index.get(),
        snapshot_capability: env.snapshot_capability,
        snapshot_nonce: env.snapshot_nonce,
    })
    .into_response()
}

async fn install_snapshot_response(
    s: &Arc<Shared>,
    from: NodeId,
    req: InstallSnapshotReq,
) -> InstallSnapshotResp {
    let serial = Arc::clone(&s.snapshot_install).lock_owned().await;
    let shared = Arc::clone(s);
    match tokio::task::spawn_blocking(move || {
        let _serial = serial;
        shared.install_snapshot_serial(from, req)
    })
    .await
    {
        Ok(response) => response,
        Err(error) => {
            tracing::error!(%error, "raft: snapshot install worker failed");
            *s.latched_failure.lock().unwrap() = Some(StorageFailed {
                node_id: s.id,
                operation: "state-machine-restore-panic",
                path: s.store_path.clone(),
                kind: std::io::ErrorKind::InvalidData,
            });
            InstallSnapshotResp {
                term: Term::new(0),
                accepted: false,
                snapshot_index: Index::new(0),
            }
        }
    }
}

pub(crate) async fn timeout_now(
    State(s): State<Arc<Shared>>,
    Json(env): Json<TimeoutNowEnvelope>,
) -> axum::response::Response {
    if env.group_id != s.group_id.as_str() {
        return (StatusCode::BAD_REQUEST, "group id mismatch").into_response();
    }
    let mut n = s.node.lock().await;
    n.handle(env.from, RaftMsg::TimeoutNow(env.req));
    if s.persist_in_async(&n).is_err() {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    }
    StatusCode::OK.into_response()
}
