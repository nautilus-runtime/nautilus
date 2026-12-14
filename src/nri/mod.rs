//! Optional, local NRI lifecycle plugins for native OCI workloads.
//! The registration write lock spans snapshot and Synchronize. A concurrent
//! publication either appears in that snapshot or reaches the new plugin.
mod resources;
mod wire;
use crate::cri::NautilusRuntimeService;
use crate::sandbox::ResourceLimits;
// The upstream schema includes unused mutation messages and prefixed enum names.
#[allow(dead_code, clippy::enum_variant_names)]
mod api {
    tonic::include_proto!("nri.pkg.api.v1alpha1");
}

use crate::core::{
    state::{ContainerState, ContainerStatus, PodState, PodStatus},
    Error, Result, StateManager,
};
use api::Event;
use prost::Message;
use std::{
    io,
    os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    net::{UnixListener, UnixStream},
    sync::{mpsc, oneshot, RwLock, Semaphore},
    time::timeout,
};
use wire::Wire;

const TIMEOUT: Duration = Duration::from_secs(10);
const REGISTRATION: Duration = Duration::from_secs(5);

#[derive(Debug, Default)]
pub(crate) struct Plugins(Vec<Plugin>);

#[derive(Debug)]
struct Plugin {
    name: String,
    index: String,
    events: i32,
    tx: mpsc::Sender<Call>,
}

struct Call {
    method: &'static str,
    data: Vec<u8>,
    reply: oneshot::Sender<io::Result<Vec<u8>>>,
}

