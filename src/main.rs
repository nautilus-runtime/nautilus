use clap::{Arg, Command};
use nautilus::core::{Config, StateManager};
use nautilus::network::NetworkManager;
use nautilus::proto::runtime::v1::image_service_server::ImageServiceServer;
use nautilus::proto::runtime::v1::runtime_service_server::RuntimeServiceServer;
use nautilus::{NautilusImageService, NautilusRuntimeService};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use tokio::net::UnixListener;
use tokio::signal;
use tonic::transport::Server;
use tracing::{error, info, warn};
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

const APP_NAME: &str = "nautilusd";

fn main() -> Result<(), Box<dyn std::error::Error>> {
    use nautilus::sandbox::runc_backend::supervisor;
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--oci-supervisor")) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(supervisor::run())?;
        return Ok(());
    }
    supervisor::enable();
    serve()
}

#[tokio::main]
async fn serve() -> Result<(), Box<dyn std::error::Error>> {
    // Parse command line arguments
    let matches = Command::new(APP_NAME)
        .version(nautilus::VERSION)
        .about("High-performance CRI-compatible container runtime")
        .arg(
            Arg::new("config")
                .short('c')
                .long("config")
                .value_name("FILE")
                .help("Configuration file (default: /etc/nautilus/config.toml)"),
        )
        .arg(
            Arg::new("socket")
                .short('s')
                .long("socket")
                .value_name("PATH")
                .help("Override the Unix socket from the configuration"),
        )
        .arg(
            Arg::new("log-level")
                .short('l')
                .long("log-level")
                .value_name("LEVEL")
                .help("Log level (trace, debug, info, warn, error)")
                .default_value("info"),
        )
        .arg(
            Arg::new("check-config")
                .long("check-config")
                .action(clap::ArgAction::SetTrue)
                .conflicts_with_all(["doctor", "dump-config"])
                .help("Validate configuration and print a redacted JSON summary without starting"),
        )
        .arg(
            Arg::new("doctor")
                .long("doctor")
                .action(clap::ArgAction::SetTrue)
                .conflicts_with("dump-config")
                .help(
                    "Validate configuration and inspect local node dependencies without starting",
                ),
        )
        .arg(
            Arg::new("dump-config")
                .long("dump-config")
                .value_name("FILE")
                .help("Write the effective default configuration to FILE and exit"),
        )
        .get_matches();

    // Ops convenience: materialize a full config skeleton for editing.
    if let Some(path) = matches.get_one::<String>("dump-config") {
        let cfg = nautilus::Config::default();
        nautilus::Config::to_file(&cfg, path)?;
        eprintln!("Default configuration written to {path}");
        return Ok(());
    }

    let explicit_path = matches.get_one::<String>("config");
    let config_path = explicit_path
        .map(String::as_str)
        .unwrap_or("/etc/nautilus/config.toml");
    let mut loaded = Config::from_file(config_path);
    let fallback = explicit_path.is_none()
        && matches!(&loaded,Err(nautilus::Error::Io(e)) if e.kind()==std::io::ErrorKind::NotFound);
    if fallback {
        loaded = Ok(Config::default());
    }
    let doctor = matches.get_flag("doctor");
    if doctor || matches.get_flag("check-config") {
        let mut report = nautilus::diagnostics::report(
            loaded,
            matches.get_one::<String>("socket").map(String::as_str),
            doctor,
        );
        report["used_defaults"] = fallback.into();
        println!("{report}");
        if report["ok"] != true {
            std::process::exit(1);
        }
        return Ok(());
    }

    // Initialize tracing
    let log_level = matches.get_one::<String>("log-level").unwrap();
    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                // Bare level keeps library-crate targets (`nautilus::*`) visible;
                // a `<bin>=<lvl>` filter would silence every lib event.
                .unwrap_or_else(|_| log_level.clone().into()),
        )
        .with(tracing_subscriber::fmt::layer().with_target(false))
        .init();
    // Library crates using the `log` facade (spdystream-rs) become visible.
    tracing_log::LogTracer::init().ok();

    info!("Starting {} v{}", APP_NAME, nautilus::VERSION);

    let config = loaded.map_err(|e| format!("Failed to load config from {config_path}: {e}"))?;
    info!(
        "Using configuration from {}",
        if fallback {
            "built-in defaults"
        } else {
            config_path
        }
    );

    // Validate configuration
    if let Err(e) = config.validate() {
        error!("Configuration validation failed: {}", e);
        std::process::exit(1);
    }

    // Detached runc creates init and exec processes through a short-lived
    // parent. Adopt them so our per-PID waiters can collect real exit status.
    if config.runtime.runc.driver == "exec" {
        nix::sys::prctl::set_child_subreaper(true)?;
    }

    // Override socket path from command line
    let socket_path = matches
        .get_one::<String>("socket")
        .cloned()
        .unwrap_or_else(|| {
            config
                .cri
                .listen_address
                .trim_start_matches("unix://")
                .to_owned()
        });

    let _metrics = nautilus::metrics::serve(config.metrics.listen).await?;
    let tracing_enabled = nautilus::telemetry::start(config.tracing.as_ref())?;
    // Initialize state manager
    let state_dir = &config.runtime.state_dir;
    fs::create_dir_all(state_dir)?;
    let db_path = state_dir.join("state.db");
    let state_manager = Arc::new(StateManager::new(db_path)?);

    info!("State manager initialized at {:?}", state_dir);

    nautilus::storage::snapshot::recover(&config.storage.container_dir, &state_manager).await?;

    // Finish reconciliation before serving requests that can restart a container.
    if let Err(e) = nautilus::network::publish::sweep_network(&state_manager).await {
        warn!(error = %e, "Skipped startup cleanup of published ports");
    }

    // Initialize services
    let config_arc = Arc::new(config);

    // Runtime managers (pod/container/sandbox) are wired inside
    // NautilusRuntimeService::new, keyed by sandbox registry routing.
    let image_service = NautilusImageService::new(config_arc.clone(), state_manager.clone());
    let runtime_service = NautilusRuntimeService::with_images(
        config_arc.clone(),
        state_manager.clone(),
        image_service.image_manager(),
    );
    runtime_service.recover_workloads().await?;

    // Initialize network manager
    let network_manager = NetworkManager::new(config_arc.clone());
    network_manager.initialize().await.map_err(|e| {
        std::io::Error::other(format!("Failed to initialize network manager: {}", e))
    })?;

    // Initialize image service
    image_service
        .initialize()
        .await
        .map_err(|e| std::io::Error::other(format!("Failed to initialize image service: {}", e)))?;

    runtime_service.recover_agent_timers().await?;
    runtime_service.start_auto_removal().await;

    // Setup socket
    let path = Path::new(&socket_path);
    if path.exists() {
        info!("Removing existing socket file: {}", socket_path);
        fs::remove_file(&socket_path)?;
    } else if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    info!("Binding to socket: {}", socket_path);
    let uds = UnixListener::bind(&socket_path)?;
    // The CRI socket is a root-equivalent interface (it can start privileged
    // containers). Match containerd/CRI-O convention: 0660 root:root —
    // kubelet runs as root; unrelated local users must not reach it.
    fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o660))?;

    let _nri = match config_arc.cri.nri_socket.as_deref() {
        Some(path) => Some(
            state_manager
                .listen_nri(path, runtime_service.clone())
                .await?,
        ),
        None => None,
    };

    let mut sigterm = signal::unix::signal(signal::unix::SignalKind::terminate())?;
    let probe = runtime_service.start_vm_readiness_probe();

    // Start gRPC server
    let server = Server::builder()
        .layer(
            tower::ServiceBuilder::new().option_layer(
                (tracing_enabled || config_arc.metrics.listen.is_some())
                    .then_some(nautilus::metrics::RpcLayer),
            ),
        )
        .add_service(
            nautilus::proto::transfer::workspace_server::WorkspaceServer::new(
                runtime_service.clone(),
            ),
        )
        .add_service(RuntimeServiceServer::new(runtime_service))
        .add_service(
            nautilus::proto::transfer::image_transfer_server::ImageTransferServer::new(
                image_service.clone(),
            ),
        )
        .add_service(ImageServiceServer::new(image_service))
        .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(uds));

    info!("Nautilus CRI server listening on {}", socket_path);

    // Handle shutdown gracefully: SIGINT (interactive Ctrl+C) and SIGTERM
    // (systemd stop / k8s node drain) both take the cleanup path below.
    tokio::select! {
        result = server => {
            if let Err(e) = result {
                error!("Server error: {}", e);
            }
        }
        _ = signal::ctrl_c() => {
            info!("Received SIGINT, shutting down gracefully...");
        }
        _ = sigterm.recv() => {
            info!("Received SIGTERM, shutting down gracefully...");
        }
    }

    if let Some(probe) = probe {
        probe.shutdown().await;
    }
    // Cleanup
    if path.exists() {
        info!("Cleaning up socket file");
        fs::remove_file(&socket_path)?;
    }

    info!("Nautilus shutdown complete");
    Ok(())
}
