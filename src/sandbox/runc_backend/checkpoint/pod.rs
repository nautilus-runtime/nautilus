//! Same-node Pod checkpoints. Only authenticated process images and rootfs
//! archives produced by this daemon may reach tar or runc restore.
use super::{check_cancel, freezer, run, thaw, Driver, RuncBackend};
use crate::core::state::{ContainerState, ContainerStatus};
use crate::core::{Error, Result};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::{NamedTempFile, TempDir};
use tokio_util::sync::CancellationToken;

const DIR: &str = "nautilus-pod-v1";
const MAX_MANIFEST: usize = 16 * 1024 * 1024;
const KEY: &str = "checkpoint-v1.key";

#[derive(Serialize, Deserialize)]
pub(crate) struct Entry {
    pub name: String,
    image_id: String,
    spec: serde_json::Value,
    digest: [u8; 32],
}

#[derive(Serialize, Deserialize)]
struct Manifest {
    platform: String,
    entries: Vec<Entry>,
}

fn platform(cancel: &CancellationToken, runc: &Path) -> Result<String> {
    let criu = run(Command::new("criu").arg("--version"), cancel)?;
    let version = criu.split_whitespace().nth(1).unwrap_or_default();
    if version
        .split('.')
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .is_none_or(|v| v < 4)
    {
        return Err(Error::Precondition(
            "Pod restore requires CRIU 4 or newer".into(),
        ));
    }
    run(Command::new("criu").arg("check"), cancel)?;
    Ok(format!(
        "{}:{}:{}:{}",
        std::env::consts::ARCH,
        fs::read_to_string("/proc/sys/kernel/osrelease")?,
        run(Command::new(runc).arg("--version"), cancel)?,
        criu
    ))
}

fn check_images(images: &Path) -> Result<()> {
    for name in ["inventory.img", "pstree.img", "descriptors.json"] {
        if regular(&images.join(name))?.metadata()?.len() == 0 {
            return Err(invalid("missing process image"));
        }
    }
    Ok(())
}

fn invalid(msg: &str) -> Error {
    Error::Config(msg.into())
}

fn private_directory(path: &Path) -> Result<()> {
    // A root-owned child of a user-controlled parent can still be replaced.
    // Permit root sticky parents such as /tmp, never symlinked components.
    for parent in path.ancestors().skip(1) {
        let meta = fs::symlink_metadata(parent)?;
        if !meta.is_dir()
            || meta.uid() != 0
            || (meta.mode() & 0o022 != 0 && meta.mode() & 0o1000 == 0)
        {
            return Err(invalid("untrusted checkpoint directory ancestor"));
        }
    }
    let m = fs::symlink_metadata(path)?;
    if !path.is_absolute()
        || !m.is_dir()
        || m.uid() != 0
        || m.mode() & 0o022 != 0
        || fs::canonicalize(path)? != path
    {
        return Err(invalid(
            "checkpoint directory must be canonical, root-owned and not writable by others",
        ));
    }
    Ok(())
}

fn regular(path: &Path) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    if !f.metadata()?.is_file() {
        return Err(invalid("expected a regular checkpoint file"));
    }
    Ok(f)
}

fn hash_copy(mut src: File, mut dst: impl Write, cancel: &CancellationToken) -> Result<[u8; 32]> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 128 * 1024];
    loop {
        check_cancel(cancel)?;
        let n = src.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
        dst.write_all(&buf[..n])?;
    }
    Ok(hash.finalize().into())
}

