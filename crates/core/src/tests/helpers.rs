#![allow(dead_code)]
use std::{collections::HashMap, net::TcpListener};

use crossbeam_channel::{Receiver, Sender};
use solana_account::Account;
use solana_clock::Clock;
use solana_epoch_info::EpochInfo;
use solana_hash::Hash;
use solana_keypair::Keypair;
use solana_message::{Message, VersionedMessage};
use solana_pubkey::Pubkey;
use solana_signer::Signer;
use solana_system_interface::instruction::transfer;
use solana_transaction::versioned::VersionedTransaction;
use surfpool_types::{
    AccountAddress, CheatcodeConfig, Idl, OverrideInstance, RpcConfig, SimnetCommand, SimnetEvent,
    SvmFeatureConfig,
};

use crate::{
    rpc::RunloopContext,
    surfnet::{
        PluginCommand,
        locker::SurfnetSvmLocker,
        svm::{SurfnetSvm, SurfnetSvmConfig},
    },
};

/// Returns the byte indices whose values differ between two buffers.
pub(super) fn diff_indices(left: &[u8], right: &[u8]) -> Vec<usize> {
    left.iter()
        .zip(right.iter())
        .enumerate()
        .filter(|(_, (left, right))| left != right)
        .map(|(index, _)| index)
        .collect()
}

pub fn get_free_port() -> Result<u16, String> {
    let listener =
        TcpListener::bind("127.0.0.1:0").map_err(|e| format!("Failed to bind to port 0: {}", e))?;
    let port = listener
        .local_addr()
        .map_err(|e| format!("failed to parse address: {}", e))?
        .port();
    drop(listener);
    Ok(port)
}

/// What Agave's `sanitize_transaction` answers for either of [`unsanitary_transactions`].
pub const UNSANITARY_TRANSACTION_ERROR: &str =
    "invalid transaction: Transaction failed to sanitize accounts offsets correctly";

/// Transactions that deserialize but that Agave refuses at sanitization: a signed transfer whose
/// instruction names an account index its message does not carry, and a transfer stripped of
/// its signatures.
pub fn unsanitary_transactions(
    payer: &Keypair,
    recent_blockhash: Hash,
) -> [VersionedTransaction; 2] {
    let mut message = Message::new_with_blockhash(
        &[transfer(&payer.pubkey(), &Pubkey::new_unique(), 1)],
        Some(&payer.pubkey()),
        &recent_blockhash,
    );
    let unsigned = VersionedTransaction {
        signatures: vec![],
        message: VersionedMessage::Legacy(message.clone()),
    };
    message.instructions[0].accounts[1] = 42;
    let unknown_account =
        VersionedTransaction::try_new(VersionedMessage::Legacy(message), &[payer]).unwrap();
    [unknown_account, unsigned]
}

/// Minimal JSON-RPC stand-in that answers every request with one canned `result` body, so
/// the remote-fetch branches can be exercised without a network.
pub async fn canned_rpc(result_json: impl Into<String>) -> String {
    let result_json = result_json.into();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind canned rpc");
    let addr = listener.local_addr().expect("local addr");

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let result_json = result_json.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut buf = vec![0u8; 16 * 1024];
                let _ = stream.read(&mut buf).await;
                let body = format!(r#"{{"jsonrpc":"2.0","result":{result_json},"id":1}}"#);
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    format!("http://{addr}")
}

/// Like [`canned_rpc`], but answers each JSON-RPC method with its own `result` from `results`,
/// for flows that call the datasource more than once. A method not in `results` gets `null`.
pub async fn rpc_by_method(results: Vec<(&'static str, serde_json::Value)>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind rpc by method");
    let addr = listener.local_addr().expect("local addr");
    let results = std::sync::Arc::new(results);

    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let results = results.clone();
            tokio::spawn(async move {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                // The method is in the body, which may arrive after the headers.
                let mut request = Vec::new();
                let mut buf = [0u8; 16 * 1024];
                let body = loop {
                    let Ok(read) = stream.read(&mut buf).await else {
                        return;
                    };
                    if read == 0 {
                        return;
                    }
                    request.extend_from_slice(&buf[..read]);
                    let text = String::from_utf8_lossy(&request);
                    let Some((headers, body)) = text.split_once("\r\n\r\n") else {
                        continue;
                    };
                    let length = headers
                        .lines()
                        .find_map(|line| {
                            let (name, value) = line.split_once(':')?;
                            name.eq_ignore_ascii_case("content-length")
                                .then(|| value.trim().parse::<usize>().ok())?
                        })
                        .unwrap_or(0);
                    if body.len() >= length {
                        break body.to_string();
                    }
                };
                let request: serde_json::Value = serde_json::from_str(&body).unwrap_or_default();
                let result = results
                    .iter()
                    .find(|(method, _)| request["method"] == *method)
                    .map(|(_, result)| result.clone())
                    .unwrap_or_default();
                let body =
                    serde_json::json!({ "jsonrpc": "2.0", "result": result, "id": request["id"] })
                        .to_string();
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            });
        }
    });

    format!("http://{addr}")
}

