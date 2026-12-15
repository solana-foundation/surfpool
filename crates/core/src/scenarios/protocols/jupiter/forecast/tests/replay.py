# /// script
# requires-python = ">=3.11"
# dependencies = ["solders==0.29.0"]
# ///
"""Run two isolated offline issuer lifecycles and require identical results."""

import argparse
import gzip
import json
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
from pathlib import Path

from harness import Harness

DIRECTORY = Path(__file__).resolve().parent
# Fixture JSON is 2.9 MiB uncompressed; reject accidental oversized replacements.
SNAPSHOT_BYTES_MAX = 8 * 1024 * 1024
# Local startup and one lifecycle normally finish in seconds.
STARTUP_ATTEMPTS_MAX = 60
LIFECYCLE_TIMEOUT_SECONDS = 60
# Preserve enough startup context without flooding CI with an unbounded server log.
FAILURE_LOG_BYTES_MAX = 64 * 1024


def ports():
    listeners = []
    try:
        for _ in range(3):
            listener = socket.socket()
            listener.bind(("127.0.0.1", 0))
            listeners.append(listener)
        selected = [listener.getsockname()[1] for listener in listeners]
        assert len(set(selected)) == 3
        return selected
    finally:
        for listener in listeners:
            listener.close()


def replay(binary, directory, snapshot, shock, lifecycle="lifecycle.py"):
    rpc_port, websocket_port, studio_port = ports()
    url = "http://127.0.0.1:" + str(rpc_port)
    command = [
        binary,
        "start",
        "--offline",
        "--no-tui",
        "--no-studio",
        "--no-deploy",
        "--port",
        str(rpc_port),
        "--ws-port",
        str(websocket_port),
        "--studio-port",
        str(studio_port),
        "--snapshot",
        str(snapshot),
        "--airdrop-amount",
        "0",
        "--log-level",
        "none",
        "--log-path",
        str(directory / "logs"),
    ]
    with (directory / "server.log").open("w") as logs:
        server = subprocess.Popen(command, cwd=directory, stdout=logs, stderr=logs)
        try:
            wait_ready(server, url)
            output = directory / "result.json"
            subprocess.run(
                [
                    sys.executable,
                    str(DIRECTORY / lifecycle),
                    "--rpc",
                    url,
                    "--output",
                    str(output),
                    *(["--shock"] if shock else []),
                ],
                check=True,
                timeout=LIFECYCLE_TIMEOUT_SECONDS,
            )
            return json.loads(output.read_text())
        except Exception:
            logs.flush()
            with (directory / "server.log").open("rb") as failure_log:
                failure_log.seek(0, 2)
                length = failure_log.tell()
                failure_log.seek(max(0, length - FAILURE_LOG_BYTES_MAX))
                print(
                    failure_log.read(FAILURE_LOG_BYTES_MAX).decode(
                        "utf-8", errors="replace"
                    ),
                    file=sys.stderr,
                )
            raise
        finally:
            server.terminate()
            try:
                server.wait(timeout=5)
            except subprocess.TimeoutExpired:
                server.kill()
                server.wait(timeout=5)


def wait_ready(server, url):
    harness = Harness(url)
    for _ in range(STARTUP_ATTEMPTS_MAX):
        if server.poll() is not None:
            raise RuntimeError("local Surfpool exited before becoming ready")
        try:
            harness.rpc("getLatestBlockhash", [])
            return
        except (urllib.error.URLError, TimeoutError):
            # Connection refusal is expected while the child binds its socket.
            time.sleep(0.1)
    raise TimeoutError("local Surfpool did not become ready")


def replay_trading(binary, root, snapshot, issuer_data):
    with gzip.open(DIRECTORY / "venue.snapshot.json.gz", "rb") as compressed:
        venue_data = compressed.read(SNAPSHOT_BYTES_MAX + 1)
    assert len(venue_data) <= SNAPSHOT_BYTES_MAX
    combined = json.loads(issuer_data)
    extra = json.loads(venue_data)
    assert combined.keys().isdisjoint(extra), (
        "venue fixture cannot replace issuer programs"
    )
    combined.update(extra)
    snapshot.write_text(json.dumps(combined))
    trading = []
    for index in range(2):
        directory = root / f"trading-{index}"
        directory.mkdir()
        trading.append(replay(binary, directory, snapshot, False, "venue.py"))
    assert trading[0] == trading[1], ("trading replays diverged", trading)
    return trading[0]


def main():
    if not __debug__:
        raise RuntimeError("Run this verification without Python optimization flags")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--surfpool", default="surfpool")
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    binary = shutil.which(args.surfpool)
    if binary is None:
        parser.error("Surfpool binary not found")
    version = subprocess.check_output(
        [binary, "--version"], text=True, timeout=5
    ).strip()
    if args.output.exists():
        parser.error("output already exists")
    with tempfile.TemporaryDirectory(prefix="forecast-replay-") as temporary:
        root = Path(temporary)
        with gzip.open(DIRECTORY / "fixture.snapshot.json.gz", "rb") as compressed:
            data = compressed.read(SNAPSHOT_BYTES_MAX + 1)
        assert len(data) <= SNAPSHOT_BYTES_MAX
        snapshot = root / "snapshot.json"
        snapshot.write_bytes(data)
        variants = {}
        for shock in [False, True]:
            results = []
            for index in range(2):
                directory = root / f"{shock}-{index}"
                directory.mkdir()
                results.append(replay(binary, directory, snapshot, shock))
            assert results[0] == results[1], ("fresh offline replays diverged", results)
            variants["shock" if shock else "control"] = results[0]
        assert variants["control"]["winner"] == "no"
        assert variants["shock"]["winner"] == "yes"
        trading = replay_trading(binary, root, snapshot, data)
        result = {
            "surfpool": version,
            "identical_runs_per_variant": 2,
            "trading": trading,
            **variants,
        }
        with args.output.open("x") as output:
            json.dump(result, output, indent=2)
            output.write("\n")
    print(
        "PASS: four issuer lifecycles and two identical venue trading lifecycles offline."
    )


if __name__ == "__main__":
    main()
