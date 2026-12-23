use std::{
    collections::BTreeMap,
    net::TcpListener,
    path::{Path, PathBuf},
    str::FromStr,
    thread::sleep,
    time::{Duration, Instant},
};

use base64::{Engine, prelude::BASE64_STANDARD};
use crossbeam_channel::{Receiver, Sender};
use solana_account_decoder_client_types::UiAccount;
use solana_commitment_config::CommitmentConfig;
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_rpc_client::rpc_client::RpcClient;
use solana_signer::Signer;
use surfpool_core::surfnet::{
    locker::SurfnetSvmLocker,
    remote::SurfnetRemoteClient,
    svm::{SurfnetSvm, SurfnetSvmConfig},
};
use surfpool_types::{
    AccountSnapshot, BlockProductionMode, CheatcodeFilter, DEFAULT_PROFILING_MAP_CAPACITY,
    RpcConfig, SimnetCommand, SimnetConfig, SimnetEvent, SurfpoolConfig, SvmFeatureConfig,
};

use crate::{
    Cheatcodes, Vm,
    error::{SurfnetError, SurfnetResult},
};

/// Builder for configuring a [`Surfnet`] instance before starting it.
///
/// ```rust
/// use surfpool_sdk::{Surfnet, BlockProductionMode};
///
/// # async fn example() {
/// let surfnet = Surfnet::builder()
///     .offline(true)
///     .block_production_mode(BlockProductionMode::Transaction)
///     .skip_blockhash_check(true)
///     .airdrop_sol(10_000_000_000)
///     .start()
///     .await
///     .unwrap();
/// # }
/// ```
pub struct SurfnetBuilder {
    offline_mode: bool,
    remote_rpc_url: Option<String>,
    block_production_mode: BlockProductionMode,
    slot_time_ms: u64,
    airdrop_addresses: Vec<Pubkey>,
    airdrop_lamports: u64,
    skip_blockhash_check: bool,
    payer: Option<Keypair>,
    feature_config: SvmFeatureConfig,
    cheatcode_lock: Option<CheatcodeFilter>,
    secret_path: Option<String>,
    snapshots: Vec<SnapshotSource>,
    instruction_profiling: bool,
    max_profiles: usize,
    rpc_port: u16,
    ws_port: u16,
}

/// Accounts to preload at startup, in the order they were added to the builder.
enum SnapshotSource {
    Accounts(BTreeMap<String, Option<AccountSnapshot>>),
    File(PathBuf),
    AccountDir(PathBuf),
}

/// One account file in the format written by `solana account --output json`
/// and loaded by `solana-test-validator --account-dir`.
#[derive(serde::Deserialize)]
struct KeyedAccountFile {
    pubkey: String,
    account: UiAccount,
}

impl Default for SurfnetBuilder {
    fn default() -> Self {
        Self {
            offline_mode: true,
            remote_rpc_url: None,
            block_production_mode: BlockProductionMode::Transaction,
            slot_time_ms: 1,
            airdrop_addresses: vec![],
            airdrop_lamports: 10_000_000_000, // 10 SOL
            skip_blockhash_check: false,
            payer: None,
            feature_config: SvmFeatureConfig::default(),
            cheatcode_lock: None,
            secret_path: None,
            snapshots: vec![],
            instruction_profiling: true,
            max_profiles: DEFAULT_PROFILING_MAP_CAPACITY,
            rpc_port: 0,
            ws_port: 0,
        }
    }
}

impl SurfnetBuilder {
    /// Profile every instruction of every transaction. Default: `true`.
    ///
    /// Each profile re-executes the transaction instruction by instruction
    /// and keeps the accounts it touched before and after. That is what
    /// `surfnet_getTransactionProfile` serves, and it costs CPU and memory
    /// per transaction: turn it off for surfnets that run many transactions
    /// over large accounts.
    pub fn instruction_profiling(mut self, enabled: bool) -> Self {
        self.instruction_profiling = enabled;
        self
    }

