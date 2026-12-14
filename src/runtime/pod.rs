use crate::core::state::{PodResources, PodState, PodStatus};
use crate::core::{Config, Error, Result, StateManager};
use crate::runtime::ContainerManager;
use futures::{stream, StreamExt};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::RwLock;

mod vm;

pub struct PodManager {
    config: Arc<Config>,
    state_manager: Arc<StateManager>,
    container_manager: Arc<ContainerManager>,
    pods: Arc<RwLock<HashMap<String, PodState>>>,
    operations: crate::runtime::OperationLocks,
    id_reservations: tokio::sync::Mutex<()>,
}

impl PodManager {
    pub fn new(
        config: Arc<Config>,
        state_manager: Arc<StateManager>,
        container_manager: Arc<ContainerManager>,
    ) -> Self {
        Self {
            config,
            state_manager,
            container_manager,
            pods: Arc::new(RwLock::new(HashMap::new())),
            operations: Default::default(),
            id_reservations: Default::default(),
        }
    }

    /// Serialize resource and membership changes for this sandbox across RPCs.
    pub async fn operation_guard(&self, pod_id: &str) -> tokio::sync::OwnedMutexGuard<()> {
        self.operations.lock(pod_id).await
    }

    /// Kubelet owns the host Pod cgroup. It sends a complete configuration
    /// before applying a change and sends the previous one again on failure.
    pub(crate) async fn update_resources_locked(&self, id: &str, next: PodResources) -> Result<()> {
        let mut pod = self
            .get_pod_state(id)
            .await?
            .ok_or_else(|| Error::Pod(format!("pod sandbox {id} not found")))?;
        match pod.runtime_handler.as_str() {
            "vm" => {
                let boot = pod
                    .vm_attempt
                    .as_ref()
                    .and_then(|attempt| attempt.boot_resources.as_ref())
                    .ok_or_else(|| {
                        Error::Experimental("VM Pod has no recorded boot capacity".into())
                    })?;
                if next.overhead != boot.overhead {
                    return Err(Error::Precondition(
                        "cannot change running VM overhead".into(),
                    ));
                }
                if let Some(r) = &next.resources {
                    // A rollback may repeat the original unaligned Pod limit.
                    // Guest RAM itself was rounded down at boot.
                    let memory = if boot
                        .resources
                        .as_ref()
                        .is_some_and(|old| old.memory_limit_in_bytes == r.memory_limit_in_bytes)
                    {
                        0
                    } else {
                        r.memory_limit_in_bytes
                    };
                    boot.check_vm_capacity(r.cpu_quota, r.cpu_period, memory)?;
                }
            }
            "" | "runc" => {}
            _ => {
                return Err(Error::Experimental(
                    "unsupported sandbox resource update".into(),
                ))
            }
        }
        if pod.status != PodStatus::Running {
            return Err(Error::Precondition(format!(
                "pod sandbox {id} is not running"
            )));
        }
        if pod.sandbox_resources.as_ref() != Some(&next) {
            pod.sandbox_resources = Some(next);
            self.state_manager.commit_pod_resize(&pod).await?;
            self.pods.write().await.insert(id.to_owned(), pod);
        }
        Ok(())
    }

