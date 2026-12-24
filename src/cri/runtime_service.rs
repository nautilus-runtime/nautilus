mod agent;
mod auto_remove;
mod checkpoint;
mod metrics;
mod mounts;
mod stats;
mod workspace;

use super::list_stream::{batches, ListStream};
use crate::core::state::{
    ContainerEventKind, ContainerState as StoredContainer, ContainerStatus, PodResources, PodState,
    PodStatus,
};
use crate::core::{Config, StateManager};
use crate::cri::version;
use crate::network::PodNet;
use crate::runtime::{ContainerManager, PodManager};
use crate::sandbox::SandboxRegistry;

use crate::proto::runtime;
use crate::proto::runtime::v1::runtime_service_server::RuntimeService;
use crate::proto::runtime::v1::*;
use futures::{Stream, StreamExt};
use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::broadcast::error::RecvError;
use tonic::{Request, Response, Status};

fn includes_standalone<T>(request: &Request<T>) -> bool {
    request
        .metadata()
        .get(super::STANDALONE_METADATA)
        .is_some_and(|value| value.as_encoded_bytes() == b"true")
}

fn allows_container_stream(container: &StoredContainer) -> bool {
    match container.status {
        ContainerStatus::Running | ContainerStatus::Stopped => true,
        // The status observer can still report Unknown after a recovered
        // transport. The stream verifies the VM's identity and the guest
        // decides whether the original container can be used.
        ContainerStatus::Unknown if container.sandbox_kind == "vm" => container
            .vm
            .as_ref()
            .is_some_and(|vm| !vm.preparing && !vm.logs_complete),
        _ => false,
    }
}

/// CRI MountPropagation (proto i32) → OCI bind-mount propagation option.
/// Unknown values fall back to rprivate, the CRI default.
fn cri_propagation_to_oci(p: i32) -> String {
    match crate::proto::runtime::v1::MountPropagation::try_from(p) {
        Ok(crate::proto::runtime::v1::MountPropagation::PropagationHostToContainer) => {
            "rslave".to_string()
        }
        Ok(crate::proto::runtime::v1::MountPropagation::PropagationBidirectional) => {
            "rshared".to_string()
        }
        _ => "rprivate".to_string(),
    }
}

/// Inverse of cri_propagation_to_oci, for reporting mounts in
/// ContainerStatus.
fn oci_propagation_to_cri(oci: &str) -> i32 {
    match oci {
        "rslave" => crate::proto::runtime::v1::MountPropagation::PropagationHostToContainer as i32,
        "rshared" => crate::proto::runtime::v1::MountPropagation::PropagationBidirectional as i32,
        _ => crate::proto::runtime::v1::MountPropagation::PropagationPrivate as i32,
    }
}

fn sandbox_state(status: &PodStatus) -> PodSandboxState {
    if *status == PodStatus::Running {
        PodSandboxState::SandboxReady
    } else {
        PodSandboxState::SandboxNotready
    }
}

fn pod_status(pod: PodState, state: PodSandboxState) -> PodSandboxStatus {
    let namespace_options = if pod.vm_attempt.is_some() {
        Some(NamespaceOption {
            pid: NamespaceMode::Container as i32,
            ..Default::default()
        })
    } else if matches!(pod.runtime_handler.as_str(), "" | "runc") {
        let mode = |host| {
            if host {
                NamespaceMode::Node as i32
            } else {
                NamespaceMode::Pod as i32
            }
        };
        Some(NamespaceOption {
            network: mode(pod.host_network),
            pid: mode(pod.host_pid),
            ipc: if pod.ipc == crate::core::state::NativeIpc::Container {
                NamespaceMode::Container as i32
            } else {
                mode(pod.host_ipc)
            },
            userns_options: pod.userns.map(|ids| UserNamespace {
                mode: NamespaceMode::Pod as i32,
                uids: vec![mapping(ids)],
                gids: vec![mapping(ids)],
            }),
            ..Default::default()
        })
    } else {
        None
    };

    runtime::v1::PodSandboxStatus {
        id: pod.id.clone(),
        metadata: Some(runtime::v1::PodSandboxMetadata {
            name: pod.name,
            uid: pod.uid,
            namespace: pod.namespace,
            attempt: pod.vm_attempt.as_ref().map_or(pod.attempt, |a| a.attempt),
        }),
        state: state as i32,
        created_at: pod.created_at.timestamp_nanos_opt().unwrap_or(0),
        network: (!pod.network_ip.is_empty()).then(|| runtime::v1::PodSandboxNetworkStatus {
            ip: pod.network_ip.clone(),
            additional_ips: Vec::new(),
        }),
        linux: namespace_options.map(|options| LinuxPodSandboxStatus {
            namespaces: Some(Namespace {
                options: Some(options),
            }),
        }),
        labels: pod.labels,
        annotations: pod.annotations,
        runtime_handler: pod.runtime_handler,
    }
}

fn container_status(c: StoredContainer, image_id: String) -> runtime::v1::ContainerStatus {
    let state = match c.status {
        ContainerStatus::Created => runtime::v1::ContainerState::ContainerCreated,
        ContainerStatus::Running | ContainerStatus::Paused => {
            runtime::v1::ContainerState::ContainerRunning
        }
        ContainerStatus::Stopped => runtime::v1::ContainerState::ContainerExited,
        ContainerStatus::Unknown => runtime::v1::ContainerState::ContainerUnknown,
    };

    runtime::v1::ContainerStatus {
        id: c.id.clone(),
        metadata: Some(ContainerMetadata {
            name: c.name,
            attempt: c.attempt,
        }),
        state: state as i32,
        created_at: c.created_at.timestamp_nanos_opt().unwrap_or(0),
        started_at: c
            .started_at
            .and_then(|t| t.timestamp_nanos_opt())
            .unwrap_or(0),
        finished_at: c
            .finished_at
            .and_then(|t| t.timestamp_nanos_opt())
            .unwrap_or(0),
        exit_code: c.exit_code.unwrap_or(0),
        image: Some(ImageSpec {
            image: c.image.clone(),
            annotations: HashMap::new(),
            runtime_handler: c.sandbox_kind.clone(),
            user_specified_image: String::new(),
            image_ref: c.image.clone(),
        }),
        image_ref: c.image.clone(),
        reason: c.finish_reason.clone(),
        message: String::new(),
        labels: c.labels.clone(),
        annotations: c.annotations,
        mounts: c.volumes.iter().map(mounts::status).collect(),
        log_path: c.log_path.unwrap_or_default(),
        resources: c
            .resources
            .as_ref()
            .filter(|_| matches!(c.sandbox_kind.as_str(), "runc" | "vm"))
            .map(|r| {
                let mut unified = r.guest_unified.clone();
                if r.native_disable_swap {
                    unified.insert("memory.swap.max".into(), "0".into());
                }
                if let Some(group) = r.native_oom_group {
                    unified.insert(
                        "memory.oom.group".into(),
                        if group { "1" } else { "0" }.into(),
                    );
                }
                runtime::v1::ContainerResources {
                    linux: Some(runtime::v1::LinuxContainerResources {
                        cpu_period: r.cpu_period,
                        cpu_quota: r.cpu_quota,
                        cpu_shares: r.cpu_shares,
                        memory_limit_in_bytes: r.memory_limit_in_bytes,
                        oom_score_adj: if c.sandbox_kind == "vm" {
                            r.oom_score_adj as i64
                        } else {
                            0
                        },
                        hugepage_limits: r
                            .guest_no_hugepages
                            .iter()
                            .map(|size| HugepageLimit {
                                page_size: size.clone(),
                                limit: 0,
                            })
                            .collect(),
                        unified,
                        ..Default::default()
                    }),
                    windows: None,
                }
            }),
        image_id,
        user: c.initial_user.map(|mut user| {
            // CRI reports the complete group list, including the primary GID.
            user.groups.push(user.gid);
            user.groups.sort_unstable();
            user.groups.dedup();
            ContainerUser {
                linux: Some(LinuxContainerUser {
                    uid: user.uid.into(),
                    gid: user.gid.into(),
                    supplemental_groups: user.groups.into_iter().map(i64::from).collect(),
                }),
            }
        }),
        stop_signal: 0, // SIGTERM (proto enum 0); not configurable yet
    }
}

fn matches_sandbox_state(filter: Option<&PodSandboxStateValue>, status: &PodStatus) -> bool {
    filter.is_none_or(|value| value.state == sandbox_state(status) as i32)
}

// Never silently substitute host credentials for an explicit user namespace.
use crate::core::config::IdRange;

fn mapping(ids: IdRange) -> IdMapping {
    IdMapping {
        container_id: 0,
        host_id: ids.start,
        length: ids.length,
    }
}

fn isolated_namespaces(ns: &NamespaceOption) -> bool {
    ns.network == NamespaceMode::Pod as i32
        && ns.ipc == NamespaceMode::Pod as i32
        && matches!(
            NamespaceMode::try_from(ns.pid),
            Ok(NamespaceMode::Pod | NamespaceMode::Container)
        )
}

fn validate_user_namespace(
    options: Option<&NamespaceOption>,
) -> Result<Option<IdRange>, (tonic::Code, &'static str)> {
    let Some(ns) = options else { return Ok(None) };
    let Some(user) = ns.userns_options.as_ref() else {
        return Ok(None);
    };
    let invalid = (
        tonic::Code::InvalidArgument,
        "invalid user namespace mode or mappings",
    );
    match NamespaceMode::try_from(user.mode) {
        Ok(NamespaceMode::Node) if user.uids.is_empty() && user.gids.is_empty() => Ok(None),
        Ok(NamespaceMode::Pod) => {
            let [uid] = user.uids.as_slice() else {
                return Err(invalid);
            };
            let ids = IdRange {
                start: uid.host_id,
                length: uid.length,
            };
            if !ids.contains(ids)
                || uid.container_id != 0
                || user.gids != user.uids
                || !isolated_namespaces(ns)
            {
                return Err(invalid);
            }
            Ok(Some(ids))
        }
        _ => Err(invalid),
    }
}

fn validate_vm_pod(
    config: &PodSandboxConfig,
    host: &Config,
) -> Result<(), (tonic::Code, &'static str)> {
    use crate::proto::runtime::v1::{LinuxSandboxSecurityContext, NamespaceMode};
    if host
        .runtime
        .sandboxes
        .vm
        .as_ref()
        .and_then(|vm| vm.virtiofsd.as_ref())
        .is_none()
    {
        return Err((
            tonic::Code::FailedPrecondition,
            "VM workloads require a guest and virtiofsd configuration",
        ));
    }
    if config.windows.is_some() || !config.port_mappings.is_empty() {
        return Err((
            tonic::Code::Unimplemented,
            "VM supports Linux Pods without host port mappings",
        ));
    }
    if config.hostname.len() > 64
        || !config
            .hostname
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return Err((tonic::Code::InvalidArgument, "invalid guest hostname"));
    }
    let linux = config.linux.as_ref().ok_or((
        tonic::Code::Unimplemented,
        "VM requires Linux Pod namespaces",
    ))?;
    if !linux.sysctls.is_empty() {
        return Err((tonic::Code::Unimplemented, "VM Pod sysctls are unsupported"));
    }
    let mut security = linux.security_context.clone().unwrap_or_default();
    let ns = security.namespace_options.take().unwrap_or_default();
    if ns.network != NamespaceMode::Pod as i32
        || ns.ipc != NamespaceMode::Pod as i32
        || ns.pid != NamespaceMode::Container as i32
        || !ns.target_id.is_empty()
        || ns.userns_options.as_ref().is_some_and(|user| {
            user.mode != NamespaceMode::Node as i32
                || !user.uids.is_empty()
                || !user.gids.is_empty()
        })
    {
        return Err((tonic::Code::Unimplemented, "VM requires Pod networking and IPC, private container PID and no user namespace request"));
    }
    // The first sandbox process is the guest's root agent. Node profile
    // references and sandbox credentials cannot be applied to it.
    // Cloud Hypervisor applies its runtime-default seccomp policy to the
    // host sandbox process. A localhost profile cannot be resolved in the VM.
    if security
        .seccomp
        .as_ref()
        .is_some_and(|p| p.profile_type == 0 && p.localhost_ref.is_empty())
    {
        security.seccomp = None;
    }
    if security
        .apparmor
        .as_ref()
        .is_some_and(|p| p.profile_type == 1 && p.localhost_ref.is_empty())
    {
        security.apparmor = None;
    }
    if security != LinuxSandboxSecurityContext::default() {
        return Err((
            tonic::Code::Unimplemented,
            "unsupported VM sandbox security context",
        ));
    }
    Ok(())
}

/// The readiness worker owns a temporary VM attempt. On shutdown, prevent
/// retries and allow its in-flight rollback to finish before Tokio exits.
pub struct VmProbe {
    stop: tokio_util::sync::CancellationToken,
    worker: tokio::task::JoinHandle<()>,
}

impl VmProbe {
    pub async fn shutdown(self) {
        self.stop.cancel();
        match tokio::time::timeout(std::time::Duration::from_secs(8), self.worker).await {
            Ok(Ok(())) => (),
            Ok(Err(error)) => tracing::warn!(%error, "VM readiness worker failed during shutdown"),
            Err(_) => {
                tracing::warn!("VM readiness cleanup still pending, retaining journal for restart")
            }
        }
    }
}

#[derive(Default)]
struct VmReadiness {
    ready: std::sync::atomic::AtomicBool,
    recheck: tokio::sync::Notify,
}

#[derive(Clone)]
pub struct NautilusRuntimeService {
    _config: Arc<Config>,
    _state_manager: Arc<StateManager>,
    agent_timers: Arc<std::sync::Mutex<HashMap<String, tokio_util::sync::CancellationToken>>>,
    workspace_gate: Arc<tokio::sync::Mutex<()>>,
    vm_ready: Arc<VmReadiness>,
    external_rro: Arc<tokio::sync::OnceCell<bool>>,
    idmap_support: Arc<tokio::sync::OnceCell<bool>>,
    images: Arc<crate::storage::ImageManager>,
    pod_manager: Arc<PodManager>,
    container_manager: Arc<ContainerManager>,
    /// Routes CRI runtime_handler values to sandbox backends.
    sandbox_registry: Arc<SandboxRegistry>,
    /// Pod-level networking (netns + CNI chain).
    pod_net: Arc<PodNet>,
    /// In-process Wasm policy engine (P1b).
    policy: Arc<crate::policy::PolicyEngine>,
}