    /// How many transaction profiles to keep, executed and simulated each,
    /// oldest dropped first. Default: [`DEFAULT_PROFILING_MAP_CAPACITY`].
    /// At least 1.
    pub fn max_profiles(mut self, max: usize) -> Self {
        self.max_profiles = max.max(1);
        self
    }

    /// Run in offline mode (no mainnet RPC fallback). Default: `true`.
    pub fn offline(mut self, offline: bool) -> Self {
        self.offline_mode = offline;
        self
    }

    /// Set a remote RPC URL for account fallback (implies `offline(false)`).
    pub fn remote_rpc_url(mut self, url: impl Into<String>) -> Self {
        self.remote_rpc_url = Some(url.into());
        self.offline_mode = false;
        self
    }

    /// How blocks are produced. Default: `Transaction` (advance on each tx).
    pub fn block_production_mode(mut self, mode: BlockProductionMode) -> Self {
        self.block_production_mode = mode;
        self
    }

    /// Slot time in milliseconds. Default: `1` (fast for tests).
    pub fn slot_time_ms(mut self, ms: u64) -> Self {
        self.slot_time_ms = ms;
        self
    }

    /// Additional addresses to airdrop SOL to at startup.
    pub fn airdrop_addresses(mut self, addresses: Vec<Pubkey>) -> Self {
        self.airdrop_addresses = addresses;
        self
    }

    /// Amount of lamports to airdrop to the payer (and additional addresses) at startup.
    /// Default: 10 SOL.
    pub fn airdrop_sol(mut self, lamports: u64) -> Self {
        self.airdrop_lamports = lamports;
        self
    }

    /// Skip blockhash validation for all transactions in this surfnet instance.
    pub fn skip_blockhash_check(mut self, skip: bool) -> Self {
        self.skip_blockhash_check = skip;
        self
    }

    /// Use a specific keypair as the payer. If not set, a random one is generated.
    pub fn payer(mut self, keypair: Keypair) -> Self {
        self.payer = Some(keypair);
        self
    }

    /// Enable an SVM feature gate at startup. Mirrors the CLI's `--feature` flag.
    pub fn enable_feature(mut self, feature: Pubkey) -> Self {
        self.feature_config = self.feature_config.enable(feature);
        self
    }

    /// Disable an SVM feature gate at startup. Mirrors the CLI's `--disable-feature` flag.
    pub fn disable_feature(mut self, feature: Pubkey) -> Self {
        self.feature_config = self.feature_config.disable(feature);
        self
    }

    /// Replace the feature config wholesale. Default: [`SvmFeatureConfig::default_mainnet_features`].
    pub fn feature_config(mut self, config: SvmFeatureConfig) -> Self {
        self.feature_config = config;
        self
    }

    /// Lock cheatcodes before the surfnet accepts its first request, as if
    /// by `surfnet_disableCheatcode` with `{"lockout": true}`. Nothing can
    /// unlock them.
    ///
    /// [`CheatcodeFilter::all`] locks the whole surfnet: every `surfnet_*`
    /// method, `requestAirdrop`, the `snapshotSubscribe` WebSocket import,
    /// and the admin methods that stop the surfnet or load plugins, so it behaves like a plain validator RPC for every
    /// client. [`CheatcodeFilter::list`] locks only those methods, which may be
    /// `surfnet_*` methods or the non-`surfnet_*` methods above;
    /// [`Self::start`] fails with [`SurfnetError::Startup`] if one of them
    /// can't be locked.
    ///
    /// Startup airdrops (the payer, [`Self::airdrop_addresses`]) still land,
    /// and [`Surfnet::stop`] still works: neither goes through RPC. To set up
    /// state with cheatcodes first, leave this off and call
    /// [`Cheatcodes::lock`] once setup is done.
    ///
    /// ```rust
    /// use surfpool_sdk::{CheatcodeFilter, Surfnet};
    ///
    /// # async fn example() {
    /// let sandbox = Surfnet::builder()
    ///     .lock_cheatcodes(CheatcodeFilter::all())
    ///     .start()
    ///     .await
    ///     .unwrap();
    /// # }
    /// ```
    pub fn lock_cheatcodes(mut self, cheatcodes: CheatcodeFilter) -> Self {
        self.cheatcode_lock = Some(cheatcodes);
        self
    }

