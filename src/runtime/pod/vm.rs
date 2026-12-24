//! CRI lifecycle of a Pod VM. The caller holds the Pod operation
//! lock. Old owner-only experiments have no VmPodAttempt and stay NOTREADY.
use super::*;
use crate::vm::workload::{Operation, ResizeLimits};

pub(crate) const POD_BUDGET: &str = "nautilus.io/vm-pod-limits";
use crate::core::state::VmPodAttempt;
use crate::network::PodNet;
use crate::proto::runtime::v1::DnsConfig;
use crate::vm::{owner::PodVmStore, resources::VmResources};

impl PodResources {
    /// Check one workload or a kubelet notification against the original
    /// allocation. Overhead belongs to the VMM, not the guest workload.
    pub(crate) fn check_vm_capacity(&self, quota: i64, period: i64, memory: i64) -> Result<()> {
        if quota < -1
            || (1..1_000).contains(&quota)
            || (period != 0 && !(1_000..=1_000_000).contains(&period))
            || memory < -1
        {
            return Err(Error::Config(
                "invalid VM quota, period or memory limit".into(),
            ));
        }
        let plan =
            VmResources::from_cri(Some(&crate::proto::runtime::v1::LinuxPodSandboxConfig {
                resources: self.resources.clone(),
                ..Default::default()
            }))?;
        if memory > 0 && memory as u64 > plan.guest_memory_bytes {
            return Err(Error::Precondition("memory limit exceeds guest RAM".into()));
        }
        let effective_period = |p: i64| i128::from(if p == 0 { 100_000 } else { p });
        let (max_quota, base) = match &self.resources {
            Some(r) if r.cpu_quota > 0 => (i128::from(r.cpu_quota), effective_period(r.cpu_period)),
            _ => (i128::from(plan.vcpus), 1),
        };
        if quota > 0 && i128::from(quota) * base > max_quota * effective_period(period) {
            return Err(Error::Precondition(
                "CPU quota exceeds VM Pod capacity".into(),
            ));
        }
        Ok(())
    }
}

