# fluid-collector

Collecteur Rust pour le dashboard Fluid. Il prend un snapshot **hybride** (voir `../docs/fluid-protocole-et-donnees.md`, § 4) :

- **API Fluid** : prix USD, logos, fTokens, vaults, DEX (APR de trading) ;
- **LiquidityResolver on-chain** : supply, borrow, taux, utilisation et revenu de chaque token de la Liquidity Layer, plus le comptage complet des entités (fTokens, vaults, DEX). Tous les appels sont faits au même bloc.

## Lancer

```powershell
cargo run --release
```

Options : `--chain <chainId>` (1 par défaut ; aussi 42161, 8453, 137, 56, 9745), `--rpc <url>` (ou la variable `RPC_URL`), `--out <dossier>` (`../data` par défaut).

Sortie : `data/<chainId>/latest.json` et `data/<chainId>/snapshot-<timestamp>.json`. Ces snapshots successifs constituent l'historique, que l'API ne fournit pas.

La TVL (`totals.supply_usd`) est la somme des supply de la Liquidity Layer convertie en USD. Elle ne compte pas deux fois les fonds des fTokens, vaults et DEX.

## Toolchain (Windows)

- Rust `stable-x86_64-pc-windows-gnu`, installé avec rustup.
- WinLibs mingw-w64 (MSVCRT), installé via winget, qui fournit `gcc`, `as` et `dlltool`. La toolchain GNU de rustup n'a pas d'assembleur, donc sans WinLibs la compilation échoue sur `windows-sys`.
- Pas de dépendance à OpenSSL ni à ring : TLS passe par SChannel (`native-tls`).

## Pièges connus

