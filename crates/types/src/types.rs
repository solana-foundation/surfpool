#[cfg(feature = "prometheus")]
use std::time::SystemTime;
use std::{
    cmp::Ordering,
    collections::{BTreeMap, HashMap},
    fmt,
    future::Future,
    path::PathBuf,
    pin::Pin,
    str::FromStr,
    sync::{Arc, Mutex},
};

use blake3::Hash;
use chrono::{DateTime, Local};
use crossbeam_channel::Sender;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::Visitor};
use serde_with::{BytesOrString, serde_as};
use solana_account::Account;
use solana_account_decoder_client_types::{ParsedAccount, UiAccount, UiAccountEncoding};
use solana_clock::{Clock, Epoch, Slot};
use solana_epoch_info::EpochInfo;
use solana_message::inner_instruction::InnerInstructionsList;
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::{
    VersionedTransaction, sanitized::SanitizedVersionedTransaction,
};
use solana_transaction_context::transaction::TransactionReturnData;
use solana_transaction_error::TransactionError;
use txtx_addon_kit::indexmap::IndexMap;
use uuid::Uuid;

use crate::DEFAULT_MAINNET_RPC_URL;
pub use crate::startup::*;

pub const DEFAULT_RPC_PORT: u16 = 8899;
pub const DEFAULT_WS_PORT: u16 = 8900;
pub const DEFAULT_STUDIO_PORT: u16 = 8488;
pub const CHANGE_TO_DEFAULT_STUDIO_PORT_ONCE_SUPERVISOR_MERGED: u16 = 18488;
pub const DEFAULT_NETWORK_HOST: &str = "127.0.0.1";
pub const DEFAULT_SLOT_TIME_MS: u64 = 250;
pub type Idl = anchor_lang_idl::types::Idl;
pub const DEFAULT_PROFILING_MAP_CAPACITY: usize = 200;

#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransactionMetadata {
    pub signature: Signature,
    pub logs: Vec<String>,
    pub inner_instructions: InnerInstructionsList,
    pub compute_units_consumed: u64,
    pub return_data: TransactionReturnData,
    pub fee: u64,
    #[serde(default)]
    pub loaded_accounts_data_size: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TransactionConfirmationStatus {
    Processed,
    Confirmed,
    Finalized,
}

#[derive(Clone, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum BlockProductionMode {
    #[default]
    Clock,
    Transaction,
    Manual,
}

impl fmt::Display for BlockProductionMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BlockProductionMode::Clock => write!(f, "clock"),
            BlockProductionMode::Transaction => write!(f, "transaction"),
            BlockProductionMode::Manual => write!(f, "manual"),
        }
    }
}

impl FromStr for BlockProductionMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "clock" => Ok(BlockProductionMode::Clock),
            "transaction" => Ok(BlockProductionMode::Transaction),
            "manual" => Ok(BlockProductionMode::Manual),
            _ => Err(format!(
                "Invalid block production mode: {}. Valid values are: clock, transaction, manual",
                s
            )),
        }
    }
}

#[derive(Debug)]
pub enum SubgraphEvent {
    EndpointReady,
    InfoLog(DateTime<Local>, String),
    ErrorLog(DateTime<Local>, String),
    WarnLog(DateTime<Local>, String),
    DebugLog(DateTime<Local>, String),
    Shutdown,
}

impl SubgraphEvent {
    pub fn info<S>(msg: S) -> Self
    where
        S: Into<String>,
    {
        Self::InfoLog(Local::now(), msg.into())
    }

    pub fn warn<S>(msg: S) -> Self
    where
        S: Into<String>,
    {
        Self::WarnLog(Local::now(), msg.into())
    }

    pub fn error<S>(msg: S) -> Self
    where
        S: Into<String>,
    {
        Self::ErrorLog(Local::now(), msg.into())
    }

    pub fn debug<S>(msg: S) -> Self
    where
        S: Into<String>,
    {
        Self::DebugLog(Local::now(), msg.into())
    }
}

/// Result structure for compute units estimation.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ComputeUnitsEstimationResult {
    pub success: bool,
    pub compute_units_consumed: u64,
    pub log_messages: Option<Vec<String>>,
    pub error_message: Option<String>,
}

/// The struct for storing the profiling results.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyedProfileResult {
    pub slot: u64,
    pub key: UuidOrSignature,
    pub instruction_profiles: Option<Vec<ProfileResult>>,
    pub transaction_profile: ProfileResult,
    #[serde(with = "pubkey_account_map")]
    pub readonly_account_states: HashMap<Pubkey, Account>,
}

