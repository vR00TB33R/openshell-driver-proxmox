use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::{Parser, Subcommand};
use miette::{IntoDiagnostic, Result, miette};
use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use tokio::sync::watch;
use tracing::info;

use openshell_driver_proxmox::capabilities::VERSION;
use openshell_driver_proxmox::config::{DEFAULT_CONFIG_PATH, DriverConfig, GuestKind};
use openshell_driver_proxmox::driver::{Components, ProxmoxDriver};
use openshell_driver_proxmox::exec::{Runner, SystemRunner};
use openshell_driver_proxmox::grpc::ComputeDriverService;
use openshell_driver_proxmox::image::store::ImageStore;
use openshell_driver_proxmox::ownership::VmidAllocator;
use openshell_driver_proxmox::pve::Pve;
use openshell_driver_proxmox::pve::node::NodePve;
use openshell_driver_proxmox::socket::{self, PeerCheckedIncoming, SocketCleanup};
use openshell_driver_proxmox::staging::Owners;
use openshell_driver_proxmox::supervisor::Supervisors;
use openshell_driver_proxmox::vm::boot::HostBoot;
use openshell_driver_proxmox::{doctor, identity, runtime, setup};

#[derive(Parser)]
#[command(name = "openshell-driver-proxmox", version = VERSION)]
#[command(about = "OpenShell compute driver for Proxmox VE")]
struct Cli {
    /// Driver configuration file.
    #[arg(long, env = "OPENSHELL_PROXMOX_CONFIG", default_value = DEFAULT_CONFIG_PATH, global = true)]
    config: PathBuf,

    #[arg(
        long,
        env = "OPENSHELL_LOG_LEVEL",
        default_value = "info",
        global = true
    )]
    log_level: String,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve the compute-driver API to the gateway.
    Serve {
        /// Unix socket the gateway connects to.
        #[arg(long, env = "OPENSHELL_COMPUTE_DRIVER_SOCKET", default_value = socket::DEFAULT_SOCKET_PATH)]
        socket: PathBuf,
    },
    /// Validate the configuration file and exit.
    CheckConfig,
    /// Prepare this node: supervisor user, vsock module, read-only Proxmox
    /// token and the pinned OpenShell runtime. Safe to rerun.
    Setup {
        /// Guest init to install with the runtime.
        #[arg(long, default_value = runtime::PACKAGED_INIT)]
        init: PathBuf,
        /// Also enable Landlock in the boot loader. LXC sandboxes need it;
        /// it takes effect after a reboot.
        #[arg(long)]
        enable_landlock: bool,
    },
    /// Check everything the driver needs on this node.
    Doctor,
    /// Manage image templates.
    #[command(subcommand)]
    Image(ImageCommand),
}