// The target supplies a new namespace path, cgroup parent and resource limits.
// All other effective OCI settings must match, including process credentials.
fn identity(bundle: &Path, pod_id: &str) -> Result<serde_json::Value> {
    let mut spec: serde_json::Value =
        serde_json::from_reader(File::open(bundle.join("config.json"))?)?;
    let linux = spec["linux"]
        .as_object_mut()
        .ok_or_else(|| invalid("missing Linux spec"))?;
    linux.remove("cgroupsPath");
    linux.remove("resources");
    let namespaces = linux
        .get_mut("namespaces")
        .and_then(|v| v.as_array_mut())
        .ok_or_else(|| invalid("missing namespaces"))?;
    let mut shared = None;
    for ty in ["pid", "ipc", "network"] {
        let ns = namespaces
            .iter_mut()
            .find(|n| n["type"] == ty)
            .ok_or_else(|| invalid("host namespaces cannot be checkpointed"))?;
        if ty == "network" {
            if ns["path"].as_str().is_none() {
                return Err(invalid("a managed Pod network is required"));
            }
            ns["path"] = serde_json::Value::Null;
        } else if ty == "ipc" && ns.get("path").is_some() {
            let path = Path::new(ns["path"].as_str().unwrap_or_default());
            if path != crate::network::podnet::ipcns_dir().join(pod_id) {
                return Err(invalid("unmanaged Pod IPC namespace"));
            }
            shared = Some(crate::runtime::ipc::path(pod_id));
            ns["path"] = serde_json::Value::Null;
        } else if ns.get("path").is_some() {
            return Err(invalid("shared PID namespaces cannot be checkpointed"));
        }
    }
    if let Some(source) = shared {
        let mount = spec["mounts"]
            .as_array_mut()
            .and_then(|all| all.iter_mut().find(|m| m["destination"] == "/dev/shm"))
            .ok_or_else(|| invalid("missing Pod shm"))?;
        if mount["type"] != "bind" || mount["source"].as_str() != source.to_str() {
            return Err(invalid("unmanaged Pod shm"));
        }
        mount["source"] = serde_json::Value::Null;
    }
    if let Some(env) = spec["process"]["env"].as_array_mut() {
        env.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    }
    Ok(spec)
}

// runc joins the target IPC namespace on restore. Its per-process dumps
// cannot reconstruct a common set of objects between independent restores.
fn check_empty_ipc(id: &str, shm: &Path, stage: &Path) -> Result<()> {
    use nix::mount::{mount, MsFlags};
    use nix::sched::{setns, CloneFlags};
    use std::io;
    // Count allocated inodes too. An unlinked file can still be mapped.
    let stat = nix::sys::statvfs::statvfs(shm).map_err(io::Error::from)?;
    if stat.files().checked_sub(stat.files_free()) != Some(1) || fs::read_dir(shm)?.next().is_some()
    {
        return Err(Error::Precondition("Pod shared memory is in use".into()));
    }
    // Only the scoped thread joins the IPC namespace. Mount its message
    // queues in a private view so no mount reaches the daemon or host.
    let view = tempfile::tempdir_in(stage)?;
    let ns = File::open(crate::network::podnet::ipcns_dir().join(id))?;
    let empty = std::thread::scope(|scope| {
        scope
            .spawn(|| -> io::Result<bool> {
                crate::storage::snapshot::private_namespace()?;
                setns(&ns, CloneFlags::CLONE_NEWIPC)?;
                for table in ["shm", "msg", "sem"] {
                    let data = fs::read_to_string(format!("/proc/sysvipc/{table}"))?;
                    if data.lines().count() != 1 {
                        return Ok(false);
                    }
                }
                mount(
                    Some("mqueue"),
                    view.path(),
                    Some("mqueue"),
                    MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
                    None::<&str>,
                )?;
                Ok(fs::read_dir(view.path())?.next().is_none())
            })
            .join()
    })
    .map_err(|_| Error::Runtime("IPC inspection worker panicked".into()))??;
    if !empty {
        return Err(Error::Precondition("Pod IPC objects are in use".into()));
    }
    Ok(())
}

// Pin each cgroup before freezing any task. On every return path (including
// unwind), try to thaw *all* members, even if one control file failed.
#[derive(Default)]
struct Frozen(Vec<(File, PathBuf)>);

