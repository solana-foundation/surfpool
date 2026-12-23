const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");

const { Surfnet } = require("../dist");

const SPL_TOKEN_PROGRAM = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
const NATIVE_MINT = "So11111111111111111111111111111111111111112";
const STARTUP_AIRDROP_LAMPORTS = 1_000_000_000;

test("startWithConfig supports custom payer, extra airdrops, instanceId, and drainEvents", async () => {
  const payer = Surfnet.newKeypair();
  const extra = Surfnet.newKeypair();
  const surfnet = Surfnet.startWithConfig({
    offline: true,
    blockProductionMode: "manual",
    airdropSol: STARTUP_AIRDROP_LAMPORTS,
    airdropAddresses: [extra.publicKey],
    payerSecretKey: Uint8Array.from(payer.secretKey),
  });

  assert.equal(surfnet.payer, payer.publicKey);
  assert.match(surfnet.rpcUrl, /^http:\/\//);
  assert.match(surfnet.wsUrl, /^ws:\/\//);
  assert.ok(surfnet.instanceId.length > 0, "expected instanceId");

  assert.equal(await getBalance(surfnet.rpcUrl, payer.publicKey), STARTUP_AIRDROP_LAMPORTS);
  assert.equal(await getBalance(surfnet.rpcUrl, extra.publicKey), STARTUP_AIRDROP_LAMPORTS);

  const events = surfnet.drainEvents();
  assert.ok(Array.isArray(events));
});

test("startWithConfig accepts feature-gate enable/disable lists", async () => {
  const surfnet = Surfnet.startWithConfig({
    enableFeatures: ["enable-loader-v4"],
    disableFeatures: ["blake3_syscall_enabled"],
  });
  assert.ok(surfnet.instanceId.length > 0);

  // Unknown feature name should reject with InvalidArg.
  assert.throws(
    () => Surfnet.startWithConfig({ enableFeatures: ["not-a-real-feature"] }),
    /Invalid enableFeatures/,
  );
});

test("startWithConfig binds rpcPort/wsPort and preloads accountDirs", async () => {
  const [rpcPort, wsPort] = await freePorts(2);
  const address = Surfnet.newKeypair().publicKey;
  const accountDir = fs.mkdtempSync(path.join(os.tmpdir(), "surfpool-accounts-"));
  fs.writeFileSync(
    path.join(accountDir, "account.json"),
    JSON.stringify({
      pubkey: address,
      account: {
        lamports: 1_461_600,
        data: [Buffer.from([1, 2, 3]).toString("base64"), "base64"],
        owner: SPL_TOKEN_PROGRAM,
        executable: false,
        rentEpoch: 0,
        space: 3,
      },
    }),
  );

  const surfnet = Surfnet.startWithConfig({ rpcPort, wsPort, accountDirs: [accountDir] });
  try {
    assert.equal(surfnet.rpcUrl, `http://127.0.0.1:${rpcPort}`);
    assert.equal(surfnet.wsUrl, `ws://127.0.0.1:${wsPort}`);

    const accountInfo = await getAccountInfo(surfnet.rpcUrl, address);
    assert.equal(accountInfo.lamports, 1_461_600);
    assert.equal(accountInfo.owner, SPL_TOKEN_PROGRAM);
    assert.deepEqual(Array.from(Buffer.from(accountInfo.data[0], "base64")), [1, 2, 3]);
  } finally {
    surfnet.stop();
    fs.rmSync(accountDir, { recursive: true, force: true });
  }
});

test("startWithConfig rejects a busy or out-of-range port", async () => {
  const squatter = require("node:net").createServer();
  await new Promise((resolve, reject) => {
    squatter.once("error", reject);
    squatter.listen(0, "127.0.0.1", resolve);
  });
  try {
    assert.throws(
      () => Surfnet.startWithConfig({ rpcPort: squatter.address().port }),
      /already in use/,
    );
  } finally {
    await new Promise((resolve) => squatter.close(resolve));
  }

  assert.throws(() => Surfnet.startWithConfig({ wsPort: 70_000 }), /wsPort must be at most 65535/);
});

test("SOL account helpers can set and reset account state", async () => {
  const surfnet = Surfnet.start();
  const address = Surfnet.newKeypair().publicKey;
  const owner = Surfnet.newKeypair().publicKey;

  surfnet.fundSol(address, 42_000);
  assert.equal(await getBalance(surfnet.rpcUrl, address), 42_000);

  surfnet.setAccount(address, 77_777, Uint8Array.from([0xaa, 0xbb, 0xcc]), owner);
  const accountInfo = await getAccountInfo(surfnet.rpcUrl, address);
  assert.equal(accountInfo.owner, owner);
  assert.equal(accountInfo.lamports, 77_777);
  assert.deepEqual(
    Array.from(Buffer.from(accountInfo.data[0], "base64")),
    [0xaa, 0xbb, 0xcc],
  );

  surfnet.resetAccount(address, { includeOwnedAccounts: false });
  assert.equal(await getBalance(surfnet.rpcUrl, address), 0);
  assert.equal(await getOptionalAccountInfo(surfnet.rpcUrl, address), null);
});

test("token helpers cover ATA derivation, funding, and advanced token-account updates", async () => {
  const surfnet = Surfnet.start();
  const owner = Surfnet.newKeypair().publicKey;
  const delegate = Surfnet.newKeypair().publicKey;
  const closeAuthority = Surfnet.newKeypair().publicKey;

  surfnet.fundToken(owner, NATIVE_MINT, 55, SPL_TOKEN_PROGRAM);
  const ata = surfnet.getAta(owner, NATIVE_MINT, SPL_TOKEN_PROGRAM);
  assert.equal(await getTokenAmount(surfnet.rpcUrl, ata), "55");

  surfnet.setTokenAccount(
    owner,
    NATIVE_MINT,
    {
      amount: 321,
      delegate,
      delegatedAmount: 123,
      closeAuthority,
      state: "initialized",
    },
    SPL_TOKEN_PROGRAM,
  );

  const parsedAccount = await getParsedAccountInfo(surfnet.rpcUrl, ata);
  const info = parsedAccount.data.parsed.info;
  assert.equal(info.tokenAmount.amount, "321");
  assert.equal(info.delegate, delegate);
  assert.equal(info.delegatedAmount.amount, "123");
  assert.equal(info.closeAuthority, closeAuthority);
});

test("streamAccount registers streamed accounts via RPC introspection", async () => {
  const surfnet = Surfnet.start();
  const address = Surfnet.newKeypair().publicKey;

  surfnet.streamAccount(address, { includeOwnedAccounts: true });
  const streamedAccounts = await surfnetRpc(surfnet.rpcUrl, "surfnet_getStreamedAccounts");
  const accounts = streamedAccounts.value?.accounts ?? [];

  assert.ok(
    accounts.some(
      (account) =>
        account.pubkey === address && account.includeOwnedAccounts === true,
    ),
  );
});

test("deploy() accepts explicit bytes and deployProgram() discovers workspace artifacts", async () => {
  const surfnet = Surfnet.start();
  const explicitProgramId = Surfnet.newKeypair().publicKey;
  const tempDir = fs.mkdtempSync(path.join(os.tmpdir(), "surfpool-sdk-node-"));
  const idlPath = path.join(tempDir, "program.json");

  try {
    fs.writeFileSync(
      idlPath,
      JSON.stringify(sampleIdl(explicitProgramId)),
    );

    const deployedProgramId = surfnet.deploy({
      programId: explicitProgramId,
      soBytes: Uint8Array.from([1, 2, 3, 4, 5, 6]),
      idlPath,
    });

    assert.equal(deployedProgramId, explicitProgramId);
    const explicitAccount = await getAccountInfo(surfnet.rpcUrl, explicitProgramId);
    assert.equal(explicitAccount.executable, true);

    const workspace = path.join(tempDir, "workspace");
    const deployDir = path.join(workspace, "target", "deploy");
    const idlDir = path.join(workspace, "target", "idl");
    const artifactKeypair = Surfnet.newKeypair();
    const programName = "fixture_program";
    const previousCwd = process.cwd();

    fs.mkdirSync(deployDir, { recursive: true });
    fs.mkdirSync(idlDir, { recursive: true });
    fs.writeFileSync(
      path.join(deployDir, `${programName}.so`),
      Buffer.from([9, 8, 7, 6]),
    );
    fs.writeFileSync(
      path.join(deployDir, `${programName}-keypair.json`),
      JSON.stringify(Array.from(artifactKeypair.secretKey)),
    );
    fs.writeFileSync(
      path.join(idlDir, `${programName}.json`),
      JSON.stringify(sampleIdl(artifactKeypair.publicKey)),
    );

    process.chdir(workspace);
    try {
      const discoveredProgramId = surfnet.deployProgram(programName);
      assert.equal(discoveredProgramId, artifactKeypair.publicKey);
    } finally {
      process.chdir(previousCwd);
    }

    const discoveredAccount = await getAccountInfo(
      surfnet.rpcUrl,
      artifactKeypair.publicKey,
    );
    assert.equal(discoveredAccount.executable, true);
  } finally {
    fs.rmSync(tempDir, { recursive: true, force: true });
  }
});

test("stop() shuts down the runtime and frees the port", async () => {
  const surfnet = Surfnet.start();
  const rpcUrl = surfnet.rpcUrl;
  const port = Number(new URL(rpcUrl).port);

  await surfnetRpc(rpcUrl, "getVersion");

  surfnet.stop();
  surfnet.stop(); // idempotent

  await assert.rejects(
    surfnetRpc(rpcUrl, "getVersion"),
    "expected RPC to fail after stop()",
  );

  const probe = require("node:net").createServer();
  await new Promise((resolve, reject) => {
    probe.once("error", reject);
    probe.listen(port, "127.0.0.1", resolve);
  });
  await new Promise((resolve) => probe.close(resolve));
});

function sampleIdl(programId) {
  return {
    address: programId,
    metadata: {
      name: "test_program",
      version: "0.1.0",
      spec: "0.1.0",
      description: "Created with Anchor",
    },
    instructions: [],
    accounts: [],
    types: [],
    events: [],
    errors: [],
    constants: [],
  };
}

async function getBalance(rpcUrl, address) {
  const result = await surfnetRpc(rpcUrl, "getBalance", [
    address,
    { commitment: "processed" },
  ]);
  return result.value;
}

async function getTokenAmount(rpcUrl, address) {
  const result = await surfnetRpc(rpcUrl, "getTokenAccountBalance", [
    address,
    { commitment: "processed" },
  ]);
  return result.value.amount;
}

// Holds every listener until all ports are read, so the ports are distinct.
async function freePorts(count) {
  const servers = await Promise.all(
    Array.from({ length: count }, async () => {
      const server = require("node:net").createServer();
      await new Promise((resolve, reject) => {
        server.once("error", reject);
        server.listen(0, "127.0.0.1", resolve);
      });
      return server;
    }),
  );
  const ports = servers.map((server) => server.address().port);
  await Promise.all(servers.map((server) => new Promise((resolve) => server.close(resolve))));
  return ports;
}

async function getOptionalAccountInfo(rpcUrl, address) {
  const result = await surfnetRpc(rpcUrl, "getAccountInfo", [
    address,
    { encoding: "base64", commitment: "processed" },
  ]);
  return result.value;
}

async function getAccountInfo(rpcUrl, address) {
  const value = await getOptionalAccountInfo(rpcUrl, address);
  assert.notEqual(value, null, `expected account ${address} to exist`);
  return value;
}

async function getParsedAccountInfo(rpcUrl, address) {
  const result = await surfnetRpc(rpcUrl, "getAccountInfo", [
    address,
    { encoding: "jsonParsed", commitment: "processed" },
  ]);
  assert.notEqual(result.value, null, `expected parsed account ${address} to exist`);
  return result.value;
}

async function surfnetRpc(rpcUrl, method, params = []) {
  const response = await fetch(rpcUrl, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: `${method}-${Date.now()}`,
      method,
      params,
    }),
  });

  const payload = await response.json();
  if (payload.error) {
    throw new Error(`${method}: ${payload.error.message}`);
  }
  return payload.result;
}

