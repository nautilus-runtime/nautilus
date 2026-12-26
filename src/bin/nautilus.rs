//! nautilus — docker-style client for the nautilusd CRI runtime.
//!
//! Talks CRI gRPC over the daemon's unix socket and maps docker semantics onto
//! it: each `run` creates an implicit single-container sandbox (labeled
//! `nautilus.ctl=true`) that `rm` tears down again.
//!
//! Socket selection order: --socket flag > $NAUTILUS_SOCKET > /run/nautilus/nautilus.sock
//! The socket is root-owned by default; run under sudo / a group with access.

use clap::{Parser, Subcommand};
use hyper_util::rt::TokioIo;
use nautilus::proto::runtime::v1::{
    image_service_client::ImageServiceClient, runtime_service_client::RuntimeServiceClient,
    AttachRequest, ContainerConfig, ContainerFilter, ContainerMetadata, ContainerState,
    ContainerStatsRequest, ContainerStatusRequest, ContainerStatusResponse, CreateContainerRequest,
    CreateContainerResponse, ExecSyncRequest, ImageFsInfoRequest, ImageSpec, ImageStatusRequest,
    KeyValue, LinuxContainerConfig, LinuxContainerResources, LinuxContainerSecurityContext,
    LinuxPodSandboxConfig, LinuxSandboxSecurityContext, ListContainerStatsRequest,
    ListContainersRequest, ListImagesRequest, NamespaceMode, NamespaceOption, PodSandboxConfig,
    PodSandboxMetadata, PodSandboxStatusRequest, PullImageRequest, RemoveContainerRequest,
    RemoveImageRequest, RemovePodSandboxRequest, RunPodSandboxRequest, StartContainerRequest,
    StatusRequest, StopContainerRequest, VersionRequest,
};
use std::path::PathBuf;
use std::process::ExitCode;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tonic::{Request, Status};
use tower::service_fn;

#[path = "nautilus/attach.rs"]
mod attach;
#[path = "nautilus/transfer.rs"]
mod transfer;
#[path = "nautilus/workspace.rs"]
mod workspace;

const DEFAULT_SOCKET: &str = "/run/nautilus/nautilus.sock";
/// Marker label on every sandbox/ctl container so tooling can tell them apart.
const CTL_LABEL: &str = "nautilus.ctl";

#[derive(Parser)]
#[command(
    name = "nautilus",
    version = nautilus::VERSION,
    about = "Docker-style client for the nautilus container runtime",
    disable_help_subcommand = true
)]
struct Cli {
    /// Runtime gRPC unix socket (default: $NAUTILUS_SOCKET or /run/nautilus/nautilus.sock)
    #[arg(short, long, global = true)]
    socket: Option<String>,

    #[command(subcommand)]
    command: CliCommand,
}

#[derive(Subcommand)]
enum CliCommand {
    /// Inspect local VM runtime capabilities
    Vm {
        #[command(subcommand)]
        command: VmCommand,
    },
    #[command(flatten)]
    Cri(Box<Commands>),
}

#[derive(Subcommand)]
enum VmCommand {
    /// Boot a temporary Cloud Hypervisor guest and check its vsock agent
    Probe {
        /// Path to the Cloud Hypervisor executable
        #[arg(long)]
        vmm: PathBuf,
        /// Path to the guest kernel
        #[arg(long)]
        kernel: PathBuf,
        /// Path to the probe agent's initramfs
        #[arg(long)]
        initramfs: PathBuf,
    },
}

#[derive(clap::Args)]
struct RunArgs {
    /// Container name (generated when omitted)
    #[arg(long)]
    name: Option<String>,
    /// Environment variables (KEY=VALUE, repeatable)
    #[arg(short = 'e', long = "env")]
    env: Vec<String>,
    /// Labels (KEY=VALUE, repeatable)
    #[arg(short = 'l', long = "label")]
    label: Vec<String>,
    /// Publish container port: [hostIp:]hostPort:containerPort[/proto] (repeatable)
    #[arg(short = 'p', long = "publish")]
    publish: Vec<String>,
    /// Memory limit (e.g. 32m, 1g, or plain bytes)
    #[arg(long)]
    memory: Option<String>,
    /// CPU limit in cores (e.g. 0.5, 1.5)
    #[arg(long)]
    cpus: Option<f64>,
    /// CPUs in which to allow execution (e.g. "0", "0-2")
    #[arg(long)]
    cpuset_cpus: Option<String>,
    /// Sandbox runtime handler: runc | wasi | wasm | vm
    #[arg(long, default_value = "")]
    runtime: String,
    /// Override the image entrypoint
    #[arg(long)]
    entrypoint: Option<String>,
    /// Run a detached, time-limited, offline OCI session with daemon agent policy
    #[arg(long,requires_all=["workspace","detach"])]
    agent: bool,
    /// Mount a named, detached workspace read-write at /workspace
    #[arg(long)]
    workspace: Option<String>,
    /// Working directory inside the container
    #[arg(short = 'w', long = "workdir")]
    workdir: Option<String>,
    /// Start in the background and print the container ID
    #[arg(short, long)]
    detach: bool,
    /// Forward local stdin to the container
    #[arg(short = 'i', long, conflicts_with = "detach")]
    interactive: bool,
    /// Allocate a pseudo-terminal for the container
    #[arg(short = 't', long, conflicts_with = "detach")]
    tty: bool,
    /// Remove the container and sandbox after the command exits
    #[arg(long)]
    rm: bool,
    /// OCI image reference or a local WASI module path
    image: String,
    /// Command + arguments (overrides the image CMD; entrypoint kept unless --entrypoint)
    #[arg(trailing_var_arg = true)]
    command: Vec<String>,
}

