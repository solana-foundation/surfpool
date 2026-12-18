# world.xyz prediction scenarios (spec)

Status: proposed, not implemented. This file is the specification for the
work; it becomes the protocol's guide as the templates land.

Companion: mtx's
[RFD 0014: world.xyz prediction markets](https://github.com/lgalabru/machine-trading/blob/feat/world-prediction/docs/rfd/0014-world-prediction-markets.md),
which uses these scenarios to replay and benchmark short prediction markets.

## Problem

world.xyz lists binary YES/NO markets on Solana, many of them 15-minute
"BTC up or down" windows. A benchmark needs to play such a market from
creation to payout on the real programs, offline and deterministically:

- a price path for the underlying the market resolves on;
- a market maker whose quote follows that path and reacts to trades;
- fills routed the way mainnet routes them, through DFlow;
- the market's outcome written at its end;
- payout and close, signed by the market's operator.

Surfpool can do part of this today (Pyth templates, raw-layout templates,
Lua scenario scripts, `surfnet_timeTravel`, offline snapshots, and the
Forecast and BisonFi templates on this branch). It can't write the world.xyz
accounts, can't execute DFlow's router, and fails quietly when an override
misses.

## How world.xyz works

No official documentation, IDL or SDK exists. The starting point is
Chainstack's reverse engineering, Apache-2.0,
[`chainstacklabs/world-xyz-research` at `614a089`](https://github.com/chainstacklabs/world-xyz-research/blob/614a08977b18283204dcdb162688f0e0217e0f7b/docs/reference.md).
The layouts below were checked again on mainnet on 2026-12-18, read only:
account state polled every 400 ms around market closes, decoded fills, and
the programs' ELFs. RFD 0014 gives the evidence.

- **`prediCt`** (`prediCtPZCttYMvm2W3PtxmMxLmT1dtN7riU6Cxh6tM`): the issuer.
  `Market` is 320 bytes, discriminator `dbbed53700e3c69a`: operator 8,
  collateral mint 40, YES mint 72, NO mint 104, vault 136, market id 168,
  determination slot 176 (u64, 0 while open), YES redemption value 184 (u16,
  10,000 or 0), outstanding collateral 192 (u64, 0 once determined), feed id
  226, start and end milliseconds 258 and 266 (u64), strike 274 and
  settlement price 283 (`Option<u64>`). The operator signs
  `determine_outcome`, payout and close; the production key is not compiled
  into the program, and each market stores its own.
- **`split`** requires DFlow's event-authority PDA
  (`8xeaWCsJYxRoudEZGJWURdfrtFhLYZz9b4iHJnW5tb3d`) to sign, compared with a
  constant in `prediCt`: only a call chain DFlow starts can mint outcome
  tokens.
- **BisonFI** (`2DNbzPochEcyCcWMbL4d9S3u9QqQEj5bbe6cSZFvKsbh`): one of the
  makers, the program the Forecast fixture trades. Its prediction pool is a
  2048-byte account with magic `PREDMKT\0`: market 48, YES mint 80, NO mint
  112, pool token accounts 144/176/208, treasury 16, YES and NO inventory
  248/256. The maker publishes each pool's quote every slot: YES price as
  u128 × 2^88 at 272, publication slot 264, previous slot 296, nanoseconds
  976, and four side offsets at 984–1016 (units of 1/25,600,000). A fill
  (tag 14, called by DFlow) prices linearly off it: buy YES at P + o₀, buy NO
  at (1 − P) + o₁, sell YES at P − o₂, sell NO at (1 − P) − o₃. A stale
  publication slot fails the fill (custom error 36), and the fill also checks
  DFlow's event authority.
- **DFlow** (`DF1ow4tspfHX9JwWJsAb9epbkA8hmpSEAtxXy1V27QBH`) co-signs every
  fill: all 86 sampled routed transactions carry a signature from
  `LanderCPY8SMqLtqft8QHJSWe1efUTo8BSsqyGM6jXA`, a key compiled into the
  router. A scenario can't produce a fill without signing as that key.
- **CASH** (`CASHx9KJUStyftLFWGvEVf59SGeG9sh5FfcnZMVPCASH`, 6 decimals) is the
  collateral; outcome mints are Token-2022 with a permanent delegate.

## Sketch

### 1. Templates: `protocols/world/`

Raw-layout templates with explicit checks, as Forecast's are. Each refuses an
account that fails its checks.

| Template | Account and checks | Properties |
| --- | --- | --- |
| `world-market-window` | `Market`: owner `prediCt`, 320 bytes, discriminator | `start_ms` (258), `end_ms` (266), `strike` (274) |
| `world-market-operator` | same | `operator` (8) |
| `world-market-outcome` | same | `determined_slot` (176), `yes_value` (184, 10,000 or 0), `outstanding_collateral` (192), `settlement_price` (283) |
| `bisonfi-prediction-quote` | BisonFI pool: owner BisonFI, 2048 bytes, magic `PREDMKT\0`, market at 48 matching the override's market | `yes_price` (272, price × 2^88 as a decimal string), `offsets` (984–1016, four u64) |
| `bisonfi-prediction-keepalive` | same | publication slot (264), previous slot (296) and nanoseconds (976) following the clock every slot, as the BisonFi spot keep-alive does |

Each template ships with a test on the pinned binaries that runs the real
instruction and diffs the account, so an upgrade that moves a field fails CI.

### 2. Runtime support

- **Execute DFlow's router.** Surfpool 1.10.0 refuses DFlow's program
  (`DF1ow4tspfHX9JwWJsAb9epbkA8hmpSEAtxXy1V27QBH`) with "unsupported BPF
  instruction". Fills can only happen through it, so the SVM version Surfpool
  embeds must run the sBPF features that program uses. First step: find
  which instruction, and which agave/sbpf release supports it.
- **v1 transactions in simulation and sending.** A routed swap exceeds 1,232
  bytes. SIMD-0385 is active on mainnet; Surfpool's simulate and send paths
  must accept v1 transactions up to 4,096 bytes.
- **`surfnet_registerTemplate(template)`.** Registers a raw-layout template
  at runtime (today raw layouts are compiled in, see *Programs with no IDL* in
  [the scenarios guide](../../README.md)). Lets a caller iterate on a layout
  without rebuilding Surfpool; the compiled-in templates stay the reviewed
  ones.
- **`surfnet_produceSlots(n)`.** Produces `n` slots in `Manual` mode, applying
  every scheduled override and running every script in each, bounded (at most
  10,000 per call). Today only the TUI steps a slot, and `timeTravel` skips
  the overrides in the slots it jumps.
- **Strict overrides.** A scenario field `strict: true` makes a failed
  override an error the caller sees: `surfnet_getScenarioStatus(id)` returns
  applied, skipped and failed overrides with their errors, bounded. Today a
  failure only logs a warning, so a benchmark has to read back every write.
- **`surfnet_listScenarios` / `surfnet_unregisterScenario(id)`.** Scenario
  management short of `resetNetwork`.
- **`surfnet_impersonate(pubkey)` / `surfnet_stopImpersonating(pubkey)`.**
  A transaction may omit, or carry a placeholder for, the signature of an
  impersonated key: that key's signature check is skipped and every other
  signature is verified as usual. The grader co-signs fills as DFlow's
  compiled-in key this way (and as the operator, if the fixture test shows
  `prediCt` checks a key it can't override). Locked with the other cheatcodes
  before a bot connects. Global `--skip-signature-verification` is no
  substitute: it would let a bot's forged transactions through too. Bounded:
  at most 16 impersonated keys.

### 3. A worked scenario: `examples/world-btc-15m.json`

One script, seeded, run every slot, for a market whose window and operator
the grader wrote:

1. Move the Pyth BTC feed along a seeded random walk (`pyth-price-feed-v2`
   override per slot).
2. Compute YES's fair value from price, strike, time left and volatility;
   add seeded noise; read the pool's inventory, and shift the price against
   the side just taken by the drawn reaction, decaying at the drawn
   half-life; publish with `bisonfi-prediction-quote`, the drawn spread as
   the four offsets.
3. At `end_ms`, stop publishing (fills then fail as stale) and write
   `world-market-outcome` from the final price against the strike.

It uses only what `ctx` already offers (`account`, `override`, `random`), so
no Lua API change is needed. Its parameters are the scenario's draws.

### 4. Fixture and tests

- An offline snapshot with the `prediCt`, BisonFI and DFlow binaries, a
  synthetic CASH mint and synthetic operator, maker and trader keys. No
  production identity is written.
- Lifecycle test: create a market signed by the synthetic operator, quote,
  buy and sell YES and NO through DFlow to BisonFI (co-signed by
  impersonation), write the outcome, pay,
  burn the losing side and close; both outcomes; collateral conserved; two
  runs agree byte for byte.
- Template tests: every check refuses a wrong owner, length or magic; every
  offset proven by diffing a real instruction's effect.
- Fill pricing: fills at drawn prices and offsets match the linear rule to
  the integer; a stale publication slot refuses the fill.
- Runtime tests: a DFlow routed swap executes; an impersonated key's missing
  signature is accepted and any other missing signature refused, and
  impersonation is refused after the lock; a v1 transaction over 1,232
  bytes simulates and lands; `produceSlots` applies scheduled overrides in
  every slot; a strict scenario reports a failed override.

## What stays out

- JanusFI and Tri3NG templates: their layouts are unmapped.
- Replaying historical third-party fills: the quote round trip is off-chain.
- Grouped markets (a shared Group vault): none of the short crypto markets
  uses one.
- Forking at a historical slot: snapshots cover it.
- Sports markets: the outcome template is generic, a sports scenario writes
  its outcome from its own script.

## Open questions

1. Does `prediCt` check its operator against the market's field at 8? Almost
   certainly (the production key isn't compiled in); the lifecycle test
   settles it, and decides whether impersonation is needed at all.
2. Which sBPF instruction in DFlow's router does Surfpool 1.10.0 refuse, and
   which agave release supports it?
3. Should this branch land on `main` together with
   `feat/humidifi-schema-9-replay`, which it builds on and which mtx pins?