impl KeyedProfileResult {
    pub fn new(
        slot: u64,
        key: UuidOrSignature,
        instruction_profiles: Option<Vec<ProfileResult>>,
        transaction_profile: ProfileResult,
        readonly_account_states: HashMap<Pubkey, Account>,
    ) -> Self {
        Self {
            slot,
            key,
            instruction_profiles,
            transaction_profile,
            readonly_account_states,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProfileResult {
    #[serde(with = "pubkey_option_account_map")]
    pub pre_execution_capture: ExecutionCapture,
    #[serde(with = "pubkey_option_account_map")]
    pub post_execution_capture: ExecutionCapture,
    pub compute_units_consumed: u64,
    pub log_messages: Option<Vec<String>>,
    pub error_message: Option<String>,
}

pub type ExecutionCapture = BTreeMap<Pubkey, Option<Account>>;

impl ProfileResult {
    pub fn new(
        pre_execution_capture: ExecutionCapture,
        post_execution_capture: ExecutionCapture,
        compute_units_consumed: u64,
        log_messages: Option<Vec<String>>,
        error_message: Option<String>,
    ) -> Self {
        Self {
            pre_execution_capture,
            post_execution_capture,
            compute_units_consumed,
            log_messages,
            error_message,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AccountProfileState {
    Readonly,
    Writable(AccountChange),
}

impl AccountProfileState {
    pub fn new(
        pubkey: Pubkey,
        pre_account: Option<Account>,
        post_account: Option<Account>,
        readonly_accounts: &[Pubkey],
    ) -> Self {
        if readonly_accounts.contains(&pubkey) {
            return AccountProfileState::Readonly;
        }

        match (pre_account, post_account) {
            (None, Some(post_account)) => {
                AccountProfileState::Writable(AccountChange::Create(post_account))
            }
            (Some(pre_account), None) => {
                AccountProfileState::Writable(AccountChange::Delete(pre_account))
            }
            (Some(pre_account), Some(post_account)) if pre_account == post_account => {
                AccountProfileState::Writable(AccountChange::Unchanged(Some(pre_account)))
            }
            (Some(pre_account), Some(post_account)) => {
                AccountProfileState::Writable(AccountChange::Update(pre_account, post_account))
            }
            (None, None) => AccountProfileState::Writable(AccountChange::Unchanged(None)),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AccountChange {
    Create(Account),
    Update(Account, Account),
    Delete(Account),
    Unchanged(Option<Account>),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct RpcProfileResultConfig {
    #[cfg_attr(
        feature = "ts-bindings",
        ts(as = "Option<crate::ts_bindings::UiAccountEncodingDef>", optional)
    )]
    pub encoding: Option<UiAccountEncoding>,
    pub depth: Option<RpcProfileDepth>,
}

impl Default for RpcProfileResultConfig {
    fn default() -> Self {
        Self {
            encoding: Some(UiAccountEncoding::JsonParsed),
            depth: Some(RpcProfileDepth::default()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub enum RpcProfileDepth {
    Transaction,
    #[default]
    Instruction,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct UiKeyedProfileResult {
    pub slot: u64,
    #[cfg_attr(feature = "ts-bindings", ts(as = "String"))]
    pub key: UuidOrSignature,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-bindings", ts(optional))]
    pub instruction_profiles: Option<Vec<UiProfileResult>>,
    pub transaction_profile: UiProfileResult,
    #[serde(with = "profile_state_map")]
    #[cfg_attr(
        feature = "ts-bindings",
        ts(as = "std::collections::HashMap<String, crate::ts_bindings::UiAccountDef>")
    )]
    pub readonly_account_states: IndexMap<Pubkey, UiAccount>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct UiProfileResult {
    #[serde(with = "profile_state_map")]
    #[cfg_attr(
        feature = "ts-bindings",
        ts(as = "std::collections::HashMap<String, crate::ts_bindings::UiAccountProfileStateDef>")
    )]
    pub account_states: IndexMap<Pubkey, UiAccountProfileState>,
    pub compute_units_consumed: u64,
    pub log_messages: Option<Vec<String>>,
    pub error_message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "type", content = "accountChange")]
#[allow(clippy::large_enum_variant)]
pub enum UiAccountProfileState {
    Readonly,
    Writable(UiAccountChange),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", tag = "type", content = "data")]
pub enum UiAccountChange {
    Create(UiAccount),
    Update(UiAccount, UiAccount),
    Delete(UiAccount),
    /// The account didn't change. If [Some], this is the initial state. If [None], the account didn't exist before/after execution.
    Unchanged(Option<UiAccount>),
}

/// P starts with 300 lamports
/// Ix 1 Transfers 100 lamports to P
/// Ix 2 Transfers 100 lamports to P
///
/// Profile result 1 is from executing just Ix 1
/// AccountProfileState::Writable(P, AccountChange::Update( UiAccount { lamports: 300, ...}, UiAccount { lamports: 400, ... }))
///
/// Profile result 2 is from executing Ix 1 and Ix 2
/// AccountProfileState::Writable(P, AccountChange::Update( UiAccount { lamports: 400, ...}, UiAccount { lamports: 500, ... }))
pub mod profile_state_map {
    use super::*;

    pub fn serialize<S, T>(map: &IndexMap<Pubkey, T>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Serialize,
    {
        let str_map: IndexMap<String, &T> = map.iter().map(|(k, v)| (k.to_string(), v)).collect();
        str_map.serialize(serializer)
    }

    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<IndexMap<Pubkey, T>, D::Error>
    where
        D: Deserializer<'de>,
        T: Deserialize<'de>,
    {
        let str_map: IndexMap<String, T> = IndexMap::deserialize(deserializer)?;
        str_map
            .into_iter()
            .map(|(k, v)| {
                Pubkey::from_str(&k)
                    .map(|pk| (pk, v))
                    .map_err(serde::de::Error::custom)
            })
            .collect()
    }
}

/// Serialization module for HashMap<Pubkey, Account>
pub mod pubkey_account_map {
    use super::*;

    pub fn serialize<S>(map: &HashMap<Pubkey, Account>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let str_map: HashMap<String, &Account> =
            map.iter().map(|(k, v)| (k.to_string(), v)).collect();
        str_map.serialize(serializer)
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<HashMap<Pubkey, Account>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let str_map: HashMap<String, Account> = HashMap::deserialize(deserializer)?;
        str_map
            .into_iter()
            .map(|(k, v)| {
                Pubkey::from_str(&k)
                    .map(|pk| (pk, v))
                    .map_err(serde::de::Error::custom)
            })
            .collect()
    }
}

/// Serialization module for BTreeMap<Pubkey, Option<Account>>
pub mod pubkey_option_account_map {
    use super::*;

    pub fn serialize<S>(
        map: &BTreeMap<Pubkey, Option<Account>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let str_map: BTreeMap<String, &Option<Account>> =
            map.iter().map(|(k, v)| (k.to_string(), v)).collect();
        str_map.serialize(serializer)
    }

    pub fn deserialize<'de, D>(
        deserializer: D,
    ) -> Result<BTreeMap<Pubkey, Option<Account>>, D::Error>
    where
        D: Deserializer<'de>,
    {
        let str_map: BTreeMap<String, Option<Account>> = BTreeMap::deserialize(deserializer)?;
        str_map
            .into_iter()
            .map(|(k, v)| {
                Pubkey::from_str(&k)
                    .map(|pk| (pk, v))
                    .map_err(serde::de::Error::custom)
            })
            .collect()
    }
}

#[derive(Debug)]
pub enum SimnetEvent {
    /// RPC servers are bound and stored transactions have been replayed
    /// (the payload is their count).
    ///
    /// Public readiness is [`SurfnetStartupPhase::Ready`], observable via
    /// `surfnet_getSurfnetInfo` or the startup watch channel. An external
    /// planner (the CLI) leaves a whole clone-and-run window between the
    /// two; [`StartupPlanner::Runloop`] seals the empty plan immediately
    /// before this event, so they coincide.
    CoreStarted(u64),
    /// The startup machine accepted a transition, carrying the status it
    /// produced. One event per accepted transition, in the order they were
    /// applied, so readiness can be observed as a position in a sequence.
    /// Rejections are not events: nothing
    /// changed, and the caller already holds the [`StartupError`].
    ///
    /// The startup watch channel carries the same status but coalesces, so a
    /// reader that wants every step reads it here.
    StartupStatusChanged(SurfnetStartupStatus),
    Connected(String),
    Aborted(String),
    Shutdown,
    SystemClockUpdated(Clock),
    ClockUpdate(ClockCommand),
    EpochInfoUpdate(EpochInfo),
    InfoLog(DateTime<Local>, String),
    ErrorLog(DateTime<Local>, String),
    WarnLog(DateTime<Local>, String),
    DebugLog(DateTime<Local>, String),
    PluginLoaded(String),
    TransactionReceived(DateTime<Local>, VersionedTransaction),
    TransactionProcessed(
        DateTime<Local>,
        TransactionMetadata,
        Option<TransactionError>,
    ),
    AccountUpdate(DateTime<Local>, Pubkey),
    TaggedProfile {
        result: KeyedProfileResult,
        tag: String,
        timestamp: DateTime<Local>,
    },
    RunbookStarted(String),
    RunbookCompleted(String, Option<Vec<String>>),
}

impl SimnetEvent {
    pub fn info<S>(msg: S) -> Self
    where
        S: Into<String>,
    {
        Self::InfoLog(Local::now(), msg.into())
    }

    pub fn warn<S>(msg: S) -> Self
    where
        S: Into<String>,
    {
        Self::WarnLog(Local::now(), msg.into())
    }

    pub fn error<S>(msg: S) -> Self
    where
        S: Into<String>,
    {
        Self::ErrorLog(Local::now(), msg.into())
    }

    pub fn debug<S>(msg: S) -> Self
    where
        S: Into<String>,
    {
        Self::DebugLog(Local::now(), msg.into())
    }

    pub fn transaction_processed(meta: TransactionMetadata, err: Option<TransactionError>) -> Self {
        Self::TransactionProcessed(Local::now(), meta, err)
    }

    pub fn transaction_received(tx: VersionedTransaction) -> Self {
        Self::TransactionReceived(Local::now(), tx)
    }

    pub fn account_update(pubkey: Pubkey) -> Self {
        Self::AccountUpdate(Local::now(), pubkey)
    }

    pub fn tagged_profile(result: KeyedProfileResult, tag: String) -> Self {
        Self::TaggedProfile {
            result,
            tag,
            timestamp: Local::now(),
        }
    }

    pub fn account_update_msg(&self) -> String {
        match self {
            SimnetEvent::AccountUpdate(_, pubkey) => {
                format!("Account {} updated.", pubkey)
            }
            _ => unreachable!("This function should only be called for AccountUpdate events"),
        }
    }

    pub fn epoch_info_update_msg(&self) -> String {
        match self {
            SimnetEvent::EpochInfoUpdate(epoch_info) => {
                format!(
                    "Datasource connection successful. Epoch {} / Slot index {} / Slot {}.",
                    epoch_info.epoch, epoch_info.slot_index, epoch_info.absolute_slot
                )
            }
            _ => unreachable!("This function should only be called for EpochInfoUpdate events"),
        }
    }

    pub fn plugin_loaded_msg(&self) -> String {
        match self {
            SimnetEvent::PluginLoaded(plugin_name) => {
                format!("Plugin {} successfully loaded.", plugin_name)
            }
            _ => unreachable!("This function should only be called for PluginLoaded events"),
        }
    }

    pub fn clock_update_msg(&self) -> String {
        match self {
            SimnetEvent::SystemClockUpdated(clock) => {
                format!("Clock ticking (epoch {}, slot {})", clock.epoch, clock.slot)
            }
            _ => {
                unreachable!("This function should only be called for SystemClockUpdated events")
            }
        }
    }
}

/// Sending half of the simnet events channel.
///
/// Owns the delivery policy so call sites state intent only: `log` may drop
/// under backpressure; `emit` may not, and blocks until the reader drains.
/// The channel is bounded, so without this split every sender re-decides the
/// policy inline, and a dropped lifecycle event silently breaks any frontend
/// holding a model of the surfnet.
#[derive(Clone, Debug)]
pub struct SimnetEventsTx(Sender<SimnetEvent>);

impl SimnetEventsTx {
    pub fn channel(capacity: usize) -> (Self, crossbeam_channel::Receiver<SimnetEvent>) {
        let (tx, rx) = crossbeam_channel::bounded(capacity);
        (Self(tx), rx)
    }

    /// An unbounded sender for buffering contexts (the bundle sandbox), where
    /// the reader is the code that created the channel and drains it fully.
    /// `log` and `emit` are equivalent on an unbounded channel.
    pub fn unbounded() -> (Self, crossbeam_channel::Receiver<SimnetEvent>) {
        let (tx, rx) = crossbeam_channel::unbounded();
        (Self(tx), rx)
    }

    /// Lossy ([`Self::log`]): may drop under backpressure.
    pub fn info(&self, msg: impl Into<String>) {
        self.log(SimnetEvent::info(msg));
    }

    /// Lossy ([`Self::log`]): may drop under backpressure.
    pub fn warn(&self, msg: impl Into<String>) {
        self.log(SimnetEvent::warn(msg));
    }

    /// Lossy ([`Self::log`]): may drop under backpressure.
    pub fn error(&self, msg: impl Into<String>) {
        self.log(SimnetEvent::error(msg));
    }

    /// Lossy ([`Self::log`]): may drop under backpressure.
    pub fn debug(&self, msg: impl Into<String>) {
        self.log(SimnetEvent::debug(msg));
    }

    /// Lossy delivery for log-class events: under backpressure the event is
    /// dropped rather than stalling the sender.
    pub fn log(&self, event: SimnetEvent) {
        let _ = self.0.try_send(event);
    }

    /// Lossless delivery for lifecycle events: blocks on a full buffer. A
    /// disconnected receiver means shutdown, and the event no longer has an
    /// audience.
    ///
    /// Never call this while holding the SVM lock: the reader may need that
    /// lock to drain, so a blocked emit under the guard wedges every thread
    /// behind it.
    fn emit(&self, event: SimnetEvent) {
        let _ = self.0.send(event);
    }

    /// Routes a pre-built event by its class: telemetry and guard-context
    /// state events go through `log`, lifecycle events through `emit`. For
    /// forwarding buffered events (the startup replay); a new call site
    /// names its event instead.
    pub fn forward(&self, event: SimnetEvent) {
        match &event {
            SimnetEvent::InfoLog(..)
            | SimnetEvent::WarnLog(..)
            | SimnetEvent::ErrorLog(..)
            | SimnetEvent::DebugLog(..)
            | SimnetEvent::SystemClockUpdated(..)
            | SimnetEvent::StartupStatusChanged(..)
            | SimnetEvent::AccountUpdate(..) => self.log(event),
            SimnetEvent::CoreStarted(..)
            | SimnetEvent::Connected(..)
            | SimnetEvent::Aborted(..)
            | SimnetEvent::Shutdown
            | SimnetEvent::ClockUpdate(..)
            | SimnetEvent::EpochInfoUpdate(..)
            | SimnetEvent::PluginLoaded(..)
            | SimnetEvent::TransactionReceived(..)
            | SimnetEvent::TransactionProcessed(..)
            | SimnetEvent::TaggedProfile { .. }
            | SimnetEvent::RunbookStarted(..)
            | SimnetEvent::RunbookCompleted(..) => self.emit(event),
        }
    }

    /// Lossless: blocks on a full buffer; never call
    /// while holding the SVM lock.
    pub fn core_started(&self, replayed_transaction_count: u64) {
        self.emit(SimnetEvent::CoreStarted(replayed_transaction_count));
    }

    /// Lossless: blocks on a full buffer; never call
    /// while holding the SVM lock.
    pub fn connected(&self, url: impl Into<String>) {
        self.emit(SimnetEvent::Connected(url.into()));
    }

    /// Lossless: blocks on a full buffer; never call
    /// while holding the SVM lock.
    pub fn aborted(&self, reason: impl Into<String>) {
        self.emit(SimnetEvent::Aborted(reason.into()));
    }

    /// Lossless: blocks on a full buffer; never call
    /// while holding the SVM lock.
    pub fn shutdown(&self) {
        self.emit(SimnetEvent::Shutdown);
    }

    /// Lossless: blocks on a full buffer; never call
    /// while holding the SVM lock.
    pub fn clock_update(&self, command: ClockCommand) {
        self.emit(SimnetEvent::ClockUpdate(command));
    }

    /// Lossless: blocks on a full buffer; never call
    /// while holding the SVM lock.
    pub fn epoch_info_update(&self, epoch_info: EpochInfo) {
        self.emit(SimnetEvent::EpochInfoUpdate(epoch_info));
    }

    /// Lossless: blocks on a full buffer; never call
    /// while holding the SVM lock.
    pub fn runbook_started(&self, runbook_id: impl Into<String>) {
        self.emit(SimnetEvent::RunbookStarted(runbook_id.into()));
    }

    /// Lossless: blocks on a full buffer; never call
    /// while holding the SVM lock.
    pub fn runbook_completed(
        &self,
        runbook_id: impl Into<String>,
        diagnostics: Option<Vec<String>>,
    ) {
        self.emit(SimnetEvent::RunbookCompleted(
            runbook_id.into(),
            diagnostics,
        ));
    }

    /// Senders hold the SVM lock when startup transitions publish, so this
    /// logs: a blocked send under the guard wedges every thread behind it,
    /// and the startup watch channel is the reliable readiness signal.
    pub fn startup_status_changed(&self, status: SurfnetStartupStatus) {
        self.log(SimnetEvent::StartupStatusChanged(status));
    }

    /// Senders hold the SVM lock; logs for the same reason as
    /// [`Self::startup_status_changed`]. Readers recover the clock from the
    /// SVM.
    pub fn system_clock_updated(&self, clock: Clock) {
        self.log(SimnetEvent::SystemClockUpdated(clock));
    }

    /// Senders hold the SVM lock; logs for the same reason as
    /// [`Self::startup_status_changed`]. The transaction is in storage and
    /// queryable regardless.
    pub fn transaction_processed(&self, meta: TransactionMetadata, err: Option<TransactionError>) {
        self.log(SimnetEvent::transaction_processed(meta, err));
    }

    /// Senders hold the SVM lock; logs for the same reason as
    /// [`Self::startup_status_changed`]. The account state is in the SVM.
    pub fn account_update(&self, pubkey: Pubkey) {
        self.log(SimnetEvent::account_update(pubkey));
    }
}

#[derive(Debug)]
pub enum TransactionStatusEvent {
    Success(TransactionConfirmationStatus),
    SimulationFailure((TransactionError, TransactionMetadata)),
    ExecutionFailure((TransactionError, TransactionMetadata)),
    VerificationFailure(String),
}

/// The outcome of one VM mutation run by the block-production runloop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SerialVmMutationResult {
    NoBlock,
    ProduceBlock,
}

type SerialVmMutationFuture = Pin<Box<dyn Future<Output = SerialVmMutationResult> + Send>>;

/// A single exclusive live-VM operation. The block-production runloop awaits
/// this task before receiving another [`SimnetCommand`], which prevents a
/// mutation from landing between a Jito bundle's sandbox snapshot and commit.
pub struct SerialVmMutationTask(Box<dyn FnOnce() -> SerialVmMutationFuture + Send>);

impl SerialVmMutationTask {
    pub fn new(task: impl FnOnce() -> SerialVmMutationFuture + Send + 'static) -> Self {
        Self(Box::new(task))
    }

    pub async fn run(self) -> SerialVmMutationResult {
        (self.0)().await
    }
}

impl fmt::Debug for SerialVmMutationTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SerialVmMutationTask(..)")
    }
}

#[derive(Debug)]
pub enum SimnetCommand {
    SlotForward(Option<Hash>),
    SlotBackward(Option<Hash>),
    CommandClock(Option<(Hash, String)>, ClockCommand),
    UpdateInternalClock(Option<(Hash, String)>, Clock),
    UpdateInternalClockWithConfirmation(
        Option<(Hash, String)>,
        Clock,
        Sender<Result<EpochInfo, String>>,
    ),
    UpdateBlockProductionMode(BlockProductionMode),
    /// Executes a transaction. `sendTransaction` enqueues this on the same
    /// channel as the startup commands below, so channel order decides which
    /// accounts the transaction sees: enqueued before
    /// `CompleteStartupTask(RemoteAccounts, ..)`, it runs against unhydrated
    /// state. The readiness gate exists so clients wait for `Ready` rather
    /// than race that window.
    ProcessTransaction(
        Option<(Hash, String)>,
        SanitizedVersionedTransaction,
        Sender<TransactionStatusEvent>,
        bool,
        Option<bool>,
    ),
    /// Executes a Jito bundle as one serialized runloop operation. The reply
    /// carries either the Jito bundle ID or a client-safe failure message.
    /// Keeping the full snapshot -> sandbox execution -> commit sequence on
    /// the runloop prevents a regular transaction from mutating the live SVM
    /// between the bundle snapshot and its commit.
    ProcessBundle(
        Option<(Hash, String)>,
        Vec<SanitizedVersionedTransaction>,
        Sender<Result<String, String>>,
    ),
    /// Runs a state-mutating RPC operation exclusively with transactions and
    /// bundles. The task sends its operation-specific response through a
    /// channel captured by the task itself.
    ProcessSerialVmMutation(SerialVmMutationTask),
    Terminate(Option<(Hash, String)>),
    /// Seals the startup plan. Once sealed, `Ready` is unreachable until
    /// every declared task completes successfully; an unsealed plan can
    /// never reach `Ready`.
    ///
    /// Carries a reply channel because the planner must not dispatch tasks
    /// until the seal has been accepted. The remaining startup commands are
    /// fire-and-forget because no caller decision depends on their outcome;
    /// state-machine rejections are reported asynchronously as error events.
    SealStartupPlan(Vec<SurfnetStartupTask>, Sender<Result<(), StartupError>>),
    /// Reports a failure discovered while the plan was still unsealed
    /// (project inspection failed); drives the phase to `Failed`.
    FailStartupPlanning(String),
    /// Marks a sealed task `Running`. The submitter sends this before
    /// dispatching the task's work, on the same channel, so the transition
    /// is applied first.
    StartStartupTask(SurfnetStartupTask),
    /// Reports a task's outcome, mapping `Ok`/`Err` onto
    /// `Succeeded`/`Failed`.
    CompleteStartupTask(SurfnetStartupTask, Result<(), String>),
    StartRunbookExecution(String),
    CompleteRunbookExecution(String, Option<Vec<String>>),
    FetchRemoteAccounts(Vec<Pubkey>, String),
    AirdropProcessed,
}

#[derive(Debug)]
pub enum ClockCommand {
    Pause,
    /// Pause with confirmation - sends epoch info back when actually paused
    PauseWithConfirmation(Sender<EpochInfo>),
    Resume,
    Toggle,
    UpdateSlotInterval(u64),
}

pub enum ClockEvent {
    Tick,
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct SanitizedConfig {
    pub rpc_url: String,
    pub ws_url: String,
    pub rpc_datasource_url: Option<String>,
    pub studio_url: String,
    pub graphql_query_route_url: String,
    pub version: String,
    pub workspace: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SurfpoolConfig {
    pub simnets: Vec<SimnetConfig>,
    pub rpc: RpcConfig,
    pub subgraph: SubgraphConfig,
    pub studio: StudioConfig,
    pub plugin_config_path: Vec<PathBuf>,
    #[serde(default)]
    pub startup_planner: StartupPlanner,
}

/// Who seals the startup plan for this surfnet.
///
/// Sealing fixes the task list, and `Ready` is unreachable without it, so
/// every surfnet needs exactly one sealer. The default hands that obligation
/// to the runloop, so embedders with no startup tasks need not set it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum StartupPlanner {
    /// The runloop is the planner: it seals an empty plan itself, right
    /// before announcing core start, so the surfnet becomes publicly ready
    /// as soon as core startup completes.
    #[default]
    Runloop,
    /// An external planner (the CLI) inspects the project and seals the plan
    /// via [`SimnetCommand::SealStartupPlan`]; the runloop must not seal. If
    /// the planner dies before sealing, the surfnet stays un-ready forever,
    /// which is the safe direction.
    External,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SimnetConfig {
    pub offline_mode: bool,
    pub remote_rpc_url: Option<String>,
    pub slot_time: u64,
    pub block_production_mode: BlockProductionMode,
    pub airdrop_addresses: Vec<Pubkey>,
    pub airdrop_token_amount: u64,
    pub instruction_profiling_enabled: bool,
    pub max_profiles: usize,
    pub log_bytes_limit: Option<usize>,
    pub skip_signature_verification: bool,
    #[serde(default)]
    pub skip_blockhash_check: bool,
    /// Unique identifier for this surfnet instance. Used to isolate database storage
    /// when multiple surfnets share the same database. Defaults to "default".
    pub surfnet_id: String,
    /// Snapshot accounts to preload at startup.
    /// Keys are pubkey strings, values can be None to fetch from remote RPC.
    pub snapshot: BTreeMap<String, Option<AccountSnapshot>>,
    /// Fail startup if any snapshot account cannot be loaded.
    #[serde(default)]
    pub strict_snapshot: bool,
    /// Hash reported by `getGenesisHash`, overriding the datasource's (or, offline,
    /// the local genesis config's), so clients can identify the surfnet as a cluster.
    #[serde(default)]
    pub genesis_hash: Option<solana_hash::Hash>,
}

impl Default for SimnetConfig {
    fn default() -> Self {
        Self {
            offline_mode: false,
            remote_rpc_url: Some(DEFAULT_MAINNET_RPC_URL.to_string()),
            slot_time: DEFAULT_SLOT_TIME_MS,
            block_production_mode: BlockProductionMode::Clock,
            airdrop_addresses: vec![],
            airdrop_token_amount: 0,
            instruction_profiling_enabled: true,
            max_profiles: DEFAULT_PROFILING_MAP_CAPACITY,
            log_bytes_limit: Some(10_000),
            skip_signature_verification: false,
            skip_blockhash_check: false,
            surfnet_id: "default".to_string(),
            snapshot: BTreeMap::new(),
            strict_snapshot: false,
            genesis_hash: None,
        }
    }
}

/// A datasource URL reduced to scheme and host, for anywhere a client or a log
/// can see it.
///
/// Datasource URLs carry credentials in three places: a query parameter
/// (`?api-key=`), a path segment, and userinfo (`https://user:pass@host`).
/// Parsing and rebuilding from the host drops all three. A URL that will not
/// parse yields `None`, so a caller substitutes rather than falling back to
/// the raw string.
pub fn sanitized_datasource_url(raw: &str) -> Option<String> {
    let url = url::Url::parse(raw).ok()?;
    Some(format!("{}://{}", url.scheme(), url.host_str()?))
}

impl SimnetConfig {
    /// Returns a sanitized version of the datasource URL safe for display.
    /// Only returns scheme and host (e.g., "https://example.com") to prevent
    /// leaking API keys in paths or query parameters.
    pub fn get_sanitized_datasource_url(&self) -> Option<String> {
        sanitized_datasource_url(self.remote_rpc_url.as_ref()?)
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SubgraphConfig {}

pub const DEFAULT_GOSSIP_PORT: u16 = 8001;
pub const DEFAULT_TPU_PORT: u16 = 8003;
pub const DEFAULT_TPU_QUIC_PORT: u16 = 8004;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RpcConfig {
    pub bind_host: String,
    pub bind_port: u16,
    pub ws_port: u16,
    pub gossip_port: u16,
    pub tpu_port: u16,
    /// Port the TPU QUIC server binds, and `getClusterNodes` advertises. With
    /// `0` the OS picks a free port.
    pub tpu_quic_port: u16,
    /// Cheatcodes locked before the RPC server accepts its first request, as
    /// if by `surfnet_disableCheatcode` with `{"lockout": true}`.
    #[serde(default)]
    pub cheatcode_lock: Option<CheatcodeFilter>,
    /// When set, the HTTP and WebSocket servers answer only requests to
    /// `/<secret_path>`; any other path gets a 404 before any method runs,
    /// standard methods included. Lets a host keep the surfnet's own port
    /// private from other processes on the machine that can reach it.
    #[serde(default)]
    pub secret_path: Option<String>,
}

/// Longest `secret_path` accepted. 256 bytes holds any random secret worth
/// using (a 256-bit secret is 43 base64url characters) with room to spare,
/// and keeps the request line far below servers' URI limits.
pub const SECRET_PATH_LENGTH_MAX: usize = 256;

impl RpcConfig {
    pub fn get_rpc_base_url(&self) -> String {
        format!("{}:{}", self.bind_host, self.bind_port)
    }
    pub fn get_ws_base_url(&self) -> String {
        format!("{}:{}", self.bind_host, self.ws_port)
    }

    /// Whether `secret_path` can be served. It must be one URL path segment
    /// that every client sends byte for byte: 1 to [`SECRET_PATH_LENGTH_MAX`]
    /// of the URL's unreserved characters (`A-Z a-z 0-9 - . _ ~`). Anything
    /// else (`#`, `?`, `/`, `%`, a space) is cut, split or re-encoded by some
    /// client, which then asks for a path the server doesn't answer.
    pub fn validate_secret_path(&self) -> Result<(), String> {
        let Some(secret) = &self.secret_path else {
            return Ok(());
        };
        if secret.is_empty() || secret.len() > SECRET_PATH_LENGTH_MAX {
            return Err(format!(
                "the RPC secret path must be 1 to {SECRET_PATH_LENGTH_MAX} characters, not {}",
                secret.len()
            ));
        }
        let unreserved = |c: char| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '~');
        // The error names where, never what: the secret is not to reach a log, even in part.
        if let Some(position) = secret.chars().position(|c| !unreserved(c)) {
            return Err(format!(
                "the RPC secret path may only hold A-Z, a-z, 0-9, '-', '.', '_' and '~': \
                 character {} is none of them",
                position + 1
            ));
        }
        Ok(())
    }

    /// The path every RPC request must carry: `/<secret>`, or nothing when
    /// no secret is set.
    pub fn secret_path_prefix(&self) -> String {
        self.secret_path
            .as_ref()
            .map(|secret| format!("/{secret}"))
            .unwrap_or_default()
    }

    /// The HTTP RPC URL a client on this machine uses, secret path included.
    /// A wildcard bind address is reached on loopback. Unlike the public URL
    /// a reverse proxy may advertise, this one always reaches this process.
    pub fn local_rpc_url(&self) -> String {
        let host = match self.bind_host.as_str() {
            "0.0.0.0" => "127.0.0.1",
            "::" | "[::]" => "[::1]",
            host => host,
        };
        format!(
            "http://{host}:{}{}",
            self.bind_port,
            self.secret_path_prefix()
        )
    }
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            bind_host: DEFAULT_NETWORK_HOST.to_string(),
            bind_port: DEFAULT_RPC_PORT,
            ws_port: DEFAULT_WS_PORT,
            gossip_port: DEFAULT_GOSSIP_PORT,
            tpu_port: DEFAULT_TPU_PORT,
            // Embedders run surfnets side by side, and clients find the port through
            // `getClusterNodes`.
            tpu_quic_port: 0,
            cheatcode_lock: None,
            secret_path: None,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct StudioConfig {
    pub bind_host: String,
    pub bind_port: u16,
}

impl StudioConfig {
    pub fn get_studio_base_url(&self) -> String {
        format!("{}:{}", self.bind_host, self.bind_port)
    }
}

impl Default for StudioConfig {
    fn default() -> Self {
        Self {
            bind_host: DEFAULT_NETWORK_HOST.to_string(),
            bind_port: CHANGE_TO_DEFAULT_STUDIO_PORT_ONCE_SUPERVISOR_MERGED,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "snake_case")]
pub struct CreateSurfnetRequest {
    pub domain: String,
    pub block_production_mode: BlockProductionMode,
    pub datasource_rpc_url: String,
    pub settings: Option<CloudSurfnetSettings>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "snake_case", default)]
pub struct CloudSurfnetSettings {
    pub database_url: Option<String>,
    pub profiling_disabled: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gating: Option<CloudSurfnetRpcGating>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "snake_case", default)]
pub struct CloudSurfnetRpcGating {
    pub private_methods_secret_token: Option<String>,
    pub private_methods: Vec<String>,
    pub public_methods: Vec<String>,
    pub disabled_methods: Vec<String>,
}

impl CloudSurfnetRpcGating {
    pub fn restricted() -> CloudSurfnetRpcGating {
        CloudSurfnetRpcGating {
            private_methods: vec![],
            private_methods_secret_token: None,
            public_methods: vec![],
            disabled_methods: vec![
                "surfnet_cloneProgramAccount".into(),
                "surfnet_profileTransaction".into(),
                "surfnet_getProfileResultsByTag".into(),
                "surfnet_setSupply".into(),
                "surfnet_setProgramAuthority".into(),
                "surfnet_getTransactionProfile".into(),
                "surfnet_registerIdl".into(),
                "surfnet_getActiveIdl".into(),
                "surfnet_getLocalSignatures".into(),
                "surfnet_timeTravel".into(),
                "surfnet_pauseClock".into(),
                "surfnet_resumeClock".into(),
                "surfnet_resetAccount".into(),
                "surfnet_resetNetwork".into(),
                "surfnet_exportSnapshot".into(),
                "surfnet_offlineAccount".into(),
                "surfnet_streamAccount".into(),
                "surfnet_streamAccounts".into(),
                "surfnet_getStreamedAccounts".into(),
                "snapshotSubscribe".into(),
            ],
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct CreateNetworkRequest {
    pub workspace_id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub datasource_rpc_url: String,
    pub block_production_mode: BlockProductionMode,
    pub profiling_enabled: Option<bool>,
}

impl CreateNetworkRequest {
    pub fn new(
        workspace_id: Uuid,
        name: String,
        description: Option<String>,
        datasource_rpc_url: String,
        block_production_mode: BlockProductionMode,
        profiling_enabled: bool,
    ) -> Self {
        Self {
            workspace_id,
            name,
            description,
            datasource_rpc_url,
            block_production_mode,
            profiling_enabled: Some(profiling_enabled),
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct CreateNetworkResponse {
    pub rpc_url: String,
}

#[derive(Serialize, Deserialize)]
pub struct DeleteNetworkRequest {
    pub workspace_id: Uuid,
    pub network_id: Uuid,
}

impl DeleteNetworkRequest {
    pub fn new(workspace_id: Uuid, network_id: Uuid) -> Self {
        Self {
            workspace_id,
            network_id,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub struct DeleteNetworkResponse;

#[serde_as]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct AccountUpdate {
    /// providing this value sets the lamports in the account
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub lamports: Option<u64>,
    /// providing this value sets the data held in this account, as a
    /// hex-encoded string
    #[serde_as(as = "Option<BytesOrString>")]
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "string"))]
    pub data: Option<Vec<u8>>,
    ///  providing this value sets the program that owns this account. If executable, the program that loads this account.
    pub owner: Option<String>,
    /// providing this value sets whether this account's data contains a loaded program (and is now read-only)
    pub executable: Option<bool>,
    /// providing this value sets the epoch at which this account will next owe rent
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub rent_epoch: Option<Epoch>,
}

#[derive(Debug, Clone)]
pub enum SetSomeAccount {
    Account(String),
    NoAccount,
}

impl<'de> Deserialize<'de> for SetSomeAccount {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SetSomeAccountVisitor;

        impl<'de> Visitor<'de> for SetSomeAccountVisitor {
            type Value = SetSomeAccount;

            fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
                formatter.write_str("a Pubkey String or the String 'null'")
            }

            fn visit_some<D_>(self, deserializer: D_) -> std::result::Result<Self::Value, D_::Error>
            where
                D_: Deserializer<'de>,
            {
                Deserialize::deserialize(deserializer).map(|v: String| match v.as_str() {
                    "null" => SetSomeAccount::NoAccount,
                    _ => SetSomeAccount::Account(v.to_string()),
                })
            }
        }

        deserializer.deserialize_option(SetSomeAccountVisitor)
    }
}

impl Serialize for SetSomeAccount {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            SetSomeAccount::Account(val) => serializer.serialize_str(val),
            SetSomeAccount::NoAccount => serializer.serialize_str("null"),
        }
    }
}

#[serde_as]
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct TokenAccountUpdate {
    /// providing this value sets the amount of the token in the account data
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub amount: Option<u64>,
    /// providing this value sets the delegate of the token account: a base58
    /// pubkey, or the literal string "null" to clear the delegate
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "string"))]
    pub delegate: Option<SetSomeAccount>,
    /// providing this value sets the state of the token account
    pub state: Option<String>,
    /// providing this value sets the amount authorized to the delegate
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub delegated_amount: Option<u64>,
    /// providing this value sets the close authority of the token account: a
    /// base58 pubkey, or the literal string "null" to clear the authority
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "string"))]
    pub close_authority: Option<SetSomeAccount>,
    /// providing this value configures the Token-2022 confidential-transfer
    /// extension on the account (Token-2022 only)
    pub confidential: Option<ConfidentialTransferAccountUpdate>,
}

/// Configures the Token-2022 `ConfidentialTransferAccount` extension on a token
/// account created via `surfnet_setTokenAccount`.
///
/// This is a test-only cheatcode: it fabricates a configured (and optionally
/// funded) confidential account directly, bypassing the real on-chain
/// configure / deposit / apply-pending-balance instruction flow.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct ConfidentialTransferAccountUpdate {
    /// The owner's ElGamal public key (base58 or base64, 32 bytes). Required —
    /// the confidential balance is encrypted to this key, and confidential
    /// payment clients read it off the account to encrypt transfers.
    pub elgamal_pubkey: String,
    /// The owner's AES (authenticated-encryption) secret key (base58 or base64,
    /// 16 bytes). Required. Produces the `decryptable_available_balance` the
    /// owner reads to learn its balance — even a zero-balance receive-only
    /// account needs a valid `encrypt(0)` here (a placeholder would fail
    /// owner-side balance reads), so this is mandatory for every confidential
    /// account. Modeled as `Option` only so the field can be validated with a
    /// clear error message when omitted.
    #[cfg_attr(feature = "ts-bindings", ts(as = "String"))]
    pub aes_key: Option<String>,
    /// The confidential available balance to set (default 0).
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub amount: Option<u64>,
    /// Whether the account is approved for confidential transfers (default true).
    pub approved: Option<bool>,
    /// Whether the account accepts incoming confidential credits (default true).
    pub allow_confidential_credits: Option<bool>,
    /// Whether the base account accepts incoming non-confidential credits
    /// (default true).
    pub allow_non_confidential_credits: Option<bool>,
    /// The maximum pending-balance credit counter (default 65536).
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub maximum_pending_balance_credit_counter: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct MintUpdate {
    /// providing this value sets the number of decimals of the mint
    pub decimals: Option<u8>,
    /// providing this value sets the mint authority: a base58 pubkey, or the
    /// literal string "null" to clear the authority
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "string"))]
    pub mint_authority: Option<SetSomeAccount>,
    /// providing this value sets the total supply of the mint
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub supply: Option<u64>,
    /// providing this value writes the Token-2022 confidential-transfer mint
    /// extension (Token-2022 only)
    pub confidential: Option<ConfidentialTransferMintUpdate>,
}

/// Writes the Token-2022 `ConfidentialTransferMint` extension on a mint created
/// via `surfnet_setMint`.
///
/// This is a test-only cheatcode: it writes the extension directly, bypassing
/// the real on-chain `ConfidentialTransferInitializeMint` instruction, so a mint
/// with a chosen auditor can be created without forking one from mainnet.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct ConfidentialTransferMintUpdate {
    /// The authority that approves new confidential accounts and updates this
    /// config (base58). Omitted keeps the current value, null when first written;
    /// an explicit null removes the authority.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "string | null"))]
    pub authority: Option<Option<String>>,
    /// The auditor's ElGamal public key (base58 or base64, 32 bytes), which every
    /// confidential transfer on this mint also encrypts its amount to. Omitted
    /// keeps the current value, null (no auditor) when first written; an explicit
    /// null removes the auditor.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "serde_with::rust::double_option"
    )]
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "string | null"))]
    pub auditor_elgamal_pubkey: Option<Option<String>>,
    /// Whether new confidential accounts are approved on creation. Omitted keeps
    /// the current value, true when first written.
    pub auto_approve_new_accounts: Option<bool>,
}

