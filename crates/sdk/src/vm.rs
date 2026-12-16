//! Direct access to a surfnet's SVM, past its RPC layer: [`Surfnet::vm`].
//!
//! A [`Surfnet`] is reached over JSON-RPC: a simulation is serialized, sent
//! over HTTP, decoded, its accounts resolved, run once for preflight and
//! once more for its result. That costs milliseconds an application
//! deciding within a slot can't spend. [`Vm`] reaches the same SVM under
//! its lock, so a call costs what it does, nothing more:
//!
//! ```rust,no_run
//! use surfpool_sdk::Surfnet;
//!
//! # async fn example(tx: solana_transaction::versioned::VersionedTransaction) {
//! let surfnet = Surfnet::builder()
//!     .remote_rpc_url("https://api.mainnet-beta.solana.com")
//!     .instruction_profiling(false)
//!     .start()
//!     .await
//!     .unwrap();
//!
//! // Over RPC, as any client:
//! let balance = surfnet.rpc_client().get_balance(&surfnet.payer().pubkey()).unwrap();
//!
//! // Or straight to the SVM:
//! surfnet.vm().fetch_transaction_accounts(&tx).await.unwrap();
//! let estimate = surfnet.vm().estimate_transaction_cu(tx).unwrap();
//! println!("{} compute units", estimate.units_consumed);
//! # }
//! # use surfpool_sdk::Signer;
//! ```
//!
//! An application estimating its transactions before it sends them can warm
//! a surfnet up online ([`Vm::fetch_transaction_accounts`] fetches what a
//! transaction names, once), keep what it holds ([`Vm::export_snapshot`],
//! loaded again with [`crate::SurfnetBuilder::snapshot`]), keep the
//! accounts that move current ([`Vm::set_accounts`], [`Vm::set_clock`]),
//! and estimate each transaction ([`Vm::estimate_transaction_cu`]).

use std::collections::BTreeMap;

use solana_account::Account;
use solana_clock::{Clock, Slot, UnixTimestamp};
use solana_commitment_config::CommitmentConfig;
use solana_pubkey::Pubkey;
use solana_transaction::versioned::VersionedTransaction;
use solana_transaction_error::TransactionError;
use surfpool_core::surfnet::{
    locker::SurfnetSvmLocker, remote::SurfnetRemoteClient,
    surfnet_lite_svm::restorable_from_snapshot,
};
use surfpool_types::{AccountSnapshot, ExportSnapshotConfig};

use crate::error::{SurfnetError, SurfnetResult};

/// Accounts one [`Vm::set_accounts`] call writes at most: a call is one
/// decision's accounts, a few dozen.
pub const SET_ACCOUNTS_MAX: usize = 4_096;

/// A surfnet's SVM, reached without RPC: see the [module](self)
/// documentation. Its calls take the SVM's lock with `block_in_place`, so
/// they need a multi-threaded Tokio runtime.
pub struct Vm<'a> {
    pub(crate) locker: &'a SurfnetSvmLocker,
    /// Where missing accounts are fetched from: the surfnet's remote, when
    /// it isn't offline.
    pub(crate) remote: Option<&'a SurfnetRemoteClient>,
}

/// How a transaction would run, as [`Vm::estimate_transaction_cu`] found it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CuEstimate {
    /// The compute units it used, up to its failure if it failed.
    pub units_consumed: u64,
    /// Why it failed, if it did: the units then cover only what ran.
    pub error: Option<TransactionError>,
    /// Its program logs, which say what each instruction used
    /// (`Program <id> consumed <n> of <m> compute units`).
    pub logs: Vec<String>,
}

impl Vm<'_> {
    /// Fetch from the surfnet's remote the accounts `transaction` names
    /// that the SVM doesn't hold: its static keys, its address lookup
    /// tables and the addresses they load, and each upgradeable program's
    /// data, as processing it over RPC would. They are kept. Returns how
    /// many accounts it names; offline, fetches nothing.
    pub async fn fetch_transaction_accounts(
        &self,
        transaction: &VersionedTransaction,
    ) -> SurfnetResult<usize> {
        let remote = self
            .remote
            .cloned()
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

    /// Run `transaction` against the accounts the SVM holds now and say
    /// what it used: the `simulateTransaction` RPC method without the RPC,
    /// its preflight or its checks. Its signatures and blockhash aren't
    /// verified, nothing is fetched (an account the SVM doesn't hold reads
    /// as empty: [`Self::fetch_transaction_accounts`] or
    /// [`Self::set_accounts`] it first), and no account changes.
    pub fn estimate_transaction_cu(
        &self,
        transaction: VersionedTransaction,
    ) -> SurfnetResult<CuEstimate> {
        // The inner SVM verifies neither signatures nor blockhashes; the
        // surfnet's own checks are what a send goes through, not an estimate.
        let estimate = self.locker.with_svm_reader(move |svm| {
            match svm.inner.simulate_transaction(transaction) {
                Ok(info) => CuEstimate {
                    units_consumed: info.meta.compute_units_consumed,
                    error: None,
                    logs: info.meta.logs,
                },
                Err(failed) => CuEstimate {
                    units_consumed: failed.meta.compute_units_consumed,
                    error: Some(failed.err),
                    logs: failed.meta.logs,
                },
            }
        });
        Ok(estimate)
    }

    /// Write `accounts`, replacing what the SVM held for each: the accounts
    /// that move between two estimates (pools, oracles, balances), as the
    /// application last read them. At most [`SET_ACCOUNTS_MAX`] a call.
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

    /// The account `pubkey` as the SVM holds it.
    pub fn get_account(&self, pubkey: &Pubkey) -> SurfnetResult<Option<Account>> {
        self.locker
            .with_svm_reader(|svm| svm.get_account(pubkey))
            .map_err(|e| SurfnetError::Runtime(format!("reading {pubkey}: {e}")))
    }

    /// The lamports `pubkey` holds, 0 for an account the SVM doesn't hold.
    pub fn get_balance(&self, pubkey: &Pubkey) -> SurfnetResult<u64> {
        Ok(self
            .get_account(pubkey)?
            .map_or(0, |account| account.lamports))
    }

    /// Move the SVM's slot and time to `slot` and `unix_timestamp`,
    /// together: the chain's clock as the application last read it, so a
    /// transaction checking a deadline, a quote's age or a funding period
    /// runs against the time it will meet. The Clock sysvar can't be written
    /// as an account ([`Self::set_accounts`] refuses it). Its epoch fields
    /// follow the slot.
    ///
    /// The slot only moves forward: a `slot` behind the SVM's is refused and
    /// changes nothing, since the SVM's history can't be rewritten under it.
    /// So is a time outside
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

    /// The Clock sysvar transactions read.
    pub fn clock(&self) -> Clock {
        self.locker
            .with_svm_reader(|svm| svm.inner.get_sysvar::<Clock>())
    }

    /// Every account the SVM holds that a snapshot can restore, programs
    /// included, in the `surfnet_exportSnapshot` shape
    /// [`crate::SurfnetBuilder::snapshot`] loads.
    pub fn export_snapshot(&self) -> SurfnetResult<BTreeMap<String, Option<AccountSnapshot>>> {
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
/// [`restorable_from_snapshot`]): the sysvars surfpool maintains can't. A
/// malformed key is kept, for the load to refuse.
fn restorable(key: &str) -> bool {
    key.parse::<Pubkey>()
        .map_or(true, |pubkey| restorable_from_snapshot(&pubkey))
}