#[derive(Subcommand)]
enum Commands {
    /// Manage persistent local workspaces and detached snapshots
    Workspace {
        #[command(subcommand)]
        command: workspace::Command,
    },
    /// Run a command in a new container
    Run(Box<RunArgs>),
    /// List containers (-a to include exited ones)
    Ps {
        #[arg(short = 'a', long = "all")]
        all: bool,
        #[arg(short = 'n', long = "last", default_value_t = 0)]
        last: usize,
    },
    /// List images
    Images {
        /// Only show images whose repository:tag contains this string
        repo: Option<String>,
    },
    /// Pull an image from a registry
    Pull { image: String },
    /// Preview image-store allocation and the effect of removing this reference
    ImageUsage {
        #[arg(long)]
        json: bool,
        image: String,
    },
    /// Save one local platform image as an OCI layout tar
    Save {
        #[arg(short, long)]
        output: PathBuf,
        image: String,
    },
    /// Load one OCI layout tar under an explicit local tag
    Load {
        #[arg(short, long)]
        input: PathBuf,
        #[arg(long)]
        tag: String,
    },
    /// Remove an image
    Rmi { image: String },
    /// Start one or more stopped containers
    Start { targets: Vec<String> },
    /// Stop one or more running containers
    Stop { targets: Vec<String> },
    /// Restart one or more containers
    Restart { targets: Vec<String> },
    /// Force-stop one or more containers
    Kill { targets: Vec<String> },
    /// Remove one or more containers (and their implicit sandboxes)
    Rm {
        /// Remove running containers (stop them first)
        #[arg(short = 'f')]
        force: bool,
        targets: Vec<String>,
    },
    /// Remove all exited containers and their implicit sandboxes
    Prune,
    /// Fetch container logs (captured stdout+stderr)
    Logs {
        /// Follow output
        #[arg(short = 'f')]
        follow: bool,
        /// Number of trailing lines to show (0 = all)
        #[arg(long, default_value_t = 0)]
        tail: usize,
        target: String,
    },
    /// Run a command in a running container (exit code is propagated)
    Exec {
        target: String,
        /// Command and arguments
        #[arg(trailing_var_arg = true)]
        command: Vec<String>,
    },
    /// Inspect a container (JSON status document)
    Inspect { target: String },
    /// Show live resource usage of containers
    Stats {
        /// Restrict to one container
        target: Option<String>,
    },
    /// Show runtime status
    Info,
    /// Show client/runtime version information
    Version,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let foreground = matches!(&cli.command, CliCommand::Cri(command)
        if matches!(&**command, Commands::Run(args) if !args.detach));
    if !foreground {
        // Foreground run must still reach container cleanup when stdout closes.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        }
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    let code = match rt.block_on(dispatch(cli)) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("Error: {}", e);
            1
        }
    };
    if foreground {
        // Foreground cleanup has finished. A cancelled Tokio stdio write
        // can still be waiting on a full output pipe in the blocking pool.
        rt.shutdown_background();
    }
    ExitCode::from(code)
}

type RClient =
    RuntimeServiceClient<tonic::service::interceptor::InterceptedService<Channel, Standalone>>;
type IClient = ImageServiceClient<Channel>;

#[derive(Clone)]
struct Standalone;

impl tonic::service::Interceptor for Standalone {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, Status> {
        request.metadata_mut().insert(
            nautilus::cri::STANDALONE_METADATA,
            tonic::metadata::MetadataValue::from_static("true"),
        );
        Ok(request)
    }
}

async fn connect(socket: &str) -> Result<(RClient, IClient, Channel), String> {
    let p = socket.to_string();
    let channel: Channel = Endpoint::try_from("http://nautilus")
        .map_err(|e| format!("invalid endpoint: {e}"))?
        .connect_with_connector_lazy(service_fn(move |_: Uri| {
            let path = p.clone();
            async move {
                UnixStream::connect(path)
                    .await
                    .map(TokioIo::new)
                    .map_err(std::io::Error::other)
            }
        }));
    Ok((
        RuntimeServiceClient::with_interceptor(channel.clone(), Standalone),
        ImageServiceClient::new(channel.clone()),
        channel,
    ))
}

async fn dispatch(cli: Cli) -> Result<u8, String> {
    let command = match cli.command {
        CliCommand::Vm { command } => {
            let VmCommand::Probe {
                vmm,
                kernel,
                initramfs,
            } = command;
            nautilus::vm::probe(&vmm, &kernel, &initramfs)
                .await
                .map_err(|e| e.to_string())?;
            println!("Cloud Hypervisor guest replied PONG 1 on vsock port 4081");
            return Ok(0);
        }
        CliCommand::Cri(command) => *command,
    };
    let socket = cli
        .socket
        .or_else(|| std::env::var("NAUTILUS_SOCKET").ok())
        .unwrap_or_else(|| DEFAULT_SOCKET.to_string());
    let (mut r, mut i, channel) = connect(&socket).await?;

    match command {
        Commands::Exec { target, command } => return cmd_exec(&mut r, target, command).await,
        Commands::Workspace { command } => workspace::dispatch(channel, command)
            .await
            .map_err(|e| e.to_string())?,
        Commands::Run(args) => {
            let RunArgs {
                name,
                env,
                label,
                publish,
                memory,
                cpus,
                cpuset_cpus,
                runtime,
                entrypoint,
                workdir,
                workspace,
                agent,
                detach,
                interactive,
                tty,
                rm,
                image,
                command,
            } = *args;
            let mounts = match workspace {
                Some(name) => vec![workspace::mount(channel, name)
                    .await
                    .map_err(|e| e.to_string())?],
                None => vec![],
            };
            return cmd_run(
                &mut r,
                &mut i,
                name,
                env,
                label,
                publish,
                memory,
                cpus,
                cpuset_cpus,
                runtime,
                entrypoint,
                workdir,
                mounts,
                agent,
                detach,
                attach::Options {
                    stdin: interactive,
                    tty,
                },
                rm,
                image,
                command,
            )
            .await;
        }
        Commands::Ps { all, last } => cmd_ps(&mut r, all, last).await?,
        Commands::Images { repo } => cmd_images(&mut i, repo).await?,
        Commands::Pull { image } => cmd_pull(&mut i, image).await?,
        Commands::ImageUsage { image, json } => transfer::usage(channel, image, json)
            .await
            .map_err(|e| e.to_string())?,
        Commands::Save { output, image } => transfer::save(channel, image, output)
            .await
            .map_err(|e| e.to_string())?,
        Commands::Load { input, tag } => transfer::load(channel, input, tag)
            .await
            .map_err(|e| e.to_string())?,
        Commands::Rmi { image } => cmd_rmi(&mut i, image).await?,
        Commands::Start { targets } => cmd_lifecycle(&mut r, targets, Action::Start).await?,
        Commands::Stop { targets } => cmd_lifecycle(&mut r, targets, Action::Stop).await?,
        Commands::Restart { targets } => cmd_lifecycle(&mut r, targets, Action::Restart).await?,
        Commands::Kill { targets } => cmd_lifecycle(&mut r, targets, Action::Kill).await?,
        Commands::Rm { force, targets } => cmd_rm(&mut r, targets, force).await?,
        Commands::Prune => cmd_prune(&mut r).await?,
        Commands::Logs {
            follow,
            tail,
            target,
        } => cmd_logs(&mut r, target, follow, tail).await?,
        Commands::Inspect { target } => cmd_inspect(&mut r, target).await?,
        Commands::Stats { target } => cmd_stats(&mut r, target).await?,
        Commands::Info => cmd_info(&mut r, &mut i).await?,
        Commands::Version => cmd_version(&mut r).await?,
    }
    Ok(0)
}

// ---------------------------------------------------------------- helpers --

fn kv_pairs(items: Vec<String>, what: &str) -> Result<Vec<(String, String)>, String> {
    items
        .into_iter()
        .map(|s| match s.split_once('=') {
            Some((k, v)) => Ok((k.to_string(), v.to_string())),
            None => Err(format!("invalid {} (want KEY=VALUE): {}", what, s)),
        })
        .collect()
}