test("vm estimates a transaction past RPC, moves the clock and exports a snapshot", async () => {
  const surfnet = Surfnet.start();
  try {
    // A legacy transfer from the funded payer, signed with zeros: the VM
    // checks neither signatures nor blockhashes.
    const payer = Uint8Array.from(surfnet.payerSecretKey).slice(32);
    const recipient = new Uint8Array(32).fill(7);
    const systemProgram = new Uint8Array(32);
    const data = new Uint8Array(12);
    const view = new DataView(data.buffer);
    view.setUint32(0, 2, true); // Transfer
    view.setBigUint64(4, 1_000_000n, true);
    const message = Uint8Array.from([
      1, 0, 1, // header: one signer, no read-only signed, one read-only unsigned
      3, ...payer, ...recipient, ...systemProgram,
      ...new Uint8Array(32), // recent blockhash
      1, 2, 2, 0, 1, data.length, ...data,
    ]);
    const transaction = Uint8Array.from([1, ...new Uint8Array(64), ...message]);

    assert.equal(surfnet.vm.fetchTransactionAccounts(transaction), 3);
    const estimate = surfnet.vm.estimateTransactionCu(transaction);
    assert.equal(estimate.error ?? null, null, String(estimate.error));
    assert.ok(estimate.unitsConsumed > 0);
    assert.ok(estimate.logs.length > 0);
    assert.deepEqual(
      surfnet.vm.estimateTransactionCu(transaction),
      estimate,
      "an estimate changes nothing",
    );
    assert.throws(() => surfnet.vm.estimateTransactionCu(new Uint8Array(4097)));

    const start = surfnet.vm.clock();
    const moved = surfnet.vm.setClock(start.slot + 100, 1_900_000_000);
    assert.equal(moved.slot, start.slot + 100);
    assert.equal(surfnet.vm.clock().unixTimestamp, 1_900_000_000);

    assert.ok(surfnet.payer in surfnet.vm.exportSnapshot());
  } finally {
    surfnet.stop();
  }
});