impl Frozen {
    fn freeze_all(&mut self, cancel: &CancellationToken) -> Result<()> {
        for (f, _) in &mut self.0 {
            check_cancel(cancel)?;
            f.rewind()?;
            f.write_all(b"1")?;
        }
        let start = Instant::now();
        while !self.all_frozen()? {
            check_cancel(cancel)?;
            if start.elapsed() > Duration::from_secs(5) {
                return Err(Error::Precondition("freeze timed out".into()));
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
    fn all_frozen(&self) -> Result<bool> {
        for (_, events) in &self.0 {
            if !fs::read_to_string(events)?.lines().any(|v| v == "frozen 1") {
                return Ok(false);
            }
        }
        Ok(true)
    }
    fn release(&mut self) -> Result<()> {
        let mut error = None;
        for (f, _) in &mut self.0 {
            if let Err(e) = thaw(f) {
                error = Some(e);
            }
        }
        if let Some(e) = error {
            return Err(e);
        }
        self.0.clear();
        Ok(())
    }
}

impl Drop for Frozen {
    fn drop(&mut self) {
        if let Err(error) = self.release() {
            tracing::error!(%error,"cannot thaw checkpoint group");
        }
    }
}

impl RuncBackend {
    pub(crate) fn check_pod_checkpoint(&self) -> Result<()> {
        if self.driver() != Driver::Exec
            || !self.config.runtime.runc.systemd_cgroup
            || self.config.storage.overlay.enabled
        {
            return Err(Error::Experimental("Pod checkpoint requires external runc, systemd, cgroup v2 and plain rootfs storage".into()));
        }
        Ok(())
    }

    pub(crate) async fn ensure_checkpoint_key(&self) -> Result<()> {
        let dir = self.config.runtime.state_dir.clone();
        tokio::task::spawn_blocking(move || -> Result<()> {
            let path = dir.join(KEY);
            if !path.try_exists()? {
                let mut temp = NamedTempFile::new_in(dir)?;
                temp.write_all(&rand::random::<[u8; 32]>())?;
                temp.as_file().sync_all()?;
                match temp.persist_noclobber(path) {
                    Err(e) if e.error.kind() != std::io::ErrorKind::AlreadyExists => {
                        return Err(e.error.into())
                    }
                    _ => {}
                }
            }
            Ok(())
        })
        .await
        .map_err(|e| Error::Runtime(e.to_string()))?
    }

    fn signature(&self, data: &[u8]) -> Result<Hmac<Sha256>> {
        let mut key = [0; 32];
        let mut file = regular(&self.config.runtime.state_dir.join(KEY))?;
        let m = file.metadata()?;
        if m.len() != 32 || m.mode() & 0o077 != 0 || m.uid() != 0 {
            return Err(invalid("insecure checkpoint key"));
        }
        file.read_exact(&mut key)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).expect("fixed length HMAC key");
        mac.update(DIR.as_bytes());
        mac.update(data);
        Ok(mac)
    }

    pub(crate) fn capture_group(
        &self,
        containers: Vec<ContainerState>,
        shared_pod: Option<&str>,
        output: &Path,
        cancel: &CancellationToken,
    ) -> Result<TempDir> {
        self.check_pod_checkpoint()?;
        private_directory(output)?;
        if output.starts_with(fs::canonicalize(&self.config.storage.container_dir)?) {
            return Err(invalid("cannot write checkpoints inside workload storage"));
        }
        if fs::read_dir(output)?.next().is_some() {
            return Err(invalid("checkpoint output directory is not empty"));
        }
        let runc = &self.config.runtime.runc.path;
        let platform = platform(cancel, Path::new(runc))?;
        let mut frozen = Frozen::default();
        let mut entries = Vec::new();
        for c in &containers {
            if c.sandbox_kind != "runc"
                || !c.volumes.is_empty()
                || c.open_stdin
                || c.tty
                || c.image_id.is_empty()
                || c.security
                    .as_ref()
                    .is_some_and(|s| s.privileged || !s.cdi_devices.is_empty())
            {
                return Err(invalid("checkpoint requires non-privileged OCI containers without CDI devices, volumes, stdin or tty"));
            }
            let pid = c
                .pid
                .filter(|p| *p > 0 && c.status == ContainerStatus::Running)
                .ok_or_else(|| Error::Precondition("selected container is not running".into()))?;
            self.verify_instance(c, pid, cancel)?;
            let bundle = self.bundle_dir(&c.id);
            if crate::storage::snapshot::has_view(&bundle)? {
                return Err(invalid("plain rootfs required"));
            }
            crate::storage::snapshot::check_unmounted(&bundle)?;
            entries.push(Entry {
                name: c.name.clone(),
                image_id: c.image_id.clone(),
                spec: identity(&bundle, &c.pod_id)?,
                digest: [0; 32],
            });
            let control = freezer(&c.id, pid)?;
            let events = fs::read_link(format!(
                "/proc/self/fd/{}",
                std::os::fd::AsRawFd::as_raw_fd(&control)
            ))?
            .with_file_name("cgroup.events");
            frozen.0.push((control, events));
        }
        let stage = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(output)?;
        frozen.freeze_all(cancel)?;
        if let Some(id) = shared_pod {
            check_empty_ipc(id, &crate::runtime::ipc::path(id), stage.path())?;
        }
        for (i, c) in containers.iter().enumerate() {
            let work = tempfile::tempdir_in(stage.path())?;
            let images = work.path().join("checkpoint");
            fs::create_dir(&images)?;
            run(
                Command::new(runc)
                    .args(["checkpoint", "--leave-running", "--image-path"])
                    .arg(&images)
                    .arg("--work-path")
                    .arg(work.path())
                    .arg(&c.id),
                cancel,
            )?;
            check_images(&images)?;
            if !frozen.all_frozen()? {
                return Err(Error::Precondition("lost Pod freeze during dump".into()));
            }
            let archive = stage.path().join(format!("{i}.tar"));
            run(
                Command::new("tar")
                    .args([
                        "--numeric-owner",
                        "--xattrs",
                        "--acls",
                        "--sparse",
                        "--one-file-system",
                        "-cf",
                    ])
                    .arg(&archive)
                    .arg("-C")
                    .arg(self.bundle_dir(&c.id))
                    .arg("rootfs")
                    .arg("-C")
                    .arg(work.path())
                    .arg("checkpoint"),
                cancel,
            )?;
        }
        if !frozen.all_frozen()? {
            return Err(Error::Precondition(
                "lost Pod freeze before capture finished".into(),
            ));
        }
        frozen.release()?;
        for (i, e) in entries.iter_mut().enumerate() {
            let path = stage.path().join(format!("{i}.tar"));
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
            e.digest = hash_copy(regular(&path)?, std::io::sink(), cancel)?;
        }
        let mut data = serde_json::to_vec(&Manifest { platform, entries })?;
        if data.len() + 32 > MAX_MANIFEST {
            return Err(invalid("checkpoint manifest too large"));
        }
        let tag = self.signature(&data)?.finalize().into_bytes();
        data.extend_from_slice(&tag);
        fs::write(stage.path().join("manifest"), data)?;
        Ok(stage)
    }
}

pub(crate) fn publish(stage: TempDir, output: &Path) -> Result<()> {
    private_directory(output)?;
    for entry in fs::read_dir(output)? {
        if entry?.path() != stage.path() {
            return Err(invalid("output directory changed during capture"));
        }
    }
    fs::rename(stage.path(), output.join(DIR))?;
    let _ = stage.into_path();
    Ok(())
}

pub(crate) struct RestoreSet {
    dir: PathBuf,
    entries: Vec<Entry>,
}

impl RestoreSet {
    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }
    pub(crate) fn install(
        &self,
        backend: &RuncBackend,
        c: &ContainerState,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let (slot, entry) = self
            .entries
            .iter()
            .enumerate()
            .find(|(_, e)| e.name == c.name)
            .ok_or_else(|| invalid("container absent from checkpoint"))?;
        let bundle = backend.bundle_dir(&c.id);
        if entry.image_id != c.image_id
            || entry.spec != identity(&bundle, &c.pod_id)?
            || !c.volumes.is_empty()
            || c.open_stdin
            || c.tty
        {
            return Err(invalid(
                "image, process or isolation settings differ from checkpoint",
            ));
        }
        // Copy before checking the digest. Neither tar nor CRIU subsequently
        // reads from the user-provided directory.
        let work = tempfile::tempdir_in(&bundle)?;
        let mut archive = NamedTempFile::new_in(work.path())?;
        let payload = regular(&self.dir.join(format!("{slot}.tar")))?;
        if hash_copy(payload, &mut archive, cancel)? != entry.digest {
            return Err(invalid("checkpoint payload digest mismatch"));
        }
        run(
            Command::new("tar")
                .args([
                    "--numeric-owner",
                    "--xattrs",
                    "--xattrs-include=*",
                    "--acls",
                    "-xf",
                ])
                .arg(archive.path())
                .arg("-C")
                .arg(work.path()),
            cancel,
        )?;
        let images = work.path().join("checkpoint");
        check_images(&images)?;
        if !fs::symlink_metadata(work.path().join("rootfs"))?.is_dir() {
            return Err(invalid("missing rootfs"));
        }
        // Mark the bundle before swapping either tree. A missing process
        // image must never cause StartContainer to run a fresh command.
        fs::write(bundle.join("restore-required"), DIR)?;
        fs::rename(bundle.join("rootfs"), work.path().join("unused"))?;
        fs::rename(work.path().join("rootfs"), bundle.join("rootfs"))?;
        fs::rename(images, bundle.join("restore"))?;
        Ok(())
    }
}

impl RuncBackend {
    pub(crate) fn read_checkpoint(
        &self,
        path: &Path,
        cancel: &CancellationToken,
    ) -> Result<RestoreSet> {
        self.check_pod_checkpoint()?;
        private_directory(path)?;
        let dir = path.join(DIR);
        private_directory(&dir)?;
        let mut signed = Vec::new();
        regular(&dir.join("manifest"))?
            .take((MAX_MANIFEST + 1) as u64)
            .read_to_end(&mut signed)?;
        if signed.len() > MAX_MANIFEST {
            return Err(invalid("checkpoint manifest too large"));
        }
        if signed.len() < 32 {
            return Err(invalid("truncated checkpoint manifest"));
        }
        let (data, tag) = signed.split_at(signed.len() - 32);
        self.signature(data)?
            .verify_slice(tag)
            .map_err(|_| invalid("untrusted checkpoint manifest"))?;
        let manifest: Manifest = serde_json::from_slice(data)?;
        if manifest.platform != platform(cancel, Path::new(&self.config.runtime.runc.path))? {
            return Err(Error::Precondition("checkpoint platform mismatch".into()));
        }
        Ok(RestoreSet {
            dir,
            entries: manifest.entries,
        })
    }