// Only remove the socket this instance bound, including during shutdown.
pub struct Listener {
    path: PathBuf,
    inode: u64,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.task.abort();
        if std::fs::symlink_metadata(&self.path).is_ok_and(|s| s.ino() == self.inode) {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl StateManager {
    pub async fn listen_nri(
        self: &Arc<Self>,
        path: &Path,
        runtime: NautilusRuntimeService,
    ) -> Result<Listener> {
        if !path.is_absolute() || self.nri.get().is_some() {
            return Err(Error::Config(
                "expected one absolute NRI socket path".into(),
            ));
        }
        let parent = path
            .parent()
            .ok_or_else(|| Error::Config("missing NRI socket directory".into()))?;
        let dir = std::fs::metadata(parent)?;
        if dir.uid() != 0 || dir.mode() & 0o022 != 0 {
            return Err(Error::Config(
                "NRI requires a private root-owned socket directory".into(),
            ));
        }
        if let Ok(meta) = std::fs::symlink_metadata(path) {
            if !meta.file_type().is_socket()
                || meta.uid() != 0
                || !matches!(UnixStream::connect(path).await,Err(e) if e.kind()==io::ErrorKind::ConnectionRefused)
            {
                return Err(Error::Config("NRI socket path is in use".into()));
            }
            std::fs::remove_file(path)?;
        }
        let listener = UnixListener::bind(path)?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
        let inode = std::fs::symlink_metadata(path)?.ino();
        self.nri
            .set(RwLock::default())
            .map_err(|_| Error::Config("NRI already enabled".into()))?;
        let state = self.clone();
        let task = tokio::spawn(async move {
            let slots = Arc::new(Semaphore::new(32));
            let mut peers = tokio::task::JoinSet::new();
            loop {
                let socket = match listener.accept().await {
                    Ok((socket, _)) if socket.peer_cred().is_ok_and(|p| p.uid() == 0) => socket,
                    Ok(_) => continue,
                    Err(e) => {
                        tracing::warn!(%e, "NRI accept failed");
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        continue;
                    }
                };
                let Ok(slot) = slots.clone().try_acquire_owned() else {
                    continue;
                };
                let state = state.clone();
                let runtime = runtime.clone();
                while peers.try_join_next().is_some() {}
                peers.spawn(async move {
                    let _slot = slot;
                    if let Err(e) = serve(&state, Wire::new(socket), runtime).await {
                        tracing::warn!(%e, "NRI plugin disconnected");
                    }
                });
            }
        });
        Ok(Listener {
            path: path.to_owned(),
            inode,
            task,
        })
    }

    pub(crate) async fn plugins(&self) -> Option<tokio::sync::RwLockReadGuard<'_, Plugins>> {
        Some(self.nri.get()?.read().await)
    }
}

async fn register(state: &StateManager, wire: &mut Wire) -> Result<mpsc::Receiver<Call>> {
    let reg = timeout(REGISTRATION, wire.register())
        .await
        .map_err(io::Error::other)??;
    let cfg = api::ConfigureRequest {
        runtime_name: crate::RUNTIME_NAME.into(),
        runtime_version: crate::VERSION.into(),
        registration_timeout: REGISTRATION.as_millis() as i64,
        request_timeout: TIMEOUT.as_millis() as i64,
        nri_version: "v0.12.2".into(),
        ..Default::default()
    };
    let config = timeout(REGISTRATION, wire.call("Configure", cfg.encode_to_vec()))
        .await
        .map_err(io::Error::other)??
        .result()?;
    let mask = api::ConfigureResponse::decode(&*config)
        .map_err(io::Error::other)?
        .events;
    let mut plugins = state.nri.get().expect("listener initialized").write().await;
    plugins.0.retain(|p| !p.tx.is_closed());
    if plugins
        .0
        .iter()
        .any(|p| p.index == reg.plugin_idx && p.name == reg.plugin_name)
    {
        return Err(Error::Runtime("duplicate NRI registration".into()));
    }
    let snapshot = api::SynchronizeRequest {
        pods: state
            .list_pods()
            .await?
            .iter()
            .filter(|p| native(p) && p.status != PodStatus::Pending)
            .map(pod)
            .collect(),
        containers: state
            .list_containers()
            .await?
            .iter()
            .filter(|c| c.sandbox_kind == "runc")
            .map(container)
            .collect(),
        more: false,
    };
    let sync = timeout(TIMEOUT, wire.call("Synchronize", snapshot.encode_to_vec()))
        .await
        .map_err(io::Error::other)??
        .result()?;
    let response = api::SynchronizeResponse::decode(&*sync).map_err(io::Error::other)?;
    if !response.update.is_empty() {
        return Err(Error::Runtime(
            "NRI synchronization updates unsupported".into(),
        ));
    }
    let (tx, rx) = mpsc::channel(32);
    plugins.0.push(Plugin {
        name: reg.plugin_name,
        index: reg.plugin_idx,
        events: mask,
        tx,
    });
    plugins.0.sort_by(|a, b| a.index.cmp(&b.index));
    Ok(rx)
}

// One owner per connection. A cancelled caller never leaves half a ttrpc
// response in the stream for the next request.
async fn serve(
    state: &StateManager,
    mut wire: Wire,
    runtime: NautilusRuntimeService,
) -> Result<()> {
    let mut calls = register(state, &mut wire).await?;
    // An eviction may synchronously emit StopContainer back to this peer.
    // Keep serving callbacks, and leave accepted work running on disconnect.
    let mut pending: Option<tokio::task::JoinHandle<(u32, UpdateResult)>> = None;
    loop {
        tokio::select! {
            ready = wire.readable() => {
                ready?;
                match timeout(TIMEOUT, wire.unsolicited()).await.map_err(io::Error::other)? {
                    Err(e) if e.kind()==io::ErrorKind::UnexpectedEof => return Ok(()),
                    Ok(Some((id,req))) => {
                        if pending.is_some() {
                            timeout(TIMEOUT, wire.respond_update(id,Err("NRI update already in progress"))).await.map_err(io::Error::other)??;
                        } else {
                            let runtime = runtime.clone();
                            pending = Some(tokio::spawn(async move { (id,apply(&runtime,req).await) }));
                        }
                    }
                    Ok(None) => (),
                    Err(e) => return Err(e.into()),
                }
            }
            result = async { pending.as_mut().unwrap().await }, if pending.is_some() => {
                pending=None;
                let (id,response) = result.map_err(io::Error::other)?;
                timeout(TIMEOUT, wire.respond_update(id,response)).await.map_err(io::Error::other)??;
            }
            call = calls.recv() => {
                let Some(call) = call else {return Ok(())};
                if call.reply.is_closed() {continue;}
                let response = timeout(TIMEOUT,wire.call(call.method,call.data)).await.map_err(io::Error::other)??;
                let _ = call.reply.send(response.result());
            }
        }
    }
}

type UpdateResult = std::result::Result<api::UpdateContainersResponse, &'static str>;

async fn apply(
    runtime: &NautilusRuntimeService,
    req: api::UpdateContainersRequest,
) -> UpdateResult {
    // The API has no failed-evictions field. Accept a single eviction on its own.
    if !req.evict.is_empty() {
        if req.evict.len() != 1 || !req.update.is_empty() {
            return Err("send one NRI eviction separately");
        }
        let id = &req.evict[0].container_id;
        runtime.nri_change(id, None).await.map_err(|e| {
            tracing::warn!(%e,container_id=%id,"NRI eviction failed");
            "NRI eviction failed"
        })?;
        return Ok(Default::default());
    }
    let mut ids = std::collections::HashSet::new();
    if req.update.len() > 64
        || req
            .update
            .iter()
            .any(|u| u.container_id.is_empty() || !ids.insert(&u.container_id))
    {
        return Err("NRI update requires at most 64 unique container IDs");
    }
    let mut failed = Vec::new();
    for u in req.update {
        let result = match resources::update(&u) {
            Ok(patch) => runtime.nri_change(&u.container_id, Some(patch)).await,
            Err(e) => Err(e),
        };
        if let Err(e) = result {
            tracing::warn!(%e,container_id=%u.container_id,"NRI update failed");
            if !u.ignore_failure {
                failed.push(u);
            }
        }
    }
    Ok(api::UpdateContainersResponse { failed })
}

fn native(p: &PodState) -> bool {
    p.runtime_handler == "runc" && !p.vm_probe
}

fn pod(p: &PodState) -> api::PodSandbox {
    api::PodSandbox {
        id: p.id.clone(),
        name: p.name.clone(),
        namespace: p.namespace.clone(),
        uid: p.uid.clone(),
        labels: p.labels.clone(),
        annotations: p.annotations.clone(),
        runtime_handler: p.runtime_handler.clone(),
        ips: (!p.network_ip.is_empty())
            .then(|| p.network_ip.clone())
            .into_iter()
            .collect(),
        linux: Some(api::LinuxPodSandbox {
            cgroup_parent: p.cgroup_parent.clone(),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn container(c: &ContainerState) -> api::Container {
    use api::ContainerState as C;
    let state = match c.status {
        ContainerStatus::Created => C::ContainerCreated,
        ContainerStatus::Running => C::ContainerRunning,
        ContainerStatus::Paused => C::ContainerPaused,
        ContainerStatus::Stopped => C::ContainerStopped,
        ContainerStatus::Unknown => C::ContainerUnknown,
    };
    api::Container {
        id: c.id.clone(),
        pod_sandbox_id: c.pod_id.clone(),
        name: c.name.clone(),
        state: state as i32,
        labels: c.labels.clone(),
        annotations: c.annotations.clone(),
        image: Some(api::Image {
            name: c.image.clone(),
            config_digest: c.image_id.clone(),
            ..Default::default()
        }),
        linux: Some(api::LinuxContainer {
            resources: c.resources.as_ref().map(resources::encode),
            ..Default::default()
        }),
        pid: c.pid.unwrap_or_default(),
        created_at: c.created_at.timestamp_nanos_opt().unwrap_or_default(),
        started_at: c
            .started_at
            .and_then(|t| t.timestamp_nanos_opt())
            .unwrap_or_default(),
        finished_at: c
            .finished_at
            .and_then(|t| t.timestamp_nanos_opt())
            .unwrap_or_default(),
        exit_code: c.exit_code.unwrap_or_default(),
        status_reason: c.finish_reason.clone(),
        user: c.initial_user.as_ref().map(|u| api::User {
            uid: u.uid,
            gid: u.gid,
            additional_gids: u.groups.clone(),
        }),
        ..Default::default()
    }
}

impl Plugin {
    fn subscribed(&self, event: Event) -> bool {
        !self.tx.is_closed() && self.events & (1 << (event as i32 - 1)) != 0
    }
    async fn admission<R: Message + Default>(
        &self,
        method: &'static str,
        req: impl Message,
    ) -> Result<R> {
        timeout(TIMEOUT, self.call(method, req.encode_to_vec()))
            .await
            .map_err(io::Error::other)
            .and_then(|r| r)
            .and_then(|bytes| R::decode(&*bytes).map_err(io::Error::other))
            .map_err(|e| Error::Runtime(format!("NRI {} {method}: {e}", self.name)))
    }

    async fn call(&self, method: &'static str, data: Vec<u8>) -> io::Result<Vec<u8>> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(Call {
                method,
                data,
                reply,
            })
            .await
            .map_err(|_| io::Error::other("plugin disconnected"))?;
        rx.await.map_err(io::Error::other)?
    }
}

impl Plugins {
    async fn dispatch(
        &self,
        event: Event,
        method: &'static str,
        request: impl Message,
    ) -> Result<()> {
        let admission = matches!(event, Event::RunPodSandbox | Event::StartContainer);
        for plugin in &self.0 {
            if !plugin.subscribed(event) {
                continue;
            }
            let result = timeout(TIMEOUT, plugin.call(method, request.encode_to_vec()))
                .await
                .map_err(io::Error::other)
                .and_then(|r| r);
            let result = result.and_then(|bytes| {
                if event == Event::StopContainer
                    && !api::StopContainerResponse::decode(&*bytes)?
                        .update
                        .is_empty()
                {
                    return Err(io::Error::new(
                        io::ErrorKind::Unsupported,
                        "NRI stop updates are not supported",
                    ));
                }
                Ok(())
            });
            if let Err(e) = result {
                if admission {
                    return Err(Error::Runtime(format!("NRI {} {method}: {e}", plugin.name)));
                }
                tracing::warn!(plugin=%plugin.name,method,%e,"NRI notification failed");
            }
        }
        Ok(())
    }

    pub(crate) async fn run(&self, p: &PodState) -> Result<()> {
        if !native(p) {
            return Ok(());
        }
        self.dispatch(
            Event::RunPodSandbox,
            "RunPodSandbox",
            api::RunPodSandboxRequest { pod: Some(pod(p)) },
        )
        .await
    }
    pub(crate) async fn stop(&self, p: &PodState) {
        if native(p) {
            let _ = self
                .dispatch(
                    Event::StopPodSandbox,
                    "StopPodSandbox",
                    api::StopPodSandboxRequest { pod: Some(pod(p)) },
                )
                .await;
        }
    }
    pub(crate) async fn remove(&self, p: &PodState) {
        if native(p) && p.status != PodStatus::Pending {
            let _ = self
                .dispatch(
                    Event::RemovePodSandbox,
                    "RemovePodSandbox",
                    api::RemovePodSandboxRequest { pod: Some(pod(p)) },
                )
                .await;
        }
    }
    pub(crate) async fn start(&self, p: &PodState, c: &ContainerState) -> Result<()> {
        self.dispatch(
            Event::StartContainer,
            "StartContainer",
            api::StartContainerRequest {
                pod: Some(pod(p)),
                container: Some(container(c)),
            },
        )
        .await
    }
    pub(crate) async fn create(&self, p: &PodState, c: &mut ContainerState) -> Result<()> {
        let mut claimed = crate::sandbox::ResourceLimits::default();
        for plugin in &self.0 {
            if !plugin.subscribed(Event::CreateContainer) {
                continue;
            }
            let req = api::CreateContainerRequest {
                pod: Some(pod(p)),
                container: Some(container(c)),
            };
            let reply = plugin.admission("CreateContainer", req).await?;
            resources::adjustment(reply, &mut claimed)
                .map_err(|e| Error::Runtime(format!("NRI {} CreateContainer: {e}", plugin.name)))?;
            if !claimed.is_empty() {
                if p.agent_expires_at.is_some() {
                    return Err(Error::Precondition(
                        "NRI cannot adjust fixed agent limits".into(),
                    ));
                }
                let limits = c.resources.get_or_insert_default();
                *limits = limits.with_resize(&claimed)?;
            }
        }
        Ok(())
    }
    pub(crate) async fn update(
        &self,
        p: &PodState,
        c: &ContainerState,
        mut patch: ResourceLimits,
    ) -> Result<ResourceLimits> {
        let mut claimed = ResourceLimits::default();
        let old = c.resources.clone().unwrap_or_default();
        for plugin in self
            .0
            .iter()
            .filter(|p| p.subscribed(Event::UpdateContainer))
        {
            let req = api::UpdateContainerRequest {
                pod: Some(pod(p)),
                container: Some(container(c)),
                linux_resources: Some(resources::encode(&old.with_resize(&patch)?)),
            };
            let reply: api::UpdateContainerResponse =
                plugin.admission("UpdateContainer", req).await?;
            if !reply.evict.is_empty()
                || reply.update.len() > 1
                || reply.update.iter().any(|u| u.container_id != c.id)
            {
                return Err(Error::Runtime(
                    "NRI update hook may only adjust the target".into(),
                ));
            }
            if let Some(u) = reply.update.first() {
                resources::claim(&mut claimed, resources::update(u)?)?;
                patch = patch.with_resize(&claimed)?;
            }
        }
        Ok(patch)
    }

    pub(crate) async fn post_update(&self, p: &PodState, c: &ContainerState) {
        let _ = self
            .dispatch(
                Event::PostUpdateContainer,
                "PostUpdateContainer",
                api::PostUpdateContainerRequest {
                    pod: Some(pod(p)),
                    container: Some(container(c)),
                },
            )
            .await;
    }

    pub(crate) async fn committed(
        &self,
        p: &PodState,
        c: &ContainerState,
        kind: crate::core::state::ContainerEventKind,
    ) {
        use crate::core::state::ContainerEventKind::*;
        let pod = Some(pod(p));
        let container = Some(container(c));
        let _ = match kind {
            Created => {
                self.dispatch(
                    Event::PostCreateContainer,
                    "PostCreateContainer",
                    api::PostCreateContainerRequest { pod, container },
                )
                .await
            }
            Started => {
                self.dispatch(
                    Event::PostStartContainer,
                    "PostStartContainer",
                    api::PostStartContainerRequest { pod, container },
                )
                .await
            }
            Stopped => {
                self.dispatch(
                    Event::StopContainer,
                    "StopContainer",
                    api::StopContainerRequest { pod, container },
                )
                .await
            }
            Deleted => {
                self.dispatch(
                    Event::RemoveContainer,
                    "RemoveContainer",
                    api::RemoveContainerRequest { pod, container },
                )
                .await
            }
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn unsubscribed_hooks_are_skipped() {
        let (tx, mut rx) = mpsc::channel(1);
        let plugins = Plugins(vec![Plugin {
            name: "test".into(),
            index: "00".into(),
            events: 1 << (Event::CreateContainer as i32 - 1),
            tx,
        }]);
        plugins
            .dispatch(
                Event::RunPodSandbox,
                "RunPodSandbox",
                api::RunPodSandboxRequest::default(),
            )
            .await
            .unwrap();
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn cleanup_continues_after_plugin_error() {
        let mut plugins = Plugins::default();
        let mut tasks = Vec::new();
        for index in ["00", "01"] {
            let (tx, mut rx) = mpsc::channel(1);
            plugins.0.push(Plugin {
                name: "test".into(),
                index: index.into(),
                events: 1 << (Event::StopPodSandbox as i32 - 1),
                tx,
            });
            tasks.push(tokio::spawn(async move {
                let call = rx.recv().await.unwrap();
                call.reply
                    .send(Err(io::Error::other("cleanup refused")))
                    .unwrap();
            }));
        }
        plugins
            .stop(&PodState {
                runtime_handler: "runc".into(),
                ..Default::default()
            })
            .await;
        drop(plugins);
        for task in tasks {
            task.await.unwrap();
        }
    }
}