fn validate_vm_container(config: &ContainerConfig) -> Result<(), (tonic::Code, &'static str)> {
    let unsupported = |msg| (tonic::Code::Unimplemented, msg);
    if config.windows.is_some()
        || !config.devices.is_empty()
        || !config.cdi_devices.is_empty()
        || config.stop_signal != 0
    {
        return Err(unsupported(
            "VM guest does not support requested devices, stop signal or Windows configuration",
        ));
    }
    for mount in &config.mounts {
        if mount.propagation != MountPropagation::PropagationPrivate as i32
            || mount.recursive_read_only
            || mount.selinux_relabel
            || !mount.uid_mappings.is_empty()
            || !mount.gid_mappings.is_empty()
            || mount.image.is_some()
            || !mount.image_sub_path.is_empty()
            || mount
                .mount_options
                .iter()
                .any(|opt| !matches!(opt.as_str(), "nosuid" | "nodev" | "noexec"))
        {
            return Err(unsupported("VM host volumes require private propagation, unmapped IDs and ordinary bind options"));
        }
        if !std::path::Path::new(&mount.host_path).is_absolute() {
            return Err((
                tonic::Code::InvalidArgument,
                "VM host volume source must be absolute",
            ));
        }
    }
    if config
        .envs
        .iter()
        .any(|e| std::str::from_utf8(&e.value).is_err() || e.key.is_empty() || e.key.contains('='))
    {
        return Err((tonic::Code::InvalidArgument, "invalid guest environment"));
    }
    if let Some(r) = config.linux.as_ref().and_then(|l| l.resources.as_ref()) {
        if !(-1000..=1000).contains(&r.oom_score_adj)
            || r.memory_swap_limit_in_bytes != 0
            || r.hugepage_limits
                .iter()
                .any(|page| page.limit != 0 || !matches!(page.page_size.as_str(), "2MB" | "1GB"))
            || r.unified.iter().any(|(k, v)| {
                !matches!(
                    (k.as_str(), v.as_str()),
                    ("memory.oom.group", "1")
                        | ("memory.swap.max" | "memory.low" | "memory.min", "0")
                )
            })
            || !r.cpuset_cpus.is_empty()
            || !r.cpuset_mems.is_empty()
        {
            return Err(unsupported(
                "VM guest supports container CPU shares, period, quota and memory limit",
            ));
        }
    }
    let sc = config
        .linux
        .as_ref()
        .and_then(|l| l.security_context.as_ref())
        .ok_or_else(|| unsupported("VM containers require a private PID namespace"))?;
    let ns = sc
        .namespace_options
        .as_ref()
        .ok_or_else(|| unsupported("VM containers require an explicit container PID namespace"))?;
    if ns.network != NamespaceMode::Pod as i32
        || ns.pid != NamespaceMode::Container as i32
        || ns.ipc != NamespaceMode::Pod as i32
        || !ns.target_id.is_empty()
        || ns.userns_options.as_ref().is_some_and(|u| {
            !u.uids.is_empty() || !u.gids.is_empty() || u.mode != NamespaceMode::Node as i32
        })
    {
        return Err(unsupported(
            "VM containers require private PID, shared Pod network and IPC, and unmapped IDs",
        ));
    }
    if sc.privileged
        || sc.selinux_options.is_some()
        || sc.capabilities.as_ref().is_some_and(|c| {
            !c.add_ambient_capabilities.is_empty() || !c.add_capabilities.is_empty()
        })
        || !matches!(sc.supplemental_groups_policy, 0 | 1)
    {
        return Err(unsupported(
            "VM guest cannot apply the requested security configuration",
        ));
    }
    if sc
        .supplemental_groups
        .iter()
        .copied()
        .chain(
            sc.run_as_user
                .iter()
                .chain(sc.run_as_group.iter())
                .map(|v| v.value),
        )
        .any(|id| u32::try_from(id).is_err())
    {
        return Err((
            tonic::Code::InvalidArgument,
            "guest user and group IDs must be unsigned 32-bit values",
        ));
    }
    Ok(())
}

impl NautilusRuntimeService {
    async fn userns_pool(&self) -> Option<IdRange> {
        let pool = self._config.runtime.runc.userns_range?;
        if !pool.contains(pool)
            || !self.pod_net.available()
            || self._config.storage.overlay.writable_layer_limit_bytes != 0
        {
            return None;
        }
        let supported = self
            .idmap_support
            .get_or_init(|| async {
                let storage = self._config.storage.container_dir.clone();
                match tokio::task::spawn_blocking(move || {
                    crate::sandbox::userns::probe(&storage, pool)
                })
                .await
                {
                    Ok(Ok(())) => true,
                    error => {
                        tracing::warn!(?error, "Pod user namespace probe failed");
                        false
                    }
                }
            })
            .await;
        supported.then_some(pool)
    }

    async fn native_recursive_read_only(&self) -> bool {
        use crate::sandbox::runc_backend::recursive;
        let runc = &self._config.runtime.runc;
        recursive::supported()
            && (runc.driver != "exec"
                || *self
                    .external_rro
                    .get_or_init(|| recursive::external_supported(&runc.path))
                    .await)
    }

    async fn hidden_standalone_pods(&self, include: bool) -> Result<HashSet<String>, Status> {
        if include {
            return Ok(HashSet::new());
        }
        Ok(self
            .pod_manager
            .list_pods()
            .await
            .map_err(Status::from)?
            .into_iter()
            .filter(|pod| pod.standalone)
            .map(|pod| pod.id)
            .collect())
    }

    pub fn new(config: Arc<Config>, state_manager: Arc<StateManager>) -> Self {
        Self::with_images(
            config.clone(),
            state_manager,
            Arc::new(crate::storage::ImageManager::new(config)),
        )
    }

    pub fn with_images(
        config: Arc<Config>,
        state_manager: Arc<StateManager>,
        images: Arc<crate::storage::ImageManager>,
    ) -> Self {
        // Multi-sandbox routing is the backbone: every pod/container op goes
        // through a backend resolved by its runtime_handler.
        let sandbox_registry =
            Arc::new(SandboxRegistry::new(&config).expect("sandbox registry init failed"));

        let container_manager = Arc::new(ContainerManager::new(
            config.clone(),
            state_manager.clone(),
            sandbox_registry.clone(),
        ));

        let pod_manager = Arc::new(PodManager::new(
            config.clone(),
            state_manager.clone(),
            container_manager.clone(),
        ));

        Self {
            _config: config.clone(),
            _state_manager: state_manager,
            images,
            agent_timers: Default::default(),
            workspace_gate: Default::default(),
            vm_ready: Default::default(),
            external_rro: Default::default(),
            idmap_support: Default::default(),
            pod_manager,
            container_manager,
            sandbox_registry,
            pod_net: Arc::new(PodNet::new(config.clone())),
            policy: Arc::new(crate::policy::PolicyEngine::new(&config)),
        }
    }
}

impl NautilusRuntimeService {
    // Called on a dedicated task so losing the NRI connection cannot interrupt
    // cgroup rollback. A missing patch denotes eviction, never removal.
    pub(crate) async fn nri_change(
        &self,
        id: &str,
        patch: Option<crate::sandbox::ResourceLimits>,
    ) -> crate::core::Result<()> {
        use crate::core::Error;
        let missing = || Error::Container("NRI requires a native OCI container".into());
        let manager = &self.container_manager;
        let before = manager
            .get_container_state(id)
            .await?
            .filter(|c| c.sandbox_kind == "runc")
            .ok_or_else(missing)?;
        let _guard = self.pod_manager.operation_guard(&before.pod_id).await;
        self.reject_agent_resize(&before.pod_id).await?;
        if let Some(limits) = patch {
            return manager.resize_native_container(id, limits).await;
        }
        match manager
            .get_container_state(id)
            .await?
            .ok_or_else(missing)?
            .status
        {
            ContainerStatus::Stopped => Ok(()),
            ContainerStatus::Running => manager.stop_container(id, Some(0)).await,
            _ => Err(Error::Precondition(
                "NRI eviction requires a running or stopped container".into(),
            )),
        }
    }

    pub async fn recover_workloads(&self) -> crate::core::Result<()> {
        self.container_manager.recover_native_resizes().await?;
        self.container_manager.recover_native_workloads().await?;
        self.container_manager.recover_managed_workloads().await?;
        self.recover_vm_pods().await
    }

    pub async fn recover_vm_pods(&self) -> crate::core::Result<()> {
        self.pod_manager.recover_vm_pods().await?;
        self.container_manager.recover_guest_containers().await
    }

    pub fn start_vm_readiness_probe(&self) -> Option<VmProbe> {
        if !self._config.runtime.sandboxes.vm_workloads_enabled
            || !self._config.runtime.runc.systemd_cgroup
        {
            return None;
        }
        let manager = self.pod_manager.clone();
        let health = self.vm_ready.clone();
        let stop = tokio_util::sync::CancellationToken::new();
        let shutdown = stop.clone();
        let worker = tokio::spawn(async move {
            let mut delay = 5;
            while !shutdown.is_cancelled() {
                // Cancel only the wait between probes. Dropping the attempt
                // mid-ADD may leave a mounted netns until startup recovery.
                match manager.probe_workloads().await {
                    Ok(()) => {
                        health
                            .ready
                            .store(true, std::sync::atomic::Ordering::Release);
                        delay = 5;
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            _ = health.recheck.notified() => (),
                        }
                    }
                    Err(error) => {
                        health
                            .ready
                            .store(false, std::sync::atomic::Ordering::Release);
                        tracing::warn!(%error, delay, "VM handler readiness probe failed");
                        tokio::select! {
                            _ = shutdown.cancelled() => break,
                            _ = tokio::time::sleep(std::time::Duration::from_secs(delay)) => (),
                        }
                        delay = (delay * 2).min(60);
                    }
                }
            }
        });
        Some(VmProbe { stop, worker })
    }

    async fn release_pod_resources(
        &self,
        pod_id: &str,
        network: Option<&crate::network::PodNetInfo>,
        pause_pid: Option<i32>,
        ipc_pid: Option<i32>,
        mapped: bool,
        isolated: bool,
    ) -> crate::core::Result<()> {
        crate::network::publish::remove(pod_id).await;
        if let Some(info) = network {
            if isolated {
                PodNet::release_isolated(info).await?;
            } else {
                self.pod_net.teardown(pod_id, info).await?;
            }
            self.pod_manager.clear_pod_network(pod_id).await?;
        }
        if pause_pid.is_some() {
            crate::network::podnet::destroy_pod_pidns(pod_id, pause_pid).await?;
            self.pod_manager.set_pod_pidns(pod_id, None).await?;
        }
        if ipc_pid.is_some() {
            crate::runtime::ipc::remove(pod_id)?;
            crate::network::podnet::destroy_pod_ipcns(pod_id, ipc_pid).await?;
            self.pod_manager.set_pod_ipc(pod_id, None).await?;
        }
        if mapped {
            crate::network::podnet::destroy_userns(pod_id).await?;
        }
        Ok(())
    }

    // Caller holds the sandbox operation guard across stopping and removal.
    async fn stop_sandbox(&self, id: &str) -> crate::core::Result<()> {
        let Some(pod) = self.pod_manager.get_pod_state(id).await? else {
            return Ok(());
        };
        if pod.status == PodStatus::Running || pod.runtime_handler == "vm" {
            self.pod_manager.stop_pod_locked(id, None).await?;
        }
        let network =
            pod.network_namespace
                .zip(pod.netns_holder_pid)
                .map(|(netns_path, holder_pid)| crate::network::PodNetInfo {
                    netns_path,
                    holder_pid,
                    ip: pod.network_ip,
                });
        if pod.runtime_handler == "runc" {
            self.release_pod_resources(
                id,
                network.as_ref(),
                pod.pidns_holder_pid,
                pod.ipc_holder_pid,
                pod.userns.is_some(),
                pod.agent_expires_at.is_some(),
            )
            .await?;
        }
        Ok(())
    }

    async fn stats_response(
        &self,
        container_id: &str,
    ) -> Result<crate::proto::runtime::v1::ContainerStats, Status> {
        let c = self
            .container_manager
            .get_container_state(container_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| Status::not_found(format!("container {} not found", container_id)))?;

        if c.sandbox_kind == "vm" {
            return self.guest_container_stats(&c).await;
        }
        self.local_container_stats(&c).await
    }

    /// Native pod CPU and memory totals sum the sandbox's live containers.
    async fn pod_stats_response(
        &self,
        pod_id: &str,
    ) -> Result<crate::proto::runtime::v1::PodSandboxStats, Status> {
        use crate::proto::runtime::v1 as rt;
        let pod = self
            .pod_manager
            .get_pod_state(pod_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| Status::not_found(format!("pod {} not found", pod_id)))?;

        if pod.runtime_handler == "vm" {
            return self.guest_pod_stats(&pod).await;
        }

        let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let mut containers = Vec::new();
        let mut cpu_total = 0u64;
        let mut mem_total = 0u64;
        let mut mem_usage = Some(0u64);
        for cid in &pod.containers {
            match self.stats_response(cid).await {
                Ok(s) => {
                    if let Some(u) = s
                        .cpu
                        .as_ref()
                        .and_then(|cpu| cpu.usage_core_nano_seconds.as_ref())
                    {
                        cpu_total = cpu_total.saturating_add(u.value);
                    }
                    if let Some(w) = s
                        .memory
                        .as_ref()
                        .and_then(|mem| mem.working_set_bytes.as_ref())
                    {
                        mem_total = mem_total.saturating_add(w.value);
                    }
                    mem_usage = mem_usage
                        .zip(s.memory.as_ref().and_then(|mem| mem.usage_bytes.as_ref()))
                        .map(|(total, usage)| total.saturating_add(usage.value));
                    containers.push(s);
                }
                Err(status)
                    if matches!(
                        status.code(),
                        tonic::Code::NotFound | tonic::Code::FailedPrecondition
                    ) => {}
                Err(_) => mem_usage = None,
            }
        }
        // Kubelet checks total usage before shrinking a Pod's memory limit.
        // Publish it only when every active runtime sample supplied a value.
        let mem_usage = mem_usage.filter(|_| !containers.is_empty());

        Ok(rt::PodSandboxStats {
            attributes: Some(stats::pod_attributes(&pod)),
            linux: Some(rt::LinuxPodSandboxStats {
                cpu: Some(rt::CpuUsage {
                    timestamp: now,
                    usage_core_nano_seconds: Some(rt::UInt64Value { value: cpu_total }),
                    usage_nano_cores: None,
                    psi: None,
                }),
                memory: Some(rt::MemoryUsage {
                    timestamp: now,
                    working_set_bytes: Some(rt::UInt64Value { value: mem_total }),
                    available_bytes: None,
                    usage_bytes: mem_usage.map(|value| rt::UInt64Value { value }),
                    rss_bytes: None,
                    page_faults: None,
                    major_page_faults: None,
                    psi: None,
                }),
                network: None,
                process: Some(rt::ProcessUsage {
                    timestamp: now,
                    process_count: Some(rt::UInt64Value {
                        value: containers.len() as u64,
                    }),
                }),
                containers,
                io: None,
            }),
            windows: None,
        })
    }
}

