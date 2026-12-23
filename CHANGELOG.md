# Changelog

## [1.12.0](https://github.com/solana-foundation/surfpool/compare/v1.11.0...v1.12.0) (2026-12-23)


### Features

* **cli:** support updating to edge releases ([#1039](https://github.com/solana-foundation/surfpool/issues/1039)) ([fcc4341](https://github.com/solana-foundation/surfpool/commit/fcc43414f8c8f4adda7448b53d9c418c005d3427))
* **core:** name the program error when a transaction fails ([#950](https://github.com/solana-foundation/surfpool/issues/950)) ([5064a40](https://github.com/solana-foundation/surfpool/commit/5064a403991ae1b4ab70ba9755c711c60e15262d))
* **scenarios:** add Phoenix spot collateral templates and refresh its IDL ([#1035](https://github.com/solana-foundation/surfpool/issues/1035)) ([6e7179f](https://github.com/solana-foundation/surfpool/commit/6e7179ff92f96283032c4cebb6115f7c2c253450))


### Bug Fixes

* **cli:** clarify Studio flags in start help ([#994](https://github.com/solana-foundation/surfpool/issues/994)) ([e388e78](https://github.com/solana-foundation/surfpool/commit/e388e784ac058758dd4d734c2a298d8d1aad06bc))
* **core:** honor getSlotLeaders limit ([#956](https://github.com/solana-foundation/surfpool/issues/956)) ([a812ec9](https://github.com/solana-foundation/surfpool/commit/a812ec97bc6265afa9dfde1d4069a210f78c67f1))
* **core:** return processed statuses from getSignatureStatuses ([#961](https://github.com/solana-foundation/surfpool/issues/961)) ([f7e1537](https://github.com/solana-foundation/surfpool/commit/f7e15372746640541dae078feb9ebfd1a7fabec3))
* **mcp:** only name registered methods in the call_surfnet_rpc description ([#978](https://github.com/solana-foundation/surfpool/issues/978)) ([ab0d737](https://github.com/solana-foundation/surfpool/commit/ab0d7375b9de094ddc7a21f8b5f1efe56cc9010e))
* **rpc:** include V1 priority fees in getRecentPrioritizationFees ([#1052](https://github.com/solana-foundation/surfpool/issues/1052)) ([13aab6a](https://github.com/solana-foundation/surfpool/commit/13aab6a4db9c70b513d8bfeb3539ce6d96f090a9))
* **rpc:** read confirmed and finalized accounts at the slot they report ([#908](https://github.com/solana-foundation/surfpool/issues/908)) ([81dc0ad](https://github.com/solana-foundation/surfpool/commit/81dc0ad0eaf652f21dfc2f315129d536e6a37001))
* **rpc:** report the stake minimum delegation as Agave does ([#993](https://github.com/solana-foundation/surfpool/issues/993)) ([2a98876](https://github.com/solana-foundation/surfpool/commit/2a98876a0af342cdca353909c5e348938f946714))
* **rpc:** return null accounts from a failed simulateTransaction, like Agave ([#1019](https://github.com/solana-foundation/surfpool/issues/1019)) ([b04a31a](https://github.com/solana-foundation/surfpool/commit/b04a31af2a4d5111fce1a21ecd650af53efb6b09))
* **rpc:** return the requested accounts a simulated transaction does not write, as Agave does ([#963](https://github.com/solana-foundation/surfpool/issues/963)) ([f8f53ff](https://github.com/solana-foundation/surfpool/commit/f8f53ff73bd14543d70e699935a3a423a4c1280b))
* **scenarios:** bundle the latest Pump IDL from pump-public-docs ([#1036](https://github.com/solana-foundation/surfpool/issues/1036)) ([1db1d50](https://github.com/solana-foundation/surfpool/commit/1db1d50e52c9262b53b38223fb2bb5a3c7190020))
* **scenarios:** bundle the published Jupiter v6 and Kamino Lend IDLs ([#1034](https://github.com/solana-foundation/surfpool/issues/1034)) ([dd3de94](https://github.com/solana-foundation/surfpool/commit/dd3de94250c26b5333b30c0ea616a5dc31a6dece))
* **scenarios:** support HumidiFi schema-9 ([#1040](https://github.com/solana-foundation/surfpool/issues/1040)) ([4e4773c](https://github.com/solana-foundation/surfpool/commit/4e4773c15cf16d842960719c80bc35855718e620))

## [1.11.0](https://github.com/solana-foundation/surfpool/compare/v1.10.0...v1.11.0) (2026-12-16)


### Features

* **rpc:** serve RPC only at a secret path ([#934](https://github.com/solana-foundation/surfpool/issues/934)) ([35e0cc1](https://github.com/solana-foundation/surfpool/commit/35e0cc1337ebd1a36da245a9b0bf93401ec5bd7f))
* **scenarios:** add PancakeSwap CLMM support - state templates by pool address ([#995](https://github.com/solana-foundation/surfpool/issues/995)) ([48b0049](https://github.com/solana-foundation/surfpool/commit/48b0049650de89c086e9e28eeccf791533b88e6d))
* **scenarios:** add the Pyth Core Compatible receiver price feed template ([#996](https://github.com/solana-foundation/surfpool/issues/996)) ([ed9c23f](https://github.com/solana-foundation/surfpool/commit/ed9c23f5f6636b8260c85a9be965b292667e088d))
* **scenarios:** let a scenario react with Lua scripts ([#1022](https://github.com/solana-foundation/surfpool/issues/1022)) ([91a616f](https://github.com/solana-foundation/surfpool/commit/91a616f51195b14f8ab1daf8f791a26332abf721))
* **sdk:** reach a surfnet's SVM directly, past RPC ([#1023](https://github.com/solana-foundation/surfpool/issues/1023)) ([333e7d2](https://github.com/solana-foundation/surfpool/commit/333e7d29fc2df7dd71b5c101bc5bb080cfc7ae91))


### Bug Fixes

* **core:** align recent prioritization fees with Agave ([#1017](https://github.com/solana-foundation/surfpool/issues/1017)) ([9266b8f](https://github.com/solana-foundation/surfpool/commit/9266b8f650ebd67903694babd78f04e3241f52ad))
* **rpc:** aggregate recent prioritization fees per slot ([#944](https://github.com/solana-foundation/surfpool/issues/944)) ([0e9da6f](https://github.com/solana-foundation/surfpool/commit/0e9da6fde1d02a93727e947c5f7ec3c7a6ea62c0))
* **scenarios:** bundle the published Chainlink IDL and write the round by offset ([#1004](https://github.com/solana-foundation/surfpool/issues/1004)) ([39bc588](https://github.com/solana-foundation/surfpool/commit/39bc588327e33e31cc7c1a630997c4a657a2634e))
* **scenarios:** bundle the published Jupiter v6 IDL ([#1005](https://github.com/solana-foundation/surfpool/issues/1005)) ([4dab9d3](https://github.com/solana-foundation/surfpool/commit/4dab9d325ee6bb4404fbf69c1f0043087b4cfde3))
* **scenarios:** write SPL Token fields by offset ([#1003](https://github.com/solana-foundation/surfpool/issues/1003)) ([4bdf789](https://github.com/solana-foundation/surfpool/commit/4bdf7897e3c3ff10e070dee802b906dc903f66af))


### Performance Improvements

* **cli:** reduce Surfpool startup time to the first TUI frame ([#936](https://github.com/solana-foundation/surfpool/issues/936)) ([fad3275](https://github.com/solana-foundation/surfpool/commit/fad3275c4d8fb5543a2e8147180aee58def6b734))
* **core:** drop a surfnet's snapshot once its accounts are loaded ([#1027](https://github.com/solana-foundation/surfpool/issues/1027)) ([f33355d](https://github.com/solana-foundation/surfpool/commit/f33355d3259101a65b56c9d9af2c824555a747a2))

## [1.10.0](https://github.com/solana-foundation/surfpool/compare/v1.9.0...v1.10.0) (2026-12-09)


### Features

* **core:** surfnet_setMint cheatcode with confidential-transfer config ([#827](https://github.com/solana-foundation/surfpool/issues/827)) ([22ed7dd](https://github.com/solana-foundation/surfpool/commit/22ed7ddaeda0654954b9dd9be8ad31be788d4c7b))
* **scenarios:** let an override turn keep-alive off with an empty keepAlive ([#989](https://github.com/solana-foundation/surfpool/issues/989)) ([6dfbb13](https://github.com/solana-foundation/surfpool/commit/6dfbb1337f950ba58c4ef0ca04b63733ffec892c))
* **scenarios:** rework Raydium AMM v4 and CLMM and add CPMM support - state templates by pool address ([#985](https://github.com/solana-foundation/surfpool/issues/985)) ([bee0a9c](https://github.com/solana-foundation/surfpool/commit/bee0a9cfc1c9d4cee2ce34a7881e8c898c8b32f0))


### Bug Fixes

* **cli/core/sdk/types:** bound snapshot downloads and allow locking snapshotSubscribe ([#1006](https://github.com/solana-foundation/surfpool/issues/1006)) ([afa7835](https://github.com/solana-foundation/surfpool/commit/afa78355f80283aa3b655ddb15e0a588ea2efe5c))
* **cli:** describe `surfpool run --ip` as the web UI IP address ([#979](https://github.com/solana-foundation/surfpool/issues/979)) ([f78c85e](https://github.com/solana-foundation/surfpool/commit/f78c85e36d2651d3b5cb781808e345e3c6eb734a))
* **core:** acknowledge a clock pause without waiting out the slot ([#942](https://github.com/solana-foundation/surfpool/issues/942)) ([d6c5f55](https://github.com/solana-foundation/surfpool/commit/d6c5f55b88c200cf4bf2351c3f9c8fba848d2eab))
* **core:** align simulation metadata with Agave behavior ([#991](https://github.com/solana-foundation/surfpool/issues/991)) ([9c37db0](https://github.com/solana-foundation/surfpool/commit/9c37db02e9e254a8830310e0203144acb9104ea0))
* **core:** reject oversized input lists on four RPC methods as Agave does ([#941](https://github.com/solana-foundation/surfpool/issues/941)) ([b66b88b](https://github.com/solana-foundation/surfpool/commit/b66b88bb60de589b3c14a0d78adebfd7bf345a6e))
* **core:** return -32015 from getTransaction when the datasource reports an unsupported transaction version ([#930](https://github.com/solana-foundation/surfpool/issues/930)) ([2fca126](https://github.com/solana-foundation/surfpool/commit/2fca12638b5c25222a74ff290b845d87c90ab32b))
* **mcp:** stop Surfnet port scan on overflow ([#920](https://github.com/solana-foundation/surfpool/issues/920)) ([7a7c445](https://github.com/solana-foundation/surfpool/commit/7a7c445c4e8b4bcfbeb5e8f56b5a5b84139085f2))
* **rpc:** return available transaction simulation metadata ([#869](https://github.com/solana-foundation/surfpool/issues/869)) ([57005de](https://github.com/solana-foundation/surfpool/commit/57005de067b478fc26ffafcffdab7886787afe3b))

## [1.9.0](https://github.com/solana-foundation/surfpool/compare/v1.8.0...v1.9.0) (2026-12-02)


### Features

* **scenarios:** add Chainlink support - data feed template ([#943](https://github.com/solana-foundation/surfpool/issues/943)) ([49c5f21](https://github.com/solana-foundation/surfpool/commit/49c5f21166691310a724513b214895cae467ba1b))
* **scenarios:** add OpenBook v2 support - state templates & presets ([#970](https://github.com/solana-foundation/surfpool/issues/970)) ([39a7202](https://github.com/solana-foundation/surfpool/commit/39a720213be32bfaaf033d53de8215d8599bd106))
* **scenarios:** rework Meteora DLMM and add DAMM v2 support - state templates by pool address ([#983](https://github.com/solana-foundation/surfpool/issues/983)) ([0cc067d](https://github.com/solana-foundation/surfpool/commit/0cc067d8d51181d92799c91af3f4e220e20c822d))
* **scenarios:** rework Orca Whirlpool support - state templates by pool address ([#982](https://github.com/solana-foundation/surfpool/issues/982)) ([2dac6b5](https://github.com/solana-foundation/surfpool/commit/2dac6b535ddbe5bf22427b23ad7be3418ec9e968))


### Bug Fixes

* **rpc:** handle the getBlocks slot range as Agave does ([#981](https://github.com/solana-foundation/surfpool/issues/981)) ([cacd1a7](https://github.com/solana-foundation/surfpool/commit/cacd1a76729803a5307bd889dcb316753976a4e9))
* **rpc:** validate the getBlockProduction slot range as Agave does ([#980](https://github.com/solana-foundation/surfpool/issues/980)) ([9893afc](https://github.com/solana-foundation/surfpool/commit/9893afcae1ad71b2a2b5ee8065f32f5ef6a13921))

## [1.8.0](https://github.com/solana-foundation/surfpool/compare/v1.7.0...v1.8.0) (2026-11-25)


### Features

* add opt-in strict snapshot loading ([#905](https://github.com/solana-foundation/surfpool/issues/905)) ([d9fd2a5](https://github.com/solana-foundation/surfpool/commit/d9fd2a58a024317c89b886ce1e7860fd44bfefba))
* **core/scenarios:** introduce keep alive feature ([#906](https://github.com/solana-foundation/surfpool/issues/906)) ([2a01556](https://github.com/solana-foundation/surfpool/commit/2a01556113ef241a5eaae06b4d8f6bb4e4d92904))
* make surfpool harbor friendly ([#902](https://github.com/solana-foundation/surfpool/issues/902)) ([d445838](https://github.com/solana-foundation/surfpool/commit/d4458382f900a075182bc58d5b20bfd3a4dc0843))
* **scenarios:** add BisonFi support - state templates & presets ([#948](https://github.com/solana-foundation/surfpool/issues/948)) ([0334564](https://github.com/solana-foundation/surfpool/commit/0334564083f33802fd39eafee33302e5c81eb239))
* **scenarios:** add GoonFi support - state templates & presets ([#965](https://github.com/solana-foundation/surfpool/issues/965)) ([3090142](https://github.com/solana-foundation/surfpool/commit/309014210db043b30b31f859b468ae4ef3fd60d8))
* **scenarios:** add HumidiFi support - state templates & presets ([#954](https://github.com/solana-foundation/surfpool/issues/954)) ([8dcc1b3](https://github.com/solana-foundation/surfpool/commit/8dcc1b3d06a6c01417bb19226e013aa231ddd0bd))
* **scenarios:** add SolFi support - state templates & presets ([#949](https://github.com/solana-foundation/surfpool/issues/949)) ([28d3671](https://github.com/solana-foundation/surfpool/commit/28d36714555846dcc614d52afc69fcabe8380fc4))
* **scenarios:** prepare Phoenix Eternal state through Phoenix's own instructions ([#862](https://github.com/solana-foundation/surfpool/issues/862)) ([ec27259](https://github.com/solana-foundation/surfpool/commit/ec2725961396db44b94e36babe5f4a11e317e5cf))
* stream the Geyser slot lifecycle and implement blockSubscribe ([#890](https://github.com/solana-foundation/surfpool/issues/890)) ([02c4d74](https://github.com/solana-foundation/surfpool/commit/02c4d74425d04c0fb9fae5a913232665427af791))


### Bug Fixes

* **cli:** handle startup cancellation and bound snapshot event draining ([#878](https://github.com/solana-foundation/surfpool/issues/878)) ([253f314](https://github.com/solana-foundation/surfpool/commit/253f3143344af8d71c1ccc3d87fd481b1e1b6003))
* **core:** back Token-2022 wrapped SOL with lamports in setTokenAccount ([#931](https://github.com/solana-foundation/surfpool/issues/931)) ([a4ccf4b](https://github.com/solana-foundation/surfpool/commit/a4ccf4bba1661444ae53053329e9050bcbdc2a4e))
* **core:** clarify errors for managed sysvar updates ([#899](https://github.com/solana-foundation/surfpool/issues/899)) ([6acd394](https://github.com/solana-foundation/surfpool/commit/6acd394afea27e744643015b1bf247e9fe4b6a01))
* **core:** reject time travel arithmetic overflow ([#918](https://github.com/solana-foundation/surfpool/issues/918)) ([7832d6e](https://github.com/solana-foundation/surfpool/commit/7832d6e42de8e78a74a8ff6ef02400e3ee1e43a8))
* **core:** report the absolute slot in confirmed signature notifications ([#898](https://github.com/solana-foundation/surfpool/issues/898)) ([0c1827b](https://github.com/solana-foundation/surfpool/commit/0c1827b90f8db107e4bc37fa78b0b15d19aef58b))
* **core:** support Yellowstone gRPC v16 through the Agave 4.3 Geyser methods ([#910](https://github.com/solana-foundation/surfpool/issues/910)) ([7e020f7](https://github.com/solana-foundation/surfpool/commit/7e020f78f8ed95a69ad279a3ee200b28e6f3c2cd))
* **core:** unload plugins before dropping their libraries ([#932](https://github.com/solana-foundation/surfpool/issues/932)) ([89887c5](https://github.com/solana-foundation/surfpool/commit/89887c5e4f9bd97aeb83a6261fae6fe9682b1317))
* **deps:** resolve Dependabot alerts ([#926](https://github.com/solana-foundation/surfpool/issues/926)) ([b878d33](https://github.com/solana-foundation/surfpool/commit/b878d33ec491bbb04ae0646f1c1599655510dff2))
* **mcp:** reject overflowing token balance amounts ([#919](https://github.com/solana-foundation/surfpool/issues/919)) ([e9fb8ff](https://github.com/solana-foundation/surfpool/commit/e9fb8ff46d4aa2b98bf599abfba56aae490fd17c))
* **rpc:** answer resends, getSignaturesForAddress, getBlockCommitment and token balances as Agave does ([#888](https://github.com/solana-foundation/surfpool/issues/888)) ([81b4e92](https://github.com/solana-foundation/surfpool/commit/81b4e92b7d17bb0ec406c6e1a31692c8b0b02b5d))
* **rpc:** sanitize transactions before reading them, as Agave does ([#911](https://github.com/solana-foundation/surfpool/issues/911)) ([a2b83fb](https://github.com/solana-foundation/surfpool/commit/a2b83fb4154cd65c4c30414ea1a47faae86172a3))
* **scenarios:** apply overrides only when the surfnet produces their slot ([#925](https://github.com/solana-foundation/surfpool/issues/925)) ([f103d91](https://github.com/solana-foundation/surfpool/commit/f103d91cc587bb1aff63de511e626f7841b54243))
* **scenarios:** follow Phoenix's deployed program - funding fields, error code and published IDL ([#968](https://github.com/solana-foundation/surfpool/issues/968)) ([9980395](https://github.com/solana-foundation/surfpool/commit/998039594f1b79be1344eba360cf387e651d3dad))
* **scenarios:** follow Pump's deployed programs - IDLs from pump-public-docs and the mayhem fee recipient ([#969](https://github.com/solana-foundation/surfpool/issues/969)) ([c148475](https://github.com/solana-foundation/surfpool/commit/c14847558f3ee6f8205d78e1a9409a7f0935e4bc))
* **scenarios:** refresh the Kamino IDLs to the deployed programs ([#967](https://github.com/solana-foundation/surfpool/issues/967)) ([fbc49a1](https://github.com/solana-foundation/surfpool/commit/fbc49a15cf284a154067c733d0611875cc89ba01))
* serve TPU QUIC so `solana program deploy` works with Agave 4.5 ([#971](https://github.com/solana-foundation/surfpool/issues/971)) ([f864286](https://github.com/solana-foundation/surfpool/commit/f864286cc80378dd64b32f4e4b6b7b96de625b9c))


### Performance Improvements

* **core:** near-free instruction profiling, cheaper sendTransaction, instant WebSocket notifications, smaller idle heap ([#907](https://github.com/solana-foundation/surfpool/issues/907)) ([d552d45](https://github.com/solana-foundation/surfpool/commit/d552d450707fdc38df5a737b2bbbbec2b397b771))