    // Called only from StartContainer. A restore failure must never fall
    // through to executing the original command from scratch.
    pub(crate) fn restore_process(
        &self,
        bundle: &Path,
        id: &str,
        stdout: Stdio,
        stderr: Stdio,
    ) -> Result<()> {
        self.check_pod_checkpoint()?;
        let work = tempfile::tempdir_in(bundle)?;
        let images = bundle.join("restore");
        check_images(&images)?;
        self.run_runc_lifecycle(
            bundle,
            &[
                "restore",
                "--detach",
                "--pid-file",
                &bundle.join("init.pid").to_string_lossy(),
                "--bundle",
                &bundle.to_string_lossy(),
                "--image-path",
                &images.to_string_lossy(),
                "--work-path",
                &work.path().to_string_lossy(),
                id,
            ],
            "runc restore",
            Stdio::null(),
            stdout,
            stderr,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn restore_allows_relocation_but_checks_identity_and_namespaces() {
        let dir = tempfile::tempdir().unwrap();
        let mut spec = json!({
            "linux": {"namespaces": [
                {"type":"pid"}, {"type":"ipc"}, {"type":"network","path":"/net/old"}
            ], "cgroupsPath":"old", "resources":{"memory":{"limit": 128}}},
            "process": {"user":{"uid":1000}, "args":["/bin/app"], "env":["B=b","A=a"]}
        });
        let load = |spec: &serde_json::Value| {
            fs::write(dir.path().join("config.json"), spec.to_string()).unwrap();
            identity(dir.path(), "test")
        };
        let source = load(&spec).unwrap();
        spec["linux"]["namespaces"][2]["path"] = json!("/net/new");
        spec["linux"]["cgroupsPath"] = json!("new");
        spec["linux"]["resources"]["memory"]["limit"] = json!(256);
        spec["process"]["env"] = json!(["A=a", "B=b"]);
        assert_eq!(source, load(&spec).unwrap());
        for (path, value) in [
            ("/process/user/uid", json!(0)),
            ("/process/args", json!(["/bin/other"])),
            ("/process/env", json!(["A=a", "B=c"])),
        ] {
            let mut changed = spec.clone();
            *changed.pointer_mut(path).unwrap() = value;
            assert_ne!(source, load(&changed).unwrap());
        }
        spec["linux"]["namespaces"][1]["path"] = json!("/unmanaged");
        assert!(load(&spec).is_err());
        spec["linux"]["namespaces"][1]["path"] = json!("/run/nautilus/ipcns/test");
        assert!(load(&spec).is_err());
        spec["mounts"] =
            json!([{"type":"bind", "source":"/run/nautilus/shm/other", "destination":"/dev/shm"}]);
        assert!(load(&spec).is_err());
        spec["mounts"][0]["source"] = json!("/run/nautilus/shm/test");
        let shared = load(&spec).unwrap();
        assert_ne!(source, shared);
        assert_eq!(shared["mounts"][0]["source"], serde_json::Value::Null);
        spec["linux"]["namespaces"][0]["path"] = json!("/shared");
        assert!(load(&spec).is_err());
    }

    #[test]
    fn aborted_freeze_releases_every_selected_control() {
        let dir = tempfile::tempdir().unwrap();
        let mut group = Frozen::default();
        for i in 0..2 {
            let mut control = File::create_new(dir.path().join(i.to_string())).unwrap();
            control.write_all(b"0").unwrap();
            group.0.push((control, dir.path().join("missing.events")));
        }
        assert!(group.freeze_all(&CancellationToken::new()).is_err());
        drop(group);
        for i in 0..2 {
            assert_eq!(fs::read(dir.path().join(i.to_string())).unwrap(), b"0");
        }
    }

    #[test]
    fn cancellation_interrupts_archive_copy() {
        let token = CancellationToken::new();
        token.cancel();
        assert!(hash_copy(tempfile::tempfile().unwrap(), std::io::sink(), &token).is_err());
    }
}
