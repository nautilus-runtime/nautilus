//! External runc owns OCI state. The daemon is the subreaper for detached
//! commands, so only the worker that launched a tenant waits for its PID.
use super::{owned_cgroup_v2, RuncBackend};
use crate::core::{Error, Result};
use nix::errno::Errno;
use nix::sys::signal::{kill, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::Pid;
use std::fs::{self, File};
use std::io::{Read, Seek};
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

// Deleting a sandbox can race a disconnect. Do not let orphan collection
// release a PID between the tenant waiter's parent check and kill. Never
// hold this lock during runc calls, procfs scans or polling sleeps.
static REAP_GUARD: Mutex<()> = Mutex::new(());

pub(super) fn read_pid(path: &Path) -> Result<u32> {
    fs::read_to_string(path)?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|pid| *pid > 1)
        .map(|pid| pid as u32)
        .ok_or_else(|| Error::Runtime("invalid runc PID".into()))
}

impl RuncBackend {
    pub(super) fn external_cgroup(&self, id: &str, pid: u32) -> Option<PathBuf> {
        let bundle = self.bundle_dir(id);
        if read_pid(&bundle.join("init.pid")).ok()? != pid {
            return None;
        }
        let (configured, systemd) = self.external_path(id)?;
        let membership = fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
        owned_cgroup_v2(id, &configured, &membership, systemd)
    }

    fn external_path(&self, id: &str) -> Option<(PathBuf, bool)> {
        let spec: serde_json::Value =
            serde_json::from_reader(File::open(self.bundle_dir(id).join("config.json")).ok()?)
                .ok()?;
        let systemd = self.config.runtime.runc.systemd_cgroup;
        let configured = match spec.pointer("/linux/cgroupsPath") {
            Some(path) => PathBuf::from(path.as_str()?),
            None if systemd => PathBuf::from(format!(":runc:{id}")),
            None => PathBuf::from(format!("/{id}")),
        };
        Some((configured, systemd))
    }

