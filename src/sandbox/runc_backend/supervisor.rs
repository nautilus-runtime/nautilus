//! The parent of an OCI init must outlive the CRI server to retain waitpid,
//! the PTY master, and the log pipes. Only the daemon enables self-exec.
//! A private socketpair bootstraps each worker. A root-only, instance-specific
//! Unix socket in the bundle allows a replacement daemon to reconnect.
use super::{init_io, init_ios, InitIo, RuncBackend};
use crate::core::{config::RuncConfig, Config, Error, Result};
use crate::sandbox::{SandboxBackend, StartOutcome, WorkloadSpec};
use crate::vm::workload::StreamOptions;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, watch};

static ENABLED: OnceLock<()> = OnceLock::new();
pub fn enable() {
    let _ = ENABLED.set(());
}
pub(super) fn enabled() -> bool {
    ENABLED.get().is_some()
}

const HELLO: u8 = 0;
const LAGGED: u8 = 6;
const STDOUT: u8 = 1;
const STDERR: u8 = 2;
const STDIN: u8 = 3;
const EOF: u8 = 4;
const RESIZE: u8 = 5;
const MAX_FRAME: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
struct Launch {
    runc: RuncConfig,
    containers: PathBuf,
    overlay: bool,
    state: PathBuf,
    spec: WorkloadSpec,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct Owner {
    pub id: String,
    pub instance: String,
    pub pid: u32,
    parent: u32,
    boot: String,
    parent_start: u64,
    init_start: u64,
    pub started: chrono::DateTime<chrono::Utc>,
    pub exit: Option<Exit>,
}
#[derive(Debug, Serialize, Deserialize, Clone)]
pub(crate) struct Exit {
    pub code: i32,
    pub oom: bool,
    pub finished: chrono::DateTime<chrono::Utc>,
}

// Field 22 follows the final ')' of comm, which can contain spaces and ')'.
fn start_ticks(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let (_, tail) = stat.rsplit_once(')')?;
    let mut fields = tail.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

fn boot_id() -> std::io::Result<String> {
    fs::read_to_string("/proc/sys/kernel/random/boot_id")
}

impl Owner {
    fn save(&self, dir: &Path) -> Result<()> {
        let tmp = tempfile::NamedTempFile::new_in(dir)?;
        serde_json::to_writer(tmp.as_file(), self)?;
        tmp.as_file().sync_all()?;
        tmp.persist(dir.join("owner.json")).map_err(|e| e.error)?;
        File::open(dir)?.sync_all()?;
        Ok(())
    }
    fn socket(&self, dir: &File) -> PathBuf {
        // Real bundle paths can exceed sockaddr_un.sun_path.
        PathBuf::from(format!(
            "/proc/self/fd/{}/{}.sock",
            dir.as_raw_fd(),
            self.instance
        ))
    }
}

pub(crate) fn read(config: &Config, id: &str) -> Result<Option<Owner>> {
    let path = config
        .storage
        .container_dir
        .join(id)
        .join(".supervisor/owner.json");
    let file = match File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let owner: Owner = serde_json::from_reader(file)?;
    if owner.id != id
        || owner.pid <= 1
        || owner.parent <= 1
        || uuid::Uuid::parse_str(&owner.instance).is_err()
    {
        return Err(Error::Runtime(format!(
            "invalid OCI supervisor identity for {id}"
        )));
    }
    Ok(Some(owner))
}

async fn send(writer: &mut (impl AsyncWriteExt + Unpin), kind: u8, bytes: &[u8]) -> Result<()> {
    writer.write_u8(kind).await?;
    writer
        .write_u32(
            bytes
                .len()
                .try_into()
                .map_err(|_| Error::Runtime("oversized frame".into()))?,
        )
        .await?;
    writer.write_all(bytes).await?;
    Ok(())
}

async fn receive(reader: &mut (impl AsyncReadExt + Unpin), max: usize) -> Result<(u8, Vec<u8>)> {
    let kind = reader.read_u8().await?;
    let len = reader.read_u32().await? as usize;
    if len > max {
        return Err(Error::Runtime("oversized OCI supervisor frame".into()));
    }
    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes).await?;
    Ok((kind, bytes))
}

async fn hello(socket: &mut UnixStream, max: usize) -> Result<Vec<u8>> {
    let (kind, data) = receive(socket, max).await?;
    if kind != HELLO {
        return Err(Error::Runtime("unexpected supervisor handshake".into()));
    }
    Ok(data)
}

type Ready = std::result::Result<Owner, (bool, String)>;

pub(super) async fn start(backend: &RuncBackend, spec: &WorkloadSpec) -> Result<StartOutcome> {
    let (a, b) = std::os::unix::net::UnixStream::pair()?;
    a.set_nonblocking(true)?;
    let mut server = UnixStream::from_std(a)?;
    let launch = serde_json::to_vec(&Launch {
        runc: backend.config.runtime.runc.clone(),
        containers: backend.config.storage.container_dir.clone(),
        overlay: backend.config.storage.overlay.enabled,
        state: backend.config.runtime.state_dir.clone(),
        spec: spec.clone(),
    })?;
    let mut child = tokio::process::Command::new("/proc/self/exe")
        .arg("--oci-supervisor")
        .stdin(Stdio::from(OwnedFd::from(b)))
        .stdout(Stdio::null())
        .spawn()?;
    let parent = child.id();
    tokio::spawn(async move {
        let _ = child.wait().await;
    });
    send(&mut server, HELLO, &launch).await?;
    let bytes = hello(&mut server, MAX_FRAME).await?;
    let owner = serde_json::from_slice::<Ready>(&bytes)?.map_err(|(precondition, message)| {
        if precondition {
            Error::Precondition(message)
        } else {
            Error::Runtime(message)
        }
    })?;
    if owner.id != spec.id || Some(owner.parent) != parent {
        return Err(Error::Runtime(
            "inconsistent OCI supervisor response".into(),
        ));
    }
    proxy(server, &owner, spec.open_stdin, spec.tty, spec.stdin_once);
    Ok(StartOutcome::Supervised {
        pid: owner.pid,
        instance: owner.instance,
        started: owner.started,
    })
}

pub(crate) async fn reconnect(config: &Config, owner: &Owner, tty: bool, once: bool) -> Result<()> {
    let dir = File::open(
        config
            .storage
            .container_dir
            .join(&owner.id)
            .join(".supervisor"),
    )?;
    if owner.boot != boot_id()? || start_ticks(owner.parent) != Some(owner.parent_start) {
        return Err(Error::Runtime("OCI supervisor identity changed".into()));
    }
    let mut socket = UnixStream::connect(owner.socket(&dir)).await?;
    let cred = socket.peer_cred()?;
    if cred.uid() != unsafe { libc::geteuid() } || cred.pid() != Some(owner.parent as i32) {
        return Err(Error::Runtime("OCI supervisor credentials changed".into()));
    }
    let response = tokio::time::timeout(Duration::from_secs(3), hello(&mut socket, MAX_FRAME))
        .await
        .map_err(|_| Error::Runtime("OCI supervisor reconnect timeout".into()))??;
    let (instance, input): (String, bool) = serde_json::from_slice(&response)?;
    if instance != owner.instance {
        return Err(Error::Runtime("OCI supervisor instance changed".into()));
    }
    proxy(socket, owner, input, tty, once);
    Ok(())
}

fn proxy(socket: UnixStream, owner: &Owner, stdin: bool, tty: bool, once: bool) {
    let (tx, mut input) = mpsc::channel::<Vec<u8>>(16);
    let (resize, mut sizes) = mpsc::channel::<(u16, u16)>(4);
    let io = Arc::new(InitIo::proxy(
        owner.pid,
        stdin.then_some(tx),
        tty.then_some(resize),
        once,
    ));
    init_ios()
        .lock()
        .unwrap()
        .insert(owner.id.clone(), io.clone());
    let (mut reader, mut writer) = socket.into_split();
    tokio::spawn(async move {
        let read = async {
            loop {
                let (kind, bytes) = receive(&mut reader, MAX_FRAME).await?;
                match kind {
                    STDOUT => io.stdout.send(&bytes),
                    STDERR => io.stderr.send(&bytes),
                    LAGGED => {
                        io.stdout.lagged();
                        io.stderr.lagged();
                    }
                    _ => return Err::<(), _>(Error::Runtime("invalid output frame".into())),
                }
            }
        };
        let write = async {
            let mut opened = stdin;
            loop {
                tokio::select! {
                    data = input.recv(), if opened => match data {
                        Some(bytes) => send(&mut writer, STDIN, &bytes).await?,
                        None => {
                            opened = false;
                            send(&mut writer, EOF, &[]).await?;
                        }
                    },
                    Some((w, h)) = sizes.recv() => {
                        let size = [w.to_be_bytes(), h.to_be_bytes()].concat();
                        send(&mut writer, RESIZE, &size).await?;
                    }
                    else => return std::future::pending::<Result<()>>().await
                }
            }
        };
        tokio::select! { _=read=>{}, _=write=>{} }
        io.stdout.finish();
        io.stderr.finish();
        io.drained.send_replace(true);
    });
}

// A replacement daemon can arrive before the previous socket reports EOF.
struct Subscription(watch::Sender<bool>);
impl Drop for Subscription {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}

async fn relay(socket: UnixStream, io: Arc<InitIo>) -> Result<()> {
    let (mut reader, mut writer) = socket.into_split();
    let options = StreamOptions {
        stdout: true,
        stderr: true,
        ..Default::default()
    };
    let input = async {
        loop {
            let (kind, bytes) = receive(&mut reader, MAX_FRAME).await?;
            match kind {
                STDIN => io.forward_input(bytes).await?,
                EOF => io.close_stdin(),
                RESIZE if bytes.len() == 4 => io.resize(
                    u16::from_be_bytes([bytes[0], bytes[1]]),
                    u16::from_be_bytes([bytes[2], bytes[3]]),
                ),
                _ => return Err::<(), _>(Error::Runtime("invalid input frame".into())),
            }
        }
    };
    let output = async {
        loop {
            let cancel = Subscription(watch::channel(false).0);
            let (mut streams, _) = io.clone().attach(options, false, cancel.0.clone())?;
            loop {
                tokio::select! {
                    Some(bytes) = streams.stdout.recv() => send(&mut writer, STDOUT, &bytes).await?,
                    Some(bytes) = streams.stderr.recv() => send(&mut writer, STDERR, &bytes).await?,
                    else => break,
                }
            }
            // EOF on stdout and stderr alone must not interrupt stdin. A lagging
            // relay drops its bounded subscription, never the CRI log or init.
            match streams.exit.await {
                Ok(Err(_)) => send(&mut writer, LAGGED, &[]).await?,
                _ => return Ok::<(), Error>(()),
            }
        }
    };
    tokio::select! { r = input => r, r = output => r }
}

pub async fn run() -> Result<()> {
    use std::os::fd::AsFd;
    // Do not leak the private control channel into the workload's fd 0.
    let fd = std::io::stdin().as_fd().try_clone_to_owned()?;
    let null = File::open("/dev/null")?;
    if unsafe { libc::dup2(null.as_raw_fd(), 0) } < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let channel = std::os::unix::net::UnixStream::from(fd);
    channel.set_nonblocking(true)?;
    let mut channel = UnixStream::from_std(channel)?;
    let bytes = hello(&mut channel, 64 * 1024 * 1024).await?;
    let Launch {
        runc,
        containers,
        overlay,
        state,
        spec,
    } = serde_json::from_slice(&bytes)?;
    drop(bytes);
    let mut config = Config::default();
    config.runtime.runc = runc;
    config.runtime.state_dir = state;
    config.storage.container_dir = containers;
    config.storage.overlay.enabled = overlay;
    let backend = RuncBackend::new(Arc::new(config));
    nix::sys::prctl::set_child_subreaper(true).map_err(std::io::Error::from)?;
    let dir = backend.bundle_dir(&spec.id).join(".supervisor");
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&dir)?;
    let meta = fs::symlink_metadata(&dir)?;
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } || meta.mode() & 0o077 != 0 {
        return Err(Error::Runtime("unsafe supervisor directory".into()));
    }
    let handle = File::open(&dir)?;
    let mut owner = Owner {
        id: spec.id.clone(),
        pid: 0,
        parent: std::process::id(),
        parent_start: start_ticks(std::process::id())
            .ok_or_else(|| Error::Runtime("missing supervisor start time".into()))?,
        boot: boot_id()?,
        init_start: 0,
        instance: uuid::Uuid::new_v4().to_string(),
        started: chrono::Utc::now(),
        exit: None,
    };
    let path = owner.socket(&handle);
    let listener = UnixListener::bind(&path)?;
    let result = match backend.start(&spec).await {
        Ok(StartOutcome::Detached { pid }) => {
            owner.pid = pid;
            // An already exited init has no live process identity.
            owner.init_start = start_ticks(pid).unwrap_or_default();
            owner.started = chrono::Utc::now();
            if let Err(err) = owner.save(&dir) {
                let _ = backend.stop(&owner.id, Duration::ZERO).await;
                Err(err)
            } else {
                Ok(())
            }
        }
        Ok(_) => unreachable!("worker starts a native OCI init directly"),
        Err(e) => Err(e),
    };
    if let Err(error) = result {
        let response: Ready = Err((matches!(error, Error::Precondition(_)), error.to_string()));
        let _ = send(&mut channel, HELLO, &serde_json::to_vec(&response)?).await;
        let _ = fs::remove_file(path);
        return Err(error);
    }
    let io = init_io(&spec.id, owner.pid).expect("started init has stdio");
    let response: Ready = Ok(owner.clone());
    let _ = send(&mut channel, HELLO, &serde_json::to_vec(&response)?).await;
    let mut connection = tokio::spawn(relay(channel, io.clone()));
    let wait = crate::runtime::container::wait_for_workload(owner.pid as i32);
    tokio::pin!(wait);
    let code = loop {
        tokio::select! {
            status = &mut wait => break status?,
            accepted = listener.accept() => {
                let (mut socket, _) = match accepted {
                    Ok(client) => client,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                        continue;
                    }
                };
                if !socket.peer_cred().is_ok_and(|c| c.uid() == unsafe { libc::geteuid() }) {
                    continue;
                }
                let hello = serde_json::to_vec(&(&owner.instance, !io.closed_input()))?;
                if send(&mut socket, HELLO, &hello).await.is_ok() {
                    connection.abort();
                    connection = tokio::spawn(relay(socket, io.clone()));
                }
            }
        }
    };
    let finished = chrono::Utc::now();
    let oom = code == 137 && super::oom_killed(&owner.id);
    // Flush final partial log lines even when the daemon is absent. A host-PID
    // descendant may retain a descriptor, so never wait for it indefinitely.
    let _ = tokio::time::timeout(Duration::from_secs(1), async {
        while !io.drained_output() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
    owner.exit = Some(Exit {
        code,
        oom,
        finished,
    });
    owner.save(&dir)?;
    io.finish(Ok(code));
    let _ = fs::remove_file(path);
    let _ = tokio::time::timeout(Duration::from_millis(500), connection).await;
    Ok(())
}

pub(crate) async fn wait(config: &Config, id: &str, pid: u32, instance: &str) -> Result<Exit> {
    if let Some(io) = init_io(id, pid) {
        let mut drained = io.drained.subscribe();
        let _ = drained.wait_for(|v| *v).await;
    }
    // A fast exit can close the last stream just before the atomic rename.
    loop {
        let owner = read(config, id)?
            .filter(|o| o.pid == pid && o.instance == instance)
            .ok_or_else(|| Error::Runtime("native owner record changed".into()))?;
        if let Some(exit) = owner.exit {
            return Ok(exit);
        }
        let same_boot = boot_id()? == owner.boot;
        if !same_boot || start_ticks(owner.parent) != Some(owner.parent_start) {
            let current = read(config, id)?
                .filter(|o| o.pid == pid && o.instance == instance)
                .ok_or_else(|| Error::Runtime("native owner record changed".into()))?;
            if let Some(exit) = current.exit {
                return Ok(exit);
            }
            // Never signal an unverified PID. If the worker itself died,
            // wait for this exact init to disappear and report unknown status.
            if same_boot && start_ticks(pid) == Some(current.init_start) {
                tokio::time::sleep(Duration::from_millis(250)).await;
                continue;
            }
            return Ok(Exit {
                code: -1,
                oom: false,
                finished: chrono::Utc::now(),
            });
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rejects_unexpected_or_oversized_handshake_before_payload() {
        let (mut a, mut b) = UnixStream::pair().unwrap();
        send(&mut a, STDIN, b"input").await.unwrap();
        assert!(hello(&mut b, MAX_FRAME).await.is_err());
        a.write_u8(HELLO).await.unwrap();
        a.write_u32(u32::MAX).await.unwrap();
        assert!(hello(&mut b, MAX_FRAME).await.is_err());
    }

    #[tokio::test]
    async fn output_eof_does_not_close_a_live_input_pipe() {
        let (mut a, b) = UnixStream::pair().unwrap();
        let (io, mut input) = InitIo::for_wasi(true, false);
        let io = Arc::new(io);
        io.stdout.finish();
        io.stderr.finish();
        let task = tokio::spawn(relay(b, io.clone()));
        tokio::task::yield_now().await;
        send(&mut a, STDIN, b"hello").await.unwrap();
        let data = tokio::time::timeout(Duration::from_secs(2), input.as_mut().unwrap().recv())
            .await
            .unwrap();
        assert_eq!(data.unwrap(), b"hello");
        io.finish(Ok(0));
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn refuses_stale_exit_records_and_mismatched_instances() {
        let tmp = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.storage.container_dir = tmp.path().into();
        let dir = tmp.path().join("test/.supervisor");
        fs::create_dir_all(&dir).unwrap();
        let pid = std::process::id();
        // The namespace test runner may itself be pid 1.
        let mut owner = Owner {
            id: "test".into(),
            instance: uuid::Uuid::new_v4().to_string(),
            parent: pid.max(2),
            pid: pid.max(2),
            boot: "previous boot".into(),
            init_start: 0,
            parent_start: 0,
            started: chrono::Utc::now(),
            exit: None,
        };
        owner.save(&dir).unwrap();
        assert_eq!(
            wait(&config, "test", owner.pid, &owner.instance)
                .await
                .unwrap()
                .code,
            -1
        );
        owner.exit = Some(Exit {
            code: 53,
            finished: chrono::Utc::now(),
            oom: false,
        });
        owner.save(&dir).unwrap();
        assert_eq!(
            wait(&config, "test", owner.pid, &owner.instance)
                .await
                .unwrap()
                .code,
            53
        );
        assert!(wait(&config, "test", owner.pid, "old-instance")
            .await
            .is_err());
        assert!(wait(&config, "test", owner.pid + 1, &owner.instance)
            .await
            .is_err());
        owner.id = "other".into();
        owner.save(&dir).unwrap();
        assert!(read(&config, "test").is_err());
    }
}
