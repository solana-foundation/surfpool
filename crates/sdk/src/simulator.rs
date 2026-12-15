//! An in-process simulator: a surfnet's SVM with no runloop, no RPC or
//! WebSocket server and no block production, driven by direct calls.
//!
//! A [`Surfnet`](crate::Surfnet) is reached over JSON-RPC: a simulation is
//! serialized, sent over HTTP, decoded, its accounts resolved (fetched
//! from the remote when online), run once for preflight and once more for
//! the result. That costs milliseconds an application deciding in the
//! same slot can't spend. A [`Simulator`] runs the transaction against the
//! SVM under its lock and returns, so its cost is the execution itself.
//!
//! The intended use is in two phases:
//! - **Warm-up** (online): [`Simulator::fetch`] each kind of transaction
//!   the application sends. The accounts it names, and those of its
//!   address lookup tables and programs, are fetched from the remote RPC
//!   once and kept. [`Simulator::snapshot`] exports them.
//! - **Estimation** (offline, or online without fetching): build a
//!   simulator from that snapshot ([`SimulatorBuilder::snapshot`] or
//!   [`SimulatorBuilder::snapshot_file`]), keep the accounts that move
//!   current with [`Simulator::set_accounts`] and its clock with
//!   [`Simulator::set_clock`], and [`Simulator::simulate`] each transaction
//!   before it is sent: its compute units, logs and error, with no state
//!   change.
//!
//! ```rust,no_run
//! use surfpool_sdk::Simulator;
//!
//! # async fn example(tx: solana_transaction::versioned::VersionedTransaction) {
//! let warm = Simulator::builder()
//!     .remote_rpc_url("https://api.mainnet-beta.solana.com")
//!     .start()
//!     .await
//!     .unwrap();
//! warm.fetch(&tx).await.unwrap();
//! let snapshot = warm.snapshot().unwrap();
//!
//! let simulator = Simulator::builder().snapshot(snapshot).start().await.unwrap();
//! let simulation = simulator.simulate(tx).unwrap();
//! println!("{} compute units", simulation.compute_units_consumed);
//! # }
//! ```

use std::{collections::BTreeMap, path::PathBuf};

use solana_account::Account;
use solana_clock::{Clock, Slot, UnixTimestamp};
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_error::TransactionError;
use surfpool_core::surfnet::{
    locker::SurfnetSvmLocker,
    remote::SurfnetRemoteClient,
    surfnet_lite_svm::restorable_from_snapshot,
    svm::{SurfnetSvm, SurfnetSvmConfig},
};
use surfpool_types::{AccountSnapshot, ExportSnapshotConfig, SvmFeatureConfig};

use crate::{
    error::{SurfnetError, SurfnetResult},
    surfnet::{SnapshotSource, merge_snapshots},
};

/// Accounts one [`Simulator::set_accounts`] call writes at most: a call is
/// one decision's accounts, a few dozen.
pub const SET_ACCOUNTS_MAX: usize = 4_096;

/// Builder for a [`Simulator`].
#[derive(Default)]
pub struct SimulatorBuilder {
    remote_rpc_url: Option<String>,
    snapshots: Vec<SnapshotSource>,
    feature_config: SvmFeatureConfig,
}

impl SimulatorBuilder {
    /// The RPC [`Simulator::fetch`] reads missing accounts from. Without it
    /// the simulator is offline: it knows only the accounts it was given.
    pub fn remote_rpc_url(mut self, url: impl Into<String>) -> Self {
        self.remote_rpc_url = Some(url.into());
        self
    }

    /// Preload accounts, as [`crate::SurfnetBuilder::snapshot`] does. An
    /// entry without a value is fetched from the remote. Every entry must
    /// install: a malformed one, or one without a value and no remote to
    /// fetch it from, fails [`Self::start`].
    pub fn snapshot(mut self, accounts: BTreeMap<String, Option<AccountSnapshot>>) -> Self {
        self.snapshots.push(SnapshotSource::Accounts(accounts));
        self
    }

    /// Preload accounts from a JSON file in the `surfnet_exportSnapshot`
    /// shape, as [`crate::SurfnetBuilder::snapshot_file`] does.
    pub fn snapshot_file(mut self, path: impl Into<PathBuf>) -> Self {
        self.snapshots.push(SnapshotSource::File(path.into()));
        self
    }

    /// Enable or disable SVM features, as a surfnet's configuration does.
    pub fn feature_config(mut self, config: SvmFeatureConfig) -> Self {
        self.feature_config = config;
        self
    }

