use std::collections::HashMap;

use phoenix_rise_accounts::{
    global_config::GlobalConfig,
    orderbook::Orderbook,
    pda::derive_spline_collection_address,
    perp_asset_map::{PerpAssetMap, SpotCollateralAsset},
    trader::TraderHeader,
};
use solana_account::Account;
use solana_clock::Clock;
use solana_commitment_config::CommitmentConfig;
use solana_compute_budget_interface::ComputeBudgetInstruction;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_program_pack::Pack;
use solana_pubkey::Pubkey;
use solana_signer::Signer;
use solana_sysvar::last_restart_slot::LastRestartSlot;
use solana_transaction::Transaction;
use spl_associated_token_account_interface::address::get_associated_token_address;
use surfpool_types::DEFAULT_MAINNET_RPC_URL;

use crate::{
    error::SurfpoolResult,
    scenarios::protocols::phoenix_eternal::v1::{
        market::{
            Market, MarketContext, move_market, phoenix_markets, spot_assets, uncross_market,
        },
        state_builder::{
            Exchange, PHOENIX_GLOBAL_CONFIG, PHOENIX_PERP_ASSET_MAP, PHOENIX_PROGRAM_ID,
            keep_markets_usable, local_account, log_authority, phoenix_instruction,
            run_instructions, tests::template_addresses,
        },
        trader::{
            BboView, HAWKEYE_PROGRAM_ID, MarginView, VIEW_BBO, VIEW_MARGIN, holdings,
            index_trader_state_ranges, tests::index_trader_state_range, trader_positions,
            trader_positions_in,
        },
    },
    surfnet::{locker::SurfnetSvmLocker, remote::SurfnetRemoteClient, svm::SurfnetSvm},
};

const RPC_URL_ENV: &str = "SURFPOOL_TEST_RPC_URL";
const LAST_RESTART_SLOT: Pubkey =
    Pubkey::from_str_const("SysvarLastRestartS1ot1111111111111111111111");
fn client() -> SurfnetRemoteClient {
    SurfnetRemoteClient::new(
        std::env::var(RPC_URL_ENV).unwrap_or_else(|_| DEFAULT_MAINNET_RPC_URL.to_string()),
    )
}

/// Fetches the accounts in one request, so every account returned is from the same slot.
async fn fetch(addresses: &[Pubkey]) -> Vec<Account> {
    client()
        .get_multiple_accounts(addresses, CommitmentConfig::confirmed())
        .await
        .unwrap_or_else(|e| panic!("failed to fetch {addresses:?} from mainnet: {e}"))
        .into_iter()
        .zip(addresses)
        .map(|(result, address)| {
            result.map_account().unwrap_or_else(|_| {
                panic!("{address} no longer exists on mainnet; the test needs a new address")
            })
        })
        .collect()
}

/// A zero-copy layout cannot be round-tripped against itself, so drift shows up as an
/// invariant that stops holding on mainnet bytes.
#[tokio::test(flavor = "multi_thread")]
async fn mainnet_accounts_satisfy_the_typed_layout_invariants() {
    let graph = phoenix_mainnet_graph().await;

    let global = GlobalConfig::try_from_account_bytes(&graph.account(&PHOENIX_GLOBAL_CONFIG).data)
        .expect("mainnet GlobalConfig should decode through phoenix-rise-accounts");
    assert_eq!(
        Pubkey::new_from_array(global.account_key()),
        PHOENIX_GLOBAL_CONFIG,
        "GlobalConfig stores its own address, so a moved field shows up here first"
    );
    assert_eq!(
        Pubkey::new_from_array(global.perp_asset_map_key()),
        PHOENIX_PERP_ASSET_MAP,
        "the PerpAssetMap the templates carry moved; update it to what GlobalConfig points at"
    );
    for (id, account_type, address) in template_addresses() {
        let named = match account_type {
            "PerpAssetMap" => global.perp_asset_map_key(),
            "GlobalConfiguration" => global.account_key(),
            "WithdrawQueueHeader" => global.withdraw_queue_key(),
            other => panic!("{id} carries an address for {other}, which nothing checks"),
        };
        assert_eq!(
            address,
            Pubkey::new_from_array(named),
            "{id} carries the address GlobalConfig names"
        );
    }

    let map_account = graph.account(&graph.perp_asset_map);
    assert_eq!(map_account.owner, PHOENIX_PROGRAM_ID);
    let markets = phoenix_markets(graph.perp_asset_map, map_account)
        .expect("mainnet PerpAssetMap should decode");
    let map = PerpAssetMap::try_from_account_bytes(&map_account.data)
        .expect("mainnet PerpAssetMap should decode through phoenix-rise-accounts");
    for (symbol, orderbook, spline) in &graph.markets {
        assert!(
            markets
                .iter()
                .any(|market| &market.symbol == symbol && market.orderbook == *orderbook),
            "{symbol} is listed with the orderbook the BBO view reads"
        );
        let entry = map
            .find_by_symbol(symbol)
            .expect("symbol lookup should decode")
            .expect("the symbol came from this map");
        assert!(
            entry
                .metadata
                .oracle_price()
                .mark_price
                .price
                .ticks
                .as_inner()
                > 0,
            "{symbol} is listed with a zero mark price, which the risk engine cannot use"
        );
        // The spline address is derived, so a change in the seeds surfaces as an account the
        // program would no longer find.
        assert_eq!(
            graph.account(spline).owner,
            PHOENIX_PROGRAM_ID,
            "the derived spline collection must belong to the Eternal program"
        );
    }
}

const ETERNAL_PROGRAMDATA: Pubkey =
    Pubkey::from_str_const("B5ayDaz9HegiNZqYeBtcFqfZBVSGwjB2CJgHshoSfMQg");
const HAWKEYE_PROGRAMDATA: Pubkey =
    Pubkey::from_str_const("Gv1WgG864CQqF5vedJVbpnhpRpRbTW1A7SyARzSw9B4Y");

/// The deployed bytecode, read from the upgradeable loader's ProgramData account once per test
/// process. The ELF starts 45 bytes in, past the loader's own header.
async fn deployed_program(programdata: Pubkey) -> Vec<u8> {
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<HashMap<Pubkey, Vec<u8>>>> =
        std::sync::OnceLock::new();
    let mut cache = CACHE.get_or_init(Default::default).lock().await;
    if let Some(bytes) = cache.get(&programdata) {
        return bytes.clone();
    }
    let bytes = fetch(&[programdata]).await.remove(0).data[45..].to_vec();
    cache.insert(programdata, bytes.clone());
    bytes
}

fn mainnet_graph_cache() -> &'static tokio::sync::Mutex<Option<PhoenixMainnetGraph>> {
    static CACHE: std::sync::OnceLock<tokio::sync::Mutex<Option<PhoenixMainnetGraph>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| tokio::sync::Mutex::new(None))
}

#[tokio::test(flavor = "multi_thread")]
async fn scenario_keeps_the_trader_usable_as_the_clock_moves_on() {
    let later = |graph: &PhoenixMainnetGraph| {
        let mut clock = graph.clock.clone();
        clock.slot += 1_000_000;
        clock
    };

    let (unplayed, graph) = phoenix_behavior_locker().await;
    unplayed.with_svm_writer(|svm| svm.inner.set_sysvar(&later(&graph)));
    let refused = try_hawkeye_margin(&unplayed, &graph)
        .expect_err("with no Phoenix scenario played, the aged readings are refused");
    // Hawkeye's OracleMarkPriceUnavailable; its message has been reworded, its code has not.
    assert!(refused.contains("Custom(12289)"), "{refused}");

    let (locker, graph) = phoenix_behavior_locker().await;
    // Any Phoenix override keeps the markets usable; this one leaves SOL's fees as they are.
    let (_, orderbook, _) = graph.markets[0].clone();
    let book = phoenix_rise_accounts::orderbook::Orderbook::try_from_account_bytes(
        &graph.account(&orderbook).data,
    )
    .unwrap()
    .header;
    play(
        &locker,
        graph.clock.slot,
        vec![phoenix_override(
            "phoenix-market-fees",
            graph.perp_asset_map,
            &[
                ("symbol", "SOL"),
                (
                    "defaultTakerFeeMicro",
                    &book.default_taker_fee_micro().to_string(),
                ),
                (
                    "defaultMakerFeeMicro",
                    &book.default_maker_fee_micro().to_string(),
                ),
            ],
        )],
    )
    .await;
    let prepared = hawkeye_margin(&locker, &graph);

    locker.with_svm_writer(|svm| svm.inner.set_sysvar(&later(&graph)));
    let kept = hawkeye_margin(&locker, &graph);
    assert_eq!(
        (
            kept.collateral_quote_lots,
            kept.effective_collateral_quote_lots,
            kept.initial_margin_quote_lots,
            kept.maintenance_margin_quote_lots,
            kept.unrealized_pnl_quote_lots,
        ),
        (
            prepared.collateral_quote_lots,
            prepared.effective_collateral_quote_lots,
            prepared.initial_margin_quote_lots,
            prepared.maintenance_margin_quote_lots,
            prepared.unrealized_pnl_quote_lots,
        ),
        "the trader is priced as when the scenario was played"
    );
}

/// A fresh surfnet whose trader a new wallet opened locally: long SOL and short BTC, with bids
/// resting on SOL, BTC and ETH that make it hot.
async fn phoenix_behavior_locker() -> (SurfnetSvmLocker, PhoenixMainnetGraph) {
    let mut graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    let trader = LocalTrader::create(&locker, 10_000).await.unwrap();
    trader
        .place_market_order(&locker, "SOL", 1_000)
        .await
        .unwrap();
    trader
        .place_market_order(&locker, "BTC", -100)
        .await
        .unwrap();
    for symbol in ["SOL", "BTC", "ETH"] {
        trader
            .place_limit_order(&locker, symbol, 100, 5)
            .await
            .unwrap();
    }
    graph.trader = trader.account;
    (locker, graph)
}

/// The behaviour tests start from a trader a new wallet opens locally, as a user does on mainnet:
/// hot, as its resting orders make it, healthy, with collateral, positions on SOL and BTC and orders
/// alone on ETH.
#[tokio::test(flavor = "multi_thread")]
async fn the_local_trader_is_hot_and_healthy_with_positions_on_sol_and_btc() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let (locker, graph) = phoenix_behavior_locker().await;
    let trader = graph.trader;
    let index = locker.with_svm_reader(|svm| local_account(svm, &graph.global_trader_index));
    assert!(
        index_trader_state_range(&index.unwrap(), &trader.to_bytes()).is_ok(),
        "{trader}: hot"
    );
    let margin = hawkeye_margin(&locker, &graph);
    assert!(
        margin.collateral_quote_lots > 0
            && margin.maintenance_margin_quote_lots > 0
            && margin.is_liquidatable == 0,
        "{trader}: healthy, with collateral and margin: {margin:?}"
    );
    let mut held: Vec<(String, i64)> = {
        let mut svm = locker.0.write().await;
        let exchange = Exchange::load(&mut svm, &remote).await.unwrap();
        holdings(&svm, &exchange, &trader)
            .unwrap()
            .into_iter()
            .map(|held| (held.market.symbol, held.base_lots))
            .collect()
    };
    held.sort();
    assert_eq!(
        held,
        [
            ("BTC".to_string(), -100),
            ("ETH".to_string(), 0),
            ("SOL".to_string(), 1_000)
        ],
        "{trader}: its positions, and orders alone on ETH"
    );
}

/// A local VM holding the deployed programs and every graph account, at the graph's clock.
async fn phoenix_surfnet(graph: &PhoenixMainnetGraph) -> SurfnetSvmLocker {
    let eternal_program = deployed_program(ETERNAL_PROGRAMDATA).await;
    let hawkeye_program = deployed_program(HAWKEYE_PROGRAMDATA).await;
    let (svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
    let locker = SurfnetSvmLocker::new(svm);
    locker.with_svm_writer(|svm_writer| {
        svm_writer.inner.set_sysvar(&graph.clock);
        svm_writer.inner.set_sysvar(&graph.last_restart_slot);
        svm_writer
            .inner
            .svm
            .add_program(PHOENIX_PROGRAM_ID, &eternal_program)
            .unwrap();
        svm_writer
            .inner
            .svm
            .add_program(HAWKEYE_PROGRAM_ID, &hawkeye_program)
            .unwrap();
        for (address, account) in &graph.accounts {
            svm_writer.set_account(address, account.clone()).unwrap();
        }
    });
    locker
}

async fn phoenix_mainnet_graph() -> PhoenixMainnetGraph {
    let mut cache = mainnet_graph_cache().lock().await;
    if let Some(graph) = cache.as_ref() {
        return graph.clone();
    }

    let global_account = fetch(&[PHOENIX_GLOBAL_CONFIG]).await.remove(0);
    let global = GlobalConfig::try_from_account_bytes(&global_account.data)
        .expect("mainnet GlobalConfig decodes");
    let perp_asset_map = Pubkey::new_from_array(global.perp_asset_map_key());
    let global_trader_index = Pubkey::new_from_array(global.global_trader_index_header_key());
    let active_trader_buffer = Pubkey::new_from_array(global.active_trader_buffer_header_key());

    let map_account = fetch(&[perp_asset_map]).await.remove(0);
    let map = PerpAssetMap::try_from_account_bytes(&map_account.data)
        .expect("mainnet PerpAssetMap decodes");
    let mut markets = Vec::new();
    // A local trader deposits the collateral mint into the global vault.
    let mut addresses = vec![
        PHOENIX_GLOBAL_CONFIG,
        perp_asset_map,
        global_trader_index,
        active_trader_buffer,
        Pubkey::new_from_array(global.canonical_token_mint_key()),
        Pubkey::new_from_array(global.global_vault_key()),
    ];
    for symbol in ["SOL", "BTC"] {
        let entry = map
            .find_by_symbol(symbol)
            .expect("symbol lookup")
            .expect("mainnet SOL/BTC market");
        let orderbook =
            Pubkey::new_from_array(entry.metadata.static_market_params().market_account);
        let spline = derive_spline_collection_address(&PHOENIX_PROGRAM_ID, &orderbook);
        addresses.extend([orderbook, spline]);
        markets.push((symbol.to_string(), orderbook, spline));
    }

    // The clock and every account from one bank, so the programs accept them together.
    let clock_address = Pubkey::from_str_const("SysvarC1ock11111111111111111111111111111111");
    let keys: Vec<Pubkey> = addresses
        .iter()
        .copied()
        .chain([LAST_RESTART_SLOT, clock_address])
        .collect();
    let mut fetched = fetch(&keys).await;
    let clock: Clock = bincode::deserialize(&fetched.pop().unwrap().data).unwrap();
    assert!(clock.slot > 0);
    // A surfnet loads the restart sysvar from its datasource; the bare test VM has none.
    let last_restart_slot: LastRestartSlot =
        bincode::deserialize(&fetched.pop().unwrap().data).unwrap();

    let mut graph = PhoenixMainnetGraph {
        clock,
        last_restart_slot,
        accounts: addresses.iter().copied().zip(fetched).collect(),
        global_trader_index,
        active_trader_buffer,
        perp_asset_map,
        trader: Pubkey::default(),
        markets,
    };
    let books = fetch_books(&map_account, perp_asset_map, &addresses).await;
    graph.accounts.extend(books);
    *cache = Some(graph.clone());
    graph
}

/// Every market's book and splines not in `held`, read seconds after the trader index, as a
/// surfnet's first load reads them. A book read minutes later names traders by index nodes that
/// moved, and Phoenix then panics or fails with InvalidAccountData.
async fn fetch_books(
    map: &Account,
    perp_asset_map: Pubkey,
    held: &[Pubkey],
) -> Vec<(Pubkey, Account)> {
    let missing: Vec<Pubkey> = phoenix_markets(perp_asset_map, map)
        .unwrap()
        .into_iter()
        .flat_map(|market| [market.orderbook, market.splines])
        .filter(|address| !held.contains(address))
        .collect();
    let mut books = Vec::new();
    for chunk in missing.chunks(100) {
        let fetched = client()
            .get_multiple_accounts(chunk, CommitmentConfig::confirmed())
            .await
            .unwrap_or_else(|e| panic!("failed to fetch the Phoenix books from mainnet: {e}"));
        books.extend(
            chunk
                .iter()
                .zip(fetched)
                .filter_map(|(address, result)| Some((*address, result.map_account().ok()?))),
        );
    }
    books
}

#[derive(Clone)]
struct PhoenixMainnetGraph {
    clock: Clock,
    last_restart_slot: LastRestartSlot,
    accounts: Vec<(Pubkey, Account)>,
    global_trader_index: Pubkey,
    active_trader_buffer: Pubkey,
    perp_asset_map: Pubkey,
    /// The local trader [`phoenix_behavior_locker`] opens; the mainnet graph alone has none.
    trader: Pubkey,
    /// Symbol, orderbook and spline for each market the Hawkeye BBO view reads.
    markets: Vec<(String, Pubkey, Pubkey)>,
}

impl PhoenixMainnetGraph {
    fn account(&self, address: &Pubkey) -> &Account {
        self.accounts
            .iter()
            .find_map(|(key, account)| (key == address).then_some(account))
            .unwrap_or_else(|| panic!("{address} is not in the mainnet graph"))
    }
}

fn hawkeye_view(
    locker: &SurfnetSvmLocker,
    graph: &PhoenixMainnetGraph,
    discriminant: [u8; 8],
    extra_accounts: &[Pubkey],
) -> Vec<u8> {
    try_hawkeye_view(locker, graph, discriminant, extra_accounts)
        .unwrap_or_else(|e| panic!("Hawkeye view failed: {e}"))
}

/// The view's return data, or the transaction error and logs when the view fails.
fn try_hawkeye_view(
    locker: &SurfnetSvmLocker,
    graph: &PhoenixMainnetGraph,
    discriminant: [u8; 8],
    extra_accounts: &[Pubkey],
) -> Result<Vec<u8>, String> {
    let payer = Keypair::new();
    let accounts = [
        PHOENIX_PROGRAM_ID,
        PHOENIX_GLOBAL_CONFIG,
        graph.global_trader_index,
        graph.active_trader_buffer,
        graph.perp_asset_map,
    ]
    .iter()
    .chain(extra_accounts)
    .map(|address| AccountMeta::new_readonly(*address, false))
    .collect();
    locker.with_svm_writer(|svm| {
        svm.inner.airdrop(&payer.pubkey(), 1_000_000_000).unwrap();
        let transaction = Transaction::new_signed_with_payer(
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
                Instruction {
                    program_id: HAWKEYE_PROGRAM_ID,
                    accounts,
                    data: discriminant.to_vec(),
                },
            ],
            Some(&payer.pubkey()),
            &[&payer],
            svm.inner.svm.latest_blockhash(),
        );
        svm.inner
            .send_transaction(transaction)
            .map(|meta| meta.return_data.data)
            .map_err(|failed| format!("{:?}, logs: {:?}", failed.err, failed.meta.logs))
    })
}

