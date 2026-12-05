# /// script
# requires-python = ">=3.11"
# dependencies = ["solders==0.29.0"]
# ///
"""Execute the real Forecast issuer lifecycle against a prepared local Surfpool."""

import argparse
import base64
import hashlib
import json
import struct
import time
from enum import IntEnum
from pathlib import Path

from harness import CLOCK, FIXTURE_PATH, OWNER, Harness
from solders.instruction import AccountMeta, Instruction
from solders.pubkey import Pubkey

ISSUER = "2sVcg2dBSUzXkmdZ8M5cp1LbnzDrWJmr6hktkHwB8nY3"
PAIR = [
    "caller_authority",
    "market",
    "market_authority",
    "settlement_mint",
    "yes_mint",
    "no_mint",
    "caller_settlement_account",
    "caller_yes_account",
    "caller_no_account",
    "collateral_vault",
    "settlement_token_program",
    "outcome_token_program",
]
REDEEM = [
    "caller_authority",
    "market",
    "market_authority",
    "settlement_mint",
    "outcome_mint",
    "caller_outcome_account",
    "caller_settlement_account",
    "collateral_vault",
    "settlement_token_program",
    "outcome_token_program",
]
# Small synthetic inventory proves conservation without requiring live liquidity.
START_USDC = 100_000_000
PAIR_AMOUNT = 10_000_000
# 64 slots exceed the five-second override wait at the default 250 ms slot time.
OVERRIDE_SLOT_ADVANCE = 64


class Outcome(IntEnum):
    YES = 0
    NO = 1


def derive_accounts():
    program = Pubkey.from_string(ISSUER)
    market_id = hashlib.sha256(b"mtx-forecast-offline-lifecycle-v1").digest()[:8]
    market = Pubkey.find_program_address([b"market", market_id], program)[0]
    accounts = {
        "caller_authority": OWNER,
        "program": ISSUER,
        "settlement_mint": "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v",
        "settlement_token_program": "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA",
        "outcome_token_program": "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb",
        "associated_token_program": "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL",
        "system_program": "11111111111111111111111111111111",
        "market": str(market),
    }
    for name in ["market_authority", "yes_mint", "no_mint"]:
        accounts[name] = str(
            Pubkey.find_program_address([name.encode(), bytes(market)], program)[0]
        )
    for name, seed in [
        ("config", b"config"),
        ("event_authority", b"__event_authority"),
    ]:
        accounts[name] = str(Pubkey.find_program_address([seed], program)[0])
    accounts["collateral_vault"] = associated(
        accounts, accounts["market_authority"], "settlement"
    )
    for side in ["settlement", "yes", "no"]:
        accounts["caller_" + side + "_account"] = associated(accounts, OWNER, side)
    assert accounts["yes_mint"] != accounts["no_mint"]
    return market_id, accounts


def associated(accounts, owner, side):
    token = accounts[
        "settlement_token_program" if side == "settlement" else "outcome_token_program"
    ]
    mint = accounts[side + "_mint"]
    seeds = [bytes(Pubkey.from_string(key)) for key in [owner, token, mint]]
    return str(
        Pubkey.find_program_address(
            seeds, Pubkey.from_string(accounts["associated_token_program"])
        )[0]
    )


def fixture_instruction(fixture, accounts, market_id, name, corrupt=False):
    record = fixture[name]
    data = bytes.fromhex(record["data_hex"])
    if name == "create":
        data = data[:8] + market_id + data[16:]
    if corrupt:
        # Corrupt a signed report byte, not the outer instruction discriminator.
        data = data[:130] + bytes([data[130] ^ 1]) + data[131:]
    metas = [
        AccountMeta(
            Pubkey.from_string(accounts.get(entry["name"], entry["name"])),
            entry["signer"],
            entry["writable"],
        )
        for entry in record["accounts"]
    ]
    return Instruction(Pubkey.from_string(ISSUER), data, metas)


def instruction(accounts, name, arguments, names):
    data = hashlib.sha256(("global:" + name).encode()).digest()[:8] + arguments
    readonly = {"market_authority", "settlement_token_program", "outcome_token_program"}
    metas = [
        AccountMeta(
            Pubkey.from_string(accounts[key]),
            accounts[key] == OWNER,
            key not in readonly,
        )
        for key in names
    ]
    return Instruction(Pubkey.from_string(ISSUER), data, metas)


