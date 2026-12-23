use std::{
    collections::BTreeMap,
    env,
    fs::File,
    panic::{AssertUnwindSafe, catch_unwind, set_hook, take_hook},
    path::PathBuf,
    process,
    str::FromStr,
};

use chrono::Local;
use clap::{ArgAction, Args, CommandFactory, Parser, Subcommand};
use clap_complete::{Generator, Shell};
use fern::colors::{Color, ColoredLevelConfig};
use hiro_system_kit::{self, Logger};
// The only caller is the daemon fork, which exists on Linux alone.
#[cfg(target_os = "linux")]
use log::info;
use solana_hash::Hash;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::{EncodableKey, Signer};
use surfpool_core::surfnet::svm::SurfnetSvmConfig;
use surfpool_mcp::McpOptions;
use surfpool_types::{
    AccountSnapshot, BlockProductionMode, CHANGE_TO_DEFAULT_STUDIO_PORT_ONCE_SUPERVISOR_MERGED,
    CheatcodeFilter, DEFAULT_DEVNET_RPC_URL, DEFAULT_GOSSIP_PORT, DEFAULT_MAINNET_RPC_URL,
    DEFAULT_NETWORK_HOST, DEFAULT_RPC_PORT, DEFAULT_SLOT_TIME_MS, DEFAULT_TESTNET_RPC_URL,
    DEFAULT_TPU_PORT, DEFAULT_TPU_QUIC_PORT, DEFAULT_WS_PORT, RpcConfig, SimnetConfig, SimnetEvent,
    StartupPlanner, StudioConfig, SubgraphConfig, SurfpoolConfig, SvmFeatureConfig,
    is_lockable_method, parse_feature_pubkey,
};
use txtx_core::manifest::WorkspaceManifest;
use txtx_gql::kit::{helpers::fs::FileLocation, types::frontend::LogLevel};

use crate::{cli::update::handle_update_command, runbook::handle_execute_runbook_command};
mod simnet;
mod update;

#[derive(Clone)]
pub struct Context {
    pub logger: Option<Logger>,
    #[allow(dead_code)]
    pub tracer: bool,
}

pub const DEFAULT_RUNBOOK: &str = "deployment";
pub const DEFAULT_AIRDROP_AMOUNT: &str = "10000000000000";

lazy_static::lazy_static! {
    pub static ref DEFAULT_SOLANA_KEYPAIR_PATH: String = {
        PathBuf::from("~").join(".config").join("solana")
            .join("id.json")
            .display()
            .to_string()
    };

    pub static ref DEFAULT_LOG_DIR: String = {
        PathBuf::from(".surfpool").join("logs")
            .display()
            .to_string()
    };
}

/// Gets the user's home directory, accounting for the Snap confinement environment.
/// We set out snap build to set this environment variable to the real home directory,
/// because by default, snaps run in a confined environment where the home directory is not
/// the user's actual home directory.
pub fn get_home_dir() -> String {
    if let Ok(real_home) = env::var("SNAP_REAL_HOME") {
        let path_buf = PathBuf::from(real_home);
        path_buf.display().to_string()
    } else {
        dirs::home_dir().unwrap().display().to_string()
    }
}

/// Resolves a path, expanding the `~` to the user's home directory if present.
pub fn resolve_path(path: &str) -> PathBuf {
    let path = if let Some(stripped) = path.strip_prefix("~") {
        let joined = format!("{}{}", get_home_dir(), stripped);
        joined
    } else {
        path.to_string()
    };
    PathBuf::from(path)
}

impl Context {
    #[allow(dead_code)]
    pub fn empty() -> Context {
        Context {
            logger: None,
            tracer: false,
        }
    }

    #[allow(dead_code)]
    pub fn try_log<F>(&self, closure: F)
    where
        F: FnOnce(&Logger),
    {
        if let Some(ref logger) = self.logger {
            closure(logger)
        }
    }
}

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None, name = "surfpool", bin_name = "surfpool")]
struct Opts {
    #[clap(subcommand)]
    command: Command,
}

#[derive(Subcommand, PartialEq, Clone, Debug)]
enum Command {
    /// Build the Solana program in the current directory
    #[clap(name = "build", bin_name = "build")]
    Build(BuildCommand),
    /// Start a local Surfnet
    #[clap(name = "start", bin_name = "start", aliases = &["simnet"])]
    Simnet(StartSimnet),
    /// Stop a running Surfpool instance
    #[clap(name = "stop", bin_name = "stop")]
    Stop(StopCommand),
    /// Generate shell completion scripts
    #[clap(name = "completions", bin_name = "completions", aliases = &["completion"])]
    Completions(Completions),
    /// Execute a runbook
    #[clap(name = "run", bin_name = "run")]
    Run(ExecuteRunbook),
    /// List runbooks in the current workspace
    #[clap(name = "ls", bin_name = "ls")]
    List(ListRunbooks),
    /// Start the Surfpool MCP server
    #[clap(name = "mcp", bin_name = "mcp")]
    Mcp,
    /// Update Surfpool to the latest version
    #[clap(name = "update", bin_name = "update")]
    Update(UpdateCommand),
}

#[derive(Args, PartialEq, Clone, Debug)]
pub struct BuildCommand {
    /// Arguments to pass to cargo-build-sbf
    #[arg(last = true, value_name = "CARGO_ARGS")]
    pub cargo_args: Vec<String>,
}

const START_AFTER_LONG_HELP: &str = r#"Examples:
  Start a local Surfnet:
    surfpool start

  Fork devnet instead of mainnet:
    surfpool start --network devnet

  Use a custom datasource RPC URL:
    surfpool start --rpc-url https://my-custom-rpc-url.com

  Print logs instead of launching the TUI:
    surfpool start --no-tui

  Start without a remote RPC datasource:
    surfpool start --offline

  Airdrop SOL to multiple accounts:
    surfpool start --airdrop <PUBKEY> --airdrop <PUBKEY>

  Load account state from snapshots:
    surfpool start --snapshot ./snapshot1.json --snapshot ./snapshot2.json

  Redeploy programs when target/deploy changes:
    surfpool start --watch

  Persist Surfnet state in an on-disk SQLite database:
    surfpool start --db ./surfnet.sqlite --surfnet-id local-dev
"#;

#[derive(Parser, PartialEq, Clone, Debug)]
#[command(after_long_help = START_AFTER_LONG_HELP)]
pub struct StartSimnet {
    #[command(flatten)]
    pub network: StartNetworkOptions,
    #[command(flatten)]
    pub project: StartProjectOptions,
    #[command(flatten)]
    pub accounts: StartAccountOptions,
    #[command(flatten)]
    pub runtime: StartRuntimeOptions,
    #[command(flatten)]
    pub svm: StartSvmOptions,
    #[command(flatten)]
    pub observability: StartObservabilityOptions,
    /// Deprecated; accepted for backward compatibility.
    #[arg(
        long = "subgraph-db",
        short = 'd',
        default_value = ":memory:",
        hide = true
    )]
    pub subgraph_db: Option<String>,
}

#[derive(Parser, PartialEq, Clone, Debug)]
pub struct StopCommand {
    /// RPC host of the running Surfpool instance. Defaults to localhost.
    #[arg(long = "host", short = 'o', value_name = "HOST")]
    pub host: Option<String>,
    /// RPC port of the running Surfpool instance. Required unless --rpc-url is provided.
    #[arg(
        long = "port",
        short = 'p',
        required_unless_present = "rpc_url",
        value_name = "PORT"
    )]
    pub port: Option<u16>,
    /// Full RPC URL of the running Surfpool instance.
    #[arg(
        long = "rpc-url",
        short = 'u',
        conflicts_with_all = ["host", "port"],
        value_name = "RPC_URL"
    )]
    pub rpc_url: Option<String>,
}

