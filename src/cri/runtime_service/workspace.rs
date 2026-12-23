//! Node-local single-writer workspaces. Only CreateContainer can acquire a
//! persistent reference. Its reservation spans preparation and the sled write.
use super::{NautilusRuntimeService, PodState};
use crate::cri::transfer::{download, upload, Download};
use crate::proto::transfer::{
    workspace_server::Workspace, ArchiveChunk, WorkspaceInfo, WorkspaceList, WorkspaceListRequest,
    WorkspaceRequest,
};
use crate::sandbox::VolumeMount;
use crate::storage::{snapshot::check_unmounted, workspace_archive as archive};
use crate::{Error, Result};
use std::collections::HashSet;
use std::fs::{self, File};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use tokio::sync::OwnedMutexGuard;
use tonic::{Request, Response, Status, Streaming};
use uuid::Uuid;

type Reply<T> = std::result::Result<Response<T>, Status>;
type Guard = OwnedMutexGuard<()>;

fn valid(name: &str) -> bool {
    (1..=64).contains(&name.len())
        && name.starts_with(|c: char| c.is_ascii_alphanumeric())
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._-".contains(c))
}

struct Store {
    root: PathBuf,
    busy: HashSet<PathBuf>,
}

fn info(path: &Path) -> Result<WorkspaceInfo> {
    Ok(WorkspaceInfo {
        host_path: path
            .to_str()
            .ok_or_else(|| Error::Config("workspace path must be UTF-8".into()))?
            .into(),
    })
}

impl Store {
    fn open(&self) -> Result<()> {
        if !self.root.is_absolute() {
            return Err(Error::Config("workspace storage must be absolute".into()));
        }
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&self.root)?;
        if fs::canonicalize(&self.root)? != self.root {
            return Err(Error::Config("use canonical workspace storage path".into()));
        }
        // Only this service creates hidden entries under the private root.
        // A killed daemon may have left an unpublished restore or a retired tree.
        for e in fs::read_dir(&self.root)? {
            let e = e?;
            if e.file_name().to_string_lossy().starts_with(".stage-") {
                check_unmounted(&e.path())?;
                fs::remove_dir_all(e.path())?;
            }
        }
        Ok(())
    }

    fn path(&self, name: &str) -> Result<PathBuf> {
        if !valid(name) {
            return Err(Error::Config("invalid workspace name".into()));
        }
        let path = self.root.join(name);
        if self.busy.iter().any(|v| v.starts_with(&path)) {
            return Err(Error::Precondition(
                "workspace is in use until container removal".into(),
            ));
        }
        Ok(path)
    }

    fn resolve(&self, name: &str) -> Result<PathBuf> {
        let parent = self.path(name)?;
        if !parent.is_dir() {
            return Err(Error::Container("workspace does not exist".into()));
        }
        let mut entries = fs::read_dir(&parent)?;
        let entry = entries
            .next()
            .transpose()?
            .ok_or_else(|| Error::Precondition("missing workspace generation".into()))?;
        let data = entry.path();
        if entries.next().is_some()
            || Uuid::parse_str(&entry.file_name().to_string_lossy()).is_err()
            || !entry.file_type()?.is_dir()
            || data.canonicalize()? != data
        {
            return Err(Error::Precondition("invalid workspace generation".into()));
        }
        check_unmounted(&data)?;
        Ok(data)
    }

    fn snapshot(&self, name: &str) -> Result<File> {
        archive::pack(&self.resolve(name)?, tempfile::tempfile_in(&self.root)?)
    }

    fn create(&self, req: WorkspaceRequest, file: Option<File>) -> Result<WorkspaceInfo> {
        let dest = self.path(&req.name)?;
        if dest.try_exists()? {
            return Err(Error::Precondition("workspace already exists".into()));
        }
        let tmp = tempfile::Builder::new()
            .prefix(".stage-")
            .tempdir_in(&self.root)?;
        let generation = Uuid::new_v4().to_string();
        let path = tmp.path().join(&generation);
        if let Some(file) = file {
            archive::unpack(file, &path)?;
        } else if !req.source.is_empty() {
            archive::clone_tree(&self.resolve(&req.source)?, &path)?;
        } else {
            fs::create_dir(&path)?;
        }
        let result = info(&dest.join(generation))?;
        fs::rename(tmp.path(), dest)?;
        Ok(result)
    }

    fn remove(&self, name: &str) -> Result<WorkspaceInfo> {
        let dest = self.path(name)?;
        if dest.try_exists()? {
            self.resolve(name)?;
            let retired = self.root.join(format!(".stage-{}", Uuid::new_v4()));
            fs::rename(dest, &retired)?;
            fs::remove_dir_all(retired)?;
        }
        Ok(WorkspaceInfo::default())
    }
}

