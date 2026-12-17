use core::mem::size_of;
use std::{collections::HashMap, str::FromStr, sync::OnceLock};

use anchor_lang_idl::types::{
    IdlDefinedFields, IdlField, IdlInstruction, IdlInstructionAccountItem, IdlType, IdlTypeDef,
    IdlTypeDefTy,
};
use log::warn;
use phoenix_rise_accounts::{
    global_config::GlobalConfig,
    perp_asset_map::{FundingAccumulator, PerpAssetMetadata, PriceComponent},
    spline_collection::{
        GTC_LIFESPAN, SPLINE_REGION_CAPACITY, Spline, SplineCollection, TickRegion,
    },
};
use solana_account::Account;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_pubkey::Pubkey;
use solana_signer::Signer;
use solana_transaction::Transaction;
use surfpool_types::Idl;
use txtx_addon_network_svm::codec::idl::borsh_encode_value_to_idl_type;

use super::{
    market::{
        Market, MarketContext, invalid_perp_asset_map, map_entries, move_market, phoenix_markets,
        spot_asset, spot_assets, uncross_market,
    },
    trader::{cancel_order_writes, collateral_writes},
};
use crate::{
    error::{SurfpoolError, SurfpoolResult},
    scenarios::registry::PHOENIX_ETERNAL_IDL_CONTENT,
    surfnet::{
        remote::SurfnetRemoteClient,
        svm::{AccountUpdatePolicy, SurfnetSvm, json_to_txtx_value_for_idl_type},
    },
};

pub const PHOENIX_PROGRAM_ID: Pubkey =
    Pubkey::from_str_const("EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih");
pub const PHOENIX_GLOBAL_CONFIG: Pubkey =
    Pubkey::from_str_const("2zskx2iyCvb6Stg7RBZkt1f6MrF4dpYtMG3yMvKwqtUZ");
/// GlobalConfig names this map too; the mainnet tests check the two agree.
pub const PHOENIX_PERP_ASSET_MAP: Pubkey =
    Pubkey::from_str_const("2nHGAaEw3D5dd4hVueaUNoygkQFmoeKqRQWnSPqSMFUC");

pub fn log_authority() -> Pubkey {
    Pubkey::find_program_address(&[b"log"], &PHOENIX_PROGRAM_ID).0
}

/// The exchange-wide accounts, as GlobalConfig names them.
pub struct Exchange {
    pub config: GlobalConfig,
    pub perp_asset_map: Pubkey,
    pub global_trader_index: Pubkey,
    pub active_trader_buffer: Pubkey,
}

impl Exchange {
    /// Reads GlobalConfig from the local VM, after putting it and the program there, and on the
    /// first load the index, the buffer and every book ([`Exchange::hydrate_index_with_books`]).
    pub async fn load(
        svm: &mut SurfnetSvm,
        remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    ) -> SurfpoolResult<Self> {
        hydrate(
            svm,
            remote_ctx,
            &[PHOENIX_PROGRAM_ID, PHOENIX_GLOBAL_CONFIG],
        )
        .await?;
        let exchange = Self::from_config(&local_account(svm, &PHOENIX_GLOBAL_CONFIG)?)?;
        exchange.hydrate_index_with_books(svm, remote_ctx).await?;
        Ok(exchange)
    }

    /// Resting orders and the buffer's positions name traders by their node in the index, so a
    /// book fetched after the index can name a node the index has since freed. While the index is
    /// missing locally, it comes with the buffer and every book in one read. Past 100 accounts
    /// the client splits that read, and the parts can come from different slots.
    async fn hydrate_index_with_books(
        &self,
        svm: &mut SurfnetSvm,
        remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    ) -> SurfpoolResult<()> {
        if svm.inner.get_account(&self.global_trader_index)?.is_some() {
            return Ok(());
        }
        hydrate(svm, remote_ctx, &[self.perp_asset_map]).await?;
        let map = local_account(svm, &self.perp_asset_map)?;
        let mut group = vec![self.global_trader_index, self.active_trader_buffer];
        for entry in map_entries(&self.perp_asset_map, &map.data)? {
            let params = entry.metadata.static_market_params();
            group.push(Pubkey::new_from_array(params.market_account));
        }
        hydrate(svm, remote_ctx, &group).await
    }

    /// The exchange the GlobalConfig `account` describes.
    pub fn from_config(account: &Account) -> SurfpoolResult<Self> {
        let config = GlobalConfig::try_from_account_bytes(&account.data).map_err(|e| {
            SurfpoolError::invalid_account_data(
                PHOENIX_GLOBAL_CONFIG,
                "Expected the Phoenix Eternal GlobalConfig",
                Some(e),
            )
        })?;
        Ok(Self {
            perp_asset_map: Pubkey::new_from_array(config.perp_asset_map_key()),
            global_trader_index: Pubkey::new_from_array(config.global_trader_index_header_key()),
            active_trader_buffer: Pubkey::new_from_array(config.active_trader_buffer_header_key()),
            config,
        })
    }
}

pub fn phoenix_idl() -> &'static Idl {
    static IDL: OnceLock<Idl> = OnceLock::new();
    IDL.get_or_init(|| {
        serde_json::from_str(PHOENIX_ETERNAL_IDL_CONTENT).expect("the bundled Phoenix IDL parses")
    })
}

/// An Eternal instruction encoded from its IDL definition. Accounts are named as in the IDL, and
/// `args` holds one JSON value per IDL argument, shaped like its type.
pub fn phoenix_instruction(
    name: &str,
    accounts: &[(&str, Pubkey)],
    args: &serde_json::Value,
) -> SurfpoolResult<Instruction> {
    encode_instruction(name, accounts, args, true)
}

/// Like [`phoenix_instruction`], picking the accounts the instruction takes out of `known` and
/// ignoring the rest.
pub fn phoenix_instruction_from(
    name: &str,
    known: &[(&str, Pubkey)],
    args: &serde_json::Value,
) -> SurfpoolResult<Instruction> {
    encode_instruction(name, known, args, false)
}

fn instruction_definition(name: &str) -> SurfpoolResult<&'static IdlInstruction> {
    phoenix_idl()
        .instructions
        .iter()
        .find(|instruction| instruction.name == name)
        .ok_or_else(|| SurfpoolError::internal(format!("the Phoenix IDL has no {name}")))
}

fn encode_instruction(
    name: &str,
    accounts: &[(&str, Pubkey)],
    args: &serde_json::Value,
    strict: bool,
) -> SurfpoolResult<Instruction> {
    let idl = phoenix_idl();
    let program_id = Pubkey::from_str(&idl.address)
        .map_err(|e| SurfpoolError::internal(format!("invalid Phoenix IDL address: {e}")))?;
    let definition = instruction_definition(name)?;

    let mut data = definition.discriminator.clone();
    for arg in &definition.args {
        let value = args.get(&arg.name).ok_or_else(|| {
            SurfpoolError::internal(format!("{name} needs the argument {}", arg.name))
        })?;
        let value = json_to_txtx_value_for_idl_type(value, &arg.ty, &idl.types)?;
        let encoded = borsh_encode_value_to_idl_type(&value, &arg.ty, &idl.types, None)
            .map_err(|e| SurfpoolError::internal(format!("{name} {}: {e}", arg.name)))?;
        data.extend(encoded);
    }

    let mut metas = Vec::with_capacity(definition.accounts.len());
    // Phoenix reads an optional account by its position, so one left out ends the list.
    let mut left_out = None;
    for item in &definition.accounts {
        let IdlInstructionAccountItem::Single(account) = item else {
            return Err(SurfpoolError::internal(format!(
                "{name} groups its accounts, which the Phoenix IDL does not do"
            )));
        };
        let Some((_, pubkey)) = accounts.iter().find(|(given, _)| *given == account.name) else {
            if account.optional {
                left_out.get_or_insert(&account.name);
                continue;
            }
            return Err(SurfpoolError::internal(format!(
                "{name} needs the account {}",
                account.name
            )));
        };
        if let Some(optional) = left_out {
            return Err(SurfpoolError::internal(format!(
                "{name} takes the account {} only after {optional}",
                account.name
            )));
        }
        metas.push(AccountMeta {
            pubkey: *pubkey,
            is_signer: account.signer,
            is_writable: account.writable,
        });
    }
    if let Some((unknown, _)) = accounts.iter().filter(|_| strict).find(|(given, _)| {
        !definition
            .accounts
            .iter()
            .any(|item| matches!(item, IdlInstructionAccountItem::Single(a) if a.name == *given))
    }) {
        return Err(SurfpoolError::internal(format!(
            "{name} takes no account named {unknown}"
        )));
    }

    Ok(Instruction {
        program_id,
        accounts: metas,
        data,
    })
}

/// A market symbol as Phoenix stores it: its bytes, zero-padded to 16.
pub fn symbol_bytes(symbol: &str) -> [u8; 16] {
    let mut bytes = [0_u8; 16];
    let len = symbol.len().min(bytes.len());
    bytes[..len].copy_from_slice(&symbol.as_bytes()[..len]);
    bytes
}

/// The type `ty` names, when it names one in `types`.
fn defined<'t>(ty: &IdlType, types: &'t [IdlTypeDef]) -> Option<&'t IdlTypeDefTy> {
    let IdlType::Defined { name, .. } = ty else {
        return None;
    };
    types.iter().find(|t| &t.name == name).map(|t| &t.ty)
}

/// The arguments of `name` built from a template's flat values: every IDL field takes the value
/// named after it, a market symbol fills `perpAssetSymbol`, and an optional field left out is kept.
/// A field that is itself a struct of several fields takes them from the same values.
pub fn instruction_args(
    name: &str,
    values: &HashMap<String, serde_json::Value>,
    symbol: Option<&str>,
) -> SurfpoolResult<serde_json::Value> {
    let idl = phoenix_idl();
    let mut args = serde_json::Map::new();
    for arg in &instruction_definition(name)?.args {
        let Some(IdlTypeDefTy::Struct {
            fields: Some(IdlDefinedFields::Named(fields)),
        }) = defined(&arg.ty, &idl.types)
        else {
            return Err(SurfpoolError::internal(format!(
                "{name} {} is not a struct of named fields",
                arg.name
            )));
        };
        args.insert(arg.name.clone(), struct_args(name, fields, values, symbol)?);
    }
    Ok(args.into())
}

fn struct_args(
    name: &str,
    fields: &[IdlField],
    values: &HashMap<String, serde_json::Value>,
    symbol: Option<&str>,
) -> SurfpoolResult<serde_json::Value> {
    let types = &phoenix_idl().types;
    let mut object = serde_json::Map::new();
    for field in fields {
        let value = if field.name == "perpAssetSymbol" {
            let symbol = symbol
                .ok_or_else(|| SurfpoolError::internal(format!("{name} needs a market symbol")))?;
            serde_json::json!({ "symbolBytes": symbol_bytes(symbol) })
        } else if let Some(value) = given(values, &field.name) {
            shape(value, &field.ty, types)?
        } else if matches!(field.ty, IdlType::Option(_)) {
            serde_json::Value::Null
        } else if let Some(IdlTypeDefTy::Struct {
            fields: Some(IdlDefinedFields::Named(nested)),
        }) = defined(&field.ty, types)
            && nested.len() > 1
        {
            struct_args(name, nested, values, symbol)?
        } else {
            return Err(SurfpoolError::internal(format!(
                "{name} needs {}",
                field.name
            )));
        };
        object.insert(field.name.clone(), value);
    }
    Ok(object.into())
}

