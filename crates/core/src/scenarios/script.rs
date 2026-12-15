//! Scenario scripts: scenarios that react.
//!
//! A [`surfpool_types::Scenario`]'s overrides are fixed when it is registered. Its `scripts` are
//! not: each is Lua source with an `on_slot(ctx)` function, called once per slot after the slot's
//! block is confirmed and before the slot's scheduled overrides are applied. It reads the chain as
//! the block left it and returns nothing: it acts through `ctx`. Scripts are registered with
//! their scenario, through `surfnet_registerScenario`.
//!
//! ```lua
//! -- Globals persist between slots: this is the script's state.
//! seen = seen or 0
//!
//! function on_slot(ctx)
//!   local wallet = ctx.account("9xQe...")           -- nil, or { lamports, owner, data, executable }
//!   if wallet and wallet.lamports ~= seen then
//!     seen = wallet.lamports
//!     ctx.override {                                 -- any override template, applied this slot
//!       template = "phoenix-market-move",
//!       values = { symbol = "SOL", target_ticks = "1234" },
//!     }
//!   end
//! end
//! ```
//!
//! `ctx` holds:
//!
//! | Field | What |
//! | --- | --- |
//! | `ctx.slot`, `ctx.elapsed` | The slot that just opened, and slots since the script's base slot |
//! | `ctx.account(pubkey)` | A local account, `data` as a Lua string (read it with `string.unpack`) |
//! | `ctx.override{ template, values, account?, label?, fetch? }` | Queue an override for this slot |
//! | `ctx.set_account(pubkey, { lamports?, data?, owner? })` | Write an account's fields |
//! | `ctx.random()` | A float in `[0, 1)` from the script's seed |
//! | `ctx.log(message)` | A line in surfnet's log |
//! | `ctx.phoenix.markets()` | Phoenix Eternal markets: `symbol`, `mark_ticks`, `tick_size`, `base_lot_decimals` |
//! | `ctx.phoenix.bbo(symbol)` | `{ bid_ticks, ask_ticks, mark_ticks, index_ticks }` |
//! | `ctx.phoenix.position(trader, symbol)` | The trader's signed base lots in the market |
//! | `ctx.phoenix.quote(symbol, "buy" or "sell", lots, trader)` | What a market order of `lots` would fill for now, nothing traded: `{ filled, filled_lots, quote_lots, avg_ticks }`. `trader` is any trader account |
//!
//! A script is active over an optional interval, in slots counted from its scenario's base slot
//! as the overrides' are: from `active_from` (default 1) up to but not
//! including `active_until` (default: until unregistered), every `every` slots (default 1). Past
//! its interval it is removed. A script registered with an id in use replaces that script.
//!
//! Scripts due at a slot run in the order they were registered. An account write lands as soon
//! as its script returns, so the next script reads it; queued overrides join the slot's scheduled
//! ones, after them, and are applied once every script has run.
//!
//! The VM has `table`, `string`, `math` and `utf8` only: no `os`, `io`, `require`, `load`, and no
//! `math.random`. Lua's pattern matcher runs as one native call the instruction limit can't
//! interrupt, and backtracks exponentially, so `string.match`, `gmatch` and `gsub` are gone and
//! `string.find` searches for its argument as plain text. So that a session replays the same, `pairs` visits keys in sorted order
//! (numbers, then strings; other key types are an error) and `next` is gone: Lua's own order
//! changes from run to run. A call that runs past the script's instruction limit, makes more than
//! [`PHOENIX_READS_MAX`] Phoenix reads, or takes its VM past [`MEMORY_LIMIT_BYTES`], is stopped,
//! and what the call queued is dropped, even if the script catches the error. What a call queues is
//! limited too: [`ACTIONS_MAX`] writes and overrides, and [`OUTPUT_LIMIT_BYTES`] of logs, account
//! data and override values. A script whose calls fail [`MAX_CONSECUTIVE_FAILURES`] times in a
//! row is disabled.
//!
//! A second `ctx.set_account` on an account in one call patches the first: setting `lamports`,
//! then `data`, writes both.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};

use mlua::{HookTriggers, Lua, LuaOptions, LuaSerdeExt, StdLib, Table, Value, VmState};
use solana_account::Account;
use solana_clock::Slot;
use solana_pubkey::Pubkey;
use surfpool_types::{AccountAddress, OverrideInstance, ScenarioScript};

use crate::{
    error::{SurfpoolError, SurfpoolResult},
    scenarios::{
        protocols::phoenix_eternal::v1::{
            market::phoenix_markets,
            state_builder::{Exchange, PHOENIX_GLOBAL_CONFIG, Sandbox, local_account},
            trader::{AssetView, BboView, asset_view, bbo_view, order_quote},
        },
        template_registry,
    },
    surfnet::{surfnet_lite_svm::reject_managed_sysvar, svm::SurfnetSvm},
};

/// The instruction limit of a script that names none.
pub const DEFAULT_INSTRUCTION_LIMIT: u64 = 10_000_000;
/// How often the VM checks the limit, in instructions.
const HOOK_EVERY: u32 = 1_000;
/// The most Phoenix reads (`markets`, `bbo`, `position`, `quote`) one call may make. A read runs a view
/// transaction on a copy of the surfnet, about 30 ms in a debug build, while the instruction
/// limit counts only Lua: without its own limit, a loop of reads under the instruction limit
/// could hold the surfnet's lock for minutes. 256 is two reads for each of the 115 markets
/// Phoenix lists (December 2026), with room for more, and bounds a call's reads to seconds.
pub const PHOENIX_READS_MAX: u32 = 256;
/// The most memory one script's VM may hold.
pub const MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
/// A script that fails this many calls in a row is disabled.
pub const MAX_CONSECUTIVE_FAILURES: u32 = 20;
/// The most one call may queue, in bytes of logs, account data and override values. What a call
/// queues is copied out of the VM, where [`MEMORY_LIMIT_BYTES`] no longer counts it: one string
/// queued a thousand times is a thousand copies. The number is the VM's own limit, so a call
/// queues no more than its VM could hold.
pub const OUTPUT_LIMIT_BYTES: u64 = MEMORY_LIMIT_BYTES as u64;
/// What each queued entry is charged on top of its bytes: about what an empty log line, write or
/// override holds, so that empty entries add up to the limit too.
const OUTPUT_ENTRY_BYTES: u64 = 256;
/// The most writes and overrides one call may queue. A scenario moves a handful of accounts a
/// slot; this is far above that, and keeps the search for an earlier write to an account short.
pub const ACTIONS_MAX: usize = 1_024;
/// The deepest an override's `values` may nest. Template values are flat or nearly so, and a
/// table that holds itself has no depth at all.
const VALUES_DEPTH_MAX: u32 = 16;

/// What a script asked for in one slot.
pub enum Action {
    Override(Box<OverrideInstance>),
    SetAccount(Pubkey, Account),
}

/// One script's call for one slot.
pub struct ScriptRun {
    pub script_id: String,
    pub name: String,
    pub actions: Vec<Action>,
    pub logs: Vec<String>,
    pub error: Option<String>,
    /// Set when this failure disabled the script.
    pub disabled: bool,
}

/// A script compiled and ready to run: what [`ScenarioScripts::load`] returns and
/// [`ScenarioScripts::install`] registers.
pub struct Loaded {
    script: ScenarioScript,
    lua: Lua,
    registered_at: Slot,
    budget: Arc<Budget>,
    rng: u64,
    consecutive_failures: u32,
    disabled: bool,
}

/// The scripts registered on a surfnet.
#[derive(Default)]
pub struct ScenarioScripts {
    scripts: Vec<Loaded>,
}

/// A copy of a surfnet runs no scripts: a Lua VM's state cannot be copied, and two surfnets
/// running one script would each act on what the other never saw.
impl Clone for ScenarioScripts {
    fn clone(&self) -> Self {
        Self::default()
    }
}

impl ScenarioScripts {
    pub fn is_empty(&self) -> bool {
        self.scripts.is_empty()
    }

    pub fn clear(&mut self) {
        self.scripts.clear();
    }

    /// Compiles `script`, registering nothing. Fails when the source does not compile or defines
    /// no `on_slot` function. A scenario loads all of its scripts before it installs any, so one
    /// that is refused leaves the registered scripts as they were.
    pub fn load(script: ScenarioScript, slot: Slot) -> SurfpoolResult<Loaded> {
        let limit = script
            .instruction_limit
            .unwrap_or(DEFAULT_INSTRUCTION_LIMIT);
        let budget = Arc::new(Budget::new(limit));
        let lua = new_vm(budget.clone()).map_err(script_error)?;
        lua.load(&script.source)
            .set_name(format!("={}", script.name))
            .exec()
            .map_err(script_error)?;
        if !matches!(
            lua.globals()
                .get::<Value>("on_slot")
                .map_err(script_error)?,
            Value::Function(_)
        ) {
            return Err(SurfpoolError::internal(format!(
                "scenario script {} defines no on_slot function",
                script.name
            )));
        }
        Ok(Loaded {
            rng: script.seed.unwrap_or(0),
            script,
            lua,
            registered_at: slot,
            budget,
            consecutive_failures: 0,
            disabled: false,
        })
    }

    /// Loads `script` and replaces any script with its id.
    #[cfg(test)]
    pub(crate) fn register(&mut self, script: ScenarioScript, slot: Slot) -> SurfpoolResult<()> {
        self.install(vec![Self::load(script, slot)?]);
        Ok(())
    }

    /// Registers loaded scripts in order, each replacing any script with its id. Nothing here
    /// can fail: what can is in [`Self::load`].
    pub fn install(&mut self, loaded: Vec<Loaded>) {
        for script in loaded {
            self.scripts
                .retain(|registered| registered.script.id != script.script.id);
            self.scripts.push(script);
        }
    }

    pub fn len(&self) -> usize {
        self.scripts.len()
    }

    /// Removes the scripts whose interval is over at `slot`.
    pub fn retire(&mut self, slot: Slot) {
        self.scripts.retain(|loaded| !loaded.expired(slot));
    }

    /// Calls `on_slot` of the script at `index`, in registration order, when it is due at `slot`.
    /// The caller applies the run before the next call, so each script reads what the ones
    /// before it wrote.
    pub fn run_at(&mut self, index: usize, svm: &SurfnetSvm, slot: Slot) -> Option<ScriptRun> {
        let loaded = self.scripts.get_mut(index)?;
        loaded.due(slot).then(|| loaded.run(svm, slot))
    }
}