impl StopCommand {
    fn get_stop_rpc_url(self: &Self) -> String {
        if let Some(rpc_url) = &self.rpc_url {
            return rpc_url.trim_end_matches('/').to_string();
        }

        let host = self.host.as_deref().unwrap_or(DEFAULT_NETWORK_HOST);
        let port = self
            .port
            .expect("--port is required when --rpc-url is absent");
        format!("http://{host}:{port}")
    }
}

#[derive(Args, PartialEq, Clone, Debug)]
#[command(next_help_heading = "Network & Ports")]
pub struct StartNetworkOptions {
    /// Bind the JSON-RPC server to this port.
    #[arg(
        long = "port",
        short = 'p',
        default_value_t = DEFAULT_RPC_PORT,
        value_name = "PORT",
        long_help = "Bind the JSON-RPC server to this port.\n\nExample: surfpool start --port 8080"
    )]
    pub simnet_port: u16,
    /// Bind the WebSocket server to this port.
    #[arg(
        long = "ws-port",
        short = 'w',
        default_value_t = DEFAULT_WS_PORT,
        value_name = "PORT"
    )]
    pub ws_port: u16,
    /// Bind the TPU QUIC server to this UDP port.
    #[arg(
        long = "tpu-quic-port",
        default_value_t = DEFAULT_TPU_QUIC_PORT,
        value_name = "PORT",
        long_help = "Bind the TPU QUIC server to this UDP port. Clients that send transactions straight to the leader, such as `solana program deploy`, find it through getClusterNodes. Use 0 to let the OS pick a free port.\n\nExample: surfpool start --tpu-quic-port 9004"
    )]
    pub tpu_quic_port: u16,
    /// Bind RPC, WebSocket, and Studio services to this host.
    #[arg(
        long = "host",
        short = 'o',
        default_value = DEFAULT_NETWORK_HOST,
        value_name = "HOST",
        long_help = "Bind RPC, WebSocket, and Studio services to this host.\n\nExample: surfpool start --host 0.0.0.0"
    )]
    pub network_host: String,
    /// Fork from this datasource RPC URL.
    #[arg(
        long = "rpc-url",
        short = 'u',
        conflicts_with = "network",
        env = "SURFPOOL_DATASOURCE_RPC_URL",
        value_name = "RPC_URL",
        long_help = "Fork from this datasource RPC URL. Cannot be used with --network.\n\nThis can also be set with SURFPOOL_DATASOURCE_RPC_URL.\n\nExample: surfpool start --rpc-url https://api.mainnet-beta.solana.com"
    )]
    pub rpc_url: Option<String>,
    /// Fork from a predefined Solana network.
    #[arg(
        long = "network",
        short = 'n',
        value_enum,
        conflicts_with = "rpc_url",
        value_name = "NETWORK",
        long_help = "Fork from a predefined Solana network. Cannot be used with --rpc-url.\n\nExample: surfpool start --network devnet"
    )]
    pub network: Option<NetworkType>,
    /// Run without a remote RPC datasource.
    #[clap(
        long = "offline",
        action=ArgAction::SetTrue,
        default_value = "false",
        long_help = "Run without a remote RPC datasource. Use this to simulate an offline environment.\n\nExample: surfpool start --offline"
    )]
    pub offline: bool,
    /// Report this hash from getGenesisHash.
    #[arg(
        long = "genesis-hash",
        value_name = "HASH",
        long_help = "Report this hash from getGenesisHash instead of the datasource's, so clients identify the surfnet as that cluster. Offline, the default is a hash that changes on every start.\n\nExample: surfpool start --offline --genesis-hash 5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d"
    )]
    pub genesis_hash: Option<Hash>,
}

#[derive(Args, PartialEq, Clone, Debug)]
#[command(next_help_heading = "Project & Deployment")]
pub struct StartProjectOptions {
    /// Path to the runbook manifest.
    #[arg(long = "manifest-file-path", short = 'm', default_value = "./txtx.yml")]
    pub manifest_path: String,
    /// Disable automatic program deployments.
    #[clap(long = "no-deploy", default_value = "false")]
    pub no_deploy: bool,
    /// Runbook ID to execute after startup.
    #[arg(
        long = "runbook",
        short = 'r',
        default_value = DEFAULT_RUNBOOK,
        value_name = "RUNBOOK",
        long_help = "Runbook ID to execute after startup. Can be specified multiple times.\n\nExample: surfpool start --runbook deployment --runbook seed"
    )]
    pub runbooks: Vec<String>,
    /// Provide an input file to runbook execution.
    #[arg(
        long = "runbook-input",
        short = 'i',
        value_name = "INPUT_PATH",
        long_help = "Provide an input file to runbook execution. Can be specified multiple times.\n\nExample: surfpool start --runbook-input myInputs.json"
    )]
    pub runbook_input: Vec<String>,
    /// Skip runbook generation prompts.
    #[clap(long = "yes", short = 'y', action=ArgAction::SetTrue,  default_value = "false")]
    pub skip_runbook_generation_prompts: bool,
    /// Watch programs in your artifacts folder (default: `target/deploy`), and automatically re-execute the startup runbooks when the `.so` files change. (eg. surfpool start --watch)
    #[clap(long = "watch", action=ArgAction::SetTrue, default_value = "false")]
    pub watch: bool,
    /// Directory containing .so program artifacts.
    #[arg(
        long = "artifacts-path",
        value_name = "ARTIFACTS_PATH",
        long_help = "Directory containing .so program artifacts. Defaults to target/deploy.\n\nExample: surfpool start --artifacts-path ./target/deploy/debug"
    )]
    pub artifacts_path: Option<String>,
    /// Use defaults suited for legacy Anchor test suites.
    #[clap(long = "legacy-anchor-compatibility", action=ArgAction::SetTrue, default_value = "false")]
    pub anchor_compat: bool,
    /// Anchor Test.toml file to inspect.
    #[arg(
        long = "anchor-test-config-path",
        value_name = "TEST_TOML",
        long_help = "Anchor Test.toml file to inspect. Can be specified multiple times.\n\nExample: surfpool start --anchor-test-config-path ./path/to/Test.toml"
    )]
    pub anchor_test_config_paths: Vec<String>,
}

