//! Durable ownership of experimental per-Pod Cloud Hypervisor services.

mod api_lock;
mod share;
mod volume;

use super::guest::canonical_uuid;
use super::resources::VmResources;
use crate::core::config::VmConfig;
use crate::network::vm::VmNetwork;
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use tokio::net::UnixStream;
use tokio::process::Command;
use tokio::time::{sleep, timeout, Instant};
use uuid::Uuid;

const SOCKETS: [&str; 2] = ["api.sock", "vsock.sock"];
const UNIT_BUDGET: Duration = Duration::from_secs(8);
const BOOT_BUDGET: Duration = Duration::from_secs(20);
const MUTATION_LOCK_BUDGET: Duration = Duration::from_secs(45);
const RECOVERY_BUDGET: Duration = Duration::from_secs(12);
const STATUS_LOCK_BUDGET: Duration = Duration::from_millis(200);

#[derive(Debug, Clone)]
pub struct PodVmStore {
    root: PathBuf,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
struct FileIdentity {
    device: u64,
    inode: u64,
}

impl FileIdentity {
    fn from_meta(meta: &fs::Metadata) -> Self {
        Self {
            device: meta.dev(),
            inode: meta.ino(),
        }
    }

    fn check(path: &Path) -> io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        Self::directory(path, &meta)
    }

    fn directory(path: &Path, meta: &fs::Metadata) -> io::Result<Self> {
        if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
            return Err(io::Error::new(
                ErrorKind::PermissionDenied,
                format!("insecure VM directory {}", path.display()),
            ));
        }
        Ok(Self::from_meta(meta))
    }
}

/// Only the Pod's export is visible to the guest. The manifest and both
/// services' sockets are siblings under the host-private control directory.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(default)]
struct Share {
    export: Option<FileIdentity>,
    containers: Option<FileIdentity>,
    volumes: Option<FileIdentity>,
    volume_stage: Option<FileIdentity>,
    volume_catalog_mount: Option<u64>,
    bindings: Vec<volume::Binding>,
    #[serde(default)]
    rootfs: Vec<share::RootfsMount>,
    invocation: Option<String>,
    socket: Option<FileIdentity>,
    pid_file: Option<FileIdentity>,
}

#[derive(Clone, Copy)]
enum Service {
    Vmm,
    Virtiofsd,
}

#[derive(Debug, Serialize, Deserialize)]
struct Owner {
    id: String,
    nonce: String,
    store: FileIdentity,
    directory: Option<FileIdentity>,
    #[serde(default)]
    sockets: [Option<FileIdentity>; 2],
    #[serde(default, skip_serializing_if = "Option::is_none")]
    api_lock: Option<api_lock::Receipt>,
    invocation: Option<String>,
    boot: Option<String>,
    removing: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    share: Option<Share>,
}

impl Owner {
    fn unit(&self, service: Service) -> String {
        let prefix = match service {
            Service::Vmm => "vm",
            Service::Virtiofsd => "virtiofs",
        };
        format!("nautilus-{prefix}-{}-{}.service", self.id, self.nonce)
    }

    fn description(&self, service: Service) -> String {
        let name = match service {
            Service::Vmm => "VM",
            Service::Virtiofsd => "virtiofsd",
        };
        format!("Nautilus {name} {} {}", self.id, self.nonce)
    }
}

struct Lease {
    root: PathBuf,
    directory: PathBuf,
    marker: PathBuf,
    draft: PathBuf,
    lock: File,
    slot: i64,
    outstanding_submissions: AtomicUsize,
}

impl Drop for Lease {
    fn drop(&mut self) {
        // A canceled or timed out systemd client can still be submitting a job.
        // In that case let the kernel release the OFD lock on the last close.
        if *self.outstanding_submissions.get_mut() != 0 {
            return;
        }
        // An unrelated concurrent fork can hold a copy until exec even with
        // CLOEXEC. Finish our byte-range operation before the next status read.
        let mut range: libc::flock = unsafe { std::mem::zeroed() };
        range.l_type = libc::F_UNLCK as _;
        range.l_whence = libc::SEEK_SET as _;
        range.l_start = self.slot;
        range.l_len = 1;
        while unsafe { libc::fcntl(self.lock.as_raw_fd(), libc::F_OFD_SETLK, &range) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != ErrorKind::Interrupted {
                tracing::warn!(%error, "VM lease unlock deferred to last close");
                break;
            }
        }
    }
}

#[derive(Clone, Copy)]
enum Operation {
    Start,
    Status,
    Recover,
    Remove,
}

fn boot_pending(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::NotFound
            | ErrorKind::ConnectionRefused
            | ErrorKind::ConnectionReset
            | ErrorKind::UnexpectedEof
            | ErrorKind::BrokenPipe
            | ErrorKind::TimedOut
    )
}

struct OnlineGuest {
    boot: String,
    invocation: String,
    sockets: [Option<FileIdentity>; 2],
}

struct Unit {
    invocation: String,
    state: String,
    pid: Option<i32>,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, msg.into())
}

impl PodVmStore {
    /// The root is dedicated to this operator and created on first start.
    pub fn new(root: PathBuf) -> Self {
        Self { root }
    }

