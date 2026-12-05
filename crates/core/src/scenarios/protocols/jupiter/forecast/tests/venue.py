"""Offline prediction-venue trading with synthetic quotes and real program binaries."""

import argparse
import base64
import json
import struct
from pathlib import Path

from harness import FIXTURE_PATH, KEY, OWNER, Harness
from lifecycle import (
    Outcome,
    associated,
    balances,
    derive_accounts,
    fixture_instruction,
    prepare,
    redeem,
)
from solders.instruction import AccountMeta, Instruction
from solders.pubkey import Pubkey

PROGRAM = "2DNbzPochEcyCcWMbL4d9S3u9QqQEj5bbe6cSZFvKsbh"
TREASURY = "5cNfA978vbzr79wD5Me7Zg2TKcyJK3tM5kdMLTiTZtMT"
# Small synthetic balances keep every transfer exactly representable in USDC atoms.
TREASURY_AMOUNT = 1_000_000_000
TRADE_AMOUNT = 5_000_000
TOTAL_COLLATERAL = 1_100_000_000
POOL_BYTES = 2048


def run(harness):
    fixture = json.loads(FIXTURE_PATH.read_text())
    harness.verify_fixture(fixture)
    harness.verify_fixture(
        json.loads(FIXTURE_PATH.with_name("venue.fixture.json").read_text())
    )
    market_id, accounts = derive_accounts()
    prepare(harness, accounts, fixture, market_id)
    venue = create_venue(harness, accounts)
    create_trader_accounts(harness, accounts)
    harness.rpc(
        "surfnet_setTokenAccount",
        [
            TREASURY,
            accounts["settlement_mint"],
            {"amount": TREASURY_AMOUNT},
            accounts["settlement_token_program"],
        ],
    )
    harness.set_clock(fixture["update"]["timestamp"], fixture["update"]["slot"])
    harness.transact(
        "opening", fixture_instruction(fixture, accounts, market_id, "update")
    )
    quote = synthetic_quote(harness, venue["pool"], fixture["update"]["slot"])
    write_quote(harness, venue["pool"], quote)
    assert_collateral(harness, accounts, venue)
    reject_invalid_trades(harness, accounts, venue, fixture, quote)
    harness.transact(
        "buy_yes", swap(accounts, venue, Outcome.YES, True, TRADE_AMOUNT, 1)
    )
    assert balances(harness, accounts)["caller_yes_account"] == 10_000_000
    assert_collateral(harness, accounts, venue)
    harness.transact(
        "sell_yes_half", swap(accounts, venue, Outcome.YES, False, TRADE_AMOUNT, 1)
    )
    assert balances(harness, accounts)["caller_settlement_account"] == 97_500_000
    assert_collateral(harness, accounts, venue)
    harness.transact("buy_no", swap(accounts, venue, Outcome.NO, True, TRADE_AMOUNT, 1))
    assert balances(harness, accounts)["caller_no_account"] == 10_000_000
    assert_collateral(harness, accounts, venue)
    harness.set_clock(fixture["resolve"]["timestamp"], fixture["resolve"]["slot"])
    harness.transact(
        "resolve", fixture_instruction(fixture, accounts, market_id, "resolve")
    )
    harness.transact("redeem_no", redeem(accounts, Outcome.NO))
    harness.transact("settle_venue", settlement(accounts, venue))
    final = balances(harness, accounts)
    assert final["caller_settlement_account"] == 102_500_000
    assert final["collateral_vault"] == final["no_supply"] == 0
    assert token_amount(harness, venue["treasury_vault"]) == 997_500_000
    assert token_amount(harness, venue["settlement"]) == 0
    assert_collateral(harness, accounts, venue)
    return {
        "scope": "synthetic_quotes_real_venue_and_issuer",
        "final": final,
        "treasury_usdc": token_amount(harness, venue["treasury_vault"]),
        "receipts": harness.receipts,
    }


def instruction(data, names, writable):
    assert 1 <= len(names) <= 18
    assert all(0 <= index < len(names) for index in writable)
    return Instruction(
        Pubkey.from_string(PROGRAM),
        data,
        [
            AccountMeta(Pubkey.from_string(key), key == OWNER, index in writable)
            for index, key in enumerate(names)
        ],
    )