fn hawkeye_margin(locker: &SurfnetSvmLocker, graph: &PhoenixMainnetGraph) -> MarginView {
    try_hawkeye_margin(locker, graph)
        .unwrap_or_else(|e| panic!("Hawkeye margin view failed for {}: {e}", graph.trader))
}

fn try_hawkeye_margin(
    locker: &SurfnetSvmLocker,
    graph: &PhoenixMainnetGraph,
) -> Result<MarginView, String> {
    let data = try_hawkeye_view(locker, graph, VIEW_MARGIN, &[graph.trader])?;
    MarginView::from_return_data(&data).map_err(|e| e.to_string())
}

fn hawkeye_bbo_for_market(
    graph: &PhoenixMainnetGraph,
    locker: &SurfnetSvmLocker,
    orderbook: Pubkey,
    spline: Pubkey,
) -> BboView {
    let data = hawkeye_view(locker, graph, VIEW_BBO, &[orderbook, spline]);
    BboView::from_return_data(&data).unwrap()
}

fn phoenix_override(
    template_id: &str,
    account: Pubkey,
    values: &[(&str, &str)],
) -> surfpool_types::OverrideInstance {
    surfpool_types::OverrideInstance::new(
        template_id.to_string(),
        0,
        surfpool_types::AccountAddress::Pubkey(account.to_string()),
    )
    .with_values(
        values
            .iter()
            .map(|(field, value)| (field.to_string(), serde_json::Value::from(*value)))
            .collect(),
    )
}

/// `phoenix-trader-cancel-orders` for `trader` on `symbol`, or on every market, which the template
/// takes as values; its own account is the PerpAssetMap.
fn cancel_orders(trader: Pubkey, symbol: Option<&str>) -> surfpool_types::OverrideInstance {
    let trader = trader.to_string();
    phoenix_override(
        "phoenix-trader-cancel-orders",
        PHOENIX_PERP_ASSET_MAP,
        &[
            ("trader", trader.as_str()),
            ("symbol", symbol.unwrap_or("")),
        ],
    )
}

/// `phoenix-trader-collateral` bringing `trader`'s effective collateral to `quote_lots`, which the
/// template takes in USDC.
fn set_collateral(trader: Pubkey, quote_lots: i64) -> surfpool_types::OverrideInstance {
    let sign = if quote_lots < 0 { "-" } else { "" };
    let lots = quote_lots.unsigned_abs();
    let usdc = format!("{sign}{}.{:06}", lots / 1_000_000, lots % 1_000_000);
    phoenix_override(
        "phoenix-trader-collateral",
        trader,
        &[("effective_collateral_usdc", usdc.as_str())],
    )
}

/// `phoenix-market-move` of `symbol` to `ticks`, then the `phoenix-market-uncross` that matches the
/// resting orders the move crossed.
fn move_and_uncross(symbol: &str, ticks: u64) -> [surfpool_types::OverrideInstance; 2] {
    let ticks = ticks.to_string();
    [
        phoenix_override(
            "phoenix-market-move",
            PHOENIX_PERP_ASSET_MAP,
            &[("symbol", symbol), ("target_ticks", ticks.as_str())],
        ),
        phoenix_override(
            "phoenix-market-uncross",
            PHOENIX_PERP_ASSET_MAP,
            &[("symbol", symbol)],
        ),
    ]
}

/// A market move reprices the oracle readings and the makers' quotes and leaves the resting orders
/// where they are; the uncross after it matches the ones the move crossed, so the book quotes
/// around the target.
#[tokio::test(flavor = "multi_thread")]
async fn a_market_move_reprices_the_oracles_and_the_book_together() {
    let (locker, graph) = phoenix_behavior_locker().await;
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let resting = |orderbook: &Pubkey| {
        let book = locker
            .with_svm_reader(|svm| svm.get_account(orderbook))
            .unwrap()
            .unwrap();
        let book = Orderbook::try_from_account_bytes(&book.data).unwrap();
        let prices = |orders: phoenix_rise_accounts::orderbook::OrderbookSideIter<'_>| {
            orders
                .map(|order| order.price_in_ticks().as_inner())
                .collect::<Vec<_>>()
        };
        (prices(book.bid_orders()), prices(book.ask_orders()))
    };

    for (symbol, orderbook, spline) in graph.markets.clone() {
        let before = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
        let target = before.mark_price_ticks * 93 / 100;
        let map_before = locker
            .with_svm_reader(|svm| svm.get_account(&graph.perp_asset_map))
            .unwrap();
        let orders_before = resting(&orderbook);

        let writes = {
            let mut svm = locker.0.write().await;
            move_market(&mut svm, &remote, &symbol, target)
                .await
                .unwrap_or_else(|e| panic!("{symbol}: {e}"))
        };
        assert_eq!(
            locker
                .with_svm_reader(|svm| svm.get_account(&graph.perp_asset_map))
                .unwrap(),
            map_before,
            "{symbol}: the move runs on a copy of the local VM"
        );
        let written: Vec<Pubkey> = writes.iter().map(|(pubkey, _)| *pubkey).collect();
        assert!(
            written.contains(&graph.perp_asset_map) && written.contains(&spline),
            "{symbol}: the oracles and the splines move together, wrote {written:?}"
        );
        apply(&locker, writes).await;
        assert_eq!(
            resting(&orderbook),
            orders_before,
            "{symbol}: the move alone leaves the resting orders where they are"
        );

        let writes = {
            let mut svm = locker.0.write().await;
            uncross_market(&mut svm, &remote, &symbol)
                .await
                .unwrap_or_else(|e| panic!("{symbol}: {e}"))
        };
        apply(&locker, writes).await;
        let after = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
        assert_eq!(
            after.index_price_ticks, target,
            "{symbol}: the index is the oracle reports"
        );
        // The mark also weighs in the book, which now quotes around the target.
        assert!(
            after.mark_price_ticks.abs_diff(target) <= (target / 1_000).max(2),
            "{symbol}: the mark follows the oracles and the book to the target"
        );
        assert!(
            after.best_bid_ticks < after.best_ask_ticks,
            "{symbol}: resting orders the move crossed are matched"
        );
        let band = target / 100;
        assert!(
            after.best_bid_ticks + band >= target && after.best_ask_ticks <= target + band,
            "{symbol}: the makers quote around the new price"
        );

        let uncrossed = resting(&orderbook);
        let writes = {
            let mut svm = locker.0.write().await;
            uncross_market(&mut svm, &remote, &symbol)
                .await
                .unwrap_or_else(|e| panic!("{symbol}: {e}"))
        };
        apply(&locker, writes).await;
        assert_eq!(
            resting(&orderbook),
            uncrossed,
            "{symbol}: an uncross on a book that is not crossed matches nothing"
        );
    }
}

/// The oracle price template moves only the oracle readings, to the ticks given or by a percentage
/// of the mark; the book and the makers' quotes stay as they were.
#[tokio::test(flavor = "multi_thread")]
async fn an_oracle_price_override_moves_the_oracles_and_leaves_the_book() {
    let (locker, graph) = phoenix_behavior_locker().await;
    let remote = Some((client(), CommitmentConfig::confirmed()));
    // The maintenance every Phoenix override runs first, so the book and splines compared below
    // change only through the template.
    {
        let mut svm = locker.0.write().await;
        keep_markets_usable(&mut svm, &remote, graph.clock.slot).await;
    }
    let account = |address| locker.with_svm_reader(|svm| local_account(svm, &address).unwrap());

    for (symbol, orderbook, spline) in graph.markets.clone() {
        let before = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
        let (book, splines) = (account(orderbook), account(spline));
        let target = before.mark_price_ticks * 93 / 100;
        let ticks = [
            ("symbol", symbol.clone()),
            ("target_ticks", target.to_string()),
        ];
        configure(
            &locker,
            "phoenix-oracle-price",
            graph.perp_asset_map,
            &ticks,
        )
        .await
        .unwrap_or_else(|e| panic!("{symbol}: {e}"));

        let after = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
        assert_eq!(
            after.index_price_ticks, target,
            "{symbol}: the oracles report the target"
        );
        assert_eq!(
            (after.best_bid_ticks, after.best_ask_ticks),
            (before.best_bid_ticks, before.best_ask_ticks),
            "{symbol}: the book keeps its prices"
        );
        assert!(
            account(orderbook) == book && account(spline) == splines,
            "{symbol}: the order book and the makers' splines are not written"
        );

        let map = account(graph.perp_asset_map);
        let mark = Market::find(&graph.perp_asset_map, &map.data, &symbol)
            .unwrap()
            .mark_ticks;
        let percent = [
            ("symbol", symbol.clone()),
            ("change_percent", "-2.5".to_string()),
        ];
        configure(
            &locker,
            "phoenix-oracle-price",
            graph.perp_asset_map,
            &percent,
        )
        .await
        .unwrap_or_else(|e| panic!("{symbol}: {e}"));
        // Within a tick: the template rounds a float.
        let index = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline).index_price_ticks;
        assert!(
            index.abs_diff(mark * 975 / 1_000) <= 1,
            "{symbol}: a percentage is taken from the mark, {index} from {mark}"
        );
    }
}

/// A move leaves the resting bids above the new price crossed, and one uncross crank matches at most
/// 64 of them, so `phoenix-market-uncross` cranks until the book is uncrossed. The test rests its own
/// bids, so it holds however few the mainnet book has.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_past_more_resting_bids_than_one_crank_matches_uncrosses_the_book() {
    let (locker, graph) = phoenix_behavior_locker().await;
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let (symbol, orderbook, spline) = graph.markets[0].clone();
    let maker = LocalTrader::create(&locker, 10_000).await.unwrap();
    for _ in 0..81 {
        maker
            .place_limit_order(&locker, &symbol, 10, 1)
            .await
            .unwrap();
    }
    let bids_from = |price: u64| {
        let book = locker
            .with_svm_reader(|svm| svm.get_account(&orderbook))
            .unwrap()
            .unwrap();
        Orderbook::try_from_account_bytes(&book.data)
            .unwrap()
            .bid_orders()
            .filter(|bid| bid.price_in_ticks().as_inner() >= price)
            .count()
    };
    let mut bids: Vec<u64> = {
        let book = locker
            .with_svm_reader(|svm| svm.get_account(&orderbook))
            .unwrap()
            .unwrap();
        Orderbook::try_from_account_bytes(&book.data)
            .unwrap()
            .bid_orders()
            .map(|bid| bid.price_in_ticks().as_inner())
            .collect()
    };
    bids.sort_unstable_by(|a, b| b.cmp(a));
    // 2% below the 81st best bid, so the re-centred splines ask below at least 81 resting bids.
    let target = bids[80] * 98 / 100;

    let writes = {
        let mut svm = locker.0.write().await;
        move_market(&mut svm, &remote, &symbol, target)
            .await
            .unwrap_or_else(|e| panic!("{symbol}: {e}"))
    };
    apply(&locker, writes).await;
    let moved = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
    assert!(
        moved.crossed(),
        "{symbol}: the move alone leaves the bids above {target} crossed: {moved:?}"
    );
    // Bids between the target and the makers' new ask are not crossed and stay.
    let crossed = bids_from(moved.best_ask_ticks);
    assert!(
        crossed > 64,
        "{symbol}: {crossed} bids rest at or above the new ask, more than one crank matches: {moved:?}"
    );

    let writes = {
        let mut svm = locker.0.write().await;
        uncross_market(&mut svm, &remote, &symbol)
            .await
            .unwrap_or_else(|e| panic!("{symbol}: {e}"))
    };
    apply(&locker, writes).await;
    let after = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
    assert!(
        after.best_bid_ticks < after.best_ask_ticks,
        "{symbol}: the book is uncrossed at {target} ticks: {after:?}"
    );
    let matched = crossed - bids_from(moved.best_ask_ticks);
    assert!(
        matched > 64,
        "{symbol}: the cranks matched {matched} of the {crossed} crossed bids, more than one crank does"
    );
}

/// A one-lot market buy by `trader` in `symbol`, run on a copy of the test VM; it shows whether
/// Phoenix lets the trader place market orders there.
/// The market `symbol` in the surfnet of `locker`, loaded from mainnet when it is missing.
async fn market_context(locker: &SurfnetSvmLocker, symbol: &str) -> SurfpoolResult<MarketContext> {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let mut svm = locker.0.write().await;
    MarketContext::load(&mut svm, &remote, symbol).await
}

async fn buy_one_lot(
    locker: &SurfnetSvmLocker,
    trader: Pubkey,
    symbol: &str,
) -> SurfpoolResult<Vec<(Pubkey, Account)>> {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let mut svm = locker.0.write().await;
    let market = MarketContext::load(&mut svm, &remote, symbol).await?;
    let header = TraderHeader::try_read_from_account_bytes(&local_account(&svm, &trader)?.data)
        .expect("a Phoenix Trader");
    let wallet = Pubkey::new_from_array(header.authority);
    run_instructions(&svm, &[market_order(&market, wallet, trader, 1)?])
}

