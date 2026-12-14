//! runc sends the master for a detached terminal over a Unix stream before
//! returning from create/exec. Keep it out of the bundle and the rootfs.
use super::external::wait_tenant;
use super::RuncBackend;
use crate::core::{Error, Result};
use crate::sandbox::init_io::{resize_terminal, send_terminal_eof};
use crate::sandbox::ExecStreams;
use nix::sys::socket::{recvmsg, ControlMessageOwned, MsgFlags};
use std::fs::File;
use std::io::{IoSliceMut, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::{mpsc, oneshot};

pub(super) struct Console {
    listener: UnixListener,
    pub path: PathBuf,
    _dir: tempfile::TempDir,
}

impl Console {
    pub fn bind() -> Result<Self> {
        // AF_UNIX paths are short. A bundle path can exceed the kernel limit.
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")?;
        let path = dir.path().join("console");
        let listener = UnixListener::bind(&path)?;
        listener.set_nonblocking(true)?;
        Ok(Self {
            listener,
            path,
            _dir: dir,
        })
    }

    pub fn receive(self) -> Result<File> {
        // A successful runc command has already sent the descriptor. Never
        // hang a worker on a wrapper that did not implement the protocol.
        let (stream, _) = self.listener.accept()?;
        let mut space = nix::cmsg_space!([libc::c_int; 2]);
        let mut buf = [0; 256];
        let mut data = [IoSliceMut::new(&mut buf)];
        let msg = recvmsg::<()>(
            stream.as_raw_fd(),
            &mut data,
            Some(&mut space),
            MsgFlags::MSG_CMSG_CLOEXEC | MsgFlags::MSG_DONTWAIT,
        )
        .map_err(std::io::Error::from)?;
        let mut files = Vec::new();
        for cmsg in msg.cmsgs() {
            if let ControlMessageOwned::ScmRights(fds) = cmsg {
                // Own all received descriptors even when rejecting the message.
                for fd in fds {
                    files.push(unsafe { File::from_raw_fd(fd) });
                }
            }
        }
        if !msg.flags.contains(MsgFlags::MSG_CTRUNC) && files.len() == 1 {
            let file = files.remove(0);
            let mut index: libc::c_uint = 0;
            if unsafe { libc::ioctl(file.as_raw_fd(), libc::TIOCGPTN, &mut index) } == 0 {
                return Ok(file);
            }
        }
        Err(Error::Runtime("expected one runc PTY master".into()))
    }
}

impl RuncBackend {
    pub(super) fn exec_terminal(
        &self,
        id: &str,
        args: &[String],
        env: &[(String, String)],
        cwd: Option<&str>,
        mut sizes: mpsc::Receiver<(u16, u16)>,
    ) -> ExecStreams {
        let (stdin, mut input) = mpsc::channel::<Vec<u8>>(64);
        let (output, stdout) = mpsc::channel(64);
        let (done, exit) = oneshot::channel();
        let backend = self.clone();
        let (id, args, env, cwd) = (
            id.to_owned(),
            args.to_vec(),
            env.to_vec(),
            cwd.map(str::to_owned),
        );
        let pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let active = pid.clone();
        tokio::task::spawn_blocking(move || {
            if done.is_closed() {
                return;
            }
            let run = || -> Result<i32> {
                let (child, master) = match backend.driver() {
                    super::Driver::Libcontainer => {
                        let (pid, pty) = backend.launch_libcontainer_exec(
                            &id,
                            &args,
                            &env,
                            cwd.as_deref(),
                            None,
                        )?;
                        (
                            pid,
                            pty.map(File::from).ok_or_else(|| {
                                Error::Runtime("missing libcontainer exec PTY".into())
                            }),
                        )
                    }
                    super::Driver::Exec => {
                        let console = Console::bind()?;
                        let pid = backend.launch_external_exec(
                            &id,
                            &args,
                            &env,
                            cwd.as_deref(),
                            std::array::from_fn(|_| Stdio::null()),
                            Some(&console),
                        )?;
                        (pid, console.receive())
                    }
                };
                let master = match master {
                    Ok(file) => Arc::new(file),
                    Err(e) => {
                        let _ = wait_tenant(child, || true);
                        return Err(e);
                    }
                };
                active.store(child, Ordering::Release);
                let reader = master.clone();
                std::thread::spawn(move || {
                    let mut buf = [0; 8192];
                    loop {
                        match (&*reader).read(&mut buf) {
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                if output.blocking_send(buf[..n].to_vec()).is_err() {
                                    break;
                                }
                            }
                        }
                    }
                });
                let writer = master.clone();
                std::thread::spawn(move || {
                    while let Some(data) = input.blocking_recv() {
                        if (&*writer).write_all(&data).is_err() {
                            return;
                        }
                    }
                    send_terminal_eof(&writer);
                });
                let resize = tokio::spawn(async move {
                    while let Some((width, height)) = sizes.recv().await {
                        resize_terminal(&master, width, height);
                    }
                });
                let status = wait_tenant(child, || done.is_closed());
                resize.abort();
                active.store(0, Ordering::Release);
                status
            };
            let result = run();
            let _ = done.send(result);
        });
        ExecStreams {
            stdin: Some(stdin),
            stdout,
            stderr: mpsc::channel(1).1,
            pid,
            exit,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::sys::socket::{sendmsg, ControlMessage};
    use std::io::IoSlice;
    use std::os::unix::net::UnixStream;

    fn receive(fds: &[libc::c_int]) -> Result<File> {
        let console = Console::bind()?;
        let stream = UnixStream::connect(&console.path)?;
        sendmsg::<()>(
            stream.as_raw_fd(),
            &[IoSlice::new(b"terminal")],
            &[ControlMessage::ScmRights(fds)],
            MsgFlags::empty(),
            None,
        )
        .unwrap();
        console.receive()
    }

    #[test]
    fn only_accept_one_master_and_set_close_on_exec() {
        let other = File::open("/dev/null").unwrap();
        assert!(receive(&[other.as_raw_fd()]).is_err());
        let master = File::options()
            .read(true)
            .write(true)
            .open("/dev/ptmx")
            .unwrap();
        let fd = master.as_raw_fd();
        assert!(receive(&[fd, fd]).is_err());
        assert!(receive(&[fd, fd, fd]).is_err());
        let received = receive(&[fd]).unwrap();
        let flags = nix::fcntl::fcntl(received.as_raw_fd(), nix::fcntl::FcntlArg::F_GETFD).unwrap();
        assert_ne!(flags & libc::FD_CLOEXEC, 0);
    }

    #[test]
    fn missing_console_does_not_block_or_leave_a_socket() {
        let console = Console::bind().unwrap();
        let path = console.path.clone();
        assert!(console.receive().is_err());
        assert!(!path.exists());
    }
}