/// The owner's confidential-transfer secrets, passed to
/// `surfnet_getConfidentialBalance` so it can decrypt the account.
///
/// Each key unlocks a different half of the balance, so they are independently
/// optional: a caller holding only one still gets the half it can read.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct ConfidentialBalanceKeys {
    /// The owner's AES key (base58 or base64, 16 bytes). Decrypts the available
    /// balance.
    pub aes_key: Option<String>,
    /// The owner's ElGamal *secret* key (base58 or base64, 32 bytes), not the
    /// public key stored on the account. Decrypts the pending balance.
    pub elgamal_secret_key: Option<String>,
}

/// The decrypted confidential-transfer balances of a Token-2022 token account,
/// returned by `surfnet_getConfidentialBalance`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
// Not `optional_fields`: nothing here is skipped on serialize, so a `None`
// balance reaches the client as an explicit `null` key rather than an absent
// one. The bindings have to say nullable, not optional.
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct GetConfidentialBalanceResponse {
    /// The available (spendable) balance, or `null` if no `aesKey` was supplied.
    pub available: Option<u64>,
    /// The pending (credited but not yet applied) balance, or `null` if no
    /// `elgamalSecretKey` was supplied.
    pub pending: Option<u64>,
    /// How many confidential credits are sitting in the pending balance. Non-zero
    /// means an `ApplyPendingBalance` is required before they show up in
    /// `available`.
    pub pending_balance_credit_counter: u64,
}