    async fn lease(&self, id: &str, operation: Operation) -> io::Result<Option<Lease>> {
        let uuid = Uuid::parse_str(id).map_err(|_| invalid("invalid VM sandbox UUID"))?;
        if uuid.is_nil() || uuid.to_string() != id {
            return Err(invalid("expected a canonical VM sandbox UUID"));
        }
        let create = matches!(operation, Operation::Start);
        let read_only = matches!(operation, Operation::Status);
        if create {
            DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&self.root)?;
        }
        match FileIdentity::check(&self.root) {
            Err(e) if !create && e.kind() == ErrorKind::NotFound => return Ok(None),
            result => {
                result?;
            }
        }
        let root = self.root.canonicalize()?;
        let marker = root.join(format!("{id}.json"));
        let lock = match OpenOptions::new()
            .read(true)
            .write(!read_only)
            .create(create)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(root.join(".operations"))
        {
            Err(e) if !create && e.kind() == ErrorKind::NotFound && !marker.try_exists()? => {
                return Ok(None)
            }
            result => result?,
        };
        // Independent processes lock the same byte for this Pod. A rare hash
        // collision only serializes two otherwise independent operations.
        let slot = (uuid.as_u128() as u64 % i64::MAX as u64) as i64;
        let mut range: libc::flock = unsafe { std::mem::zeroed() };
        range.l_type = if read_only {
            libc::F_RDLCK
        } else {
            libc::F_WRLCK
        } as _;
        range.l_whence = libc::SEEK_SET as _;
        range.l_start = slot;
        range.l_len = 1;
        let deadline = Instant::now()
            + match operation {
                Operation::Start | Operation::Remove => MUTATION_LOCK_BUDGET,
                Operation::Recover => RECOVERY_BUDGET,
                Operation::Status => STATUS_LOCK_BUDGET,
            };
        loop {
            if unsafe { libc::fcntl(lock.as_raw_fd(), libc::F_OFD_SETLK, &range) } == 0 {
                break;
            }
            let error = io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            if !matches!(error.raw_os_error(), Some(libc::EAGAIN | libc::EACCES)) {
                return Err(error);
            }
            if Instant::now() >= deadline {
                if read_only {
                    return Err(io::Error::new(
                        ErrorKind::WouldBlock,
                        "VM operation in progress",
                    ));
                }
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("timed out locking sandbox {id}"),
                ));
            }
            sleep(Duration::from_millis(25)).await;
        }
        Ok(Some(Lease {
            directory: root.join(id),
            draft: root.join(format!(".{id}.next")),
            root,
            marker,
            lock,
            slot,
            outstanding_submissions: AtomicUsize::new(0),
        }))
    }

    pub async fn start(
        &self,
        id: &str,
        vmm: &Path,
        kernel: &Path,
        initramfs: &Path,
    ) -> io::Result<String> {
        self.start_configured(
            id,
            &VmConfig {
                vmm: vmm.into(),
                kernel: kernel.into(),
                initramfs: initramfs.into(),
                virtiofsd: None,
                free_page_reporting: false,
            },
        )
        .await
    }

    pub async fn start_configured(&self, id: &str, config: &VmConfig) -> io::Result<String> {
        self.start_with_resources(id, config, &VmResources::default())
            .await
    }

    pub async fn start_with_resources(
        &self,
        id: &str,
        config: &VmConfig,
        resources: &VmResources,
    ) -> io::Result<String> {
        self.start_with_network(id, config, resources, None).await
    }

    pub(crate) async fn start_with_network(
        &self,
        id: &str,
        config: &VmConfig,
        resources: &VmResources,
        network: Option<tokio::sync::oneshot::Receiver<VmNetwork>>,
    ) -> io::Result<String> {
        let lease = self
            .lease(id, Operation::Start)
            .await?
            .expect("start creates the store");
        if let Some(owner) = lease.load(id)? {
            if owner.removing || owner.boot.is_none() {
                return Err(io::Error::other("VM attempt requires recovery"));
            }
            return lease.online_with_deadline(&owner).await?.ok_or_else(|| {
                io::Error::other("VM attempt has exited or is incomplete; remove before retrying")
            });
        }
        let assets = VmConfig {
            vmm: config.vmm.canonicalize()?,
            kernel: config.kernel.canonicalize()?,
            initramfs: config.initramfs.canonicalize()?,
            free_page_reporting: config.free_page_reporting,
            virtiofsd: config
                .virtiofsd
                .as_ref()
                .map(fs::canonicalize)
                .transpose()?,
        };
        let mut owner = Owner {
            id: id.into(),
            nonce: Uuid::new_v4().to_string(),
            store: FileIdentity::check(&lease.root)?,
            directory: None,
            sockets: [None, None],
            api_lock: None,
            invocation: None,
            boot: None,
            removing: false,
            share: assets.virtiofsd.as_ref().map(|_| Share::default()),
        };
        // Confirm the system manager can be reached before recording intent.
        let (vmm, share) = tokio::try_join!(lease.unit(&owner, Service::Vmm), async {
            if owner.share.is_some() {
                lease.unit(&owner, Service::Virtiofsd).await
            } else {
                Ok(None)
            }
        })?;
        if vmm.is_some() || share.is_some() {
            return Err(invalid("VM unit already exists before launch"));
        }
        lease.save(&owner)?;
        // A canceled RPC drops this sender. Keep cleanup keyed to the nonce
        // so a queued cleanup can never stop a later attempt using this ID.
        let (finished, completed) = tokio::sync::oneshot::channel::<()>();
        let store = self.clone();
        let sandbox_id = id.to_owned();
        let nonce = owner.nonce.clone();
        tokio::spawn(async move {
            if completed.await.is_err() {
                if let Err(e) = store.remove_if(&sandbox_id, Some(&nonce)).await {
                    tracing::warn!(%sandbox_id, error = %e, "incomplete VM retained for cleanup");
                }
            }
        });
        let result = match crate::metrics::observe(
            "vm",
            "launch",
            lease.launch(&mut owner, &assets, resources, network),
        )
        .await
        {
            Err(cause) => match lease.remove(&mut owner).await {
                Ok(()) => Err(cause),
                Err(cleanup) => Err(io::Error::new(
                    cleanup.kind(),
                    format!("{cause}; VM retained for cleanup: {cleanup}"),
                )),
            },
            ok => ok,
        };
        let _ = finished.send(());
        result
    }

    pub async fn status(&self, id: &str) -> io::Result<Option<String>> {
        let Some(lease) = self.lease(id, Operation::Status).await? else {
            return Ok(None);
        };
        let Some(owner) = lease.load(id)? else {
            return Ok(None);
        };
        if owner.removing || owner.boot.is_none() {
            return Err(io::Error::new(
                ErrorKind::WouldBlock,
                "VM startup or removal has not been reconciled",
            ));
        }
        lease.online_with_deadline(&owner).await
    }

    /// Authenticate the workload endpoint while the per-Pod read lease pins this attempt.
    pub(crate) async fn workload_channel(&self, id: &str) -> io::Result<super::workload::Channel> {
        timeout(UNIT_BUDGET, async {
            let lease = self
                .lease(id, Operation::Status)
                .await?
                .ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
            let owner = lease
                .load(id)?
                .ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
            let boot = owner
                .boot
                .as_deref()
                .filter(|_| !owner.removing)
                .ok_or_else(|| {
                    io::Error::new(
                        ErrorKind::WouldBlock,
                        "Pod VM has not committed its startup identity",
                    )
                })?;
            let (_fd, dir) = lease.open_socket_directory(&owner)?;
            let socket = dir.join("vsock.sock");
            let metadata = fs::symlink_metadata(&socket)?;
            if !metadata.file_type().is_socket()
                || owner.sockets[1] != Some(FileIdentity::from_meta(&metadata))
            {
                return Err(invalid("workload endpoint ownership mismatch"));
            }
            let stream = super::connect_guest(&socket, 4083).await?;
            super::workload::Channel::authenticate(stream, id, &owner.nonce, boot).await
        })
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "connecting to guest workload service"))?
    }

    pub(crate) async fn verify_network(&self, id: &str, network: &VmNetwork) -> io::Result<()> {
        let lease = self
            .lease(id, Operation::Status)
            .await?
            .ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        let owner = lease
            .load(id)?
            .ok_or_else(|| io::Error::from(ErrorKind::NotFound))?;
        let boot = owner
            .boot
            .as_deref()
            .filter(|_| !owner.removing)
            .ok_or_else(|| invalid("VM network has no active boot"))?;
        let (_fd, directory) = lease.open_socket_directory(&owner)?;
        let socket = directory.join("vsock.sock");
        let metadata = fs::symlink_metadata(&socket)?;
        if !metadata.file_type().is_socket()
            || Some(FileIdentity::from_meta(&metadata)) != owner.sockets[1]
        {
            return Err(invalid("VM network endpoint ownership mismatch"));
        }
        network.verify_guest(&socket, boot).await
    }

    /// Reopen a committed guest or finish the abandoned operation under the same lease.
    pub async fn recover(&self, id: &str) -> io::Result<Option<String>> {
        timeout(RECOVERY_BUDGET, async {
            let Some(lease) = self.lease(id, Operation::Recover).await? else {
                return Ok(None);
            };
            lease.discard_draft()?;
            let Some(mut owner) = lease.load(id)? else {
                return Ok(None);
            };
            if !owner.removing && owner.boot.is_some() {
                if let Some(guest) = lease.online(&owner).await? {
                    lease.adopt_live_api_lock(&mut owner).await?;
                    if owner.invocation.is_none() || owner.sockets.contains(&None) {
                        return lease.commit_guest(&mut owner, guest).map(Some);
                    }
                    return Ok(Some(guest.boot));
                }
            }
            lease.remove(&mut owner).await?;
            Ok(None)
        })
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "VM recovery timed out"))?
    }

    pub async fn remove(&self, id: &str) -> io::Result<()> {
        crate::metrics::observe("vm", "remove", self.remove_if(id, None)).await
    }

    async fn remove_if(&self, id: &str, nonce: Option<&str>) -> io::Result<()> {
        let Some(lease) = self.lease(id, Operation::Remove).await? else {
            return Ok(());
        };
        let Some(mut owner) = lease.load(id)? else {
            if nonce.is_none() {
                lease.discard_draft()?;
            }
            return Ok(());
        };
        if nonce.is_some_and(|expected| owner.nonce != expected) {
            return Ok(());
        }
        lease.remove(&mut owner).await
    }
}