#[derive(Args, PartialEq, Clone, Debug)]
#[command(next_help_heading = "Accounts & State")]
pub struct StartAccountOptions {
    /// Pubkey to airdrop SOL to at startup.
    #[arg(
        long = "airdrop",
        short = 'a',
        value_name = "PUBKEY",
        long_help = "Pubkey to airdrop SOL to at startup. Can be specified multiple times.\n\nExample: surfpool start --airdrop <PUBKEY> --airdrop <PUBKEY>"
    )]
    pub airdrop_addresses: Vec<String>,
    /// Keypair path whose pubkey should receive an airdrop.
    #[arg(
        long = "airdrop-keypair-path",
        short = 'k',
        default_value = DEFAULT_SOLANA_KEYPAIR_PATH.as_str(),
        value_name = "KEYPAIR_PATH",
        long_help = "Keypair path whose pubkey should receive an airdrop. Can be specified multiple times.\n\nExample: surfpool start --airdrop-keypair-path ~/.config/solana/id.json"
    )]
    pub airdrop_keypair_path: Vec<String>,
    /// Quantity of lamports to airdrop to each address on startup. Set to 0 to skip startup airdrops entirely.
    /// Values greater than 0 but below the rent-exempt minimum are rejected and result in airdrops being skipped.
    #[arg(
        long = "airdrop-amount",
        short = 'q',
        default_value = DEFAULT_AIRDROP_AMOUNT,
        value_name = "LAMPORTS"
    )]
    pub airdrop_token_amount: u64,
    /// JSON account snapshot to preload.
    #[arg(
        long = "snapshot",
        value_name = "SNAPSHOT_PATH",
        long_help = "JSON account snapshot to preload. Can be specified multiple times.\n\nThe snapshot format matches the surfnet_exportSnapshot RPC output. Account values can be null to fetch the account from the remote RPC. Later files override earlier files for duplicate keys.\n\nExample: surfpool start --snapshot ./snapshot1.json --snapshot ./snapshot2.json"
    )]
    pub snapshot: Vec<String>,
    /// Fail startup if any snapshot account cannot be loaded.
    #[arg(long = "strict-snapshot", requires = "snapshot")]
    pub strict_snapshot: bool,
    /// Database connection URL for persistent Surfnet state.
    #[arg(
        long = "db",
        value_name = "DB_URL",
        long_help = "Database connection URL for persistent Surfnet state.\n\nUse \":memory:\" for an in-memory SQLite database. Use a filename ending in .sqlite for on-disk SQLite. PostgreSQL URLs require building from source with the postgres feature enabled."
    )]
    pub db: Option<String>,
    /// Storage namespace for this Surfnet instance.
    #[arg(
        long = "surfnet-id",
        default_value = "default",
        value_name = "SURFNET_ID"
    )]
    pub surfnet_id: String,
}

#[derive(Args, PartialEq, Clone, Debug)]
#[command(next_help_heading = "Runtime & UI")]
pub struct StartRuntimeOptions {
    /// Print logs instead of launching the terminal UI.
    #[clap(
        long = "no-tui",
        default_value = "false",
        long_help = "Print logs instead of launching the terminal UI dashboard.\n\nExample: surfpool start --no-tui"
    )]
    pub no_tui: bool,
    /// Disable Surfpool Studio.
    #[clap(long = "no-studio", default_value = "false")]
    pub no_studio: bool,
    /// Bind Studio to this port.
    #[arg(
        long = "studio-port",
        short = 's',
        default_value_t = CHANGE_TO_DEFAULT_STUDIO_PORT_ONCE_SUPERVISOR_MERGED,
        value_name = "PORT"
    )]
    pub studio_port: u16,
    /// Run Surfpool as a background process.
    #[clap(long = "daemon", action=ArgAction::SetTrue, default_value = "false")]
    pub daemon: bool,
    /// Use settings suitable for CI.
    #[clap(
        long = "ci",
        action=ArgAction::SetTrue,
        default_value = "false",
        long_help = "Use settings suitable for CI. This disables the TUI, Studio, instruction profiling, and log output."
    )]
    pub ci: bool,
}

#[derive(Args, PartialEq, Clone, Debug)]
#[command(next_help_heading = "SVM Behavior")]
pub struct StartSvmOptions {
    /// Slot time in milliseconds.
    #[arg(
        long = "slot-time",
        short = 't',
        default_value_t = DEFAULT_SLOT_TIME_MS,
        value_name = "MILLISECONDS"
    )]
    pub slot_time: u64,
    /// Block production mode.
    #[arg(
        long = "block-production-mode",
        short = 'b',
        default_value_t = BlockProductionMode::Clock,
        value_name = "MODE"
    )]
    pub block_production_mode: BlockProductionMode,
    /// Enable an SVM feature by pubkey.
    #[arg(
        long = "feature",
        short = 'f',
        value_parser = parse_feature_pubkey,
        value_name = "FEATURE_PUBKEY",
        long_help = "Enable an SVM feature by pubkey. Can be specified multiple times.\n\nProviding feature names is deprecated. Previously supported names still work, but support will be removed in a future release."
    )]
    pub features: Vec<Pubkey>,
    /// Disable an SVM feature by pubkey.
    #[arg(
        long = "disable-feature",
        value_parser = parse_feature_pubkey,
        value_name = "FEATURE_PUBKEY",
        long_help = "Disable an SVM feature by pubkey. Can be specified multiple times.\n\nProviding feature names is deprecated. Previously supported names still work, but support will be removed in a future release."
    )]
    pub disable_features: Vec<Pubkey>,
    /// Enable all SVM features from agave-feature-set.
    #[clap(long = "features-all", action=ArgAction::SetTrue, default_value = "false")]
    pub all_features: bool,
    /// Skip transaction signature verification.
    #[clap(long = "skip-signature-verification", action=ArgAction::SetTrue, default_value = "false")]
    pub skip_signature_verification: bool,
    /// Skip transaction blockhash validation.
    #[clap(long = "skip-blockhash-check", action=ArgAction::SetTrue, default_value = "false")]
    pub skip_blockhash_check: bool,
    /// Lock cheatcodes for the life of the surfnet.
    #[arg(
        long = "lock-cheatcodes",
        value_name = "METHODS",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "all",
        value_delimiter = ',',
        value_parser = parse_lockable_method,
        long_help = "Lock cheatcodes before the RPC server accepts its first request. Locked methods are refused for the life of the surfnet: nothing, including surfnet_enableCheatcode, turns them back on.\n\nWithout a value, locks the whole surfnet: every surfnet_* method, requestAirdrop, the snapshotSubscribe WebSocket import, and the admin methods exit, loadPlugin, reloadPlugin and unloadPlugin. Stop it with Ctrl-C or a signal, since `surfpool stop` relies on exit. With a comma-separated list, locks only those methods: any surfnet_* method, or requestAirdrop, snapshotSubscribe, exit, loadPlugin, reloadPlugin or unloadPlugin.\n\nUse this when clients you don't trust can reach the surfnet. snapshotSubscribe makes the surfnet download a snapshot from a URL the client chooses, so lock it, or the whole surfnet, on any public instance.\n\nExample: surfpool start --lock-cheatcodes\nExample: surfpool start --lock-cheatcodes=surfnet_setAccount,surfnet_timeTravel\nExample: surfpool start --lock-cheatcodes=snapshotSubscribe"
    )]
    pub lock_cheatcodes: Option<Vec<String>>,
}

impl StartSvmOptions {
    pub fn cheatcode_lock(&self) -> Option<CheatcodeFilter> {
        let methods = self.lock_cheatcodes.as_ref()?;
        Some(if methods.iter().any(|m| m == "all") {
            CheatcodeFilter::all()
        } else {
            CheatcodeFilter::List(methods.clone())
        })
    }
}

fn parse_lockable_method(method: &str) -> Result<String, String> {
    if method == "all" || is_lockable_method(method) {
        Ok(method.to_string())
    } else {
        Err(format!(
            "{method} can't be locked; expected `all`, a surfnet_* method, or one of requestAirdrop, snapshotSubscribe, exit, loadPlugin, reloadPlugin, unloadPlugin"
        ))
    }
}