#[derive(Subcommand)]
enum ImageCommand {
    /// Pull an image and build its template now, so the first sandbox
    /// starts fast.
    Prepare {
        /// Image reference, e.g. `nvcr.io/nvidia/base/ubuntu:24.04`.
        reference: String,
        /// Guest kind to prepare the template for: `vm` or `lxc`.
        #[arg(long, default_value = "vm", value_parser = ["vm", "lxc"])]
        guest: String,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let _tracing = openshell_otel::install_driver_tracing(
        openshell_driver_proxmox::TRACING,
        openshell_otel::DriverTracingConfig {
            endpoint: None,
            protocol: openshell_otel::Protocol::default(),
            ca_file: None,
            cert_file: None,
            key_file: None,
            gateway_name: None,
            service_version: VERSION,
            log_level: &cli.log_level,
            // Plain text under systemd/journald, colors on a terminal.
            ansi: openshell_core::color::stdout_ansi(),
        },
    );

    // Setup and doctor work without a valid configuration file.
    let load = || DriverConfig::load(&cli.config).into_diagnostic();
    match cli.command {
        Command::Doctor => doctor(&cli.config).await,
        Command::Setup {
            init,
            enable_landlock,
        } => setup(&cli.config, init, enable_landlock).await,
        Command::CheckConfig => {
            load()?;
            println!("{} is valid", cli.config.display());
            Ok(())
        }
        Command::Serve { socket } => serve(load()?, socket).await,
        Command::Image(ImageCommand::Prepare { reference, guest }) => {
            let kind = if guest == "lxc" {
                GuestKind::Lxc
            } else {
                GuestKind::Vm
            };
            prepare_image(load()?, &reference, kind).await
        }
    }
}

/// Setup works from defaults before the configuration file exists.
async fn setup(config_path: &Path, init: PathBuf, enable_landlock: bool) -> Result<()> {
    let config = if config_path.exists() {
        DriverConfig::load(config_path).into_diagnostic()?
    } else {
        println!(
            "{} does not exist; using the defaults",
            config_path.display()
        );
        DriverConfig::default()
    };
    let options = setup::Options {
        init,
        enable_landlock,
    };
    for line in setup::run(&config, &options, &SystemRunner::default())
        .await
        .into_diagnostic()?
    {
        println!("{line}");
    }
    println!("Setup complete. Check the node with: openshell-driver-proxmox doctor");
    Ok(())
}

async fn doctor(config_path: &Path) -> Result<()> {
    let config = match DriverConfig::load(config_path) {
        Ok(config) => {
            println!("[ ok ] config: {}", config_path.display());
            config
        }
        Err(error) => {
            println!("[FAIL] config: {error}");
            return Err(miette!("the configuration is not usable"));
        }
    };
    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease").into_diagnostic()?;
    let host = doctor::Host {
        root: Path::new("/"),
        kernel_release: release.trim().to_string(),
    };
    let mut checks = doctor::local_checks(&config, &host);
    checks.extend(doctor::live_checks(&config, &SystemRunner::default()).await);
    for check in &checks {
        println!("{check}");
    }
    let failed = checks
        .iter()
        .filter(|check| check.level == doctor::Level::Fail)
        .count();
    if failed > 0 {
        return Err(miette!("{failed} check(s) failed"));
    }
    Ok(())
}

async fn prepare_image(config: DriverConfig, reference: &str, kind: GuestKind) -> Result<()> {
    let node = node_name(&config)?;
    let config = Arc::new(config);
    let runner: Arc<dyn Runner> = Arc::new(SystemRunner::default());
    let pve: Arc<dyn Pve> =
        Arc::new(NodePve::new(&config, node.clone(), runner.clone()).into_diagnostic()?);
    let store = ImageStore::new(
        config,
        node,
        pve,
        runner,
        Arc::new(VmidAllocator::default()),
    );
    let template = store.template(reference, kind).await.into_diagnostic()?;
    println!(
        "{reference} ({}) is ready as template {}",
        template.record.digest, template.vmid
    );
    Ok(())
}

/// The real, side-effecting parts of the driver.
fn components(config: &DriverConfig, node: String) -> Result<Components> {
    let passwd = std::fs::read_to_string("/etc/passwd").into_diagnostic()?;
    let supervisor = identity::lookup_user(&passwd, &config.supervisor_user).ok_or_else(|| {
        miette!(
            "supervisor user {:?} does not exist; create it (see packaging/sysusers.conf)",
            config.supervisor_user
        )
    })?;
    let gateway_ca = config
        .gateway_ca_file
        .as_ref()
        .map(|path| {
            std::fs::read(path)
                .map_err(|error| miette!("cannot read gateway CA {}: {error}", path.display()))
        })
        .transpose()?;

    let runner: Arc<dyn Runner> = Arc::new(SystemRunner::default());
    let pve: Arc<dyn Pve> =
        Arc::new(NodePve::new(config, node.clone(), runner.clone()).into_diagnostic()?);
    let vmids = Arc::new(VmidAllocator::default());
    let images = ImageStore::new(
        Arc::new(config.clone()),
        node.clone(),
        pve.clone(),
        runner.clone(),
        vmids.clone(),
    );
    Ok(Components {
        node,
        pve,
        images: Arc::new(images),
        supervisors: Arc::new(Supervisors::new(runner)),
        boot: Arc::new(HostBoot::new(&config.state_dir, &config.runtime_dir)),
        vmids,
        owners: Owners::production(supervisor),
        gateway_ca,
    })
}

fn node_name(config: &DriverConfig) -> Result<String> {
    config.node.clone().map_or_else(nix_hostname, Ok)
}

async fn serve(config: DriverConfig, socket_path: PathBuf) -> Result<()> {
    let node = node_name(&config)?;
    let gateway_uid = config.gateway_uid;
    let parts = components(&config, node)?;
    let driver = ProxmoxDriver::new(config, parts);

    let (stop_polling, shutdown) = watch::channel(false);
    let poller = tokio::spawn({
        let (driver, shutdown) = (driver.clone(), shutdown.clone());
        async move { driver.run_poller(shutdown).await }
    });
    let pruner = tokio::spawn({
        let driver = driver.clone();
        async move { driver.run_image_pruner(shutdown).await }
    });

    let listener = socket::bind(&socket_path, gateway_uid).map_err(|error| miette!(error))?;
    let _cleanup = SocketCleanup(socket_path.clone());
    info!(socket = %socket_path.display(), gateway_uid, "serving Proxmox compute driver");

    // Graceful shutdown waits for open requests; ending the watch streams
    // lets it finish (the gateway reconnects to the next driver process).
    let closing = driver.clone();
    let shutdown = async move {
        shutdown_signal().await;
        closing.close();
    };
    let result = tonic::transport::Server::builder()
        .layer(openshell_otel::compute_driver_rpc_layer())
        .add_service(ComputeDriverServer::new(ComputeDriverService::new(driver)))
        .serve_with_incoming_shutdown(PeerCheckedIncoming::new(listener, gateway_uid), shutdown)
        .await
        .into_diagnostic();

    let _ = stop_polling.send(true);
    let _ = poller.await;
    let _ = pruner.await;
    result
}

/// The node name Proxmox uses for this host: its short hostname.
fn nix_hostname() -> Result<String> {
    let name = std::fs::read_to_string("/etc/hostname").into_diagnostic()?;
    let short = name
        .trim()
        .split('.')
        .next()
        .unwrap_or_default()
        .to_string();
    if short.is_empty() {
        return Err(miette!(
            "cannot determine the node name; set `node` in the config"
        ));
    }
    Ok(short)
}

async fn shutdown_signal() {
    let mut terminate =
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(signal) => signal,
            Err(error) => {
                tracing::warn!(%error, "cannot install SIGTERM handler");
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = terminate.recv() => {}
    }
    info!("shutting down");
}
