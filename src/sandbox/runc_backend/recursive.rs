//! Probe a detached clone. The daemon's own mounts must remain untouched.
use libcontainer::syscall::linux::{self, LinuxSyscall, MountAttr};
use libcontainer::syscall::Syscall;
use std::os::fd::AsFd;
use std::path::Path;
use std::sync::OnceLock;

pub(crate) fn supported() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let Ok(tree) = LinuxSyscall.open_tree(
            libc::AT_FDCWD,
            Some("/"),
            libc::OPEN_TREE_CLONE | libc::OPEN_TREE_CLOEXEC,
        ) else {
            return false;
        };
        let attrs = MountAttr {
            attr_set: linux::MOUNT_ATTR_RDONLY,
            attr_clr: 0,
            propagation: libc::MS_PRIVATE,
            userns_fd: 0,
        };
        LinuxSyscall
            .mount_setattr(
                tree.as_fd(),
                Path::new(""),
                linux::AT_EMPTY_PATH | linux::AT_RECURSIVE,
                &attrs,
                std::mem::size_of_val(&attrs),
            )
            .is_ok()
    })
}