impl PodManager {
    pub(crate) async fn probe_workloads(&self) -> Result<()> {
        // A delayed DEL or conflicting owner can outlive a failed probe. Its
        // journal must be cleared before another attempt allocates resources.
        for pod in self
            .state_manager
            .vm_pods_for_recovery()
            .await?
            .into_iter()
            .filter(|pod| pod.vm_probe)
        {
            let _guard = self.operation_guard(&pod.id).await;
            self.rollback_vm_locked(&pod.id).await?;
        }
        let id = self
            .reserve_pod(PodState {
                runtime_handler: "vm".into(),
                hostname: "nautilus-probe".into(),
                vm_probe: true,
                ..Default::default()
            })
            .await?;
        let _guard = self.operation_guard(&id).await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            self.create_vm_network_locked(&id, 0, None, &VmResources::default()),
        )
        .await;
        self.rollback_vm_locked(&id).await?;
        result.map_err(|_| Error::Runtime("VM startup probe timed out".into()))?
    }

    async fn save_vm_pod(&self, pod: &PodState) -> Result<()> {
        self.state_manager.save_pod_state(pod).await?;
        self.pods.write().await.insert(pod.id.clone(), pod.clone());
        Ok(())
    }

    pub(crate) async fn create_vm_network_locked(
        &self,
        id: &str,
        attempt: u32,
        dns: Option<&DnsConfig>,
        resources: &VmResources,
    ) -> Result<()> {
        let mut pod = self
            .get_pod_state(id)
            .await?
            .ok_or_else(|| Error::Pod("sandbox removed during setup".into()))?;
        let images = self
            .config
            .runtime
            .sandboxes
            .vm
            .as_ref()
            .ok_or_else(|| Error::Config("missing Pod VM images".into()))?;
        if pod.status != PodStatus::Pending || pod.runtime_handler != "vm" {
            return Err(Error::Pod("VM attempt is not pending".into()));
        }
        pod.vm_attempt = Some(VmPodAttempt {
            attempt,
            boot_resources: pod.sandbox_resources.clone(),
            guest_pod_limits: pod.annotations.get(POD_BUDGET).is_some_and(|v| v == "true"),
            ready_network: None,
        });
        self.save_vm_pod(&pod).await?;

        let store = self.vm_store();
        if pod.agent_expires_at.is_some() {
            // Keep the authenticated vsock and guest loopback, with no CNI or virtual NIC.
            store.start_with_resources(id, images, resources).await?;
        } else {
            let begin = std::time::Instant::now();
            let net = PodNet::new(self.config.clone());
            let mut info = net.reserve_vm(id)?;
            // CNI owns its reservation independently of the transient VM units.
            // Drain both operations even when one side fails.
            let (ready, network) = tokio::sync::oneshot::channel();
            let hostname = &pod.hostname;
            let info_ref = &mut info;
            let attach = async move {
                let mut nic = net.attach_vm(id, info_ref, dns).await?;
                tracing::debug!(
                    pod_id = id,
                    network_us = begin.elapsed().as_micros() as u64,
                    "VM network ready"
                );
                nic.hostname.clone_from(hostname);
                let _ = ready.send(nic.clone());
                Ok::<_, Error>(nic)
            };
            let (nic, started) = tokio::join!(
                attach,
                store.start_with_network(id, images, resources, Some(network))
            );
            let nic = nic?;
            started?;
            store.verify_network(id, &nic).await?;
            pod.network_ip = info.ip;
            pod.network_namespace = Some(info.netns_path);
            pod.vm_attempt.as_mut().unwrap().ready_network = Some(nic);
        }
        // The workload agent mounts the share and initializes runc before it
        // listens. Identity can be ready first, so allow this bounded interval.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            match store.workload_channel(id).await {
                Ok(_) => break,
                Err(e)
                    if tokio::time::Instant::now() < deadline
                        && matches!(
                            e.kind(),
                            std::io::ErrorKind::ConnectionRefused
                                | std::io::ErrorKind::ConnectionReset
                                | std::io::ErrorKind::UnexpectedEof
                                | std::io::ErrorKind::BrokenPipe
                                | std::io::ErrorKind::TimedOut
                        ) =>
                {
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await
                }
                Err(e) => return Err(e.into()),
            }
        }
        if pod.vm_attempt.as_ref().is_some_and(|a| a.guest_pod_limits) {
            let requested = pod
                .sandbox_resources
                .as_ref()
                .ok_or_else(|| Error::Config("missing Pod budget".into()))?;
            self.guest_budget(&pod, Some(requested)).await?;
        }
        pod.status = PodStatus::Running;
        self.save_vm_pod(&pod).await
    }

    pub(crate) async fn rollback_vm_locked(&self, id: &str) -> Result<()> {
        self.stop_pod_locked(id, None).await?;
        self.remove_pod_locked(id).await
    }

    pub(crate) async fn observe_vm(&self, pod: &PodState) -> std::io::Result<Option<String>> {
        let store = self.vm_store();
        let boot = store.status(&pod.id).await?;
        if boot.is_some() {
            if let Some(attempt) = &pod.vm_attempt {
                if let Some(nic) = &attempt.ready_network {
                    store.verify_network(&pod.id, nic).await?;
                }
                store.workload_channel(&pod.id).await?;
            }
        }
        Ok(boot)
    }

    pub(super) async fn mark_vm_stopping(&self, pod: &mut PodState) -> Result<()> {
        let attempt = pod.vm_attempt.as_mut().expect("managed VM Stop");
        attempt.ready_network = None;
        pod.status = PodStatus::Failed;
        self.save_vm_pod(pod).await
    }

    pub(super) async fn recover_managed_vm(
        &self,
        store: &PodVmStore,
        pod: &PodState,
        attempt: &VmPodAttempt,
    ) -> Result<()> {
        let _guard = self.operation_guard(&pod.id).await;
        // Offline VMs commit readiness with Running alone. Pending and journaled
        // Stop (Failed) must still be rolled back after a daemon restart.
        if attempt.ready_network.is_some()
            || (pod.agent_expires_at.is_some()
                && matches!(pod.status, PodStatus::Running | PodStatus::Unknown))
        {
            match store.recover(&pod.id).await {
                Ok(Some(_)) => {
                    let health = async {
                        if let Some(nic) = &attempt.ready_network {
                            store.verify_network(&pod.id, nic).await?;
                        }
                        store.workload_channel(&pod.id).await?;
                        std::io::Result::Ok(())
                    }
                    .await;
                    // The agent may have committed after the daemon lost its
                    // connection. Read the kernel controls before reporting Ready.
                    let budget_ok = if health.is_ok() && attempt.guest_pod_limits {
                        match self.reconcile_budget(pod).await {
                            Ok(()) => true,
                            Err(error) => {
                                tracing::warn!(pod_id=%pod.id,%error,"guest Pod budget unavailable");
                                false
                            }
                        }
                    } else {
                        true
                    };
                    let status = if health.is_ok() && budget_ok {
                        PodStatus::Running
                    } else {
                        PodStatus::Unknown
                    };
                    if status != pod.status {
                        self.update_pod_status(&pod.id, status).await?;
                    }
                    return Ok(());
                }
                Err(e) => {
                    tracing::warn!(pod_id=%pod.id, %e, "Cannot verify Pod VM ownership");
                    self.update_pod_status(&pod.id, PodStatus::Unknown).await?;
                    return Ok(());
                }
                Ok(None) => {}
            }
        }
        // Clean pending attempts or an exited owned VM. A failure is local
        // to this Pod; retain both journals so kubelet can retry Stop/Remove.
        if let Err(e) = self.stop_pod_locked(&pod.id, None).await {
            tracing::warn!(pod_id=%pod.id,%e,"VM cleanup retained for retry");
        }
        Ok(())
    }
}

