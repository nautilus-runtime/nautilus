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

/// The kernel probe alone cannot establish that the configured OCI runtime
/// understands rro. Older binaries and malformed feature reports fail closed.
pub(crate) async fn external_supported(path: &Path) -> bool {
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        tokio::process::Command::new(path)
            .arg("features")
            .kill_on_drop(true)
            .output(),
    )
    .await;
    matches!(output, Ok(Ok(o)) if o.status.success() && has_rro(&o.stdout))
}

fn has_rro(json: &[u8]) -> bool {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Features {
        mount_options: Vec<String>,
    }
    serde_json::from_slice::<Features>(json)
        .is_ok_and(|features| features.mount_options.iter().any(|option| option == "rro"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requires_explicit_recursive_mount_support() {
        assert!(has_rro(br#"{"mountOptions":["bind","rro"]}"#));
        for report in [
            r#"{"mountOptions":["rbind","ro"],"other":"rro"}"#,
            r#"{"mountOptions":"rro"}"#,
            r#"{"mountOptions":["rrw"]}"#,
            "{}",
            "unknown command",
        ] {
            assert!(!has_rro(report.as_bytes()));
        }
    }
}