/// `Obligation.unhealthy_borrow_value_sf` (u128), counting the discriminator.
pub const UNHEALTHY_OFFSET: usize = 2256;

/// Writes a zeroed Kamino `Obligation` owned by klend and returns an override that sets its
/// `unhealthy_borrow_value_sf`. `SurfnetSvm::default()` already registers the bundled template
/// IDLs, so klend's is resolvable by owner program.
pub fn scheduled_override_fixture(surfnet_svm: &mut SurfnetSvm) -> (Pubkey, OverrideInstance) {
    let klend = Pubkey::from_str_const("KLend2g3cP87fffoy8q1mQqGKjrxjC8boSyAYavgmjD");
    let idl: Idl = serde_json::from_str(crate::scenarios::registry::KAMINO_V1_IDL_CONTENT)
        .expect("kamino idl");
    let obligation_disc = &idl
        .accounts
        .iter()
        .find(|a| a.name == "Obligation")
        .expect("Obligation account")
        .discriminator;

    let mut data = vec![0u8; 3344];
    data[..8].copy_from_slice(obligation_disc);

    let account_pubkey = Pubkey::new_unique();
    surfnet_svm
        .inner
        .set_account(
            account_pubkey,
            Account {
                lamports: 1_000_000,
                data,
                owner: klend,
                executable: false,
                rent_epoch: 0,
            },
        )
        .expect("set obligation account");

    let instance = OverrideInstance::new(
        "kamino-obligation-health".to_string(),
        0,
        AccountAddress::Pubkey(account_pubkey.to_string()),
    )
    .with_values(HashMap::from([(
        "unhealthy_borrow_value_sf".to_string(),
        serde_json::json!(1_234u64),
    )]));
    (account_pubkey, instance)
}

#[derive(Clone)]
pub struct TestSetup<T>
where
    T: Clone,
{
    pub context: RunloopContext,
    pub rpc: T,
}