/// The accounts of an order `trader` places in the market of `context`, signed by its `wallet`.
fn order_accounts(
    context: &MarketContext,
    wallet: Pubkey,
    trader: Pubkey,
) -> [(&'static str, Pubkey); 10] {
    [
        ("phoenixProgram", PHOENIX_PROGRAM_ID),
        ("phoenixLogAuthority", log_authority()),
        ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
        ("traderWallet", wallet),
        ("traderAccount", trader),
        ("perpAssetMap", context.exchange.perp_asset_map),
        ("globalTraderIndex", context.exchange.global_trader_index),
        ("activeTraderBuffer", context.exchange.active_trader_buffer),
        ("orderbook", context.market.orderbook),
        ("splines", context.market.splines),
    ]
}

/// A market order of `lots`, a buy when positive and a sell when negative, which fills at once.
fn market_order(
    context: &MarketContext,
    wallet: Pubkey,
    trader: Pubkey,
    lots: i64,
) -> SurfpoolResult<Instruction> {
    let side = if lots > 0 { "Bid" } else { "Ask" };
    let client_order_id = [0_u8; 16];
    phoenix_instruction(
        "PlaceMarketOrder",
        &order_accounts(context, wallet, trader),
        &serde_json::json!({
            "orderPacket": {
                "kind": {
                    "ImmediateOrCancel": {
                        "side": { side: null },
                        "priceInTicks": null,
                        "numBaseLots": { "inner": lots.unsigned_abs() },
                        "numQuoteLots": null,
                        "minBaseLotsToFill": { "inner": lots.unsigned_abs() },
                        "minQuoteLotsToFill": { "inner": 0 },
                        "selfTradeBehavior": { "DecrementTake": null },
                        "matchLimit": null,
                        "clientOrderId": client_order_id,
                        "lastValidSlot": null,
                        "orderFlags": { "flags": 0 },
                        "cancelExisting": false,
                    }
                }
            }
        }),
    )
}

/// A Trader a new wallet opens in the local VM, as a user opens one on mainnet: registered, then
/// granted every capability by the risk authority, which unfreezes it, and funded with a deposit.
#[derive(Clone, Copy)]
struct LocalTrader {
    wallet: Pubkey,
    account: Pubkey,
}

impl LocalTrader {
    /// A trader with `usdc` of collateral, no positions and no orders.
    async fn create(locker: &SurfnetSvmLocker, usdc: u64) -> SurfpoolResult<Self> {
        let wallet = Keypair::new().pubkey();
        let account = Pubkey::find_program_address(
            &[b"trader", wallet.as_ref(), &[0, 0]],
            &PHOENIX_PROGRAM_ID,
        )
        .0;
        let remote = Some((client(), CommitmentConfig::confirmed()));
        let exchange = {
            let mut svm = locker.0.write().await;
            Exchange::load(&mut svm, &remote).await?
        };
        let mint = Pubkey::new_from_array(exchange.config.canonical_token_mint_key());
        let token_account = get_associated_token_address(&wallet, &mint);
        // A USDC token unit is a quote lot.
        let amount = usdc * 1_000_000;
        let mut data = vec![0; spl_token_interface::state::Account::LEN];
        spl_token_interface::state::Account {
            mint,
            owner: wallet,
            amount,
            state: spl_token_interface::state::AccountState::Initialized,
            ..Default::default()
        }
        .pack_into_slice(&mut data);
        locker.with_svm_writer(|svm| {
            svm.inner.airdrop(&wallet, 10_000_000_000).unwrap();
            let lamports = svm.inner.minimum_balance_for_rent_exemption(data.len());
            svm.set_account(
                &token_account,
                Account {
                    lamports,
                    data,
                    owner: spl_token_interface::ID,
                    executable: false,
                    rent_epoch: 0,
                },
            )
        })?;

        let risk = Pubkey::new_from_array(exchange.config.risk_authority());
        let toggles = [
            "PlaceLimitOrder",
            "PlaceMarketOrder",
            "RiskIncreasingTrade",
            "RiskReducingTrade",
            "DepositCollateral",
            "WithdrawCollateral",
        ]
        .map(|target| serde_json::json!({ "target": { target: null }, "enable": true }));
        let instructions = [
            phoenix_instruction(
                "RegisterTrader",
                &[
                    ("phoenixProgram", PHOENIX_PROGRAM_ID),
                    ("phoenixLogAuthority", log_authority()),
                    ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
                    ("payer", wallet),
                    ("traderWallet", wallet),
                    ("traderAccount", account),
                    ("systemProgram", solana_sdk_ids::system_program::id()),
                ],
                &serde_json::json!({
                    "params": {
                        "maxPositions": 32,
                        "traderPreferenceBits": 0,
                        "traderPdaIndex": 0,
                        "traderSubaccountIndex": 0,
                    }
                }),
            )?,
            phoenix_instruction(
                "SetTraderCapability",
                &[
                    ("phoenixProgram", PHOENIX_PROGRAM_ID),
                    ("phoenixLogAuthority", log_authority()),
                    ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
                    ("authority", risk),
                    ("maybePermissionAccount", risk),
                    ("traderAccount", account),
                    ("globalTraderIndex", exchange.global_trader_index),
                    ("activeTraderBuffer", exchange.active_trader_buffer),
                ],
                &serde_json::json!({ "params": { "toggles": toggles } }),
            )?,
            phoenix_instruction(
                "DepositFunds",
                &[
                    ("phoenixProgram", PHOENIX_PROGRAM_ID),
                    ("phoenixLogAuthority", log_authority()),
                    ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
                    ("traderWallet", wallet),
                    ("traderTokenAccount", token_account),
                    ("traderAccount", account),
                    (
                        "globalVault",
                        Pubkey::new_from_array(exchange.config.global_vault_key()),
                    ),
                    ("tokenProgram", spl_token_interface::ID),
                    ("globalTraderIndex", exchange.global_trader_index),
                    ("activeTraderBuffer", exchange.active_trader_buffer),
                ],
                &serde_json::json!({ "params": { "amount": amount } }),
            )?,
        ];
        let writes = locker.with_svm_reader(|svm| run_instructions(svm, &instructions))?;
        apply(locker, writes).await;
        Ok(Self { wallet, account })
    }

    /// A market order of `lots` in `symbol`, a buy when positive and a sell when negative, which
    /// opens or changes the trader's position there.
    async fn place_market_order(
        &self,
        locker: &SurfnetSvmLocker,
        symbol: &str,
        lots: i64,
    ) -> SurfpoolResult<()> {
        let context = market_context(locker, symbol).await?;
        let order = market_order(&context, self.wallet, self.account, lots)?;
        let writes = locker.with_svm_reader(|svm| run_instructions(svm, &[order]))?;
        apply(locker, writes).await;
        Ok(())
    }

    /// A PostOnly order of `lots` in `symbol`, which rests `away_percent` from the mark: a bid below
    /// it when positive, an ask above it when negative. The first resting order makes the trader
    /// hot, in Phoenix's index.
    async fn place_limit_order(
        &self,
        locker: &SurfnetSvmLocker,
        symbol: &str,
        lots: i64,
        away_percent: u64,
    ) -> SurfpoolResult<()> {
        let context = market_context(locker, symbol).await?;
        let mark = context.market.mark_ticks;
        let (side, price) = if lots > 0 {
            ("Bid", mark - mark * away_percent / 100)
        } else {
            ("Ask", mark + mark * away_percent / 100)
        };
        let client_order_id = [0_u8; 16];
        let order = phoenix_instruction(
            "PlaceLimitOrder",
            &order_accounts(&context, self.wallet, self.account),
            &serde_json::json!({
                "orderPacket": {
                    "kind": {
                        "PostOnly": {
                            "side": { side: null },
                            "priceInTicks": { "inner": price },
                            "numBaseLots": { "inner": lots.unsigned_abs() },
                            "clientOrderId": client_order_id,
                            "slide": false,
                            "lastValidSlot": null,
                            "orderFlags": { "flags": 0 },
                            "cancelExisting": false,
                        }
                    }
                }
            }),
        )?;
        let writes = locker.with_svm_reader(|svm| run_instructions(svm, &[order]))?;
        apply(locker, writes).await;
        Ok(())
    }
}

/// Plays a scenario of `overrides`, in this order, at `slot` through the materializer.
async fn play(
    locker: &SurfnetSvmLocker,
    slot: u64,
    overrides: Vec<surfpool_types::OverrideInstance>,
) {
    let mut scenario = surfpool_types::Scenario::new("play".to_string(), "play".to_string());
    for instance in overrides {
        scenario.add_override(instance);
    }
    locker.register_scenario(scenario, Some(slot)).unwrap();
    locker
        .materialize_overrides_for_slot(&Some((client(), CommitmentConfig::confirmed())), slot)
        .await
        .unwrap();
}

/// Runs a template through the Phoenix dispatch the materializer calls and applies its writes,
/// returning the program's refusal when there is one.
async fn configure(
    locker: &SurfnetSvmLocker,
    template_id: &str,
    account: Pubkey,
    values: &[(&str, String)],
) -> Result<(), String> {
    let values: std::collections::HashMap<String, serde_json::Value> = values
        .iter()
        .map(|(field, value)| (field.to_string(), serde_json::json!(value)))
        .collect();
    let mut svm = locker.0.write().await;
    let target = svm.inner.get_account(&account).unwrap().unwrap_or_default();
    let writes =
        crate::scenarios::protocols::phoenix_eternal::v1::state_builder::prepare_phoenix_override(
            &mut svm,
            template_id,
            &account,
            &target,
            &values,
            &Some((client(), CommitmentConfig::confirmed())),
            0,
        )
        .await
        .map_err(|e| format!("{template_id}: {e}"))?
        .unwrap_or_default();
    for (pubkey, written) in writes {
        svm.set_account(&pubkey, written).unwrap();
    }
    Ok(())
}

fn sol(field: &'static str, value: String) -> Vec<(&'static str, String)> {
    vec![("symbol", "SOL".to_string()), (field, value)]
}

fn sol_metadata(
    locker: &SurfnetSvmLocker,
    graph: &PhoenixMainnetGraph,
) -> phoenix_rise_accounts::perp_asset_map::PerpAssetMetadata {
    let map = locker
        .with_svm_reader(|svm| svm.get_account(&graph.perp_asset_map))
        .unwrap()
        .unwrap();
    PerpAssetMap::try_from_account_bytes(&map.data)
        .unwrap()
        .find_by_symbol("SOL")
        .unwrap()
        .unwrap()
        .metadata
}

#[tokio::test(flavor = "multi_thread")]
async fn market_and_exchange_configuration_reaches_the_accounts_phoenix_reads() {
    let (locker, graph) = phoenix_behavior_locker().await;
    let (_, orderbook, _) = graph.markets[0].clone();
    let before = sol_metadata(&locker, &graph);
    let slot = graph.clock.slot;

    // Studio's risk factor preset sends only the maintenance factor; the others, left out or
    // empty, keep their values.
    play(
        &locker,
        slot,
        vec![phoenix_override(
            "phoenix-market-risk-factors",
            graph.perp_asset_map,
            &[
                ("symbol", "SOL"),
                ("maintenanceRiskFactor", "7000"),
                ("backstopRiskFactor", ""),
            ],
        )],
    )
    .await;
    let [_, backstop, high_risk] = before.risk_params().risk_factors;
    assert_eq!(
        sol_metadata(&locker, &graph).risk_params().risk_factors,
        [7000, backstop, high_risk],
        "the risk authority set SOL's factors"
    );

    configure(
        &locker,
        "phoenix-market-cancel-risk-factor",
        graph.perp_asset_map,
        &sol("cancelOrderRiskFactor", "8000".into()),
    )
    .await
    .unwrap();
    assert_eq!(
        sol_metadata(&locker, &graph)
            .risk_params()
            .cancel_order_risk_factor,
        8000
    );

    configure(
        &locker,
        "phoenix-market-max-liquidation-size",
        graph.perp_asset_map,
        &sol("maxLiquidationSize", "123456".into()),
    )
    .await
    .unwrap();
    assert_eq!(
        sol_metadata(&locker, &graph)
            .risk_params()
            .max_liquidation_size
            .as_inner(),
        123456
    );

    let cap = before.open_interest_params().open_interest_cap.as_inner() * 2;
    configure(
        &locker,
        "phoenix-market-open-interest-cap",
        graph.perp_asset_map,
        &sol("openInterestCap", cap.to_string()),
    )
    .await
    .unwrap();
    assert_eq!(
        sol_metadata(&locker, &graph)
            .open_interest_params()
            .open_interest_cap
            .as_inner(),
        cap
    );

    let max_rate = before.funding_accumulator().max_funding_rate.as_inner() / 2;
    configure(
        &locker,
        "phoenix-market-funding",
        graph.perp_asset_map,
        &sol("maxFundingRate", max_rate.to_string()),
    )
    .await
    .unwrap();
    let funding = *sol_metadata(&locker, &graph).funding_accumulator();
    assert_eq!(funding.max_funding_rate.as_inner(), max_rate);
    assert_eq!(
        funding.funding_period_seconds,
        before.funding_accumulator().funding_period_seconds,
        "a funding field left out keeps its value"
    );

    let mut clamp = sol("fundingClampCenter", "150".to_string());
    clamp.push(("fundingClampBandRadius", "25".to_string()));
    clamp.push(("fundingDivisor", "3".to_string()));
    configure(
        &locker,
        "phoenix-market-funding",
        graph.perp_asset_map,
        &clamp,
    )
    .await
    .unwrap();
    let funding = *sol_metadata(&locker, &graph).funding_accumulator();
    // Phoenix keeps the divisor, clamp center and clamp band radius right after `flags`, in the
    // bytes this release of the accounts crate still calls padding.
    let bytes = bytemuck::bytes_of(&funding);
    let options = &bytes[bytes.len() - 15..];
    assert_eq!(
        (
            options[0],
            u16::from_le_bytes([options[1], options[2]]),
            u16::from_le_bytes([options[3], options[4]]),
        ),
        (3, 150, 25),
        "the divisor, clamp center and clamp band radius Phoenix reads"
    );
    assert_eq!(funding.max_funding_rate.as_inner(), max_rate);

    configure(
        &locker,
        "phoenix-market-fees",
        graph.perp_asset_map,
        &[
            ("symbol", "SOL".to_string()),
            ("defaultTakerFeeMicro", "1000".to_string()),
            ("defaultMakerFeeMicro", "-50".to_string()),
        ],
    )
    .await
    .unwrap();
    let book = locker
        .with_svm_reader(|svm| svm.get_account(&orderbook))
        .unwrap()
        .unwrap();
    let header = phoenix_rise_accounts::orderbook::Orderbook::try_from_account_bytes(&book.data)
        .unwrap()
        .header;
    assert_eq!(
        (
            header.default_taker_fee_micro(),
            header.default_maker_fee_micro()
        ),
        (1000, -50)
    );

    let global =
        GlobalConfig::try_from_account_bytes(&graph.account(&PHOENIX_GLOBAL_CONFIG).data).unwrap();
    let queue = Pubkey::new_from_array(global.withdraw_queue_key());
    configure(
        &locker,
        "phoenix-withdraw-limits",
        queue,
        &[
            ("maxBudget", "1000000000".to_string()),
            ("replenishAmountPerSlot", "0".to_string()),
        ],
    )
    .await
    .unwrap();
    configure(
        &locker,
        "phoenix-withdraw-parameters",
        queue,
        &[
            ("depositCooldownPeriodInSlots", "300".to_string()),
            ("withdrawalFee", "1000000".to_string()),
            ("enqueueingFee", "2000000".to_string()),
        ],
    )
    .await
    .unwrap();
    let queue_account = locker
        .with_svm_reader(|svm| svm.get_account(&queue))
        .unwrap()
        .unwrap();
    let queue_header =
        phoenix_rise_accounts::withdraw_queue::WithdrawQueueHeader::try_from_account_bytes(
            &queue_account.data,
        )
        .unwrap();
    assert_eq!(
        (
            queue_header.withdraw_throttle().max_budget().as_inner(),
            queue_header
                .withdraw_throttle()
                .replenish_amount_per_slot()
                .as_inner(),
            queue_header.withdrawal_fee().as_inner(),
            queue_header.enqueueing_fee().as_inner(),
        ),
        (1_000_000_000, 0, 1_000_000, 2_000_000)
    );
    let global_data = || {
        locker
            .with_svm_reader(|svm| svm.get_account(&PHOENIX_GLOBAL_CONFIG))
            .unwrap()
            .unwrap()
            .data
    };
    assert_eq!(
        GlobalConfig::try_from_account_bytes(&global_data())
            .unwrap()
            .deposit_cooldown_period_in_slots(),
        300
    );

    play(
        &locker,
        slot + 1,
        vec![phoenix_override(
            "phoenix-market-status",
            graph.perp_asset_map,
            &[("symbol", "SOL"), ("nextMarketStatus", "Paused")],
        )],
    )
    .await;
    let refused = buy_one_lot(&locker, graph.trader, "SOL")
        .await
        .expect_err("a paused SOL market refuses a market order")
        .to_string();
    assert!(
        refused.contains("Market status Paused does not satisfy"),
        "{refused}"
    );

    let global_before = global_data();
    play(
        &locker,
        slot + 2,
        vec![phoenix_override(
            "phoenix-exchange-status",
            PHOENIX_GLOBAL_CONFIG,
            &[("maintenance", "true")],
        )],
    )
    .await;
    assert_ne!(
        global_data(),
        global_before,
        "the root authority switched a status flag"
    );
}

/// Sends a keeper's liquidation of `trader`'s position in `symbol`, as much as the market allows in
/// one go and at most 10% through the mark, like the keepers on mainnet. It is a real transaction,
/// signed by a funded keeper, with signatures checked as on any surfnet.
async fn send_liquidation(
    locker: &SurfnetSvmLocker,
    trader: Pubkey,
    symbol: &str,
    long: bool,
) -> Result<(), String> {
    let context = market_context(locker, symbol)
        .await
        .map_err(|e| format!("{symbol}: {e}"))?;
    let keeper = Keypair::new();
    let mark = context.market.mark_ticks;
    let limit = if long {
        mark - mark / 10
    } else {
        mark + mark / 10
    };
    let mint = Pubkey::new_from_array(context.exchange.config.canonical_token_mint_key());
    let liquidation = phoenix_instruction(
        "LiquidateViaMarketOrder",
        &[
            ("phoenixProgram", PHOENIX_PROGRAM_ID),
            ("phoenixLogAuthority", log_authority()),
            ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
            ("liquidatorWallet", keeper.pubkey()),
            ("liquidatedTrader", trader),
            ("traderAccount", trader),
            ("perpAssetMap", context.exchange.perp_asset_map),
            ("globalTraderIndex", context.exchange.global_trader_index),
            ("activeTraderBuffer", context.exchange.active_trader_buffer),
            ("orderbook", context.market.orderbook),
            ("splines", context.market.splines),
        ],
        &serde_json::json!({
            "params": {
                "assetMint": mint.to_string(),
                "liquidationSize": { "inner": context.market.max_liquidation_size },
                "liquidationPrice": { "inner": limit },
                "fillOrKill": false,
            }
        }),
    )
    .unwrap();
    send_signed(locker, &keeper, liquidation)
}

/// `instruction` in a transaction `signer` signs and pays for, with signature checks on.
fn send_signed(
    locker: &SurfnetSvmLocker,
    signer: &Keypair,
    instruction: Instruction,
) -> Result<(), String> {
    locker.with_svm_writer(|svm| {
        svm.inner.airdrop(&signer.pubkey(), 1_000_000_000).unwrap();
        let transaction = Transaction::new_signed_with_payer(
            &[
                ComputeBudgetInstruction::set_compute_unit_limit(1_400_000),
                instruction,
            ],
            Some(&signer.pubkey()),
            &[signer],
            svm.latest_blockhash(),
        );
        svm.send_transaction(transaction.into(), false, true)
            .map(|_| ())
            .map_err(|failed| format!("{:?}, logs: {:?}", failed.err, failed.meta.logs))
    })
}

/// A keeper's ForceCancelRiskIncreasing of `trader`'s orders in `market`, which Phoenix allows any
/// signer while the trader is liquidatable.
fn force_cancel(
    exchange: &Exchange,
    keeper: Pubkey,
    trader: Pubkey,
    market: &Market,
) -> Instruction {
    phoenix_instruction(
        "ForceCancelRiskIncreasing",
        &[
            ("phoenixProgram", PHOENIX_PROGRAM_ID),
            ("phoenixLogAuthority", log_authority()),
            ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
            ("authority", keeper),
            ("traderAccount", trader),
            ("perpAssetMap", exchange.perp_asset_map),
            ("globalTraderIndex", exchange.global_trader_index),
            ("activeTraderBuffer", exchange.active_trader_buffer),
            ("orderbook", market.orderbook),
            ("splines", market.splines),
        ],
        &serde_json::json!({}),
    )
    .unwrap()
}

async fn apply(locker: &SurfnetSvmLocker, writes: Vec<(Pubkey, Account)>) {
    locker.with_svm_writer(|svm| {
        for (pubkey, account) in writes {
            svm.set_account(&pubkey, account).unwrap();
        }
    });
}

/// The symbols of the markets where Hawkeye reports a position of `trader`, with its base lots.
async fn held_positions(
    locker: &SurfnetSvmLocker,
    remote: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    trader: &Pubkey,
) -> Vec<(String, i64)> {
    let mut svm = locker.0.write().await;
    let exchange = Exchange::load(&mut svm, remote).await.unwrap();
    holdings(&svm, &exchange, trader)
        .unwrap()
        .into_iter()
        .filter(|held| held.base_lots != 0)
        .map(|held| (held.market.symbol, held.base_lots))
        .collect()
}

/// The base lots of `trader`'s position in `symbol`, as Hawkeye reports it; 0 when it has none.
async fn position_lots(
    locker: &SurfnetSvmLocker,
    remote: &Option<(SurfnetRemoteClient, CommitmentConfig)>,
    trader: &Pubkey,
    symbol: &str,
) -> i64 {
    held_positions(locker, remote, trader)
        .await
        .into_iter()
        .find_map(|(held, lots)| (held == symbol).then_some(lots))
        .unwrap_or(0)
}

/// A keeper's liquidation of `trader`'s position of `lots` in `symbol` (see [`send_liquidation`]),
/// which must land and leave a smaller position; `case` names the case in the failures.
async fn liquidate_position(locker: &SurfnetSvmLocker, trader: Pubkey, symbol: &str, case: &str) {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let held = position_lots(locker, &remote, &trader, symbol).await;
    assert_ne!(held, 0, "{case}: no {symbol} position to liquidate");
    send_liquidation(locker, trader, symbol, held > 0)
        .await
        .unwrap_or_else(|e| panic!("{case}: the keeper's liquidation failed: {e}"));
    let left = position_lots(locker, &remote, &trader, symbol).await;
    assert!(left.abs() < held.abs(), "{case}: {symbol} {held} -> {left}");
}

/// Sets the locker's Clock `slots` past the graph's, its time with it, and returns the new slot.
fn advance_slots(locker: &SurfnetSvmLocker, graph: &PhoenixMainnetGraph, slots: u64) -> u64 {
    let mut clock = graph.clock.clone();
    clock.slot += slots;
    clock.unix_timestamp += (slots * 2 / 5) as i64;
    locker.with_svm_writer(|svm| svm.inner.set_sysvar(&clock));
    clock.slot
}

/// `phoenix-trader-collateral` lands the effective collateral exactly on its target: for a hot
/// trader in its index record, with its orders resting, and kept when a cancel later takes it out of
/// the index; and again once it is cold. The target comes from the tool's margin, the trader with its
/// orders canceled.
#[tokio::test(flavor = "multi_thread")]
async fn the_collateral_lands_on_its_target_hot_and_cold() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    // A keeper liquidates right after Play and once longer than any maker's quotes last on their own.
    for delay in [0, 500] {
        let (locker, graph) = phoenix_behavior_locker().await;
        let trader = graph.trader;
        let listed = || {
            let index =
                locker.with_svm_reader(|svm| local_account(svm, &graph.global_trader_index));
            index_trader_state_range(&index.unwrap(), &trader.to_bytes()).is_ok()
        };
        // One liquidation's worth while hot, then every position's worth once cold.
        for (hot, every_position) in [(true, false), (false, true)] {
            let held = {
                let mut svm = locker.0.write().await;
                trader_positions_in(&mut svm, &remote, trader, &[])
                    .await
                    .unwrap()
            };
            assert!(held.refusal.is_none(), "{trader}: {:?}", held.refusal);
            assert_eq!(
                held.hot, hot,
                "{trader}: hot at first, cold after the cancel"
            );
            let view = held.margin;
            let (lower, upper) = if every_position {
                (
                    view.high_risk_margin_quote_lots,
                    view.backstop_margin_quote_lots,
                )
            } else {
                (
                    view.backstop_margin_quote_lots,
                    view.maintenance_margin_quote_lots,
                )
            };
            let target = ((lower + upper) / 2) as i64;
            play(
                &locker,
                graph.clock.slot,
                vec![set_collateral(trader, target)],
            )
            .await;
            let prepared = hawkeye_margin(&locker, &graph);
            assert_eq!(
                prepared.effective_collateral_quote_lots, target,
                "{trader} (hot: {hot}): Play lands on the target"
            );
            assert_eq!(
                prepared.is_liquidatable, 1,
                "{trader}: liquidatable after Play"
            );
            if hot {
                assert!(
                    listed(),
                    "{trader}: the collateral alone leaves it in the index"
                );
                // Phoenix carries the record to the Trader account. The cancel touches the markets,
                // which moves the effective collateral a little, as a keeper's instructions do.
                play(&locker, graph.clock.slot, vec![cancel_orders(trader, None)]).await;
                assert!(!listed(), "{trader}: the cancel takes it out of the index");
                let kept = hawkeye_margin(&locker, &graph).effective_collateral_quote_lots;
                let band = view.maintenance_margin_quote_lots - view.backstop_margin_quote_lots;
                assert!(
                    kept.abs_diff(target) <= band / 20,
                    "{trader}: the cancel keeps the collateral written while hot: {kept} from {target}"
                );
            }
        }

        let index = locker.with_svm_reader(|svm| local_account(svm, &graph.global_trader_index));
        assert!(index_trader_state_range(&index.unwrap(), &trader.to_bytes()).is_err());

        advance_slots(&locker, &graph, delay);
        let (symbol, _) = held_positions(&locker, &remote, &trader).await.remove(0);
        liquidate_position(&locker, trader, &symbol, &format!("{trader} +{delay}")).await;
    }
}