def redeem(accounts, side):
    assert isinstance(side, Outcome)
    name = "yes" if side == Outcome.YES else "no"
    selected = {
        **accounts,
        "outcome_mint": accounts[name + "_mint"],
        "caller_outcome_account": accounts["caller_" + name + "_account"],
    }
    return instruction(
        selected,
        "redeem_winnings",
        bytes([side]) + struct.pack("<Q", PAIR_AMOUNT),
        REDEEM,
    )


def balances(harness, accounts):
    names = [
        "caller_settlement_account",
        "caller_yes_account",
        "caller_no_account",
        "collateral_vault",
    ]
    amounts = {
        name: int(
            harness.rpc("getTokenAccountBalance", [accounts[name]])["value"]["amount"]
        )
        for name in names
    }
    for side in ["yes", "no"]:
        amounts[side + "_supply"] = int(
            harness.rpc("getTokenSupply", [accounts[side + "_mint"]])["value"]["amount"]
        )
    return amounts


def prepare(harness, accounts, fixture, market_id):
    harness.verify_fixture(fixture)
    harness.rpc("surfnet_setAccount", [OWNER, {"lamports": 100_000_000_000}])
    harness.set_clock(fixture["create"]["timestamp"], fixture["create"]["slot"])
    harness.transact(
        "create_market", fixture_instruction(fixture, accounts, market_id, "create")
    )
    # Seed only initial collateral and empty token accounts, never outcome balances.
    for side in ["settlement", "yes", "no"]:
        amount = START_USDC if side == "settlement" else 0
        token = accounts[
            "settlement_token_program"
            if side == "settlement"
            else "outcome_token_program"
        ]
        harness.rpc(
            "surfnet_setTokenAccount",
            [OWNER, accounts[side + "_mint"], {"amount": amount}, token],
        )
    initial = balances(harness, accounts)
    assert initial["caller_settlement_account"] == START_USDC
    assert initial["yes_supply"] == initial["no_supply"] == 0
    return initial


def apply_override(harness, accounts, template, values, expected_fields):
    clock = base64.b64decode(harness.account(CLOCK)["data"][0])
    before = base64.b64decode(harness.account(accounts["market"])["data"][0])
    assert len(before) == 676 and before[:8].hex() == "dbbed53700e3c69a"
    assert before[8] == 1 and before[17:22] == bytes([1, 0, 1, 0, 1])
    assert harness.account(accounts["market"])["owner"] == ISSUER
    expected = bytearray(before)
    for offset, width, value in expected_fields:
        expected[offset : offset + width] = value.to_bytes(width, "little", signed=True)
    harness.rpc(
        "surfnet_registerScenario",
        [
            {
                "id": template,
                "name": template,
                "description": "Offline Forecast proof",
                "tags": [],
                "overrides": [
                    {
                        "id": template,
                        "templateId": template,
                        "values": values,
                        "scenarioRelativeSlot": 1,
                        "enabled": True,
                        "fetchBeforeUse": False,
                        "account": {"pubkey": accounts["market"]},
                    }
                ],
            }
        ],
    )
    harness.rpc("surfnet_resumeClock", [])
    try:
        # A local override runs in the next slot; allow at most five seconds.
        for _ in range(100):
            observed = base64.b64decode(harness.account(accounts["market"])["data"][0])
            if observed == expected:
                return
            time.sleep(0.05)
        raise AssertionError(
            "registered Forecast override did not produce expected bytes"
        )
    finally:
        # Slot production is needed to apply overrides, but host scheduling must not
        # change the timestamps or slots seen by the following issuer transaction.
        harness.set_clock(
            struct.unpack_from("<q", clock, 32)[0],
            struct.unpack_from("<Q", clock, 0)[0] + OVERRIDE_SLOT_ADVANCE,
        )