#[derive(Args, PartialEq, Clone, Debug)]
#[command(next_help_heading = "Observability & Performance")]
pub struct StartObservabilityOptions {
    /// Geyser plugin config file to load.
    #[arg(
        long = "geyser-plugin-config",
        short = 'g',
        value_name = "PLUGIN_CONFIG_PATH",
        long_help = "Geyser plugin config file to load. Can be specified multiple times.\n\nExample: surfpool start --geyser-plugin-config plugin1.json --geyser-plugin-config plugin2.json"
    )]
    pub plugin_config_path: Vec<String>,
    /// Disable instruction profiling.
    #[clap(long = "disable-instruction-profiling", action=ArgAction::SetTrue)]
    pub disable_instruction_profiling: bool,
    /// Transaction profiles to retain in memory.
    #[arg(
        long = "max-profiles",
        short = 'c',
        default_value = "200",
        value_name = "COUNT",
        long_help = "Transaction profiles to retain in memory. Higher values increase memory usage.\n\nExample: surfpool start --max-profiles 2000"
    )]
    pub max_profiles: usize,
    /// Maximum bytes stored for each transaction log.
    #[arg(
        long = "log-bytes-limit",
        default_value = "10000",
        value_name = "BYTES",
        long_help = "Maximum bytes stored for each transaction log. Set to 0 for unlimited logs.\n\nExample: surfpool start --log-bytes-limit 64000"
    )]
    pub log_bytes_limit: usize,
    /// Simnet log level.
    #[arg(
        long = "log-level",
        short = 'l',
        default_value = "info",
        value_name = "LEVEL",
        long_help = "Simnet log level. Valid values are trace, debug, info, warn, error, or none.\n\nExample: surfpool start --log-level debug"
    )]
    pub log_level: String,
    /// Directory for simnet logs.
    #[arg(long = "log-path", default_value = DEFAULT_LOG_DIR.as_str(), value_name = "LOG_DIR")]
    pub log_dir: String,
    /// Enable Prometheus metrics endpoint
    #[cfg(feature = "prometheus")]
    #[arg(long = "metrics-enabled", env = "SURFPOOL_METRICS_ENABLED")]
    pub metrics_enabled: bool,
    #[cfg(feature = "prometheus")]
    /// Prometheus metrics endpoint address
    #[arg(
        long = "metrics-addr",
        default_value = "127.0.0.1:9000",
        env = "SURFPOOL_METRICS_ADDR"
    )]
    pub metrics_addr: String,
}

#[derive(clap::ValueEnum, PartialEq, Clone, Debug)]
pub enum NetworkType {
    /// Solana Mainnet-Beta (https://api.mainnet-beta.solana.com)
    Mainnet,
    /// Solana Devnet (https://api.devnet.solana.com)
    Devnet,
    /// Solana Testnet (https://api.testnet.solana.com)
    Testnet,
}

impl StartSimnet {
    pub fn get_airdrop_addresses(&self) -> (Vec<Pubkey>, Vec<SimnetEvent>) {
        let mut airdrop_addresses = vec![];
        let mut events = vec![];

        for address in self.accounts.airdrop_addresses.iter() {
            match Pubkey::from_str(address).map_err(|e| e.to_string()) {
                Ok(pubkey) => airdrop_addresses.push(pubkey),
                Err(e) => {
                    events.push(SimnetEvent::warn(format!(
                        "Unable to airdrop pubkey {}: Error parsing pubkey: {e}",
                        address
                    )));
                    continue;
                }
            }
        }

        let airdrop_keypair_path = self.accounts.airdrop_keypair_path.clone();

        if airdrop_keypair_path.is_empty() {
            let default_resolved_path = resolve_path(&DEFAULT_SOLANA_KEYPAIR_PATH);
            // No keypair paths provided: try default
            match Keypair::read_from_file(&default_resolved_path) {
                Ok(kp) => {
                    airdrop_addresses.push(kp.pubkey());
                    events.push(SimnetEvent::info(format!(
                        "No airdrop addresses provided; Using default keypair at {}",
                        DEFAULT_SOLANA_KEYPAIR_PATH.as_str()
                    )));
                }
                Err(_) => {
                    events.push(SimnetEvent::info(format!(
                        "No keypair found at default location {}, if you want to airdrop to a specific keypair provide the -k flag; skipping airdrops",
                        DEFAULT_SOLANA_KEYPAIR_PATH.as_str()
                    )));
                }
            }
        } else {
            // User provided paths: load each, warn on failures
            for keypair_path in airdrop_keypair_path.iter() {
                let path = resolve_path(keypair_path);
                match Keypair::read_from_file(&path) {
                    Ok(pubkey) => {
                        airdrop_addresses.push(pubkey.pubkey());
                    }
                    Err(_) => {
                        events.push(SimnetEvent::info(format!(
                            "No keypair found at provided path {}; skipping airdrop for that keypair",
                            path.display()
                        )));
                    }
                }
            }
        }

        (airdrop_addresses, events)
    }

    pub fn rpc_config(&self) -> RpcConfig {
        RpcConfig {
            bind_host: match env::var("SURFPOOL_NETWORK_HOST") {
                Ok(value) => value,
                _ => self.network.network_host.clone(),
            },
            bind_port: self.network.simnet_port,
            ws_port: self.network.ws_port,
            gossip_port: DEFAULT_GOSSIP_PORT,
            tpu_port: DEFAULT_TPU_PORT,
            tpu_quic_port: self.network.tpu_quic_port,
            cheatcode_lock: self.svm.cheatcode_lock(),
            // From the environment, not a flag: a flag shows in every
            // process listing, and the secret is what keeps the port private.
            secret_path: env::var("SURFPOOL_SECRET_PATH")
                .ok()
                .filter(|secret| !secret.is_empty()),
        }
    }

    pub fn studio_config(&self) -> StudioConfig {
        StudioConfig {
            bind_host: match env::var("SURFPOOL_NETWORK_HOST") {
                Ok(value) => value,
                _ => self.network.network_host.clone(),
            },
            bind_port: self.runtime.studio_port,
        }
    }

    pub fn feature_config(&self) -> SvmFeatureConfig {
        let mut config = if self.svm.all_features {
            // Enable all SVM features from agave-feature-set (override mainnet defaults)
            SvmFeatureConfig::all_features_enabled()
        } else {
            // No overrides → run with the mainnet baseline (applied by LiteSVM
            // when the SVM is constructed).
            SvmFeatureConfig::default()
        };

        // Apply explicit enables (these override defaults)
        for pubkey in &self.svm.features {
            config = config.enable(*pubkey);
        }

        // Apply explicit disables (these override defaults)
        for pubkey in &self.svm.disable_features {
            config = config.disable(*pubkey);
        }

        config
    }

    pub fn svm_config(&self) -> SurfnetSvmConfig {
        SurfnetSvmConfig {
            surfnet_id: self.accounts.surfnet_id.clone(),
            feature_config: self.feature_config(),
            slot_time: self.svm.slot_time,
            instruction_profiling_enabled: !self.observability.disable_instruction_profiling,
            max_profiles: self.observability.max_profiles,
            log_bytes_limit: if self.observability.log_bytes_limit == 0 {
                None
            } else {
                Some(self.observability.log_bytes_limit)
            },
            skip_blockhash_check: self.svm.skip_blockhash_check,
        }
    }