impl NautilusRuntimeService {
    async fn run_sandbox(
        &self,
        req: RunPodSandboxRequest,
        standalone: bool,
    ) -> Result<Response<RunPodSandboxResponse>, Status> {
        let mut config = req
            .config
            .ok_or_else(|| Status::invalid_argument("Pod sandbox config is required"))?;

        let agent_expires_at = self.constrain_agent_sandbox(
            &mut config,
            standalone,
            &self.sandbox_registry.canonical(&req.runtime_handler),
        )?;
        let userns = validate_user_namespace(
            config
                .linux
                .as_ref()
                .and_then(|linux| linux.security_context.as_ref())
                .and_then(|sc| sc.namespace_options.as_ref()),
        )
        .map_err(|(code, msg)| Status::new(code, msg))?;

        let managed_vm =
            req.runtime_handler == "vm" && self._config.runtime.sandboxes.vm_workloads_enabled;
        if managed_vm {
            if !self._config.runtime.runc.systemd_cgroup {
                return Err(Status::failed_precondition(
                    "VM workloads require the systemd cgroup driver",
                ));
            }
            validate_vm_pod(&config, &self._config)
                .map_err(|(code, msg)| Status::new(code, msg))?;
        } else {
            self.sandbox_registry
                .resolve(&req.runtime_handler)
                .map_err(Status::from)?;
        }
        let metadata = config
            .metadata
            .ok_or_else(|| Status::invalid_argument("Pod metadata is required"))?;

        // Multi-sandbox routing: resolve the requested RuntimeClass handler up
        // front and reject unknown ones, per the CRI spec contract.
        let handler = self.sandbox_registry.canonical(&req.runtime_handler);

        if let Some(ids) = userns {
            if handler != "runc"
                || !self
                    .userns_pool()
                    .await
                    .is_some_and(|pool| pool.contains(ids))
            {
                return Err(Status::failed_precondition(
                    "Pod ID range unavailable on this handler",
                ));
            }
            if config.linux.as_ref().is_some_and(|l| {
                l.security_context.as_ref().is_some_and(|sc| sc.privileged)
                    || l.sysctls.keys().any(|k| {
                        matches!(
                            crate::network::sysctl::scope_of(k),
                            crate::network::sysctl::Scope::Other
                        )
                    })
            }) {
                return Err(Status::invalid_argument(
                    "mapped Pod cannot use privileged or host settings",
                ));
            }
        }
        if let Some(value) = config.annotations.get(crate::runtime::pod::POD_BUDGET) {
            if handler != "vm" || value != "true" {
                return Err(Status::invalid_argument(
                    "nautilus.io/vm-pod-limits requires true and the vm handler",
                ));
            }
            let resources = config
                .linux
                .as_ref()
                .and_then(|l| l.resources.as_ref())
                .ok_or_else(|| Status::invalid_argument("missing VM Pod resources"))?;
            PodResources::budget(resources)?;
        }
        let vm_resources = if handler == "vm" {
            Some(
                crate::vm::resources::VmResources::from_cri(config.linux.as_ref()).map_err(
                    |e| {
                        if e.kind() == std::io::ErrorKind::Unsupported {
                            Status::unimplemented(e.to_string())
                        } else {
                            Status::invalid_argument(e.to_string())
                        }
                    },
                )?,
            )
        } else {
            None
        };

        // P1b: in-process policy gate before any pod resources are touched.
        {
            use crate::policy::PolicyRequest;
            self.policy
                .enforce(&PolicyRequest {
                    hook: "run_pod_sandbox",
                    pod_id: &metadata.uid,
                    container_id: "",
                    runtime_handler: &handler,
                    image: "",
                    labels: &config.labels,
                    annotations: &config.annotations,
                    args: &[],
                })
                .await
                .map_err(Status::from)?;
        }

        // Sandbox sysctls (runc only): validate up front for fast, clear
        // errors; the holder applies them inside the fresh netns.
        let sysctls: Vec<(String, String)> = if handler == "runc" {
            let map = config
                .linux
                .as_ref()
                .map(|l| l.sysctls.clone())
                .unwrap_or_default();
            let v: Vec<(String, String)> = map.into_iter().collect();
            for (k, _) in &v {
                crate::network::sysctl::validate_sysctl_key(k)
                    .map_err(|e| Status::invalid_argument(e.to_string()))?;
            }
            v
        } else {
            Vec::new()
        };

        // hostNetwork is a pod-scoped request (CRI): no CNI netns for the
        // sandbox, and containers keep the host network stack. Same for
        // pid/ipc NODE modes: containers inherit the host namespaces.
        let node_mode = crate::proto::runtime::v1::NamespaceMode::Node as i32;
        let pod_ns = config
            .linux
            .as_ref()
            .and_then(|l| l.security_context.as_ref())
            .and_then(|sc| sc.namespace_options.as_ref());
        let pod_host_network = pod_ns.is_some_and(|n| n.network() as i32 == node_mode);
        let pod_host_pid = pod_ns.is_some_and(|n| n.pid() as i32 == node_mode);
        use crate::core::state::NativeIpc;
        let pod_host_ipc = pod_ns.is_some_and(|n| n.ipc() as i32 == node_mode);
        let ipc = if handler == "runc" {
            match NamespaceMode::try_from(pod_ns.map_or(0, |n| n.ipc)) {
                Ok(NamespaceMode::Container) => NativeIpc::Container,
                Ok(NamespaceMode::Pod) => NativeIpc::Pod,
                Ok(NamespaceMode::Node) => NativeIpc::Node,
                _ => return Err(Status::invalid_argument("unsupported Pod IPC mode")),
            }
        } else {
            NativeIpc::Legacy
        };

        let dns = config.dns_config.as_ref();
        let pod_id = self
            .pod_manager
            .reserve_pod(crate::core::state::PodState {
                attempt: metadata.attempt,
                namespace: metadata.namespace,
                name: metadata.name,
                uid: metadata.uid,
                standalone,
                agent_expires_at,
                runtime_handler: handler.clone(),
                sandbox_resources: matches!(handler.as_str(), "vm" | "runc").then(|| {
                    PodResources {
                        resources: config.linux.as_ref().and_then(|v| v.resources.clone()),
                        overhead: config.linux.as_ref().and_then(|v| v.overhead.clone()),
                    }
                }),
                labels: config.labels,
                annotations: config.annotations,
                log_directory: config.log_directory,
                hostname: config.hostname,
                dns_servers: dns.map(|d| d.servers.clone()).unwrap_or_default(),
                dns_searches: dns.map(|d| d.searches.clone()).unwrap_or_default(),
                dns_options: dns.map(|d| d.options.clone()).unwrap_or_default(),
                privileged: config
                    .linux
                    .as_ref()
                    .and_then(|l| l.security_context.as_ref())
                    .is_some_and(|sc| sc.privileged),
                userns,
                host_network: pod_host_network,
                host_pid: pod_host_pid,
                host_ipc: pod_host_ipc,
                ipc,
                cgroup_parent: config
                    .linux
                    .as_ref()
                    .map(|l| l.cgroup_parent.clone())
                    .unwrap_or_default(),
                ..Default::default()
            })
            .await
            .map_err(Status::from)?;

        let queued = std::time::Instant::now();
        let _guard = self.pod_manager.operation_guard(&pod_id).await;
        if managed_vm {
            tracing::debug!(%pod_id, queue_us=queued.elapsed().as_micros() as u64, "VM operation lock");
        }
        // A concurrent removal can observe the initial Pending record first.
        if self
            .pod_manager
            .get_pod_state(&pod_id)
            .await
            .map_err(Status::from)?
            .is_none()
        {
            return Err(Status::aborted("sandbox removed during setup"));
        }
        if let Some(resources) = vm_resources {
            let id = pod_id.clone();
            let manager = self.pod_manager.clone();
            let dns = config.dns_config;
            let health = self.vm_ready.clone();
            let (reply, receive) = tokio::sync::oneshot::channel();
            // A canceled RPC must not abandon an in-flight CNI plugin. Keep
            // the guard through completion and unwind an unclaimed result.
            tokio::spawn(crate::telemetry::inherit(async move {
                let _guard = _guard;
                let result = manager
                    .create_vm_network_locked(&id, metadata.attempt, dns.as_ref(), &resources)
                    .await;
                if result.is_ok() && !reply.is_closed() {
                    if reply.send(Ok(())).is_ok() {
                        return;
                    }
                    if let Err(e) = manager.rollback_vm_locked(&id).await {
                        tracing::warn!(pod_id=%id, %e, "unclaimed VM retained for cleanup");
                    }
                    return;
                }
                // A Pod may request more resources than this node can supply.
                // Recheck with the fixed probe before withdrawing the handler.
                if result.is_err() && health.ready.load(std::sync::atomic::Ordering::Acquire) {
                    health.recheck.notify_one();
                }
                let cleanup = manager.rollback_vm_locked(&id).await;
                let error = match (result, cleanup) {
                    (Err(e), Ok(())) => Status::from(e),
                    (Err(e), Err(other)) => {
                        Status::internal(format!("{e}; sandbox {id} cleanup failed: {other}"))
                    }
                    (Ok(()), Err(e)) => Status::from(e),
                    (Ok(()), Ok(())) => Status::cancelled("VM request canceled"),
                };
                let _ = reply.send(Err(error));
            }));
            receive
                .await
                .map_err(|_| Status::internal("VM setup task stopped"))??;
            if let Some(end) = agent_expires_at {
                self.watch_agent(pod_id.clone(), end);
            }
            return Ok(Response::new(RunPodSandboxResponse {
                pod_sandbox_id: pod_id,
            }));
        }
        let mut ipc_pid = None;
        let mut pause_pid = None;
        let mut network = None;
        let setup: Result<(), Status> = async {
            if handler == "runc" {
                // Route sysctls by namespace scope: net.* go to the netns holder,
                // IPC-scoped ones to a dedicated pod IPC namespace, the rest are
                // applied host-wide (best effort) before anything is created.
                let mut net_scoped = Vec::new();
                let mut ipc_scoped = Vec::new();
                for (k, v) in sysctls {
                    match crate::network::sysctl::scope_of(&k) {
                        crate::network::sysctl::Scope::Net => net_scoped.push((k, v)),
                        crate::network::sysctl::Scope::Ipc => ipc_scoped.push((k, v)),
                        crate::network::sysctl::Scope::Other => {
                            use std::path::Path;
                            let rel = k.replace('.', "/");
                            if let Err(e) =
                                std::fs::write(Path::new("/proc/sys").join(rel), format!("{v}\n"))
                            {
                                tracing::warn!(key=%k, error=%e, "host-scope sysctl apply failed");
                            }
                        }
                    }
                }
                if let Some(ids) = userns {
                    crate::sandbox::userns::pin(&pod_id, ids)
                        .await
                        .map_err(Status::from)?;
                }
                if ipc != NativeIpc::Pod && !ipc_scoped.is_empty() {
                    return Err(Status::invalid_argument("IPC sysctls require Pod IPC"));
                }
                if ipc == NativeIpc::Pod {
                    ipc_pid = Some(
                        crate::network::podnet::create_pod_ipcns(
                            &pod_id,
                            &ipc_scoped,
                            userns.is_some(),
                        )
                        .await
                        .map_err(Status::from)?,
                    );
                    self.pod_manager
                        .set_pod_ipc(&pod_id, ipc_pid)
                        .await
                        .map_err(Status::from)?;
                    crate::runtime::ipc::create(&pod_id)?;
                }
                if !pod_host_pid {
                    pause_pid = Some(
                        crate::network::podnet::create_pod_pidns(&pod_id, userns.is_some())
                            .await
                            .map_err(Status::from)?,
                    );
                    self.pod_manager
                        .set_pod_pidns(&pod_id, pause_pid)
                        .await
                        .map_err(Status::from)?;
                }
                if !pod_host_network {
                    network = if agent_expires_at.is_some() {
                        self.pod_net.reserve_isolated(&pod_id, &[], false).await?
                    } else {
                        self.pod_net
                            .reserve(&pod_id, &net_scoped, userns.is_some())
                            .await?
                    };
                }
                if let Some(info) = network.as_mut() {
                    self.pod_manager
                        .set_pod_network(&pod_id, &info.netns_path, "", info.holder_pid)
                        .await
                        .map_err(Status::from)?;
                    if agent_expires_at.is_some() {
                        return self
                            .pod_manager
                            .start_pod_locked(&pod_id)
                            .await
                            .map_err(Status::from);
                    }
                    self.pod_net
                        .attach(&pod_id, info)
                        .await
                        .map_err(Status::from)?;
                    self.pod_manager
                        .set_pod_network(&pod_id, &info.netns_path, &info.ip, info.holder_pid)
                        .await
                        .map_err(Status::from)?;
                    // Sandbox-level port publishing (CRI path): kubelet/critest
                    // declare mappings in the sandbox config, keyed to the pod.
                    let pm: Vec<crate::network::publish::PortMapping> = config
                        .port_mappings
                        .iter()
                        .filter(|m| m.host_port > 0 && m.container_port > 0)
                        .map(|m| crate::network::publish::PortMapping {
                            host_ip: m.host_ip.clone(),
                            host_port: m.host_port as u16,
                            ctr_port: m.container_port as u16,
                            proto: match m.protocol() {
                                crate::proto::runtime::v1::Protocol::Udp => "udp".to_string(),
                                _ => "tcp".to_string(),
                            },
                        })
                        .collect();
                    if !pm.is_empty() {
                        crate::network::publish::apply(&info.ip, &pod_id, &pm)
                            .await
                            .map_err(Status::from)?;
                    }
                }
            }
            self.pod_manager
                .start_pod_locked(&pod_id)
                .await
                .map_err(Status::from)
        }
        .await;
        if let Err(error) = setup {
            self.release_pod_resources(
                &pod_id,
                network.as_ref(),
                pause_pid,
                ipc_pid,
                userns.is_some(),
                agent_expires_at.is_some(),
            )
            .await
            .map_err(|cleanup| {
                Status::internal(format!(
                    "{error}; sandbox {pod_id} retained for cleanup: {cleanup}"
                ))
            })?;
            self.pod_manager
                .remove_pod_locked(&pod_id)
                .await
                .map_err(|cleanup| {
                    Status::internal(format!(
                        "{error}; failed to remove incomplete sandbox {pod_id}: {cleanup}"
                    ))
                })?;
            return Err(error);
        }

        if let Some(end) = agent_expires_at {
            self.watch_agent(pod_id.clone(), end);
        }
        Ok(Response::new(RunPodSandboxResponse {
            pod_sandbox_id: pod_id,
        }))
    }

    #[allow(clippy::result_large_err)] // Keep the CRI status type across the deadline.
    async fn create_workload(&self, req: CreateContainerRequest) -> Result<String, Status> {
        // A plugin may query or attempt to use the pending sandbox during
        // admission. Do not block that RPC behind the hook's own Pod lock.
        if self._state_manager.nri.get().is_some()
            && self
                .pod_manager
                .get_pod_state(&req.pod_sandbox_id)
                .await?
                .is_some_and(|p| p.status == PodStatus::Pending)
        {
            return Err(Status::failed_precondition("pod sandbox is not ready"));
        }
        let guard = self.pod_manager.operation_guard(&req.pod_sandbox_id).await;
        self.create_locked(req, Arc::new(guard)).await
    }

