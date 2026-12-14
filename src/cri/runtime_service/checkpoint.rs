//! Deadline and lifecycle ownership for Pod checkpoint and restore.
use super::*;
use crate::sandbox::runc_backend::{checkpoint::pod, RuncBackend};
use std::path::PathBuf;
use tokio::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

fn budget<T>(req: &Request<T>) -> Option<Instant> {
    let timeout = crate::cri::image_service::grpc_timeout(req.metadata())?;
    // Leave time for cancellation and thaw before the transport cuts off.
    let margin = (timeout / 10).min(Duration::from_millis(500));
    Instant::now().checked_add(timeout - margin)
}

struct Deadline {
    end: Instant,
    cancel: CancellationToken,
    timer: tokio::task::JoinHandle<()>,
}
impl Deadline {
    fn new(end: Instant) -> Self {
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let timer = tokio::spawn(async move {
            tokio::time::sleep_until(end).await;
            token.cancel();
        });
        Self { end, cancel, timer }
    }
    fn expired(&self) -> bool {
        self.cancel.is_cancelled() || Instant::now() >= self.end
    }
}
impl Drop for Deadline {
    fn drop(&mut self) {
        self.timer.abort();
        self.cancel.cancel();
    }
}

fn expired() -> Status {
    Status::deadline_exceeded("Pod checkpoint or restore deadline exceeded")
}

fn isolated(config: &PodSandboxConfig) -> bool {
    config.windows.is_none()
        && config.linux.as_ref().is_none_or(|linux| {
            linux.sysctls.is_empty()
                && linux.security_context.as_ref().is_none_or(|sc| {
                    !sc.privileged
                        && sc.namespace_options.as_ref().is_none_or(|ns| {
                            ns.userns_options.as_ref().is_none_or(|u| {
                                u.mode == NamespaceMode::Node as i32
                                    && u.uids.is_empty()
                                    && u.gids.is_empty()
                            }) && ns.network == NamespaceMode::Pod as i32
                                && matches!(
                                    NamespaceMode::try_from(ns.ipc),
                                    Ok(NamespaceMode::Pod | NamespaceMode::Container)
                                )
                                && matches!(
                                    NamespaceMode::try_from(ns.pid),
                                    Ok(NamespaceMode::Container | NamespaceMode::Pod)
                                )
                        })
                })
        })
}