- **ABI** : les `struct` de `src/onchain.rs` doivent suivre l'ABI vérifiée du contrat déployé (Sourcify : `https://sourcify.dev/server/v2/contract/<chainId>/<adresse>?fields=abi`), pas la branche principale de `fluid-contracts-public`. Sinon le décodage échoue avec « buffer overrun ».
- Certains tokens listés n'ont pas de prix dans l'API (ex. wstUSR, environ 21 M d'unités au 15/12/2026). Ils sont exclus des totaux USD et comptés dans `totals.markets_without_price`.
- Le RPC public par défaut (publicnode) suffit pour des tests. Pour des snapshots réguliers, utiliser un RPC dédié.

## Liquidations (English)

```powershell
cargo run --release -- liquidations
```

Writes `data/<chainId>/liquidations.json`, read by `dashboard/liquidations.html` (Ethereum only for now):

- **Events**: `LogLiquidate` on every vault (all 182, including those the API hides), via `eth_getLogs` in 10,000-block chunks. publicnode refuses archive log queries and Blockscout rate-limits hard, so the log RPC defaults to `https://rpc.mevblocker.io` (override with `--logs-rpc`). Calls are capped at 3 in parallel with a 12 s timeout: some calls hang until a 504. The first run takes about 7 minutes; later runs only scan new blocks, using the previous file as a cache.
- **USD at event time**: DefiLlama `batchHistorical`, at each event's timestamp.
- **Smart vaults** (DEX shares): valued with the current token composition of a share. `DexResolver` returns reserves in **native token decimals**, unlike the API (12 decimals).
- **Positions**: `VaultPositionsResolver.getAllVaultNftIdsPaged` + `getVaultPositionsForNftIds` (chunks of 250). `getAllVaultPositions` runs out of gas on large vaults. LTV = borrow ÷ (supply × `oraclePriceLiquidate` / 1e27), in raw units.

- **Absorbs**: `LogAbsorb(colAbsorbedRaw, debtAbsorbedRaw)` is scanned with `LogLiquidate`. Raw amounts are converted with the **current** vault exchange prices. A file written before absorbs existed has no `absorbs_scanned_to_block`: the next run back-scans `LogAbsorb` alone over the blocks already covered.
- **Risk parameters and oracle** (per vault): withdrawal gap, borrow fee, `oraclePriceOperate` / `oraclePriceLiquidate` (debt units per collateral unit), `absorbedSupply` / `absorbedBorrow`, top tick and branches from `VaultResolver`. The oracle description comes from the Fluid API (`oracleDescription`), or from the oracle's `infoName()` for vaults the API hides; the page classifies it (contract rate, fixed peg, UniV3 TWAP, Chainlink).
- **Ticks and branches**: `VaultTicksBranchesResolver` (`0x8F31…Dc62`, ABI from Sourcify) `getTicksDebt` (200 ticks per call, from the top tick down) and `getVaultsBranchesDebt`, one vault per call, 3 in parallel with retries: publicnode answers 429 above that.
- **LT → liquidation delay** (`events[].delay`): archive calls on the log RPC (mevblocker serves them; publicnode refuses). For each liquidation block: the vault top tick from storage slot 0 (bit 2 = sign, bits 3–21 = abs value, same on T1–T4) just before and after the block, and the oracle liquidation price (`getExchangeRateLiquidate()`, or `getExchangeRate()` on old oracles). A tick t is liquidatable when 1.0015^t > price × c, with c = LT × colExPrice / debtExPrice. When the liquidation moved the top tick, the tick after it gives c; otherwise c comes from the nearest liquidation of the same vault (within 200,000 blocks) or, for recent blocks, from today's exchange prices (c is stable to 0.1 % between neighbouring liquidations). Then an exponential search and bisection back in the oracle price find the first liquidatable block, up to 2^16 blocks (~9 days). Statuses: `ok`, `same_block`, `beyond`, `unknown`. It costs ~4 s per vault-block, so each run measures at most `--delay-budget` (default 1500) vault-blocks, largest debt first, and keeps the results: 1,500 cover ~94 % of the debt repaid.
- **No NaN in the file**: serde writes NaN as `null`, which then fails to load and silently drops the cache (full 7-minute rescan). USD values without a price are written as 0.

View the dashboard: serve the project root over HTTP (`python -m http.server 8765` from `Fluid/`), then open `http://localhost:8765/dashboard/liquidations.html`.

## Financials (English)

```powershell
cargo run --release -- financials
```

Writes `data/<chainId>/financials.json`, read by `dashboard/financials.html` (Ethereum only for now). Inspired by aave.tokenlogic.xyz/financials.

- **Where the money moves** (event semantics checked in the deployed sources on Sourcify):
  - Liquidity Layer revenue (borrow interest × `fee`, plus the DEX revenue cut, which stays in the Liquidity balance) accrues in the Liquidity contract and is sent to the Reserve by `collectRevenue`: `LogCollectRevenue(token, amount)` on `0x52Aa…e497`.
  - Vault rate magnifiers make the vault's own supply/borrow drift from its Liquidity (or DEX) position. The Reserve (`ReserveContractProxy 0x2647…ce92`) settles the gap: `LogRebalanceVault(protocol, colAmount, debtAmount)`. colAmount < 0 and debtAmount > 0 are protocol margin; colAmount > 0 and debtAmount < 0 are rewards paid. Smart vaults (T2–T4) count in DEX shares.
  - fToken rewards: `LogRebalanceFToken(protocol, assets)` on the Reserve.
  - Reserve outflows: `LogWithdrawFunds(token, amount, receiver, reason)`. Receivers are labelled from the Reserve's `TREASURY_ADDRESS()` (`0x2884…4d09`) and `BUYBACK_CONTRACT_ADDRESS()` (`0x9Afb…12F1`, implementation `FluidBuyback`).
  - Buybacks: `LogBuyback` / `LogTokenSwap` / `LogCollect*ToTreasury` on the buyback contract.
  - Merkle incentives: `Transfer` events out of the distributors listed by `https://merkle.api.fluid.instadapp.io/programs` (claims), aggregated per program and UTC day. Programs paying partner tokens (GHO, wstUSR…) may be funded by the partner.
- **Run-rates** at the current block: Liquidity `borrowRawInterest × borrowExchangePrice × borrowRate × fee`; vault margin per side = vault amount × (Liquidity rate − vault rate) for supply, (vault rate − Liquidity rate) for borrow (`VaultResolver.getVaultsEntireData`); fToken rewards = total assets × API `rewardsRate`. Pending vault gap = Liquidity position − vault total (supply), vault total − Liquidity position (borrow).
- **Holdings**: `balanceOf` of every known token (Liquidity tokens, vault tokens, fTokens via `convertToAssets`, FLUID, reward tokens) for the Reserve, the treasury and the buyback contract.
- **Prices**: DefiLlama at noon UTC of the event day (current price for events less than 2 days old). The scan is incremental like `liquidations`: the previous file is the cache.
- **Checkpoints**: the first run makes ~760 log queries for the protocol events (mevblocker caps `eth_getLogs` at 10,000 blocks) plus the Merkle claims. Progress is saved to `data/<chainId>/financials.partial.json` every 500,000 blocks; an interrupted run resumes from it, and the file is deleted once `financials.json` is written.
- mevblocker answers HTTP 429 (Cloudflare "error code: 1015") when another collector runs at the same time: the log scanner then waits up to ~10 minutes per chunk instead of failing.

## Lending (English)

```powershell
cargo run --release -- lending
```

Writes `data/<chainId>/lending.json` (current state) and `data/<chainId>/lending-history.json` (daily history), read by `dashboard/lending.html` (Ethereum only for now). Inspired by aave.tokenlogic.xyz/aave.

- **fTokens**: `LendingResolver.getFTokensEntireData()` (ABI from Sourcify in `abi/LendingResolver.json`), so all 7 fTokens, including fsUSDS, which the API hides. `rebalanceDifference` < 0 means rewards accrued but not yet funded by the Reserve. `liquidityUserSupplyData` gives the withdrawal limit: `withdrawable` = min(`withdrawableUntilLimit`, the market's free liquidity).
- **Rewards**: `getFTokenRewardsRateModelConfig` for Fluid-funded rewards (`maxRate` is in 1e12 precision, not 1e2). Merkl campaigns come from `rewards[]` in the API's `/v2/lending/{chainId}/tokens` (`rate` in 1e2, `endTime` in milliseconds).
- **Markets**: `LiquidityResolver.getAllOverallTokensData()` for the token behind each fToken (fWETH's asset is WETH, but its Liquidity market is native ETH `0xEeee…EEeE`). The rate curve comes from `rateData` (V1: one kink; V2: two kinks).
- **History**: one Multicall3 `aggregate3` archive call per sample block (every 7,200 blocks from block 19,180,800), with `totalAssets()` and `totalSupply()` of each fToken plus `getCurrentBlockTimestamp()`. fTokens not yet deployed return empty data and are skipped. Archive calls go through the log RPC (mevblocker by default). The first run takes ~1,060 calls (about 25 minutes). The file is saved every 100 samples, and later runs only fetch the missing blocks. USD prices: DefiLlama `batchHistorical` at each sample time.
- **Liquidity markets in the history** (`m` of each point): raw and interest-free supply / borrow plus the supply and borrow exchange prices, read from Liquidity storage (`readFromStorage`, slots 5 and 7) at every sample. Since 18/12/2026 this covers **every** Liquidity market (44 tokens), not only the 8 behind fTokens: `dashboard/vaults.html` uses it to draw the collateral and debt APR history of each vault (growth of the exchange prices × the vault's magnifier). `m_tokens` in the file lists the markets already backfilled. When a market is added, the next run reads only that market at every sample (about 30 minutes for the 1,039 samples).
- **Derived on the page**: realized APY = annualised share price growth (it includes Fluid rewards but not Merkl). Net flow = Δshares × share price × USD price, so interest does not count as an inflow.

## DEX (English)

```powershell
cargo run --release -- dex
```

Writes `data/<chainId>/dex.json` (current state) and `data/<chainId>/dex-history.json` (daily swap volume), read by `dashboard/dex.html` (Ethereum only for now).

- **Pools**: `DexResolver.getAllDexEntireDatas()` at one block, every DEX including those the API hides (51 on-chain vs 32 in the API in December 2026). Units checked against the API on 16/12/2026:
  - `fee`, `upperRange`, `lowerRange`, `upperShiftThreshold`, `lowerShiftThreshold` and `shiftPercentage` are in 1e4 precision (100 = 0.01 %, 1e6 = 100 %);
  - `revenueCut` is a plain percentage (25 = 25 %);
  - `utilizationLimitToken0/1` is in 1e3 precision (950 = 95 %);
  - prices (`pex.*`, `minCenterPrice`, `maxCenterPrice`) are in 1e27 and already decimal-adjusted (token1 per token0 in token units);
  - real and imaginary reserves, debts and Liquidity limits are in native token decimals; shares have 18 decimals.
- **Vaults on each DEX**: smart collateral / smart debt sides of `VaultResolver.getVaultsEntireData()`; `totalSupplyVault` / `totalBorrowVault` count DEX shares.
- **Volume**: `Swap(bool swap0to1, uint256 amountIn, uint256 amountOut, address to)` and `LogArbitrage(int256, uint256)` on every DEX from block 21,000,000 (first DEX deployed between 21.0M and 21.2M), via the log RPC (mevblocker), aggregated per UTC day as amounts sold into the pool. Progress is saved in `dex-history.json` every 500,000 blocks, so an interrupted run resumes; later runs only scan new blocks. USD: DefiLlama at noon UTC of each day (current API price for the last two days), cached in the same file.
- mevblocker also refuses a call that would return more than 10,000 logs (busy DEX weeks of 2025 do). The shared log scanner (`scan_filter`) then splits the block range in halves until each call fits.
- **Hourly series** (`dex-hourly.json`, scanned with the daily history): per pool and hour, the last swap price corrected for the fee taken on the input (execution price ÷ (1 − fee) when selling token0, × (1 − fee) when selling token1), and the amounts sold. Dust swaps do not set the price: tokens with 6 or 8 decimals round badly (a 0.0024 XAUt swap showed a 3 % "move"), so a swap needs at least 10^6 raw units on both sides and $10. Files of an older format are rescanned from the start (`version` field); the price cache is kept.
- **Fees** are an estimate: volume × the current fee. Swap events carry no fee, and some pools have a dynamic fee.
- **Depth** (computed in the page): constant product on the imaginary reserves of the collateral and the debt pools, capped by their real reserves. Liquidity Layer limits (withdrawable / borrowable) can cap it further.
- Build in a separate target dir (`--target-dir target-dex`) if another collector is running: a running `fluid-collector.exe` locks `target/`.

## Gas costs (English)

```powershell
cargo run --release -- gas
```

Run after `liquidations` and `dex`, whose files it reads. Not available for Jupiter Lend: the cached Solana events carry no fee.

- **Liquidations**: `eth_getTransactionReceipt` for every liquidation transaction (batches of 50 on the archive RPC, saved every 2,000), written to `events[].gas` in `liquidations.json`: gas used and price of the whole transaction, `n` liquidations in it, and `usd`, this liquidation's share. Later `liquidations` runs keep the field, so only new events are read.
- **Swaps**: `dex-gas.json`, a sample: one 20-minute window every 18 hours since the first DEX, at most 10 transactions per window, one per pool in turn. Saved every 100 windows, so an interrupted run resumes.
- Receipts do not show direct payments to block builders, which liquidation bots use on Ethereum: the bonus net of gas is an upper bound.

## DEX positions and P&L (English)

```powershell
cargo run --release -- dex
cargo run --release -- dex-positions
```

Writes `data/<chainId>/dex-positions.json`, read by `dashboard/dex-positions.html`; caches its archive reads in `dex-pool-days.json`. Needs `dex.json`, `dex-history.json` and `dex-hourly.json` from `dex`, and uses `liquidations.json` when present.

- **Who the LPs are**: nobody deposits into a DEX directly. The users of a DEX are the smart vaults (T2 smart collateral, T3 smart debt, T4 both), and a position is a vault NFT. DEX events carry no user, so positions come from the vaults' `LogOperate(user, nftId, colAmt, debtAmt, to)`; on a smart side the amounts are DEX shares (18 decimals). Current amounts and owners: `VaultPositionsResolver`. Only the DEX legs get a P&L; the normal leg of a T2 / T3 position is shown, not valued.
- **Pool history without the resolver**: the DexResolver did not exist at old blocks, so each pool is read directly, once a day at noon UTC (block found by timestamp) and at the snapshot block, through Multicall3 in batches of 8 pools:
  - `getPricesAndExchangePrices()` returns the pex by reverting with `FluidDexPricesAndExchangeRates(pex)` (selector `0x23bfdd3b` + 9 words): with `allowFailure` Multicall3 hands back the revert data;
  - `getCollateralReserves(geometricMean, upperRange, lowerRange, supplyExPrice0, supplyExPrice1)` and `getDebtReserves(…, borrowExPrice0, borrowExPrice1)`, amounts in 12-decimal adjusted units (÷ 1e12 = token units for any decimals). `getDebtReserves` reverts with `FluidDexError(51053)` on pools without smart debt: no debt then;
  - total shares: `readFromStorage(2)` and `readFromStorage(4)`, lower 128 bits.
  `DEXPOS_CHECK=1` compares these raw reads with the resolver values of `dex.json` at the snapshot block: on 16/12/2026 the 46 pools that answer matched to 4e-7; the other 5 are empty pools whose `getPricesAndExchangePrices` reverts.
- **P&L per share** of each pool side, between two samples (USD, DefiLlama noon prices): price (start amounts × price change), interest (Liquidity exchange price growth), fees (hourly volume × current fee × (1 − revenue cut), split between the collateral and debt pools by the value of their imaginary reserves), **LVR** = σ²/8 × value of the imaginary reserves (Milionis et al.; σ² = realized variance of the hourly pool price over the interval; a pool is x·y = k on its imaginary reserves inside its range, and a price pinned at a bound has no variance), and a residual that closes the gap with the actual change in value per share. The debt side is a liability: price and interest count against the holder, fees reduce the debt.
- **Positions**: an operation is valued at the first sample after it; the page multiplies the shares held over each interval by the per-share components. Shares a position lost or gained without an operation (liquidations, vault-level rate effects) become an adjustment, dated at the vault's first liquidation after the position's last operation (from `liquidations.json`) or at the snapshot.
- Limits: fees use today's fee (dynamic-fee pools are approximated); LVR is a model estimate from the pool's own price, not measured trade by trade (no high-frequency external price exists for most of these pairs); intraday flows are valued at the next noon sample.

## FLUID token (English)

```powershell
cargo run --release -- token
```

Writes `data/1/token.json` (plus the cache `data/1/token-governance.json`), read by `dashboard/token.html` (FLUID tab, Overview) and `dashboard/governance.html` (FLUID tab, Governance) together with `financials.json` (buybacks, revenue) and `dex.json` (Fluid DEX FLUID/ETH pools). Run `financials` first so the buybacks are up to date. If another collector holds `target/`, build in `target-tok/`.

Contracts (checked on-chain and on Sourcify, 17/12/2026):

| Role | Address | Notes |
|---|---|---|
| Token | `0x6f40d4A6237C257fff2dB00FA0510DeEECd303eb` | `InstaTokenDelegator` (ex-INST) → `InstaTokenDelegate`. 100 M, never minted. `mint` allowed to the Timelock: `mintCap` 2 % once per 365 days, since 2024-01-01. No burn function |
| Governor | `0x0204Cd037B2ec03605CFdFe482D8e257C765fA1B` | `InstaGovernorBravoDelegator`: quorum 4 M, threshold 1 M, voting 14 400 blocks, delay 7 200 blocks |
| Timelock | `0x2386DC45AdDed673317eF068992F19421B481F4c` | 1-day delay; `instaIndex().master()` |
| Vesting factory | `0x3b05a5295Aa749D78858E33ECe3b97bB3Ef4F029` | 50 `InstaTokenVesting` clones (`LogVestingStarted`), 37.3 M FLUID, all ended June 2025 |
| Treasury | `0x28849D2b63fA8D361e5fc15cB8aBB13019884d09` | DSA (`InstaAccountV2`), read on the Reserve |
| Buyback | `0x9Afb8C1798B93a8E04a18553eE65bAFa41a012F1` | `FluidBuyback`: buys FLUID with ETH, sends it to the treasury |
| Foundation wallet | `0x4F6F977aCDD1177DCD81aB83074855EcB9C2D49e` | Avocado; "FOUNDATION GRANT" Reserve withdrawals. Funds Uniswap v3 LP, Fluid liquidity and the FLUID Merkle distributors |

Non-obvious points:

- **Blockscout v2** (`eth.blockscout.com/api/v2`, needs a browser User-Agent) serves the sparse history: token transfers of the treasury, foundation and buyback (filtered by `?token=`), the vesting factory logs and the top holders with their contract names. These are a few pages each, so they are refetched in full on every run. It often answers 500/524 (worst on `?topic=` filters and on paging token logs), so every call retries.
- **Governance** events (`ProposalCreated`, `VoteCast` on the Governor, `DelegateChanged` on the token) come from `eth_getLogs` on the log RPC (mevblocker, 10 000-block chunks from block 12.6 M, ~1,400 calls on the first run), cached in `token-governance.json` and scanned incrementally. The first scan takes long enough that the snapshot block falls out of publicnode's non-archive window: if a run then fails with "Archive requests require a personal token", run it again (the cache is already written). Voting power: `getCurrentVotes`, `balanceOf` and `delegates` of every voter, delegatee and top holder; the 100 largest are kept.
- **Pools holding FLUID** come from GeckoTerminal (`/networks/{eth,base,arbitrum,plasma}/tokens/{FLUID}/pools`, then the daily OHLCV volume of each pool), throttled to 30 calls/min. FLUID is bridged by CCIP at `0x61e0…49cd` on Base, Arbitrum and Plasma; the Solana "FLUID" is another token. Fluid DEX pools are left out (GeckoTerminal counts their imaginary reserves) as are pools under $1K TVL. The fee tier is parsed from the pool name; Uniswap v4 pools have no `balanceOf`, so their FLUID balance is empty.
- **Reward distributors** are found among the foundation's outflows by their verified name (`FluidMerkleDistributor`, `FluidLendingStakingRewards`). Their FLUID claims come from `Transfer` logs on mevblocker (10 000-block chunks, ~750 calls on the first run), cached in `token.json` and scanned incrementally. A new distributor triggers a full rescan. The Fluid Merkle API does not list these FLUID programs, which is why `financials.json` shows no FLUID claims.
- **Circulating supply** excludes the treasury, foundation wallet, buyback contract, burn address and what is left in vesting contracts and distributors. FLUID the foundation put in Uniswap or Fluid counts as circulating.
- **Depth** uses ParaSwap `/prices` quotes against USDC for $1K–$1M (9 sizes, buy and sell). On 17/12/2026, selling $1M of FLUID returned about $210K: on-chain liquidity is very thin. Both Fluid DEX FLUID/ETH pools (#10, #11) are paused.
- **Buybacks** ran from 2 Nov 2025 to 20 Mar 2026 (87 swaps, ~1.04 M FLUID for ~$3.1 M, funded monthly by the Reserve). No buyback since then as of 17/12/2026, with the buyback address unchanged on the Reserve.

## DEX v2 (English)

```powershell
cargo run --release -- dex-v2
```

Writes `data/<chainId>/dex-v2.json`, read by `dashboard/dex-v2.html` (Ethereum only). Takes about 20 s: the log scan covers every block since the deployment.

- **Contracts** (docs.fluid.instadapp.io/contracts/contract-addresses.html, ABIs verified on Sourcify): FluidDexV2 proxy `0xaBE4D5AA1Bb188f4B5d3a1aE3B8ec5e300A78261` (created at block 26,243,693), FluidDexV2Resolver `0x143c3927EaF0e50a59b1651C2Eb1e37FB62Aa2a9`, FluidDexV2D3D4PositionResolver `0x985d815a6aA7aD9c4c52E008CbC84577B8efe8f5`, FluidMoneyMarket `0x92fC6445a6d57fCA94c3B847E80504B95e2D9e2F`, Router `0xF10EF09D71eF87cC2a63DE6B130CC150Ae3c56B4`. Verified ABIs are in `abi/DexV2Resolver.json` and `abi/DexV2PositionResolver.json`.
- **Pools**: `getAllPermissionedDexesEntireData()` gives the key (token0, token1, fee, tickSpacing, controller), the dex type (3 = D3 smart collateral, 4 = D4 smart debt; types 1 and 2 are not live), the tick, sqrt price, active liquidity, the fee config and the singleton's base state of both tokens. `DexVariables2` has 25 fields, beyond alloy's 24-tuple limit. The `sol!` block is therefore hand-written with that struct split in two. This is safe because all its fields are static, so the encoding is the same.
- **Units**: pool math runs in "raw adjusted" amounts (9 decimals ÷ Liquidity exchange price: supply price for D3, borrow price for D4). Token amounts = raw × ep / 1e12 / 1e9, and market price = tick price × ep1 / ep0. Equivalently, `dexPriceParsed` / 1e18 is the price in token units. LP and protocol fees are in 1e6 (100 = 0.01 %). The protocol cut is a whole percent of the LP fee.
- **Liquidity**: `getLiquidityAmounts(dexType, key, currentTick, ±MAX_TICK, activeLiquidity)` returns `(tick, liquidity)` pairs, each valid from that tick to the next one in the scan direction. The full range runs out of gas on tick spacing 1, so the window shrinks (200k, 50k, 10k ticks) until the call passes. D3 reserves use the Uniswap v3 formulas. D4 **debt** is their mirror: debt0 = L(1/sa − 1/sp), debt1 = L(sb − sp). Both match the singleton's supply and borrow at Liquidity, within uncollected fees.
- **Events**: `LogSwapIn` / `LogSwapOut` have no indexed field (same data layout). Their amounts are in token decimals. swapIn fees are in the output token, swapOut fees in the input token. `protocolFee` includes the protocol cut. `LogDeposit` / `LogWithdraw` (D3) and `LogBorrow` / `LogPayback` (D4) carry the position (user, ticks, salt), which rebuilds the open positions. `user` is the `operate` caller, so Money Market positions show up as the Money Market.
- **Anomalies**: on 2026-12-02, three transactions (blocks 26,543,344, 26,543,536 and 26,544,247, unverified caller contracts) logged swaps and withdrawals worth hundreds of billions of USD. Their token transfers moved about 1,841 USDC, 0.024 WBTC and 51 USDT out of Liquidity. Swaps worth more than max(1 M$, 20 × DEX v2's Liquidity position), swaps with an output/input value ratio outside [0.2, 5], and liquidity operations above the same cap flag their transaction. All its events are then left out of volume, fees and positions and listed under `anomalies`.
- `TokenBaseState.dexBorrowAtLiquidity.borrowLimitUtilization` is an amount (the borrow cap from the market's max utilization), not a percentage.

## Vaults (English)

```powershell
cargo run --release -- vaults
```

Writes `data/<chainId>/vaults.json` (current state), `vaults-history.json` (one row per UTC day, built run after run) and `vaults-flows.json` (LogOperate cache, last 90 days per vault and day), read by `dashboard/vaults.html` (Ethereum only for now). Run `liquidations` first: position health comes from its `positions`.

- **Vaults**: `VaultResolver.getVaultsEntireData(address[])` in chunks of 40 (`getAllVaultsAddresses` first). The no-argument version now exceeds publicnode's 50M `eth_call` gas cap with ~190 vaults. Smart sides count DEX shares (18 decimals), valued with the current composition of a share (`DexResolver.getAllDexEntireDatas()`).
- **Rates**: a normal side uses `supplyRateVault` / `borrowRateVault` (1e2, magnifier included). A smart side uses the Liquidity rates of its two tokens, weighted by the USD composition of a share, plus `supplyRate.dex.trading` / `borrowRate.dex.trading` from the API. The API's `stakingApr` (1e2, on each token) is added to the collateral and to the debt alike, because yield-bearing debt grows with that yield. Merkl `rewards[]` (`rate` in 1e2, `endTime` in ms). Vaults the API hides get no trading APR and no rewards.
- **Limits**: `limitsAndAvailability` is in the side's raw units (token decimals, or 18 for shares). `borrowLimitUtilization` is an amount (the max-utilization cap), not a percentage. A vault whose borrow limit is worth less than $1 while it still has debt is reported as `closed` (deprecated).
- **Oracle**: `oraclePriceOperate/Liquidate` / 1e27 × 10^(col decimals − debt decimals) = debt units per collateral unit, compared with the ratio of USD prices.
- **Exit liquidity**: KyberSwap aggregator `GET /{chain}/api/v1/routes` (no key, sends only token addresses and amounts), collateral → debt token at $0.1M to $50M, for normal/normal pairs with at least $0.5M of debt. Impact = 1 − `amountOutUsd` / `amountInUsd`. Quotes are noisy at small sizes; the page uses a monotonic envelope.
- **Flows**: vault `LogOperate(user, nftId, colAmt, debtAmt, to)` via mevblocker, amounts in the side's raw units. The first run scans 90 days (65 chunks, ~1 min), later runs only the new blocks. Liquidations emit `LogLiquidate`, not `LogOperate`, so flows are user actions only.
- **Parameter changes** are diffs between two runs of this command (CF, LT, LML, penalty, withdrawal gap, borrow fee, magnifiers, oracle, API listing, hard borrow cap): run it daily to keep the log meaningful.

## Arbitrum (English)

Every subcommand except `dex-v2` takes `--chain 42161` and writes to `data/42161/`. The dashboard pages read that folder when the header switch is on Arbitrum (`?chain=42161`). Run order is the same as on Ethereum: `lending`, `liquidations` (before `vaults`), `vaults`, `dex` (before `dex-positions`), `dex-positions`, `financials`, `token`.

```powershell
cargo run --release -- lending --chain 42161
cargo run --release -- liquidations --chain 42161 --delay-budget 300
```

Chain settings live in `chain_config()` (`src/liquidations.rs`). Non-obvious points:

- **Addresses**: Liquidity, Reserve, VaultFactory, DexFactory, LendingFactory and most resolvers have the same addresses as on Ethereum. The VaultTicksBranchesResolver differs (`0xc7c0…f7B4`). DEX v2 is not deployed on Arbitrum (no code at the Ethereum address, none listed in the docs on 19/12/2026). Liquidity was deployed at block 220,375,736 (2024-06-10), the DexFactory at 269,528,370 (2024-10-31), bridged FLUID at 327,938,918 (2025-04-19).
- **Two RPCs**: `arb1.arbitrum.io/rpc` (logs, headers) has no old state ("missing trie node"). The Blast public endpoint (`arbitrum-one.public.blastapi.io`) is an archive node but allows only 10 blocks per `eth_getLogs` and about 5 requests/s. `--archive-rpc URL` (or `ARCHIVE_RPC`) overrides the archive endpoint; on Ethereum `--logs-rpc` still serves both. publicnode refuses archive calls without a token. With 0.25 s blocks, its "recent" window lasts only seconds, so `liquidations` reads the open positions, ticks and branches through the archive RPC on Arbitrum (any chain with blocks under 2 s).
- **arb1 log limits**: 10M blocks per call with one address and one topic, but only **100,000 blocks** when the filter lists several addresses or topics, and 10,000 logs at most. `fetch_range` splits on both messages, so `logs_chunk` (2M) is only a starting size.
- **arb1 logs carry `"blockTimestamp": "0x0"`**: never trust a zero. `log_ts()` filters it; `interp_ts()` interpolates between blocks 50,000 apart (≈ 3.5 h, exact at the anchors) for dense scans; liquidations read each block's timestamp exactly.
- **Block time ≈ 0.25 s and drifting**: windows written in blocks on Ethereum are written in seconds (`ChainConfig::blocks_in`): LT-crossing search ≈ 9 days (2^22 blocks), calibration span ≈ 4 weeks, vault flows 90 days, scan checkpoints ≈ 69 days. `lending-history.json` has one sample per UTC midnight (`sample_step` = 86,400) located with DefiLlama's `coins.llama.fi/block/arbitrum/{ts}`, falling back to `block_at()`.
- **Financials**: the Arbitrum Reserve has neither `TREASURY_ADDRESS()` nor `BUYBACK_CONTRACT_ADDRESS()` (revert): withdrawals are labelled "other" and there are no buybacks.
- **FLUID (`token --chain 42161`)**: `src/token_bridged.rs` writes a different `token.json` (`"kind": "bridged"`) for `dashboard/token-bridged.html`: bridged supply, CCIP mints and burns, top holders, Arbitrum pools and ParaSwap quotes. Blockscout's Arbitrum API answers 403 to scripts (even with a browser User-Agent), so holders come from summing every `Transfer` (cache `token-balances.json`, ~126k transfers on 19/12/2026); Blockscout is only tried for labels.

## Jupiter Lend / Solana (English)

Solana subcommands start with `sol-` and write to `../data/solana/` (sources and decisions: `docs/jupiter-lend-protocol-and-data.md`).

```
cargo run --release --target-dir target-sol -- sol-snapshot          # Jupiter API, current state (no key)
cargo run --release --target-dir target-sol -- sol-llama             # DefiLlama daily history (no key)
cargo run --release --target-dir target-sol -- sol-events --programs vaults,dex --days 90   # needs SOLANA_RPC_URL
cargo run --release --target-dir target-sol -- sol-accounts          # on-chain state, positions, ticks (key)
cargo run --release --target-dir target-sol -- sol-targets           # treasury + rebalancer full history (key, after sol-accounts)
cargo run --release --target-dir target-sol -- sol-prices            # DefiLlama daily + hourly (92 days) token prices (no key, after sol-snapshot)
cargo run --release --target-dir target-sol -- sol-build             # every page file from the above, offline
cargo run --release --target-dir target-sol -- sol-build --only vaults   # one page group: lending, vaults (+ liquidations), dex (+ dex-positions), financials
cargo run --release --target-dir target-sol -- sol-token             # JUP page: price, supply, Jupiter quotes, GeckoTerminal pools (no key, after sol-build)
```

Order for a full refresh: `sol-accounts`, `sol-snapshot` (needs accounts.json for the token list), `sol-llama`, `sol-prices`, `sol-events`, `sol-targets`, `sol-build`, then `sol-token`. `sol-build` groups: `lending` and `dex` read the large DEX cache (a few minutes); `financials` reads `vaults.json` and `lending.json` from disk, so run it after them.

- `SOLANA_RPC_URL` is read from the process environment, then from the Windows user environment (so a key set with `[Environment]::SetEnvironmentVariable(..., "User")` works without restarting). RPC errors are printed without the URL, so the key never reaches logs.
- `sol-events` is incremental: `events/state.json` keeps the newest and oldest signatures per program. A run first catches up to the newest signature, then backfills down to `--days`. It can be stopped at any time; progress is saved after each page of 1000 signatures. `--rps` (default 8) spaces requests globally.
- Events are decoded from the Anchor IDLs in `idl/solana/` (copied from jup-ag/jupiter-lend `target/idl/`, programs 0.1.8/0.1.9). If a program is upgraded and events change, refresh the IDL.
- A running `sol-events` locks its `target-*` directory: build other commands with another `--target-dir`.
- `sol-targets` uses `events/state-targets.json`, so it can run while `sol-events` runs. Two processes add up their `--rps`: keep the sum under the RPC plan's limit (8 + 2 worked with Helius on 2026-12-20).
- Token-2022 program id is `TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb` (read from the PYUSD mint owner; an address written from memory was wrong and Helius answered "Invalid pubkey").
- Vault program transactions: most signatures are failed transactions (liquidation bots), skipped without `getTransaction`; about 25 successful transactions per page of 1000 signatures at times.
- `sol-events` uses Helius `getTransactionsForAddress` (100 full successful transactions per call, slot-bounded): ~280 tx/s against ~5 tx/s for `getSignaturesForAddress` + `getTransaction` (kept behind `--slow` for other RPCs). The 90-day Vaults scan (210k transactions) took about 12 minutes on 2026-12-20. The state stores `newest_slot`/`oldest_slot`; both modes share it.
- `sol-build` reads the event caches even while a scan appends to them (a truncated last gzip member ends the read).
- `lending-history.json` on Solana: amounts per day come from DefiLlama (held + borrowed per symbol; the largest market wins a shared symbol). Exchange prices are the real ones (last Liquidity `LogOperate` of the day) where events exist, otherwise a model chain walked back from today with the current rate curve at each day's utilization, corrected so it passes through every observed value (log correction interpolated between observations): no jumps. jlToken assets come from the DefiLlama Earn pools, whose charts have holes (2026-09-20 → 10-06 for USDC): missing days are interpolated.
- RPC bodies cut by a timeout or a reset are retried like a 5xx (the DEX scan stopped once at 45 days on such a body, 2026-12-20). The DEX program has about 29k successful transactions a day, not the 5.8k first estimated: 90 days is about 2.6M transactions and a ~600 MB cache.
- `vaults.json` on Solana (`src/solana/vaults.rs`): every VaultConfig/VaultState, not only the 89 API vaults. Vault totals and positions are raw amounts normalized to 9 decimals; LogOperate amounts use the token's decimals (9 for DEX shares); debt of a position = collateral × 1.0015^tick − dust debt (checked against vault totals). A side is smart when its token address is a Dex account; its share value is the DEX's Liquidity positions over its total shares. Positions in liquidated ticks get the leftover of the vault totals at its average ratio (branches are not followed). Magnifiers are additive on Solana (110 = +1.10 points): exported as `supply_rate_spread_pct`/`borrow_rate_spread_pct`, with the EVM magnifier fields at 100. API oracle prices have 1e15 precision. Vault LogOperate has no vault id: it takes the one of the LogUserPosition just before it in the same instruction.
- `latest.json` on Solana only carries what the Summary reads (market list and jlTokens).
- `liquidations.json` (`src/solana/liquidations.rs`): vault `LogLiquidate` (tokens' decimals) with the vault id of the `LogLiquidateInfo` before it; valued with `prices.json` hourly prices interpolated to the event time. Daily prices gave 16% bonuses on the 2026-12-04 SOL crash; hourly ones bring the median to ~5% (penalties 1–3%): DefiLlama lags inside fast hours. Positions, ticks and branches come from `vaults::build`.
- `financials.json` (`src/solana/financials.rs`): `Cvnta5…` is both revenue collector and rebalancer. Vault `LogRebalance` has no vault id: its vault is the `user` of the Liquidity `LogOperate` in the same instruction (= VaultConfig pubkey). Lending `LogRebalance(assets)` carries total assets; the expense is the Liquidity supply of the same instruction. The raw caches hold the same event several times (one tx seen through several target accounts): `read_events` dedupes by signature and index.
- `dex.json` / `dex-history.json` (`src/solana/dex.rs`): Dex account prices in 1e15, range percents in millionths (3000 = 0.3%), fee in millionths (50 = 0.005%), revenue cut in %. Real reserves = the pool's Liquidity positions; imaginary reserves solved from (x + L/√pu)(y + L√pl) = L² (their price matches the pool price). `LogSwap` volume matched DefiLlama within 1–4% on 2026-12-20 despite ~13% truncated logs on DEX transactions.
- `dex-positions.json` (`src/solana/dex_positions.rs`): `LogSwapInfo.reserves_token_*` are the pool's total real reserves (collateral + debt). Samples split them: debt real reserves follow debt shares, collateral takes the rest; debt per share keeps today's composition and grows with borrow exchange prices; a side under 1% of today's shares is dropped (else a pool with 10 shares at the window start showed $4,850 per share). Shares are walked back with the DEX liquidity events (they agreed with a vault-flow walk-back).
- `token.json` (`src/solana/token.rs`, `kind: "jup"`) feeds `dashboard/token-jup.html` and the Summary token section. CoinGecko (no key) gives supply; JUP supplied in Lend already includes vault collateral.
- Pages: `dashboard/ui/chain.js` has `SOLANA_PAGES` (every page on 2026-12-20 except DEX v2 and Governance) and maps token.html / token-bridged.html / governance.html to token-jup.html on Solana. Preview server `dashboard-sol` on port 8770.
