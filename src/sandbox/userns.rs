//! Pin one Linux user namespace per mapped Pod. Mount views exist only
//! in the short-lived launch thread and the container's mount namespace.
use crate::core::{config::IdRange, Error, Result};
use libcontainer::syscall::linux::{self, LinuxSyscall, MountAttr};
use libcontainer::syscall::Syscall;
use std::fs::{self, File};
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};
use std::os::unix::{fs::OpenOptionsExt, net::UnixStream};
use std::path::{Path, PathBuf};

pub(crate) fn path(id: &str) -> PathBuf {
    Path::new("/run/nautilus/userns").join(id)
}

// Only the parent can install the node-assigned mappings. Keep the child
// parked until both writes and the namespace open have succeeded.
fn create(ids: IdRange) -> io::Result<File> {
    let (mut parent, child) = UnixStream::pair()?;
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // After a multi-threaded fork use only raw syscalls and _exit.
        unsafe {
            libc::close(parent.as_raw_fd());
            let fd = child.as_raw_fd();
            let mut b = 1u8;
            if libc::unshare(libc::CLONE_NEWUSER) == 0
                && libc::write(fd, (&b as *const u8).cast(), 1) == 1
            {
                libc::read(fd, (&mut b as *mut u8).cast(), 1);
            }
            libc::_exit(0);
        }
    }
    drop(child);
    let result = (|| {
        parent.read_exact(&mut [0])?;
        let map = format!("0 {} {}\n", ids.start, ids.length);
        fs::write(format!("/proc/{pid}/uid_map"), &map)?;
        fs::write(format!("/proc/{pid}/gid_map"), &map)?;
        File::open(format!("/proc/{pid}/ns/user"))
    })();
    let _ = parent.shutdown(std::net::Shutdown::Both);
    while unsafe { libc::waitpid(pid, std::ptr::null_mut(), 0) } < 0
        && io::Error::last_os_error().kind() == io::ErrorKind::Interrupted
    {}
    result
}

pub(crate) async fn pin(id: &str, ids: IdRange) -> Result<()> {
    let dst = path(id);
    tokio::task::spawn_blocking(move || {
        let ns = create(ids)?;
        fs::create_dir_all(dst.parent().unwrap())?;
        File::create_new(&dst)?;
        let src = PathBuf::from(format!("/proc/self/fd/{}", ns.as_raw_fd()));
        nix::mount::mount(
            Some(&src),
            &dst,
            None::<&str>,
            nix::mount::MsFlags::MS_BIND,
            None::<&str>,
        )
        .map_err(|e| Error::Runtime(format!("pin Pod user namespace: {e}")))
    })
    .await
    .map_err(|e| Error::Runtime(e.to_string()))?
}

/// Called by namespace holders **before** creating the Pod's other
/// namespaces so the mapped root can mount procfs and sysfs.
pub(crate) fn enter(ns: Option<&File>) -> bool {
    let Some(ns) = ns else { return true };
    unsafe {
        libc::setgroups(0, std::ptr::null()) == 0
            && libc::setns(ns.as_raw_fd(), libc::CLONE_NEWUSER) == 0
            && libc::setresgid(0, 0, 0) == 0
            && libc::setresuid(0, 0, 0) == 0
    }
}

fn open(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(path)
}