def check_window(harness, accounts, fixture, market_id):
    opening = fixture["update"]["timestamp"] - 2
    closing = fixture["resolve"]["timestamp"] - 10
    for delta in [60, 0]:
        apply_override(
            harness,
            accounts,
            "jupiter-forecast-round-window",
            {
                "opening_timestamp": opening + delta,
                "closing_timestamp": closing + delta,
                "expiry_timestamp": closing + delta,
            },
            [
                (54, 8, opening + delta),
                (62, 8, closing + delta),
                (584, 8, closing + delta),
            ],
        )
        if delta:
            harness.transact(
                "reject_wrong_observation_window",
                fixture_instruction(fixture, accounts, market_id, "update"),
                "InvalidChainlinkTimestamp",
            )


def run(harness, fixture, shock):
    market_id, accounts = derive_accounts()
    initial = prepare(harness, accounts, fixture, market_id)
    pair = instruction(accounts, "create_pair", struct.pack("<Q", PAIR_AMOUNT), PAIR)
    harness.transact("create_pair", pair)
    funded = balances(harness, accounts)
    assert funded["caller_settlement_account"] == START_USDC - PAIR_AMOUNT
    assert funded["collateral_vault"] == PAIR_AMOUNT
    assert funded["yes_supply"] == funded["no_supply"] == PAIR_AMOUNT
    harness.transact(
        "reject_early_redemption", redeem(accounts, Outcome.NO), "MarketNotResolved"
    )
    assert balances(harness, accounts) == funded
    harness.set_clock(fixture["update"]["timestamp"], fixture["update"]["slot"])
    check_window(harness, accounts, fixture, market_id)
    harness.transact(
        "opening_oracle_report",
        fixture_instruction(fixture, accounts, market_id, "update"),
    )
    if shock:
        apply_override(
            harness,
            accounts,
            "jupiter-forecast-opening-price",
            {"opening_price": "1000000000000000000"},
            [(70, 16, 1_000_000_000_000_000_000)],
        )
    final, winning_name = resolve_and_redeem(
        harness, fixture, accounts, market_id, funded, pair, shock
    )
    return {
        "scope": "issuer_pair_resolution_redemption",
        "passed": True,
        "winner": winning_name,
        "synthetic_opening_price": shock,
        "swap_route_tested": False,
        "initial": initial,
        "funded": funded,
        "final": final,
        "receipts": harness.receipts,
    }


def resolve_and_redeem(harness, fixture, accounts, market_id, funded, pair, shock):
    winner = Outcome.YES if shock else Outcome.NO
    loser = Outcome.NO if shock else Outcome.YES
    harness.set_clock(fixture["resolve"]["timestamp"], fixture["resolve"]["slot"])
    harness.transact(
        "reject_corrupt_report",
        fixture_instruction(fixture, accounts, market_id, "resolve", True),
        "failed",
    )
    harness.transact(
        "resolve_verified_report",
        fixture_instruction(fixture, accounts, market_id, "resolve"),
    )
    harness.transact(
        "reject_losing_redemption", redeem(accounts, loser), "ZeroPayoutSide"
    )
    assert balances(harness, accounts) == funded
    harness.transact("redeem_winner", redeem(accounts, winner))
    final = balances(harness, accounts)
    assert final["caller_settlement_account"] == START_USDC
    winning_name, losing_name = ("yes", "no") if shock else ("no", "yes")
    assert (
        final["caller_" + winning_name + "_account"]
        == final[winning_name + "_supply"]
        == 0
    )
    assert final["collateral_vault"] == 0
    assert (
        final["caller_" + losing_name + "_account"]
        == final[losing_name + "_supply"]
        == PAIR_AMOUNT
    )
    harness.transact(
        "reject_second_redemption", redeem(accounts, winner), "insufficient funds"
    )
    harness.transact("reject_resolved_pair", pair, "MarketNotOpen")
    assert balances(harness, accounts) == final
    return final, winning_name


def main():
    if not __debug__:
        raise RuntimeError("Run this verification without Python optimization flags")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rpc", required=True)
    parser.add_argument("--shock", action="store_true")
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    fixture = json.loads(FIXTURE_PATH.read_text())
    result = run(Harness(args.rpc), fixture, args.shock)
    with args.output.open("x") as output:
        json.dump(result, output, indent=2)
        output.write("\n")
    print("PASS: issuer lifecycle; Jupiter swap routing is not covered.")


if __name__ == "__main__":
    main()
