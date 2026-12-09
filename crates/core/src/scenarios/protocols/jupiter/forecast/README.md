# Jupiter Forecast scenarios

Forecast issues paired YES and NO tokens backed by collateral. This integration
controls the issuer's round state. It does not control a Jupiter Swap route or
the price and depth of a venue trading the outcome tokens.

Like BisonFi's integration, these templates use explicit raw-layout offsets,
descriptions and an explicit account address. There is no reconstructed IDL.
Unlike BisonFi quote publication, round times must not refresh every slot:
moving the deadline would change the contract being simulated.

## Supported account

Program: `2sVcg2dBSUzXkmdZ8M5cp1LbnzDrWJmr6hktkHwB8nY3`.
This layout was checked against the real issuer on 2026-12-04:

| Check | Required value |
| --- | --- |
| Owner | The issuer program above |
| Data length | 676 bytes |
| Discriminator, bytes 0..8 | `dbbed53700e3c69a` |
| Account version, byte 8 | `1` |
| Chainlink round metadata, bytes 17..22 | `0100010001` |

Check all five before selecting an account. As with other raw-layout templates,
the engine bounds-checks writes; account identity and semantic validation are
the caller's responsibility. Pyth and other metadata variants are unsupported.
Revalidate offsets and the binary fixture when the issuer upgrades.

## Controls

| Template | Properties and byte offsets | Purpose |
| --- | --- | --- |
| `jupiter-forecast-round-window` | `opening_timestamp`: 54, `closing_timestamp`: 62, `expiry_timestamp`: 584, all i64 | Move the required observation times and stored expiry together |
| `jupiter-forecast-opening-price` | `opening_price`: 70, i128 | Shock a populated opening observation before real closing-report resolution |

Timestamps are Unix seconds, independent of the scenario's relative slot. For
a coherent round, set opening < closing and expiry = closing, before the first
observation. Moving the window does not change the timestamps in signed reports.
Use authentic reports matching the new window, or expect verification to fail.
The expiry field alone is not a proven minting deadline: changing it to the past
did not make `CreatePair` fail in the fixture. Resolution does close pair minting.

Apply the opening-price override only after a successful
`UpdateMarketWithChainlink`, before resolution. The value is a positive decimal
string in the feed's native units. The fixture's feed uses 18 decimals. Its
timestamp, digest and populated flags remain intact, but the altered cache is
synthetic state and must not be presented as an authentic oracle observation.
`ResolveMarketWithChainlink` still verifies the signed closing report.

No template writes a winner, resolution flag, collateral balance, mint supply,
authority or verifier configuration. To model executable outcome-token prices
or liquidity, identify the actual routed venue and use its controls separately.

## Register an override

Replace `MARKET_ADDRESS` with a locally loaded market that passes the checks
above. After its opening report, send this as the sole parameter to
`surfnet_registerScenario`:

```json
{
  "id": "forecast-opening-shock",
  "name": "Forecast opening shock",
  "description": "Synthetic cached opening observation",
  "tags": ["prediction-market"],
  "overrides": [{
    "id": "opening-price",
    "templateId": "jupiter-forecast-opening-price",
    "scenarioRelativeSlot": 1,
    "enabled": true,
    "fetchBeforeUse": false,
    "account": {"pubkey": "MARKET_ADDRESS"},
    "values": {"opening_price": "1000000000000000000"}
  }]
}
```

The override executes when the clock produces the next slot. Do not fetch an
upstream account over a locally created or modified market. Scripts on the
parent branch can schedule these same templates with `ctx.override`; they do
not need to implement account-byte writes themselves.

## Offline validation

```sh
cargo test -p surfpool-core --lib scenarios::
cargo build -p surfpool-cli --bin surfpool
uv run crates/core/src/scenarios/protocols/jupiter/forecast/tests/replay.py \
  --surfpool "$PWD/target/debug/surfpool" --output /tmp/forecast-results.json
```

The replay runs two controls and two shocked rounds on separate offline servers
built from this branch. Each variant must produce identical receipts and token
balances. It registers the actual templates over RPC and checks the whole market
account after each write, including all bytes that must remain unchanged.

The control resolves NO; lowering the cached opening price resolves YES using
the same authentic closing report. Each round starts with 100 USDC, deposits
10 to mint 10 YES and 10 NO, then redeems the winning side back to 100 USDC.
It rejects a report outside a shifted window, corrupted signed reports,
early redemption, losing-side redemption, duplicate redemption and pair minting
after resolution. SOL transaction fees are outside the collateral assertion.

`tests/fixture.snapshot.json.gz` contains public protocol programs and accounts,
with a synthetic issuer administrator. `tests/fixture.json` records the source
transaction signatures, slots, timestamps and account-data SHA-256 hashes.
Signed report bytes are unchanged. The test derives a fresh synthetic market
and owns only deterministic test keys. The compressed snapshot is bounded to
8 MiB after decompression, and every loaded account hash is checked before use.
`tests/opening-market.bin` is the synthetic market after its real opening update.

The dedicated Forecast workflow also runs on stacked PRs. The existing Rust
workflow only targets PRs against `main`.

Two additional offline lifecycles use the actual prediction venue
`2DNbzPochEcyCcWMbL4d9S3u9QqQEj5bbe6cSZFvKsbh`, discovered from a successful
public Forecast swap. Its public binaries and treasury account are in
`tests/venue.snapshot.json.gz`; hashes and the source signature are in
`tests/venue.fixture.json`. The local treasury administrator and all traders
are synthetic. The issuer fixture is shared, not copied.

The test creates a real venue market and Token-2022 accounts, then supplies
explicit synthetic liquidity at a 50-cent price with zero spread. It buys YES,
sells half, buys NO, verifies the authentic closing report, redeems the winning
NO position and settles the venue. The trader ends at 102.5 USDC and the treasury
at 997.5 USDC. All 1,100 initial USDC remain accounted for after every trade.
Minimum-output, stale-quote and empty-liquidity attempts must reject with their
expected errors, preserving trader balances. Both fresh runs must agree.

This proves local venue trading and issuer settlement with controlled inputs.
It does not prove live liquidity, Jupiter API routing, the venue publisher's
quote-update instruction, automatic holder settlement or benchmark scoring.
The venue quote writes are fixture setup, not bundled scenario templates.
