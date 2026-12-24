use crate::core::session::WorkspaceId;
use crate::daemon::protocol::{DaemonMsg, WorkspaceOp, WorkspaceRequest};

use super::SshManager;
use super::sftp::{SftpManager, SftpTarget};

pub fn job_key(workspace: WorkspaceId) -> u64 {
    workspace.element_key() | (1 << 63)
}

pub fn handle(req: &WorkspaceRequest) -> DaemonMsg {
    let mgr = SshManager::global();
    let Some(conn) = mgr.existing_connection(&req.spec) else {
        return DaemonMsg::Error(format!(
            "workspace is not connected to {}@{}:{} — reconnect the window and try again",
            req.spec.user, req.spec.host, req.spec.port
        ));
    };
    let ws = req.workspace;
    let view = req.view_pane;
    let sftp = SftpTarget::new(&conn, &req.spec);

    match &req.op {
        WorkspaceOp::EnsureLoopback {
            remote_host,
            remote_port,
        } => match mgr.ensure_workspace_loopback(ws, conn, remote_host, *remote_port) {
            Ok(forward) => DaemonMsg::LoopbackForward(forward),
            Err(e) => DaemonMsg::Error(format!("forward failed: {e}")),
        },
        WorkspaceOp::AddForward { rule } => {
            DaemonMsg::ForwardList(mgr.add_workspace_forward(ws, view, conn, rule))
        }
        WorkspaceOp::RemoveForward { forward_id } => {
            DaemonMsg::ForwardList(mgr.remove_workspace_forward(ws, view, *forward_id))
        }
        WorkspaceOp::SetForwardEnabled {
            forward_id,
            enabled,
        } => match mgr.set_workspace_forward_enabled(ws, view, conn, *forward_id, *enabled) {
            Ok(list) => DaemonMsg::ForwardList(list),
            Err(e) => DaemonMsg::Error(e),
        },
        WorkspaceOp::ListForwards => DaemonMsg::ForwardList(mgr.list_workspace_forwards(ws, view)),
        WorkspaceOp::TeardownForwards => {
            mgr.teardown_workspace_forwards(ws);
            DaemonMsg::ForwardList(mgr.list_workspace_forwards(ws, view))
        }
        WorkspaceOp::SftpList { path } => match SftpManager::global().list(sftp, path) {
            Ok(entries) => DaemonMsg::SftpEntries(entries),
            Err(e) => DaemonMsg::Error(e),
        },
        WorkspaceOp::SftpOp { op } => DaemonMsg::SftpOpResult(SftpManager::global().op(sftp, op)),
        WorkspaceOp::SftpTransferStart { spec } => {
            let mut spec = spec.clone();
            spec.pane_id = job_key(ws);
            match SftpManager::global().start_transfer(sftp, spec) {
                Ok(job_id) => DaemonMsg::SftpTransferStarted { job_id },
                Err(e) => DaemonMsg::Error(e),
            }
        }
        WorkspaceOp::SftpTransferList => {
            DaemonMsg::SftpTransferProgress(SftpManager::global().list_jobs(job_key(ws)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{Exec, FakeSshd};
    use super::*;
    use crate::daemon::protocol::{SftpOp, SftpOpResult};

    #[test]
    fn paste_can_stage_files_when_the_first_connection_has_no_sessions_left() {
        let mgr = SshManager::global();
        let (sshd, _pane) = mgr.handle().block_on(async {
            let sshd = FakeSshd::connect(Exec::Hangs, Some(1)).await;
            let pane = sshd.conn.open_session_channel().await.unwrap();
            let slot = mgr
                .conns
                .lock()
                .unwrap()
                .entry(sshd.conn.key().clone())
                .or_default()
                .clone();
            slot.lock().await.add(&sshd.conn);
            (sshd, pane)
        });
        for path in ["paste-1", "paste-2"] {
            let req = WorkspaceRequest {
                workspace: WorkspaceId::new(),
                spec: Box::new(sshd.spec.clone()),
                view_pane: 3,
                op: WorkspaceOp::SftpOp {
                    op: SftpOp::Mkdir { path: path.into() },
                },
            };
            let reply = handle(&req);
            assert!(
                matches!(reply, DaemonMsg::SftpOpResult(SftpOpResult::Done)),
                "{reply:?}"
            );
        }
        assert_eq!(sshd.refused(), 1, "the second paste reuses SFTP");
        assert_eq!(sshd.second_opened(), 1);
        assert!(sshd.conn.is_alive());
        assert_eq!(sshd.closed(), 0);
    }

    #[test]
    fn job_key_is_stable_distinct_and_out_of_pane_range() {
        let a = WorkspaceId::new();
        let b = WorkspaceId::new();
        assert_eq!(job_key(a), job_key(a), "stable across calls");
        assert_ne!(job_key(a), job_key(b));
        assert!(job_key(a) >= 1 << 63);
        assert!(job_key(b) >= 1 << 63);
    }

    #[test]
    fn request_without_a_live_connection_is_refused_by_name() {
        let spec: crate::daemon::protocol::NativeSshSpec = serde_json::from_str(
            r#"{"host":"nowhere.invalid","port":2222,"user":"someone","auth_mode":"auto"}"#,
        )
        .unwrap();
        let req = WorkspaceRequest {
            workspace: WorkspaceId::new(),
            spec: Box::new(spec),
            view_pane: 3,
            op: WorkspaceOp::ListForwards,
        };
        match handle(&req) {
            DaemonMsg::Error(e) => {
                assert!(e.contains("someone@nowhere.invalid:2222"), "got: {e}");
                assert!(e.contains("not connected"), "got: {e}");
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
    }
}