impl NautilusRuntimeService {
    pub(super) async fn capture_pod(
        &self,
        request: Request<CheckpointPodRequest>,
    ) -> Result<Response<CheckpointPodResponse>, Status> {
        let end = budget(&request)
            .ok_or_else(|| Status::invalid_argument("CheckpointPod requires a deadline"))?;
        let req = request.into_inner();
        if req.pod_sandbox_id.is_empty()
            || !req.options.is_empty()
            || req.container_ids.is_empty()
            || req.container_ids.iter().any(String::is_empty)
            || req.container_ids.iter().collect::<HashSet<_>>().len() != req.container_ids.len()
        {
            return Err(Status::invalid_argument(
                "expected a Pod ID, distinct container IDs and no options",
            ));
        }
        let guard =
            tokio::time::timeout_at(end, self.pod_manager.operation_guard(&req.pod_sandbox_id))
                .await
                .map_err(|_| expired())?;
        let sandbox = self
            .pod_manager
            .get_pod_state(&req.pod_sandbox_id)
            .await?
            .ok_or_else(|| Status::not_found("Pod not found"))?;
        if sandbox.status != PodStatus::Running
            || sandbox.runtime_handler != "runc"
            || sandbox.userns.is_some()
            || sandbox.privileged
            || sandbox.host_network
            || sandbox.host_pid
            || sandbox.host_ipc
        {
            return Err(Status::failed_precondition(
                "checkpoint requires a running isolated native Pod",
            ));
        }
        let mut selected = Vec::new();
        let mut names = HashSet::new();
        for id in req.container_ids {
            let c = self
                .container_manager
                .get_container_state(&id)
                .await?
                .ok_or_else(|| Status::not_found("container not found"))?;
            if c.pod_id != sandbox.id
                || c.status != ContainerStatus::Running
                || c.name.is_empty()
                || !names.insert(c.name.clone())
            {
                return Err(Status::failed_precondition(
                    "expected uniquely named running members of this Pod",
                ));
            }
            selected.push(c);
        }
        let shared =
            |c: &crate::core::ContainerState| !c.security.as_ref().is_some_and(|s| s.private_ipc);
        let shared_pod = (sandbox.ipc == crate::core::state::NativeIpc::Pod
            && selected.iter().any(shared))
        .then_some(sandbox.id);
        if let Some(id) = &shared_pod {
            let members = self.container_manager.list_containers_in_pod(id).await?;
            if members.iter().any(|c| {
                c.status == ContainerStatus::Running
                    && shared(c)
                    && !selected.iter().any(|member| member.id == c.id)
            }) {
                return Err(Status::failed_precondition(
                    "checkpoint requires all running Pod IPC members",
                ));
            }
        }
        let backend = RuncBackend::new(self._config.clone());
        let deadline = Deadline::new(end);
        let token = deadline.cancel.clone();
        let output = PathBuf::from(req.output_path);
        let target = output.clone();
        let staged = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            backend.capture_group(selected, shared_pod.as_deref(), &target, &token)
        })
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
        if deadline.expired() {
            return Err(expired());
        }
        pod::publish(staged?, &output)?;
        Ok(Response::new(CheckpointPodResponse {}))
    }

    pub(super) async fn prepare_restore(
        &self,
        request: Request<RestorePodRequest>,
    ) -> Result<Response<RestorePodResponse>, Status> {
        let end = budget(&request)
            .ok_or_else(|| Status::invalid_argument("RestorePod requires a deadline"))?;
        let req = request.into_inner();
        if self.sandbox_registry.canonical(&req.runtime_handler) != "runc"
            || !req.options.is_empty()
            || !req.config.as_ref().is_some_and(isolated)
            || req.container_configs.is_empty()
        {
            return Err(Status::invalid_argument(
                "expected native Pod and container configurations without options",
            ));
        }
        let deadline = Deadline::new(end);
        let cancel = deadline.cancel.clone();
        let backend = RuncBackend::new(self._config.clone());
        let worker = backend.clone();
        let path = PathBuf::from(req.checkpoint_path);
        let set = tokio::task::spawn_blocking(move || worker.read_checkpoint(&path, &cancel))
            .await
            .map_err(|e| Status::internal(e.to_string()))?;
        if deadline.expired() {
            return Err(expired());
        }
        let set = Arc::new(set?);
        let mut names: HashSet<_> = set.names().collect();
        if req.container_configs.len() != names.len() {
            return Err(Status::invalid_argument("wrong container count"));
        }
        for c in &req.container_configs {
            if !c
                .metadata
                .as_ref()
                .is_some_and(|m| names.remove(m.name.as_str()))
                || !c.mounts.is_empty()
                || !c.devices.is_empty()
                || !c.cdi_devices.is_empty()
                || c.windows.is_some()
                || c.stdin
                || c.tty
                || c.linux
                    .as_ref()
                    .and_then(|l| l.security_context.as_ref())
                    .is_some_and(|sc| sc.privileged)
            {
                return Err(Status::invalid_argument(
                    "invalid restored container name, devices, mounts or privileges",
                ));
            }
        }
        // The worker outlives a disconnected caller. Hold one Pod guard across all
        // creates, installing files and rollback, so no Start can race staging.
        let service = self.clone();
        let cancel = deadline.cancel.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            if cancel.is_cancelled() || tx.is_closed() {
                return;
            }
            let sandbox = service
                .run_sandbox(
                    RunPodSandboxRequest {
                        config: req.config.clone(),
                        runtime_handler: req.runtime_handler,
                    },
                    false,
                )
                .await;
            let id = match sandbox {
                Ok(r) => r.into_inner().pod_sandbox_id,
                Err(e) => {
                    let _ = tx.send(Err(e));
                    return;
                }
            };
            let guard = Arc::new(service.pod_manager.operation_guard(&id).await);
            let result = async {
                let mut restored = Vec::new();
                for config in req.container_configs {
                    if cancel.is_cancelled() {
                        return Err(expired());
                    }
                    let name = config.metadata.as_ref().unwrap().name.clone();
                    let cid = service
                        .create_locked(
                            CreateContainerRequest {
                                pod_sandbox_id: id.clone(),
                                config: Some(config),
                                sandbox_config: req.config.clone(),
                            },
                            guard.clone(),
                        )
                        .await?;
                    let state = service
                        .container_manager
                        .get_container_state(&cid)
                        .await?
                        .ok_or_else(|| Status::internal("missing restored container record"))?;
                    let (set, backend, token) = (set.clone(), backend.clone(), cancel.clone());
                    tokio::task::spawn_blocking(move || set.install(&backend, &state, &token))
                        .await
                        .map_err(|e| Status::internal(e.to_string()))??;
                    restored.push(RestoredContainer {
                        name,
                        container_id: cid,
                    });
                }
                Ok(RestorePodResponse {
                    pod_sandbox_id: id.clone(),
                    restored_containers: restored,
                })
            }
            .await;
            let error = match result {
                Ok(value) if !cancel.is_cancelled() && Instant::now() < end => {
                    if tx.send(Ok(value)).is_ok() {
                        return;
                    }
                    None
                }
                other => Some((tx, other.err().unwrap_or_else(expired))),
            };
            let cleanup = async {
                service.stop_sandbox(&id).await?;
                service.pod_manager.remove_pod_locked(&id).await
            }
            .await;
            if let Err(ref e) = cleanup {
                tracing::error!(%id,%e,"restore rollback failed");
            }
            if let Some((tx, status)) = error {
                let _ = tx.send(Err(cleanup.err().map(Status::from).unwrap_or(status)));
            }
            drop(guard);
        });
        let result = rx
            .await
            .map_err(|_| Status::internal("restore worker stopped"))?;
        match result {
            Err(_) if deadline.expired() => Err(expired()),
            _ => result.map(Response::new),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_rejects_host_namespaces_and_privileged_sandboxes() {
        let mut config = PodSandboxConfig::default();
        assert!(isolated(&config));
        for ns in [
            NamespaceOption {
                network: 2,
                ..Default::default()
            },
            NamespaceOption {
                pid: 2,
                ..Default::default()
            },
            NamespaceOption {
                ipc: 2,
                ..Default::default()
            },
        ] {
            config.linux = Some(LinuxPodSandboxConfig {
                security_context: Some(LinuxSandboxSecurityContext {
                    namespace_options: Some(ns),
                    ..Default::default()
                }),
                ..Default::default()
            });
            assert!(!isolated(&config));
        }
        config.linux = Some(LinuxPodSandboxConfig {
            security_context: Some(LinuxSandboxSecurityContext {
                privileged: true,
                ..Default::default()
            }),
            ..Default::default()
        });
        assert!(!isolated(&config));
    }

    #[tokio::test]
    async fn dropping_deadline_signals_background_work() {
        let mut request = Request::new(());
        assert!(budget(&request).is_none());
        request
            .metadata_mut()
            .insert("grpc-timeout", "999999999S".parse().unwrap());
        assert!(budget(&request).is_none());
        request
            .metadata_mut()
            .insert("grpc-timeout", "10S".parse().unwrap());
        let guard = Deadline::new(budget(&request).unwrap());
        let token = guard.cancel.clone();
        assert!(!guard.expired());
        drop(guard);
        assert!(token.is_cancelled());
    }
}