/// A template value in the JSON shape the IDL encoder expects for `ty`: decimal strings become
/// numbers, a bare value fills a one-field wrapper such as `BaseLots`, and a name picks a variant.
fn shape(
    value: &serde_json::Value,
    ty: &IdlType,
    types: &[IdlTypeDef],
) -> SurfpoolResult<serde_json::Value> {
    use serde_json::Value;
    let invalid = || SurfpoolError::internal(format!("{value} does not fit {ty:?}"));
    Ok(match (ty, value) {
        (IdlType::Option(_), Value::Null) => Value::Null,
        (IdlType::Option(inner), _) => shape(value, inner, types)?,
        (IdlType::Bool, Value::String(text)) => Value::Bool(text.parse().map_err(|_| invalid())?),
        (IdlType::U8 | IdlType::U16 | IdlType::U32 | IdlType::U64, Value::String(text)) => {
            Value::from(text.trim().parse::<u64>().map_err(|_| invalid())?)
        }
        (IdlType::I8 | IdlType::I16 | IdlType::I32 | IdlType::I64, Value::String(text)) => {
            Value::from(text.trim().parse::<i64>().map_err(|_| invalid())?)
        }
        (IdlType::Defined { .. }, _) => match (defined(ty, types), value) {
            (
                Some(IdlTypeDefTy::Struct {
                    fields: Some(IdlDefinedFields::Named(fields)),
                }),
                _,
            ) => match fields.as_slice() {
                [field] => serde_json::json!({ &field.name: shape(value, &field.ty, types)? }),
                _ => return Err(invalid()),
            },
            (Some(IdlTypeDefTy::Enum { .. }), Value::String(variant)) => {
                serde_json::json!({ variant: null })
            }
            _ => value.clone(),
        },
        _ => value.clone(),
    })
}

const FEE_PAYER_LAMPORTS: u64 = 1_000_000_000;
const COMPUTE_UNIT_LIMIT: u32 = 1_400_000;

/// Puts every listed account into the local VM, reading only the missing ones from the
/// upstream datasource, the way any account read does.
pub async fn hydrate(
    svm: &mut SurfnetSvm,
    remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    addresses: &[Pubkey],
) -> SurfpoolResult<()> {
    let mut missing = Vec::new();
    for address in addresses {
        if svm.inner.get_account(address)?.is_none() && !missing.contains(address) {
            missing.push(*address);
        }
    }
    if missing.is_empty() {
        return Ok(());
    }
    let phoenix_offline = svm
        .offline_accounts
        .get(&PHOENIX_PROGRAM_ID.to_string())?
        .is_some_and(|config| config.include_owned_accounts);
    for address in &missing {
        if phoenix_offline || svm.offline_accounts.contains_key(&address.to_string())? {
            return Err(SurfpoolError::internal(format!(
                "{address} is offline and missing locally"
            )));
        }
    }
    let (client, commitment) = remote_ctx.as_ref().ok_or_else(|| {
        SurfpoolError::internal(format!(
            "{} accounts are missing locally and there is no datasource",
            missing.len()
        ))
    })?;
    for fetched in client.get_multiple_accounts(&missing, *commitment).await? {
        svm.apply_account_update(fetched, AccountUpdatePolicy::HydrateIfAbsent)?;
    }
    Ok(())
}

pub(crate) fn local_account(svm: &SurfnetSvm, address: &Pubkey) -> SurfpoolResult<Account> {
    svm.inner
        .get_account(address)?
        .ok_or_else(|| SurfpoolError::internal(format!("{address} is missing locally")))
}

/// A copy of the local VM without signature checks, so instructions run as the signers they name.
/// Nothing reaches the local VM until the caller writes back what [`Sandbox::writes`] returns.
pub struct Sandbox<'a> {
    live: &'a SurfnetSvm,
    svm: SurfnetSvm,
    written: Vec<Pubkey>,
}

impl<'a> Sandbox<'a> {
    pub fn new(live: &'a SurfnetSvm) -> Self {
        let mut svm = live.clone_for_profiling();
        svm.inner.set_sigverify(false);
        Self {
            live,
            svm,
            written: Vec::new(),
        }
    }

    /// Runs the instructions in order; the first failing one fails the run.
    pub fn run(&mut self, instructions: &[Instruction]) -> SurfpoolResult<()> {
        for (index, instruction) in instructions.iter().enumerate() {
            self.send(instruction)
                .map_err(|e| SurfpoolError::internal(format!("instruction {index} failed: {e}")))?;
            for meta in &instruction.accounts {
                if meta.is_writable && !self.written.contains(&meta.pubkey) {
                    self.written.push(meta.pubkey);
                }
            }
        }
        Ok(())
    }

    /// The return data of a read-only instruction, such as a Hawkeye view.
    pub fn view(&mut self, instruction: &Instruction) -> SurfpoolResult<Vec<u8>> {
        self.send(instruction).map_err(SurfpoolError::internal)
    }

    /// The return data of a view that needs `setup` run before it in the same transaction, such
    /// as a scratch account allocated for it.
    pub fn view_after(
        &mut self,
        setup: &Instruction,
        view: &Instruction,
    ) -> SurfpoolResult<Vec<u8>> {
        self.send_all(&[setup.clone(), view.clone()])
            .map_err(SurfpoolError::internal)
    }

    /// A funded account in the copy, for an instruction that needs one to pay.
    pub fn funded(&mut self) -> SurfpoolResult<Pubkey> {
        let key = Keypair::new().pubkey();
        self.svm
            .inner
            .airdrop(&key, FEE_PAYER_LAMPORTS)
            .map_err(|failed| {
                SurfpoolError::internal(format!("funding an account failed: {:?}", failed.err))
            })?;
        Ok(key)
    }

    /// An account as the instructions run so far left it.
    pub fn account(&self, address: &Pubkey) -> SurfpoolResult<Account> {
        local_account(&self.svm, address)
    }

    /// Moves the copy's Clock one slot on. Phoenix fixes the mark it uses for risk for the rest of
    /// a slot once a risk action, such as a cancel, has read it.
    pub fn next_slot(&mut self) {
        let mut clock = self.svm.inner.get_sysvar::<Clock>();
        clock.slot += 1;
        self.svm.inner.set_sysvar(&clock);
    }

    /// Every account the instructions run so far changed, as it now is.
    pub fn writes(self) -> SurfpoolResult<Vec<(Pubkey, Account)>> {
        let mut changed = Vec::new();
        for pubkey in self.written {
            let Some(after) = self.svm.inner.get_account(&pubkey)? else {
                continue;
            };
            if self.live.inner.get_account(&pubkey)?.as_ref() != Some(&after) {
                changed.push((pubkey, after));
            }
        }
        Ok(changed)
    }

    fn send(&mut self, instruction: &Instruction) -> Result<Vec<u8>, String> {
        self.send_all(std::slice::from_ref(instruction))
    }

    /// `instructions` in one transaction; the return data is the last one's.
    fn send_all(&mut self, instructions: &[Instruction]) -> Result<Vec<u8>, String> {
        // A fresh payer gives every transaction its own signature.
        let payer = Keypair::new();
        self.svm
            .inner
            .airdrop(&payer.pubkey(), FEE_PAYER_LAMPORTS)
            .map_err(|failed| format!("funding the fee payer failed: {:?}", failed.err))?;
        let mut all = vec![ComputeBudgetInstruction::set_compute_unit_limit(
            COMPUTE_UNIT_LIMIT,
        )];
        all.extend_from_slice(instructions);
        let mut transaction = Transaction::new_with_payer(&all, Some(&payer.pubkey()));
        transaction.partial_sign(&[&payer], self.svm.inner.svm.latest_blockhash());
        self.svm
            .inner
            .send_transaction(transaction)
            .map(|meta| meta.return_data.data)
            .map_err(|failed| format!("{:?}; logs: {:?}", failed.err, failed.meta.logs))
    }
}

/// Writes every account of one Phoenix override, or puts back the ones already written when a
/// write fails: Phoenix needs its accounts to agree with each other. Returns the addresses written.
pub(crate) fn write_all_or_none(
    svm: &mut SurfnetSvm,
    writes: Vec<(Pubkey, Account)>,
    slot: u64,
) -> SurfpoolResult<Vec<Pubkey>> {
    // Read before any write: a write can change the local VM and then fail on its indexes.
    let befores = writes
        .iter()
        .map(|(pubkey, _)| svm.inner.get_account(pubkey))
        .collect::<SurfpoolResult<Vec<_>>>()?;
    let mut written: Vec<(Pubkey, Option<Account>)> = Vec::with_capacity(writes.len());
    for ((pubkey, account), before) in writes.into_iter().zip(befores) {
        written.push((pubkey, before));
        if let Err(error) = svm.set_scenario_override_account(&pubkey, account, slot) {
            let mut unrestored = Vec::new();
            for (pubkey, before) in written.into_iter().rev() {
                if matches!(svm.inner.get_account(&pubkey), Ok(now) if now == before) {
                    continue;
                }
                let created = before.is_none();
                // An empty account deletes one the write created.
                if let Err(e) =
                    svm.set_scenario_override_account(&pubkey, before.unwrap_or_default(), slot)
                {
                    unrestored.push(format!("{pubkey}: {e}"));
                }
                // A delete also marks the account offline, but before the write it could still be
                // fetched upstream.
                if created && let Err(e) = svm.offline_accounts.take(&pubkey.to_string()) {
                    unrestored.push(format!("{pubkey} stays offline: {e}"));
                }
            }
            if unrestored.is_empty() {
                return Err(error);
            }
            return Err(SurfpoolError::internal(format!(
                "{error}; putting the accounts back also failed for {}",
                unrestored.join(", ")
            )));
        }
    }
    Ok(written.into_iter().map(|(pubkey, _)| pubkey).collect())
}

/// Runs the instructions in a [`Sandbox`] and returns what they changed.
pub fn run_instructions(
    svm: &SurfnetSvm,
    instructions: &[Instruction],
) -> SurfpoolResult<Vec<(Pubkey, Account)>> {
    let mut sandbox = Sandbox::new(svm);
    sandbox.run(instructions)?;
    sandbox.writes()
}

/// Phoenix refuses a market once its readings are older than its stale threshold times its `u8`
/// `oracle_hard_stale_multiplier`, or than the threshold alone when that is 0. `u32::MAX` puts the
/// limit beyond any session and keeps within a `u64`.
const RAISED_STALE_THRESHOLD_SLOTS: u64 = u32::MAX as u64;

const TRADER_CAPABILITIES_TEMPLATE_ID: &str = "phoenix-trader-capabilities";
const MARKET_SYMBOL_FIELD: &str = "symbol";
const TRADER_FIELD: &str = "trader";
const TARGET_TICKS_FIELD: &str = "target_ticks";
const CHANGE_PERCENT_FIELD: &str = "change_percent";
const EFFECTIVE_COLLATERAL_FIELD: &str = "effective_collateral_usdc";
const SPOT_ASSET_FIELD: &str = "asset";
const PRICE_USD_FIELD: &str = "price_usd";
const PAYMENT_PERCENT_FIELD: &str = "payment_percent";