    /// Create a new pod
    #[expect(
        clippy::too_many_arguments,
        reason = "preserve the public positional constructor for existing callers"
    )]
    pub async fn create_pod(
        &self,
        namespace: &str,
        name: &str,
        uid: &str,
        runtime_handler: &str,
        labels: HashMap<String, String>,
        annotations: HashMap<String, String>,
        log_directory: &str,
        hostname: &str,
        dns_servers: &[String],
        dns_searches: &[String],
        dns_options: &[String],
        privileged: bool,
        host_network: bool,
        host_pid: bool,
        host_ipc: bool,
        pidns_holder_pid: Option<i32>,
    ) -> Result<String> {
        self.reserve_pod(PodState {
            namespace: namespace.into(),
            name: name.into(),
            uid: uid.into(),
            runtime_handler: runtime_handler.into(),
            labels,
            annotations,
            log_directory: log_directory.into(),
            hostname: hostname.into(),
            dns_servers: dns_servers.to_vec(),
            dns_searches: dns_searches.to_vec(),
            dns_options: dns_options.to_vec(),
            privileged,
            host_network,
            host_pid,
            host_ipc,
            pidns_holder_pid,
            ..Default::default()
        })
        .await
    }

    pub(crate) async fn reserve_pod(&self, mut pod_state: PodState) -> Result<String> {
        let pod_id = StateManager::generate_pod_id();
        pod_state.id.clone_from(&pod_id);
        pod_state.created_at = chrono::Utc::now();
        tracing::info!(%pod_id, namespace = %pod_state.namespace, name = %pod_state.name, "Creating Pod");

        // Include pending and stopped records. Only removal releases the range.
        let _reservation = if let Some(range) = pod_state.userns {
            let guard = self.id_reservations.lock().await;
            if self
                .state_manager
                .list_pods()
                .await?
                .iter()
                .filter_map(|p| p.userns)
                .any(|other| range.overlaps(other))
            {
                return Err(Error::Precondition(
                    "Pod user namespace range already reserved".into(),
                ));
            }
            Some(guard)
        } else {
            None
        };
        self.state_manager.save_pod_state(&pod_state).await?;

        // Cache in memory
        {
            let mut pods = self.pods.write().await;
            pods.insert(pod_id.clone(), pod_state);
        }

        Ok(pod_id)
    }

    /// Start a pod (setup network namespace and prepare for containers)
    pub async fn start_pod(&self, pod_id: &str) -> Result<()> {
        let _guard = self.operation_guard(pod_id).await;
        self.start_pod_locked(pod_id).await
    }

    /// The CRI caller keeps the same guard across network allocation and publication.
    pub(crate) async fn start_pod_locked(&self, pod_id: &str) -> Result<()> {
        self.start_pod_with_resources_locked(pod_id, &crate::vm::resources::VmResources::default())
            .await
    }

    pub(crate) async fn start_pod_with_resources_locked(
        &self,
        pod_id: &str,
        resources: &crate::vm::resources::VmResources,
    ) -> Result<()> {
        let mut pod_state = self
            .get_pod_state(pod_id)
            .await?
            .ok_or_else(|| Error::Pod(format!("Pod {} not found", pod_id)))?;

        if pod_state.status != PodStatus::Pending {
            return Err(Error::Pod(format!(
                "Pod {} is not in pending state, current status: {:?}",
                pod_id, pod_state.status
            )));
        }

        if pod_state.runtime_handler == "vm" {
            if pod_state.vm_attempt.is_some() {
                return Err(Error::Pod(
                    "managed VM must start through its CRI network reservation".into(),
                ));
            }
            let store = self.vm_store();
            let start = match &self.config.runtime.sandboxes.vm {
                Some(images) => store
                    .start_with_resources(pod_id, images, resources)
                    .await
                    .map_err(Error::from),
                None => Err(Error::Config("Pod VM images are not configured".into())),
            };
            if let Err(error) = start {
                self.reconcile_vm_pod(&store, &pod_state).await?;
                return Err(error);
            }
            // Guest reachability alone does not satisfy RunPodSandbox readiness.
            return Ok(());
        }

        // Network namespace setup lives in the CRI layer: PodNet (podnet.rs)
        // creates the holder + netns + CNI wiring and persists it via
        // set_pod_network(). Wasm pods intentionally stay host-net.
        let plugins = self.state_manager.plugins().await;
        if let Some(plugins) = plugins.as_ref() {
            plugins.run(&pod_state).await?;
        }
        pod_state.status = PodStatus::Running;

        self.state_manager.save_pod_state(&pod_state).await?;

        {
            let mut pods = self.pods.write().await;
            pods.insert(pod_id.to_string(), pod_state);
        }

        tracing::info!(pod_id = %pod_id, "Pod started");
        Ok(())
    }

    /// Stop a pod and all its containers
    pub async fn stop_pod(&self, pod_id: &str, grace_period: Option<u64>) -> Result<()> {
        let _guard = self.operation_guard(pod_id).await;
        self.stop_pod_locked(pod_id, grace_period).await
    }

    pub(crate) async fn stop_pod_locked(
        &self,
        pod_id: &str,
        grace_period: Option<u64>,
    ) -> Result<()> {
        let mut pod_state = self
            .get_pod_state(pod_id)
            .await?
            .ok_or_else(|| Error::Pod(format!("Pod {} not found", pod_id)))?;

        if pod_state.vm_attempt.is_some() {
            // Journal Stop before touching the VMM. A restart must continue
            // this Stop even if the guest had remained reachable on disk.
            self.mark_vm_stopping(&mut pod_state).await?;
        }
        if pod_state.status != PodStatus::Running && pod_state.runtime_handler != "vm" {
            return Err(Error::Pod(format!(
                "Pod {} is not running, current status: {:?}",
                pod_id, pod_state.status
            )));
        }

        let mut guest_lost = false;
        for container in self
            .container_manager
            .list_containers_in_pod(pod_id)
            .await?
        {
            // Guest Start or exit can precede the host status commit. Give the
            // live guest a chance to reap every init and drain its final log.
            let result = match &container.vm {
                Some(vm) if vm.preparing => {
                    self.container_manager.remove_container(&container.id).await
                }
                Some(vm) if !vm.logs_complete => {
                    self.container_manager
                        .stop_container(&container.id, grace_period)
                        .await
                }
                None if container.status == crate::core::state::ContainerStatus::Running => {
                    self.container_manager
                        .stop_container(&container.id, grace_period)
                        .await
                }
                _ => continue,
            };
            if let Err(e) = result {
                if pod_state.vm_attempt.is_none()
                    || self.vm_store().workload_channel(pod_id).await.is_ok()
                {
                    return Err(e);
                }
                // The guest agent is unreachable. The owned systemd unit
                // remains the authoritative way to stop all its workloads.
                guest_lost = true;
                break;
            }
        }
        if pod_state.runtime_handler == "vm" {
            self.vm_store().remove(pod_id).await?;
            if guest_lost {
                self.container_manager.guest_pod_lost(pod_id).await?;
            }
            if pod_state.vm_attempt.is_some() {
                crate::network::PodNet::new(self.config.clone())
                    .teardown_vm(pod_id)
                    .await?;
                pod_state.network_namespace = None;
                pod_state.network_ip.clear();
            }
        }
        let plugins = self.state_manager.plugins().await;
        if let Some(plugins) = plugins.as_ref() {
            plugins.stop(&pod_state).await;
        }
        pod_state.status = PodStatus::Succeeded;

        self.state_manager.save_pod_state(&pod_state).await?;

        {
            let mut pods = self.pods.write().await;
            pods.insert(pod_id.to_string(), pod_state);
        }

        tracing::info!(pod_id = %pod_id, "Pod stopped");
        Ok(())
    }

    /// Remove a pod and all its containers
    pub async fn remove_pod(&self, pod_id: &str) -> Result<()> {
        let _guard = self.operation_guard(pod_id).await;
        self.remove_pod_locked(pod_id).await
    }

    pub(crate) async fn remove_pod_locked(&self, pod_id: &str) -> Result<()> {
        let pod_state = self
            .get_pod_state(pod_id)
            .await?
            .ok_or_else(|| Error::Pod(format!("Pod {} not found", pod_id)))?;

        if pod_state.status == PodStatus::Running {
            return Err(Error::Pod(format!("Cannot remove running pod {}", pod_id)));
        }

        for container in self
            .container_manager
            .list_containers_in_pod(pod_id)
            .await?
        {
            self.container_manager
                .remove_container(&container.id)
                .await?;
        }
        if pod_state.runtime_handler == "vm" {
            self.vm_store().remove(pod_id).await?;
            if pod_state.vm_attempt.is_some() {
                crate::network::PodNet::new(self.config.clone())
                    .teardown_vm(pod_id)
                    .await?;
            }
        }

        // Remove from state manager
        let plugins = self.state_manager.plugins().await;
        self.state_manager.delete_pod_state(pod_id).await?;
        if let Some(plugins) = plugins {
            plugins.remove(&pod_state).await;
        }

        // Remove from memory cache
        {
            let mut pods = self.pods.write().await;
            pods.remove(pod_id);
        }

        tracing::info!(pod_id = %pod_id, "Pod removed");
        Ok(())
    }

    /// Add a container to a pod
    pub async fn add_container_to_pod(&self, pod_id: &str, container_id: &str) -> Result<()> {
        let mut pod_state = self
            .get_pod_state(pod_id)
            .await?
            .ok_or_else(|| Error::Pod(format!("Pod {} not found", pod_id)))?;

        if !pod_state.containers.contains(&container_id.to_string()) {
            pod_state.containers.push(container_id.to_string());

            self.state_manager.save_pod_state(&pod_state).await?;

            {
                let mut pods = self.pods.write().await;
                pods.insert(pod_id.to_string(), pod_state);
            }
        }

        Ok(())
    }

    /// Remove a container from a pod
    pub async fn remove_container_from_pod(&self, pod_id: &str, container_id: &str) -> Result<()> {
        let mut pod_state = self
            .get_pod_state(pod_id)
            .await?
            .ok_or_else(|| Error::Pod(format!("Pod {} not found", pod_id)))?;

        pod_state.containers.retain(|id| id != container_id);

        self.state_manager.save_pod_state(&pod_state).await?;

        {
            let mut pods = self.pods.write().await;
            pods.insert(pod_id.to_string(), pod_state);
        }

        Ok(())
    }

    /// Get pod state
    pub async fn get_pod_state(&self, pod_id: &str) -> Result<Option<PodState>> {
        // First check memory cache
        {
            let pods = self.pods.read().await;
            if let Some(state) = pods.get(pod_id) {
                return Ok(Some(state.clone()));
            }
        }

        // If not in cache, load from state manager
        if let Some(state) = self.state_manager.get_pod_state(pod_id).await? {
            // A concurrent update may already have published a newer snapshot.
            let mut pods = self.pods.write().await;
            Ok(Some(pods.entry(pod_id.to_owned()).or_insert(state).clone()))
        } else {
            Ok(None)
        }
    }

    /// List all pods
    pub async fn list_pods(&self) -> Result<Vec<PodState>> {
        Ok(self
            .state_manager
            .list_pods()
            .await?
            .into_iter()
            .filter(|pod| !pod.vm_probe)
            .collect())
    }

    pub(crate) fn vm_store(&self) -> crate::vm::owner::PodVmStore {
        crate::vm::owner::PodVmStore::new(self.config.runtime.state_dir.join("vms"))
    }

    /// Reconcile the recorded VM attempts before accepting CRI requests.
    pub async fn recover_vm_pods(&self) -> Result<()> {
        let store = self.vm_store();
        let attempts = self.state_manager.vm_pods_for_recovery().await?;
        // Independent VMs can be queried concurrently. Bound the number of
        // simultaneous system manager requests during a large node restart.
        let mut recovery = stream::iter(attempts)
            .map(|pod| {
                let store = &store;
                async move { self.reconcile_vm_pod(store, &pod).await }
            })
            .buffer_unordered(8);
        while let Some(result) = recovery.next().await {
            result?;
        }
        Ok(())
    }

    async fn reconcile_vm_pod(
        &self,
        store: &crate::vm::owner::PodVmStore,
        pod: &PodState,
    ) -> Result<()> {
        if pod.vm_probe {
            let _guard = self.operation_guard(&pod.id).await;
            if let Err(error) = self.rollback_vm_locked(&pod.id).await {
                tracing::warn!(pod_id=%pod.id,%error,"VM startup probe cleanup retained");
            }
            return Ok(());
        }
        if let Some(attempt) = &pod.vm_attempt {
            return self.recover_managed_vm(store, pod, attempt).await;
        }
        let status = match store.recover(&pod.id).await {
            Ok(Some(_)) => PodStatus::Pending,
            Ok(None) => PodStatus::Failed,
            Err(error) => {
                tracing::warn!(pod_id=%pod.id, %error, "Cannot verify Pod VM ownership");
                PodStatus::Unknown
            }
        };
        if status != pod.status {
            self.update_pod_status(&pod.id, status).await?;
        }
        Ok(())
    }

    /// Get pod status
    pub async fn get_pod_status(&self, pod_id: &str) -> Result<Option<PodStatus>> {
        if let Some(pod_state) = self.get_pod_state(pod_id).await? {
            Ok(Some(pod_state.status))
        } else {
            Ok(None)
        }
    }

    /// Update pod status
    pub async fn update_pod_status(&self, pod_id: &str, status: PodStatus) -> Result<()> {
        if let Some(mut pod_state) = self.get_pod_state(pod_id).await? {
            pod_state.status = status;

            self.state_manager.save_pod_state(&pod_state).await?;

            {
                let mut pods = self.pods.write().await;
                pods.insert(pod_id.to_string(), pod_state);
            }
        }
        Ok(())
    }

    /// Persist the network setup produced by `PodNet::reserve` and `PodNet::attach`.
    pub async fn set_pod_network(
        &self,
        pod_id: &str,
        netns_path: &str,
        ip: &str,
        holder_pid: i32,
    ) -> Result<()> {
        if let Some(mut pod_state) = self.get_pod_state(pod_id).await? {
            pod_state.network_namespace = Some(netns_path.to_string());
            pod_state.network_ip = ip.to_string();
            pod_state.netns_holder_pid = Some(holder_pid);

            self.state_manager.save_pod_state(&pod_state).await?;

            let mut pods = self.pods.write().await;
            pods.insert(pod_id.to_string(), pod_state);
        }
        Ok(())
    }

    /// Persist the pod's shared PID namespace parked-init pid (None clears it).
    pub async fn set_pod_pidns(&self, pod_id: &str, pid: Option<i32>) -> Result<()> {
        if let Some(mut pod_state) = self.get_pod_state(pod_id).await? {
            pod_state.pidns_holder_pid = pid;
            self.state_manager.save_pod_state(&pod_state).await?;
            let mut pods = self.pods.write().await;
            pods.insert(pod_id.to_string(), pod_state);
        }
        Ok(())
    }

    /// Persist the pod IPC namespace holder pid (None clears it).
    pub async fn set_pod_ipc(&self, pod_id: &str, holder_pid: Option<i32>) -> Result<()> {
        if let Some(mut pod_state) = self.get_pod_state(pod_id).await? {
            pod_state.ipc_holder_pid = holder_pid;
            self.state_manager.save_pod_state(&pod_state).await?;
            let mut pods = self.pods.write().await;
            pods.insert(pod_id.to_string(), pod_state);
        }
        Ok(())
    }

    /// Clear the network handle after CNI and namespace cleanup succeed.
    pub async fn clear_pod_network(&self, pod_id: &str) -> Result<()> {
        if let Some(mut pod_state) = self.get_pod_state(pod_id).await? {
            pod_state.network_namespace = None;
            pod_state.network_ip = String::new();
            pod_state.netns_holder_pid = None;

            self.state_manager.save_pod_state(&pod_state).await?;

            let mut pods = self.pods.write().await;
            pods.insert(pod_id.to_string(), pod_state);
        }
        Ok(())
    }
}