impl<T> TestSetup<T>
where
    T: Clone,
{
    pub fn new(rpc: T) -> Self {
        Self::new_with_events(rpc).0
    }

    /// The same setup, keeping the event receiver, for tests that read what
    /// the surfnet emitted rather than only what it returned.
    pub fn new_with_events(rpc: T) -> (Self, Receiver<SimnetEvent>) {
        Self::new_with_events_and_features(rpc, SvmFeatureConfig::default())
    }

    pub fn new_with_features(rpc: T, features: SvmFeatureConfig) -> Self {
        Self::new_with_events_and_features(rpc, features).0
    }

    fn new_with_events_and_features(
        rpc: T,
        feature_config: SvmFeatureConfig,
    ) -> (Self, Receiver<SimnetEvent>) {
        let (simnet_commands_tx, _rx) = crossbeam_channel::unbounded();

        let (mut surfnet_svm, simnet_events_rx, _) = SurfnetSvm::new(SurfnetSvmConfig {
            feature_config,
            ..SurfnetSvmConfig::default()
        })
        .unwrap();
        let clock = Clock {
            slot: 123,
            epoch_start_timestamp: 123,
            epoch: 1,
            leader_schedule_epoch: 1,
            unix_timestamp: 123,
        };
        surfnet_svm.inner.set_sysvar::<Clock>(&clock);
        surfnet_svm.latest_epoch_info = EpochInfo {
            epoch: clock.epoch,
            slot_index: clock.slot,
            slots_in_epoch: 100,
            absolute_slot: clock.slot,
            block_height: 42,
            transaction_count: Some(2),
        };
        surfnet_svm.transactions_processed = 69;

        let (plugin_commands_tx, _plugin_commands_rx) =
            crossbeam_channel::unbounded::<PluginCommand>();
        let setup = TestSetup {
            context: RunloopContext {
                simnet_commands_tx: simnet_commands_tx.clone(),
                id: None,
                svm_locker: SurfnetSvmLocker::new(surfnet_svm),
                remote_rpc_client: None,
                rpc_config: RpcConfig::default(),
                cheatcode_config: CheatcodeConfig::new(),
                plugin_commands_tx,
            },
            rpc,
        };
        (setup, simnet_events_rx)
    }

    pub fn new_with_epoch_info(rpc: T, epoch_info: EpochInfo) -> Self {
        let setup = TestSetup::new(rpc);
        setup
            .context
            .svm_locker
            .0
            .blocking_write()
            .latest_epoch_info = epoch_info;
        setup
    }

    pub fn new_with_mempool(rpc: T, simnet_commands_tx: Sender<SimnetCommand>) -> Self {
        let mut setup = TestSetup::new(rpc);
        setup.context.simnet_commands_tx = simnet_commands_tx;
        setup
    }

    /// Runs serialized VM mutations as the production runloop would and
    /// deliberately discards every other command.
    pub fn new_with_serial_vm_executor(rpc: T) -> Self {
        Self::new_with_serial_vm_executor_and_handler(rpc, |_| true)
    }

    pub fn new_with_serial_vm_executor_and_mempool(rpc: T) -> (Self, Receiver<SimnetCommand>) {
        let (mempool_tx, mempool_rx) = crossbeam_channel::unbounded();
        let setup = Self::new_with_serial_vm_executor_and_handler(rpc, move |command| {
            mempool_tx.send(command).is_ok()
        });

        (setup, mempool_rx)
    }

    fn new_with_serial_vm_executor_and_handler(
        rpc: T,
        mut handle_non_mutation: impl FnMut(SimnetCommand) -> bool + Send + 'static,
    ) -> Self {
        let (simnet_commands_tx, simnet_commands_rx) = crossbeam_channel::unbounded();
        let setup = Self::new_with_mempool(rpc, simnet_commands_tx);

        std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("serial VM mutation test runtime should start");

            while let Ok(command) = simnet_commands_rx.recv() {
                match command {
                    SimnetCommand::ProcessSerialVmMutation(task) => {
                        runtime.block_on(task.run());
                    }
                    command => {
                        if !handle_non_mutation(command) {
                            break;
                        }
                    }
                }
            }
        });

        setup
    }

    pub async fn without_blockhash(self) -> Self {
        let mut state_writer = self.context.svm_locker.0.write().await;
        state_writer.skip_blockhash_check = true;
        let svm = state_writer.inner.clone();
        let svm = svm.with_blockhash_check(false);
        state_writer.inner = svm;
        drop(state_writer);
        self
    }

    pub async fn process_txs(&mut self, txs: Vec<VersionedTransaction>) {
        let (status_tx, _rx) = crossbeam_channel::unbounded();
        for tx in txs {
            let _ = self
                .context
                .svm_locker
                .process_transaction(&None, tx.clone(), status_tx.clone(), true, false)
                .await
                .unwrap();
        }
    }
}

#[cfg(test)]
mod tests {
    use surfpool_types::{BlockProductionMode, SerialVmMutationResult, SerialVmMutationTask};

    use super::*;

    #[test]
    fn serial_vm_executor_discards_non_mutation_commands_without_stopping() {
        let setup = TestSetup::new_with_serial_vm_executor(());
        setup
            .context
            .simnet_commands_tx
            .send(SimnetCommand::UpdateBlockProductionMode(
                BlockProductionMode::Manual,
            ))
            .expect("discarded command should be accepted");

        let (completed_tx, completed_rx) = crossbeam_channel::bounded(1);
        setup
            .context
            .simnet_commands_tx
            .send(SimnetCommand::ProcessSerialVmMutation(
                SerialVmMutationTask::new(move || {
                    Box::pin(async move {
                        completed_tx
                            .send(())
                            .expect("test mutation completion receiver should remain available");
                        SerialVmMutationResult::NoBlock
                    })
                }),
            ))
            .expect("serial mutation should be accepted after a discarded command");

        completed_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("serial mutation executor should remain alive");
    }
}