    /// Serve RPC only at `/<secret>`, on both the HTTP and WebSocket ports.
    /// Requests to any other path get a 404 before any method runs, so a
    /// process that can reach the port but doesn't know the secret can't
    /// call the surfnet at all, standard methods included. [`Surfnet::rpc_url`]
    /// and [`Surfnet::ws_url`] carry the path, so everything built from them
    /// (including [`Surfnet::cheatcodes`]) keeps working.
    ///
    /// Use a long random secret: it's the only thing that keeps the port private.
    pub fn secret_path(mut self, secret: impl Into<String>) -> Self {
        self.secret_path = Some(secret.into());
        self
    }

    /// Preload accounts at startup, in the format returned by the
    /// `surfnet_exportSnapshot` RPC method. Mirrors the CLI's `--snapshot` flag.
    ///
    /// Keys are base58 pubkeys. A `None` value fetches the account from the
    /// remote RPC, so it is skipped when running offline. Can be called
    /// multiple times, together with [`Self::snapshot_file`] and
    /// [`Self::account_dir`]: when two snapshots hold the same pubkey, the
    /// one added last wins. A snapshot
    /// also wins over startup airdrops: restoring the payer, or one of
    /// [`Self::airdrop_addresses`], keeps the restored balance.
    pub fn snapshot(mut self, accounts: BTreeMap<String, Option<AccountSnapshot>>) -> Self {
        self.snapshots.push(SnapshotSource::Accounts(accounts));
        self
    }

