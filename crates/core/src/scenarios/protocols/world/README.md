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
- the market's outcome written at its end;
- payout and close, which only the operator can sign.

Surfpool can do part of this today (Pyth templates, raw-layout templates,
Lua scenario scripts, `surfnet_timeTravel`, offline snapshots, and the
Forecast and BisonFi templates on this branch). It can't write the world.xyz
accounts, can't sign as the operator, and fails quietly when an override
misses.

## How world.xyz works

No official documentation, IDL or SDK exists. Layouts come from Chainstack's
reverse engineering, Apache-2.0,
[`chainstacklabs/world-xyz-research` at `614a089`](https://github.com/chainstacklabs/world-xyz-research/blob/614a08977b18283204dcdb162688f0e0217e0f7b/docs/reference.md):

- **`prediCt`** (`prediCtPZCttYMvm2W3PtxmMxLmT1dtN7riU6Cxh6tM`): the issuer.
  `Market` is 320 bytes, discriminator `dbbed53700e3c69a`. Verified offsets:
  operator 8, collateral mint 40, YES mint 72, NO mint 104, vault 136; start
  and end times in milliseconds near 256 (from `initialize_market` data); the
  resolved flag and outcome sit in the tail (inferred). `determine_outcome`
  takes a u16, 0 or 10,000, and four accounts, the operator signing.
- **BisonFI** (`2DNbzPochEcyCcWMbL4d9S3u9QqQEj5bbe6cSZFvKsbh`): one of the
  makers, the program the Forecast fixture trades. Its prediction pool is a
  2048-byte account with magic `PREDMKT\0`: market 48, YES mint 80, NO mint
  112, pool token accounts 144/176/208, YES and NO inventory 248/256, slots
  264/296, a 327-byte ladder (unmapped).
- **CASH** (`CASHx9KJUStyftLFWGvEVf59SGeG9sh5FfcnZMVPCASH`, 6 decimals) is the
  collateral; outcome mints are Token-2022 with a permanent delegate.

## Sketch

### 1. Templates: `protocols/world/`

Raw-layout templates with explicit checks, as Forecast's are. Each refuses an
account that fails its checks.

| Template | Account and checks | Properties |
| --- | --- | --- |
| `world-market-window` | `Market`: owner `prediCt`, 320 bytes, discriminator | `start_ms`, `end_ms` (offsets fixed by the fixture) |
| `world-market-operator` | same | `operator` (offset 8) |
| `world-market-outcome` | same | `resolved`, `outcome` (u16, 0 or 10,000), tail offsets fixed by the fixture |
| `bisonfi-prediction-quote` | BisonFI pool: owner BisonFI, 2048 bytes, magic `PREDMKT\0`, market at 48 matching the override's market | `fair_value`, `spread`, `depth`, in the ladder's encoding once decoded |
| `bisonfi-prediction-keepalive` | same | republication slot and time following the clock, as the BisonFi spot keep-alive does |

Every offset marked *inferred* above is fixed by a test on the pinned
binaries before its template ships: run the instruction, diff the account,
assert the field. A template whose offsets aren't proven doesn't ship.

### 2. Cheatcodes

- **`surfnet_impersonate(pubkey)` / `surfnet_stopImpersonating(pubkey)`.**
  Transactions whose fee payer and signers are impersonated keys skip
  signature verification for those keys only. The grader signs operator
  steps (`initialize_market`, `redeem_outcome_for_user`, `close_market`, and
  `determine_outcome` if the scenario doesn't write the outcome) without the
  operator's key. Covered by `--lock-cheatcodes` and `lock(CheatcodeFilter)`
  like every cheatcode, so a bot can't use it once the grader locks.
  Global `--skip-signature-verification` is not a substitute: it would let a
  bot's forged transactions through too.
- **`surfnet_registerTemplate(template)`.** Registers a raw-layout template
  at runtime (today raw layouts are compiled in, see *Programs with no IDL* in
  [the scenarios guide](../../README.md)). Lets a caller iterate on an unmapped layout without rebuilding
  Surfpool; the compiled-in templates stay the reviewed ones.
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

### 3. A worked scenario: `examples/world-btc-15m.json`

One script, seeded, run every slot, for a market whose window the grader
created:

1. Move the Pyth BTC feed along a seeded random walk (`pyth-price-feed-v2`
   override per slot).
2. Compute YES's fair value from price, strike, time left and volatility;
   add seeded noise; read the pool's inventory, and shift the quote against
   the side just taken by the drawn reaction, decaying at the drawn
   half-life; publish with `bisonfi-prediction-quote`.
3. At `end_ms`, withdraw the quote and write `world-market-outcome` from the
   final price against the strike.

It uses only what `ctx` already offers (`account`, `override`, `random`), so
no Lua API change is needed. Its parameters are the scenario's draws.

### 4. Fixture and tests

- An offline snapshot with the `prediCt`, BisonFI and DFlow binaries, a
  synthetic CASH mint and synthetic operator, maker and trader keys. No
  production identity is written.
- Lifecycle test: create a market (impersonated operator), quote, buy and sell
  YES and NO through BisonFI, write the outcome, pay and close; both outcomes;
  collateral conserved; two runs agree byte for byte.
- Template tests: every check refuses a wrong owner, length or magic; every
  inferred offset proven by diffing a real instruction's effect.
- Cheatcode tests: impersonation refused after lock; `produceSlots` applies
  scheduled overrides in every slot; a strict scenario reports a failed
  override.

## What stays out

- JanusFI and Tri3NG templates: their layouts are unmapped.
- Replaying historical third-party fills: they are off-chain quotes.
- Forking at a historical slot: snapshots cover it.
- Sports markets: the outcome template is generic, a sports scenario writes
  its outcome from its own script.

## Open questions

1. Does `determine_outcome` check its signer against `Market.operator` or a
   key built into `prediCt`? If the former, `world-market-operator` alone
   lets a fixture use a synthetic operator, and impersonation is only needed
   for keys we can't override.
2. The ladder's encoding in the BisonFI prediction pool, needed before
   `bisonfi-prediction-quote` can ship.
3. The twelfth account of `split` since the 2026-11-26 upgrade, and how a
   maker is allowed to `split`.
4. Should this branch land on `main` together with
   `feat/humidifi-schema-9-replay`, which it builds on and which mtx pins?
