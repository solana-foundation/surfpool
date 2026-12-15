# Surfpool Scenarios
This module contains pre-defined scenarios that can be executed within the Surfpool environment. 
These scenarios allow you to create a time-sequence of account states.
As the scenario is executed, each step, which is associated with a subsequent slot in the surfnet, will override the surfnet accounts db with the account states defined in that step.
This powerful tool allows for testing and simulation of various account states over time, enabling developers to observe how different scenarios will impact their protocol.


## Scenario Components
There are a few components that allow a scenario to function.

### Program IDL
For Surfpool to understand how to serialize and deserialize account data, it needs to have access to the program's IDL. 
Protocols that are natively supported by Surfpool will have their IDLs included by default.

**Currently supported protocols:**
- **Pyth v2** - Price oracle with 4 price feed templates (SOL/USD, BTC/USD, ETH/BTC, ETH/USD)
- **Chainlink** - Data feeds of the Store program, with a template for a feed's latest round. See [protocols/chainlink/README.md](./protocols/chainlink/README.md)
- **Jupiter v6** - DEX aggregator with TokenLedger manipulation template
- **Jupiter Forecast** - Chainlink round-window and cached opening-price overrides for the prediction issuer. See [protocols/jupiter/forecast/README.md](./protocols/jupiter/forecast/README.md) for layout constraints and the offline lifecycle replay.
- **Kamino** – Lending (v1.27.0), Scope oracle, Farms, Swap/LIMO, Earn vaults and Liquidity, across six programs. See [protocols/kamino/README.md](./protocols/kamino/README.md)
- **BisonFi v3** – Proprietary market maker with price, depth and spread templates; its quote and market tick are kept alive. See [protocols/bisonfi/README.md](./protocols/bisonfi/README.md)
- **Pump v1** - Bonding curve launchpad with curve reserve and global config override templates
- **Phoenix Eternal** - Perpetuals venue with trader collateral, mark price, maintenance margin, market fee, withdraw limit, trader capability, stop-loss trigger and delegated permission templates. See [protocols/phoenix-eternal/README.md](./protocols/phoenix-eternal/README.md)
- **PumpSwap v1** - Constant-product AMM with pool state and global config override templates, including canonical pool derivation for migrated pump.fun coins
- **GoonFi V2** - Proprietary market maker (no published IDL), with price, reference-band, size-impact and vault-inventory templates; its oracle is kept alive and callers choose the market, oracle or vault account. See [protocols/goonfi/v2/README.md](./protocols/goonfi/v2/README.md)
- **HumidiFi v9, with v8 compatibility** - Proprietary market maker (no published IDL), with price, spread and vault-inventory templates; its quote is kept alive. Callers choose the market or vault account. See [protocols/humidifi/v9/README.md](./protocols/humidifi/v9/README.md)
- **OpenBook v2** - Central limit order book with a market fee, expiry and deposit template and an open orders position template; callers choose the market or open orders account. See [protocols/openbook/v2/README.md](./protocols/openbook/v2/README.md)
 - **SolFi v2** – Proprietary market maker (no published IDL, not Anchor), with price, size-impact,
   swap-pressure and vault-inventory templates; its oracle is kept alive. See
   [protocols/solfi/v2/README.md](./protocols/solfi/v2/README.md)
- **Whirlpool v1** - Orca's concentrated-liquidity AMM, addressed by pool, with the shared fee config override template. See [protocols/whirlpool/README.md](./protocols/whirlpool/README.md)
- **Meteora DLMM / DAMM v2** - Dynamic liquidity market maker and constant-product pools, with by-address pool templates covering price, status, and fees. See [protocols/meteora/README.md](./protocols/meteora/README.md)
- **Raydium AMM v4 / CLMM / CPMM** - Classic constant-product pools, concentrated-liquidity pools and CP-Swap pools, with pool state, fees, and swap stats override templates. See [protocols/raydium/README.md](./protocols/raydium/README.md)

