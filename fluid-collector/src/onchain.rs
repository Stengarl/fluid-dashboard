//! Lecture des resolvers Fluid on-chain via `eth_call`.
//!
//! Les ABI sont déclarées avec la macro `sol!` d'alloy. Elles doivent suivre l'ABI vérifiée
//! du contrat **déployé** (Sourcify / Etherscan), pas la branche principale de
//! `Instadapp/fluid-contracts-public` : en déc. 2026, `OverallTokenData` y a 5 champs de pause
//! (`isSupplyPaused`…) absents du LiquidityResolver déployé, ce qui casse le décodage.
//! Tous les appels d'un snapshot sont faits au même bloc pour rester cohérents.

use alloy::eips::BlockId;
use alloy::primitives::{Address, U256, address};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::sol;
use anyhow::{Context, Result, bail};

sol! {
    struct RateDataV1Params {
        address token;
        uint256 kink;
        uint256 rateAtUtilizationZero;
        uint256 rateAtUtilizationKink;
        uint256 rateAtUtilizationMax;
    }

    struct RateDataV2Params {
        address token;
        uint256 kink1;
        uint256 kink2;
        uint256 rateAtUtilizationZero;
        uint256 rateAtUtilizationKink1;
        uint256 rateAtUtilizationKink2;
        uint256 rateAtUtilizationMax;
    }

    struct RateData {
        uint256 version;
        RateDataV1Params rateDataV1;
        RateDataV2Params rateDataV2;
    }

    struct OverallTokenData {
        uint256 borrowRate;
        uint256 supplyRate;
        uint256 fee;
        uint256 lastStoredUtilization;
        uint256 storageUpdateThreshold;
        uint256 lastUpdateTimestamp;
        uint256 supplyExchangePrice;
        uint256 borrowExchangePrice;
        uint256 supplyRawInterest;
        uint256 supplyInterestFree;
        uint256 borrowRawInterest;
        uint256 borrowInterestFree;
        uint256 totalSupply;
        uint256 totalBorrow;
        uint256 revenue;
        uint256 maxUtilization;
        RateData rateData;
    }

    #[sol(rpc)]
    interface ILiquidityResolver {
        function listedTokens() external view returns (address[] memory);
        function getAllOverallTokensData() external view returns (OverallTokenData[] memory);
    }

    #[sol(rpc)]
    interface ILendingResolver {
        function getAllFTokens() external view returns (address[] memory);
    }

    #[sol(rpc)]
    interface IVaultResolver {
        function getTotalVaults() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IDexResolver {
        function getTotalDexes() external view returns (uint256);
    }

    #[sol(rpc)]
    interface IERC20Meta {
        function symbol() external view returns (string memory);
        function decimals() external view returns (uint8);
    }
}

pub const NATIVE_TOKEN: Address = address!("0xEeeeeEeeeEeEeeEeEeEeeEEEeeeeEeeeeeeeEEeE");

/// Adresses des resolvers par chaîne (source : fluid-contracts-public/deployments/deployments.md,
/// relevées le 15/12/2026 dans docs/fluid-protocole-et-donnees.md).
pub struct Resolvers {
    pub liquidity: Address,
    pub lending: Address,
    pub vault: Address,
    pub dex: Address,
}

pub fn resolvers(chain_id: u64) -> Result<Resolvers> {
    let liquidity = address!("0xca13A15de31235A37134B4717021C35A3CF25C60");
    let lending = address!("0x48D32f49aFeAEC7AE66ad7B9264f446fc11a1569");
    let vault = match chain_id {
        1 => address!("0x6943Ed9E53e3713Bf24a92016984254311772F1A"),
        42161 | 8453 | 137 | 9745 | 56 => address!("0xA5C3E16523eeeDDcC34706b0E6bE88b4c6EA95cC"),
        _ => bail!("chaîne {chain_id} non prise en charge"),
    };
    let dex = match chain_id {
        1 | 42161 | 8453 | 137 => address!("0x11D80CfF056Cef4F9E6d23da8672fE9873e5cC07"),
        9745 | 56 => address!("0xAf572EfC84d905926F7b05C1B7bE04e4E89542B0"),
        _ => unreachable!(),
    };
    Ok(Resolvers { liquidity, lending, vault, dex })
}

pub fn connect(rpc_url: &str) -> Result<DynProvider> {
    let url = rpc_url.parse().with_context(|| format!("URL RPC invalide : {rpc_url}"))?;
    Ok(ProviderBuilder::new().connect_http(url).erased())
}

/// Un marché de la Liquidity Layer (un token), valeurs brutes du resolver.
pub struct Market {
    pub token: Address,
    pub data: OverallTokenData,
}

pub struct Counts {
    pub listed_tokens: usize,
    pub ftokens: Option<usize>,
    pub vaults: Option<u64>,
    pub dexes: Option<u64>,
}

pub struct OnchainSnapshot {
    pub block: u64,
    pub markets: Vec<Market>,
    pub counts: Counts,
}

pub async fn fetch(provider: &DynProvider, chain_id: u64) -> Result<OnchainSnapshot> {
    let r = resolvers(chain_id)?;
    let block = provider.get_block_number().await.context("eth_blockNumber")?;
    let at = BlockId::number(block);

    let liq = ILiquidityResolver::new(r.liquidity, provider);
    let lending = ILendingResolver::new(r.lending, provider);
    let vault = IVaultResolver::new(r.vault, provider);
    let dex = IDexResolver::new(r.dex, provider);

    let listed = liq.listedTokens().block(at);
    let overall = liq.getAllOverallTokensData().block(at);
    let ftokens = lending.getAllFTokens().block(at);
    let vaults = vault.getTotalVaults().block(at);
    let dexes = dex.getTotalDexes().block(at);
    let (listed, overall, ftokens, vaults, dexes) =
        tokio::join!(listed.call(), overall.call(), ftokens.call(), vaults.call(), dexes.call());

    let listed = listed.context("LiquidityResolver.listedTokens")?;
    let overall = overall.context("LiquidityResolver.getAllOverallTokensData")?;
    if listed.len() != overall.len() {
        bail!("listedTokens ({}) et getAllOverallTokensData ({}) n'ont pas la même longueur", listed.len(), overall.len());
    }

    // Les comptages sont un contrôle : un échec ne bloque pas le snapshot.
    let warn = |name: &str, e: &dyn std::fmt::Display| eprintln!("avertissement : {name} a échoué : {e}");
    let ftokens = ftokens.map(|v| v.len()).inspect_err(|e| warn("getAllFTokens", e)).ok();
    let vaults = vaults.map(|v| v.saturating_to::<u64>()).inspect_err(|e| warn("getTotalVaults", e)).ok();
    let dexes = dexes.map(|v| v.saturating_to::<u64>()).inspect_err(|e| warn("getTotalDexes", e)).ok();

    let counts = Counts { listed_tokens: listed.len(), ftokens, vaults, dexes };
    let markets = listed.into_iter().zip(overall).map(|(token, data)| Market { token, data }).collect();
    Ok(OnchainSnapshot { block, markets, counts })
}

/// Symbole et décimales d'un token absent de l'API, lus directement sur le contrat ERC-20.
pub async fn erc20_meta(provider: &DynProvider, token: Address) -> Option<(String, u8)> {
    let c = IERC20Meta::new(token, provider);
    let (sym, dec) = (c.symbol(), c.decimals());
    let (sym, dec) = tokio::join!(sym.call(), dec.call());
    Some((sym.ok()?, dec.ok()?))
}

/// Convertit un montant brut en unités du token.
pub fn to_units(raw: U256, decimals: u8) -> f64 {
    raw.to_string().parse::<f64>().unwrap_or(f64::NAN) / 10f64.powi(decimals as i32)
}

/// Convertit une valeur en précision 1e2 (100 = 1 %) en pourcentage.
pub fn bps_to_pct(v: U256) -> f64 {
    v.saturating_to::<u64>() as f64 / 100.0
}
