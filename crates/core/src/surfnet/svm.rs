use std::{
    cmp::max,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    ops::{
        Bound::{Excluded, Unbounded},
        RangeInclusive,
    },
    str::FromStr,
    sync::Arc,
    time::{Duration, SystemTime},
};

use agave_feature_set::FeatureSet;
use anchor_lang_idl::types::{
    IdlAccount, IdlDefinedFields, IdlGenericArg, IdlType, IdlTypeDef, IdlTypeDefTy,
};
use base64::{Engine, prelude::BASE64_STANDARD};
use chrono::Utc;
use convert_case::Casing;
use crossbeam_channel::{Receiver, Sender, unbounded};
use litesvm::{
    LiteSVM,
    types::{
        FailedTransactionMetadata, SimulatedTransactionInfo, TransactionMetadata, TransactionResult,
    },
};
use solana_account::{Account, AccountSharedData, ReadableAccount};
use solana_account_decoder::{
    UiAccount, UiAccountData, UiAccountEncoding, UiDataSliceConfig, encode_ui_account,
    parse_account_data::{AccountAdditionalDataV3, ParsedAccount, SplTokenAdditionalDataV2},
};
use solana_client::{
    rpc_client::SerializableTransaction,
    rpc_config::{RpcAccountInfoConfig, RpcBlockConfig, RpcTransactionLogsFilter},
    rpc_custom_error::RpcCustomError,
    rpc_filter::RpcFilterType,
    rpc_request::TokenAccountsFilter,
    rpc_response::{
        Response as RpcResponse, RpcBlockUpdate, RpcBlockUpdateError, RpcKeyedAccount,
        RpcLogsResponse, RpcPerfSample, RpcResponseContext,
    },
};
use solana_clock::{Clock, Slot};
use solana_commitment_config::{CommitmentConfig, CommitmentLevel};
use solana_cost_model::cost_model::CostModel;
use solana_epoch_info::EpochInfo;
use solana_epoch_schedule::EpochSchedule;
use solana_fee::{FeeFeatures, calculate_fee};
use solana_genesis_config::GenesisConfig;
use solana_hash::Hash;
use solana_inflation::Inflation;
use solana_loader_v3_interface::state::UpgradeableLoaderState;
use solana_message::{
    Message, SanitizedMessage, SanitizedVersionedMessage, SimpleAddressLoader, VersionedMessage,
    v0::LoadedAddresses,
};
use solana_program_option::COption;
use solana_pubkey::Pubkey;
use solana_rpc_client_api::response::{SlotInfo, SlotTransactionStats, SlotUpdate};
use solana_runtime_transaction::{
    runtime_transaction::RuntimeTransaction, transaction_meta::TransactionConfiguration,
};
use solana_sdk_ids::{bpf_loader, system_program};
use solana_signature::Signature;
use solana_slot_hashes::{MAX_ENTRIES as MAX_SLOT_HASHES_ENTRIES, SlotHashes};
use solana_system_interface::instruction as system_instruction;
use solana_sysvar::slot_history::SlotHistory;
use solana_transaction::{
    sanitized::{MessageHash, SanitizedTransaction},
    versioned::VersionedTransaction,
};
use solana_transaction_error::TransactionError;
use solana_transaction_status::{
    BlockEncodingOptions, ConfirmedBlock,
    TransactionConfirmationStatus as RpcTransactionConfirmationStatus, TransactionDetails,
    TransactionStatusMeta, UiConfirmedBlock, UiTransactionEncoding,
};
use spl_token_2022_interface::extension::{
    BaseStateWithExtensions, StateWithExtensions, interest_bearing_mint::InterestBearingConfig,
    scaled_ui_amount::ScaledUiAmountConfig,
};
use surfpool_types::{
    AccountChange, AccountProfileState, AccountSnapshot, DEFAULT_PROFILING_MAP_CAPACITY,
    DEFAULT_SLOT_TIME_MS, ExportSnapshotConfig, ExportSnapshotScope, FifoMap, Idl, KeepAliveClock,
    OverrideInstance, ProfileResult, RpcProfileDepth, RpcProfileResultConfig,
    RunbookExecutionStatusReport, SimnetEvent, SimnetEventsTx, StartupError, SurfnetStartupStatus,
    SurfnetStartupTask, SvmFeatureConfig, TransactionConfirmationStatus, TransactionStatusEvent,
    UiAccountChange, UiAccountProfileState, UiProfileResult, VersionedIdl,
    types::{
        ComputeUnitsEstimationResult, KeyedProfileResult, UiKeyedProfileResult, UuidOrSignature,
    },
};
use txtx_addon_kit::{
    indexmap::IndexMap,
    types::types::{AddonJsonConverter, Value},
};
use txtx_addon_network_svm::codec::idl::borsh_encode_value_to_idl_type;
use txtx_addon_network_svm_types::idl::parse_bytes_to_value_with_expected_idl_type_def_ty_with_leftover_bytes;
use uuid::Uuid;

use super::{
    AccountSource, AccountSubscriptionData, BlockHeader, BlockIdentifier, CoupledAccount,
    GetAccountResult, GeyserBlockMetadata, GeyserEntryInfo, GeyserEvent, GeyserSlotStatus,
    GeyserTransactionEvent, INITIAL_SLOT, LEGACY_FINALIZATION_SLOT_THRESHOLD, LocalSignatureStatus,
    LocalSignatureStatusOrSubscription, ProgramSubscriptionData, SignatureSubscriptionData,
    SignatureSubscriptionType, SlotsUpdatesSubscriptionData, program_errors,
    remote::SurfnetRemoteClient,
};
use crate::{
    error::{AirdropError, SurfpoolError, SurfpoolResult},
    helpers::time_travel::{clock_for_slot, timestamp_seconds},
    rpc::utils::convert_transaction_metadata_from_canonical,
    scenarios::{
        account_data_values,
        keep_alive::{KeepAliveBinding, KeepAliveSource},
        protocols::{
            phoenix_eternal::v1::state_builder::{prepare_phoenix_override, write_all_or_none},
            pump::v1::extend_short_pump_account,
        },
        template_registry,
    },
    storage::{OverlayStorage, ProfileFifoMap, Storage, StorageBackend},
    surfnet::{
        BlockSubscriptionData, LogsSubscriptionData, locker::is_supported_token_program,
        surfnet_lite_svm::SurfnetLiteSvm,
    },
    types::{
        GeyserAccountUpdate, MintAccount, OfflineAccountConfig, SerializableAccountAdditionalData,
        SurfnetTransactionStatus, SyntheticBlockhash, TokenAccount, TransactionWithStatusMeta,
    },
};

/// Simulated time between garbage collections of the lite SVM cache.
pub const GARBAGE_COLLECTION_INTERVAL_MS: u64 = 60 * 60 * 1000;

/// Simulated time between checkpoints of the latest slot to storage.
pub const CHECKPOINT_INTERVAL_MS: u64 = 60 * 1000;

lazy_static::lazy_static! {
    /// Overrides the garbage collection interval with a fixed number of slots.
    /// Set via SURFPOOL_GARBAGE_COLLECTION_INTERVAL_SLOTS env var.
    pub static ref GARBAGE_COLLECTION_INTERVAL_SLOTS_OVERRIDE: Option<u64> =
        std::env::var("SURFPOOL_GARBAGE_COLLECTION_INTERVAL_SLOTS")
            .ok()
            .and_then(|s| s.parse().ok());

    /// Overrides the checkpoint interval with a fixed number of slots.
    /// Set via SURFPOOL_CHECKPOINT_INTERVAL_SLOTS env var.
    pub static ref CHECKPOINT_INTERVAL_SLOTS_OVERRIDE: Option<u64> =
        std::env::var("SURFPOOL_CHECKPOINT_INTERVAL_SLOTS")
            .ok()
            .and_then(|s| s.parse().ok());
}

/// Converts a simulated-time interval into slots at the given slot time, unless a slot
/// count override is set. Never returns 0.
fn interval_in_slots(override_slots: Option<u64>, interval_ms: u64, slot_time: u64) -> u64 {
    override_slots
        .unwrap_or_else(|| interval_ms / slot_time.max(1))
        .max(1)
}

/// Determines how an account result may change the SVM.
///
/// The result's [`AccountSource`] describes where the data came from; this
/// policy describes what the current operation is allowed to do with it.
///
/// | Result | Source | `Authoritative` | `HydrateIfAbsent` |
/// | --- | --- | --- | --- |
/// | `None` | Any | No-op | No-op |
/// | `FoundAccount` | `Svm` | No-op; it is already live | No-op |
/// | `FoundAccount` | `Database` or `Remote` | Replace when explicitly applied | Insert only when absent; preserve live state |
/// | `FoundAccount` | `Generated` | Replace when explicitly applied | No-op; generated state is already an explicit mutation |
/// | `FoundCoupledAccount::ProgramData` | `Database` or `Remote` | Apply program-data before program | Hydrate each missing component, preserving live state |
/// | `FoundCoupledAccount::Mint` | `Database` or `Remote` | Apply mint before token account when present | Hydrate each missing component, preserving live state |
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum AccountUpdatePolicy {
    /// Replace local state with the supplied account update.
    Authoritative,
    /// Keep any live LiteSVM state and rehydrate database-only state instead
    /// of replacing it with a fetched result.
    HydrateIfAbsent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HydrationMode {
    BestEffort,
    StrictSnapshot,
}

impl AccountUpdatePolicy {
    /// Converts account provenance into the non-authoritative policy used when
    /// a result needs to be materialized in LiteSVM.
    pub(crate) const fn for_source(source: AccountSource) -> Option<Self> {
        match source {
            AccountSource::Database | AccountSource::Remote => Some(Self::HydrateIfAbsent),
            AccountSource::Svm | AccountSource::Generated => None,
        }
    }
}

/// Decodes `body` as `account_type`'s IDL-declared shape, returning the leftover bytes.
fn decode_account_body<'a>(
    account_type: &IdlTypeDef,
    idl_types: &Vec<IdlTypeDef>,
    body: &'a [u8],
) -> Result<(Value, &'a [u8]), String> {
    let empty_generics = vec![];
    let generics = if account_type.generics.is_empty() {
        &empty_generics
    } else {
        &account_type.generics
    };
    parse_bytes_to_value_with_expected_idl_type_def_ty_with_leftover_bytes(
        body,
        &account_type.ty,
        idl_types,
        &vec![],
        generics,
    )
    .map_err(|e| e.to_string())
}

/// The longest matching discriminator wins. A type with an empty discriminator matches only
/// when its body fills the account exactly.
fn resolve_idl_account_for_data<'a>(idl: &'a Idl, data: &[u8]) -> Result<&'a IdlAccount, String> {
    let (discriminated, undiscriminated): (Vec<&IdlAccount>, Vec<&IdlAccount>) = idl
        .accounts
        .iter()
        .partition(|account| !account.discriminator.is_empty());

    let mut candidates: Vec<&IdlAccount> = discriminated
        .into_iter()
        .filter(|account| data.starts_with(&account.discriminator))
        .collect();
    if candidates.is_empty() {
        candidates = undiscriminated
            .into_iter()
            .filter(|account| {
                idl.types
                    .iter()
                    .find(|t| t.name == account.name)
                    .is_some_and(|account_type| {
                        decode_account_body(account_type, &idl.types, data)
                            .is_ok_and(|(_, leftover)| leftover.is_empty())
                    })
            })
            .collect();
    }

    let Some(max_len) = candidates.iter().map(|a| a.discriminator.len()).max() else {
        return Err(
            "it matches no account type declared by the owner program's IDL, by discriminator or, for types without one, by exact size"
                .to_string(),
        );
    };
    let winners: Vec<&IdlAccount> = candidates
        .into_iter()
        .filter(|account| account.discriminator.len() == max_len)
        .collect();

    match winners.as_slice() {
        [only] => Ok(only),
        _ => {
            let names: Vec<&str> = winners.iter().map(|a| a.name.as_str()).collect();
            Err(format!(
                "its bytes match {} account types declared by the owner program's IDL ({}), \
                 so the type is ambiguous",
                winners.len(),
                names.join(", "),
            ))
        }
    }
}

/// Token accounts carry no Anchor discriminator, so the IDL forge path cannot decode them.
fn forge_token_account_data(
    account: &Account,
    mut token_account: TokenAccount,
    account_values: &HashMap<String, serde_json::Value>,
) -> SurfpoolResult<Vec<u8>> {
    let amount = account_values
        .get("amount")
        .and_then(|amount| {
            amount
                .as_u64()
                .or_else(|| amount.as_str().and_then(|amount| amount.parse().ok()))
        })
        .ok_or_else(|| SurfpoolError::internal("amount must be an unsigned 64-bit integer"))?;
    token_account.set_amount(amount);
    token_account.pack_into_preserving_extensions(&account.data)
}

/// Helper function to apply an override to a decoded account value using dot notation
pub fn apply_override_to_decoded_account(
    decoded_value: &mut Value,
    path: &str,
    value: &serde_json::Value,
) -> SurfpoolResult<()> {
    let txtx_value = json_to_txtx_value(value)?;
    set_decoded_account_value(decoded_value, path, txtx_value)
}

/// Same as [`apply_override_to_decoded_account`], but takes an already-converted [`Value`].
pub fn apply_typed_override_to_decoded_account(
    decoded_value: &mut Value,
    path: &str,
    value: Value,
) -> SurfpoolResult<()> {
    set_decoded_account_value(decoded_value, path, value)
}

fn set_decoded_account_value(
    decoded_value: &mut Value,
    path: &str,
    new_value: Value,
) -> SurfpoolResult<()> {
    let parts: Vec<&str> = path.split('.').collect();

    if parts.iter().any(|part| part.is_empty()) {
        return Err(SurfpoolError::internal(format!(
            "Invalid path '{}' provided for override - contains an empty segment",
            path
        )));
    }

    // Navigate to the parent of the target field
    let mut current = decoded_value;
    for part in &parts[..parts.len() - 1] {
        current = match current {
            Value::Object(map) => map.get_mut(&part.to_string()).ok_or_else(|| {
                SurfpoolError::internal(format!(
                    "Path segment '{}' not found in decoded account",
                    part
                ))
            })?,
            Value::Array(items) => {
                let index = parse_decoded_account_index(part, path)?;
                let len = items.len();
                items.get_mut(index).ok_or_else(|| {
                    SurfpoolError::internal(format!(
                        "Index {} is out of bounds for array of length {} in path '{}'",
                        index, len, path
                    ))
                })?
            }
            _ => {
                return Err(SurfpoolError::internal(format!(
                    "Cannot navigate through field '{}' - not an object or array",
                    part
                )));
            }
        };
    }

    let final_key = parts[parts.len() - 1];
    match current {
        Value::Object(map) => {
            map.insert(final_key.to_string(), new_value);
            Ok(())
        }
        Value::Array(items) => {
            let index = parse_decoded_account_index(final_key, path)?;
            let len = items.len();
            let slot = items.get_mut(index).ok_or_else(|| {
                SurfpoolError::internal(format!(
                    "Index {} is out of bounds for array of length {} in path '{}'",
                    index, len, path
                ))
            })?;
            *slot = new_value;
            Ok(())
        }
        _ => Err(SurfpoolError::internal(format!(
            "Cannot set field '{}' - parent is not an object or array",
            final_key
        ))),
    }
}

fn parse_decoded_account_index(segment: &str, path: &str) -> SurfpoolResult<usize> {
    segment.parse::<usize>().map_err(|_| {
        SurfpoolError::internal(format!(
            "Path segment '{}' in '{}' must be a zero-based array index",
            segment, path
        ))
    })
}

fn json_integer_digits(json: &serde_json::Value, target: &str) -> SurfpoolResult<String> {
    match json {
        serde_json::Value::Number(n) if n.as_u64().is_none() && n.as_i64().is_none() => {
            Err(SurfpoolError::internal(format!(
                "{n} exceeds what a JSON number can hold exactly; pass this {target} as a decimal \
                 string instead, e.g. \"1152921504606846976000\""
            )))
        }
        serde_json::Value::Number(n) => Ok(n.to_string()),
        serde_json::Value::String(s) => Ok(s.trim().to_string()),
        other => Err(SurfpoolError::internal(format!(
            "Expected a number or decimal string for {target}, found {other}"
        ))),
    }
}

/// Converts JSON into a txtx [`Value`] using the expected IDL type
pub(crate) fn json_to_txtx_value_for_idl_type(
    json: &serde_json::Value,
    idl_type: &IdlType,
    idl_types: &[IdlTypeDef],
) -> SurfpoolResult<Value> {
    match (idl_type, json) {
        (IdlType::Pubkey, serde_json::Value::String(address)) => {
            let pubkey = Pubkey::from_str(address).map_err(|e| {
                SurfpoolError::internal(format!(
                    "Invalid pubkey '{}' in account override: {}",
                    address, e
                ))
            })?;
            Ok(txtx_addon_network_svm_types::SvmValue::pubkey(
                pubkey.to_bytes().to_vec(),
            ))
        }
        (IdlType::Option(inner), _) if !json.is_null() => {
            json_to_txtx_value_for_idl_type(json, inner, idl_types)
        }
        (IdlType::U128, _) => {
            let digits = json_integer_digits(json, "u128")?;
            let value = digits
                .parse::<u128>()
                .map_err(|e| SurfpoolError::internal(format!("Invalid u128 '{digits}': {e}")))?;
            Ok(txtx_addon_network_svm_types::SvmValue::u128(value))
        }
        (IdlType::I128, _) => {
            let digits = json_integer_digits(json, "i128")?;
            let value = digits
                .parse::<i128>()
                .map_err(|e| SurfpoolError::internal(format!("Invalid i128 '{digits}': {e}")))?;
            Ok(txtx_addon_network_svm_types::SvmValue::i128(value))
        }
        (IdlType::Vec(inner), serde_json::Value::Array(items))
        | (IdlType::Array(inner, _), serde_json::Value::Array(items)) => {
            let converted = items
                .iter()
                .map(|item| json_to_txtx_value_for_idl_type(item, inner, idl_types))
                .collect::<SurfpoolResult<Vec<_>>>()?;
            Ok(Value::Array(Box::new(converted)))
        }
        (IdlType::Defined { name, .. }, serde_json::Value::Object(fields)) => {
            let Some(IdlTypeDefTy::Struct {
                fields: Some(IdlDefinedFields::Named(named_fields)),
            }) = idl_types.iter().find(|t| &t.name == name).map(|t| &t.ty)
            else {
                return json_to_txtx_value(json);
            };

            let mut object = IndexMap::new();
            for (key, value) in fields.iter() {
                let converted = match named_fields.iter().find(|f| &f.name == key) {
                    Some(field) => json_to_txtx_value_for_idl_type(value, &field.ty, idl_types)?,
                    None => json_to_txtx_value(value)?,
                };
                object.insert(key.clone(), converted);
            }
            Ok(Value::Object(object))
        }
        _ => json_to_txtx_value(json),
    }
}

/// Helper function to convert serde_json::Value to txtx Value
fn json_to_txtx_value(json: &serde_json::Value) -> SurfpoolResult<Value> {
    match json {
        serde_json::Value::Null => Ok(Value::Null),
        serde_json::Value::Bool(b) => Ok(Value::Bool(*b)),
        serde_json::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Integer(i as i128))
            } else if let Some(u) = n.as_u64() {
                Ok(Value::Integer(u as i128))
            } else if let Some(f) = n.as_f64() {
                Ok(Value::Float(f))
            } else {
                Err(SurfpoolError::internal(format!(
                    "Unable to convert number: {}",
                    n
                )))
            }
        }
        serde_json::Value::String(s) => Ok(Value::String(s.clone())),
        serde_json::Value::Array(arr) => {
            let txtx_arr: Result<Vec<Value>, _> = arr.iter().map(json_to_txtx_value).collect();
            Ok(Value::Array(Box::new(txtx_arr?)))
        }
        serde_json::Value::Object(obj) => {
            let mut txtx_obj = IndexMap::new();
            for (k, v) in obj.iter() {
                txtx_obj.insert(k.clone(), json_to_txtx_value(v)?);
            }
            Ok(Value::Object(txtx_obj))
        }
    }
}

pub type AccountOwner = Pubkey;

/// The slot a read at some commitment answers for, with its `minContextSlot` already judged.
/// Only [`SurfnetSvm::read_slot`] makes one.
#[derive(Clone, Copy, Debug)]
pub struct ReadSlot(Slot);

impl ReadSlot {
    pub fn slot(self) -> Slot {
        self.0
    }

    /// Like Agave's `new_response(&bank, value)`: the response context is the slot read at.
    #[allow(clippy::disallowed_methods)] // the one sanctioned context for request/response handlers
    pub fn respond<T>(self, value: T) -> RpcResponse<T> {
        RpcResponse {
            context: RpcResponseContext::new(self.0),
            value,
        }
    }

    /// Like Agave's `bank.get_epoch_info()` on the bank at this slot.
    pub fn epoch_info(self, svm: &SurfnetSvm) -> EpochInfo {
        let tip = &svm.latest_epoch_info;
        let schedule = svm.inner.get_sysvar::<EpochSchedule>();
        let (epoch, slot_index) = schedule.get_epoch_and_slot_index(self.0);
        EpochInfo {
            epoch,
            slot_index,
            slots_in_epoch: schedule.get_slots_in_epoch(epoch),
            absolute_slot: self.0,
            // Skipped slots hold no block: step back by the blocks after this slot.
            block_height: tip.block_height.saturating_sub(svm.blocks_after(self.0)),
            transaction_count: tip.transaction_count,
        }
    }
}

#[allow(deprecated)]
use solana_sysvar::recent_blockhashes::MAX_ENTRIES;

/// Largest snapshot body [`SurfnetSvm::fetch_snapshot_from_url`] will download.
const MAX_SNAPSHOT_DOWNLOAD_BYTES: usize = 256 * 1024 * 1024;
/// Time allowed to establish a connection to a snapshot URL.
const SNAPSHOT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Time allowed for a whole snapshot download, from request to last byte.
const SNAPSHOT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

#[allow(deprecated)]
pub const MAX_RECENT_BLOCKHASHES_STANDARD: usize = MAX_ENTRIES;

pub fn get_txtx_value_json_converters() -> Vec<AddonJsonConverter<'static>> {
    vec![
        Box::new(move |value: &txtx_addon_kit::types::types::Value| {
            txtx_addon_network_svm_types::SvmValue::to_json(value)
        }) as AddonJsonConverter<'static>,
    ]
}

const DEFAULT_LOG_BYTES_LIMIT: Option<usize> = Some(10_000);

#[derive(Debug, Clone)]
pub struct SurfnetSvmConfig {
    pub surfnet_id: String,
    pub feature_config: SvmFeatureConfig,
    pub slot_time: u64,
    pub instruction_profiling_enabled: bool,
    pub max_profiles: usize,
    pub log_bytes_limit: Option<usize>,
    pub skip_blockhash_check: bool,
}

impl Default for SurfnetSvmConfig {
    fn default() -> Self {
        Self {
            surfnet_id: "default".to_string(),
            feature_config: SvmFeatureConfig::default(),
            slot_time: DEFAULT_SLOT_TIME_MS,
            instruction_profiling_enabled: true,
            max_profiles: DEFAULT_PROFILING_MAP_CAPACITY,
            log_bytes_limit: DEFAULT_LOG_BYTES_LIMIT,
            skip_blockhash_check: false,
        }
    }
}

/// `SurfnetSvm` provides a lightweight Solana Virtual Machine (SVM) for testing and simulation.
///
/// It supports a local in-memory blockchain state,
/// remote RPC connections, transaction processing, and account management.
///
/// It also exposes channels to listen for simulation events (`SimnetEvent`) and Geyser plugin events (`GeyserEvent`).
#[derive(Clone)]
pub struct SurfnetSvm {
    pub inner: SurfnetLiteSvm,
    pub remote_rpc_url: Option<String>,
    pub chain_tip: BlockIdentifier,
    pub blocks: Box<dyn Storage<u64, BlockHeader>>,
    pub transactions: Box<dyn Storage<String, SurfnetTransactionStatus>>,
    /// Signatures accepted by `sendTransaction` that have not finished processing yet.
    ///
    /// Counts are used because clients may submit the same signed transaction concurrently.
    /// Keeping this next to `transactions` lets readers atomically distinguish a genuinely
    /// unknown signature from one that is waiting in the runloop queue.
    pending_transaction_signatures: HashMap<Signature, usize>,
    /// Sum of the counts in `pending_transaction_signatures`.
    pending_transaction_count: usize,
    pub jito_bundles: Box<dyn Storage<String, Vec<String>>>,
    pub transactions_queued_for_confirmation: VecDeque<(
        VersionedTransaction,
        Sender<TransactionStatusEvent>,
        Option<TransactionError>,
    )>,
    pub transactions_queued_for_finalization: VecDeque<(
        Slot,
        VersionedTransaction,
        Sender<TransactionStatusEvent>,
        Option<TransactionError>,
    )>,
    pub perf_samples: VecDeque<RpcPerfSample>,
    pub transactions_processed: u64,
    pub latest_epoch_info: EpochInfo,
    pub simnet_events_tx: SimnetEventsTx,
    pub geyser_events_tx: Sender<GeyserEvent>,
    pub signature_subscriptions: HashMap<Signature, Vec<SignatureSubscriptionData>>,
    pub account_subscriptions: AccountSubscriptionData,
    pub program_subscriptions: ProgramSubscriptionData,
    pub slot_subscriptions: Vec<Sender<SlotInfo>>,
    /// Senders fed by [`Self::subscribe_for_slots_updates`]. Each sender
    /// delivers tagged `SlotUpdate` events (the wire format consumed by
    /// `slotsUpdatesSubscribe` clients).
    pub slots_updates_subscriptions: Vec<SlotsUpdatesSubscriptionData>,
    pub profile_tag_map: Box<dyn Storage<String, Vec<UuidOrSignature>>>,
    pub simulated_transaction_profiles: Box<dyn Storage<String, KeyedProfileResult>>,
    pub executed_transaction_profiles: Box<dyn Storage<String, KeyedProfileResult>>,
    pub logs_subscriptions: Vec<LogsSubscriptionData>,
    pub block_subscriptions: Vec<BlockSubscriptionData>,
    pub snapshot_subscriptions: Vec<super::SnapshotSubscriptionData>,
    /// Signalled after subscription notifications are sent, so WebSocket tasks can wait for
    /// them instead of polling their channels.
    pub(crate) subscription_wake: Arc<tokio::sync::Notify>,
    pub updated_at: u64,
    pub slot_time: u64,
    pub start_time: SystemTime,
    /// Clock-mode ticks the clock dropped because block production was
    /// behind: each is a slot that came later than `slot_time` promised,
    /// instead of arriving in a burst. Shared with the clock thread.
    pub coalesced_slots: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// Whether blocks are produced in `BlockProductionMode::Clock`, so a
    /// dropped tick is a late slot. Set by block production, read by the
    /// clock thread: ticks dropped in other modes produce no block and
    /// aren't counted in `coalesced_slots`.
    pub clock_driven: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub accounts_by_owner: Box<dyn Storage<String, Vec<String>>>,
    pub account_associated_data: Box<dyn Storage<String, SerializableAccountAdditionalData>>,
    pub token_accounts: Box<dyn Storage<String, TokenAccount>>,
    pub token_mints: Box<dyn Storage<String, MintAccount>>,
    pub token_accounts_by_owner: Box<dyn Storage<String, Vec<String>>>,
    pub token_accounts_by_delegate: Box<dyn Storage<String, Vec<String>>>,
    pub token_accounts_by_mint: Box<dyn Storage<String, Vec<String>>>,
    pub total_supply: u64,
    pub circulating_supply: u64,
    pub non_circulating_supply: u64,
    pub non_circulating_accounts: Vec<String>,
    pub genesis_config: GenesisConfig,
    /// Genesis hash fetched from the remote RPC during startup, when configured.
    pub cached_genesis_hash: Option<Hash>,
    pub inflation: Inflation,
    /// A global monotonically increasing atomic number, which can be used to tell the order of the account update.
    /// For example, when an account is updated in the same slot multiple times,
    /// the update with higher write_version should supersede the one with lower write_version.
    pub write_version: u64,
    /// Monotonic counter bumped by `SurfnetSvmLocker` on every exclusive write access.
    /// Bundle sandboxes record it at clone time so a commit can detect live-state
    /// mutations (cheatcodes, account writes) that happened during sandbox execution.
    pub state_revision: u64,
    pub registered_idls: Box<dyn Storage<String, Vec<VersionedIdl>>>,
    pub feature_set: FeatureSet,
    pub instruction_profiling_enabled: bool,
    pub max_profiles: usize,
    pub skip_blockhash_check: bool,
    /// The simnet's `skip_signature_verification`, which a send's `skip_sig_verify` overrides.
    pub skip_signature_verification: bool,
    pub runbook_executions: Vec<RunbookExecutionStatusReport>,
    /// The startup state machine. Kept private so that every mutation goes
    /// through [`Self::seal_startup_plan`] and its sibling wrappers, which
    /// publish each accepted transition; read via [`Self::startup_status`].
    startup_status: SurfnetStartupStatus,
    /// Publishes accepted startup transitions to watch subscribers. Kept
    /// private so that all writes go through the state machine; subscribe via
    /// [`Self::subscribe_startup_status`].
    startup_status_watch_tx: tokio::sync::watch::Sender<SurfnetStartupStatus>,
    pub account_update_slots: HashMap<Pubkey, Slot>,
    /// The history of each account between the `Finalized` and `Processed` slots, so a
    /// `Confirmed` or `Finalized` read returns the account as it was at the slot it reports
    /// rather than its live state.
    ///
    /// Maps an address to its history entries, oldest first. Each entry holds a slot the
    /// account was written at and the account's state before the first write in that slot
    /// (`None` if it didn't exist yet). A read at slot `s` returns the state saved by the first
    /// entry written after `s`, or the live account if no entry is.
    ///
    /// Closing a block drops the entries at or below the new finalized slot, since no read asks
    /// for an older one. A cheatcode write drops the account's whole history, so every
    /// commitment sees it at once, and so does a genesis airdrop. Fetching an account from the
    /// datasource is not a write and saves nothing. The history lives in the storage backend, so it survives a restart.
    account_versions: Box<dyn Storage<String, Vec<(Slot, Option<Account>)>>>,
    pub streamed_accounts: Box<dyn Storage<String, bool>>,
    pub recent_blockhashes: VecDeque<(SyntheticBlockhash, i64)>,
    pub scheduled_overrides: Box<dyn Storage<u64, Vec<OverrideInstance>>>,
    /// The accounts keep-alive rewrites every slot, from the slot a scenario's override first
    /// touched them. Kept in memory only, so a restart on a persistent database stops keep-alive.
    pub keep_alive_bindings: BTreeSet<KeepAliveBinding>,
    /// Scripts called once per slot, which read the chain and queue overrides
    /// ([`crate::scenarios::script`]).
    pub scenario_scripts: crate::scenarios::script::ScenarioScripts,
    /// Tracks accounts that should not be downloaded from the remote RPC.
    /// This includes accounts explicitly closed locally and accounts marked offline via cheatcodes.
    /// The key is the account pubkey as a string. If `include_owned_accounts` is true,
    /// accounts owned by this pubkey are also marked offline and excluded from remote download.
    pub offline_accounts: Box<dyn Storage<String, OfflineAccountConfig>>,
    /// The slot at which this surfnet instance started (may be non-zero when connected to remote).
    /// Used as the lower bound for block reconstruction.
    pub genesis_slot: Slot,
    /// The `updated_at` timestamp when this surfnet started at `genesis_slot`.
    /// Used to reconstruct block_time: genesis_updated_at + ((slot - genesis_slot) * slot_time)
    pub genesis_updated_at: u64,
    /// Storage for persisting the latest slot checkpoint.
    /// Used for recovery on restart with sparse block storage.
    pub slot_checkpoint: Box<dyn Storage<String, u64>>,
    /// Tracks the slot at which we last persisted the checkpoint.
    pub last_checkpoint_slot: u64,
    /// The slot each time travel lands on, mapped to the slot of its parent block and
    /// its time in milliseconds. The slots between the two are skipped: they hold no block.
    /// A landing with no gap only sets the time, as a travel to the open slot does.
    landings: BTreeMap<Slot, (Slot, u64)>,
    /// `landings`, persisted.
    landings_db: Box<dyn Storage<Slot, (Slot, u64)>>,
    /// The slot each restart reopened, mapped to its time in milliseconds. Unlike a landing, a
    /// restart is not a time travel: it skips no slot and keeps the epoch's start.
    restarts: BTreeMap<Slot, u64>,
    /// `restarts`, persisted.
    restarts_db: Box<dyn Storage<Slot, u64>>,
    /// The storage backend every kv store above was opened on. Owns the
    /// surfnet's database connections; kept so shutdown has one place to
    /// flush and so the connections live exactly as long as the surfnet.
    storage_backend: StorageBackend,
}

/// The mint inputs `token_amount_to_ui_amount_v3` needs, with the rate-based
/// extensions evaluated at `unix_timestamp` (Agave passes the current `Clock`).
pub fn spl_token_additional_data(
    mint_data: &[u8],
    unix_timestamp: i64,
) -> Option<SplTokenAdditionalDataV2> {
    let mint =
        StateWithExtensions::<spl_token_2022_interface::state::Mint>::unpack(mint_data).ok()?;
    Some(SplTokenAdditionalDataV2 {
        decimals: mint.base.decimals,
        interest_bearing_config: mint
            .get_extension::<InterestBearingConfig>()
            .map(|x| (*x, unix_timestamp))
            .ok(),
        scaled_ui_amount_config: mint
            .get_extension::<ScaledUiAmountConfig>()
            .map(|x| (*x, unix_timestamp))
            .ok(),
    })
}

/// Add `pubkey_str` to the pubkey-list at `key`, creating the entry when absent
/// and deduplicating on insert. The shared-pubkey indexes (`accounts_by_owner`,
/// `token_accounts_by_owner`, `token_accounts_by_mint`,
/// `token_accounts_by_delegate`) map one pubkey-string to the list of account
/// pubkey-strings that share the indexed trait; the `contains` guard prevents
/// double-registration when `update_account_registries` is called on an
/// unchanged account.
fn add_pubkey_to_index(
    index: &mut Box<dyn Storage<String, Vec<String>>>,
    key: String,
    pubkey_str: &str,
) -> SurfpoolResult<()> {
    index.modify(key, &mut |accounts| {
        let accounts = accounts.get_or_insert_with(Vec::new);
        if accounts.iter().any(|pk| pk == pubkey_str) {
            return false;
        }
        accounts.push(pubkey_str.to_string());
        true
    })?;
    Ok(())
}

/// Remove `pubkey_str` from the pubkey-list at `key`. When the list becomes
/// empty the entry is taken rather than stored, so downstream `keys()`
/// iterations don't surface empty buckets.
fn remove_pubkey_from_index(
    index: &mut Box<dyn Storage<String, Vec<String>>>,
    key: &str,
    pubkey_str: &str,
) -> SurfpoolResult<()> {
    index.modify(key.to_string(), &mut |entry| {
        let Some(accounts) = entry else {
            return false;
        };
        accounts.retain(|pk| pk != pubkey_str);
        if accounts.is_empty() {
            *entry = None;
        }
        true
    })?;
    Ok(())
}

/// A bundle execution sandbox: an isolated [`SurfnetSvm`] clone whose buffered event channels
/// can be drained on bundle commit to replay events onto the original VM. Construct via
/// [`SurfnetSvm::clone_for_bundle_sandbox`] and consume via [`SurfnetSvm::commit_sandbox`] on
/// success or simply drop on failure to discard all in-progress state.
pub struct BundleSandbox {
    pub svm: SurfnetSvm,
    pub geyser_rx: Receiver<GeyserEvent>,
    pub simnet_rx: Receiver<SimnetEvent>,
    pub confirmation_queue_base_len: usize,
    /// Live `state_revision` at the moment the sandbox was cloned.
    pub base_state_revision: u64,
}

/// Generic helper: drain the overlay state of `sandbox_storage` (which must be an
/// `OverlayStorage`-wrapped storage as produced by `clone_for_profiling`) and apply each
/// write/delete to `target_storage`. If the sandbox overlay had been logically cleared
/// (via `clear()`), the target is cleared first.
///
/// If `sandbox_storage` is not overlay-style (i.e. `as_overlay()` returns `None`), this is a
/// no-op — that should never happen for fields constructed by `clone_for_profiling`, which
/// always wraps every storage field with `OverlayStorage`.
fn commit_overlay_storage<K, V>(
    sandbox_storage: &dyn Storage<K, V>,
    target_storage: &mut dyn Storage<K, V>,
) -> SurfpoolResult<()> {
    let Some(overlay) = sandbox_storage.as_overlay() else {
        return Ok(());
    };
    let delta = overlay.extract_overlay()?;
    if delta.base_cleared {
        target_storage.clear()?;
    }
    for k in delta.deletes {
        target_storage.take(&k)?;
    }
    for (k, v) in delta.writes {
        target_storage.store(k, v)?;
    }
    Ok(())
}

/// Composes a [`FeatureSet`] from a user-supplied [`SvmFeatureConfig`].
///
/// The starting baseline is LiteSVM's mainnet-beta feature set (see
/// [`LiteSVM::mainnet_feature_set`]); features listed in `config.enable` are
/// then activated on top, and features in `config.disable` are deactivated.
/// This is the single source of truth for the "mainnet defaults + deltas"
/// semantic promised by `SvmFeatureConfig`.
fn compose_feature_set(config: &SvmFeatureConfig) -> FeatureSet {
    let mut feature_set = LiteSVM::mainnet_feature_set();
    for pubkey in &config.enable {
        debug!("Activating feature {}", pubkey);
        feature_set.activate(pubkey, 0);
    }
    for pubkey in &config.disable {
        debug!("Deactivating feature {}", pubkey);
        feature_set.deactivate(pubkey);
    }
    feature_set
}

fn synthetic_chain_tip_at_index(index: u64) -> BlockIdentifier {
    if index == 0 {
        return BlockIdentifier::zero();
    }

    BlockIdentifier {
        index,
        hash: SyntheticBlockhash::new(index - 1).to_string(),
    }
}

impl SurfnetSvm {
    pub(crate) fn mark_transaction_pending(&mut self, signature: Signature) {
        *self
            .pending_transaction_signatures
            .entry(signature)
            .or_default() += 1;
        self.pending_transaction_count += 1;
    }

    /// Marks `signature` pending and returns `true`, unless `max_pending`
    /// transactions are already queued or executing.
    pub(crate) fn try_mark_transaction_pending(
        &mut self,
        signature: Signature,
        max_pending: usize,
    ) -> bool {
        if self.pending_transaction_count >= max_pending {
            return false;
        }
        self.mark_transaction_pending(signature);
        true
    }

    pub(crate) fn mark_transaction_complete(&mut self, signature: &Signature) {
        let Some(pending_count) = self.pending_transaction_signatures.get_mut(signature) else {
            return;
        };

        *pending_count -= 1;
        self.pending_transaction_count -= 1;
        if *pending_count == 0 {
            self.pending_transaction_signatures.remove(signature);
        }
    }

    pub(crate) fn is_transaction_pending(&self, signature: &Signature) -> bool {
        self.pending_transaction_signatures.contains_key(signature)
    }

    /// Whether a produced block still needs to advance a locally submitted
    /// transaction from processed through finalization.
    pub(crate) fn has_transactions_pending_finalization(&self) -> bool {
        !self.transactions_queued_for_confirmation.is_empty()
            || !self.transactions_queued_for_finalization.is_empty()
    }

    pub fn default() -> (Self, Receiver<SimnetEvent>, Receiver<GeyserEvent>) {
        Self::new(SurfnetSvmConfig::default()).unwrap()
    }

    pub fn new(
        config: SurfnetSvmConfig,
    ) -> SurfpoolResult<(Self, Receiver<SimnetEvent>, Receiver<GeyserEvent>)> {
        Self::build(None, config)
    }

    pub fn new_with_db(
        database_url: Option<&str>,
        config: SurfnetSvmConfig,
    ) -> SurfpoolResult<(Self, Receiver<SimnetEvent>, Receiver<GeyserEvent>)> {
        Self::build(database_url, config)
    }

    /// Explicitly shutdown the SVM, performing cleanup like WAL checkpoint for SQLite.
    /// This should be called before the application exits to ensure data is persisted.
    pub fn shutdown(&mut self) {
        // Checkpoint the last block, so a restart opens the slot after it.
        let last_block = self.parent_slot(self.get_latest_absolute_slot());
        if let Err(e) = self
            .slot_checkpoint
            .store("latest_slot".to_string(), last_block)
        {
            self.simnet_events_tx.error(format!(
                "Failed to checkpoint slot {last_block} on shutdown: {e}"
            ));
        }
        self.storage_backend.shutdown();
    }

    /// Creates a clone of the SVM with overlay storage wrappers for all database-backed fields.
    /// This allows profiling transactions without affecting the underlying database.
    /// All storage writes are buffered in memory and discarded when the clone is dropped.
    ///
    /// Subscription registries (`signature_subscriptions`, `account_subscriptions`, etc)
    /// are all replaced with empty containers on the sandbox so that any notification
    /// dispatched during sandbox execution cannot reach live WebSocket clients. Although
    /// `HashMap::clone()` of the original maps is a deep copy of the container, each contained
    /// `crossbeam_channel::Sender` is a handle to the same channel held by live subscriber
    /// receivers — re-firing them from the sandbox would leak notifications even on bundle
    /// abort. Emptying the containers closes that leak.
    ///
    /// Event channels (`simnet_events_tx`, `geyser_events_tx`) are replaced with internal
    /// buffered channels whose receivers are kept on the sandbox under `sandbox_simnet_events_rx`
    /// and `sandbox_geyser_events_rx`. Bundle commit code can drain these to replay the events
    /// on the original VM's channels.
    pub fn clone_for_profiling(&self) -> Self {
        let (dummy_simnet_tx, _) = SimnetEventsTx::channel(1);
        let (dummy_geyser_tx, _) = crossbeam_channel::bounded(1);

        Self {
            inner: self.inner.clone_for_profiling(),
            remote_rpc_url: self.remote_rpc_url.clone(),
            chain_tip: self.chain_tip.clone(),

            // Wrap all storage fields with OverlayStorage
            blocks: OverlayStorage::wrap(self.blocks.clone_box()),
            transactions: OverlayStorage::wrap(self.transactions.clone_box()),
            // Profiling sandboxes do not consume the live transaction command queue.
            pending_transaction_signatures: HashMap::new(),
            pending_transaction_count: 0,
            jito_bundles: OverlayStorage::wrap(self.jito_bundles.clone_box()),
            profile_tag_map: OverlayStorage::wrap(self.profile_tag_map.clone_box()),
            simulated_transaction_profiles: OverlayStorage::wrap(
                self.simulated_transaction_profiles.clone_box(),
            ),
            executed_transaction_profiles: OverlayStorage::wrap(
                self.executed_transaction_profiles.clone_box(),
            ),
            accounts_by_owner: OverlayStorage::wrap(self.accounts_by_owner.clone_box()),
            account_associated_data: OverlayStorage::wrap(self.account_associated_data.clone_box()),
            token_accounts: OverlayStorage::wrap(self.token_accounts.clone_box()),
            token_mints: OverlayStorage::wrap(self.token_mints.clone_box()),
            token_accounts_by_owner: OverlayStorage::wrap(self.token_accounts_by_owner.clone_box()),
            token_accounts_by_delegate: OverlayStorage::wrap(
                self.token_accounts_by_delegate.clone_box(),
            ),
            token_accounts_by_mint: OverlayStorage::wrap(self.token_accounts_by_mint.clone_box()),
            registered_idls: OverlayStorage::wrap(self.registered_idls.clone_box()),
            streamed_accounts: OverlayStorage::wrap(self.streamed_accounts.clone_box()),
            scheduled_overrides: OverlayStorage::wrap(self.scheduled_overrides.clone_box()),
            keep_alive_bindings: self.keep_alive_bindings.clone(),
            // A sandbox confirms no blocks of its own, so it runs no scripts.
            scenario_scripts: Default::default(),

            // Clone non-storage fields normally
            transactions_queued_for_confirmation: self.transactions_queued_for_confirmation.clone(),
            transactions_queued_for_finalization: self.transactions_queued_for_finalization.clone(),
            perf_samples: self.perf_samples.clone(),
            transactions_processed: self.transactions_processed,
            latest_epoch_info: self.latest_epoch_info.clone(),

            // Use dummy channels to prevent event propagation during profiling
            simnet_events_tx: dummy_simnet_tx,
            geyser_events_tx: dummy_geyser_tx,

            signature_subscriptions: HashMap::new(),
            account_subscriptions: HashMap::new(),
            program_subscriptions: HashMap::new(),
            // All subscription containers are emptied on the sandbox so that no notification
            // dispatched during sandbox execution can reach live WebSocket subscribers. The three
            // map-based containers above contain `crossbeam_channel::Sender` handles whose
            // `clone()` produces a producer for the same underlying channel held by the live
            // subscriber's receiver — emptying the map is what actually prevents the leak.
            slot_subscriptions: Vec::new(),
            slots_updates_subscriptions: Vec::new(),
            logs_subscriptions: Vec::new(),
            block_subscriptions: Vec::new(),
            snapshot_subscriptions: Vec::new(),
            subscription_wake: Arc::default(),

            updated_at: self.updated_at,
            slot_time: self.slot_time,
            start_time: self.start_time,
            coalesced_slots: self.coalesced_slots.clone(),
            clock_driven: self.clock_driven.clone(),

            total_supply: self.total_supply,
            circulating_supply: self.circulating_supply,
            non_circulating_supply: self.non_circulating_supply,
            non_circulating_accounts: self.non_circulating_accounts.clone(),
            genesis_config: self.genesis_config.clone(),
            cached_genesis_hash: self.cached_genesis_hash,
            inflation: self.inflation,
            write_version: self.write_version,
            state_revision: self.state_revision,
            feature_set: self.feature_set.clone(),
            instruction_profiling_enabled: self.instruction_profiling_enabled,
            max_profiles: self.max_profiles,
            skip_blockhash_check: self.skip_blockhash_check,
            skip_signature_verification: self.skip_signature_verification,
            runbook_executions: self.runbook_executions.clone(),
            startup_status: self.startup_status.clone(),
            // Same rule as the dummy event channels above: the sandbox gets a
            // fresh watch channel so nothing it does can reach live startup
            // subscribers.
            startup_status_watch_tx: tokio::sync::watch::channel(self.startup_status.clone()).0,
            account_update_slots: self.account_update_slots.clone(),
            account_versions: OverlayStorage::wrap(self.account_versions.clone_box()),
            recent_blockhashes: self.recent_blockhashes.clone(),
            offline_accounts: OverlayStorage::wrap(self.offline_accounts.clone_box()),
            genesis_slot: self.genesis_slot,
            genesis_updated_at: self.genesis_updated_at,
            slot_checkpoint: OverlayStorage::wrap(self.slot_checkpoint.clone_box()),
            last_checkpoint_slot: self.last_checkpoint_slot,
            landings: self.landings.clone(),
            landings_db: OverlayStorage::wrap(self.landings_db.clone_box()),
            restarts: self.restarts.clone(),
            restarts_db: OverlayStorage::wrap(self.restarts_db.clone_box()),
            storage_backend: self.storage_backend.clone(),
        }
    }

    pub(crate) fn default_epoch_schedule() -> EpochSchedule {
        EpochSchedule::without_warmup()
    }

    pub(crate) fn default_epoch_info(epoch_schedule: &EpochSchedule) -> EpochInfo {
        let (epoch, slot_index) = epoch_schedule.get_epoch_and_slot_index(INITIAL_SLOT);
        EpochInfo {
            epoch,
            slot_index,
            slots_in_epoch: epoch_schedule.get_slots_in_epoch(epoch),
            absolute_slot: INITIAL_SLOT,
            block_height: INITIAL_SLOT,
            transaction_count: None,
        }
    }

    fn register_builtin_template_idls(&mut self) {
        // The bundled registry is parsed once per process; the HTTP server shares it.
        let registry = template_registry();
        let templates = registry.templates.values();
        for template in templates.chain(registry.keep_alive_templates.values()) {
            // Templates for programs with no IDL have nothing to register; they write through
            // `raw_layout` instead.
            let Some(idl) = &template.idl else {
                continue;
            };
            // Templates of one program share its IDL, and a persistent store keeps the IDLs of
            // earlier starts. Skip the IDL when it is already the one every lookup resolves to
            // now: the versions sharing the newest slot not after the current one.
            let slot = self.latest_epoch_info.absolute_slot;
            let versions = self
                .registered_idls
                .get(&Pubkey::from_str_const(&idl.address).to_string())
                .ok()
                .flatten()
                .unwrap_or_default();
            let mut effective = versions.iter().skip_while(|v| v.0 > slot).peekable();
            let newest = effective.peek().map(|v| v.0);
            if newest.is_some()
                && effective
                    .take_while(|v| Some(v.0) == newest)
                    .all(|v| &v.1 == idl)
            {
                continue;
            }
            let _ = self.register_idl(idl.clone(), None);
        }
    }

    /// Creates a sandbox tailored for atomic Jito-style bundle execution. Behavior matches
    /// [`Self::clone_for_profiling`] (all storage fields are overlay-wrapped; subscription
    /// containers are emptied so live WS subscribers cannot be notified from the sandbox),
    /// but the `simnet_events_tx` and `geyser_events_tx` channels are replaced with
    /// **unbounded buffered** channels whose receivers are returned alongside the sandbox.
    /// The atomic-commit phase ([`Self::commit_sandbox`]) drains those receivers to replay
    /// the captured events onto the original VM's real event channels on bundle success.
    ///
    /// On bundle failure, simply dropping the returned [`BundleSandbox`] discards every
    /// buffered event, every overlay write, and the cloned `LiteSVM` state — the original
    /// VM is left byte-identical to its pre-bundle state.
    pub fn clone_for_bundle_sandbox(&self) -> BundleSandbox {
        let confirmation_queue_base_len = self.transactions_queued_for_confirmation.len();
        let mut svm = self.clone_for_profiling();
        let (geyser_tx, geyser_rx) = crossbeam_channel::unbounded();
        let (simnet_tx, simnet_rx) = SimnetEventsTx::unbounded();
        svm.geyser_events_tx = geyser_tx;
        svm.simnet_events_tx = simnet_tx;
        BundleSandbox {
            svm,
            geyser_rx,
            simnet_rx,
            confirmation_queue_base_len,
            base_state_revision: self.state_revision,
        }
    }

    /// Records an exclusive write access. Called by `SurfnetSvmLocker` for every writer.
    pub(crate) fn bump_state_revision(&mut self) {
        self.state_revision = self.state_revision.wrapping_add(1);
    }

    /// Whether live state has been mutated since `sandbox` was cloned from `self`.
    pub fn is_stale_bundle_sandbox(&self, sandbox: &BundleSandbox) -> bool {
        self.state_revision != sandbox.base_state_revision
    }

    /// Atomically commit the outcome of a fully-successful bundle sandbox onto `self`.
    ///
    /// This is the second half of the atomic Jito bundle pipeline. It must be invoked only
    /// after every transaction in the bundle succeeded inside the sandbox. The caller must
    /// hold an exclusive writer guard on `self`'s `SurfnetSvmLocker` while committing so no
    /// other RPC path can observe a half-committed state.
    ///
    /// Order of operations is **state mutations first, side-effects second**:
    ///   1. Drain every overlay-wrapped storage field from the sandbox onto `self`'s
    ///      corresponding underlying storage. This is the first moment any SQLite/Postgres
    ///      handle is touched on behalf of the bundle.
    ///   2. Move the sandbox's `LiteSVM` (the in-memory accounts DB) onto `self`, replacing
    ///      `self.inner.svm` with the post-bundle account state.
    ///   3. Drain the sandbox's account-DB overlay (`inner.db`) onto `self.inner.db` so any
    ///      SQLite-backed account persistence reflects the bundle's mutations.
    ///   4. Pull forward counters (`write_version`, `transactions_processed`), per-account
    ///      update slots, perf samples, and the recent-blockhash deque from the sandbox; append
    ///      only confirmation entries created in the sandbox.
    ///   5. Drain the sandbox's buffered geyser events, rebase bundle transaction indices to
    ///      the live confirmation queue, and replay each onto `self.geyser_events_tx`.
    ///      For each `UpdateAccount` event, also fire `notify_account_subscribers` /
    ///      `notify_program_subscribers` on `self` (the sandbox's registries were emptied,
    ///      so those notifications could not have been delivered during sandbox execution).
    ///   6. Drain the sandbox's buffered simnet events; replay each onto `self.simnet_events_tx`.
    ///   7. For each transaction committed by the bundle, fire signature and logs subscribers
    ///      at `Processed` commitment on `self`'s subscription registries, and send a
    ///      `TransactionStatusEvent::Success(Processed)` on the per-tx status channel that
    ///      is now part of `self.transactions_queued_for_confirmation` (so the existing
    ///      confirmation/finalization runloop will promote bundle txs through the commitment
    ///      ladder identically to txs submitted via `sendTransaction`).
    ///
    /// Returns the ordered list of signatures committed by the bundle.
    pub fn commit_sandbox(
        &mut self,
        sandbox: BundleSandbox,
        bundle_status_tx: Sender<TransactionStatusEvent>,
    ) -> SurfpoolResult<Vec<Signature>> {
        if self.is_stale_bundle_sandbox(&sandbox) {
            return Err(SurfpoolError::bundle_sandbox_stale(
                sandbox.base_state_revision,
                self.state_revision,
            ));
        }

        let BundleSandbox {
            mut svm,
            geyser_rx,
            simnet_rx,
            confirmation_queue_base_len,
            base_state_revision: _,
        } = sandbox;

        // 1. Drain all overlay storages onto self's real storages.
        commit_overlay_storage(svm.blocks.as_ref(), self.blocks.as_mut())?;
        commit_overlay_storage(svm.transactions.as_ref(), self.transactions.as_mut())?;
        commit_overlay_storage(svm.profile_tag_map.as_ref(), self.profile_tag_map.as_mut())?;
        commit_overlay_storage(
            svm.simulated_transaction_profiles.as_ref(),
            self.simulated_transaction_profiles.as_mut(),
        )?;
        commit_overlay_storage(
            svm.executed_transaction_profiles.as_ref(),
            self.executed_transaction_profiles.as_mut(),
        )?;
        commit_overlay_storage(
            svm.accounts_by_owner.as_ref(),
            self.accounts_by_owner.as_mut(),
        )?;
        commit_overlay_storage(
            svm.account_associated_data.as_ref(),
            self.account_associated_data.as_mut(),
        )?;
        commit_overlay_storage(svm.token_accounts.as_ref(), self.token_accounts.as_mut())?;
        commit_overlay_storage(svm.token_mints.as_ref(), self.token_mints.as_mut())?;
        commit_overlay_storage(
            svm.token_accounts_by_owner.as_ref(),
            self.token_accounts_by_owner.as_mut(),
        )?;
        commit_overlay_storage(
            svm.token_accounts_by_delegate.as_ref(),
            self.token_accounts_by_delegate.as_mut(),
        )?;
        commit_overlay_storage(
            svm.token_accounts_by_mint.as_ref(),
            self.token_accounts_by_mint.as_mut(),
        )?;
        commit_overlay_storage(svm.registered_idls.as_ref(), self.registered_idls.as_mut())?;
        commit_overlay_storage(
            svm.streamed_accounts.as_ref(),
            self.streamed_accounts.as_mut(),
        )?;
        commit_overlay_storage(
            svm.scheduled_overrides.as_ref(),
            self.scheduled_overrides.as_mut(),
        )?;
        commit_overlay_storage(
            svm.account_versions.as_ref(),
            self.account_versions.as_mut(),
        )?;
        commit_overlay_storage(
            svm.offline_accounts.as_ref(),
            self.offline_accounts.as_mut(),
        )?;
        commit_overlay_storage(svm.slot_checkpoint.as_ref(), self.slot_checkpoint.as_mut())?;

        // 2. Move the sandbox's executed LiteSVM accounts state onto self.
        std::mem::swap(&mut self.inner.svm, &mut svm.inner.svm);

        // 3. Drain sandbox's account-DB overlay onto self.inner.db.
        if let (Some(sandbox_db), Some(target_db)) = (svm.inner.db.as_ref(), self.inner.db.as_mut())
        {
            commit_overlay_storage(sandbox_db.as_ref(), target_db.as_mut())?;
        }

        // 4. Counter/version/queue state.
        self.transactions_processed = svm.transactions_processed;
        self.write_version = svm.write_version;
        for (k, v) in svm.account_update_slots.drain() {
            self.account_update_slots.insert(k, v);
        }
        self.perf_samples = svm.perf_samples.clone();
        self.recent_blockhashes = svm.recent_blockhashes.clone();

        // Append only confirmation entries created in the sandbox. The prefix was cloned from
        // the live queue and is already present on `self`.
        let live_confirmation_queue_len = self.transactions_queued_for_confirmation.len();
        let mut signatures = Vec::new();
        for (tx, _sandbox_status_tx, err) in svm
            .transactions_queued_for_confirmation
            .drain(confirmation_queue_base_len..)
        {
            signatures.push(tx.signatures[0]);
            self.transactions_queued_for_confirmation.push_back((
                tx,
                bundle_status_tx.clone(),
                err,
            ));
        }
        // 5. Drain buffered geyser events; replay onto self's real channel; for each
        //    UpdateAccount, also fire account/program subscribers on self's registries.
        while let Ok(mut event) = geyser_rx.try_recv() {
            if let GeyserEvent::NotifyTransaction(transaction) = &mut event {
                let sandbox_offset = transaction
                    .index
                    .saturating_sub(confirmation_queue_base_len);
                transaction.index = live_confirmation_queue_len + sandbox_offset;
            }
            if let GeyserEvent::UpdateAccount(update) = &event {
                self.notify_account_subscribers(&update.pubkey, &update.account);
                self.notify_program_subscribers(&update.pubkey, &update.account);
            }
            let _ = self.geyser_events_tx.send(event);
        }

        // 6. Drain buffered simnet events; replay onto self's real channel.
        while let Ok(event) = simnet_rx.try_recv() {
            self.simnet_events_tx.log(event);
        }

        // 7. Fire signature/logs subscribers and Success acks for each committed tx.
        //    Use the now-committed `self.transactions` storage as the source of err/logs.
        let slot = self.get_latest_absolute_slot();
        for sig in &signatures {
            let (err, logs) = match self.transactions.get(&sig.to_string()).ok().flatten() {
                Some(SurfnetTransactionStatus::Processed(boxed)) => {
                    let (meta, _mutated) = boxed.as_ref();
                    let err = meta.meta.status.clone().err();
                    let logs = meta.meta.log_messages.clone().unwrap_or_default();
                    (err, logs)
                }
                _ => (None, Vec::new()),
            };
            self.notify_signature_subscribers(
                SignatureSubscriptionType::processed(),
                sig,
                slot,
                err.clone(),
            );
            self.notify_logs_subscribers(sig, err, logs, CommitmentLevel::Processed);
            let _ = bundle_status_tx.try_send(TransactionStatusEvent::Success(
                TransactionConfirmationStatus::Processed,
            ));
        }

        Ok(signatures)
    }

    /// Creates a new instance of `SurfnetSvm`.
    ///
    /// Returns a tuple containing the SVM instance, a receiver for simulation events, and a receiver for Geyser plugin events.
    fn build(
        database_url: Option<&str>,
        config: SurfnetSvmConfig,
    ) -> SurfpoolResult<(Self, Receiver<SimnetEvent>, Receiver<GeyserEvent>)> {
        let (simnet_events_tx, simnet_events_rx) = SimnetEventsTx::channel(1024);
        let (geyser_events_tx, geyser_events_rx) = crossbeam_channel::bounded(1024);
        let surfnet_id = config.surfnet_id;

        // Compose the final feature set up front (mainnet baseline +
        // config.enable - config.disable) so that the inner LiteSVM is
        // constructed exactly once, with the correct features and feature
        // accounts loaded. See `compose_feature_set` for the composition rules.
        let feature_set = compose_feature_set(&config.feature_config);
        let storage_backend = StorageBackend::open(&database_url, &surfnet_id)?;
        let inner = SurfnetLiteSvm::new(&storage_backend, feature_set.clone())?;

        let native_mint_account = inner
            .get_account(&spl_token_interface::native_mint::ID)?
            .unwrap();

        let native_mint_associated_data = AccountAdditionalDataV3 {
            spl_token_additional_data: spl_token_additional_data(
                &native_mint_account.data,
                inner.get_sysvar::<Clock>().unix_timestamp,
            ),
        };
        let parsed_mint_account = MintAccount::unpack(&native_mint_account.data).unwrap();

        // Load native mint into owned account and token mint indexes
        let mut accounts_by_owner_db: Box<dyn Storage<String, Vec<String>>> =
            storage_backend.open_store("accounts_by_owner")?;
        accounts_by_owner_db.store(
            native_mint_account.owner.to_string(),
            vec![spl_token_interface::native_mint::ID.to_string()],
        )?;
        let blocks_db = storage_backend.open_store("blocks")?;
        let transactions_db = storage_backend.open_store("transactions")?;
        let jito_bundles_db = storage_backend.open_store("jito_bundles")?;
        let token_accounts_db = storage_backend.open_store("token_accounts")?;
        let mut token_mints_db: Box<dyn Storage<String, MintAccount>> =
            storage_backend.open_store("token_mints")?;
        let mut account_associated_data_db: Box<
            dyn Storage<String, SerializableAccountAdditionalData>,
        > = storage_backend.open_store("account_associated_data")?;
        // Store initial account associated data (native mint)
        account_associated_data_db.store(
            spl_token_interface::native_mint::ID.to_string(),
            native_mint_associated_data.into(),
        )?;
        token_mints_db.store(
            spl_token_interface::native_mint::ID.to_string(),
            parsed_mint_account,
        )?;
        let token_accounts_by_owner_db: Box<dyn Storage<String, Vec<String>>> =
            storage_backend.open_store("token_accounts_by_owner")?;
        let token_accounts_by_delegate_db: Box<dyn Storage<String, Vec<String>>> =
            storage_backend.open_store("token_accounts_by_delegate")?;
        let token_accounts_by_mint_db: Box<dyn Storage<String, Vec<String>>> =
            storage_backend.open_store("token_accounts_by_mint")?;
        let streamed_accounts_db: Box<dyn Storage<String, bool>> =
            storage_backend.open_store("streamed_accounts")?;
        let scheduled_overrides_db: Box<dyn Storage<u64, Vec<OverrideInstance>>> =
            storage_backend.open_store("scheduled_overrides")?;
        let account_versions_db: Box<dyn Storage<String, Vec<(Slot, Option<Account>)>>> =
            storage_backend.open_store("account_versions")?;
        let offline_accounts_db: Box<dyn Storage<String, OfflineAccountConfig>> =
            storage_backend.open_store("offline_accounts")?;
        let registered_idls_db: Box<dyn Storage<String, Vec<VersionedIdl>>> =
            storage_backend.open_store("registered_idls")?;
        let profile_tag_map_db: Box<dyn Storage<String, Vec<UuidOrSignature>>> =
            storage_backend.open_store("profile_tag_map")?;
        // Ensure max_profiles is at least 1 to avoid creating a zero-capacity FifoMap
        let max_profiles = max(1, config.max_profiles);
        // Without an on-disk DB, both profile stores are FIFO maps capped at max_profiles.
        // ProfileFifoMap behind an Arc lets profiling sandboxes share the map, and a
        // copy-on-write keeps the cap.
        let simulated_transaction_profiles_db: Box<dyn Storage<String, KeyedProfileResult>> =
            storage_backend
                .open_store_with_default("simulated_transaction_profiles", move || {
                    Box::new(Arc::new(ProfileFifoMap(FifoMap::new(max_profiles))))
                })?;
        let executed_transaction_profiles_db: Box<dyn Storage<String, KeyedProfileResult>> =
            storage_backend
                .open_store_with_default("executed_transaction_profiles", move || {
                    Box::new(Arc::new(ProfileFifoMap(FifoMap::new(max_profiles))))
                })?;
        let epoch_schedule = Self::default_epoch_schedule();
        let epoch_info = Self::default_epoch_info(&epoch_schedule);
        let default_genesis_slot = epoch_info.absolute_slot;
        let slot_checkpoint_db: Box<dyn Storage<String, u64>> =
            storage_backend.open_store("slot_checkpoint")?;
        let landings_db: Box<dyn Storage<Slot, (Slot, u64)>> =
            storage_backend.open_store("landings")?;
        let landings: BTreeMap<_, _> = landings_db.into_iter()?.collect();
        let restarts_db: Box<dyn Storage<Slot, u64>> = storage_backend.open_store("restarts")?;
        let restarts: BTreeMap<_, _> = restarts_db.into_iter()?.collect();

        // Recover chain state: the slot after the last block, checkpointed or stored, or the slot
        // a time travel landed on since.
        let last_block = slot_checkpoint_db
            .get(&"latest_slot".to_string())?
            .max(blocks_db.keys()?.into_iter().max());
        let recovered_slot = last_block
            .map(|slot| slot + 1)
            .max(landings.last_key_value().map(|(&slot, _)| slot));

        // Initialize transactions_processed from database count for persistent storage
        let transactions_processed = transactions_db.count()?;
        let updated_at = Utc::now().timestamp_millis() as u64;
        let last_checkpoint_slot = last_block.unwrap_or(0);

        let mut svm = Self {
            inner,
            remote_rpc_url: None,
            chain_tip: BlockIdentifier::zero(),
            blocks: blocks_db,
            transactions: transactions_db,
            pending_transaction_signatures: HashMap::new(),
            pending_transaction_count: 0,
            jito_bundles: jito_bundles_db,
            perf_samples: VecDeque::new(),
            transactions_processed,
            simnet_events_tx,
            geyser_events_tx,
            latest_epoch_info: epoch_info.clone(),
            transactions_queued_for_confirmation: VecDeque::new(),
            transactions_queued_for_finalization: VecDeque::new(),
            signature_subscriptions: HashMap::new(),
            account_subscriptions: HashMap::new(),
            program_subscriptions: HashMap::new(),
            slot_subscriptions: Vec::new(),
            slots_updates_subscriptions: Vec::new(),
            profile_tag_map: profile_tag_map_db,
            simulated_transaction_profiles: simulated_transaction_profiles_db,
            executed_transaction_profiles: executed_transaction_profiles_db,
            logs_subscriptions: Vec::new(),
            block_subscriptions: Vec::new(),
            snapshot_subscriptions: Vec::new(),
            subscription_wake: Arc::default(),
            updated_at,
            slot_time: config.slot_time,
            start_time: SystemTime::now(),
            coalesced_slots: Default::default(),
            clock_driven: Default::default(),
            accounts_by_owner: accounts_by_owner_db,
            account_associated_data: account_associated_data_db,
            token_accounts: token_accounts_db,
            token_mints: token_mints_db,
            token_accounts_by_owner: token_accounts_by_owner_db,
            token_accounts_by_delegate: token_accounts_by_delegate_db,
            token_accounts_by_mint: token_accounts_by_mint_db,
            total_supply: 0,
            circulating_supply: 0,
            non_circulating_supply: 0,
            non_circulating_accounts: Vec::new(),
            genesis_config: GenesisConfig::default(),
            cached_genesis_hash: None,
            inflation: Inflation::default(),
            write_version: 0,
            state_revision: 0,
            registered_idls: registered_idls_db,
            feature_set,
            instruction_profiling_enabled: config.instruction_profiling_enabled,
            max_profiles: config.max_profiles,
            skip_blockhash_check: config.skip_blockhash_check,
            skip_signature_verification: false,
            runbook_executions: Vec::new(),
            startup_status: SurfnetStartupStatus::default(),
            startup_status_watch_tx: tokio::sync::watch::channel(SurfnetStartupStatus::default()).0,
            account_update_slots: HashMap::new(),
            account_versions: account_versions_db,
            streamed_accounts: streamed_accounts_db,
            recent_blockhashes: VecDeque::new(),
            scheduled_overrides: scheduled_overrides_db,
            keep_alive_bindings: BTreeSet::new(),
            scenario_scripts: Default::default(),
            offline_accounts: offline_accounts_db,
            genesis_slot: default_genesis_slot,
            genesis_updated_at: updated_at,
            slot_checkpoint: slot_checkpoint_db,
            last_checkpoint_slot,
            landings,
            landings_db,
            restarts,
            restarts_db,
            storage_backend,
        };

        svm.inner.set_log_bytes_limit(config.log_bytes_limit);
        svm.inner.set_sysvar(&epoch_schedule);
        let anchor = |key: &str| svm.slot_checkpoint.get(&key.to_string());
        let genesis = (anchor("genesis_slot")?, anchor("genesis_height")?);
        let genesis_updated_at = anchor("genesis_updated_at")?;
        match (recovered_slot, genesis, genesis_updated_at) {
            // Reopen the chain where it stopped, at the time it is now.
            (Some(slot), (Some(genesis_slot), Some(genesis_height)), Some(genesis_updated_at)) => {
                svm.genesis_slot = genesis_slot;
                svm.genesis_updated_at = genesis_updated_at;
                svm.set_latest_absolute_slot(slot);
                svm.restarts_db.store(slot, svm.updated_at)?;
                svm.restarts.insert(slot, svm.updated_at);
                let height = genesis_height + svm.blocks_in(svm.genesis_slot, slot - 1);
                svm.chain_tip = synthetic_chain_tip_at_index(height);
                svm.latest_epoch_info.block_height = height;
            }
            // No chain, or one stored before its genesis was: start a new one, after any slot the
            // old one stored, so none is produced again.
            (stale, ..) => {
                if let Some(slot) = stale {
                    svm.genesis_slot = slot;
                    svm.set_latest_absolute_slot(slot);
                }
                svm.chain_tip = svm.new_blockhash();
                svm.store_genesis_anchor()?;
            }
        }
        svm.register_builtin_template_idls();
        svm.reconstruct_sysvars();

        Ok((svm, simnet_events_rx, geyser_events_rx))
    }

    pub fn increment_write_version(&mut self) -> u64 {
        self.write_version += 1;
        self.write_version
    }

    /// Initializes the SVM with the provided epoch info and epoch schedule.
    ///
    /// This is reserved for remote-derived startup data that is not known until the runloop
    /// is ready to connect to a remote RPC.
    ///
    /// # Arguments
    /// * `epoch_info` - The epoch information to initialize with.
    pub fn initialize(
        &mut self,
        epoch_info: EpochInfo,
        epoch_schedule: EpochSchedule,
    ) -> SurfpoolResult<()> {
        self.inner.set_sysvar(&epoch_schedule);
        // A restart keeps the chain it recovered: the open slot is past genesis.
        if self.get_latest_absolute_slot() == self.genesis_slot {
            // The remote's block at its slot has its height: the local chain opens the slot after
            // it, on top of it (at least 1, as offline: the block at height h has the synthetic
            // hash of h - 1).
            self.chain_tip = synthetic_chain_tip_at_index(epoch_info.block_height.max(1));
            self.latest_epoch_info = epoch_info.clone();
            self.genesis_slot = epoch_info.absolute_slot + 1;
            self.set_latest_absolute_slot(self.genesis_slot);
            self.updated_at = Utc::now().timestamp_millis() as u64;
            // Update genesis_updated_at to match the new genesis_slot
            self.genesis_updated_at = self.updated_at;
            self.store_genesis_anchor()?;
        }

        // Reconstruct all sysvars (RecentBlockhashes, SlotHashes, Clock)
        self.reconstruct_sysvars();
        Ok(())
    }

    /// Persists what a restart cannot derive about genesis: its slot, the height of the chain
    /// tip its first block is built on, and its time.
    fn store_genesis_anchor(&mut self) -> SurfpoolResult<()> {
        for (key, value) in [
            ("genesis_slot", self.genesis_slot),
            ("genesis_height", self.chain_tip.index),
            ("genesis_updated_at", self.genesis_updated_at),
        ] {
            self.slot_checkpoint.store(key.to_string(), value)?;
        }
        Ok(())
    }

    pub fn set_profile_instructions(&mut self, do_profile_instructions: bool) {
        self.instruction_profiling_enabled = do_profile_instructions;
    }

    /// Airdrops a specified amount of lamports to a single public key.
    ///
    /// Validates the amount before doing anything observable: an airdrop of 0
    /// lamports, or an amount below the rent-exempt minimum for an empty
    /// account, is rejected up front so no synthetic transaction is written
    /// and no balances are captured. The underlying SVM would not persist a
    /// sub-rent-exempt recipient account, and a follow-up account lookup
    /// would then panic on the missing account.
    ///
    /// # Arguments
    /// * `pubkey` - The recipient public key.
    /// * `lamports` - The amount of lamports to airdrop.
    pub fn airdrop(
        &mut self,
        pubkey: &Pubkey,
        lamports: u64,
    ) -> Result<TransactionResult, AirdropError> {
        if lamports == 0 {
            return Err(AirdropError::ZeroAmount);
        }
        let min_rent = self.inner.minimum_balance_for_rent_exemption(0);
        if lamports < min_rent {
            return Err(AirdropError::BelowRentExemption { lamports, min_rent });
        }

        // Capture pre-airdrop balances for the airdrop account, recipient, and system program.
        let airdrop_pubkey = self.inner.airdrop_pubkey();
        // An airdrop is a transaction: reads at older slots keep what it replaces.
        let versions = [
            (airdrop_pubkey, self.get_account(&airdrop_pubkey)?),
            (*pubkey, self.get_account(pubkey)?),
        ];

        let airdrop_account_before = self
            .get_account(&airdrop_pubkey)?
            .unwrap_or_else(|| Account::default());
        let recipient_account_before = self
            .get_account(pubkey)?
            .unwrap_or_else(|| Account::default());
        let system_account_before = self
            .get_account(&system_program::id())?
            .unwrap_or_else(|| Account::default());

        let res = self.inner.airdrop(pubkey, lamports);
        let (status_tx, _rx) = unbounded();
        if let Ok(ref tx_result) = res {
            let slot = self.latest_epoch_info.absolute_slot;
            // Capture post-airdrop balances
            let airdrop_account_after = self
                .get_account(&airdrop_pubkey)?
                .unwrap_or_else(|| Account::default());
            let recipient_account_after = self
                .get_account(pubkey)?
                .unwrap_or_else(|| Account::default());
            let system_account_after = self
                .get_account(&system_program::id())?
                .unwrap_or_else(|| Account::default());

            // Construct a synthetic transaction that mirrors the underlying airdrop.
            let tx = VersionedTransaction {
                signatures: vec![tx_result.signature],
                message: VersionedMessage::Legacy(Message::new(
                    &[system_instruction::transfer(
                        &airdrop_pubkey,
                        pubkey,
                        lamports,
                    )],
                    Some(&airdrop_pubkey),
                )),
            };

            let transaction_with_status_meta = TransactionWithStatusMeta {
                slot,
                transaction: tx.clone(),
                meta: TransactionStatusMeta {
                    status: Ok(()),
                    fee: 5000,
                    pre_balances: vec![
                        airdrop_account_before.lamports,
                        recipient_account_before.lamports,
                        system_account_before.lamports,
                    ],
                    post_balances: vec![
                        airdrop_account_after.lamports,
                        recipient_account_after.lamports,
                        system_account_after.lamports,
                    ],
                    inner_instructions: Some(vec![]),
                    log_messages: Some(tx_result.logs.clone()),
                    pre_token_balances: Some(vec![]),
                    post_token_balances: Some(vec![]),
                    rewards: Some(vec![]),
                    loaded_addresses: LoadedAddresses::default(),
                    return_data: Some(tx_result.return_data.clone()).filter(|d| !d.data.is_empty()),
                    compute_units_consumed: Some(tx_result.compute_units_consumed),
                    cost_units: self.calculate_cost_units(
                        &tx,
                        tx_result.compute_units_consumed,
                        tx_result.loaded_accounts_data_size,
                        None,
                    ),
                },
            };

            self.transactions.store(
                tx.get_signature().to_string(),
                SurfnetTransactionStatus::processed(
                    transaction_with_status_meta.clone(),
                    HashSet::from([*pubkey]),
                ),
            )?;
            let transaction_index = self.transactions_queued_for_confirmation.len();
            let _ = self.geyser_events_tx.send(GeyserEvent::NotifyTransaction(
                GeyserTransactionEvent {
                    transaction_with_status_meta,
                    versioned_transaction: Some(tx.clone()),
                    index: transaction_index,
                },
            ));
            self.notify_signature_subscribers(
                SignatureSubscriptionType::processed(),
                tx.get_signature(),
                slot,
                None,
            );
            self.notify_logs_subscribers(
                tx.get_signature(),
                None,
                tx_result.logs.clone(),
                CommitmentLevel::Processed,
            );
            self.transactions_queued_for_confirmation
                .push_back((tx, status_tx.clone(), None));
            if let Some(account) = self.get_account(pubkey)? {
                // Indexes the write. Unlike a cheatcode's, it keeps the account's saved versions.
                self.set_account_inner(pubkey, account, true)?;
            }
            for (written, before) in versions {
                self.save_version(written, slot, before.as_ref())?;
            }
        }
        Ok(res)
    }

    /// Airdrops a specified amount of lamports to a list of public keys, as part of the
    /// surfnet's genesis state: every commitment sees the funded accounts at once, without
    /// waiting for the airdrop's slot to be confirmed or finalized.
    ///
    /// Defers the zero-amount and below-rent-exemption checks to
    /// [`Self::airdrop`]; on either of those variants the whole batch is
    /// abandoned after a single info/error event, since the rejection
    /// depends only on `lamports` and would otherwise repeat per recipient.
    ///
    /// # Arguments
    /// * `lamports` - The amount of lamports to airdrop.
    /// * `addresses` - Slice of recipient public keys.
    pub fn airdrop_pubkeys(&mut self, lamports: u64, addresses: &[Pubkey]) {
        for recipient in addresses {
            match self.airdrop(recipient, lamports) {
                Ok(_) => {
                    self.simnet_events_tx.info(format!(
                        "Genesis airdrop successful {}: {}",
                        recipient, lamports
                    ));
                    // These run before the surfnet is ready, so no client could have read the
                    // accounts as they were before. Keeping their saved versions would hide the
                    // funds from confirmed and finalized reads until a block closes, which in
                    // transaction block production only happens once a transaction arrives.
                    for written in [self.inner.airdrop_pubkey(), *recipient] {
                        if let Err(e) = self.account_versions.take(&written.to_string()) {
                            self.simnet_events_tx.error(format!(
                                "Genesis airdrop to {recipient} is hidden from confirmed and finalized reads until its slot is finalized: {e}"
                            ));
                        }
                    }
                }
                Err(AirdropError::ZeroAmount) => {
                    let _ = self.simnet_events_tx.info("Skipping 0 lamport airdrop");
                    return;
                }
                Err(AirdropError::BelowRentExemption { lamports, min_rent }) => {
                    self.simnet_events_tx.error(format!(
                        "Skipping invalid airdrop: amount {lamports} is below the rent-exempt minimum of {min_rent} lamports"
                    ));
                    return;
                }
                Err(AirdropError::Other(e)) => {
                    self.simnet_events_tx
                        .error(format!("Genesis airdrop failed {}: {}", recipient, e));
                }
            };
        }
    }

    /// Returns the latest known absolute slot from the local epoch info.
    pub const fn get_latest_absolute_slot(&self) -> Slot {
        self.latest_epoch_info.absolute_slot
    }

    /// Returns the latest blockhash known by the SVM.
    pub fn latest_blockhash(&self) -> solana_hash::Hash {
        Hash::from_str(&self.chain_tip.hash).expect("Invalid blockhash")
    }

    /// Returns the latest epoch info known by the `SurfnetSvm`.
    pub fn latest_epoch_info(&self) -> EpochInfo {
        self.latest_epoch_info.clone()
    }

    /// Calculates the block time for a given slot, in milliseconds, as the stream gave it: the
    /// time its slot opened at, `slot_time` per slot from the time its run opened at (the last
    /// time travel's landing or restart at or before it, or else genesis), plus `block_time_lag`.
    pub fn calculate_block_time_for_slot(&self, slot: Slot) -> u64 {
        let landing = self
            .landings
            .range(..=slot)
            .next_back()
            .map(|(&s, &(_, t))| (s, t));
        let restart = self
            .restarts
            .range(..=slot)
            .next_back()
            .map(|(&s, &t)| (s, t));
        // A restart at a landing's slot came after it: `max_by_key` keeps the last of equals.
        let (start, start_time) = [landing, restart]
            .into_iter()
            .flatten()
            .max_by_key(|&(start, _)| start)
            .filter(|&(start, _)| start >= self.genesis_slot)
            .unwrap_or((self.genesis_slot, self.genesis_updated_at));
        start_time + slot.saturating_sub(start) * self.slot_time + self.block_time_lag()
    }

    /// How much later a block's time is than the Clock its transactions read: under Alpenglow
    /// the block footer stamps the block as it ends (`Bank::update_clock_from_footer`), under
    /// TowerBFT the block's time is that Clock (`Bank::update_clock`).
    fn block_time_lag(&self) -> u64 {
        if self
            .feature_set
            .is_active(&agave_feature_set::alpenglow::id())
        {
            self.slot_time
        } else {
            0
        }
    }

    /// Slots between garbage collections of the lite SVM cache at the current slot time.
    pub fn garbage_collection_interval_slots(&self) -> u64 {
        interval_in_slots(
            *GARBAGE_COLLECTION_INTERVAL_SLOTS_OVERRIDE,
            GARBAGE_COLLECTION_INTERVAL_MS,
            self.slot_time,
        )
    }

    /// Slots between checkpoints of the latest slot at the current slot time.
    pub fn checkpoint_interval_slots(&self) -> u64 {
        interval_in_slots(
            *CHECKPOINT_INTERVAL_SLOTS_OVERRIDE,
            CHECKPOINT_INTERVAL_MS,
            self.slot_time,
        )
    }

    /// Checks if a slot is within the valid range for sparse block storage.
    /// A slot is valid if it's between genesis_slot (inclusive) and latest_slot (inclusive).
    ///
    /// # Arguments
    /// * `slot` - The slot number to check.
    ///
    /// # Returns
    /// `true` if the slot is within the valid range, `false` otherwise.
    pub fn is_slot_in_valid_range(&self, slot: Slot) -> bool {
        let latest_slot = self.get_latest_absolute_slot();
        slot >= self.genesis_slot && slot <= latest_slot
    }

    /// Moves the open slot to `slot` for a time travel, and records the time `updated_at` holds
    /// there, even if `slot` is already open. Moving forward skips the slots in between, as a
    /// leader's missed slots are: the block at `slot` is built on the last one, even if the open
    /// slot was itself a landing.
    pub(crate) fn travel_to(&mut self, slot: Slot) -> SurfpoolResult<()> {
        let open = self.get_latest_absolute_slot();
        // The block `slot` is built on: the last one before the open slot, or before `slot` if
        // it travels back.
        let parent = self.block_at_or_before(slot.min(open).saturating_sub(1));
        // A landing or restart at the open slot is replaced; one past a backward travel never
        // happened. Write the store before memory, so a failed write leaves the chain in memory
        // as it was; the store may then have dropped stale landings and restarts already.
        for &stale in self.landings.range(slot.min(open)..).map(|(s, _)| s) {
            if stale != slot {
                self.landings_db.take(&stale)?;
            }
        }
        for &stale in self.restarts.range(slot.min(open)..).map(|(s, _)| s) {
            self.restarts_db.take(&stale)?;
        }
        self.landings_db.store(slot, (parent, self.updated_at))?;
        self.landings.split_off(&slot.min(open));
        self.restarts.split_off(&slot.min(open));
        self.landings.insert(slot, (parent, self.updated_at));
        self.set_latest_absolute_slot(slot);
        // Announce the slot it lands on, as its bank is created; a skipped slot gets none.
        if slot > open {
            // The open slot's SlotHashes entry moves with it: the skipped slot holds none.
            let slot_hashes: Vec<_> = self
                .inner
                .get_sysvar::<SlotHashes>()
                .iter()
                .map(|&(key, hash)| (if key == open { slot } else { key }, hash))
                .collect();
            self.inner.set_sysvar(&SlotHashes::new(&slot_hashes));
            self.announce_open_slot();
        }
        Ok(())
    }

    /// Applies a time travel's `clock`: records its landing, then moves the Clock, the time and
    /// the open slot to it. A slot already closed, as the one open when the travel was asked for
    /// is by now, lands on the open slot: only its time changes. If the landing can't be
    /// recorded, nothing changes in memory.
    pub(crate) fn apply_time_travel(&mut self, clock: Clock) -> SurfpoolResult<EpochInfo> {
        let slot = clock.slot.max(self.get_latest_absolute_slot());
        let clock = Clock {
            slot,
            epoch: self.inner.get_sysvar::<EpochSchedule>().get_epoch(slot),
            ..clock
        };
        let previous = std::mem::replace(&mut self.updated_at, clock.unix_timestamp as u64 * 1_000);
        let previous_clock = self.inner.get_sysvar::<Clock>();
        // The Clock is set before the landing is announced, so Geyser streams the landing's.
        if let Err(e) = self.set_clock(&clock).and_then(|()| self.travel_to(slot)) {
            self.updated_at = previous;
            self.inner.set_sysvar(&previous_clock);
            return Err(e);
        }
        self.simnet_events_tx.system_clock_updated(clock);
        Ok(self.latest_epoch_info.clone())
    }

    /// The parent of the block at `slot`: the slot before it, unless a time travel landed there.
    fn parent_slot(&self, slot: Slot) -> Slot {
        self.landings
            .get(&slot)
            .map_or(slot.saturating_sub(1), |&(parent, _)| parent)
    }

    /// `slot`, or the last slot before it with a block if a time travel skipped it.
    fn block_at_or_before(&self, slot: Slot) -> Slot {
        match self.landings.range(slot + 1..).next() {
            Some((_, &(parent, _))) if parent < slot => parent,
            _ => slot,
        }
    }

    /// The block `n` blocks before the last block at or before `slot`, along the chain: a time
    /// travel's gap adds no depth. Costs one step per time travel, not per slot.
    fn blocks_back(&self, slot: Slot, mut n: u64) -> Slot {
        let mut slot = self.block_at_or_before(slot);
        for (&landing, &(parent, _)) in self.landings.range(..=slot).rev() {
            if n <= slot - landing {
                break;
            }
            n -= slot - landing + 1;
            slot = parent;
        }
        slot.saturating_sub(n)
    }

    /// The runs of consecutive slots holding a block within `from..=to`, in order: the slots a
    /// time travel skipped hold none. Costs one step per time travel, not per slot.
    pub(crate) fn block_runs(&self, from: Slot, to: Slot) -> Vec<RangeInclusive<Slot>> {
        let mut runs = vec![];
        let mut start = from;
        for (&landing, &(parent, _)) in self.landings.range((Excluded(from), Unbounded)) {
            if parent.min(to) >= start {
                runs.push(start..=parent.min(to));
            }
            if landing > to {
                return runs;
            }
            start = start.max(landing);
        }
        if to >= start {
            runs.push(start..=to);
        }
        runs
    }

    /// The blocks in `from..=to`.
    fn blocks_in(&self, from: Slot, to: Slot) -> u64 {
        self.block_runs(from, to)
            .iter()
            .map(|run| run.end() - run.start() + 1)
            .sum()
    }

    /// The blocks after `slot`, up to the one the open slot will hold.
    pub(crate) fn blocks_after(&self, slot: Slot) -> u64 {
        self.blocks_in(slot + 1, self.get_latest_absolute_slot())
    }

    /// Gets a block from storage, or reconstructs an empty block if the slot is within
    /// the valid range (sparse block storage).
    ///
    /// # Arguments
    /// * `slot` - The slot number to retrieve.
    ///
    /// # Returns
    /// * `Ok(Some(BlockHeader))` - If the block exists or can be reconstructed
    /// * `Ok(None)` - If the slot is outside the valid range
    /// * `Err(_)` - If a time travel skipped the slot, or there was an error accessing storage
    pub fn get_block_or_reconstruct(&self, slot: Slot) -> SurfpoolResult<Option<BlockHeader>> {
        match self.blocks.get(&slot)? {
            Some(block) => Ok(Some(block)),
            None if !self.is_slot_in_valid_range(slot) => Ok(None),
            None if self.block_at_or_before(slot) != slot => {
                let finalized = self.slot_for_commitment(&CommitmentConfig::finalized());
                Err(SurfpoolError::slot_skipped(slot, slot <= finalized))
            }
            None => Ok(Some(self.reconstruct_empty_block(slot))),
        }
    }

    /// Reconstructs an empty block header for a slot that wasn't stored.
    /// This is used for sparse block storage where empty blocks are not persisted.
    /// Its hashes are the ones `new_blockhash` gave the block at its height.
    pub fn reconstruct_empty_block(&self, slot: Slot) -> BlockHeader {
        // The open slot's block will be one higher than the chain tip.
        let block_height = (self.chain_tip.index + 1).saturating_sub(self.blocks_after(slot));
        BlockHeader {
            hash: SyntheticBlockhash::new(block_height.saturating_sub(1)).to_string(),
            previous_blockhash: SyntheticBlockhash::new(block_height.saturating_sub(2)).to_string(),
            parent_slot: self.parent_slot(slot),
            block_time: (self.calculate_block_time_for_slot(slot) / 1_000) as i64,
            block_height,
            signatures: vec![],
        }
    }

    /// Reconstructs RecentBlockhashes, SlotHashes, and Clock sysvars deterministically
    /// from the current slot. Called on startup and after garbage collection to ensure
    /// consistent sysvar state without requiring database persistence.
    ///
    /// Note: SyntheticBlockhash uses chain_tip.index (relative index), while SlotHashes
    /// and Clock use absolute slots (chain_tip.index + genesis_slot).
    #[allow(deprecated)]
    pub fn reconstruct_sysvars(&mut self) {
        use solana_slot_hashes::SlotHashes;
        use solana_sysvar::recent_blockhashes::{IterItem, RecentBlockhashes};

        let current_index = self.chain_tip.index;
        let current_absolute_slot = self.get_latest_absolute_slot();

        // Calculate range for blockhashes - use relative indices for SyntheticBlockhash
        let start_index = current_index.saturating_sub(MAX_RECENT_BLOCKHASHES_STANDARD as u64 - 1);

        // Generate all synthetic blockhashes using relative indices (chain_tip.index style)
        // This matches how new_blockhash() generates hashes
        let synthetic_hashes: Vec<_> = (start_index..=current_index)
            .rev()
            .map(SyntheticBlockhash::new)
            .collect();

        // 1. Reconstruct RecentBlockhashes (last 150 blockhashes)
        let recent_blockhashes_vec: Vec<_> = synthetic_hashes
            .iter()
            .enumerate()
            .map(|(index, hash)| IterItem(index as u64, hash.hash(), 0))
            .collect();
        let recent_blockhashes = RecentBlockhashes::from_iter(recent_blockhashes_vec);
        self.inner.set_sysvar(&recent_blockhashes);

        // 2. Reconstruct SlotHashes as `new_blockhash` keys it: the open slot and each block before
        // it, newest first, up to 512, the open slot with the latest blockhash and each block one
        // index lower. Skipped slots have no entry. The local ledger starts
        // at genesis_slot, but finalized commitment can point before it during warmup, so seed
        // those slots too; their indices count down past zero, wrapping, so their hashes stay
        // distinct from local ones.
        let finalized = self.slot_for_commitment(&CommitmentConfig::finalized());
        let runs = self.block_runs(self.genesis_slot.min(finalized), current_absolute_slot);
        let slot_hashes_vec: Vec<_> = runs
            .into_iter()
            .rev()
            .flat_map(|run| run.rev())
            .take(MAX_SLOT_HASHES_ENTRIES)
            .zip(1..)
            .map(|(slot, depth)| {
                let index = current_index.wrapping_sub(depth);
                (slot, *SyntheticBlockhash::new(index).hash())
            })
            .collect();
        let slot_hashes = SlotHashes::new(&slot_hashes_vec);
        self.inner.set_sysvar(&slot_hashes);

        // 3. Reconstruct Clock using absolute slot: the time the open slot opened at
        let unix_timestamp = self
            .calculate_block_time_for_slot(current_absolute_slot)
            .saturating_sub(self.block_time_lag())
            / 1_000;
        // Nothing restores when this epoch started on this chain, so it starts now, as a warp
        // starts it at the Clock's time (`Bank::warp_from_parent`). After a restart the rebuilt
        // Clock can run ahead of `updated_at`, the time the next blocks write, so take the
        // earlier of the two: the epoch never starts after a time a program reads.
        let clock = Clock {
            epoch_start_timestamp: (unix_timestamp as i64).min((self.updated_at / 1_000) as i64),
            ..clock_for_slot(
                current_absolute_slot,
                unix_timestamp as i64,
                None,
                &self.inner.get_sysvar::<EpochSchedule>(),
            )
        };
        self.inner.set_sysvar(&clock);
    }

    /// Generates and sets a new blockhash, updating the RecentBlockhashes sysvar.
    ///
    /// # Returns
    /// A new `BlockIdentifier` for the updated blockhash.
    #[allow(deprecated)]
    fn new_blockhash(&mut self) -> BlockIdentifier {
        use solana_slot_hashes::SlotHashes;
        use solana_sysvar::recent_blockhashes::{IterItem, RecentBlockhashes};
        // Backup the current block hashes
        let recent_blockhashes_backup = self.inner.get_sysvar::<RecentBlockhashes>();
        let num_blockhashes_expected = recent_blockhashes_backup
            .len()
            .min(MAX_RECENT_BLOCKHASHES_STANDARD);
        // Invalidate the current block hash.
        // LiteSVM bug / feature: calling this method empties `sysvar::<RecentBlockhashes>()`
        self.inner.expire_blockhash();
        // Rebuild recent blockhashes
        let mut recent_blockhashes = Vec::with_capacity(num_blockhashes_expected);
        let recent_blockhashes_overriden = self.inner.get_sysvar::<RecentBlockhashes>();
        let latest_entry = recent_blockhashes_overriden
            .first()
            .expect("Latest blockhash not found");

        let new_synthetic_blockhash = SyntheticBlockhash::new(self.chain_tip.index);
        let new_synthetic_blockhash_str = new_synthetic_blockhash.to_string();

        recent_blockhashes.push(IterItem(
            0,
            new_synthetic_blockhash.hash(),
            latest_entry.fee_calculator.lamports_per_signature,
        ));

        // Append the previous blockhashes, ignoring the first one
        for (index, entry) in recent_blockhashes_backup.iter().enumerate() {
            if recent_blockhashes.len() >= MAX_RECENT_BLOCKHASHES_STANDARD {
                break;
            }
            recent_blockhashes.push(IterItem(
                (index + 1) as u64,
                &entry.blockhash,
                entry.fee_calculator.lamports_per_signature,
            ));
        }

        self.inner
            .set_sysvar(&RecentBlockhashes::from_iter(recent_blockhashes));

        // Surfpool's processed slot is the open one, where transactions run, so it has an entry,
        // as Agave's processed (frozen) slot has for the bank after it: the slot that opens next
        // holds the blockhash its transactions use. A time travel re-keys it to where it lands.
        let mut slot_hashes = self.inner.get_sysvar::<SlotHashes>();
        slot_hashes.add(
            self.get_latest_absolute_slot() + 1,
            *new_synthetic_blockhash.hash(),
        );
        self.inner.set_sysvar(&SlotHashes::new(&slot_hashes));

        BlockIdentifier::new(
            self.chain_tip.index + 1,
            new_synthetic_blockhash_str.as_str(),
        )
    }

    /// Checks if the provided blockhash is recent (present in the RecentBlockhashes sysvar).
    ///
    /// # Arguments
    /// * `recent_blockhash` - The blockhash to check.
    ///
    /// # Returns
    /// `true` if the blockhash is recent, `false` otherwise.
    pub fn check_blockhash_is_recent(&self, recent_blockhash: &Hash) -> bool {
        #[allow(deprecated)]
        self.inner
            .get_sysvar::<solana_sysvar::recent_blockhashes::RecentBlockhashes>()
            .iter()
            .any(|entry| entry.blockhash == *recent_blockhash)
    }

    /// Returns the finalization depth: one slot with Alpenglow, otherwise 31 slots.
    pub fn finalization_slot_threshold(&self) -> u64 {
        if self
            .feature_set
            .is_active(&agave_feature_set::alpenglow::id())
        {
            1
        } else {
            LEGACY_FINALIZATION_SLOT_THRESHOLD
        }
    }

    /// Returns the slot visible at `commitment`.
    pub fn slot_for_commitment(&self, commitment: &CommitmentConfig) -> Slot {
        let slot = self.get_latest_absolute_slot();
        match commitment.commitment {
            CommitmentLevel::Processed => slot,
            CommitmentLevel::Confirmed => self.block_at_or_before(slot.saturating_sub(1)),
            // As a tower roots, one vote per block: `threshold - 1` blocks below the last.
            CommitmentLevel::Finalized => self.blocks_back(
                slot.saturating_sub(1),
                self.finalization_slot_threshold() - 1,
            ),
        }
    }

    /// The status of a transaction in the block at `slot`, as Agave reports it: finalized once
    /// that block is, confirmed once it is closed.
    pub fn confirmation_status(&self, slot: Slot) -> RpcTransactionConfirmationStatus {
        if slot <= self.slot_for_commitment(&CommitmentConfig::finalized()) {
            RpcTransactionConfirmationStatus::Finalized
        } else if slot < self.get_latest_absolute_slot() {
            RpcTransactionConfirmationStatus::Confirmed
        } else {
            RpcTransactionConfirmationStatus::Processed
        }
    }

    /// Resolves `commitment` to a slot and refuses a `min_context_slot` above it, as Agave's
    /// `get_bank_with_config` does. The surfnet keeps one account state, so this read reflects
    /// every transaction up to this slot.
    pub fn read_slot(
        &self,
        commitment: Option<CommitmentConfig>,
        min_context_slot: Option<Slot>,
    ) -> jsonrpc_core::Result<ReadSlot> {
        let slot = self.slot_for_commitment(&commitment.unwrap_or_default());
        match min_context_slot {
            Some(min_context_slot) if slot < min_context_slot => {
                Err(RpcCustomError::MinContextSlotNotReached { context_slot: slot }.into())
            }
            _ => Ok(ReadSlot(slot)),
        }
    }

    /// Recent blockhashes from the chain tip back, newest first.
    fn blockhashes_from_tip(&self) -> Vec<Hash> {
        let tip = self.latest_blockhash();
        #[allow(deprecated)]
        let mut blockhashes: Vec<Hash> = self
            .inner
            .get_sysvar::<solana_sysvar::recent_blockhashes::RecentBlockhashes>()
            .iter()
            .map(|entry| entry.blockhash)
            .skip_while(|blockhash| *blockhash != tip)
            .collect();
        // `reconstruct_sysvars` seeds one blockhash past the tip, which the next block repeats.
        blockhashes.dedup();
        blockhashes
    }

    /// Blocks a blockhash must age before `commitment` can see it. The tip blockhash
    /// belongs to the last closed slot, one block behind the latest slot.
    fn min_blockhash_age(&self, commitment: &CommitmentConfig) -> usize {
        let lag = self.blocks_after(self.slot_for_commitment(commitment));
        lag.saturating_sub(1) as usize
    }

    /// Returns the newest blockhash visible at `commitment`, or `None` while the
    /// chain is too short to have one.
    pub fn blockhash_for_commitment(&self, commitment: &CommitmentConfig) -> Option<Hash> {
        self.blockhashes_from_tip()
            .get(self.min_blockhash_age(commitment))
            .copied()
    }

    /// The blockhash getLatestBlockhash reports at `commitment`, with its last valid block height.
    pub fn latest_blockhash_at(&self, commitment: &CommitmentConfig) -> (Hash, u64) {
        let blockhash = self
            .blockhash_for_commitment(commitment)
            .unwrap_or_else(|| self.latest_blockhash());
        let age = self.blockhash_age(&blockhash).unwrap_or(0);
        let minted_at_block_height = self.latest_epoch_info.block_height.saturating_sub(age);
        (
            blockhash,
            minted_at_block_height + MAX_RECENT_BLOCKHASHES_STANDARD as u64,
        )
    }

    /// Blocks minted since `blockhash`, or `None` if it is not a recent blockhash.
    pub fn blockhash_age(&self, blockhash: &Hash) -> Option<u64> {
        self.blockhashes_from_tip()
            .iter()
            .position(|recent| recent == blockhash)
            .map(|age| age as u64)
    }

    /// Returns `false` when `blockhash` is a recent blockhash too new for `commitment`.
    pub fn is_blockhash_visible_at(&self, blockhash: &Hash, commitment: &CommitmentConfig) -> bool {
        if self.skip_blockhash_check {
            return true;
        }
        let blockhashes = self.blockhashes_from_tip();
        let min_age = self.min_blockhash_age(commitment);
        match blockhashes.iter().position(|recent| recent == blockhash) {
            // Old enough, or minted while `blockhash_for_commitment` still fell back to the tip.
            Some(age) => age >= min_age || blockhashes.len() - age <= min_age,
            None => true,
        }
    }

    /// Computes the fee a message would be charged, base plus prioritization.
    ///
    /// Matches what execution debits: `TransactionConfiguration` supplies the prioritization fee
    /// (ComputeBudget instructions on legacy and V0, the message config on V1), `solana_fee` the
    /// signature fee.
    ///
    /// V0 lookup tables are left unresolved because every fee input is static: signature counts
    /// come from the header, and v0 sanitization rejects program ids loaded from a lookup table,
    /// so the ComputeBudget instructions are always reachable.
    ///
    /// # Arguments
    /// * `message` - The message to price.
    ///
    /// # Returns
    /// The fee in lamports, or an error if the message cannot be sanitized.
    pub fn estimate_fee_for_message(&self, message: &VersionedMessage) -> SurfpoolResult<u64> {
        let address_loader = match message {
            VersionedMessage::V0(_) => SimpleAddressLoader::Enabled(LoadedAddresses::default()),
            VersionedMessage::Legacy(_) | VersionedMessage::V1(_) => SimpleAddressLoader::Disabled,
        };

        let sanitized_versioned_message = SanitizedVersionedMessage::try_from(message.clone())
            .map_err(|e| SurfpoolError::invalid_params(format!("Invalid message: {e:?}")))?;
        let sanitized_message = SanitizedMessage::try_new(
            sanitized_versioned_message,
            address_loader,
            &HashSet::new(), // reserved keys only drive writability, which fees ignore
        )
        .map_err(|e| SurfpoolError::invalid_params(format!("Invalid message: {e:?}")))?;

        let configuration = TransactionConfiguration::try_from_sanitized_message(
            &sanitized_message,
            &self.feature_set,
        )?;

        Ok(calculate_fee(
            &sanitized_message,
            self.lamports_per_signature(),
            configuration.priority_fee_lamports,
            FeeFeatures {},
        ))
    }

    /// The cost units Agave records in `TransactionStatusMeta::cost_units`: the executed
    /// compute units plus the signature, write lock, instruction data and loaded account data
    /// costs the Agave cost model charges for the executed transaction.
    ///
    /// # Arguments
    /// * `transaction` - The transaction to price.
    /// * `compute_units_consumed` - Compute units the execution consumed.
    /// * `loaded_accounts_data_size` - Account data bytes the execution loaded.
    /// * `loaded_addresses` - Lookup table addresses resolved for the transaction, if any.
    ///
    /// # Returns
    /// The cost in compute units, or `None` if the transaction cannot be sanitized.
    pub fn calculate_cost_units(
        &self,
        transaction: &VersionedTransaction,
        compute_units_consumed: u64,
        loaded_accounts_data_size: u32,
        loaded_addresses: Option<&LoadedAddresses>,
    ) -> Option<u64> {
        let address_loader = match (&transaction.message, loaded_addresses) {
            (VersionedMessage::V0(_), Some(loaded)) => SimpleAddressLoader::Enabled(loaded.clone()),
            (VersionedMessage::V0(_), None) => {
                SimpleAddressLoader::Enabled(LoadedAddresses::default())
            }
            (VersionedMessage::Legacy(_) | VersionedMessage::V1(_), _) => {
                SimpleAddressLoader::Disabled
            }
        };
        let runtime_transaction = RuntimeTransaction::<SanitizedTransaction>::try_create(
            transaction.clone(),
            MessageHash::Compute,
            None,
            address_loader,
            &HashSet::new(),
        )
        .ok()?;

        Some(
            CostModel::calculate_cost_for_executed_transaction(
                &runtime_transaction,
                compute_units_consumed,
                loaded_accounts_data_size,
                &self.feature_set,
            )
            .sum(),
        )
    }

    /// The rate execution charges per signature. Not the RecentBlockhashes sysvar, whose fee
    /// calculator LiteSVM leaves zeroed.
    fn lamports_per_signature(&self) -> u64 {
        self.inner.svm.get_fee_structure().lamports_per_signature
    }

    /// Validates a transaction's lifetime as Agave's `check_transactions` does: a recent blockhash,
    /// or else a durable nonce.
    ///
    /// # Arguments
    /// * `tx` - The transaction to validate.
    ///
    /// # Returns
    /// `true` if the transaction blockhash is valid, `false` otherwise.
    pub fn validate_transaction_blockhash(&self, tx: &VersionedTransaction) -> bool {
        self.skip_blockhash_check
            || self.check_blockhash_is_recent(tx.message.recent_blockhash())
            || self.check_durable_nonce(&tx.message)
    }

    /// Agave's strict `check_nonce_account`: the nonce account is a system-owned, current-version
    /// nonce holding the message's blockhash, and its authority signed the advance instruction.
    ///
    /// V0 lookup tables are left unresolved, so a nonce account loaded from one is not found.
    fn check_durable_nonce(&self, message: &VersionedMessage) -> bool {
        let Some(message) = SanitizedVersionedMessage::try_from(message.clone())
            .ok()
            .and_then(|message| {
                SanitizedMessage::try_new(
                    message,
                    SimpleAddressLoader::Enabled(LoadedAddresses::default()),
                    &agave_reserved_account_keys::ReservedAccountKeys::new_all_activated().active,
                )
                .ok()
            })
        else {
            return false;
        };
        message
            .get_durable_nonce()
            .and_then(|address| self.get_account(address).ok().flatten())
            .filter(|account| account.data.len() == solana_nonce::state::State::size())
            .and_then(|account| {
                solana_nonce_account::verify_nonce_account(
                    &account.into(),
                    message.recent_blockhash(),
                )
            })
            .is_some_and(|nonce| {
                message
                    .get_ix_signers(solana_nonce::NONCED_TX_MARKER_IX_INDEX as usize)
                    .any(|signer| signer == &nonce.authority)
            })
    }

    /// Verifies the signature of a transaction and validates that it hasn't already been processed.
    /// ### Note
    /// LiteSVM also can do this for our transactions, but we disable it.
    /// If sigverify is enabled at the LiteSVM level, the transaction simulations are always verified as well.
    /// So, if the user is trying to skip signature verification for a simulation, we'd need to unset and set this value,
    /// requiring a mutable reference to the SVM, which we don't have/want in the simulation path.
    /// Additionally, having this function internally lets us do this check before we start fetching accounts from mainnet.
    pub fn sigverify(&self, tx: &VersionedTransaction) -> Result<(), FailedTransactionMetadata> {
        if tx.verify_with_results().iter().any(|valid| !*valid) {
            return Err(FailedTransactionMetadata {
                err: TransactionError::SignatureFailure,
                meta: TransactionMetadata::default(),
            });
        }

        if self.processed_slot(tx).is_some() {
            return Err(FailedTransactionMetadata {
                err: TransactionError::AlreadyProcessed,
                meta: TransactionMetadata::default(),
            });
        }
        Ok(())
    }

    /// The slot that processed `tx`. Agave's status cache keys by message hash, so a stored
    /// transaction under the same signature counts only if its message is the same.
    pub(crate) fn processed_slot(&self, tx: &VersionedTransaction) -> Option<Slot> {
        match self.transactions.get(&tx.signatures[0].to_string()) {
            Ok(Some(SurfnetTransactionStatus::Processed(processed)))
                if processed.0.transaction.message.hash() == tx.message.hash() =>
            {
                Some(processed.0.slot)
            }
            _ => None,
        }
    }

    /// Sets an account in the local SVM state and notifies listeners.
    ///
    /// # Arguments
    /// * `pubkey` - The public key of the account.
    /// * `account` - The [Account] to insert.
    ///
    /// # Returns
    /// `Ok(())` on success, or an error if the operation fails.
    ///
    /// This is a cheatcode's write: it rewrites the account at every slot a read can still ask
    /// for, so every commitment sees it at once. Transactions and airdrops keep the version they
    /// replace instead, see [`Self::save_version`].
    pub fn set_account(&mut self, pubkey: &Pubkey, account: Account) -> SurfpoolResult<()> {
        self.set_account_inner(pubkey, account, true)?;
        self.account_versions.take(&pubkey.to_string())?;
        Ok(())
    }

    /// Inserts an upstream account into the fork without publishing a local account update.
    fn set_account_silently(&mut self, pubkey: &Pubkey, account: Account) -> SurfpoolResult<()> {
        self.set_account_inner(pubkey, account, false)
    }

    fn set_account_inner(
        &mut self,
        pubkey: &Pubkey,
        account: Account,
        notify_subscribers: bool,
    ) -> SurfpoolResult<()> {
        let before = self.get_account(pubkey)?;
        self.inner
            .set_account(*pubkey, account.clone())
            .map_err(|e| SurfpoolError::set_account(*pubkey, e))?;

        self.account_update_slots
            .insert(*pubkey, self.get_latest_absolute_slot());

        // Update the account registries and indexes
        self.update_account_registries(pubkey, before.as_ref(), &account)?;

        if notify_subscribers {
            // Notify account subscribers
            self.notify_account_subscribers(pubkey, &account);

            // Notify program subscribers
            self.notify_program_subscribers(pubkey, &account);

            let _ = self.simnet_events_tx.account_update(*pubkey);
        }
        Ok(())
    }

    /// Saves `before`, the version of `pubkey` a local write at `slot` replaces, for the reads at
    /// older slots, unless an earlier write at `slot` saved one already.
    pub(crate) fn save_version(
        &mut self,
        pubkey: Pubkey,
        slot: Slot,
        before: Option<&Account>,
    ) -> SurfpoolResult<()> {
        self.account_versions
            .modify(pubkey.to_string(), &mut |versions| {
                let versions = versions.get_or_insert_default();
                let first_in_slot = versions.last().is_none_or(|(written, _)| *written < slot);
                if first_in_slot {
                    versions.push((slot, before.cloned()));
                }
                first_in_slot
            })
            .map_err(Into::into)
    }

    /// Returns whether this surfnet holds `pubkey` as of `slot`: it holds the account live, or
    /// a local write since `slot` saved the state it had then, even a state where it didn't
    /// exist. An account it doesn't hold is one it never stored, which only the datasource can
    /// answer for.
    pub fn holds_account_at(&self, pubkey: &Pubkey, slot: Slot) -> SurfpoolResult<bool> {
        Ok(self.saved_version(pubkey, slot)?.is_some() || self.get_account(pubkey)?.is_some())
    }

    /// Returns the state of `pubkey` as of `slot` when a local write has changed it since, or
    /// `None` when the live account is still that state, as it always is for a read at the tip.
    ///
    /// The state as of `slot` is the one saved by the first write after `slot`, since nothing
    /// changed the account between `slot` and that write. An inner `None` means the account
    /// didn't exist at `slot`.
    fn saved_version(
        &self,
        pubkey: &Pubkey,
        slot: Slot,
    ) -> SurfpoolResult<Option<Option<Account>>> {
        if slot >= self.get_latest_absolute_slot() {
            return Ok(None);
        }
        let Some(versions) = self.account_versions.get(&pubkey.to_string())? else {
            return Ok(None);
        };
        Ok(versions
            .into_iter()
            .find(|(written, _)| *written > slot)
            .map(|(_, before)| before))
    }

    /// The account `fetched` names, as a read at `slot` returns it. `fetched` was read under an
    /// earlier guard and may predate a write since, so the local state wins; it only stands in
    /// for an account the surfnet doesn't store.
    pub fn account_at(
        &self,
        slot: Slot,
        fetched: GetAccountResult,
    ) -> SurfpoolResult<GetAccountResult> {
        let pubkey = match &fetched {
            GetAccountResult::None(pubkey) | GetAccountResult::FoundAccount(pubkey, ..) => *pubkey,
            GetAccountResult::FoundCoupledAccount((pubkey, _), ..) => *pubkey,
        };
        Ok(match self.saved_version(&pubkey, slot)? {
            None => match self.get_account(&pubkey) {
                Ok(Some(live)) => GetAccountResult::FoundAccount(pubkey, live, AccountSource::Svm),
                _ => fetched,
            },
            Some(None) => GetAccountResult::None(pubkey),
            Some(Some(account)) => {
                GetAccountResult::FoundAccount(pubkey, account, AccountSource::Svm)
            }
        })
    }

    /// Turns `items`, the results of a scan over the live accounts, into the results the same
    /// scan returns at `slot`.
    ///
    /// The live scan is wrong for every account a local write changed after `slot`: it may
    /// list an account that didn't match the scan at `slot`, list it with newer data, or miss
    /// one that matched then but not now. So each such account is removed from `items`, then
    /// its state as of `slot` is passed to `map_historical_account`, which returns the scan's
    /// entry for it, or `None` if it doesn't belong in the scan. Accounts that didn't exist at
    /// `slot` are left out. Nothing changes for a read at the tip.
    pub fn restore_accounts_at_slot<T>(
        &self,
        slot: Slot,
        items: &mut Vec<(Pubkey, T)>,
        map_historical_account: impl Fn(&Account) -> Option<T>,
    ) -> SurfpoolResult<()> {
        if slot >= self.get_latest_absolute_slot() {
            return Ok(());
        }
        let rewritten: HashMap<Pubkey, Option<Account>> = self
            .account_versions
            .into_iter()?
            .filter_map(|(pubkey, versions)| {
                let (_, before) = versions.into_iter().find(|(written, _)| *written > slot)?;
                Some((Pubkey::from_str(&pubkey).ok()?, before))
            })
            .collect();
        if rewritten.is_empty() {
            return Ok(());
        }
        items.retain(|(pubkey, _)| !rewritten.contains_key(pubkey));
        items.extend(
            rewritten
                .into_iter()
                .filter_map(|(pubkey, account)| Some((pubkey, map_historical_account(&account?)?))),
        );
        Ok(())
    }

    /// The Clock of the block at `slot`.
    pub fn clock_at(&self, slot: Slot) -> SurfpoolResult<Clock> {
        Ok(self
            .saved_version(&solana_sdk_ids::sysvar::clock::ID, slot)?
            .flatten()
            .and_then(|clock| clock.deserialize_data().ok())
            .unwrap_or_else(|| self.inner.get_sysvar()))
    }

    /// Moves the Clock to `clock`, keeping the one it replaces for the reads at older slots.
    fn set_clock(&mut self, clock: &Clock) -> SurfpoolResult<()> {
        let before = self
            .inner
            .get_account_no_db(&solana_sdk_ids::sysvar::clock::ID);
        self.save_version(
            solana_sdk_ids::sysvar::clock::ID,
            self.get_latest_absolute_slot(),
            before.as_ref(),
        )?;
        self.inner.set_sysvar(clock);
        Ok(())
    }

    /// Applies an account mutation forged by a scenario and publishes it to subscribers.
    /// Upstream account hydration deliberately uses a different path and remains silent.
    pub(crate) fn set_scenario_override_account(
        &mut self,
        pubkey: &Pubkey,
        account: Account,
        slot: Slot,
    ) -> SurfpoolResult<()> {
        if self.get_account(pubkey)?.as_ref() == Some(&account) {
            return Ok(());
        }

        // A scenario forges the account as a block would, so reads at older slots keep the
        // version it replaces. It writes the live state, so at the tip whatever slot it targets.
        let before = self.get_account(pubkey)?;
        self.set_account_inner(pubkey, account.clone(), true)?;
        self.save_version(*pubkey, self.get_latest_absolute_slot(), before.as_ref())?;
        self.account_update_slots.insert(*pubkey, slot);

        let write_version = self.increment_write_version();
        let _ = self.geyser_events_tx.send(GeyserEvent::UpdateAccount(
            GeyserAccountUpdate::block_update(*pubkey, account, slot, write_version),
        ));
        Ok(())
    }

    /// `before` is the account as it was before this update: the inner SVM already holds the new
    /// state, so it can no longer be read back from there.
    pub fn update_account_registries(
        &mut self,
        pubkey: &Pubkey,
        before: Option<&Account>,
        account: &Account,
    ) -> SurfpoolResult<()> {
        let is_deleted_account = account == &Account::default();

        // Mirror the SVM state into the backing database. The inner SVM is
        // already up to date by the time this function runs; the database is
        // the side-effect target.
        if is_deleted_account {
            self.inner.delete_account_in_db(pubkey)?;
        } else {
            self.inner
                .set_account_in_db(*pubkey, account.clone().into())?;
        }

        // Drop the owner/mint/delegate entries of the prior version of the
        // account; otherwise a closed account, or the old owner's bucket after
        // a change of owner, would keep pointing at `pubkey`.
        if let Some(before) = before {
            self.remove_from_indexes(pubkey, before)?;
        }

        if is_deleted_account {
            // Record the account as offline so the surfnet does not re-fetch
            // it from the upstream RPC.
            self.offline_accounts.store(
                pubkey.to_string(),
                OfflineAccountConfig {
                    include_owned_accounts: false,
                },
            )?;
            return Ok(());
        }

        let pubkey_str = pubkey.to_string();
        add_pubkey_to_index(
            &mut self.accounts_by_owner,
            account.owner.to_string(),
            &pubkey_str,
        )?;

        if is_supported_token_program(&account.owner) {
            self.index_token_account_variant(pubkey, &pubkey_str, account)?;
            self.index_mint_account_variant(pubkey, account)?;
            self.index_token_2022_mint_extensions(pubkey, account)?;
        }
        Ok(())
    }

    /// If `account.data` decodes as a token account, add it to the
    /// owner/mint/delegate indexes and cache the unpacked `TokenAccount`.
    /// A decode failure is treated as "not a token account" (not an error);
    /// the enclosing call only dispatches here when the owner program is
    /// already known to be a supported token program.
    fn index_token_account_variant(
        &mut self,
        pubkey: &Pubkey,
        pubkey_str: &str,
        account: &Account,
    ) -> SurfpoolResult<()> {
        let Ok(token_account) = TokenAccount::unpack(&account.data) else {
            return Ok(());
        };
        add_pubkey_to_index(
            &mut self.token_accounts_by_owner,
            token_account.owner().to_string(),
            pubkey_str,
        )?;
        add_pubkey_to_index(
            &mut self.token_accounts_by_mint,
            token_account.mint().to_string(),
            pubkey_str,
        )?;
        if let COption::Some(delegate) = token_account.delegate() {
            add_pubkey_to_index(
                &mut self.token_accounts_by_delegate,
                delegate.to_string(),
                pubkey_str,
            )?;
        }
        self.token_accounts
            .store(pubkey.to_string(), token_account)?;
        Ok(())
    }

    /// If `account.data` decodes as a mint, cache the unpacked `MintAccount`.
    fn index_mint_account_variant(
        &mut self,
        pubkey: &Pubkey,
        account: &Account,
    ) -> SurfpoolResult<()> {
        let Ok(mint_account) = MintAccount::unpack(&account.data) else {
            return Ok(());
        };
        self.token_mints.store(pubkey.to_string(), mint_account)?;
        Ok(())
    }

    /// If `account.data` decodes as a mint, cache its decimals and
    /// UI-amount extension configs (`InterestBearingConfig`,
    /// `ScaledUiAmountConfig`) in `account_associated_data` so the RPC layer
    /// can serve UI amounts without re-parsing the mint on every request.
    /// Readers go through [`Self::mint_additional_data`], which evaluates the
    /// configs at the current clock.
    fn index_token_2022_mint_extensions(
        &mut self,
        pubkey: &Pubkey,
        account: &Account,
    ) -> SurfpoolResult<()> {
        let Some(data) = spl_token_additional_data(
            &account.data,
            self.inner.get_sysvar::<Clock>().unix_timestamp,
        ) else {
            return Ok(());
        };
        let additional_data: SerializableAccountAdditionalData = AccountAdditionalDataV3 {
            spl_token_additional_data: Some(data),
        }
        .into();
        self.account_associated_data
            .store(pubkey.to_string(), additional_data)?;
        Ok(())
    }

    fn remove_from_indexes(
        &mut self,
        pubkey: &Pubkey,
        old_account: &Account,
    ) -> SurfpoolResult<()> {
        let pubkey_str = pubkey.to_string();
        remove_pubkey_from_index(
            &mut self.accounts_by_owner,
            &old_account.owner.to_string(),
            &pubkey_str,
        )?;

        if is_supported_token_program(&old_account.owner)
            && let Some(old_token_account) = self.token_accounts.take(&pubkey_str)?
        {
            remove_pubkey_from_index(
                &mut self.token_accounts_by_owner,
                &old_token_account.owner().to_string(),
                &pubkey_str,
            )?;
            remove_pubkey_from_index(
                &mut self.token_accounts_by_mint,
                &old_token_account.mint().to_string(),
                &pubkey_str,
            )?;
            if let COption::Some(delegate) = old_token_account.delegate() {
                remove_pubkey_from_index(
                    &mut self.token_accounts_by_delegate,
                    &delegate.to_string(),
                    &pubkey_str,
                )?;
            }
        }
        Ok(())
    }

    pub fn reset_network(
        &mut self,
        epoch_info: EpochInfo,
        epoch_schedule: EpochSchedule,
    ) -> SurfpoolResult<()> {
        // A fresh LiteSVM starts LastRestartSlot at 0; keep the one loaded from the datasource.
        let last_restart_slot = self
            .inner
            .get_sysvar::<solana_sysvar::last_restart_slot::LastRestartSlot>();
        self.inner.reset(self.feature_set.clone())?;
        self.inner.set_sysvar(&last_restart_slot);

        let native_mint_account = self
            .inner
            .get_account(&spl_token_interface::native_mint::ID)?
            .unwrap();

        let native_mint_associated_data = AccountAdditionalDataV3 {
            spl_token_additional_data: spl_token_additional_data(
                &native_mint_account.data,
                self.inner.get_sysvar::<Clock>().unix_timestamp,
            ),
        };

        let parsed_mint_account = MintAccount::unpack(&native_mint_account.data).unwrap();

        self.blocks.clear()?;
        self.transactions.clear()?;
        self.transactions_queued_for_confirmation.clear();
        self.transactions_queued_for_finalization.clear();
        self.perf_samples.clear();
        self.transactions_processed = 0;
        self.profile_tag_map.clear()?;
        self.simulated_transaction_profiles.clear()?;
        self.executed_transaction_profiles.clear()?;
        self.accounts_by_owner.clear()?;
        self.accounts_by_owner.store(
            native_mint_account.owner.to_string(),
            vec![spl_token_interface::native_mint::ID.to_string()],
        )?;
        self.account_associated_data.clear()?;
        self.account_associated_data.store(
            spl_token_interface::native_mint::ID.to_string(),
            native_mint_associated_data.into(),
        )?;
        self.token_accounts.clear()?;
        self.token_mints.clear()?;
        self.token_mints.store(
            spl_token_interface::native_mint::ID.to_string(),
            parsed_mint_account,
        )?;
        self.token_accounts_by_owner.clear()?;
        self.token_accounts_by_delegate.clear()?;
        self.token_accounts_by_mint.clear()?;
        self.non_circulating_accounts.clear();
        self.registered_idls.clear()?;
        self.register_builtin_template_idls();
        self.runbook_executions.clear();
        self.streamed_accounts.clear()?;
        self.scheduled_overrides.clear()?;
        self.keep_alive_bindings.clear();
        self.scenario_scripts.clear();
        self.account_versions.clear()?;

        let current_time = chrono::Utc::now().timestamp_millis() as u64;
        self.updated_at = current_time;
        self.genesis_updated_at = current_time;
        self.latest_epoch_info = epoch_info.clone();
        self.inner.set_sysvar(&epoch_schedule);
        // As in `initialize`: the local chain opens the slot after the remote's block.
        self.genesis_slot = epoch_info.absolute_slot + 1;
        self.set_latest_absolute_slot(self.genesis_slot);
        self.chain_tip = synthetic_chain_tip_at_index(epoch_info.block_height.max(1));
        self.landings.clear();
        self.landings_db.clear()?;
        self.restarts.clear();
        self.restarts_db.clear()?;
        // Rebuild sysvars so getLatestBlockhash / sendTransaction stay aligned after reset.
        self.reconstruct_sysvars();
        // Reset checkpoint state to avoid recovering stale chain tips after a reset.
        self.slot_checkpoint.clear()?;
        self.last_checkpoint_slot = self.genesis_slot;
        self.store_genesis_anchor()?;
        self.recent_blockhashes.clear();
        self.announce_open_slot();

        Ok(())
    }

    pub fn reset_account(
        &mut self,
        pubkey: &Pubkey,
        include_owned_accounts: bool,
    ) -> SurfpoolResult<()> {
        let Some(account) = self.get_account(pubkey)? else {
            return Ok(());
        };

        if account.executable {
            // Handle upgradeable program - also reset the program data account
            if account.owner == solana_sdk_ids::bpf_loader_upgradeable::id() {
                let program_data_pubkey =
                    solana_loader_v3_interface::get_program_data_address(pubkey);

                // Reset the program data account first
                self.purge_account_from_cache(&account, &program_data_pubkey)?;
            }
        }
        if include_owned_accounts {
            let owned_accounts = self.get_account_owned_by(pubkey)?;
            for (owned_pubkey, _) in owned_accounts {
                // Avoid infinite recursion by not cascading further
                self.purge_account_from_cache(&account, &owned_pubkey)?;
            }
        }
        // Reset the account itself
        self.purge_account_from_cache(&account, pubkey)?;
        Ok(())
    }

    fn purge_account_from_cache(
        &mut self,
        account: &Account,
        pubkey: &Pubkey,
    ) -> SurfpoolResult<()> {
        self.remove_from_indexes(pubkey, account)?;

        self.inner.delete_account(pubkey)?;
        // Like a cheatcode write: no read may bring the purged account back.
        self.account_versions.take(&pubkey.to_string())?;

        Ok(())
    }

    /// Restores account state from a snapshot file.
    ///
    /// The snapshot should be a JSON file containing a map of pubkey strings to AccountSnapshot objects,
    /// as generated by the `surfnet_exportSnapshot` RPC method.
    ///
    /// # Arguments
    /// * `snapshot_path` - Path to the snapshot JSON file
    ///
    /// # Returns
    /// The number of accounts restored, or an error if the operation fails.
    pub fn restore_from_snapshot(&mut self, snapshot_path: &str) -> SurfpoolResult<usize> {
        use std::{collections::HashMap, fs, str::FromStr};

        use surfpool_types::AccountSnapshot;

        let content = fs::read_to_string(snapshot_path).map_err(|e| {
            SurfpoolError::internal(format!(
                "Failed to read snapshot file '{}': {}",
                snapshot_path, e
            ))
        })?;

        let snapshot: HashMap<String, AccountSnapshot> =
            serde_json::from_str(&content).map_err(|e| {
                SurfpoolError::internal(format!(
                    "Failed to parse snapshot file '{}': {}",
                    snapshot_path, e
                ))
            })?;

        let mut restored_count = 0;
        let mut errors: Vec<String> = Vec::new();

        for (pubkey_str, account_snapshot) in snapshot.iter() {
            let pubkey = match Pubkey::from_str(pubkey_str) {
                Ok(pk) => pk,
                Err(e) => {
                    errors.push(format!("Invalid pubkey '{}': {}", pubkey_str, e));
                    continue;
                }
            };

            let account = match account_snapshot.to_account() {
                Ok(acc) => acc,
                Err(e) => {
                    errors.push(format!("Failed to convert account '{}': {}", pubkey_str, e));
                    continue;
                }
            };

            if let Err(e) = self.set_account(&pubkey, account) {
                errors.push(format!("Failed to set account '{}': {}", pubkey_str, e));
                continue;
            }

            restored_count += 1;
        }

        // Log any errors that occurred
        if !errors.is_empty() {
            self.simnet_events_tx.warn(format!(
                "Snapshot restore completed with {} errors: {}",
                errors.len(),
                errors.join("; ")
            ));
        }

        self.simnet_events_tx.info(format!(
            "Restored {} accounts from snapshot",
            restored_count
        ));

        Ok(restored_count)
    }

    /// Sends a transaction to the system for execution.
    ///
    /// This function attempts to send a transaction to the blockchain. It first increments the `transactions_processed` counter.
    /// Then it sends the transaction to the system and updates its status. If the transaction is successfully processed, it is
    /// cached locally, and a "transaction processed" event is sent. If the transaction fails, the error is recorded and an event
    /// is sent indicating the failure.
    ///
    /// # Arguments
    /// * `tx` - The transaction to send.
    /// * `cu_analysis_enabled` - Whether compute unit analysis is enabled.
    ///
    /// # Returns
    /// `Ok(res)` if processed successfully, or `Err(tx_failure)` if failed.
    #[allow(clippy::result_large_err)]
    pub fn send_transaction(
        &mut self,
        tx: VersionedTransaction,
        cu_analysis_enabled: bool,
        sigverify: bool,
    ) -> TransactionResult {
        if sigverify {
            self.sigverify(&tx)?;
        }

        if cu_analysis_enabled {
            let estimation_result = self.estimate_compute_units(&tx);
            self.simnet_events_tx.info(format!(
                "CU Estimation for tx: {} | Consumed: {} | Success: {} | Logs: {:?} | Error: {:?}",
                tx.signatures
                    .first()
                    .map_or_else(|| "N/A".to_string(), |s| s.to_string()),
                estimation_result.compute_units_consumed,
                estimation_result.success,
                estimation_result.log_messages,
                estimation_result.error_message
            ));
        }
        self.transactions_processed += 1;

        if !self.validate_transaction_blockhash(&tx) {
            let meta = TransactionMetadata::default();
            let err = solana_transaction_error::TransactionError::BlockhashNotFound;

            let transaction_meta = convert_transaction_metadata_from_canonical(&meta);

            self.simnet_events_tx
                .transaction_processed(transaction_meta, Some(err.clone()));
            return Err(FailedTransactionMetadata { err, meta });
        }

        match self.inner.send_transaction(tx.clone()) {
            Ok(res) => Ok(res),
            Err(tx_failure) => {
                let transaction_meta =
                    convert_transaction_metadata_from_canonical(&tx_failure.meta);

                self.simnet_events_tx
                    .transaction_processed(transaction_meta, Some(tx_failure.err.clone()));
                Err(tx_failure)
            }
        }
    }

    /// Estimates the compute units that a transaction will consume by simulating it.
    ///
    /// Does not commit any state changes to the SVM.
    ///
    /// # Arguments
    /// * `transaction` - The transaction to simulate.
    ///
    /// # Returns
    /// A `ComputeUnitsEstimationResult` with simulation details.
    pub fn estimate_compute_units(
        &self,
        transaction: &VersionedTransaction,
    ) -> ComputeUnitsEstimationResult {
        if !self.validate_transaction_blockhash(transaction) {
            return ComputeUnitsEstimationResult {
                success: false,
                compute_units_consumed: 0,
                log_messages: None,
                error_message: Some(
                    solana_transaction_error::TransactionError::BlockhashNotFound.to_string(),
                ),
            };
        }

        match self.inner.simulate_transaction(transaction.clone()) {
            Ok(sim_info) => ComputeUnitsEstimationResult {
                success: true,
                compute_units_consumed: sim_info.meta.compute_units_consumed,
                log_messages: Some(sim_info.meta.logs),
                error_message: None,
            },
            Err(failed_meta) => ComputeUnitsEstimationResult {
                success: false,
                compute_units_consumed: failed_meta.meta.compute_units_consumed,
                log_messages: Some(failed_meta.meta.logs),
                error_message: Some(failed_meta.err.to_string()),
            },
        }
    }

    /// Simulates a transaction and returns detailed simulation info or failure metadata.
    ///
    /// # Arguments
    /// * `tx` - The transaction to simulate.
    ///
    /// # Returns
    /// `Ok(SimulatedTransactionInfo)` if successful, or `Err(FailedTransactionMetadata)` if failed.
    #[allow(clippy::result_large_err)]
    pub fn simulate_transaction(
        &self,
        tx: VersionedTransaction,
        sigverify: bool,
    ) -> Result<SimulatedTransactionInfo, FailedTransactionMetadata> {
        if sigverify {
            self.sigverify(&tx)?;
        }

        if !self.validate_transaction_blockhash(&tx) {
            let meta = TransactionMetadata::default();
            let err = TransactionError::BlockhashNotFound;

            return Err(FailedTransactionMetadata { err, meta });
        }
        self.inner.simulate_transaction(tx)
    }

    /// Confirms transactions queued for confirmation, updates epoch/slot, and sends events.
    ///
    /// # Returns
    /// `Ok((Vec<Signature>, u64))` with confirmed signatures and the number
    /// of transactions whose execution returned an error, or
    /// `Err(SurfpoolError)` on error. The failure count powers the `stats`
    /// field of `SlotUpdate::Frozen` notifications emitted to
    /// `slotsUpdatesSubscribe` clients.
    fn confirm_transactions(&mut self) -> Result<(Vec<Signature>, u64), SurfpoolError> {
        let mut confirmed_transactions = vec![];
        let mut num_failed: u64 = 0;
        let current_slot = self.latest_epoch_info.absolute_slot;

        while let Some((tx, status_tx, error)) =
            self.transactions_queued_for_confirmation.pop_front()
        {
            if error.is_some() {
                num_failed = num_failed.saturating_add(1);
            }
            let _ = status_tx.try_send(TransactionStatusEvent::Success(
                TransactionConfirmationStatus::Confirmed,
            ));
            let signature = tx.signatures[0];
            self.transactions_queued_for_finalization.push_back((
                current_slot,
                tx,
                status_tx,
                error.clone(),
            ));

            self.notify_signature_subscribers(
                SignatureSubscriptionType::confirmed(),
                &signature,
                current_slot,
                error,
            );

            let Some(SurfnetTransactionStatus::Processed(tx_data)) =
                self.transactions.get(&signature.to_string()).ok().flatten()
            else {
                continue;
            };
            let (tx_with_status_meta, mutated_account_keys) = tx_data.as_ref();

            for pubkey in mutated_account_keys {
                self.account_update_slots.insert(*pubkey, current_slot);
            }

            self.notify_logs_subscribers(
                &signature,
                None,
                tx_with_status_meta
                    .meta
                    .log_messages
                    .clone()
                    .unwrap_or(vec![]),
                CommitmentLevel::Confirmed,
            );
            confirmed_transactions.push(signature);
        }

        Ok((confirmed_transactions, num_failed))
    }

    /// Finalizes transactions queued for finalization, sending finalized events as needed.
    ///
    /// # Returns
    /// `Ok(())` on success, or `Err(SurfpoolError)` on error.
    fn finalize_transactions(&mut self) -> Result<(), SurfpoolError> {
        let finalized = self.slot_for_commitment(&CommitmentConfig::finalized());
        let mut requeue = VecDeque::new();
        while let Some((slot, tx, status_tx, error)) =
            self.transactions_queued_for_finalization.pop_front()
        {
            if slot <= finalized {
                let _ = status_tx.try_send(TransactionStatusEvent::Success(
                    TransactionConfirmationStatus::Finalized,
                ));
                let signature = &tx.signatures[0];
                self.notify_signature_subscribers(
                    SignatureSubscriptionType::finalized(),
                    signature,
                    self.latest_epoch_info.absolute_slot,
                    error,
                );
                let Some(SurfnetTransactionStatus::Processed(tx_data)) =
                    self.transactions.get(&signature.to_string()).ok().flatten()
                else {
                    continue;
                };
                let (tx_with_status_meta, _) = tx_data.as_ref();
                let logs = tx_with_status_meta
                    .meta
                    .log_messages
                    .clone()
                    .unwrap_or(vec![]);
                self.notify_logs_subscribers(signature, None, logs, CommitmentLevel::Finalized);
            } else {
                requeue.push_back((slot, tx, status_tx, error));
            }
        }
        // Requeue any transactions that are not yet finalized
        self.transactions_queued_for_finalization
            .append(&mut requeue);

        Ok(())
    }

    /// Materializes an account lookup result into the SVM according to its
    /// source policy. This is the sole insertion path for `GetAccountResult`;
    /// callers must state whether the result is authoritative or cache-only.
    pub(crate) fn apply_account_update(
        &mut self,
        account_update: GetAccountResult,
        policy: AccountUpdatePolicy,
    ) -> SurfpoolResult<()> {
        self.apply_account_update_with_mode(account_update, policy, HydrationMode::BestEffort)
    }

    /// Snapshot hydration must surface installation failures and never synthesize ProgramData.
    pub(crate) fn hydrate_snapshot_strict(
        &mut self,
        account_update: GetAccountResult,
    ) -> SurfpoolResult<()> {
        self.apply_account_update_with_mode(
            account_update,
            AccountUpdatePolicy::HydrateIfAbsent,
            HydrationMode::StrictSnapshot,
        )
    }

    fn apply_account_update_with_mode(
        &mut self,
        account_update: GetAccountResult,
        policy: AccountUpdatePolicy,
        mode: HydrationMode,
    ) -> SurfpoolResult<()> {
        let account_update = self.account_update_for_policy(account_update, policy)?;

        match account_update {
            GetAccountResult::None(_) => {}
            GetAccountResult::FoundAccount(pubkey, account, source) => {
                if source != AccountSource::Svm {
                    if mode == HydrationMode::BestEffort {
                        self.apply_synthetic_programdata(&account)?;
                    }
                    self.apply_account_component(pubkey, account, policy, mode)?;
                }
            }
            GetAccountResult::FoundCoupledAccount(
                (pubkey, account),
                CoupledAccount::ProgramData(_, None),
                _,
            ) => {
                if mode == HydrationMode::BestEffort {
                    self.apply_synthetic_programdata(&account)?;
                }
                self.apply_account_component(pubkey, account, policy, mode)?;
            }
            GetAccountResult::FoundCoupledAccount(
                (pubkey, account),
                CoupledAccount::ProgramData(coupled_pubkey, Some(coupled_account)),
                _,
            ) => {
                self.apply_account_component(coupled_pubkey, coupled_account, policy, mode)?;
                self.apply_account_component(pubkey, account, policy, mode)?;
            }
            GetAccountResult::FoundCoupledAccount(
                (pubkey, account),
                CoupledAccount::Mint(coupled_pubkey, Some(coupled_account)),
                _,
            ) => {
                self.apply_account_component(coupled_pubkey, coupled_account, policy, mode)?;
                self.apply_account_component(pubkey, account, policy, mode)?;
            }
            GetAccountResult::FoundCoupledAccount(
                (pubkey, account),
                CoupledAccount::Mint(_, None),
                _,
            ) => {
                self.apply_account_component(pubkey, account, policy, mode)?;
            }
        }

        Ok(())
    }

    fn account_update_for_policy(
        &self,
        account_update: GetAccountResult,
        policy: AccountUpdatePolicy,
    ) -> SurfpoolResult<GetAccountResult> {
        if policy != AccountUpdatePolicy::HydrateIfAbsent {
            return Ok(account_update);
        }

        let pubkey = match &account_update {
            GetAccountResult::None(pubkey) | GetAccountResult::FoundAccount(pubkey, ..) => *pubkey,
            GetAccountResult::FoundCoupledAccount((pubkey, _), _, _) => *pubkey,
        };
        let local = self.inner.get_account_result(&pubkey)?;

        // A database result includes its own associated programdata or mint
        // account. Prefer that complete local representation to a stale
        // fetched result. Conversely, a live primary makes the entire fetched
        // result stale: do not install its coupled mint or programdata before
        // skipping the primary, or the live account could observe mismatched
        // dependency state.
        if local
            .source()
            .and_then(AccountUpdatePolicy::for_source)
            .is_some()
        {
            Ok(local)
        } else if local.is_none() {
            Ok(account_update)
        } else {
            Ok(GetAccountResult::None(pubkey))
        }
    }

    fn apply_account_component(
        &mut self,
        pubkey: Pubkey,
        account: Account,
        policy: AccountUpdatePolicy,
        mode: HydrationMode,
    ) -> SurfpoolResult<()> {
        let account = if policy == AccountUpdatePolicy::HydrateIfAbsent {
            match self.inner.get_account_result(&pubkey)? {
                GetAccountResult::None(_) => account,
                local
                    if local
                        .source()
                        .and_then(AccountUpdatePolicy::for_source)
                        .is_some() =>
                {
                    local.map_account()?
                }
                _ => return Ok(()),
            }
        } else {
            account
        };

        // Preserve the established behavior for fetched data: an account that
        // LiteSVM rejects (such as an incomplete program upload) is still
        // returned to the caller, with the insertion failure emitted as an
        // event for observability. Hydrating an account the datasource already had is not a
        // write, so reads at older slots see it too.
        let written = match policy {
            AccountUpdatePolicy::Authoritative => self.set_account(&pubkey, account),
            AccountUpdatePolicy::HydrateIfAbsent => self.set_account_inner(&pubkey, account, true),
        };
        if let Err(error) = written {
            if mode == HydrationMode::StrictSnapshot {
                return Err(error);
            }
            let _ = self.simnet_events_tx.error(error.to_string());
        }
        Ok(())
    }

    fn apply_synthetic_programdata(&mut self, program_account: &Account) -> SurfpoolResult<()> {
        if !program_account.executable
            || program_account.owner != solana_sdk_ids::bpf_loader_upgradeable::id()
        {
            return Ok(());
        }
        let Ok(UpgradeableLoaderState::Program {
            programdata_address,
        }) = bincode::deserialize::<UpgradeableLoaderState>(&program_account.data)
        else {
            return Ok(());
        };

        let programdata_state = UpgradeableLoaderState::ProgramData {
            upgrade_authority_address: Some(system_program::id()),
            slot: self.get_latest_absolute_slot(),
        };
        let mut data = bincode::serialize(&programdata_state).unwrap();
        data.extend_from_slice(crate::surfnet::noop_program::NOOP_PROGRAM_ELF);
        let lamports = self.inner.minimum_balance_for_rent_exemption(data.len());

        // A synthesized fallback is never authoritative: retain any real
        // programdata already held in memory or in the configured database.
        self.apply_account_component(
            programdata_address,
            Account {
                lamports,
                data,
                owner: solana_sdk_ids::bpf_loader_upgradeable::id(),
                executable: false,
                rent_epoch: 0,
            },
            AccountUpdatePolicy::HydrateIfAbsent,
            HydrationMode::BestEffort,
        )
    }

    /// Moves the chain to `absolute_slot`, at the epoch, slot index and epoch length the epoch
    /// schedule gives it.
    pub(crate) fn set_latest_absolute_slot(&mut self, absolute_slot: Slot) {
        let epoch_schedule = self.inner.get_sysvar::<EpochSchedule>();
        let (epoch, slot_index) = epoch_schedule.get_epoch_and_slot_index(absolute_slot);
        self.latest_epoch_info.absolute_slot = absolute_slot;
        self.latest_epoch_info.epoch = epoch;
        self.latest_epoch_info.slot_index = slot_index;
        self.latest_epoch_info.slots_in_epoch = epoch_schedule.get_slots_in_epoch(epoch);
    }

    pub fn confirm_current_block(&mut self) -> SurfpoolResult<()> {
        let slot = self.get_latest_absolute_slot();
        // `slotsUpdatesSubscribe` clients expect millisecond-precision Unix
        // timestamps regardless of the simulator's slot_time, so we anchor
        // every variant emitted from this function to a single wall-clock
        // sample. See https://solana.com/docs/rpc/websocket/slotsupdatessubscribe
        let slots_update_ts: u64 = Utc::now().timestamp_millis().max(0) as u64;
        let previous_chain_tip = self.chain_tip.clone();
        let parent = self.parent_slot(slot);
        if slot.is_multiple_of(self.garbage_collection_interval_slots()) {
            debug!("Clearing liteSVM cache at slot {}", slot);
            self.inner.garbage_collect(self.feature_set.clone());
        }
        self.chain_tip = self.new_blockhash();
        // Confirm processed transactions
        let (confirmed_signatures, num_failed_transactions) = self.confirm_transactions()?;

        let num_transactions = confirmed_signatures.len() as u64;
        let num_successful_transactions = num_transactions.saturating_sub(num_failed_transactions);
        let block_time = timestamp_seconds(self.updated_at.saturating_add(self.block_time_lag()));
        self.updated_at = self.updated_at.saturating_add(self.slot_time);

        // Only store blocks that have transactions (sparse block storage)
        // Empty blocks can be reconstructed on-the-fly from their slot and the chain tip
        if !confirmed_signatures.is_empty() {
            self.blocks.store(
                slot,
                BlockHeader {
                    hash: self.chain_tip.hash.clone(),
                    previous_blockhash: previous_chain_tip.hash.clone(),
                    block_time,
                    block_height: self.chain_tip.index,
                    parent_slot: parent,
                    signatures: confirmed_signatures,
                },
            )?;
        }

        // Checkpoint the latest slot periodically (~every minute of simulated time)
        // This allows recovery after restart without storing every empty block
        if slot.saturating_sub(self.last_checkpoint_slot) >= self.checkpoint_interval_slots() {
            self.slot_checkpoint
                .store("latest_slot".to_string(), slot)?;
            self.last_checkpoint_slot = slot;
        }

        if self.perf_samples.len() > 30 {
            self.perf_samples.pop_back();
        }
        self.perf_samples.push_front(RpcPerfSample {
            slot,
            num_slots: 1,
            sample_period_secs: 1,
            num_transactions,
            num_non_vote_transactions: Some(num_transactions),
        });

        self.latest_epoch_info.block_height = self.chain_tip.index;
        self.set_latest_absolute_slot(self.latest_epoch_info.absolute_slot + 1);
        let total_transactions = self.latest_epoch_info.transaction_count.unwrap_or(0);
        self.latest_epoch_info.transaction_count = Some(total_transactions + num_transactions);

        // No read answers for a slot before the finalized one.
        let root = self.slot_for_commitment(&CommitmentConfig::finalized());
        for key in self.account_versions.keys()? {
            self.account_versions.modify(key, &mut |versions| {
                let Some(list) = versions.as_mut() else {
                    return false;
                };
                let len = list.len();
                list.retain(|(written, _)| *written > root);
                if list.is_empty() {
                    *versions = None;
                    return true;
                }
                list.len() != len
            })?;
        }

        // Agave writes SlotHistory and RecentBlockhashes as it freezes a block. Yellowstone
        // publishes a block only once it has seen them, along with the slot's Clock and SlotHashes.
        let mut slot_history = self.inner.get_sysvar::<SlotHistory>();
        slot_history.add(slot);
        self.inner.set_sysvar(&slot_history);
        self.stream_sysvars(
            slot,
            [
                solana_sdk_ids::sysvar::slot_history::ID,
                solana_sdk_ids::sysvar::recent_blockhashes::ID,
            ],
        );

        // The block's entry goes before its metadata: Yellowstone drops the metadata of an empty
        // block whose entry arrives after it.
        let entry_hash = solana_hash::Hash::from_str(&self.chain_tip.hash)
            .map(|h| h.to_bytes().to_vec())
            .unwrap_or_else(|_| vec![0u8; 32]);
        let entry_info = GeyserEntryInfo {
            slot,
            index: 0, // Single entry per block
            num_hashes: 1,
            hash: entry_hash,
            executed_transaction_count: num_transactions,
            starting_transaction_index: 0,
        };
        self.geyser_events_tx
            .send(GeyserEvent::NotifyEntry(entry_info))
            .ok();

        // The slot's last shred follows its last entry: a leader hands Geyser each entry before
        // it shreds it. Completed carries no parent, as in Agave. Clients that send to the
        // leader's TPU follow the leader schedule with this status. Agave announces
        // `FirstShredReceived` only for shreds that arrive from other nodes, never for a slot the
        // node leads itself, and Surfpool leads every slot. It never abandons one either, so
        // `Dead` is not produced.
        self.emit_slot_status(slot, None, GeyserSlotStatus::Completed, slots_update_ts);

        // The slot is now immutable; surface its execution stats to `slotsUpdatesSubscribe`.
        // Surfpool executes transactions sequentially in a single entry per
        // block, unlike real Solana where a block can contain multiple entries
        // (parallel execution batches). As a result `max_transactions_per_entry`
        // equals the total transaction count for the slot.
        const SURFPOOL_ENTRIES_PER_BLOCK: u64 = 1;
        self.notify_slots_updates_subscribers(SlotUpdate::Frozen {
            slot,
            timestamp: slots_update_ts,
            stats: SlotTransactionStats {
                num_transaction_entries: SURFPOOL_ENTRIES_PER_BLOCK,
                num_successful_transactions,
                num_failed_transactions,
                max_transactions_per_entry: num_transactions,
            },
        });

        // Notify geyser plugins of block metadata
        let block_metadata = GeyserBlockMetadata {
            slot,
            blockhash: self.chain_tip.hash.clone(),
            parent_slot: parent,
            parent_blockhash: previous_chain_tip.hash.clone(),
            block_time: Some(block_time),
            block_height: Some(self.chain_tip.index),
            executed_transaction_count: num_transactions,
            entry_count: 1, // Surfpool produces 1 entry per block
        };
        self.geyser_events_tx
            .send(GeyserEvent::NotifyBlockMetadata(block_metadata))
            .ok();

        // The block's statuses follow its data. Confirmed carries no parent, as in Agave.
        self.emit_slot_status(
            slot,
            Some(parent),
            GeyserSlotStatus::Processed,
            slots_update_ts,
        );
        self.emit_slot_status(slot, None, GeyserSlotStatus::Confirmed, slots_update_ts);
        self.notify_block_subscribers(slot, CommitmentLevel::Confirmed);

        let epoch_schedule = self.inner.get_sysvar::<EpochSchedule>();
        let mut closed = self.inner.get_sysvar::<Clock>();
        // Under Alpenglow the footer of an epoch's first block starts the epoch at the time the
        // block ended, the time the next slot opens at (`Bank::update_clock_from_footer`).
        if self
            .feature_set
            .is_active(&agave_feature_set::alpenglow::id())
            && epoch_schedule.get_epoch(slot.saturating_sub(1)) != closed.epoch
        {
            closed.epoch_start_timestamp = timestamp_seconds(self.updated_at);
        }
        let clock = clock_for_slot(
            self.latest_epoch_info.absolute_slot,
            timestamp_seconds(self.updated_at),
            Some(&closed),
            &epoch_schedule,
        );

        let _ = self.simnet_events_tx.system_clock_updated(clock.clone());
        self.set_clock(&clock)?;

        self.finalize_transactions()?;

        // Notify geyser plugins of newly rooted (finalized) slots: the blocks after the parent
        // block's root, in order.
        let rooted_before = self.blocks_back(parent, self.finalization_slot_threshold() - 1);
        let root = self.slot_for_commitment(&CommitmentConfig::finalized());
        let roots = self.block_runs((rooted_before + 1).max(self.genesis_slot), root);
        for root in roots.into_iter().flatten() {
            let parent = self.parent_slot(root);
            self.emit_slot_status(
                root,
                Some(parent),
                GeyserSlotStatus::Rooted,
                slots_update_ts,
            );
            self.notify_block_subscribers(root, CommitmentLevel::Finalized);
        }

        // The next slot is announced last, so none of its data can precede it.
        self.announce_open_slot();

        // Evict the accounts marked as streamed from cache to enforce them to be fetched again
        let accounts_to_reset: Vec<_> = self.streamed_accounts.into_iter()?.collect();
        for (pubkey_str, include_owned_accounts) in accounts_to_reset {
            let pubkey = Pubkey::from_str(&pubkey_str)
                .map_err(|e| SurfpoolError::invalid_pubkey(&pubkey_str, e.to_string()))?;
            self.reset_account(&pubkey, include_owned_accounts)?;
        }

        Ok(())
    }

    /// Materializes scheduled overrides for the current slot
    ///
    /// This function:
    /// 1. Dequeues overrides scheduled for the current slot
    /// 2. Resolves account addresses (Pubkey or PDA)
    /// 3. Optionally fetches fresh account data from remote if `fetch_before_use` is enabled
    /// 4. Applies the overrides to the account data
    /// 5. Updates the SVM state
    /// 6. Applies keep-alive to every account in `keep_alive_bindings`
    pub async fn materialize_overrides(
        &mut self,
        remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    ) -> SurfpoolResult<()> {
        let current_slot = self.latest_epoch_info.absolute_slot;
        self.materialize_overrides_for_slot(remote_ctx, current_slot)
            .await
    }

    /// Applies keep-alive to every account in `keep_alive_bindings`, with the placeholders filled from
    /// `slot` and its Clock time.
    pub async fn apply_keep_alive(
        &mut self,
        remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
        slot: Slot,
    ) {
        let keep_alive_overrides = self.keep_alive_overrides(slot, remote_ctx.is_some());
        if let Err(e) = self
            .apply_overrides(remote_ctx, slot, keep_alive_overrides, false)
            .await
        {
            self.simnet_events_tx
                .error(format!("Failed to keep accounts alive: {e}"));
        }
    }

    /// Materializes scheduled overrides for a specific slot, adds the accounts they touch to
    /// `keep_alive_bindings`, then applies keep-alive to every account on it.
    pub async fn materialize_overrides_for_slot(
        &mut self,
        remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
        target_slot: Slot,
    ) -> SurfpoolResult<()> {
        let materialized = async {
            if let Some(overrides) = self.scheduled_overrides.take(&target_slot)? {
                let touched = self
                    .apply_overrides(remote_ctx, target_slot, overrides, true)
                    .await?;
                self.enroll_keep_alive(touched);
            }
            Ok::<_, SurfpoolError>(())
        }
        .await;
        // Last, so it lands after any override has fetched its account from the remote, and even
        // when one failed. At the current slot, which `target_slot` need not be.
        let current_slot = self.latest_epoch_info.absolute_slot;
        self.apply_keep_alive(remote_ctx, current_slot).await;
        materialized
    }

    /// Applies `overrides` in order and returns the scheduled ones whose template imports
    /// keep-alive. `scheduled` overrides came out of this slot's schedule, which only registered
    /// scenarios fill: when one fails, the ones not reached yet go back into it.
    async fn apply_overrides(
        &mut self,
        remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
        target_slot: Slot,
        overrides: Vec<OverrideInstance>,
        scheduled: bool,
    ) -> SurfpoolResult<Vec<KeepAliveSource>> {
        if overrides.is_empty() {
            return Ok(Vec::new());
        }
        debug!(
            "Materializing {} override(s) for slot {}",
            overrides.len(),
            target_slot
        );

        let mut settled_this_slot: HashSet<Pubkey> = HashSet::new();
        let mut keep_alive_touched: Vec<KeepAliveSource> = Vec::new();

        // `take` already emptied the slot, so bailing out mid-loop would drop every override that
        // has not been reached yet. Put the unprocessed tail back before returning the error.
        let restore_unprocessed = |svm: &mut Self, from: usize| {
            if !scheduled {
                return;
            }
            if let Err(e) = svm
                .scheduled_overrides
                .store(target_slot, overrides[from..].to_vec())
            {
                error!(
                    "Failed to restore {} unprocessed override(s) for slot {}: {}",
                    overrides.len() - from,
                    target_slot,
                    e
                );
            }
        };

        for (index, override_instance) in overrides.iter().enumerate() {
            if !override_instance.enabled {
                debug!("Skipping disabled override: {}", override_instance.id);
                continue;
            }

            // Resolve account address using the centralized method
            let account_pubkey = match override_instance
                .account
                .resolve(Some(&override_instance.values))
            {
                Some(pubkey) => {
                    if matches!(
                        &override_instance.account,
                        surfpool_types::AccountAddress::Pda { .. }
                    ) {
                        debug!(
                            "Derived PDA {} for override {}",
                            pubkey, override_instance.id
                        );
                    }
                    pubkey
                }
                None => {
                    warn!(
                        "Failed to resolve account address for override {}",
                        override_instance.id
                    );
                    continue;
                }
            };

            // Joins keep-alive only once its write succeeds: a failed override leaves the account as
            // if no scenario had touched it.
            let keep_alive_off = override_instance.turns_keep_alive_off();
            let mut keep_alive_source = None;
            if scheduled
                && (keep_alive_off
                    || template_registry()
                        .get(&override_instance.template_id)
                        .is_some_and(|template| !template.keep_alive.is_empty()))
            {
                keep_alive_source = Some(KeepAliveSource {
                    template: override_instance.template_id.clone(),
                    address: account_pubkey,
                    values: override_instance.values.clone(),
                    off: keep_alive_off,
                });
            }

            debug!(
                "Processing override {} for account {} (label: {:?})",
                override_instance.id, account_pubkey, override_instance.label
            );

            // Fetch fresh account data from remote if requested
            let fetch_from_upstream =
                override_instance.fetch_before_use && !settled_this_slot.contains(&account_pubkey);
            if fetch_from_upstream {
                if let Some((client, _)) = remote_ctx {
                    debug!(
                        "Fetching fresh account data for {} from remote",
                        account_pubkey
                    );

                    let result = client
                        .get_account(&account_pubkey, CommitmentConfig::confirmed())
                        .await
                        .map(|result| {
                            if scheduled {
                                return result;
                            }
                            // Keep-alive fetches its target unasked, so it honours an owner marked
                            // offline with its owned accounts, as an ordinary read does.
                            Self::filter_downloaded_account_result(
                                &account_pubkey,
                                result,
                                &self.offline_account_owners(),
                            )
                        });
                    let fetched = match result {
                        Ok(GetAccountResult::FoundAccount(_pubkey, remote_account, _)) => {
                            Some((remote_account, None))
                        }
                        Ok(GetAccountResult::FoundCoupledAccount(
                            (_pubkey, remote_account),
                            coupled,
                            _,
                        )) => Some((
                            remote_account,
                            match coupled {
                                CoupledAccount::ProgramData(pubkey, account)
                                | CoupledAccount::Mint(pubkey, account) => {
                                    account.map(|account| (pubkey, account))
                                }
                            },
                        )),
                        Ok(GetAccountResult::None(_)) => {
                            debug!("Account {} not found on remote", account_pubkey);
                            None
                        }
                        Err(e) => {
                            warn!(
                                "Failed to fetch account {} from remote: {}",
                                account_pubkey, e
                            );
                            None
                        }
                    };

                    if let Some((remote_account, coupled)) = fetched {
                        debug!(
                            "Fetched account {} from remote: {} lamports, {} bytes",
                            account_pubkey,
                            remote_account.lamports(),
                            remote_account.data().len()
                        );

                        // The coupled account was not asked for: fill a fork gap,
                        // never clobber local state.
                        if let Some((coupled_pubkey, coupled_account)) = coupled {
                            match self.inner.get_account(&coupled_pubkey) {
                                Ok(None) => {
                                    if let Err(e) =
                                        self.set_account_silently(&coupled_pubkey, coupled_account)
                                    {
                                        warn!(
                                            "Failed to set coupled account {} from remote: {}",
                                            coupled_pubkey, e
                                        );
                                    }
                                }
                                Ok(Some(_)) => {}
                                Err(e) => {
                                    warn!(
                                        "Failed to read coupled account {}: {}",
                                        coupled_pubkey, e
                                    );
                                }
                            }
                        }

                        // Set the fresh account data in the SVM
                        if let Err(e) = self.set_account_silently(&account_pubkey, remote_account) {
                            warn!(
                                "Failed to set account {} from remote: {}",
                                account_pubkey, e
                            );
                        } else {
                            settled_this_slot.insert(account_pubkey);
                        }
                    }
                } else {
                    debug!(
                        "fetch_before_use enabled but no remote client available for override {}",
                        override_instance.id
                    );
                }
            }

            let existing_account = match self.inner.get_account(&account_pubkey) {
                Ok(account) => account,
                Err(e) => {
                    restore_unprocessed(self, index);
                    // The overrides before this one wrote their accounts, so they still join.
                    self.enroll_keep_alive(std::mem::take(&mut keep_alive_touched));
                    return Err(e);
                }
            };

            // Apply the override values to the account data
            if !override_instance.values.is_empty() {
                let override_template = template_registry().get(&override_instance.template_id);

                // PDA references resolve the address above, while constant_ref properties drive
                // UI/catalog choices; neither is an account field to serialize.
                let (account_values, pda_ref_count, constant_ref_count) =
                    account_data_values(override_instance, override_template);

                if account_values.is_empty() {
                    debug!(
                        "Override {} has no account data modifications (all values are selectors)",
                        override_instance.id
                    );
                    continue;
                }

                debug!(
                    "Override {} applying {} field modification(s) to account {} (filtered {} PDA seed refs and {} constant refs)",
                    override_instance.id,
                    account_values.len(),
                    account_pubkey,
                    pda_ref_count,
                    constant_ref_count
                );

                // Get the account from the SVM
                let Some(account) = existing_account else {
                    warn!(
                        "Account {} not found in SVM for override {}, skipping modifications",
                        account_pubkey, override_instance.id
                    );
                    continue;
                };

                // Programs with no usable IDL carry a byte layout instead, and this MUST come
                // before the IDL lookup below: those programs have no registered IDL at all, so the
                // lookup would `continue` and silently drop the override.
                let raw_template = override_template.filter(|template| template.raw_layout);
                if let Some(template) = raw_template {
                    match template.materialize_raw_layout(
                        account.data(),
                        &account_values,
                        target_slot,
                    ) {
                        Ok(new_data) => {
                            let modified = Account {
                                lamports: account.lamports(),
                                data: new_data,
                                owner: *account.owner(),
                                executable: account.executable(),
                                rent_epoch: account.rent_epoch(),
                            };
                            if let Err(e) = self.set_scenario_override_account(
                                &account_pubkey,
                                modified,
                                target_slot,
                            ) {
                                warn!("Failed to set raw-layout account {}: {}", account_pubkey, e);
                            } else {
                                debug!(
                                    "Raw-layout override {} applied {} field(s) to {}",
                                    override_instance.id,
                                    account_values.len(),
                                    account_pubkey
                                );
                                settled_this_slot.insert(account_pubkey);
                                keep_alive_touched.extend(keep_alive_source.take());
                            }
                        }
                        Err(e) => warn!(
                            "Raw-layout override {} failed on {}: {}",
                            override_instance.id, account_pubkey, e
                        ),
                    }
                    continue;
                }

                match prepare_phoenix_override(
                    self,
                    &override_instance.template_id,
                    &account_pubkey,
                    &account,
                    &account_values,
                    remote_ctx,
                    target_slot,
                )
                .await
                {
                    Ok(Some(writes)) => {
                        match write_all_or_none(self, writes, target_slot) {
                            Ok(written) => {
                                settled_this_slot.extend(written);
                                keep_alive_touched.extend(keep_alive_source.take());
                            }
                            Err(e) => warn!(
                                "Skipping override {} for {}: {}",
                                override_instance.id, account_pubkey, e
                            ),
                        }
                        continue;
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(
                            "Skipping override {} for {}: {}",
                            override_instance.id, account_pubkey, e
                        );
                        // A bad value in one override is that override's failure, never the
                        // batch's: an error returned from this loop aborts block production.
                        continue;
                    }
                }

                // Mints fail the token unpack and keep flowing through the IDL path.
                if is_supported_token_program(account.owner()) {
                    if let Ok(token_account) = TokenAccount::unpack(account.data()) {
                        let new_account_data = match forge_token_account_data(
                            &account,
                            token_account,
                            &account_values,
                        ) {
                            Ok(data) => data,
                            Err(e) => {
                                warn!(
                                    "Failed to forge token account data for {} (override {}): {}",
                                    account_pubkey, override_instance.id, e
                                );
                                continue;
                            }
                        };
                        let modified_account = Account {
                            lamports: account.lamports(),
                            data: new_account_data,
                            owner: *account.owner(),
                            executable: account.executable(),
                            rent_epoch: account.rent_epoch(),
                        };
                        if let Err(e) = self.set_scenario_override_account(
                            &account_pubkey,
                            modified_account,
                            target_slot,
                        ) {
                            restore_unprocessed(self, index);
                            // The overrides before this one wrote their accounts, so they still join.
                            self.enroll_keep_alive(std::mem::take(&mut keep_alive_touched));
                            return Err(e);
                        }
                        keep_alive_touched.extend(keep_alive_source.take());
                        continue;
                    }
                }

                // Get the account owner (program ID)
                let owner_program_id = account.owner();

                // Look up the IDL for the owner program
                let idl_versions = match self.registered_idls.get(&owner_program_id.to_string()) {
                    Ok(Some(versions)) => versions,
                    Ok(None) => {
                        warn!(
                            "No IDL registered for program {} (owner of account {}), skipping override {}",
                            owner_program_id, account_pubkey, override_instance.id
                        );
                        continue;
                    }
                    Err(e) => {
                        warn!(
                            "Failed to get IDL for program {}: {}, skipping override {}",
                            owner_program_id, e, override_instance.id
                        );
                        continue;
                    }
                };

                // Get the latest IDL version (first in the sorted Vec)
                let Some(versioned_idl) = idl_versions.first() else {
                    warn!(
                        "IDL versions empty for program {}, skipping override {}",
                        owner_program_id, override_instance.id
                    );
                    continue;
                };

                let idl = &versioned_idl.1;

                let account = match extend_short_pump_account(
                    self,
                    remote_ctx,
                    &account_pubkey,
                    account,
                    idl,
                )
                .await
                {
                    Ok(account) => account,
                    Err(e) => {
                        warn!(
                            "Skipping override {} for {}: {}",
                            override_instance.id, account_pubkey, e
                        );
                        continue;
                    }
                };

                // Get account data
                let account_data = account.data();

                // Check the account holds data to decode
                if account_data.is_empty() {
                    warn!(
                        "Account {} has no data for override {}. Enable fetchBeforeUse: true \
                        to fetch account data from mainnet first.",
                        account_pubkey, override_instance.id
                    );
                    continue;
                }

                // Use get_forged_account_data to apply the overrides (with PDA refs filtered out)
                let new_account_data = match self.get_forged_account_data(
                    &account_pubkey,
                    account_data,
                    idl,
                    &account_values,
                ) {
                    Ok(data) => data,
                    Err(e) => {
                        warn!(
                            "Failed to forge account data for {} (override {}): {}",
                            account_pubkey, override_instance.id, e
                        );
                        continue;
                    }
                };

                // Create a new account with modified data
                let modified_account = Account {
                    lamports: account.lamports(),
                    data: new_account_data,
                    owner: *account.owner(),
                    executable: account.executable(),
                    rent_epoch: account.rent_epoch(),
                };

                // Update the account in the SVM
                if let Err(e) = self.set_scenario_override_account(
                    &account_pubkey,
                    modified_account,
                    target_slot,
                ) {
                    warn!(
                        "Failed to set modified account {} in SVM: {}",
                        account_pubkey, e
                    );
                } else {
                    debug!(
                        "Successfully applied {} override(s) to account {} (override {})",
                        override_instance.values.len(),
                        account_pubkey,
                        override_instance.id
                    );
                    settled_this_slot.insert(account_pubkey);
                    keep_alive_touched.extend(keep_alive_source.take());
                }
            }
        }

        Ok(keep_alive_touched)
    }

    /// Adds the accounts that `touched` makes keep-alive imports rewrite.
    fn enroll_keep_alive(&mut self, touched: Vec<KeepAliveSource>) {
        for source in touched {
            if source.off {
                self.keep_alive_bindings
                    .retain(|binding| binding.address != source.address);
                info!("Keep-alive stops rewriting {}", source.address);
                continue;
            }
            let Some(template) = template_registry().get(&source.template) else {
                continue;
            };
            for (index, import) in template.keep_alive.iter().enumerate() {
                let Some(address) = import.address(source.address, &source.values) else {
                    warn!(
                        "Keep-alive '{}' of override template '{}' has no address for {}",
                        import.template, template.id, source.address
                    );
                    continue;
                };
                let binding = KeepAliveBinding {
                    template: template.id.clone(),
                    import: index,
                    address,
                };
                if self.keep_alive_bindings.insert(binding) {
                    info!(
                        "Keep-alive '{}' rewrites {} every slot",
                        import.template, address
                    );
                }
            }
        }
    }

    /// The keep-alive overrides for every binding at `slot`. A missing account is fetched first when
    /// `can_fetch` and not offline, otherwise skipped.
    fn keep_alive_overrides(&self, slot: Slot, can_fetch: bool) -> Vec<OverrideInstance> {
        // The time the open slot's Clock sysvar holds. The Clock advances by each slot's own
        // interval, so recomputing it from the slot would apply a changed slot interval to every
        // slot since the last time travel or restart.
        let clock = KeepAliveClock {
            slot,
            unix_time_ms: self.updated_at,
        };
        let mut instances = Vec::new();
        for binding in &self.keep_alive_bindings {
            let Some(import) = template_registry()
                .get(&binding.template)
                .and_then(|template| template.keep_alive.get(binding.import))
            else {
                continue;
            };
            let missing = match self.get_account(&binding.address) {
                Ok(Some(_)) => false,
                Ok(None)
                    if can_fetch
                        && !self
                            .offline_accounts
                            .contains_key(&binding.address.to_string())
                            .unwrap_or(false) =>
                {
                    true
                }
                Ok(None) => {
                    debug!("Keep-alive skips {}: not in this surfnet", binding.address);
                    continue;
                }
                Err(e) => {
                    warn!("Keep-alive cannot read {}: {}", binding.address, e);
                    continue;
                }
            };
            let values = match import.values_at(&clock) {
                Ok(values) => values,
                Err(e) => {
                    warn!(
                        "Keep-alive '{}' skips {}: {}",
                        import.template, binding.address, e
                    );
                    continue;
                }
            };
            let mut instance = OverrideInstance::new(
                import.template.clone(),
                0,
                surfpool_types::AccountAddress::Pubkey(binding.address.to_string()),
            )
            .with_values(values)
            .with_label(format!("keep-alive {}", import.template));
            instance.id = format!("keep-alive:{}:{}", import.template, binding.address);
            instance.fetch_before_use = missing;
            instances.push(instance);
        }
        instances
    }

    /// Filters the downloaded account result to remove accounts owned by offline owners.
    pub(crate) fn filter_downloaded_account_result(
        requested_pubkey: &Pubkey,
        result: GetAccountResult,
        offline_owners: &[Pubkey],
    ) -> GetAccountResult {
        match result {
            GetAccountResult::FoundAccount(_, account, _)
            | GetAccountResult::FoundCoupledAccount((_, account), _, _)
                if offline_owners.contains(&account.owner) =>
            {
                GetAccountResult::None(*requested_pubkey)
            }
            other => other,
        }
    }

    /// The owners marked offline with their owned accounts, whose accounts are never downloaded.
    pub(crate) fn offline_account_owners(&self) -> Vec<Pubkey> {
        self.offline_accounts
            .into_iter()
            .unwrap_or_else(|e| {
                warn!("Failed to iterate offline_accounts: {}", e);
                Box::new(std::iter::empty())
            })
            .filter(|(_, config)| config.include_owned_accounts)
            .filter_map(|(key, _)| match key.parse() {
                Ok(pubkey) => Some(pubkey),
                Err(e) => {
                    warn!("Invalid pubkey in offline_accounts: {}: {}", key, e);
                    None
                }
            })
            .collect()
    }

    /// Forges account data by applying overrides to existing account data
    ///
    /// This function:
    /// 1. Resolves the account type, then splits its discriminator off the serialized data
    /// 2. Deserializes the account data
    /// 3. Applies field overrides using dot notation
    /// 4. Re-serializes the modified data
    /// 5. Reconstructs the account data with the original discriminator
    ///
    /// # Arguments
    /// * `account_pubkey` - The account address (for error messages)
    /// * `account_data` - The original account data bytes
    /// * `idl` - The IDL for the account's program
    /// * `overrides` - Map of field paths to new values
    ///
    /// # Returns
    /// The forged account data as bytes, or an error
    pub fn get_forged_account_data(
        &self,
        account_pubkey: &Pubkey,
        account_data: &[u8],
        idl: &Idl,
        overrides: &HashMap<String, serde_json::Value>,
    ) -> SurfpoolResult<Vec<u8>> {
        // Find the account type, then split its discriminator off the data
        let account_def = resolve_idl_account_for_data(idl, account_data).map_err(|reason| {
            SurfpoolError::internal(format!("Account {account_pubkey}: {reason}"))
        })?;
        let prefix_len = account_def.discriminator.len();
        let discriminator = &account_data[..prefix_len];
        let serialized_data = &account_data[prefix_len..];

        let encoded =
            Self::get_forged_idl_type_data(serialized_data, idl, &account_def.name, overrides)?;
        let mut result = discriminator.to_vec();
        result.extend_from_slice(&encoded);
        Ok(result)
    }

    pub(crate) fn get_forged_idl_type_data(
        serialized_data: &[u8],
        idl: &Idl,
        type_name: &str,
        overrides: &HashMap<String, serde_json::Value>,
    ) -> SurfpoolResult<Vec<u8>> {
        // A type can also describe a record embedded in a dynamically addressed account.
        let account_type = idl
            .types
            .iter()
            .find(|t| t.name == type_name)
            .ok_or_else(|| {
                SurfpoolError::internal(format!("Type definition '{}' not found in IDL", type_name))
            })?;

        // Deserialize the account data using proper Borsh deserialization
        // Use the version that returns leftover bytes to preserve any trailing padding
        let (mut parsed_value, leftover_bytes) =
            decode_account_body(account_type, &idl.types, serialized_data).map_err(|e| {
                SurfpoolError::deserialize_error(
                    "account data",
                    format!("Failed to deserialize account data using Borsh: {}", e),
                )
            })?;

        // Apply overrides to the decoded value
        for (path, value) in overrides {
            let converted = match surfpool_types::resolve_idl_type(idl, &account_type.name, path) {
                Ok(idl_type) => json_to_txtx_value_for_idl_type(value, idl_type, &idl.types)?,
                Err(_) => json_to_txtx_value(value)?,
            };
            apply_typed_override_to_decoded_account(&mut parsed_value, path, converted)?;
        }

        // Construct an IdlType::Defined that references the account type
        // This is needed because borsh_encode_value_to_idl_type expects IdlType, not IdlTypeDefTy
        let defined_type = IdlType::Defined {
            name: account_type.name.clone(),
            generics: account_type
                .generics
                .iter()
                .map(|_| IdlGenericArg::Type {
                    ty: IdlType::String,
                })
                .collect(),
        };

        // Re-encode the value using Borsh
        let re_encoded_data =
            borsh_encode_value_to_idl_type(&parsed_value, &defined_type, &idl.types, None)
                .map_err(|e| {
                    SurfpoolError::internal(format!(
                        "Failed to re-encode account data using Borsh: {}",
                        e
                    ))
                })?;

        // Preserve trailing data outside the IDL type.
        let mut new_account_data = Vec::with_capacity(re_encoded_data.len() + leftover_bytes.len());
        new_account_data.extend_from_slice(&re_encoded_data);
        new_account_data.extend_from_slice(leftover_bytes);

        Ok(new_account_data)
    }

    /// Subscribes for updates on a transaction signature for a given subscription type.
    ///
    /// # Arguments
    /// * `signature` - The transaction signature to subscribe to.
    /// * `subscription_type` - The type of subscription (confirmed/finalized).
    ///
    /// # Returns
    /// A receiver for slot and transaction error updates.
    pub fn subscribe_for_signature_updates(
        &mut self,
        signature: &Signature,
        subscription_type: SignatureSubscriptionType,
    ) -> Receiver<(Slot, Option<TransactionError>)> {
        let (tx, rx) = unbounded();
        self.signature_subscriptions
            .entry(*signature)
            .or_default()
            .push((subscription_type, tx));
        rx
    }

    /// Atomically returns a local signature status that already satisfies a subscription, or
    /// registers the subscription before releasing the SVM write lock.
    ///
    /// This closes the check-then-subscribe race for WebSocket clients: a transaction cannot be
    /// committed between the local status check and receiver registration. The compact status is
    /// derived directly from the stored transaction metadata, avoiding transaction encoding.
    pub fn get_local_signature_status_or_subscribe(
        &mut self,
        signature: &Signature,
        subscription_type: SignatureSubscriptionType,
    ) -> SurfpoolResult<LocalSignatureStatusOrSubscription> {
        if let Some(SurfnetTransactionStatus::Processed(transaction)) =
            self.transactions.get(&signature.to_string())?
        {
            let (transaction, _) = transaction.as_ref();
            let confirmation_status = self.confirmation_status(transaction.slot);

            if subscription_type.is_satisfied_by(confirmation_status) {
                return Ok(LocalSignatureStatusOrSubscription::Status(
                    LocalSignatureStatus {
                        slot: transaction.slot,
                        err: transaction.meta.status.clone().err(),
                    },
                ));
            }
        }

        Ok(LocalSignatureStatusOrSubscription::Subscription(
            self.subscribe_for_signature_updates(signature, subscription_type),
        ))
    }

    pub fn subscribe_for_account_updates(
        &mut self,
        account_pubkey: &Pubkey,
        encoding: Option<UiAccountEncoding>,
    ) -> Receiver<(Slot, UiAccount)> {
        let (tx, rx) = unbounded();
        self.account_subscriptions
            .entry(*account_pubkey)
            .or_default()
            .push((encoding, tx));
        rx
    }

    pub fn subscribe_for_program_updates(
        &mut self,
        program_id: &Pubkey,
        encoding: Option<UiAccountEncoding>,
        filters: Option<Vec<RpcFilterType>>,
    ) -> Receiver<(Slot, RpcKeyedAccount)> {
        let (tx, rx) = unbounded();
        self.program_subscriptions
            .entry(*program_id)
            .or_default()
            .push((encoding, filters, tx));
        rx
    }

    /// Notifies signature subscribers of a status update, sending slot and error info.
    ///
    /// # Arguments
    /// * `status` - The subscription type (confirmed/finalized).
    /// * `signature` - The transaction signature.
    /// * `slot` - The slot number.
    /// * `err` - Optional transaction error.
    pub fn notify_signature_subscribers(
        &mut self,
        status: SignatureSubscriptionType,
        signature: &Signature,
        slot: Slot,
        err: Option<TransactionError>,
    ) {
        let mut remaining = vec![];
        if let Some(subscriptions) = self.signature_subscriptions.remove(signature) {
            for (subscription_type, tx) in subscriptions {
                if status.eq(&subscription_type) {
                    if tx.send((slot, err.clone())).is_err() {
                        // The receiver has been dropped, so we can skip notifying
                        continue;
                    }
                } else {
                    remaining.push((subscription_type, tx));
                }
            }
            if !remaining.is_empty() {
                self.signature_subscriptions.insert(*signature, remaining);
            }
            self.subscription_wake.notify_waiters();
        }
    }

    pub fn notify_account_subscribers(
        &mut self,
        account_updated_pubkey: &Pubkey,
        account: &Account,
    ) {
        let slot = self.get_latest_absolute_slot();
        let mut remaining = vec![];
        if let Some(subscriptions) = self.account_subscriptions.remove(account_updated_pubkey) {
            for (encoding, tx) in subscriptions {
                let config = RpcAccountInfoConfig {
                    encoding,
                    ..Default::default()
                };
                let account = self
                    .account_to_rpc_keyed_account(
                        account_updated_pubkey,
                        account,
                        &config,
                        None,
                        self.get_latest_absolute_slot(),
                    )
                    .account;
                if tx.send((slot, account)).is_err() {
                    // The receiver has been dropped, so we can skip notifying
                    continue;
                } else {
                    remaining.push((encoding, tx));
                }
            }
            if !remaining.is_empty() {
                self.account_subscriptions
                    .insert(*account_updated_pubkey, remaining);
            }
            self.subscription_wake.notify_waiters();
        }
    }

    pub fn notify_program_subscribers(&mut self, account_pubkey: &Pubkey, account: &Account) {
        let program_id = account.owner;
        let slot = self.get_latest_absolute_slot();
        let mut remaining = vec![];
        if let Some(subscriptions) = self.program_subscriptions.remove(&program_id) {
            for (encoding, filters, tx) in subscriptions {
                // Apply filters if present
                if let Some(ref active_filters) = filters
                    && !super::locker::apply_rpc_filters(&account.data, active_filters)
                {
                    // Filtered out - keep subscription active but don't notify
                    remaining.push((encoding, filters, tx));
                    continue;
                }

                let config = RpcAccountInfoConfig {
                    encoding,
                    ..Default::default()
                };
                let keyed_account = self.account_to_rpc_keyed_account(
                    account_pubkey,
                    account,
                    &config,
                    None,
                    self.get_latest_absolute_slot(),
                );
                if tx.send((slot, keyed_account)).is_err() {
                    // The receiver has been dropped, so we can skip notifying
                    continue;
                } else {
                    remaining.push((encoding, filters, tx));
                }
            }
            if !remaining.is_empty() {
                self.program_subscriptions.insert(program_id, remaining);
            }
            self.subscription_wake.notify_waiters();
        }
    }

    /// Retrieves a confirmed block at the given slot, including transactions and metadata.
    ///
    /// # Arguments
    /// * `slot` - The slot number to retrieve the block for.
    /// * `config` - The configuration for the block retrieval.
    ///
    /// # Returns
    /// `Some(UiConfirmedBlock)` if found, or `None` if not present.
    pub fn get_block_at_slot(
        &self,
        slot: Slot,
        config: &RpcBlockConfig,
    ) -> SurfpoolResult<Option<UiConfirmedBlock>> {
        // Try to get stored block, or reconstruct empty block if within valid range
        self.get_block_or_reconstruct(slot)?
            .map(|block| self.encode_block(block, config))
            .transpose()
    }

    /// Encodes `block` as getBlock answers it.
    fn encode_block(
        &self,
        block: BlockHeader,
        config: &RpcBlockConfig,
    ) -> SurfpoolResult<UiConfirmedBlock> {
        let transaction_details = config.transaction_details.unwrap_or_default();
        // Signatures mode answers from the block header, so a missing tx record
        // cannot drop a signature and no transaction is loaded.
        let transactions = match transaction_details {
            TransactionDetails::None | TransactionDetails::Signatures => vec![],
            TransactionDetails::Full | TransactionDetails::Accounts => block
                .signatures
                .iter()
                .filter_map(|sig| self.transactions.get(&sig.to_string()).ok().flatten())
                .filter_map(SurfnetTransactionStatus::as_processed)
                .map(|(tx, _)| {
                    solana_transaction_status::TransactionWithStatusMeta::Complete(tx.into())
                })
                .collect(),
        };

        let signatures = matches!(transaction_details, TransactionDetails::Signatures)
            .then(|| block.signatures.iter().map(ToString::to_string).collect());
        let mut block = ConfirmedBlock {
            previous_blockhash: block.previous_blockhash,
            blockhash: block.hash,
            parent_slot: block.parent_slot,
            transactions,
            rewards: vec![],
            num_partitions: None,
            block_time: Some(block.block_time),
            block_height: Some(block.block_height),
        }
        .encode_with_options(
            config.encoding.unwrap_or(UiTransactionEncoding::Json),
            BlockEncodingOptions {
                transaction_details,
                show_rewards: config.rewards.unwrap_or(true),
                max_supported_transaction_version: config.max_supported_transaction_version,
            },
        )?;
        block.signatures = signatures;
        Ok(block)
    }

    /// Gets all accounts owned by a specific program ID from the account registry.
    ///
    /// # Arguments
    ///
    /// * `program_id` - The program ID to search for owned accounts.
    ///
    /// # Returns
    ///
    /// * A vector of (account_pubkey, account) tuples for all accounts owned by the program.
    pub fn get_account_owned_by(
        &self,
        program_id: &Pubkey,
    ) -> SurfpoolResult<Vec<(Pubkey, Account)>> {
        let account_pubkeys = self
            .accounts_by_owner
            .get(&program_id.to_string())
            .ok()
            .flatten()
            .unwrap_or_default();

        account_pubkeys
            .iter()
            .filter_map(|pk_str| {
                let pk = Pubkey::from_str(pk_str).ok()?;
                self.get_account(&pk)
                    .map(|res| res.map(|account| (pk, account.clone())))
                    .transpose()
            })
            .collect::<Result<Vec<_>, SurfpoolError>>()
    }

    fn get_additional_data(
        &self,
        pubkey: &Pubkey,
        token_mint: Option<Pubkey>,
        slot: Slot,
    ) -> Option<AccountAdditionalDataV3> {
        let token_mint = if let Some(mint) = token_mint {
            Some(mint)
        } else {
            self.token_accounts
                .get(&pubkey.to_string())
                .ok()
                .flatten()
                .map(|ta| ta.mint())
        };

        token_mint
            .and_then(|mint| self.mint_additional_data(&mint, slot))
            .map(|data| AccountAdditionalDataV3 {
                spl_token_additional_data: Some(data),
            })
    }

    /// The UI-amount inputs of `mint` as of `slot`, with the rate-based extensions evaluated at
    /// that block's clock like Agave's `get_additional_mint_data`. The cache holds the live
    /// mint, so a mint written since `slot` is parsed from its saved version.
    pub fn mint_additional_data(
        &self,
        mint: &Pubkey,
        slot: Slot,
    ) -> Option<SplTokenAdditionalDataV2> {
        // Like the cached lookup below, a storage error reads as no mint data.
        let now = self.clock_at(slot).ok()?.unix_timestamp;
        if let Some(saved) = self.saved_version(mint, slot).ok()? {
            return spl_token_additional_data(&saved?.data, now);
        }
        let cached: AccountAdditionalDataV3 = self
            .account_associated_data
            .get(&mint.to_string())
            .ok()
            .flatten()?
            .try_into()
            .ok()?;
        let mut data = cached.spl_token_additional_data?;
        if let Some((_, ts)) = data.interest_bearing_config.as_mut() {
            *ts = now;
        }
        if let Some((_, ts)) = data.scaled_ui_amount_config.as_mut() {
            *ts = now;
        }
        Some(data)
    }

    /// The mint of `account`, if its data is a token account. Unlike the live index, it also
    /// knows a version a read rewound to.
    pub fn token_account_mint(account: &Account) -> Option<Pubkey> {
        is_supported_token_program(&account.owner)
            .then(|| TokenAccount::unpack(&account.data).ok())?
            .map(|token_account| token_account.mint())
    }

    /// `account` keyed and encoded as a read at `slot` returns it.
    pub fn account_to_rpc_keyed_account<T: ReadableAccount>(
        &self,
        pubkey: &Pubkey,
        account: &T,
        config: &RpcAccountInfoConfig,
        token_mint: Option<Pubkey>,
        slot: Slot,
    ) -> RpcKeyedAccount {
        let additional_data = self.get_additional_data(pubkey, token_mint, slot);

        RpcKeyedAccount {
            pubkey: pubkey.to_string(),
            account: self.encode_ui_account(
                pubkey,
                account,
                config.encoding.unwrap_or(UiAccountEncoding::Base64),
                additional_data,
                config.data_slice,
            ),
        }
    }

    /// The live `token_accounts` of an index scan, rewound to `read`'s slot and encoded: the
    /// ones `filter` keeps, plus the accounts written since whose version at that slot is a token
    /// account that `belongs` to the scan.
    pub fn token_accounts_at(
        &self,
        read: ReadSlot,
        token_accounts: Vec<(Pubkey, TokenAccount)>,
        filter: &TokenAccountsFilter,
        config: &RpcAccountInfoConfig,
        belongs: impl Fn(&TokenAccount) -> bool,
    ) -> SurfpoolResult<RpcResponse<Vec<RpcKeyedAccount>>> {
        let mut accounts = token_accounts
            .into_iter()
            .filter_map(|(pubkey, token_account)| {
                let account = self.get_account(&pubkey).transpose()?;
                Some(account.map(|account| (pubkey, (token_account, account))))
            })
            .collect::<SurfpoolResult<Vec<_>>>()?;
        self.restore_accounts_at_slot(read.slot(), &mut accounts, |account| {
            if !is_supported_token_program(&account.owner) {
                return None;
            }
            let token_account = TokenAccount::unpack(&account.data).ok()?;
            belongs(&token_account).then(|| (token_account, account.clone()))
        })?;
        let keyed_accounts = accounts
            .iter()
            .filter(|(_, (token_account, account))| match filter {
                TokenAccountsFilter::Mint(mint) => token_account.mint() == *mint,
                TokenAccountsFilter::ProgramId(program_id) => account.owner == *program_id,
            })
            .map(|(pubkey, (token_account, account))| {
                self.account_to_rpc_keyed_account(
                    pubkey,
                    account,
                    config,
                    Some(token_account.mint()),
                    read.slot(),
                )
            })
            .collect();
        Ok(read.respond(keyed_accounts))
    }

    /// Gets all token accounts that have delegated authority to a specific delegate.
    ///
    /// # Arguments
    ///
    /// * `delegate` - The delegate pubkey to search for token accounts that have granted authority.
    ///
    /// # Returns
    ///
    /// * A vector of (account_pubkey, token_account) tuples for all token accounts delegated to the specified delegate.
    pub fn get_token_accounts_by_delegate(&self, delegate: &Pubkey) -> Vec<(Pubkey, TokenAccount)> {
        if let Some(account_pubkeys) = self
            .token_accounts_by_delegate
            .get(&delegate.to_string())
            .ok()
            .flatten()
        {
            account_pubkeys
                .iter()
                .filter_map(|pk_str| {
                    let pk = Pubkey::from_str(pk_str).ok()?;
                    self.token_accounts
                        .get(pk_str)
                        .ok()
                        .flatten()
                        .map(|ta| (pk, ta))
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Gets all token accounts owned by a specific owner.
    ///
    /// # Arguments
    ///
    /// * `owner` - The owner pubkey to search for token accounts.
    ///
    /// # Returns
    ///
    /// * A vector of (account_pubkey, token_account) tuples for all token accounts owned by the specified owner.
    pub fn get_parsed_token_accounts_by_owner(
        &self,
        owner: &Pubkey,
    ) -> Vec<(Pubkey, TokenAccount)> {
        if let Some(account_pubkeys) = self
            .token_accounts_by_owner
            .get(&owner.to_string())
            .ok()
            .flatten()
        {
            account_pubkeys
                .iter()
                .filter_map(|pk_str| {
                    let pk = Pubkey::from_str(pk_str).ok()?;
                    self.token_accounts
                        .get(pk_str)
                        .ok()
                        .flatten()
                        .map(|ta| (pk, ta))
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    pub fn get_token_accounts_by_owner(
        &self,
        owner: &Pubkey,
    ) -> SurfpoolResult<Vec<(Pubkey, Account)>> {
        let account_pubkeys = self
            .token_accounts_by_owner
            .get(&owner.to_string())
            .ok()
            .flatten()
            .unwrap_or_default();

        account_pubkeys
            .iter()
            .filter_map(|pk_str| {
                let pk = Pubkey::from_str(pk_str).ok()?;
                self.get_account(&pk)
                    .map(|res| res.map(|account| (pk, account.clone())))
                    .transpose()
            })
            .collect::<Result<Vec<_>, SurfpoolError>>()
    }

    /// Gets all token accounts for a specific mint (token type).
    ///
    /// # Arguments
    ///
    /// * `mint` - The mint pubkey to search for token accounts.
    ///
    /// # Returns
    ///
    /// * A vector of (account_pubkey, token_account) tuples for all token accounts of the specified mint.
    pub fn get_token_accounts_by_mint(&self, mint: &Pubkey) -> Vec<(Pubkey, TokenAccount)> {
        if let Some(account_pubkeys) = self
            .token_accounts_by_mint
            .get(&mint.to_string())
            .ok()
            .flatten()
        {
            account_pubkeys
                .iter()
                .filter_map(|pk_str| {
                    let pk = Pubkey::from_str(pk_str).ok()?;
                    self.token_accounts
                        .get(pk_str)
                        .ok()
                        .flatten()
                        .map(|ta| (pk, ta))
                })
                .collect()
        } else {
            Vec::new()
        }
    }

    pub fn subscribe_for_slot_updates(&mut self) -> Receiver<SlotInfo> {
        let (tx, rx) = unbounded();
        self.slot_subscriptions.push(tx);
        rx
    }

    pub fn notify_slot_subscribers(&mut self, slot: Slot, parent: Slot, root: Slot) {
        if self.slot_subscriptions.is_empty() {
            return;
        }
        self.slot_subscriptions
            .retain(|tx| tx.send(SlotInfo { slot, parent, root }).is_ok());
        self.subscription_wake.notify_waiters();
    }

    /// Registers a new sender for `slotsUpdatesSubscribe` notifications and
    /// returns the matching receiver.
    ///
    /// The returned channel will receive every tagged `SlotUpdate` produced
    /// by [`Self::notify_slots_updates_subscribers`] until the receiver is
    /// dropped (at which point the SVM will self-prune the sender on the
    /// next notification).
    pub fn subscribe_for_slots_updates(&mut self) -> Receiver<Arc<SlotUpdate>> {
        let (tx, rx) = unbounded();
        self.slots_updates_subscriptions.push(tx);
        rx
    }

    /// Fan-out a tagged `SlotUpdate` to every active
    /// `slotsUpdatesSubscribe` subscriber. The update is allocated once and
    /// shared via `Arc` across all senders. Disconnected receivers cause
    /// their sender to be pruned, mirroring the cleanup pattern used by
    /// [`Self::notify_slot_subscribers`].
    pub fn notify_slots_updates_subscribers(&mut self, update: SlotUpdate) {
        if self.slots_updates_subscriptions.is_empty() {
            return;
        }
        let arc = Arc::new(update);
        self.slots_updates_subscriptions
            .retain(|tx| tx.send(arc.clone()).is_ok());
        self.subscription_wake.notify_waiters();
    }

    /// Sends a slot status to Geyser plugins and mirrors it to `slotsUpdatesSubscribe`, so the
    /// two streams can't disagree.
    fn emit_slot_status(
        &mut self,
        slot: Slot,
        parent: Option<Slot>,
        status: GeyserSlotStatus,
        timestamp: u64,
    ) {
        let update = match status {
            GeyserSlotStatus::CreatedBank => Some(SlotUpdate::CreatedBank {
                slot,
                parent: parent.unwrap_or_default(),
                timestamp,
            }),
            GeyserSlotStatus::Processed => None,
            GeyserSlotStatus::Confirmed => {
                Some(SlotUpdate::OptimisticConfirmation { slot, timestamp })
            }
            GeyserSlotStatus::Rooted => Some(SlotUpdate::Root { slot, timestamp }),
            GeyserSlotStatus::Completed => Some(SlotUpdate::Completed { slot, timestamp }),
        };
        self.geyser_events_tx
            .send(GeyserEvent::UpdateSlotStatus {
                slot,
                parent,
                status,
            })
            .ok();
        if let Some(update) = update {
            self.notify_slots_updates_subscribers(update);
        }
    }

    /// Announces the open slot on its parent block, as Agave does when it creates the slot's
    /// bank: at startup, after each block, after a time travel and a reset. A skipped slot gets
    /// none. Geyser first receives the Clock and SlotHashes sysvars as the open slot's account
    /// writes, as Agave writes them while it creates the bank.
    pub fn announce_open_slot(&mut self) {
        let slot = self.get_latest_absolute_slot();
        let parent = self.parent_slot(slot);
        let root = self.slot_for_commitment(&CommitmentConfig::finalized());
        self.notify_slot_subscribers(slot, parent, root);
        self.stream_sysvars(
            slot,
            [
                solana_sdk_ids::sysvar::clock::ID,
                solana_sdk_ids::sysvar::slot_hashes::ID,
            ],
        );
        let timestamp = Utc::now().timestamp_millis().max(0) as u64;
        self.emit_slot_status(slot, Some(parent), GeyserSlotStatus::CreatedBank, timestamp);
    }

    /// Sends the current accounts of `sysvars` to Geyser plugins as account writes in `slot`.
    fn stream_sysvars(&mut self, slot: Slot, sysvars: [Pubkey; 2]) {
        for pubkey in sysvars {
            let Some(account) = self.inner.get_account_no_db(&pubkey) else {
                continue;
            };
            let write_version = self.increment_write_version();
            self.geyser_events_tx
                .send(GeyserEvent::UpdateAccount(
                    GeyserAccountUpdate::block_update(pubkey, account, slot, write_version),
                ))
                .ok();
        }
    }

    pub fn write_simulated_profile_result(
        &mut self,
        uuid: Uuid,
        tag: Option<String>,
        profile_result: KeyedProfileResult,
    ) -> SurfpoolResult<()> {
        self.simulated_transaction_profiles
            .store(uuid.to_string(), profile_result)?;

        let tag = tag.unwrap_or_else(|| uuid.to_string());
        let mut tags = self
            .profile_tag_map
            .get(&tag)
            .ok()
            .flatten()
            .unwrap_or_default();
        tags.push(UuidOrSignature::Uuid(uuid));
        self.profile_tag_map.store(tag, tags)?;
        Ok(())
    }

    pub fn write_executed_profile_result(
        &mut self,
        signature: Signature,
        profile_result: KeyedProfileResult,
    ) -> SurfpoolResult<()> {
        self.executed_transaction_profiles
            .store(signature.to_string(), profile_result)?;
        let tag = signature.to_string();
        let mut tags = self
            .profile_tag_map
            .get(&tag)
            .ok()
            .flatten()
            .unwrap_or_default();
        tags.push(UuidOrSignature::Signature(signature));
        self.profile_tag_map.store(tag, tags)?;
        Ok(())
    }

    pub fn subscribe_for_logs_updates(
        &mut self,
        commitment_level: &CommitmentLevel,
        filter: &RpcTransactionLogsFilter,
    ) -> Receiver<(Slot, RpcLogsResponse)> {
        let (tx, rx) = unbounded();
        self.logs_subscriptions
            .push((*commitment_level, filter.clone(), tx));
        rx
    }

    pub fn notify_logs_subscribers(
        &mut self,
        signature: &Signature,
        err: Option<TransactionError>,
        logs: Vec<String>,
        commitment_level: CommitmentLevel,
    ) {
        for (expected_level, filter, tx) in self.logs_subscriptions.iter() {
            if !expected_level.eq(&commitment_level) {
                continue; // Skip if commitment level is not expected
            }

            let should_notify = match filter {
                RpcTransactionLogsFilter::All | RpcTransactionLogsFilter::AllWithVotes => true,

                RpcTransactionLogsFilter::Mentions(mentioned_accounts) => {
                    // Get the tx accounts including loaded addresses
                    let transaction_accounts =
                        if let Some(SurfnetTransactionStatus::Processed(tx_data)) =
                            self.transactions.get(&signature.to_string()).ok().flatten()
                        {
                            let (tx_meta, _) = tx_data.as_ref();
                            let mut accounts =
                                tx_meta.transaction.message.static_account_keys().to_vec();

                            accounts.extend(&tx_meta.meta.loaded_addresses.writable);
                            accounts.extend(&tx_meta.meta.loaded_addresses.readonly);
                            Some(accounts)
                        } else {
                            None
                        };

                    let Some(accounts) = transaction_accounts else {
                        continue;
                    };

                    mentioned_accounts.iter().any(|filtered_acc| {
                        if let Ok(filtered_pubkey) = Pubkey::from_str(&filtered_acc) {
                            accounts.contains(&filtered_pubkey)
                        } else {
                            false
                        }
                    })
                }
            };

            if should_notify {
                let message = RpcLogsResponse {
                    signature: signature.to_string(),
                    err: err.clone().map(|e| e.into()),
                    logs: logs.clone(),
                };
                let _ = tx.send((self.get_latest_absolute_slot(), message));
                self.subscription_wake.notify_waiters();
            }
        }
    }

    pub fn subscribe_for_block_updates(
        &mut self,
        commitment_level: CommitmentLevel,
        mentions: Option<Pubkey>,
        config: RpcBlockConfig,
    ) -> Arc<Receiver<RpcBlockUpdate>> {
        let (tx, rx) = unbounded();
        let rx = Arc::new(rx);
        self.block_subscriptions.push((
            commitment_level,
            mentions,
            config,
            tx,
            Arc::downgrade(&rx),
        ));
        rx
    }

    /// Sends the block at `slot` to the `blockSubscribe` subscribers at `commitment_level`,
    /// encoded as getBlock answers it. A subscriber to the blocks that mention an account gets
    /// only the transactions that do, and no notification for a block where none do.
    fn notify_block_subscribers(&mut self, slot: Slot, commitment_level: CommitmentLevel) {
        if self.block_subscriptions.is_empty() {
            return;
        }
        let Ok(Some(block)) = self.get_block_or_reconstruct(slot) else {
            return;
        };
        let mentions = |signature: &Signature, account: &Pubkey| {
            let Ok(Some(status)) = self.transactions.get(&signature.to_string()) else {
                return false;
            };
            status.as_processed().is_some_and(|(tx, _)| {
                let loaded = &tx.meta.loaded_addresses;
                tx.transaction
                    .message
                    .static_account_keys()
                    .iter()
                    .chain(&loaded.writable)
                    .chain(&loaded.readonly)
                    .any(|key| key == account)
            })
        };
        let subscriptions = std::mem::take(&mut self.block_subscriptions);
        self.block_subscriptions = subscriptions
            .into_iter()
            .filter(|(level, account, config, tx, rx)| {
                if rx.strong_count() == 0 {
                    return false;
                }
                if *level != commitment_level {
                    return true;
                }
                let mut block = block.clone();
                if let Some(account) = account {
                    block
                        .signatures
                        .retain(|signature| mentions(signature, account));
                    if block.signatures.is_empty() {
                        return true;
                    }
                }
                let update = match self.encode_block(block, config) {
                    Ok(block) => RpcBlockUpdate {
                        slot,
                        block: Some(block),
                        err: None,
                    },
                    Err(_) => RpcBlockUpdate {
                        slot,
                        block: None,
                        err: Some(RpcBlockUpdateError::BlockStoreError),
                    },
                };
                tx.send(update).is_ok()
            })
            .collect();
        self.subscription_wake.notify_waiters();
    }

    /// Registers a snapshot subscription and returns a sender and receiver for notifications.
    /// The actual import logic should be handled by the caller (SurfnetSvmLocker).
    pub fn register_snapshot_subscription(
        &mut self,
    ) -> (
        Sender<super::SnapshotImportNotification>,
        Receiver<super::SnapshotImportNotification>,
    ) {
        let (tx, rx) = unbounded();
        self.snapshot_subscriptions.push(tx.clone());
        (tx, rx)
    }

    /// Downloads a JSON account snapshot from `snapshot_url` and parses it.
    ///
    /// Fails if the server returns a non-success status, takes longer than
    /// 10 seconds to connect or 5 minutes to finish, or sends a body larger
    /// than 256 MiB.
    pub async fn fetch_snapshot_from_url(
        snapshot_url: &str,
    ) -> Result<
        std::collections::BTreeMap<String, Option<surfpool_types::AccountSnapshot>>,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        Self::fetch_snapshot_from_url_with_limit(snapshot_url, MAX_SNAPSHOT_DOWNLOAD_BYTES).await
    }

    async fn fetch_snapshot_from_url_with_limit(
        snapshot_url: &str,
        max_bytes: usize,
    ) -> Result<
        std::collections::BTreeMap<String, Option<surfpool_types::AccountSnapshot>>,
        Box<dyn std::error::Error + Send + Sync>,
    > {
        let client = reqwest::Client::builder()
            .connect_timeout(SNAPSHOT_CONNECT_TIMEOUT)
            .timeout(SNAPSHOT_DOWNLOAD_TIMEOUT)
            .build()?;
        let mut response = client.get(snapshot_url).send().await?.error_for_status()?;

        let too_large = || format!("snapshot exceeds the {max_bytes}-byte download limit");
        // Content-Length is only an early rejection; the streamed byte count
        // below is what enforces the limit.
        let declared_len = response.content_length();
        if declared_len.is_some_and(|len| len > max_bytes as u64) {
            return Err(too_large().into());
        }
        let mut body = Vec::with_capacity(declared_len.unwrap_or(0) as usize);
        while let Some(chunk) = response.chunk().await? {
            if body.len() + chunk.len() > max_bytes {
                return Err(too_large().into());
            }
            body.extend_from_slice(&chunk);
        }

        let snapshot: std::collections::BTreeMap<String, Option<surfpool_types::AccountSnapshot>> =
            serde_json::from_slice(&body)?;

        Ok(snapshot)
    }

    pub fn register_idl(&mut self, idl: Idl, slot: Option<Slot>) -> SurfpoolResult<()> {
        let slot = slot.unwrap_or(self.latest_epoch_info.absolute_slot);
        let program_id = Pubkey::from_str_const(&idl.address);
        let program_id_str = program_id.to_string();
        let mut idl_versions = self
            .registered_idls
            .get(&program_id_str)
            .ok()
            .flatten()
            .unwrap_or_default();
        idl_versions.push(VersionedIdl(slot, idl));
        // Sort by slot descending so the latest IDL is first
        idl_versions.sort_by(|a, b| b.0.cmp(&a.0));
        self.registered_idls.store(program_id_str, idl_versions)?;
        Ok(())
    }

    /// The latest IDL registered for `address` at or before `slot`, or at or before the latest
    /// slot when `slot` is `None`.
    pub fn get_idl(&self, address: &Pubkey, slot: Option<Slot>) -> Option<Idl> {
        let query_slot = slot.unwrap_or_else(|| self.get_latest_absolute_slot());
        self.registered_idls
            .get(&address.to_string())
            .ok()
            .flatten()
            .and_then(|idl_versions| {
                idl_versions
                    .into_iter()
                    .filter(|VersionedIdl(s, _)| *s <= query_slot)
                    .max()
                    .map(|VersionedIdl(_, idl)| idl)
            })
    }

    /// The text of `err`, naming the program error behind it when the program's registered IDL,
    /// its Anchor error log or a built-in error table knows the code.
    pub fn describe_transaction_error(&self, err: &TransactionError, logs: &[String]) -> String {
        program_errors::describe_transaction_error(err, logs, |program| self.get_idl(program, None))
    }

    fn encode_ui_account_profile_state(
        &self,
        pubkey: &Pubkey,
        account_profile_state: AccountProfileState,
        encoding: &UiAccountEncoding,
    ) -> UiAccountProfileState {
        let additional_data =
            self.get_additional_data(pubkey, None, self.get_latest_absolute_slot());

        match account_profile_state {
            AccountProfileState::Readonly => UiAccountProfileState::Readonly,
            AccountProfileState::Writable(account_change) => {
                let change = match account_change {
                    AccountChange::Create(account) => UiAccountChange::Create(
                        self.encode_ui_account(pubkey, &account, *encoding, additional_data, None),
                    ),
                    AccountChange::Update(account_before, account_after) => {
                        UiAccountChange::Update(
                            self.encode_ui_account(
                                pubkey,
                                &account_before,
                                *encoding,
                                additional_data,
                                None,
                            ),
                            self.encode_ui_account(
                                pubkey,
                                &account_after,
                                *encoding,
                                additional_data,
                                None,
                            ),
                        )
                    }
                    AccountChange::Delete(account) => UiAccountChange::Delete(
                        self.encode_ui_account(pubkey, &account, *encoding, additional_data, None),
                    ),
                    AccountChange::Unchanged(account) => {
                        UiAccountChange::Unchanged(account.map(|account| {
                            self.encode_ui_account(
                                pubkey,
                                &account,
                                *encoding,
                                additional_data,
                                None,
                            )
                        }))
                    }
                };
                UiAccountProfileState::Writable(change)
            }
        }
    }

    fn encode_ui_profile_result(
        &self,
        profile_result: ProfileResult,
        readonly_accounts: &[Pubkey],
        encoding: &UiAccountEncoding,
    ) -> UiProfileResult {
        let ProfileResult {
            pre_execution_capture,
            post_execution_capture,
            compute_units_consumed,
            log_messages,
            error_message,
        } = profile_result;

        let account_states = pre_execution_capture
            .into_iter()
            .zip(post_execution_capture)
            .map(|((pubkey, pre_account), (_, post_account))| {
                // if pubkey != post {
                //     panic!(
                //         "Pre-execution pubkey {} does not match post-execution pubkey {}",
                //         pubkey, post
                //     );
                // }
                let state =
                    AccountProfileState::new(pubkey, pre_account, post_account, readonly_accounts);
                (
                    pubkey,
                    self.encode_ui_account_profile_state(&pubkey, state, encoding),
                )
            })
            .collect::<IndexMap<Pubkey, UiAccountProfileState>>();

        UiProfileResult {
            account_states,
            compute_units_consumed,
            log_messages,
            error_message,
        }
    }

    pub fn encode_ui_keyed_profile_result(
        &self,
        keyed_profile_result: KeyedProfileResult,
        config: &RpcProfileResultConfig,
    ) -> UiKeyedProfileResult {
        let KeyedProfileResult {
            slot,
            key,
            instruction_profiles,
            transaction_profile,
            readonly_account_states,
        } = keyed_profile_result;

        let encoding = config.encoding.unwrap_or(UiAccountEncoding::JsonParsed);

        let readonly_accounts = readonly_account_states.keys().cloned().collect::<Vec<_>>();

        let default = RpcProfileDepth::default();
        let instruction_profiles = match *config.depth.as_ref().unwrap_or(&default) {
            RpcProfileDepth::Transaction => None,
            RpcProfileDepth::Instruction => instruction_profiles.map(|instruction_profiles| {
                instruction_profiles
                    .into_iter()
                    .map(|p| self.encode_ui_profile_result(p, &readonly_accounts, &encoding))
                    .collect()
            }),
        };

        let transaction_profile =
            self.encode_ui_profile_result(transaction_profile, &readonly_accounts, &encoding);

        let readonly_account_states = readonly_account_states
            .into_iter()
            .map(|(pubkey, account)| {
                let account = self.encode_ui_account(&pubkey, &account, encoding, None, None);
                (pubkey, account)
            })
            .collect();

        UiKeyedProfileResult {
            slot,
            key,
            instruction_profiles,
            transaction_profile,
            readonly_account_states,
        }
    }

    pub fn encode_ui_account<T: ReadableAccount>(
        &self,
        pubkey: &Pubkey,
        account: &T,
        encoding: UiAccountEncoding,
        additional_data: Option<AccountAdditionalDataV3>,
        data_slice_config: Option<UiDataSliceConfig>,
    ) -> UiAccount {
        let owner_program_id = account.owner();
        let data = account.data();

        if encoding == UiAccountEncoding::JsonParsed {
            if let Ok(Some(registered_idls)) =
                self.registered_idls.get(&owner_program_id.to_string())
            {
                let filter_slot = self.latest_epoch_info.absolute_slot;
                // IDLs are stored sorted by slot descending (most recent first)
                let ordered_available_idls = registered_idls
                    .iter()
                    // only get IDLs that are active (their slot is before the latest slot)
                    .filter_map(|VersionedIdl(slot, idl)| {
                        if *slot <= filter_slot {
                            Some(idl)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>();

                // if we have none in this loop, it means the only IDLs registered for this pubkey are for a
                // future slot, for some reason. if we have some, we'll try each one in this loop, starting
                // with the most recent one, to see if the account data can be parsed to the IDL type
                for idl in &ordered_available_idls {
                    // If we have a valid IDL, use it to parse the account data
                    if let Ok(matching_account) = resolve_idl_account_for_data(idl, data) {
                        // If we found a matching account, we can look up the type to parse the account
                        if let Some(account_type) =
                            idl.types.iter().find(|t| t.name == matching_account.name)
                        {
                            // If we found a matching account type, we can use it to parse the account data
                            let rest = &data[matching_account.discriminator.len()..];
                            // Zero-filled tail is allocated-but-unused space; any other leftover means the wrong type.
                            if let Some((parsed_value, _)) =
                                decode_account_body(account_type, &idl.types, rest)
                                    .ok()
                                    .filter(|(_, leftover)| leftover.iter().all(|b| *b == 0))
                            {
                                return UiAccount {
                                    lamports: account.lamports(),
                                    data: UiAccountData::Json(ParsedAccount {
                                        program: idl
                                            .metadata
                                            .name
                                            .to_string()
                                            .to_case(convert_case::Case::Kebab),
                                        parsed: parsed_value
                                            .to_json(Some(&get_txtx_value_json_converters())),
                                        space: data.len() as u64,
                                    }),
                                    owner: owner_program_id.to_string(),
                                    executable: account.executable(),
                                    rent_epoch: account.rent_epoch(),
                                    space: Some(data.len() as u64),
                                };
                            }
                        }
                    }
                }
            }
        }

        // Fall back to the default encoding
        encode_ui_account(
            pubkey,
            account,
            encoding,
            additional_data,
            data_slice_config,
        )
    }

    pub fn get_account(&self, pubkey: &Pubkey) -> SurfpoolResult<Option<Account>> {
        self.inner.get_account(pubkey)
    }

    pub fn get_all_accounts(&self) -> SurfpoolResult<Vec<(Pubkey, AccountSharedData)>> {
        self.inner.get_all_accounts()
    }

    pub fn get_transaction(
        &self,
        signature: &Signature,
    ) -> SurfpoolResult<Option<SurfnetTransactionStatus>> {
        Ok(self.transactions.get(&signature.to_string())?)
    }

    pub fn start_runbook_execution(&mut self, runbook_id: String) {
        self.runbook_executions
            .push(RunbookExecutionStatusReport::new(runbook_id));
    }

    pub fn seal_startup_plan(
        &mut self,
        tasks: Vec<SurfnetStartupTask>,
    ) -> Result<(), StartupError> {
        self.startup_status.seal_plan(tasks)?;
        self.publish_startup_status();
        Ok(())
    }

    pub fn fail_startup_planning(&mut self, error: String) -> Result<(), StartupError> {
        self.startup_status.fail_planning(error)?;
        self.publish_startup_status();
        Ok(())
    }

    pub fn start_startup_task(&mut self, task: SurfnetStartupTask) -> Result<(), StartupError> {
        self.startup_status.start_task(task)?;
        self.publish_startup_status();
        Ok(())
    }

    pub fn complete_startup_task(
        &mut self,
        task: SurfnetStartupTask,
        result: Result<(), String>,
    ) -> Result<(), StartupError> {
        match result {
            Ok(()) => self.startup_status.complete_task(task)?,
            Err(error) => self.startup_status.fail_task(task, error)?,
        }
        self.publish_startup_status();
        Ok(())
    }

    /// The current startup status. Read-only: mutations go through
    /// [`Self::seal_startup_plan`] and its sibling wrappers so that every
    /// accepted transition is published.
    pub fn startup_status(&self) -> &SurfnetStartupStatus {
        &self.startup_status
    }

    /// Subscribes to startup lifecycle changes. Returns a watch receiver whose
    /// `borrow()` returns the current status and whose `changed()` future
    /// resolves after each accepted transition. Rejected transitions are not
    /// published.
    pub fn subscribe_startup_status(&self) -> tokio::sync::watch::Receiver<SurfnetStartupStatus> {
        self.startup_status_watch_tx.subscribe()
    }

    /// Publishes an accepted transition on both channels: the watch channel
    /// for readers that want the current status, and the event channel for
    /// readers that want the sequence.
    fn publish_startup_status(&self) {
        // send_replace rather than send: the status must publish even while no
        // subscriber exists yet, so a late subscriber's first borrow() is current.
        self.startup_status_watch_tx
            .send_replace(self.startup_status.clone());
        self.simnet_events_tx
            .startup_status_changed(self.startup_status.clone());
    }

    pub fn complete_runbook_execution(&mut self, runbook_id: &str, error: Option<Vec<String>>) {
        if let Some(execution) = self
            .runbook_executions
            .iter_mut()
            .find(|e| e.runbook_id.eq(runbook_id) && e.completed_at.is_none())
        {
            execution.mark_completed(error);
        }
    }

    /// Export all accounts to a JSON file suitable for test fixtures
    ///
    /// # Arguments
    /// * `encoding` - The encoding to use for account data (Base64, JsonParsed, etc.)
    ///
    /// # Returns
    /// A BTreeMap of pubkey -> AccountFixture that can be serialized to JSON.
    pub fn export_snapshot(
        &self,
        config: ExportSnapshotConfig,
    ) -> SurfpoolResult<BTreeMap<String, AccountSnapshot>> {
        let mut fixtures = BTreeMap::new();
        let encoding = if config.include_parsed_accounts.unwrap_or_default() {
            UiAccountEncoding::JsonParsed
        } else {
            UiAccountEncoding::Base64
        };
        let filter = config.filter.unwrap_or_default();
        let include_program_accounts = filter.include_program_accounts.unwrap_or(false);
        let include_accounts = filter.include_accounts.unwrap_or_default();
        let exclude_accounts = filter.exclude_accounts.unwrap_or_default();
        let exclude_sysvars = filter.exclude_sysvars.unwrap_or(false);
        let exclude_feature_gates = filter.exclude_feature_gates.unwrap_or(false);

        fn is_program_account(pubkey: &Pubkey) -> bool {
            pubkey == &bpf_loader::id()
                || pubkey == &solana_sdk_ids::bpf_loader_deprecated::id()
                || pubkey == &solana_sdk_ids::bpf_loader_upgradeable::id()
        }

        // Helper function to process an account and add it to fixtures
        let mut process_account = |pubkey: &Pubkey, account: &Account| {
            let is_include_account = include_accounts.iter().any(|k| k.eq(&pubkey.to_string()));
            let is_exclude_account = exclude_accounts.iter().any(|k| k.eq(&pubkey.to_string()));
            let is_program_account = is_program_account(&account.owner);
            if is_exclude_account
                || ((is_program_account && !include_program_accounts) && !is_include_account)
            {
                return;
            }
            if !is_include_account {
                if exclude_sysvars && account.owner == solana_sdk_ids::sysvar::id() {
                    return;
                }
                if exclude_feature_gates && agave_feature_set::FEATURE_NAMES.contains_key(pubkey) {
                    return;
                }
            }

            // For token accounts, we need to provide the mint additional data
            let mint = if is_supported_token_program(&account.owner) {
                TokenAccount::unpack(&account.data).map_or(*pubkey, |t| t.mint())
            } else {
                *pubkey
            };
            let additional_data = self
                .mint_additional_data(&mint, self.get_latest_absolute_slot())
                .map(|data| AccountAdditionalDataV3 {
                    spl_token_additional_data: Some(data),
                });

            let ui_account =
                self.encode_ui_account(pubkey, account, encoding, additional_data, None);

            let (base64, parsed_data) = match ui_account.data {
                UiAccountData::Json(parsed_account) => {
                    (BASE64_STANDARD.encode(account.data()), Some(parsed_account))
                }
                UiAccountData::Binary(base64, _) => (base64, None),
                UiAccountData::LegacyBinary(_) => unreachable!(),
            };

            let account_snapshot = AccountSnapshot::new(
                account.lamports,
                account.owner.to_string(),
                account.executable,
                account.rent_epoch,
                base64,
                parsed_data,
            );

            fixtures.insert(pubkey.to_string(), account_snapshot);
        };

        match &config.scope {
            ExportSnapshotScope::Network => {
                // Export all network accounts (current behavior)
                for (pubkey, account_shared_data) in self.get_all_accounts()? {
                    let account = Account::from(account_shared_data.clone());
                    process_account(&pubkey, &account);
                }
            }
            ExportSnapshotScope::PreTransaction(signature_str) => {
                // Export accounts from a specific transaction's pre-execution state
                if let Ok(signature) = Signature::from_str(signature_str) {
                    if let Ok(Some(profile)) = self
                        .executed_transaction_profiles
                        .get(&signature.to_string())
                    {
                        // Collect accounts from pre-execution capture only
                        // This gives us the account state BEFORE the transaction executed
                        for (pubkey, account_opt) in
                            &profile.transaction_profile.pre_execution_capture
                        {
                            if let Some(account) = account_opt {
                                process_account(pubkey, account);
                            }
                        }

                        // Also collect readonly account states (these don't change)
                        for (pubkey, account) in &profile.readonly_account_states {
                            process_account(pubkey, account);
                        }
                    }
                }
            }
        }

        Ok(fixtures)
    }

    /// Calls every scenario script due at the slot that just opened, in registration order.
    /// A script's account writes land before the next script runs; the overrides it queues join
    /// the slot's scheduled ones, which [`Self::materialize_overrides`] applies next. A script
    /// that fails, or a write that does, is reported and never stops the slot.
    pub fn run_scenario_scripts(&mut self) {
        if self.scenario_scripts.is_empty() {
            return;
        }
        let slot = self.latest_epoch_info.absolute_slot;
        // The scripts read `self`, so they leave it for the calls.
        let mut scripts = std::mem::take(&mut self.scenario_scripts);
        scripts.retire(slot);
        for index in 0..scripts.len() {
            if let Some(run) = scripts.run_at(index, self, slot) {
                self.apply_script_run(run, slot);
            }
        }
        self.scenario_scripts = scripts;
    }

    fn apply_script_run(&mut self, run: crate::scenarios::script::ScriptRun, slot: Slot) {
        use crate::scenarios::script::Action;

        for line in run.logs {
            self.simnet_events_tx
                .info(format!("[{}] {}", run.name, line));
        }
        if let Some(error) = run.error {
            let disabled = if run.disabled {
                " (script disabled)"
            } else {
                ""
            };
            self.simnet_events_tx.warn(format!(
                "Scenario script {} failed at slot {}{}: {}",
                run.name, slot, disabled, error
            ));
            return;
        }
        let mut queued = Vec::new();
        for action in run.actions {
            match action {
                Action::Override(instance) => queued.push(*instance),
                Action::SetAccount(pubkey, account) => {
                    // As a scheduled override's write: Geyser plugins hear of it too.
                    if let Err(e) = self.set_scenario_override_account(&pubkey, account, slot) {
                        self.simnet_events_tx.warn(format!(
                            "Scenario script {} could not write {} at slot {}: {}",
                            run.name, pubkey, slot, e
                        ));
                    }
                }
            }
        }
        if queued.is_empty() {
            return;
        }
        let stored = self.scheduled_overrides.get(&slot).and_then(|scheduled| {
            let mut slot_overrides = scheduled.unwrap_or_default();
            slot_overrides.extend(queued);
            self.scheduled_overrides.store(slot, slot_overrides)
        });
        if let Err(e) = stored {
            self.simnet_events_tx.warn(format!(
                "Scenario script {} could not queue its overrides at slot {}: {}",
                run.name, slot, e
            ));
        }
    }

    /// Registers a scenario for execution by scheduling its overrides and installing its scripts.
    ///
    /// The `slot` parameter is the base slot from which relative override slot heights are calculated.
    /// If not provided, uses the current slot.
    ///
    /// A scenario that is refused changes nothing: its scripts are compiled and its overrides'
    /// slots are checked before any of them is registered, so the scripts already running, some
    /// perhaps under the same ids, go on as they were.
    pub fn register_scenario(
        &mut self,
        scenario: surfpool_types::Scenario,
        slot: Option<Slot>,
    ) -> SurfpoolResult<()> {
        use crate::scenarios::script::ScenarioScripts;

        // Use provided slot or current slot as the base for relative slot heights
        let base_slot = slot.unwrap_or(self.latest_epoch_info.absolute_slot);

        info!(
            "Registering scenario: {} ({}) with {} overrides and {} scripts at base slot {}",
            scenario.name,
            scenario.id,
            scenario.overrides.len(),
            scenario.scripts.len(),
            base_slot
        );

        // Everything that can refuse the scenario, first.
        let mut scheduled = Vec::with_capacity(scenario.overrides.len());
        for override_instance in scenario.overrides {
            let scenario_relative_slot = override_instance.scenario_relative_slot;
            // Both operands are caller-supplied, so the sum has to be checked.
            let absolute_slot = base_slot.checked_add(scenario_relative_slot).ok_or_else(|| {
                SurfpoolError::invalid_params(format!(
                    "Override {} cannot be scheduled: base slot {} plus relative slot {} overflows",
                    override_instance.id, base_slot, scenario_relative_slot
                ))
            })?;
            scheduled.push((absolute_slot, override_instance));
        }
        let scripts = scenario
            .scripts
            .into_iter()
            .map(|script| {
                ScenarioScripts::load(script, base_slot)
                    .map_err(|error| SurfpoolError::invalid_params(error.to_string()))
            })
            .collect::<SurfpoolResult<Vec<_>>>()?;

        // Only storage can fail from here. The scripts go in last, so a scenario whose
        // overrides could not all be stored runs no script against half a schedule.
        for (absolute_slot, override_instance) in scheduled {
            debug!(
                "Scheduling override at absolute slot {} (base {} + relative {})",
                absolute_slot, base_slot, override_instance.scenario_relative_slot
            );

            let mut slot_overrides = self
                .scheduled_overrides
                .get(&absolute_slot)?
                .unwrap_or_default();
            slot_overrides.push(override_instance);
            self.scheduled_overrides
                .store(absolute_slot, slot_overrides)?;
        }
        self.scenario_scripts.install(scripts);

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use agave_feature_set::{
        blake3_syscall_enabled, curve25519_syscall_enabled, disable_fees_sysvar,
        enable_extend_program_checked, enable_loader_v4, enable_sbpf_v1_deployment_and_execution,
        enable_sbpf_v2_deployment_and_execution, enable_sbpf_v3_deployment_and_execution,
        formalize_loaded_transaction_data_size, move_precompile_verification_to_svm,
        raise_cpi_nesting_limit_to_8, stake_raise_minimum_delegation_to_1_sol,
    };
    use base64::{Engine, engine::general_purpose};
    use borsh::BorshSerialize;
    // use test_log::test; // uncomment to get logs from litesvm
    use solana_account::Account;
    use solana_hash::Hash;
    use solana_keypair::Keypair;
    use solana_loader_v3_interface::get_program_data_address;
    use solana_message::VersionedMessage;
    use solana_program_pack::Pack;
    use solana_signer::Signer;
    use solana_system_interface::instruction as system_instruction;
    use solana_transaction::Transaction;
    use solana_transaction_error::TransactionError;
    use spl_token_interface::state::{Account as TokenAccount, AccountState};
    use surfpool_types::ExportSnapshotFilter;
    use test_case::test_case;

    use super::*;
    use crate::{
        storage::tests::TestType,
        surfnet::locker::SurfnetSvmLocker,
        tests::helpers::{UNHEALTHY_OFFSET, canned_rpc, scheduled_override_fixture},
    };

    #[test]
    fn calculate_cost_units_matches_agave_for_a_system_transfer() {
        use solana_cost_model::block_cost_limits::{
            INSTRUCTION_DATA_BYTES_COST, SIGNATURE_COST, WRITE_LOCK_UNITS,
        };
        use solana_program_runtime::execution_budget::DEFAULT_HEAP_COST;

        let (svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let tx: VersionedTransaction = Transaction::new_signed_with_payer(
            &[system_instruction::transfer(&payer.pubkey(), &recipient, 1)],
            Some(&payer.pubkey()),
            &[&payer],
            Hash::new_unique(),
        )
        .into();

        let execution_units = 150;
        let base = execution_units
            + SIGNATURE_COST
            + 2 * WRITE_LOCK_UNITS
            + 12 / INSTRUCTION_DATA_BYTES_COST;
        assert_eq!(
            svm.calculate_cost_units(&tx, execution_units, 0, None),
            Some(base)
        );
        // Loaded account data costs one heap page per started 32 KiB.
        assert_eq!(
            svm.calculate_cost_units(&tx, execution_units, 1, None),
            Some(base + DEFAULT_HEAP_COST)
        );
        assert_eq!(
            svm.calculate_cost_units(&tx, execution_units, 32 * 1024 + 1, None),
            Some(base + 2 * DEFAULT_HEAP_COST)
        );
    }

    /// Keep-alive stamps the open slot with the time its Clock holds. After the slot interval
    /// changes, a time recomputed from the slot applies the new interval to every slot since the
    /// last time anchor and runs ahead of that Clock.
    #[test]
    fn keep_alive_stamps_the_clock_time_after_the_slot_interval_changes() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        for _ in 0..10 {
            svm.confirm_current_block().unwrap();
        }
        svm.slot_time *= 3;
        for _ in 0..10 {
            svm.confirm_current_block().unwrap();
        }

        let slot = svm.get_latest_absolute_slot();
        let clock = svm.inner.get_sysvar::<Clock>();
        assert_eq!(svm.updated_at / 1_000, clock.unix_timestamp as u64);
        let recomputed = svm
            .calculate_block_time_for_slot(slot)
            .saturating_sub(svm.block_time_lag())
            / 1_000;
        assert!(
            recomputed > clock.unix_timestamp as u64,
            "the slot-based time {recomputed} should run ahead of the Clock {}",
            clock.unix_timestamp
        );
    }

    #[test]
    fn startup_status_subscription_tracks_accepted_transitions() {
        use surfpool_types::SurfnetStartupPhase;

        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let mut startup = svm.subscribe_startup_status();
        assert!(!startup.borrow().is_ready());

        svm.seal_startup_plan(vec![SurfnetStartupTask::RemoteAccounts])
            .unwrap();
        assert!(startup.has_changed().unwrap());
        assert_eq!(
            startup.borrow_and_update().phase(),
            SurfnetStartupPhase::CloningRemoteAccounts
        );

        svm.start_startup_task(SurfnetStartupTask::RemoteAccounts)
            .unwrap();
        svm.complete_startup_task(SurfnetStartupTask::RemoteAccounts, Ok(()))
            .unwrap();
        assert!(startup.borrow_and_update().is_ready());

        // Rejected transitions publish nothing.
        assert!(
            svm.start_startup_task(SurfnetStartupTask::RemoteAccounts)
                .is_err()
        );
        assert!(!startup.has_changed().unwrap());
    }

    #[test]
    fn bundle_commit_appends_only_new_queue_entries_and_geyser_indices() {
        let (mut live_svm, _events_rx, geyser_rx) = SurfnetSvm::default();
        let first_recipient = Pubkey::new_unique();
        let second_recipient = Pubkey::new_unique();
        let first = live_svm
            .airdrop(&first_recipient, 1_000_000)
            .expect("initial airdrop should be accepted")
            .expect("initial airdrop should succeed");
        let mut sandbox = live_svm.clone_for_bundle_sandbox();
        let second = sandbox
            .svm
            .airdrop(&second_recipient, 1_000_000)
            .expect("sandbox airdrop should be accepted")
            .expect("sandbox airdrop should succeed");
        let (bundle_status_tx, _bundle_status_rx) = unbounded();

        live_svm
            .commit_sandbox(sandbox, bundle_status_tx)
            .expect("sandbox should commit");

        let queued_signatures = live_svm
            .transactions_queued_for_confirmation
            .iter()
            .map(|(transaction, _, _)| transaction.signatures[0])
            .collect::<Vec<_>>();
        assert_eq!(queued_signatures, vec![first.signature, second.signature]);

        let geyser_indices = geyser_rx
            .try_iter()
            .filter_map(|event| match event {
                GeyserEvent::NotifyTransaction(event) => Some((
                    event.transaction_with_status_meta.transaction.signatures[0],
                    event.index,
                )),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            geyser_indices,
            vec![(first.signature, 0), (second.signature, 1)]
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn bundle_commit_rejects_sandbox_after_live_write_without_slot_change() {
        let (live_svm, _events_rx, geyser_rx) = SurfnetSvm::default();
        let locker = SurfnetSvmLocker::new(live_svm);
        let sandbox = locker.with_svm_reader(|svm| svm.clone_for_bundle_sandbox());
        let slot_before = locker.get_latest_absolute_slot();

        // A cheatcode-style write lands while the bundle executes; the slot does not move.
        let pubkey = Pubkey::new_unique();
        let account = Account {
            lamports: 42,
            ..Default::default()
        };
        let written = account.clone();
        locker
            .with_svm_writer(move |svm| svm.set_account(&pubkey, written))
            .expect("live write should succeed");
        assert_eq!(locker.get_latest_absolute_slot(), slot_before);

        let (bundle_status_tx, _bundle_status_rx) = unbounded();
        let error = locker
            .with_svm_writer(move |svm| svm.commit_sandbox(sandbox, bundle_status_tx))
            .expect_err("stale sandbox must not commit");

        assert!(
            error
                .to_string()
                .contains("does not match live state revision")
        );
        let live_account = locker
            .with_svm_reader(|svm| svm.inner.get_account(&pubkey))
            .expect("account lookup should succeed");
        assert_eq!(live_account, Some(account));
        locker.with_svm_reader(|svm| assert!(svm.transactions_queued_for_confirmation.is_empty()));
        assert!(
            geyser_rx
                .try_iter()
                .all(|event| { !matches!(event, GeyserEvent::NotifyTransaction(_)) })
        );
    }

    /// A Token-2022 vault with a fake extension tail. The forge helper never
    /// unpacks the tail, so its bytes only need to be distinguishable.
    fn token_2022_vault_with_tail(mint: Pubkey) -> (crate::types::TokenAccount, Account) {
        let mut token_account = crate::types::TokenAccount::new(
            &spl_token_2022_interface::id(),
            Pubkey::new_unique(),
            mint,
            None,
        );
        token_account.set_amount(10);
        let mut data = token_account.pack_into_vec();
        data.extend_from_slice(&[2, 1, 2, 3, 4]);
        let account = Account {
            lamports: 2_039_280,
            data,
            owner: spl_token_2022_interface::id(),
            executable: false,
            rent_epoch: 0,
        };
        (token_account, account)
    }

    #[test]
    fn token_account_override_patches_only_the_amount_bytes() {
        let (token_account, account) = token_2022_vault_with_tail(Pubkey::new_unique());
        // Studio clients send u64 values as strings, so the parse path is the contract.
        let account_values = HashMap::from([("amount".to_string(), serde_json::json!("42"))]);

        let patched = forge_token_account_data(&account, token_account, &account_values).unwrap();

        assert_eq!(patched.len(), account.data.len());
        assert_eq!(&patched[64..72], &42u64.to_le_bytes());
        assert_eq!(&patched[..64], &account.data[..64]);
        assert_eq!(&patched[72..], &account.data[72..]);
    }

    fn undiscriminated_idl(bodies: &[(&str, &str)]) -> Idl {
        let accounts: Vec<String> = bodies
            .iter()
            .map(|(name, _)| format!(r#"{{"name":"{name}","discriminator":[]}}"#))
            .collect();
        let types: Vec<String> = bodies
            .iter()
            .map(|(name, fields)| {
                format!(r#"{{"name":"{name}","type":{{"kind":"struct","fields":[{fields}]}}}}"#)
            })
            .collect();

        serde_json::from_str(&format!(
            r#"{{
                "address": "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8",
                "metadata": {{"name": "undiscriminated", "version": "0.1.0", "spec": "0.1.0"}},
                "instructions": [],
                "accounts": [{}],
                "types": [{}]
            }}"#,
            accounts.join(","),
            types.join(",")
        ))
        .expect("synthetic IDL")
    }

    const TWO_U64: &str = r#"{"name":"first","type":"u64"},{"name":"second","type":"u64"}"#;
    const THREE_U64: &str = r#"{"name":"alpha","type":"u64"},{"name":"beta","type":"u64"},{"name":"gamma","type":"u64"}"#;

    #[test]
    fn forge_tells_undiscriminated_accounts_apart_by_exact_fill() {
        let idl = undiscriminated_idl(&[("Small", TWO_U64), ("Large", THREE_U64)]);
        let (svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let pubkey = Pubkey::new_unique();

        let small: Vec<u8> = [7u64, 8].iter().flat_map(|v| v.to_le_bytes()).collect();
        let forged = svm
            .get_forged_account_data(
                &pubkey,
                &small,
                &idl,
                &HashMap::from([("second".to_string(), serde_json::json!(99u64))]),
            )
            .expect("16 bytes must resolve to Small");
        assert_eq!(forged.len(), small.len());
        assert_eq!(&forged[..8], &small[..8]);
        assert_eq!(&forged[8..16], &99u64.to_le_bytes());

        let large: Vec<u8> = [1u64, 2, 3].iter().flat_map(|v| v.to_le_bytes()).collect();
        let forged = svm
            .get_forged_account_data(
                &pubkey,
                &large,
                &idl,
                &HashMap::from([("gamma".to_string(), serde_json::json!(55u64))]),
            )
            .expect("24 bytes must resolve to Large");
        assert_eq!(forged.len(), large.len());
        assert_eq!(&forged[..16], &large[..16]);
        assert_eq!(&forged[16..24], &55u64.to_le_bytes());

        let mut trailing = small.clone();
        trailing.extend_from_slice(&[9, 9, 9]);
        svm.get_forged_account_data(&pubkey, &trailing, &idl, &HashMap::new())
            .expect_err("19 bytes fill neither Small nor Large exactly");
    }

    #[test]
    fn forge_refuses_undiscriminated_accounts_that_share_a_size() {
        let idl = undiscriminated_idl(&[("Left", TWO_U64), ("Right", TWO_U64)]);
        let (svm, _events_rx, _geyser_rx) = SurfnetSvm::default();

        let data: Vec<u8> = [7u64, 8].iter().flat_map(|v| v.to_le_bytes()).collect();
        let error = svm
            .get_forged_account_data(
                &Pubkey::new_unique(),
                &data,
                &idl,
                &HashMap::from([("second".to_string(), serde_json::json!(99u64))]),
            )
            .expect_err("two 16-byte types cannot be told apart");
        assert!(
            error.to_string().contains("ambiguous"),
            "the error should name the ambiguity, got: {error}"
        );
    }

    #[test]
    fn forge_prefers_the_longer_discriminator_over_an_empty_one() {
        let idl: Idl = serde_json::from_str(
            r#"{
                "address": "675kPX9MHTjS2zt1qfr1NYHuzeLXfQM9H24wFSUt1Mp8",
                "metadata": {"name": "mixed", "version": "0.1.0", "spec": "0.1.0"},
                "instructions": [],
                "accounts": [
                    {"name": "Loose", "discriminator": []},
                    {"name": "Tight", "discriminator": [1, 2, 3, 4, 5, 6, 7, 8]}
                ],
                "types": [
                    {"name": "Loose", "type": {"kind": "struct", "fields": [{"name": "a", "type": "u64"}]}},
                    {"name": "Tight", "type": {"kind": "struct", "fields": [{"name": "b", "type": "u64"}]}}
                ]
            }"#,
        )
        .expect("synthetic IDL");

        let (svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let mut data: Vec<u8> = vec![1, 2, 3, 4, 5, 6, 7, 8];
        data.extend_from_slice(&9u64.to_le_bytes());

        let forged = svm
            .get_forged_account_data(
                &Pubkey::new_unique(),
                &data,
                &idl,
                &HashMap::from([("b".to_string(), serde_json::json!(4u64))]),
            )
            .expect("the 8-byte discriminator must win over the empty one");
        assert_eq!(
            &forged[..8],
            &data[..8],
            "Tight's discriminator must be preserved"
        );
        assert_eq!(
            &forged[8..16],
            &4u64.to_le_bytes(),
            "b was overridden as Tight's field, not Loose's"
        );
    }

    #[test]
    fn forge_round_trips_a_synthetic_amm_info() {
        let registry = crate::scenarios::TemplateRegistry::new();
        let idl = registry.get("raydium-amm-fees").expect("template").idl();
        let (svm, _events_rx, _geyser_rx) = SurfnetSvm::default();

        // status 6 (swap only) and a 25/10000 swap fee, at the offsets state.rs declares.
        let mut data = vec![0u8; 752];
        data[..8].copy_from_slice(&6u64.to_le_bytes());
        data[176..184].copy_from_slice(&25u64.to_le_bytes());
        data[184..192].copy_from_slice(&10_000u64.to_le_bytes());

        let untouched = svm
            .get_forged_account_data(&Pubkey::new_unique(), &data, idl, &HashMap::new())
            .expect("a 752-byte account must resolve to AmmInfo");
        assert_eq!(untouched, data, "a no-op forge must not move a byte");

        let forged = svm
            .get_forged_account_data(
                &Pubkey::new_unique(),
                &data,
                idl,
                &HashMap::from([(
                    "fees.swap_fee_numerator".to_string(),
                    serde_json::json!(100u64),
                )]),
            )
            .expect("fee override on AmmInfo");
        let changed: Vec<usize> = (0..data.len()).filter(|i| forged[*i] != data[*i]).collect();
        assert_eq!(
            changed,
            vec![176],
            "only swap_fee_numerator's low byte changes when 25 becomes 100"
        );

        data[..8].copy_from_slice(&0u64.to_le_bytes());
        let forged = svm
            .get_forged_account_data(
                &Pubkey::new_unique(),
                &data,
                idl,
                &HashMap::from([("status".to_string(), serde_json::json!(1u64))]),
            )
            .expect("a zero-status pool must still resolve to AmmInfo");
        let changed: Vec<usize> = (0..data.len()).filter(|i| forged[*i] != data[*i]).collect();
        assert_eq!(
            changed,
            vec![0],
            "status must be read at offset 0, not after a discriminator"
        );
    }

    /// A 165-byte SPL token account of `mint` (state = Initialized), which sends `get_account`
    /// down the coupled-mint path. The canned server answers the mint lookup with the same body.
    fn canned_token_account(mint: Pubkey) -> &'static str {
        use base64::Engine;

        let mut data = [0; TokenAccount::LEN];
        TokenAccount {
            mint,
            state: AccountState::Initialized,
            ..Default::default()
        }
        .pack_into_slice(&mut data);
        let body = format!(
            r#"{{"context":{{"slot":1}},"value":{{"data":["{}","base64"],"executable":false,"lamports":2039280,"owner":"{}","rentEpoch":0,"space":{}}}}}"#,
            base64::prelude::BASE64_STANDARD.encode(data),
            spl_token_interface::id(),
            data.len()
        );
        Box::leak(body.into_boxed_str())
    }

    fn fetch_before_use_scenario(target: Pubkey) -> surfpool_types::Scenario {
        let mut scenario = surfpool_types::Scenario::new(
            "coupled fetch".to_string(),
            "fetch_before_use must fork the target and its coupled account".to_string(),
        );
        let mut instance = surfpool_types::OverrideInstance::new(
            "spl-token-account-balance".to_string(),
            0,
            surfpool_types::AccountAddress::Pubkey(target.to_string()),
        );
        instance.fetch_before_use = true;
        scenario.add_override(instance);
        scenario
    }

    /// Token and executable accounts return `FoundCoupledAccount`. That arm used to fall through
    /// a catch-all that logged and dropped the account, so the fetch reported success while the
    /// target was never forked. Both accounts are also indexed like any fetched account, so
    /// `getProgramAccounts` lists them.
    #[tokio::test(flavor = "multi_thread")]
    async fn test_fetch_before_use_materializes_a_coupled_account() {
        let (target, mint) = (Pubkey::new_unique(), Pubkey::new_unique());
        let url = canned_rpc(canned_token_account(mint)).await;
        let remote = (SurfnetRemoteClient::new(url), CommitmentConfig::confirmed());
        let (svm, _events_rx, geyser_rx) = SurfnetSvm::default();
        let locker = crate::surfnet::locker::SurfnetSvmLocker::new(svm);
        let (target_updates, coupled_updates, program_updates) = locker.with_svm_writer(|svm| {
            (
                svm.subscribe_for_account_updates(&target, None),
                svm.subscribe_for_account_updates(&Pubkey::default(), None),
                svm.subscribe_for_program_updates(&spl_token_interface::id(), None, None),
            )
        });

        locker
            .register_scenario(fetch_before_use_scenario(target), Some(100))
            .unwrap();
        locker
            .materialize_overrides_for_slot(&Some(remote), 100)
            .await
            .unwrap();

        let mut forked = locker.with_svm_reader(|svm| {
            svm.get_account_owned_by(&spl_token_interface::id())
                .unwrap()
                .into_iter()
                .map(|(pubkey, _)| pubkey)
                .filter(|pubkey| [target, mint].contains(pubkey))
                .collect::<Vec<_>>()
        });
        forked.sort();
        let mut expected = vec![target, mint];
        expected.sort();
        assert_eq!(forked, expected);
        let fetched = locker
            .with_svm_reader(|svm_reader| svm_reader.get_account(&target))
            .unwrap();
        assert!(
            fetched.is_some(),
            "the fetched token account must be forked"
        );
        let coupled_mint = locker
            .with_svm_reader(|svm_reader| svm_reader.get_account(&Pubkey::default()))
            .unwrap();
        assert!(
            coupled_mint.is_some(),
            "the coupled mint must fill the gap in the fork"
        );
        assert!(target_updates.try_recv().is_err());
        assert!(coupled_updates.try_recv().is_err());
        assert!(program_updates.try_recv().is_err());
        assert!(geyser_rx.try_iter().next().is_none());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn test_fetch_before_use_keeps_a_locally_modified_coupled_account() {
        let mint = Pubkey::new_unique();
        let url = canned_rpc(canned_token_account(mint)).await;
        let remote = (SurfnetRemoteClient::new(url), CommitmentConfig::confirmed());
        let (svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let locker = crate::surfnet::locker::SurfnetSvmLocker::new(svm);
        let target = Pubkey::new_unique();

        let marker = vec![7u8; 82];
        locker.with_svm_writer(|svm_writer| {
            svm_writer
                .set_account(
                    &mint,
                    Account {
                        lamports: 1_000_000,
                        data: marker.clone(),
                        owner: spl_token_interface::id(),
                        executable: false,
                        rent_epoch: 0,
                    },
                )
                .unwrap();
        });

        locker
            .register_scenario(fetch_before_use_scenario(target), Some(100))
            .unwrap();
        locker
            .materialize_overrides_for_slot(&Some(remote), 100)
            .await
            .unwrap();

        let mint = locker
            .with_svm_reader(|svm_reader| svm_reader.get_account(&mint))
            .unwrap()
            .unwrap();
        assert_eq!(
            mint.data, marker,
            "only the explicitly refreshed target may be overwritten; the coupled account was \
             not requested and must keep its local state"
        );
    }

    fn build_transfer_transaction(
        payer: &Keypair,
        recipient: &Pubkey,
        lamports: u64,
        recent_blockhash: Hash,
    ) -> VersionedTransaction {
        let tx = Transaction::new_signed_with_payer(
            &[system_instruction::transfer(
                &payer.pubkey(),
                recipient,
                lamports,
            )],
            Some(&payer.pubkey()),
            &[payer],
            recent_blockhash,
        );

        VersionedTransaction {
            signatures: tx.signatures,
            message: VersionedMessage::Legacy(tx.message),
        }
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_synthetic_blockhash_generation(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Test with different chain tip indices
        let test_cases = vec![0, 1, 42, 255, 1000, 0x12345678];

        for index in test_cases {
            svm.chain_tip = BlockIdentifier::new(index, "test_hash");

            // Generate the synthetic blockhash
            let new_blockhash = svm.new_blockhash();

            // Verify the blockhash string contains our expected pattern
            let blockhash_str = new_blockhash.hash.clone();
            println!("Index {} -> Blockhash: {}", index, blockhash_str);

            // The blockhash should be a valid base58 string
            assert!(!blockhash_str.is_empty());
            assert!(blockhash_str.len() > 20); // Base58 encoded 32 bytes should be around 44 chars

            // Verify it's deterministic - same index should produce same blockhash
            svm.chain_tip = BlockIdentifier::new(index, "test_hash");
            let new_blockhash2 = svm.new_blockhash();
            assert_eq!(new_blockhash.hash, new_blockhash2.hash);
        }
    }

    #[test]
    fn test_synthetic_blockhash_base58_encoding() {
        // Test the base58 encoding logic directly
        let test_index = 42u64;
        let index_hex = format!("{:08x}", test_index)
            .replace('0', "x")
            .replace('O', "x");

        let target_length = 43;
        let padding_needed = target_length - SyntheticBlockhash::PREFIX.len() - index_hex.len();
        let padding = "x".repeat(padding_needed.max(0));
        let target_string = format!("{}{}{}", SyntheticBlockhash::PREFIX, padding, index_hex);

        println!("Target string: {}", target_string);

        // Verify the string is valid base58
        let decoded_bytes = bs58::decode(&target_string).into_vec();
        assert!(decoded_bytes.is_ok(), "String should be valid base58");

        let bytes = decoded_bytes.unwrap();
        assert!(bytes.len() <= 32, "Decoded bytes should fit in 32 bytes");

        // Test that we can create a hash from these bytes
        let mut blockhash_bytes = [0u8; 32];
        blockhash_bytes[..bytes.len().min(32)].copy_from_slice(&bytes[..bytes.len().min(32)]);
        let hash = Hash::new_from_array(blockhash_bytes);

        // Verify the hash can be converted back to string
        let hash_str = hash.to_string();
        assert!(!hash_str.is_empty());
        println!("Generated hash: {}", hash_str);
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_blockhash_consistency_across_calls(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set a specific chain tip
        svm.chain_tip = BlockIdentifier::new(123, "initial_hash");

        // Generate multiple blockhashes and verify they're consistent
        let mut previous_hash: Option<BlockIdentifier> = None;
        for i in 0..5 {
            let new_blockhash = svm.new_blockhash();
            println!(
                "Call {}: index={}, hash={}",
                i, new_blockhash.index, new_blockhash.hash
            );

            if let Some(prev) = previous_hash {
                // Each call should increment the index
                assert_eq!(new_blockhash.index, prev.index + 1);
                // But the hash should be different (since index changed)
                assert_ne!(new_blockhash.hash, prev.hash);
            } else {
                // First call should increment from the initial chain tip
                assert_eq!(new_blockhash.index, svm.chain_tip.index + 1);
            }

            previous_hash = Some(new_blockhash.clone());
            // Update the chain tip for the next iteration
            svm.chain_tip = new_blockhash;
        }
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_token_account_indexing(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        let owner = Pubkey::new_unique();
        let delegate = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_account_pubkey = Pubkey::new_unique();

        // create a token account with delegate
        let mut token_account_data = [0u8; TokenAccount::LEN];
        let token_account = TokenAccount {
            mint,
            owner,
            amount: 1000,
            delegate: COption::Some(delegate),
            state: AccountState::Initialized,
            is_native: COption::None,
            delegated_amount: 500,
            close_authority: COption::None,
        };
        token_account.pack_into_slice(&mut token_account_data);

        let account = Account {
            lamports: 1000000,
            data: token_account_data.to_vec(),
            owner: spl_token_interface::id(),
            executable: false,
            rent_epoch: 0,
        };

        svm.set_account(&token_account_pubkey, account).unwrap();

        // test all indexes were created correctly
        assert_eq!(svm.token_accounts.keys().unwrap().len(), 1);

        // test owner index
        let owner_accounts = svm.get_parsed_token_accounts_by_owner(&owner);
        assert_eq!(owner_accounts.len(), 1);
        assert_eq!(owner_accounts[0].0, token_account_pubkey);

        // test delegate index
        let delegate_accounts = svm.get_token_accounts_by_delegate(&delegate);
        assert_eq!(delegate_accounts.len(), 1);
        assert_eq!(delegate_accounts[0].0, token_account_pubkey);

        // test mint index
        let mint_accounts = svm.get_token_accounts_by_mint(&mint);
        assert_eq!(mint_accounts.len(), 1);
        assert_eq!(mint_accounts[0].0, token_account_pubkey);
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_account_update_removes_old_indexes(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        let owner = Pubkey::new_unique();
        let old_delegate = Pubkey::new_unique();
        let new_delegate = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_account_pubkey = Pubkey::new_unique();

        //  reate initial token account with old delegate
        let mut token_account_data = [0u8; TokenAccount::LEN];
        let token_account = TokenAccount {
            mint,
            owner,
            amount: 1000,
            delegate: COption::Some(old_delegate),
            state: AccountState::Initialized,
            is_native: COption::None,
            delegated_amount: 500,
            close_authority: COption::None,
        };
        token_account.pack_into_slice(&mut token_account_data);

        let account = Account {
            lamports: 1000000,
            data: token_account_data.to_vec(),
            owner: spl_token_interface::id(),
            executable: false,
            rent_epoch: 0,
        };

        // insert initial account
        svm.set_account(&token_account_pubkey, account).unwrap();

        // verify old delegate has the account
        assert_eq!(svm.get_token_accounts_by_delegate(&old_delegate).len(), 1);
        assert_eq!(svm.get_token_accounts_by_delegate(&new_delegate).len(), 0);

        // update with new delegate
        let updated_token_account = TokenAccount {
            mint,
            owner,
            amount: 1000,
            delegate: COption::Some(new_delegate),
            state: AccountState::Initialized,
            is_native: COption::None,
            delegated_amount: 500,
            close_authority: COption::None,
        };
        updated_token_account.pack_into_slice(&mut token_account_data);

        let updated_account = Account {
            lamports: 1000000,
            data: token_account_data.to_vec(),
            owner: spl_token_interface::id(),
            executable: false,
            rent_epoch: 0,
        };

        // update the account
        svm.set_account(&token_account_pubkey, updated_account)
            .unwrap();

        // verify indexes were updated correctly
        assert_eq!(svm.get_token_accounts_by_delegate(&old_delegate).len(), 0);
        assert_eq!(svm.get_token_accounts_by_delegate(&new_delegate).len(), 1);
        assert_eq!(svm.get_parsed_token_accounts_by_owner(&owner).len(), 1);
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_non_token_accounts_not_indexed(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        let system_account_pubkey = Pubkey::new_unique();
        let account = Account {
            lamports: 1000000,
            data: vec![],
            owner: solana_system_interface::program::id(), // system program, not token program
            executable: false,
            rent_epoch: 0,
        };

        svm.set_account(&system_account_pubkey, account).unwrap();

        // should be in general registry but not token indexes
        assert_eq!(svm.token_accounts.keys().unwrap().len(), 0);
        assert_eq!(svm.token_accounts_by_owner.keys().unwrap().len(), 0);
        assert_eq!(svm.token_accounts_by_delegate.keys().unwrap().len(), 0);
        assert_eq!(svm.token_accounts_by_mint.keys().unwrap().len(), 0);
    }

    fn expect_account_update_event(
        events_rx: &Receiver<SimnetEvent>,
        svm: &SurfnetSvm,
        pubkey: &Pubkey,
        expected_account: &Account,
    ) -> bool {
        match events_rx.recv() {
            Ok(event) => match event {
                SimnetEvent::AccountUpdate(_, account_pubkey) => {
                    assert_eq!(pubkey, &account_pubkey);
                    assert_eq!(
                        svm.get_account(&pubkey).unwrap().as_ref(),
                        Some(expected_account)
                    );
                    true
                }
                event => {
                    println!("unexpected simnet event: {:?}", event);
                    false
                }
            },
            Err(_) => false,
        }
    }

    fn _expect_error_event(events_rx: &Receiver<SimnetEvent>, expected_error: &str) -> bool {
        match events_rx.recv() {
            Ok(event) => match event {
                SimnetEvent::ErrorLog(_, err) => {
                    assert_eq!(err, expected_error);

                    true
                }
                event => {
                    println!("unexpected simnet event: {:?}", event);
                    false
                }
            },
            Err(_) => false,
        }
    }

    fn create_program_accounts() -> (Pubkey, Account, Pubkey, Account) {
        let program_pubkey = Pubkey::new_unique();
        let program_data_address = get_program_data_address(&program_pubkey);
        let program_account = Account {
            lamports: 1000000000000,
            data: bincode::serialize(
                &solana_loader_v3_interface::state::UpgradeableLoaderState::Program {
                    programdata_address: program_data_address,
                },
            )
            .unwrap(),
            owner: solana_sdk_ids::bpf_loader_upgradeable::ID,
            executable: true,
            rent_epoch: 10000000000000,
        };

        let mut bin = include_bytes!("../tests/assets/metaplex_program.bin").to_vec();
        let mut data = bincode::serialize(
            &solana_loader_v3_interface::state::UpgradeableLoaderState::ProgramData {
                slot: 0,
                upgrade_authority_address: Some(Pubkey::new_unique()),
            },
        )
        .unwrap();
        data.append(&mut bin); // push our binary after the state data
        let program_data_account = Account {
            lamports: 10000000000000,
            data,
            owner: solana_sdk_ids::bpf_loader_upgradeable::ID,
            executable: false,
            rent_epoch: 10000000000000,
        };
        (
            program_pubkey,
            program_account,
            program_data_address,
            program_data_account,
        )
    }

    #[test]
    fn hydrate_if_absent_skips_coupled_dependencies_when_primary_is_live() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let local_primary = Account {
            lamports: 1,
            data: vec![1],
            owner: Pubkey::new_unique(),
            executable: false,
            rent_epoch: 0,
        };
        let fetched_primary = Account {
            lamports: 2,
            data: vec![2],
            owner: Pubkey::new_unique(),
            executable: false,
            rent_epoch: 0,
        };

        let token_primary = Pubkey::new_unique();
        let token_mint = Pubkey::new_unique();
        svm.set_account(&token_primary, local_primary.clone())
            .unwrap();
        svm.apply_account_update(
            GetAccountResult::FoundCoupledAccount(
                (token_primary, fetched_primary.clone()),
                CoupledAccount::Mint(token_mint, Some(fetched_primary.clone())),
                AccountSource::Remote,
            ),
            AccountUpdatePolicy::HydrateIfAbsent,
        )
        .unwrap();
        assert_eq!(
            svm.get_account(&token_primary).unwrap(),
            Some(local_primary.clone())
        );
        assert!(svm.inner.get_account_no_db(&token_mint).is_none());

        let program_primary = Pubkey::new_unique();
        let programdata = Pubkey::new_unique();
        svm.set_account(&program_primary, local_primary.clone())
            .unwrap();
        svm.apply_account_update(
            GetAccountResult::FoundCoupledAccount(
                (program_primary, fetched_primary.clone()),
                CoupledAccount::ProgramData(programdata, Some(fetched_primary)),
                AccountSource::Remote,
            ),
            AccountUpdatePolicy::HydrateIfAbsent,
        )
        .unwrap();
        assert_eq!(
            svm.get_account(&program_primary).unwrap(),
            Some(local_primary)
        );
        assert!(svm.inner.get_account_no_db(&programdata).is_none());
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_inserting_account_updates(test_type: TestType) {
        let (mut svm, events_rx, _geyser_rx) = test_type.initialize_svm();

        let pubkey = Pubkey::new_unique();
        let account = Account {
            lamports: 1000,
            data: vec![1, 2, 3],
            owner: Pubkey::new_unique(),
            executable: false,
            rent_epoch: 0,
        };

        // GetAccountResult::None should be a noop when materializing account updates.
        {
            let index_before = svm.get_all_accounts().unwrap();
            let empty_update = GetAccountResult::None(pubkey);
            svm.apply_account_update(empty_update, AccountUpdatePolicy::Authoritative)
                .unwrap();
            assert_eq!(svm.get_all_accounts().unwrap(), index_before);
        }

        // An account already present in LiteSVM is not materialized again.
        {
            let index_before = svm.get_all_accounts().unwrap();
            let found_update =
                GetAccountResult::FoundAccount(pubkey, account.clone(), AccountSource::Svm);
            svm.apply_account_update(found_update, AccountUpdatePolicy::Authoritative)
                .unwrap();
            assert_eq!(svm.get_all_accounts().unwrap(), index_before);
        }

        // A generated account is explicitly materialized by the caller.
        {
            let index_before = svm.get_all_accounts().unwrap();
            let found_update =
                GetAccountResult::FoundAccount(pubkey, account.clone(), AccountSource::Generated);
            svm.apply_account_update(found_update, AccountUpdatePolicy::Authoritative)
                .unwrap();
            assert_eq!(
                svm.get_all_accounts().unwrap().len(),
                index_before.len() + 1
            );
            if !expect_account_update_event(&events_rx, &svm, &pubkey, &account) {
                panic!(
                    "Expected account update event not received after GetAccountResult::FoundAccount update"
                );
            }
        }

        // Hydration preserves live LiteSVM state, while an authoritative
        // update explicitly replaces it.
        {
            let policy_pubkey = Pubkey::new_unique();
            let local_account = Account {
                lamports: 1,
                data: vec![1],
                owner: Pubkey::new_unique(),
                executable: false,
                rent_epoch: 0,
            };
            let fetched_account = Account {
                lamports: 2,
                data: vec![2],
                owner: Pubkey::new_unique(),
                executable: false,
                rent_epoch: 0,
            };
            svm.set_account(&policy_pubkey, local_account.clone())
                .unwrap();

            svm.apply_account_update(
                GetAccountResult::FoundAccount(
                    policy_pubkey,
                    fetched_account.clone(),
                    AccountSource::Remote,
                ),
                AccountUpdatePolicy::HydrateIfAbsent,
            )
            .unwrap();
            assert_eq!(
                svm.get_account(&policy_pubkey).unwrap(),
                Some(local_account)
            );

            svm.apply_account_update(
                GetAccountResult::FoundAccount(
                    policy_pubkey,
                    fetched_account.clone(),
                    AccountSource::Remote,
                ),
                AccountUpdatePolicy::Authoritative,
            )
            .unwrap();
            assert_eq!(
                svm.get_account(&policy_pubkey).unwrap(),
                Some(fetched_account)
            );

            while events_rx.try_recv().is_ok() {}
        }

        // A coupled program result with no program-data account inserts a default programdata account.
        {
            let (program_address, program_account, program_data_address, _) =
                create_program_accounts();

            let mut data = bincode::serialize(
                &solana_loader_v3_interface::state::UpgradeableLoaderState::ProgramData {
                    slot: svm.get_latest_absolute_slot(),
                    upgrade_authority_address: Some(system_program::id()),
                },
            )
            .unwrap();

            let mut bin = crate::surfnet::noop_program::NOOP_PROGRAM_ELF.to_vec();
            data.append(&mut bin); // push our binary after the state data
            let lamports = svm.inner.minimum_balance_for_rent_exemption(data.len());
            let default_program_data_account = Account {
                lamports,
                data,
                owner: solana_sdk_ids::bpf_loader_upgradeable::ID,
                executable: false,
                rent_epoch: 0,
            };

            let index_before = svm.get_all_accounts().unwrap();
            let found_program_account_update = GetAccountResult::FoundCoupledAccount(
                (program_address, program_account.clone()),
                CoupledAccount::ProgramData(program_data_address, None),
                AccountSource::Remote,
            );
            svm.apply_account_update(
                found_program_account_update,
                AccountUpdatePolicy::Authoritative,
            )
            .unwrap();

            if !expect_account_update_event(
                &events_rx,
                &svm,
                &program_data_address,
                &default_program_data_account,
            ) {
                panic!(
                    "Expected account update event not received after inserting default program data account"
                );
            }

            if !expect_account_update_event(&events_rx, &svm, &program_address, &program_account) {
                panic!(
                    "Expected account update event not received after coupled program update for program pubkey"
                );
            }
            assert_eq!(
                svm.get_all_accounts().unwrap().len(),
                index_before.len() + 2
            );
        }

        // A coupled program result with program data inserts both accounts.
        {
            let (program_address, program_account, program_data_address, program_data_account) =
                create_program_accounts();

            let index_before = svm.get_all_accounts().unwrap();
            let found_program_account_update = GetAccountResult::FoundCoupledAccount(
                (program_address, program_account.clone()),
                CoupledAccount::ProgramData(
                    program_data_address,
                    Some(program_data_account.clone()),
                ),
                AccountSource::Remote,
            );
            svm.apply_account_update(
                found_program_account_update,
                AccountUpdatePolicy::Authoritative,
            )
            .unwrap();
            assert_eq!(
                svm.get_all_accounts().unwrap().len(),
                index_before.len() + 2
            );
            if !expect_account_update_event(
                &events_rx,
                &svm,
                &program_data_address,
                &program_data_account,
            ) {
                panic!(
                    "Expected account update event not received after coupled program update for program data pubkey"
                );
            }

            if !expect_account_update_event(&events_rx, &svm, &program_address, &program_account) {
                panic!(
                    "Expected account update event not received after coupled program update for program pubkey"
                );
            }
        }

        // If we insert the program data account ahead of time, then apply a coupled program result,
        // we should get one insert
        {
            let (program_address, program_account, program_data_address, program_data_account) =
                create_program_accounts();

            let index_before = svm.get_all_accounts().unwrap();
            let found_update = GetAccountResult::FoundAccount(
                program_data_address,
                program_data_account.clone(),
                AccountSource::Remote,
            );
            svm.apply_account_update(found_update, AccountUpdatePolicy::Authoritative)
                .unwrap();
            assert_eq!(
                svm.get_all_accounts().unwrap().len(),
                index_before.len() + 1
            );
            if !expect_account_update_event(
                &events_rx,
                &svm,
                &program_data_address,
                &program_data_account,
            ) {
                panic!(
                    "Expected account update event not received after GetAccountResult::FoundAccount update"
                );
            }

            let index_before = svm.get_all_accounts().unwrap();
            let program_account_found_update = GetAccountResult::FoundCoupledAccount(
                (program_address, program_account.clone()),
                CoupledAccount::ProgramData(program_data_address, None),
                AccountSource::Remote,
            );
            svm.apply_account_update(
                program_account_found_update,
                AccountUpdatePolicy::Authoritative,
            )
            .unwrap();
            assert_eq!(
                svm.get_all_accounts().unwrap().len(),
                index_before.len() + 1
            );
            if !expect_account_update_event(&events_rx, &svm, &program_address, &program_account) {
                panic!(
                    "Expected account update event not received after GetAccountResult::FoundAccount update"
                );
            }
        }
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_encode_ui_account(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        let idl_v1: Idl =
            serde_json::from_slice(&include_bytes!("../tests/assets/idl_v1.json").to_vec())
                .unwrap();

        svm.register_idl(idl_v1.clone(), Some(0)).unwrap();

        let account_pubkey = Pubkey::new_unique();

        #[derive(borsh::BorshSerialize)]
        pub struct CustomAccount {
            pub my_custom_data: u64,
            pub another_field: String,
            pub bool: bool,
            pub pubkey: Pubkey,
        }

        // Account data not matching IDL schema should use default encoding
        {
            let account_data = vec![0; 100];
            let base64_data = general_purpose::STANDARD.encode(&account_data);
            let expected_data = UiAccountData::Binary(base64_data, UiAccountEncoding::Base64);
            let account = Account {
                lamports: 1000,
                data: account_data,
                owner: idl_v1.address.parse().unwrap(),
                executable: false,
                rent_epoch: 0,
            };

            let ui_account = svm.encode_ui_account(
                &account_pubkey,
                &account,
                UiAccountEncoding::JsonParsed,
                None,
                None,
            );
            let expected_account = UiAccount {
                lamports: 1000,
                data: expected_data,
                owner: idl_v1.address.clone(),
                executable: false,
                rent_epoch: 0,
                space: Some(account.data.len() as u64),
            };
            assert_eq!(ui_account, expected_account);
        }

        // valid account data matching IDL schema should be parsed
        {
            let mut account_data = idl_v1.accounts[0].discriminator.clone();
            let pubkey = Pubkey::new_unique();
            CustomAccount {
                my_custom_data: 42,
                another_field: "test".to_string(),
                bool: true,
                pubkey,
            }
            .serialize(&mut account_data)
            .unwrap();

            let account = Account {
                lamports: 1000,
                data: account_data,
                owner: idl_v1.address.parse().unwrap(),
                executable: false,
                rent_epoch: 0,
            };

            let ui_account = svm.encode_ui_account(
                &account_pubkey,
                &account,
                UiAccountEncoding::JsonParsed,
                None,
                None,
            );
            let expected_account = UiAccount {
                lamports: 1000,
                data: UiAccountData::Json(ParsedAccount {
                    program: format!("{}", idl_v1.metadata.name).to_case(convert_case::Case::Kebab),
                    parsed: serde_json::json!({
                        "my_custom_data": 42,
                        "another_field": "test",
                        "bool": true,
                        "pubkey": pubkey.to_string(),
                    }),
                    space: account.data.len() as u64,
                }),
                owner: idl_v1.address.clone(),
                executable: false,
                rent_epoch: 0,
                space: Some(account.data.len() as u64),
            };
            assert_eq!(ui_account, expected_account);
        }

        let idl_v2: Idl =
            serde_json::from_slice(&include_bytes!("../tests/assets/idl_v2.json").to_vec())
                .unwrap();

        svm.register_idl(idl_v2.clone(), Some(100)).unwrap();

        // even though we have a new IDL that is more recent, we should be able to match with the old IDL
        {
            let mut account_data = idl_v1.accounts[0].discriminator.clone();
            let pubkey = Pubkey::new_unique();
            CustomAccount {
                my_custom_data: 42,
                another_field: "test".to_string(),
                bool: true,
                pubkey,
            }
            .serialize(&mut account_data)
            .unwrap();

            let account = Account {
                lamports: 1000,
                data: account_data,
                owner: idl_v1.address.parse().unwrap(),
                executable: false,
                rent_epoch: 0,
            };

            let ui_account = svm.encode_ui_account(
                &account_pubkey,
                &account,
                UiAccountEncoding::JsonParsed,
                None,
                None,
            );
            let expected_account = UiAccount {
                lamports: 1000,
                data: UiAccountData::Json(ParsedAccount {
                    program: format!("{}", idl_v1.metadata.name).to_case(convert_case::Case::Kebab),
                    parsed: serde_json::json!({
                        "my_custom_data": 42,
                        "another_field": "test",
                        "bool": true,
                        "pubkey": pubkey.to_string(),
                    }),
                    space: account.data.len() as u64,
                }),
                owner: idl_v1.address.clone(),
                executable: false,
                rent_epoch: 0,
                space: Some(account.data.len() as u64),
            };
            assert_eq!(ui_account, expected_account);
        }

        // valid account data matching IDL v2 schema should be parsed, if svm slot reaches IDL registration slot
        {
            // use the v2 shape of the custom account
            #[derive(borsh::BorshSerialize)]
            pub struct CustomAccount {
                pub my_custom_data: u64,
                pub another_field: String,
                pub pubkey: Pubkey,
            }
            let mut account_data = idl_v1.accounts[0].discriminator.clone();
            let pubkey = Pubkey::new_unique();
            CustomAccount {
                my_custom_data: 42,
                another_field: "test".to_string(),
                pubkey,
            }
            .serialize(&mut account_data)
            .unwrap();

            let account = Account {
                lamports: 1000,
                data: account_data.clone(),
                owner: idl_v1.address.parse().unwrap(),
                executable: false,
                rent_epoch: 0,
            };

            let ui_account = svm.encode_ui_account(
                &account_pubkey,
                &account,
                UiAccountEncoding::JsonParsed,
                None,
                None,
            );
            let base64_data = general_purpose::STANDARD.encode(&account_data);
            let expected_data = UiAccountData::Binary(base64_data, UiAccountEncoding::Base64);
            let expected_account = UiAccount {
                lamports: 1000,
                data: expected_data,
                owner: idl_v1.address.clone(),
                executable: false,
                rent_epoch: 0,
                space: Some(account.data.len() as u64),
            };
            assert_eq!(ui_account, expected_account);

            svm.latest_epoch_info.absolute_slot = 100; // simulate reaching the slot where IDL v2 was registered

            let ui_account = svm.encode_ui_account(
                &account_pubkey,
                &account,
                UiAccountEncoding::JsonParsed,
                None,
                None,
            );
            let expected_account = UiAccount {
                lamports: 1000,
                data: UiAccountData::Json(ParsedAccount {
                    program: format!("{}", idl_v1.metadata.name).to_case(convert_case::Case::Kebab),
                    parsed: serde_json::json!({
                        "my_custom_data": 42,
                        "another_field": "test",
                        "pubkey": pubkey.to_string(),
                    }),
                    space: account.data.len() as u64,
                }),
                owner: idl_v1.address.clone(),
                executable: false,
                rent_epoch: 0,
                space: Some(account.data.len() as u64),
            };
            assert_eq!(ui_account, expected_account);
        }
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_profiling_map_capacity_default(test_type: TestType) {
        let (svm, _events_rx, _geyser_rx) = test_type.initialize_svm();
        assert_eq!(svm.max_profiles, DEFAULT_PROFILING_MAP_CAPACITY);
    }

    #[test]
    fn test_default_uses_no_db_storage() {
        let (svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        assert!(svm.inner.db.is_none());
    }

    #[cfg(feature = "sqlite")]
    #[test]
    fn test_new_with_db_uses_sqlite_storage() {
        let (svm, _events_rx, _geyser_rx) =
            SurfnetSvm::new_with_db(Some(":memory:"), SurfnetSvmConfig::default()).unwrap();
        assert!(svm.inner.db.is_some());
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_new_with_db_restores_slot_checkpoint(test_type: TestType) {
        let (database_url, surfnet_id) = match &test_type {
            TestType::OnDiskSqlite(db_path) => {
                (db_path.as_str(), "slot-checkpoint-recovery".to_string())
            }
            #[cfg(feature = "postgres")]
            TestType::Postgres { url, surfnet_id } => (url.as_str(), surfnet_id.clone()),
            _ => unreachable!("test case must provide persistent database storage"),
        };
        let config = SurfnetSvmConfig {
            surfnet_id,
            ..SurfnetSvmConfig::default()
        };
        let (open, height, tip) = {
            // Nothing drains Geyser here, so its receiver is dropped: a full channel would block.
            let (mut svm, _events_rx, _) =
                SurfnetSvm::new_with_db(Some(database_url), config.clone()).unwrap();
            let target_slot = svm.checkpoint_interval_slots().max(INITIAL_SLOT);
            while svm.get_latest_absolute_slot() <= target_slot {
                svm.confirm_current_block().unwrap();
            }
            svm.shutdown();
            (
                svm.get_latest_absolute_slot(),
                svm.latest_epoch_info.block_height,
                svm.chain_tip.clone(),
            )
        };

        // The slot after the last block reopens, on top of it: the height is not the slot.
        let (mut svm, _events_rx, _geyser_rx) =
            SurfnetSvm::new_with_db(Some(database_url), config).unwrap();
        assert_eq!(svm.get_latest_absolute_slot(), open);
        assert_eq!(svm.latest_epoch_info.block_height, height);
        assert_eq!(svm.chain_tip, tip);
        assert_eq!(svm.inner.get_sysvar::<Clock>().slot, open);

        svm.confirm_current_block().unwrap();
        assert_eq!(
            svm.chain_tip.hash,
            SyntheticBlockhash::new(height).to_string()
        );
    }

    /// A restart keeps the account versions that confirmed and finalized reads still need: an
    /// account airdropped in the slot open at shutdown still reads as absent at the last block.
    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_new_with_db_restores_account_versions(test_type: TestType) {
        let (database_url, surfnet_id) = match &test_type {
            TestType::OnDiskSqlite(db_path) => (db_path.as_str(), "account-versions".to_string()),
            #[cfg(feature = "postgres")]
            TestType::Postgres { url, surfnet_id } => (url.as_str(), surfnet_id.clone()),
            _ => unreachable!("test case must provide persistent database storage"),
        };
        let config = SurfnetSvmConfig {
            surfnet_id,
            ..SurfnetSvmConfig::default()
        };
        let pubkey = Pubkey::new_unique();
        let last_block = {
            let (mut svm, _events_rx, _geyser_rx) =
                SurfnetSvm::new_with_db(Some(database_url), config.clone()).unwrap();
            svm.confirm_current_block().unwrap();
            svm.airdrop(&pubkey, 1_000_000_000).unwrap().unwrap();
            svm.shutdown();
            svm.slot_for_commitment(&CommitmentConfig::confirmed())
        };

        let (svm, _events_rx, _geyser_rx) =
            SurfnetSvm::new_with_db(Some(database_url), config).unwrap();
        assert_eq!(
            svm.slot_for_commitment(&CommitmentConfig::confirmed()),
            last_block
        );
        assert!(matches!(
            svm.account_at(last_block, GetAccountResult::None(pubkey))
                .unwrap(),
            GetAccountResult::None(_)
        ));
        assert_eq!(
            svm.get_account(&pubkey).unwrap().unwrap().lamports,
            1_000_000_000
        );
    }

    /// A restart keeps the chain as it was: the slots a time travel skipped stay skipped, the
    /// empty blocks read back with the height, hash and time they had, including a time set at
    /// the open slot, no slot is produced twice, and the height goes on.
    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_new_with_db_restores_time_travel_skips(test_type: TestType) {
        let (database_url, surfnet_id) = match &test_type {
            TestType::OnDiskSqlite(db_path) => (db_path.as_str(), "time-travel-skips".to_string()),
            #[cfg(feature = "postgres")]
            TestType::Postgres { url, surfnet_id } => (url.as_str(), surfnet_id.clone()),
            _ => unreachable!("test case must provide persistent database storage"),
        };
        let config = SurfnetSvmConfig {
            surfnet_id,
            ..SurfnetSvmConfig::default()
        };
        let read = |svm: &SurfnetSvm, slots: &[Slot]| -> Vec<(u64, String, i64, Slot)> {
            slots
                .iter()
                .map(|&slot| {
                    let block = svm.get_block_or_reconstruct(slot).unwrap().unwrap();
                    (
                        block.block_height,
                        block.hash,
                        block.block_time,
                        block.parent_slot,
                    )
                })
                .collect()
        };
        let (blocks, before, open, height) = {
            let (mut svm, _events_rx, _geyser_rx) =
                SurfnetSvm::new_with_db(Some(database_url), config.clone()).unwrap();
            svm.confirm_current_block().unwrap();
            let last_block = svm.get_latest_absolute_slot() - 1;
            let landing = last_block + 10;
            svm.travel_to(last_block + 5).unwrap();
            svm.travel_to(landing).unwrap();
            // `absoluteSlotAt` the open slot: a day earlier.
            svm.updated_at -= 24 * 60 * 60 * 1_000;
            let landing_time = ((svm.updated_at + svm.block_time_lag()) / 1_000) as i64;
            svm.travel_to(landing).unwrap();
            for _ in 0..3 {
                svm.confirm_current_block().unwrap();
            }
            let blocks = vec![last_block, landing, landing + 1, landing + 2];
            let before = read(&svm, &blocks);
            assert_eq!((before[1].2, before[1].3), (landing_time, last_block));
            svm.shutdown();
            let height = svm.latest_epoch_info.block_height;
            (blocks, before, svm.get_latest_absolute_slot(), height)
        };

        let (mut svm, _events_rx, _geyser_rx) =
            SurfnetSvm::new_with_db(Some(database_url), config).unwrap();
        assert_eq!(svm.get_latest_absolute_slot(), open);
        // The restart is no time travel: the last landing is still the travel's.
        assert_eq!(
            svm.landings.last_key_value().map(|(&slot, _)| slot),
            Some(blocks[1])
        );
        assert_eq!(read(&svm, &blocks), before);
        // SlotHashes holds the open slot and the blocks, each with the blockhash its
        // transactions used (the block before's), and no skipped slot.
        let slot_hashes = svm.inner.get_sysvar::<solana_slot_hashes::SlotHashes>();
        let hashes: Vec<_> = blocks[1..]
            .iter()
            .chain([&open])
            .map(|slot| slot_hashes.get(slot).copied())
            .collect();
        let streamed: Vec<_> = before
            .iter()
            .map(|block| Hash::from_str(&block.1).ok())
            .collect();
        assert_eq!(hashes, streamed);
        assert!(slot_hashes.get(&(blocks[0] + 1)).is_none());
        assert!(svm.get_block_or_reconstruct(blocks[0] + 1).is_err());
        svm.confirm_current_block().unwrap();
        assert_eq!(read(&svm, &[open])[0].0, height + 1);
    }

    #[test]
    fn test_builtin_idls_are_registered_once_across_restarts() {
        let test_type = TestType::sqlite();
        let TestType::OnDiskSqlite(database_url) = &test_type else {
            unreachable!()
        };
        let config = SurfnetSvmConfig {
            surfnet_id: "builtin-idls".to_string(),
            ..SurfnetSvmConfig::default()
        };
        for _ in 0..2 {
            let (mut svm, _events_rx, _geyser_rx) =
                SurfnetSvm::new_with_db(Some(database_url), config.clone()).unwrap();
            svm.confirm_current_block().unwrap();
            for (program_id, versions) in svm.registered_idls.into_iter().unwrap() {
                assert_eq!(versions.len(), 1, "{program_id}");
            }
            svm.shutdown();
        }
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_new_with_db_restores_last_checkpoint_slot_from_block_only_recovery(
        test_type: TestType,
    ) {
        let (database_url, surfnet_id) = match &test_type {
            TestType::OnDiskSqlite(db_path) => {
                (db_path.as_str(), "block-only-recovery".to_string())
            }
            #[cfg(feature = "postgres")]
            TestType::Postgres { url, surfnet_id } => (url.as_str(), surfnet_id.clone()),
            _ => unreachable!("test case must provide persistent database storage"),
        };
        let config = SurfnetSvmConfig {
            surfnet_id,
            ..SurfnetSvmConfig::default()
        };
        let block_slot = {
            let (mut svm, _events_rx, _geyser_rx) =
                SurfnetSvm::new_with_db(Some(database_url), config.clone()).unwrap();
            let block_slot = svm
                .checkpoint_interval_slots()
                .max(INITIAL_SLOT)
                .saturating_add(7);
            svm.blocks
                .store(
                    block_slot,
                    BlockHeader {
                        hash: SyntheticBlockhash::new(block_slot - 1).to_string(),
                        previous_blockhash: SyntheticBlockhash::new(block_slot - 2).to_string(),
                        parent_slot: block_slot - 1,
                        block_time: 0,
                        block_height: block_slot,
                        signatures: vec![Signature::new_unique()],
                    },
                )
                .unwrap();
            assert!(
                svm.slot_checkpoint
                    .get(&"latest_slot".to_string())
                    .unwrap()
                    .is_none()
            );
            // A database from before the genesis anchor holds no chain to continue.
            for key in ["genesis_slot", "genesis_height", "genesis_updated_at"] {
                svm.slot_checkpoint.take(&key.to_string()).unwrap();
            }
            svm.shutdown();
            block_slot
        };

        let (svm, _events_rx, _geyser_rx) =
            SurfnetSvm::new_with_db(Some(database_url), config).unwrap();
        assert_eq!(svm.get_latest_absolute_slot(), block_slot + 1);
        assert_eq!(svm.genesis_slot, block_slot + 1);
        assert_eq!(svm.last_checkpoint_slot, block_slot);
    }

    #[test]
    fn test_constructor_applies_startup_config() {
        let config = SurfnetSvmConfig {
            surfnet_id: "constructor-test".to_string(),
            feature_config: SvmFeatureConfig::new().disable(disable_fees_sysvar::id()),
            slot_time: 123,
            instruction_profiling_enabled: false,
            max_profiles: 17,
            log_bytes_limit: None,
            skip_blockhash_check: true,
        };
        let (svm, _events_rx, _geyser_rx) = SurfnetSvm::new(config).unwrap();

        assert_eq!(svm.slot_time, 123);
        assert!(!svm.instruction_profiling_enabled);
        assert_eq!(svm.max_profiles, 17);
        assert_eq!(svm.latest_epoch_info.absolute_slot, INITIAL_SLOT);
        assert_eq!(svm.genesis_slot, INITIAL_SLOT);
        assert!(!svm.feature_set.is_active(&disable_fees_sysvar::id()));

        let epoch_schedule = svm.inner.get_sysvar::<EpochSchedule>();
        assert!(!epoch_schedule.warmup);

        let registry = crate::scenarios::TemplateRegistry::new();
        let mut checked = 0usize;
        for (_, template) in registry.templates {
            // Templates for programs that publish no IDL have nothing to register.
            let Some(idl) = template.idl else { continue };
            let program_id = idl.address.clone();
            assert!(svm.registered_idls.get(&program_id).unwrap().is_some());
            checked += 1;
        }
        assert!(
            checked > 0,
            "no template carried an IDL, so this proved nothing about registration"
        );
        assert!(svm.skip_blockhash_check);
    }

    #[test]
    fn test_initialize_only_updates_remote_state() {
        let config = SurfnetSvmConfig {
            surfnet_id: "remote-init-test".to_string(),
            feature_config: SvmFeatureConfig::new().disable(disable_fees_sysvar::id()),
            slot_time: 321,
            instruction_profiling_enabled: false,
            max_profiles: 23,
            log_bytes_limit: None,
            skip_blockhash_check: false,
        };
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::new(config).unwrap();
        let epoch_info = EpochInfo {
            epoch: 7,
            slot_index: 4,
            slots_in_epoch: crate::surfnet::SLOTS_PER_EPOCH,
            absolute_slot: 777,
            block_height: 777,
            transaction_count: None,
        };

        svm.initialize(epoch_info.clone(), EpochSchedule::without_warmup())
            .unwrap();

        assert_eq!(svm.slot_time, 321);
        assert!(!svm.instruction_profiling_enabled);
        assert_eq!(svm.max_profiles, 23);
        assert!(!svm.feature_set.is_active(&disable_fees_sysvar::id()));
        // The local chain opens the slot after the remote's block, on top of it.
        assert_eq!(svm.genesis_slot, 778);
        svm.confirm_current_block().unwrap();
        let block = svm.get_block_or_reconstruct(778).unwrap().unwrap();
        assert_eq!((block.parent_slot, block.block_height), (777, 778));
    }

    #[test]
    fn test_clone_for_profiling_preserves_skip_blockhash_check() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        svm.skip_blockhash_check = true;

        let profiling_clone = svm.clone_for_profiling();
        assert!(profiling_clone.skip_blockhash_check);
    }

    #[test]
    fn test_blockhash_minted_during_finalized_warmup_stays_visible_at_finalized() {
        let (mut svm, _events_rx, _geyser_rx) = TestType::no_db().initialize_svm_with_features(
            SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id()),
        );
        let finalized = CommitmentConfig::finalized();
        let confirm_blocks = |svm: &mut SurfnetSvm, count: u64| {
            for _ in 0..count {
                svm.confirm_current_block().unwrap();
            }
        };

        // The chain is too short for finalized to have its own blockhash, so it hands out the tip.
        confirm_blocks(&mut svm, LEGACY_FINALIZATION_SLOT_THRESHOLD - 2);
        assert_eq!(svm.blockhash_for_commitment(&finalized), None);
        let warmup_blockhash = svm.latest_blockhash();
        assert!(svm.is_blockhash_visible_at(&warmup_blockhash, &finalized));

        // Still visible once the warmup ends, though it is not old enough yet.
        confirm_blocks(&mut svm, 1);
        assert!(svm.blockhash_for_commitment(&finalized).is_some());
        assert!(svm.is_blockhash_visible_at(&warmup_blockhash, &finalized));

        let fresh_blockhash = svm.latest_blockhash();
        assert!(svm.is_blockhash_visible_at(&fresh_blockhash, &CommitmentConfig::confirmed()));
        confirm_blocks(&mut svm, LEGACY_FINALIZATION_SLOT_THRESHOLD - 2);
        assert!(!svm.is_blockhash_visible_at(&fresh_blockhash, &finalized));
        confirm_blocks(&mut svm, 1);
        assert!(svm.is_blockhash_visible_at(&fresh_blockhash, &finalized));
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_send_transaction_rejects_invalid_blockhash_by_default(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let lamports = 1_000_000_000;
        let invalid_blockhash = Hash::new_unique();

        svm.airdrop(&payer.pubkey(), 2 * lamports).unwrap().unwrap();
        assert!(!svm.check_blockhash_is_recent(&invalid_blockhash));

        let tx = build_transfer_transaction(&payer, &recipient, lamports, invalid_blockhash);
        let err = svm.send_transaction(tx, false, false).unwrap_err().err;

        assert_eq!(err, TransactionError::BlockhashNotFound);
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_skip_blockhash_check_bypasses_send_simulate_and_estimate(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();
        let payer = Keypair::new();
        let recipient = Pubkey::new_unique();
        let lamports = 1_000_000_000;
        let invalid_blockhash = Hash::new_unique();

        svm.skip_blockhash_check = true;
        svm.airdrop(&payer.pubkey(), 2 * lamports).unwrap().unwrap();
        assert!(!svm.check_blockhash_is_recent(&invalid_blockhash));

        let tx = build_transfer_transaction(&payer, &recipient, lamports, invalid_blockhash);

        let estimate = svm.estimate_compute_units(&tx);
        assert!(
            estimate.success,
            "estimate should succeed when skip_blockhash_check is enabled: {:?}",
            estimate.error_message
        );

        let simulation = svm.simulate_transaction(tx.clone(), false);
        assert!(
            simulation.is_ok(),
            "simulation should succeed when skip_blockhash_check is enabled: {:?}",
            simulation.err()
        );

        let send_result = svm.send_transaction(tx, false, false);
        assert!(
            send_result.is_ok(),
            "send should succeed when skip_blockhash_check is enabled: {:?}",
            send_result.err().map(|err| err.err)
        );
    }

    /// Sends a lone `AdvanceNonceAccount`, whose authority is not the fee payer, over a fresh nonce
    /// account, once `tamper` has edited that account and the instruction. Signs over the stored
    /// nonce, or over the live blockhash. A `versioned` send is a v0 message that also transfers
    /// to an account loaded from a lookup table. Returns the SVM, the nonce address, the stored
    /// nonce and the outcome.
    fn send_advance_nonce(
        live_blockhash: bool,
        versioned: bool,
        tamper: fn(&mut Account, &mut solana_instruction::Instruction),
    ) -> (SurfnetSvm, Pubkey, Hash, Result<(), TransactionError>) {
        use solana_nonce::{
            state::{Data, DurableNonce, State},
            versions::Versions,
        };

        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (payer, authority, nonce) = (Keypair::new(), Keypair::new(), Pubkey::new_unique());
        svm.airdrop(&payer.pubkey(), 1_000_000_000)
            .unwrap()
            .unwrap();

        let stored = DurableNonce::from_blockhash(&Hash::new_unique());
        let state = State::Initialized(Data::new(authority.pubkey(), stored, 5_000));
        let mut account = Account {
            lamports: 1_000_000_000,
            data: bincode::serialize(&Versions::new(state)).unwrap(),
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };
        let mut advance = system_instruction::advance_nonce_account(&nonce, &authority.pubkey());
        tamper(&mut account, &mut advance);
        svm.set_account(&nonce, account).unwrap();

        let blockhash = if live_blockhash {
            svm.latest_blockhash()
        } else {
            *stored.as_hash()
        };
        let message = if versioned {
            use solana_address_lookup_table_interface::state::{
                AddressLookupTable, LookupTableMeta,
            };

            let (table, recipient) = (Pubkey::new_unique(), Pubkey::new_unique());
            let lookup_table = AddressLookupTable {
                meta: LookupTableMeta::default(),
                addresses: vec![recipient].into(),
            };
            svm.set_account(
                &table,
                Account {
                    lamports: 1_000_000_000,
                    data: lookup_table.serialize_for_tests().unwrap(),
                    owner: solana_address_lookup_table_interface::program::id(),
                    executable: false,
                    rent_epoch: 0,
                },
            )
            .unwrap();
            let transfer = system_instruction::transfer(&payer.pubkey(), &recipient, 1_000_000);
            let message = solana_message::v0::Message::try_compile(
                &payer.pubkey(),
                &[advance, transfer],
                &[solana_message::AddressLookupTableAccount {
                    key: table,
                    addresses: vec![recipient],
                }],
                blockhash,
            )
            .unwrap();
            assert_eq!(message.address_table_lookups[0].writable_indexes, [0]);
            VersionedMessage::V0(message)
        } else {
            VersionedMessage::Legacy(Message::new_with_blockhash(
                &[advance],
                Some(&payer.pubkey()),
                &blockhash,
            ))
        };
        let static_keys = message.static_account_keys();
        let signers: Vec<&Keypair> = [&payer, &authority]
            .into_iter()
            .filter(|signer| {
                static_keys[..message.header().num_required_signatures as usize]
                    .contains(&signer.pubkey())
            })
            .collect();
        let tx = VersionedTransaction::try_new(message, &signers).unwrap();
        let result = svm
            .send_transaction(tx, false, false)
            .map(|_| ())
            .map_err(|e| e.err);
        (svm, nonce, *stored.as_hash(), result)
    }

    #[test_case(false; "signed over the stored nonce")]
    #[test_case(true; "signed over a live blockhash")]
    fn test_durable_nonce_transaction_is_accepted_and_advances_the_nonce(live_blockhash: bool) {
        for versioned in [false, true] {
            let (svm, nonce, stored, result) =
                send_advance_nonce(live_blockhash, versioned, |_, _| {});

            assert_eq!(result, Ok(()), "versioned: {versioned}");
            let account = svm.get_account(&nonce).unwrap().unwrap();
            let versions: solana_nonce::versions::Versions =
                bincode::deserialize(&account.data).unwrap();
            assert!(
                matches!(
                    versions.state(),
                    solana_nonce::state::State::Initialized(data) if data.blockhash() != stored
                ),
                "versioned: {versioned}"
            );
        }
    }

    #[test_case(|account, _| account.owner = Pubkey::new_unique(); "nonce account not owned by the system program")]
    #[test_case(|account, _| account.data[..4].copy_from_slice(&0u32.to_le_bytes()); "legacy nonce version")]
    #[test_case(|account, _| account.data.push(0); "nonce account larger than a nonce")]
    #[test_case(|_, advance| advance.accounts[0].is_writable = false; "nonce account not writable")]
    #[test_case(|_, advance| advance.accounts[2].is_signer = false; "nonce authority did not sign")]
    fn test_invalid_durable_nonce_transaction_is_rejected(
        tamper: fn(&mut Account, &mut solana_instruction::Instruction),
    ) {
        for versioned in [false, true] {
            let (_svm, _nonce, _stored, result) = send_advance_nonce(false, versioned, tamper);

            assert_eq!(
                result,
                Err(TransactionError::BlockhashNotFound),
                "versioned: {versioned}"
            );
        }
    }

    // Feature configuration tests
    //
    // Feature sets are now fully determined at SVM construction time (see
    // `SurfnetSvm::build` and `compose_feature_set`). These tests therefore
    // construct an SVM with the desired `SvmFeatureConfig` and assert on the
    // resulting state, rather than mutating an existing SVM.

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_feature_set_empty_config_uses_mainnet_baseline(test_type: TestType) {
        let (svm, _events_rx, _geyser_rx) =
            test_type.initialize_svm_with_features(SvmFeatureConfig::new());

        let baseline = LiteSVM::mainnet_feature_set();
        assert_eq!(svm.feature_set.active(), baseline.active());
        assert_eq!(svm.feature_set.inactive(), baseline.inactive());
        assert!(svm.feature_set.is_active(&disable_fees_sysvar::id()));
        assert!(!svm.feature_set.is_active(&enable_loader_v4::id()));
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_feature_set_enable_feature(test_type: TestType) {
        // `enable_loader_v4` is not active on the mainnet baseline; an explicit
        // enable in the config should turn it on.
        let feature_id = enable_loader_v4::id();
        let (svm, _events_rx, _geyser_rx) =
            test_type.initialize_svm_with_features(SvmFeatureConfig::new().enable(feature_id));

        assert!(svm.feature_set.is_active(&feature_id));
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_feature_set_disable_feature(test_type: TestType) {
        // `disable_fees_sysvar` is active on the mainnet baseline; an explicit
        // disable in the config should turn it off.
        let feature_id = disable_fees_sysvar::id();
        let (svm, _events_rx, _geyser_rx) =
            test_type.initialize_svm_with_features(SvmFeatureConfig::new().disable(feature_id));

        assert!(!svm.feature_set.is_active(&feature_id));
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_feature_set_mainnet_baseline(test_type: TestType) {
        let (svm, _events_rx, _geyser_rx) =
            test_type.initialize_svm_with_features(SvmFeatureConfig::default());

        // Not active on mainnet → inactive.
        assert!(!svm.feature_set.is_active(&enable_loader_v4::id()));
        assert!(
            !svm.feature_set
                .is_active(&enable_extend_program_checked::id())
        );
        assert!(!svm.feature_set.is_active(&blake3_syscall_enabled::id()));
        assert!(
            !svm.feature_set
                .is_active(&raise_cpi_nesting_limit_to_8::id())
        );
        assert!(
            !svm.feature_set
                .is_active(&stake_raise_minimum_delegation_to_1_sol::id())
        );

        // Active on mainnet → active.
        assert!(svm.feature_set.is_active(&disable_fees_sysvar::id()));
        assert!(svm.feature_set.is_active(&curve25519_syscall_enabled::id()));
        assert!(
            svm.feature_set
                .is_active(&enable_sbpf_v1_deployment_and_execution::id())
        );
        assert!(
            svm.feature_set
                .is_active(&enable_sbpf_v2_deployment_and_execution::id())
        );
        assert!(
            svm.feature_set
                .is_active(&enable_sbpf_v3_deployment_and_execution::id())
        );
        assert!(
            svm.feature_set
                .is_active(&formalize_loaded_transaction_data_size::id())
        );
        assert!(
            svm.feature_set
                .is_active(&move_precompile_verification_to_svm::id())
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_feature_set_mainnet_with_override(test_type: TestType) {
        // Mainnet baseline + an explicit enable: the enabled feature should be
        // active while the rest of the mainnet baseline remains intact.
        let config = SvmFeatureConfig::default().enable(enable_loader_v4::id());
        let (svm, _events_rx, _geyser_rx) = test_type.initialize_svm_with_features(config);

        assert!(svm.feature_set.is_active(&enable_loader_v4::id()));
        assert!(!svm.feature_set.is_active(&blake3_syscall_enabled::id()));
        assert!(
            !svm.feature_set
                .is_active(&enable_extend_program_checked::id())
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_feature_set_multiple_changes(test_type: TestType) {
        let config = SvmFeatureConfig::new()
            .enable(enable_loader_v4::id())
            .enable(enable_sbpf_v2_deployment_and_execution::id())
            .disable(disable_fees_sysvar::id())
            .disable(blake3_syscall_enabled::id());

        let (svm, _events_rx, _geyser_rx) = test_type.initialize_svm_with_features(config);

        assert!(svm.feature_set.is_active(&enable_loader_v4::id()));
        assert!(
            svm.feature_set
                .is_active(&enable_sbpf_v2_deployment_and_execution::id())
        );
        assert!(!svm.feature_set.is_active(&disable_fees_sysvar::id()));
        assert!(!svm.feature_set.is_active(&blake3_syscall_enabled::id()));
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_feature_set_native_mint_present(test_type: TestType) {
        // Native mint must exist on a freshly constructed SVM regardless of
        // whether the user supplied feature overrides.
        let config = SvmFeatureConfig::new().disable(disable_fees_sysvar::id());
        let (svm, _events_rx, _geyser_rx) = test_type.initialize_svm_with_features(config);

        assert!(
            svm.inner
                .get_account(&spl_token_interface::native_mint::ID)
                .unwrap()
                .is_some()
        );
    }

    // Garbage collection tests

    /// LiteSVM starts LastRestartSlot at 0, so a rebuild must not drop the datasource's value.
    #[test]
    fn the_last_restart_slot_survives_garbage_collection_and_network_resets() {
        use solana_sysvar::last_restart_slot::LastRestartSlot;

        let last_restart_slot = LastRestartSlot {
            last_restart_slot: 246_464_040,
        };
        let (mut svm, _events_rx, _geyser_rx) = TestType::in_memory().initialize_svm();
        svm.inner.set_sysvar(&last_restart_slot);

        svm.inner.garbage_collect(svm.feature_set.clone());
        assert_eq!(
            svm.inner.get_sysvar::<LastRestartSlot>(),
            last_restart_slot,
            "after garbage collection"
        );

        let epoch_schedule = SurfnetSvm::default_epoch_schedule();
        svm.reset_network(
            SurfnetSvm::default_epoch_info(&epoch_schedule),
            epoch_schedule,
        )
        .unwrap();
        assert_eq!(
            svm.inner.get_sysvar::<LastRestartSlot>(),
            last_restart_slot,
            "after a network reset"
        );
    }

    /// Garbage collection rebuilds LiteSVM as a block closes, just before the block records its
    /// slot in SlotHistory, so the blocks recorded before it must survive the rebuild.
    #[test]
    fn slot_history_survives_garbage_collection() {
        let (mut svm, _events_rx, _geyser_rx) = TestType::in_memory().initialize_svm();
        let gc_slot = svm.garbage_collection_interval_slots();
        svm.latest_epoch_info.absolute_slot = gc_slot - 1;
        svm.latest_epoch_info.slot_index = gc_slot - 1;
        svm.confirm_current_block().unwrap();
        let mut expected = svm.inner.get_sysvar::<SlotHistory>();
        expected.add(gc_slot);

        svm.confirm_current_block().unwrap();

        assert!(svm.inner.get_sysvar::<SlotHistory>() == expected);
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_garbage_collected_account_tracking(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        let owner = Pubkey::new_unique();
        let account_pubkey = Pubkey::new_unique();

        let account = Account {
            lamports: 1000000,
            data: vec![1, 2, 3, 4, 5],
            owner,
            executable: false,
            rent_epoch: 0,
        };

        svm.set_account(&account_pubkey, account.clone()).unwrap();

        assert!(svm.get_account(&account_pubkey).unwrap().is_some());
        assert!(
            !svm.offline_accounts
                .contains_key(&account_pubkey.to_string())
                .unwrap()
        );
        assert_eq!(svm.get_account_owned_by(&owner).unwrap().len(), 1);

        let empty_account = Account::default();
        svm.update_account_registries(&account_pubkey, Some(&account), &empty_account)
            .unwrap();

        assert!(
            svm.offline_accounts
                .contains_key(&account_pubkey.to_string())
                .unwrap()
        );

        assert_eq!(svm.get_account_owned_by(&owner).unwrap().len(), 0);

        let owned_accounts = svm.get_account_owned_by(&owner).unwrap();
        assert!(!owned_accounts.iter().any(|(pk, _)| *pk == account_pubkey));
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_garbage_collected_token_account_cleanup(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        let token_owner = Pubkey::new_unique();
        let delegate = Pubkey::new_unique();
        let mint = Pubkey::new_unique();
        let token_account_pubkey = Pubkey::new_unique();

        let mut token_account_data = [0u8; TokenAccount::LEN];
        let token_account = TokenAccount {
            mint,
            owner: token_owner,
            amount: 1000,
            delegate: COption::Some(delegate),
            state: AccountState::Initialized,
            is_native: COption::None,
            delegated_amount: 500,
            close_authority: COption::None,
        };
        token_account.pack_into_slice(&mut token_account_data);

        let account = Account {
            lamports: 2000000,
            data: token_account_data.to_vec(),
            owner: spl_token_interface::id(),
            executable: false,
            rent_epoch: 0,
        };

        svm.set_account(&token_account_pubkey, account.clone())
            .unwrap();

        assert_eq!(
            svm.get_token_accounts_by_owner(&token_owner).unwrap().len(),
            1
        );
        assert_eq!(svm.get_token_accounts_by_delegate(&delegate).len(), 1);
        assert!(
            !svm.offline_accounts
                .contains_key(&token_account_pubkey.to_string())
                .unwrap()
        );

        let empty_account = Account::default();
        svm.update_account_registries(&token_account_pubkey, Some(&account), &empty_account)
            .unwrap();

        assert!(
            svm.offline_accounts
                .contains_key(&token_account_pubkey.to_string())
                .unwrap()
        );

        assert_eq!(
            svm.get_token_accounts_by_owner(&token_owner).unwrap().len(),
            0
        );
        assert_eq!(svm.get_token_accounts_by_delegate(&delegate).len(), 0);
        assert!(
            svm.token_accounts
                .get(&token_account_pubkey.to_string())
                .unwrap()
                .is_none()
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_is_slot_in_valid_range(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set up: genesis_slot = 100, latest absolute slot = 110
        svm.genesis_slot = 100;
        svm.latest_epoch_info.absolute_slot = 110;

        // Test slots within valid range
        assert!(
            svm.is_slot_in_valid_range(100),
            "genesis_slot should be valid"
        );
        assert!(
            svm.is_slot_in_valid_range(105),
            "middle slot should be valid"
        );
        assert!(
            svm.is_slot_in_valid_range(110),
            "latest slot should be valid"
        );

        // Test slots outside valid range
        assert!(
            !svm.is_slot_in_valid_range(99),
            "slot before genesis should be invalid"
        );
        assert!(
            !svm.is_slot_in_valid_range(111),
            "slot after latest should be invalid"
        );
        assert!(
            !svm.is_slot_in_valid_range(0),
            "slot 0 should be invalid when genesis > 0"
        );
        assert!(
            !svm.is_slot_in_valid_range(1000),
            "far future slot should be invalid"
        );
    }

    #[test]
    fn test_is_slot_in_valid_range_genesis_zero() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();

        // Set up: genesis_slot = 0, latest absolute slot = 50
        svm.genesis_slot = 0;
        svm.latest_epoch_info.absolute_slot = 50;

        // Test boundary conditions with genesis at 0
        assert!(
            svm.is_slot_in_valid_range(0),
            "slot 0 should be valid when genesis = 0"
        );
        assert!(
            svm.is_slot_in_valid_range(25),
            "middle slot should be valid"
        );
        assert!(
            svm.is_slot_in_valid_range(50),
            "latest slot should be valid"
        );
        assert!(
            !svm.is_slot_in_valid_range(51),
            "slot after latest should be invalid"
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_get_block_or_reconstruct_stored_block(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set up: genesis_slot = 0, latest absolute slot = 100
        svm.genesis_slot = 0;
        svm.latest_epoch_info.absolute_slot = 100;

        // Store a block with transactions
        let stored_block = BlockHeader {
            hash: "stored_block_hash".to_string(),
            previous_blockhash: "prev_hash".to_string(),
            parent_slot: 49,
            block_time: 1234567890,
            block_height: 50,
            signatures: vec![Signature::new_unique()],
        };
        svm.blocks.store(50, stored_block.clone()).unwrap();

        // Retrieve the stored block
        let result = svm.get_block_or_reconstruct(50).unwrap();
        assert!(result.is_some(), "should return stored block");
        let block = result.unwrap();
        assert_eq!(block.hash, "stored_block_hash");
        assert_eq!(block.signatures.len(), 1);
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_get_block_or_reconstruct_empty_block(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set up: genesis_slot = 0, latest absolute slot = 100
        svm.genesis_slot = 0;
        svm.latest_epoch_info.absolute_slot = 100;
        svm.genesis_updated_at = 1000000; // 1 second in ms
        svm.slot_time = 400; // 400ms per slot
        // A block at every slot from 0 to 99: slot 99's is the 100th, at height 100.
        svm.chain_tip = BlockIdentifier::new(100, "test_hash");

        // Request a slot that wasn't stored (no block stored at slot 50)
        let result = svm.get_block_or_reconstruct(50).unwrap();
        assert!(
            result.is_some(),
            "should reconstruct empty block for valid slot"
        );

        let block = result.unwrap();
        // Verify it's a reconstructed empty block
        assert!(
            block.signatures.is_empty(),
            "reconstructed block should have no signatures"
        );
        assert_eq!(block.block_height, 51);
        assert_eq!(block.hash, SyntheticBlockhash::new(50).to_string());
        assert_eq!(
            block.previous_blockhash,
            SyntheticBlockhash::new(49).to_string()
        );
        assert_eq!(block.parent_slot, 49);

        // Verify the block time is calculated correctly
        // genesis_updated_at (1000000ms) + (50 slots * 400ms) = 1020000ms = 1020 seconds
        assert_eq!(block.block_time, 1020);
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_get_block_or_reconstruct_out_of_range(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set up: genesis_slot = 100, latest absolute slot = 110
        svm.genesis_slot = 100;
        svm.latest_epoch_info.absolute_slot = 110;

        // Request slot before genesis
        let result = svm.get_block_or_reconstruct(50).unwrap();
        assert!(
            result.is_none(),
            "should return None for slot before genesis"
        );

        // Request slot after latest
        let result = svm.get_block_or_reconstruct(200).unwrap();
        assert!(result.is_none(), "should return None for slot after latest");
    }

    /// The blocks Geyser announced, and the slots it rooted, in the order it sent them.
    fn streamed_blocks_and_roots(events: &[GeyserEvent]) -> (Vec<GeyserBlockMetadata>, Vec<Slot>) {
        let (mut blocks, mut roots) = (vec![], vec![]);
        for event in events {
            match event {
                GeyserEvent::NotifyBlockMetadata(block) => blocks.push(block.clone()),
                GeyserEvent::UpdateSlotStatus {
                    slot,
                    status: GeyserSlotStatus::Rooted,
                    ..
                } => roots.push(*slot),
                _ => {}
            }
        }
        (blocks, roots)
    }

    /// `getBlock` answers each block as Geyser announced it, the empty blocks it reconstructs
    /// included.
    fn assert_blocks_read_as_streamed(svm: &SurfnetSvm, streamed: &[GeyserBlockMetadata]) {
        for block in streamed {
            let read = svm.get_block_or_reconstruct(block.slot).unwrap().unwrap();
            assert_eq!(
                (
                    read.hash,
                    read.previous_blockhash,
                    Some(read.block_height),
                    read.parent_slot,
                    Some(read.block_time)
                ),
                (
                    block.blockhash.clone(),
                    block.parent_blockhash.clone(),
                    block.block_height,
                    block.parent_slot,
                    block.block_time
                ),
                "slot {}",
                block.slot
            );
        }
    }

    /// The local chain starts at a slot that is not its height, so an empty block's height and
    /// hashes cannot be derived from its slot. A block's time is the Clock its transactions
    /// read under TowerBFT, and the time it ended under Alpenglow.
    #[test_case(false; "towerbft")]
    #[test_case(true; "alpenglow")]
    fn empty_blocks_read_back_as_streamed(alpenglow: bool) {
        let features = match alpenglow {
            true => SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id()),
            false => SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id()),
        };
        let (mut svm, _events_rx, geyser_rx) =
            TestType::no_db().initialize_svm_with_features(features);
        let mut clock_times = vec![];
        for _ in 0..5 {
            let opened = svm.updated_at as i64;
            assert_eq!(
                svm.inner.get_sysvar::<Clock>().unix_timestamp,
                opened / 1_000
            );
            clock_times.push(opened);
            svm.confirm_current_block().unwrap();
        }

        let (blocks, _) = streamed_blocks_and_roots(&geyser_rx.try_iter().collect::<Vec<_>>());
        let ended = if alpenglow { svm.slot_time as i64 } else { 0 };
        let expected: Vec<_> = clock_times
            .iter()
            .map(|t| Some((t + ended) / 1_000))
            .collect();
        let streamed: Vec<_> = blocks.iter().map(|block| block.block_time).collect();
        assert_eq!(streamed, expected);
        assert_blocks_read_as_streamed(&svm, &blocks);
    }

    /// Yellowstone gRPC v16 publishes a block only once Geyser has written its Clock,
    /// SlotHashes, SlotHistory and RecentBlockhashes in that slot; without them its slot, block
    /// and confirmed streams stay empty. A time travel's landing gets its own Clock.
    #[test]
    fn geyser_writes_the_sysvars_of_each_block() {
        use solana_sdk_ids::sysvar::{clock, recent_blockhashes, slot_hashes, slot_history};
        let sysvar_writes = |events: &[GeyserEvent], slot: Slot| -> Vec<(Pubkey, Account)> {
            events
                .iter()
                .filter_map(|event| match event {
                    GeyserEvent::UpdateAccount(update) if update.slot == slot => {
                        Some((update.pubkey, update.account.clone()))
                    }
                    _ => None,
                })
                .collect()
        };
        let (mut svm, _events_rx, geyser_rx) = SurfnetSvm::default();
        svm.announce_open_slot();
        let slot = svm.get_latest_absolute_slot();
        svm.confirm_current_block().unwrap();

        let events: Vec<_> = geyser_rx.try_iter().collect();
        let written: Vec<Pubkey> = sysvar_writes(&events, slot)
            .into_iter()
            .map(|(pubkey, _)| pubkey)
            .collect();
        assert_eq!(
            written,
            [
                clock::ID,
                slot_hashes::ID,
                slot_history::ID,
                recent_blockhashes::ID
            ]
        );
        assert_eq!(svm.inner.get_sysvar::<SlotHistory>().next_slot, slot + 1);

        let landing = svm.get_latest_absolute_slot() + 100;
        let clock = svm.inner.get_sysvar::<Clock>();
        svm.apply_time_travel(Clock {
            slot: landing,
            ..clock
        })
        .unwrap();
        let events: Vec<_> = geyser_rx.try_iter().collect();
        let (pubkey, account) = &sysvar_writes(&events, landing)[0];
        assert_eq!(*pubkey, clock::ID);
        let streamed: Clock = bincode::deserialize(&account.data).unwrap();
        assert_eq!(streamed.slot, landing);
    }

    #[test]
    fn clock_stays_positive_when_milliseconds_exceed_i64_max() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        svm.updated_at = i64::MAX as u64 + 1_200;

        for _ in 0..3 {
            svm.confirm_current_block().unwrap();
        }

        let clock = svm.inner.get_sysvar::<Clock>();
        assert!(clock.unix_timestamp > 0);
        assert_eq!(clock.unix_timestamp, (svm.updated_at / 1_000) as i64);
    }

    /// A forward time travel skips the slots it jumps, as a leader's missed slots are: the
    /// block it lands on is built on the last block, the skipped slots hold none, heights stay
    /// consecutive, and every block is rooted once and in order, the ones before the jump too.
    /// Two travels with no block between skip as one.
    #[test_case(false; "tower_bft")]
    #[test_case(true; "alpenglow")]
    fn time_travel_skips_the_slots_it_jumps(alpenglow: bool) {
        let features = if alpenglow {
            SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id())
        } else {
            SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id())
        };
        let (mut svm, _events_rx, geyser_rx) =
            TestType::no_db().initialize_svm_with_features(features);
        let finalized_blocks = svm.subscribe_for_block_updates(
            CommitmentLevel::Finalized,
            None,
            RpcBlockConfig::default(),
        );
        for _ in 0..3 {
            svm.confirm_current_block().unwrap();
        }
        let last_block = svm.get_latest_absolute_slot() - 1;
        let landing = last_block + 100;
        svm.travel_to(last_block + 50).unwrap();
        svm.travel_to(landing).unwrap();
        assert_eq!(
            svm.slot_for_commitment(&CommitmentConfig::confirmed()),
            last_block
        );
        // The open slot's SlotHashes entry moved to the landing: no skipped slot has one.
        let slot_hashes = svm.inner.get_sysvar::<SlotHashes>();
        assert_eq!(
            slot_hashes[..2],
            [(landing, svm.latest_blockhash()), slot_hashes[1]]
        );
        assert_eq!(slot_hashes[1].0, last_block);
        if alpenglow {
            assert_eq!(
                svm.slot_for_commitment(&CommitmentConfig::finalized()),
                last_block
            );
        }
        for _ in 0..=svm.finalization_slot_threshold() {
            svm.confirm_current_block().unwrap();
        }

        let events: Vec<_> = geyser_rx.try_iter().collect();
        let (blocks, roots) = streamed_blocks_and_roots(&events);
        for pair in blocks.windows(2) {
            assert_eq!(
                (pair[1].parent_slot, pair[1].block_height),
                (pair[0].slot, pair[0].block_height.map(|height| height + 1))
            );
        }
        assert!(blocks.iter().any(|block| block.slot == landing));
        assert_blocks_read_as_streamed(&svm, &blocks);
        // Rooted by now: Agave's `SlotSkipped`.
        for slot in last_block + 1..landing {
            let error = svm.get_block_or_reconstruct(slot).unwrap_err();
            assert_eq!(jsonrpc_core::Error::from(error).code.code(), -32007);
        }
        let produced: Vec<Slot> = blocks.iter().map(|block| block.slot).collect();
        assert_eq!(roots, produced[..roots.len()]);
        assert!(roots.contains(&last_block) && roots.contains(&landing));
        // Around the jump, Geyser hears each block's entry, then Completed, its metadata,
        // Processed and Confirmed; the landing announced on the last block before content can
        // reach it; each block rooted once, with its parent; and nothing for a skipped slot.
        let lifecycle: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                GeyserEvent::UpdateSlotStatus {
                    slot,
                    parent,
                    status,
                } => Some((*slot, format!("{status:?}"), *parent)),
                GeyserEvent::NotifyEntry(entry) => Some((entry.slot, "Entry".into(), None)),
                GeyserEvent::NotifyBlockMetadata(block) => {
                    Some((block.slot, "BlockMeta".into(), None))
                }
                _ => None,
            })
            .filter(|(slot, ..)| (last_block..=landing).contains(slot))
            .collect();
        let (last, before) = (last_block, last_block - 1);
        let mut expected = vec![
            (last, "CreatedBank", Some(before)),
            (last, "Entry", None),
            (last, "Completed", None),
            (last, "BlockMeta", None),
            (last, "Processed", Some(before)),
            (last, "Confirmed", None),
        ];
        if alpenglow {
            expected.push((last, "Rooted", Some(before)));
        }
        expected.extend([
            (last + 1, "CreatedBank", Some(last)),
            (last + 50, "CreatedBank", Some(last)),
            (landing, "CreatedBank", Some(last)),
            (landing, "Entry", None),
            (landing, "Completed", None),
            (landing, "BlockMeta", None),
            (landing, "Processed", Some(last)),
            (landing, "Confirmed", None),
        ]);
        if !alpenglow {
            expected.push((last, "Rooted", Some(before)));
        }
        expected.push((landing, "Rooted", Some(last)));
        let expected: Vec<_> = expected
            .into_iter()
            .map(|(slot, status, parent)| (slot, status.to_string(), parent))
            .collect();
        assert_eq!(lifecycle, expected);
        let finalized: Vec<Slot> = finalized_blocks
            .try_iter()
            .map(|update| update.slot)
            .collect();
        assert_eq!(finalized, roots);
        // Travelling back into the gap abandons the landing past it: the open slot holds a block.
        svm.travel_to(last_block + 10).unwrap();
        assert!(
            svm.get_block_or_reconstruct(last_block + 10)
                .unwrap()
                .is_some()
        );
    }

    /// A time travel as far as mainnet's slot costs the block that lands it no more than any
    /// other: rooting walks the runs of blocks, not the slots skipped between them. And its gap
    /// adds no depth: as a tower roots, one vote per block, the blocks before it root once 30
    /// blocks sit on top of them.
    #[test]
    fn a_jump_to_mainnet_slot_roots_the_blocks_before_it_by_block_depth() {
        let (mut svm, _events_rx, geyser_rx) = TestType::no_db().initialize_svm_with_features(
            SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id()),
        );
        for _ in 0..3 {
            svm.confirm_current_block().unwrap();
        }
        let landing = 458_887_083;
        svm.travel_to(landing).unwrap();
        let started = std::time::Instant::now();
        svm.confirm_current_block().unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(1));

        let (blocks, roots) = streamed_blocks_and_roots(&geyser_rx.try_iter().collect::<Vec<_>>());
        let before_jump: Vec<Slot> = blocks
            .iter()
            .map(|block| block.slot)
            .filter(|slot| *slot < landing)
            .collect();
        assert_eq!(before_jump.len(), 3);
        assert!(roots.is_empty());
        for _ in 1..svm.finalization_slot_threshold() - 1 {
            svm.confirm_current_block().unwrap();
        }
        assert_eq!(
            streamed_blocks_and_roots(&geyser_rx.try_iter().collect::<Vec<_>>()).1,
            before_jump
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    #[allow(deprecated)]
    fn test_reconstruct_sysvars_recent_blockhashes(test_type: TestType) {
        use solana_sysvar::recent_blockhashes::RecentBlockhashes;

        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set up: chain_tip.index = 10, genesis_slot = 0
        svm.chain_tip = BlockIdentifier::new(10, "test_hash");
        svm.genesis_slot = 0;
        svm.latest_epoch_info.absolute_slot = 10;

        svm.reconstruct_sysvars();

        // Verify RecentBlockhashes sysvar
        let recent_blockhashes = svm.inner.get_sysvar::<RecentBlockhashes>();

        // Should have 11 entries (indices 0 through 10)
        assert_eq!(recent_blockhashes.len(), 11);

        // First entry should be the hash for chain_tip.index (10)
        let expected_hash = SyntheticBlockhash::new(10);
        assert_eq!(
            recent_blockhashes.first().unwrap().blockhash,
            *expected_hash.hash(),
            "First blockhash should match SyntheticBlockhash for chain_tip.index"
        );

        // Last entry should be the hash for index 0
        let expected_last_hash = SyntheticBlockhash::new(0);
        assert_eq!(
            recent_blockhashes.last().unwrap().blockhash,
            *expected_last_hash.hash(),
            "Last blockhash should match SyntheticBlockhash for index 0"
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    #[allow(deprecated)]
    fn test_reconstruct_sysvars_slot_hashes(test_type: TestType) {
        use solana_slot_hashes::SlotHashes;

        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm_with_features(
            SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id()),
        );

        // Set up: genesis_slot = 100 at chain_tip.index 1, five blocks on (absolute slot = 105)
        svm.chain_tip = synthetic_chain_tip_at_index(6);
        svm.genesis_slot = 100;
        svm.latest_epoch_info.absolute_slot = 105;

        svm.reconstruct_sysvars();

        // Verify SlotHashes sysvar
        let slot_hashes = svm.inner.get_sysvar::<SlotHashes>();

        // Should include the finalized warmup window even though slots 74-99
        // are before the local genesis slot.
        assert_eq!(slot_hashes.len(), 32);
        assert!(
            slot_hashes.get(&74).is_some(),
            "SlotHashes should contain the finalized warmup floor"
        );
        // The open slot holds the blockhash its transactions use.
        assert_eq!(slot_hashes.get(&105), Some(&svm.latest_blockhash()));

        // Check that slot 100 maps to hash for index 0
        let expected_hash_100 = SyntheticBlockhash::new(0);
        let hash_for_100 = slot_hashes.get(&100);
        assert!(hash_for_100.is_some(), "SlotHashes should contain slot 100");
        assert_eq!(
            hash_for_100.unwrap(),
            expected_hash_100.hash(),
            "Hash for slot 100 should match SyntheticBlockhash for index 0"
        );

        // Closing slot 105 keys the next blockhash by the slot that opens, above the rebuilt
        // entries.
        let open_hash = svm.latest_blockhash();
        svm.confirm_current_block().unwrap();
        assert_eq!(
            svm.inner.get_sysvar::<SlotHashes>()[..2],
            [(106, svm.latest_blockhash()), (105, open_hash)]
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_reconstruct_sysvars_slot_hashes_cover_finalized_warmup(test_type: TestType) {
        use solana_slot_hashes::SlotHashes;

        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm_with_features(
            SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id()),
        );

        svm.chain_tip = BlockIdentifier::new(9, "test_hash");
        svm.genesis_slot = INITIAL_SLOT;
        svm.latest_epoch_info.absolute_slot = 40;

        svm.reconstruct_sysvars();

        let slot_hashes = svm.inner.get_sysvar::<SlotHashes>();

        assert_eq!(
            slot_hashes.len(),
            (LEGACY_FINALIZATION_SLOT_THRESHOLD + 1) as usize
        );
        assert!(
            slot_hashes.get(&9).is_some(),
            "SlotHashes should include finalized slot 9 during warmup"
        );
        assert!(
            slot_hashes.get(&40).is_some(),
            "SlotHashes should include the processed slot"
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    fn test_reconstruct_sysvars_clock(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set up: chain_tip.index = 50, genesis_slot = 2_161_000 (absolute slot 2_161_050, epoch 5)
        svm.chain_tip = BlockIdentifier::new(50, "test_hash");
        svm.genesis_slot = 2_161_000;
        svm.latest_epoch_info.absolute_slot = 2_161_050;
        svm.genesis_updated_at = 2_000_000; // 2 seconds in ms
        svm.slot_time = 400; // 400ms per slot
        // As after a restart, block production resumes earlier than the rebuilt Clock.
        svm.updated_at = 2_010_000;

        svm.reconstruct_sysvars();

        // Verify Clock sysvar
        let clock = svm.inner.get_sysvar::<Clock>();

        assert_eq!(clock.slot, 2_161_050, "Clock slot should be absolute slot");
        assert_eq!(
            clock.epoch, 5,
            "Clock epoch should come from the epoch schedule"
        );

        // Expected timestamp: genesis_updated_at + (50 slots * 400ms) = 2_000_000 + 20_000 = 2_020_000ms = 2020 seconds
        assert_eq!(
            clock.unix_timestamp, 2020,
            "Clock unix_timestamp should be calculated correctly"
        );
        // The epoch starts no later than the time the next blocks write.
        assert_eq!(clock.epoch_start_timestamp, 2010);
        assert_eq!(clock.leader_schedule_epoch, 6);
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    #[allow(deprecated)]
    fn test_reconstruct_sysvars_max_blockhashes(test_type: TestType) {
        use solana_slot_hashes::SlotHashes;
        use solana_sysvar::recent_blockhashes::RecentBlockhashes;

        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set up: chain_tip.index = 600 (more than MAX_RECENT_BLOCKHASHES_STANDARD)
        svm.chain_tip = BlockIdentifier::new(600, "test_hash");
        svm.genesis_slot = 0;
        svm.latest_epoch_info.absolute_slot = 600;

        svm.reconstruct_sysvars();

        // Verify RecentBlockhashes sysvar is capped at MAX_RECENT_BLOCKHASHES_STANDARD
        let recent_blockhashes = svm.inner.get_sysvar::<RecentBlockhashes>();

        assert_eq!(
            recent_blockhashes.len(),
            MAX_RECENT_BLOCKHASHES_STANDARD,
            "RecentBlockhashes should be capped at MAX_RECENT_BLOCKHASHES_STANDARD"
        );

        let slot_hashes = svm.inner.get_sysvar::<SlotHashes>();
        assert_eq!(
            slot_hashes.len(),
            MAX_SLOT_HASHES_ENTRIES,
            "SlotHashes should be capped at MAX_SLOT_HASHES_ENTRIES"
        );
        assert!(
            slot_hashes.get(&89).is_some(),
            "SlotHashes should retain the 512-slot floor"
        );
        assert!(
            slot_hashes.get(&88).is_none(),
            "SlotHashes should evict slots older than the 512-slot floor"
        );

        // First entry should still be for chain_tip.index (600)
        let expected_hash = SyntheticBlockhash::new(600);
        assert_eq!(
            recent_blockhashes.first().unwrap().blockhash,
            *expected_hash.hash(),
            "First blockhash should match SyntheticBlockhash for chain_tip.index"
        );

        // Last RecentBlockhashes entry should use its own cap.
        let expected_last_hash =
            SyntheticBlockhash::new(600 - MAX_RECENT_BLOCKHASHES_STANDARD as u64 + 1);
        assert_eq!(
            recent_blockhashes.last().unwrap().blockhash,
            *expected_last_hash.hash(),
            "Last blockhash should match SyntheticBlockhash for start_index"
        );
    }

    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    #[test_case(TestType::no_db(); "with no db")]
    #[cfg_attr(feature = "postgres", test_case(TestType::postgres(); "with postgres db"))]
    #[allow(deprecated)]
    fn test_reconstruct_sysvars_deterministic(test_type: TestType) {
        use solana_slot_hashes::SlotHashes;
        use solana_sysvar::recent_blockhashes::RecentBlockhashes;

        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();

        // Set up initial state
        svm.chain_tip = BlockIdentifier::new(25, "test_hash");
        svm.genesis_slot = 50;
        svm.latest_epoch_info.absolute_slot = 75;
        svm.latest_epoch_info.epoch = 2;
        svm.genesis_updated_at = 1_000_000;
        svm.slot_time = 400;

        // First reconstruction
        svm.reconstruct_sysvars();
        let blockhashes_1 = svm.inner.get_sysvar::<RecentBlockhashes>();
        let slot_hashes_1 = svm.inner.get_sysvar::<SlotHashes>();
        let clock_1 = svm.inner.get_sysvar::<Clock>();

        // Second reconstruction with same state
        svm.reconstruct_sysvars();
        let blockhashes_2 = svm.inner.get_sysvar::<RecentBlockhashes>();
        let slot_hashes_2 = svm.inner.get_sysvar::<SlotHashes>();
        let clock_2 = svm.inner.get_sysvar::<Clock>();

        // Verify determinism - results should be identical
        assert_eq!(blockhashes_1.len(), blockhashes_2.len());
        for (b1, b2) in blockhashes_1.iter().zip(blockhashes_2.iter()) {
            assert_eq!(
                b1.blockhash, b2.blockhash,
                "RecentBlockhashes should be deterministic"
            );
        }

        assert_eq!(slot_hashes_1.len(), slot_hashes_2.len());
        assert_eq!(clock_1.slot, clock_2.slot);
        assert_eq!(clock_1.epoch, clock_2.epoch);
        assert_eq!(clock_1.unix_timestamp, clock_2.unix_timestamp);
    }

    fn pick_known_feature_gate() -> Pubkey {
        *agave_feature_set::FEATURE_NAMES
            .keys()
            .next()
            .expect("agave_feature_set::FEATURE_NAMES is non-empty")
    }

    fn seed_filterable_accounts(svm: &mut SurfnetSvm) -> (Pubkey, Pubkey, Pubkey) {
        let user_pubkey = Pubkey::new_unique();
        let user_account = Account {
            lamports: 1_000_000,
            data: vec![],
            owner: system_program::id(),
            executable: false,
            rent_epoch: 0,
        };
        svm.set_account(&user_pubkey, user_account).unwrap();

        let sysvar_pubkey = Pubkey::new_unique();
        let sysvar_account = Account {
            lamports: 1,
            data: vec![1, 2, 3, 4],
            owner: solana_sdk_ids::sysvar::id(),
            executable: false,
            rent_epoch: 0,
        };
        svm.set_account(&sysvar_pubkey, sysvar_account).unwrap();

        let feature_pubkey = pick_known_feature_gate();
        let feature_account = Account {
            lamports: 1,
            data: vec![],
            owner: solana_sdk_ids::feature::id(),
            executable: false,
            rent_epoch: 0,
        };
        svm.set_account(&feature_pubkey, feature_account).unwrap();

        (user_pubkey, sysvar_pubkey, feature_pubkey)
    }

    #[test]
    fn test_export_snapshot_default_includes_sysvars_and_feature_gates() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (user, sysvar, feature) = seed_filterable_accounts(&mut svm);

        let snapshot = svm
            .export_snapshot(ExportSnapshotConfig::default())
            .unwrap();

        assert!(snapshot.contains_key(&user.to_string()));
        assert!(snapshot.contains_key(&sysvar.to_string()));
        assert!(snapshot.contains_key(&feature.to_string()));
    }

    #[test]
    fn test_export_snapshot_exclude_sysvars() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (user, sysvar, feature) = seed_filterable_accounts(&mut svm);

        let snapshot = svm
            .export_snapshot(ExportSnapshotConfig {
                filter: Some(ExportSnapshotFilter {
                    exclude_sysvars: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        assert!(snapshot.contains_key(&user.to_string()));
        assert!(!snapshot.contains_key(&sysvar.to_string()));
        assert!(snapshot.contains_key(&feature.to_string()));
    }

    #[test]
    fn test_export_snapshot_exclude_feature_gates() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (user, sysvar, feature) = seed_filterable_accounts(&mut svm);

        let snapshot = svm
            .export_snapshot(ExportSnapshotConfig {
                filter: Some(ExportSnapshotFilter {
                    exclude_feature_gates: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        assert!(snapshot.contains_key(&user.to_string()));
        assert!(snapshot.contains_key(&sysvar.to_string()));
        assert!(!snapshot.contains_key(&feature.to_string()));
    }

    #[test]
    fn test_export_snapshot_exclude_sysvars_and_feature_gates() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (user, sysvar, feature) = seed_filterable_accounts(&mut svm);

        let snapshot = svm
            .export_snapshot(ExportSnapshotConfig {
                filter: Some(ExportSnapshotFilter {
                    exclude_sysvars: Some(true),
                    exclude_feature_gates: Some(true),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        assert!(snapshot.contains_key(&user.to_string()));
        assert!(!snapshot.contains_key(&sysvar.to_string()));
        assert!(!snapshot.contains_key(&feature.to_string()));
    }

    #[test]
    fn test_export_snapshot_include_accounts_overrides_exclusions() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (_user, sysvar, feature) = seed_filterable_accounts(&mut svm);

        let snapshot = svm
            .export_snapshot(ExportSnapshotConfig {
                filter: Some(ExportSnapshotFilter {
                    exclude_sysvars: Some(true),
                    exclude_feature_gates: Some(true),
                    include_accounts: Some(vec![sysvar.to_string(), feature.to_string()]),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap();

        assert!(snapshot.contains_key(&sysvar.to_string()));
        assert!(snapshot.contains_key(&feature.to_string()));
    }

    // ==========================================
    // PDA Derivation Tests
    // ==========================================
    // These tests verify the AccountAddress::resolve() method from surfpool_types

    #[test]
    fn test_pda_derivation_with_string_seed() {
        // Test PDA derivation with a simple string seed
        let program_id = "11111111111111111111111111111111"; // System program
        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![surfpool_types::PdaSeed::String("test_seed".to_string())],
        };

        let result = address.resolve_simple();
        assert!(result.is_some(), "Should derive PDA with string seed");

        // Verify it matches direct derivation
        let program_pubkey = Pubkey::from_str(program_id).unwrap();
        let (expected_pda, _) = Pubkey::find_program_address(&[b"test_seed"], &program_pubkey);
        assert_eq!(result.unwrap(), expected_pda);
    }

    #[test]
    fn test_pda_derivation_with_pubkey_seed() {
        // Test PDA derivation with a pubkey seed
        let program_id = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
        let seed_pubkey = "So11111111111111111111111111111111111111112"; // Wrapped SOL

        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![surfpool_types::PdaSeed::Pubkey(seed_pubkey.to_string())],
        };

        let result = address.resolve_simple();
        assert!(result.is_some(), "Should derive PDA with pubkey seed");

        // Verify it matches direct derivation
        let program_pubkey = Pubkey::from_str(program_id).unwrap();
        let seed_pk = Pubkey::from_str(seed_pubkey).unwrap();
        let (expected_pda, _) = Pubkey::find_program_address(&[seed_pk.as_ref()], &program_pubkey);
        assert_eq!(result.unwrap(), expected_pda);
    }

    #[test]
    fn test_pda_derivation_with_multiple_seeds() {
        // Test PDA derivation with multiple seeds of different types
        let program_id = "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD"; // Kamino
        let lending_market = "ByYiZxp8QrdN9qbdtaAiePN8AAr3qvTPppNJDpf5DVJ5";
        let owner = "81BgcfZuZf9bESLvw3zDkh7cZmMtDwTPgkCvYu7zx26o";

        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![
                surfpool_types::PdaSeed::String("obligation".to_string()),
                surfpool_types::PdaSeed::Pubkey(lending_market.to_string()),
                surfpool_types::PdaSeed::Pubkey(owner.to_string()),
            ],
        };

        let result = address.resolve_simple();
        assert!(result.is_some(), "Should derive PDA with multiple seeds");

        // Verify it matches direct derivation
        let program_pubkey = Pubkey::from_str(program_id).unwrap();
        let market_pk = Pubkey::from_str(lending_market).unwrap();
        let owner_pk = Pubkey::from_str(owner).unwrap();
        let (expected_pda, _) = Pubkey::find_program_address(
            &[b"obligation", market_pk.as_ref(), owner_pk.as_ref()],
            &program_pubkey,
        );
        assert_eq!(result.unwrap(), expected_pda);
    }

    #[test]
    fn test_pda_derivation_with_bytes_seed() {
        // Test PDA derivation with raw bytes seed
        let program_id = "11111111111111111111111111111111";
        let bytes_seed = vec![1u8, 2, 3, 4, 5, 6, 7, 8];

        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![surfpool_types::PdaSeed::Bytes(bytes_seed.clone())],
        };

        let result = address.resolve_simple();
        assert!(result.is_some(), "Should derive PDA with bytes seed");

        // Verify it matches direct derivation
        let program_pubkey = Pubkey::from_str(program_id).unwrap();
        let (expected_pda, _) = Pubkey::find_program_address(&[&bytes_seed], &program_pubkey);
        assert_eq!(result.unwrap(), expected_pda);
    }

    #[test]
    fn test_pda_derivation_with_property_ref_pubkey() {
        // Test PDA derivation with PropertyRef that resolves to a pubkey
        let program_id = "11111111111111111111111111111111";
        let ref_pubkey = "So11111111111111111111111111111111111111112";

        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![surfpool_types::PdaSeed::PropertyRef(
                "my_pubkey".to_string(),
            )],
        };

        let mut values = HashMap::new();
        values.insert(
            "my_pubkey".to_string(),
            serde_json::Value::String(ref_pubkey.to_string()),
        );

        let result = address.resolve(Some(&values));
        assert!(
            result.is_some(),
            "Should derive PDA with property ref pubkey"
        );

        // Verify it matches direct derivation
        let program_pubkey = Pubkey::from_str(program_id).unwrap();
        let seed_pk = Pubkey::from_str(ref_pubkey).unwrap();
        let (expected_pda, _) = Pubkey::find_program_address(&[seed_pk.as_ref()], &program_pubkey);
        assert_eq!(result.unwrap(), expected_pda);
    }

    #[test]
    fn test_pda_derivation_with_property_ref_u64() {
        // Test PDA derivation with PropertyRef that resolves to a u64
        let program_id = "11111111111111111111111111111111";
        let ref_value: u64 = 12345;

        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![surfpool_types::PdaSeed::PropertyRef(
                "my_number".to_string(),
            )],
        };

        let mut values = HashMap::new();
        values.insert(
            "my_number".to_string(),
            serde_json::Value::Number(ref_value.into()),
        );

        let result = address.resolve(Some(&values));
        assert!(result.is_some(), "Should derive PDA with property ref u64");

        // Verify it matches direct derivation
        let program_pubkey = Pubkey::from_str(program_id).unwrap();
        let (expected_pda, _) =
            Pubkey::find_program_address(&[&ref_value.to_le_bytes()], &program_pubkey);
        assert_eq!(result.unwrap(), expected_pda);
    }

    #[test]
    fn test_pda_derivation_invalid_program_id() {
        // Test PDA derivation with invalid program ID
        let address = surfpool_types::AccountAddress::Pda {
            program_id: "invalid_program_id".to_string(),
            seeds: vec![surfpool_types::PdaSeed::String("test".to_string())],
        };

        let result = address.resolve_simple();
        assert!(result.is_none(), "Should fail with invalid program ID");
    }

    #[test]
    fn test_pda_derivation_invalid_pubkey_seed() {
        // Test PDA derivation with invalid pubkey in seed
        let program_id = "11111111111111111111111111111111";
        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![surfpool_types::PdaSeed::Pubkey(
                "not_a_valid_pubkey".to_string(),
            )],
        };

        let result = address.resolve_simple();
        assert!(result.is_none(), "Should fail with invalid pubkey seed");
    }

    #[test]
    fn test_pda_derivation_missing_property_ref() {
        // Test PDA derivation with missing PropertyRef
        let program_id = "11111111111111111111111111111111";
        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![surfpool_types::PdaSeed::PropertyRef(
                "nonexistent_property".to_string(),
            )],
        };

        let result = address.resolve_simple(); // No values provided
        assert!(result.is_none(), "Should fail with missing property ref");
    }

    #[test]
    fn test_pubkey_address_resolution() {
        // Test simple pubkey address resolution
        let pubkey_str = "So11111111111111111111111111111111111111112";
        let address = surfpool_types::AccountAddress::Pubkey(pubkey_str.to_string());

        let result = address.resolve_simple();
        assert!(result.is_some(), "Should resolve pubkey address");
        assert_eq!(result.unwrap(), Pubkey::from_str(pubkey_str).unwrap());
    }

    #[test]
    fn test_pda_deterministic() {
        // Test that PDA derivation is deterministic
        let program_id = "KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD";
        let address = surfpool_types::AccountAddress::Pda {
            program_id: program_id.to_string(),
            seeds: vec![
                surfpool_types::PdaSeed::String("reserve".to_string()),
                surfpool_types::PdaSeed::Pubkey(
                    "ByYiZxp8QrdN9qbdtaAiePN8AAr3qvTPppNJDpf5DVJ5".to_string(),
                ),
                surfpool_types::PdaSeed::Pubkey(
                    "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string(),
                ),
            ],
        };

        // Derive multiple times
        let result1 = address.resolve_simple();
        let result2 = address.resolve_simple();
        let result3 = address.resolve_simple();

        assert!(result1.is_some());
        assert_eq!(result1, result2, "PDA derivation should be deterministic");
        assert_eq!(result2, result3, "PDA derivation should be deterministic");
    }

    // ==========================================
    // Raydium CLMM Pool PDA Tests
    // ==========================================
    // These tests verify that we can correctly derive Raydium CLMM pool addresses
    // using the seeds: ["pool", amm_config, token_mint_0, token_mint_1]
    // Reference: https://github.com/raydium-io/raydium-clmm/blob/master/programs/amm/src/states/pool.rs

    #[test]
    fn test_raydium_clmm_sol_usdc_pool_derivation() {
        // Test deriving the well-known SOL/USDC CLMM pool address
        // Pool address: 3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv
        // Source: Fetched from mainnet Raydium CLMM pool account data

        let raydium_clmm_program = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";

        // The actual AMM config used by this pool (fetched from on-chain data)
        // This is NOT the standard 25bps config, it's a different one
        let amm_config = "3h2e43PunVA5K34vwKCLHWhZF4aZpyaC9RmxvshGAQpL";

        // Token mints as stored in the pool (from on-chain data)
        // Note: The order depends on how the pool was created, not just alphabetical sorting
        let token_mint_0 = "So11111111111111111111111111111111111111112"; // SOL
        let token_mint_1 = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v"; // USDC

        let address = surfpool_types::AccountAddress::Pda {
            program_id: raydium_clmm_program.to_string(),
            seeds: vec![
                surfpool_types::PdaSeed::String("pool".to_string()),
                surfpool_types::PdaSeed::Pubkey(amm_config.to_string()),
                surfpool_types::PdaSeed::Pubkey(token_mint_0.to_string()),
                surfpool_types::PdaSeed::Pubkey(token_mint_1.to_string()),
            ],
        };

        let result = address.resolve_simple();
        assert!(result.is_some(), "Should derive Raydium CLMM pool PDA");

        // Verify it matches the known pool address
        let expected_pool =
            Pubkey::from_str("3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv").unwrap();
        assert_eq!(
            result.unwrap(),
            expected_pool,
            "Derived pool address should match the known SOL/USDC CLMM pool"
        );
    }

    #[test]
    fn test_raydium_clmm_pool_with_property_refs() {
        // Test deriving a pool PDA using PropertyRef (simulating how the YAML template works)
        let raydium_clmm_program = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";

        let address = surfpool_types::AccountAddress::Pda {
            program_id: raydium_clmm_program.to_string(),
            seeds: vec![
                surfpool_types::PdaSeed::String("pool".to_string()),
                surfpool_types::PdaSeed::PropertyRef("amm_config".to_string()),
                surfpool_types::PdaSeed::PropertyRef("token_mint_0".to_string()),
                surfpool_types::PdaSeed::PropertyRef("token_mint_1".to_string()),
            ],
        };

        // Provide values via the HashMap (simulating user input)
        // Using the actual values from the mainnet SOL/USDC pool
        let mut values = HashMap::new();
        values.insert(
            "amm_config".to_string(),
            serde_json::Value::String("3h2e43PunVA5K34vwKCLHWhZF4aZpyaC9RmxvshGAQpL".to_string()),
        );
        values.insert(
            "token_mint_0".to_string(),
            serde_json::Value::String("So11111111111111111111111111111111111111112".to_string()),
        );
        values.insert(
            "token_mint_1".to_string(),
            serde_json::Value::String("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string()),
        );

        let result = address.resolve(Some(&values));
        assert!(
            result.is_some(),
            "Should derive pool PDA with property refs"
        );

        let expected_pool =
            Pubkey::from_str("3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv").unwrap();
        assert_eq!(
            result.unwrap(),
            expected_pool,
            "Property ref derived pool should match known pool"
        );
    }

    #[test]
    fn test_raydium_clmm_different_fee_tiers() {
        // Test that different fee tiers produce different pool addresses for the same token pair
        let raydium_clmm_program = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";

        // Same token pair (SOL/USDC)
        let token_mint_0 = "So11111111111111111111111111111111111111112";
        let token_mint_1 = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

        // Different fee tiers from our constants
        let fee_tiers = [
            (
                "ultra_tight",
                "4BLNHtVe942GSs4teSZqGX24xwKNkqU7bGgNn3iUiUpw",
            ), // 1 bps
            ("tight", "HfERMT5DRA6C1TAqecrJQFpmkf3wsWTMncqnj3RDg5aw"), // 5 bps
            ("standard", "E64NGkDLLCdQ2yFNPcavaKptrEgmiQaNykUuLC1Qgwyp"), // 25 bps
            ("wide", "A1BBtTYJd4i3xU8D6Tc2FzU6ZN4oXZWXKZnCxwbHXr8x"),  // 100 bps
        ];

        let mut derived_pools = Vec::new();

        for (tier_name, amm_config) in &fee_tiers {
            let address = surfpool_types::AccountAddress::Pda {
                program_id: raydium_clmm_program.to_string(),
                seeds: vec![
                    surfpool_types::PdaSeed::String("pool".to_string()),
                    surfpool_types::PdaSeed::Pubkey(amm_config.to_string()),
                    surfpool_types::PdaSeed::Pubkey(token_mint_0.to_string()),
                    surfpool_types::PdaSeed::Pubkey(token_mint_1.to_string()),
                ],
            };

            let result = address.resolve_simple();
            assert!(
                result.is_some(),
                "Should derive pool for {} fee tier",
                tier_name
            );
            derived_pools.push((tier_name, result.unwrap()));
        }

        // Verify all pools are different (different fee tiers = different pools)
        for i in 0..derived_pools.len() {
            for j in (i + 1)..derived_pools.len() {
                assert_ne!(
                    derived_pools[i].1, derived_pools[j].1,
                    "Pool for {} should differ from pool for {}",
                    derived_pools[i].0, derived_pools[j].0
                );
            }
        }

        // Verify PDA derivation is deterministic
        for (tier_name, amm_config) in &fee_tiers {
            let address = surfpool_types::AccountAddress::Pda {
                program_id: raydium_clmm_program.to_string(),
                seeds: vec![
                    surfpool_types::PdaSeed::String("pool".to_string()),
                    surfpool_types::PdaSeed::Pubkey(amm_config.to_string()),
                    surfpool_types::PdaSeed::Pubkey(token_mint_0.to_string()),
                    surfpool_types::PdaSeed::Pubkey(token_mint_1.to_string()),
                ],
            };
            let result2 = address.resolve_simple().unwrap();
            let original = derived_pools
                .iter()
                .find(|(name, _)| *name == tier_name)
                .unwrap();
            assert_eq!(
                original.1, result2,
                "PDA derivation should be deterministic for {} tier",
                tier_name
            );
        }
    }

    #[test]
    fn test_raydium_clmm_token_order_matters() {
        // Test that token mint order matters for PDA derivation
        // The pool PDA is derived from the exact token order used during pool creation
        let raydium_clmm_program = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";
        // Using the actual AMM config from the mainnet SOL/USDC pool
        let amm_config = "3h2e43PunVA5K34vwKCLHWhZF4aZpyaC9RmxvshGAQpL";

        let usdc = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
        let sol = "So11111111111111111111111111111111111111112";

        // Order as it appears in the actual pool (SOL first, USDC second)
        let address_sol_usdc = surfpool_types::AccountAddress::Pda {
            program_id: raydium_clmm_program.to_string(),
            seeds: vec![
                surfpool_types::PdaSeed::String("pool".to_string()),
                surfpool_types::PdaSeed::Pubkey(amm_config.to_string()),
                surfpool_types::PdaSeed::Pubkey(sol.to_string()),
                surfpool_types::PdaSeed::Pubkey(usdc.to_string()),
            ],
        };

        // Swapped order (USDC first, SOL second)
        let address_usdc_sol = surfpool_types::AccountAddress::Pda {
            program_id: raydium_clmm_program.to_string(),
            seeds: vec![
                surfpool_types::PdaSeed::String("pool".to_string()),
                surfpool_types::PdaSeed::Pubkey(amm_config.to_string()),
                surfpool_types::PdaSeed::Pubkey(usdc.to_string()),
                surfpool_types::PdaSeed::Pubkey(sol.to_string()),
            ],
        };

        let result_sol_usdc = address_sol_usdc.resolve_simple().unwrap();
        let result_usdc_sol = address_usdc_sol.resolve_simple().unwrap();

        // They should produce different PDAs
        assert_ne!(
            result_sol_usdc, result_usdc_sol,
            "Different token order should produce different PDA"
        );

        // Only the correct order (SOL, USDC) matches the known pool
        let expected_pool =
            Pubkey::from_str("3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv").unwrap();
        assert_eq!(
            result_sol_usdc, expected_pool,
            "SOL/USDC order should match known pool"
        );
        assert_ne!(
            result_usdc_sol, expected_pool,
            "USDC/SOL order should NOT match known pool"
        );
    }

    #[test]
    fn test_raydium_clmm_amm_config_derivation() {
        // Test that we can derive AMM config addresses from index
        // Seeds: ["amm_config", index.to_be_bytes()]
        let raydium_clmm_program = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";

        // Test known indices and their expected addresses
        let test_cases = [
            (0u16, "4BLNHtVe942GSs4teSZqGX24xwKNkqU7bGgNn3iUiUpw"), // ultra_tight
            (1u16, "E64NGkDLLCdQ2yFNPcavaKptrEgmiQaNykUuLC1Qgwyp"), // standard
            (2u16, "HfERMT5DRA6C1TAqecrJQFpmkf3wsWTMncqnj3RDg5aw"), // tight
            (3u16, "A1BBtTYJd4i3xU8D6Tc2FzU6ZN4oXZWXKZnCxwbHXr8x"), // wide
            (8u16, "3h2e43PunVA5K34vwKCLHWhZF4aZpyaC9RmxvshGAQpL"), // SOL/USDC main pool config
        ];

        for (index, expected_address) in &test_cases {
            let address = surfpool_types::AccountAddress::Pda {
                program_id: raydium_clmm_program.to_string(),
                seeds: vec![
                    surfpool_types::PdaSeed::String("amm_config".to_string()),
                    surfpool_types::PdaSeed::U16Be(*index),
                ],
            };

            let result = address.resolve_simple();
            assert!(
                result.is_some(),
                "Should derive AMM config for index {}",
                index
            );

            let expected = Pubkey::from_str(expected_address).unwrap();
            assert_eq!(
                result.unwrap(),
                expected,
                "AMM config for index {} should match",
                index
            );
        }
    }

    #[test]
    fn test_raydium_clmm_dynamic_pool_derivation() {
        // Test fully dynamic pool derivation:
        // 1. Derive AMM config from index using nested PDA
        // 2. Use that to derive pool address
        let raydium_clmm_program = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";

        // The SOL/USDC main pool uses config index 8
        let config_index = 8u16;
        let sol = "So11111111111111111111111111111111111111112";
        let usdc = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";

        // Using DerivedPda to dynamically derive the AMM config
        let address = surfpool_types::AccountAddress::Pda {
            program_id: raydium_clmm_program.to_string(),
            seeds: vec![
                surfpool_types::PdaSeed::String("pool".to_string()),
                // Nested PDA derivation for amm_config
                surfpool_types::PdaSeed::DerivedPda {
                    program_id: raydium_clmm_program.to_string(),
                    seeds: vec![
                        surfpool_types::PdaSeed::String("amm_config".to_string()),
                        surfpool_types::PdaSeed::U16Be(config_index),
                    ],
                },
                surfpool_types::PdaSeed::Pubkey(sol.to_string()),
                surfpool_types::PdaSeed::Pubkey(usdc.to_string()),
            ],
        };

        let result = address.resolve_simple();
        assert!(result.is_some(), "Should derive pool with nested PDA");

        // Should match the known SOL/USDC pool
        let expected_pool =
            Pubkey::from_str("3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv").unwrap();
        assert_eq!(
            result.unwrap(),
            expected_pool,
            "Dynamic derivation should match known SOL/USDC pool"
        );
    }

    #[test]
    fn test_raydium_clmm_dynamic_pool_with_property_refs() {
        // Test dynamic pool derivation using property refs (simulating YAML template)
        let raydium_clmm_program = "CAMMCzo5YL8w4VFF8KVHrK22GGUsp5VTaW7grrKgrWqK";

        let address = surfpool_types::AccountAddress::Pda {
            program_id: raydium_clmm_program.to_string(),
            seeds: vec![
                surfpool_types::PdaSeed::String("pool".to_string()),
                // Nested PDA derivation for amm_config using U16BeRef
                surfpool_types::PdaSeed::DerivedPda {
                    program_id: raydium_clmm_program.to_string(),
                    seeds: vec![
                        surfpool_types::PdaSeed::String("amm_config".to_string()),
                        surfpool_types::PdaSeed::U16BeRef("config_index".to_string()),
                    ],
                },
                surfpool_types::PdaSeed::PropertyRef("token_mint_0".to_string()),
                surfpool_types::PdaSeed::PropertyRef("token_mint_1".to_string()),
            ],
        };

        // Provide values (simulating user selecting from dropdowns)
        let mut values = HashMap::new();
        values.insert(
            "config_index".to_string(),
            serde_json::Value::Number(8.into()), // Index 8 for SOL/USDC main pool config
        );
        values.insert(
            "token_mint_0".to_string(),
            serde_json::Value::String("So11111111111111111111111111111111111111112".to_string()),
        );
        values.insert(
            "token_mint_1".to_string(),
            serde_json::Value::String("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".to_string()),
        );

        let result = address.resolve(Some(&values));
        assert!(result.is_some(), "Should derive pool with property refs");

        let expected_pool =
            Pubkey::from_str("3ucNos4NbumPLZNWztqGHNFFgkHeRMBQAVemeeomsUxv").unwrap();
        assert_eq!(
            result.unwrap(),
            expected_pool,
            "Property ref dynamic derivation should match known SOL/USDC pool"
        );
    }

    #[test]
    fn test_snapshot_export_restore_round_trip() {
        use std::{collections::HashMap, io::Write};

        use surfpool_types::AccountSnapshot;
        use tempfile::NamedTempFile;

        let (mut svm, _events_rx, _geyser_rx) =
            SurfnetSvm::new(SurfnetSvmConfig::default()).unwrap();

        // Create test accounts with different characteristics
        let test_accounts: Vec<(Pubkey, Account)> = vec![
            // Simple account with SOL
            (
                Pubkey::new_unique(),
                Account {
                    lamports: 1_000_000_000,
                    data: vec![],
                    owner: solana_sdk_ids::system_program::id(),
                    executable: false,
                    rent_epoch: 0,
                },
            ),
            // Account with data
            (
                Pubkey::new_unique(),
                Account {
                    lamports: 500_000,
                    data: vec![1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
                    owner: Pubkey::new_unique(),
                    executable: false,
                    rent_epoch: 100,
                },
            ),
            // Account with larger data
            (
                Pubkey::new_unique(),
                Account {
                    lamports: 2_000_000,
                    data: (0..=255u8).collect::<Vec<u8>>(),
                    owner: Pubkey::new_unique(),
                    executable: false,
                    rent_epoch: 200,
                },
            ),
        ];

        // Set all accounts in the SVM
        for (pubkey, account) in &test_accounts {
            svm.set_account(pubkey, account.clone())
                .expect("Failed to set account");
        }

        // Verify accounts are set correctly
        for (pubkey, expected_account) in &test_accounts {
            let actual_account = svm
                .get_account(pubkey)
                .expect("get_account should not error")
                .expect("Account should exist");
            assert_eq!(
                actual_account.lamports, expected_account.lamports,
                "Lamports should match for {}",
                pubkey
            );
            assert_eq!(
                actual_account.data, expected_account.data,
                "Data should match for {}",
                pubkey
            );
            assert_eq!(
                actual_account.owner, expected_account.owner,
                "Owner should match for {}",
                pubkey
            );
        }

        // Create a snapshot (simulating what export_snapshot does)
        let mut snapshot: HashMap<String, AccountSnapshot> = HashMap::new();
        for (pubkey, account) in &test_accounts {
            let account_snapshot = AccountSnapshot::new(
                account.lamports,
                account.owner.to_string(),
                account.executable,
                account.rent_epoch,
                general_purpose::STANDARD.encode(&account.data),
                None,
            );
            snapshot.insert(pubkey.to_string(), account_snapshot);
        }

        // Serialize snapshot to JSON
        let snapshot_json =
            serde_json::to_string_pretty(&snapshot).expect("Failed to serialize snapshot");

        // Write snapshot to a temp file
        let mut temp_file = NamedTempFile::new().expect("Failed to create temp file");
        temp_file
            .write_all(snapshot_json.as_bytes())
            .expect("Failed to write snapshot");
        let snapshot_path = temp_file.path().to_str().unwrap();

        // Create a new SVM instance and restore the snapshot
        let (mut svm2, _events_rx2, _geyser_rx2) =
            SurfnetSvm::new(SurfnetSvmConfig::default()).unwrap();

        // Verify accounts don't exist in new SVM
        for (pubkey, _) in &test_accounts {
            assert!(
                svm2.get_account(pubkey)
                    .expect("get_account should not error")
                    .is_none(),
                "Account {} should not exist in new SVM before restore",
                pubkey
            );
        }

        // Restore from snapshot
        let restored_count = svm2
            .restore_from_snapshot(snapshot_path)
            .expect("Failed to restore from snapshot");

        assert_eq!(
            restored_count,
            test_accounts.len(),
            "Should restore all accounts"
        );

        // Verify all accounts were restored correctly
        for (pubkey, expected_account) in &test_accounts {
            let restored_account = svm2
                .get_account(pubkey)
                .expect("get_account should not error")
                .unwrap_or_else(|| panic!("Account {} should exist after restore", pubkey));

            assert_eq!(
                restored_account.lamports, expected_account.lamports,
                "Lamports should match after restore for {}",
                pubkey
            );
            assert_eq!(
                restored_account.data, expected_account.data,
                "Data should match after restore for {}",
                pubkey
            );
            assert_eq!(
                restored_account.owner, expected_account.owner,
                "Owner should match after restore for {}",
                pubkey
            );
            assert_eq!(
                restored_account.executable, expected_account.executable,
                "Executable flag should match after restore for {}",
                pubkey
            );
            assert_eq!(
                restored_account.rent_epoch, expected_account.rent_epoch,
                "Rent epoch should match after restore for {}",
                pubkey
            );
        }
    }

    #[test]
    fn test_snapshot_restore_invalid_file() {
        let (mut svm, _events_rx, _geyser_rx) =
            SurfnetSvm::new(SurfnetSvmConfig::default()).unwrap();

        // Test with non-existent file
        let result = svm.restore_from_snapshot("/nonexistent/path/to/snapshot.json");
        assert!(result.is_err(), "Should fail with non-existent file");

        // Test with invalid JSON
        use std::io::Write;

        use tempfile::NamedTempFile;

        let mut temp_file = NamedTempFile::new().expect("Failed to create temp file");
        temp_file
            .write_all(b"not valid json")
            .expect("Failed to write");
        let invalid_json_path = temp_file.path().to_str().unwrap();

        let result = svm.restore_from_snapshot(invalid_json_path);
        assert!(result.is_err(), "Should fail with invalid JSON");
    }

    #[test]
    fn test_snapshot_restore_partial_failure() {
        use std::{collections::HashMap, io::Write};

        use surfpool_types::AccountSnapshot;
        use tempfile::NamedTempFile;

        let (mut svm, _events_rx, _geyser_rx) =
            SurfnetSvm::new(SurfnetSvmConfig::default()).unwrap();

        // Create a snapshot with one valid and one invalid account
        let mut snapshot: HashMap<String, AccountSnapshot> = HashMap::new();

        // Valid account
        let valid_pubkey = Pubkey::new_unique();
        snapshot.insert(
            valid_pubkey.to_string(),
            AccountSnapshot::new(
                1_000_000,
                solana_sdk_ids::system_program::id().to_string(),
                false,
                0,
                general_purpose::STANDARD.encode(&[1, 2, 3]),
                None,
            ),
        );

        // Account with invalid owner pubkey
        snapshot.insert(
            Pubkey::new_unique().to_string(),
            AccountSnapshot::new(
                500_000,
                "invalid_pubkey_string".to_string(), // Invalid owner
                false,
                0,
                general_purpose::STANDARD.encode(&[4, 5, 6]),
                None,
            ),
        );

        // Write snapshot to temp file
        let snapshot_json =
            serde_json::to_string_pretty(&snapshot).expect("Failed to serialize snapshot");
        let mut temp_file = NamedTempFile::new().expect("Failed to create temp file");
        temp_file
            .write_all(snapshot_json.as_bytes())
            .expect("Failed to write snapshot");
        let snapshot_path = temp_file.path().to_str().unwrap();

        // Restore should succeed but only restore the valid account
        let restored_count = svm
            .restore_from_snapshot(snapshot_path)
            .expect("Restore should succeed even with partial failures");

        assert_eq!(restored_count, 1, "Should restore only the valid account");

        // Verify the valid account was restored
        let restored_account = svm
            .get_account(&valid_pubkey)
            .expect("get_account should not error")
            .expect("Valid account should be restored");
        assert_eq!(restored_account.lamports, 1_000_000);
    }

    #[tokio::test]
    async fn test_scenario_relative_slot_overflow_is_an_error_not_a_wrap() {
        let (mut svm, _simnet_events_rx, _geyser_events_rx) = SurfnetSvm::default();
        let (account_pubkey, _instance) = scheduled_override_fixture(&mut svm);

        let mut far = surfpool_types::OverrideInstance::new(
            "kamino-obligation-health".to_string(),
            10,
            surfpool_types::AccountAddress::Pubkey(account_pubkey.to_string()),
        );
        far.scenario_relative_slot = 10;
        let scenario = surfpool_types::Scenario {
            id: "overflow".to_string(),
            name: "overflow".to_string(),
            description: String::new(),
            tags: vec![],
            overrides: vec![far],
            scripts: vec![],
        };

        assert!(
            svm.register_scenario(scenario, Some(u64::MAX - 1)).is_err(),
            "base slot plus relative slot overflows and must be rejected"
        );
    }

    #[tokio::test]
    async fn forged_scenario_override_notifies_subscribers_and_geyser_once() {
        const SLOT: u64 = 500;
        let (mut svm, _simnet_events_rx, geyser_events_rx) = SurfnetSvm::default();
        let (account_pubkey, instance) = scheduled_override_fixture(&mut svm);
        let account_updates = svm.subscribe_for_account_updates(&account_pubkey, None);
        let program_updates = svm.subscribe_for_program_updates(
            &Pubkey::from_str_const("KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD"),
            None,
            None,
        );

        svm.scheduled_overrides
            .store(SLOT, vec![instance.clone()])
            .expect("schedule override");
        svm.materialize_overrides_for_slot(&None, SLOT)
            .await
            .expect("materialize override");

        account_updates
            .try_recv()
            .expect("forged account should notify its account subscriber");
        program_updates
            .try_recv()
            .expect("forged account should notify its program subscriber");
        let updates = geyser_events_rx
            .try_iter()
            .filter_map(|event| match event {
                GeyserEvent::UpdateAccount(update) => Some(update),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(updates.len(), 1, "emit one Geyser account update");
        let update = updates.into_iter().next().expect("one update was checked");
        assert_eq!(update.pubkey, account_pubkey);
        assert_eq!(update.slot, SLOT);
        assert!(update.write_version > 0);
        assert!(update.sanitized_transaction.is_none());
        assert_eq!(
            &update.account.data[UNHEALTHY_OFFSET..UNHEALTHY_OFFSET + 16],
            &1_234u128.to_le_bytes()
        );

        // Reapplying the same value is not an account mutation and should stay silent.
        svm.scheduled_overrides
            .store(SLOT, vec![instance])
            .expect("reschedule unchanged override");
        svm.materialize_overrides_for_slot(&None, SLOT)
            .await
            .expect("materialize unchanged override");
        assert!(account_updates.try_recv().is_err());
        assert!(program_updates.try_recv().is_err());
        assert!(geyser_events_rx.try_iter().next().is_none());
    }

    /// Guards the ordering invariant only. The re-fetch that used to clobber the first override
    /// needs a remote client, so `remote_ctx: &None` cannot reproduce it here - that path is
    /// covered against a live fork.
    #[tokio::test]
    async fn test_two_fetching_overrides_on_one_account_both_apply() {
        const SLOT: u64 = 500;
        // immediately precedes unhealthy_borrow_value_sf in the Obligation layout
        const ALLOWED_OFFSET: usize = UNHEALTHY_OFFSET - 16;

        let (mut svm, _simnet_events_rx, _geyser_events_rx) = SurfnetSvm::default();
        let (account_pubkey, first) = scheduled_override_fixture(&mut svm);
        let mut first = first;
        first.fetch_before_use = true;

        let mut second = surfpool_types::OverrideInstance::new(
            "kamino-obligation-health".to_string(),
            0,
            surfpool_types::AccountAddress::Pubkey(account_pubkey.to_string()),
        )
        .with_values(HashMap::from([(
            "allowed_borrow_value_sf".to_string(),
            serde_json::json!(5_678u64),
        )]));
        second.fetch_before_use = true;

        svm.scheduled_overrides
            .store(SLOT, vec![first, second])
            .expect("schedule overrides");

        svm.materialize_overrides_for_slot(&None, SLOT)
            .await
            .expect("materialize");

        let account = svm
            .inner
            .get_account(&account_pubkey)
            .expect("get_account")
            .expect("account present");
        let read = |off: usize| {
            u128::from_le_bytes(account.data[off..off + 16].try_into().expect("16 bytes"))
        };
        assert_eq!(
            read(UNHEALTHY_OFFSET),
            1_234,
            "the first override must survive the second override's fetch"
        );
        assert_eq!(
            read(ALLOWED_OFFSET),
            5_678,
            "the second override must apply"
        );
    }

    /// The epoch, slot index and epoch length are the ones the epoch schedule gives the absolute
    /// slot, at start and as blocks cross an epoch boundary, with and without warmup.
    #[test]
    fn epoch_info_follows_the_absolute_slot() {
        for schedule in [
            EpochSchedule::without_warmup(),
            EpochSchedule::custom(432_000, 432_000, true),
        ] {
            let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
            svm.inner.set_sysvar(&schedule);
            let mut seen = vec![SurfnetSvm::default_epoch_info(&schedule)];
            svm.latest_epoch_info.absolute_slot = schedule.get_first_slot_in_epoch(1) - 2;
            for _ in 0..3 {
                svm.confirm_current_block().unwrap();
                seen.push(svm.latest_epoch_info.clone());
            }

            let actual = seen
                .iter()
                .map(|info| {
                    (
                        info.absolute_slot,
                        info.epoch,
                        info.slot_index,
                        info.slots_in_epoch,
                    )
                })
                .collect::<Vec<_>>();
            let expected = seen
                .iter()
                .map(|info| {
                    let (epoch, slot_index) = schedule.get_epoch_and_slot_index(info.absolute_slot);
                    (
                        info.absolute_slot,
                        epoch,
                        slot_index,
                        schedule.get_slots_in_epoch(epoch),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(actual, expected, "warmup: {}", schedule.warmup);
        }
    }

    /// Block after block, the Clock carries the epoch's start time over and resets it at the first
    /// block of the next epoch, with the leader schedule epoch the schedule gives the slot, as
    /// Agave's `Bank::update_clock` writes it.
    /// Under Alpenglow, the footer of the epoch's first block moves the epoch's start to the time
    /// that block ended (`Bank::update_clock_from_footer`).
    #[test_case(false; "towerbft")]
    #[test_case(true; "alpenglow")]
    fn clock_epoch_fields_follow_agave_across_an_epoch_boundary(alpenglow: bool) {
        let features = match alpenglow {
            true => SvmFeatureConfig::new().enable(agave_feature_set::alpenglow::id()),
            false => SvmFeatureConfig::new().disable(agave_feature_set::alpenglow::id()),
        };
        let (mut svm, _events_rx, _geyser_rx) =
            TestType::no_db().initialize_svm_with_features(features);
        svm.slot_time = 1_000;
        svm.updated_at = 1_000_000;
        svm.latest_epoch_info.absolute_slot = 431_998;
        svm.inner.set_sysvar(&Clock {
            slot: 431_998,
            epoch_start_timestamp: 7,
            epoch: 0,
            leader_schedule_epoch: 1,
            unix_timestamp: 1_000,
        });

        let mut seen = vec![];
        for _ in 0..3 {
            svm.confirm_current_block().unwrap();
            let clock = svm.inner.get_sysvar::<Clock>();
            seen.push((
                clock.slot,
                clock.unix_timestamp,
                clock.epoch,
                clock.epoch_start_timestamp,
                clock.leader_schedule_epoch,
            ));
        }

        assert_eq!(
            seen,
            [
                (431_999, 1_001, 0, 7, 1),
                (432_000, 1_002, 1, 1_002, 2),
                (432_001, 1_003, 1, if alpenglow { 1_003 } else { 1_002 }, 2),
            ]
        );
    }

    /// Garbage collection rebuilds LiteSVM, and must keep the epoch schedule the surfnet was
    /// started with: the epoch info is derived from it.
    #[test_case(TestType::sqlite(); "with on-disk sqlite db")]
    #[test_case(TestType::in_memory(); "with in-memory sqlite db")]
    fn garbage_collection_keeps_the_epoch_schedule(test_type: TestType) {
        let (mut svm, _events_rx, _geyser_rx) = test_type.initialize_svm();
        let gc_slot = svm.garbage_collection_interval_slots();
        svm.latest_epoch_info.absolute_slot = gc_slot;
        svm.latest_epoch_info.slot_index = gc_slot;

        svm.confirm_current_block().unwrap();

        let info = &svm.latest_epoch_info;
        assert_eq!(
            (
                svm.inner.get_sysvar::<EpochSchedule>(),
                info.absolute_slot,
                info.epoch,
                info.slot_index
            ),
            (EpochSchedule::without_warmup(), gc_slot + 1, 0, gc_slot + 1)
        );
    }

    #[test_case(1, 3_600_000, 60_000; "1ms slots")]
    #[test_case(DEFAULT_SLOT_TIME_MS, 14_400, 240; "default slots")]
    #[test_case(4_000, 900, 15; "4s slots")]
    fn maintenance_intervals_follow_slot_time(
        slot_time: u64,
        gc_slots: u64,
        checkpoint_slots: u64,
    ) {
        assert_eq!(
            interval_in_slots(None, GARBAGE_COLLECTION_INTERVAL_MS, slot_time),
            gc_slots
        );
        assert_eq!(
            interval_in_slots(None, CHECKPOINT_INTERVAL_MS, slot_time),
            checkpoint_slots
        );
    }

    #[test]
    fn maintenance_interval_override_and_bounds() {
        assert_eq!(interval_in_slots(Some(42), CHECKPOINT_INTERVAL_MS, 1), 42);
        assert_eq!(interval_in_slots(Some(0), CHECKPOINT_INTERVAL_MS, 1), 1);
        assert_eq!(interval_in_slots(None, CHECKPOINT_INTERVAL_MS, u64::MAX), 1);
        assert_eq!(
            interval_in_slots(None, CHECKPOINT_INTERVAL_MS, 0),
            CHECKPOINT_INTERVAL_MS
        );
    }

    #[test]
    fn maintenance_intervals_track_slot_time_updates() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        svm.slot_time = 4_000;
        assert_eq!(
            svm.checkpoint_interval_slots(),
            CHECKPOINT_INTERVAL_SLOTS_OVERRIDE.unwrap_or(15)
        );
        svm.slot_time = 1;
        assert_eq!(
            svm.garbage_collection_interval_slots(),
            GARBAGE_COLLECTION_INTERVAL_SLOTS_OVERRIDE
                .unwrap_or(3_600_000)
                .max(1)
        );
    }

    /// An account that changes owner is listed only under its new owner.
    #[test]
    fn an_account_is_listed_only_under_its_current_owner() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (account, old_owner, new_owner) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        let owned_by = |owner| Account {
            lamports: 1_000_000,
            owner,
            ..Default::default()
        };

        svm.set_account(&account, owned_by(old_owner)).unwrap();
        svm.set_account(&account, owned_by(new_owner)).unwrap();

        let listed = |svm: &SurfnetSvm, owner| {
            svm.get_account_owned_by(&owner)
                .unwrap()
                .into_iter()
                .map(|(pubkey, _)| pubkey)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            (listed(&svm, old_owner), listed(&svm, new_owner)),
            (vec![], vec![account])
        );
    }

    /// A scenario override writes an account like any other write, so the token index, which
    /// `getTokenLargestAccounts` reads, holds the amount the override set.
    #[tokio::test]
    async fn a_token_amount_override_reaches_the_token_index() {
        const SLOT: u64 = 500;
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (mint, token_account) = (Pubkey::new_unique(), Pubkey::new_unique());
        let mut data = vec![0; TokenAccount::LEN];
        TokenAccount {
            mint,
            owner: Pubkey::new_unique(),
            state: AccountState::Initialized,
            ..Default::default()
        }
        .pack_into_slice(&mut data);
        svm.set_account(
            &token_account,
            Account {
                lamports: 2_039_280,
                data,
                owner: spl_token_interface::ID,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
        let set_amount = surfpool_types::OverrideInstance::new(
            "token-amount".to_string(),
            0,
            surfpool_types::AccountAddress::Pubkey(token_account.to_string()),
        )
        .with_values(HashMap::from([(
            "amount".to_string(),
            serde_json::json!(500u64),
        )]));
        svm.scheduled_overrides
            .store(SLOT, vec![set_amount])
            .unwrap();

        svm.materialize_overrides_for_slot(&None, SLOT)
            .await
            .unwrap();

        let amounts = svm
            .get_token_accounts_by_mint(&mint)
            .into_iter()
            .map(|(pubkey, account)| (pubkey, account.amount()))
            .collect::<Vec<_>>();
        assert_eq!(amounts, vec![(token_account, 500)]);
    }

    /// An override whose values cannot be applied is skipped, like an IDL override that fails to
    /// forge, and the overrides after it in the same slot still apply.
    #[tokio::test]
    async fn a_bad_token_override_does_not_drop_the_overrides_after_it() {
        const SLOT: u64 = 500;
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (mint, token_account) = (Pubkey::new_unique(), Pubkey::new_unique());
        let mut data = vec![0; TokenAccount::LEN];
        TokenAccount {
            mint,
            owner: Pubkey::new_unique(),
            state: AccountState::Initialized,
            ..Default::default()
        }
        .pack_into_slice(&mut data);
        svm.set_account(
            &token_account,
            Account {
                lamports: 2_039_280,
                data,
                owner: spl_token_interface::ID,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
        let set_amount = |amount| {
            surfpool_types::OverrideInstance::new(
                "token-amount".to_string(),
                0,
                surfpool_types::AccountAddress::Pubkey(token_account.to_string()),
            )
            .with_values(HashMap::from([("amount".to_string(), amount)]))
        };
        svm.scheduled_overrides
            .store(
                SLOT,
                vec![
                    set_amount(serde_json::json!("not an amount")),
                    set_amount(serde_json::json!(500u64)),
                ],
            )
            .unwrap();

        let materialized = svm.materialize_overrides_for_slot(&None, SLOT).await;

        let amount = TokenAccount::unpack(&svm.get_account(&token_account).unwrap().unwrap().data)
            .unwrap()
            .amount;
        assert_eq!((materialized.is_ok(), amount), (true, 500));
    }

    /// An override that rewrites an account through its IDL notifies the account's subscribers,
    /// like any other write.
    #[tokio::test]
    async fn an_idl_override_notifies_account_subscribers() {
        const SLOT: u64 = 500;
        let (mut svm, _simnet_events_rx, _geyser_events_rx) = SurfnetSvm::default();
        let (account_pubkey, instance) = scheduled_override_fixture(&mut svm);
        let updates =
            svm.subscribe_for_account_updates(&account_pubkey, Some(UiAccountEncoding::Base64));
        svm.scheduled_overrides.store(SLOT, vec![instance]).unwrap();

        svm.materialize_overrides_for_slot(&None, SLOT)
            .await
            .unwrap();

        let account = svm.get_account(&account_pubkey).unwrap().unwrap();
        let (_, update) = updates
            .try_recv()
            .expect("the override must notify the account's subscribers");
        assert_eq!(update.data.decode(), Some(account.data));
    }

    #[tokio::test]
    async fn an_empty_keep_alive_list_stops_keep_alive_on_the_account_it_writes() {
        let (mut svm, _simnet_events_rx, _geyser_events_rx) = SurfnetSvm::default();
        let (account_pubkey, instance) = scheduled_override_fixture(&mut svm);
        let other = Pubkey::new_unique();
        for address in [account_pubkey, other] {
            svm.keep_alive_bindings.insert(KeepAliveBinding {
                template: "an-earlier-override".to_string(),
                import: 0,
                address,
            });
        }
        let mut play = async |slot: u64, keep_alive: serde_json::Value, values| {
            let mut instance = instance.clone().with_values(values);
            instance.keep_alive = Some(keep_alive);
            svm.scheduled_overrides.store(slot, vec![instance]).unwrap();
            svm.materialize_overrides_for_slot(&None, slot)
                .await
                .unwrap();
            svm.keep_alive_bindings
                .iter()
                .map(|binding| binding.address)
                .collect::<Vec<Pubkey>>()
        };
        let mut both = vec![account_pubkey, other];
        both.sort();

        let failed = HashMap::from([("nope".to_string(), serde_json::json!(1))]);
        assert_eq!(play(500, serde_json::json!([]), failed).await, both);
        for (slot, unsupported) in [
            (501, serde_json::json!([{}])),
            (502, serde_json::json!(false)),
        ] {
            assert_eq!(
                play(slot, unsupported, instance.values.clone()).await,
                both,
                "a failed write and a value other than [] stop nothing"
            );
        }
        assert_eq!(
            play(503, serde_json::json!([]), instance.values.clone()).await,
            vec![other],
            "only the written account stops"
        );
    }

    /// Serves one HTTP response with a chunked body and no Content-Length,
    /// so only the streamed byte count can reveal the body's size.
    async fn serve_chunked_once(chunks: Vec<Vec<u8>>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0u8; 1024];
            let _ = socket.read(&mut request).await;
            let _ = socket
                .write_all(
                    b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
                )
                .await;
            for chunk in chunks {
                let _ = socket
                    .write_all(format!("{:x}\r\n", chunk.len()).as_bytes())
                    .await;
                let _ = socket.write_all(&chunk).await;
                let _ = socket.write_all(b"\r\n").await;
            }
            let _ = socket.write_all(b"0\r\n\r\n").await;
        });
        format!("http://{addr}/snapshot.json")
    }

    #[tokio::test]
    async fn snapshot_download_rejects_body_over_limit_without_content_length() {
        let url = serve_chunked_once(vec![vec![b' '; 600], vec![b' '; 600]]).await;

        let err = SurfnetSvm::fetch_snapshot_from_url_with_limit(&url, 1024)
            .await
            .unwrap_err();

        assert!(
            err.to_string().contains("download limit"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn snapshot_download_parses_body_within_limit() {
        let url = serve_chunked_once(vec![
            b"{\"11111111111111111111111111111111\":".to_vec(),
            b"null}".to_vec(),
        ])
        .await;

        let snapshot = SurfnetSvm::fetch_snapshot_from_url_with_limit(&url, 1024)
            .await
            .unwrap();

        assert_eq!(snapshot.len(), 1);
        assert!(snapshot["11111111111111111111111111111111"].is_none());
    }
}