/// phoenix-rise-accounts keeps two fields of a spot collateral asset's own price private. In the
/// bytes of its `SpotCollateralMetadata`, the key that reports the price is at 144 and the stale
/// threshold, in slots, at 176.
const SPOT_PRICE_AUTHORITY_START: usize = 144;
const SPOT_STALE_THRESHOLD_START: usize = 176;

/// The GlobalConfig role that signs a configuration instruction on mainnet.
#[derive(Clone, Copy, Debug)]
enum Role {
    Root,
    Risk,
    Market,
}

/// Templates that run one of Phoenix's own configuration instructions, as the role that signs it
/// on mainnet. Each template's fields are named after the instruction's IDL fields.
const CONFIG_TEMPLATES: [(&str, &str, Role); 13] = [
    (
        "phoenix-market-risk-factors",
        "UpdatePerpRiskFactors",
        Role::Risk,
    ),
    (
        "phoenix-market-cancel-risk-factor",
        "UpdatePerpCancelRiskFactor",
        Role::Risk,
    ),
    (
        "phoenix-market-max-liquidation-size",
        "UpdatePerpMaxLiquidationSize",
        Role::Risk,
    ),
    (
        "phoenix-market-open-interest-cap",
        "UpdatePerpOpenInterestCap",
        Role::Risk,
    ),
    (
        "phoenix-market-funding",
        "UpdateFundingParameters",
        Role::Market,
    ),
    ("phoenix-market-fees", "UpdateMarketFees", Role::Market),
    ("phoenix-market-status", "ChangeMarketStatus", Role::Market),
    (
        "phoenix-exchange-status",
        "ChangeExchangeStatus",
        Role::Root,
    ),
    (
        "phoenix-withdraw-limits",
        "UpdateWithdrawRateLimits",
        Role::Root,
    ),
    (
        "phoenix-withdraw-parameters",
        "UpdateWithdrawParameters",
        Role::Risk,
    ),
    ("phoenix-trader-fees", "UpdateTraderFees", Role::Market),
    (
        TRADER_CAPABILITIES_TEMPLATE_ID,
        "SetTraderCapability",
        Role::Risk,
    ),
    (
        "phoenix-spot-collateral",
        "ConfigureSpotCollateral",
        Role::Risk,
    ),
];

/// The writes of a configuration template's instruction, signed by its GlobalConfig role, which
/// passes its own key as the permission account, as mainnet's configuration transactions do.
async fn run_config_template(
    svm: &mut SurfnetSvm,
    remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    template_id: &str,
    instruction: &str,
    role: Role,
    target: &Pubkey,
    values: &HashMap<String, serde_json::Value>,
) -> SurfpoolResult<Vec<(Pubkey, Account)>> {
    let exchange = Exchange::load(svm, remote_ctx).await?;
    let authority = Pubkey::new_from_array(match role {
        Role::Root => exchange.config.root_authority(),
        Role::Risk => exchange.config.risk_authority(),
        Role::Market => exchange.config.market_authority(),
    });
    let withdraw_queue = Pubkey::new_from_array(exchange.config.withdraw_queue_key());
    hydrate(
        svm,
        remote_ctx,
        &[
            exchange.perp_asset_map,
            exchange.global_trader_index,
            exchange.active_trader_buffer,
            withdraw_queue,
            *target,
        ],
    )
    .await?;
    let mut known = vec![
        ("phoenixProgram", PHOENIX_PROGRAM_ID),
        ("phoenixLogAuthority", log_authority()),
        ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
        ("authority", authority),
        ("maybePermissionAccount", authority),
        ("perpAssetMap", exchange.perp_asset_map),
        ("globalTraderIndex", exchange.global_trader_index),
        ("activeTraderBuffer", exchange.active_trader_buffer),
        ("withdrawQueueAccount", withdraw_queue),
        ("traderAccount", *target),
    ];
    let symbol = values
        .get(MARKET_SYMBOL_FIELD)
        .and_then(serde_json::Value::as_str);
    let mut values = values.clone();
    if let Some(symbol) = symbol {
        let map = local_account(svm, &exchange.perp_asset_map)?;
        let market = Market::find(&exchange.perp_asset_map, &map.data, symbol)?;
        hydrate(svm, remote_ctx, &[market.orderbook]).await?;
        known.push(("orderbook", market.orderbook));
        known.push(("orderbookAccount", market.orderbook));
        // UpdatePerpRiskFactors takes all three factors; one left out keeps its current value.
        if instruction == "UpdatePerpRiskFactors" {
            let fields = [
                "maintenanceRiskFactor",
                "backstopRiskFactor",
                "highRiskRiskFactor",
            ];
            for (field, current) in fields.into_iter().zip(market.risk_factors) {
                if given(&values, field).is_none() {
                    values.insert(field.to_string(), current.to_string().into());
                }
            }
        }
    }
    let mut instruction = instruction;
    if instruction == "ConfigureSpotCollateral" {
        let symbol = text_input(&values, SPOT_ASSET_FIELD)?;
        // Native SOL is not in the PerpAssetMap's spot list: GlobalConfig holds its settings.
        if symbol == "SOL" {
            instruction = "ConfigureNativeSol";
        } else {
            let map = local_account(svm, &exchange.perp_asset_map)?;
            let asset = spot_asset(&exchange.perp_asset_map, &map.data, symbol)?;
            values.insert("spotAssetIndex".to_string(), asset.asset_index.into());
        }
    }
    let args = if template_id == TRADER_CAPABILITIES_TEMPLATE_ID {
        capability_toggles(&values)?
    } else {
        instruction_args(instruction, &values, symbol)?
    };
    let encoded = phoenix_instruction_from(instruction, &known, &args)?;
    if instruction == "UpdateFundingParameters" {
        return run_funding_instruction(svm, encoded, &values);
    }
    run_instructions(svm, &[encoded])
}

/// The funding fields Phoenix added to `UpdateFundingParameters`: three options at its end, one
/// byte each when left out. A program from before them takes the instruction without those bytes.
const FUNDING_EXTENSIONS: [&str; 3] = [
    "fundingClampCenter",
    "fundingClampBandRadius",
    "fundingDivisor",
];

/// Runs the funding instruction as the bundled IDL encodes it. A snapshot can hold a Phoenix
/// program from before the extensions, so a refused instruction that sets none of them runs once
/// more without them, on its own copy of the local VM.
fn run_funding_instruction(
    svm: &SurfnetSvm,
    instruction: Instruction,
    values: &HashMap<String, serde_json::Value>,
) -> SurfpoolResult<Vec<(Pubkey, Account)>> {
    let current_error = match run_instructions(svm, std::slice::from_ref(&instruction)) {
        Ok(writes) => return Ok(writes),
        Err(error) => error,
    };
    let Some(legacy) = legacy_funding_instruction(instruction, values) else {
        return Err(current_error);
    };
    run_instructions(svm, &[legacy]).map_err(|legacy_error| {
        SurfpoolError::internal(format!(
            "funding instruction rejected in both formats; current: {current_error}; legacy: \
             {legacy_error}"
        ))
    })
}

/// The instruction without the extensions, or `None` when the override sets one of them, zero
/// included: a setting asked for is never dropped.
fn legacy_funding_instruction(
    mut instruction: Instruction,
    values: &HashMap<String, serde_json::Value>,
) -> Option<Instruction> {
    if FUNDING_EXTENSIONS
        .iter()
        .any(|field| given(values, field).is_some())
    {
        return None;
    }
    let legacy_len = instruction
        .data
        .len()
        .checked_sub(FUNDING_EXTENSIONS.len())?;
    if instruction.data[legacy_len..].iter().any(|tag| *tag != 0) {
        return None;
    }
    instruction.data.truncate(legacy_len);
    Some(instruction)
}

/// A template input, unless it was left out, left empty or null.
fn given<'v>(
    values: &'v HashMap<String, serde_json::Value>,
    field: &str,
) -> Option<&'v serde_json::Value> {
    values
        .get(field)
        .filter(|value| !value.is_null() && value.as_str() != Some(""))
}

/// `SetTraderCapability` takes a list of toggles; its template takes one boolean per Phoenix
/// capability, named after it, and toggles only those given.
fn capability_toggles(
    values: &HashMap<String, serde_json::Value>,
) -> SurfpoolResult<serde_json::Value> {
    const TARGETS: [&str; 6] = [
        "PlaceLimitOrder",
        "PlaceMarketOrder",
        "RiskIncreasingTrade",
        "RiskReducingTrade",
        "DepositCollateral",
        "WithdrawCollateral",
    ];
    let mut toggles = Vec::new();
    for target in TARGETS {
        let enable = match given(values, target) {
            None => continue,
            Some(serde_json::Value::Bool(enable)) => *enable,
            Some(serde_json::Value::String(text)) => text
                .parse()
                .map_err(|_| SurfpoolError::internal(format!("{target} must be true or false")))?,
            Some(other) => {
                return Err(SurfpoolError::internal(format!(
                    "{target} must be true or false, not {other}"
                )));
            }
        };
        toggles.push(serde_json::json!({ "target": { target: null }, "enable": enable }));
    }
    if toggles.is_empty() {
        return Err(SurfpoolError::internal(format!(
            "set at least one of {}",
            TARGETS.join(", ")
        )));
    }
    Ok(serde_json::json!({ "params": { "toggles": toggles } }))
}

