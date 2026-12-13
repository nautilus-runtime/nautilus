//! The guest owns the live transaction. Status replays committed changes after
//! a lost reply, a host database error or restart of the daemon.
use super::{
    observe, ContainerManager, ContainerState, ContainerStatus, Error, Operation, Result, VmBackend,
};
use crate::core::state::PodStatus;
use crate::proto::runtime::v1::LinuxContainerResources;
use crate::sandbox::ResourceLimits;
use crate::vm::workload::ResizeLimits;
use std::io::ErrorKind;

impl From<ResizeLimits> for ResourceLimits {
    fn from(r: ResizeLimits) -> Self {
        Self {
            cpu_period: r.cpu_period,
            cpu_quota: r.cpu_quota,
            cpu_shares: r.cpu_shares,
            memory_limit_in_bytes: r.memory_limit_in_bytes,
            ..Default::default()
        }
    }
}

pub(super) fn observe_limits(
    state: &mut ContainerState,
    limits: Option<ResizeLimits>,
) -> Result<bool> {
    let Some(limits) = limits.filter(|r| *r != ResizeLimits::default()) else {
        return Ok(false);
    };
    let old = state.resources.clone().unwrap_or_default();
    let next = old.with_resize(&limits.into())?;
    if next == old {
        return Ok(false);
    }
    state.resources = Some(next);
    Ok(true)
}

impl ContainerManager {
    // The CRI caller holds the Pod guard. The per-container guard also excludes
    // background status/log reconciliation until this observation is published.
    pub(crate) async fn resize_guest_container(
        &self,
        id: &str,
        linux: LinuxContainerResources,
    ) -> Result<()> {
        let _guard = self.vm_operations.lock(id).await;
        let mut state = self
            .state_manager
            .get_container_state(id)
            .await?
            .ok_or_else(|| Error::Container("VM container not found".into()))?;
        if state
            .vm
            .as_ref()
            .is_none_or(|v| v.preparing || v.logs_complete)
        {
            return Err(Error::Precondition("VM container is not running".into()));
        }
        let pod = self
            .state_manager
            .get_pod_state(&state.pod_id)
            .await?
            .ok_or_else(|| Error::Pod("VM Pod not found".into()))?;
        if pod.status != PodStatus::Running || pod.vm_attempt.is_none() {
            return Err(Error::Precondition("VM Pod is not running".into()));
        }
        let boot = pod
            .vm_attempt
            .as_ref()
            .and_then(|attempt| attempt.boot_resources.as_ref())
            .ok_or_else(|| Error::Experimental("VM Pod has no recorded boot capacity".into()))?;
        let backend = VmBackend::new(self._config.clone(), &state.pod_id);
        let current = backend.call(id, Operation::Status).await?;
        if current.limits.is_none() {
            return Err(Error::Experimental(
                "guest agent does not support live resize".into(),
            ));
        }
        if observe(&mut state, current)? {
            self.save_guest(&state).await?;
        }
        if state.status != ContainerStatus::Running {
            return Err(Error::Precondition("VM container is not running".into()));
        }
        let old = state.resources.clone().unwrap_or_default();
        if linux
            .unified
            .iter()
            .any(|(k, v)| old.guest_unified.get(k) != Some(v))
            || linux
                .hugepage_limits
                .iter()
                .any(|p| !old.guest_no_hugepages.contains(&p.page_size))
            || (linux.oom_score_adj != 0 && linux.oom_score_adj != i64::from(old.oom_score_adj))
        {
            return Err(Error::Experimental(
                "cannot change guest unified, hugepage or OOM settings".into(),
            ));
        }
        let limits = ResizeLimits {
            cpu_period: linux.cpu_period,
            cpu_quota: linux.cpu_quota,
            cpu_shares: linux.cpu_shares,
            memory_limit_in_bytes: linux.memory_limit_in_bytes,
        };
        let next = old.with_resize(&limits.into())?;
        boot.check_vm_capacity(
            if limits.cpu_quota != 0 || limits.cpu_period != 0 {
                next.cpu_quota
            } else {
                0
            },
            next.cpu_period,
            limits.memory_limit_in_bytes,
        )?;
        let reply = backend
            .call(id, Operation::Resize { limits })
            .await
            .map_err(|e| match e {
                Error::Io(e) if e.kind() == ErrorKind::AlreadyExists => {
                    Error::Precondition(e.to_string())
                }
                other => other,
            })?;
        if reply.limits.is_none() {
            return Err(Error::Runtime("guest omitted resize result".into()));
        }
        observe(&mut state, reply)?;
        if state.resources.clone().unwrap_or_default() != next {
            return Err(Error::Runtime(
                "guest reported unexpected resize result".into(),
            ));
        }
        // Once the guest has committed, a failed host mirror write cannot
        // safely undo a memory increase. Status will replay the same limits.
        if let Err(error) = self.save_guest(&state).await {
            tracing::warn!(container_id = id, %error, "guest resize committed, status sync pending");
        }
        Ok(())
    }
}