    /// Build the simulator and load its snapshots. Needs a multi-threaded
    /// Tokio runtime: the SVM's lock is taken with `block_in_place`.
    pub async fn start(self) -> SurfnetResult<Simulator> {
        let SimulatorBuilder {
            remote_rpc_url,
            snapshots,
            feature_config,
        } = self;
        let remote = remote_rpc_url
            .map(|url| {
                SurfnetRemoteClient::try_new(&url)
                    .map_err(|e| SurfnetError::Startup(format!("remote RPC client for {url}: {e}")))
            })
            .transpose()?;
        let config = SurfnetSvmConfig {
            surfnet_id: "simulator".to_string(),
            feature_config,
            // Nothing reads profiles: each would re-execute a transaction.
            instruction_profiling_enabled: false,
            // A simulated transaction is signed on whatever blockhash its
            // sender holds, which this SVM has never seen.
            skip_blockhash_check: true,
            ..Default::default()
        };
        let (svm, simnet_events, geyser_events) = SurfnetSvm::new(config)
            .map_err(|e| SurfnetError::Startup(format!("the simulator's SVM: {e}")))?;
        // Nothing drains the event channels. They are bounded and the SVM
        // sends to them blocking (one event per account a snapshot loads),
        // so they must close before anything is sent: a send to a closed
        // channel fails at once, and the SVM ignores that failure.
        drop(simnet_events);
        drop(geyser_events);
        let simulator = Simulator {
            locker: SurfnetSvmLocker::new(svm),
            remote,
        };
        // The remote's chain context first (its slot, epoch, genesis hash and
        // LastRestartSlot, which programs such as Phoenix compare against),
        // as a surfnet's own startup does. Offline, the SVM keeps its own.
        simulator
            .locker
            .initialize(&simulator.remote)
            .await
            .map_err(|e| SurfnetError::Startup(format!("the remote's chain context: {e}")))?;
        // initialize() opens the remote's slot; the Clock sysvar follows it
        // when a block is produced, which never happens here.
        let open_slot = simulator.locker.get_latest_absolute_slot();
        if open_slot > simulator.clock().slot {
            simulator.set_clock(open_slot, simulator.clock().unix_timestamp)?;
        }
        // An exported snapshot holds the sysvars surfpool maintains (the
        // Clock and what derives from the slot): they can't be restored, so
        // they are left out rather than failing the strict load.
        let mut snapshot = merge_snapshots(snapshots)?;
        snapshot.retain(|key, _| restorable(key));
        if !snapshot.is_empty() {
            // Strict: an entry that can't be installed fails startup. Nothing
            // reads the SVM's warnings here, so a skipped account would
            // otherwise vanish without a trace.
            simulator
                .locker
                .load_snapshot_with_options(
                    &snapshot,
                    simulator.remote.as_ref(),
                    CommitmentConfig::confirmed(),
                    true,
                )
                .await
                .map_err(|e| SurfnetError::Startup(format!("loading the snapshot: {e}")))?;
        }
        Ok(simulator)
    }
}

/// A surfnet's SVM driven in process: see the [module](self) documentation.
pub struct Simulator {
    locker: SurfnetSvmLocker,
    remote: Option<SurfnetRemoteClient>,
}

/// How a simulated transaction ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Simulation {
    /// Why it failed, if it did.
    pub error: Option<TransactionError>,
    /// The compute units it used, up to the failure if it failed.
    pub compute_units_consumed: u64,
    /// Its program logs.
    pub logs: Vec<String>,
}

impl Simulator {
    pub fn builder() -> SimulatorBuilder {
        SimulatorBuilder::default()
    }

    /// Fetch from the remote the accounts `transaction` names that the
    /// simulator doesn't hold: its static keys, its lookup tables and the
    /// addresses they load, and each upgradeable program's data. Returns
    /// how many accounts it names; with no remote, fetches nothing.
    pub async fn fetch(&self, transaction: &VersionedTransaction) -> SurfnetResult<usize> {
        let remote = self
            .remote
            .clone()
            .map(|remote| (remote, CommitmentConfig::confirmed()));
        let loaded = self
            .locker
            .get_loaded_addresses(&remote, &transaction.message)
            .await
            .map_err(|e| SurfnetError::Runtime(format!("lookup tables: {e}")))?;
        let pubkeys = self.locker.get_pubkeys_from_message(
            &transaction.message,
            loaded.as_ref().map(|l| l.all_loaded_addresses()),
        );
        self.locker
            .get_multiple_accounts(&remote, &pubkeys, None)
            .await
            .map_err(|e| SurfnetError::Runtime(format!("fetching accounts: {e}")))?;
        Ok(pubkeys.len())
    }