impl PodResources {
    pub(super) fn check_vm_notification(&self, next: &Self) -> Result<()> {
        if next.overhead != self.overhead {
            return Err(Error::Precondition(
                "cannot change running VM overhead".into(),
            ));
        }
        if let Some(r) = &next.resources {
            // Kubelet can roll back to the original unaligned limit even
            // when boot rounded guest RAM down to a 2 MiB boundary.
            let unchanged = self
                .resources
                .as_ref()
                .is_some_and(|b| b.memory_limit_in_bytes == r.memory_limit_in_bytes);
            self.check_vm_capacity(
                r.cpu_quota,
                r.cpu_period,
                if unchanged {
                    0
                } else {
                    r.memory_limit_in_bytes
                },
            )?;
        }
        Ok(())
    }

    pub(crate) fn budget(
        r: &crate::proto::runtime::v1::LinuxContainerResources,
    ) -> Result<ResizeLimits> {
        if r.cpu_quota < 1000
            || !(1000..=1_000_000).contains(&r.cpu_period)
            || r.memory_limit_in_bytes <= 0
            || r.memory_limit_in_bytes % 4096 != 0
        {
            return Err(Error::Config(
                "VM Pod limits require positive quota, period and page-aligned memory".into(),
            ));
        }
        Ok(ResizeLimits {
            cpu_period: r.cpu_period,
            cpu_quota: r.cpu_quota,
            memory_limit_in_bytes: r.memory_limit_in_bytes,
            ..Default::default()
        })
    }

    fn with_budget(&self, limits: ResizeLimits) -> Result<Self> {
        let mut next = self.clone();
        let r = next
            .resources
            .as_mut()
            .ok_or_else(|| Error::Config("missing VM Pod budget".into()))?;
        r.cpu_quota = limits.cpu_quota;
        r.cpu_period = limits.cpu_period;
        r.memory_limit_in_bytes = limits.memory_limit_in_bytes;
        if Self::budget(r)? != limits {
            return Err(Error::Runtime("invalid guest Pod limits".into()));
        }
        Ok(next)
    }
}

