use cosmwasm_schema::{cw_serde, QueryResponses};
use cosmwasm_std::{Binary, Uint128};

use crate::state::{
    Account, Asset, Config, Market, OracleConfig, OracleLimits, PauseMode, PendingSigners, PendingThresholds,
    PriceMark, RateMark,
};

#[cw_serde]
#[serde(deny_unknown_fields)]
pub struct InstantiateMsg {
    pub admin: String,
    pub treasury: String,
    pub keeper: String,
    pub amm: Option<String>,
    /// The only liatom-hub a coin of this pool may be priced by; it cannot be changed.
    pub hub: String,
    pub max_up_bps: u16,
    pub max_down_bps: u16,
    pub oracle: OracleConfig,
}

#[cw_serde]
pub struct MigrateMsg {}

/// One signer's price: see `oracle::message` for what is signed.
#[cw_serde]
pub struct SignedPrice {
    /// Index of the signer in the config.
    pub signer: u8,
    /// Units of account (millionths of a dollar) per base unit of the coin, times 1e18.
    pub price: Uint128,
    /// Unix seconds.
    pub time: u64,
    /// 64 bytes, over sha256 of the message.
    pub signature: Binary,
}

/// The signatures for one coin.
#[cw_serde]
pub struct AssetPrice {
    pub denom: String,
    pub signatures: Vec<SignedPrice>,
}

#[cw_serde]
#[serde(deny_unknown_fields)]
pub enum ExecuteMsg {
    // --- suppliers: the coins are lent and earn interest, they back no debt ---
    /// Attach a coin that can be borrowed.
    Supply { min_shares: Uint128 },
    Withdraw { denom: String, shares: Uint128 },

    // --- borrowers ---
    /// Attach a coin that can be collateral. It is locked, not lent.
    AddCollateral {},
    RemoveCollateral {
        denom: String,
        amount: Uint128,
        #[serde(default)]
        prices: Vec<AssetPrice>,
    },
    /// The switch. On: everything the sender supplied of `denom` becomes collateral. Off: all collateral of `denom`
    /// goes back to earning interest, or to the wallet if the coin cannot be lent now.
    SetCollateral {
        denom: String,
        enabled: bool,
        #[serde(default)]
        prices: Vec<AssetPrice>,
    },
    Borrow {
        denom: String,
        amount: Uint128,
        #[serde(default)]
        prices: Vec<AssetPrice>,
    },
    /// Attach the debt coin. Own debt, or somebody else's. What is over the debt comes back.
    Repay { borrower: Option<String> },

    // --- liquidators ---
    /// Attach the debt coin; receive collateral with the bonus.
    Liquidate {
        borrower: String,
        collateral_denom: String,
        min_collateral: Uint128,
        #[serde(default)]
        prices: Vec<AssetPrice>,
    },
    /// No money needed: the collateral is swapped and the debt repaid from the proceeds in one go.
    LiquidateViaSwap {
        borrower: String,
        debt_denom: String,
        collateral_denom: String,
        max_repay: Option<Uint128>,
        min_profit: Uint128,
        #[serde(default)]
        prices: Vec<AssetPrice>,
    },
    /// Send the protocol's interest in one coin to the treasury; anybody may call.
    CollectReserves { denom: String },
    /// Open to anybody: remember the hub rates, and walk the price anchors towards signed prices. To be sent about
    /// once a day, and every window while a price is beyond its anchor.
    Poke {
        #[serde(default)]
        prices: Vec<AssetPrice>,
    },

    // --- admin ---
    /// ATOM has to be listed before liATOM.
    AddAsset { asset: Box<Asset> },
    /// Everything but the denom and the kind of price. Lower thresholds wait a week.
    UpdateAsset { asset: Box<Asset> },
    /// An empty route removes it.
    SetRoute { collateral_denom: String, debt_denom: String, route: Vec<u64> },
    UpdateConfig {
        treasury: Option<String>,
        keeper: Option<String>,
        amm: Option<String>,
        max_up_bps: Option<u16>,
        max_down_bps: Option<u16>,
        oracle_limits: Option<OracleLimits>,
    },
    /// New oracle signers, effective after a week.
    SetSigners { signers: Vec<Binary>, threshold: u8 },
    /// Take the hub rate of a liATOM coin as it is now, lower or higher.
    AcceptRate { denom: String },
    Pause { mode: PauseMode },
    Unpause {},
    ProposeAdmin { new_admin: String },
    AcceptAdmin {},
}

/// A price without signatures, for queries.
#[cw_serde]
pub struct QueryPrice {
    pub denom: String,
    pub price: Uint128,
}

#[cw_serde]
#[serde(deny_unknown_fields)]
#[derive(QueryResponses)]
pub enum QueryMsg {
    #[returns(ConfigResponse)]
    Config {},
    #[returns(Vec<AssetResponse>)]
    Assets {},
    /// Prices missing from `prices` are the last accepted ones.
    #[returns(AccountResponse)]
    Account {
        address: String,
        #[serde(default)]
        prices: Vec<QueryPrice>,
    },
}

#[cw_serde]
pub struct ConfigResponse {
    /// As in force now.
    pub config: Config,
    pub pending_signers: Option<PendingSigners>,
    pub liquidations_from: Option<u64>,
}

#[cw_serde]
pub struct AssetResponse {
    /// Thresholds as in force now.
    pub asset: Asset,
    /// With interest up to the current block.
    pub market: Market,
    pub debt: Uint128,
    pub utilization_bps: Uint128,
    pub borrow_rate_bps: Uint128,
    pub supply_rate_bps: Uint128,
    pub price_mark: Option<PriceMark>,
    pub rate_mark: Option<RateMark>,
    pub pending_thresholds: Option<PendingThresholds>,
}

#[cw_serde]
pub struct Holding {
    pub denom: String,
    pub amount: Uint128,
}

#[cw_serde]
pub struct Supplied {
    pub denom: String,
    /// What the shares are worth now.
    pub amount: Uint128,
    /// What `Withdraw` takes.
    pub shares: Uint128,
}

#[cw_serde]
pub struct AccountResponse {
    /// As stored: debts are scaled.
    pub account: Account,
    pub collateral: Vec<Holding>,
    pub debts: Vec<Holding>,
    pub supplied: Vec<Supplied>,
    /// In the unit of account: uatom if the account holds only ATOM and liATOM, millionths of a dollar otherwise.
    /// Absent without a debt or collateral, or if a price is missing.
    pub borrow_limit: Option<Uint128>,
    pub liquidation_limit: Option<Uint128>,
    pub open_limit: Option<Uint128>,
    pub collateral_value: Option<Uint128>,
    pub debt_value: Option<Uint128>,
}
