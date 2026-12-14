//! An opt-in standalone profile. The CRI socket remains an administrator
//! interface; an untrusted workload never gets a handle to it.
use super::NautilusRuntimeService;
use crate::core::state::PodState;
use crate::cri::{AGENT_ANNOTATION, AUTO_REMOVE_ANNOTATION};
use crate::proto::runtime::v1::*;
use crate::Error;
use chrono::{DateTime, Utc};
use std::path::Path;
use std::time::Duration;
use tokio_util::sync::CancellationToken;

fn denied(reason: &'static str) -> Error {
    tracing::warn!(reason, "agent_session denied");
    Error::Security(format!("agent policy: {reason}"))
}

impl NautilusRuntimeService {
    pub(super) fn agent_deadline(
        &self,
        config: &PodSandboxConfig,
        standalone: bool,
        handler: &str,
    ) -> Result<Option<DateTime<Utc>>, Error> {
        let Some(value) = config.annotations.get(AGENT_ANNOTATION) else {
            return Ok(None);
        };
        let policy = self
            ._config
            .agent
            .as_ref()
            .ok_or_else(|| denied("disabled"))?;
        if value != "true"
            || !standalone
            || handler != "runc"
            || config.linux.is_some()
            || config.windows.is_some()
            || !config.port_mappings.is_empty()
            || !config.log_directory.is_empty()
            || config.dns_config.is_some()
            || !config.hostname.is_empty()
            || !config.labels.keys().all(|k| k == "nautilus.ctl")
            || config
                .annotations
                .get(AUTO_REMOVE_ANNOTATION)
                .map(String::as_str)
                != Some("true")
        {
            return Err(denied("expected an isolated standalone native sandbox"));
        }
        Ok(Some(
            Utc::now() + chrono::Duration::seconds(policy.timeout_secs),
        ))
    }

    pub(super) async fn check_agent_image(&self, pod: &PodState, image: &str) -> Result<(), Error> {
        let Some(end) = pod.agent_expires_at else {
            return Ok(());
        };
        if Utc::now() >= end
            || pod.network_namespace.is_none()
            || pod.host_network
            || pod.host_ipc
            || pod.host_pid
        {
            return Err(denied("expired or missing isolated namespace"));
        }
        let policy = self
            ._config
            .agent
            .as_ref()
            .ok_or_else(|| denied("disabled"))?;
        if !policy.allowed_images.iter().any(|p| p == image) {
            return Err(denied("image is not pinned and allowed"));
        }
        let (_, digest) = image
            .rsplit_once('@')
            .ok_or_else(|| denied("missing image digest"))?;
        crate::storage::pull::signature::admit(&self._config, image, digest)
            .await
            .map_err(|_| denied("image signature rejected"))
    }

    pub(super) async fn constrain_agent(
        &self,
        pod: &PodState,
        config: &mut ContainerConfig,
    ) -> Result<(), Error> {
        if pod.agent_expires_at.is_none() {
            if config.annotations.contains_key(AGENT_ANNOTATION) {
                return Err(denied("agent sandbox required"));
            }
            return Ok(());
        }
        if !self
            .container_manager
            .list_containers_in_pod(&pod.id)
            .await?
            .is_empty()
            || config.mounts.len() != 1
            || !Path::new(&config.mounts[0].host_path)
                .starts_with(self._config.storage.workspace_root())
            || config.mounts[0].container_path != "/workspace"
            || !config.devices.is_empty()
            || !config.cdi_devices.is_empty()
            || config.windows.is_some()
            || !config.log_path.is_empty()
            || config.tty
            || config.stdin
            || config
                .labels
                .contains_key(crate::network::publish::PUBLISH_LABEL)
            || config
                .annotations
                .get(AUTO_REMOVE_ANNOTATION)
                .map(String::as_str)
                != Some("true")
        {
            return Err(denied(
                "one detached container with one managed workspace required",
            ));
        }
        let image = config
            .image
            .as_ref()
            .ok_or_else(|| denied("missing image"))?;
        self.check_agent_image(pod, &image.image).await?;
        let policy = self
            ._config
            .agent
            .as_ref()
            .ok_or_else(|| denied("disabled"))?;
        let linux = config.linux.get_or_insert_default();
        if linux.security_context.is_some()
            || linux
                .resources
                .as_ref()
                .is_some_and(|r| r != &LinuxContainerResources::default())
        {
            return Err(denied("resource and security overrides are disabled"));
        }
        linux.resources = Some(LinuxContainerResources {
            cpu_period: 100_000,
            cpu_quota: policy.cpu_millis * 100,
            memory_limit_in_bytes: policy.memory_bytes,
            ..Default::default()
        });
        linux.security_context = Some(LinuxContainerSecurityContext {
            namespace_options: Some(NamespaceOption {
                pid: NamespaceMode::Container as i32,
                ..Default::default()
            }),
            no_new_privs: true,
            readonly_rootfs: true,
            capabilities: Some(Capability {
                drop_capabilities: vec!["ALL".into()],
                ..Default::default()
            }),
            ..Default::default()
        });
        tracing::info!(pod_id=%pod.id,cpu_millis=policy.cpu_millis,memory_bytes=policy.memory_bytes,"agent_session admitted");
        Ok(())
    }