    /// Preload accounts at startup from a JSON file written from the
    /// `surfnet_exportSnapshot` RPC output. Mirrors the CLI's `--snapshot` flag.
    ///
    /// The file is read when [`Self::start`] runs, which returns
    /// [`SurfnetError::Startup`] if it can't be read or parsed. See
    /// [`Self::snapshot`] for how multiple snapshots are merged.
    pub fn snapshot_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.snapshots.push(SnapshotSource::File(path.into()));
        self
    }

    /// Preload every `*.json` account file in a directory, in the format
    /// written by `solana account --output json`. Mirrors
    /// `solana-test-validator --account-dir`, so a surfnet can start from the
    /// same fixtures as a test validator.
    ///
    /// The directory is read when [`Self::start`] runs, which returns
    /// [`SurfnetError::Startup`] if it or one of its account files can't be
    /// read or parsed. It merges with [`Self::snapshot`] and
    /// [`Self::snapshot_file`] in the order they were added.
    pub fn account_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.snapshots.push(SnapshotSource::AccountDir(path.into()));
        self
    }

    /// Port for the HTTP RPC server. Default: `0`, a free port picked at
    /// startup. A fixed port lets clients that expect a validator on
    /// `8899` connect without configuration; [`Self::start`] returns
    /// [`SurfnetError::Aborted`] if it is already in use.
    pub fn rpc_port(mut self, port: u16) -> Self {
        self.rpc_port = port;
        self
    }

    /// Port for the WebSocket RPC server. Default: `0`, a free port picked
    /// at startup. See [`Self::rpc_port`].
    pub fn ws_port(mut self, port: u16) -> Self {
        self.ws_port = port;
        self
    }

    /// Start the surfnet with the configured options.
    pub async fn start(self) -> SurfnetResult<Surfnet> {
        let SurfnetBuilder {
            offline_mode,
            remote_rpc_url,
            block_production_mode,
            slot_time_ms,
            airdrop_addresses,
            airdrop_lamports,
            skip_blockhash_check,
            payer,
            feature_config,
            cheatcode_lock,
            secret_path,
            snapshots,
            instruction_profiling,
            max_profiles,
            rpc_port,
            ws_port,
        } = self;
        // The remote a surfnet's VM fetches missing accounts from, as its
        // runloop does: the given RPC, mainnet's by default.
        let remote = match offline_mode {
            true => None,
            false => {
                let url = remote_rpc_url
                    .clone()
                    .unwrap_or_else(|| surfpool_types::DEFAULT_MAINNET_RPC_URL.to_string());
                Some(SurfnetRemoteClient::try_new(&url).map_err(|e| {
                    SurfnetError::Startup(format!("remote RPC client for {url}: {e}"))
                })?)
            }
        };
        if let Some(lock) = &cheatcode_lock {
            lock.validate()
                .map_err(|e| SurfnetError::Startup(format!("cannot lock cheatcodes: {e}")))?;
        }
        let rpc_secret = RpcConfig {
            secret_path: secret_path.clone(),
            ..Default::default()
        };
        rpc_secret
            .validate_secret_path()
            .map_err(SurfnetError::Startup)?;
        let payer = payer.unwrap_or_else(Keypair::new);
        let snapshot = merge_snapshots(snapshots)?;

        let bind_port = port_or_free(rpc_port)?;
        let ws_port = port_or_free(ws_port)?;
        let bind_host = "127.0.0.1".to_string();

        let mut startup_airdrop_addresses = vec![payer.pubkey()];
        startup_airdrop_addresses.extend(airdrop_addresses);
        // Startup airdrops land before the snapshot loads, so an address the
        // snapshot restores keeps its restored balance: only wait for the rest.
        let startup_airdrop_addresses_for_rpc: Vec<Pubkey> = startup_airdrop_addresses
            .iter()
            .filter(|address| !matches!(snapshot.get(&address.to_string()), Some(Some(_))))
            .copied()
            .collect();

        // The default StartupPlanner::Runloop makes the runloop seal an empty
        // startup plan before announcing Ready, so wait_for_ready below
        // implies a publicly ready surfnet (getSurfnetInfo reports phase
        // ready with no pending compat entry).
        let surfpool_config = SurfpoolConfig {
            simnets: vec![SimnetConfig {
                offline_mode,
                remote_rpc_url,
                slot_time: slot_time_ms,
                block_production_mode,
                airdrop_addresses: startup_airdrop_addresses,
                airdrop_token_amount: airdrop_lamports,
                skip_blockhash_check,
                snapshot,
                instruction_profiling_enabled: instruction_profiling,
                max_profiles,
                ..Default::default()
            }],
            rpc: RpcConfig {
                bind_host: bind_host.clone(),
                bind_port,
                ws_port,
                cheatcode_lock,
                secret_path,
                ..Default::default()
            },
            ..Default::default()
        };

        let path = rpc_secret.secret_path_prefix();
        let rpc_url = format!("http://{bind_host}:{bind_port}{path}");
        let ws_url = format!("ws://{bind_host}:{ws_port}{path}");

        let svm_config = SurfnetSvmConfig {
            surfnet_id: surfpool_config.simnets[0].surfnet_id.clone(),
            slot_time: surfpool_config.simnets[0].slot_time,
            instruction_profiling_enabled: surfpool_config.simnets[0].instruction_profiling_enabled,
            max_profiles: surfpool_config.simnets[0].max_profiles,
            log_bytes_limit: surfpool_config.simnets[0].log_bytes_limit,
            feature_config,
            skip_blockhash_check,
        };
        let (surfnet_svm, simnet_events_rx, geyser_events_rx) = SurfnetSvm::new(svm_config)
            .map_err(|e| SurfnetError::Runtime(format!("failed to initialize Surfnet SVM: {e}")))?;
        let (simnet_commands_tx, simnet_commands_rx) = crossbeam_channel::unbounded();

        let svm_locker = SurfnetSvmLocker::new(surfnet_svm);
        let svm_locker_clone = svm_locker.clone();
        let simnet_commands_tx_clone = simnet_commands_tx.clone();
        let simnet_events_tx = svm_locker.simnet_events_tx();

        let _handle = std::thread::Builder::new()
            .name("surfnet-sdk".into())
            .spawn(move || {
                let future = surfpool_core::runloops::start_local_surfnet_runloop(
                    svm_locker_clone,
                    surfpool_config,
                    simnet_commands_tx_clone,
                    simnet_commands_rx,
                    geyser_events_rx,
                );
                if let Err(e) = hiro_system_kit::nestable_block_on(future) {
                    log::error!("Surfnet exited with error: {e}");
                    // Unblocks wait_for_ready when the runloop fails before
                    // CoreStarted, such as on a port already in use.
                    simnet_events_tx.aborted(e.to_string());
                }
            })
            .map_err(|e| SurfnetError::Runtime(e.to_string()))?;

        // Wait for the runtime to signal ready
        wait_for_ready(&simnet_events_rx)?;
        wait_for_startup_airdrops(
            &rpc_url,
            &startup_airdrop_addresses_for_rpc,
            airdrop_lamports,
        )?;

        Ok(Surfnet {
            rpc_url,
            ws_url,
            payer,
            simnet_commands_tx,
            simnet_events_rx,
            svm_locker,
            remote,
            instance_id: uuid::Uuid::new_v4().to_string(),
            stopped: false,
        })
    }
}