/// A trader that left Phoenix's index upstream after the local VM copied the index, its account
/// copied only then, is cold in its account while the local index still lists it.
/// `phoenix-trader-collateral` lands on its target there, a cancel keeps it, and a keeper
/// liquidates the trader.
#[tokio::test(flavor = "multi_thread")]
async fn the_collateral_lands_on_a_trader_whose_account_went_cold_after_the_index_was_copied() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let (locker, graph) = phoenix_behavior_locker().await;
    let trader = graph.trader;
    let listed = || {
        let index = locker.with_svm_reader(|svm| local_account(svm, &graph.global_trader_index));
        index_trader_state_range(&index.unwrap(), &trader.to_bytes()).is_ok()
    };
    let hot = || {
        let account = locker.with_svm_reader(|svm| svm.get_account(&trader));
        TraderHeader::try_read_from_account_bytes(&account.unwrap().unwrap().data)
            .unwrap()
            .trader_state
            .is_hot()
    };
    // Phoenix's own cancel takes the trader out of its index, then every other account goes back
    // to before it: the account copied after the trader left, the index before.
    let mut others: Vec<Pubkey> = graph
        .accounts
        .iter()
        .map(|(key, _)| *key)
        .chain(
            graph
                .markets
                .iter()
                .flat_map(|(_, book, spline)| [*book, *spline]),
        )
        .filter(|key| *key != trader)
        .collect();
    others.sort();
    others.dedup();
    let before: Vec<(Pubkey, Account)> = locker.with_svm_reader(|svm| {
        others
            .iter()
            .filter_map(|key| svm.get_account(key).unwrap().map(|account| (*key, account)))
            .collect()
    });
    play(&locker, graph.clock.slot, vec![cancel_orders(trader, None)]).await;
    apply(&locker, before).await;
    assert!(
        listed() && !hot(),
        "{trader}: listed in the index, cold in its account"
    );

    let held = {
        let mut svm = locker.0.write().await;
        trader_positions_in(&mut svm, &remote, trader, &[])
            .await
            .unwrap()
    };
    assert!(held.refusal.is_none(), "{trader}: {:?}", held.refusal);
    let view = held.margin;
    let target =
        ((view.backstop_margin_quote_lots + view.maintenance_margin_quote_lots) / 2) as i64;
    play(
        &locker,
        graph.clock.slot,
        vec![set_collateral(trader, target)],
    )
    .await;
    let prepared = hawkeye_margin(&locker, &graph);
    assert_eq!(
        prepared.effective_collateral_quote_lots, target,
        "{trader}: Play lands on the target"
    );
    assert_eq!(
        prepared.is_liquidatable, 1,
        "{trader}: liquidatable after Play"
    );
    assert!(
        listed() && hot(),
        "{trader}: hot again, as the index lists it"
    );

    // The cancel copies the index record, which holds the collateral, to the account.
    play(&locker, graph.clock.slot, vec![cancel_orders(trader, None)]).await;
    assert!(!listed(), "{trader}: the cancel takes it out of the index");
    let kept = hawkeye_margin(&locker, &graph).effective_collateral_quote_lots;
    let band = view.maintenance_margin_quote_lots - view.backstop_margin_quote_lots;
    assert!(
        kept.abs_diff(target) <= band / 20,
        "{trader}: the cancel keeps the collateral: {kept} from {target}"
    );
    let (symbol, _) = held_positions(&locker, &remote, &trader).await.remove(0);
    liquidate_position(&locker, trader, &symbol, &trader.to_string()).await;
}

/// `phoenix-trader-cancel-orders` cancels a hot trader's resting orders on every market, which takes
/// it out of Phoenix's index; its positions stay open. On a cold trader it changes nothing, and a
/// trader the surfnet has not loaded yet is fetched first.
#[tokio::test(flavor = "multi_thread")]
async fn canceling_orders_takes_a_hot_trader_out_of_the_index_and_keeps_its_positions() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let (locker, graph) = phoenix_behavior_locker().await;
    let trader = graph.trader;
    let listed_trader = |trader: Pubkey| {
        let index = locker.with_svm_reader(|svm| local_account(svm, &graph.global_trader_index));
        index_trader_state_range(&index.unwrap(), &trader.to_bytes()).is_ok()
    };
    let listed = || listed_trader(trader);
    let cancel = || vec![cancel_orders(trader, None)];
    assert!(listed(), "{trader}: hot at first");
    let positions = held_positions(&locker, &remote, &trader).await;

    play(&locker, graph.clock.slot, cancel()).await;
    assert!(!listed(), "{trader}: the cancel takes it out of the index");
    assert_eq!(
        held_positions(&locker, &remote, &trader).await,
        positions,
        "{trader}: positions stay open"
    );
    let order_only = {
        let mut svm = locker.0.write().await;
        let exchange = Exchange::load(&mut svm, &remote).await.unwrap();
        holdings(&svm, &exchange, &trader)
            .unwrap()
            .into_iter()
            .filter(|held| held.base_lots == 0)
            .count()
    };
    assert_eq!(
        order_only, 0,
        "{trader}: no market is left with resting orders alone"
    );
    let canceled = hawkeye_margin(&locker, &graph);

    play(&locker, graph.clock.slot, cancel()).await;
    let again = hawkeye_margin(&locker, &graph);
    assert_eq!(
        (
            again.effective_collateral_quote_lots,
            again.maintenance_margin_quote_lots,
        ),
        (
            canceled.effective_collateral_quote_lots,
            canceled.maintenance_margin_quote_lots,
        ),
        "{trader}: cold, a second cancel changes nothing"
    );

    // Any hot trader the graph did not copy, other than a spline market maker the cancel refuses.
    let unloaded: Vec<Pubkey> =
        index_trader_state_ranges(graph.account(&graph.global_trader_index))
            .unwrap()
            .into_iter()
            .map(|(other, _)| other)
            .filter(|other| {
                locker.with_svm_reader(|svm| svm.inner.get_account(other).unwrap().is_none())
            })
            .take(5)
            .collect();
    let mut taken_out = None;
    for other in unloaded {
        play(&locker, graph.clock.slot, vec![cancel_orders(other, None)]).await;
        if !listed_trader(other) {
            taken_out = Some(other);
            break;
        }
    }
    assert!(
        taken_out.is_some(),
        "a hot trader the surfnet had not loaded is fetched and taken out of the index"
    );
}