    pub fn simnet_config(
        &self,
        airdrop_addresses: Vec<Pubkey>,
        snapshot: BTreeMap<String, Option<AccountSnapshot>>,
    ) -> SimnetConfig {
        let remote_rpc_url = if !self.network.offline {
            Some(self.datasource_rpc_url())
        } else {
            None
        };

        SimnetConfig {
            remote_rpc_url,
            slot_time: self.svm.slot_time,
            block_production_mode: self.svm.block_production_mode.clone(),
            airdrop_addresses,
            airdrop_token_amount: self.accounts.airdrop_token_amount,
            offline_mode: self.network.offline,
            instruction_profiling_enabled: !self.observability.disable_instruction_profiling,
            max_profiles: self.observability.max_profiles,
            log_bytes_limit: if self.observability.log_bytes_limit == 0 {
                None
            } else {
                Some(self.observability.log_bytes_limit)
            },
            skip_signature_verification: self.svm.skip_signature_verification,
            skip_blockhash_check: self.svm.skip_blockhash_check,
            surfnet_id: self.accounts.surfnet_id.clone(),
            snapshot,
            strict_snapshot: self.accounts.strict_snapshot,
            genesis_hash: self.network.genesis_hash,
        }
    }

    pub fn datasource_rpc_url(&self) -> String {
        match self.network.network {
            Some(NetworkType::Mainnet) => DEFAULT_MAINNET_RPC_URL.to_string(),
            Some(NetworkType::Devnet) => DEFAULT_DEVNET_RPC_URL.to_string(),
            Some(NetworkType::Testnet) => DEFAULT_TESTNET_RPC_URL.to_string(),
            None => self
                .network
                .rpc_url
                .clone()
                .unwrap_or_else(|| DEFAULT_MAINNET_RPC_URL.to_string()),
        }
    }

    pub fn subgraph_config(&self) -> SubgraphConfig {
        SubgraphConfig {}
    }

    pub fn surfpool_config(
        &self,
        airdrop_addresses: Vec<Pubkey>,
        snapshot: BTreeMap<String, Option<AccountSnapshot>>,
    ) -> SurfpoolConfig {
        let plugin_config_path = self
            .observability
            .plugin_config_path
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>();

        SurfpoolConfig {
            simnets: vec![self.simnet_config(airdrop_addresses, snapshot)],
            rpc: self.rpc_config(),
            subgraph: self.subgraph_config(),
            studio: self.studio_config(),
            plugin_config_path,
            // `External` makes the runloop wait for someone else to seal the
            // startup plan instead of sealing an empty one at boot. Here that
            // someone is the CLI: it inspects the project (clones, startup
            // runbooks) after the runloop starts and seals the plan itself.
            startup_planner: StartupPlanner::External,
        }
    }
}

#[derive(Parser, PartialEq, Clone, Debug)]
struct Completions {
    /// Shell to generate completions for.
    #[arg(ignore_case = true, value_name = "SHELL")]
    pub shell: Shell,
}

#[derive(Parser, PartialEq, Clone, Debug)]
pub struct ListRunbooks {
    /// Path to the runbook manifest.
    #[arg(
        long = "manifest-file-path",
        short = 'm',
        default_value = "./txtx.yml",
        value_name = "MANIFEST_PATH"
    )]
    pub manifest_path: String,
}

#[derive(Parser, PartialEq, Clone, Debug)]
#[command(group = clap::ArgGroup::new("execution_mode").multiple(false).args(["unsupervised", "web_console", "term_console"]).required(false))]
pub struct ExecuteRunbook {
    /// Path to the runbook manifest.
    #[arg(
        long = "manifest-file-path",
        short = 'm',
        default_value = "./txtx.yml",
        value_name = "MANIFEST_PATH",
        help_heading = "Project"
    )]
    pub manifest_path: String,
    /// Runbook ID from txtx.yml, or path to a .tx file.
    #[arg(value_name = "RUNBOOK")]
    pub runbook: String,
    /// Execute without the supervisor UI.
    #[arg(
        long = "unsupervised",
        short = 'u',
        action=ArgAction::SetTrue,
        group = "execution_mode",
        help_heading = "Execution Mode"
    )]
    pub unsupervised: bool,
    /// Execute with supervision in the browser UI.
    #[arg(
        long = "browser",
        short = 'b',
        action=ArgAction::SetTrue,
        group = "execution_mode",
        help_heading = "Execution Mode"
    )]
    pub web_console: bool,
    /// Execute with supervision in the terminal console.
    #[arg(
        long = "terminal",
        short = 't',
        action=ArgAction::SetTrue,
        group = "execution_mode",
        help_heading = "Execution Mode"
    )]
    pub term_console: bool,
    /// Print or write runbook outputs as JSON.
    #[arg(
        long = "output-json",
        value_name = "OUTPUT_DIR",
        help_heading = "Inputs & Outputs",
        long_help = "Print or write runbook outputs as JSON. When a directory is provided, output is written to a file in that directory."
    )]
    pub output_json: Option<Option<String>>,
    /// Print one named output at the end of execution.
    #[arg(
        long = "output",
        conflicts_with = "output_json",
        value_name = "OUTPUT_NAME",
        help_heading = "Inputs & Outputs"
    )]
    pub output: Option<String>,
    /// Explain how the runbook will execute.
    #[arg(long = "explain", action=ArgAction::SetTrue, help_heading = "Execution")]
    pub explain: bool,
    /// Set the port for hosting the web UI
    #[arg(
        long = "port",
        short = 'p',
        default_value = txtx_supervisor_ui::DEFAULT_BINDING_PORT,
        value_name = "PORT",
        help_heading = "Supervisor UI"
    )]
    #[cfg(feature = "supervisor_ui")]
    pub network_binding_port: u16,
    /// Set the IP address for hosting the web UI
    #[arg(
        long = "ip",
        short = 'i',
        default_value = txtx_supervisor_ui::DEFAULT_BINDING_ADDRESS,
        value_name = "IP_ADDRESS",
        help_heading = "Supervisor UI"
    )]
    #[cfg(feature = "supervisor_ui")]
    pub network_binding_ip_address: String,
    /// Environment from txtx.yml to use.
    #[arg(long = "env", value_name = "ENVIRONMENT", help_heading = "Project")]
    pub environment: Option<String>,
    /// Input file to use for batch processing.
    #[arg(
        long = "input",
        value_name = "INPUT_PATH",
        help_heading = "Inputs & Outputs"
    )]
    pub inputs: Vec<String>,
    /// Ignore cached execution state.
    #[arg(long = "force", short = 'f', help_heading = "Execution")]
    pub force_execution: bool,
    /// Runbook execution log level.
    #[arg(
        long = "log-level",
        short = 'l',
        default_value = "info",
        value_name = "LEVEL",
        help_heading = "Logging",
        long_help = "Runbook execution log level. Valid values are trace, debug, info, warn, or error."
    )]
    pub log_level: String,
    /// Directory for runbook execution logs.
    #[arg(
        long = "log-path",
        default_value = DEFAULT_LOG_DIR.as_str(),
        value_name = "LOG_DIR",
        help_heading = "Logging"
    )]
    pub log_dir: String,
}

#[derive(Parser, PartialEq, Clone, Debug)]
pub struct UpdateCommand {
    /// Flag to skip confirmation prompt
    #[arg(long = "yes", short = 'y')]
    pub skip_confirm: bool,
    /// To update to a specific version instead of the latest
    #[arg(long = "version", short = 'v')]
    pub version: Option<String>,
    /// Update to the latest edge build, published from every commit to main
    #[arg(long = "edge", conflicts_with = "version")]
    pub edge: bool,
}