fn parse_memory(s: &str) -> Result<i64, String> {
    let t = s.trim().to_lowercase();
    let (num, mult) = match t.chars().last() {
        Some('k') if t.len() > 1 => (&t[..t.len() - 1], 1024i64),
        Some('m') if t.len() > 1 => (&t[..t.len() - 1], 1024 * 1024),
        Some('g') if t.len() > 1 => (&t[..t.len() - 1], 1024 * 1024 * 1024),
        _ => (&t[..t.len()], 1),
    };
    num.trim()
        .parse::<i64>()
        .ok()
        .and_then(|n| n.checked_mul(mult))
        .ok_or_else(|| format!("invalid memory size: {}", s))
}

fn short(id: &str) -> String {
    id.chars().take(12).collect()
}

fn ago(nanos: i64) -> String {
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(nanos / 1_000_000_000, 0)
        .unwrap_or_default();
    let secs = (chrono::Utc::now() - dt).num_seconds().max(0);
    match secs {
        s if s < 60 => format!("{} second{} ago", s, plural(s)),
        m if m < 3600 => format!("{} minute{} ago", m / 60, plural(m / 60)),
        h if h < 86400 => format!("{} hour{} ago", h / 3600, plural(h / 3600)),
        d if d < 604800 => format!("{} day{} ago", d / 86400, plural(d / 86400)),
        w if w < 2592000 => format!("{} week{} ago", w / 604800, plural(w / 604800)),
        mo if mo < 31536000 => format!("{} month{} ago", mo / 2592000, plural(mo / 2592000)),
        y => format!("{} year{} ago", y / 31536000, plural(y / 31536000)),
    }
}

fn plural(n: i64) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{}B", bytes)
    } else {
        format!("{:.1}{}", v, UNITS[u])
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

fn status(s: Status) -> String {
    format!("daemon error ({}): {}", s.code(), s.message())
}

/// Resolve a user-supplied target (id / id-prefix / name) against the daemon.
async fn resolve_container(
    r: &mut RClient,
    target: &str,
) -> Result<nautilus::proto::runtime::v1::Container, String> {
    let resp = r
        .list_containers(Request::new(ListContainersRequest::default()))
        .await
        .map_err(status)?
        .into_inner();
    let list = resp.containers;
    // Exact id first.
    if let Some(c) = list.iter().find(|c| c.id == target) {
        return Ok(c.clone());
    }
    // Then exact name.
    let by_name: Vec<_> = list
        .iter()
        .filter(|c| c.metadata.as_ref().map(|m| m.name.as_str()) == Some(target))
        .collect();
    match by_name.len() {
        1 => return Ok(by_name[0].clone()),
        n if n > 1 => return Err(format!("ambiguous container name: {}", target)),
        _ => {}
    }
    // Then unique id prefix.
    let by_prefix: Vec<_> = list.iter().filter(|c| c.id.starts_with(target)).collect();
    match by_prefix.len() {
        1 => Ok(by_prefix[0].clone()),
        0 => Err(format!("No such object: {}", target)),
        _ => Err(format!("ambiguous container id prefix: {}", target)),
    }
}

fn state_string(state: i32) -> &'static str {
    match ContainerState::try_from(state) {
        Ok(ContainerState::ContainerCreated) => "Created",
        Ok(ContainerState::ContainerRunning) => "Running",
        Ok(ContainerState::ContainerExited) => "Exited",
        _ => "Unknown",
    }
}

async fn container_status(r: &mut RClient, id: &str) -> Result<ContainerStatusResponse, String> {
    let resp = r
        .container_status(Request::new(ContainerStatusRequest {
            container_id: id.to_string(),
            verbose: false,
        }))
        .await
        .map_err(status)?
        .into_inner();
    Ok(resp)
}

/// Prepare the image and return a replacement reference when needed.
async fn ensure_image(i: &mut IClient, image: &str, pin: bool) -> Result<Option<String>, String> {
    let st = i
        .image_status(Request::new(ImageStatusRequest {
            image: Some(ImageSpec {
                image: image.to_string(),
                ..Default::default()
            }),
            verbose: false,
        }))
        .await
        .map_err(status)?
        .into_inner();
    if let Some(found) = st.image {
        return Ok(pin.then_some(found.id));
    }
    // Docker parity: a hex prefix matches a locally-pulled image by its
    // config-digest IMAGE ID — never treat it as a registry name.
    if is_image_id_prefix(image) {
        return match resolve_local_id(i, image, pin).await {
            Ok(Some(resolved)) => {
                eprintln!("Resolved '{}' to local image {}", image, resolved);
                Ok(Some(resolved))
            }
            Ok(None) => Err(format!(
                "No image matching ID prefix '{}' found locally (try `nautilus pull` first)",
                image
            )),
            Err(e) => Err(e),
        };
    }
    eprintln!("Unable to find image '{}' locally; pulling", image);
    pull_image(i, image).await.map(|id| pin.then_some(id))
}

/// True when `s` looks like a truncated content digest: 4+ hex chars.
fn is_image_id_prefix(s: &str) -> bool {
    s.len() >= 4 && s.chars().all(|c| c.is_ascii_hexdigit())
}

/// Find the unique local image whose config-digest ID starts with `prefix`.
/// Ambiguous or missing matches produce docker-style errors.
async fn resolve_local_id(
    i: &mut IClient,
    prefix: &str,
    pin: bool,
) -> Result<Option<String>, String> {
    let resp = i
        .list_images(Request::new(ListImagesRequest::default()))
        .await
        .map_err(status)?
        .into_inner();
    let mut hits: Vec<String> = Vec::new();
    for img in &resp.images {
        let id = img.nautilus_image_id.trim_start_matches("sha256:");
        if id.starts_with(prefix) {
            hits.push(if pin {
                img.id.clone()
            } else {
                img.repo_tags
                    .first()
                    .cloned()
                    .unwrap_or_else(|| img.id.clone())
            });
        }
    }
    match hits.len() {
        0 => Ok(None),
        1 => Ok(hits.pop()),
        n => Err(format!(
            "Ambiguous image ID prefix '{}' matches {} images: {}",
            prefix,
            n,
            hits.join(", ")
        )),
    }
}

async fn pull_image(i: &mut IClient, image: &str) -> Result<String, String> {
    let resp = i
        .pull_image(Request::new(PullImageRequest {
            image: Some(ImageSpec {
                image: image.to_string(),
                ..Default::default()
            }),
            auth: None,
            sandbox_config: None,
        }))
        .await
        .map_err(status)?
        .into_inner();
    Ok(resp.image_ref)
}

// ------------------------------------------------------------------- core --

