# HumidiFi schema-9 and legacy schema-8 replay accounts

Captured from a single confirmed `getMultipleAccounts` response at bank
`478011266`, 2026-12-05. `accounts.json` contains 22 public protocol accounts:
the four fixture markets and their declared mints/vaults, the HumidiFi program
data, and the shared protocol accounts used by the replay. Every account's
SHA-256 is verified before use. No operator wallet or position is included.

The SOL/USDC market uses schema 9. The three other markets use schema 8.
The program data account is `G9S64i58RRWJA28vZiNhnP56Ux4Ef7hfMgHNREnZZSom`;
the replay loads its deployed ELF after the upgradeable-loader metadata. Its
ELF SHA-256 is `433bdfe7e9b6dea7ea4ea263f9dad7735cf75a6af7c05fde5bed0e9e402d3f62`.

`cargo test -p surfpool-core --features integration-tests humidifi` runs offline.
Set `SURFPOOL_TEST_RPC_URL` explicitly to rerun against upstream accounts instead.
To refresh the fixture, fetch the distinct keys already listed in the JSON in
one confirmed account request. Preserve owner, lamports, executable, rent epoch
and base64 data; recompute the data hashes. Update the pinned bank in the fixture
reader and rerun the full behavioral suite. Never change the schema word or
refill vaults to disguise an unsupported or stopped upstream market.

This is venue-behavior evidence, not real-router execution proof. The harness
uses its documented router shim, synthetic user balances and controlled Clock.
The tests deliberately mutate only the scenario fields under investigation.