impl Loaded {
    /// The script's first active slot.
    fn first_slot(&self) -> Slot {
        self.registered_at
            .saturating_add(self.script.active_from.unwrap_or(1))
    }

    /// Whether the script's interval is over at `slot`.
    fn expired(&self, slot: Slot) -> bool {
        self.script
            .active_until
            .is_some_and(|until| slot >= self.registered_at.saturating_add(until))
    }

    /// Whether the script is called at `slot`.
    fn due(&self, slot: Slot) -> bool {
        let first = self.first_slot();
        !self.disabled
            && slot >= first
            && !self.expired(slot)
            && (slot - first).is_multiple_of(self.script.every.unwrap_or(1).max(1))
    }

    fn run(&mut self, svm: &SurfnetSvm, slot: Slot) -> ScriptRun {
        self.budget.reset();
        let queue = Queue::default();
        let rng = Cell::new(self.rng);
        let elapsed = slot.saturating_sub(self.registered_at);
        let result = call_on_slot(&self.lua, svm, slot, elapsed, &queue, &rng, &self.budget);
        self.rng = rng.get();
        // Lua can catch the limit's error with `pcall` and return normally: whether the call ran
        // past its limit is decided here, outside the VM.
        let result = match self.budget.exceeded() {
            true => Err(lua_error(self.budget.message())),
            false => result,
        };
        let mut run = ScriptRun {
            script_id: self.script.id.clone(),
            name: self.script.name.clone(),
            actions: queue.actions.into_inner(),
            logs: queue.logs.into_inner(),
            error: None,
            disabled: false,
        };
        match result {
            Ok(()) => self.consecutive_failures = 0,
            Err(e) => {
                // A failed call applies nothing: half a slot's writes would leave the market in a
                // state the script never meant.
                run.actions.clear();
                run.error = Some(e.to_string());
                self.consecutive_failures += 1;
                if self.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                    self.disabled = true;
                    run.disabled = true;
                }
            }
        }
        run
    }
}

/// What one call queues, and how much of its limits that took.
#[derive(Default)]
struct Queue {
    actions: RefCell<Vec<Action>>,
    logs: RefCell<Vec<String>>,
    /// Bytes charged so far, against [`OUTPUT_LIMIT_BYTES`].
    bytes: Cell<u64>,
}

impl Queue {
    /// Counts one more entry of `bytes`, or refuses it when the call would pass its limit.
    /// Called before the entry is copied out of the VM, and before anything is queued.
    fn charge(&self, bytes: usize) -> mlua::Result<()> {
        let total = self
            .bytes
            .get()
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX))
            .saturating_add(OUTPUT_ENTRY_BYTES);
        if total > OUTPUT_LIMIT_BYTES {
            return Err(lua_error(format!(
                "the call queued more than its limit of {OUTPUT_LIMIT_BYTES} bytes of logs, \
                 account data and override values"
            )));
        }
        self.bytes.set(total);
        Ok(())
    }

    fn log(&self, lua: &Lua, message: Value) -> mlua::Result<()> {
        let Some(text) = lua.coerce_string(message)? else {
            self.charge(0)?;
            self.logs.borrow_mut().push("nil".to_string());
            return Ok(());
        };
        // A byte that is not UTF-8 becomes a three-byte replacement character.
        self.charge(text.as_bytes().len().saturating_mul(3))?;
        self.logs.borrow_mut().push(text.to_string_lossy());
        Ok(())
    }

    /// Queues a write of `fields` to `pubkey`: onto the write this call already queued for the
    /// account when there is one, onto the chain's account otherwise. Starting from the chain
    /// again would undo the earlier write's fields.
    fn write(&self, svm: &SurfnetSvm, pubkey: Pubkey, fields: &Table) -> mlua::Result<()> {
        // Surfnet writes these itself every slot, as `surfnet_setAccount` refuses too.
        reject_managed_sysvar(&pubkey).map_err(lua_error)?;
        let lamports = fields.get::<Option<u64>>("lamports")?;
        let data = fields.get::<Option<mlua::String>>("data")?;
        let owner = match fields.get::<Option<String>>("owner")? {
            Some(owner) => Some(parse_pubkey(&owner)?),
            None => None,
        };
        let data_bytes = data.as_ref().map(|data| data.as_bytes().len());

        let mut actions = self.actions.borrow_mut();
        if queued_write(&mut actions, &pubkey).is_none() {
            room_for_action(&actions)?;
            let account = svm
                .get_account(&pubkey)
                .map_err(lua_error)?
                .unwrap_or_default();
            // The chain's data is held unless the patch replaces it.
            self.charge(data_bytes.unwrap_or(account.data.len()))?;
            actions.push(Action::SetAccount(pubkey, account));
        } else {
            self.charge(data_bytes.unwrap_or(0))?;
        }
        let Some(account) = queued_write(&mut actions, &pubkey) else {
            unreachable!("the write to {pubkey} was queued above");
        };
        if let Some(lamports) = lamports {
            account.lamports = lamports;
        }
        if let Some(data) = data {
            account.data = data.as_bytes().to_vec();
        }
        if let Some(owner) = owner {
            account.owner = owner;
        }
        Ok(())
    }

    fn override_(&self, lua: &Lua, spec: &Table) -> mlua::Result<()> {
        room_for_action(&self.actions.borrow())?;
        let template_id = spec
            .get::<Option<String>>("template")?
            .ok_or_else(|| lua_error("override: `template` is required"))?;
        // As a registered scenario's overrides: a template the registry does not hold
        // still applies, through the IDL of the account's owner.
        let carried = template_registry()
            .get(&template_id)
            .map(|template| &template.address);
        let account = match (spec.get::<Option<String>>("account")?, carried) {
            (Some(pubkey), _) => AccountAddress::Pubkey(parse_pubkey(&pubkey)?.to_string()),
            (None, Some(AccountAddress::Pubkey(pubkey))) if !pubkey.is_empty() => {
                AccountAddress::Pubkey(pubkey.clone())
            }
            (None, _) => {
                return Err(lua_error(format!(
                    "override: {template_id} carries no address, give `account`"
                )));
            }
        };
        let label = spec.get::<Option<String>>("label")?;
        let values = spec.get::<Option<Value>>("values")?;
        // Counted before they are copied: a table can name one string many times.
        let mut bytes = template_id.len() + label.as_ref().map_or(0, String::len);
        if let Some(values) = &values {
            count_value_bytes(values, 0, &mut bytes)?;
        }
        self.charge(bytes)?;

        let mut instance = OverrideInstance::new(template_id, 0, account);
        instance.values = match values {
            Some(values) => lua.from_value(values)?,
            None => HashMap::new(),
        };
        instance.label = label;
        instance.fetch_before_use = spec.get::<Option<bool>>("fetch")?.unwrap_or(false);
        self.actions
            .borrow_mut()
            .push(Action::Override(Box::new(instance)));
        Ok(())
    }
}

/// Refuses one more write or override when the call has queued [`ACTIONS_MAX`].
fn room_for_action(actions: &[Action]) -> mlua::Result<()> {
    if actions.len() >= ACTIONS_MAX {
        return Err(lua_error(format!(
            "the call queued more than its limit of {ACTIONS_MAX} writes and overrides"
        )));
    }
    Ok(())
}

/// The write to `pubkey` among a call's queued actions.
fn queued_write<'a>(actions: &'a mut [Action], pubkey: &Pubkey) -> Option<&'a mut Account> {
    actions.iter_mut().find_map(|action| match action {
        Action::SetAccount(queued, account) if queued == pubkey => Some(account),
        Action::SetAccount(..) | Action::Override(_) => None,
    })
}

/// Adds to `bytes` what `value` takes once copied out of the VM, and stops at
/// [`OUTPUT_LIMIT_BYTES`]: past it the copy is refused, so the rest need not be counted.
/// Recursion is bounded by [`VALUES_DEPTH_MAX`], which a table that holds itself runs into.
fn count_value_bytes(value: &Value, depth: u32, bytes: &mut usize) -> mlua::Result<()> {
    // A number, a boolean, or a string's or table's own header.
    const VALUE_BYTES: usize = 16;
    *bytes = bytes.saturating_add(VALUE_BYTES);
    match value {
        Value::String(text) => *bytes = bytes.saturating_add(text.as_bytes().len()),
        Value::Table(table) => {
            if depth >= VALUES_DEPTH_MAX {
                return Err(lua_error(format!(
                    "override: `values` nests deeper than {VALUES_DEPTH_MAX} tables"
                )));
            }
            for pair in table.pairs::<Value, Value>() {
                let (key, value) = pair?;
                count_value_bytes(&key, depth + 1, bytes)?;
                count_value_bytes(&value, depth + 1, bytes)?;
            }
        }
        // A scalar is its header. What cannot be copied at all, a function say, is refused
        // by the copy itself.
        _ => {}
    }
    if u64::try_from(*bytes).unwrap_or(u64::MAX) > OUTPUT_LIMIT_BYTES {
        return Err(lua_error(format!(
            "override: `values` is more than the call's limit of {OUTPUT_LIMIT_BYTES} bytes"
        )));
    }
    Ok(())
}

fn script_error(e: mlua::Error) -> SurfpoolError {
    SurfpoolError::internal(format!("scenario script: {e}"))
}

fn lua_error(e: impl std::fmt::Display) -> mlua::Error {
    mlua::Error::RuntimeError(e.to_string())
}

/// One call's instruction budget, shared by the VM's hook and the reads that run outside it.
struct Budget {
    limit: u64,
    used: AtomicU64,
    /// Phoenix reads so far, against [`PHOENIX_READS_MAX`].
    reads: AtomicU32,
    /// Set once the call passes any limit, and never cleared until the next call: a script
    /// that catches the error still has its call refused.
    exceeded: AtomicBool,
    /// Set when the VM ran out of memory, so the refusal says which limit it passed.
    out_of_memory: AtomicBool,
}