/// The writes a Phoenix override needs, or `None` when the account takes the generic IDL path.
/// Each first keeps the markets usable ([`keep_markets_usable`]); `target_slot` is the slot played.
pub async fn prepare_phoenix_override(
    svm: &mut SurfnetSvm,
    template_id: &str,
    account_pubkey: &Pubkey,
    account: &Account,
    values: &HashMap<String, serde_json::Value>,
    remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    target_slot: u64,
) -> SurfpoolResult<Option<Vec<(Pubkey, Account)>>> {
    if !template_id.starts_with("phoenix-") && account.owner != PHOENIX_PROGRAM_ID {
        return Ok(None);
    }
    keep_markets_usable(svm, remote_ctx, target_slot).await;
    if let Some((_, instruction, role)) = CONFIG_TEMPLATES
        .iter()
        .find(|(config_template, ..)| *config_template == template_id)
    {
        return run_config_template(
            svm,
            remote_ctx,
            template_id,
            instruction,
            *role,
            account_pubkey,
            values,
        )
        .await
        .map(Some);
    }
    match template_id {
        "phoenix-market-move" => {
            let symbol = text_input(values, MARKET_SYMBOL_FIELD)?;
            let target_ticks = whole_number_input(values, TARGET_TICKS_FIELD)?;
            move_market(svm, remote_ctx, symbol, target_ticks)
                .await
                .map(Some)
        }
        "phoenix-market-uncross" => {
            let symbol = text_input(values, MARKET_SYMBOL_FIELD)?;
            uncross_market(svm, remote_ctx, symbol).await.map(Some)
        }
        "phoenix-oracle-price" => {
            let symbol = text_input(values, MARKET_SYMBOL_FIELD)?;
            let mut context = MarketContext::load(svm, remote_ctx, symbol).await?;
            let target_ticks = oracle_target(values, context.market.mark_ticks)?;
            run_instructions(svm, &context.oracle_reports(target_ticks)?).map(Some)
        }
        "phoenix-spot-price" => spot_price_writes(svm, remote_ctx, values).await.map(Some),
        "phoenix-market-funding-payment" => {
            let symbol = text_input(values, MARKET_SYMBOL_FIELD)?;
            let percent = given(values, PAYMENT_PERCENT_FIELD)
                .and_then(decimal)
                .ok_or_else(|| {
                    SurfpoolError::internal(format!(
                        "{PAYMENT_PERCENT_FIELD} must be a number such as 2 or -0.5"
                    ))
                })?;
            hydrate(svm, remote_ctx, &[PHOENIX_PERP_ASSET_MAP]).await?;
            let mut map = local_account(svm, &PHOENIX_PERP_ASSET_MAP)?;
            map.data = charge_funding(&PHOENIX_PERP_ASSET_MAP, &map.data, symbol, percent)?;
            Ok(Some(vec![(PHOENIX_PERP_ASSET_MAP, map)]))
        }
        "phoenix-trader-cancel-orders" => {
            let text = text_input(values, TRADER_FIELD)?;
            let trader = Pubkey::from_str(text).map_err(|e| {
                SurfpoolError::internal(format!("{TRADER_FIELD} '{text}' is not an address: {e}"))
            })?;
            let symbols = match values.get(MARKET_SYMBOL_FIELD) {
                None | Some(serde_json::Value::Null) => "",
                Some(serde_json::Value::String(text)) => text.as_str(),
                Some(_) => {
                    return Err(SurfpoolError::internal(format!(
                        "{MARKET_SYMBOL_FIELD} must be a string such as SOL, BTC, or empty for \
                         every market"
                    )));
                }
            };
            let markets: Vec<&str> = symbols
                .split(',')
                .map(str::trim)
                .filter(|symbol| !symbol.is_empty())
                .collect();
            cancel_order_writes(svm, remote_ctx, trader, &markets)
                .await
                .map(Some)
        }
        "phoenix-trader-collateral" => {
            let wanted = usdc_input(values, EFFECTIVE_COLLATERAL_FIELD)?;
            collateral_writes(svm, remote_ctx, *account_pubkey, account, wanted)
                .await
                .map(Some)
        }
        // Phoenix's other accounts take the generic IDL path.
        _ => Ok(None),
    }
}

fn text_input<'a>(
    values: &'a HashMap<String, serde_json::Value>,
    field: &str,
) -> SurfpoolResult<&'a str> {
    values
        .get(field)
        .and_then(serde_json::Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| SurfpoolError::internal(format!("{field} must be a non-empty string")))
}

fn whole_number_input<T: FromStr>(
    values: &HashMap<String, serde_json::Value>,
    field: &str,
) -> SurfpoolResult<T> {
    let parsed = match values.get(field) {
        Some(serde_json::Value::String(text)) => text.trim().parse().ok(),
        Some(serde_json::Value::Number(number)) => number.to_string().parse().ok(),
        _ => None,
    };
    parsed.ok_or_else(|| {
        SurfpoolError::internal(format!(
            "{field} must be a whole number, as a decimal string or a JSON number"
        ))
    })
}

/// A USDC amount such as "-12.5" in Phoenix's quote lots, a millionth of a USDC each, rounded to
/// the nearest lot.
fn usdc_input(values: &HashMap<String, serde_json::Value>, field: &str) -> SurfpoolResult<i64> {
    values
        .get(field)
        .and_then(decimal)
        .map(|usdc| (usdc * 1_000_000.0).round())
        .filter(|lots| lots.abs() < i64::MAX as f64)
        .map(|lots| lots as i64)
        .ok_or_else(|| {
            SurfpoolError::internal(format!(
                "{field} must be a USDC amount such as -12.5, as a decimal string or a JSON number"
            ))
        })
}

/// `target_ticks` as given, or `change_percent` applied to the market's mark.
fn oracle_target(
    values: &HashMap<String, serde_json::Value>,
    mark_ticks: u64,
) -> SurfpoolResult<u64> {
    match (
        given(values, TARGET_TICKS_FIELD),
        given(values, CHANGE_PERCENT_FIELD),
    ) {
        (Some(_), None) => whole_number_input(values, TARGET_TICKS_FIELD),
        (None, Some(percent)) => percent_of(mark_ticks, percent),
        _ => Err(SurfpoolError::internal(format!(
            "set exactly one of {TARGET_TICKS_FIELD} and {CHANGE_PERCENT_FIELD}"
        ))),
    }
}

/// `mark_ticks` moved by a percentage such as "-5" or "2.5", rounded to the nearest tick.
fn percent_of(mark_ticks: u64, percent: &serde_json::Value) -> SurfpoolResult<u64> {
    let change = decimal(percent).ok_or_else(|| {
        SurfpoolError::internal(format!(
            "{CHANGE_PERCENT_FIELD} must be a number such as -5 or 2.5, not {percent}"
        ))
    })?;
    let moved = (mark_ticks as f64 * (1.0 + change / 100.0)).round();
    if moved < 1.0 {
        return Err(SurfpoolError::internal(format!(
            "{CHANGE_PERCENT_FIELD} {change} leaves no positive price from {mark_ticks} ticks"
        )));
    }
    Ok(moved as u64)
}

/// The writes of `SetSpotAssetPrice` on a spot collateral asset that has its own oracle price,
/// signed by the key that reports it on mainnet.
async fn spot_price_writes(
    svm: &mut SurfnetSvm,
    remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    values: &HashMap<String, serde_json::Value>,
) -> SurfpoolResult<Vec<(Pubkey, Account)>> {
    let exchange = Exchange::load(svm, remote_ctx).await?;
    hydrate(svm, remote_ctx, &[exchange.perp_asset_map]).await?;
    let map = local_account(svm, &exchange.perp_asset_map)?;
    let symbol = text_input(values, SPOT_ASSET_FIELD)?;
    let asset = spot_asset(&exchange.perp_asset_map, &map.data, symbol)?;
    let Some(price) = asset.metadata.oracle_price() else {
        return Err(SurfpoolError::internal(format!(
            "{symbol} is valued at the oracle price of a perpetual market; move that market with \
             phoenix-oracle-price"
        )));
    };
    let current_usd = price.ticks().as_inner() as f64
        * price.tick_size().as_inner() as f64
        * 10_f64.powi(i32::from(price.base_lot_decimals()) - 6);
    let value = spot_price_value(values, current_usd, price.price_expo())?;
    let mut authority = [0_u8; 32];
    authority
        .copy_from_slice(&bytemuck::bytes_of(&asset.metadata)[SPOT_PRICE_AUTHORITY_START..][..32]);
    let set_price = phoenix_instruction(
        "SetSpotAssetPrice",
        &[
            ("phoenixProgram", PHOENIX_PROGRAM_ID),
            ("phoenixLogAuthority", log_authority()),
            ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
            ("proxyAuthority", Pubkey::new_from_array(authority)),
            ("spotAssetMap", exchange.perp_asset_map),
        ],
        &serde_json::json!({ "params": {
            "symbol": { "symbolBytes": symbol_bytes(symbol) },
            "assetIndex": asset.asset_index,
            "price": { "value": value, "expo": price.price_expo() },
        } }),
    )?;
    run_instructions(svm, &[set_price])
}

/// The price `SetSpotAssetPrice` takes at the asset's exponent: `price_usd` as given, or
/// `change_percent` applied to the current price in USD.
fn spot_price_value(
    values: &HashMap<String, serde_json::Value>,
    current_usd: f64,
    expo: u8,
) -> SurfpoolResult<u64> {
    let usd = match (
        given(values, PRICE_USD_FIELD),
        given(values, CHANGE_PERCENT_FIELD),
    ) {
        (Some(usd), None) => decimal(usd),
        (None, Some(percent)) => {
            decimal(percent).map(|percent| current_usd * (1.0 + percent / 100.0))
        }
        _ => {
            return Err(SurfpoolError::internal(format!(
                "set exactly one of {PRICE_USD_FIELD} and {CHANGE_PERCENT_FIELD}"
            )));
        }
    };
    usd.map(|usd| (usd * 10_f64.powi(i32::from(expo))).round())
        .filter(|value| (1.0..u64::MAX as f64).contains(value))
        .map(|value| value as u64)
        .ok_or_else(|| {
            SurfpoolError::internal(format!(
                "{PRICE_USD_FIELD} or {CHANGE_PERCENT_FIELD} must be a number that leaves a \
                 positive price"
            ))
        })
}

/// A decimal string or a JSON number, while it is finite.
fn decimal(value: &serde_json::Value) -> Option<f64> {
    match value {
        serde_json::Value::String(text) => text.trim().parse::<f64>().ok(),
        serde_json::Value::Number(number) => number.as_f64(),
        _ => None,
    }
    .filter(|value| value.is_finite())
}

/// Nothing refreshes oracle readings or makers' quotes locally, so this raises the map's stale
/// thresholds, restamps old readings, rewinds funding ahead of the Clock and keeps every spline
/// region quoting ([`keep_quoting`]). A failure only warns and keeps the map.
pub(crate) async fn keep_markets_usable(
    svm: &mut SurfnetSvm,
    remote_ctx: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    target_slot: u64,
) {
    let kept = async {
        hydrate(svm, remote_ctx, &[PHOENIX_PERP_ASSET_MAP]).await?;
        let map = local_account(svm, &PHOENIX_PERP_ASSET_MAP)?;
        let clock = svm.inner.get_sysvar::<Clock>();
        let raised = raise_stale_thresholds(&PHOENIX_PERP_ASSET_MAP, &map.data)?;
        let now = u64::try_from(clock.unix_timestamp).unwrap_or(0);
        let rewound = rewind_funding_timestamps(
            &PHOENIX_PERP_ASSET_MAP,
            raised.as_deref().unwrap_or(&map.data),
            now,
        )?;
        let patched = rewound.or(raised);
        let restamped = restamp_readings(
            &PHOENIX_PERP_ASSET_MAP,
            patched.as_deref().unwrap_or(&map.data),
            clock.slot,
        )?;
        if let Some(data) = restamped.or(patched) {
            svm.set_scenario_override_account(
                &PHOENIX_PERP_ASSET_MAP,
                Account {
                    data,
                    ..map.clone()
                },
                target_slot,
            )?;
        }
        let splines: Vec<Pubkey> = phoenix_markets(PHOENIX_PERP_ASSET_MAP, &map)?
            .iter()
            .map(|market| market.splines)
            .collect();
        if let Err(e) = hydrate(svm, remote_ctx, &splines).await {
            warn!("Could not load every Phoenix spline collection, keeping the local ones quoting: {e}");
        }
        // One collection that cannot be kept quoting must not stop the others.
        for address in splines {
            let kept = match svm.inner.get_account(&address) {
                Ok(Some(account)) => match keep_quoting(&address, &account.data) {
                    Ok(Some(data)) => svm.set_scenario_override_account(
                        &address,
                        Account { data, ..account },
                        target_slot,
                    ),
                    other => other.map(|_| ()),
                },
                Ok(None) => Ok(()),
                Err(e) => Err(e),
            };
            if let Err(e) = kept {
                warn!("Could not keep {address} quoting: {e}");
            }
        }
        Ok::<_, SurfpoolError>(())
    }
    .await;
    if let Err(e) = kept {
        warn!("Could not keep the Phoenix markets usable in the local VM: {e}");
    }
}