    // With host PID namespaces, grandchildren (including new process groups)
    // can be adopted by the subreaper when runc kills the whole workload.
    // After delete, collect only dead children of that exact OCI cgroup.
    // Never wait for arbitrary children: other workloads have their own waiters.
    pub(super) fn reap_external_orphans(&self, id: &str) -> Result<()> {
        use nix::sys::wait::{waitid, Id};
        let Some((configured, systemd)) = self.external_path(id) else {
            return Ok(());
        };
        for task in fs::read_dir("/proc/self/task")?.flatten() {
            let Ok(children) = fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in children.split_whitespace() {
                let Ok(pid) = child.parse::<i32>() else {
                    continue;
                };
                let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
                if raw < 0 {
                    continue;
                }
                // Bind the wait to this incarnation before reading its membership.
                let fd = unsafe { OwnedFd::from_raw_fd(raw as i32) };
                let Ok(group) = fs::read_to_string(format!("/proc/{pid}/cgroup")) else {
                    continue;
                };
                if owned_cgroup_v2(
                    id,
                    &configured,
                    group.trim_end().trim_end_matches(" (deleted)"),
                    systemd,
                )
                .is_none()
                {
                    continue;
                }
                let _guard = REAP_GUARD.lock().unwrap();
                match waitid(
                    Id::PIDFd(fd.as_fd()),
                    WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG,
                ) {
                    Ok(_) | Err(Errno::ECHILD) => {}
                    Err(e) => {
                        tracing::warn!(%id,pid,%e,"could not collect adopted workload process")
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn launch_external_exec(
        &self,
        id: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: Option<&str>,
        io: [Stdio; 3],
        console: Option<&super::console::Console>,
    ) -> Result<u32> {
        let dir = tempfile::tempdir_in(&self.config.runtime.state_dir)?;
        let pidfile = dir.path().join("pid");
        let log = dir.path().join("runc.log");
        let [stdin, stdout, stderr] = io;
        if !nix::sys::prctl::get_child_subreaper().map_err(std::io::Error::from)? {
            return Err(Error::Precondition(
                "external exec requires a child subreaper".into(),
            ));
        }
        let mut cmd = Command::new(&self.config.runtime.runc.path);
        cmd.arg("--log")
            .arg(&log)
            .args(["exec", "--detach", "--pid-file"])
            .arg(&pidfile);
        if let Some(console) = console {
            cmd.args(["--tty", "--console-socket"]).arg(&console.path);
        }
        for (key, value) in env {
            cmd.arg("--env").arg(format!("{key}={value}"));
        }
        if let Some(cwd) = cwd {
            cmd.arg("--cwd").arg(cwd);
        }
        let status = cmd
            .arg(id)
            .args(args)
            .stdin(stdin)
            .stdout(stdout)
            .stderr(stderr)
            .status()?;
        if !status.success() {
            return Err(Error::Runtime(format!(
                "runc exec {id} failed ({status}): {}",
                fs::read_to_string(log).unwrap_or_default().trim()
            )));
        }
        read_pid(&pidfile)
    }

    pub(super) async fn exec_sync_native(
        &self,
        id: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: Option<&str>,
        timeout: Option<Duration>,
    ) -> Result<(i32, Vec<u8>, Vec<u8>)> {
        let backend = self.clone();
        let (id, args, env, cwd) = (
            id.to_owned(),
            args.to_vec(),
            env.to_vec(),
            cwd.map(str::to_owned),
        );
        let cancel = CancellationToken::new();
        let _on_drop = cancel.clone().drop_guard();
        let start = Instant::now();
        tokio::task::spawn_blocking(move || {
            let cancelled =
                || cancel.is_cancelled() || timeout.is_some_and(|limit| start.elapsed() >= limit);
            if cancelled() {
                return Err(Error::Runtime("exec cancelled before launch".into()));
            }
            // Avoid waiting for EOF from descendants that inherited stdio.
            // The anonymous files are private to this invocation.
            let out = tempfile::tempfile()?;
            let err = tempfile::tempfile()?;
            let pid = match backend.driver() {
                super::Driver::Libcontainer => {
                    backend
                        .launch_libcontainer_exec(
                            &id,
                            &args,
                            &env,
                            cwd.as_deref(),
                            Some([
                                File::open("/dev/null")?.into(),
                                out.try_clone()?.into(),
                                err.try_clone()?.into(),
                            ]),
                        )?
                        .0
                }
                super::Driver::Exec => backend.launch_external_exec(
                    &id,
                    &args,
                    &env,
                    cwd.as_deref(),
                    [
                        Stdio::null(),
                        out.try_clone()?.into(),
                        err.try_clone()?.into(),
                    ],
                    None,
                )?,
            };
            let code = wait_tenant(pid, cancelled)?;
            Ok((code, capture(out)?, capture(err)?))
        })
        .await
        .map_err(|e| Error::Runtime(format!("runc exec worker: {e}")))?
    }
}

fn capture(mut file: File) -> Result<Vec<u8>> {
    file.rewind()?;
    let mut bytes = Vec::new();
    file.take(16 * 1024 * 1024).read_to_end(&mut bytes)?;
    Ok(bytes)
}

// Check parentage with waitpid before signalling. An unreaped child keeps
// its PID reserved. A disconnect cannot signal a later user of that PID.
pub(super) fn wait_tenant(pid: u32, cancelled: impl Fn() -> bool) -> Result<i32> {
    if !(2..=i32::MAX as u32).contains(&pid) {
        return Err(Error::Runtime("invalid tenant PID".into()));
    }
    let pid = Pid::from_raw(pid as i32);
    let mut killed = false;
    loop {
        let guard = (!killed && cancelled()).then(|| REAP_GUARD.lock().unwrap());
        match waitpid(pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => {
                if guard.is_some() {
                    match kill(pid, Signal::SIGKILL) {
                        Ok(()) | Err(Errno::ESRCH) => killed = true,
                        Err(e) => return Err(std::io::Error::from(e).into()),
                    }
                }
                drop(guard);
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(WaitStatus::Exited(_, _) | WaitStatus::Signaled(_, _, _)) if killed => {
                return Err(Error::Runtime(
                    "exec sync timed out or client disconnected".into(),
                ))
            }
            Ok(WaitStatus::Exited(_, code)) => return Ok(code),
            Ok(WaitStatus::Signaled(_, signal, _)) => return Ok(128 + signal as i32),
            Err(Errno::EINTR) => continue,
            Err(e) => return Err(std::io::Error::from(e).into()),
            Ok(_) => continue,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detached_tenant_status_and_cancellation_are_scoped_to_the_child() {
        let mut sibling = Command::new("sleep").arg("20").spawn().unwrap();
        let mut child = Command::new("sleep").arg("20").spawn().unwrap();
        let result = wait_tenant(child.id(), || true);
        let sibling_running = sibling.try_wait().unwrap().is_none();
        let _ = sibling.kill();
        sibling.wait().unwrap();
        assert!(sibling_running);
        assert!(result.unwrap_err().to_string().contains("timed out"));
        assert_eq!(
            child.try_wait().unwrap_err().raw_os_error(),
            Some(libc::ECHILD)
        );
        for (command, expected) in [("exit 37", 37), ("kill -KILL $$", 137)] {
            let child = Command::new("sh").args(["-c", command]).spawn().unwrap();
            assert_eq!(wait_tenant(child.id(), || false).unwrap(), expected);
        }
    }

    #[test]
    fn never_treat_invalid_pids_as_process_groups() {
        for pid in [0, 1, u32::MAX] {
            assert!(wait_tenant(pid, || true).is_err());
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pid");
        for invalid in ["", "-1", "0", "1", "111 222", "4294967295"] {
            fs::write(&path, invalid).unwrap();
            assert!(read_pid(&path).is_err());
        }
        fs::write(&path, "2345\n").unwrap();
        assert_eq!(read_pid(&path).unwrap(), 2345);
    }
}