impl ExecuteRunbook {
    pub fn default_localnet(runbook_name: &str) -> ExecuteRunbook {
        ExecuteRunbook {
            manifest_path: "./txtx.yml".to_string(),
            runbook: runbook_name.to_string(),
            unsupervised: true,
            web_console: false,
            term_console: false,
            output_json: Some(Some(".surfpool/runbook-outputs".to_string())),
            output: None,
            explain: false,
            #[cfg(feature = "supervisor_ui")]
            network_binding_port: u16::from_str(txtx_supervisor_ui::DEFAULT_BINDING_PORT).unwrap(),
            #[cfg(feature = "supervisor_ui")]
            network_binding_ip_address: txtx_supervisor_ui::DEFAULT_BINDING_ADDRESS.to_string(),
            environment: Some("localnet".to_string()),
            inputs: vec![],
            force_execution: false,
            log_level: "info".to_string(),
            log_dir: DEFAULT_LOG_DIR.as_str().to_string(),
        }
    }

    pub fn with_manifest_path(mut self, manifest_path: String) -> Self {
        self.manifest_path = manifest_path;
        self
    }

    pub fn do_start_supervisor_ui(&self) -> bool {
        self.web_console || (!self.unsupervised && !self.term_console)
    }
}

pub fn main() {
    let logger = hiro_system_kit::log::setup_logger();
    let _guard = hiro_system_kit::log::setup_global_logger(logger.clone());
    let ctx = Context {
        logger: Some(logger),
        tracer: false,
    };

    let opts: Opts = match Opts::try_parse() {
        Ok(opts) => opts,
        Err(e) => {
            let _ = e.print();
            process::exit(e.exit_code());
        }
    };

    if let Err(e) = handle_command(opts, &ctx) {
        eprintln!("Error: {e}");
        std::thread::sleep(std::time::Duration::from_millis(500));
        process::exit(1);
    }
}

#[derive(Subcommand, PartialEq, Clone, Debug)]
pub enum McpCommand {}

pub async fn handle_mcp_command(_ctx: &Context) -> Result<(), String> {
    surfpool_mcp::run_server(&McpOptions::default()).await?;
    Ok(())
}

#[cfg(target_os = "linux")]
unsafe extern "C" {
    fn daemon(nochdir: i32, noclose: i32) -> i32;
}

fn handle_command(opts: Opts, ctx: &Context) -> Result<(), String> {
    match opts.command {
        Command::Build(cmd) => handle_build_command(cmd),
        Command::Simnet(mut cmd) => {
            if cmd.runtime.ci {
                cmd.observability.disable_instruction_profiling = true;
                cmd.runtime.no_studio = true;
                cmd.runtime.no_tui = true;
                cmd.observability.log_level = "none".to_string();
            }

            if cmd.runtime.daemon {
                // The only way to support daemon mode on macos is to either:
                // - enforce --offline
                // - set OBJC_DISABLE_INITIALIZE_FORK_SAFETY=YES, which disables fork safety for Objective-C runtime
                // Known issue: https://github.com/firebase/firebase-tools/issues/6628
                // Both of these options are confusing for users, so we just emit a warning and disable daemon mode
                if !cfg!(target_os = "linux") {
                    println!("Daemon mode is only supported on Linux");
                    cmd.runtime.daemon = false;
                } else {
                    cmd.runtime.no_tui = true;
                }
            }

            if !cmd.observability.log_level.eq_ignore_ascii_case("none") {
                setup_logger(
                    &cmd.observability.log_dir,
                    None,
                    "simnet",
                    &cmd.observability.log_level,
                    cmd.runtime.no_tui,
                )?;
            }

            if cmd.runtime.daemon {
                #[cfg(target_os = "linux")]
                unsafe {
                    if daemon(0, 0) != 0 {
                        return Err(format!(
                            "Failed to start surfpool in daemon mode: {}",
                            std::io::Error::last_os_error()
                        ));
                    }
                    info!("Starting surfpool in daemon mode");
                };
            }
            hiro_system_kit::nestable_block_on(simnet::handle_start_local_surfnet_command(cmd, ctx))
        }
        Command::Stop(cmd) => hiro_system_kit::nestable_block_on(handle_stop_command(cmd)),
        Command::Completions(cmd) => {
            hiro_system_kit::nestable_block_on(generate_completion_helpers(cmd))
        }
        Command::Run(cmd) => {
            hiro_system_kit::nestable_block_on(handle_execute_runbook_command(cmd))
        }
        Command::List(cmd) => hiro_system_kit::nestable_block_on(handle_list_command(cmd, ctx)),
        Command::Mcp => hiro_system_kit::nestable_block_on(handle_mcp_command(ctx)),
        Command::Update(cmd) => hiro_system_kit::nestable_block_on(handle_update_command(cmd)),
    }
}

fn cargo_build_sbf_in_cargo_home() -> PathBuf {
    env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(get_home_dir()).join(".cargo"))
        .join("bin")
        .join(format!("cargo-build-sbf{}", env::consts::EXE_SUFFIX))
}

#[cfg(unix)]
fn handle_build_command(cmd: BuildCommand) -> Result<(), String> {
    let error = exec_cargo_build_sbf("cargo-build-sbf", &cmd.cargo_args);
    let error = if error.kind() == std::io::ErrorKind::NotFound {
        exec_cargo_build_sbf(cargo_build_sbf_in_cargo_home(), &cmd.cargo_args)
    } else {
        error
    };

    Err(build_sbf_start_error(error))
}

#[cfg(unix)]
fn exec_cargo_build_sbf(
    executable: impl AsRef<std::ffi::OsStr>,
    cargo_args: &[String],
) -> std::io::Error {
    use std::os::unix::process::CommandExt;

    process::Command::new(executable)
        .args(cargo_args)
        .stdin(process::Stdio::inherit())
        .stdout(process::Stdio::inherit())
        .stderr(process::Stdio::inherit())
        .exec()
}

#[cfg(not(unix))]
fn handle_build_command(cmd: BuildCommand) -> Result<(), String> {
    let status = match run_cargo_build_sbf("cargo-build-sbf", &cmd.cargo_args) {
        Ok(status) => status,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            run_cargo_build_sbf(cargo_build_sbf_in_cargo_home(), &cmd.cargo_args)
                .map_err(build_sbf_start_error)?
        }
        Err(e) => return Err(build_sbf_start_error(e)),
    };

    if !status.success() {
        eprintln!("Error: cargo-build-sbf failed with {status}");
        process::exit(status.code().unwrap_or(1));
    }

    Ok(())
}

#[cfg(not(unix))]
fn run_cargo_build_sbf(
    executable: impl AsRef<std::ffi::OsStr>,
    cargo_args: &[String],
) -> std::io::Result<process::ExitStatus> {
    process::Command::new(executable)
        .args(cargo_args)
        .stdin(process::Stdio::inherit())
        .stdout(process::Stdio::inherit())
        .stderr(process::Stdio::inherit())
        .status()
}

fn build_sbf_start_error(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        "cargo-build-sbf was not found in PATH or CARGO_HOME. Install it with:\n\n  cargo install cargo-build-sbf --force --locked"
            .to_string()
    } else {
        format!("failed to execute cargo-build-sbf: {error}")
    }
}

