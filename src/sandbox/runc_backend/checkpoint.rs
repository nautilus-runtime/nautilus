//! Process checkpoints for containers owned by the external runc driver.
pub(crate) mod pod;

use super::{cgroup_v2_member, Driver, RuncBackend};
use crate::core::state::{ContainerState, ContainerStatus};
use crate::core::{Error, Result};
use nix::sys::signal::{killpg, Signal};
use nix::unistd::Pid;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tempfile::NamedTempFile;
use tokio_util::sync::CancellationToken;

fn check_cancel(cancel: &CancellationToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(Error::Runtime("checkpoint cancelled".into()));
    }
    Ok(())
}

// Never block a Tokio worker on a tool or filesystem. The CRI caller owns
// publication. This worker retains the Pod guard until cleanup has finished.
fn run(cmd: &mut Command, cancel: &CancellationToken) -> Result<String> {
    check_cancel(cancel)?;
    let mut output = tempfile::tempfile()?;
    let tool = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(output.try_clone()?)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| Error::Precondition(format!("cannot start {tool}: {e}")))?;
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Err(Error::Precondition(format!(
                    "{tool} {} failed ({status})",
                    cmd.get_args().next().unwrap_or_default().to_string_lossy()
                )));
            }
            break;
        }
        if cancel.is_cancelled() {
            // The child has not been reaped, so its process group ID cannot
            // be recycled. Include the CRIU worker, not the workload.
            let _ = killpg(Pid::from_raw(child.id() as i32), Signal::SIGKILL);
            child.wait()?;
            return Err(Error::Runtime("checkpoint cancelled".into()));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    output.rewind()?;
    let mut text = String::new();
    output.take(1024 * 1024).read_to_string(&mut text)?;
    Ok(text)
}

fn freezer(id: &str, pid: u32) -> Result<File> {
    let membership = fs::read_to_string(format!("/proc/{pid}/cgroup"))?;
    let path = cgroup_v2_member(&membership)
        .filter(|path| {
            ["runc", "nautilus"]
                .iter()
                .any(|prefix| path.ends_with(format!("{prefix}-{id}.scope")))
        })
        .ok_or_else(|| Error::Precondition("expected a dedicated runc systemd scope".into()))?;
    // Pin this instance, even if the init exits during the dump.
    let mut file = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path.join("cgroup.freeze"))?;
    if frozen(&mut file)? {
        return Err(Error::Precondition("container is already frozen".into()));
    }
    Ok(file)
}

fn frozen(file: &mut File) -> Result<bool> {
    file.rewind()?;
    let mut value = String::new();
    file.read_to_string(&mut value)?;
    Ok(value.trim() != "0")
}

fn thaw(file: &mut File) -> Result<()> {
    if frozen(file)? {
        file.rewind()?;
        file.write_all(b"0")?;
        if frozen(file)? {
            return Err(Error::Runtime("checkpoint failed to thaw container".into()));
        }
    }
    Ok(())
}

// A cancelled large memory export must stop copying and release the Pod lock.
struct ArchiveWriter<'a>(&'a mut File, &'a CancellationToken);

