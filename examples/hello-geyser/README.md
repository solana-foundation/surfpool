## How to use

After commpiling the `hello-geyser` plugin:
```console
cd examples/hello-geyser
cargo build --release
cd ../..
```

The plugin can be attached using the command:
```console
surfpool start -g examples/hello-geyser/hello-geyser.json
```

## Cheatcodes and Geyser notifications

Account updates reach Geyser plugins when a submitted transaction executes successfully: the plugin gets the transaction and an update for each account it changed.
Most cheatcodes write to the surfnet state directly, without a transaction, so they send no Geyser account updates:

| Method | Geyser notification |
| --- | --- |
| `requestAirdrop` | A synthetic transfer transaction (`notify_transaction_for_bank`). No account update is sent for the recipient. |
| `surfnet_setAccount`, `surfnet_setTokenAccount`, `surfnet_setMint` | None |
| `surfnet_cloneProgramAccount`, `surfnet_setProgramAuthority`, `surfnet_writeProgram` | None |
| `surfnet_resetAccount` | None |
| `surfnet_resetNetwork` | Account updates for `Clock` and `SlotHashes`, plus a slot-status notification. No account updates are sent for removed accounts. |
| Account overrides from `surfnet_registerScenario` | An account update for each account the override changes, in the slot where the override is applied. Unchanged accounts send no update. |

The accounts written by `requestAirdrop`, `surfnet_setAccount`, `surfnet_setTokenAccount` and `surfnet_setMint` are still sent to WebSocket `accountSubscribe` and `programSubscribe` subscribers.

So if you fund an account with a cheatcode and then wait for its account update on a Geyser stream (for example a gRPC plugin), nothing arrives.
To produce account updates on purpose, send a real transaction that changes the account, such as a system transfer from an airdropped payer.