/// A running Surfpool instance with RPC/WS endpoints, on dynamic ports by default.
///
/// Provides:
/// - Pre-funded payer keypair
/// - [`RpcClient`] connected to the local instance
/// - [`Cheatcodes`] for direct state manipulation (fund accounts, set token balances, etc.)
///
/// The instance is shut down when dropped.
pub struct Surfnet {
    rpc_url: String,
    ws_url: String,
    payer: Keypair,
    simnet_commands_tx: Sender<SimnetCommand>,
    simnet_events_rx: Receiver<SimnetEvent>,
    svm_locker: SurfnetSvmLocker,
    /// Where [`Vm::fetch_transaction_accounts`] fetches from, when online.
    remote: Option<SurfnetRemoteClient>,
    instance_id: String,
    stopped: bool,
}

impl Surfnet {
    /// Start a surfnet with default settings (offline, transaction-mode blocks, 10 SOL payer).
    pub async fn start() -> SurfnetResult<Self> {
        SurfnetBuilder::default().start().await
    }

    /// Create a builder for custom configuration.
    pub fn builder() -> SurfnetBuilder {
        SurfnetBuilder::default()
    }

    /// The HTTP RPC URL (e.g. `http://127.0.0.1:12345`).
    pub fn rpc_url(&self) -> &str {
        &self.rpc_url
    }

    /// The WebSocket URL (e.g. `ws://127.0.0.1:12346`).
    pub fn ws_url(&self) -> &str {
        &self.ws_url
    }

    /// Create a new [`RpcClient`] connected to this surfnet.
    pub fn rpc_client(&self) -> RpcClient {
        RpcClient::new(&self.rpc_url)
    }

    /// The pre-funded payer keypair.
    pub fn payer(&self) -> &Keypair {
        &self.payer
    }