impl Lease {
    // The VMM binds relative paths. Pin its directory so host connects fit
    // sockaddr_un even when the operator configures a deeply nested state_dir.
    fn open_socket_directory(&self, owner: &Owner) -> io::Result<(File, PathBuf)> {
        let dir = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
            .open(&self.directory)?;
        if Some(FileIdentity::directory(&self.directory, &dir.metadata()?)?) != owner.directory {
            return Err(invalid("VM socket directory identity changed"));
        }
        let path = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
        Ok((dir, path))
    }

    fn discard_draft(&self) -> io::Result<()> {
        // The first marker write may have been interrupted before its atomic rename.
        match fs::symlink_metadata(&self.draft) {
            Ok(m) if m.is_file() && m.nlink() == 1 => fs::remove_file(&self.draft),
            Ok(_) => Err(invalid("unexpected provisional VM ownership record")),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(e) => Err(e),
        }
    }

    fn launch_token(&self, owner: &Owner) -> PathBuf {
        self.directory.join(format!(".launch-{}", owner.nonce))
    }

    fn load(&self, id: &str) -> io::Result<Option<Owner>> {
        let file = match OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&self.marker)
        {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                return match fs::symlink_metadata(&self.directory) {
                    Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e),
                    Ok(_) => Err(invalid("VM directory exists without an ownership record")),
                };
            }
            other => other?,
        };
        if !file.metadata()?.is_file() {
            return Err(invalid("VM ownership record is not a regular file"));
        }
        let owner: Owner = serde_json::from_reader(file).map_err(|e| invalid(e.to_string()))?;
        if owner.id != id
            || !canonical_uuid(&owner.nonce)
            || owner.store != FileIdentity::check(&self.root)?
        {
            return Err(invalid(
                "VM ownership record does not match this sandbox and store",
            ));
        }
        Ok(Some(owner))
    }

    fn save(&self, owner: &Owner) -> io::Result<()> {
        self.discard_draft()?;
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&self.draft)?;
        serde_json::to_writer(&mut file, owner)?;
        file.flush()?;
        file.sync_all()?;
        fs::rename(&self.draft, &self.marker)?;
        File::open(&self.root)?.sync_all()
    }

    async fn submit(&self, mut cmd: Command) -> io::Result<Output> {
        let fd = self.lock.as_raw_fd();
        // A canceled client may still be submitting a unit job. Its inherited
        // OFD lock prevents another process racing that submission.
        unsafe {
            cmd.pre_exec(move || {
                if libc::fcntl(fd, libc::F_SETFD, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        // Only a reaped client discharges its submission. A later successful
        // rollback must not mask a previous client's indeterminate outcome.
        self.outstanding_submissions.fetch_add(1, Ordering::Relaxed);
        let output = Self::command(cmd).await?;
        self.outstanding_submissions.fetch_sub(1, Ordering::Relaxed);
        Ok(output)
    }

    async fn command(mut cmd: Command) -> io::Result<Output> {
        timeout(UNIT_BUDGET, cmd.kill_on_drop(true).output())
            .await
            .map_err(|_| io::Error::new(ErrorKind::TimedOut, "systemd operation timed out"))?
    }

    fn command_error(action: &str, output: &Output) -> io::Error {
        io::Error::other(format!(
            "{action}: {} ({})",
            String::from_utf8_lossy(&output.stderr).trim(),
            output.status
        ))
    }

    async fn unit(&self, owner: &Owner, service: Service) -> io::Result<Option<Unit>> {
        let mut cmd = Command::new("systemctl");
        cmd.args([
            "--system",
            "--no-pager",
            "--no-ask-password",
            "show",
            "--all",
            "-p",
            "LoadState,ActiveState,Transient,Description,WorkingDirectory,InvocationID,MainPID",
            &owner.unit(service),
        ]);
        let output = Self::command(cmd).await?;
        self.parse_unit(owner, service, &output)
    }

    fn parse_unit(
        &self,
        owner: &Owner,
        service: Service,
        output: &Output,
    ) -> io::Result<Option<Unit>> {
        let fields = String::from_utf8_lossy(&output.stdout);
        let prop = |key: &str| {
            fields
                .lines()
                .filter_map(|s| s.split_once('='))
                .find_map(|(k, v)| (k == key).then_some(v))
        };
        if prop("LoadState") == Some("not-found")
            && (output.status.success() || output.status.code() == Some(4))
        {
            return Ok(None);
        }
        if !output.status.success() {
            return Err(Self::command_error("query transient VM service", output));
        }
        if prop("LoadState") != Some("loaded")
            || prop("Transient") != Some("yes")
            || prop("Description") != Some(owner.description(service).as_str())
            || prop("WorkingDirectory").map(Path::new) != Some(self.directory.as_path())
        {
            return Err(invalid("systemd unit identity does not match VM owner"));
        }
        let invocation = prop("InvocationID").unwrap_or_default();
        if Uuid::parse_str(invocation).is_err()
            || match service {
                Service::Vmm => owner.invocation.as_deref(),
                Service::Virtiofsd => owner.share.as_ref().and_then(|s| s.invocation.as_deref()),
            }
            .is_some_and(|expected| expected != invocation)
        {
            return Err(invalid(
                "systemd invocation identity does not match VM owner",
            ));
        }
        Ok(Some(Unit {
            invocation: invocation.into(),
            state: prop("ActiveState")
                .ok_or_else(|| invalid("missing unit state"))?
                .into(),
            pid: prop("MainPID")
                .and_then(|p| p.parse::<i32>().ok())
                .filter(|p| *p > 1),
        }))
    }

    fn service_command(&self, owner: &Owner, service: Service) -> Command {
        let mut cmd = Command::new("systemd-run");
        cmd.args([
            "--system",
            "--quiet",
            "--no-ask-password",
            "--collect",
            "--service-type=exec",
            "--property=KillMode=control-group",
            "--property=TimeoutStopSec=2s",
            "--property=UMask=0077",
            "--unit",
            &owner.unit(service),
            "--description",
            &owner.description(service),
            "--working-directory",
        ])
        .arg(&self.directory)
        .arg("--property")
        .arg(format!(
            "ConditionPathExists={}",
            self.launch_token(owner).display()
        ));
        cmd
    }

    async fn launch(
        &self,
        owner: &mut Owner,
        assets: &VmConfig,
        resources: &VmResources,
        network: Option<tokio::sync::oneshot::Receiver<VmNetwork>>,
    ) -> io::Result<String> {
        let start = Instant::now();
        // Journal the directory inode before publishing it at the canonical path.
        let staging = self.root.join(format!(".{}.work", owner.nonce));
        DirBuilder::new().mode(0o700).create(&staging)?;
        owner.directory = Some(FileIdentity::check(&staging)?);
        self.save(owner)?;
        nix::fcntl::renameat2(
            None,
            &staging,
            None,
            &self.directory,
            nix::fcntl::RenameFlags::RENAME_NOREPLACE,
        )
        .map_err(io::Error::from)?;
        File::open(&self.root)?.sync_all()?;
        self.publish_api_lock(owner)?;
        File::open(&self.directory)?.sync_all()?;
        if let Some(executable) = &assets.virtiofsd {
            self.start_share(owner, executable, resources.slice.as_deref())
                .await?;
        }
        let share_ready = start.elapsed();
        // A failed or canceled CNI operation must never launch an offline VMM.
        let network = match network {
            Some(rx) => Some(
                rx.await
                    .map_err(|_| io::Error::other("VM network setup failed"))?,
            ),
            None => None,
        };
        let prepared = start.elapsed();
        let mut cmd = self.service_command(owner, Service::Vmm);
        if let Some(slice) = &resources.slice {
            cmd.arg("--slice").arg(slice);
        }
        for property in resources.systemd_properties() {
            cmd.arg("--property").arg(property);
        }
        let shared = if assets.virtiofsd.is_some() {
            ",shared=on"
        } else {
            ""
        };
        let mut cmdline = format!(
            "rdinit=/init panic=1 nautilus.sandbox_id={} nautilus.nonce={}",
            owner.id, owner.nonce
        );
        if let Some(nic) = &network {
            cmd.arg("--property")
                .arg(format!("NetworkNamespacePath={}", nic.netns_path));
            cmdline.push(' ');
            cmdline.push_str(&nic.cmdline);
            if !nic.hostname.is_empty() {
                cmdline.push_str(" nautilus.hostname=");
                cmdline.push_str(&nic.hostname);
            }
        }
        cmd.arg("--")
            .arg(&assets.vmm)
            .arg("--kernel")
            .arg(&assets.kernel)
            .arg("--initramfs")
            .arg(&assets.initramfs)
            .arg("--cpus")
            .arg(format!("boot={}", resources.vcpus))
            .arg("--memory")
            .arg(format!("size={}{}", resources.guest_memory_bytes, shared))
            .args([
                "--console",
                "off",
                "--serial",
                "off",
                "--api-socket",
                "api.sock",
                "--vsock",
                "cid=3,socket=vsock.sock",
                "--cmdline",
            ])
            .arg(cmdline);
        if assets.free_page_reporting {
            cmd.args(["--balloon", "size=0,free_page_reporting=on"]);
        }
        if let Some(nic) = &network {
            cmd.arg("--net").arg(format!("tap=nttap0,mac={}", nic.mac));
        }
        if assets.virtiofsd.is_some() {
            cmd.args(["--fs", "tag=podfs,socket=fs.sock"]);
        }
        let output = self.submit(cmd).await?;
        if !output.status.success() {
            return Err(Self::command_error("start transient VM service", &output));
        }
        let unit = self
            .unit(owner, Service::Vmm)
            .await?
            .ok_or_else(|| io::Error::other("VMM exited during start"))?;
        owner.invocation = Some(unit.invocation);
        self.save(owner)?;
        let submitted = start.elapsed();
        timeout(BOOT_BUDGET, async {
            loop {
                match self.online(owner).await {
                    Ok(Some(guest)) => {
                        tracing::debug!(pod_id=%owner.id, share_us=share_ready.as_micros() as u64,
                            launch_us=(submitted-prepared).as_micros() as u64,
                            handshake_us=(start.elapsed()-submitted).as_micros() as u64, "VM boot phases");
                        return self.commit_guest(owner, guest);
                    }
                    Ok(None) => {
                        return Err(io::Error::other("VMM exited before guest became available"))
                    }
                    Err(e) if boot_pending(e.kind()) => sleep(Duration::from_millis(80)).await,
                    Err(e) => return Err(e),
                }
            }
        })
        .await
        .map_err(|_| io::Error::new(ErrorKind::TimedOut, "timed out identifying VM guest"))?
    }

    fn commit_guest(&self, owner: &mut Owner, guest: OnlineGuest) -> io::Result<String> {
        owner.boot = Some(guest.boot.clone());
        owner.invocation = Some(guest.invocation);
        owner.sockets = guest.sockets;
        self.save(owner)?;
        Ok(guest.boot)
    }

    async fn online_with_deadline(&self, owner: &Owner) -> io::Result<Option<String>> {
        let guest = timeout(UNIT_BUDGET, self.online(owner))
            .await
            .map_err(|_| io::Error::new(ErrorKind::TimedOut, "VM status timed out"))??;
        Ok(guest.map(|guest| guest.boot))
    }

    async fn online(&self, owner: &Owner) -> io::Result<Option<OnlineGuest>> {
        if let Some(share) = &owner.share {
            let Some(unit) = self.unit(owner, Service::Virtiofsd).await? else {
                return Ok(None);
            };
            if unit.state != "active" {
                return Ok(None);
            }
            self.check_share_endpoints(share)?;
            self.bundles(owner)?;
        }
        let Some(unit) = self.unit(owner, Service::Vmm).await? else {
            return Ok(None);
        };
        match unit.state.as_str() {
            "active" => {}
            "inactive" | "failed" => return Ok(None),
            _ => {
                return Err(io::Error::new(
                    ErrorKind::WouldBlock,
                    "VM service is transitioning",
                ))
            }
        }
        let (_dir, socket_dir) = self.open_socket_directory(owner)?;
        let socket = socket_dir.join("vsock.sock");
        let mut sockets = [None, None];
        for (index, name) in SOCKETS.iter().enumerate() {
            let meta = fs::symlink_metadata(socket_dir.join(name))?;
            let identity = FileIdentity::from_meta(&meta);
            if !meta.file_type().is_socket()
                || owner.sockets[index].is_some_and(|saved| saved != identity)
            {
                return Err(invalid(format!("VM endpoint identity changed: {name}")));
            }
            sockets[index] = Some(identity);
        }
        let peer = UnixStream::connect(socket_dir.join("api.sock")).await?;
        if peer.peer_cred()?.pid().filter(|p| *p > 1) != unit.pid || unit.pid.is_none() {
            return Err(invalid(
                "API endpoint does not belong to the VMM systemd started",
            ));
        }
        drop(peer);
        let boot = crate::vm::guest::identify(&socket, &owner.id, &owner.nonce).await?;
        if !canonical_uuid(&boot) || owner.boot.as_deref().is_some_and(|saved| saved != boot) {
            return Err(invalid("guest boot identity changed"));
        }
        let confirmed = self
            .unit(owner, Service::Vmm)
            .await?
            .ok_or_else(|| io::Error::other("VMM exited during guest identification"))?;
        if confirmed.state != "active"
            || confirmed.invocation != unit.invocation
            || confirmed.pid != unit.pid
        {
            return Err(invalid("VMM changed during guest identification"));
        }
        Ok(Some(OnlineGuest {
            boot,
            invocation: unit.invocation,
            sockets,
        }))
    }

    async fn remove(&self, owner: &mut Owner) -> io::Result<()> {
        if !owner.removing {
            owner.removing = true;
            self.save(owner)?;
        }
        match FileIdentity::check(&self.directory) {
            Ok(actual) if Some(actual) == owner.directory => {
                // A delayed StartTransientUnit submission must not resurrect
                // this attempt after cleanup (or after the sandbox ID is reused).
                match fs::remove_file(self.launch_token(owner)) {
                    Err(e) if e.kind() == ErrorKind::NotFound => {}
                    result => result?,
                }
                File::open(&self.directory)?.sync_all()?;
            }
            Ok(_) => {
                return Err(invalid(
                    "refusing to stop VM with replaced resource directory",
                ))
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.adopt_live_api_lock(owner).await?;
        self.stop_service(owner, Service::Vmm).await?;
        if owner.share.is_some() {
            self.stop_service(owner, Service::Virtiofsd).await?;
        }
        self.release_api_lock(owner)?;
        self.cleanup_files(owner).await
    }

    async fn stop_service(&self, owner: &Owner, service: Service) -> io::Result<()> {
        if self.unit(owner, service).await?.is_some() {
            let mut cmd = Command::new("systemctl");
            cmd.args([
                "--system",
                "--no-pager",
                "--no-ask-password",
                "stop",
                &owner.unit(service),
            ]);
            let output = self.submit(cmd).await?;
            let remaining = self.unit(owner, service).await?;
            if remaining.as_ref().is_some_and(|u| u.state != "inactive") {
                return Err(Self::command_error("VM service stop unconfirmed", &output));
            }
        }
        Ok(())
    }

    async fn unlink_socket(
        socket: &Path,
        name: &str,
        expected: Option<FileIdentity>,
    ) -> io::Result<()> {
        let meta = match fs::symlink_metadata(socket) {
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            result => result?,
        };
        if !meta.file_type().is_socket()
            || expected.is_some_and(|saved| saved != FileIdentity::from_meta(&meta))
        {
            return Err(invalid(format!(
                "refusing to unlink a replaced VM endpoint: {name}"
            )));
        }
        // The service may have died before its endpoints were recorded.
        // A listening socket after its unit is gone belongs to someone else.
        match timeout(UNIT_BUDGET, UnixStream::connect(socket)).await {
            Ok(Err(e)) if e.kind() == ErrorKind::ConnectionRefused => fs::remove_file(socket)?,
            Ok(Err(e)) if e.kind() == ErrorKind::NotFound => {}
            Ok(Err(e)) => return Err(e),
            Ok(Ok(_)) => {
                return Err(io::Error::new(
                    ErrorKind::WouldBlock,
                    format!("VM endpoint is still listening: {name}"),
                ))
            }
            Err(_) => {
                return Err(io::Error::new(
                    ErrorKind::TimedOut,
                    format!("timed out checking VM endpoint: {name}"),
                ))
            }
        }
        Ok(())
    }

    async fn cleanup_files(&self, owner: &Owner) -> io::Result<()> {
        match self.open_socket_directory(owner) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok((_dir, socket_dir)) => {
                for (index, name) in SOCKETS.iter().enumerate() {
                    let socket = socket_dir.join(name);
                    Self::unlink_socket(&socket, name, owner.sockets[index]).await?;
                }
                if let Some(share) = &owner.share {
                    self.cleanup_share(&socket_dir, share).await?;
                }
                fs::remove_dir(&self.directory)?;
            }
        }
        // A crash during launch may have left only the private staging directory.
        let staging = self.root.join(format!(".{}.work", owner.nonce));
        match FileIdentity::check(&staging) {
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(e),
            Ok(found) if owner.directory.is_none_or(|expected| expected == found) => {
                fs::remove_dir(staging)?
            }
            Ok(_) => return Err(invalid("VM staging directory identity changed")),
        }
        fs::remove_file(&self.marker)?;
        File::open(&self.root)?.sync_all()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::process::ExitStatusExt;

    #[test]
    fn legacy_images_do_not_require_a_balloon_device() {
        let images = r#"vmm = "/vmm"
kernel = "/kernel"
initramfs = "/init"
"#;
        let config: VmConfig = toml::from_str(images).unwrap();
        assert!(!config.free_page_reporting);
        let config: VmConfig =
            toml::from_str(&format!("{images}free_page_reporting = true")).unwrap();
        assert!(config.free_page_reporting);
    }

    const ID: &str = "d07de0d1-b5a4-4082-8c32-b7d400364f96";

    async fn fixture() -> (tempfile::TempDir, PodVmStore, Lease, Owner) {
        fixture_at("store").await
    }

    async fn fixture_at(name: &str) -> (tempfile::TempDir, PodVmStore, Lease, Owner) {
        let work = tempfile::tempdir().unwrap();
        let store = PodVmStore::new(work.path().join(name));
        let lease = store.lease(ID, Operation::Start).await.unwrap().unwrap();
        DirBuilder::new()
            .mode(0o700)
            .create(&lease.directory)
            .unwrap();
        let owner = Owner {
            id: ID.into(),
            nonce: Uuid::new_v4().to_string(),
            store: FileIdentity::check(&lease.root).unwrap(),
            directory: Some(FileIdentity::check(&lease.directory).unwrap()),
            sockets: [None, None],
            api_lock: None,
            invocation: Some(Uuid::new_v4().simple().to_string()),
            boot: None,
            removing: false,
            share: None,
        };
        lease.save(&owner).unwrap();
        (work, store, lease, owner)
    }

    async fn finish_cleanup(lease: &Lease, owner: &Owner) {
        // Other parallel tests can fork while this test's listener is open.
        // Cleanup must wait for the last inherited descriptor to close.
        timeout(Duration::from_secs(3), async {
            loop {
                match lease.cleanup_files(owner).await {
                    Ok(()) => break,
                    Err(e)
                        if matches!(
                            e.kind(),
                            ErrorKind::WouldBlock | ErrorKind::ConnectionReset
                        ) =>
                    {
                        sleep(Duration::from_millis(25)).await;
                    }
                    Err(e) => panic!("unexpected cleanup error: {e}"),
                }
            }
        })
        .await
        .expect("test endpoint remained live after its listener was dropped");
    }

    #[test]
    fn boot_hint_never_retries_invalid_identity() {
        assert!(boot_pending(ErrorKind::ConnectionRefused));
        assert!(!boot_pending(ErrorKind::InvalidData));
        assert!(!boot_pending(ErrorKind::PermissionDenied));
    }

    #[tokio::test]
    async fn missing_vm_operations_do_not_materialize_store() {
        let work = tempfile::tempdir().unwrap();
        let root = work.path().join("missing");
        let store = PodVmStore::new(root.clone());
        assert_eq!(store.status(ID).await.unwrap(), None);
        assert_eq!(store.recover(ID).await.unwrap(), None);
        store.remove(ID).await.unwrap();
        assert!(store.remove("../escape").await.is_err());
        assert!(!root.exists());
    }

    #[tokio::test]
    async fn status_returns_promptly_and_mutations_serialize_with_an_unpublished_start() {
        let work = tempfile::tempdir().unwrap();
        let store = PodVmStore::new(work.path().join("store"));
        let start = store.lease(ID, Operation::Start).await.unwrap();
        assert_eq!(
            store.status(ID).await.unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        assert!(timeout(Duration::from_millis(100), store.remove(ID))
            .await
            .is_err());
        drop(start);
        store.remove(ID).await.unwrap();
    }

    #[tokio::test]
    async fn concurrent_status_readers_share_the_lease_and_exclude_removal() {
        let work = tempfile::tempdir().unwrap();
        let store = PodVmStore::new(work.path().join("store"));
        let writer = store.lease(ID, Operation::Start).await.unwrap().unwrap();
        drop(writer);
        let reader = store.lease(ID, Operation::Status).await.unwrap().unwrap();
        let (first, second) = tokio::join!(store.status(ID), store.status(ID));
        assert!(first.unwrap().is_none() && second.unwrap().is_none());
        assert!(timeout(
            Duration::from_millis(75),
            store.lease(ID, Operation::Remove)
        )
        .await
        .is_err());
        drop(reader);
        assert!(store.lease(ID, Operation::Remove).await.unwrap().is_some());
    }

    #[tokio::test]
    async fn completed_writer_releases_lease_even_with_inherited_fd() {
        let work = tempfile::tempdir().unwrap();
        let store = PodVmStore::new(work.path().join("store"));
        let writer = store.lease(ID, Operation::Start).await.unwrap().unwrap();
        let inherited = writer.lock.try_clone().unwrap();
        assert!(writer
            .submit(Command::new("/bin/true"))
            .await
            .unwrap()
            .status
            .success());
        drop(writer);
        assert!(store.status(ID).await.unwrap().is_none());
        drop(inherited);
    }

    #[tokio::test]
    async fn canceled_submission_keeps_lease_until_last_inherited_fd_closes() {
        let work = tempfile::tempdir().unwrap();
        let store = PodVmStore::new(work.path().join("store"));
        let writer = store.lease(ID, Operation::Start).await.unwrap().unwrap();
        let inherited = writer.lock.try_clone().unwrap();
        let mut cmd = Command::new("/bin/sleep");
        cmd.arg("5");
        assert!(timeout(Duration::from_millis(25), writer.submit(cmd))
            .await
            .is_err());
        drop(writer);
        assert_eq!(
            store.status(ID).await.unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        drop(inherited);
        assert!(store.status(ID).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn status_waits_for_a_briefly_inherited_writer_descriptor() {
        let work = tempfile::tempdir().unwrap();
        let store = PodVmStore::new(work.path().join("store"));
        let writer = store.lease(ID, Operation::Start).await.unwrap().unwrap();
        let inherited = writer.lock.try_clone().unwrap();
        drop(writer);
        let release = async {
            sleep(Duration::from_millis(50)).await;
            drop(inherited);
        };
        let ((), status) = tokio::join!(release, store.status(ID));
        assert!(status.unwrap().is_none());
    }

    #[tokio::test]
    async fn recovery_discards_a_partial_first_marker() {
        let work = tempfile::tempdir().unwrap();
        let store = PodVmStore::new(work.path().join("store"));
        let lease = store.lease(ID, Operation::Start).await.unwrap().unwrap();
        let path = lease.draft.clone();
        fs::write(&path, b"{").unwrap();
        drop(lease);
        assert_eq!(store.recover(ID).await.unwrap(), None);
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn missing_marker_does_not_authorize_removing_a_resource_directory() {
        let (_work, store, lease, _) = fixture().await;
        fs::remove_file(&lease.marker).unwrap();
        let directory = lease.directory.clone();
        drop(lease);
        assert_eq!(
            store.recover(ID).await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert_eq!(
            store.remove(ID).await.unwrap_err().kind(),
            ErrorKind::InvalidData
        );
        assert!(directory.exists());
    }

    #[tokio::test]
    async fn status_and_start_cannot_commit_an_interrupted_attempt() {
        let (_work, store, lease, mut owner) = fixture().await;
        assert!(owner.boot.is_none());
        drop(lease);
        assert_eq!(
            store.status(ID).await.unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
        let unused = Path::new("/unused");
        assert!(store.start(ID, unused, unused, unused).await.is_err());

        // Recording a removal intent does not prove the service has stopped.
        let lease = store.lease(ID, Operation::Remove).await.unwrap().unwrap();
        owner.boot = Some(Uuid::new_v4().to_string());
        owner.removing = true;
        lease.save(&owner).unwrap();
        drop(lease);
        assert_eq!(
            store.status(ID).await.unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn unit_replacement_is_rejected_even_when_pid_is_reused() {
        let (_work, _store, lease, owner) = fixture().await;
        let parse = |invocation: &str, directory: &Path| {
            let fields = format!("LoadState=loaded\nActiveState=active\nMainPID=217\nTransient=yes\nDescription={}\nWorkingDirectory={}\nInvocationID={invocation}\n", owner.description(Service::Vmm), directory.display());
            lease.parse_unit(
                &owner,
                Service::Vmm,
                &Output {
                    status: std::process::ExitStatus::from_raw(0),
                    stdout: fields.into_bytes(),
                    stderr: vec![],
                },
            )
        };
        assert_eq!(
            parse(owner.invocation.as_deref().unwrap(), &lease.directory)
                .unwrap()
                .unwrap()
                .pid,
            Some(217)
        );
        assert!(parse(&Uuid::new_v4().simple().to_string(), &lease.directory).is_err());
        assert!(parse(owner.invocation.as_deref().unwrap(), &lease.root).is_err());
    }

    #[tokio::test]
    async fn interrupted_vmm_lock_cleanup_checks_live_locks_and_replacements() {
        let (_work, _store, lease, mut owner) = fixture().await;
        lease.publish_api_lock(&mut owner).unwrap();
        fs::remove_file(lease.launch_token(&owner)).unwrap();
        let path = lease.directory.join("api.sock.lock");
        let original = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        let mut range: libc::flock = unsafe { std::mem::zeroed() };
        range.l_type = libc::F_WRLCK as _;
        assert_eq!(
            unsafe { libc::fcntl(original.as_raw_fd(), libc::F_OFD_SETLK, &range) },
            0
        );
        assert!(lease.release_api_lock(&mut owner).is_err());
        drop(original);
        let saved = lease.directory.join("retained");
        fs::rename(&path, &saved).unwrap();
        fs::write(&path, owner.nonce.as_bytes()).unwrap();
        fs::set_permissions(&path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
        assert!(lease.release_api_lock(&mut owner).is_err());
        assert!(path.exists());
        fs::remove_file(&path).unwrap();
        fs::rename(saved, &path).unwrap();
        lease.release_api_lock(&mut owner).unwrap();
        lease.release_api_lock(&mut owner).unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn legacy_v55_lock_is_retained_across_attempt_cleanup() {
        let (_work, _store, lease, mut owner) = fixture().await;
        let path = lease.directory.join("api.sock.lock");
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let id = FileIdentity::from_meta(&file.metadata().unwrap());
        drop(file);
        lease.release_api_lock(&mut owner).unwrap();
        assert!(!path.exists());
        let mut reloaded = lease.load(ID).unwrap().unwrap();
        lease.release_api_lock(&mut reloaded).unwrap();
        finish_cleanup(&lease, &reloaded).await;
        let archived = fs::read_dir(lease.root.join(".api-lock-recovery"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert_eq!(FileIdentity::from_meta(&archived.metadata().unwrap()), id);
        assert!(archived
            .file_name()
            .to_str()
            .unwrap()
            .contains(&owner.nonce));
        assert!(!lease.marker.exists());
    }

    #[tokio::test]
    async fn cleanup_preserves_foreign_socket_and_can_be_retried() {
        let (_work, _store, lease, mut owner) = fixture().await;
        let socket = lease.directory.join("api.sock");
        let original = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        owner.sockets[0] = Some(FileIdentity::from_meta(
            &fs::symlink_metadata(&socket).unwrap(),
        ));
        let original_path = lease.directory.join("original");
        fs::rename(&socket, &original_path).unwrap();
        let replacement = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert!(lease.cleanup_files(&owner).await.is_err());
        assert!(socket.exists() && lease.marker.exists());
        drop(replacement);
        fs::remove_file(&socket).unwrap();
        fs::rename(original_path, &socket).unwrap();
        drop(original);
        finish_cleanup(&lease, &owner).await;
        assert!(!lease.directory.exists() && !lease.marker.exists());
    }

    #[tokio::test]
    async fn long_state_directory_supports_socket_connections_and_cleanup() {
        let (_work, _store, lease, owner) = fixture_at(&"s".repeat(120)).await;
        assert!(
            std::os::unix::net::SocketAddr::from_pathname(lease.directory.join("api.sock"))
                .is_err()
        );
        let (_dir, socket_dir) = lease.open_socket_directory(&owner).unwrap();
        let api = socket_dir.join("api.sock");
        let listener = std::os::unix::net::UnixListener::bind(&api).unwrap();
        let peer = UnixStream::connect(&api).await.unwrap();
        assert_eq!(
            peer.peer_cred().unwrap().pid(),
            Some(std::process::id() as i32)
        );
        drop(listener);
        finish_cleanup(&lease, &owner).await;
        assert!(!lease.directory.exists() && !lease.marker.exists());
    }
}