/// The confidential-transfer keys derived for a token account, returned by
/// `surfnet_deriveConfidentialKeys`. All three are base58-encoded and feed
/// directly into the other confidential cheatcodes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct DeriveConfidentialKeysResponse {
    /// The ElGamal public key: `surfnet_setTokenAccount`'s `elgamalPubkey`.
    pub elgamal_pubkey: String,
    /// The ElGamal secret key: `surfnet_getConfidentialBalance`'s
    /// `elgamalSecretKey`.
    pub elgamal_secret_key: String,
    /// The AES key: the `aesKey` of both of the above.
    pub aes_key: String,
}

// token supply update for set supply method in SVM tricks
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct SupplyUpdate {
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub total: Option<u64>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub circulating: Option<u64>,
    #[cfg_attr(feature = "ts-bindings", ts(optional, type = "number | bigint"))]
    pub non_circulating: Option<u64>,
    pub non_circulating_accounts: Option<Vec<String>>,
}

#[derive(Clone, Debug, PartialEq, Copy)]
pub enum UuidOrSignature {
    Uuid(Uuid),
    Signature(Signature),
}

impl std::fmt::Display for UuidOrSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            UuidOrSignature::Uuid(uuid) => write!(f, "{}", uuid),
            UuidOrSignature::Signature(signature) => write!(f, "{}", signature),
        }
    }
}