    /// The surfnet's SVM, reached directly rather than over RPC: estimates,
    /// account reads and writes, the clock and snapshots without a round
    /// trip ([`crate::vm`]).
    pub fn vm(&self) -> Vm<'_> {
        Vm {
            locker: &self.svm_locker,
            remote: self.remote.as_ref(),
        }
    }

    /// Access cheatcode helpers for direct state manipulation.
    pub fn cheatcodes(&self) -> Cheatcodes<'_> {
        Cheatcodes::new(&self.rpc_url)
    }

    /// Slots that arrived late, in [`BlockProductionMode::Clock`]: clock ticks
    /// coalesced because block production fell behind (a starved CPU, a host
    /// that slept). The chain stretched instead of bursting, so clients still
    /// saw every slot, but each of those slots lasted longer than the slot
    /// time. Read it before and after a run: a non-zero difference means the
    /// run's timing was degraded and wall-clock-sensitive results may differ.
    pub fn coalesced_slots(&self) -> u64 {
        self.svm_locker.with_svm_reader(|svm| {
            svm.coalesced_slots
                .load(std::sync::atomic::Ordering::Relaxed)
        })
    }

    /// Get a reference to the simnet events receiver for observing runtime events.
    pub fn events(&self) -> &Receiver<SimnetEvent> {
        &self.simnet_events_rx
    }

    /// Send a command to the simnet runtime.
    pub fn send_command(&self, command: SimnetCommand) -> SurfnetResult<()> {
        self.simnet_commands_tx
            .send(command)
            .map_err(|e| SurfnetError::Runtime(format!("failed to send command: {e}")))
    }

    /// The unique instance ID for this surfnet.
    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    /// Gracefully shut down the surfnet, closing the HTTP + WebSocket RPC
    /// servers and freeing their ports.
    ///
    /// Blocks until both RPC servers acknowledge shutdown or the timeout
    /// elapses. Returns an error if shutdown is not confirmed within the
    /// timeout (the port may still be bound) — callers that need a
    /// guaranteed-free port should treat this as fatal. On success, the
    /// instance is marked stopped and subsequent calls are a no-op.
    ///
    /// Note: this drains the simnet events channel while waiting. Don't call
    /// `events()` / `drain_events()` concurrently from another thread or
    /// shutdown acknowledgements may be lost, causing this call to time out.
    pub fn stop(&mut self) -> SurfnetResult<()> {
        if self.stopped {
            return Ok(());
        }

        self.simnet_commands_tx
            .send(SimnetCommand::Terminate(None))
            .map_err(|e| SurfnetError::Runtime(format!("failed to send terminate command: {e}")))?;

        let timeout = Duration::from_secs(5);
        let deadline = Instant::now() + timeout;
        let mut shutdowns_seen = 0;
        while shutdowns_seen < 2 {
            let remaining = match deadline.checked_duration_since(Instant::now()) {
                Some(d) => d,
                None => break,
            };
            match self.simnet_events_rx.recv_timeout(remaining) {
                Ok(SimnetEvent::Shutdown) => shutdowns_seen += 1,
                Ok(_) => continue,
                Err(_) => break,
            }
        }

        if shutdowns_seen < 2 {
            return Err(SurfnetError::Runtime(format!(
                "surfnet shutdown not confirmed within {timeout:?}: {shutdowns_seen} of 2 RPC servers acknowledged. The port may still be bound."
            )));
        }

        self.stopped = true;
        Ok(())
    }
}

impl Drop for Surfnet {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.simnet_commands_tx.send(SimnetCommand::Terminate(None));
        }
    }
}

fn merge_snapshots(
    sources: Vec<SnapshotSource>,
) -> SurfnetResult<BTreeMap<String, Option<AccountSnapshot>>> {
    let mut merged = BTreeMap::new();
    for source in sources {
        let accounts = match source {
            SnapshotSource::Accounts(accounts) => accounts,
            SnapshotSource::File(path) => {
                let contents = std::fs::read_to_string(&path).map_err(|e| {
                    SurfnetError::Startup(format!(
                        "failed to read snapshot file '{}': {e}",
                        path.display()
                    ))
                })?;
                serde_json::from_str(&contents).map_err(|e| {
                    SurfnetError::Startup(format!(
                        "failed to parse snapshot file '{}': {e}",
                        path.display()
                    ))
                })?
            }
            SnapshotSource::AccountDir(dir) => read_account_dir(&dir)?,
        };
        merged.extend(accounts);
    }
    Ok(merged)
}