/// The collection with every region's lifespan set to [`GTC_LIFESPAN`], or `None` when nothing
/// changes: nobody re-quotes on a fork, so mainnet's lifespans of a few slots would empty the book.
fn keep_quoting(address: &Pubkey, data: &[u8]) -> SurfpoolResult<Option<Vec<u8>>> {
    // The layout of phoenix-rise-accounts' SplineCollection: a 112-byte header, then each spline's
    // bid and ask regions back to back from byte 120 of it, with the lifespan last in each region.
    const HEADER_LEN: usize = 112;
    const REGIONS_START: usize = 120;
    const LIFESPAN_START: usize = 40;
    let collection = SplineCollection::try_from_account_bytes(data).map_err(|e| {
        SurfpoolError::invalid_account_data(
            address,
            "Expected a Phoenix spline collection",
            Some(e),
        )
    })?;
    let mut patched = data.to_vec();
    for spline in 0..collection.num_splines() as usize {
        for region in 0..2 * SPLINE_REGION_CAPACITY {
            let start = HEADER_LEN
                + spline * size_of::<Spline>()
                + REGIONS_START
                + region * size_of::<TickRegion>()
                + LIFESPAN_START;
            patched[start..start + 8].copy_from_slice(&GTC_LIFESPAN.to_le_bytes());
        }
    }
    Ok((patched != data).then_some(patched))
}

/// Every market's metadata in the map, with the offset it starts at in `data`.
fn markets_in_map(
    account_pubkey: &Pubkey,
    data: &[u8],
) -> SurfpoolResult<Vec<(usize, PerpAssetMetadata)>> {
    let mut markets = Vec::new();
    // The decoder walks the entries in storage order, and each market's metadata holds its own
    // market account, so it occurs once in the map
    let mut cursor = 0;
    for entry in map_entries(account_pubkey, data)? {
        let metadata = entry.metadata;
        let metadata_bytes = metadata.as_bytes();
        let offset = data[cursor..]
            .windows(metadata_bytes.len())
            .position(|window| window == metadata_bytes)
            .map(|position| cursor + position)
            .ok_or_else(|| {
                invalid_perp_asset_map(account_pubkey, "Phoenix market metadata was not found")
            })?;
        cursor = offset + metadata_bytes.len();
        markets.push((offset, metadata));
    }
    Ok(markets)
}

/// The map with every market's spot and perp oracle stale threshold, and that of every spot
/// collateral asset's own price, raised to [`RAISED_STALE_THRESHOLD_SLOTS`], or `None` when they
/// already are. A higher threshold is kept.
fn raise_stale_thresholds(account_pubkey: &Pubkey, data: &[u8]) -> SurfpoolResult<Option<Vec<u8>>> {
    let price_len = size_of::<PriceComponent>();
    let mut patched: Option<Vec<u8>> = None;
    for (offset, metadata) in markets_in_map(account_pubkey, data)? {
        // The PriceComponent is the metadata's first field.
        let mut price = *metadata.oracle_price();
        let mark = &mut price.mark_price;
        let mut raised = false;
        for threshold in [
            &mut mark.spot_price_component.stale_threshold,
            &mut mark.perp_price_component.stale_threshold,
        ] {
            if *threshold < RAISED_STALE_THRESHOLD_SLOTS {
                *threshold = RAISED_STALE_THRESHOLD_SLOTS;
                raised = true;
            }
        }
        if raised {
            patched.get_or_insert_with(|| data.to_vec())[offset..offset + price_len]
                .copy_from_slice(bytemuck::bytes_of(&price));
        }
    }
    // Phoenix refuses the margin of a trader that holds a spot collateral asset whose own price is
    // older than its threshold, and nobody reports that price locally.
    for asset in spot_assets(account_pubkey, data)? {
        let stale_after = asset
            .metadata
            .oracle_price()
            .map(|price| price.stale_threshold_slots());
        if stale_after.is_none_or(|slots| slots >= RAISED_STALE_THRESHOLD_SLOTS) {
            continue;
        }
        let metadata = bytemuck::bytes_of(&asset.metadata);
        let start = data
            .windows(metadata.len())
            .position(|window| window == metadata)
            .ok_or_else(|| {
                invalid_perp_asset_map(
                    account_pubkey,
                    "Phoenix spot collateral metadata was not found",
                )
            })?
            + SPOT_STALE_THRESHOLD_START;
        patched.get_or_insert_with(|| data.to_vec())[start..start + 8]
            .copy_from_slice(&RAISED_STALE_THRESHOLD_SLOTS.to_le_bytes());
    }
    Ok(patched)
}

/// The map with reading slots before `slot` moved up to it, or `None`; prices stay. On an old map a
/// report's EMA leaves a deep search move no positive price, and Phoenix refuses the margin.
fn restamp_readings(
    account_pubkey: &Pubkey,
    data: &[u8],
    slot: u64,
) -> SurfpoolResult<Option<Vec<u8>>> {
    let price_len = size_of::<PriceComponent>();
    let mut patched: Option<Vec<u8>> = None;
    for (offset, metadata) in markets_in_map(account_pubkey, data)? {
        // The PriceComponent is the metadata's first field.
        let mut price = *metadata.oracle_price();
        let mark = &mut price.mark_price;
        let samples = mark
            .spot_price_component
            .last_exchange_spot_price
            .iter_mut()
            .chain(
                mark.perp_price_component
                    .last_exchange_perp_price
                    .iter_mut(),
            )
            .map(|sample| &mut sample.slot);
        let mut stamped = false;
        for reading in [&mut mark.price.slot, &mut mark.spot_price_component.slot]
            .into_iter()
            .chain(samples)
        {
            // An unused oracle sample stays empty rather than becoming a fresh zero price.
            if *reading != 0 && *reading < slot {
                *reading = slot;
                stamped = true;
            }
        }
        if stamped {
            patched.get_or_insert_with(|| data.to_vec())[offset..offset + price_len]
                .copy_from_slice(bytemuck::bytes_of(&price));
        }
    }
    Ok(patched)
}

/// The map with funding timestamps after `now` (Unix seconds) moved back to it, or `None`. Phoenix
/// fails to update funding, and every price, while the Clock is before the last update.
fn rewind_funding_timestamps(
    account_pubkey: &Pubkey,
    data: &[u8],
    now: u64,
) -> SurfpoolResult<Option<Vec<u8>>> {
    let mut patched: Option<Vec<u8>> = None;
    for (offset, metadata) in markets_in_map(account_pubkey, data)? {
        let mut funding = *metadata.funding_accumulator();
        let mut rewound = false;
        for timestamp in [
            &mut funding.start_interval_timestamp,
            &mut funding.last_funding_update_timestamp,
        ] {
            if bytemuck::cast::<_, u64>(*timestamp) > now {
                *timestamp = bytemuck::cast(now);
                rewound = true;
            }
        }
        if rewound {
            let start = funding_accumulator_start(offset, &metadata);
            patched.get_or_insert_with(|| data.to_vec())
                [start..start + size_of::<FundingAccumulator>()]
                .copy_from_slice(bytemuck::bytes_of(&funding));
        }
    }
    Ok(patched)
}

/// Where the funding accumulator of the market whose metadata starts at `offset` begins in the
/// map. The metadata layout is private to the crate, so the offset is taken from the decoded copy.
fn funding_accumulator_start(offset: usize, metadata: &PerpAssetMetadata) -> usize {
    offset + metadata.funding_accumulator() as *const FundingAccumulator as usize
        - metadata.as_bytes().as_ptr() as usize
}