    async fn create_locked(
        &self,
        req: CreateContainerRequest,
        _guard: Arc<tokio::sync::OwnedMutexGuard<()>>,
    ) -> Result<String, Status> {
        let mut config = req
            .config
            .ok_or_else(|| Status::invalid_argument("Container config is required"))?;

        let metadata = config
            .metadata
            .clone()
            .ok_or_else(|| Status::invalid_argument("Container metadata is required"))?;
        let image = config
            .image
            .clone()
            .ok_or_else(|| Status::invalid_argument("Container image is required"))?;

        // P1b: in-process policy gate before any resource work.
        self.policy
            .enforce(&crate::policy::PolicyRequest {
                hook: "create_container",
                pod_id: &req.pod_sandbox_id,
                container_id: "",
                runtime_handler: "",
                image: &image.image,
                labels: &config.labels,
                annotations: &config.annotations,
                args: &config.args,
            })
            .await
            .map_err(Status::from)?;

        // Inherit the sandbox backend from the pod this container joins.
        let pod = self
            .pod_manager
            .get_pod_state(&req.pod_sandbox_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| {
                Status::not_found(format!("pod sandbox {} not found", req.pod_sandbox_id))
            })?;

        if pod.status != PodStatus::Running {
            return Err(Status::failed_precondition("pod sandbox is not ready"));
        }

        self.constrain_agent(&pod, &mut config).await?;
        if matches!(pod.runtime_handler.as_str(), "wasi" | "wasm") && config.tty {
            return Err(Status::unimplemented("WASI workloads do not support TTY"));
        }
        if pod.runtime_handler == "vm" {
            validate_vm_container(&config).map_err(|(code, msg)| Status::new(code, msg))?;
        }
        if !config.cdi_devices.is_empty() {
            if self.sandbox_registry.canonical(&pod.runtime_handler) != "runc"
                || pod.userns.is_some()
                || !config.devices.is_empty()
            {
                return Err(Status::unimplemented(
                    "CDI requires native OCI without user mappings or legacy devices",
                ));
            }
            if self._config.cdi.is_none() {
                return Err(Status::failed_precondition("CDI is disabled on this node"));
            }
        }
        if pod.userns.is_some() && !config.devices.is_empty() {
            return Err(Status::unimplemented(
                "mapped Pods do not support host devices",
            ));
        }
        let strict_groups = if let Some(sc) = config
            .linux
            .as_ref()
            .and_then(|l| l.security_context.as_ref())
        {
            let requested = validate_user_namespace(sc.namespace_options.as_ref())
                .map_err(|(code, msg)| Status::new(code, msg))?;
            if (sc
                .namespace_options
                .as_ref()
                .is_some_and(|ns| ns.userns_options.is_some())
                && requested != pod.userns)
                || (pod.userns.is_some()
                    && (sc.privileged
                        || sc
                            .namespace_options
                            .as_ref()
                            .is_some_and(|ns| !isolated_namespaces(ns))))
            {
                return Err(Status::invalid_argument(
                    "container conflicts with Pod user namespace",
                ));
            }
            if sc
                .supplemental_groups
                .iter()
                .copied()
                .chain(
                    sc.run_as_user
                        .iter()
                        .chain(&sc.run_as_group)
                        .map(|v| v.value),
                )
                .any(|id| !(0..i64::from(u32::MAX)).contains(&id))
            {
                return Err(Status::invalid_argument("invalid Linux user or group ID"));
            }
            SupplementalGroupsPolicy::try_from(sc.supplemental_groups_policy)
                .map_err(|_| Status::invalid_argument("unknown supplemental groups policy"))?
                == SupplementalGroupsPolicy::Strict
        } else {
            false
        };
        if strict_groups && matches!(pod.runtime_handler.as_str(), "wasi" | "wasm") {
            return Err(Status::unimplemented(
                "WASI does not have a Linux process identity",
            ));
        }

        // CRI resource constraints → backend-agnostic limits.
        let resources = config
            .linux
            .as_ref()
            .and_then(|l| l.resources.as_ref())
            .map(|r| crate::sandbox::ResourceLimits {
                cpu_period: r.cpu_period,
                cpu_quota: r.cpu_quota,
                cpu_shares: r.cpu_shares,
                cpuset_cpus: r.cpuset_cpus.clone(),
                cpuset_mems: r.cpuset_mems.clone(),
                memory_limit_in_bytes: r.memory_limit_in_bytes,
                oom_score_adj: r.oom_score_adj as i32,
                native_disable_swap: false,
                native_oom_group: None,
                guest_unified: if pod.runtime_handler == "vm" {
                    r.unified.clone()
                } else {
                    Default::default()
                },
                guest_no_hugepages: if pod.runtime_handler == "vm" {
                    r.hugepage_limits
                        .iter()
                        .map(|p| p.page_size.clone())
                        .collect()
                } else {
                    Vec::new()
                },
            });

        // CRI security context → per-container overrides.
        tracing::info!(
            has_linux = config.linux.is_some(),
            has_secctx = config
                .linux
                .as_ref()
                .and_then(|l| l.security_context.as_ref())
                .is_some(),
            runas_uid = config
                .linux
                .as_ref()
                .and_then(|l| l.security_context.as_ref())
                .and_then(|sc| sc.run_as_user.as_ref())
                .map(|v| v.value)
                .unwrap_or(-1),
            apparmor_ptype = config
                .linux
                .as_ref()
                .and_then(|l| l.security_context.as_ref())
                .and_then(|sc| sc.apparmor.as_ref().map(|a| a.profile_type)),
            apparmor_ref = config
                .linux
                .as_ref()
                .and_then(|l| l.security_context.as_ref())
                .and_then(|sc| sc.apparmor.as_ref().map(|a| a.localhost_ref.clone())),
            "container security probe"
        );
        let security = config
            .linux
            .as_ref()
            .and_then(|l| l.security_context.as_ref())
            .map(|sc| crate::sandbox::ContainerSecurity {
                cdi_devices: Vec::new(),
                no_new_privs: sc.no_new_privs,
                readonly_rootfs: sc.readonly_rootfs,
                seccomp_profile_path: {
                    use crate::proto::runtime::v1::security_profile::ProfileType;
                    // New SecurityProfile field wins; the deprecated
                    // seccomp_profile_path string is the fallback.
                    let from_struct = match sc.seccomp.as_ref() {
                        Some(p) if p.profile_type == ProfileType::Localhost as i32 => {
                            p.localhost_ref.trim_end_matches('/').to_string()
                        }
                        Some(p) if p.profile_type == ProfileType::Unconfined as i32 => {
                            "unconfined".to_string()
                        }
                        Some(_) => "runtime/default".to_string(), // RuntimeDefault or empty
                        None => String::new(),
                    };
                    #[allow(deprecated)] // intentional fallback for old clients
                    let from_deprecated = sc.seccomp_profile_path.clone();
                    if !from_struct.is_empty() {
                        from_struct
                    } else if from_deprecated.is_empty() {
                        String::new()
                    } else {
                        from_deprecated
                    }
                },
                apparmor_profile: {
                    use crate::proto::runtime::v1::security_profile::ProfileType;
                    // New-style SecurityProfile field wins; deprecated
                    // `apparmor_profile` string is the fallback and uses the
                    // same `localhost/<name>` or `runtime/default` refs.
                    let from_struct = match sc.apparmor.as_ref() {
                        Some(a) if a.profile_type == ProfileType::Localhost as i32 => a
                            .localhost_ref
                            .trim_start_matches("localhost/")
                            .trim_end_matches('/')
                            .to_string(),
                        Some(a) if a.profile_type == ProfileType::RuntimeDefault as i32 => {
                            "runtime/default".to_string()
                        }
                        _ => String::new(),
                    };
                    #[allow(deprecated)] // intentional fallback for old clients
                    let from_deprecated = sc.apparmor_profile.clone();
                    if !from_struct.is_empty() {
                        from_struct
                    } else if let Some(name) = from_deprecated.strip_prefix("localhost/") {
                        name.trim_end_matches('/').to_string()
                    } else if from_deprecated == "runtime/default" {
                        "runtime/default".to_string()
                    } else {
                        from_deprecated
                    }
                },
                run_as_uid: sc.run_as_user.as_ref().map(|v| v.value as u32),
                run_as_gid: sc.run_as_group.as_ref().map(|v| v.value as u32),
                run_as_name: sc.run_as_username.clone(),
                supplemental_groups: sc.supplemental_groups.iter().map(|g| *g as u32).collect(),
                add_capabilities: sc
                    .capabilities
                    .as_ref()
                    .map(|c| c.add_capabilities.clone())
                    .unwrap_or_default(),
                drop_capabilities: sc
                    .capabilities
                    .as_ref()
                    .map(|c| c.drop_capabilities.clone())
                    .unwrap_or_default(),
                privileged: sc.privileged,
                masked_paths: sc.masked_paths.clone(),
                readonly_paths: sc.readonly_paths.clone(),
                host_network: sc
                    .namespace_options
                    .as_ref()
                    .map(|n| n.network() == crate::proto::runtime::v1::NamespaceMode::Node)
                    .unwrap_or(false),
                host_pid: sc
                    .namespace_options
                    .as_ref()
                    .map(|n| n.pid() == crate::proto::runtime::v1::NamespaceMode::Node)
                    .unwrap_or(false),
                host_ipc: sc
                    .namespace_options
                    .as_ref()
                    .map(|n| n.ipc() == crate::proto::runtime::v1::NamespaceMode::Node)
                    .unwrap_or(false),
                private_ipc: sc
                    .namespace_options
                    .as_ref()
                    .is_some_and(|n| n.ipc() == NamespaceMode::Container),
                share_pod_pid: false, // resolved after the parse (mode defaults)
            });

        if pod.runtime_handler == "runc" {
            if let Some(ns) = config
                .linux
                .as_ref()
                .and_then(|l| l.security_context.as_ref())
                .and_then(|s| s.namespace_options.as_ref())
            {
                match NamespaceMode::try_from(ns.ipc) {
                    Ok(NamespaceMode::Node) if !pod.host_ipc => {
                        return Err(Status::permission_denied("sandbox does not allow host IPC"))
                    }
                    Ok(NamespaceMode::Container) if pod.host_ipc => {
                        return Err(Status::invalid_argument(
                            "private IPC conflicts with host IPC",
                        ))
                    }
                    Ok(NamespaceMode::Target) | Err(_) => {
                        return Err(Status::invalid_argument("unsupported container IPC mode"))
                    }
                    _ => {}
                }
            }
        }

        // A sandbox permits privileged containers. Only the individual
        // container's security context can request those privileges.
        if !pod.privileged && security.as_ref().is_some_and(|s| s.privileged) {
            return Err(Status::permission_denied(
                "sandbox does not allow privileged containers",
            ));
        }
        let mut security = security;

        // CRI validation: run_as_group without run_as_user must error.
        if let Some(sc) = config
            .linux
            .as_ref()
            .and_then(|l| l.security_context.as_ref())
        {
            if sc.run_as_user.is_some() && !sc.run_as_username.is_empty() {
                return Err(Status::invalid_argument(
                    "run_as_user and run_as_username are mutually exclusive",
                ));
            }
            if sc.run_as_group.is_some()
                && sc.run_as_user.is_none()
                && sc.run_as_username.is_empty()
            {
                return Err(Status::invalid_argument(
                    "run_as_group must not be specified without run_as_user or run_as_username",
                ));
            }
        }

        // CRI pid namespace mode: NODE = host, CONTAINER = fresh per
        // container, POD/absent = join the pod's shared PID namespace.
        let pid_node = config
            .linux
            .as_ref()
            .and_then(|l| l.security_context.as_ref())
            .and_then(|sc| sc.namespace_options.as_ref())
            .is_some_and(|n| n.pid() == crate::proto::runtime::v1::NamespaceMode::Node);
        let pid_container = config
            .linux
            .as_ref()
            .and_then(|l| l.security_context.as_ref())
            .and_then(|sc| sc.namespace_options.as_ref())
            .is_some_and(|n| n.pid() == crate::proto::runtime::v1::NamespaceMode::Container);
        let share_pod_pid = !pid_node && !pid_container;

        // hostNetwork / pid / ipc NODE modes are pod-scoped: containers of
        // such sandboxes stay on the host namespaces even when their own
        // config is silent.
        tracing::debug!(
            pod_host_network = pod.host_network,
            pod_host_pid = pod.host_pid,
            pod_host_ipc = pod.host_ipc,
            "pod namespace-mode inheritance probe"
        );
        if pod.host_network || pod.host_pid || pod.host_ipc {
            let share_pod_pid = security.as_ref().is_some_and(|s| s.share_pod_pid);
            security = Some(match security {
                Some(mut sec) => {
                    sec.host_network |= pod.host_network;
                    sec.host_pid |= pod.host_pid;
                    sec.host_ipc |= pod.host_ipc;
                    sec
                }
                None => crate::sandbox::ContainerSecurity {
                    host_network: pod.host_network,
                    host_pid: pod.host_pid,
                    host_ipc: pod.host_ipc,
                    share_pod_pid,
                    ..Default::default()
                },
            });
        }
        // Record the resolved pid mode on the security context (default true
        // for containers without a security context: pid=POD).
        match security.as_mut() {
            Some(sec) => sec.share_pod_pid = share_pod_pid,
            None => {
                security = Some(crate::sandbox::ContainerSecurity {
                    share_pod_pid,
                    ..Default::default()
                });
            }
        }

        if let Some(sec) = &mut security {
            sec.cdi_devices = config.cdi_devices.into_iter().map(|d| d.name).collect();
        }

        // CRI envs → key/value map; backends merge them over image config env.
        // (The vendored proto types value as bytes; treat it as UTF-8.)
        let env: HashMap<String, String> = config
            .envs
            .into_iter()
            .map(|kv| (kv.key, String::from_utf8_lossy(&kv.value).to_string()))
            .collect();

        // AppArmor parity: a named profile that is not loaded on the node
        // must fail container creation (critest expects an error), instead of
        // silently starting unconfined.
        if let Some(sec) = security.as_ref() {
            if !sec.apparmor_profile.is_empty()
                && !crate::sandbox::spec::apparmor_profile_loaded(&sec.apparmor_profile)
            {
                return Err(Status::invalid_argument(format!(
                    "apparmor profile '{}' is not loaded",
                    sec.apparmor_profile
                )));
            }
        }

        let content = self.images.content_lease().await;
        let mut volumes = Vec::with_capacity(config.mounts.len());
        for mount in config.mounts {
            let recursive = mount.recursive_read_only
                && self.sandbox_registry.canonical(&pod.runtime_handler) == "runc"
                && self.native_recursive_read_only().await;
            volumes.push(
                mounts::from_cri(
                    mount,
                    &pod.runtime_handler,
                    &self.images,
                    recursive,
                    pod.userns,
                )
                .await?,
            );
        }
        let workspace = self.reserve_workspace(&volumes, &pod).await?;
        let image_ref = self
            .images
            .workload_reference(&image.image)
            .await
            .map_err(Status::from)?;
        let container_manager = self.container_manager.clone();
        let pod_manager = self.pod_manager.clone();
        let (reply, receive) = tokio::sync::oneshot::channel();
        // Blocking rootfs preparation can outlive the RPC. Keep the Pod locked
        // until the container is linked or an unclaimed result is removed.
        tokio::spawn(crate::telemetry::inherit(async move {
            let _guard = _guard;
            let _workspace = workspace;
            let _content = content;
            let result = async {
                let container_id = container_manager
                    .create_with_process_options(crate::runtime::container::CreateWorkload {
                        pod_id: &req.pod_sandbox_id,
                        name: &metadata.name,
                        image: &image_ref,
                        sandbox_kind: &pod.runtime_handler,
                        command: config.command,
                        args: config.args,
                        log_path: &config.log_path,
                        volumes,
                        env,
                        resources,
                        security,
                        labels: config.labels,
                        annotations: config.annotations,
                        stdin: config.stdin,
                        working_dir: &config.working_dir,
                        strict_groups,
                        tty: config.tty,
                        stdin_once: config.stdin_once,
                        attempt: metadata.attempt,
                    })
                    .await
                    .map_err(Status::from)?;
                if let Err(error) = pod_manager
                    .add_container_to_pod(&req.pod_sandbox_id, &container_id)
                    .await
                {
                    container_manager.remove_container(&container_id).await?;
                    return Err(Status::from(error));
                }
                Ok(container_id)
            }
            .await;
            if let Err(Ok(container_id)) = reply.send(result) {
                let cleanup = async {
                    container_manager.remove_container(&container_id).await?;
                    pod_manager
                        .remove_container_from_pod(&req.pod_sandbox_id, &container_id)
                        .await
                }
                .await;
                if let Err(error) = cleanup {
                    tracing::warn!(%container_id, %error, "unclaimed container cleanup failed");
                }
            }
        }));
        receive
            .await
            .map_err(|_| Status::internal("container creation task stopped"))?
    }
}

#[tonic::async_trait]
impl RuntimeService for NautilusRuntimeService {
    async fn version(
        &self,
        _request: Request<VersionRequest>,
    ) -> Result<Response<VersionResponse>, Status> {
        version::version(_request).await
    }

    async fn run_pod_sandbox(
        &self,
        request: Request<RunPodSandboxRequest>,
    ) -> Result<Response<RunPodSandboxResponse>, Status> {
        let standalone = includes_standalone(&request);
        let req = request.into_inner();
        let admission = self._state_manager.nri.get().is_some()
            && self.sandbox_registry.canonical(&req.runtime_handler) == "runc";
        if !standalone && !admission && self._config.runtime.runc.userns_range.is_none() {
            return self.run_sandbox(req, false).await;
        }

        // Keep cleanup alive if a client leaves during admission or a standalone run.
        let runtime = self.clone();
        let (reply, receive) = tokio::sync::oneshot::channel();
        tokio::spawn(crate::telemetry::inherit(async move {
            let result = runtime.run_sandbox(req, standalone).await;
            if let Err(Ok(response)) = reply.send(result) {
                let id = response.into_inner().pod_sandbox_id;
                if let Err(error) = runtime
                    .remove_pod_sandbox(Request::new(RemovePodSandboxRequest {
                        pod_sandbox_id: id.clone(),
                    }))
                    .await
                {
                    tracing::warn!(pod_id = %id, %error, "unclaimed sandbox retained for cleanup");
                }
            }
        }));
        receive
            .await
            .map_err(|_| Status::internal("sandbox setup task stopped"))?
    }