/// `phoenix-trader-cancel-orders` with one market cancels the trader's orders there and leaves its
/// orders on the other markets, and its place in the index, as they were; with several markets
/// separated by commas, it cancels on each, and a repeated or empty entry changes nothing. An
/// unknown market, or a symbol that is not text, refuses the whole override, so nothing is
/// canceled. An empty symbol cancels the rest and takes the trader out of the index.
#[tokio::test(flavor = "multi_thread")]
async fn canceling_orders_on_named_markets_leaves_the_others() {
    let graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    let local = LocalTrader::create(&locker, 10_000).await.unwrap();
    let symbols = ["SOL", "BTC", "ETH", "HYPE"];
    for symbol in symbols {
        local
            .place_limit_order(&locker, symbol, 100, 5)
            .await
            .unwrap();
        local
            .place_limit_order(&locker, symbol, -100, 5)
            .await
            .unwrap();
    }
    let trader = local.account;
    let index = || {
        locker
            .with_svm_reader(|svm| local_account(svm, &graph.global_trader_index))
            .unwrap()
    };
    let listed = || index_trader_state_range(&index(), &trader.to_bytes()).is_ok();

    // Resting orders name their trader by its node in the index, numbered from 1 after the
    // index's 96-byte header in 64-byte nodes, the TraderState 48 bytes into its node.
    let range = index_trader_state_range(&index(), &trader.to_bytes()).unwrap();
    let node = ((range.start - 96 - 48) / 64 + 1) as u32;
    let map = graph.account(&graph.perp_asset_map);
    let orders_of = || {
        symbols.map(|symbol| {
            let orderbook = Market::find(&graph.perp_asset_map, &map.data, symbol)
                .unwrap()
                .orderbook;
            let book = locker
                .with_svm_reader(|svm| local_account(svm, &orderbook))
                .unwrap();
            let book = Orderbook::try_from_account_bytes(&book.data).unwrap();
            let count = book
                .bid_orders()
                .chain(book.ask_orders())
                .filter(|order| {
                    order
                        .order()
                        .trader_position_id()
                        .trader_id()
                        .as_u32_checked()
                        == Some(node)
                })
                .count();
            (symbol, count)
        })
    };
    let placed = [("SOL", 2), ("BTC", 2), ("ETH", 2), ("HYPE", 2)];
    assert_eq!(orders_of(), placed, "{trader}: a bid and an ask on each");

    let unknown = configure(
        &locker,
        "phoenix-trader-cancel-orders",
        graph.perp_asset_map,
        &[
            ("trader", trader.to_string()),
            ("symbol", "SOL, NOT-A-MARKET".to_string()),
        ],
    )
    .await;
    assert!(
        unknown
            .as_ref()
            .is_err_and(|e| e.contains("Phoenix lists no market NOT-A-MARKET")),
        "{unknown:?}"
    );
    play(
        &locker,
        graph.clock.slot,
        vec![cancel_orders(trader, Some("SOL, NOT-A-MARKET"))],
    )
    .await;
    assert_eq!(
        orders_of(),
        placed,
        "{trader}: Play cancels nothing, SOL included"
    );

    let mut as_list = cancel_orders(trader, None);
    as_list
        .values
        .insert("symbol".to_string(), serde_json::json!(["SOL"]));
    play(&locker, graph.clock.slot, vec![as_list]).await;
    assert_eq!(
        orders_of(),
        placed,
        "{trader}: a symbol that is not text cancels nothing"
    );

    play(
        &locker,
        graph.clock.slot,
        vec![cancel_orders(trader, Some("BTC"))],
    )
    .await;
    assert_eq!(
        orders_of(),
        [("SOL", 2), ("BTC", 0), ("ETH", 2), ("HYPE", 2)],
        "{trader}: BTC's orders go, the others stay"
    );
    assert!(
        listed(),
        "{trader}: still in the index with orders on other markets"
    );

    let list = "SOL, , ETH, SOL";
    play(
        &locker,
        graph.clock.slot,
        vec![cancel_orders(trader, Some(list))],
    )
    .await;
    assert_eq!(
        orders_of(),
        [("SOL", 0), ("BTC", 0), ("ETH", 0), ("HYPE", 2)],
        "{trader}: '{list}' cancels on SOL and ETH only"
    );
    assert!(listed(), "{trader}: still in the index with orders on HYPE");

    play(&locker, graph.clock.slot, vec![cancel_orders(trader, None)]).await;
    assert_eq!(
        orders_of(),
        [("SOL", 0), ("BTC", 0), ("ETH", 0), ("HYPE", 0)],
        "{trader}: an empty symbol cancels the rest"
    );
    assert!(
        !listed(),
        "{trader}: with no orders left it leaves the index"
    );
}

/// The margin the tool predicts after a move is the margin Phoenix computes once the move plays,
/// and the collateral set from it leaves the trader for a keeper after moves up to 35%. Without that
/// collateral a big move takes a trader straight past the band below zero, where Phoenix refuses to
/// liquidate it.
#[tokio::test(flavor = "multi_thread")]
async fn the_margin_after_moves_is_the_margin_once_the_moves_play() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let graph = phoenix_mainnet_graph().await;
    let margin_of = |locker: &SurfnetSvmLocker, trader: Pubkey| {
        MarginView::from_return_data(&hawkeye_view(locker, &graph, VIEW_MARGIN, &[trader])).unwrap()
    };
    let mark = |locker: &SurfnetSvmLocker, symbol: &str| {
        let map = locker.with_svm_reader(|svm| local_account(svm, &graph.perp_asset_map));
        Market::find(&graph.perp_asset_map, &map.unwrap().data, symbol)
            .unwrap()
            .mark_ticks
    };
    // About 10x: 1,000 USDC against some 10,000 USDC of SOL long and BTC short, within the 25x and
    // 40x Phoenix opens, so a 20% move against both takes more than the deposit. The bid makes the
    // trader hot.
    let positions = [("SOL", 8_000_i64), ("BTC", -200)];
    let leveraged = {
        let graph = &graph;
        move || async move {
            let locker = phoenix_surfnet(graph).await;
            let trader = LocalTrader::create(&locker, 1_000).await.unwrap();
            for (symbol, lots) in positions {
                trader
                    .place_market_order(&locker, symbol, lots)
                    .await
                    .unwrap();
            }
            trader
                .place_limit_order(&locker, "SOL", 1_000, 5)
                .await
                .unwrap();
            (locker, trader.account)
        }
    };
    let (biggest, biggest_lots) = positions[0];

    for percent in [2_u64, 10, 20, 35] {
        let case = format!("{percent}% against");
        let (locker, trader) = leveraged().await;
        // Every market moves against the trader's position there.
        let moves: Vec<(String, u64)> = positions
            .iter()
            .map(|(symbol, lots)| {
                let factor = if *lots > 0 {
                    100 - percent
                } else {
                    100 + percent
                };
                (symbol.to_string(), mark(&locker, symbol) * factor / 100)
            })
            .collect();
        let predicted = {
            let mut svm = locker.0.write().await;
            trader_positions_in(&mut svm, &remote, trader, &moves)
                .await
                .unwrap_or_else(|e| panic!("{case}: {e}"))
        };
        assert!(
            predicted.hot && predicted.refusal.is_none(),
            "{case}: hot, and the templates take it: {:?}",
            predicted.refusal
        );
        let now = predicted.margin;
        let after = predicted.margin_after_moves.unwrap();
        let band = after.maintenance_margin_quote_lots - after.backstop_margin_quote_lots;
        let target =
            ((after.backstop_margin_quote_lots + after.maintenance_margin_quote_lots) / 2) as i64;
        let cushion = |view: &MarginView| {
            view.effective_collateral_quote_lots - view.maintenance_margin_quote_lots as i64
        };
        assert!(
            cushion(&after) < cushion(&now),
            "{case}: the move pushes the trader toward liquidation"
        );
        let market_moves: Vec<_> = moves
            .iter()
            .flat_map(|(symbol, ticks)| move_and_uncross(symbol, *ticks))
            .collect();

        // The collateral lands a slot before the move, which changes it by what the tool predicts.
        let wanted =
            now.effective_collateral_quote_lots - after.effective_collateral_quote_lots + target;
        play(
            &locker,
            graph.clock.slot,
            vec![cancel_orders(trader, None), set_collateral(trader, wanted)],
        )
        .await;
        assert_eq!(
            margin_of(&locker, trader).is_liquidatable,
            0,
            "{case}: healthy until the move"
        );
        let next = advance_slots(&locker, &graph, 1);
        play(&locker, next, market_moves.clone()).await;
        for (symbol, ticks) in &moves {
            let reached = mark(&locker, symbol);
            assert!(
                reached.abs_diff(*ticks) <= ticks / 1_000,
                "{case}: {symbol}'s mark reached {reached}, not {ticks} ticks"
            );
        }

        let played = margin_of(&locker, trader);
        let effective = played.effective_collateral_quote_lots;
        assert_eq!(
            played.is_liquidatable, 1,
            "{case}: liquidatable after the move"
        );
        assert!(
            effective > played.backstop_margin_quote_lots as i64
                && effective < played.maintenance_margin_quote_lots as i64,
            "{case}: {effective} is between backstop and maintenance"
        );
        assert!(
            effective.abs_diff(target) <= band / 20,
            "{case}: {effective} is within 5% of the band from {target}"
        );
        liquidate_position(&locker, trader, biggest, &case).await;

        if percent >= 20 {
            let (bare, trader) = leveraged().await;
            play(&bare, graph.clock.slot, vec![cancel_orders(trader, None)]).await;
            let next = advance_slots(&bare, &graph, 1);
            play(&bare, next, market_moves).await;
            let left = margin_of(&bare, trader).effective_collateral_quote_lots;
            assert!(
                left < 0,
                "{case}, without the collateral: {left} is below zero"
            );
            let refused = send_liquidation(&bare, trader, biggest, biggest_lots > 0).await;
            assert!(
                refused
                    .as_ref()
                    .is_err_and(|e| e.to_lowercase().contains("underwater")),
                "{case}, without the collateral: refused as underwater: {refused:?}"
            );
        }
    }
}

/// An oracle-only move against a trader's position moves its margin while the order book stays where
/// it was; with its collateral then set in the band the move leaves, a keeper's liquidation fills
/// against that book.
#[tokio::test(flavor = "multi_thread")]
async fn an_oracle_only_move_leaves_a_trader_liquidatable_for_a_keeper() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let (locker, graph) = phoenix_behavior_locker().await;
    let trader = graph.trader;
    play(&locker, graph.clock.slot, vec![cancel_orders(trader, None)]).await;
    // A cancel freezes the mark for risk in its slot, so the move plays a slot later.
    let slot = advance_slots(&locker, &graph, 1);
    let (symbol, lots) = held_positions(&locker, &remote, &trader)
        .await
        .into_iter()
        .max_by_key(|(_, lots)| lots.unsigned_abs())
        .unwrap();
    let map = locker.with_svm_reader(|svm| local_account(svm, &graph.perp_asset_map));
    let market = phoenix_markets(graph.perp_asset_map, &map.unwrap())
        .unwrap()
        .into_iter()
        .find(|market| market.symbol == symbol)
        .unwrap();
    let quotes = || {
        let view = hawkeye_bbo_for_market(&graph, &locker, market.orderbook, market.splines);
        (view.best_bid_ticks, view.best_ask_ticks)
    };
    let book = quotes();
    let before = hawkeye_margin(&locker, &graph);
    let change = if lots > 0 { "-5" } else { "5" };
    let oracle_move = phoenix_override(
        "phoenix-oracle-price",
        graph.perp_asset_map,
        &[("symbol", symbol.as_str()), ("change_percent", change)],
    );
    play(&locker, slot, vec![oracle_move]).await;
    assert_eq!(
        quotes(),
        book,
        "{trader}: the oracle move leaves the {symbol} book's best bid and ask"
    );
    let moved = hawkeye_margin(&locker, &graph);
    assert!(
        moved.effective_collateral_quote_lots < before.effective_collateral_quote_lots,
        "{trader}: the oracle move against its {symbol} position lowers its effective collateral: \
         {} -> {}",
        before.effective_collateral_quote_lots,
        moved.effective_collateral_quote_lots
    );

    let target =
        ((moved.backstop_margin_quote_lots + moved.maintenance_margin_quote_lots) / 2) as i64;
    play(&locker, slot, vec![set_collateral(trader, target)]).await;
    let prepared = hawkeye_margin(&locker, &graph);
    assert_eq!(
        (
            prepared.effective_collateral_quote_lots,
            prepared.is_liquidatable
        ),
        (target, 1),
        "{trader}: liquidatable in the band the oracle move leaves"
    );
    liquidate_position(&locker, trader, &symbol, &trader.to_string()).await;
}

/// A higher maintenance factor on a trader's biggest market makes a trader just above its old
/// maintenance margin liquidatable without any price change, and a keeper liquidates it.
#[tokio::test(flavor = "multi_thread")]
async fn a_higher_maintenance_factor_leaves_a_trader_liquidatable_for_a_keeper() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let (locker, graph) = phoenix_behavior_locker().await;
    let trader = graph.trader;
    play(&locker, graph.clock.slot, vec![cancel_orders(trader, None)]).await;
    let biggest = {
        let mut svm = locker.0.write().await;
        let exchange = Exchange::load(&mut svm, &remote).await.unwrap();
        holdings(&svm, &exchange, &trader)
            .unwrap()
            .into_iter()
            .filter(|held| held.base_lots != 0)
            .max_by_key(|held| held.maintenance_margin_quote_lots)
            .unwrap()
    };
    let symbol = biggest.market.symbol.as_str();
    let factor = u64::from(biggest.market.risk_factors[0]);
    let raised = (factor * 3 / 2).min(10_000);
    assert!(
        raised > factor,
        "{trader}: {symbol}'s maintenance factor {factor} is already the highest"
    );
    // Half the margin the raise adds to that market above the total, so the raise outgrows it.
    let added = biggest.maintenance_margin_quote_lots * (raised - factor) / factor;
    let view = hawkeye_margin(&locker, &graph);
    let target = (view.maintenance_margin_quote_lots + added / 2) as i64;
    play(
        &locker,
        graph.clock.slot,
        vec![set_collateral(trader, target)],
    )
    .await;
    assert_eq!(
        hawkeye_margin(&locker, &graph).is_liquidatable,
        0,
        "{trader}: healthy under the old factor"
    );

    // Phoenix keeps the maintenance factor at or below the cancel order factor, which is raised
    // only when it is lower.
    let map = locker.with_svm_reader(|svm| local_account(svm, &graph.perp_asset_map));
    let cancel_factor = PerpAssetMap::try_from_account_bytes(&map.unwrap().data)
        .unwrap()
        .find_by_symbol(symbol)
        .unwrap()
        .unwrap()
        .metadata
        .risk_params()
        .cancel_order_risk_factor;
    let cancel_is_lower = u64::from(cancel_factor) < raised;
    let raised = raised.to_string();
    let mut changes = Vec::new();
    if cancel_is_lower {
        changes.push(phoenix_override(
            "phoenix-market-cancel-risk-factor",
            graph.perp_asset_map,
            &[
                ("symbol", symbol),
                ("cancelOrderRiskFactor", raised.as_str()),
            ],
        ));
    }
    changes.push(phoenix_override(
        "phoenix-market-risk-factors",
        graph.perp_asset_map,
        &[
            ("symbol", symbol),
            ("maintenanceRiskFactor", raised.as_str()),
        ],
    ));
    play(&locker, graph.clock.slot, changes).await;
    let raised_margin = hawkeye_margin(&locker, &graph);
    assert!(
        raised_margin.is_liquidatable == 1
            && raised_margin.effective_collateral_quote_lots
                > raised_margin.backstop_margin_quote_lots as i64,
        "{trader}: liquidatable for one keeper liquidation under the raised factor: {raised_margin:?}"
    );
    liquidate_position(&locker, trader, symbol, &trader.to_string()).await;
}

