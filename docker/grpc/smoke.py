"""Verify a locally signed transfer appears on a Yellowstone transaction stream."""

import argparse
import asyncio
import base64
import json
from urllib.request import Request, urlopen

import grpc
import geyser_pb2 as geyser
from geyser_pb2_grpc import GeyserStub
from solders.hash import Hash
from solders.keypair import Keypair
from solders.system_program import TransferParams, transfer
from solders.transaction import Transaction


def rpc(url, method, params):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params})
    request = Request(url, body.encode(), {"Content-Type": "application/json"})
    with urlopen(request, timeout=5) as response:
        result = json.load(response)
    if "error" in result:
        raise RuntimeError(f"{method}: {result['error']}")
    return result["result"]


async def check(args):
    payer, recipient = Keypair(), Keypair().pubkey()
    async with grpc.aio.insecure_channel(args.grpc_endpoint) as channel:
        await channel.channel_ready()
        await asyncio.to_thread(rpc, args.rpc_url, "requestAirdrop", [str(payer.pubkey()), 10_000_000])
        while True:
            balance = await asyncio.to_thread(
                rpc, args.rpc_url, "getBalance", [str(payer.pubkey()), {"commitment": "processed"}]
            )
            if balance["value"] >= 10_000_000:
                break
            await asyncio.sleep(0.2)

        request = geyser.SubscribeRequest(commitment=geyser.CommitmentLevel.Value(args.commitment.upper()))
        request.transactions["transfer"].account_include.append(str(payer.pubkey()))
        request.transactions["transfer"].failed = False
        request.slots["ready"].filter_by_commitment = True
        stream = GeyserStub(channel).Subscribe(timeout=80)
        await stream.write(request)

        # A slot on this subscription proves the server installed both filters.
        async for update in stream:
            if update.HasField("slot"):
                break
        else:
            raise RuntimeError("stream ended before the subscription became ready")

        latest = await asyncio.to_thread(rpc, args.rpc_url, "getLatestBlockhash", [{"commitment": "processed"}])
        instruction = transfer(TransferParams(from_pubkey=payer.pubkey(), to_pubkey=recipient, lamports=1_000_000))
        tx = Transaction.new_signed_with_payer(
            [instruction], payer.pubkey(), [payer], Hash.from_string(latest["value"]["blockhash"])
        )
        signature = tx.signatures[0]
        result = await asyncio.to_thread(
            rpc, args.rpc_url, "sendTransaction",
            [base64.b64encode(bytes(tx)).decode(), {"encoding": "base64", "preflightCommitment": "processed"}],
        )
        if result != str(signature):
            raise RuntimeError(f"RPC returned {result}, expected {signature}")
        print(f"Submitted {signature}; waiting for {args.commitment}", flush=True)

        async for update in stream:
            if update.HasField("transaction") and update.transaction.transaction.signature == bytes(signature):
                print(f"Received {signature} at {args.commitment} in slot {update.transaction.slot}", flush=True)
                return
        raise RuntimeError(f"stream ended before delivering {signature}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rpc-url", default="http://127.0.0.1:8899")
    parser.add_argument("--grpc-endpoint", default="127.0.0.1:10000")
    parser.add_argument("--commitment", choices=["processed", "confirmed", "finalized"], default="confirmed")
    asyncio.run(asyncio.wait_for(check(parser.parse_args()), timeout=90))
