//! Native Pod IPC state. SysV IPC lives in the namespace. POSIX shared
//! memory also needs a single tmpfs shared across the Pod's mount namespaces.
use crate::core::{Error, Result};
use crate::sandbox::{VolumeMount, WorkloadSpec};
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

pub(crate) const ROOT: &str = "/run/nautilus/shm";

pub(crate) fn path(id: &str) -> PathBuf {
    Path::new(ROOT).join(id)
}

pub(crate) fn create(id: &str) -> Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(ROOT)?;
    let dst = path(id);
    fs::create_dir(&dst)?;
    mount(
        Some("tmpfs"),
        &dst,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
        Some("mode=1777,size=65536k"),
    )
    .map_err(std::io::Error::from)?;
    Ok(())
}

pub(crate) fn remove(id: &str) -> Result<()> {
    use nix::errno::Errno;
    let dst = path(id);
    match umount2(&dst, MntFlags::MNT_DETACH) {
        Ok(()) | Err(Errno::EINVAL | Errno::ENOENT) => (),
        Err(e) => return Err(std::io::Error::from(e).into()),
    }
    match fs::remove_dir(dst) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => Ok(result?),
    }
}

pub(crate) fn join(spec: &mut WorkloadSpec, pod: &crate::core::PodState) -> Result<()> {
    use crate::core::state::NativeIpc;
    if spec.security.as_ref().is_some_and(|s| s.private_ipc) || pod.ipc == NativeIpc::Container {
        return Ok(());
    }
    let source = if pod.ipc == NativeIpc::Node {
        PathBuf::from("/dev/shm")
    } else {
        if pod.ipc_holder_pid.is_some() {
            let handle = crate::network::podnet::ipcns_dir().join(&pod.id);
            if !handle.try_exists()? {
                return Err(Error::Precondition("missing Pod IPC namespace".into()));
            }
            spec.ipc_ns = Some(handle.to_string_lossy().into_owned());
        }
        // Existing containers cannot acquire a new shared mount on upgrade.
        if pod.ipc == NativeIpc::Legacy {
            return Ok(());
        }
        let dst = path(&pod.id);
        if spec.ipc_ns.is_none() || fs::metadata(&dst)?.dev() == fs::metadata(ROOT)?.dev() {
            return Err(Error::Precondition("missing Pod IPC resources".into()));
        }
        dst
    };
    if !spec
        .volumes
        .iter()
        .any(|v| Path::new(&v.container_path) == Path::new("/dev/shm"))
    {
        spec.volumes.push(VolumeMount {
            idmap: pod.userns,
            host_path: source,
            container_path: "/dev/shm".into(),
            readonly: false,
            propagation: "rprivate".into(),
            recursive_read_only: false,
            image: None,
        });
    }
    Ok(())
}