    pub(super) async fn reject_agent_resize(&self, pod_id: &str) -> Result<(), Error> {
        if self
            .pod_manager
            .get_pod_state(pod_id)
            .await?
            .is_some_and(|p| p.agent_expires_at.is_some())
        {
            return Err(denied("session limits are fixed"));
        }
        Ok(())
    }

    pub(super) fn forget_agent(&self, id: &str) {
        if let Some(token) = self.agent_timers.lock().unwrap().remove(id) {
            token.cancel();
            tracing::info!(pod_id = id, "agent_session removed");
        }
    }

    pub(super) fn watch_agent(&self, id: String, end: DateTime<Utc>) {
        let token = CancellationToken::new();
        if let Some(old) = self
            .agent_timers
            .lock()
            .unwrap()
            .insert(id.clone(), token.clone())
        {
            old.cancel();
        }
        let runtime = self.clone();
        let remaining = (end - Utc::now()).to_std().unwrap_or_default();
        tokio::spawn(async move {
            tokio::select! {
                _=token.cancelled()=>return,
                _=tokio::time::sleep(remaining)=>{}
            }
            loop {
                let guard = runtime.pod_manager.operation_guard(&id).await;
                if token.is_cancelled() {
                    return;
                }
                let attempt: crate::Result<()> = async {
                    if let Some(pod) = runtime.pod_manager.get_pod_state(&id).await? {
                        if pod.agent_expires_at == Some(end) {
                            tracing::info!(pod_id=%id,"agent_session expired");
                            runtime.stop_sandbox(&id).await?;
                            runtime.pod_manager.remove_pod_locked(&id).await?;
                        }
                    }
                    Ok(())
                }
                .await;
                if attempt.is_ok() {
                    runtime.forget_agent(&id);
                    return;
                }
                drop(guard);
                tracing::warn!(pod_id=%id,"agent_session cleanup retry");
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    pub async fn recover_agent_timers(&self) -> crate::Result<()> {
        for pod in self.pod_manager.list_pods().await? {
            if let Some(end) = pod.agent_expires_at {
                self.watch_agent(pod.id, end);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[tokio::test]
    async fn require_admin_policy_standalone_and_a_managed_mount() {
        let tmp = tempfile::tempdir().unwrap();
        let state = Arc::new(crate::StateManager::new(tmp.path()).unwrap());
        let mut sandbox = PodSandboxConfig::default();
        let mut config = crate::Config::default();
        let disabled = NautilusRuntimeService::new(Arc::new(config.clone()), state.clone());
        assert!(disabled
            .agent_deadline(&sandbox, false, "runc")
            .unwrap()
            .is_none());
        for key in [AUTO_REMOVE_ANNOTATION, AGENT_ANNOTATION] {
            sandbox.annotations.insert(key.into(), "true".into());
        }
        assert!(disabled.agent_deadline(&sandbox, true, "runc").is_err());
        config.agent = Some(crate::core::config::AgentConfig {
            allowed_images: vec!["example.org/test:latest".into()],
            cpu_millis: 500,
            memory_bytes: 64 << 20,
            timeout_secs: 60,
        });
        assert_eq!(config.validate_detailed().unwrap_err().0, "agent");
        let runtime = NautilusRuntimeService::new(Arc::new(config), state);
        assert!(runtime.agent_deadline(&sandbox, false, "runc").is_err());
        assert!(runtime.agent_deadline(&sandbox, true, "vm").is_err());
        let end = runtime
            .agent_deadline(&sandbox, true, "runc")
            .unwrap()
            .unwrap();
        sandbox.linux = Some(LinuxPodSandboxConfig::default());
        assert!(runtime.agent_deadline(&sandbox, true, "runc").is_err());
        let pod = PodState {
            agent_expires_at: Some(end),
            id: "test".into(),
            ..Default::default()
        };
        let mut container = ContainerConfig {
            annotations: sandbox.annotations,
            mounts: vec![Mount {
                host_path: "/tmp/unmanaged".into(),
                container_path: "/workspace".into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let err = runtime
            .constrain_agent(&pod, &mut container)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("managed workspace"));
    }
}