impl Write for ArchiveWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.1.is_cancelled() {
            return Err(io::Error::other("checkpoint cancelled"));
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl RuncBackend {
    fn verify_instance(
        &self,
        c: &ContainerState,
        pid: u32,
        cancel: &CancellationToken,
    ) -> Result<()> {
        let state = run(
            Command::new(&self.config.runtime.runc.path).args(["state", &c.id]),
            cancel,
        )?;
        let state: serde_json::Value = serde_json::from_str(&state)
            .map_err(|_| Error::Runtime("invalid runc state".into()))?;
        if state["status"] != "running"
            || state["id"] != c.id
            || state["pid"] != pid
            || state["bundle"].as_str().map(Path::new) != Some(self.bundle_dir(&c.id).as_path())
        {
            return Err(Error::Precondition(
                "runc instance changed or is not running".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn checkpoint(
        &self,
        c: &ContainerState,
        parent: &Path,
        cancel: &CancellationToken,
    ) -> Result<NamedTempFile> {
        if c.sandbox_kind != "runc"
            || self.driver() != Driver::Exec
            || !self.config.runtime.runc.systemd_cgroup
        {
            return Err(Error::Experimental(
                "checkpoint requires the external runc driver with systemd and cgroup v2".into(),
            ));
        }
        let pid = c
            .pid
            .filter(|p| *p > 0 && c.status == ContainerStatus::Running)
            .ok_or_else(|| Error::Precondition("container is not running".into()))?;
        let runc = &self.config.runtime.runc.path;
        let runc_version = run(Command::new(runc).arg("--version"), cancel)?;
        let criu_version = run(Command::new("criu").arg("--version"), cancel)?;
        run(Command::new("criu").arg("check"), cancel)?;
        let stage = tempfile::Builder::new()
            .prefix(".checkpoint-")
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&self.config.runtime.state_dir)?;
        let images = stage.path().join("checkpoint");
        fs::create_dir(&images)?;
        let bundle = self.bundle_dir(&c.id);
        self.verify_instance(c, pid, cancel)?;
        let mut control = freezer(&c.id, pid)?;
        let dump = run(
            Command::new(runc)
                .args(["checkpoint", "--leave-running", "--image-path"])
                .arg(&images)
                .arg("--work-path")
                .arg(stage.path())
                .arg(&c.id),
            cancel,
        );
        // CRIU normally thaws on return. A cancelled dump can leave its
        // freezer set. Always repair it before releasing the Pod guard.
        thaw(&mut control).inspect_err(
            |error| tracing::error!(%error, container = %c.id, "checkpoint cleanup"),
        )?;
        dump?;
        self.verify_instance(c, pid, cancel)?;
        for entry in ["inventory.img", "pstree.img"] {
            if !fs::metadata(images.join(entry)).is_ok_and(|m| m.is_file() && m.len() > 0) {
                return Err(Error::Runtime("incomplete CRIU checkpoint".into()));
            }
        }
        let manifest = serde_json::json!({
            "format": "nautilus.process.v1", "containerId": c.id, "name": c.name, "podId": c.pod_id,
            "image": c.image, "imageId": c.image_id, "createdAt": chrono::Utc::now(),
            "os": std::env::consts::OS, "architecture": std::env::consts::ARCH,
            "kernel": fs::read_to_string("/proc/sys/kernel/osrelease")?.trim(),
            "runc": runc_version.trim(), "criu": criu_version.trim(), "rootfsIncluded": false
        });
        let metadata = stage.path().join("manifest.json");
        fs::write(&metadata, manifest.to_string())?;
        let mut output = NamedTempFile::new_in(parent)?;
        let mut archive = tar::Builder::new(ArchiveWriter(output.as_file_mut(), cancel));
        archive.follow_symlinks(false);
        archive.append_path_with_name(metadata, "manifest.json")?;
        archive.append_path_with_name(bundle.join("config.json"), "spec.dump")?;
        archive.append_dir_all("checkpoint", images)?;
        archive.finish()?;
        drop(archive);
        output.as_file().sync_all()?;
        check_cancel(cancel)?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thaw_clears_a_leftover_freeze_and_is_idempotent() {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(b"1\n").unwrap();
        assert!(frozen(&mut file).unwrap());
        thaw(&mut file).unwrap();
        thaw(&mut file).unwrap();
        assert!(!frozen(&mut file).unwrap());
    }

    #[test]
    fn cancelled_export_stops_writing() {
        let mut file = tempfile::tempfile().unwrap();
        let cancel = CancellationToken::new();
        let mut writer = ArchiveWriter(&mut file, &cancel);
        writer.write_all(b"a").unwrap();
        cancel.cancel();
        assert!(writer.write_all(b"b").is_err());
        assert_eq!(file.metadata().unwrap().len(), 1);
    }

    #[test]
    fn cancelled_command_is_reaped() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        let cancel = CancellationToken::new();
        let token = cancel.clone();
        let marker = path.clone();
        let work = std::thread::spawn(move || {
            run(
                Command::new("sh")
                    .args(["-c", "echo $$ > \"$1\"; exec sleep 10", "worker"])
                    .arg(marker),
                &token,
            )
        });
        for _ in 0..200 {
            if path.exists() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        cancel.cancel();
        assert!(work.join().unwrap().is_err());
        let pid = fs::read_to_string(path).unwrap();
        assert!(!Path::new("/proc").join(pid.trim()).exists());
    }
}