/// The map with `symbol`'s cumulative funding rate raised by `percent` of its mark price. Phoenix
/// owes a position (snapshot - cumulative rate) * base lots, so every long then owes that share
/// of its notional and every short is owed it; a negative `percent` turns the sides around.
fn charge_funding(
    account_pubkey: &Pubkey,
    data: &[u8],
    symbol: &str,
    percent: f64,
) -> SurfpoolResult<Vec<u8>> {
    let index = map_entries(account_pubkey, data)?
        .iter()
        .position(|entry| entry.symbol.matches(symbol))
        .ok_or_else(|| SurfpoolError::internal(format!("Phoenix lists no market {symbol}")))?;
    let (offset, metadata) = markets_in_map(account_pubkey, data)?
        .into_iter()
        .nth(index)
        .ok_or_else(|| {
            invalid_perp_asset_map(account_pubkey, "Phoenix market metadata was not found")
        })?;
    let price = metadata.oracle_price().mark_price.price.ticks.as_inner() as f64
        * metadata.static_market_params().tick_size.as_inner() as f64;
    let shift = (price * percent / 100.0).round();
    if shift == 0.0 || shift.abs() >= i64::MAX as f64 {
        return Err(SurfpoolError::internal(format!(
            "{PAYMENT_PERCENT_FIELD} {percent} moves {symbol}'s funding by {shift} quote lots per \
             base lot; give a share of the mark price that is at least one lot and fits"
        )));
    }
    let mut funding = *metadata.funding_accumulator();
    let rate = bytemuck::cast::<_, i64>(funding.cumulative_funding_rate)
        .checked_add(shift as i64)
        .ok_or_else(|| {
            SurfpoolError::internal(format!(
                "{PAYMENT_PERCENT_FIELD} {percent} overflows {symbol}'s cumulative funding rate"
            ))
        })?;
    funding.cumulative_funding_rate = bytemuck::cast(rate);
    let start = funding_accumulator_start(offset, &metadata);
    let mut charged = data.to_vec();
    charged[start..start + size_of::<FundingAccumulator>()]
        .copy_from_slice(bytemuck::bytes_of(&funding));
    Ok(charged)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::HashSet;

    use phoenix_rise_accounts::{
        PhoenixAccount,
        perp_asset_map::{PerpAssetMap, PerpAssetMetadata},
    };
    use solana_system_interface::instruction as system_instruction;
    use surfpool_types::AccountAddress;

    use super::*;
    use crate::scenarios::{
        protocols::phoenix_eternal::v1::market::tests::{
            FIRST_SPOT_METADATA_START, SPOT_SLOT_START, perp_asset_map_account,
            perp_asset_map_with_spot_assets,
        },
        registry::template_registry,
    };

    fn funding_instruction(values: &HashMap<String, serde_json::Value>) -> Instruction {
        let definition = instruction_definition("UpdateFundingParameters").unwrap();
        let known: Vec<_> = definition
            .accounts
            .iter()
            .map(|account| {
                let IdlInstructionAccountItem::Single(account) = account else {
                    panic!("funding accounts are flat")
                };
                (account.name.as_str(), Pubkey::new_unique())
            })
            .collect();
        let args = instruction_args("UpdateFundingParameters", values, Some("TEST")).unwrap();
        phoenix_instruction_from("UpdateFundingParameters", &known, &args).unwrap()
    }

    #[test]
    fn legacy_funding_preserves_the_original_borsh_payload() {
        for values in [
            HashMap::new(),
            HashMap::from([
                ("fundingIntervalSeconds".into(), "3".into()),
                ("fundingPeriodSeconds".into(), "36".into()),
                ("maxFundingRate".into(), "-75".into()),
            ]),
        ] {
            let current = funding_instruction(&values);
            let legacy = legacy_funding_instruction(current.clone(), &values).unwrap();
            let mut expected = instruction_definition("UpdateFundingParameters")
                .unwrap()
                .discriminator
                .clone();
            expected.extend_from_slice(&symbol_bytes("TEST"));
            if values.is_empty() {
                expected.extend_from_slice(&[0, 0, 0]);
            } else {
                for value in [3_i64, 36, -75] {
                    expected.push(1);
                    expected.extend_from_slice(&value.to_le_bytes());
                }
            }
            assert_eq!(legacy.data, expected);
            assert_eq!(legacy.program_id, current.program_id);
            assert_eq!(legacy.accounts, current.accounts);
            expected.extend_from_slice(&[0, 0, 0]);
            assert_eq!(current.data, expected);
        }
    }

    #[test]
    fn legacy_funding_never_discards_requested_extensions() {
        for field in FUNDING_EXTENSIONS {
            for value in [serde_json::json!(0), serde_json::json!("1")] {
                let values = HashMap::from([(field.to_string(), value)]);
                let current = funding_instruction(&values);
                assert!(legacy_funding_instruction(current, &values).is_none());
            }
            for value in [serde_json::Value::Null, serde_json::json!("")] {
                let values = HashMap::from([(field.to_string(), value)]);
                let current = funding_instruction(&values);
                assert!(legacy_funding_instruction(current, &values).is_some());
            }
        }
    }

    #[test]
    fn the_funding_extensions_are_the_last_fields_of_the_bundled_instruction() {
        let definition = instruction_definition("UpdateFundingParameters").unwrap();
        let Some(IdlTypeDefTy::Struct {
            fields: Some(IdlDefinedFields::Named(fields)),
        }) = defined(&definition.args[0].ty, &phoenix_idl().types)
        else {
            panic!("the funding argument is a struct of named fields")
        };
        let last = &fields[fields.len() - FUNDING_EXTENSIONS.len()..];
        assert!(
            last.iter()
                .map(|field| field.name.as_str())
                .eq(FUNDING_EXTENSIONS)
        );
        assert!(
            last.iter()
                .all(|field| matches!(field.ty, IdlType::Option(_)))
        );
    }

    #[test]
    fn failed_funding_formats_leave_the_original_accounts_unchanged() {
        let (mut svm, _events, _geyser) = SurfnetSvm::default();
        let values = HashMap::new();
        let instruction = funding_instruction(&values);
        let address = instruction.accounts[0].pubkey;
        let before = Account {
            lamports: 10,
            data: vec![7],
            ..Account::default()
        };
        svm.set_account(&address, before.clone()).unwrap();
        let error = run_funding_instruction(&svm, instruction, &values).unwrap_err();
        assert!(error.to_string().contains("rejected in both formats"));
        assert_eq!(svm.inner.get_account(&address).unwrap(), Some(before));

        let values = HashMap::from([("fundingDivisor".into(), "1".into())]);
        let instruction = funding_instruction(&values);
        let error = run_funding_instruction(&svm, instruction, &values).unwrap_err();
        assert!(!error.to_string().contains("rejected in both formats"));
    }

    #[test]
    fn a_failed_write_puts_back_the_accounts_written_before_it() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (first, unloadable) = (Pubkey::new_unique(), Pubkey::new_unique());
        let before = Account {
            lamports: 1_000_000,
            data: vec![1; 8],
            owner: PHOENIX_PROGRAM_ID,
            ..Account::default()
        };
        svm.set_account(&first, before.clone()).unwrap();
        // A program account whose bytes are no program is refused.
        let broken_program = Account {
            lamports: 1_000_000,
            data: vec![0xff; 64],
            owner: Pubkey::from_str_const("BPFLoader2111111111111111111111111111111111"),
            executable: true,
            rent_epoch: 0,
        };
        let writes = vec![
            (
                first,
                Account {
                    data: vec![2; 8],
                    ..before.clone()
                },
            ),
            (unloadable, broken_program),
        ];

        assert!(write_all_or_none(&mut svm, writes, 1).is_err());
        assert_eq!(svm.inner.get_account(&first).unwrap(), Some(before));
    }

    #[test]
    fn a_failed_write_deletes_the_accounts_written_before_it_created() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        let (created, unloadable) = (Pubkey::new_unique(), Pubkey::new_unique());
        let broken_program = Account {
            lamports: 1_000_000,
            data: vec![0xff; 64],
            owner: Pubkey::from_str_const("BPFLoader2111111111111111111111111111111111"),
            executable: true,
            rent_epoch: 0,
        };
        let writes = vec![
            (
                created,
                Account {
                    lamports: 1_000_000,
                    data: vec![2; 8],
                    owner: PHOENIX_PROGRAM_ID,
                    ..Account::default()
                },
            ),
            (unloadable, broken_program),
        ];

        assert!(write_all_or_none(&mut svm, writes, 1).is_err());
        assert!(svm.get_account(&created).unwrap().is_none());
        assert!(
            !svm.offline_accounts
                .contains_key(&created.to_string())
                .unwrap()
        );
    }

    /// Every Phoenix template that carries a fixed address: its id, account type and address.
    pub(crate) fn template_addresses() -> Vec<(&'static str, &'static str, Pubkey)> {
        template_registry()
            .by_protocol("Phoenix Eternal")
            .into_iter()
            .filter_map(|template| match &template.address {
                AccountAddress::Pubkey(address) if !address.is_empty() => Some((
                    template.id.as_str(),
                    template.account_type.as_str(),
                    Pubkey::from_str(address).unwrap_or_else(|e| panic!("{}: {e}", template.id)),
                )),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn templates_carry_the_addresses_the_writers_use() {
        let addresses = template_addresses();
        assert!(!addresses.is_empty());
        let mut withdraw_queues = HashSet::new();
        for (id, account_type, address) in addresses {
            match account_type {
                "PerpAssetMap" => assert_eq!(address, PHOENIX_PERP_ASSET_MAP, "{id}"),
                "GlobalConfiguration" => assert_eq!(address, PHOENIX_GLOBAL_CONFIG, "{id}"),
                // The writers read this one from GlobalConfig; the mainnet tests check it there.
                "WithdrawQueueHeader" => {
                    withdraw_queues.insert(address);
                }
                other => panic!("{id} carries an address for {other}, which nothing checks"),
            }
        }
        assert_eq!(withdraw_queues.len(), 1, "{withdraw_queues:?}");
    }

    /// Where the fixture markets' PriceComponents start: after the 48-byte map header, each
    /// 1584-byte entry holds a 16-byte symbol and then the metadata, which starts with them.
    const PRICE_COMPONENT_STARTS: [usize; 2] = [48 + 16, 48 + 1_584 + 16];

    /// The SOL fixture followed by a second market, a copy of SOL with its own symbol, mark and
    /// thresholds, so a walk over the entries has a later market to find.
    fn two_market_map_account() -> Account {
        let mut account = perp_asset_map_account();
        let [first, second] = PRICE_COMPONENT_STARTS.map(|start| start - 16);
        account.data.copy_within(first..second, second);
        let mut symbol = [0_u8; 16];
        symbol[..3].copy_from_slice(b"BTC");
        account.data[second..second + 16].copy_from_slice(&symbol);
        let price_range =
            PRICE_COMPONENT_STARTS[1]..PRICE_COMPONENT_STARTS[1] + size_of::<PriceComponent>();
        let mut price: PriceComponent =
            bytemuck::pod_read_unaligned(&account.data[price_range.clone()]);
        price.mark_price.price.ticks = bytemuck::cast(12_345_u64);
        price.mark_price.spot_price_component.stale_threshold = 25;
        price.mark_price.perp_price_component.stale_threshold = 25;
        account.data[price_range].copy_from_slice(bytemuck::bytes_of(&price));
        // Two assets in two used slots.
        account.data[24..26].copy_from_slice(&2_u16.to_le_bytes());
        account.data[32..36].copy_from_slice(&2_u32.to_le_bytes());
        account
    }

    fn market(data: &[u8], symbol: &str) -> PerpAssetMetadata {
        PerpAssetMap::try_from_account_bytes(data)
            .unwrap()
            .find_by_symbol(symbol)
            .unwrap()
            .unwrap()
            .metadata
    }

    fn oracle_thresholds(data: &[u8], symbol: &str) -> (u64, u64) {
        let mark = market(data, symbol).oracle_price().mark_price;
        (
            mark.spot_price_component.stale_threshold,
            mark.perp_price_component.stale_threshold,
        )
    }

    const RAISED_THRESHOLDS: (u64, u64) =
        (RAISED_STALE_THRESHOLD_SLOTS, RAISED_STALE_THRESHOLD_SLOTS);

    #[test]
    fn raising_the_stale_thresholds_covers_a_spot_asset_with_its_own_price() {
        let data = perp_asset_map_with_spot_assets();
        let raised = raise_stale_thresholds(&PHOENIX_PERP_ASSET_MAP, &data)
            .unwrap()
            .expect("upstream's thresholds are raised");

        let jitosol = spot_asset(&PHOENIX_PERP_ASSET_MAP, &raised, "JitoSOL").unwrap();
        let price = jitosol.metadata.oracle_price().unwrap();
        assert_eq!(
            (price.stale_threshold_slots(), price.ticks().as_inner()),
            (RAISED_STALE_THRESHOLD_SLOTS, 75_000_000)
        );
        let threshold = FIRST_SPOT_METADATA_START + SPOT_STALE_THRESHOLD_START;
        let changed_in_the_spot_slot: Vec<usize> = (SPOT_SLOT_START..raised.len())
            .filter(|index| raised[*index] != data[*index])
            .collect();
        assert!(
            !changed_in_the_spot_slot.is_empty()
                && changed_in_the_spot_slot
                    .iter()
                    .all(|index| (threshold..threshold + 8).contains(index)),
            "only JitoSOL's threshold changes; cbBTC has no price of its own: \
             {changed_in_the_spot_slot:?}"
        );
        assert_eq!(
            raise_stale_thresholds(&PHOENIX_PERP_ASSET_MAP, &raised).unwrap(),
            None,
            "raised thresholds are left alone"
        );
    }

    #[test]
    fn spot_collateral_arguments_fill_the_nested_update_from_flat_values() {
        let values = HashMap::from([
            (
                "spotAssetIndex".to_string(),
                serde_json::json!(0xFFFE_0000_u32),
            ),
            ("minMarginDiscount".to_string(), "5000".into()),
        ]);
        let args = instruction_args("ConfigureSpotCollateral", &values, None).unwrap();
        let instruction = phoenix_instruction(
            "ConfigureSpotCollateral",
            &[
                ("phoenixProgram", PHOENIX_PROGRAM_ID),
                ("phoenixLogAuthority", log_authority()),
                ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
                ("authority", Pubkey::new_unique()),
                ("maybePermissionAccount", Pubkey::new_unique()),
                ("perpAssetMap", PHOENIX_PERP_ASSET_MAP),
            ],
            &args,
        )
        .unwrap();

        let mut expected = instruction_definition("ConfigureSpotCollateral")
            .unwrap()
            .discriminator
            .clone();
        expected.extend_from_slice(&0xFFFE_0000_u32.to_le_bytes());
        // The update: two balances left out, the min discount, six more options left out.
        expected.extend_from_slice(&[0, 0, 1]);
        expected.extend_from_slice(&5_000_u32.to_le_bytes());
        expected.extend_from_slice(&[0; 6]);
        // isActive, left out.
        expected.push(0);
        assert_eq!(instruction.data, expected);

        let missing = instruction_args("ConfigureSpotCollateral", &HashMap::new(), None)
            .unwrap_err()
            .to_string();
        assert!(missing.contains("needs spotAssetIndex"), "{missing}");
    }

    #[test]
    fn a_spot_price_is_a_usd_amount_or_a_change_at_the_assets_exponent() {
        let value = |fields: &[(&str, &str)]| {
            let values = fields
                .iter()
                .map(|(field, value)| (field.to_string(), serde_json::Value::from(*value)))
                .collect();
            spot_price_value(&values, 75.0, 6)
        };
        assert_eq!(value(&[("price_usd", "74.5")]).unwrap(), 74_500_000);
        assert_eq!(value(&[("change_percent", "-50")]).unwrap(), 37_500_000);
        assert_eq!(value(&[("change_percent", "2.5")]).unwrap(), 76_875_000);
        for refused in [
            &[][..],
            &[("price_usd", "74.5"), ("change_percent", "1")],
            &[("price_usd", "0")],
            &[("price_usd", "abc")],
            &[("change_percent", "-100")],
        ] {
            assert!(value(refused).is_err(), "{refused:?}");
        }
    }

    #[test]
    fn raising_the_stale_thresholds_keeps_the_readings_of_every_market() {
        let account = two_market_map_account();
        assert_ne!(
            market(&account.data, "SOL").oracle_price(),
            market(&account.data, "BTC").oracle_price(),
            "the markets differ, so a write to the wrong one shows"
        );

        let raised = raise_stale_thresholds(&PHOENIX_PERP_ASSET_MAP, &account.data)
            .unwrap()
            .expect("upstream's thresholds are raised");

        for symbol in ["SOL", "BTC"] {
            let before = market(&account.data, symbol);
            assert!(
                oracle_thresholds(&account.data, symbol).0 < RAISED_STALE_THRESHOLD_SLOTS,
                "{symbol}: the fixture carries upstream's thresholds"
            );
            let after = market(&raised, symbol);
            let mut expected = before.oracle_price().mark_price;
            expected.spot_price_component.stale_threshold = RAISED_STALE_THRESHOLD_SLOTS;
            expected.perp_price_component.stale_threshold = RAISED_STALE_THRESHOLD_SLOTS;
            assert_eq!(
                after.oracle_price().mark_price,
                expected,
                "{symbol}: prices, reading slots and the book component stay as they were"
            );
            assert_eq!(after.risk_params(), before.risk_params(), "{symbol}");
        }
        let in_price_component = |index: usize| {
            PRICE_COMPONENT_STARTS
                .iter()
                .any(|start| (*start..*start + size_of::<PriceComponent>()).contains(&index))
        };
        assert_eq!(raised.len(), account.data.len());
        assert_eq!(
            raised
                .iter()
                .zip(&account.data)
                .enumerate()
                .position(|(index, (after, before))| after != before && !in_price_component(index)),
            None,
            "nothing outside the markets' PriceComponents is written"
        );
        assert_eq!(
            raise_stale_thresholds(&PHOENIX_PERP_ASSET_MAP, &raised).unwrap(),
            None,
            "a raised map is written once"
        );
    }

    #[test]
    fn rewinding_funding_timestamps_moves_only_those_ahead_of_the_clock() {
        let account = two_market_map_account();
        let funding = |data: &[u8], symbol: &str| *market(data, symbol).funding_accumulator();
        let seconds = |timestamp| bytemuck::cast::<_, u64>(timestamp);
        let now = seconds(funding(&account.data, "SOL").last_funding_update_timestamp) - 60;

        let rewound = rewind_funding_timestamps(&PHOENIX_PERP_ASSET_MAP, &account.data, now)
            .unwrap()
            .expect("the fixture's last funding update is ahead of the clock");

        for symbol in ["SOL", "BTC"] {
            let before = market(&account.data, symbol);
            let mut expected = *before.funding_accumulator();
            expected.last_funding_update_timestamp = bytemuck::cast(now);
            if seconds(expected.start_interval_timestamp) > now {
                expected.start_interval_timestamp = bytemuck::cast(now);
            }
            let after = market(&rewound, symbol);
            assert_eq!(*after.funding_accumulator(), expected, "{symbol}");
            assert_eq!(after.oracle_price(), before.oracle_price(), "{symbol}");
            assert_eq!(after.risk_params(), before.risk_params(), "{symbol}");
        }
        assert_eq!(
            rewind_funding_timestamps(&PHOENIX_PERP_ASSET_MAP, &rewound, now).unwrap(),
            None,
            "a rewound map is written once"
        );
        assert_eq!(
            rewind_funding_timestamps(&PHOENIX_PERP_ASSET_MAP, &account.data, u64::MAX).unwrap(),
            None,
            "timestamps before the clock stay"
        );
    }

    #[test]
    fn a_funding_payment_moves_only_that_markets_cumulative_rate() {
        let account = two_market_map_account();
        let rate = |data: &[u8], symbol: &str| {
            bytemuck::cast::<_, i64>(
                market(data, symbol)
                    .funding_accumulator()
                    .cumulative_funding_rate,
            )
        };
        let btc = market(&account.data, "BTC");
        let price = btc.oracle_price().mark_price.price.ticks.as_inner() as f64
            * btc.static_market_params().tick_size.as_inner() as f64;
        let shift = (price * 2.5 / 100.0).round() as i64;
        assert!(shift > 0);

        let charged = charge_funding(&PHOENIX_PERP_ASSET_MAP, &account.data, "BTC", 2.5).unwrap();
        assert_eq!(rate(&charged, "BTC"), rate(&account.data, "BTC") + shift);
        let mut expected = *btc.funding_accumulator();
        expected.cumulative_funding_rate = bytemuck::cast(rate(&account.data, "BTC") + shift);
        assert_eq!(*market(&charged, "BTC").funding_accumulator(), expected);
        assert!(
            charged
                .iter()
                .zip(&account.data)
                .filter(|(a, b)| a != b)
                .count()
                <= 8,
            "only the rate's eight bytes change"
        );
        assert_eq!(rate(&charged, "SOL"), rate(&account.data, "SOL"));
        assert_eq!(
            charge_funding(&PHOENIX_PERP_ASSET_MAP, &charged, "BTC", -2.5).unwrap(),
            account.data,
            "the opposite payment puts the rate back"
        );

        let error = |symbol, percent| {
            charge_funding(&PHOENIX_PERP_ASSET_MAP, &account.data, symbol, percent)
                .unwrap_err()
                .to_string()
        };
        assert!(error("BTC", 0.0).contains(PAYMENT_PERCENT_FIELD));
        assert!(error("BTC", 1e30).contains(PAYMENT_PERCENT_FIELD));
        assert!(error("DOGE", 1.0).contains("no market DOGE"));
    }

    #[test]
    fn restamping_moves_old_reading_slots_to_the_clock_and_keeps_prices() {
        let account = two_market_map_account();
        let readings = |data: &[u8], symbol: &str| {
            let mark = market(data, symbol).oracle_price().mark_price;
            let samples: Vec<_> = mark
                .spot_price_component
                .last_exchange_spot_price
                .into_iter()
                .chain(mark.perp_price_component.last_exchange_perp_price)
                .collect();
            (mark, samples)
        };
        let (sol, _) = readings(&account.data, "SOL");
        let slot = sol.price.slot + 300;

        let restamped = restamp_readings(&PHOENIX_PERP_ASSET_MAP, &account.data, slot)
            .unwrap()
            .expect("the fixture's readings are before the slot");

        for symbol in ["SOL", "BTC"] {
            let (before, before_samples) = readings(&account.data, symbol);
            let (after, after_samples) = readings(&restamped, symbol);
            assert_eq!(after.price.ticks, before.price.ticks, "{symbol}");
            assert_eq!(after.price.slot, slot, "{symbol}");
            assert_eq!(after.spot_price_component.slot, slot, "{symbol}");
            for (after, before) in after_samples.iter().zip(&before_samples) {
                assert_eq!(after.ticks, before.ticks, "{symbol}");
                assert_eq!(
                    after.slot,
                    if before.slot == 0 { 0 } else { slot },
                    "{symbol}"
                );
            }
            assert_eq!(
                after.book_price_component, before.book_price_component,
                "{symbol}"
            );
            assert_eq!(
                market(&restamped, symbol).risk_params(),
                market(&account.data, symbol).risk_params(),
                "{symbol}"
            );
        }
        assert_eq!(
            restamp_readings(&PHOENIX_PERP_ASSET_MAP, &restamped, slot).unwrap(),
            None,
            "a restamped map is written once"
        );
        assert_eq!(
            restamp_readings(&PHOENIX_PERP_ASSET_MAP, &account.data, 1).unwrap(),
            None,
            "readings ahead of the clock stay"
        );
    }

    #[test]
    fn keeps_every_spline_region_quoting_and_writes_nothing_else() {
        // A header naming two splines, mainnet's short lifespans, and a spare slot after them.
        let spare = 112 + 2 * size_of::<Spline>();
        let mut data = vec![6_u8; spare + size_of::<Spline>()];
        data[..112].fill(0);
        data[..8].copy_from_slice(&PhoenixAccount::SplineCollection.discriminant());
        data[40..43].copy_from_slice(b"SOL");
        data[72..76].copy_from_slice(&2_u32.to_le_bytes());
        let address = Pubkey::new_unique();

        let patched = keep_quoting(&address, &data).unwrap().unwrap();

        for spline in SplineCollection::try_from_account_bytes(&patched)
            .unwrap()
            .splines()
        {
            let spline = spline.unwrap();
            for region in spline.bid_regions().iter().chain(spline.ask_regions()) {
                assert_eq!(region.lifespan(), GTC_LIFESPAN);
            }
        }
        let changed = (0..data.len()).filter(|i| patched[*i] != data[*i]).count();
        assert_eq!(
            changed,
            2 * 2 * SPLINE_REGION_CAPACITY * 8,
            "only the lifespans change"
        );
        assert_eq!(
            keep_quoting(&address, &patched).unwrap(),
            None,
            "written once"
        );
    }

    #[tokio::test]
    async fn keeps_every_local_market_usable_and_never_fails_an_override() {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        // Nothing to raise and nowhere to fetch the map from: the override goes on.
        keep_markets_usable(&mut svm, &None, 0).await;
        assert!(
            svm.inner
                .get_account(&PHOENIX_PERP_ASSET_MAP)
                .unwrap()
                .is_none()
        );

        svm.inner
            .set_account(PHOENIX_PERP_ASSET_MAP, two_market_map_account())
            .unwrap();
        keep_markets_usable(&mut svm, &None, 0).await;
        let map = svm
            .inner
            .get_account(&PHOENIX_PERP_ASSET_MAP)
            .unwrap()
            .unwrap();
        for symbol in ["SOL", "BTC"] {
            assert_eq!(
                oracle_thresholds(&map.data, symbol),
                RAISED_THRESHOLDS,
                "{symbol}"
            );
        }
    }

    #[test]
    fn reads_template_inputs_as_strings_or_numbers() {
        let values = HashMap::from([
            ("symbol".to_string(), serde_json::json!("SOL")),
            ("target_ticks".to_string(), serde_json::json!("10750")),
            ("as_number".to_string(), serde_json::json!(10750)),
        ]);
        assert_eq!(text_input(&values, "symbol").unwrap(), "SOL");
        let ticks = |field| whole_number_input::<u64>(&values, field).unwrap();
        assert_eq!((ticks("target_ticks"), ticks("as_number")), (10750, 10750));

        let bad = HashMap::from([
            ("symbol".to_string(), serde_json::json!("")),
            ("target_ticks".to_string(), serde_json::json!("-1")),
            ("as_number".to_string(), serde_json::json!(1.5)),
        ]);
        assert!(text_input(&bad, "symbol").is_err());
        assert!(text_input(&bad, "missing").is_err());
        assert!(whole_number_input::<u64>(&bad, "target_ticks").is_err());
        assert!(whole_number_input::<u64>(&bad, "as_number").is_err());
    }

    #[test]
    fn takes_the_oracle_target_in_ticks_or_as_a_percentage_of_the_mark() {
        let target = |pairs: &[(&str, serde_json::Value)]| {
            let values = pairs
                .iter()
                .map(|(field, value)| (field.to_string(), value.clone()))
                .collect();
            oracle_target(&values, 10_801)
        };
        let ticks = serde_json::json!("10261");
        let percent = |value| (CHANGE_PERCENT_FIELD, value);
        assert_eq!(
            target(&[(TARGET_TICKS_FIELD, ticks.clone())]).unwrap(),
            10_261
        );
        assert_eq!(target(&[percent(serde_json::json!("-5"))]).unwrap(), 10_261);
        assert_eq!(
            target(&[percent(serde_json::json!("+2.5"))]).unwrap(),
            11_071
        );
        assert_eq!(
            target(&[percent(serde_json::json!(-0.25))]).unwrap(),
            10_774
        );
        assert_eq!(
            target(&[
                (TARGET_TICKS_FIELD, serde_json::json!("")),
                percent(serde_json::json!("10"))
            ])
            .unwrap(),
            11_881
        );

        for bad in ["5%", "abc", "inf", "-100", "-150"] {
            assert!(
                target(&[percent(serde_json::json!(bad))]).is_err(),
                "{bad:?} is refused"
            );
        }
        assert!(target(&[]).is_err(), "one of the two is needed");
        assert!(
            target(&[
                (TARGET_TICKS_FIELD, ticks),
                percent(serde_json::json!("-5"))
            ])
            .is_err(),
            "not both"
        );
    }

    #[test]
    fn reads_collateral_as_a_signed_string_or_number() {
        let collateral = |value| {
            let values = HashMap::from([(EFFECTIVE_COLLATERAL_FIELD.to_string(), value)]);
            usdc_input(&values, EFFECTIVE_COLLATERAL_FIELD)
        };
        assert_eq!(
            collateral(serde_json::json!(" -5030.91685 ")).unwrap(),
            -5_030_916_850
        );
        assert_eq!(collateral(serde_json::json!(8.191788)).unwrap(), 8_191_788);
        assert_eq!(
            collateral(serde_json::json!("750.60748")).unwrap(),
            750_607_480
        );
        assert_eq!(collateral(serde_json::json!(12)).unwrap(), 12_000_000);
        for bad in ["", "12 USDC", "NaN", "inf", "1e13"] {
            assert!(collateral(serde_json::json!(bad)).is_err(), "{bad}");
        }
        assert!(collateral(serde_json::json!(true)).is_err());
    }

    const LIQUIDATOR: Pubkey =
        Pubkey::from_str_const("BP7sV1VFnbPMPyJX1tZNbXHbZkyLNFEaBWJhyMvkbxKz");
    const QUOTE_MINT: &str = "PhUsd11YkbjSaWjFncfAAmatntsjx3MgDR9B6g1ks3A";

    fn liquidation_accounts() -> Vec<(&'static str, Pubkey)> {
        let trader = Pubkey::new_unique();
        vec![
            (
                "phoenixProgram",
                Pubkey::from_str(&phoenix_idl().address).unwrap(),
            ),
            ("phoenixLogAuthority", Pubkey::new_unique()),
            ("globalConfiguration", Pubkey::new_unique()),
            ("liquidatorWallet", LIQUIDATOR),
            ("liquidatedTrader", trader),
            ("traderAccount", trader),
            ("perpAssetMap", Pubkey::new_unique()),
            ("globalTraderIndex", Pubkey::new_unique()),
            ("activeTraderBuffer", Pubkey::new_unique()),
            ("orderbook", Pubkey::new_unique()),
            ("splines", Pubkey::new_unique()),
        ]
    }

    #[test]
    fn encodes_a_mainnet_liquidation_byte_for_byte() {
        // liquidate_via_market_order data of a mainnet transaction at slot 429053028.
        let mainnet = "fbf1b86c46467fc605d08ca0437ee7562b6648e76d5094af350b57c3820b6716fc96e777d449a9dd\
                       951c0000000000004d4000000000000000";
        let instruction = phoenix_instruction(
            "LiquidateViaMarketOrder",
            &liquidation_accounts(),
            &serde_json::json!({
                "params": {
                    "assetMint": QUOTE_MINT,
                    "liquidationSize": { "inner": 7317 },
                    "liquidationPrice": { "inner": 16461 },
                    "fillOrKill": false,
                }
            }),
        )
        .unwrap();
        let expected: Vec<u8> = (0..mainnet.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&mainnet[i..i + 2], 16).unwrap())
            .collect();
        assert_eq!(instruction.data, expected);
        assert_eq!(instruction.accounts.len(), 11);
        let liquidator = &instruction.accounts[3];
        assert_eq!(
            (
                liquidator.pubkey,
                liquidator.is_signer,
                liquidator.is_writable
            ),
            (LIQUIDATOR, true, false)
        );
        assert!(instruction.accounts[4].is_writable);
    }

    #[test]
    fn capability_toggles_keep_a_capability_left_empty() {
        let values = HashMap::from([
            ("PlaceLimitOrder".to_string(), serde_json::json!("")),
            ("WithdrawCollateral".to_string(), serde_json::json!("false")),
            ("DepositCollateral".to_string(), serde_json::json!(true)),
        ]);
        assert_eq!(
            capability_toggles(&values).unwrap(),
            serde_json::json!({ "params": { "toggles": [
                { "target": { "DepositCollateral": null }, "enable": true },
                { "target": { "WithdrawCollateral": null }, "enable": false },
            ] } })
        );
        let empty = HashMap::from([("PlaceLimitOrder".to_string(), serde_json::json!(""))]);
        let error = capability_toggles(&empty).unwrap_err().to_string();
        assert!(error.contains("set at least one"), "{error}");
        let bad = HashMap::from([("PlaceLimitOrder".to_string(), serde_json::json!("yes"))]);
        assert!(capability_toggles(&bad).is_err());
    }

    #[test]
    fn refuses_missing_and_unknown_accounts_and_arguments() {
        let args = serde_json::json!({
            "params": {
                "assetMint": QUOTE_MINT,
                "liquidationSize": { "inner": 1 },
                "liquidationPrice": { "inner": 1 },
                "fillOrKill": false,
            }
        });
        let mut missing = liquidation_accounts();
        missing.retain(|(name, _)| *name != "orderbook");
        assert!(phoenix_instruction("LiquidateViaMarketOrder", &missing, &args).is_err());

        let mut unknown = liquidation_accounts();
        unknown.push(("orderBook", Pubkey::new_unique()));
        assert!(phoenix_instruction("LiquidateViaMarketOrder", &unknown, &args).is_err());

        assert!(
            phoenix_instruction(
                "LiquidateViaMarketOrder",
                &liquidation_accounts(),
                &serde_json::json!({})
            )
            .is_err()
        );
        assert!(phoenix_instruction("NoSuchInstruction", &[], &args).is_err());
    }

    #[test]
    fn an_optional_account_is_sent_only_when_given() {
        let args = serde_json::json!({
            "params": {
                "assetMint": QUOTE_MINT,
                "liquidationSize": { "inner": 1 },
                "liquidationPrice": { "inner": 1 },
                "fillOrKill": false,
            }
        });
        let without = liquidation_accounts();
        let instruction = phoenix_instruction("LiquidateViaMarketOrder", &without, &args).unwrap();
        assert_eq!(instruction.accounts.len(), 11);

        let fee_account = Pubkey::new_unique();
        let mut with = liquidation_accounts();
        with.push(("liquidatorTraderAccount", fee_account));
        let instruction = phoenix_instruction("LiquidateViaMarketOrder", &with, &args).unwrap();
        assert_eq!(instruction.accounts.len(), 12);
        assert_eq!(
            (
                instruction.accounts[11].pubkey,
                instruction.accounts[11].is_writable
            ),
            (fee_account, true)
        );
    }

    fn funded_svm(owner: &Pubkey) -> SurfnetSvm {
        let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
        svm.inner.airdrop(owner, 5_000_000_000).unwrap();
        svm
    }

    #[test]
    fn returns_what_the_instructions_wrote_and_leaves_the_local_vm_alone() {
        // Neither key is ever available here, yet the transfer runs as its owner.
        let owner = Pubkey::new_unique();
        let recipient = Pubkey::new_unique();
        let svm = funded_svm(&owner);
        let before = svm.inner.get_account(&owner).unwrap().unwrap();

        let written = run_instructions(
            &svm,
            &[system_instruction::transfer(&owner, &recipient, 1_000_000)],
        )
        .unwrap();

        let lamports: Vec<(Pubkey, u64)> = written
            .iter()
            .map(|(pubkey, account)| (*pubkey, account.lamports))
            .collect();
        assert_eq!(
            lamports,
            vec![(owner, before.lamports - 1_000_000), (recipient, 1_000_000)]
        );
        assert_eq!(svm.inner.get_account(&owner).unwrap().unwrap(), before);
        assert!(svm.inner.get_account(&recipient).unwrap().is_none());
    }

    #[test]
    fn a_failing_instruction_fails_the_run_with_its_logs() {
        let owner = Pubkey::new_unique();
        let svm = funded_svm(&owner);
        let error = run_instructions(
            &svm,
            &[
                system_instruction::transfer(&owner, &Pubkey::new_unique(), 1_000_000),
                system_instruction::transfer(&owner, &Pubkey::new_unique(), u64::MAX),
            ],
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("instruction 1 failed"), "{error}");
        assert!(error.contains("logs"), "{error}");
    }
}