impl<'de> Deserialize<'de> for UuidOrSignature {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let s = String::deserialize(deserializer)?;

        if let Ok(uuid) = Uuid::parse_str(&s) {
            return Ok(UuidOrSignature::Uuid(uuid));
        }

        if let Ok(signature) = s.parse::<Signature>() {
            return Ok(UuidOrSignature::Signature(signature));
        }

        Err(serde::de::Error::custom(
            "expected a Uuid or a valid Solana Signature",
        ))
    }
}

impl Serialize for UuidOrSignature {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            UuidOrSignature::Uuid(uuid) => serializer.serialize_str(&uuid.to_string()),
            UuidOrSignature::Signature(signature) => {
                serializer.serialize_str(&signature.to_string())
            }
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub enum DataIndexingCommand {
    ProcessCollection(Uuid),
    ProcessCollectionEntriesPack(Uuid, Vec<u8>),
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct JitoBundleStatus {
    #[serde(rename = "bundle_id")]
    pub bundle_id: String,
    pub transactions: Vec<String>,
    pub slot: u64,
    pub confirmation_status: solana_transaction_status::TransactionConfirmationStatus,
    pub err: std::result::Result<(), TransactionError>,
}

// Define a wrapper struct
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionedIdl(pub Slot, pub Idl);

// Implement ordering based on Slot
impl PartialEq for VersionedIdl {
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0
    }
}

impl Eq for VersionedIdl {}

impl PartialOrd for VersionedIdl {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for VersionedIdl {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.cmp(&other.0)
    }
}

#[derive(Debug, Clone)]
pub struct FifoMap<K, V> {
    // IndexMap is a map that preserves the insertion order of the keys. (It will be used for the FIFO eviction)
    map: IndexMap<K, V>,
}

impl<K: std::hash::Hash + Eq, V> Default for FifoMap<K, V> {
    fn default() -> Self {
        Self::new(DEFAULT_PROFILING_MAP_CAPACITY)
    }
}
impl<K: std::hash::Hash + Eq, V> FifoMap<K, V> {
    pub fn new(capacity: usize) -> Self {
        Self {
            map: IndexMap::with_capacity(capacity),
        }
    }

    pub fn capacity(&self) -> usize {
        self.map.capacity()
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    /// Insert a key/value. If `K` is new and we're full, evict the oldest (FIFO)
    /// Returns a tuple of (old_value, evicted_key):
    /// - old_value: The previous value if this was an update to an existing key
    /// - evicted_key: The key that was evicted if the map was at capacity
    pub fn insert(&mut self, key: K, value: V) -> (Option<V>, Option<K>) {
        if self.map.contains_key(&key) {
            // Update doesn't change insertion order in IndexMap
            return (self.map.insert(key, value), None);
        }
        let evicted_key = if self.map.len() == self.map.capacity() {
            // Evict oldest (index 0). O(n) due shifting the rest of the map
            // We could use a hashmap + vecdeque to get O(1) here, but then we'd have to handle removing from both maps, storing the index, and managing the eviction.
            // This is a good compromise between performance and simplicity. And thinking about memory usage, this is probably the best way to go.
            self.map.shift_remove_index(0).map(|(k, _)| k)
        } else {
            None
        };
        self.map.insert(key, value);
        (None, evicted_key)
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.map.get(key)
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        self.map.get_mut(key)
    }

    pub fn contains_key(&self, key: &K) -> bool {
        self.map.contains_key(key)
    }

    /// Removes a key from the map, returning the value if present.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.map.shift_remove(key)
    }

    // This is a wrapper around the IndexMap::iter() method, but it preserves the insertion order of the keys.
    // It's used to iterate over the profiling map in the order of the keys being inserted.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = (&K, &V)> {
        self.map.iter()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct AccountSnapshot {
    pub lamports: u64,
    pub owner: String,
    pub executable: bool,
    pub rent_epoch: u64,
    /// Base64 encoded data
    pub data: String,
    /// Parsed account data if available
    #[cfg_attr(
        feature = "ts-bindings",
        ts(as = "Option<crate::ts_bindings::ParsedAccountDef>")
    )]
    pub parsed_data: Option<ParsedAccount>,
}

impl AccountSnapshot {
    pub fn new(
        lamports: u64,
        owner: String,
        executable: bool,
        rent_epoch: u64,
        data: String,
        parsed_data: Option<ParsedAccount>,
    ) -> Self {
        Self {
            lamports,
            owner,
            executable,
            rent_epoch,
            data,
            parsed_data,
        }
    }