    async fn stop_pod_sandbox(
        &self,
        request: Request<StopPodSandboxRequest>,
    ) -> Result<Response<StopPodSandboxResponse>, Status> {
        let req = request.into_inner();
        let _guard = self.pod_manager.operation_guard(&req.pod_sandbox_id).await;

        self.stop_sandbox(&req.pod_sandbox_id).await?;

        Ok(Response::new(StopPodSandboxResponse {}))
    }

    async fn remove_pod_sandbox(
        &self,
        request: Request<RemovePodSandboxRequest>,
    ) -> Result<Response<RemovePodSandboxResponse>, Status> {
        let only_implicit_empty = request
            .metadata()
            .contains_key("nautilus-if-implicit-empty");
        let id = request.into_inner().pod_sandbox_id;
        let _guard = self.pod_manager.operation_guard(&id).await;
        if let Some(pod) = self
            .pod_manager
            .get_pod_state(&id)
            .await
            .map_err(Status::from)?
        {
            if only_implicit_empty
                && (pod.namespace != "ctl"
                    || pod.labels.get("nautilus.ctl").map(String::as_str) != Some("true")
                    || !self
                        .container_manager
                        .list_containers_in_pod(&id)
                        .await
                        .map_err(Status::from)?
                        .is_empty())
            {
                return Ok(Response::new(RemovePodSandboxResponse {}));
            }
            self.stop_sandbox(&id).await?;
            self.pod_manager
                .remove_pod_locked(&id)
                .await
                .map_err(Status::from)?;
        }
        self.forget_agent(&id);
        self.images.retry_retirements();
        Ok(Response::new(RemovePodSandboxResponse {}))
    }

    async fn pod_sandbox_status(
        &self,
        request: Request<PodSandboxStatusRequest>,
    ) -> Result<Response<PodSandboxStatusResponse>, Status> {
        let req = request.into_inner();
        let pod = self
            .pod_manager
            .get_pod_state(&req.pod_sandbox_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| {
                Status::not_found(format!("pod sandbox {} not found", req.pod_sandbox_id))
            })?;

        let mut state = sandbox_state(&pod.status);
        let mut info = HashMap::new();
        if req.verbose {
            if let Some(resources) = &pod.sandbox_resources {
                info.insert(
                    "nautilus.podResources".into(),
                    serde_json::to_string(resources)
                        .map_err(|e| Status::internal(e.to_string()))?,
                );
            }
        }
        if pod.runtime_handler == "vm"
            && (req.verbose || (pod.vm_attempt.is_some() && pod.status == PodStatus::Running))
        {
            let health = self.pod_manager.observe_vm(&pod).await;
            if !matches!(health, Ok(Some(_))) {
                state = PodSandboxState::SandboxNotready;
            }
            let mut details = match health {
                Ok(Some(id)) => serde_json::json!({ "guestReachable": true, "bootId": id }),
                Ok(None) => serde_json::json!({ "guestReachable": false }),
                Err(error) => {
                    serde_json::json!({ "guestReachable": null, "error": error.to_string() })
                }
            };
            if req.verbose {
                if state == PodSandboxState::SandboxReady
                    && pod.vm_attempt.as_ref().is_some_and(|a| a.guest_pod_limits)
                {
                    let actual = self.pod_manager.guest_budget(&pod, None).await?;
                    details["guestPodLimits"] = serde_json::json!(actual);
                }
                info.insert("nautilus.vm".into(), details.to_string());
            }
        }

        Ok(Response::new(PodSandboxStatusResponse {
            status: Some(pod_status(pod, state)),
            info,
            containers_statuses: Vec::new(),
            timestamp: 0,
        }))
    }

    async fn list_pod_sandbox(
        &self,
        request: Request<ListPodSandboxRequest>,
    ) -> Result<Response<ListPodSandboxResponse>, Status> {
        let include = includes_standalone(&request);
        let req = request.into_inner();
        let pods = self
            .pod_manager
            .list_pods()
            .await
            .map_err(|e| Status::internal(format!("Failed to list pods: {}", e)))?;

        let filter = req.filter.as_ref();
        let candidates = pods.into_iter().filter(|p| {
            !(self._state_manager.nri.get().is_some()
                && p.runtime_handler == "runc"
                && p.status == PodStatus::Pending)
                && (include || !p.standalone)
                && filter.is_none_or(|f| {
                    (f.id.is_empty() || f.id == p.id)
                        && f.label_selector
                            .iter()
                            .all(|(k, v)| p.labels.get(k) == Some(v))
                })
        });
        let items = futures::stream::iter(candidates)
            .map(|mut p| async move {
                if p.vm_attempt.is_some()
                    && p.status == PodStatus::Running
                    && !matches!(self.pod_manager.observe_vm(&p).await, Ok(Some(_)))
                {
                    p.status = PodStatus::Unknown;
                }
                if !matches_sandbox_state(filter.and_then(|f| f.state.as_ref()), &p.status) {
                    return None;
                }
                Some(runtime::v1::PodSandbox {
                    id: p.id,
                    metadata: Some(PodSandboxMetadata {
                        name: p.name,
                        uid: p.uid,
                        namespace: p.namespace,
                        attempt: p.vm_attempt.as_ref().map_or(p.attempt, |a| a.attempt),
                    }),
                    state: sandbox_state(&p.status) as i32,
                    created_at: p.created_at.timestamp_nanos_opt().unwrap_or(0),
                    labels: p.labels,
                    annotations: p.annotations,
                    runtime_handler: p.runtime_handler,
                })
            })
            .buffered(8)
            .filter_map(futures::future::ready)
            .collect()
            .await;

        Ok(Response::new(ListPodSandboxResponse { items }))
    }

    async fn create_container(
        &self,
        request: Request<CreateContainerRequest>,
    ) -> Result<Response<CreateContainerResponse>, Status> {
        let timeout = self._config.cri.request_timeout()?;
        let container_id =
            tokio::time::timeout(timeout, self.create_workload(request.into_inner()))
                .await
                .map_err(|_| {
                    Status::deadline_exceeded(format!(
                        "CreateContainer exceeded cri.request_timeout ({timeout:?})"
                    ))
                })??;
        Ok(Response::new(CreateContainerResponse { container_id }))
    }

    async fn start_container(
        &self,
        request: Request<StartContainerRequest>,
    ) -> Result<Response<StartContainerResponse>, Status> {
        let req = request.into_inner();

        let before = self
            .container_manager
            .get_container_state(&req.container_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| Status::not_found("container not found"))?;
        let _guard = self.pod_manager.operation_guard(&before.pod_id).await;
        let pod = self
            .pod_manager
            .get_pod_state(&before.pod_id)
            .await?
            .filter(|pod| pod.status == PodStatus::Running)
            .ok_or_else(|| Status::failed_precondition("pod sandbox is not ready"))?;
        self.check_agent_image(&pod, &before.image).await?;
        if let Some(c) = self
            .container_manager
            .get_container_state(&req.container_id)
            .await
            .map_err(Status::from)?
        {
            self.policy
                .enforce(&crate::policy::PolicyRequest {
                    hook: "start_container",
                    pod_id: &c.pod_id,
                    container_id: &c.id,
                    runtime_handler: &c.sandbox_kind,
                    image: &c.image,
                    labels: &c.labels,
                    annotations: &c.annotations,
                    args: &[],
                })
                .await
                .map_err(Status::from)?;
        }

        // Keep process activation, committed state and exit observation together
        // even when the caller cancels after the backend has started.
        let manager = self.container_manager.clone();
        let result = tokio::spawn(async move {
            let _guard = _guard;
            manager.start_container(&req.container_id).await
        })
        .await
        .map_err(|e| Status::internal(format!("container startup task stopped: {e}")))?;
        result.map_err(|e| Status::internal(format!("Failed to start container: {e}")))?;

        Ok(Response::new(StartContainerResponse {}))
    }

    async fn stop_container(
        &self,
        request: Request<StopContainerRequest>,
    ) -> Result<Response<StopContainerResponse>, Status> {
        let req = request.into_inner();
        let timeout = if req.timeout > 0 {
            Some(req.timeout as u64)
        } else {
            None
        };

        if let Some(before) = self
            .container_manager
            .get_container_state(&req.container_id)
            .await
            .map_err(Status::from)?
        {
            let _guard = self.pod_manager.operation_guard(&before.pod_id).await;
            if self
                .container_manager
                .get_container_state(&req.container_id)
                .await
                .map_err(Status::from)?
                .is_some_and(|c| {
                    c.status == ContainerStatus::Running
                        || c.vm
                            .as_ref()
                            .is_some_and(|v| !v.preparing && !v.logs_complete)
                })
            {
                self.container_manager
                    .stop_container(&req.container_id, timeout)
                    .await
                    .map_err(Status::from)?;
            }
        }

        Ok(Response::new(StopContainerResponse {}))
    }

    async fn remove_container(
        &self,
        request: Request<RemoveContainerRequest>,
    ) -> Result<Response<RemoveContainerResponse>, Status> {
        let condition = match request
            .metadata()
            .get("nautilus-remove-if")
            .map(|v| v.as_encoded_bytes())
        {
            None => None,
            Some(b"exited") => Some("exited"),
            Some(b"not-running") => Some("not-running"),
            Some(_) => {
                return Err(Status::invalid_argument(
                    "unknown container removal condition",
                ))
            }
        };
        let req = request.into_inner();
        if let Some(before) = self
            .container_manager
            .get_container_state(&req.container_id)
            .await
            .map_err(Status::from)?
        {
            let _guard = self.pod_manager.operation_guard(&before.pod_id).await;
            if let Some(current) = self
                .container_manager
                .get_container_state(&req.container_id)
                .await
                .map_err(Status::from)?
            {
                let permitted = match condition {
                    Some("exited") => current.status == ContainerStatus::Stopped,
                    Some("not-running") => !matches!(
                        current.status,
                        ContainerStatus::Running | ContainerStatus::Paused
                    ),
                    _ => true,
                };
                if !permitted {
                    return Err(Status::failed_precondition(format!(
                        "container {} is {:?}",
                        current.id, current.status
                    )));
                }
                self.container_manager
                    .remove_container(&req.container_id)
                    .await
                    .map_err(Status::from)?;
                if self
                    .pod_manager
                    .get_pod_state(&before.pod_id)
                    .await
                    .map_err(Status::from)?
                    .is_some()
                {
                    self.pod_manager
                        .remove_container_from_pod(&before.pod_id, &req.container_id)
                        .await
                        .map_err(Status::from)?;
                }
            }
        }

        self.images.retry_retirements();
        Ok(Response::new(RemoveContainerResponse {}))
    }

    async fn list_containers(
        &self,
        request: Request<ListContainersRequest>,
    ) -> Result<Response<ListContainersResponse>, Status> {
        let include = includes_standalone(&request);
        let req = request.into_inner();

        let mut containers = self
            .container_manager
            .list_containers()
            .await
            .map_err(Status::from)?;
        // Look up ownership after capturing the current container list.
        let hidden = self.hidden_standalone_pods(include).await?;
        containers.retain(|container| !hidden.contains(&container.pod_id));
        let containers = self
            .container_manager
            .observed_containers(containers)
            .await
            .map_err(Status::from)?;

        let mut filtered_containers = Vec::new();

        for container in containers {
            let container_status = match container.status {
                ContainerStatus::Created => runtime::v1::ContainerState::ContainerCreated,
                ContainerStatus::Running => runtime::v1::ContainerState::ContainerRunning,
                ContainerStatus::Stopped => runtime::v1::ContainerState::ContainerExited,
                ContainerStatus::Paused => runtime::v1::ContainerState::ContainerRunning,
                ContainerStatus::Unknown => runtime::v1::ContainerState::ContainerUnknown,
            };

            if let Some(filter) = &req.filter {
                if (!filter.id.is_empty() && container.id != filter.id)
                    || (!filter.pod_sandbox_id.is_empty()
                        && container.pod_id != filter.pod_sandbox_id)
                    || filter
                        .state
                        .as_ref()
                        .is_some_and(|state| state.state != container_status as i32)
                    || !filter
                        .label_selector
                        .iter()
                        .all(|(key, value)| container.labels.get(key) == Some(value))
                {
                    continue;
                }
            }

            let image_id = self.images.container_image_id(&container).await;
            filtered_containers.push(Container {
                id: container.id,
                pod_sandbox_id: container.pod_id,
                metadata: Some(ContainerMetadata {
                    name: container.name,
                    attempt: container.attempt,
                }),
                image: Some(ImageSpec {
                    image: container.image.clone(),
                    annotations: HashMap::new(),
                    runtime_handler: String::new(),
                    user_specified_image: String::new(),
                    image_ref: String::new(),
                }),
                image_id,
                image_ref: container.image.clone(),
                state: container_status as i32,
                created_at: container.created_at.timestamp_nanos_opt().unwrap_or(0),
                labels: container.labels,
                annotations: container.annotations,
            });
        }

        Ok(Response::new(ListContainersResponse {
            containers: filtered_containers,
        }))
    }

    async fn container_status(
        &self,
        request: Request<ContainerStatusRequest>,
    ) -> Result<Response<ContainerStatusResponse>, Status> {
        let req = request.into_inner();
        let c = self
            .container_manager
            .observed_container(&req.container_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| {
                Status::not_found(format!("container {} not found", req.container_id))
            })?;

        let image_id = self.images.container_image_id(&c).await;
        Ok(Response::new(ContainerStatusResponse {
            status: Some(container_status(c, image_id)),
            info: HashMap::new(),
        }))
    }

    async fn update_container_resources(
        &self,
        request: Request<UpdateContainerResourcesRequest>,
    ) -> Result<Response<UpdateContainerResourcesResponse>, Status> {
        let req = request.into_inner();
        let before = self
            .container_manager
            .get_container_state(&req.container_id)
            .await?
            .ok_or_else(|| {
                Status::not_found(format!("container {} not found", req.container_id))
            })?;
        let linux = req
            .linux
            .ok_or_else(|| Status::unimplemented("expected Linux resources"))?;
        if req.windows.is_some()
            || linux.memory_swap_limit_in_bytes != 0
            || !linux.cpuset_cpus.is_empty()
            || !linux.cpuset_mems.is_empty()
            || linux.hugepage_limits.iter().any(|limit| limit.limit != 0)
            || linux.unified.iter().any(|(key, value)| {
                !matches!(
                    (key.as_str(), value.as_str()),
                    ("memory.swap.max" | "memory.low" | "memory.min", "0")
                        | ("memory.oom.group", "0" | "1")
                )
            })
        {
            return Err(Status::unimplemented(
                "unsupported live Linux resource setting",
            ));
        }
        let guard = self.pod_manager.operation_guard(&before.pod_id).await;
        let manager = self.container_manager.clone();
        self.reject_agent_resize(&before.pod_id).await?;
        let state = self._state_manager.clone();
        // Finish the state commit or rollback even if the CRI client times out.
        tokio::spawn(async move {
            let _guard = guard;
            if before.sandbox_kind == "vm" {
                manager
                    .resize_guest_container(&req.container_id, linux)
                    .await
            } else {
                // Kubelet also copies the process's OOM score into this request. Like
                // containerd, this RPC changes cgroup controls, leaving that score alone.
                let patch = crate::sandbox::ResourceLimits {
                    cpu_period: linux.cpu_period,
                    cpu_quota: linux.cpu_quota,
                    cpu_shares: linux.cpu_shares,
                    memory_limit_in_bytes: linux.memory_limit_in_bytes,
                    native_disable_swap: linux.unified.contains_key("memory.swap.max"),
                    native_oom_group: linux
                        .unified
                        .get("memory.oom.group")
                        .map(|value| value == "1"),
                    ..Default::default()
                };
                if before.sandbox_kind != "runc" || state.nri.get().is_none() {
                    return manager
                        .resize_native_container(&req.container_id, patch)
                        .await;
                }
                // Refresh after acquiring the Pod guard. Release the plugin read
                // lock before the resize, which publishes its own rollback record.
                let current = manager
                    .get_container_state(&req.container_id)
                    .await?
                    .ok_or_else(|| crate::core::Error::Container("missing NRI target".into()))?;
                let pod = state
                    .get_pod_state(&current.pod_id)
                    .await?
                    .ok_or_else(|| crate::core::Error::Pod("missing NRI pod".into()))?;
                let patch = state
                    .plugins()
                    .await
                    .expect("NRI initialized")
                    .update(&pod, &current, patch)
                    .await?;
                manager
                    .resize_native_container(&req.container_id, patch)
                    .await?;
                if let Ok(Some(updated)) = manager.get_container_state(&req.container_id).await {
                    state
                        .plugins()
                        .await
                        .expect("NRI initialized")
                        .post_update(&pod, &updated)
                        .await;
                }
                Ok(())
            }
        })
        .await
        .map_err(|e| Status::internal(format!("resource update task: {e}")))??;
        Ok(Response::new(UpdateContainerResourcesResponse {}))
    }