impl Budget {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            used: AtomicU64::new(0),
            reads: AtomicU32::new(0),
            exceeded: AtomicBool::new(false),
            out_of_memory: AtomicBool::new(false),
        }
    }

    fn reset(&self) {
        self.used.store(0, Ordering::Relaxed);
        self.reads.store(0, Ordering::Relaxed);
        self.exceeded.store(false, Ordering::Relaxed);
        self.out_of_memory.store(false, Ordering::Relaxed);
    }

    /// Whether an error `pcall` or `xpcall` caught must fail the whole call: the call already
    /// passed a limit, or the error is the VM running out of memory. Lua raises that one as
    /// this exact string, preallocated; a script raising the same string fails its own call.
    fn is_fatal(&self, error: &Value) -> bool {
        if let Value::String(message) = error {
            if message.as_bytes() == LUA_OUT_OF_MEMORY.as_bytes() {
                self.out_of_memory.store(true, Ordering::Relaxed);
                self.exceeded.store(true, Ordering::Relaxed);
            }
        }
        self.exceeded()
    }

    /// Counts one more Phoenix read, or refuses it once the call has made [`PHOENIX_READS_MAX`].
    fn charge_read(&self) -> mlua::Result<()> {
        let before = self.reads.fetch_add(1, Ordering::Relaxed);
        if before >= PHOENIX_READS_MAX {
            self.exceeded.store(true, Ordering::Relaxed);
            return Err(lua_error(self.message()));
        }
        Ok(())
    }

    /// Counts `instructions` more, or refuses them when the call has passed its limit.
    fn charge(&self, instructions: u64) -> mlua::Result<()> {
        let before = self.used.fetch_add(instructions, Ordering::Relaxed);
        if before.saturating_add(instructions) > self.limit {
            self.exceeded.store(true, Ordering::Relaxed);
            return Err(lua_error(self.message()));
        }
        Ok(())
    }

    fn exceeded(&self) -> bool {
        self.exceeded.load(Ordering::Relaxed)
    }

    fn message(&self) -> String {
        if self.out_of_memory.load(Ordering::Relaxed) {
            format!("the call ran past its memory limit of {MEMORY_LIMIT_BYTES} bytes")
        } else if self.reads.load(Ordering::Relaxed) > PHOENIX_READS_MAX {
            format!("the call made more than its limit of {PHOENIX_READS_MAX} Phoenix reads")
        } else {
            format!("the call ran past its limit of {} instructions", self.limit)
        }
    }
}

/// A VM with the pure libraries only and an instruction budget per call.
fn new_vm(budget: Arc<Budget>) -> mlua::Result<Lua> {
    let lua = Lua::new_with(
        StdLib::TABLE | StdLib::STRING | StdLib::MATH | StdLib::UTF8,
        LuaOptions::default(),
    )?;
    lua.set_memory_limit(MEMORY_LIMIT_BYTES)?;
    // Before `load` goes: the prelude is ours.
    lua.load(SORTED_PAIRS).set_name("=prelude").exec()?;
    lua.load(PLAIN_STRINGS).set_name("=prelude").exec()?;
    let fatal_budget = budget.clone();
    let is_fatal = lua.create_function(move |_, error: Value| Ok(fatal_budget.is_fatal(&error)))?;
    lua.load(GUARDED_PCALL)
        .set_name("=prelude")
        .call::<()>(is_fatal)?;
    let globals = lua.globals();
    for name in [
        "dofile",
        "loadfile",
        "load",
        "loadstring",
        "require",
        "collectgarbage",
        "print",
    ] {
        globals.set(name, Value::Nil)?;
    }
    let math: Table = globals.get("math")?;
    math.set("random", Value::Nil)?;
    math.set("randomseed", Value::Nil)?;
    let string: Table = globals.get("string")?;
    string.set("dump", Value::Nil)?;
    lua.set_hook(
        HookTriggers::new().every_nth_instruction(HOOK_EVERY),
        move |_lua, _debug| {
            budget.charge(u64::from(HOOK_EVERY))?;
            Ok(VmState::Continue)
        },
    );
    Ok(lua)
}

/// Lua visits a table's keys in an order that depends on a hash seed drawn at startup, so the
/// same script could act in a different order on a replay. This `pairs` sorts the keys first.
/// The error object Lua 5.4 raises when an allocation fails (`LUA_ERRMEM`).
const LUA_OUT_OF_MEMORY: &str = "not enough memory";

/// `pcall` and `xpcall` that can't swallow a call's failure: when the error they caught passed
/// a limit (Rust decides, through the function this chunk is called with), they raise it again.
/// The originals stay locals of this chunk, out of the script's reach.
const GUARDED_PCALL: &str = r#"
local is_fatal = ...
local raw_pcall, raw_xpcall, error, select = pcall, xpcall, error, select
local function checked(ok, ...)
  if not ok and is_fatal((...)) then error((...), 0) end
  return ok, ...
end
function pcall(f, ...)
  return checked(raw_pcall(f, ...))
end
function xpcall(f, handler, ...)
  local caught
  local function keep(e)
    caught = e
    return handler(e)
  end
  local function outcome(ok, ...)
    if not ok then
      -- Lua skips the handler for a memory error: the error itself comes back.
      local e = caught
      if e == nil then e = (...) end
      if is_fatal(e) then error(e, 0) end
    end
    return ok, ...
  end
  return outcome(raw_xpcall(f, keep, ...))
end
"#;

/// No pattern matching: Lua's matcher is native, so the instruction hook can't stop it, and a
/// pattern like `a*a*…b` backtracks exponentially while holding the surfnet's write lock.
/// `find` keeps its plain-text search, which is linear in its inputs.
const PLAIN_STRINGS: &str = r#"
local raw_find = string.find
string.match, string.gmatch, string.gsub = nil, nil, nil
function string.find(s, text, init)
  return raw_find(s, text, init, true)
end
"#;

const SORTED_PAIRS: &str = r#"
local rawnext, sort, type, error = next, table.sort, type, error
local function before(a, b)
  local ta, tb = type(a), type(b)
  if ta ~= tb then return ta < tb end
  return a < b
end
function pairs(t)
  local keys, n = {}, 0
  for k in rawnext, t do
    local tk = type(k)
    if tk ~= "number" and tk ~= "string" then
      error("pairs: a " .. tk .. " key has no order that is the same on every run", 2)
    end
    n = n + 1
    keys[n] = k
  end
  sort(keys, before)
  local i = 0
  return function()
    i = i + 1
    local k = keys[i]
    if k ~= nil then return k, t[k] end
  end
end
next = nil
"#;

fn parse_pubkey(text: &str) -> mlua::Result<Pubkey> {
    Pubkey::from_str(text).map_err(|_| lua_error(format!("{text} is not a public key")))
}

/// A u64 as a Lua integer, or a float past `i64::MAX`.
fn lua_u64(value: u64) -> Value {
    match i64::try_from(value) {
        Ok(value) => Value::Integer(value),
        Err(_) => Value::Number(value as f64),
    }
}