    /// Convert the snapshot back to a Solana Account
    pub fn to_account(&self) -> Result<solana_account::Account, String> {
        use std::str::FromStr;

        use base64::Engine;
        use solana_pubkey::Pubkey;

        let owner =
            Pubkey::from_str(&self.owner).map_err(|e| format!("Invalid owner pubkey: {}", e))?;

        let data = base64::engine::general_purpose::STANDARD
            .decode(&self.data)
            .map_err(|e| format!("Failed to decode base64 data: {}", e))?;

        Ok(solana_account::Account {
            lamports: self.lamports,
            data,
            owner,
            executable: self.executable,
            rent_epoch: self.rent_epoch,
        })
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct ExportSnapshotConfig {
    pub include_parsed_accounts: Option<bool>,
    pub filter: Option<ExportSnapshotFilter>,
    pub scope: ExportSnapshotScope,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub enum ExportSnapshotScope {
    #[default]
    Network,
    PreTransaction(String),
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct ExportSnapshotFilter {
    pub include_program_accounts: Option<bool>,
    pub include_accounts: Option<Vec<String>>,
    pub exclude_accounts: Option<Vec<String>>,
    /// When true, omit accounts owned by the sysvar program.
    pub exclude_sysvars: Option<bool>,
    /// When true, omit accounts whose pubkey is a known agave feature gate
    /// (as defined by the `agave_feature_set::FEATURE_NAMES` set built into
    /// this surfpool binary). Feature gates added upstream after this version
    /// will not be excluded.
    pub exclude_feature_gates: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct ResetAccountConfig {
    pub include_owned_accounts: Option<bool>,
}

impl Default for ResetAccountConfig {
    fn default() -> Self {
        Self {
            include_owned_accounts: Some(false),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct StreamAccountConfig {
    pub include_owned_accounts: Option<bool>,
}

impl Default for StreamAccountConfig {
    fn default() -> Self {
        Self {
            include_owned_accounts: Some(false),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct StreamAccountsEntry {
    pub pubkey: String,
    #[serde(default)]
    pub include_owned_accounts: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct OfflineAccountConfig {
    pub include_owned_accounts: Option<bool>,
}

impl Default for OfflineAccountConfig {
    fn default() -> Self {
        Self {
            include_owned_accounts: Some(false),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct StreamedAccountInfo {
    pub pubkey: String,
    pub include_owned_accounts: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct GetSurfnetInfoResponse {
    pub runbook_executions: Vec<RunbookExecutionStatusReport>,
    /// Kept out of the generated TypeScript bindings. `SurfnetStartupStatus`
    /// serializes through a hand-written impl that flattens the sum type onto
    /// `{ phase, planSealed, tasks, error }`, and ts-rs derives from the Rust
    /// shape rather than from that impl, so exporting it would need a
    /// hand-maintained `ts(type = ...)` mirroring the wire format in a second
    /// place. TypeScript clients read readiness from `runbookExecutions`,
    /// which is the compatibility path this field exists to make safe.
    #[serde(default)]
    #[cfg_attr(feature = "ts-bindings", ts(skip))]
    pub startup: SurfnetStartupStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct GetStreamedAccountsResponse {
    accounts: Vec<StreamedAccountInfo>,
}
impl GetStreamedAccountsResponse {
    pub fn from_iter<I>(streamed_accounts: I) -> Self
    where
        I: IntoIterator<Item = (String, bool)>,
    {
        let accounts = streamed_accounts
            .into_iter()
            .map(|(pubkey, include_owned_accounts)| StreamedAccountInfo {
                pubkey,
                include_owned_accounts,
            })
            .collect();
        Self { accounts }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[cfg_attr(feature = "ts-bindings", derive(ts_rs::TS), ts(export))]
pub struct RunbookExecutionStatusReport {
    #[cfg_attr(feature = "ts-bindings", ts(type = "bigint"))]
    pub started_at: u32,
    #[cfg_attr(feature = "ts-bindings", ts(type = "bigint | null"))]
    pub completed_at: Option<u32>,
    pub runbook_id: String,
    pub errors: Option<Vec<String>>,
}
impl RunbookExecutionStatusReport {
    pub fn new(runbook_id: String) -> Self {
        Self {
            started_at: Local::now().timestamp() as u32,
            completed_at: None,
            runbook_id,
            errors: None,
        }
    }
    pub fn mark_completed(&mut self, error: Option<Vec<String>>) {
        self.completed_at = Some(Local::now().timestamp() as u32);
        self.errors = error;
    }
}

/// WebSocket subscription counts
#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default)]
pub struct WsSubscriptions {
    pub signatures: usize,
    pub accounts: usize,
    pub slots: usize,
    pub logs: usize,
}

/// Surfpool node status information
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SurfpoolStatus {
    pub slot: u64,
    pub epoch: u64,
    pub slot_index: u64,
    pub transactions_count: u64,
    pub transactions_processed: u64,
    pub uptime_ms: u64,
    pub ws_subscriptions: WsSubscriptions,
}

#[cfg(feature = "prometheus")]
fn default_prometheus_addr() -> String {
    "0.0.0.0:9000".to_string()
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CheatcodeConfig {
    pub lockout: bool, // if true, allows disabling even the `surfnet_enableCheatcodes`/`surfnetdisableCheatcodes` methods
    pub disabled: DisabledCheatcodes,
}

/// The methods a [`CheatcodeConfig`] refuses.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DisabledCheatcodes {
    /// Every gated method, for good: see [`CheatcodeConfig::lock_all`].
    All,
    /// These methods.
    Methods(Vec<DisabledCheatcode>),
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DisabledCheatcode {
    pub method: String,
    /// Disabled with lockout: it stays disabled for the life of the surfnet,
    /// nothing re-enables it, so locking is one-way.
    pub locked: bool,
}

#[derive(Serialize, Deserialize, Default)]
#[cfg_attr(
    feature = "ts-bindings",
    derive(ts_rs::TS),
    ts(export, optional_fields)
)]
pub struct CheatcodeControlConfig {
    pub lockout: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CheatcodeFilter {
    All(String),
    List(Vec<String>), // disables cheatcodes in a named list
}

impl CheatcodeFilter {
    /// Every cheatcode: `"all"` on the wire.
    pub fn all() -> Self {
        Self::All("all".to_string())
    }

    /// These cheatcode methods, e.g. `["surfnet_setAccount"]`.
    pub fn list<I, S>(methods: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self::List(methods.into_iter().map(Into::into).collect())
    }

    /// Fails on `All` with anything but `"all"`, or a list naming a method
    /// that [`is_lockable_method`] rejects. A lock that names a typo would
    /// leave the method it meant open, so a surfnet must not start with one.
    pub fn validate(&self) -> Result<(), String> {
        match self {
            Self::All(all) if all == "all" => Ok(()),
            Self::All(other) => Err(format!(
                "invalid cheatcode filter `{other}`: expected `all` or a list of cheatcode methods"
            )),
            Self::List(methods) => {
                let unknown: Vec<&str> = methods
                    .iter()
                    .map(String::as_str)
                    .filter(|m| !is_lockable_method(m))
                    .collect();
                if unknown.is_empty() {
                    Ok(())
                } else {
                    Err(format!("not lockable methods: {}", unknown.join(", ")))
                }
            }
        }
    }
}

/// Canonical list of the `surfnet_*` cheatcode JSON-RPC methods.
///
/// This is the single source of truth for downstream bindings (e.g. the
/// generated TypeScript method manifest). A test in
/// `surfpool-core/src/rpc/surfnet_cheatcodes.rs` asserts it matches the
/// methods actually registered by the `SurfnetCheatcodes` trait, so adding,
/// removing, or renaming a cheatcode without updating this list fails CI.
pub const SURFNET_CHEATCODE_METHODS: [&str; 29] = [
    "surfnet_cloneProgramAccount",
    "surfnet_deriveConfidentialKeys",
    "surfnet_disableCheatcode",
    "surfnet_enableCheatcode",
    "surfnet_exportSnapshot",
    "surfnet_getActiveIdl",
    "surfnet_getConfidentialBalance",
    "surfnet_getLocalSignatures",
    "surfnet_getProfileResultsByTag",
    "surfnet_getStreamedAccounts",
    "surfnet_getSurfnetInfo",
    "surfnet_getTransactionProfile",
    "surfnet_offlineAccount",
    "surfnet_pauseClock",
    "surfnet_profileTransaction",
    "surfnet_registerIdl",
    "surfnet_registerScenario",
    "surfnet_resetAccount",
    "surfnet_resetNetwork",
    "surfnet_resumeClock",
    "surfnet_setAccount",
    "surfnet_setMint",
    "surfnet_setProgramAuthority",
    "surfnet_setSupply",
    "surfnet_setTokenAccount",
    "surfnet_streamAccount",
    "surfnet_streamAccounts",
    "surfnet_timeTravel",
    "surfnet_writeProgram",
];

/// Non-`surfnet_*` methods that a client handed a surfnet must not have:
/// `requestAirdrop` mints SOL out of thin air, `snapshotSubscribe` (WebSocket)
/// overwrites accounts with a client-supplied snapshot, and the admin methods
/// stop the surfnet or load native code into its process. They are refused only once every cheatcode
/// is locked; a surfnet that isn't locked keeps them, so wallets and tests
/// that airdrop, and `surfpool stop`, keep working after
/// `surfnet_disableCheatcode`.
pub const GATED_RPC_METHODS: [&str; 6] = [
    "requestAirdrop",
    "snapshotSubscribe",
    "exit",
    "loadPlugin",
    "reloadPlugin",
    "unloadPlugin",
];

/// Whether `method` is subject to cheatcode gating.
pub fn is_gated_method(method: &str) -> bool {
    method.starts_with("surfnet_") || GATED_RPC_METHODS.contains(&method)
}

/// Whether `method` can be named in a startup cheatcode lock: a known
/// `surfnet_*` cheatcode or one of the [`GATED_RPC_METHODS`].
pub fn is_lockable_method(method: &str) -> bool {
    SURFNET_CHEATCODE_METHODS.contains(&method) || GATED_RPC_METHODS.contains(&method)
}

impl CheatcodeConfig {
    pub fn new() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(CheatcodeConfig {
            lockout: false,
            disabled: DisabledCheatcodes::Methods(vec![]),
        }))
    }

    /// A config with `lock` already applied: [`CheatcodeFilter::All`] locks
    /// the whole surfnet (see [`Self::lock_all`]), a list locks those methods.
    pub fn with_lock(lock: Option<&CheatcodeFilter>) -> Arc<Mutex<Self>> {
        let config = Self::new();
        {
            let mut guard = config.lock().unwrap();
            match lock {
                None => {}
                Some(CheatcodeFilter::All(_)) => guard.lock_all(),
                Some(CheatcodeFilter::List(methods)) => guard.lock_methods(methods),
            }
        }
        config
    }

    /// The disabled methods, in the shape of the RPC parameter.
    pub fn filter(&self) -> CheatcodeFilter {
        match &self.disabled {
            DisabledCheatcodes::All => CheatcodeFilter::all(),
            DisabledCheatcodes::Methods(methods) => {
                CheatcodeFilter::list(methods.iter().map(|m| m.method.clone()))
            }
        }
    }

    /// Disable every gated method, permanently: all `surfnet_*` methods and
    /// the methods in [`GATED_RPC_METHODS`] (`requestAirdrop`, `exit`, plugin
    /// loading).
    pub fn lock_all(&mut self) {
        self.lockout = true;
        self.disabled = DisabledCheatcodes::All;
    }

    /// Disable `methods`, permanently. Methods already disabled are locked.
    pub fn lock_methods(&mut self, methods: &[String]) {
        self.lockout = true;
        let DisabledCheatcodes::Methods(disabled) = &mut self.disabled else {
            return;
        };
        for method in methods {
            match disabled.iter_mut().find(|d| &d.method == method) {
                Some(entry) => entry.locked = true,
                None => disabled.push(DisabledCheatcode {
                    method: method.clone(),
                    locked: true,
                }),
            }
        }
    }

    /// Whether `cheatcode` can never be re-enabled.
    pub fn is_locked(&self, cheatcode: &str) -> bool {
        match &self.disabled {
            DisabledCheatcodes::All => true,
            DisabledCheatcodes::Methods(disabled) => {
                disabled.iter().any(|d| d.locked && d.method == cheatcode)
            }
        }
    }

    /// Re-enable every cheatcode that isn't locked.
    pub fn enable_all(&mut self) -> Result<(), String> {
        let DisabledCheatcodes::Methods(disabled) = &mut self.disabled else {
            return Err("All cheatcodes are locked".to_string());
        };
        disabled.retain(|d| d.locked);
        Ok(())
    }

    pub fn lockout(&mut self) {
        self.lockout = true;
    }

    pub fn disable_all(&mut self, lockout: bool, available_cheatcodes: Vec<String>) {
        if lockout {
            self.lock_all();
            return;
        }
        let DisabledCheatcodes::Methods(disabled) = &mut self.disabled else {
            return;
        };
        let CheatcodeFilter::List(methods) = Self::filter_all_list(false, available_cheatcodes)
        else {
            return;
        };
        let mut all: Vec<DisabledCheatcode> = methods
            .into_iter()
            .map(|method| DisabledCheatcode {
                locked: disabled.iter().any(|d| d.locked && d.method == method),
                method,
            })
            .collect();
        // Locks survive, including on methods outside `available_cheatcodes`.
        for locked in disabled.drain(..).filter(|d| d.locked) {
            if !all.iter().any(|d| d.method == locked.method) {
                all.push(locked);
            }
        }
        *disabled = all;
    }

    pub fn disable_cheatcode(&mut self, cheatcode: &String) -> Result<(), String> {
        if !self.lockout
            && (cheatcode.eq("surfnet_enableCheatcode") || cheatcode.eq("surfnet_disableCheatcode"))
        {
            return Err("Cannot disable surfnet_disableCheatcode or surfnet_enableCheatcode while lockout is false".to_string());
        }

        let DisabledCheatcodes::Methods(disabled) = &mut self.disabled else {
            return Err("All cheatcodes disabled".to_string());
        };
        if disabled.iter().any(|d| &d.method == cheatcode) {
            return Err("Cheatcode already disabled".to_string());
        }
        disabled.push(DisabledCheatcode {
            method: cheatcode.clone(),
            locked: false,
        });
        Ok(())
    }

    pub fn enable_cheatcode(&mut self, cheatcode: &str) -> Result<(), String> {
        if self.is_locked(cheatcode) {
            return Err(format!(
                "Cheatcode {cheatcode} is locked and cannot be re-enabled"
            ));
        }
        let DisabledCheatcodes::Methods(disabled) = &mut self.disabled else {
            return Err("All cheatcodes are disabled".to_string());
        };
        let Some(pos) = disabled.iter().position(|d| d.method == cheatcode) else {
            return Err("Cheatcode isn't disabled".to_string());
        };
        disabled.remove(pos);
        Ok(())
    }

    pub fn is_cheatcode_disabled(&self, cheatcode: &String) -> bool {
        match &self.disabled {
            DisabledCheatcodes::All => true,
            DisabledCheatcodes::Methods(disabled) => {
                disabled.iter().any(|d| &d.method == cheatcode)
            }
        }
    }

    pub fn filter_all_list(lockout: bool, available_cheatcodes: Vec<String>) -> CheatcodeFilter {
        // when lockout == true, it's important to disable surfnet_disableCheatcode as well
        // since calling surfnet_disableCheatcode with lockout == false will override the current config, which is a bug
        if lockout {
            CheatcodeFilter::All("all".to_string())
        } else {
            // remove `surfnet_disableCheatcode` and `surfnet_enableCheatcode` from the list of available cheatcodes
            let filter = available_cheatcodes
                .into_iter()
                .filter(|c| c.ne("surfnet_disableCheatcode") && c.ne("surfnet_enableCheatcode"))
                .collect();
            CheatcodeFilter::List(filter)
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use solana_account_decoder_client_types::{ParsedAccount, UiAccountData};

    use super::*;

    #[test]
    fn test_disable_cheatcode_with_lockout_allows_protected_methods() {
        // This test catches the bug where lockout was not propagated to
        // CheatcodeConfig before calling disable_cheatcode(), causing
        // "Cannot disable surfnet_disableCheatcode or surfnet_enableCheatcode
        // while lockout is false" even when the request included lockout: true.
        let config = CheatcodeConfig::new();
        let mut config = config.lock().unwrap();

        // Simulate the RPC layer propagating lockout before processing the list
        config.lockout();

        // These should succeed because lockout is set
        assert!(
            config
                .disable_cheatcode(&"surfnet_setAccount".to_string())
                .is_ok()
        );
        assert!(
            config
                .disable_cheatcode(&"surfnet_enableCheatcode".to_string())
                .is_ok()
        );
        assert!(
            config
                .disable_cheatcode(&"surfnet_disableCheatcode".to_string())
                .is_ok()
        );
    }

    #[test]
    fn test_disable_cheatcode_without_lockout_rejects_protected_methods() {
        let config = CheatcodeConfig::new();
        let mut config = config.lock().unwrap();

        // Without lockout, disabling protected methods should fail
        assert!(
            config
                .disable_cheatcode(&"surfnet_enableCheatcode".to_string())
                .is_err()
        );
        assert!(
            config
                .disable_cheatcode(&"surfnet_disableCheatcode".to_string())
                .is_err()
        );

        // But regular cheatcodes should still work
        assert!(
            config
                .disable_cheatcode(&"surfnet_setAccount".to_string())
                .is_ok()
        );
    }

    #[test]
    fn test_disable_all_with_lockout_persists_lockout_flag() {
        // This test catches the bug where disable_all() did not set
        // self.lockout = true, so subsequent operations would not see lockout.
        let config = CheatcodeConfig::new();
        let mut config = config.lock().unwrap();

        let available = vec![
            "surfnet_setAccount".to_string(),
            "surfnet_enableCheatcode".to_string(),
            "surfnet_disableCheatcode".to_string(),
        ];

        config.disable_all(true, available);
        assert!(config.lockout);
    }

    #[test]
    fn test_disable_all_without_lockout_does_not_set_lockout() {
        let config = CheatcodeConfig::new();
        let mut config = config.lock().unwrap();

        let available = vec![
            "surfnet_setAccount".to_string(),
            "surfnet_enableCheatcode".to_string(),
            "surfnet_disableCheatcode".to_string(),
        ];

        config.disable_all(false, available);
        assert!(!config.lockout);
    }

    #[test]
    fn locked_methods_cannot_be_re_enabled() {
        let config = CheatcodeConfig::new();
        let mut config = config.lock().unwrap();
        let set_account = "surfnet_setAccount".to_string();

        config.lock_methods(std::slice::from_ref(&set_account));
        assert!(config.is_cheatcode_disabled(&set_account));
        assert!(config.enable_cheatcode(&set_account).is_err());

        // Enabling everything leaves locked methods disabled.
        config.enable_all().unwrap();
        assert!(config.is_cheatcode_disabled(&set_account));
        assert!(!config.is_cheatcode_disabled(&"surfnet_timeTravel".to_string()));
    }

    #[test]
    fn disable_all_without_lockout_keeps_locks() {
        let config = CheatcodeConfig::new();
        let mut config = config.lock().unwrap();
        config.lock_methods(&["surfnet_setAccount".to_string()]);

        config.disable_all(false, vec!["surfnet_timeTravel".to_string()]);
        config.enable_all().unwrap();
        assert!(config.is_cheatcode_disabled(&"surfnet_setAccount".to_string()));
        assert!(!config.is_cheatcode_disabled(&"surfnet_timeTravel".to_string()));
    }

    #[test]
    fn lock_all_gates_airdrops_and_cannot_be_undone() {
        let config = CheatcodeConfig::with_lock(Some(&CheatcodeFilter::all()));
        let mut config = config.lock().unwrap();

        for method in [
            "surfnet_setAccount",
            "surfnet_enableCheatcode",
            "requestAirdrop",
            "exit",
            "loadPlugin",
            "snapshotSubscribe",
        ] {
            assert!(
                config.is_cheatcode_disabled(&method.to_string()),
                "{method}"
            );
            assert!(config.is_locked(method), "{method}");
        }
        assert!(config.enable_all().is_err());
        assert!(config.enable_cheatcode("surfnet_setAccount").is_err());
    }

    #[test]
    fn validate_rejects_unknown_cheatcodes() {
        assert!(CheatcodeFilter::all().validate().is_ok());
        assert!(
            CheatcodeFilter::list(["surfnet_setAccount", "surfnet_timeTravel"])
                .validate()
                .is_ok()
        );
        assert!(
            CheatcodeFilter::list(["surfnet_setAccount", "snapshotSubscribe"])
                .validate()
                .is_ok()
        );
        let error = CheatcodeFilter::list(["surfnet_setAccount", "surfnet_setAcount", "getSlot"])
            .validate()
            .unwrap_err();
        assert!(error.contains("surfnet_setAcount, getSlot"), "{error}");
        assert!(
            CheatcodeFilter::All("everything".into())
                .validate()
                .is_err()
        );
    }

    #[test]
    fn only_a_full_lock_gates_airdrops() {
        let config = CheatcodeConfig::new();
        let mut config = config.lock().unwrap();
        let airdrop = "requestAirdrop".to_string();

        config.disable_all(false, vec!["surfnet_setAccount".to_string()]);
        assert!(!config.is_cheatcode_disabled(&airdrop));
        config.lock_methods(&["surfnet_timeTravel".to_string()]);
        assert!(!config.is_cheatcode_disabled(&airdrop));

        config.lock_all();
        assert!(config.is_cheatcode_disabled(&airdrop));
        assert!(is_gated_method("requestAirdrop"));
        assert!(is_gated_method("exit"));
        assert!(!is_gated_method("getSlot"));
        assert!(!is_gated_method("listPlugins"));
    }

    #[test]
    fn print_ui_keyed_profile_result() {
        let pubkey = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let readonly_account_state = UiAccount {
            lamports: 100,
            data: UiAccountData::Binary(
                "ABCDEFG".into(),
                solana_account_decoder_client_types::UiAccountEncoding::Base64,
            ),
            owner: owner.to_string(),
            executable: false,
            rent_epoch: 0,
            space: Some(100),
        };

        let account_1 = UiAccount {
            lamports: 100,
            data: UiAccountData::Json(ParsedAccount {
                program: "custom-program".into(),
                parsed: json!({
                    "field1": "value1",
                    "field2": "value2"
                }),
                space: 50,
            }),
            owner: owner.to_string(),
            executable: false,
            rent_epoch: 0,
            space: Some(100),
        };

        let account_2 = UiAccount {
            lamports: 100,
            data: UiAccountData::Json(ParsedAccount {
                program: "custom-program".into(),
                parsed: json!({
                    "field1": "updated-value1",
                    "field2": "updated-value2"
                }),
                space: 50,
            }),
            owner: owner.to_string(),
            executable: false,
            rent_epoch: 0,
            space: Some(100),
        };
        let profile_result = UiKeyedProfileResult {
            slot: 123,
            key: UuidOrSignature::Uuid(Uuid::new_v4()),
            instruction_profiles: Some(vec![
                UiProfileResult {
                    account_states: IndexMap::from_iter([
                        (
                            pubkey,
                            UiAccountProfileState::Writable(UiAccountChange::Create(
                                account_1.clone(),
                            )),
                        ),
                        (owner, UiAccountProfileState::Readonly),
                    ]),
                    compute_units_consumed: 100,
                    log_messages: Some(vec![
                        "Log message: Creating Account".to_string(),
                        "Log message: Account created".to_string(),
                    ]),
                    error_message: None,
                },
                UiProfileResult {
                    account_states: IndexMap::from_iter([
                        (
                            pubkey,
                            UiAccountProfileState::Writable(UiAccountChange::Update(
                                account_1,
                                account_2.clone(),
                            )),
                        ),
                        (owner, UiAccountProfileState::Readonly),
                    ]),
                    compute_units_consumed: 100,
                    log_messages: Some(vec![
                        "Log message: Updating Account".to_string(),
                        "Log message: Account updated".to_string(),
                    ]),
                    error_message: None,
                },
                UiProfileResult {
                    account_states: IndexMap::from_iter([
                        (
                            pubkey,
                            UiAccountProfileState::Writable(UiAccountChange::Delete(account_2)),
                        ),
                        (owner, UiAccountProfileState::Readonly),
                    ]),
                    compute_units_consumed: 100,
                    log_messages: Some(vec![
                        "Log message: Deleting Account".to_string(),
                        "Log message: Account deleted".to_string(),
                    ]),
                    error_message: None,
                },
            ]),
            transaction_profile: UiProfileResult {
                account_states: IndexMap::from_iter([
                    (
                        pubkey,
                        UiAccountProfileState::Writable(UiAccountChange::Unchanged(None)),
                    ),
                    (owner, UiAccountProfileState::Readonly),
                ]),
                compute_units_consumed: 300,
                log_messages: Some(vec![
                    "Log message: Creating Account".to_string(),
                    "Log message: Account created".to_string(),
                    "Log message: Updating Account".to_string(),
                    "Log message: Account updated".to_string(),
                    "Log message: Deleting Account".to_string(),
                    "Log message: Account deleted".to_string(),
                ]),
                error_message: None,
            },
            readonly_account_states: IndexMap::from_iter([(owner, readonly_account_state)]),
        };
        println!("{}", serde_json::to_string_pretty(&profile_result).unwrap());
    }

    #[test]
    fn test_profiling_map_capacity() {
        let profiling_map = FifoMap::<Signature, KeyedProfileResult>::new(10);
        assert_eq!(profiling_map.capacity(), 10);
    }

    #[test]
    fn test_profiling_map_len() {
        let profiling_map = FifoMap::<Signature, KeyedProfileResult>::new(10);
        assert!(profiling_map.len() == 0);
    }

    #[test]
    fn test_profiling_map_is_empty() {
        let profiling_map = FifoMap::<Signature, KeyedProfileResult>::new(10);
        assert_eq!(profiling_map.is_empty(), true);
    }

    #[test]
    fn test_profiling_map_insert() {
        let mut profiling_map = FifoMap::<Signature, KeyedProfileResult>::new(10);
        let key = Signature::default();
        let value = KeyedProfileResult::new(
            1,
            UuidOrSignature::Signature(key),
            None,
            ProfileResult::new(BTreeMap::new(), BTreeMap::new(), 0, None, None),
            HashMap::new(),
        );
        profiling_map.insert(key, value.clone());
        assert_eq!(profiling_map.len(), 1);
    }

    #[test]
    fn test_profiling_map_get() {
        let mut profiling_map = FifoMap::<Signature, KeyedProfileResult>::new(10);
        let key = Signature::default();
        let value = KeyedProfileResult::new(
            1,
            UuidOrSignature::Signature(key),
            None,
            ProfileResult::new(BTreeMap::new(), BTreeMap::new(), 0, None, None),
            HashMap::new(),
        );
        profiling_map.insert(key, value.clone());

        assert_eq!(profiling_map.get(&key), Some(&value));
    }

    #[test]
    fn test_profiling_map_get_mut() {
        let mut profiling_map = FifoMap::<Signature, KeyedProfileResult>::new(10);
        let key = Signature::default();
        let mut value = KeyedProfileResult::new(
            1,
            UuidOrSignature::Signature(key),
            None,
            ProfileResult::new(BTreeMap::new(), BTreeMap::new(), 0, None, None),
            HashMap::new(),
        );
        profiling_map.insert(key, value.clone());
        assert_eq!(profiling_map.get_mut(&key), Some(&mut value));
    }

    #[test]
    fn test_profiling_map_contains_key() {
        let mut profiling_map = FifoMap::<Signature, KeyedProfileResult>::new(10);
        let key = Signature::default();
        let value = KeyedProfileResult::new(
            1,
            UuidOrSignature::Signature(key),
            None,
            ProfileResult::new(BTreeMap::new(), BTreeMap::new(), 0, None, None),
            HashMap::new(),
        );
        profiling_map.insert(key, value.clone());

        assert_eq!(profiling_map.contains_key(&key), true);
    }

    #[test]
    fn test_profiling_map_iter() {
        let mut profiling_map = FifoMap::<Signature, KeyedProfileResult>::new(10);
        let key = Signature::default();
        let value = KeyedProfileResult::new(
            1,
            UuidOrSignature::Signature(key),
            None,
            ProfileResult::new(BTreeMap::new(), BTreeMap::new(), 0, None, None),
            HashMap::new(),
        );
        profiling_map.insert(key, value.clone());

        assert_eq!(profiling_map.iter().count(), 1);
    }

    #[test]
    fn test_profiling_map_evicts_oldest_on_overflow() {
        let mut profiling_map = FifoMap::<String, u32>::new(10);
        profiling_map.insert("a".to_string(), 1);
        profiling_map.insert("b".to_string(), 2);
        profiling_map.insert("c".to_string(), 3);
        profiling_map.insert("d".to_string(), 4);
        profiling_map.insert("e".to_string(), 5);
        profiling_map.insert("f".to_string(), 6);
        profiling_map.insert("g".to_string(), 7);
        profiling_map.insert("h".to_string(), 8);
        profiling_map.insert("i".to_string(), 9);
        profiling_map.insert("j".to_string(), 10);

        println!("Profiling map: {:?}", profiling_map);
        println!("Profile Map capacity: {:?}", profiling_map.capacity());
        println!("Profile Map len: {:?}", profiling_map.len());

        assert_eq!(profiling_map.len(), 10);

        // Now insert one more, which should evict the oldest
        profiling_map.insert("k".to_string(), 11);
        assert_eq!(profiling_map.len(), 10);
        assert_eq!(profiling_map.get(&"a".to_string()), None);
        assert_eq!(profiling_map.get(&"k".to_string()), Some(&11));
    }

    #[test]
    fn test_profiling_map_update_do_not_reorder() {
        let mut profiling_map = FifoMap::<&str, u32>::new(4);
        profiling_map.insert("a", 1);
        profiling_map.insert("b", 2);
        profiling_map.insert("c", 3);
        profiling_map.insert("d", 4);

        //update b, should not reorder (order remains a:1,b:2,c:3,d:4)
        println!("Profiling map: {:?}", profiling_map);
        println!("Profile Map key b holds: {:?}", profiling_map.get(&"b"));
        profiling_map.insert("b", 4);
        println!("Profile Map key b holds: {:?}", profiling_map.get(&"b"));

        //overflow with a new key, should evict the oldest (a)
        profiling_map.insert("e", 5);
        assert_eq!(profiling_map.len(), 4);
        assert_eq!(profiling_map.get(&"a"), None);
        assert_eq!(profiling_map.get(&"b"), Some(&4));
        assert_eq!(profiling_map.get(&"e"), Some(&5));

        let get: Vec<_> = profiling_map.iter().map(|(k, v)| (*k, *v)).collect();
        println!("Profiling map: {:?}", get);
        assert_eq!(get, vec![("b", 4), ("c", 3), ("d", 4), ("e", 5)]);
    }

    #[test]
    fn test_export_snapshot_scope_serialization() {
        // Test Network variant
        let network_config = ExportSnapshotConfig {
            include_parsed_accounts: None,
            filter: None,
            scope: ExportSnapshotScope::Network,
        };
        let network_json = serde_json::to_value(&network_config).unwrap();
        println!(
            "Network config: {}",
            serde_json::to_string_pretty(&network_json).unwrap()
        );
        assert_eq!(network_json["scope"], json!("network"));

        // Test PreTransaction variant
        let pre_tx_config = ExportSnapshotConfig {
            include_parsed_accounts: None,
            filter: None,
            scope: ExportSnapshotScope::PreTransaction("5signature123".to_string()),
        };
        let pre_tx_json = serde_json::to_value(&pre_tx_config).unwrap();
        println!(
            "PreTransaction config: {}",
            serde_json::to_string_pretty(&pre_tx_json).unwrap()
        );
        assert_eq!(
            pre_tx_json["scope"],
            json!({"preTransaction": "5signature123"})
        );

        // Test deserialization
        let deserialized_network: ExportSnapshotConfig =
            serde_json::from_value(network_json).unwrap();
        assert_eq!(deserialized_network.scope, ExportSnapshotScope::Network);

        let deserialized_pre_tx: ExportSnapshotConfig =
            serde_json::from_value(pre_tx_json).unwrap();
        assert_eq!(
            deserialized_pre_tx.scope,
            ExportSnapshotScope::PreTransaction("5signature123".to_string())
        );
    }

    #[test]
    fn test_sanitize_datasource_url_strips_path_and_query() {
        // API key in path should be stripped
        let config = SimnetConfig {
            remote_rpc_url: Some(
                "https://example.rpc-provider.com/v2/abc123def456ghi789".to_string(),
            ),
            ..Default::default()
        };
        let sanitized = config.get_sanitized_datasource_url().unwrap();
        assert_eq!(sanitized, "https://example.rpc-provider.com");
        assert!(!sanitized.contains("abc123"));
    }

    #[test]
    fn test_sanitize_datasource_url_strips_query_params() {
        let config = SimnetConfig {
            remote_rpc_url: Some(
                "https://mainnet.helius-rpc.com/?api-key=secret-key-12345".to_string(),
            ),
            ..Default::default()
        };
        let sanitized = config.get_sanitized_datasource_url().unwrap();
        assert_eq!(sanitized, "https://mainnet.helius-rpc.com");
        assert!(!sanitized.contains("secret-key"));
    }

    #[test]
    fn test_sanitize_datasource_url_public_rpc() {
        let config = SimnetConfig {
            remote_rpc_url: Some("https://api.mainnet-beta.solana.com".to_string()),
            ..Default::default()
        };
        let sanitized = config.get_sanitized_datasource_url().unwrap();
        assert_eq!(sanitized, "https://api.mainnet-beta.solana.com");
    }

    #[test]
    fn test_sanitize_datasource_url_none() {
        let config = SimnetConfig {
            remote_rpc_url: None,
            ..Default::default()
        };
        assert!(config.get_sanitized_datasource_url().is_none());
    }

    #[test]
    fn test_sanitize_datasource_url_invalid() {
        let config = SimnetConfig {
            remote_rpc_url: Some("not-a-valid-url".to_string()),
            ..Default::default()
        };
        assert!(config.get_sanitized_datasource_url().is_none());
    }

    #[test]
    fn test_simnet_config_skip_blockhash_check_defaults_on_deserialize() {
        let mut config_json = serde_json::to_value(SimnetConfig::default()).unwrap();
        config_json
            .as_object_mut()
            .unwrap()
            .remove("skip_blockhash_check");

        let config: SimnetConfig = serde_json::from_value(config_json).unwrap();
        assert!(!config.skip_blockhash_check);
    }

    #[test]
    fn test_simnet_config_strict_snapshot_defaults_on_deserialize() {
        let mut config_json = serde_json::to_value(SimnetConfig::default()).unwrap();
        config_json
            .as_object_mut()
            .unwrap()
            .remove("strict_snapshot");
        let config: SimnetConfig = serde_json::from_value(config_json).unwrap();
        assert!(!config.strict_snapshot);
    }

    // Configs written before the startup planner existed must keep working;
    // the runloop-seals default is also the correct reading of them, since
    // none of their writers seal a plan.
    #[test]
    fn test_surfpool_config_startup_planner_defaults_on_deserialize() {
        let mut config_json = serde_json::to_value(SurfpoolConfig::default()).unwrap();
        config_json
            .as_object_mut()
            .unwrap()
            .remove("startup_planner");

        let config: SurfpoolConfig = serde_json::from_value(config_json).unwrap();
        assert_eq!(config.startup_planner, StartupPlanner::Runloop);
    }
}

#[cfg(test)]
mod simnet_events_tx_tests {
    use super::*;

    /// `log` returns immediately on a full buffer and the event is gone.
    #[test]
    fn log_drops_on_a_full_buffer() {
        let (tx, rx) = SimnetEventsTx::channel(1);
        tx.info("first");
        tx.info("second");

        let received: Vec<SimnetEvent> = rx.try_iter().collect();
        assert_eq!(received.len(), 1);
        assert!(
            matches!(&received[0], SimnetEvent::InfoLog(_, msg) if msg == "first"),
            "the buffer kept the first event and dropped the second"
        );
    }

    /// `emit` blocks on a full buffer and delivers once the reader drains.
    #[test]
    fn emit_blocks_until_the_reader_drains() {
        let (tx, rx) = SimnetEventsTx::channel(1);
        tx.info("filler");

        let sender = std::thread::spawn(move || {
            tx.emit(SimnetEvent::Aborted("must arrive".to_string()));
        });

        // The abort cannot be in the buffer until the filler is drained.
        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(
            matches!(rx.recv().unwrap(), SimnetEvent::InfoLog(_, _)),
            "the filler is still first in line"
        );
        let next = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("the blocked emit completes once there is room");
        assert!(matches!(next, SimnetEvent::Aborted(msg) if msg == "must arrive"));
        sender.join().unwrap();
    }

    /// `emit` returns rather than panicking when the receiver is gone.
    #[test]
    fn emit_shrugs_at_a_disconnected_receiver() {
        let (tx, rx) = SimnetEventsTx::channel(1);
        drop(rx);
        tx.emit(SimnetEvent::Aborted("no audience".to_string()));
    }
}

#[cfg(test)]
mod rpc_secret_path_tests {
    use super::{RpcConfig, SECRET_PATH_LENGTH_MAX};

    fn with_secret(bind_host: &str, secret: Option<&str>) -> RpcConfig {
        RpcConfig {
            bind_host: bind_host.to_string(),
            bind_port: 8899,
            secret_path: secret.map(str::to_string),
            ..Default::default()
        }
    }

    #[test]
    fn the_local_url_carries_the_secret_and_reaches_loopback() {
        assert_eq!(
            with_secret("127.0.0.1", None).local_rpc_url(),
            "http://127.0.0.1:8899"
        );
        assert_eq!(
            with_secret("0.0.0.0", Some("s3cret")).local_rpc_url(),
            "http://127.0.0.1:8899/s3cret"
        );
        assert_eq!(
            with_secret("::", Some("s3cret")).local_rpc_url(),
            "http://[::1]:8899/s3cret"
        );
    }

    #[test]
    fn only_one_unreserved_segment_is_a_secret() {
        assert!(
            with_secret("127.0.0.1", None)
                .validate_secret_path()
                .is_ok()
        );
        assert!(
            with_secret("127.0.0.1", Some(&"a".repeat(SECRET_PATH_LENGTH_MAX)))
                .validate_secret_path()
                .is_ok()
        );
        for (case, bad) in ["", "a#b", "a?b", "a/b", "a%b", "a b", "é"]
            .iter()
            .enumerate()
        {
            assert!(
                with_secret("127.0.0.1", Some(bad))
                    .validate_secret_path()
                    .is_err(),
                "bad secret #{case}"
            );
        }
        assert!(
            with_secret("127.0.0.1", Some(&"a".repeat(SECRET_PATH_LENGTH_MAX + 1)))
                .validate_secret_path()
                .is_err()
        );
    }
}