    async fn reopen_container_log(
        &self,
        request: Request<ReopenContainerLogRequest>,
    ) -> Result<Response<ReopenContainerLogResponse>, Status> {
        let req = request.into_inner();
        // A writer may already have appended to the current path after rotation.
        // Create a missing destination without discarding those records.
        if let Some(c) = self
            .container_manager
            .get_container_state(&req.container_id)
            .await
            .map_err(Status::from)?
        {
            if c.sandbox_kind == "vm" {
                self.container_manager
                    .reopen_guest_log(&c.id)
                    .await
                    .map_err(Status::from)?;
            } else if let Some(path) = c.log_path {
                let path = std::path::Path::new(&path);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(crate::core::Error::from)?;
                }
                tokio::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
                    .await
                    .map_err(crate::core::Error::from)?;
            }
        }
        Ok(Response::new(ReopenContainerLogResponse {}))
    }

    async fn exec_sync(
        &self,
        request: Request<ExecSyncRequest>,
    ) -> Result<Response<ExecSyncResponse>, Status> {
        let req = request.into_inner();
        if req.cmd.is_empty() {
            return Err(Status::invalid_argument("exec args must not be empty"));
        }
        // The vendored proto passes argv directly on ExecSyncRequest.
        let env: Vec<(String, String)> = Vec::new();
        let cwd: Option<&str> = None;

        let timeout = if req.timeout > 0 {
            Some(std::time::Duration::from_secs(req.timeout as u64))
        } else {
            None
        };
        let (code, stdout, stderr) = self
            .container_manager
            .exec_sync(&req.container_id, &req.cmd, &env, cwd, timeout)
            .await
            .map_err(Status::from)?;

        Ok(Response::new(ExecSyncResponse {
            exit_code: code,
            // 16MB cap per CVE-2022-1708/31030.
            stdout: stdout.into_iter().take(16 * 1024 * 1024).collect(),
            stderr: stderr.into_iter().take(16 * 1024 * 1024).collect(),
        }))
    }

    async fn exec(&self, request: Request<ExecRequest>) -> Result<Response<ExecResponse>, Status> {
        let req = request.into_inner();
        if req.cmd.is_empty() {
            return Err(Status::invalid_argument("exec args must not be empty"));
        }
        let c = self
            .container_manager
            .get_container_state(&req.container_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| {
                Status::not_found(format!("container {} not found", req.container_id))
            })?;
        // A short batch workload can finish between start and exec; delegate
        // the liveness judgement to the backend (same tolerance as execSync).
        if !allows_container_stream(&c) {
            return Err(Status::invalid_argument(format!(
                "container {} is not running, current status: {:?}",
                req.container_id, c.status
            )));
        }
        if req.tty && req.stderr || !(req.stdin || req.stdout || req.stderr) {
            return Err(Status::invalid_argument("invalid exec stream selection"));
        }
        let url = crate::cri::streaming::exec_url(
            self.container_manager.clone(),
            self._state_manager.clone(),
            req.container_id,
            req.cmd,
            req.tty,
            req.stdin,
            req.stdout,
            req.stderr,
        )
        .await
        .map_err(Status::from)?;
        Ok(Response::new(ExecResponse { url }))
    }

    async fn attach(
        &self,
        request: Request<AttachRequest>,
    ) -> Result<Response<AttachResponse>, Status> {
        let req = request.into_inner();
        let c = self
            .container_manager
            .get_container_state(&req.container_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| {
                Status::not_found(format!("container {} not found", req.container_id))
            })?;
        if !allows_container_stream(&c) {
            return Err(Status::invalid_argument(format!(
                "container {} is not running, current status: {:?}",
                req.container_id, c.status
            )));
        }
        if req.tty && req.stderr || !(req.stdin || req.stdout || req.stderr) {
            return Err(Status::invalid_argument("invalid attach stream selection"));
        }
        let local_attach = match c.sandbox_kind.as_str() {
            "vm" => None,
            "runc" => {
                if req.tty != c.tty || req.stdin && !c.open_stdin {
                    return Err(Status::invalid_argument(
                        "attach streams do not match container stdin or TTY configuration",
                    ));
                }
                let init = c
                    .pid
                    .and_then(|pid| crate::sandbox::runc_backend::init_io(&c.id, pid))
                    .ok_or_else(|| {
                        Status::failed_precondition(
                            "daemon has no streams for this OCI init instance",
                        )
                    })?;
                Some(Arc::downgrade(&init))
            }
            "wasi" | "wasm" => {
                if req.tty {
                    return Err(Status::unimplemented("WASI attach does not support TTY"));
                }
                if req.stdin && !c.open_stdin {
                    return Err(Status::invalid_argument("container stdin was not enabled"));
                }
                let init = self.sandbox_registry.wasi_init_io(&c.id).ok_or_else(|| {
                    Status::failed_precondition("daemon has no streams for this WASI instance")
                })?;
                Some(Arc::downgrade(&init))
            }
            _ => {
                return Err(Status::unimplemented(
                    "init attach is unavailable for this runtime handler",
                ))
            }
        };
        let url = crate::cri::streaming::attach_url(
            self.container_manager.clone(),
            self._state_manager.clone(),
            req.container_id,
            crate::vm::workload::StreamOptions {
                tty: req.tty,
                stdin: req.stdin,
                stdout: req.stdout,
                stderr: req.stderr,
            },
            local_attach,
        )
        .await
        .map_err(Status::from)?;
        Ok(Response::new(AttachResponse { url }))
    }

    async fn port_forward(
        &self,
        request: Request<PortForwardRequest>,
    ) -> Result<Response<PortForwardResponse>, Status> {
        let req = request.into_inner();
        let pod = self
            ._state_manager
            .get_pod_state(&req.pod_sandbox_id)
            .await
            .map_err(Status::from)?
            .ok_or_else(|| {
                Status::not_found(format!("pod sandbox {} not found", req.pod_sandbox_id))
            })?;
        if pod.status != PodStatus::Running {
            return Err(Status::invalid_argument(format!(
                "pod sandbox {} is not ready, current status: {:?}",
                req.pod_sandbox_id, pod.status
            )));
        }
        if pod.agent_expires_at.is_some() {
            return Err(Status::permission_denied("agent sessions are offline"));
        }
        let ports: Vec<u16> = req
            .port
            .into_iter()
            .map(|n| {
                u16::try_from(n)
                    .ok()
                    .filter(|p| *p > 0)
                    .ok_or_else(|| Status::invalid_argument("invalid forwarding port"))
            })
            .collect::<Result<_, _>>()?;
        let url = crate::cri::streaming::port_forward_url(
            self.container_manager.clone(),
            self._state_manager.clone(),
            req.pod_sandbox_id,
            ports,
        )
        .await
        .map_err(Status::from)?;
        Ok(Response::new(PortForwardResponse { url }))
    }

    async fn container_stats(
        &self,
        request: Request<ContainerStatsRequest>,
    ) -> Result<Response<ContainerStatsResponse>, Status> {
        let req = request.into_inner();
        let stats = self.stats_response(&req.container_id).await?;
        Ok(Response::new(ContainerStatsResponse { stats: Some(stats) }))
    }

    async fn list_container_stats(
        &self,
        request: Request<ListContainerStatsRequest>,
    ) -> Result<Response<ListContainerStatsResponse>, Status> {
        let include = includes_standalone(&request);
        let req = request.into_inner();
        let filter = req.filter.unwrap_or_default();

        let containers = self
            .container_manager
            .list_containers()
            .await
            .map_err(Status::from)?;

        let hidden = self.hidden_standalone_pods(include).await?;
        let matches = containers.into_iter().filter(|c| {
            !hidden.contains(&c.pod_id)
                && (filter.id.is_empty() || filter.id == c.id)
                && (filter.pod_sandbox_id.is_empty() || filter.pod_sandbox_id == c.pod_id)
                && filter
                    .label_selector
                    .iter()
                    .all(|(k, v)| c.labels.get(k) == Some(v))
        });
        let stats = futures::stream::iter(matches)
            .map(|c| async move { self.stats_response(&c.id).await.ok() })
            .buffered(8)
            .filter_map(std::future::ready)
            .collect()
            .await;
        Ok(Response::new(ListContainerStatsResponse { stats }))
    }

    async fn update_runtime_config(
        &self,
        request: Request<UpdateRuntimeConfigRequest>,
    ) -> Result<Response<UpdateRuntimeConfigResponse>, Status> {
        if let Some(network) = request
            .into_inner()
            .runtime_config
            .and_then(|config| config.network_config)
        {
            if !network.pod_cidr.is_empty()
                && !self
                    .pod_net
                    .matches_pod_cidr(&network.pod_cidr)
                    .map_err(Status::from)?
            {
                return Err(Status::failed_precondition(
                    "kubelet PodCIDR differs from the configured CNI allocation",
                ));
            }
        }
        Ok(Response::new(UpdateRuntimeConfigResponse {}))
    }

    async fn status(
        &self,
        request: Request<StatusRequest>,
    ) -> Result<Response<StatusResponse>, Status> {
        use crate::proto::runtime::v1 as rt;
        let cond =
            |kind: &str, reason: &str, check: crate::core::Result<()>| rt::RuntimeCondition {
                r#type: kind.to_owned(),
                status: check.is_ok(),
                reason: if check.is_err() {
                    reason.to_owned()
                } else {
                    String::new()
                },
                message: check.err().map(|e| e.to_string()).unwrap_or_default(),
            };
        let runc = &self._config.runtime.runc;
        let runtime = if self.sandbox_registry.canonical("") == "runc" && runc.driver == "exec" {
            crate::core::config::check_executable(&runc.path)
        } else {
            Ok(())
        };
        let network = self.pod_net.check_ready().await;
        let mut names = self.sandbox_registry.list_handlers();
        names.insert(0, String::new());
        if self
            .vm_ready
            .ready
            .load(std::sync::atomic::Ordering::Acquire)
        {
            names.push("vm".into());
        }
        let recursive = self.native_recursive_read_only().await;
        let mapped = self.userns_pool().await.is_some();
        let handlers = names
            .into_iter()
            .map(|name| rt::RuntimeHandler {
                features: Some(rt::RuntimeHandlerFeatures {
                    user_namespaces: mapped && self.sandbox_registry.canonical(&name) == "runc",
                    recursive_read_only_mounts: recursive
                        && self.sandbox_registry.canonical(&name) == "runc",
                }),
                name,
            })
            .collect();
        Ok(Response::new(StatusResponse {
            // A missing CNI dependency must not prevent hostNetwork workloads.
            status: Some(rt::RuntimeStatus {
                conditions: vec![
                    cond("RuntimeReady", "RuntimeNotReady", runtime),
                    cond("NetworkReady", "NetworkPluginNotReady", network),
                ],
            }),
            runtime_handlers: handlers,
            features: Some(rt::RuntimeFeatures {
                supplemental_groups_policy: true,
                ..Default::default()
            }),
            info: if request.into_inner().verbose {
                let mut info =
                    HashMap::from([(super::AUTO_REMOVE_ANNOTATION.to_owned(), "true".to_owned())]);
                if self._config.agent.is_some() {
                    info.insert(super::AGENT_ANNOTATION.into(), "true".into());
                }
                info
            } else {
                Default::default()
            },
        }))
    }

    async fn checkpoint_container(
        &self,
        request: Request<CheckpointContainerRequest>,
    ) -> Result<Response<CheckpointContainerResponse>, Status> {
        let req = request.into_inner();
        let path = std::path::PathBuf::from(&req.location);
        if req.container_id.is_empty()
            || !path.is_absolute()
            || path.file_name().is_none()
            || req.location.ends_with('/')
            || req.timeout < 0
        {
            return Err(Status::invalid_argument(
                "expected container ID, absolute archive path and nonnegative timeout",
            ));
        }
        let budget = if req.timeout == 0 {
            self._config.cri.request_timeout()?
        } else {
            std::time::Duration::from_secs(req.timeout as u64)
        };
        let deadline = tokio::time::Instant::now()
            .checked_add(budget)
            .ok_or_else(|| Status::invalid_argument("checkpoint timeout too large"))?;
        let expired = || Status::deadline_exceeded("checkpoint deadline exceeded");
        let cancel = tokio_util::sync::CancellationToken::new();
        let _cancel_on_disconnect = cancel.clone().drop_guard();
        let capture = async {
            let lookup = || async {
                self.container_manager
                    .get_container_state(&req.container_id)
                    .await?
                    .ok_or_else(|| Status::not_found("container not found"))
            };
            let before = lookup().await?;
            let guard = self.pod_manager.operation_guard(&before.pod_id).await;
            let container = lookup().await?;
            if container
                .security
                .as_ref()
                .is_some_and(|s| !s.cdi_devices.is_empty())
            {
                return Err(Status::unimplemented(
                    "checkpoint of CDI devices is unsupported",
                ));
            }
            if self
                .pod_manager
                .get_pod_state(&before.pod_id)
                .await?
                .is_some_and(|p| p.userns.is_some())
            {
                return Err(Status::unimplemented(
                    "checkpoint of mapped Pods is unsupported",
                ));
            }
            let backend = crate::sandbox::runc_backend::RuncBackend::new(self._config.clone());
            let target = path.clone();
            tokio::task::spawn_blocking(move || {
                let _guard = guard;
                match target.symlink_metadata() {
                    Ok(_) => return Err(Status::already_exists("checkpoint destination exists")),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Status::invalid_argument(e.to_string())),
                }
                backend
                    .checkpoint(&container, target.parent().unwrap(), &cancel)
                    .map_err(Status::from)
            })
            .await
            .map_err(|e| Status::internal(format!("checkpoint worker: {e}")))?
        };
        let staged = tokio::time::timeout_at(deadline, capture)
            .await
            .map_err(|_| expired())??;
        if tokio::time::Instant::now() >= deadline {
            return Err(expired());
        }
        // Only a live request can publish, and never replace an existing file.
        staged
            .persist_noclobber(path)
            .map_err(|e| match e.error.kind() {
                std::io::ErrorKind::AlreadyExists => {
                    Status::already_exists("checkpoint destination exists")
                }
                _ => Status::internal(format!("publish checkpoint: {}", e.error)),
            })?;
        Ok(Response::new(CheckpointContainerResponse {}))
    }

    async fn get_container_events(
        &self,
        request: Request<GetEventsRequest>,
    ) -> Result<Response<Self::GetContainerEventsStream>, Status> {
        let receiver = if includes_standalone(&request) {
            self._state_manager.subscribe_all_container_events()
        } else {
            self._state_manager.subscribe_container_events()
        };
        let stream =
            futures::stream::unfold(Some((receiver, self.images.clone())), |session| async {
                let (mut receiver, images) = session?;
                let event = match receiver.recv().await {
                    Ok(event) => event,
                    Err(RecvError::Closed) => return None,
                    Err(RecvError::Lagged(skipped)) => {
                        let error = Status::resource_exhausted(format!(
                            "container event subscriber missed {skipped} events"
                        ));
                        return Some((Err(error), None));
                    }
                };
                let mut containers_statuses = Vec::with_capacity(event.containers.len());
                for container in event.containers.iter().cloned() {
                    let image_id = images.container_image_id(&container).await;
                    containers_statuses.push(container_status(container, image_id));
                }
                let pod_sandbox_status = event.pod.clone().map(|pod| {
                    let state = sandbox_state(&pod.status);
                    pod_status(pod, state)
                });
                let kind = match event.kind {
                    ContainerEventKind::Created => ContainerEventType::ContainerCreatedEvent,
                    ContainerEventKind::Started => ContainerEventType::ContainerStartedEvent,
                    ContainerEventKind::Stopped => ContainerEventType::ContainerStoppedEvent,
                    ContainerEventKind::Deleted => ContainerEventType::ContainerDeletedEvent,
                };
                let response = ContainerEventResponse {
                    container_id: event.id.clone(),
                    container_event_type: kind as i32,
                    created_at: event.created_at,
                    pod_sandbox_status,
                    containers_statuses,
                };
                Some((Ok(response), Some((receiver, images))))
            });
        Ok(Response::new(Box::pin(stream)))
    }

    async fn list_metric_descriptors(
        &self,
        _request: Request<ListMetricDescriptorsRequest>,
    ) -> Result<Response<ListMetricDescriptorsResponse>, Status> {
        Ok(Response::new(ListMetricDescriptorsResponse {
            descriptors: metrics::descriptors(),
        }))
    }

    async fn list_pod_sandbox_stats(
        &self,
        request: Request<ListPodSandboxStatsRequest>,
    ) -> Result<Response<ListPodSandboxStatsResponse>, Status> {
        let include = includes_standalone(&request);
        let filter = request.into_inner().filter.unwrap_or_default();
        let pods = self.pod_manager.list_pods().await.map_err(Status::from)?;
        let matches = pods.into_iter().filter(|p| {
            (include || !p.standalone)
                && (filter.id.is_empty() || filter.id == p.id)
                && filter
                    .label_selector
                    .iter()
                    .all(|(k, v)| p.labels.get(k) == Some(v))
        });
        let stats = futures::stream::iter(matches)
            .map(|p| async move { self.pod_stats_response(&p.id).await.ok() })
            .buffered(8)
            .filter_map(std::future::ready)
            .collect()
            .await;
        Ok(Response::new(ListPodSandboxStatsResponse { stats }))
    }

    async fn pod_sandbox_stats(
        &self,
        request: Request<PodSandboxStatsRequest>,
    ) -> Result<Response<PodSandboxStatsResponse>, Status> {
        let req = request.into_inner();
        let stats = self.pod_stats_response(&req.pod_sandbox_id).await?;
        Ok(Response::new(PodSandboxStatsResponse {
            stats: Some(stats),
        }))
    }

    type GetContainerEventsStream =
        Pin<Box<dyn Stream<Item = Result<ContainerEventResponse, Status>> + Send + 'static>>;

    async fn list_pod_sandbox_metrics(
        &self,
        request: Request<ListPodSandboxMetricsRequest>,
    ) -> Result<Response<ListPodSandboxMetricsResponse>, Status> {
        let include = includes_standalone(&request);
        let pods = self.pod_manager.list_pods().await.map_err(Status::from)?;
        let matches = pods.into_iter().filter(|pod| include || !pod.standalone);
        let pod_metrics = futures::stream::iter(matches)
            .map(|pod| async move { self.collect_pod_metrics(&pod).await.ok() })
            .buffered(8)
            .filter_map(std::future::ready)
            .collect()
            .await;
        Ok(Response::new(ListPodSandboxMetricsResponse { pod_metrics }))
    }

    async fn runtime_config(
        &self,
        _request: Request<RuntimeConfigRequest>,
    ) -> Result<Response<RuntimeConfigResponse>, Status> {
        use crate::proto::runtime::v1 as rt;
        Ok(Response::new(RuntimeConfigResponse {
            linux: Some(rt::LinuxRuntimeConfiguration {
                cgroup_driver: if self._config.runtime.runc.systemd_cgroup {
                    rt::CgroupDriver::Systemd
                } else {
                    rt::CgroupDriver::Cgroupfs
                } as i32,
            }),
        }))
    }

    type StreamPodSandboxesStream = ListStream<StreamPodSandboxesResponse>;

    async fn stream_pod_sandboxes(
        &self,
        request: Request<StreamPodSandboxesRequest>,
    ) -> Result<Response<Self::StreamPodSandboxesStream>, Status> {
        let reply = self
            .list_pod_sandbox(request.map(|r| ListPodSandboxRequest { filter: r.filter }))
            .await?
            .into_inner();
        Ok(Response::new(batches(reply.items, |pod_sandboxes| {
            StreamPodSandboxesResponse { pod_sandboxes }
        })))
    }

    type StreamContainersStream = ListStream<StreamContainersResponse>;

    async fn stream_containers(
        &self,
        request: Request<StreamContainersRequest>,
    ) -> Result<Response<Self::StreamContainersStream>, Status> {
        let reply = self
            .list_containers(request.map(|r| ListContainersRequest { filter: r.filter }))
            .await?
            .into_inner();
        Ok(Response::new(batches(reply.containers, |containers| {
            StreamContainersResponse { containers }
        })))
    }

    type StreamContainerStatsStream = ListStream<StreamContainerStatsResponse>;

    async fn stream_container_stats(
        &self,
        request: Request<StreamContainerStatsRequest>,
    ) -> Result<Response<Self::StreamContainerStatsStream>, Status> {
        let reply = self
            .list_container_stats(request.map(|r| ListContainerStatsRequest { filter: r.filter }))
            .await?
            .into_inner();
        Ok(Response::new(batches(reply.stats, |container_stats| {
            StreamContainerStatsResponse { container_stats }
        })))
    }

    type StreamPodSandboxStatsStream = ListStream<StreamPodSandboxStatsResponse>;

    async fn stream_pod_sandbox_stats(
        &self,
        request: Request<StreamPodSandboxStatsRequest>,
    ) -> Result<Response<Self::StreamPodSandboxStatsStream>, Status> {
        let reply = self
            .list_pod_sandbox_stats(
                request.map(|r| ListPodSandboxStatsRequest { filter: r.filter }),
            )
            .await?
            .into_inner();
        Ok(Response::new(batches(reply.stats, |pod_sandbox_stats| {
            StreamPodSandboxStatsResponse { pod_sandbox_stats }
        })))
    }

    type StreamPodSandboxMetricsStream = ListStream<StreamPodSandboxMetricsResponse>;

    async fn stream_pod_sandbox_metrics(
        &self,
        request: Request<StreamPodSandboxMetricsRequest>,
    ) -> Result<Response<Self::StreamPodSandboxMetricsStream>, Status> {
        let reply = self
            .list_pod_sandbox_metrics(request.map(|_| ListPodSandboxMetricsRequest {}))
            .await?
            .into_inner();
        Ok(Response::new(batches(
            reply.pod_metrics,
            |pod_sandbox_metrics| StreamPodSandboxMetricsResponse {
                pod_sandbox_metrics,
            },
        )))
    }

    async fn update_pod_sandbox_resources(
        &self,
        request: Request<UpdatePodSandboxResourcesRequest>,
    ) -> Result<Response<UpdatePodSandboxResourcesResponse>, Status> {
        let req = request.into_inner();
        let id = req.pod_sandbox_id;
        if id.is_empty() {
            return Err(Status::invalid_argument("missing pod sandbox ID"));
        }
        let next = PodResources {
            resources: req.resources,
            overhead: req.overhead,
        };
        let manager = self.pod_manager.clone();
        let guard = manager.operation_guard(&id).await;
        self.reject_agent_resize(&id).await?;
        // Keep the lock through both the sled commit and cache publication if
        // kubelet disconnects after the write has started.
        tokio::spawn(async move {
            let _guard = guard;
            manager.update_resources_locked(&id, next).await
        })
        .await
        .map_err(|e| Status::internal(format!("Pod resource update task: {e}")))??;
        Ok(Response::new(UpdatePodSandboxResourcesResponse {}))
    }

    async fn checkpoint_pod(
        &self,
        request: Request<CheckpointPodRequest>,
    ) -> Result<Response<CheckpointPodResponse>, Status> {
        self.capture_pod(request).await
    }

    async fn restore_pod(
        &self,
        request: Request<RestorePodRequest>,
    ) -> Result<Response<RestorePodResponse>, Status> {
        self.prepare_restore(request).await
    }
}