async fn handle_stop_command(cmd: StopCommand) -> Result<(), String> {
    let rpc_url = cmd.get_stop_rpc_url();
    let response = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| format!("failed to create Surfpool RPC client: {e}"))?
        .post(&rpc_url)
        .json(&serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "exit",
            "params": [],
        }))
        .send()
        .await
        .map_err(|e| format!("failed to connect to Surfpool RPC at {rpc_url}: {e}"))?;

    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("failed to read Surfpool RPC response from {rpc_url}: {e}"))?;

    if !status.is_success() {
        return Err(format!(
            "Surfpool RPC at {rpc_url} returned HTTP {status}: {body}"
        ));
    }

    parse_stop_response(&body)?;
    println!("Surfpool stop requested");
    Ok(())
}

fn parse_stop_response(body: &str) -> Result<(), String> {
    let value = serde_json::from_str::<serde_json::Value>(body)
        .map_err(|e| format!("failed to parse Surfpool RPC response: {e}: {body}"))?;

    if let Some(error) = value.get("error").filter(|error| !error.is_null()) {
        if let Some(message) = error.get("message").and_then(|message| message.as_str()) {
            if message.contains("is currently disabled") {
                return Err(format!(
                    "Surfpool RPC returned error: {message}. The surfnet's cheatcodes are locked; stop it with Ctrl-C or by signalling its process"
                ));
            }
            return Err(format!("Surfpool RPC returned error: {message}"));
        }
        return Err(format!("Surfpool RPC returned error: {error}"));
    }

    if value.get("jsonrpc").and_then(|version| version.as_str()) != Some("2.0")
        || value.get("id").and_then(|id| id.as_i64()) != Some(1)
        || value.get("result").is_none()
    {
        return Err(format!(
            "Surfpool RPC returned an invalid JSON-RPC response: {body}"
        ));
    }

    Ok(())
}

/// The command tree completion scripts are generated from. Subcommands name themselves as bare
/// binaries for their help; a completion script needs each one's path from the root, or it
/// offers none of their arguments.
fn completion_command() -> clap::Command {
    let mut app = Opts::command();
    let names: Vec<String> = app
        .get_subcommands()
        .map(|subcommand| subcommand.get_name().to_string())
        .collect();
    for name in names {
        app = app.mut_subcommand(&name, |subcommand| {
            subcommand.bin_name(format!("surfpool {name}"))
        });
    }
    app
}

async fn generate_completion_helpers(cmd: Completions) -> Result<(), String> {
    let mut app = completion_command();
    let file_name = cmd.shell.file_name("surfpool");
    let mut file = File::create(file_name.clone())
        .map_err(|e| format!("unable to create file {}: {}", file_name, e))?;

    let prev_hook = take_hook();

    set_hook(Box::new(|_| {}));

    if let Err(e) = catch_unwind(AssertUnwindSafe(|| {
        clap_complete::generate(cmd.shell, &mut app, "surfpool", &mut file);
    })) {
        let msg = match () {
            _ if e.downcast_ref::<&'static str>().is_some() => {
                format!(
                    "Completion error: {}",
                    e.downcast_ref::<&'static str>().unwrap()
                )
            }
            _ => {
                format!("Completion generation failed: {e:#?}")
            }
        };
        println!("{msg}");
        process::exit(1);
    }
    set_hook(prev_hook); // restore so other panics still get reported

    println!("{} {}", green!("Created file"), file_name.clone());
    println!("Check your shell's docs for how to enable completions for surfpool.");
    Ok(())
}

async fn handle_list_command(cmd: ListRunbooks, _ctx: &Context) -> Result<(), String> {
    let manifest_location = FileLocation::from_path_string(&cmd.manifest_path)?;
    let manifest = WorkspaceManifest::from_location(&manifest_location)?;
    if manifest.runbooks.is_empty() {
        println!(
            "{}: no runbooks referenced in the txtx.yml manifest.\nRun the command `txtx new` to create a new runbook.",
            yellow!("warning")
        );
        std::process::exit(1);
    }
    println!("{:<35}\t{}", "Name", yellow!("Description"));
    for runbook in manifest.runbooks {
        println!(
            "{:<35}\t{}",
            runbook.name,
            yellow!(format!("{}", runbook.description.unwrap_or("".into())))
        );
    }
    Ok(())
}

