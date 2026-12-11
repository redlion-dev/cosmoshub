use cosmwasm_schema::cw_serde;
use cosmwasm_std::{Addr, Binary, Timestamp, Uint128};
use cw_storage_plus::{Item, Map};

/// Shares the first supplier does not get: they stay in `total_shares` and belong to nobody.
pub const MINIMUM_SHARES: Uint128 = Uint128::new(1_000_000);
/// Smallest first supply (10 units of a 6-decimal coin).
pub const MIN_FIRST_SUPPLY: Uint128 = Uint128::new(10_000_000);

/// A lower liquidation threshold and new oracle signers take effect this long after they are set.
pub const CHANGE_DELAY_SECS: u64 = 7 * 86_400;
/// After a full pause ends, borrowers have this long to repay before liquidations resume.
pub const LIQUIDATION_GRACE_SECS: u64 = 6 * 3_600;

pub const LIQ_THRESHOLD_CEIL_BPS: u16 = 9_000;
pub const OPEN_THRESHOLD_CEIL_BPS: u16 = 9_500;
/// `max_ltv` stays at least this far below the liquidation threshold.
pub const LTV_GAP_BPS: u16 = 500;
pub const BONUS_CEIL_BPS: u16 = 1_000;
pub const RESERVE_FACTOR_CEIL_BPS: u16 = 2_500;
pub const RATE_CEIL_BPS: u16 = 10_000;
pub const MAX_UP_CEIL_BPS: u16 = 50;
pub const MAX_DOWN_CEIL_BPS: u16 = 1_000;
/// `max_down_bps` is at least this.
pub const DOWN_FLOOR_BPS: u16 = 2;
/// How old the anchor of the upward guard gets before it is replaced.
pub const ANCHOR_PERIOD_SECS: u64 = 86_400;
pub const MAX_SIGNERS: usize = 5;

pub const CONTRACT_NAME: &str = "redlion-lend";

#[cw_serde]
pub struct RateModel {
    /// Yearly rates in bps at 0%, at `optimal_util_bps` and at 100% utilization.
    pub base_bps: u16,
    pub optimal_util_bps: u16,
    pub optimal_bps: u16,
    pub max_bps: u16,
}

#[cw_serde]
pub struct RiskParams {
    /// Highest loan-to-value a borrow or a collateral withdrawal may leave.
    pub max_ltv_bps: u16,
    /// Above this the keeper may liquidate.
    pub liq_threshold_bps: u16,
    /// Above this anybody may.
    pub open_threshold_bps: u16,
    pub bonus_bps: u16,
    /// A position whose collateral can no longer pay `bonus_bps` over the debt pays what is left over it, but
    /// never less than this. Equal to `bonus_bps` for a flat bonus.
    pub min_bonus_bps: u16,
    pub min_debt: Uint128,
    pub supply_cap: Uint128,
    pub borrow_cap: Uint128,
    /// Part of the interest that goes to the treasury.
    pub reserve_factor_bps: u16,
}

/// What backs the loans of a market. Fixed at instantiate.
#[cw_serde]
pub enum Collateral {
    /// liATOM of this hub, valued at the hub rate; the oracle prices ATOM on top when the debt is not ATOM.
    Liatom { hub: String },
    /// Any other coin. The oracle alone values it: its signers sign debt units per unit of this coin.
    Coin { denom: String },
}

#[cw_serde]
pub struct SwapConfig {
    /// A redlion-amm contract and the pools that turn the collateral into the debt coin.
    pub amm: String,
    pub route: Vec<u64>,
}

#[cw_serde]
pub struct OracleConfig {
    /// secp256k1 public keys.
    pub signers: Vec<Binary>,
    pub threshold: u8,
    /// Oldest signature accepted for borrowing and withdrawing collateral.
    pub max_age_secs: u64,
    /// Oldest signature accepted for a liquidation: whoever liquidates picks the price within this window.
    pub liq_max_age_secs: u64,
    /// With only two signatures their prices may differ by this much.
    pub max_spread_bps: u16,
    /// A move larger than this within `jump_window_secs` stops borrowing.
    pub jump_bps: u16,
    pub jump_window_secs: u64,
}