#[cfg(test)]
mod log_reopen_tests {
    use super::*;

    #[tokio::test]
    async fn native_reopen_creates_missing_logs_and_preserves_replacement_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("logs/container.log");
        let mut config = Config::default();
        config.runtime.state_dir = dir.path().join("runtime");
        config.storage.image_dir = dir.path().join("images");
        config.storage.container_dir = dir.path().join("containers");
        let state = Arc::new(StateManager::new(dir.path().join("db")).unwrap());
        let container: StoredContainer = serde_json::from_value(serde_json::json!({
            "id": "native",
            "pod_id": "pod",
            "name": "logger",
            "image": "unused",
            "status": "Running",
            "created_at": chrono::Utc::now(),
            "log_path": path,
            "sandbox_kind": "runc",
            "labels": {},
            "annotations": {}
        }))
        .unwrap();
        state.save_container_state(&container).await.unwrap();
        let service = NautilusRuntimeService::new(Arc::new(config), state);
        let reopen = || {
            service.reopen_container_log(Request::new(ReopenContainerLogRequest {
                container_id: container.id.clone(),
            }))
        };

        reopen().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"");

        std::fs::write(&path, b"new log records\n").unwrap();
        reopen().await.unwrap();
        reopen().await.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new log records\n");

        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert_eq!(reopen().await.unwrap_err().code(), tonic::Code::Internal);
        assert!(path.is_dir());
    }
}

#[cfg(test)]
mod sandbox_status_tests {
    use super::*;

    #[test]
    fn mapped_identity_requires_matching_ranges_and_private_namespaces() {
        let ids = IdRange {
            start: 524288,
            length: 65536,
        };
        let mut ns = NamespaceOption {
            userns_options: Some(UserNamespace {
                mode: NamespaceMode::Pod as i32,
                uids: vec![mapping(ids)],
                gids: vec![mapping(ids)],
            }),
            ..Default::default()
        };
        assert_eq!(validate_user_namespace(Some(&ns)), Ok(Some(ids)));
        ns.pid = NamespaceMode::Container as i32;
        assert_eq!(validate_user_namespace(Some(&ns)), Ok(Some(ids)));
        ns.network = NamespaceMode::Node as i32;
        assert!(validate_user_namespace(Some(&ns)).is_err());
        ns.network = NamespaceMode::Pod as i32;
        ns.userns_options.as_mut().unwrap().gids[0].host_id += 1;
        assert!(validate_user_namespace(Some(&ns)).is_err());
        let status = pod_status(
            PodState {
                userns: Some(ids),
                ..Default::default()
            },
            PodSandboxState::SandboxReady,
        );
        let options = status.linux.unwrap().namespaces.unwrap().options.unwrap();
        assert_eq!(validate_user_namespace(Some(&options)), Ok(Some(ids)));
    }

    #[test]
    fn assigned_ranges_must_be_contiguous_nonzero_and_disjoint() {
        let pool = IdRange {
            start: 524288,
            length: 131072,
        };
        let a = IdRange {
            length: 65536,
            ..pool
        };
        let b = IdRange {
            start: a.start + a.length,
            ..a
        };
        assert!(pool.contains(a) && pool.contains(b) && !a.overlaps(b));
        assert!(a.overlaps(IdRange {
            start: b.start - 1,
            ..b
        }));
        for invalid in [
            IdRange { start: 0, ..a },
            IdRange { length: 0, ..a },
            IdRange {
                start: u32::MAX - 1,
                ..a
            },
        ] {
            assert!(!invalid.contains(invalid));
        }
        assert!(!pool.contains(IdRange {
            start: b.start + 1,
            ..b
        }));
    }

    #[test]
    fn explicit_user_namespace_requests_never_fall_back_to_node_credentials() {
        let mut options = NamespaceOption::default();
        assert!(validate_user_namespace(Some(&options)).is_ok());
        for mode in [
            NamespaceMode::Pod,
            NamespaceMode::Container,
            NamespaceMode::Target,
        ] {
            options.userns_options = Some(UserNamespace {
                mode: mode as i32,
                ..Default::default()
            });
            assert!(validate_user_namespace(Some(&options)).is_err());
        }
        let mut user = UserNamespace {
            mode: NamespaceMode::Node as i32,
            ..Default::default()
        };
        options.userns_options = Some(user.clone());
        assert!(validate_user_namespace(Some(&options)).is_ok());
        user.uids.push(Default::default());
        options.userns_options = Some(user);
        assert!(validate_user_namespace(Some(&options)).is_err());
    }

    #[test]
    fn native_sandbox_reports_persisted_network_mode() {
        use NamespaceMode::{Node, Pod};

        for (handler, [network, pid, ipc]) in [
            ("runc", [Node, Pod, Node]),
            ("runc", [Pod, Node, Pod]),
            ("", [Node, Pod, Pod]),
        ] {
            let pod = PodState {
                runtime_handler: handler.into(),
                host_network: network == Node,
                host_pid: pid == Node,
                host_ipc: ipc == Node,
                ..Default::default()
            };
            let status = pod_status(pod, PodSandboxState::SandboxReady);
            let options = status
                .linux
                .and_then(|linux| linux.namespaces)
                .and_then(|namespaces| namespaces.options)
                .expect("native sandbox reports its namespace options");
            assert_eq!(
                [options.network(), options.pid(), options.ipc()],
                [network, pid, ipc],
                "handler {handler:?}"
            );
        }
    }

    #[test]
    fn sandbox_state_filter_matches_status_projection() {
        for status in [
            PodStatus::Pending,
            PodStatus::Running,
            PodStatus::Succeeded,
            PodStatus::Failed,
            PodStatus::Unknown,
        ] {
            let ready = PodSandboxStateValue {
                state: PodSandboxState::SandboxReady as i32,
            };
            let not_ready = PodSandboxStateValue {
                state: PodSandboxState::SandboxNotready as i32,
            };
            assert!(matches_sandbox_state(None, &status));
            assert_eq!(
                matches_sandbox_state(Some(&ready), &status),
                status == PodStatus::Running
            );
            assert_eq!(
                matches_sandbox_state(Some(&not_ready), &status),
                status != PodStatus::Running
            );
        }
    }
}

#[cfg(test)]
mod container_event_tests {
    use super::*;
    use std::time::Duration;

    fn standalone_request<T>(body: T) -> Request<T> {
        let mut request = Request::new(body);
        request.metadata_mut().insert(
            super::super::STANDALONE_METADATA,
            tonic::metadata::MetadataValue::from_static("true"),
        );
        request
    }

