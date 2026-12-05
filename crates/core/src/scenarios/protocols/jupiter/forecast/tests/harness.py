"""Local-only transport for the Forecast issuer experiment."""

import base64
import hashlib
import json
import struct
import time
import urllib.parse
import urllib.request
from pathlib import Path

from solders.compute_budget import set_compute_unit_limit
from solders.hash import Hash
from solders.keypair import Keypair
from solders.message import Message
from solders.transaction import Transaction

# The largest fixture response contains a program binary under 2 MiB.
RESPONSE_BYTES_MAX = 8 * 1024 * 1024
TIMEOUT_SECONDS = 30
KEY = Keypair.from_seed(
    hashlib.sha256(b"mtx-forecast-synthetic-fixture-admin").digest()
)
OWNER = str(KEY.pubkey())
CLOCK = "SysvarC1ock11111111111111111111111111111111"
FIXTURE_PATH = Path(__file__).with_name("fixture.json")


class Harness:
    def __init__(self, url):
        parsed = urllib.parse.urlsplit(url)
        if parsed.scheme != "http" or parsed.hostname not in {
            "localhost",
            "127.0.0.1",
            "::1",
        }:
            raise ValueError("transaction transport requires a loopback HTTP RPC")
        self.url = url
        self.counter = 0
        self.receipts = []

    def rpc(self, method, params):
        allowed = {
            "getAccountInfo",
            "getLatestBlockhash",
            "getTokenAccountBalance",
            "getTokenSupply",
            "getTransaction",
            "simulateTransaction",
            "sendTransaction",
            "surfnet_pauseClock",
            "surfnet_resumeClock",
            "surfnet_registerScenario",
            "surfnet_timeTravel",
            "surfnet_setAccount",
            "surfnet_setTokenAccount",
        }
        assert method in allowed, "unexpected RPC capability"
        payload = json.dumps(
            {"jsonrpc": "2.0", "id": 1, "method": method, "params": params}
        ).encode()
        request = urllib.request.Request(
            self.url, data=payload, headers={"Content-Type": "application/json"}
        )
        with urllib.request.urlopen(request, timeout=TIMEOUT_SECONDS) as response:
            raw = response.read(RESPONSE_BYTES_MAX + 1)
        if len(raw) > RESPONSE_BYTES_MAX:
            raise ValueError("RPC response exceeds limit")
        body = json.loads(raw)
        if "error" in body:
            raise RuntimeError(body["error"])
        return body["result"]

    def account(self, address):
        value = self.rpc("getAccountInfo", [address, {"encoding": "base64"}])["value"]
        assert value is not None, "required fixture account is missing"
        return value

    def set_clock(self, timestamp, slot):
        self.rpc("surfnet_pauseClock", [])
        # Explicit slot/time restoration makes historical signed reports replayable.
        self.rpc(
            "surfnet_timeTravel",
            [{"absoluteSlotAt": {"slot": slot, "timestamp": timestamp * 1000}}],
        )
        observed = base64.b64decode(self.account(CLOCK)["data"][0])
        assert struct.unpack_from("<q", observed, 32)[0] == timestamp
        assert struct.unpack_from("<Q", observed, 0)[0] == slot

    def transact(self, label, instruction, expected_error=None):
        # A different CU limit prevents duplicate signatures while the clock is paused.
        self.counter += 1
        assert self.counter <= 100, "bound transactions per experiment"
        instructions = [set_compute_unit_limit(500_000 + self.counter), instruction]
        blockhash = Hash.from_string(
            self.rpc("getLatestBlockhash", [])["value"]["blockhash"]
        )
        transaction = Transaction([KEY], Message(instructions, KEY.pubkey()), blockhash)
        encoded = base64.b64encode(bytes(transaction)).decode()
        result = self.rpc(
            "simulateTransaction", [encoded, {"encoding": "base64", "sigVerify": True}]
        )["value"]
        logs = result.get("logs") or []
        if expected_error:
            assert result["err"] is not None, label + " unexpectedly succeeded"
            assert any(expected_error in line for line in logs), (label, result)
            if label == "reject_corrupt_report":
                assert "Program log: Instruction: Verify" in logs, (
                    "report must reach real verifier"
                )
                assert result["err"] == {"InstructionError": [1, {"Custom": 6007}]}, (
                    result
                )
            self.receipts.append(
                {"step": label, "rejected": True, "error": result["err"]}
            )
            return
        assert result["err"] is None, (label, result)
        signature = self.rpc(
            "sendTransaction", [encoded, {"encoding": "base64", "skipPreflight": False}]
        )
        status = None
        # A paused local clock cannot advance commitment. Require the processed receipt.
        for _ in range(40):
            status = self.rpc(
                "getTransaction",
                [
                    signature,
                    {
                        "encoding": "json",
                        "commitment": "processed",
                        "maxSupportedTransactionVersion": 0,
                    },
                ],
            )
            if status is not None:
                break
            time.sleep(0.05)
        assert status is not None and status["meta"]["err"] is None, (label, status)
        self.receipts.append(
            {"step": label, "rejected": False, "compute_units": result["unitsConsumed"]}
        )

    def verify_fixture(self, fixture):
        for address, expected in fixture["snapshot_data_sha256"].items():
            data = base64.b64decode(self.account(address)["data"][0])
            assert hashlib.sha256(data).hexdigest() == expected, (
                "fixture hash mismatch: " + address
            )