/// The oracle's limits other than who signs.
#[cw_serde]
pub struct OracleLimits {
    pub max_age_secs: u64,
    pub liq_max_age_secs: u64,
    pub max_spread_bps: u16,
    pub jump_bps: u16,
    pub jump_window_secs: u64,
}

#[cw_serde]
#[derive(Copy)]
pub enum PauseMode {
    /// No new supply, no new borrowing.
    NewBusiness,
    /// Also no liquidations and no withdrawal of collateral that backs a debt.
    Full,
}

#[cw_serde]
pub struct Config {
    pub admin: Addr,
    pub pending_admin: Option<Addr>,
    pub treasury: Addr,
    /// Priority liquidator.
    pub keeper: Addr,
    /// liatom-hub contract when the collateral is liATOM, nothing otherwise. Fixed at instantiate, like the two
    /// denoms.
    pub hub: Option<Addr>,
    pub debt_denom: String,
    pub collateral_denom: String,
    pub risk: RiskParams,
    pub rates: RateModel,
    pub max_up_bps: u16,
    pub max_down_bps: u16,
    pub swap: Option<SwapConfig>,
    /// `None` only for liATOM collateral with ATOM debt: the hub rate alone prices the collateral.
    pub oracle: Option<OracleConfig>,
    pub pause: Option<PauseMode>,
}

/// New lower thresholds waiting for their time.
#[cw_serde]
pub struct PendingThresholds {
    pub liq_threshold_bps: u16,
    pub open_threshold_bps: u16,
    pub at: Timestamp,
}

#[cw_serde]
pub struct PendingSigners {
    pub signers: Vec<Binary>,
    pub threshold: u8,
    pub at: Timestamp,
}

/// Internal accounting. The bank balance never enters any share price.
#[cw_serde]
pub struct Market {
    /// Debt coin that is free in the market.
    pub cash: Uint128,
    pub scaled_debt: Uint128,
    /// Debt of one scaled unit, times 1e18.
    pub index: Uint128,
    pub accrued_at: Timestamp,
    /// Interest owed to the treasury.
    pub reserves: Uint128,
    pub shares: Uint128,
    pub collateral: Uint128,
    /// Written-off debt, for statistics.
    pub bad_debt: Uint128,
}

#[cw_serde]
pub struct RateMark {
    /// Highest accepted hub rate: the floor. Only `AcceptRate` lowers it.
    pub num: Uint128,
    pub den: Uint128,
    /// A rate at most about a day old: the base of the upward guard.
    pub anchor_num: Uint128,
    pub anchor_den: Uint128,
    pub anchor_time: Timestamp,
}

#[cw_serde]
pub struct PriceMark {
    /// Last accepted oracle price and the time of its oldest signature.
    pub price: Uint128,
    pub signed_at: u64,
    /// Base of the jump guard.
    pub anchor_price: Uint128,
    pub anchor_time: Timestamp,
}

#[cw_serde]
#[derive(Default)]
pub struct Position {
    pub collateral: Uint128,
    pub scaled_debt: Uint128,
}

/// A liquidation waiting for the swap's reply. While it exists no other message is accepted.
#[cw_serde]
pub struct Pending {
    pub liquidator: Addr,
    pub repay: Uint128,
    pub min_out: Uint128,
    /// Debt coin balance before the swap.
    pub before: Uint128,
}

pub const CONFIG: Item<Config> = Item::new("config");
pub const MARKET: Item<Market> = Item::new("market");
pub const RATE_MARK: Item<RateMark> = Item::new("rate_mark");
pub const PRICE_MARK: Item<PriceMark> = Item::new("price_mark");
pub const PENDING_THRESHOLDS: Item<PendingThresholds> = Item::new("pending_thresholds");
pub const PENDING_SIGNERS: Item<PendingSigners> = Item::new("pending_signers");
pub const LIQUIDATIONS_FROM: Item<Timestamp> = Item::new("liquidations_from");
pub const PENDING: Item<Pending> = Item::new("pending");
pub const POSITIONS: Map<&Addr, Position> = Map::new("positions");
pub const SHARES: Map<&Addr, Uint128> = Map::new("shares");
/// (contract name, version) that last wrote the state.
pub const CONTRACT_INFO: Item<(String, String)> = Item::new("contract_info");