    fn wasi_pod_request() -> RunPodSandboxRequest {
        RunPodSandboxRequest {
            config: Some(PodSandboxConfig {
                metadata: Some(PodSandboxMetadata {
                    name: "event-tests".into(),
                    uid: "event-tests-uid".into(),
                    namespace: "default".into(),
                    ..Default::default()
                }),
                ..Default::default()
            }),
            runtime_handler: "wasi".into(),
        }
    }

    async fn wasi_pod(service: &NautilusRuntimeService) -> String {
        service
            .run_pod_sandbox(Request::new(wasi_pod_request()))
            .await
            .unwrap()
            .into_inner()
            .pod_sandbox_id
    }

    async fn create_wasi(
        service: &NautilusRuntimeService,
        pod: &str,
        module: &std::path::Path,
        name: &str,
        auto_remove: bool,
    ) -> String {
        service
            .create_container(Request::new(CreateContainerRequest {
                pod_sandbox_id: pod.into(),
                config: Some(ContainerConfig {
                    metadata: Some(ContainerMetadata {
                        name: name.into(),
                        ..Default::default()
                    }),
                    annotations: auto_remove
                        .then(|| {
                            [(super::super::AUTO_REMOVE_ANNOTATION.into(), "true".into())]
                                .into_iter()
                                .collect()
                        })
                        .unwrap_or_default(),
                    image: Some(ImageSpec {
                        image: module.display().to_string(),
                        ..Default::default()
                    }),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner()
            .container_id
    }

    fn setup() -> (
        tempfile::TempDir,
        NautilusRuntimeService,
        std::path::PathBuf,
    ) {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.runtime.sandboxes.wasm_enabled = true;
        config.storage.container_dir = tmp.path().join("containers");
        let state = Arc::new(StateManager::new(tmp.path().join("state")).unwrap());
        let service = NautilusRuntimeService::new(Arc::new(config), state);
        let module = tmp.path().join("quick-exit.wat");
        std::fs::write(
            &module,
            r#"(module
            (import "wasi_snapshot_preview1" "proc_exit" (func $exit (param i32)))
            (memory (export "memory") 1)
            (func (export "_start") i32.const 37 call $exit))"#,
        )
        .unwrap();
        (tmp, service, module)
    }

    #[tokio::test]
    async fn checkpoint_validates_requests_and_never_overwrites_a_destination() {
        use tonic::Code;
        let (tmp, service, module) = setup();
        let pod = wasi_pod(&service).await;
        let id = create_wasi(&service, &pod, &module, "checkpoint", false).await;
        let path = tmp.path().join("snapshot.tar");
        let location = path.to_str().unwrap();
        let request = |id: &str, target: &str, timeout| {
            Request::new(CheckpointContainerRequest {
                container_id: id.into(),
                location: target.into(),
                timeout,
            })
        };
        for (req, code) in [
            (request("", location, 0), Code::InvalidArgument),
            (request(&id, "relative", 0), Code::InvalidArgument),
            (request(&id, location, -1), Code::InvalidArgument),
            (request(&id, location, i64::MAX), Code::InvalidArgument),
            (request("absent", location, 0), Code::NotFound),
            (request(&id, location, 0), Code::Unimplemented),
        ] {
            assert_eq!(
                service.checkpoint_container(req).await.unwrap_err().code(),
                code
            );
            assert!(!path.exists());
        }
        std::fs::write(&path, b"keep").unwrap();
        let result = service
            .checkpoint_container(request(&id, location, 1))
            .await;
        assert_eq!(result.unwrap_err().code(), Code::AlreadyExists);
        assert_eq!(std::fs::read(&path).unwrap(), b"keep");
    }

    #[tokio::test]
    async fn checkpoint_timeout_includes_waiting_for_the_pod_guard() {
        let (tmp, service, module) = setup();
        let pod = wasi_pod(&service).await;
        let id = create_wasi(&service, &pod, &module, "checkpoint", false).await;
        let path = tmp.path().join("snapshot.tar");
        let _guard = service.pod_manager.operation_guard(&pod).await;
        let request = Request::new(CheckpointContainerRequest {
            container_id: id,
            location: path.to_str().unwrap().into(),
            timeout: 1,
        });
        let result = tokio::time::timeout(
            Duration::from_secs(3),
            service.checkpoint_container(request),
        )
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().code(), tonic::Code::DeadlineExceeded);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn standalone_pods_stay_out_of_kubernetes_inventory_and_events() {
        let (_tmp, service, module) = setup();
        let standalone = service
            .run_pod_sandbox(standalone_request(wasi_pod_request()))
            .await
            .unwrap()
            .into_inner()
            .pod_sandbox_id;
        let kubernetes = wasi_pod(&service).await;
        let mut kube_events = service
            .get_container_events(Request::new(GetEventsRequest {}))
            .await
            .unwrap()
            .into_inner();
        let mut cli_events = service
            .get_container_events(standalone_request(GetEventsRequest {}))
            .await
            .unwrap()
            .into_inner();
        let local = create_wasi(&service, &standalone, &module, "standalone", false).await;
        let pod = create_wasi(&service, &kubernetes, &module, "kubernetes", false).await;
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), kube_events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .container_id,
            pod,
        );
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(5), cli_events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .container_id,
            local,
        );
        let pods = service
            .list_pod_sandbox(Request::new(ListPodSandboxRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .items;
        assert_eq!(pods.len(), 1);
        assert_eq!(pods[0].id, kubernetes);
        let containers = service
            .list_containers(Request::new(ListContainersRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .containers;
        assert_eq!(containers.len(), 1);
        assert_eq!(containers[0].id, pod);
        let visible = service
            .list_containers(standalone_request(ListContainersRequest::default()))
            .await
            .unwrap()
            .into_inner()
            .containers;
        assert_eq!(visible.len(), 2);
        assert!(visible.iter().any(|item| item.id == local));
    }

    #[tokio::test]
    async fn detached_auto_removal_reclaims_only_the_opted_in_sandbox() {
        let (_tmp, service, module) = setup();
        service.start_auto_removal().await;
        let mut requested = wasi_pod_request();
        requested
            .config
            .as_mut()
            .unwrap()
            .annotations
            .insert(super::super::AUTO_REMOVE_ANNOTATION.into(), "true".into());
        let regular = service
            .run_pod_sandbox(Request::new(requested.clone()))
            .await
            .unwrap()
            .into_inner()
            .pod_sandbox_id;
        let automatic = service
            .run_pod_sandbox(standalone_request(requested))
            .await
            .unwrap()
            .into_inner()
            .pod_sandbox_id;
        for pod in [&regular, &automatic] {
            let id = create_wasi(&service, pod, &module, "quick-exit", true).await;
            service
                .start_container(Request::new(StartContainerRequest { container_id: id }))
                .await
                .unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), async {
            while service
                .pod_manager
                .get_pod_state(&automatic)
                .await
                .unwrap()
                .is_some()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert!(service
            .container_manager
            .list_containers_in_pod(&automatic)
            .await
            .unwrap()
            .is_empty());
        assert!(service
            .pod_manager
            .get_pod_state(&regular)
            .await
            .unwrap()
            .is_some());
    }

    #[tokio::test]
    async fn wasi_lifecycle_snapshots_include_siblings_and_skip_retries() {
        let (_tmp, service, module) = setup();
        let pod = wasi_pod(&service).await;
        let sibling = create_wasi(&service, &pod, &module, "sibling", false).await;
        // The workload record is visible before CreateContainer links it to the Pod.
        service
            .pod_manager
            .remove_container_from_pod(&pod, &sibling)
            .await
            .unwrap();
        let mut events = service
            .get_container_events(Request::new(GetEventsRequest {}))
            .await
            .unwrap()
            .into_inner();
        let id = create_wasi(&service, &pod, &module, "short-lived", false).await;
        service
            .start_container(Request::new(StartContainerRequest {
                container_id: id.clone(),
            }))
            .await
            .unwrap();

        for (kind, state) in [
            (
                ContainerEventType::ContainerCreatedEvent,
                ContainerState::ContainerCreated,
            ),
            (
                ContainerEventType::ContainerStartedEvent,
                ContainerState::ContainerRunning,
            ),
            (
                ContainerEventType::ContainerStoppedEvent,
                ContainerState::ContainerExited,
            ),
        ] {
            let event = tokio::time::timeout(Duration::from_secs(5), events.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(event.container_id, id);
            assert_eq!(event.container_event_type, kind as i32);
            assert!(event.created_at > 0);
            let status = event.pod_sandbox_status.unwrap();
            assert_eq!(status.id, pod);
            assert_eq!(status.metadata.unwrap().uid, "event-tests-uid");
            assert_eq!(event.containers_statuses.len(), 2);
            assert!(event.containers_statuses.iter().any(|c| c.id == sibling));
            let subject = event
                .containers_statuses
                .iter()
                .find(|c| c.id == id)
                .unwrap();
            assert_eq!(subject.state, state as i32);
            if state == ContainerState::ContainerExited {
                assert_eq!(subject.exit_code, 37);
            }
        }

        for _ in 0..2 {
            service
                .stop_container(Request::new(StopContainerRequest {
                    container_id: id.clone(),
                    timeout: 0,
                }))
                .await
                .unwrap();
            service
                .remove_container(Request::new(RemoveContainerRequest {
                    container_id: id.clone(),
                }))
                .await
                .unwrap();
        }
        let deleted = tokio::time::timeout(Duration::from_secs(5), events.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(deleted.container_id, id);
        assert_eq!(
            deleted.container_event_type,
            ContainerEventType::ContainerDeletedEvent as i32
        );
        assert_eq!(deleted.containers_statuses.len(), 1);
        assert_eq!(deleted.containers_statuses[0].id, sibling);

        let mut reconnected = service
            .get_container_events(Request::new(GetEventsRequest {}))
            .await
            .unwrap()
            .into_inner();
        let next = create_wasi(&service, &pod, &module, "next", false).await;
        for stream in [&mut events, &mut reconnected] {
            let event = tokio::time::timeout(Duration::from_secs(5), stream.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(event.container_id, next);
            assert_eq!(
                event.container_event_type,
                ContainerEventType::ContainerCreatedEvent as i32
            );
        }
    }

    #[tokio::test]
    async fn lagged_subscriber_is_terminated() {
        let (_tmp, service, module) = setup();
        let pod = wasi_pod(&service).await;
        let id = create_wasi(&service, &pod, &module, "subject", false).await;
        let mut state = service
            ._state_manager
            .get_container_state(&id)
            .await
            .unwrap()
            .unwrap();
        let mut events = service
            .get_container_events(Request::new(GetEventsRequest {}))
            .await
            .unwrap()
            .into_inner();
        let capacity = crate::core::state::CONTAINER_EVENT_CAPACITY;
        for offset in 0..=capacity {
            state.status = ContainerStatus::Running;
            state.started_at =
                Some(state.created_at + chrono::Duration::nanoseconds(offset as i64 + 1));
            service
                ._state_manager
                .save_container_state(&state)
                .await
                .unwrap();
        }
        let error = events.next().await.unwrap().unwrap_err();
        assert_eq!(error.code(), tonic::Code::ResourceExhausted);
        assert!(events.next().await.is_none());
    }
}

#[cfg(test)]
mod implicit_cleanup_tests {
    use super::*;

    #[tokio::test]
    async fn conditional_cleanup_preserves_foreign_and_shared_sandboxes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.runtime.sandboxes.wasm_enabled = true;
        config.storage.container_dir = tmp.path().join("containers");
        let config = Arc::new(config);
        let state = Arc::new(StateManager::new(tmp.path().join("state")).unwrap());
        let registry = Arc::new(SandboxRegistry::new(&config).unwrap());
        let containers = Arc::new(ContainerManager::new(
            config.clone(),
            state.clone(),
            registry.clone(),
        ));
        let service = NautilusRuntimeService {
            pod_manager: Arc::new(PodManager::new(
                config.clone(),
                state.clone(),
                containers.clone(),
            )),
            container_manager: containers,
            sandbox_registry: registry,
            pod_net: Arc::new(PodNet::new(config.clone())),
            policy: Arc::new(crate::policy::PolicyEngine::new(&config)),
            images: Arc::new(crate::storage::ImageManager::new(config.clone())),
            agent_timers: Default::default(),
            workspace_gate: Default::default(),
            vm_ready: Default::default(),
            external_rro: Default::default(),
            idmap_support: Default::default(),
            _config: config,
            _state_manager: state,
        };
        for (namespace, has_sibling, should_remove) in [
            ("default", false, false),
            ("ctl", true, false),
            ("ctl", false, true),
        ] {
            let id = service
                .run_pod_sandbox(Request::new(RunPodSandboxRequest {
                    config: Some(PodSandboxConfig {
                        metadata: Some(PodSandboxMetadata {
                            namespace: namespace.into(),
                            ..Default::default()
                        }),
                        labels: [("nautilus.ctl".into(), "true".into())]
                            .into_iter()
                            .collect(),
                        ..Default::default()
                    }),
                    runtime_handler: "wasi".into(),
                }))
                .await
                .unwrap()
                .into_inner()
                .pod_sandbox_id;
            if has_sibling {
                let module = tmp.path().join("sibling.wasm");
                std::fs::write(&module, b"\0asm\x01\0\0\0").unwrap();
                let cid = service
                    .create_container(Request::new(CreateContainerRequest {
                        pod_sandbox_id: id.clone(),
                        config: Some(ContainerConfig {
                            metadata: Some(ContainerMetadata {
                                name: "sibling".into(),
                                ..Default::default()
                            }),
                            image: Some(ImageSpec {
                                image: module.display().to_string(),
                                ..Default::default()
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    }))
                    .await
                    .unwrap()
                    .into_inner()
                    .container_id;
                // Model the state of a sibling restarted since the client's list snapshot.
                let mut restarted = service
                    ._state_manager
                    .get_container_state(&cid)
                    .await
                    .unwrap()
                    .unwrap();
                restarted.id = uuid::Uuid::new_v4().to_string();
                restarted.status = ContainerStatus::Running;
                service
                    ._state_manager
                    .save_container_state(&restarted)
                    .await
                    .unwrap();
                for condition in ["exited", "not-running"] {
                    let mut rm = Request::new(RemoveContainerRequest {
                        container_id: restarted.id.clone(),
                    });
                    rm.metadata_mut().insert(
                        "nautilus-remove-if",
                        tonic::metadata::MetadataValue::from_static(condition),
                    );
                    assert_eq!(
                        service.remove_container(rm).await.unwrap_err().code(),
                        tonic::Code::FailedPrecondition
                    );
                }
                assert!(service
                    ._state_manager
                    .get_container_state(&restarted.id)
                    .await
                    .unwrap()
                    .is_some());
            }
            let mut conditional = Request::new(RemovePodSandboxRequest {
                pod_sandbox_id: id.clone(),
            });
            conditional
                .metadata_mut()
                .insert("nautilus-if-implicit-empty", "true".parse().unwrap());
            service.remove_pod_sandbox(conditional).await.unwrap();
            assert_eq!(
                service
                    .pod_manager
                    .get_pod_state(&id)
                    .await
                    .unwrap()
                    .is_none(),
                should_remove
            );
            // Unconditional CRI removes a Running sandbox and its containers; repeat is a no-op.
            for _ in 0..2 {
                service
                    .remove_pod_sandbox(Request::new(RemovePodSandboxRequest {
                        pod_sandbox_id: id.clone(),
                    }))
                    .await
                    .unwrap();
            }
            assert!(service
                .container_manager
                .list_containers_in_pod(&id)
                .await
                .unwrap()
                .is_empty());
            assert!(service
                .pod_manager
                .get_pod_state(&id)
                .await
                .unwrap()
                .is_none());
        }
    }
}