For custom protocols, an IDL can be registered at runtime using the [`surfnet_registerIdl`](https://docs.surfpool.run/rpc/cheatcodes#surfnet-registeridl) RPC cheatcode.

### Scenario Registration
Scenarios can be registered at runtime using the [`surfnet_registerScenario`](https://docs.surfpool.run/rpc/cheatcodes#surfnet-registerscenario) RPC cheatcode. 
This cheatcode takes in a scenario definition in JSON format, which includes the scenario name, description, and a list of overrides to apply to accounts.
Each override contains a map of the field in the account to override (as indexed in the IDL), and the value to apply for that key.

Field keys use dot notation. Segments address struct fields by name and array elements by
zero-based index, so `liquidity.total_available_amount`, `deposits.0.deposited_amount` and
`config.borrow_rate_curve.points.3.borrow_rate_bps` are all valid. Supplying a composite value (a
whole struct or array) also works, but it must be **complete** - every field of every element,
padding included - because the account is re-encoded with Borsh. An out-of-range index or a
non-numeric segment on an array is a hard error, never a silent write elsewhere.

An override is applied once, when the surfnet produces its slot; nothing is applied during the
registration call. Its resulting account state remains in later slots until a transaction or another
override writes that account again. The exception is [keep-alive](#keep-alive), which rewrites the
fields a protocol's own off-chain actor would every slot.
`surfnet_timeTravel` produces only the next slot before it jumps, so overrides scheduled in the slots
it skips are never applied; step one slot at a time to play a scenario under a paused clock.

### Scripts: scenarios that react

An override is fixed when its scenario is registered. A scenario can also carry `scripts`: Lua
5.4 source whose `on_slot(ctx)` function runs once per slot, after the slot's block is confirmed
and before the slot's overrides are applied. A script reads the chain as the block left it and
queues overrides or account writes, so a scenario can answer what transactions did: a price that
moves with a taker's flow, depth that comes back at its own pace.

```json
{
  "id": "impact", "name": "Taker impact", "description": "", "overrides": [], "tags": [],
  "scripts": [{
    "id": "impact",
    "name": "impact",
    "source": "function on_slot(ctx) ... end",
    "activeFrom": 1,
    "activeUntil": 400
  }]
}
```

```lua
local TRADER, SYMBOL, TICKS_PER_LOT = "<trader account>", "SOL", 0.036
base, seen, impact = nil, 0, 0          -- globals persist between slots

function on_slot(ctx)
  base = base or ctx.phoenix.bbo(SYMBOL).index_ticks
  local position = ctx.phoenix.position(TRADER, SYMBOL)
  local flow = position - seen
  seen = position
  if flow == 0 then return end
  impact = impact + TICKS_PER_LOT * flow
  ctx.override {
    template = "phoenix-market-move",
    values = { symbol = SYMBOL, target_ticks = tostring(math.floor(base + impact + 0.5)) },
  }
  ctx.override { template = "phoenix-market-uncross", values = { symbol = SYMBOL } }
end
```

- **Interval.** `activeFrom` (default 1), `activeUntil` (default: never) and `every` (default 1)
  are slots counted from the scenario's base slot, as `scenarioRelativeSlot` is. Past its
  interval a script is removed. Register with the clock paused, or give the base `slot`, when the
  first slot matters: a slot that passes between reading the base and registering is one the
  script was not there for.
- **`ctx`.** `slot`, `elapsed`, `account(pubkey)`, `override{ template, values, account?, label?,
  fetch? }`, `set_account(pubkey, { lamports?, data?, owner? })`, `random()`, `log(message)`, and
  `phoenix.markets()`, `phoenix.bbo(symbol)`, `phoenix.position(trader, symbol)`,
  `phoenix.quote(symbol, side, lots, trader)`. The table in `script.rs` describes each.
- **Order.** Scripts due at a slot run in the order they were registered. An account write lands
  when its script returns; queued overrides apply after the slot's scheduled ones.
- **Writes.** A second `set_account` on an account in one call patches the first: `lamports`,
  then `data`, writes both. A script's write reaches account subscribers and Geyser plugins as a
  scheduled override's does.
- **Limits.** No `os`, `io`, `require` or `load`; `ctx.random()` is seeded; `pairs` visits keys in
  sorted order, so a session replays the same. A call past its instruction limit (10 million by
  default), past 256 Phoenix reads (each `markets`, `bbo`, `position` or `quote` call is one), or
  a VM past 64 MiB is stopped and applies nothing, even when the script catches the error; 20
  failed calls in a row disable the script. A call queues at most 1,024 writes and overrides, and 64 MiB of logs, account data
  and override values: one more is refused, an error the script can catch.
- **All or nothing.** A scenario is refused whole: when a script does not load or an override's
  slot overflows, nothing of it is registered, and scripts already running under the same ids
  go on with their state.
- **Not kept.** Scripts are not part of a snapshot, a network reset drops them, and a copy of a
  surfnet (a profiling sandbox) runs none.

### On-chain integration tests

Byte-level Kamino, BisonFi and OpenBook v2 coverage lives in `crates/core/src/tests/kamino/`,
`crates/core/src/tests/bisonfi/` and `crates/core/src/tests/openbook/`. These tests fetch real
accounts from mainnet, so they need a network connection and are compiled only behind a feature:

```
cargo test -p surfpool-core --features integration-tests kamino
cargo test -p surfpool-core --features integration-tests bisonfi
cargo test -p surfpool-core --features integration-tests openbook
```

Set `SURFPOOL_TEST_RPC_URL` to use a private endpoint instead of the public one. The default test
run needs no network.

### Programs with no IDL

Programs that publish no usable IDL can describe their account bytes directly in an override
collection:

```yaml
raw_layout: true

templates:
  - id: example-market-price
    properties:
      - path: price
        offset: 32
        encoding: u128
```

Raw-layout overrides use the same scenario API as IDL-backed templates. Values are encoded as
little-endian integers and can be written once or repeatedly at a fixed stride. Every write is
bounds-checked against the account data available at runtime, while the selected account is the
caller's responsibility. This permits compatible accounts with additional trailing data and layouts
that remain valid across program upgrades. Large integers that exceed `u64` should be supplied as
decimal strings so JSON parsing cannot lose precision.

Each collection uses exactly one write model: an IDL-backed collection cannot set
`raw_layout: true`, and an IDL-less collection must set it. Raw-layout collections are currently
compiled into Surfpool's built-in template registry; there is no runtime raw-layout registration
endpoint.

Versioned raw accounts can declare a `raw_layout_guard` with `size`, `tag_offset`,
`tag`, `version_offset` and `versions`. The engine checks this identity before
and after materialization, including empty overrides and keep-alive. Unknown
schemas refuse rather than receiving writes at familiar-looking offsets. The
guard checks bytes, not account ownership; callers must still choose an account
owned by the documented program. HumidiFi's schema-9 directory shows the format.

### Keep-alive

Some accounts are rewritten every slot by the protocol's own off-chain actor, such as a market maker
republishing its quote. Nobody runs those actors against a surfnet, so a template can import
keep-alive templates: ordinary override templates in a separate file of the protocol, loaded with
`TemplateRegistry::load_keep_alive` and never offered in Studio or MCP. A template imports them in its
`keep_alive` list, or a whole file at its top level; a template's own list replaces the file's, and
`keep_alive: []` turns it off.

```yaml
templates:
  - id: example-vault-balance
    properties:
      - path: balance
        offset: 64
        encoding: u64
      - path: oracle
        type: input
        value_type: pubkey
        description: The oracle of the vault's market
    keep_alive:
      - template: example-oracle-fresh
        address: { type: input, value: oracle }
        values: { publication_slot: $slot, publication_time: $unix_ms }
```

| `address` | Writes |
|---|---|
| `{ type: override }` | the account the importing override writes |
| `{ type: input, value: oracle }` | the pubkey given in that `input` property (`value_type: pubkey`, never written) |
| `{ type: pubkey, value: <address> }` | a fixed account |
| `{ type: pda, program_id, seeds }` | a derived account; seeds resolve against the override's values |

`$slot`, `$slot±N` and `$unix_s`/`ms`/`us`/`ns` in `values` are filled from the slot and its Clock
time; other values are written as given.

Keep-alive starts in the slot the importing override plays and rewrites its fields every slot, after
that slot's overrides, until the network is reset. An override of one of those fields therefore
never takes effect. An account not yet in the surfnet is fetched from the remote first, unless it,
or its owner with its owned accounts, is marked offline. Keep-alive is kept in memory only: after a restart on a persistent database it stops
until an importing override plays again.

An override can turn keep-alive off for the account it writes with `"keepAlive": []`, as `keep_alive: []`
does for a template. From that override's slot on, nothing rewrites the account, including keep-alive
that earlier overrides started, so its fields age as the clock moves on, for example to test a stale
price. The override must write a value for this to take effect. Without the field, the template's
keep-alive applies as usual. To keep fresh an account a transaction reads but no scenario names, give
it an override of its own.

### Override Templates
Directly using the `surfnet_registerScenario` endpoint requires building out a map of account keys that are specific to the schema of the account that is being written to.
This is a cumbersome process in most cases.
Override templates that are registered in the Surfpool repo will automatically be available in Surfpool Studio's drag-and-drop UI for creating scenarios.
This UI will automatically create the `surfnet_registerScenario` payload for you, eliminating the complexity from the process.

A collection tagged `clock-sensitive` holds accounts with a time or slot the program checks against the Clock, such as a
Pyth price's `publish_time` or the oracle staleness window of Phoenix markets. Playing such a scenario with the clock paused
leaves fetched accounts ahead of the surfnet's time, and the program can refuse transactions; Studio warns before pausing for
them. The tag applies to every template in the collection, including ones without a time check.

## Creating Native Scenario Support for a Protocol
Having a protocol being natively supported by Surfpool Scenarios will allow users to easily create scenarios to override account states for that protocol.
All accounts in a surfnet's account db that are owned by the protocol will include automatic IDL-parsing, and the protocol's account overrides will be available in Surfpool Studio's drag-and-drop UI.

The following steps can be followed to natively support a protocol:
 1. Create a folder for the protocol in the `crates/core/src/scenarios/protocols` folder. For example, `crates/core/src/scenarios/protocols/pyth/v2`.
 2. Add a file called `idl.json` containing the protocol's anchor IDL to the folder. For example, see [Pyth's IDL](./protocols/pyth/v2/idl.json) or [Jupiter's IDL](./protocols/jupiter/v6/idl.json)
 3. Add a file called `overrides.yaml` to the folder. For example, see [Pyth's Override File](./protocols/pyth/v2/overrides.yaml) or [Jupiter's Override File](./protocols/jupiter/v6/overrides.yaml).
    1. This file is what will populate Surfpool Studio's UI with the protocol details. The Pyth override file linked above produces the following in the UI:
   ![Pyth Overrides](../../../..//doc/assets/pyth-overrides.png)
 4. Update the [registry.rs](./registry.rs) file. A small amount of code has to be written to wire together the template registry, the `overrides.yaml`, and the `idl.json`. See the `load_pyth_overrides` and `load_jupiter_overrides` functions for examples.
 5. If the protocol's own off-chain actor rewrites accounts every slot, add a keep-alive file with the templates it writes, load it with `load_keep_alive`, and import them from the override templates. See [Keep-alive](#keep-alive).

If any part of these instructions are beyond your skill level or availability, but you'd like to see a specific protocol supported, feel free to [Open an Issue to Support a new Protocol](https://github.com/solana-foundation/surfpool/issues/new?template=native-scenario-support-for-protocol.md)!
Opening an issue to signal interest is a big help.
If you're able to find an IDL for the protocol, even better!