/// Phoenix refuses to liquidate a hot trader with risk-increasing orders, but once the trader is
/// liquidatable any keeper can force-cancel those orders and then liquidate it. The collateral
/// lands in the trader's index record, without a cancel, on a target from the tool's margin.
#[tokio::test(flavor = "multi_thread")]
async fn a_keeper_force_cancels_a_liquidatable_hot_traders_orders_and_liquidates_it() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let mut graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    // Long SOL, with a bid on SOL that would add to the long.
    let opened = LocalTrader::create(&locker, 10_000).await.unwrap();
    opened
        .place_market_order(&locker, "SOL", 1_000)
        .await
        .unwrap();
    opened
        .place_limit_order(&locker, "SOL", 1_000, 5)
        .await
        .unwrap();
    let trader = opened.account;
    graph.trader = trader;
    let held = {
        let mut svm = locker.0.write().await;
        trader_positions_in(&mut svm, &remote, trader, &[])
            .await
            .unwrap()
    };
    assert!(held.hot, "{trader}: hot, as its bid makes it");

    // The middle of the band the orders' cancel leaves, so the trader stays liquidatable for one
    // keeper liquidation once its orders are gone.
    let target = ((held.margin.backstop_margin_quote_lots
        + held.margin.maintenance_margin_quote_lots)
        / 2) as i64;
    play(
        &locker,
        graph.clock.slot,
        vec![set_collateral(trader, target)],
    )
    .await;
    assert_eq!(
        hawkeye_margin(&locker, &graph).is_liquidatable,
        1,
        "{trader}: liquidatable without a cancel"
    );
    let refused = send_liquidation(&locker, trader, "SOL", true).await;
    assert!(
        refused
            .as_ref()
            .is_err_and(|e| e.contains("risk-increasing")),
        "{trader}: the keeper is refused while the bid rests: {refused:?}"
    );

    let keeper = Keypair::new();
    let sol = market_context(&locker, "SOL").await.unwrap();
    send_signed(
        &locker,
        &keeper,
        force_cancel(&sol.exchange, keeper.pubkey(), trader, &sol.market),
    )
    .unwrap_or_else(|e| panic!("{trader}: the keeper's force cancel failed: {e}"));
    liquidate_position(
        &locker,
        trader,
        "SOL",
        &format!("{trader} after the force cancel"),
    )
    .await;
}