fn mapped_tree(src: &File, ns: &File, recursive: bool, readonly: bool) -> Result<OwnedFd> {
    const IDMAP: u64 = 0x0010_0000;
    let rec = if recursive { linux::AT_RECURSIVE } else { 0 };
    let tree = LinuxSyscall
        .open_tree(
            src.as_raw_fd(),
            None,
            libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC | linux::AT_EMPTY_PATH | rec,
        )
        .map_err(|e| Error::Runtime(format!("clone mount tree: {e}")))?;
    let attributes = MountAttr {
        attr_set: IDMAP
            | linux::MOUNT_ATTR_NOSUID
            | linux::MOUNT_ATTR_NODEV
            | if readonly {
                linux::MOUNT_ATTR_RDONLY
            } else {
                0
            },
        attr_clr: 0,
        propagation: libc::MS_PRIVATE,
        userns_fd: ns.as_raw_fd() as u64,
    };
    LinuxSyscall
        .mount_setattr(
            tree.as_fd(),
            Path::new(""),
            linux::AT_EMPTY_PATH | rec,
            &attributes,
            std::mem::size_of_val(&attributes),
        )
        .map_err(|e| Error::Runtime(format!("idmap mount: {e}")))?;
    Ok(tree)
}

pub(crate) fn probe(storage: &Path, pool: IdRange) -> Result<()> {
    let ns = create(IdRange {
        start: pool.start,
        length: 1,
    })?;
    mapped_tree(&open(storage)?, &ns, false, false)?;
    Ok(())
}

fn attach(tree: OwnedFd, dst: &File) -> Result<()> {
    LinuxSyscall
        .move_mount(
            tree.as_fd(),
            None,
            dst.as_fd(),
            None,
            linux::MOVE_MOUNT_F_EMPTY_PATH | linux::MOVE_MOUNT_T_EMPTY_PATH,
        )
        .map_err(|e| Error::Runtime(format!("attach mapped mount: {e}")))
}

const VIEW: &str = "/run/nautilus/mapped-view";
pub(crate) fn root_path() -> PathBuf {
    Path::new(VIEW).join("rootfs")
}

pub(crate) fn volume_path(index: usize) -> PathBuf {
    Path::new(VIEW).join(format!("idmap-{index}"))
}

pub(crate) fn launch<T: Send>(
    bundle: &Path,
    mapped: Option<(PathBuf, IdRange, Vec<super::VolumeMount>)>,
    action: impl FnOnce() -> Result<T> + Send,
) -> Result<T> {
    let Some((handle, ids, volumes)) = mapped else {
        return crate::storage::snapshot::with_view(bundle, action);
    };
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                crate::storage::snapshot::private_namespace().map_err(io::Error::from)?;
                let ns = File::open(handle)?;
                // The bundle remains root-owned and mode 0700. Give mapped
                // init a traversable rootfs path without mapping the runtime's
                // config, logs or pid file. This tmpfs is private to this launch.
                use nix::mount::{mount, MsFlags};
                // Both exec implementations canonicalize this directory after launch
                // before joining init's mount namespace. Leave only an empty directory.
                fs::create_dir_all(root_path())?;
                mount(
                    Some("tmpfs"),
                    VIEW,
                    Some("tmpfs"),
                    MsFlags::MS_NODEV | MsFlags::MS_NOSUID | MsFlags::MS_NOEXEC,
                    Some("mode=0711,size=1m"),
                )
                .map_err(io::Error::from)?;
                let root = open(&bundle.join("rootfs"))?;
                fs::create_dir(root_path())?;
                attach(mapped_tree(&root, &ns, false, false)?, &open(&root_path())?)?;
                for (i, volume) in volumes.iter().enumerate() {
                    if volume.idmap != Some(ids) {
                        return Err(Error::Precondition("missing Pod volume mapping".into()));
                    }
                    let src = open(&volume.host_path)?;
                    let meta = src.metadata()?;
                    let dst = volume_path(i);
                    if meta.is_dir() {
                        fs::create_dir_all(&dst)?;
                    } else if meta.is_file() {
                        File::create_new(&dst)?;
                    } else {
                        return Err(Error::Precondition(
                            "idmapped volumes require a directory or regular file".into(),
                        ));
                    }
                    attach(
                        mapped_tree(&src, &ns, true, volume.recursive_read_only)?,
                        &open(&dst)?,
                    )?;
                }
                action()
            })
            .join()
    })
    .map_err(|_| Error::Runtime("mapped mount worker panicked".into()))?
}