fn read_account_dir(dir: &Path) -> SurfnetResult<BTreeMap<String, Option<AccountSnapshot>>> {
    let entries = std::fs::read_dir(dir).map_err(|e| {
        SurfnetError::Startup(format!(
            "failed to read account dir '{}': {e}",
            dir.display()
        ))
    })?;
    let mut paths = entries
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| {
            SurfnetError::Startup(format!(
                "failed to read account dir '{}': {e}",
                dir.display()
            ))
        })?;
    paths.retain(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "json"));
    paths.sort();

    let mut accounts = BTreeMap::new();
    for path in paths {
        let startup_error =
            |e: String| SurfnetError::Startup(format!("account file '{}': {e}", path.display()));
        let contents = std::fs::read_to_string(&path).map_err(|e| startup_error(e.to_string()))?;
        let KeyedAccountFile { pubkey, account } =
            serde_json::from_str(&contents).map_err(|e| startup_error(e.to_string()))?;
        Pubkey::from_str(&pubkey).map_err(|e| startup_error(format!("invalid pubkey: {e}")))?;
        Pubkey::from_str(&account.owner)
            .map_err(|e| startup_error(format!("invalid owner: {e}")))?;
        let data = account.data.decode().ok_or_else(|| {
            startup_error("account data must be base58, base64 or base64+zstd encoded".into())
        })?;
        accounts.insert(
            pubkey,
            Some(AccountSnapshot::new(
                account.lamports,
                account.owner,
                account.executable,
                account.rent_epoch,
                BASE64_STANDARD.encode(data),
                None,
            )),
        );
    }
    Ok(accounts)
}

fn port_or_free(port: u16) -> SurfnetResult<u16> {
    if port == 0 { get_free_port() } else { Ok(port) }
}

fn get_free_port() -> SurfnetResult<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|e| SurfnetError::PortAllocation(e.to_string()))?;
    let port = listener
        .local_addr()
        .map_err(|e| SurfnetError::PortAllocation(e.to_string()))?
        .port();
    drop(listener);
    Ok(port)
}

fn wait_for_ready(events_rx: &Receiver<SimnetEvent>) -> SurfnetResult<()> {
    loop {
        match events_rx.recv() {
            Ok(SimnetEvent::CoreStarted(_)) => return Ok(()),
            Ok(SimnetEvent::Aborted(err)) => return Err(SurfnetError::Aborted(err)),
            Ok(SimnetEvent::Shutdown) => {
                return Err(SurfnetError::Aborted(
                    "surfnet shut down during startup".into(),
                ));
            }
            Ok(_) => continue,
            Err(e) => {
                return Err(SurfnetError::Startup(format!(
                    "events channel closed unexpectedly: {e}"
                )));
            }
        }
    }
}

fn wait_for_startup_airdrops(
    rpc_url: &str,
    addresses: &[Pubkey],
    expected_lamports: u64,
) -> SurfnetResult<()> {
    let rpc_client = RpcClient::new(rpc_url.to_string());
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut last_error = None;
    let mut last_balances = vec![];

    while Instant::now() < deadline {
        last_balances.clear();
        let mut all_match = true;

        for address in addresses {
            match rpc_client.get_balance_with_commitment(address, CommitmentConfig::processed()) {
                Ok(response) => {
                    last_balances.push((address.to_string(), response.value));
                    if response.value != expected_lamports {
                        all_match = false;
                    }
                }
                Err(err) => {
                    last_error = Some(err.to_string());
                    all_match = false;
                    break;
                }
            }
        }

        if all_match {
            return Ok(());
        }

        sleep(Duration::from_millis(25));
    }

    let balance_summary = if last_balances.is_empty() {
        "no balances observed".to_string()
    } else {
        last_balances
            .iter()
            .map(|(address, balance)| format!("{address}={balance}"))
            .collect::<Vec<_>>()
            .join(", ")
    };

    Err(SurfnetError::Startup(format!(
        "startup balances not visible over RPC within timeout (expected {expected_lamports}); last balances: {balance_summary}; last error: {}",
        last_error.unwrap_or_else(|| "none".to_string())
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn surfnet_builder_skip_blockhash_check_defaults_to_false() {
        let builder = SurfnetBuilder::default();
        assert!(!builder.skip_blockhash_check);
    }

    #[test]
    fn surfnet_builder_skip_blockhash_check_setter_updates_builder() {
        let builder = SurfnetBuilder::default().skip_blockhash_check(true);
        assert!(builder.skip_blockhash_check);
    }
}