/// Keeping the markets usable, which every Phoenix override does first, keeps every maker's spline
/// regions quoting while the clock runs, a moved book's too.
#[tokio::test(flavor = "multi_thread")]
async fn a_thin_book_still_quotes_500_slots_later() {
    // A stock market, which only makers' splines keep quoting.
    let usable = |upstream_splines: bool| async move {
        let (locker, graph) = phoenix_behavior_locker().await;
        let markets = phoenix_markets(graph.perp_asset_map, graph.account(&graph.perp_asset_map));
        let market = markets
            .unwrap()
            .into_iter()
            .find(|market| ["AAPL", "NVDA", "TSLA", "GOOGL"].contains(&market.symbol.as_str()))
            .expect("Phoenix lists a stock market");
        let remote = Some((client(), CommitmentConfig::confirmed()));
        let mut svm = locker.0.write().await;
        keep_markets_usable(&mut svm, &remote, graph.clock.slot).await;
        MarketContext::load(&mut svm, &remote, &market.symbol)
            .await
            .unwrap();
        if upstream_splines {
            let upstream = fetch(&[market.splines]).await.remove(0);
            svm.set_account(&market.splines, upstream).unwrap();
        }
        drop(svm);
        (locker, graph, market)
    };
    let top = |locker: &SurfnetSvmLocker, graph: &PhoenixMainnetGraph, market: &Market| {
        let view = hawkeye_bbo_for_market(graph, locker, market.orderbook, market.splines);
        (view.best_bid_ticks, view.best_ask_ticks)
    };

    let (kept, graph, market) = usable(false).await;
    let (lapsing, _, _) = usable(true).await;
    let now = top(&kept, &graph, &market);
    let slot = advance_slots(&kept, &graph, 500);
    advance_slots(&lapsing, &graph, 500);
    let lapsed = top(&lapsing, &graph, &market);
    assert_eq!(
        top(&kept, &graph, &market),
        now,
        "{}: the makers still quote",
        market.symbol
    );
    assert_ne!(
        lapsed, now,
        "{}: mainnet's own lifespans lapse",
        market.symbol
    );

    let target = (now.0 + now.1) / 2 * 98 / 100;
    play(
        &kept,
        slot,
        move_and_uncross(&market.symbol, target).to_vec(),
    )
    .await;
    let moved = top(&kept, &graph, &market);
    advance_slots(&kept, &graph, 1_000);
    println!(
        "{}: {now:?}, mainnet's lifespans +500 {lapsed:?}, moved to {target} {moved:?}",
        market.symbol
    );
    assert!(
        moved.0 < target && target < moved.1,
        "{}: quotes around {target}",
        market.symbol
    );
    assert_eq!(
        top(&kept, &graph, &market),
        moved,
        "{}: the moved makers still quote",
        market.symbol
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn the_first_load_brings_the_index_with_the_buffer_and_every_book() {
    let (mut svm, _events_rx, _geyser_rx) = SurfnetSvm::default();
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let exchange = Exchange::load(&mut svm, &remote).await.unwrap();

    let map = svm
        .inner
        .get_account(&exchange.perp_asset_map)
        .unwrap()
        .unwrap();
    let books: Vec<Pubkey> = phoenix_markets(exchange.perp_asset_map, &map)
        .unwrap()
        .into_iter()
        .map(|market| market.orderbook)
        .collect();
    assert!(!books.is_empty());
    for address in [exchange.global_trader_index, exchange.active_trader_buffer]
        .into_iter()
        .chain(books)
    {
        assert!(
            svm.inner.get_account(&address).unwrap().is_some(),
            "{address} did not come with the index"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn positions_of_an_address_without_a_trader_say_so() {
    // `Pubkey::new_unique` counts up from low addresses, and some of those exist on mainnet.
    let address = Keypair::new().pubkey();
    let error = trader_positions(client(), address, &[])
        .await
        .err()
        .expect("an address with no account has no positions")
        .to_string();
    assert!(
        error.contains(&format!("there is no Phoenix Trader at {address}")),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn trader_configuration_reaches_what_phoenix_reads() {
    let (locker, graph) = phoenix_behavior_locker().await;
    let symbol = "SOL";
    buy_one_lot(&locker, graph.trader, symbol)
        .await
        .unwrap_or_else(|e| panic!("the trader may place market orders: {e}"));

    // A capability, signed by the risk authority: a blocked market order is refused.
    configure(
        &locker,
        "phoenix-trader-capabilities",
        graph.trader,
        &[("PlaceMarketOrder", "false".to_string())],
    )
    .await
    .unwrap();
    let refused = buy_one_lot(&locker, graph.trader, symbol)
        .await
        .expect_err("PlaceMarketOrder false blocks market orders")
        .to_string();
    assert!(
        refused.contains("disallows place market orders"),
        "{refused}"
    );
    configure(
        &locker,
        "phoenix-trader-capabilities",
        graph.trader,
        &[("PlaceMarketOrder", "true".to_string())],
    )
    .await
    .unwrap();
    buy_one_lot(&locker, graph.trader, symbol)
        .await
        .unwrap_or_else(|e| panic!("true allows them again: {e}"));

    // Fee multipliers, signed by the market authority, land in the record Phoenix reads.
    configure(
        &locker,
        "phoenix-trader-fees",
        graph.trader,
        &[
            ("makerFeeOverrideMultiplier", "2".to_string()),
            ("takerFeeOverrideMultiplier", "3".to_string()),
        ],
    )
    .await
    .unwrap();
    let index = locker
        .with_svm_reader(|svm| svm.get_account(&graph.global_trader_index))
        .unwrap()
        .unwrap();
    let range = index_trader_state_range(&index, &graph.trader.to_bytes()).unwrap();
    let state = bytemuck::pod_read_unaligned::<phoenix_rise_accounts::trader::TraderState>(
        &index.data
            [range.start..range.start + size_of::<phoenix_rise_accounts::trader::TraderState>()],
    );
    assert_eq!(
        (
            state.maker_fee_override_multiplier,
            state.taker_fee_override_multiplier
        ),
        (2, 3)
    );
}

/// Phoenix keeps a trader's position limit and its preference bits as two `u32` side by side.
#[tokio::test(flavor = "multi_thread")]
async fn the_preference_bits_phoenix_sets_sit_beside_the_position_limit() {
    let graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    // Registered with `maxPositions` 32.
    let trader = LocalTrader::create(&locker, 1_000).await.unwrap();
    let limit_and_bits = || {
        let account = locker
            .with_svm_reader(|svm| svm.get_account(&trader.account))
            .unwrap()
            .unwrap();
        account.data[112..120].to_vec()
    };
    assert_eq!(limit_and_bits()[..4], [32, 0, 0, 0]);

    // A preference turned off sets its bit: CollateralSweep is bit 0, PositionAuthoritySwap bit 1.
    for (set, expected) in [
        (false, [32, 0, 0, 0, 3, 0, 0, 0]),
        (true, [32, 0, 0, 0, 0, 0, 0, 0]),
    ] {
        let toggles = ["CollateralSweep", "PositionAuthoritySwap"]
            .map(|target| serde_json::json!({ "target": { target: null }, "set": set }));
        let update = phoenix_instruction(
            "UpdateTraderPreferenceBits",
            &[
                ("phoenixProgram", PHOENIX_PROGRAM_ID),
                ("phoenixLogAuthority", log_authority()),
                ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
                ("signer", trader.wallet),
                ("maybePermissionAccount", trader.wallet),
                ("traderAccount", trader.account),
            ],
            &serde_json::json!({ "params": { "toggles": toggles } }),
        )
        .unwrap();
        let writes = locker
            .with_svm_reader(|svm| run_instructions(svm, &[update]))
            .unwrap();
        apply(&locker, writes).await;
        assert_eq!(
            limit_and_bits(),
            expected,
            "both preferences set to {set}: the limit stays 32 and only the next four bytes change"
        );
    }
}

/// The accounts every Phoenix instruction starts with, then `more`.
fn phoenix_accounts(more: &[(&'static str, Pubkey)]) -> Vec<(&'static str, Pubkey)> {
    [
        ("phoenixProgram", PHOENIX_PROGRAM_ID),
        ("phoenixLogAuthority", log_authority()),
        ("globalConfiguration", PHOENIX_GLOBAL_CONFIG),
    ]
    .into_iter()
    .chain(more.iter().copied())
    .collect()
}

/// The first active spot collateral asset Phoenix values at the asset's own oracle price, and the
/// first it values at a perpetual market's.
fn spot_assets_by_pricing(
    locker: &SurfnetSvmLocker,
    graph: &PhoenixMainnetGraph,
) -> (SpotCollateralAsset, SpotCollateralAsset) {
    let map = locker
        .with_svm_reader(|svm| local_account(svm, &graph.perp_asset_map))
        .unwrap();
    let assets = spot_assets(&graph.perp_asset_map, &map.data).unwrap();
    let first = |own_price: bool| {
        *assets
            .iter()
            .find(|asset| {
                asset.metadata.is_active() && asset.metadata.oracle_price().is_some() == own_price
            })
            .unwrap_or_else(|| panic!("no active spot collateral asset with own price {own_price}"))
    };
    (first(true), first(false))
}

/// Grows `trader`'s account for another spot collateral balance, which every first deposit of an
/// asset needs.
fn realloc_trader(trader: &LocalTrader) -> SurfpoolResult<Instruction> {
    phoenix_instruction(
        "ReallocTrader",
        &phoenix_accounts(&[
            ("payer", trader.wallet),
            ("traderWallet", trader.wallet),
            ("traderAccount", trader.account),
            ("systemProgram", solana_sdk_ids::system_program::id()),
        ]),
        &serde_json::json!({}),
    )
}

/// Brings `trader`'s balance of a spot collateral asset to `units` whole tokens as a mainnet
/// deposit does: the tokens sit in the custody account of the trader's Phoenix wallet, and SyncSpot
/// books them.
async fn hold_spot(
    locker: &SurfnetSvmLocker,
    trader: &LocalTrader,
    asset: &SpotCollateralAsset,
    units: u64,
) -> SurfpoolResult<()> {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let exchange = {
        let mut svm = locker.0.write().await;
        Exchange::load(&mut svm, &remote).await?
    };
    let mint = Pubkey::new_from_array(asset.metadata.mint_address());
    let mint_account = fetch(&[mint]).await.remove(0);
    let phoenix_wallet =
        Pubkey::find_program_address(&[b"wallet", trader.account.as_ref()], &PHOENIX_PROGRAM_ID).0;
    let custody = get_associated_token_address(&phoenix_wallet, &mint);
    let mut data = vec![0; spl_token_interface::state::Account::LEN];
    spl_token_interface::state::Account {
        mint,
        owner: phoenix_wallet,
        amount: units * 10_u64.pow(asset.metadata.decimals()),
        state: spl_token_interface::state::AccountState::Initialized,
        ..Default::default()
    }
    .pack_into_slice(&mut data);
    locker.with_svm_writer(|svm| {
        let lamports = svm.inner.minimum_balance_for_rent_exemption(data.len());
        let custody_account = Account {
            lamports,
            data,
            owner: mint_account.owner,
            executable: false,
            rent_epoch: 0,
        };
        svm.set_account(&mint, mint_account)?;
        svm.set_account(&custody, custody_account)
    })?;
    let instructions = [
        realloc_trader(trader)?,
        phoenix_instruction(
            "SyncSpot",
            &phoenix_accounts(&[
                ("perpAssetMap", exchange.perp_asset_map),
                ("mint", mint),
                ("traderAccount", trader.account),
                ("traderPhoenixWalletAta", custody),
                ("globalTraderIndex", exchange.global_trader_index),
                ("activeTraderBuffer", exchange.active_trader_buffer),
            ]),
            &serde_json::json!({}),
        )?,
    ];
    let writes = locker.with_svm_reader(|svm| run_instructions(svm, &instructions))?;
    apply(locker, writes).await;
    Ok(())
}

/// Deposits `sol` of native SOL as collateral as a mainnet deposit does: the lamports go to the
/// trader's account, and SyncNative books them.
async fn deposit_native_sol(
    locker: &SurfnetSvmLocker,
    trader: &LocalTrader,
    sol: u64,
) -> SurfpoolResult<()> {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let exchange = {
        let mut svm = locker.0.write().await;
        Exchange::load(&mut svm, &remote).await?
    };
    let instructions = [
        realloc_trader(trader)?,
        solana_system_interface::instruction::transfer(
            &trader.wallet,
            &trader.account,
            sol * 1_000_000_000,
        ),
        phoenix_instruction(
            "SyncNative",
            &phoenix_accounts(&[
                ("traderAccount", trader.account),
                ("globalTraderIndex", exchange.global_trader_index),
                ("activeTraderBuffer", exchange.active_trader_buffer),
            ]),
            &serde_json::json!({}),
        )?,
    ];
    let writes = locker.with_svm_reader(|svm| run_instructions(svm, &instructions))?;
    apply(locker, writes).await;
    Ok(())
}

/// A long SOL position for `trader` whose initial margin is about 100 USDC, sized from the margin
/// of a first small order.
async fn open_sol_long(
    locker: &SurfnetSvmLocker,
    graph: &PhoenixMainnetGraph,
    trader: &LocalTrader,
) {
    let first = 100;
    trader
        .place_market_order(locker, "SOL", first)
        .await
        .unwrap();
    let margin_per_lot = hawkeye_margin(locker, graph).initial_margin_quote_lots / first as u64;
    let rest = 100_000_000 / margin_per_lot.max(1) - first as u64;
    trader
        .place_market_order(locker, "SOL", rest as i64)
        .await
        .unwrap();
}

/// The part of `worth`, a trader's spot collateral in quote lots, that leaves its effective
/// collateral midway between its backstop and maintenance margins, where one keeper liquidation
/// lands.
fn share_left_for_a_liquidation(margin: &MarginView, worth: i64) -> f64 {
    let target =
        ((margin.backstop_margin_quote_lots + margin.maintenance_margin_quote_lots) / 2) as i64;
    let share = (worth - (margin.effective_collateral_quote_lots - target)) as f64 / worth as f64;
    assert!(
        share > 0.0 && share < 1.0,
        "the spot collateral alone decides the liquidation: {share} of {worth}, {margin:?}"
    );
    share
}

fn assert_liquidatable_for_a_keeper(margin: &MarginView, case: &str) {
    assert!(
        margin.is_liquidatable == 1
            && margin.effective_collateral_quote_lots > margin.backstop_margin_quote_lots as i64,
        "{case}: liquidatable for one keeper liquidation: {margin:?}"
    );
}

/// Phoenix refuses the margin of a trader that holds a spot collateral asset once the asset's own
/// price is older than its stale threshold, and nobody reports that price locally. Any Phoenix
/// override raises the threshold, so the holder stays priced and can still trade.
#[tokio::test(flavor = "multi_thread")]
async fn a_spot_asset_with_its_own_price_stays_usable_as_the_clock_moves_on() {
    let mut graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    let trader = LocalTrader::create(&locker, 1_000).await.unwrap();
    graph.trader = trader.account;
    let (asset, _) = spot_assets_by_pricing(&locker, &graph);
    let symbol = asset.symbol.as_str();
    let usdc_only = hawkeye_margin(&locker, &graph).effective_collateral_quote_lots;
    hold_spot(&locker, &trader, &asset, 5).await.unwrap();
    let held = hawkeye_margin(&locker, &graph).effective_collateral_quote_lots;
    assert!(
        held > usdc_only,
        "{symbol} counts as collateral: {usdc_only} -> {held}"
    );

    let stale_after = asset
        .metadata
        .oracle_price()
        .unwrap()
        .stale_threshold_slots();
    advance_slots(&locker, &graph, stale_after + 100);
    let refused = try_hawkeye_margin(&locker, &graph)
        .expect_err("with no Phoenix scenario played, the aged spot price is refused");
    // Hawkeye's OracleSpotPriceUnavailable.
    assert!(refused.contains("Custom(12294)"), "{refused}");

    // Any Phoenix override keeps the markets usable; this one leaves the asset's discounts as they
    // are.
    advance_slots(&locker, &graph, 0);
    let discount = asset.metadata.min_margin_discount().as_inner().to_string();
    let max_discount = asset.metadata.max_margin_discount().as_inner().to_string();
    play(
        &locker,
        graph.clock.slot,
        vec![phoenix_override(
            "phoenix-spot-collateral",
            graph.perp_asset_map,
            &[
                ("asset", symbol),
                ("minMarginDiscount", &discount),
                ("maxMarginDiscount", &max_discount),
            ],
        )],
    )
    .await;
    advance_slots(&locker, &graph, 1_000_000);
    assert_eq!(
        hawkeye_margin(&locker, &graph).effective_collateral_quote_lots,
        held,
        "{symbol} is priced as when the scenario was played"
    );
    trader.place_market_order(&locker, "SOL", 1).await.unwrap();
}

/// `phoenix-spot-price` moves the oracle price of a spot collateral asset that has its own, and
/// with it what a holder's balance is worth as collateral. A drop leaves a holder with a position
/// liquidatable, and a keeper liquidates it.
#[tokio::test(flavor = "multi_thread")]
async fn a_spot_price_drop_leaves_a_holder_liquidatable_for_a_keeper() {
    let mut graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    let trader = LocalTrader::create(&locker, 10).await.unwrap();
    graph.trader = trader.account;
    let (asset, perp_priced) = spot_assets_by_pricing(&locker, &graph);
    let symbol = asset.symbol.as_str();
    let effective = || hawkeye_margin(&locker, &graph).effective_collateral_quote_lots;
    let usdc_only = effective();
    hold_spot(&locker, &trader, &asset, 5).await.unwrap();
    let worth = effective() - usdc_only;
    let price = |values: &[(&str, &str)]| {
        let values = [&[("asset", symbol)], values].concat();
        phoenix_override("phoenix-spot-price", graph.perp_asset_map, &values)
    };

    play(
        &locker,
        graph.clock.slot,
        vec![price(&[("change_percent", "-50")])],
    )
    .await;
    let halved = effective() - usdc_only;
    // The halved price rounds to a millionth of a USD, at most 2.5 quote lots on 5 tokens.
    assert!(
        (halved * 2 - worth).abs() <= 5,
        "{symbol}: {worth} -> {halved}"
    );

    // 5 tokens at 100 USD, less the asset's margin discount, in quote lots of a millionth of a USDC.
    let kept = 10_000 - i64::from(asset.metadata.min_margin_discount().as_inner());
    play(
        &locker,
        graph.clock.slot,
        vec![price(&[("price_usd", "100")])],
    )
    .await;
    let worth = effective() - usdc_only;
    assert_eq!(
        worth,
        5 * 100_000_000 * kept / 10_000,
        "{symbol} at 100 USD"
    );

    let refused = configure(
        &locker,
        "phoenix-spot-price",
        graph.perp_asset_map,
        &[
            ("asset", perp_priced.symbol.as_str().to_string()),
            ("change_percent", "-5".to_string()),
        ],
    )
    .await
    .expect_err("an asset valued at a perpetual market's price has no price of its own");
    assert!(refused.contains("phoenix-oracle-price"), "{refused}");

    open_sol_long(&locker, &graph, &trader).await;
    let healthy = hawkeye_margin(&locker, &graph);
    assert_eq!(healthy.is_liquidatable, 0, "{healthy:?}");
    let drop = (share_left_for_a_liquidation(&healthy, worth) - 1.0) * 100.0;
    play(
        &locker,
        graph.clock.slot,
        vec![price(&[("change_percent", &format!("{drop:.4}"))])],
    )
    .await;
    assert_liquidatable_for_a_keeper(&hawkeye_margin(&locker, &graph), symbol);
    liquidate_position(&locker, trader.account, "SOL", symbol).await;
}

/// `phoenix-spot-collateral` sets the discount Phoenix takes off a spot balance, of an SPL asset or
/// of native SOL, when it counts it as margin. A higher discount leaves a holder with a position
/// liquidatable, and a keeper liquidates it.
#[tokio::test(flavor = "multi_thread")]
async fn a_higher_spot_discount_leaves_a_holder_liquidatable_for_a_keeper() {
    let mut graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    let (asset, _) = spot_assets_by_pricing(&locker, &graph);
    let native_sol = {
        let config = locker
            .with_svm_reader(|svm| local_account(svm, &PHOENIX_GLOBAL_CONFIG))
            .unwrap();
        *GlobalConfig::try_from_account_bytes(&config.data)
            .unwrap()
            .native_sol_spot_metadata()
    };
    let cases = [
        (asset.symbol.as_str().to_string(), asset.metadata),
        ("SOL".to_string(), native_sol),
    ];
    for (symbol, metadata) in cases {
        let trader = LocalTrader::create(&locker, 10).await.unwrap();
        graph.trader = trader.account;
        let effective = || hawkeye_margin(&locker, &graph).effective_collateral_quote_lots;
        let usdc_only = effective();
        if symbol == "SOL" {
            deposit_native_sol(&locker, &trader, 5).await.unwrap();
        } else {
            hold_spot(&locker, &trader, &asset, 5).await.unwrap();
        }
        let worth = effective() - usdc_only;
        let kept = 10_000 - i64::from(metadata.min_margin_discount().as_inner());
        let discount = |bps: i64| {
            let bps = bps.to_string();
            phoenix_override(
                "phoenix-spot-collateral",
                graph.perp_asset_map,
                &[
                    ("asset", symbol.as_str()),
                    ("minMarginDiscount", bps.as_str()),
                    ("maxMarginDiscount", bps.as_str()),
                ],
            )
        };

        play(&locker, graph.clock.slot, vec![discount(5_000)]).await;
        let halved = effective() - usdc_only;
        assert!(
            (halved * kept - worth * 5_000).abs() <= kept,
            "{symbol} at a 50% discount: {worth} -> {halved}"
        );
        play(&locker, graph.clock.slot, vec![discount(10_000 - kept)]).await;
        assert_eq!(
            effective() - usdc_only,
            worth,
            "{symbol} back at its discount"
        );
        let above_the_max = [
            ("asset", symbol.clone()),
            ("minMarginDiscount", "10000".to_string()),
        ];
        let refused = configure(
            &locker,
            "phoenix-spot-collateral",
            graph.perp_asset_map,
            &above_the_max,
        )
        .await
        .expect_err("a min discount above the max is refused");
        assert!(
            refused.contains("minimum margin discount exceeds maximum margin discount"),
            "{symbol}: {refused}"
        );

        open_sol_long(&locker, &graph, &trader).await;
        let healthy = hawkeye_margin(&locker, &graph);
        assert_eq!(healthy.is_liquidatable, 0, "{symbol}: {healthy:?}");
        let raised = 10_000 - (kept as f64 * share_left_for_a_liquidation(&healthy, worth)) as i64;
        play(&locker, graph.clock.slot, vec![discount(raised)]).await;
        assert_liquidatable_for_a_keeper(&hawkeye_margin(&locker, &graph), &symbol);
        liquidate_position(&locker, trader.account, "SOL", &symbol).await;
    }
}

/// A funding payment on a trader's biggest market moves its unsettled funding by the payment on
/// its position at once, with no price change, and a larger one leaves it liquidatable for a
/// keeper.
#[tokio::test(flavor = "multi_thread")]
async fn a_funding_payment_leaves_a_trader_liquidatable_for_a_keeper() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let (locker, graph) = phoenix_behavior_locker().await;
    let trader = graph.trader;
    play(&locker, graph.clock.slot, vec![cancel_orders(trader, None)]).await;
    let slot = advance_slots(&locker, &graph, 1);
    let (symbol, lots) = held_positions(&locker, &remote, &trader)
        .await
        .into_iter()
        .max_by_key(|(_, lots)| lots.unsigned_abs())
        .unwrap();
    let map = locker.with_svm_reader(|svm| local_account(svm, &graph.perp_asset_map));
    let market = phoenix_markets(graph.perp_asset_map, &map.unwrap())
        .unwrap()
        .into_iter()
        .find(|market| market.symbol == symbol)
        .unwrap();
    let price = market.mark_ticks as f64 * market.tick_size as f64;
    let side = lots.signum() as f64;
    let pay = |percent: f64| {
        phoenix_override(
            "phoenix-market-funding-payment",
            graph.perp_asset_map,
            &[
                ("symbol", symbol.as_str()),
                ("payment_percent", (side * percent).to_string().as_str()),
            ],
        )
    };

    let before = hawkeye_margin(&locker, &graph);
    play(&locker, slot, vec![pay(1.0)]).await;
    let charged = hawkeye_margin(&locker, &graph);
    let owed = (price / 100.0).round() as i64 * lots.abs();
    assert_eq!(
        (
            charged.unsettled_funding_quote_lots - before.unsettled_funding_quote_lots,
            charged.effective_collateral_quote_lots - before.effective_collateral_quote_lots,
        ),
        (-owed, -owed),
        "{trader}: 1% of the {symbol} mark on {lots} lots"
    );

    let target =
        ((charged.backstop_margin_quote_lots + charged.maintenance_margin_quote_lots) / 2) as i64;
    let rest = charged.effective_collateral_quote_lots - target;
    assert!(
        rest > 0,
        "{trader}: above its maintenance margin: {charged:?}"
    );
    play(
        &locker,
        slot,
        vec![pay(rest as f64 / (price * lots.abs() as f64) * 100.0)],
    )
    .await;
    assert_liquidatable_for_a_keeper(
        &hawkeye_margin(&locker, &graph),
        &format!("{trader} after a funding payment on {symbol}"),
    );
    liquidate_position(&locker, trader, &symbol, &trader.to_string()).await;
}

/// A scenario script reacts to what a block did: here it reads a taker's position each slot and
/// moves the market against the taker's flow, by `impact_ticks_per_lot` for each lot. The impact
/// lasts: the market stays where the flow pushed it until flow the other way pushes it back, where
/// a scenario of fixed overrides would have put it back on its schedule whatever the taker did.
#[tokio::test(flavor = "multi_thread")]
async fn a_scenario_script_moves_the_market_with_a_takers_flow() {
    const SYMBOL: &str = "SOL";
    const LOTS: i64 = 1_000;
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    let trader = LocalTrader::create(&locker, 10_000).await.unwrap();
    let (_, orderbook, spline) = graph
        .markets
        .iter()
        .find(|(symbol, _, _)| symbol == SYMBOL)
        .cloned()
        .unwrap();
    let bbo = || hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);

    let start = bbo();
    // Buying `LOTS` moves the price up by half a percent.
    let impact_ticks_per_lot = start.index_price_ticks as f64 / 200.0 / LOTS as f64;
    let source = format!(
        r#"
        local TRADER, SYMBOL, IMPACT = "{trader}", "{SYMBOL}", {impact_ticks_per_lot}
        base, seen, impact = nil, 0, 0

        function on_slot(ctx)
          base = base or ctx.phoenix.bbo(SYMBOL).index_ticks
          local position = ctx.phoenix.position(TRADER, SYMBOL)
          local flow = position - seen
          seen = position
          if flow == 0 then return end
          impact = impact + IMPACT * flow
          local target = math.floor(base + impact + 0.5)
          ctx.override {{
            template = "phoenix-market-move",
            values = {{ symbol = SYMBOL, target_ticks = tostring(target) }},
          }}
          ctx.override {{ template = "phoenix-market-uncross", values = {{ symbol = SYMBOL }} }}
          ctx.log(SYMBOL .. " flow " .. flow .. " -> " .. target)
        end
        "#,
        trader = trader.account,
    );
    let mut scenario = surfpool_types::Scenario::new("impact".into(), "taker impact".into());
    scenario.scripts.push(surfpool_types::ScenarioScript {
        id: "impact".into(),
        name: "impact".into(),
        source,
        seed: None,
        instruction_limit: None,
        active_from: None,
        active_until: None,
        every: None,
    });
    locker.register_scenario(scenario, None).unwrap();

    // No flow, no move.
    locker.confirm_current_block(&remote).await.unwrap();
    assert_eq!(bbo().index_price_ticks, start.index_price_ticks);

    // The taker buys. The script sees the position at the next slot and moves the market up.
    trader
        .place_market_order(&locker, SYMBOL, LOTS)
        .await
        .unwrap();
    locker.confirm_current_block(&remote).await.unwrap();
    let pushed = bbo();
    // Where the script puts the index once the taker holds `lots`.
    let index_at = |lots: i64| {
        (start.index_price_ticks as f64 + impact_ticks_per_lot * lots as f64).round() as u64
    };
    let target = index_at(LOTS);
    assert!(
        pushed.index_price_ticks.abs_diff(target) <= 1,
        "the buy moved the index from {} to {}, expected {target}",
        start.index_price_ticks,
        pushed.index_price_ticks
    );
    assert!(
        pushed.best_ask_ticks > start.best_ask_ticks
            && pushed.best_bid_ticks > start.best_bid_ticks,
        "the book follows: {start:?} -> {pushed:?}"
    );

    // The impact lasts: nothing puts the market back while the taker holds.
    for _ in 0..5 {
        locker.confirm_current_block(&remote).await.unwrap();
    }
    assert_eq!(bbo().index_price_ticks, pushed.index_price_ticks);

    // Buying again costs more than the first time, and pushes further.
    trader
        .place_market_order(&locker, SYMBOL, LOTS)
        .await
        .unwrap();
    locker.confirm_current_block(&remote).await.unwrap();
    let further = bbo();
    assert!(
        further.index_price_ticks.abs_diff(index_at(2 * LOTS)) <= 1,
        "the second buy adds to the first: {}",
        further.index_price_ticks
    );

    // Selling it all takes the market back to where it started.
    trader
        .place_market_order(&locker, SYMBOL, -2 * LOTS)
        .await
        .unwrap();
    locker.confirm_current_block(&remote).await.unwrap();
    assert!(
        bbo().index_price_ticks.abs_diff(start.index_price_ticks) <= 1,
        "flat again: {} against {}",
        bbo().index_price_ticks,
        start.index_price_ticks
    );
}

fn scenario_with_script(id: &str, source: String) -> surfpool_types::Scenario {
    let mut scenario = surfpool_types::Scenario::new(id.into(), id.into());
    scenario.scripts.push(surfpool_types::ScenarioScript {
        id: id.into(),
        name: id.into(),
        source,
        seed: None,
        instruction_limit: None,
        active_from: None,
        active_until: None,
        every: None,
    });
    scenario
}

/// One call of a script on the surfnet as it stands, nothing applied: its logs, or its error.
fn script_reads(locker: &SurfnetSvmLocker, source: &str) -> Result<Vec<String>, String> {
    let mut scripts = crate::scenarios::script::ScenarioScripts::default();
    let scenario = scenario_with_script("reads", source.to_string());
    locker.with_svm_reader(|svm| {
        let slot = svm.get_latest_absolute_slot();
        scripts
            .register(scenario.scripts[0].clone(), slot)
            .map_err(|e| e.to_string())?;
        let run = scripts.run_at(0, svm, slot + 1).expect("due");
        match run.error {
            Some(error) => Err(error),
            None => Ok(run.logs),
        }
    })
}

/// What a script reads of Phoenix is what Hawkeye reports: the listed markets, each book's best
/// bid and ask with the mark and the index, and a trader's signed position.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_reads_phoenix_as_hawkeye_reports_it() {
    let (locker, graph) = phoenix_behavior_locker().await;

    let listed = script_reads(
        &locker,
        r#"function on_slot(ctx)
             for _, market in ipairs(ctx.phoenix.markets()) do
               local bbo = ctx.phoenix.bbo(market.symbol)
               assert(math.type(market.mark_ticks) == "integer" and market.tick_size > 0)
               ctx.log(table.concat({
                 market.symbol, market.orderbook, market.mark_ticks,
                 bbo.bid_ticks, bbo.ask_ticks, bbo.mark_ticks, bbo.index_ticks,
               }, " "))
             end
           end"#,
    )
    .unwrap();
    let map = locker
        .with_svm_reader(|svm| svm.get_account(&graph.perp_asset_map))
        .unwrap()
        .unwrap();
    let markets = phoenix_markets(graph.perp_asset_map, &map).unwrap();
    assert_eq!(listed.len(), markets.len());
    for (line, market) in listed.iter().zip(&markets) {
        let fields: Vec<&str> = line.split(' ').collect();
        assert_eq!(
            fields[..3],
            [
                market.symbol.clone(),
                market.orderbook.to_string(),
                market.mark_ticks.to_string()
            ]
        );
    }
    // Every book the graph holds, against Hawkeye read from outside the script.
    assert!(!graph.markets.is_empty());
    for (symbol, orderbook, spline) in &graph.markets {
        let line = listed
            .iter()
            .find(|line| line.starts_with(&format!("{symbol} ")))
            .unwrap_or_else(|| panic!("{symbol} is listed"));
        let fields: Vec<&str> = line.split(' ').collect();
        let view = hawkeye_bbo_for_market(&graph, &locker, *orderbook, *spline);
        assert_eq!(
            fields[3..],
            [
                view.best_bid_ticks.to_string(),
                view.best_ask_ticks.to_string(),
                view.mark_price_ticks.to_string(),
                view.index_price_ticks.to_string(),
            ],
            "{symbol}"
        );
    }

    // The local trader: long SOL, short BTC, orders alone on ETH, nothing elsewhere.
    let positions = script_reads(
        &locker,
        &format!(
            r#"function on_slot(ctx)
                 for _, symbol in ipairs({{ "SOL", "BTC", "ETH" }}) do
                   ctx.log(symbol .. " " .. ctx.phoenix.position("{}", symbol))
                 end
               end"#,
            graph.trader
        ),
    )
    .unwrap();
    assert_eq!(positions, ["SOL 1000", "BTC -100", "ETH 0"]);

    // What Phoenix does not have fails the call and names what was asked.
    let unknown = script_reads(
        &locker,
        r#"function on_slot(ctx) ctx.phoenix.bbo("NOPE") end"#,
    )
    .unwrap_err();
    assert!(unknown.contains("no Phoenix market NOPE"), "{unknown}");
    let stranger = script_reads(
        &locker,
        &format!(
            r#"function on_slot(ctx) ctx.log(ctx.phoenix.position("{}", "SOL")) end"#,
            Pubkey::new_unique()
        ),
    );
    assert!(
        stranger.is_err(),
        "an address with no trader account has no position to read: {stranger:?}"
    );
    // A script can guard a read it expects to fail.
    let guarded = script_reads(
        &locker,
        r#"function on_slot(ctx)
             local ok, why = pcall(ctx.phoenix.bbo, "NOPE")
             ctx.log(tostring(ok))
           end"#,
    )
    .unwrap();
    assert_eq!(guarded, ["false"]);

    // A read runs a transaction, so reads have their own limit: a loop of them stops there, even
    // caught with pcall, and the call applies nothing.
    let looped = script_reads(
        &locker,
        r#"function on_slot(ctx)
             pcall(function() for i = 1, 100000 do ctx.phoenix.bbo("SOL") end end)
           end"#,
    )
    .unwrap_err();
    assert!(looped.contains("Phoenix reads"), "{looped}");
}

/// The use a trading session has for a script: it owns the price path, a level per slot, and
/// adds the taker's impact on top, part of it lasting and part decaying by half each slot. Every
/// slot's index is the path's level plus what the taker's flow left.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_drives_a_price_path_and_adds_a_takers_decaying_impact() {
    const SYMBOL: &str = "SOL";
    const LOTS: i64 = 1_000;
    // The path, in basis points of the starting index, by slots since registration.
    const PATH_BPS: [i64; 9] = [0, 10, 25, 25, -40, -40, -15, 5, 30];
    // A lot moves the price by this share of the starting index, half of it for good.
    const IMPACT_BPS_PER_1000_LOTS: f64 = 60.0;
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    let trader = LocalTrader::create(&locker, 10_000).await.unwrap();
    let (_, orderbook, spline) = graph
        .markets
        .iter()
        .find(|(symbol, _, _)| symbol == SYMBOL)
        .cloned()
        .unwrap();
    let bbo = || hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
    let base = bbo().index_price_ticks as f64;

    let path = PATH_BPS.map(|bps| bps.to_string()).join(", ");
    let source = format!(
        r#"
        local TRADER, SYMBOL = "{trader}", "{SYMBOL}"
        local PATH = {{ {path} }}
        local PER_LOT = {IMPACT_BPS_PER_1000_LOTS} / 1000 / 10000
        base, seen, lasting, fading = nil, 0, 0, 0

        function on_slot(ctx)
          base = base or ctx.phoenix.bbo(SYMBOL).index_ticks
          local position = ctx.phoenix.position(TRADER, SYMBOL)
          local flow = position - seen
          seen = position
          fading = fading / 2
          lasting = lasting + flow * PER_LOT / 2
          fading = fading + flow * PER_LOT / 2
          local level = (PATH[ctx.elapsed + 1] or PATH[#PATH]) / 10000
          local target = math.floor(base * (1 + level + lasting + fading) + 0.5)
          ctx.override {{
            template = "phoenix-market-move",
            values = {{ symbol = SYMBOL, target_ticks = tostring(target) }},
          }}
          ctx.override {{ template = "phoenix-market-uncross", values = {{ symbol = SYMBOL }} }}
        end
        "#,
        trader = trader.account,
    );
    locker
        .register_scenario(scenario_with_script("path", source), None)
        .unwrap();

    // The default base is the next slot and activeFrom base + 1: confirming the base calls
    // nothing, so each confirmation below makes the call whose `ctx.elapsed` it checks.
    locker.confirm_current_block(&remote).await.unwrap();
    assert_eq!(
        bbo().index_price_ticks as f64,
        base,
        "the base slot calls nothing"
    );

    // The same model, in Rust: the taker buys before slot 3 and sells before slot 6.
    let per_lot = IMPACT_BPS_PER_1000_LOTS / 1000.0 / 10_000.0;
    let (mut lasting, mut fading) = (0.0, 0.0);
    for (elapsed, level_bps) in PATH_BPS.iter().enumerate().skip(1) {
        let flow = match elapsed {
            3 => LOTS,
            6 => -LOTS,
            _ => 0,
        };
        if flow != 0 {
            trader
                .place_market_order(&locker, SYMBOL, flow)
                .await
                .unwrap();
        }
        locker.confirm_current_block(&remote).await.unwrap();

        fading /= 2.0;
        lasting += flow as f64 * per_lot / 2.0;
        fading += flow as f64 * per_lot / 2.0;
        let level = *level_bps as f64 / 10_000.0;
        let expected = (base * (1.0 + level + lasting + fading)).round() as u64;
        let view = bbo();
        assert!(
            view.index_price_ticks.abs_diff(expected) <= 1,
            "slot {elapsed}: index {} against {expected}",
            view.index_price_ticks
        );
        assert!(
            view.best_bid_ticks < view.best_ask_ticks
                && view.best_bid_ticks <= expected + expected / 100
                && view.best_ask_ticks + expected / 100 >= expected,
            "slot {elapsed}: the book quotes around the level: {view:?}"
        );
    }
    // Flat again: what lasted of the buy and of the sell cancel, and what fades is nearly gone.
    assert!(lasting.abs() < 1e-12 && fading.abs() < per_lot * LOTS as f64);
}

/// An override Phoenix refuses is that override's failure: the slot goes on, the market stays
/// where it was, and the script moves it at the next slot.
#[tokio::test(flavor = "multi_thread")]
async fn a_move_phoenix_refuses_leaves_the_market_and_the_script_running() {
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let graph = phoenix_mainnet_graph().await;
    let locker = phoenix_surfnet(&graph).await;
    let (_, orderbook, spline) = graph
        .markets
        .iter()
        .find(|(symbol, _, _)| symbol == "SOL")
        .cloned()
        .unwrap();
    let bbo = || hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
    let start = bbo().index_price_ticks;
    let target = start + start / 100;

    let source = format!(
        r#"
        calls = 0
        function on_slot(ctx)
          calls = calls + 1
          local move = function(symbol, ticks)
            ctx.override {{
              template = "phoenix-market-move",
              values = {{ symbol = symbol, target_ticks = ticks }},
            }}
          end
          if calls == 1 then
            move("NOPE", "100")
            move("SOL", "not a price")
            move("SOL", "0")
          elseif calls == 3 then
            move("SOL", "{target}")
            ctx.override {{ template = "phoenix-market-uncross", values = {{ symbol = "SOL" }} }}
          end
        end
        "#
    );
    locker
        .register_scenario(scenario_with_script("refused", source), None)
        .unwrap();

    // The base slot calls nothing; then the first call's refused moves and the second call.
    locker.confirm_current_block(&remote).await.unwrap();
    locker.confirm_current_block(&remote).await.unwrap();
    locker.confirm_current_block(&remote).await.unwrap();
    assert_eq!(
        bbo().index_price_ticks,
        start,
        "the refused moves moved nothing"
    );
    locker.confirm_current_block(&remote).await.unwrap();
    assert!(bbo().index_price_ticks.abs_diff(target) <= 1);
}

/// What a script costs a slot. Each Phoenix read runs a Hawkeye view on a copy of the local VM,
/// which is the price of reading the venue's own numbers; a slot must stay inside the 400 ms a
/// mainnet slot lasts.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_reading_phoenix_every_slot_keeps_slots_fast() {
    const BLOCKS: u32 = 40;
    let remote = Some((client(), CommitmentConfig::confirmed()));
    let (locker, graph) = phoenix_behavior_locker().await;

    let time = |label: &'static str| {
        let (locker, remote) = (locker.clone(), remote.clone());
        async move {
            let started = std::time::Instant::now();
            for _ in 0..BLOCKS {
                locker.confirm_current_block(&remote).await.unwrap();
            }
            let per_block = started.elapsed() / BLOCKS;
            eprintln!("{label}: {per_block:?} a slot");
            per_block
        }
    };
    let idle = time("no script").await;

    let source = format!(
        r#"reads = 0
        function on_slot(ctx)
          local bbo = ctx.phoenix.bbo("SOL")
          local position = ctx.phoenix.position("{}", "SOL")
          assert(bbo.bid_ticks < bbo.ask_ticks and position == 1000)
          reads = reads + 1
        end"#,
        graph.trader
    );
    locker
        .register_scenario(scenario_with_script("reader", source), None)
        .unwrap();
    let reading = time("a bbo and a position read").await;
    assert_eq!(
        locker.with_svm_reader(|svm| svm.scenario_scripts.len()),
        1,
        "the script ran every slot without failing its way out"
    );
    assert!(
        // About 50 ms alone in a debug build; the bound leaves room for a loaded machine.
        reading < std::time::Duration::from_millis(400),
        "a slot with two Phoenix reads took {reading:?} ({idle:?} without)"
    );
}

/// A script's quote is what an order of that size would fill for, matched by Hawkeye against a
/// copy of the book: at the touch for a lot, further out for more, and nothing trades. A size is
/// what makes it a measure of the book: a sliver of liquidity at the touch moves the best bid and
/// ask, and hardly moves what a real order fills for.
#[tokio::test(flavor = "multi_thread")]
async fn a_script_quotes_what_an_order_would_fill_for() {
    let (locker, graph) = phoenix_behavior_locker().await;
    let (_, orderbook, spline) = graph
        .markets
        .iter()
        .find(|(symbol, _, _)| symbol == "SOL")
        .cloned()
        .unwrap();
    let top = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
    let quotes = |locker: &SurfnetSvmLocker| -> Vec<f64> {
        script_reads(
            locker,
            &format!(
                r#"function on_slot(ctx)
                     for _, side in ipairs({{ "buy", "sell" }}) do
                       for _, lots in ipairs({{ 1, 50000, 1000000 }}) do
                         local q = ctx.phoenix.quote("SOL", side, lots, "{trader}")
                         assert(q.filled and q.filled_lots == lots, side .. " " .. lots)
                         ctx.log(string.format("%.6f", q.avg_ticks))
                       end
                     end
                   end"#,
                trader = graph.trader
            ),
        )
        .unwrap()
        .iter()
        .map(|line| line.parse().unwrap())
        .collect()
    };
    let before = quotes(&locker);
    let (buys, sells) = (&before[..3], &before[3..]);
    // A lot fills at the touch.
    assert_eq!(buys[0], top.best_ask_ticks as f64);
    assert_eq!(sells[0], top.best_bid_ticks as f64);
    // More costs more, on both sides.
    assert!(
        buys[0] <= buys[1] && buys[1] <= buys[2] && buys[0] < buys[2],
        "{buys:?}"
    );
    assert!(
        sells[0] >= sells[1] && sells[1] >= sells[2] && sells[0] > sells[2],
        "{sells:?}"
    );
    // Nothing traded: the book and the quotes are as they were.
    let again = hawkeye_bbo_for_market(&graph, &locker, orderbook, spline);
    assert_eq!(
        (again.best_bid_ticks, again.best_ask_ticks),
        (top.best_bid_ticks, top.best_ask_ticks)
    );
    assert_eq!(quotes(&locker), before);

    // A taker sells through the bids: every sell quote is worse, the buy side is not.
    let taker = LocalTrader::create(&locker, 5_000_000).await.unwrap();
    taker
        .place_market_order(&locker, "SOL", -1_000_000)
        .await
        .unwrap();
    let after = quotes(&locker);
    assert!(
        after[3] < sells[0] && after[4] <= sells[1] && after[5] < sells[2],
        "{sells:?} then {after:?}"
    );
    assert!(after[2] <= buys[2] + 1.0, "{after:?}");

    // What isn't there says so, and a script can tell a book too thin for its size.
    let unknown = script_reads(
        &locker,
        &format!(
            r#"function on_slot(ctx) ctx.phoenix.quote("SOL", "hold", 1, "{}") end"#,
            graph.trader
        ),
    )
    .unwrap_err();
    assert!(unknown.contains("side is buy or sell"), "{unknown}");
    let thin = script_reads(
        &locker,
        &format!(
            r#"function on_slot(ctx)
                 local q = ctx.phoenix.quote("SOL", "buy", 4000000000, "{}")
                 ctx.log(tostring(q.filled) .. " " .. tostring(q.filled_lots < 4000000000))
               end"#,
            graph.trader
        ),
    )
    .unwrap();
    assert_eq!(thin, ["false true"]);

    // A quote runs an order on a copy of the book, so it counts as a Phoenix read: a loop of
    // them stops at the read limit, even caught with pcall.
    let looped = script_reads(
        &locker,
        &format!(
            r#"function on_slot(ctx)
                 pcall(function()
                   for i = 1, 100000 do ctx.phoenix.quote("SOL", "buy", 1, "{}") end
                 end)
               end"#,
            graph.trader
        ),
    )
    .unwrap_err();
    assert!(looped.contains("Phoenix reads"), "{looped}");
}