    /// Run `transaction` against the accounts held now, without verifying
    /// its signatures or blockhash and without changing any account. An
    /// account it names that the simulator doesn't hold is read as empty:
    /// [`Self::fetch`] it first, or [`Self::set_accounts`] it.
    pub fn simulate(&self, transaction: VersionedTransaction) -> SurfnetResult<Simulation> {
        let simulation = match self.locker.simulate_transaction(transaction, false) {
            Ok(info) => Simulation {
                error: None,
                compute_units_consumed: info.meta.compute_units_consumed,
                logs: info.meta.logs,
            },
            Err(failed) => Simulation {
                error: Some(failed.err),
                compute_units_consumed: failed.meta.compute_units_consumed,
                logs: failed.meta.logs,
            },
        };
        Ok(simulation)
    }

    /// Write `accounts`, replacing what the simulator held for each: the
    /// accounts that move between two simulations (pools, oracles,
    /// balances), as the application last read them. At most
    /// [`SET_ACCOUNTS_MAX`] a call.
    pub fn set_accounts(&self, accounts: Vec<(Pubkey, Account)>) -> SurfnetResult<()> {
        if accounts.len() > SET_ACCOUNTS_MAX {
            return Err(SurfnetError::Runtime(format!(
                "{} accounts in one write, past {SET_ACCOUNTS_MAX}",
                accounts.len()
            )));
        }
        self.locker.with_svm_writer(move |svm| {
            for (pubkey, account) in accounts {
                svm.set_account(&pubkey, account)
                    .map_err(|e| SurfnetError::Runtime(format!("writing {pubkey}: {e}")))?;
            }
            Ok(())
        })
    }

    /// Move the simulator's slot and time to `slot` and `unix_timestamp`,
    /// together: the chain's clock as the application last read it, so a
    /// transaction checking a deadline, a quote's age or a funding period
    /// runs against the same time it will meet. The Clock sysvar can't be
    /// written as an account ([`Self::set_accounts`] refuses it) and a
    /// snapshot doesn't carry it. Its epoch fields follow the slot.
    ///
    /// The slot only moves forward: a `slot` behind the simulator's is
    /// refused and changes nothing, since the SVM's history can't be
    /// rewritten under it. So is a time outside
    /// `0..=`[`UNIX_TIMESTAMP_MAX`](surfpool_core::surfnet::locker::UNIX_TIMESTAMP_MAX).
    /// Returns the clock installed.
    pub fn set_clock(&self, slot: Slot, unix_timestamp: UnixTimestamp) -> SurfnetResult<Clock> {
        let clock = self
            .locker
            .set_clock(slot, unix_timestamp)
            .map_err(|e| SurfnetError::Runtime(format!("setting the clock: {e}")))?;
        assert_eq!(
            (clock.slot, clock.unix_timestamp),
            (slot, unix_timestamp),
            "the SVM holds the slot and time asked for"
        );
        Ok(clock)
    }

    /// The Clock sysvar transactions read: the slot and time
    /// [`Self::set_clock`] last set, or the simulator's start.
    pub fn clock(&self) -> Clock {
        self.locker
            .with_svm_reader(|svm| svm.inner.get_sysvar::<Clock>())
    }

    /// The account `pubkey` as the simulator holds it.
    pub fn account(&self, pubkey: &Pubkey) -> SurfnetResult<Option<Account>> {
        self.locker
            .with_svm_reader(|svm| svm.get_account(pubkey))
            .map_err(|e| SurfnetError::Runtime(format!("reading {pubkey}: {e}")))
    }

    /// Every account the simulator holds, in the `surfnet_exportSnapshot`
    /// shape [`SimulatorBuilder::snapshot`] loads, programs included.
    pub fn snapshot(&self) -> SurfnetResult<BTreeMap<String, Option<AccountSnapshot>>> {
        let mut config = ExportSnapshotConfig::default();
        let mut filter = config.filter.unwrap_or_default();
        filter.include_program_accounts = Some(true);
        config.filter = Some(filter);
        let accounts = self
            .locker
            .export_snapshot(config)
            .map_err(|e| SurfnetError::Runtime(format!("exporting the snapshot: {e}")))?;
        Ok(accounts
            .into_iter()
            .filter(|(pubkey, _)| restorable(pubkey))
            .map(|(pubkey, account)| (pubkey, Some(account)))
            .collect())
    }
}

/// Whether a snapshot entry keyed `key` can be restored (see
/// [`restorable_from_snapshot`]). A malformed key is kept, so the strict
/// load refuses it.
fn restorable(key: &str) -> bool {
    key.parse::<Pubkey>()
        .map_or(true, |pubkey| restorable_from_snapshot(&pubkey))
}