impl NautilusRuntimeService {
    async fn workspaces<T: Send + 'static>(
        &self,
        op: impl FnOnce(Store, Guard) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let lock = self.workspace_gate.clone().lock_owned().await;
        let root = self._config.storage.workspace_root();
        let busy = self
            ._state_manager
            .list_containers()
            .await?
            .into_iter()
            .flat_map(|c| c.volumes)
            .map(|v| v.host_path)
            .filter(|p| p.starts_with(&root))
            .collect();
        tokio::task::spawn_blocking(move || {
            let store = Store { root, busy };
            store.open()?;
            op(store, lock)
        })
        .await
        .map_err(|_| Error::Runtime("workspace worker stopped".into()))?
    }

    pub(super) async fn reserve_workspace(
        &self,
        volumes: &[VolumeMount],
        pod: &PodState,
    ) -> Result<Option<Guard>> {
        let root = self._config.storage.workspace_root();
        let mut managed = volumes.iter().filter(|v| v.host_path.starts_with(&root));
        let Some(volume) = managed.next() else {
            return Ok(None);
        };
        if managed.next().is_some()
            || pod.userns.is_some()
            || !matches!(pod.runtime_handler.as_str(), "runc" | "vm" | "")
            || volume.propagation != "rprivate"
            || volume.readonly
            || volume.idmap.is_some()
            || volume.image.is_some()
            || volume.container_path != "/workspace"
        {
            return Err(Error::Config(
                "expected one private writable workspace for native OCI or VM".into(),
            ));
        }
        let path = volume.host_path.clone();
        self.workspaces(move |store, lock| {
            let name = path
                .parent()
                .and_then(Path::file_name)
                .and_then(|p| p.to_str())
                .unwrap_or_default();
            if store.resolve(name)? != path {
                return Err(Error::Precondition("workspace generation changed".into()));
            }
            Ok(Some(lock))
        })
        .await
    }
}

#[tonic::async_trait]
impl Workspace for NautilusRuntimeService {
    type SnapshotStream = Download;

    async fn create(&self, req: Request<WorkspaceRequest>) -> Reply<WorkspaceInfo> {
        Ok(Response::new(
            self.workspaces(move |store, _lock| store.create(req.into_inner(), None))
                .await?,
        ))
    }

    async fn resolve(&self, req: Request<WorkspaceRequest>) -> Reply<WorkspaceInfo> {
        let name = req.into_inner().name;
        Ok(Response::new(
            self.workspaces(move |store, _lock| info(&store.resolve(&name)?))
                .await?,
        ))
    }

    async fn remove(&self, req: Request<WorkspaceRequest>) -> Reply<WorkspaceInfo> {
        let name = req.into_inner().name;
        Ok(Response::new(
            self.workspaces(move |store, _lock| store.remove(&name))
                .await?,
        ))
    }

    async fn list(&self, _: Request<WorkspaceListRequest>) -> Reply<WorkspaceList> {
        let list = self
            .workspaces(|store, _lock| {
                let mut names = vec![];
                for entry in fs::read_dir(store.root)? {
                    let entry = entry?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if valid(&name) && entry.file_type()?.is_dir() {
                        names.push(name);
                    }
                }
                names.sort();
                Ok(WorkspaceList { names })
            })
            .await?;
        Ok(Response::new(list))
    }

    async fn snapshot(&self, req: Request<WorkspaceRequest>) -> Reply<Download> {
        let name = req.into_inner().name;
        let f = self
            .workspaces(move |store, _lock| store.snapshot(&name))
            .await?;
        Ok(Response::new(download(f)))
    }

    async fn restore(&self, req: Request<Streaming<ArchiveChunk>>) -> Reply<WorkspaceInfo> {
        let (name, file) = upload(
            req.into_inner(),
            &self._config.storage.image_dir,
            archive::MAX_BYTES,
        )
        .await?;
        let req = WorkspaceRequest {
            name,
            source: String::new(),
        };
        Ok(Response::new(
            self.workspaces(move |store, _lock| store.create(req, Some(file)))
                .await?,
        ))
    }
}