fn splitmix64(state: &Cell<u64>) -> u64 {
    let mut z = state.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
    state.set(z);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn exchange(svm: &SurfnetSvm) -> mlua::Result<Exchange> {
    Exchange::from_config(&local_account(svm, &PHOENIX_GLOBAL_CONFIG).map_err(lua_error)?)
        .map_err(lua_error)
}

fn market(
    svm: &SurfnetSvm,
    exchange: &Exchange,
    symbol: &str,
) -> mlua::Result<super::protocols::phoenix_eternal::v1::market::Market> {
    let map = local_account(svm, &exchange.perp_asset_map).map_err(lua_error)?;
    phoenix_markets(exchange.perp_asset_map, &map)
        .map_err(lua_error)?
        .into_iter()
        .find(|market| market.symbol == symbol)
        .ok_or_else(|| lua_error(format!("no Phoenix market {symbol}")))
}

fn call_on_slot(
    lua: &Lua,
    svm: &SurfnetSvm,
    slot: Slot,
    elapsed: u64,
    queue: &Queue,
    rng: &Cell<u64>,
    budget: &Budget,
) -> mlua::Result<()> {
    // Phoenix's views run on a copy of the VM. Copying it is most of what a read costs, and
    // views write nothing, so one copy serves every read of the call.
    let views: RefCell<Option<Sandbox>> = RefCell::new(None);
    let view = |instruction: &solana_instruction::Instruction| -> mlua::Result<Vec<u8>> {
        // Counted before it runs: a read past the limit never starts.
        budget.charge_read()?;
        views
            .borrow_mut()
            .get_or_insert_with(|| Sandbox::new(svm))
            .view(instruction)
            .map_err(lua_error)
    };
    lua.scope(|scope| {
        let ctx = lua.create_table()?;
        ctx.set("slot", lua_u64(slot))?;
        ctx.set("elapsed", lua_u64(elapsed))?;

        ctx.set(
            "account",
            scope.create_function(|lua, pubkey: String| {
                let pubkey = parse_pubkey(&pubkey)?;
                let Some(account) = svm.get_account(&pubkey).map_err(lua_error)? else {
                    return Ok(Value::Nil);
                };
                let table = lua.create_table()?;
                table.set("lamports", lua_u64(account.lamports))?;
                table.set("owner", account.owner.to_string())?;
                table.set("data", lua.create_string(&account.data)?)?;
                table.set("executable", account.executable)?;
                Ok(Value::Table(table))
            })?,
        )?;

        ctx.set(
            "override",
            scope.create_function(|lua, spec: Table| queue.override_(lua, &spec))?,
        )?;

        ctx.set(
            "set_account",
            scope.create_function(|_, (pubkey, fields): (String, Table)| {
                queue.write(svm, parse_pubkey(&pubkey)?, &fields)
            })?,
        )?;

        ctx.set(
            "random",
            scope.create_function(|_, ()| {
                // 53 bits: every value is an exact double in [0, 1).
                Ok((splitmix64(rng) >> 11) as f64 / (1u64 << 53) as f64)
            })?,
        )?;

        ctx.set(
            "log",
            scope.create_function(|lua, message: Value| queue.log(lua, message))?,
        )?;

        let phoenix = lua.create_table()?;
        phoenix.set(
            "markets",
            scope.create_function(|lua, ()| {
                // Decoding every listed market is Rust work the instruction limit doesn't see.
                budget.charge_read()?;
                let exchange = exchange(svm)?;
                let map = local_account(svm, &exchange.perp_asset_map).map_err(lua_error)?;
                let markets = lua.create_table()?;
                for market in phoenix_markets(exchange.perp_asset_map, &map).map_err(lua_error)? {
                    let entry = lua.create_table()?;
                    entry.set("symbol", market.symbol)?;
                    entry.set("mark_ticks", lua_u64(market.mark_ticks))?;
                    entry.set("tick_size", lua_u64(market.tick_size))?;
                    entry.set("base_lot_decimals", market.base_lot_decimals)?;
                    entry.set("orderbook", market.orderbook.to_string())?;
                    markets.push(entry)?;
                }
                Ok(markets)
            })?,
        )?;
        phoenix.set(
            "bbo",
            scope.create_function(|lua, symbol: String| {
                let exchange = exchange(svm)?;
                let market = market(svm, &exchange, &symbol)?;
                let view = BboView::from_return_data(&view(&bbo_view(&exchange, &market))?)
                    .map_err(lua_error)?;
                let table = lua.create_table()?;
                table.set("bid_ticks", lua_u64(view.best_bid_ticks))?;
                table.set("ask_ticks", lua_u64(view.best_ask_ticks))?;
                table.set("mark_ticks", lua_u64(view.mark_price_ticks))?;
                table.set("index_ticks", lua_u64(view.index_price_ticks))?;
                Ok(table)
            })?,
        )?;
        phoenix.set(
            "position",
            scope.create_function(|_, (trader, symbol): (String, String)| {
                let trader = parse_pubkey(&trader)?;
                let exchange = exchange(svm)?;
                let market = market(svm, &exchange, &symbol)?;
                let data =
                    view(&asset_view(&exchange, &trader, market.asset_id).map_err(lua_error)?)?;
                Ok(AssetView::from_return_data(&data)
                    .map_err(lua_error)?
                    .base_lots)
            })?,
        )?;
        phoenix.set(
            "quote",
            scope.create_function(
                |lua, (symbol, side, lots, trader): (String, String, u64, String)| {
                    let buy = match side.as_str() {
                        "buy" => true,
                        "sell" => false,
                        other => {
                            return Err(lua_error(format!(
                                "quote: side is buy or sell, not {other}"
                            )));
                        }
                    };
                    let trader = parse_pubkey(&trader)?;
                    let exchange = exchange(svm)?;
                    let market = market(svm, &exchange, &symbol)?;
                    // A quote runs an order on the copy: it counts as a read like any view.
                    budget.charge_read()?;
                    let mut guard = views.borrow_mut();
                    let sandbox = guard.get_or_insert_with(|| Sandbox::new(svm));
                    let quote = order_quote(sandbox, &exchange, &market, &trader, buy, lots)
                        .map_err(lua_error)?;
                    let table = lua.create_table()?;
                    table.set("filled_lots", lua_u64(quote.filled_base_lots))?;
                    table.set("quote_lots", lua_u64(quote.filled_quote_lots))?;
                    table.set(
                        "filled",
                        quote.outcome == 0 && lots > 0 && quote.filled_base_lots == lots,
                    )?;
                    // The average fill, in ticks, when anything filled.
                    if quote.filled_base_lots > 0 && market.tick_size > 0 {
                        table.set(
                            "avg_ticks",
                            quote.filled_quote_lots as f64
                                / quote.filled_base_lots as f64
                                / market.tick_size as f64,
                        )?;
                    }
                    Ok(table)
                },
            )?,
        )?;
        ctx.set("phoenix", phoenix)?;

        lua.globals()
            .get::<mlua::Function>("on_slot")?
            .call::<()>(ctx)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn script(source: &str) -> ScenarioScript {
        ScenarioScript {
            id: "test".into(),
            name: "test".into(),
            source: source.into(),
            seed: Some(7),
            instruction_limit: None,
            active_from: None,
            active_until: None,
            every: None,
        }
    }

    fn svm() -> SurfnetSvm {
        SurfnetSvm::default().0
    }

    impl ScenarioScripts {
        /// Every due script's run at `slot`, none of them applied.
        fn run_slot(&mut self, svm: &SurfnetSvm, slot: Slot) -> Vec<ScriptRun> {
            self.retire(slot);
            (0..self.len())
                .filter_map(|index| self.run_at(index, svm, slot))
                .collect()
        }
    }

    fn run(scripts: &mut ScenarioScripts, svm: &SurfnetSvm, slot: Slot) -> ScriptRun {
        scripts.run_slot(svm, slot).pop().expect("one script")
    }

    #[test]
    fn a_script_without_on_slot_is_refused() {
        let mut scripts = ScenarioScripts::default();
        assert!(scripts.register(script("x = 1"), 0).is_err());
        assert!(scripts.register(script("function on_slot("), 0).is_err());
        assert!(scripts.is_empty());
    }

    #[test]
    fn globals_persist_and_the_script_reads_what_the_chain_holds() {
        let mut svm = svm();
        let watched = Pubkey::new_unique();
        let mirror = Pubkey::new_unique();
        let source = format!(
            r#"
            calls = 0
            function on_slot(ctx)
              calls = calls + 1
              local account = ctx.account("{watched}")
              local lamports = account and account.lamports or 0
              ctx.set_account("{mirror}", {{ lamports = 2 * lamports + calls }})
              ctx.log("slot " .. ctx.slot .. " elapsed " .. ctx.elapsed)
            end
            "#
        );
        let mut scripts = ScenarioScripts::default();
        scripts.register(script(&source), 10).unwrap();

        let first = run(&mut scripts, &svm, 11);
        assert_eq!(first.error, None);
        assert_eq!(first.logs, vec!["slot 11 elapsed 1"]);
        assert!(matches!(
            &first.actions[..],
            [Action::SetAccount(pubkey, account)] if *pubkey == mirror && account.lamports == 1
        ));

        // The script reacts to a write made after it was registered.
        svm.set_account(
            &watched,
            Account {
                lamports: 500,
                ..Account::default()
            },
        )
        .unwrap();
        let second = run(&mut scripts, &svm, 12);
        assert!(matches!(
            &second.actions[..],
            [Action::SetAccount(_, account)] if account.lamports == 1_002
        ));
    }

    #[test]
    fn an_override_names_a_known_template_and_takes_its_address() {
        let mut scripts = ScenarioScripts::default();
        scripts
            .register(
                script(
                    r#"
                    function on_slot(ctx)
                      ctx.override {
                        template = "phoenix-market-move",
                        values = { symbol = "SOL", target_ticks = "1234" },
                        label = "impact",
                      }
                    end
                    "#,
                ),
                0,
            )
            .unwrap();
        let run_ = run(&mut scripts, &svm(), 1);
        assert_eq!(run_.error, None);
        let [Action::Override(instance)] = &run_.actions[..] else {
            panic!("one override");
        };
        assert_eq!(instance.template_id, "phoenix-market-move");
        assert_eq!(instance.values["target_ticks"], "1234");
        assert_eq!(instance.label.as_deref(), Some("impact"));
        assert!(matches!(&instance.account, AccountAddress::Pubkey(pubkey) if !pubkey.is_empty()));

        scripts
            .register(
                script(r#"function on_slot(ctx) ctx.override { template = "nope" } end"#),
                0,
            )
            .unwrap();
        let unknown = run(&mut scripts, &svm(), 1);
        assert!(unknown.error.unwrap().contains("nope carries no address"));
    }

    #[test]
    fn a_script_runs_over_its_interval_only() {
        let mut scripts = ScenarioScripts::default();
        let mut windowed = script("function on_slot(ctx) ctx.log(ctx.elapsed) end");
        windowed.active_from = Some(3);
        windowed.active_until = Some(9);
        windowed.every = Some(2);
        scripts.register(windowed, 100).unwrap();
        let svm = svm();
        let called: Vec<String> = (100..115)
            .flat_map(|slot| scripts.run_slot(&svm, slot))
            .flat_map(|run| run.logs)
            .collect();
        assert_eq!(called, vec!["3", "5", "7"]);
        // Past its interval the script is gone.
        assert!(scripts.is_empty());
    }

    #[test]
    fn scripts_register_with_their_scenario_or_not_at_all() {
        let mut svm = svm();
        let mut good = script("function on_slot(ctx) end");
        good.id = "good".into();
        let mut broken = script("function on_slot(");
        broken.id = "broken".into();

        let mut scenario = surfpool_types::Scenario::new("s".into(), "s".into());
        scenario.scripts = vec![good.clone(), broken];
        assert!(svm.register_scenario(scenario, None).is_err());
        assert!(svm.scenario_scripts.is_empty());

        let mut scenario = surfpool_types::Scenario::new("s".into(), "s".into());
        scenario.scripts = vec![good];
        svm.register_scenario(scenario, Some(40)).unwrap();
        assert_eq!(svm.scenario_scripts.scripts[0].registered_at, 40);

        // A scenario file without `scripts` still loads, and one without scripts writes none.
        let plain: surfpool_types::Scenario = serde_json::from_str(
            r#"{"id":"a","name":"a","description":"","overrides":[],"tags":[]}"#,
        )
        .unwrap();
        assert!(plain.scripts.is_empty());
        assert!(!serde_json::to_string(&plain).unwrap().contains("scripts"));
    }

    #[test]
    fn a_runaway_call_is_stopped_and_applies_nothing() {
        let mut scripts = ScenarioScripts::default();
        let mut runaway = script(
            r#"
            function on_slot(ctx)
              ctx.set_account("11111111111111111111111111111112", { lamports = 1 })
              while true do end
            end
            "#,
        );
        runaway.instruction_limit = Some(50_000);
        scripts.register(runaway, 0).unwrap();
        let svm = svm();
        let run_ = run(&mut scripts, &svm, 1);
        assert!(run_.error.unwrap().contains("limit of 50000 instructions"));
        assert!(run_.actions.is_empty());

        // The budget is per call, and repeated failures disable the script.
        for _ in 1..MAX_CONSECUTIVE_FAILURES - 1 {
            assert!(!run(&mut scripts, &svm, 1).disabled);
        }
        assert!(run(&mut scripts, &svm, 1).disabled);
        assert!(scripts.run_slot(&svm, 1).is_empty());
    }

    /// Catching the limit's error in Lua doesn't save the call: it still applies nothing, and
    /// still counts toward disabling the script.
    #[test]
    fn a_runaway_call_caught_with_pcall_still_applies_nothing() {
        let mut scripts = ScenarioScripts::default();
        let mut runaway = script(
            r#"
            function on_slot(ctx)
              ctx.set_account("11111111111111111111111111111112", { lamports = 1 })
              pcall(function() while true do end end)
            end
            "#,
        );
        runaway.instruction_limit = Some(50_000);
        scripts.register(runaway, 0).unwrap();
        let svm = svm();
        let run_ = run(&mut scripts, &svm, 1);
        assert!(run_.error.unwrap().contains("limit of 50000 instructions"));
        assert!(run_.actions.is_empty(), "the queued write is dropped");
        for _ in 1..MAX_CONSECUTIVE_FAILURES - 1 {
            assert!(!run(&mut scripts, &svm, 1).disabled);
        }
        assert!(run(&mut scripts, &svm, 1).disabled);
    }

    /// The budget is charged and checked outside Lua, and starts over each call.
    #[test]
    fn the_budget_refuses_past_its_limit_until_the_next_call() {
        let budget = Budget::new(1_000);
        assert!(budget.charge(600).is_ok());
        assert!(budget.charge(400).is_ok(), "exactly the limit is allowed");
        assert!(!budget.exceeded());
        assert!(budget.charge(1).is_err());
        assert!(budget.exceeded());
        assert!(
            budget.charge(0).is_err(),
            "once past, every charge is refused"
        );
        budget.reset();
        assert!(!budget.exceeded());
        assert!(budget.charge(1_000).is_ok());

        for _ in 0..PHOENIX_READS_MAX {
            assert!(budget.charge_read().is_ok());
        }
        assert!(!budget.exceeded(), "exactly the read limit is allowed");
        let refused = budget.charge_read().unwrap_err().to_string();
        assert!(refused.contains("Phoenix reads"), "{refused}");
        assert!(budget.exceeded());
        budget.reset();
        assert!(budget.charge_read().is_ok(), "reads start over each call");
    }

    #[test]
    fn the_vm_has_no_way_out_and_its_randomness_is_seeded() {
        let source = r#"
            function on_slot(ctx)
              assert(os == nil and io == nil and require == nil and load == nil)
              assert(debug == nil and package == nil and dofile == nil)
              assert(math.random == nil and string.dump == nil)
              ctx.log(string.format("%.17g %.17g", ctx.random(), ctx.random()))
            end
        "#;
        let draws = |seed| {
            let mut scripts = ScenarioScripts::default();
            let mut script = script(source);
            script.seed = Some(seed);
            scripts.register(script, 0).unwrap();
            let svm = svm();
            let first = run(&mut scripts, &svm, 1);
            assert_eq!(first.error, None);
            let second = run(&mut scripts, &svm, 2);
            (first.logs, second.logs)
        };
        let (first, second) = draws(7);
        assert_ne!(first, second);
        assert_eq!(draws(7), (first.clone(), second));
        assert_ne!(draws(8).0, first);
    }

    // ---- The VM ----

    /// One script's logs over `slots` calls on a fresh surfnet.
    fn logs_of(source: &str, slots: std::ops::Range<Slot>) -> Vec<String> {
        let mut scripts = ScenarioScripts::default();
        scripts.register(script(source), 0).unwrap();
        let svm = svm();
        slots
            .flat_map(|slot| {
                let run = run(&mut scripts, &svm, slot);
                assert_eq!(run.error, None);
                run.logs
            })
            .collect()
    }

    /// One call's error.
    fn error_of(source: &str) -> String {
        let mut scripts = ScenarioScripts::default();
        scripts.register(script(source), 0).unwrap();
        let run = run(&mut scripts, &svm(), 1);
        assert!(run.actions.is_empty(), "a failed call applies nothing");
        run.error.expect("the call fails")
    }

    #[test]
    fn pairs_visits_keys_in_sorted_order_on_every_run() {
        let source = r#"
            function on_slot(ctx)
              local t = { zeta = 1, alpha = 2, [10] = "a", [2] = "b", mid = 3, [1.5] = "c" }
              for i = 1, 200 do t["k" .. i] = i end
              local seen = {}
              for k, v in pairs(t) do seen[#seen + 1] = tostring(k) end
              ctx.log(table.concat(seen, ","))
            end
        "#;
        let first = logs_of(source, 1..2);
        let keys: Vec<&str> = first[0].split(',').collect();
        assert_eq!(&keys[..4], ["1.5", "2", "10", "alpha"]);
        assert_eq!(keys.len(), 206);
        let strings = &keys[3..];
        assert!(strings.windows(2).all(|pair| pair[0] < pair[1]));
        // Each VM draws its own hash seed; the order does not follow it.
        for _ in 0..8 {
            assert_eq!(logs_of(source, 1..2), first);
        }
    }

    #[test]
    fn pairs_refuses_keys_without_an_order_and_next_is_gone() {
        assert!(
            error_of("function on_slot(ctx) for k in pairs({ [true] = 1 }) do end end")
                .contains("a boolean key has no order")
        );
        assert!(
            error_of("function on_slot(ctx) for k in pairs({ [{}] = 1 }) do end end")
                .contains("a table key has no order")
        );
        logs_of(
            r#"function on_slot(ctx)
                 assert(next == nil)
                 local n = 0
                 for i, v in ipairs({ "a", "b", "c" }) do n = n + i end
                 assert(n == 6)
                 for k, v in pairs({}) do error("empty") end
               end"#,
            1..2,
        );
    }

    /// Catching the out-of-memory error doesn't save the call: its writes are dropped and it
    /// counts as a failure, as an uncaught one does.
    #[test]
    fn a_caught_memory_error_still_fails_the_call() {
        for catch in [
            r#"pcall(function() hog = string.rep("x", 200 * 1024 * 1024) end)"#,
            r#"xpcall(function() hog = string.rep("x", 200 * 1024 * 1024) end, function(e) return e end)"#,
            r#"pcall(pcall, function() hog = string.rep("x", 200 * 1024 * 1024) end)"#,
        ] {
            let mut scripts = ScenarioScripts::default();
            scripts
                .register(
                    script(&format!(
                        r#"
                        function on_slot(ctx)
                          ctx.set_account("11111111111111111111111111111112", {{ lamports = 1 }})
                          {catch}
                        end
                        "#
                    )),
                    0,
                )
                .unwrap();
            let svm = svm();
            let caught = run(&mut scripts, &svm, 1);
            assert!(
                caught
                    .error
                    .as_deref()
                    .is_some_and(|e| e.contains("memory")),
                "{catch}: {:?}",
                caught.error
            );
            assert!(
                caught.actions.is_empty(),
                "{catch}: a failed call applies nothing"
            );
        }
    }

    /// An ordinary error a script catches is its own business: the call still applies.
    #[test]
    fn a_caught_ordinary_error_keeps_the_call() {
        let mut scripts = ScenarioScripts::default();
        scripts
            .register(
                script(
                    r#"
                    function on_slot(ctx)
                      local ok, e = pcall(error, "expected")
                      assert(not ok and e == "expected")
                      local ok2 = xpcall(error, function(e) return e end, "again")
                      assert(not ok2)
                      ctx.set_account("11111111111111111111111111111112", { lamports = 7 })
                    end
                    "#,
                ),
                0,
            )
            .unwrap();
        let ran = run(&mut scripts, &svm(), 1);
        assert_eq!(ran.error, None);
        assert!(matches!(
            &ran.actions[..],
            [Action::SetAccount(_, account)] if account.lamports == 7
        ));
    }

    /// A pattern that backtracks exponentially can't run: the matcher is gone, and `find`
    /// treats its argument as text. Without this, the call below runs for minutes.
    #[test]
    fn patterns_cannot_stall_a_call() {
        let mut scripts = ScenarioScripts::default();
        scripts
            .register(
                script(
                    r#"
                    function on_slot(ctx)
                      assert(string.match == nil and string.gmatch == nil and string.gsub == nil)
                      assert(("abc").match == nil, "methods use the same table")
                      local subject = string.rep("a", 48)
                      assert(string.find(subject, string.rep("a*", 24) .. "b") == nil)
                      assert(string.find("a.b", ".") == 2, "a dot is text, not any character")
                      assert(string.find("abcabc", "c", 4) == 6)
                      ctx.set_account("11111111111111111111111111111112", { lamports = 1 })
                    end
                    "#,
                ),
                0,
            )
            .unwrap();
        let started = std::time::Instant::now();
        let ran = run(&mut scripts, &svm(), 1);
        assert_eq!(ran.error, None);
        assert_eq!(ran.actions.len(), 1);
        assert!(
            started.elapsed() < std::time::Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_vm_past_its_memory_limit_fails_the_call_and_keeps_running() {
        let mut scripts = ScenarioScripts::default();
        scripts
            .register(
                script(
                    r#"
                    calls = 0
                    function on_slot(ctx)
                      calls = calls + 1
                      ctx.set_account("11111111111111111111111111111112", { lamports = calls })
                      if calls == 2 then hog = string.rep("x", 200 * 1024 * 1024) end
                    end
                    "#,
                ),
                0,
            )
            .unwrap();
        let svm = svm();
        assert_eq!(run(&mut scripts, &svm, 1).error, None);
        let hog = run(&mut scripts, &svm, 2);
        assert!(
            hog.error.as_deref().unwrap().contains("memory"),
            "{:?}",
            hog.error
        );
        assert!(hog.actions.is_empty());
        // The VM survives: globals are as the failed call left them.
        let after = run(&mut scripts, &svm, 3);
        assert_eq!(after.error, None);
        assert!(matches!(
            &after.actions[..],
            [Action::SetAccount(_, account)] if account.lamports == 3
        ));
    }

    #[test]
    fn the_instruction_budget_is_per_call_and_per_script() {
        let busy =
            "function on_slot(ctx) local n = 0 for i = 1, 20000 do n = n + i end ctx.log(n) end";
        let mut scripts = ScenarioScripts::default();
        let mut tight = script(busy);
        tight.id = "tight".into();
        tight.instruction_limit = Some(10_000);
        let mut roomy = script(busy);
        roomy.id = "roomy".into();
        roomy.instruction_limit = Some(1_000_000);
        scripts.register(tight, 0).unwrap();
        scripts.register(roomy, 0).unwrap();
        let svm = svm();
        // Many calls each under the limit never add up to it.
        for slot in 1..30 {
            let runs = scripts.run_slot(&svm, slot);
            if slot < MAX_CONSECUTIVE_FAILURES as u64 {
                assert!(runs[0].error.as_deref().unwrap().contains("limit of 10000"));
            }
            let roomy = runs.last().unwrap();
            assert_eq!(roomy.error, None);
            assert_eq!(roomy.logs, vec!["200010000"]);
        }
    }

    #[test]
    fn a_failure_counts_only_while_it_repeats() {
        // Fails on every slot but each tenth: never 20 in a row.
        let mut scripts = ScenarioScripts::default();
        scripts
            .register(
                script(
                    r#"function on_slot(ctx)
                         if ctx.slot % 10 ~= 0 then error("boom at " .. ctx.slot) end
                         ctx.log("ok")
                       end"#,
                ),
                0,
            )
            .unwrap();
        let svm = svm();
        let mut ok = 0;
        for slot in 1..=100 {
            let run = run(&mut scripts, &svm, slot);
            assert!(!run.disabled);
            match run.error {
                None => ok += 1,
                Some(error) => assert!(error.contains(&format!("boom at {slot}")), "{error}"),
            }
        }
        assert_eq!(ok, 10);
    }

    #[test]
    fn registering_an_id_again_replaces_the_script_and_revives_a_disabled_one() {
        let mut scripts = ScenarioScripts::default();
        let svm = svm();
        scripts
            .register(
                script("n = 0 function on_slot(ctx) n = n + 1 ctx.log('old ' .. n) end"),
                0,
            )
            .unwrap();
        assert_eq!(run(&mut scripts, &svm, 1).logs, vec!["old 1"]);
        scripts
            .register(
                script("n = n or 100 function on_slot(ctx) n = n + 1 ctx.log('new ' .. n) end"),
                1,
            )
            .unwrap();
        assert_eq!(scripts.len(), 1);
        // A fresh VM: the old script's globals are gone.
        assert_eq!(run(&mut scripts, &svm, 2).logs, vec!["new 101"]);

        scripts
            .register(script("function on_slot(ctx) error('always') end"), 2)
            .unwrap();
        for slot in 3..3 + MAX_CONSECUTIVE_FAILURES as u64 {
            run(&mut scripts, &svm, slot);
        }
        assert!(scripts.run_slot(&svm, 50).is_empty(), "disabled");
        assert_eq!(scripts.len(), 1, "a disabled script stays registered");
        scripts
            .register(script("function on_slot(ctx) ctx.log('back') end"), 50)
            .unwrap();
        assert_eq!(run(&mut scripts, &svm, 51).logs, vec!["back"]);

        // A replacement that does not compile leaves the script in place.
        assert!(scripts.register(script("function on_slot("), 51).is_err());
        assert_eq!(run(&mut scripts, &svm, 52).logs, vec!["back"]);
    }

    #[test]
    fn the_interval_holds_through_its_edges_and_through_skipped_slots() {
        let calls = |from, until, every, base: Slot, slots: Vec<Slot>| -> Vec<String> {
            let mut scripts = ScenarioScripts::default();
            let mut windowed = script("function on_slot(ctx) ctx.log(ctx.slot) end");
            (windowed.active_from, windowed.active_until, windowed.every) = (from, until, every);
            scripts.register(windowed, base).unwrap();
            let svm = svm();
            slots
                .into_iter()
                .flat_map(|slot| scripts.run_slot(&svm, slot))
                .flat_map(|run| run.logs)
                .collect()
        };
        let all = || (0..12).collect::<Vec<Slot>>();
        // No interval: from the slot after the base, every slot.
        assert_eq!(
            calls(None, None, None, 5, all()),
            ["6", "7", "8", "9", "10", "11"]
        );
        // From the base itself.
        assert_eq!(calls(Some(0), Some(3), None, 5, all()), ["5", "6", "7"]);
        // `every` of 0 is every slot.
        assert_eq!(calls(Some(1), Some(4), Some(0), 5, all()), ["6", "7", "8"]);
        // An empty interval never runs.
        assert!(calls(Some(4), Some(4), None, 5, all()).is_empty());
        assert!(calls(Some(6), Some(2), None, 5, all()).is_empty());
        // A base in the future: nothing before it.
        assert_eq!(calls(None, None, Some(2), 9, all()), ["10"]);
        // A time travel skips slots: `every` keeps its phase, and a script whose interval was
        // jumped over is never called.
        assert_eq!(
            calls(Some(1), None, Some(3), 0, vec![1, 2, 3, 50, 51, 52, 53]),
            ["1", "52"]
        );
        assert!(calls(Some(1), Some(10), None, 0, vec![400, 401]).is_empty());
        // Slots near the top of the range do not overflow.
        assert!(
            calls(
                Some(u64::MAX),
                Some(u64::MAX),
                Some(u64::MAX),
                u64::MAX - 1,
                all()
            )
            .is_empty()
        );
    }

    #[test]
    fn account_fields_cross_into_lua_and_back_unchanged() {
        let mut svm = svm();
        let source_account = Pubkey::new_unique();
        let copy = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        // Every byte value, zeros included: Lua strings are byte strings.
        let data: Vec<u8> = (0..=255u8).chain([0, 0, 255, 0]).collect();
        svm.set_account(
            &source_account,
            Account {
                lamports: u64::MAX,
                data: data.clone(),
                owner,
                ..Account::default()
            },
        )
        .unwrap();
        let source = format!(
            r#"
            function on_slot(ctx)
              local a = ctx.account("{source_account}")
              assert(#a.data == 260 and a.owner == "{owner}" and a.executable == false)
              -- Past the signed 64-bit range a count arrives as a float.
              assert(math.type(a.lamports) == "float" and a.lamports == 2^64)
              assert(string.unpack("<I4", a.data, 1) == 0x03020100)
              assert(ctx.account("{copy}") == nil)
              ctx.set_account("{copy}", {{ lamports = 7, data = a.data, owner = a.owner }})
              ctx.set_account("{copy}", {{ data = string.pack("<I8", 1234567890123) .. a.data }})
            end
            "#
        );
        let mut scripts = ScenarioScripts::default();
        scripts.register(script(&source), 0).unwrap();
        let run = run(&mut scripts, &svm, 1);
        assert_eq!(run.error, None);
        // The second write patches the first: one account, with the first's lamports and owner.
        let [Action::SetAccount(written, account)] = &run.actions[..] else {
            panic!("one write, got {}", run.actions.len());
        };
        assert_eq!(*written, copy);
        assert_eq!((account.lamports, account.owner), (7, owner));
        assert_eq!(account.data[..8], 1_234_567_890_123u64.to_le_bytes());
        assert_eq!(account.data[8..], data[..]);
    }

    #[test]
    fn bad_arguments_fail_the_call_with_a_message_that_names_them() {
        for (call, message) in [
            (
                r#"ctx.account("not-a-key")"#,
                "not-a-key is not a public key",
            ),
            (r#"ctx.account()"#, "bad argument"),
            (
                r#"ctx.set_account("SysvarC1ock11111111111111111111111111111111", { lamports = 1 })"#,
                "SysvarC1ock11111111111111111111111111111111",
            ),
            (
                r#"ctx.set_account("11111111111111111111111111111112", { lamports = -1 })"#,
                "u64",
            ),
            (
                r#"ctx.set_account("11111111111111111111111111111112", { owner = "x" })"#,
                "x is not a public key",
            ),
            (r#"ctx.override { values = {} }"#, "`template` is required"),
            (
                r#"ctx.override { template = "token-amount" }"#,
                "give `account`",
            ),
            (
                r#"ctx.override { template = "token-amount", account = "nope" }"#,
                "nope is not a public key",
            ),
            (r#"ctx.phoenix.bbo("SOL")"#, "missing locally"),
            (r#"error({ code = 1 })"#, ""),
            (r#"local x = nil; x.y = 1"#, "attempt to index"),
        ] {
            let error = error_of(&format!("function on_slot(ctx) {call} end"));
            assert!(error.contains(message), "{call}: {error}");
        }
    }

    #[test]
    fn log_takes_strings_and_numbers() {
        assert_eq!(
            logs_of(
                r#"function on_slot(ctx) ctx.log("a") ctx.log(12) ctx.log(1.5) ctx.log(nil) end"#,
                1..2
            ),
            ["a", "12", "1.5", "nil"]
        );
    }

    #[test]
    fn a_script_cannot_reach_another_scripts_state() {
        let mut scripts = ScenarioScripts::default();
        let mut writer = script("secret = 42 function on_slot(ctx) end");
        writer.id = "writer".into();
        let mut reader = script("function on_slot(ctx) ctx.log(tostring(secret)) end");
        reader.id = "reader".into();
        scripts.register(writer, 0).unwrap();
        scripts.register(reader, 0).unwrap();
        let runs = scripts.run_slot(&svm(), 1);
        assert_eq!(runs[1].logs, vec!["nil"]);
    }

    // ---- What a call queues ----

    #[test]
    fn a_second_write_to_an_account_patches_the_first() {
        let mut svm = svm();
        let (patched, other, owner) = (
            Pubkey::new_unique(),
            Pubkey::new_unique(),
            Pubkey::new_unique(),
        );
        for pubkey in [&patched, &other] {
            svm.set_account(
                pubkey,
                Account {
                    lamports: 1,
                    data: b"keep".to_vec(),
                    ..Account::default()
                },
            )
            .unwrap();
        }
        let mut scripts = ScenarioScripts::default();
        scripts
            .register(
                script(&format!(
                    r#"
                    function on_slot(ctx)
                      ctx.set_account("{patched}", {{ lamports = 5 }})
                      ctx.set_account("{other}", {{ lamports = 9 }})
                      ctx.set_account("{patched}", {{ data = "new" }})
                      ctx.set_account("{patched}", {{ owner = "{owner}" }})
                    end
                    "#
                )),
                0,
            )
            .unwrap();
        let run = run(&mut scripts, &svm, 1);
        assert_eq!(run.error, None);
        // One write an account, each holding every field set on it and the chain's for the rest.
        let [
            Action::SetAccount(first, first_account),
            Action::SetAccount(second, second_account),
        ] = &run.actions[..]
        else {
            panic!("two writes, not {}", run.actions.len());
        };
        assert_eq!(*first, patched);
        assert_eq!(
            (
                first_account.lamports,
                &first_account.data[..],
                first_account.owner
            ),
            (5, &b"new"[..], owner)
        );
        assert_eq!(*second, other);
        assert_eq!(
            (second_account.lamports, &second_account.data[..]),
            (9, &b"keep"[..])
        );
    }

    #[test]
    fn a_call_queues_no_more_than_its_limits() {
        let account = Pubkey::new_unique();
        let over_bytes = format!("limit of {OUTPUT_LIMIT_BYTES} bytes");

        // Logs: a line is charged three times its bytes, so the third of 8 MiB is refused.
        let logs = error_of(
            r#"function on_slot(ctx)
                 local big = string.rep("x", 8 * 1024 * 1024)
                 for i = 1, 1000 do ctx.log(big) end
               end"#,
        );
        assert!(logs.contains(&over_bytes), "{logs}");

        // Account data, one string written to account after account.
        let accounts: Vec<String> = (0..8)
            .map(|_| format!("\"{}\"", Pubkey::new_unique()))
            .collect();
        let writes = error_of(&format!(
            r#"function on_slot(ctx)
                 local big = string.rep("x", 16 * 1024 * 1024)
                 for _, account in ipairs({{ {} }}) do ctx.set_account(account, {{ data = big }}) end
               end"#,
            accounts.join(", ")
        ));
        assert!(writes.contains(&over_bytes), "{writes}");

        // An override's values, refused before they are copied.
        let values = error_of(&format!(
            r#"function on_slot(ctx)
                 local big = string.rep("x", 16 * 1024 * 1024)
                 ctx.override {{ template = "t", account = "{account}",
                                values = {{ a = big, b = big, c = big, d = big }} }}
               end"#
        ));
        assert!(values.contains("`values` is more than"), "{values}");

        // Values that hold themselves have no size to count.
        let nested = error_of(&format!(
            r#"function on_slot(ctx)
                 local values = {{}}
                 values.again = values
                 ctx.override {{ template = "t", account = "{account}", values = values }}
               end"#
        ));
        assert!(nested.contains("nests deeper than 16 tables"), "{nested}");

        // Entries with nothing in them, by their number.
        let count = error_of(&format!(
            r#"function on_slot(ctx)
                 for i = 1, {} do ctx.override {{ template = "t", account = "{account}" }} end
               end"#,
            ACTIONS_MAX + 1
        ));
        assert!(
            count.contains(&format!("limit of {ACTIONS_MAX} writes and overrides")),
            "{count}"
        );
    }

    #[test]
    fn a_refused_entry_queues_nothing_and_the_call_goes_on() {
        let account = Pubkey::new_unique();
        let mut scripts = ScenarioScripts::default();
        scripts
            .register(
                script(&format!(
                    r#"
                    function on_slot(ctx)
                      local big = string.rep("x", 8 * 1024 * 1024)
                      local queued = 0
                      for i = 1, 10 do
                        if pcall(ctx.log, big) then queued = queued + 1 end
                      end
                      ctx.set_account("{account}", {{ lamports = queued }})
                      for i = 1, {ACTIONS_MAX} do
                        pcall(ctx.override, {{ template = "t", account = "{account}" }})
                      end
                      -- A write to an account already queued is no new entry.
                      ctx.set_account("{account}", {{ data = "late" }})
                    end
                    "#
                )),
                0,
            )
            .unwrap();
        let svm = svm();
        // The limits are per call: the second call queues what the first did.
        for slot in 1..=2 {
            let run = run(&mut scripts, &svm, slot);
            assert_eq!(run.error, None);
            assert_eq!(run.logs.len(), 2);
            assert_eq!(run.actions.len(), ACTIONS_MAX);
            assert!(matches!(
                &run.actions[0],
                Action::SetAccount(_, written) if written.lamports == 2 && written.data == b"late"
            ));
        }
    }

    #[test]
    fn a_refused_scenario_leaves_the_running_scripts_and_the_schedule_alone() {
        let mut svm = svm();
        let counting = |word: &str| {
            named(
                "counter",
                format!("n = 0 function on_slot(ctx) n = n + 1 ctx.log('{word} ' .. n) end"),
            )
        };
        let logs_at = |svm: &mut SurfnetSvm, slot: Slot| -> Vec<String> {
            let mut scripts = std::mem::take(&mut svm.scenario_scripts);
            let logs = scripts
                .run_slot(svm, slot)
                .into_iter()
                .flat_map(|run| run.logs)
                .collect();
            svm.scenario_scripts = scripts;
            logs
        };
        svm.register_scenario(scenario_of(vec![counting("old")]), Some(0))
            .unwrap();
        assert_eq!(logs_at(&mut svm, 1), vec!["old 1"]);

        // A second script that does not compile: the first, loaded already, replaces nothing.
        let broken = named("broken", "function on_slot(");
        assert!(
            svm.register_scenario(scenario_of(vec![counting("new"), broken]), Some(1))
                .is_err()
        );
        assert_eq!(logs_at(&mut svm, 2), vec!["old 2"]);

        // An override past the last slot: neither the script nor the override before it is in.
        let target = Pubkey::new_unique();
        let mut overflowing = scenario_of(vec![counting("new")]);
        overflowing.overrides = vec![
            set_token_amount(&target, 5, 1),
            set_token_amount(&target, u64::MAX, 2),
        ];
        let error = svm.register_scenario(overflowing, Some(2)).unwrap_err();
        assert!(error.to_string().contains("overflows"), "{error}");
        assert!(svm.scheduled_overrides.get(&7).unwrap().is_none());
        assert_eq!(logs_at(&mut svm, 3), vec!["old 3"]);

        // The same scenario without the bad override replaces the script and schedules the rest.
        let mut accepted = scenario_of(vec![counting("new")]);
        accepted.overrides = vec![set_token_amount(&target, 5, 1)];
        svm.register_scenario(accepted, Some(3)).unwrap();
        assert_eq!(svm.scenario_scripts.len(), 1);
        assert_eq!(logs_at(&mut svm, 4), vec!["new 1"]);
        let scheduled = svm.scheduled_overrides.get(&8).unwrap();
        assert_eq!(scheduled.map(|overrides| overrides.len()), Some(1));
    }

    // ---- On a surfnet, through block confirmation ----

    use crossbeam_channel::Receiver;
    use solana_program_pack::Pack;
    use spl_token_interface::state::{Account as TokenAccount, AccountState};
    use surfpool_types::{Scenario, SimnetEvent};

    use crate::surfnet::{GeyserEvent, locker::SurfnetSvmLocker};

    fn surfnet() -> (SurfnetSvmLocker, Receiver<SimnetEvent>) {
        let (svm, events_rx, _geyser_rx) = SurfnetSvm::default();
        (SurfnetSvmLocker::new(svm), events_rx)
    }

    fn named(id: &str, source: impl Into<String>) -> ScenarioScript {
        let mut script = script(&source.into());
        script.id = id.into();
        script.name = id.into();
        script
    }

    fn scenario_of(scripts: Vec<ScenarioScript>) -> Scenario {
        let mut scenario = Scenario::new("test".into(), "test".into());
        scenario.scripts = scripts;
        scenario
    }

    fn lamports(locker: &SurfnetSvmLocker, pubkey: &Pubkey) -> u64 {
        locker
            .with_svm_reader(|svm| svm.get_account(pubkey))
            .unwrap()
            .map_or(0, |account| account.lamports)
    }

    fn set_lamports(locker: &SurfnetSvmLocker, pubkey: &Pubkey, lamports: u64) {
        locker.with_svm_writer(|svm| {
            svm.set_account(
                pubkey,
                Account {
                    lamports,
                    ..Account::default()
                },
            )
            .unwrap()
        });
    }

    async fn confirm(locker: &SurfnetSvmLocker, blocks: usize) {
        for _ in 0..blocks {
            locker.confirm_current_block(&None).await.unwrap();
        }
    }

    /// The script lines and warnings the surfnet reported so far.
    fn reported(events_rx: &Receiver<SimnetEvent>) -> (Vec<String>, Vec<String>) {
        let (mut infos, mut warnings) = (Vec::new(), Vec::new());
        for event in events_rx.try_iter() {
            match event {
                SimnetEvent::InfoLog(_, line) if line.starts_with('[') => infos.push(line),
                SimnetEvent::WarnLog(_, line) => warnings.push(line),
                _ => {}
            }
        }
        (infos, warnings)
    }

    fn token_account(locker: &SurfnetSvmLocker, amount: u64) -> Pubkey {
        let address = Pubkey::new_unique();
        let mut data = vec![0; TokenAccount::LEN];
        TokenAccount {
            mint: Pubkey::new_unique(),
            owner: Pubkey::new_unique(),
            amount,
            state: AccountState::Initialized,
            ..Default::default()
        }
        .pack_into_slice(&mut data);
        locker.with_svm_writer(|svm| {
            svm.set_account(
                &address,
                Account {
                    lamports: 2_039_280,
                    data,
                    owner: spl_token_interface::ID,
                    ..Account::default()
                },
            )
            .unwrap()
        });
        address
    }

    fn token_amount(locker: &SurfnetSvmLocker, address: &Pubkey) -> u64 {
        let account = locker
            .with_svm_reader(|svm| svm.get_account(address))
            .unwrap()
            .unwrap();
        TokenAccount::unpack(&account.data).unwrap().amount
    }

    fn set_token_amount(address: &Pubkey, relative_slot: Slot, amount: u64) -> OverrideInstance {
        OverrideInstance::new(
            "token-amount".to_string(),
            relative_slot,
            AccountAddress::Pubkey(address.to_string()),
        )
        .with_values(HashMap::from([(
            "amount".to_string(),
            serde_json::json!(amount),
        )]))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_block_calls_the_script_once_and_its_write_is_on_chain() {
        let (locker, events_rx) = surfnet();
        let watched = Pubkey::new_unique();
        let mirror = Pubkey::new_unique();
        let base = locker.get_latest_absolute_slot() + 1;
        locker
            .register_scenario(
                scenario_of(vec![named(
                    "mirror",
                    format!(
                        r#"calls = 0
                        function on_slot(ctx)
                          calls = calls + 1
                          local a = ctx.account("{watched}")
                          ctx.set_account("{mirror}", {{ lamports = (a and a.lamports or 0) + calls }})
                          ctx.log(ctx.slot .. " " .. ctx.elapsed)
                        end"#
                    ),
                )]),
                None,
            )
            .unwrap();
        // Registering calls nothing.
        assert_eq!(lamports(&locker, &mirror), 0);

        // The default base is the next slot; activeFrom defaults to base + 1.
        confirm(&locker, 1).await;
        confirm(&locker, 1).await;
        assert_eq!(lamports(&locker, &mirror), 1);
        set_lamports(&locker, &watched, 1_000);
        confirm(&locker, 1).await;
        assert_eq!(lamports(&locker, &mirror), 1_002);
        confirm(&locker, 3).await;
        assert_eq!(lamports(&locker, &mirror), 1_005);

        let (lines, warnings) = reported(&events_rx);
        let expected: Vec<String> = (1..=5)
            .map(|n| format!("[mirror] {} {n}", base + n))
            .collect();
        assert_eq!(lines, expected);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn scripts_run_in_registration_order_and_each_reads_the_writes_before_it() {
        let (locker, _events_rx) = surfnet();
        let (shared, total) = (Pubkey::new_unique(), Pubkey::new_unique());
        let add = |id: &str, n: u64| {
            named(
                id,
                format!(
                    r#"function on_slot(ctx)
                         local a = ctx.account("{shared}")
                         ctx.set_account("{shared}", {{ lamports = (a and a.lamports or 0) * 10 + {n} }})
                       end"#
                ),
            )
        };
        let sum = named(
            "sum",
            format!(
                r#"function on_slot(ctx)
                     ctx.set_account("{total}", {{ lamports = ctx.account("{shared}").lamports }})
                   end"#
            ),
        );
        locker
            .register_scenario(scenario_of(vec![add("a", 1), add("b", 2)]), None)
            .unwrap();
        // A second scenario's scripts come after the first's.
        locker
            .register_scenario(scenario_of(vec![add("c", 3), sum]), None)
            .unwrap();
        // The default base is the next slot; activeFrom defaults to base + 1.
        confirm(&locker, 1).await;
        confirm(&locker, 1).await;
        assert_eq!(lamports(&locker, &shared), 123);
        assert_eq!(lamports(&locker, &total), 123);
        confirm(&locker, 1).await;
        assert_eq!(lamports(&locker, &total), 123_123);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scripts_override_applies_after_the_slots_scheduled_one() {
        let (locker, _events_rx) = surfnet();
        let token = token_account(&locker, 10);
        let mut scenario = scenario_of(vec![named(
            "double",
            format!(
                r#"function on_slot(ctx)
                     -- A token account's amount is the u64 at byte 64.
                     local amount = string.unpack("<I8", ctx.account("{token}").data, 65)
                     ctx.override {{
                       template = "token-amount",
                       account = "{token}",
                       values = {{ amount = amount * 2 }},
                     }}
                   end"#
            ),
        )]);
        // Scheduled for the second slot: the script reads 20 there and queues 40, which
        // applies after the scheduled 500.
        scenario.add_override(set_token_amount(&token, 2, 500));
        locker.register_scenario(scenario, None).unwrap();

        // The default base is the next slot; activeFrom defaults to base + 1.
        confirm(&locker, 1).await;
        confirm(&locker, 1).await;
        assert_eq!(token_amount(&locker, &token), 20);
        confirm(&locker, 1).await;
        assert_eq!(token_amount(&locker, &token), 40);
        // The next slot reads what both left.
        confirm(&locker, 1).await;
        assert_eq!(token_amount(&locker, &token), 80);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_override_that_cannot_apply_is_skipped_and_the_rest_of_the_slot_goes_on() {
        let (locker, events_rx) = surfnet();
        let token = token_account(&locker, 1);
        let missing = Pubkey::new_unique();
        let counter = Pubkey::new_unique();
        locker
            .register_scenario(
                scenario_of(vec![named(
                    "mixed",
                    format!(
                        r#"n = 0
                        function on_slot(ctx)
                          n = n + 1
                          ctx.override {{ template = "token-amount", account = "{missing}", values = {{ amount = 5 }} }}
                          ctx.override {{ template = "token-amount", account = "{token}", values = {{ amount = "not a number" }} }}
                          ctx.override {{ template = "token-amount", account = "{token}", values = {{ amount = 100 + n }} }}
                          ctx.set_account("{counter}", {{ lamports = n }})
                        end"#
                    ),
                )]),
                None,
            )
            .unwrap();
        // The default base is the next slot; activeFrom defaults to base + 1.
        confirm(&locker, 1).await;
        confirm(&locker, 3).await;
        assert_eq!(token_amount(&locker, &token), 103);
        assert_eq!(lamports(&locker, &counter), 3);
        assert!(
            locker
                .with_svm_reader(|svm| svm.get_account(&missing))
                .unwrap()
                .is_none()
        );
        // The script itself did not fail: nothing disables it.
        let (_, warnings) = reported(&events_rx);
        assert!(
            warnings.iter().all(|line| !line.contains("failed at slot")),
            "{warnings:?}"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_failing_script_is_reported_and_stops_neither_the_slot_nor_the_others() {
        let (locker, events_rx) = surfnet();
        let token = token_account(&locker, 1);
        let alive = Pubkey::new_unique();
        let mut scenario = scenario_of(vec![
            named(
                "broken",
                format!(
                    r#"function on_slot(ctx)
                         ctx.set_account("{alive}", {{ lamports = 999 }})
                         error("no")
                       end"#
                ),
            ),
            named(
                "healthy",
                format!(
                    r#"n = 0
                    function on_slot(ctx)
                      n = n + 1
                      ctx.set_account("{alive}", {{ lamports = n }})
                    end"#
                ),
            ),
        ]);
        for slot in 1..=30 {
            scenario.add_override(set_token_amount(&token, slot, slot));
        }
        locker.register_scenario(scenario, None).unwrap();
        // The default base is the next slot; activeFrom defaults to base + 1.
        confirm(&locker, 1).await;
        confirm(&locker, 30).await;

        // The scheduled overrides and the other script went on every slot, and the failed
        // calls wrote nothing.
        assert_eq!(token_amount(&locker, &token), 30);
        assert_eq!(lamports(&locker, &alive), 30);
        let (_, warnings) = reported(&events_rx);
        let failures: Vec<&String> = warnings
            .iter()
            .filter(|line| line.contains("Scenario script broken failed"))
            .collect();
        assert_eq!(failures.len(), MAX_CONSECUTIVE_FAILURES as usize);
        assert!(failures[0].contains("no"));
        assert!(failures.last().unwrap().contains("(script disabled)"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_scenario_with_a_base_slot_starts_its_scripts_there() {
        let (locker, _events_rx) = surfnet();
        let calls = Pubkey::new_unique();
        let base = locker.get_latest_absolute_slot() + 5;
        let mut windowed = named(
            "windowed",
            format!(
                r#"function on_slot(ctx)
                     local a = ctx.account("{calls}")
                     ctx.set_account("{calls}", {{ lamports = (a and a.lamports or 0) * 100 + ctx.elapsed }})
                   end"#
            ),
        );
        windowed.active_from = Some(2);
        windowed.active_until = Some(5);
        locker
            .register_scenario(scenario_of(vec![windowed]), Some(base))
            .unwrap();
        confirm(&locker, 20).await;
        // Called at base + 2, + 3 and + 4, then removed.
        assert_eq!(lamports(&locker, &calls), 20_304);
        assert!(locker.with_svm_reader(|svm| svm.scenario_scripts.is_empty()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_reset_drops_the_scripts_and_a_copy_of_the_surfnet_runs_none() {
        let (locker, _events_rx) = surfnet();
        let counter = Pubkey::new_unique();
        locker
            .register_scenario(
                scenario_of(vec![named(
                    "count",
                    format!(
                        r#"n = 0
                        function on_slot(ctx) n = n + 1 ctx.set_account("{counter}", {{ lamports = n }}) end"#
                    ),
                )]),
                None,
            )
            .unwrap();
        // The default base is the next slot; activeFrom defaults to base + 1.
        confirm(&locker, 1).await;
        confirm(&locker, 2).await;
        assert_eq!(lamports(&locker, &counter), 2);

        locker.with_svm_reader(|svm| {
            assert!(svm.clone_for_profiling().scenario_scripts.is_empty());
            assert!(svm.clone().scenario_scripts.is_empty());
            assert_eq!(svm.scenario_scripts.len(), 1);
        });

        locker.with_svm_writer(|svm| {
            let (epoch_info, epoch_schedule) = (
                svm.latest_epoch_info.clone(),
                svm.inner
                    .get_sysvar::<solana_epoch_schedule::EpochSchedule>(),
            );
            svm.reset_network(epoch_info, epoch_schedule).unwrap();
        });
        assert!(locker.with_svm_reader(|svm| svm.scenario_scripts.is_empty()));
        confirm(&locker, 2).await;
        assert_eq!(lamports(&locker, &counter), 0);
    }

    /// A plugin following an account a script writes sees each write, as it sees a scheduled
    /// override's.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_scripts_write_reaches_geyser() {
        let (svm, _events_rx, geyser_rx) = SurfnetSvm::default();
        let locker = SurfnetSvmLocker::new(svm);
        let written = Pubkey::new_unique();
        let base = locker.get_latest_absolute_slot() + 1;
        locker
            .register_scenario(
                scenario_of(vec![named(
                    "writer",
                    format!(
                        r#"function on_slot(ctx)
                             -- The third slot writes what the second did: no change, no update.
                             ctx.set_account("{written}", {{ lamports = math.min(ctx.elapsed, 2) }})
                           end"#
                    ),
                )]),
                None,
            )
            .unwrap();
        // The default base is the next slot; activeFrom defaults to base + 1.
        confirm(&locker, 1).await;
        confirm(&locker, 3).await;

        let updates: Vec<(Slot, u64)> = geyser_rx
            .try_iter()
            .filter_map(|event| match event {
                GeyserEvent::UpdateAccount(update) if update.pubkey == written => {
                    Some((update.slot, update.account.lamports))
                }
                _ => None,
            })
            .collect();
        assert_eq!(updates, vec![(base + 1, 1), (base + 2, 2)]);
        assert_eq!(lamports(&locker, &written), 2);
    }

    /// The same scenario on two fresh surfnets, driven by the same writes, ends in the same
    /// state and says the same things: seeded draws, sorted iteration, no clock but the slot.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_session_replays_the_same() {
        let watched = Pubkey::new_unique();
        let out: Vec<Pubkey> = (0..4).map(|_| Pubkey::new_unique()).collect();
        let targets = out
            .iter()
            .map(|pubkey| format!("\"{pubkey}\""))
            .collect::<Vec<_>>()
            .join(", ");
        let source = format!(
            r#"
            book = {{}}
            function on_slot(ctx)
              local a = ctx.account("{watched}")
              local seen = a and a.lamports or 0
              -- A walk with seeded noise, pushed by what the chain shows.
              for i, target in ipairs({{ {targets} }}) do
                local level = (book[target] or 1000000) + math.floor((ctx.random() - 0.5) * 1000) + seen
                book[target] = level
              end
              local line = {{}}
              for target, level in pairs(book) do
                ctx.set_account(target, {{ lamports = level }})
                line[#line + 1] = level
              end
              ctx.log(table.concat(line, " "))
            end
            "#
        );
        let session = |seed: u64| {
            let source = source.clone();
            let out = out.clone();
            async move {
                let (locker, events_rx) = surfnet();
                let mut script = named("walk", source);
                script.seed = Some(seed);
                locker
                    .register_scenario(scenario_of(vec![script]), None)
                    .unwrap();
                confirm(&locker, 1).await;
                for step in 0..40u64 {
                    if step % 7 == 3 {
                        set_lamports(&locker, &watched, step);
                    }
                    confirm(&locker, 1).await;
                }
                let state: Vec<u64> = out.iter().map(|pubkey| lamports(&locker, pubkey)).collect();
                let (lines, warnings) = reported(&events_rx);
                assert!(warnings.is_empty(), "{warnings:?}");
                // The slot differs between surfnets only if they start apart; these do not.
                (state, lines)
            }
        };
        let first = session(11).await;
        assert_eq!(first.1.len(), 40);
        assert_eq!(session(11).await, first);
        assert_eq!(session(11).await, first);
        assert_ne!(session(12).await.0, first.0);
    }
}