impl PodManager {
    /// The boot reservation and overhead never change. The agent owns a
    /// single transaction covering all containers under /nautilus.
    pub(crate) async fn guest_budget(
        &self,
        pod: &PodState,
        target: Option<&PodResources>,
    ) -> Result<ResizeLimits> {
        let boot = pod
            .vm_attempt
            .as_ref()
            .filter(|a| a.guest_pod_limits)
            .and_then(|a| a.boot_resources.as_ref())
            .ok_or_else(|| Error::Precondition("guest Pod limits not enabled at boot".into()))?;
        let operation = if let Some(target) = target {
            let r = target
                .resources
                .as_ref()
                .ok_or_else(|| Error::Config("missing VM Pod limits".into()))?;
            let limits = PodResources::budget(r)?;
            if &boot.with_budget(limits)? != target {
                return Err(Error::Precondition(
                    "only VM Pod CPU quota, period and memory may change".into(),
                ));
            }
            Operation::PodResize { limits }
        } else {
            Operation::PodLimits
        };
        let channel = self.vm_store().workload_channel(&pod.id).await?;
        let reply = channel
            .call("", operation)
            .await
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::AlreadyExists => Error::Precondition(err.to_string()),
                std::io::ErrorKind::InvalidInput => {
                    Error::Experimental(format!("guest rejected Pod limits: {err}"))
                }
                _ => err.into(),
            })?;
        let limits = reply
            .limits
            .ok_or_else(|| Error::Runtime("guest omitted Pod limits".into()))?;
        let actual = boot.with_budget(limits)?;
        if target.is_some_and(|t| t != &actual) {
            return Err(Error::Runtime("unexpected VM Pod limit readback".into()));
        }
        boot.check_vm_notification(&actual)?;
        Ok(limits)
    }

    async fn reconcile_budget(&self, pod: &PodState) -> Result<()> {
        let limits = self.guest_budget(pod, None).await?;
        let mut recovered = pod.clone();
        let previous = pod
            .sandbox_resources
            .as_ref()
            .ok_or_else(|| Error::Runtime("missing VM Pod resources".into()))?;
        let current = previous.with_budget(limits)?;
        if &current != previous {
            recovered.sandbox_resources = Some(current);
            self.state_manager.commit_pod_resize(&recovered).await?;
            self.pods.write().await.insert(pod.id.clone(), recovered);
        }
        Ok(())
    }
}

#[cfg(test)]
mod budget_tests {
    use super::*;
    use crate::proto::runtime::v1::LinuxContainerResources;
    #[test]
    fn aggregate_limits_require_complete_controls_and_preserve_other_fields() {
        let base = LinuxContainerResources {
            cpu_period: 100_000,
            cpu_quota: 80_000,
            memory_limit_in_bytes: 384 << 20,
            cpu_shares: 512,
            ..Default::default()
        };
        let boot = PodResources {
            resources: Some(base.clone()),
            ..Default::default()
        };
        for values in [
            LinuxContainerResources {
                cpu_period: 0,
                ..base.clone()
            },
            LinuxContainerResources {
                cpu_quota: -1,
                ..base.clone()
            },
            LinuxContainerResources {
                memory_limit_in_bytes: 4097,
                ..base.clone()
            },
        ] {
            assert!(PodResources::budget(&values).is_err());
        }
        let mut limits = PodResources::budget(&base).unwrap();
        limits.cpu_quota = 60_000;
        let smaller = boot.with_budget(limits).unwrap();
        boot.check_vm_notification(&smaller).unwrap();
        assert_eq!(smaller.resources.unwrap().cpu_shares, 512);
        limits.cpu_period = 50_000;
        assert!(boot
            .check_vm_notification(&boot.with_budget(limits).unwrap())
            .is_err());
        limits.cpu_shares = 128;
        assert!(boot.with_budget(limits).is_err());
    }
}
