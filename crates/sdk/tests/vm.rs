//! `Surfnet::vm` reaches a surfnet's SVM past its RPC layer: estimates with
//! no state change, accounts from a snapshot or direct writes, the clock.

use std::collections::BTreeMap;

use base64::{Engine, prelude::BASE64_STANDARD};
use solana_hash::Hash;
use solana_message::{Message, VersionedMessage};
use solana_system_interface::{instruction::transfer, program as system_program};
use solana_transaction::versioned::VersionedTransaction;
use surfpool_sdk::{
    AccountSnapshot, Keypair, Pubkey, SET_ACCOUNTS_MAX, Signer, Surfnet, SurfnetError,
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
    let simulator = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .snapshot(BTreeMap::from([(
            payer.pubkey().to_string(),
            Some(wallet(LAMPORTS)),
        )]))
        .start()
        .await
        .unwrap();

    let transaction = transfer_from(&payer, &to, 1_000_000);
    assert_eq!(
        simulator
            .vm()
            .fetch_transaction_accounts(&transaction)
            .await
            .unwrap(),
        3,
        "payer, recipient, system program: nothing fetched offline"
    );
    let simulation = simulator
        .vm()
        .estimate_transaction_cu(transaction.clone())
        .unwrap();
    assert_eq!(simulation.error, None, "{:?}", simulation.logs);
    assert!(simulation.units_consumed > 0);
    assert!(!simulation.logs.is_empty());
    // Simulating changes nothing: the same transfer runs again.
    let payer_account = simulator
        .vm()
        .get_account(&payer.pubkey())
        .unwrap()
        .unwrap();
    assert_eq!(payer_account.lamports, LAMPORTS);
    assert_eq!(simulator.vm().get_account(&to).unwrap(), None);
    assert_eq!(
        simulator.vm().estimate_transaction_cu(transaction).unwrap(),
        simulation
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn written_accounts_decide_the_next_simulation() {
    let payer = Keypair::new();
    let simulator = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .start()
        .await
        .unwrap();
    let transaction = transfer_from(&payer, &Pubkey::new_unique(), 1_000_000);
    let unfunded = simulator
        .vm()
        .estimate_transaction_cu(transaction.clone())
        .unwrap();
    assert!(unfunded.error.is_some(), "an unknown payer can't pay");

    let mut account = solana_account::Account::new(LAMPORTS, 0, &system_program::id());
    simulator
        .vm()
        .set_accounts(vec![(payer.pubkey(), account.clone())])
        .unwrap();
    assert_eq!(
        simulator
            .vm()
            .estimate_transaction_cu(transaction.clone())
            .unwrap()
            .error,
        None
    );

    account.lamports = 1;
    simulator
        .vm()
        .set_accounts(vec![(payer.pubkey(), account)])
        .unwrap();
    assert!(
        simulator
            .vm()
            .estimate_transaction_cu(transaction)
            .unwrap()
            .error
            .is_some(),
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
        simulator.vm().set_accounts(too_many),
        Err(SurfnetError::Runtime(_))
    ));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_exported_snapshot_starts_an_equivalent_simulator() {
    let payer = Keypair::new();
    let first = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .start()
        .await
        .unwrap();
    first
        .vm()
        .set_accounts(vec![(
            payer.pubkey(),
            solana_account::Account::new(LAMPORTS, 0, &system_program::id()),
        )])
        .unwrap();
    let snapshot = first.vm().export_snapshot().unwrap();
    assert!(snapshot.contains_key(&payer.pubkey().to_string()));

    let second = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .snapshot(snapshot)
        .start()
        .await
        .unwrap();
    let transaction = transfer_from(&payer, &Pubkey::new_unique(), 1_000_000);
    assert_eq!(
        second
            .vm()
            .estimate_transaction_cu(transaction.clone())
            .unwrap(),
        first.vm().estimate_transaction_cu(transaction).unwrap()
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
            let simulator = Surfnet::builder()
                .offline(true)
                .instruction_profiling(false)
                .snapshot(accounts)
                .start()
                .await
                .unwrap();
            [keys[0], keys[SNAPSHOT_ACCOUNTS_PAST_EVENT_BOUND - 1]]
                .map(|key| simulator.vm().get_account(&key).unwrap().unwrap().lamports)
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
    let simulator = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .start()
        .await
        .unwrap();
    let start = simulator.vm().clock();
    let (slot, unix_timestamp) = (start.slot + 1_000, 1_900_000_000);
    let installed = simulator.vm().set_clock(slot, unix_timestamp).unwrap();
    assert_eq!(installed, simulator.vm().clock());
    assert_eq!(
        (installed.slot, installed.unix_timestamp),
        (slot, unix_timestamp)
    );

    // A transaction still runs once the clock moved.
    let payer = Keypair::new();
    simulator
        .vm()
        .set_accounts(vec![(
            payer.pubkey(),
            solana_account::Account::new(LAMPORTS, 0, &system_program::id()),
        )])
        .unwrap();
    let simulation = simulator
        .vm()
        .estimate_transaction_cu(transfer_from(&payer, &Pubkey::new_unique(), 1_000_000))
        .unwrap();
    assert_eq!(simulation.error, None, "{:?}", simulation.logs);

    // Time can move either way at a later slot; the slot can't go back.
    simulator
        .vm()
        .set_clock(slot + 1, unix_timestamp - 60)
        .unwrap();
    assert_eq!(simulator.vm().clock().unix_timestamp, unix_timestamp - 60);
    let behind = simulator.vm().set_clock(slot, unix_timestamp);
    assert!(
        matches!(behind, Err(SurfnetError::Runtime(_))),
        "{behind:?}"
    );
    assert_eq!(
        simulator.vm().clock().slot,
        slot + 1,
        "a refused clock changes nothing"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_clock_follows_the_slot_into_a_later_epoch() {
    let simulator = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .start()
        .await
        .unwrap();
    let start = simulator.vm().clock();
    // Far enough for any epoch schedule: mainnet's epochs are 432,000 slots.
    let slot = start.slot + 2 * 432_000;
    let unix_timestamp = start.unix_timestamp + 86_400;
    let clock = simulator.vm().set_clock(slot, unix_timestamp).unwrap();
    assert!(clock.epoch > start.epoch, "{clock:?}");
    assert!(clock.leader_schedule_epoch >= clock.epoch, "{clock:?}");
    assert_ne!(
        clock.leader_schedule_epoch, start.leader_schedule_epoch,
        "the leader-schedule epoch moves with the slot"
    );
    assert_eq!(
        clock.epoch_start_timestamp, unix_timestamp,
        "a new epoch starts at the time the clock entered it"
    );
    // Within the same epoch, its start time stays.
    let next = simulator
        .vm()
        .set_clock(slot + 1, unix_timestamp + 1)
        .unwrap();
    assert_eq!(
        (next.epoch, next.epoch_start_timestamp),
        (clock.epoch, unix_timestamp)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_clock_updates_apply_whole_in_some_order() {
    /// Threads racing to set the clock: enough to interleave on any machine.
    const SETTERS: u64 = 16;
    let simulator = std::sync::Arc::new(
        Surfnet::builder()
            .offline(true)
            .instruction_profiling(false)
            .start()
            .await
            .unwrap(),
    );
    let base = simulator.vm().clock().slot;
    let setters: Vec<_> = (1..=SETTERS)
        .map(|offset| {
            let simulator = simulator.clone();
            tokio::spawn(async move {
                // Each slot has its own time, so a mixed clock is visible.
                simulator
                    .vm()
                    .set_clock(base + offset, 1_900_000_000 + offset as i64)
            })
        })
        .collect();
    for setter in setters {
        match setter.await.expect("no clock update panics") {
            Ok(clock) => assert_eq!(
                clock.unix_timestamp - 1_900_000_000,
                (clock.slot - base) as i64
            ),
            Err(SurfnetError::Runtime(_)) => {} // a lower slot arrived after a higher one
            Err(other) => panic!("{other:?}"),
        }
    }
    let last = simulator.vm().clock();
    assert_eq!(
        last.slot,
        base + SETTERS,
        "the highest slot is never overwritten"
    );
    assert_eq!(
        last.unix_timestamp - 1_900_000_000,
        SETTERS as i64,
        "nor its time"
    );
}

/// Online, the simulator starts from the remote's chain context, as a
/// surfnet does: its slot (and LastRestartSlot, loaded by the same call).
#[tokio::test(flavor = "multi_thread")]
async fn an_online_simulator_starts_at_the_remotes_slot() {
    /// Slots the remote must be ahead of a fresh SVM, so following it shows.
    const SLOTS_AHEAD: u64 = 20;
    const POLLS_MAX: u32 = 200;
    let fresh = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .start()
        .await
        .unwrap()
        .vm()
        .clock()
        .slot;
    let remote = surfpool_sdk::Surfnet::builder()
        .block_production_mode(surfpool_sdk::BlockProductionMode::Clock)
        .slot_time_ms(10)
        .start()
        .await
        .unwrap();
    let mut polls = 0;
    let remote_slot = loop {
        let slot = remote.rpc_client().get_epoch_info().unwrap().absolute_slot;
        if slot >= fresh + SLOTS_AHEAD {
            break slot;
        }
        polls += 1;
        assert!(polls < POLLS_MAX, "the remote stayed at slot {slot}");
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    };
    let simulator = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .remote_rpc_url(remote.rpc_url())
        .start()
        .await
        .unwrap();
    assert!(
        simulator.vm().clock().slot > remote_slot,
        "{:?} doesn't follow the remote's slot {remote_slot}",
        simulator.vm().clock()
    );
}

/// Every snapshot entry installs, or startup fails: a skipped account
/// would otherwise vanish without a trace.
#[tokio::test(flavor = "multi_thread")]
async fn a_time_the_svm_cant_hold_is_refused() {
    use surfpool_core::surfnet::locker::UNIX_TIMESTAMP_MAX;
    let simulator = Surfnet::builder()
        .offline(true)
        .instruction_profiling(false)
        .start()
        .await
        .unwrap();
    let slot = simulator.vm().clock().slot + 1;
    for unix_timestamp in [-1, UNIX_TIMESTAMP_MAX + 1, i64::MAX] {
        let refused = simulator.vm().set_clock(slot, unix_timestamp);
        assert!(
            matches!(refused, Err(SurfnetError::Runtime(_))),
            "{unix_timestamp}: {refused:?}"
        );
    }
    assert_eq!(
        simulator.vm().clock().slot,
        slot - 1,
        "a refused time changes nothing"
    );
    let clock = simulator.vm().set_clock(slot, UNIX_TIMESTAMP_MAX).unwrap();
    assert_eq!(clock.unix_timestamp, UNIX_TIMESTAMP_MAX);
}