def create_venue(harness, accounts):
    pool = str(
        Pubkey.find_program_address(
            [
                b"pred_market",
                bytes(Pubkey.from_string(accounts["yes_mint"])),
                bytes(Pubkey.from_string(accounts["no_mint"])),
            ],
            Pubkey.from_string(PROGRAM),
        )[0]
    )
    venue = {
        side: associated(accounts, pool, side) for side in ["yes", "no", "settlement"]
    }
    venue.update(pool=pool, treasury_vault=associated(accounts, TREASURY, "settlement"))
    treasury = bytearray(base64.b64decode(harness.account(TREASURY)["data"][0]))
    assert len(treasury) == 128 and treasury[:8] == b"PREDTRS\0"
    # Treasury PDA depends on collateral mint, so a synthetic admin preserves its seeds.
    treasury[16:48] = bytes(KEY.pubkey())
    treasury[80:96] = bytes(16)
    harness.rpc("surfnet_setAccount", [TREASURY, {"data": treasury.hex()}])
    assert base64.b64decode(harness.account(TREASURY)["data"][0]) == treasury
    optout = str(
        Pubkey.find_program_address(
            [
                b"auto_settle_opt_out",
                bytes(Pubkey.from_string(accounts["market"])),
                bytes(Pubkey.from_string(pool)),
            ],
            Pubkey.from_string(accounts["program"]),
        )[0]
    )
    names = [
        OWNER,
        OWNER,
        OWNER,
        TREASURY,
        pool,
        accounts["market"],
        accounts["yes_mint"],
        accounts["no_mint"],
        venue["yes"],
        venue["no"],
        venue["settlement"],
        accounts["settlement_mint"],
        accounts["system_program"],
        accounts["outcome_token_program"],
        accounts["settlement_token_program"],
        accounts["associated_token_program"],
        accounts["program"],
        optout,
    ]
    # Market index and metadata key are synthetic; default fee configuration is unchanged.
    data = (
        bytes([2])
        + struct.pack("<I", 1)
        + bytes(KEY.pubkey())
        + bytes.fromhex("ffffffff")
    )
    harness.transact(
        "create_venue", instruction(data, names, {0, 1, 3, 4, 8, 9, 10, 17})
    )
    assert len(base64.b64decode(harness.account(pool)["data"][0])) == POOL_BYTES
    return venue


def create_trader_accounts(harness, accounts):
    for side in ["yes", "no"]:
        account = accounts["caller_" + side + "_account"]
        # Replace the issuer-only fixture's minimal account with a real Token-2022 ATA.
        assert token_amount(harness, account) == 0
        harness.rpc(
            "surfnet_setAccount",
            [
                account,
                {
                    "lamports": 0,
                    "owner": accounts["system_program"],
                    "data": "",
                },
            ],
        )
        names = [
            OWNER,
            account,
            OWNER,
            accounts[side + "_mint"],
            accounts["system_program"],
            accounts["outcome_token_program"],
        ]
        metas = [
            AccountMeta(Pubkey.from_string(key), index == 0, index in {0, 1})
            for index, key in enumerate(names)
        ]
        harness.transact(
            "create_trader_" + side,
            Instruction(
                Pubkey.from_string(accounts["associated_token_program"]),
                bytes([1]),
                metas,
            ),
        )
        assert token_amount(harness, account) == 0


def synthetic_quote(harness, pool, slot):
    data = bytearray(base64.b64decode(harness.account(pool)["data"][0]))
    assert len(data) == POOL_BYTES and data[:8] == b"PREDMKT\0"
    for offset, value in [
        (240, TREASURY_AMOUNT),
        (264, slot),
        (296, slot - 1),
        (1024, TREASURY_AMOUNT),
    ]:
        struct.pack_into("<Q", data, offset, value)
    # Each side has ten 16-byte levels. Equal bid/ask capacity and zero tick offsets
    # produce a deterministic 50-cent market. These are synthetic scenario inputs,
    # not a claim that today's live venue offers these quotes or this liquidity.
    for offset in [304, 464, 656, 816]:
        for level in range(10):
            struct.pack_into("<QQ", data, offset + 16 * level, 1000 + (1000 << 32), 0)
    data[272:288] = (2**87).to_bytes(16, "little")
    data[984:1016] = bytes(32)
    return data


