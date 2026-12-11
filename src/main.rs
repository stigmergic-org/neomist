#[cfg(target_os = "windows")]
compile_error!("NeoMist only supports macOS and Linux.");

mod app_setup;
mod cache;
mod certs;
mod checkpoints;
mod config;
mod constants;
mod dns;
mod dns_server;
mod ens;
mod following;
mod gas;
mod helios_manager;
mod http_server;
mod ipfs;
mod rpc_proxy;
mod site_error;
mod state;
mod tray;
mod web3;

use std::collections::VecDeque;
use std::env;
use std::net::SocketAddr;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

use alloy::providers::{Provider, ProviderBuilder};
use eyre::{Result, WrapErr};
use reqwest::Url;
use tokio::signal;
use tracing::{error, info, warn};
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::{EnvFilter, Layer, Registry};

use crate::certs::CertManager;
use crate::config::{
    NEOMIST_DATA_DIR_ENV, cache_dir, config_path, data_dir, load_or_create_config,
};
use crate::helios_manager::HeliosRuntime;
use crate::state::AppState;

const HELIOS_RPC_ADDR: &str = "127.0.0.1:8545";
const VERSION_TEXT: &str = concat!(env!("CARGO_PKG_NAME"), " ", env!("CARGO_PKG_VERSION"));

const HELP_TEXT: &str = "NeoMist

Usage:
  neomist
  neomist system <install|uninstall> --yes
  neomist --help
  neomist --version

Commands:
  system            Manage NeoMist DNS, certificates, and CLI integration

Options:
  -h, --help  Print help
  -V, --version  Print version
";

const SYSTEM_HELP_TEXT: &str = "Manage NeoMist system integration

Usage:
  neomist system install --yes
  neomist system uninstall --yes
  neomist system --help

Subcommands:
  install     Install NeoMist certificate trust, DNS resolvers, and CLI link.
  uninstall   Remove DNS resolvers, NeoMist certificate trust, and generated certificate files.
";

const SYSTEM_INSTALL_HELP_TEXT: &str = "Install NeoMist system integration

Usage:
  neomist system install --yes

Does:
  prepares NeoMist certificate files if missing
  installs NeoMist certificate trust when command can do so
  installs DNS resolvers for .eth and .wei
  links /usr/local/bin/neomist

Options:
  --yes       Confirm certificate, DNS, and CLI installation
  -h, --help  Print help
";

const SYSTEM_UNINSTALL_HELP_TEXT: &str = "Uninstall NeoMist system integration

Usage:
  neomist system uninstall --yes

Does:
  removes DNS resolvers
  removes NeoMist certificate trust
  deletes generated certificate files

Options:
  --yes       Confirm uninstall (may require sudo)
  -h, --help  Print help
";

