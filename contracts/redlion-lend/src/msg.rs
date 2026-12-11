use cosmwasm_schema::{cw_serde, QueryResponses};
use cosmwasm_std::{Binary, Uint128};

use crate::state::{
    Collateral, Config, OracleConfig, OracleLimits, PauseMode, PendingSigners, PendingThresholds, PriceMark, RateMark, RateModel,
    RiskParams, SwapConfig,
};

#[cw_serde]
#[serde(deny_unknown_fields)]
pub struct InstantiateMsg {
    pub admin: String,
    pub treasury: String,
    pub keeper: String,
    pub collateral: Collateral,
    /// Any coin but the collateral. Needs `oracle`, unless it is ATOM lent against liATOM.
    pub debt_denom: String,
    pub risk: RiskParams,
    pub rates: RateModel,
    pub max_up_bps: u16,
    pub max_down_bps: u16,
    pub swap: Option<SwapConfig>,
    pub oracle: Option<OracleConfig>,
}

#[cw_serde]
pub struct MigrateMsg {}

/// One signer's price: see `oracle::message` for what is signed.
#[cw_serde]
pub struct SignedPrice {
    /// Index of the signer in the config.
    pub signer: u8,
    /// Debt coin units per unit of the priced coin, times 1e18. The priced coin is ATOM when the collateral is
    /// liATOM, and the collateral coin itself otherwise.
    pub price: Uint128,
    /// Unix seconds.
    pub time: u64,
    /// 64 bytes, over sha256 of the message.
    pub signature: Binary,
}

#[cw_serde]
#[serde(deny_unknown_fields)]
pub enum ExecuteMsg {
    // --- suppliers ---
    Supply { min_shares: Uint128 },
    Withdraw { shares: Uint128 },

    // --- borrowers ---
    AddCollateral {},
    RemoveCollateral {
        amount: Uint128,
        prices: Option<Vec<SignedPrice>>,
    },
    Borrow {
        amount: Uint128,
        prices: Option<Vec<SignedPrice>>,
    },
    /// Own debt, or somebody else's. What is over the debt comes back.
    Repay { borrower: Option<String> },

    // --- liquidators ---
    /// Attach the debt coin; receive collateral with the bonus.
    Liquidate {
        borrower: String,
        min_collateral: Uint128,
        prices: Option<Vec<SignedPrice>>,
    },
    /// No money needed: the collateral is swapped and the debt repaid from the proceeds in one go.
    LiquidateViaSwap {
        borrower: String,
        max_repay: Option<Uint128>,
        min_profit: Uint128,
        prices: Option<Vec<SignedPrice>>,
    },
    /// Send the protocol's interest to the treasury; anybody may call.
    CollectReserves {},

    // --- admin ---
    UpdateConfig {
        treasury: Option<String>,
        keeper: Option<String>,
        risk: Option<RiskParams>,
        rates: Option<RateModel>,
        max_up_bps: Option<u16>,
        max_down_bps: Option<u16>,
        swap: Option<SwapConfig>,
        oracle_limits: Option<OracleLimits>,
    },
    /// New oracle signers, effective after a week.
    SetSigners { signers: Vec<Binary>, threshold: u8 },
    /// Open to anybody: remember the current hub rate, if the guard accepts it. To be sent about once a day. In a
    /// market with an oracle, signed prices also feed the jump guard; send one every window while the price is
    /// beyond the anchor.
    Poke { prices: Option<Vec<SignedPrice>> },
    /// Take the hub rate as it is now, lower or higher.
    AcceptRate {},
    Pause { mode: PauseMode },
    Unpause {},
    ProposeAdmin { new_admin: String },
    AcceptAdmin {},
}

#[cw_serde]
#[serde(deny_unknown_fields)]
#[derive(QueryResponses)]
pub enum QueryMsg {
    #[returns(Config)]
    Config {},
    #[returns(MarketResponse)]
    Market {},
    /// `price` is needed for a market with an oracle; without it the last accepted one is used.
    #[returns(PositionResponse)]
    Position {
        address: String,
        price: Option<Uint128>,
    },
    #[returns(SupplierResponse)]
    Supplier { address: String },
}

/// Interest counted up to the current block.
#[cw_serde]
pub struct MarketResponse {
    pub cash: Uint128,
    pub debt: Uint128,
    pub reserves: Uint128,
    pub shares: Uint128,
    pub collateral: Uint128,
    pub bad_debt: Uint128,
    pub utilization_bps: Uint128,
    pub borrow_rate_bps: Uint128,
    pub supply_rate_bps: Uint128,
    /// Hub rate: ATOM per liATOM = num / den. Zero if the hub did not answer. One to one for a coin that the
    /// oracle prices itself.
    pub rate_num: Uint128,
    pub rate_den: Uint128,
    /// What the rate is judged against: the high and the recent rate.
    pub rate_mark: RateMark,
    /// The last oracle price used and the anchor of the jump guard, in a market with an oracle.
    pub price_mark: Option<PriceMark>,
    pub liq_threshold_bps: u16,
    pub open_threshold_bps: u16,
    /// Why borrowing / liquidation is not possible now, if it is not (the oracle price aside).
    pub borrow_blocked: Option<String>,
    pub liquidation_blocked: Option<String>,
    /// Announced changes that are not in force yet.
    pub pending_thresholds: Option<PendingThresholds>,
    pub pending_signers: Option<PendingSigners>,
}

#[cw_serde]
pub struct PositionResponse {
    pub collateral: Uint128,
    pub debt: Uint128,
    /// Value of the collateral in debt units, if it could be priced.
    pub value: Option<Uint128>,
    pub ltv_bps: Option<Uint128>,
}

#[cw_serde]
pub struct SupplierResponse {
    pub shares: Uint128,
    /// What the shares are worth in the debt coin.
    pub value: Uint128,
}
