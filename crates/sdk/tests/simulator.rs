//! `Simulator` runs transactions against a surfnet's SVM in process: no
//! RPC server, no state change, accounts from a snapshot or direct writes.

use std::collections::BTreeMap;

use base64::{Engine, prelude::BASE64_STANDARD};
use solana_hash::Hash;
use solana_message::{Message, VersionedMessage};
use solana_system_interface::{instruction::transfer, program as system_program};
use solana_transaction::versioned::VersionedTransaction;
use surfpool_sdk::{
    AccountSnapshot, Keypair, Pubkey, SET_ACCOUNTS_MAX, Signer, Simulator, SurfnetError,
};

const LAMPORTS: u64 = 10_000_000_000;

fn wallet(lamports: u64) -> AccountSnapshot {
    AccountSnapshot::new(
        lamports,
        system_program::id().to_string(),
        false,
        0,
        BASE64_STANDARD.encode([]),
        None,
    )
}

/// A transfer from `payer` to `to`, signed on a blockhash the simulator
/// has never seen.
fn transfer_from(payer: &Keypair, to: &Pubkey, lamports: u64) -> VersionedTransaction {
    let message = Message::new_with_blockhash(
        &[transfer(&payer.pubkey(), to, lamports)],
        Some(&payer.pubkey()),
        &Hash::new_unique(),
    );
    VersionedTransaction::try_new(VersionedMessage::Legacy(message), &[payer]).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_snapshot_simulates_offline_without_changing_state() {
    let payer = Keypair::new();
    let to = Pubkey::new_unique();
    let simulator = Simulator::builder()
        .snapshot(BTreeMap::from([(
            payer.pubkey().to_string(),
            Some(wallet(LAMPORTS)),
        )]))
        .start()
        .await
        .unwrap();

    let transaction = transfer_from(&payer, &to, 1_000_000);
    assert_eq!(
        simulator.fetch(&transaction).await.unwrap(),
        3,
        "payer, recipient, system program: nothing fetched offline"
    );
    let simulation = simulator.simulate(transaction.clone()).unwrap();
    assert_eq!(simulation.error, None, "{:?}", simulation.logs);
    assert!(simulation.compute_units_consumed > 0);
    assert!(!simulation.logs.is_empty());
    // Simulating changes nothing: the same transfer runs again.
    let payer_account = simulator.account(&payer.pubkey()).unwrap().unwrap();
    assert_eq!(payer_account.lamports, LAMPORTS);
    assert_eq!(simulator.account(&to).unwrap(), None);
    assert_eq!(simulator.simulate(transaction).unwrap(), simulation);
}

#[tokio::test(flavor = "multi_thread")]
async fn written_accounts_decide_the_next_simulation() {
    let payer = Keypair::new();
    let simulator = Simulator::builder().start().await.unwrap();
    let transaction = transfer_from(&payer, &Pubkey::new_unique(), 1_000_000);
    let unfunded = simulator.simulate(transaction.clone()).unwrap();
    assert!(unfunded.error.is_some(), "an unknown payer can't pay");

    let mut account = solana_account::Account::new(LAMPORTS, 0, &system_program::id());
    simulator
        .set_accounts(vec![(payer.pubkey(), account.clone())])
        .unwrap();
    assert_eq!(simulator.simulate(transaction.clone()).unwrap().error, None);

    account.lamports = 1;
    simulator
        .set_accounts(vec![(payer.pubkey(), account)])
        .unwrap();
    assert!(
        simulator.simulate(transaction).unwrap().error.is_some(),
        "the last write wins"
    );

    let too_many = (0..=SET_ACCOUNTS_MAX)
        .map(|_| {
            (
                Pubkey::new_unique(),
                solana_account::Account::new(1, 0, &system_program::id()),
            )
        })
        .collect();
    assert!(matches!(
        simulator.set_accounts(too_many),
        Err(SurfnetError::Runtime(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exported_snapshot_starts_an_equivalent_simulator() {
    let payer = Keypair::new();
    let first = Simulator::builder().start().await.unwrap();
    first
        .set_accounts(vec![(
            payer.pubkey(),
            solana_account::Account::new(LAMPORTS, 0, &system_program::id()),
        )])
        .unwrap();
    let snapshot = first.snapshot().unwrap();
    assert!(snapshot.contains_key(&payer.pubkey().to_string()));

    let second = Simulator::builder()
        .snapshot(snapshot)
        .start()
        .await
        .unwrap();
    let transaction = transfer_from(&payer, &Pubkey::new_unique(), 1_000_000);
    assert_eq!(
        second.simulate(transaction.clone()).unwrap(),
        first.simulate(transaction).unwrap()
    );
}

/// More accounts than the SVM's event channels hold (1,024): nothing reads
/// those events, so a channel left open would block the load.
const SNAPSHOT_ACCOUNTS_PAST_EVENT_BOUND: usize = 1_500;

/// How long a large snapshot may take to load before the test calls it
/// blocked: loading takes well under a second.
const SNAPSHOT_LOAD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

#[test]
fn a_snapshot_larger_than_the_event_channels_loads() {
    let accounts: BTreeMap<_, _> = (0..SNAPSHOT_ACCOUNTS_PAST_EVENT_BOUND)
        .map(|_| (Pubkey::new_unique().to_string(), Some(wallet(LAMPORTS))))
        .collect();
    let keys: Vec<Pubkey> = accounts.keys().map(|key| key.parse().unwrap()).collect();
    // A blocked load blocks its thread, where no timer can fire: it runs on
    // its own thread, so the test fails instead of hanging.
    let (loaded_tx, loaded_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        let lamports = runtime.block_on(async {
            let simulator = Simulator::builder()
                .snapshot(accounts)
                .start()
                .await
                .unwrap();
            [keys[0], keys[SNAPSHOT_ACCOUNTS_PAST_EVENT_BOUND - 1]]
                .map(|key| simulator.account(&key).unwrap().unwrap().lamports)
        });
        loaded_tx.send(lamports).unwrap();
    });
    let lamports = loaded_rx
        .recv_timeout(SNAPSHOT_LOAD_TIMEOUT)
        .expect("a large snapshot loads without blocking");
    assert_eq!(lamports, [LAMPORTS; 2]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_clock_moves_to_the_chains_slot_and_time_together() {
    let simulator = Simulator::builder().start().await.unwrap();
    let start = simulator.clock();
    let (slot, unix_timestamp) = (start.slot + 1_000, 1_900_000_000);
    simulator.set_clock(slot, unix_timestamp).await.unwrap();
    let clock = simulator.clock();
    assert_eq!((clock.slot, clock.unix_timestamp), (slot, unix_timestamp));

    // A transaction still runs once the clock moved.
    let payer = Keypair::new();
    simulator
        .set_accounts(vec![(
            payer.pubkey(),
            solana_account::Account::new(LAMPORTS, 0, &system_program::id()),
        )])
        .unwrap();
    let simulation = simulator
        .simulate(transfer_from(&payer, &Pubkey::new_unique(), 1_000_000))
        .unwrap();
    assert_eq!(simulation.error, None, "{:?}", simulation.logs);

    // Time can move either way at a later slot; the slot can't go back.
    simulator
        .set_clock(slot + 1, unix_timestamp - 60)
        .await
        .unwrap();
    assert_eq!(simulator.clock().unix_timestamp, unix_timestamp - 60);
    let behind = simulator.set_clock(slot, unix_timestamp).await;
    assert!(
        matches!(behind, Err(SurfnetError::Runtime(_))),
        "{behind:?}"
    );
    assert_eq!(
        simulator.clock().slot,
        slot + 1,
        "a refused clock changes nothing"
    );
}