#[allow(clippy::too_many_arguments)]
async fn cmd_run(
    r: &mut RClient,
    i: &mut IClient,
    name: Option<String>,
    env: Vec<String>,
    label: Vec<String>,
    publish: Vec<String>,
    memory: Option<String>,
    cpus: Option<f64>,
    cpuset_cpus: Option<String>,
    runtime: String,
    entrypoint: Option<String>,
    workdir: Option<String>,
    mounts: Vec<nautilus::proto::runtime::v1::Mount>,
    agent: bool,
    detach: bool,
    attach: attach::Options,
    rm: bool,
    image: String,
    command: Vec<String>,
) -> Result<u8, String> {
    let is_vm = runtime == "vm";
    let is_wasi = matches!(runtime.as_str(), "wasm" | "wasi");
    attach.validate(&runtime)?;
    if agent
        && (!matches!(runtime.as_str(), "" | "runc" | "vm")
            || !publish.is_empty()
            || cpus.is_some()
            || memory.is_some()
            || cpuset_cpus.is_some())
    {
        return Err(
            "agent sessions require native OCI or VM without published ports or resource overrides"
                .into(),
        );
    }
    let auto_remove = detach && (rm || agent);
    if is_vm && !publish.is_empty() {
        return Err("the VM runtime does not support --publish".into());
    }
    if is_vm || auto_remove {
        let capabilities = r
            .status(StatusRequest {
                verbose: auto_remove,
            })
            .await
            .map_err(status)?
            .into_inner();
        if agent
            && capabilities
                .info
                .get(nautilus::cri::AGENT_ANNOTATION)
                .map(String::as_str)
                != Some("true")
        {
            return Err("agent sessions are unavailable on this daemon".into());
        }
        if is_vm
            && !capabilities
                .runtime_handlers
                .iter()
                .any(|handler| handler.name == "vm")
        {
            return Err(
                "VM runtime is unavailable. Enable and configure the VM handler on the daemon node"
                    .into(),
            );
        }
        if auto_remove
            && capabilities
                .info
                .get(nautilus::cri::AUTO_REMOVE_ANNOTATION)
                .map(String::as_str)
                != Some("true")
        {
            return Err("The daemon does not support detached automatic removal. Upgrade nautilusd or omit --rm".into());
        }
    }
    let env = kv_pairs(env, "env")?;
    let mut labels = kv_pairs(label, "label")?;

    // Docker-style port publishing rides as a normal label so it survives in
    // CRI status output and daemon-side state alike.
    if !publish.is_empty() {
        let maps = publish
            .iter()
            .map(|spec| {
                nautilus::network::publish::PortMapping::parse(spec).map_err(|e| e.to_string())
            })
            .collect::<Result<Vec<_>, String>>()?;
        labels.push((
            nautilus::network::publish::PUBLISH_LABEL.to_string(),
            nautilus::network::publish::PortMapping::encode_all(&maps),
        ));
    }

    let cname = match name {
        Some(n) => n,
        None => format!("ctl-{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
    };
    // Name-uniqueness check client-side (names are metadata only server-side).
    {
        let resp = r
            .list_containers(Request::new(ListContainersRequest::default()))
            .await
            .map_err(status)?;
        if resp
            .into_inner()
            .containers
            .iter()
            .any(|c| c.metadata.as_ref().map(|m| m.name.as_str()) == Some(cname.as_str()))
        {
            return Err(format!(
                "Conflict: container name \"{}\" already in use",
                cname
            ));
        }
    }

    let memory_limit = memory.as_deref().map(parse_memory).transpose()?;

    if memory_limit.is_some_and(|limit| limit <= 0) {
        return Err("memory limit must be positive".into());
    }
    if cpus.is_some_and(|count| {
        !count.is_finite() || count < 0.00001 || count >= i64::MAX as f64 / 100_000.0
    }) {
        return Err("CPU limit must be a positive number of cores".into());
    }
    if is_vm && cpuset_cpus.as_deref().is_some_and(|cpus| !cpus.is_empty()) {
        return Err("the VM runtime does not support --cpuset-cpus".into());
    }
    let resources = LinuxContainerResources {
        cpu_period: if cpus.is_some() { 100_000 } else { 0 },
        cpu_quota: cpus.map(|c| (c * 100_000f64) as i64).unwrap_or(0),
        memory_limit_in_bytes: memory_limit.unwrap_or(0),
        cpuset_cpus: cpuset_cpus.unwrap_or_default(),
        ..Default::default()
    };
    // OCI workloads and packaged WASI modules share the image cache.
    let mut image = image;
    let is_local_module = is_wasi
        && (image.starts_with("file://")
            || image.starts_with('/')
            || std::path::Path::new(&image).is_file());
    if !agent
        && !is_local_module
        && matches!(runtime.as_str(), "" | "runc" | "vm" | "wasi" | "wasm")
    {
        if let Some(resolved) = ensure_image(i, &image, is_wasi).await? {
            image = resolved;
        }
    }

    let private_pid_namespace = NamespaceOption {
        pid: NamespaceMode::Container as i32,
        ..Default::default()
    };
    let mut auto_remove_annotations: std::collections::HashMap<String, String> = if auto_remove {
        [(
            nautilus::cri::AUTO_REMOVE_ANNOTATION.to_string(),
            "true".to_string(),
        )]
        .into_iter()
        .collect()
    } else {
        Default::default()
    };
    if agent {
        auto_remove_annotations.insert(nautilus::cri::AGENT_ANNOTATION.into(), "true".into());
    }
    // For VM workloads the sandbox receives the CPU and RAM limits at boot.
    let pod = PodSandboxConfig {
        metadata: Some(PodSandboxMetadata {
            name: cname.clone(),
            uid: uuid::Uuid::new_v4().to_string(),
            namespace: "ctl".to_string(),
            attempt: 0,
        }),
        labels: [(CTL_LABEL.to_string(), "true".to_string())]
            .into_iter()
            .collect(),
        annotations: auto_remove_annotations.clone(),
        linux: (is_vm && !agent).then(|| LinuxPodSandboxConfig {
            security_context: Some(LinuxSandboxSecurityContext {
                namespace_options: Some(private_pid_namespace.clone()),
                ..Default::default()
            }),
            resources: Some(resources.clone()),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mut interrupt = if detach {
        None
    } else {
        Some(
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt())
                .map_err(|e| e.to_string())?,
        )
    };
    // Restore the terminal and run the normal stop/remove path when the
    // foreground client also receives a signal from outside the PTY.
    let mut terminate = attach
        .enabled()
        .then(|| tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()))
        .transpose()
        .map_err(|e| e.to_string())?;
    let pod_id = r
        .run_pod_sandbox(Request::new(RunPodSandboxRequest {
            config: Some(pod),
            runtime_handler: runtime,
        }))
        .await
        .map_err(status)?
        .into_inner()
        .pod_sandbox_id;

    let ctr_config = ContainerConfig {
        metadata: Some(ContainerMetadata {
            name: cname.clone(),
            attempt: 0,
        }),
        image: Some(ImageSpec {
            image: image.clone(),
            ..Default::default()
        }),
        command: entrypoint.map(|e| vec![e]).unwrap_or_default(),
        args: command,
        envs: env
            .into_iter()
            .map(|(k, v)| KeyValue {
                key: k,
                value: v.into_bytes(),
            })
            .collect(),
        working_dir: workdir.unwrap_or_default(),
        mounts,
        stdin: attach.stdin,
        stdin_once: attach.stdin,
        tty: attach.tty,
        labels: labels.into_iter().collect(),
        annotations: auto_remove_annotations,
        linux: Some(LinuxContainerConfig {
            resources: Some(resources),
            security_context: (!agent && (is_vm || (!is_wasi && attach.enabled()))).then(|| {
                LinuxContainerSecurityContext {
                    namespace_options: Some(private_pid_namespace),
                    ..Default::default()
                }
            }),
        }),
        ..Default::default()
    };

    let mut created_id = None;
    let mut started = false;
    let workload = async {
        let response: CreateContainerResponse = r
            .create_container(Request::new(CreateContainerRequest {
                pod_sandbox_id: pod_id.clone(),
                config: Some(ctr_config),
                sandbox_config: None,
            }))
            .await
            .map_err(status)?
            .into_inner();
        let id = response.container_id;
        if id.is_empty() {
            return Err("daemon returned an empty container id".into());
        }
        created_id = Some(id.clone());
        let launch = r.start_container(Request::new(StartContainerRequest {
            container_id: id.clone(),
        }));
        let reply = if let Some(interrupt) = interrupt.as_mut() {
            tokio::select! {
                biased;
                code = wait_run_signal(interrupt, &mut terminate) => return Ok(code),
                reply = launch => reply,
            }
        } else {
            launch.await
        };
        reply.map_err(status)?;
        started = true;
        if let Some(interrupt) = interrupt.as_mut() {
            tokio::select! {
                result = async {
                    if attach.enabled() {
                        let response = r.attach(AttachRequest {
                            container_id: id.clone(),
                            stdin: attach.stdin,
                            stdout: true,
                            stderr: !attach.tty,
                            tty: attach.tty,
                        }).await.map_err(status)?.into_inner();
                        let code = attach::stream(&response.url, attach).await?;
                        if rm && is_vm {
                            // Observe the guest exit before conditional removal.
                            container_status(r, &id).await?;
                        }
                        Ok(code)
                    } else {
                        follow_workload(r, &id, !is_local_module, !is_vm && !is_wasi).await
                    }
                } => result,
                code = wait_run_signal(interrupt, &mut terminate) => {
                    r.stop_container(Request::new(StopContainerRequest {
                        container_id: id.clone(),
                        timeout: if is_wasi { 0 } else { 10 },
                    })).await.map_err(status)?;
                    Ok(code)
                }
            }
        } else {
            println!("{id}");
            Ok(0)
        }
    }
    .await;
    if !started || (rm && !detach) {
        let condition = if started && workload.is_ok() {
            Some("exited")
        } else {
            None
        };
        let cleanup = if is_wasi && attach.enabled() && condition == Some("exited") {
            // The Attach result can arrive before the managed exit is stored.
            // Retry the conditional removal so a live instance is never stopped here.
            let cleanup = async {
                loop {
                    if remove_implicit_workload(r, created_id.as_deref(), &pod_id, condition)
                        .await?
                    {
                        return Ok(true);
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                }
            };
            tokio::time::timeout(std::time::Duration::from_secs(5), cleanup)
                .await
                .unwrap_or_else(|_| {
                    Err(format!("timed out waiting to remove WASI sandbox {pod_id}"))
                })
        } else {
            remove_implicit_workload(r, created_id.as_deref(), &pod_id, condition).await
        };
        return match (workload, cleanup) {
            (Err(error), Err(cleanup)) => Err(format!(
                "{error}; cleanup of sandbox {pod_id} failed: {cleanup}"
            )),
            (result, Ok(_)) => result,
            (Ok(_), Err(error)) => Err(error),
        };
    }
    workload
}

async fn wait_run_signal(
    interrupt: &mut tokio::signal::unix::Signal,
    terminate: &mut Option<tokio::signal::unix::Signal>,
) -> u8 {
    tokio::select! {
        _ = interrupt.recv() => 130,
        _ = async { terminate.as_mut().unwrap().recv().await }, if terminate.is_some() => 143,
    }
}

async fn follow_workload(
    r: &mut RClient,
    id: &str,
    cri_log: bool,
    wait_for_native_log: bool,
) -> Result<u8, String> {
    let mut offset = 0;
    let mut pending = Vec::new();
    let mut saw_exit = false;
    loop {
        let snapshot = container_status(r, id)
            .await?
            .status
            .ok_or_else(|| "daemon returned no container status".to_string())?;
        if !snapshot.log_path.is_empty() {
            let data = read_log(&snapshot.log_path, offset).await?;
            offset += data.len() as u64;
            if cri_log {
                pending.extend(data);
                let consumed = pending
                    .iter()
                    .rposition(|byte| *byte == b'\n')
                    .map_or(0, |i| i + 1);
                for line in pending[..consumed].split_inclusive(|byte| *byte == b'\n') {
                    write_cri_log_line(line);
                }
                pending.drain(..consumed);
            } else {
                write_stdout(&data);
            }
        }
        if snapshot.state == ContainerState::ContainerUnknown as i32 {
            return Err(format!("workload {id} is no longer reachable"));
        }
        if snapshot.state == ContainerState::ContainerExited as i32 {
            if saw_exit || !wait_for_native_log {
                write_stdout(&pending);
                return Ok(u8::try_from(snapshot.exit_code).unwrap_or(125));
            }
            // The native backend's output pipes drain on separate threads.
            saw_exit = true;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
}

fn write_cri_log_line(line: &[u8]) {
    let mut fields = line.splitn(4, |&byte| byte == b' ');
    let timestamp = fields.next();
    let (Some(stream @ (b"stdout" | b"stderr")), Some(tag @ (b"F" | b"P")), Some(message)) =
        (fields.next(), fields.next(), fields.next())
    else {
        write_stdout(line);
        return;
    };
    if !timestamp.is_some_and(|t| t.ends_with(b"Z") && t.contains(&b'T')) {
        write_stdout(line);
        return;
    }
    let message = if tag == b"P" {
        message.strip_suffix(b"\n").unwrap_or(message)
    } else {
        message
    };
    if stream == b"stderr" {
        use std::io::Write;
        let mut err = std::io::stderr().lock();
        let _ = err.write_all(message);
        let _ = err.flush();
    } else {
        write_stdout(message);
    }
}

async fn cmd_ps(r: &mut RClient, all: bool, last: usize) -> Result<(), String> {
    let resp = r
        .list_containers(Request::new(ListContainersRequest::default()))
        .await
        .map_err(status)?
        .into_inner();

    let ports_of = |labels: &std::collections::HashMap<String, String>| -> String {
        labels
            .get(nautilus::network::publish::PUBLISH_LABEL)
            .map(|spec| {
                nautilus::network::publish::PortMapping::parse_list(spec)
                    .iter()
                    .map(|m| m.display())
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };

    // Collect first so -n can show the most recently created N.
    let mut rows: Vec<(String, String, String, String, String, i64)> = Vec::new();
    for c in &resp.containers {
        if !all && c.state != ContainerState::ContainerRunning as i32 {
            continue;
        }
        let name = c
            .metadata
            .as_ref()
            .map(|m| m.name.clone())
            .unwrap_or_default();
        let status_txt = if c.state == ContainerState::ContainerExited as i32 {
            let code = container_status(r, &c.id)
                .await
                .ok()
                .and_then(|s| s.status)
                .map(|s| s.exit_code);
            match code {
                Some(cd) => format!("Exited ({})", cd),
                None => "Exited".to_string(),
            }
        } else {
            state_string(c.state).to_string()
        };
        rows.push((
            short(&c.id),
            truncate(&c.image_ref, 29),
            status_txt,
            ports_of(&c.labels),
            truncate(&name, 19),
            c.created_at,
        ));
    }
    if last > 0 && rows.len() > last {
        rows.sort_by(|a, b| b.5.cmp(&a.5));
        rows.truncate(last);
    }

    println!(
        "{:<14} {:<30} {:<16} {:<26} NAMES",
        "CONTAINER ID", "IMAGE", "STATUS", "PORTS"
    );
    for row in rows {
        println!(
            "{:<14} {:<30} {:<16} {:<26} {}",
            row.0, row.1, row.2, row.3, row.4
        );
    }
    Ok(())
}

async fn cmd_images(i: &mut IClient, repo: Option<String>) -> Result<(), String> {
    let resp = i
        .list_images(Request::new(ListImagesRequest { filter: None }))
        .await
        .map_err(status)?
        .into_inner();

    // docker layout: REPOSITORY TAG IMAGE ID CREATED SIZE
    println!(
        "{:<32} {:<12} {:<20} {:<16} SIZE",
        "REPOSITORY", "TAG", "IMAGE ID", "CREATED"
    );
    let mut shown = 0usize;
    for img in &resp.images {
        let tag_full = img
            .repo_tags
            .first()
            .cloned()
            .unwrap_or_else(|| "<none>:<none>".into());
        let (img_repo, img_tag) = match tag_full.rsplit_once(':') {
            Some((r, t)) if !t.contains('/') => (r.to_string(), t.to_string()),
            _ => (tag_full.clone(), "<none>".to_string()),
        };
        if let Some(pat) = &repo {
            if !img_repo.contains(pat.as_str()) && !img_tag.contains(pat.as_str()) {
                continue;
            }
        }
        let image_id = {
            let raw = if img.nautilus_image_id.is_empty() {
                &img.id
            } else {
                &img.nautilus_image_id
            };
            let hex = raw.trim_start_matches("sha256:");
            String::from_utf8_lossy(&hex.as_bytes()[..hex.len().min(12)]).to_string()
        };
        let created_nanos = if img.nautilus_created_at > 0 {
            img.nautilus_created_at * 1_000_000_000
        } else {
            0
        };
        println!(
            "{:<32} {:<12} {:<20} {:<16} {}",
            truncate(&img_repo, 31),
            truncate(&img_tag, 11),
            image_id,
            if created_nanos > 0 {
                ago(created_nanos)
            } else {
                "?".to_string()
            },
            human_size(img.size)
        );
        shown += 1;
    }
    let _ = shown;
    Ok(())
}

async fn cmd_pull(i: &mut IClient, image: String) -> Result<(), String> {
    eprintln!("Pulling {} ...", image);
    let reference = pull_image(i, &image).await?;
    eprintln!("Done.");
    println!("{}", reference);
    Ok(())
}

async fn cmd_rmi(i: &mut IClient, image: String) -> Result<(), String> {
    i.remove_image(Request::new(RemoveImageRequest {
        image: Some(ImageSpec {
            image: image.clone(),
            ..Default::default()
        }),
    }))
    .await
    .map_err(status)?;
    println!("Removed: {}", image);
    Ok(())
}

enum Action {
    Start,
    Stop,
    Restart,
    Kill,
}

async fn cmd_lifecycle(
    r: &mut RClient,
    targets: Vec<String>,
    action: Action,
) -> Result<(), String> {
    if targets.is_empty() {
        return Err("requires at least 1 container".into());
    }
    for t in &targets {
        let c = resolve_container(r, t).await?;
        let res: Result<(), Status> = match action {
            Action::Start => r
                .start_container(Request::new(StartContainerRequest {
                    container_id: c.id.clone(),
                }))
                .await
                .map(|_| ()),
            Action::Stop | Action::Kill => r
                .stop_container(Request::new(StopContainerRequest {
                    container_id: c.id.clone(),
                    timeout: 0,
                }))
                .await
                .map(|_| ()),
            Action::Restart => {
                let stop_res = r
                    .stop_container(Request::new(StopContainerRequest {
                        container_id: c.id.clone(),
                        timeout: 0,
                    }))
                    .await;
                if let Err(e) = stop_res {
                    eprintln!("Error stopping {}: {}", t, status(e));
                    continue;
                }
                r.start_container(Request::new(StartContainerRequest {
                    container_id: c.id.clone(),
                }))
                .await
                .map(|_| ())
            }
        };
        match res {
            Ok(_) => println!("{}", c.id),
            Err(e) => eprintln!("Error response from daemon for {}: {}", t, status(e)),
        }
    }
    Ok(())
}

async fn remove_implicit_workload(
    r: &mut RClient,
    id: Option<&str>,
    pod_id: &str,
    condition: Option<&'static str>,
) -> Result<bool, String> {
    if let Some(id) = id {
        let mut request = Request::new(RemoveContainerRequest {
            container_id: id.to_string(),
        });
        if let Some(value) = condition {
            request.metadata_mut().insert(
                "nautilus-remove-if",
                tonic::metadata::MetadataValue::from_static(value),
            );
        }
        match r.remove_container(request).await {
            Err(error) if error.code() == tonic::Code::NotFound => {}
            Err(error)
                if condition == Some("exited")
                    && error.code() == tonic::Code::FailedPrecondition =>
            {
                return Ok(false)
            }
            result => {
                result.map_err(status)?;
            }
        }
    }
    if pod_id.is_empty() {
        return Ok(true);
    }
    let request = PodSandboxStatusRequest {
        pod_sandbox_id: pod_id.to_string(),
        ..Default::default()
    };
    let pod = match r.pod_sandbox_status(Request::new(request)).await {
        Ok(response) => response.into_inner().status,
        Err(error) if error.code() == tonic::Code::NotFound => return Ok(true),
        Err(error) => return Err(status(error)),
    };
    let Some(pod) = pod else {
        return Err(format!("missing status for sandbox {pod_id}"));
    };
    if pod.metadata.as_ref().is_none_or(|m| m.namespace != "ctl")
        || pod.labels.get(CTL_LABEL).map(String::as_str) != Some("true")
    {
        return Ok(true);
    }
    let remaining = r
        .list_containers(Request::new(ListContainersRequest {
            filter: Some(ContainerFilter {
                pod_sandbox_id: pod_id.to_string(),
                ..Default::default()
            }),
        }))
        .await
        .map_err(status)?
        .into_inner()
        .containers;
    if !remaining.is_empty() {
        return Ok(true);
    }
    // The daemon repeats the ownership and emptiness checks under its create/remove lock.
    let mut request = Request::new(RemovePodSandboxRequest {
        pod_sandbox_id: pod_id.to_string(),
    });
    request
        .metadata_mut()
        .insert("nautilus-if-implicit-empty", "true".parse().unwrap());
    r.remove_pod_sandbox(request).await.map_err(status)?;
    Ok(true)
}

async fn cmd_rm(r: &mut RClient, targets: Vec<String>, force: bool) -> Result<(), String> {
    if targets.is_empty() {
        return Err("requires at least 1 container".into());
    }
    for t in &targets {
        let c = resolve_container(r, t).await?;
        if c.state == ContainerState::ContainerRunning as i32 && !force {
            return Err(format!(
                "cannot remove container {}: container is running; use -f",
                short(&c.id)
            ));
        }
        let condition = if force { None } else { Some("not-running") };
        remove_implicit_workload(r, Some(&c.id), &c.pod_sandbox_id, condition).await?;
        println!("{}", c.id);
    }
    Ok(())
}

async fn cmd_prune(r: &mut RClient) -> Result<(), String> {
    let resp = r
        .list_containers(Request::new(ListContainersRequest::default()))
        .await
        .map_err(status)?
        .into_inner();
    let exited: Vec<_> = resp
        .containers
        .iter()
        .filter(|c| c.state == ContainerState::ContainerExited as i32)
        .collect();
    let mut removed = 0;
    for c in &exited {
        if remove_implicit_workload(r, Some(&c.id), &c.pod_sandbox_id, Some("exited")).await? {
            println!("{}", c.id);
            removed += 1;
        }
    }
    eprintln!("Total reclaimed containers: {removed}");
    Ok(())
}

async fn read_log(path: &str, offset: u64) -> Result<Vec<u8>, String> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut f = match tokio::fs::File::open(path).await {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read log {path}: {e}")),
    };
    let len = f.metadata().await.map_err(|e| e.to_string())?.len();
    if len <= offset {
        return Ok(Vec::new());
    }
    f.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(|e| e.to_string())?;
    let mut buf = Vec::new();
    f.read_to_end(&mut buf).await.map_err(|e| e.to_string())?;
    Ok(buf)
}

async fn log_path_of(r: &mut RClient, id: &str) -> Result<String, String> {
    let lp = container_status(r, id)
        .await?
        .status
        .map(|s| s.log_path)
        .unwrap_or_default();
    if lp.is_empty() {
        Err("log path unknown for this container".to_string())
    } else {
        Ok(lp)
    }
}

async fn cmd_logs(
    r: &mut RClient,
    target: String,
    follow: bool,
    tail: usize,
) -> Result<(), String> {
    let c = resolve_container(r, &target).await?;
    let path = log_path_of(r, &c.id).await?;
    let cri_log = c.image_id.starts_with("sha256:");

    if !follow {
        let data = read_log(&path, 0).await?;
        let lines: Vec<&[u8]> = data.split_inclusive(|byte| *byte == b'\n').collect();
        let start = if tail > 0 {
            lines.len().saturating_sub(tail)
        } else {
            0
        };
        for line in &lines[start..] {
            if cri_log {
                write_cri_log_line(line);
            } else {
                println!("{}", String::from_utf8_lossy(line).trim_end_matches('\n'));
            }
        }
        return Ok(());
    }

    // Follow: incremental reads until the container exits and output drains.
    let mut offset: u64 = if tail > 0 {
        let data = read_log(&path, 0).await?;
        let lines: Vec<&[u8]> = data.split_inclusive(|byte| *byte == b'\n').collect();
        let start = lines.len().saturating_sub(tail);
        let skip: u64 = lines[..start].iter().map(|l| l.len() as u64).sum();
        skip.min(data.len() as u64)
    } else {
        0
    };
    let mut pending = Vec::new();
    loop {
        let data = read_log(&path, offset).await?;
        offset += data.len() as u64;
        if !cri_log {
            write_stdout(&data);
        } else if !data.is_empty() {
            pending.extend(data);
            let consumed = pending
                .iter()
                .rposition(|byte| *byte == b'\n')
                .map_or(0, |i| i + 1);
            for line in pending[..consumed].split_inclusive(|byte| *byte == b'\n') {
                write_cri_log_line(line);
            }
            pending.drain(..consumed);
        }
        let exited = container_status(r, &c.id)
            .await
            .ok()
            .and_then(|s| s.status)
            .map(|s| s.state == ContainerState::ContainerExited as i32)
            .unwrap_or(true);
        if exited {
            let rest = read_log(&path, offset).await?;
            if cri_log {
                pending.extend(rest);
                for line in pending.split_inclusive(|byte| *byte == b'\n') {
                    write_cri_log_line(line);
                }
            } else if !rest.is_empty() {
                write_stdout(&rest);
            }
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }
    Ok(())
}

fn write_stdout(bytes: &[u8]) {
    use std::io::Write;
    let mut out = std::io::stdout();
    let _ = out.write_all(bytes);
    let _ = out.flush();
}

async fn cmd_exec(r: &mut RClient, target: String, command: Vec<String>) -> Result<u8, String> {
    if command.is_empty() {
        return Err("exec requires a command".into());
    }
    // Listing refreshes every live VM. Probe just the target for a full ID,
    // but preserve names that happen to look like UUIDs. Never retry ExecSync.
    let exact = if uuid::Uuid::try_parse(&target).is_ok() {
        match r
            .container_status(Request::new(ContainerStatusRequest {
                container_id: target.clone(),
                verbose: false,
            }))
            .await
        {
            Ok(reply) => reply.into_inner().status.is_some_and(|s| s.id == target),
            Err(e) if e.code() == tonic::Code::NotFound => false,
            Err(e) => return Err(status(e)),
        }
    } else {
        false
    };
    let container_id = if exact {
        target
    } else {
        resolve_container(r, &target).await?.id
    };
    let resp = r
        .exec_sync(Request::new(ExecSyncRequest {
            container_id,
            cmd: command,
            timeout: 0,
        }))
        .await
        .map_err(status)?
        .into_inner();
    write_stdout(&resp.stdout);
    {
        use std::io::Write;
        let mut err = std::io::stderr();
        let _ = err.write_all(&resp.stderr);
        let _ = err.flush();
    }
    if resp.exit_code < 0 {
        Ok(125)
    } else {
        Ok(resp.exit_code as u8)
    }
}

async fn cmd_inspect(r: &mut RClient, target: String) -> Result<(), String> {
    use nautilus::proto::runtime::v1::{PodSandboxState, PodSandboxStatusRequest};
    let c = resolve_container(r, &target).await?;
    let st = container_status(r, &c.id).await?;
    let s = st
        .status
        .ok_or_else(|| format!("No such object: {}", target))?;

    let pod = if c.pod_sandbox_id.is_empty() {
        None
    } else {
        r.pod_sandbox_status(Request::new(PodSandboxStatusRequest {
            pod_sandbox_id: c.pod_sandbox_id.clone(),
            verbose: false,
        }))
        .await
        .ok()
        .and_then(|p| p.into_inner().status)
    };

    let doc = serde_json::json!({
        "Id": s.id,
        "Name": s.metadata.as_ref().map(|m| m.name.clone()).unwrap_or_default(),
        "Image": s.image.as_ref().map(|i| i.image.clone()).unwrap_or_default(),
        "ImageRef": s.image_ref,
        "State": state_string(s.state),
        "ExitCode": s.exit_code,
        "CreatedAt": s.created_at,
        "StartedAt": s.started_at,
        "FinishedAt": s.finished_at,
        "LogPath": s.log_path,
        "Labels": s.labels,
        "Annotations": s.annotations,
        "Publish": s
            .labels
            .get(nautilus::network::publish::PUBLISH_LABEL)
            .map(|spec| {
                nautilus::network::publish::PortMapping::parse_list(spec)
                    .iter()
                    .map(|m| m.display())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default(),
        "Sandbox": pod.map(|p| serde_json::json!({
            "Id": c.pod_sandbox_id,
            "State": p.state,
            "Ready": p.state == PodSandboxState::SandboxReady as i32,
            "Ip": p.network.as_ref().map(|n| n.ip.clone()).unwrap_or_default(),
            "RuntimeHandler": p.runtime_handler,
        })),
    });
    println!(
        "{}",
        serde_json::to_string_pretty(&doc).map_err(|e| e.to_string())?
    );
    Ok(())
}

async fn cmd_stats(r: &mut RClient, target: Option<String>) -> Result<(), String> {
    println!(
        "{:<14} {:<24} {:>12} {:>10}",
        "CONTAINER ID", "NAME", "MEM USAGE", "CPU %"
    );
    let render = |id: &str, name: &str, mem: u64, cpu_ns: u64| {
        println!(
            "{:<14} {:<24} {:>12} {:>9.2}%",
            short(id),
            truncate(name, 23),
            human_size(mem),
            cpu_ns as f64 / 1e9 * 100.0
        );
    };
    match target {
        Some(t) => {
            let c = resolve_container(r, &t).await?;
            let resp = r
                .container_stats(Request::new(ContainerStatsRequest {
                    container_id: c.id.clone(),
                }))
                .await
                .map_err(status)?
                .into_inner();
            if let Some(s) = resp.stats {
                let mem = s
                    .memory
                    .as_ref()
                    .and_then(|m| m.working_set_bytes)
                    .map(|v| v.value)
                    .unwrap_or(0);
                let cpu = s
                    .cpu
                    .as_ref()
                    .and_then(|c| c.usage_core_nano_seconds)
                    .map(|v| v.value)
                    .unwrap_or(0);
                let name = s
                    .attributes
                    .as_ref()
                    .and_then(|a| a.metadata.clone())
                    .map(|m| m.name)
                    .unwrap_or_default();
                render(&c.id, &name, mem, cpu);
            }
        }
        None => {
            let resp = r
                .list_container_stats(Request::new(ListContainerStatsRequest::default()))
                .await
                .map_err(status)?
                .into_inner();
            for s in resp.stats {
                let mem = s
                    .memory
                    .as_ref()
                    .and_then(|m| m.working_set_bytes)
                    .map(|v| v.value)
                    .unwrap_or(0);
                let cpu = s
                    .cpu
                    .as_ref()
                    .and_then(|c| c.usage_core_nano_seconds)
                    .map(|v| v.value)
                    .unwrap_or(0);
                let (id, name) = s
                    .attributes
                    .as_ref()
                    .map(|a| {
                        (
                            a.id.clone(),
                            a.metadata
                                .as_ref()
                                .map(|m| m.name.clone())
                                .unwrap_or_default(),
                        )
                    })
                    .unwrap_or_default();
                render(&id, &name, mem, cpu);
            }
        }
    }
    Ok(())
}

async fn cmd_info(r: &mut RClient, i: &mut IClient) -> Result<(), String> {
    let st = r
        .status(Request::new(StatusRequest::default()))
        .await
        .map_err(status)?
        .into_inner();
    if let Some(rs) = st.status {
        for c in rs.conditions {
            println!(
                "{}: {}",
                c.r#type,
                if c.status { "Ready" } else { "NotReady" }
            );
        }
        let handlers: Vec<String> = st.runtime_handlers.iter().map(|h| h.name.clone()).collect();
        println!("Handlers: {}", handlers.join(", "));
    }
    let fs = i
        .image_fs_info(Request::new(ImageFsInfoRequest::default()))
        .await
        .map_err(status)?
        .into_inner();
    for (kind, filesystems) in [
        ("ImageFS", fs.image_filesystems),
        ("ContainerFS", fs.container_filesystems),
    ] {
        for f in filesystems {
            let mp = f.fs_id.map(|id| id.mountpoint).unwrap_or_default();
            let bytes = f
                .used_bytes
                .map(|v| human_size(v.value))
                .unwrap_or_else(|| "unknown".into());
            let inodes = f
                .inodes_used
                .map(|v| v.value.to_string())
                .unwrap_or_else(|| "unknown".into());
            println!("{kind} mountpoint: {mp}");
            println!("{kind} used: {bytes}");
            println!("{kind} inodes: {inodes}");
        }
    }
    Ok(())
}

async fn cmd_version(r: &mut RClient) -> Result<(), String> {
    let v = r
        .version(Request::new(VersionRequest::default()))
        .await
        .map_err(status)?
        .into_inner();
    println!("Client version:   {}", nautilus::VERSION);
    println!("Runtime name:     {}", v.runtime_name);
    println!("Runtime version:  {}", v.runtime_version);
    println!("API version:      {}", v.runtime_api_version);
    Ok(())
}