#[derive(Debug)]
enum CliCommand {
    Run,
    ShowHelp(&'static str),
    ShowVersion(&'static str),
    SystemInstall,
    SystemUninstall,
}

enum ConfirmedCommand {
    ShowHelp(&'static str),
    Confirmed,
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    match parse_cli_args(&args)? {
        CliCommand::Run => {}
        CliCommand::ShowHelp(help_text) => {
            println!("{help_text}");
            return Ok(());
        }
        CliCommand::ShowVersion(version_text) => {
            println!("{version_text}");
            return Ok(());
        }
        CliCommand::SystemInstall => return install_system(),
        CliCommand::SystemUninstall => return uninstall(),
    }

    if rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .is_err()
    {
        return Err(eyre::eyre!("Failed to install rustls crypto provider"));
    }

    let env_filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let checkpoint_cache_dir = cache_dir()?;
    let checkpoint_cache_path = checkpoints::checkpoint_cache_path(&checkpoint_cache_dir);
    let checkpoint_history = Arc::new(tokio::sync::RwLock::new(
        checkpoints::load_checkpoint_history(&checkpoint_cache_path, 5),
    ));
    let checkpoint_layer =
        checkpoints::CheckpointLayer::new(checkpoint_history.clone(), 5, checkpoint_cache_path);
    let fmt_layer = tracing_subscriber::fmt::layer().with_filter(env_filter);
    Registry::default()
        .with(fmt_layer)
        .with(checkpoint_layer)
        .init();

    info!("Starting NeoMist...");

    let tray_state = Arc::new(tray::TrayState::new());
    let (gas_tx, gas_rx) = mpsc::channel();
    let init_state = tray_state.clone();
    let init_checkpoint_history = checkpoint_history.clone();

    std::thread::spawn(move || {
        if let Err(err) = init_services(init_state, gas_tx, init_checkpoint_history) {
            error!("Initialization failed: {err:?}");
            std::process::exit(1);
        }
    });

    tray::run_tray(gas_rx, tray_state)
}

fn parse_cli_args(args: &[String]) -> Result<CliCommand> {
    if args.is_empty() {
        return Ok(CliCommand::Run);
    }

    match args[0].as_str() {
        "-h" | "--help" | "help" => {
            if args.len() == 1 {
                Ok(CliCommand::ShowHelp(HELP_TEXT))
            } else {
                Err(eyre::eyre!(
                    "Unexpected argument after help flag: `{}`\nRun `neomist --help` for usage.",
                    args[1]
                ))
            }
        }
        "-V" | "--version" => {
            if args.len() == 1 {
                Ok(CliCommand::ShowVersion(VERSION_TEXT))
            } else {
                Err(eyre::eyre!(
                    "Unexpected argument after version flag: `{}`\nRun `neomist --help` for usage.",
                    args[1]
                ))
            }
        }
        "system" => parse_system_args(&args[1..]),
        unknown => Err(eyre::eyre!(
            "Unknown command or option: `{unknown}`\nRun `neomist --help` for usage."
        )),
    }
}

fn parse_system_args(args: &[String]) -> Result<CliCommand> {
    if args.is_empty() {
        return Err(eyre::eyre!(
            "System command requires subcommand.\nRun `neomist system --help` for usage."
        ));
    }

    match args[0].as_str() {
        "-h" | "--help" | "help" => Ok(CliCommand::ShowHelp(SYSTEM_HELP_TEXT)),
        "install" => match parse_confirmed_subcommand(
            &args[1..],
            SYSTEM_INSTALL_HELP_TEXT,
            "System install requires --yes",
            "system install",
        )? {
            ConfirmedCommand::ShowHelp(help_text) => Ok(CliCommand::ShowHelp(help_text)),
            ConfirmedCommand::Confirmed => Ok(CliCommand::SystemInstall),
        },
        "uninstall" => match parse_confirmed_subcommand(
            &args[1..],
            SYSTEM_UNINSTALL_HELP_TEXT,
            "System uninstall requires --yes",
            "system uninstall",
        )? {
            ConfirmedCommand::ShowHelp(help_text) => Ok(CliCommand::ShowHelp(help_text)),
            ConfirmedCommand::Confirmed => Ok(CliCommand::SystemUninstall),
        },
        unknown => Err(eyre::eyre!(
            "Unknown system subcommand: `{unknown}`\nRun `neomist system --help` for usage."
        )),
    }
}

fn parse_confirmed_subcommand(
    args: &[String],
    help_text: &'static str,
    missing_message: &'static str,
    command_name: &'static str,
) -> Result<ConfirmedCommand> {
    if args.is_empty() {
        return Err(eyre::eyre!(missing_message));
    }

    let mut confirmed = false;
    for arg in args {
        match arg.as_str() {
            "--yes" => confirmed = true,
            "-h" | "--help" | "help" => return Ok(ConfirmedCommand::ShowHelp(help_text)),
            _ => {
                return Err(eyre::eyre!(
                    "Unknown option for {command_name}: `{arg}`\nRun `neomist {command_name} --help` for usage."
                ));
            }
        }
    }

    if !confirmed {
        return Err(eyre::eyre!(missing_message));
    }

    Ok(ConfirmedCommand::Confirmed)
}

#[cfg(test)]
mod tests {
    use super::{CliCommand, VERSION_TEXT, parse_cli_args};

    #[test]
    fn parses_long_version_flag() {
        let args = vec!["--version".to_string()];
        let command = parse_cli_args(&args).expect("version flag should parse");

        match command {
            CliCommand::ShowVersion(version_text) => {
                assert_eq!(version_text, VERSION_TEXT);
            }
            _ => panic!("expected version command"),
        }
    }

    #[test]
    fn parses_short_version_flag() {
        let args = vec!["-V".to_string()];
        let command = parse_cli_args(&args).expect("short version flag should parse");

        match command {
            CliCommand::ShowVersion(version_text) => assert_eq!(version_text, VERSION_TEXT),
            _ => panic!("expected version command"),
        }
    }

    #[test]
    fn rejects_extra_argument_after_version_flag() {
        let args = vec!["--version".to_string(), "extra".to_string()];
        let error = parse_cli_args(&args).expect_err("extra arg after version flag should fail");

        assert_eq!(
            error.to_string(),
            "Unexpected argument after version flag: `extra`\nRun `neomist --help` for usage."
        );
    }
}

fn init_services(
    tray_state: Arc<tray::TrayState>,
    gas_tx: mpsc::Sender<String>,
    checkpoint_history: Arc<tokio::sync::RwLock<VecDeque<String>>>,
) -> Result<()> {
    info!("Init: loading configuration");
    let config_path = config_path()?;
    info!("Config path: {}", config_path.display());
    info!("Init: resolving data directory");
    let data_dir = data_dir()?;
    info!("Data dir: {}", data_dir.display());
    let config = load_or_create_config(&config_path)?;
    let config = app_setup::prepare_runtime_setup(config, &config_path, &data_dir)?;
    tray_state.set_show_gas_price(config.show_tray_gas_price);
    info!("Helios enabled: {}", config.helios_enabled);
    info!("Consensus RPCs: {:?}", config.consensus_rpcs);
    info!("Execution RPCs: {:?}", config.execution_rpcs);

    let cert_manager = CertManager::new(&data_dir);

    info!("Init: creating async runtime");
    let runtime = tokio::runtime::Runtime::new().wrap_err("Failed to create runtime")?;
    let handle = runtime.handle().clone();
    tray_state.set_handle(handle.clone());

    let http_client = reqwest::Client::new();
    info!("Init: initializing IPFS");
    let remote_ipfs = match config.remote_ipfs_urls() {
        Ok(urls) => urls,
        Err(err) => {
            warn!("Ignoring invalid remote IPFS settings; correct them in Settings: {err}");
            None
        }
    };
    let ipfs_api_override = remote_ipfs.as_ref().map(|(api, _)| api.clone());
    let kubo_manager = runtime
        .block_on(ipfs::init_kubo(http_client.clone(), data_dir.clone(), remote_ipfs))
        .wrap_err("Failed to initialize IPFS")?;
    let ipfs_gateway_port = kubo_manager.gateway_port();
    let ipfs_gateway_url = kubo_manager.remote_gateway_url();
    let kubo_manager = Arc::new(kubo_manager);
    tray_state.set_kubo_manager(kubo_manager.clone());

    let shared_config = Arc::new(tokio::sync::RwLock::new(config.clone()));

    let proxy_port = runtime
        .block_on(rpc_proxy::run_internal_proxy(
            shared_config.clone(),
            http_client.clone(),
            config.helios_enabled,
        ))
        .wrap_err("Failed to start internal RPC proxy")?;

    // In direct mode, the ENS provider and the /rpc proxy talk to the internal proxy,
    // which falls back across execution_rpcs. In Helios mode they talk to Helios at
    // HELIOS_RPC_ADDR, and Helios itself uses the internal proxy.
    let rpc_url = if config.helios_enabled {
        format!("http://{HELIOS_RPC_ADDR}")
    } else {
        if config.execution_rpcs.is_empty() {
            return Err(eyre::eyre!("helios_enabled is false but no execution_rpcs configured"));
        }
        format!("http://127.0.0.1:{proxy_port}/execution")
    };

    let ens_provider = ProviderBuilder::new()
        .connect_http(Url::parse(&rpc_url)?)
        .erased();

    let helios_runtime = if config.helios_enabled {
        info!("Init: building Helios client");
        let helios_runtime = Arc::new(
            runtime
                .block_on(HeliosRuntime::new(
                    data_dir.clone(),
                    proxy_port,
                    HELIOS_RPC_ADDR
                        .parse::<SocketAddr>()
                        .expect("HELIOS_RPC_ADDR must be valid socket address"),
                ))
                .wrap_err("Failed to initialize Helios runtime")?,
        );
        info!("Init: Helios client ready");

        tray_state.set_helios_client(helios_runtime.current_client());
        Some(helios_runtime)
    } else {
        None
    };

    let state = AppState {
        config: shared_config,
        config_path: config_path.clone(),
        tray_state: tray_state.clone(),
        helios_rpc_url: rpc_url,
        helios_has_synced: Arc::new(AtomicBool::new(false)),
        helios_runtime: helios_runtime.clone(),
        ens_provider: Arc::new(ens_provider),
        ccip_gateway_client: ens::build_ccip_gateway_client()?,
        http_client: http_client.clone(),
        managed_ipfs: kubo_manager.is_managed(),
        ipfs_gateway_port,
        ipfs_gateway_url,
        ipfs_api_url: ipfs_api_override.unwrap_or_else(|| "http://127.0.0.1:5001".to_string()),
        checkpoint_history,
    };

    if !config.helios_enabled {
        info!("Init: Helios disabled; ENS resolves via execution RPC fallback proxy");
    }

    let dns_port = dns::dns_port()?;
    info!("Init: starting DNS server on 127.0.0.1:{dns_port}");
    handle.spawn({
        async move {
            if let Err(err) = dns_server::run_dns_server(dns_port).await {
                error!("DNS server error: {err:?}");
                std::process::exit(1);
            }
        }
    });

    info!("Init: starting HTTPS server");
    handle.spawn({
        let state = state.clone();
        let certs = std::sync::Arc::new(cert_manager);
        async move {
            if let Err(err) = http_server::run_https_server(state, certs).await {
                error!("HTTP server error: {err}");
            }
        }
    });

    info!("Init: starting gas polling");
    handle.spawn({
        let state = state.clone();
        async move {
            gas::poll_gas_price(state.clone(), gas_tx).await;
        }
    });

    info!("Init: announcing NeoMist node marker");
    handle.spawn({
        let state = state.clone();
        async move {
            if let Err(err) = ipfs::announce_node_provider_once(&state).await {
                warn!("NeoMist node marker announce failed: {err}");
            }
        }
    });

    let (sync_tx, sync_rx) = tokio::sync::mpsc::channel(1);

    match helios_runtime.as_ref() {
        Some(helios_runtime) => {
            info!("Init: starting Helios sync monitor");
            let helios_has_synced = state.helios_has_synced.clone();
            let helios_runtime = helios_runtime.clone();
            let helios_client = helios_runtime.current_client();
            handle.spawn(async move {
                if let Err(err) = helios_client.wait_synced().await {
                    warn!("Helios sync wait failed: {err}");
                } else {
                    helios_has_synced.store(true, Ordering::Relaxed);
                    helios_runtime.mark_current_client_synced();
                    info!("Helios synced");
                    let _ = sync_tx.send(()).await;
                }
            });
        }
        None => {
            info!("Init: Helios disabled; following loop will start immediately");
            let _ = sync_tx.try_send(());
        }
    }

    info!("Init: installing Ctrl+C handler");
    handle.spawn({
        let kubo_manager = kubo_manager.clone();
        async move {
            if signal::ctrl_c().await.is_ok() {
                info!("Stopping services (kubo, dns, node.localhost)");
                kubo_manager.stop();
                std::process::exit(0);
            }
        }
    });

    info!("Init: starting following background task");
    handle.spawn({
        let state = state.clone();
        async move {
            following::run_following_loop(state, sync_rx).await;
        }
    });

    info!("Init: background services running");
    loop {
        std::thread::park();
    }
}

fn uninstall() -> Result<()> {
    info!("Uninstalling DNS resolvers and certificates");
    let data_dir = data_dir()?;
    let running_as_root = current_user_is_root()?;

    if std::env::consts::OS == "linux" && !running_as_root {
        prompt_linux_uninstall(&data_dir)?;
        info!("Uninstall complete");
        return Ok(());
    }

    let needs_root = running_as_root || certs::uninstall_requires_root(&data_dir)?;

    if needs_root {
        ensure_root_command("system uninstall")?;
        dns::uninstall_dns_setup_noninteractive()?;
    } else {
        dns::uninstall_dns_setup()?;
    }

    certs::uninstall_certs(&data_dir)?;
    info!("Uninstall complete");
    Ok(())
}

fn prompt_linux_uninstall(data_dir: &std::path::Path) -> Result<()> {
    let exe_path = env::current_exe().wrap_err("Failed to resolve current executable")?;
    let output = Command::new("pkexec")
        .arg("/usr/bin/env")
        .arg(format!(
            "{NEOMIST_DATA_DIR_ENV}={}",
            data_dir.to_string_lossy()
        ))
        .arg(exe_path)
        .arg("system")
        .arg("uninstall")
        .arg("--yes")
        .output()
        .wrap_err("Failed to prompt for administrator access")?;

    if output.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            "unknown error".to_string()
        };
        Err(eyre::eyre!(
            "Administrator approval required to uninstall NeoMist system integration: {detail}"
        ))
    }
}

fn install_system() -> Result<()> {
    ensure_root_command("system install")?;
    app_setup::install_system_for_current_exe()?;
    println!("NeoMist system integration installed.");
    Ok(())
}

fn ensure_root_command(command_name: &str) -> Result<()> {
    if current_user_is_root()? {
        Ok(())
    } else {
        Err(eyre::eyre!(
            "{command_name} requires root privileges. Run it with sudo."
        ))
    }
}

fn current_user_is_root() -> Result<bool> {
    let output = Command::new("id")
        .arg("-u")
        .output()
        .wrap_err("Failed to determine current user")?;
    if !output.status.success() {
        return Err(eyre::eyre!("Failed to determine current user"));
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim() == "0")
}