def write_quote(harness, pool, data):
    assert len(data) == POOL_BYTES and data[:8] == b"PREDMKT\0"
    harness.rpc("surfnet_setAccount", [pool, {"data": data.hex()}])
    observed = harness.account(pool)
    assert observed["owner"] == PROGRAM
    assert base64.b64decode(observed["data"][0]) == data


def swap(accounts, venue, outcome, buying, amount, minimum):
    assert isinstance(outcome, Outcome) and isinstance(buying, bool)
    assert 0 < amount <= TRADE_AMOUNT and 0 < minimum <= 100_000_000
    side = "yes" if outcome == Outcome.YES else "no"
    names = [
        OWNER,
        accounts["caller_settlement_account"],
        accounts["caller_" + side + "_account"],
        venue["pool"],
        venue["yes"],
        venue["no"],
        venue["settlement"],
        TREASURY,
        venue["treasury_vault"],
        accounts["program"],
        accounts["market"],
        accounts["collateral_vault"],
        accounts["yes_mint"],
        accounts["no_mint"],
        accounts["outcome_token_program"],
        accounts["settlement_token_program"],
        accounts["settlement_mint"],
        accounts["market_authority"],
    ]
    data = bytes([5]) + struct.pack("<QBBQ", amount, int(outcome), int(buying), minimum)
    return instruction(data, names, set(range(14)) - {9})


def settlement(accounts, venue):
    names = [
        OWNER,
        TREASURY,
        venue["pool"],
        venue["yes"],
        venue["no"],
        venue["settlement"],
        venue["treasury_vault"],
        accounts["program"],
        accounts["market"],
        accounts["collateral_vault"],
        accounts["yes_mint"],
        accounts["no_mint"],
        accounts["outcome_token_program"],
        accounts["settlement_token_program"],
        accounts["settlement_mint"],
        accounts["market_authority"],
    ]
    return instruction(bytes.fromhex("060000"), names, set(range(12)) - {7})


def token_amount(harness, address):
    data = base64.b64decode(harness.account(address)["data"][0])
    assert len(data) >= 165
    return struct.unpack_from("<Q", data, 64)[0]


def assert_collateral(harness, accounts, venue):
    addresses = [
        accounts["caller_settlement_account"],
        accounts["collateral_vault"],
        venue["settlement"],
        venue["treasury_vault"],
    ]
    amounts = [token_amount(harness, address) for address in addresses]
    assert sum(amounts) == TOTAL_COLLATERAL, amounts
    assert all(0 <= amount <= TOTAL_COLLATERAL for amount in amounts)


def reject_invalid_trades(harness, accounts, venue, fixture, quote):
    original = balances(harness, accounts)
    harness.transact(
        "reject_minimum_output",
        swap(
            accounts,
            venue,
            Outcome.YES,
            True,
            TRADE_AMOUNT,
            100_000_000,
        ),
        "custom program error",
    )
    assert harness.receipts[-1]["error"] == {"InstructionError": [1, {"Custom": 11}]}
    assert balances(harness, accounts) == original
    # Venue rejects a quote older than five slots. Time stays within the real round.
    slot = fixture["update"]["slot"] + 6
    harness.set_clock(fixture["update"]["timestamp"], slot)
    trade = swap(accounts, venue, Outcome.YES, True, TRADE_AMOUNT, 1)
    harness.transact("reject_stale_quote", trade, "custom program error")
    assert harness.receipts[-1]["error"] == {"InstructionError": [1, {"Custom": 8}]}
    assert balances(harness, accounts) == original
    struct.pack_into("<Q", quote, 264, slot)
    empty = bytearray(quote)
    empty[304:624] = bytes(320)
    write_quote(harness, venue["pool"], empty)
    harness.transact("reject_empty_liquidity", trade, "custom program error")
    assert harness.receipts[-1]["error"] == {"InstructionError": [1, {"Custom": 7}]}
    assert balances(harness, accounts) == original
    write_quote(harness, venue["pool"], quote)
    assert_collateral(harness, accounts, venue)


def main():
    if not __debug__:
        raise RuntimeError("Run verification without Python optimization flags")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rpc", required=True)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    result = run(Harness(args.rpc))
    with args.output.open("x") as output:
        json.dump(result, output, indent=2)
        output.write("\n")


if __name__ == "__main__":
    main()