pub fn setup_logger(
    log_dir: &str,
    environment_selector: Option<&str>,
    filename: &str,
    log_filter: &str,
    log_to_stdout: bool,
) -> Result<(), String> {
    let log_location = {
        let mut log_location = FileLocation::from_path_string(log_dir)?;
        if let Some(env) = environment_selector {
            log_location.append_path(env)?;
        }
        let timestamp = chrono::Local::now()
            .format("%Y-%m-%d--%H-%M-%S")
            .to_string();
        let filename = format!("{}_{}.log", filename, timestamp);
        log_location.append_path(&filename)?;

        if !log_location.exists() {
            log_location
                .create_dir_and_file()
                .map_err(|e| format!("Failed to create log file {}: {}", log_location, e))?;
        }
        log_location
    };

    let log_filter = match log_filter.into() {
        LogLevel::Info => log::LevelFilter::Info,
        LogLevel::Warn => log::LevelFilter::Warn,
        LogLevel::Error => log::LevelFilter::Error,
        LogLevel::Debug => log::LevelFilter::Debug,
        LogLevel::Trace => log::LevelFilter::Trace,
    };

    let colors = ColoredLevelConfig::new()
        .info(Color::Green)
        .warn(Color::Yellow)
        .error(Color::Red)
        .debug(Color::Blue)
        .trace(Color::White);

    // File branch: full format, no filtering
    let file_config = fern::Dispatch::new()
        .format(|out, message, record| {
            out.finish(format_args!(
                "[{} {} {}] {}",
                Local::now().format("%Y-%m-%d--%H-%M-%S"),
                record.level(),
                record.target(),
                message
            ))
        })
        .chain(
            fern::log_file(log_location.to_string())
                .map_err(|e| format!("Failed to create log file: {}", e))?,
        );

    // Stdout branch: filtered to only txtx/surfopol target, minimal + colored format
    let stdout_config = fern::Dispatch::new()
        .filter(|metadata| {
            metadata.target().starts_with("txtx") || metadata.target().starts_with("surfpool")
        })
        .format(move |out, message, record| {
            out.finish(format_args!(
                "{} {} {}",
                Local::now().format("%b %d %H:%M:%S%.3f"),
                colors.color(record.level()),
                message
            ))
        })
        .chain(std::io::stdout());

    let mut builder = fern::Dispatch::new().level(log_filter).chain(file_config);

    if log_to_stdout {
        builder = builder.chain(stdout_config)
    }

    builder
        .apply()
        .map_err(|e| format!("Failed to initialize logger: {}", e))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bash_completion_offers_the_start_arguments() {
        let mut script = Vec::new();
        clap_complete::generate(
            Shell::Bash,
            &mut completion_command(),
            "surfpool",
            &mut script,
        );
        let script = String::from_utf8(script).unwrap();
        // The case `surfpool start` enters, then the options that case offers.
        let lines: Vec<&str> = script.lines().map(str::trim).collect();
        let entered = lines
            .iter()
            .position(|line| *line == "surfpool,start)")
            .expect("a start transition");
        let name = lines[entered + 1]
            .strip_prefix("cmd=\"")
            .and_then(|rest| rest.strip_suffix('"'))
            .expect("the start case name");
        let section = lines
            .iter()
            .position(|line| *line == format!("{name})"))
            .expect("a start section");
        let opts = lines[section..]
            .iter()
            .find(|line| line.starts_with("opts="))
            .expect("start options");
        for flag in ["--rpc-url", "--port", "--no-tui"] {
            assert!(
                opts.split(['"', ' ']).any(|word| word == flag),
                "{flag} missing from {opts}"
            );
        }
    }

    fn start_long_help() -> String {
        let mut command = Opts::command();
        let start = command
            .find_subcommand_mut("start")
            .expect("start subcommand should be registered");
        let mut buffer = Vec::new();
        start
            .write_long_help(&mut buffer)
            .expect("start help should render");
        String::from_utf8(buffer).expect("help should be utf8")
    }

    fn parse_start(args: &[&str]) -> StartSimnet {
        match Opts::try_parse_from(args)
            .expect("start args should parse")
            .command
        {
            Command::Simnet(cmd) => cmd,
            command => panic!("expected start command, got {command:?}"),
        }
    }

    fn parse_stop(args: &[&str]) -> StopCommand {
        match Opts::try_parse_from(args)
            .expect("stop args should parse")
            .command
        {
            Command::Stop(cmd) => cmd,
            command => panic!("expected stop command, got {command:?}"),
        }
    }

    #[test]
    fn start_help_groups_related_flags() {
        let help = start_long_help();

        for heading in [
            "Network & Ports",
            "Project & Deployment",
            "Accounts & State",
            "Runtime & UI",
            "SVM Behavior",
            "Observability & Performance",
        ] {
            assert!(help.contains(heading), "missing heading {heading}");
        }

        for flag in [
            "--rpc-url <RPC_URL>",
            "--runbook <RUNBOOK>",
            "--airdrop <PUBKEY>",
            "--no-tui",
            "--feature <FEATURE_PUBKEY>",
            "--geyser-plugin-config <PLUGIN_CONFIG_PATH>",
        ] {
            assert!(help.contains(flag), "missing flag {flag}");
        }

        assert!(!help.contains("--subgraph-db"));
        assert!(help.contains("Examples:"));
        assert!(help.contains("surfpool start --network devnet"));
    }

    #[test]
    fn start_parser_keeps_existing_repeated_flags_and_defaults() {
        let default_cmd = parse_start(&["surfpool", "start"]);
        assert_eq!(default_cmd.project.runbooks, vec![DEFAULT_RUNBOOK]);

        let cmd = parse_start(&[
            "surfpool",
            "start",
            "--airdrop",
            "5cQvx11111111111111111111111111111111111111",
            "--airdrop",
            "5cQvy11111111111111111111111111111111111111",
            "--runbook",
            "deploy",
            "--runbook",
            "seed",
        ]);

        assert_eq!(
            cmd.accounts.airdrop_addresses,
            vec![
                "5cQvx11111111111111111111111111111111111111",
                "5cQvy11111111111111111111111111111111111111",
            ]
        );
        assert_eq!(cmd.project.runbooks, vec!["deploy", "seed"]);
    }

    #[test]
    fn strict_snapshot_requires_snapshot_and_reaches_config() {
        let err = Opts::try_parse_from(["surfpool", "start", "--strict-snapshot"])
            .expect_err("strict snapshot requires a snapshot file");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);

        let default_cmd = parse_start(&["surfpool", "start"]);
        assert!(
            !default_cmd
                .simnet_config(vec![], BTreeMap::new())
                .strict_snapshot
        );
        let cmd = parse_start(&[
            "surfpool",
            "start",
            "--snapshot",
            "snapshot.json",
            "--strict-snapshot",
        ]);
        assert!(cmd.simnet_config(vec![], BTreeMap::new()).strict_snapshot);
    }

    #[test]
    fn start_parser_keeps_rpc_network_conflict() {
        let err = Opts::try_parse_from([
            "surfpool",
            "start",
            "--rpc-url",
            "https://api.mainnet-beta.solana.com",
            "--network",
            "devnet",
        ])
        .expect_err("rpc-url and network should conflict");

        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn start_parser_passes_genesis_hash_to_the_simnet() {
        let mainnet = "5eykt4UsFv8P8NJdTREpY1vzqKqZKvdpKuc147dw2N9d";
        let cmd = parse_start(&["surfpool", "start", "--offline", "--genesis-hash", mainnet]);

        assert_eq!(
            cmd.simnet_config(vec![], BTreeMap::new()).genesis_hash,
            Some(mainnet.parse().unwrap())
        );
        assert_eq!(
            parse_start(&["surfpool", "start"])
                .simnet_config(vec![], BTreeMap::new())
                .genesis_hash,
            None
        );
    }

    #[test]
    fn start_parser_accepts_hidden_deprecated_subgraph_db() {
        let cmd = parse_start(&["surfpool", "start", "--subgraph-db", "./legacy.sqlite"]);
        assert_eq!(cmd.subgraph_db.as_deref(), Some("./legacy.sqlite"));
    }

    #[test]
    fn stop_parser_requires_an_explicit_target() {
        let err = Opts::try_parse_from(["surfpool", "stop"])
            .expect_err("stop should require a port or RPC URL");

        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn stop_parser_uses_default_host_with_port() {
        let cmd = parse_stop(&["surfpool", "stop", "--port", "8899"]);

        assert_eq!(
            cmd.get_stop_rpc_url(),
            format!("http://{DEFAULT_NETWORK_HOST}:{DEFAULT_RPC_PORT}")
        );
    }

    #[test]
    fn stop_parser_accepts_custom_host_and_port() {
        let cmd = parse_stop(&["surfpool", "stop", "--host", "0.0.0.0", "--port", "8898"]);

        assert_eq!(cmd.get_stop_rpc_url(), "http://0.0.0.0:8898");
    }

    #[test]
    fn stop_parser_accepts_custom_rpc_url() {
        let cmd = parse_stop(&["surfpool", "stop", "--rpc-url", "http://localhost:1234/"]);

        assert_eq!(cmd.get_stop_rpc_url(), "http://localhost:1234");
    }

    #[test]
    fn stop_parser_rejects_mixed_target_options() {
        let err = Opts::try_parse_from([
            "surfpool",
            "stop",
            "--port",
            "8899",
            "--rpc-url",
            "http://localhost:1234",
        ])
        .expect_err("RPC URL and host/port options should conflict");

        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn parse_stop_response_accepts_success() {
        parse_stop_response(r#"{"jsonrpc":"2.0","result":null,"id":1}"#)
            .expect("successful response should parse");
    }

    #[test]
    fn parse_stop_response_reports_rpc_error_message() {
        let err = parse_stop_response(
            r#"{"jsonrpc":"2.0","error":{"code":-32601,"message":"Method not found"},"id":1}"#,
        )
        .expect_err("rpc error should fail");

        assert_eq!(err, "Surfpool RPC returned error: Method not found");
    }

    #[test]
    fn parse_stop_response_reports_invalid_json() {
        let err = parse_stop_response("not json").expect_err("invalid json should fail");

        assert!(err.contains("failed to parse Surfpool RPC response"));
    }

    #[test]
    fn parse_stop_response_rejects_non_rpc_json() {
        let err = parse_stop_response(r#"{"status":"ok"}"#).expect_err("non-RPC json should fail");

        assert_eq!(
            err,
            r#"Surfpool RPC returned an invalid JSON-RPC response: {"status":"ok"}"#
        );
    }

    #[test]
    fn parse_stop_response_rejects_rpc_response_without_result() {
        let err = parse_stop_response(r#"{"jsonrpc":"2.0","id":1}"#)
            .expect_err("RPC response without result should fail");

        assert_eq!(
            err,
            r#"Surfpool RPC returned an invalid JSON-RPC response: {"jsonrpc":"2.0","id":1}"#
        );
    }
}
