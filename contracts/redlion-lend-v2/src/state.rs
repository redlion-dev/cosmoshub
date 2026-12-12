use cosmwasm_schema::cw_serde;
use cosmwasm_std::{Addr, Binary, Timestamp, Uint128};
use cw_storage_plus::{Item, Map};

/// Coins one pool can list.
pub const MAX_ASSETS: usize = 16;
/// Different coins one account can have as collateral and debt together.
pub const MAX_ACCOUNT_COINS: usize = 8;
/// Smallest `min_first_supply` an asset can have. A tenth of the first supply stays in the shares and belongs to
/// nobody.
pub const MIN_FIRST_SUPPLY_FLOOR: Uint128 = Uint128::new(1_000);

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
/// A price nobody has used for this long may be taken as the last one in a liquidation by the keeper, for a coin
/// that is neither repaid nor seized: otherwise a coin the oracle stopped signing would shield an account.
pub const SILENT_PRICE_SECS: u64 = 3_600;
/// Such a price is moved this far in the borrower's favour: up for collateral, down for debt.
pub const SILENT_MARGIN_BPS: u16 = 2_000;

pub const CONTRACT_NAME: &str = "redlion-lend-v2";

#[cw_serde]
pub struct RateModel {
    /// Yearly rates in bps at 0%, at `optimal_util_bps` and at 100% utilization.
    pub base_bps: u16,
    pub optimal_util_bps: u16,
    pub optimal_bps: u16,
    pub max_bps: u16,
}

/// How a coin is valued. Fixed when the coin is listed (the band of a stable coin aside).
#[cw_serde]
pub enum PriceKind {
    /// ATOM itself: the signed ATOM price, or the unit of account for an account of ATOM and liATOM only.
    Atom {},
    /// liATOM of this hub: the hub rate times the value of ATOM.
    Liatom { hub: String },
    /// Signed price; outside `target ± band_bps` no new risk is taken.
    Stable { target: Uint128, band_bps: u16 },
    /// Signed price.
    Oracle {},
}

#[cw_serde]
pub struct Asset {
    pub denom: String,
    pub price: PriceKind,
    pub collateral_enabled: bool,
    pub borrow_enabled: bool,
    /// Share of the collateral value that can be borrowed.
    pub max_ltv_bps: u16,
    /// Above this the keeper may liquidate.
    pub liq_threshold_bps: u16,
    /// Above this anybody may.
    pub open_threshold_bps: u16,
    pub bonus_bps: u16,
    pub min_bonus_bps: u16,
    /// Suppliers' coins and locked collateral together.
    pub supply_cap: Uint128,
    /// Whether a borrower may add to collateral they already have when the supply cap is full.
    pub top_up_over_cap: bool,
    pub borrow_cap: Uint128,
    pub min_debt: Uint128,
    pub min_first_supply: Uint128,
    /// Part of the interest that goes to the treasury.
    pub reserve_factor_bps: u16,
    pub rates: RateModel,
    /// No new supply or borrowing of this coin, and it adds nothing to what can be borrowed.
    pub paused: bool,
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
    /// The redlion-amm that liquidations through the swap use.
    pub amm: Option<Addr>,
    /// The only hub a coin may be priced by, set once: whoever named the hub could name the value of its token.
    pub hub: Addr,
    /// The guard of the hub rate, for every liATOM asset.
    pub max_up_bps: u16,
    pub max_down_bps: u16,
    pub oracle: OracleConfig,
    pub pause: Option<PauseMode>,
}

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

/// Internal accounting of one coin. The bank balance never enters any share price; it covers `cash + collateral`.
#[cw_serde]
pub struct Market {
    /// Suppliers' coins that are free.
    pub cash: Uint128,
    pub scaled_debt: Uint128,
    /// Debt of one scaled unit, times 1e18.
    pub index: Uint128,
    pub accrued_at: Timestamp,
    /// Interest owed to the treasury.
    pub reserves: Uint128,
    pub shares: Uint128,
    /// Locked collateral of all accounts. It is never lent.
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
pub struct Account {
    /// (denom, amount) locked.
    pub collateral: Vec<(String, Uint128)>,
    /// (denom, scaled debt).
    pub debts: Vec<(String, Uint128)>,
    /// (denom, amount) of the locked coins that came in above the supply cap: they count against liquidation and
    /// back no borrowing.
    pub over_cap: Vec<(String, Uint128)>,
}

impl Account {
    pub fn locked(&self, denom: &str) -> Uint128 {
        find(&self.collateral, denom)
    }

    pub fn scaled(&self, denom: &str) -> Uint128 {
        find(&self.debts, denom)
    }

    /// What leaves the collateral comes out of the part above the cap first.
    pub fn set_locked(&mut self, denom: &str, amount: Uint128) {
        let gone = self.locked(denom).saturating_sub(amount);
        set(&mut self.collateral, denom, amount);
        let over = self.above_cap(denom).saturating_sub(gone);
        set(&mut self.over_cap, denom, over)
    }

    pub fn above_cap(&self, denom: &str) -> Uint128 {
        find(&self.over_cap, denom)
    }

    pub fn add_above_cap(&mut self, denom: &str, amount: Uint128) {
        let over = self.above_cap(denom).saturating_add(amount).min(self.locked(denom));
        set(&mut self.over_cap, denom, over)
    }

    pub fn set_scaled(&mut self, denom: &str, amount: Uint128) {
        set(&mut self.debts, denom, amount)
    }

    pub fn coins(&self) -> usize {
        self.collateral.len() + self.debts.len()
    }
}

fn find(list: &[(String, Uint128)], denom: &str) -> Uint128 {
    list.iter().find(|(d, _)| d == denom).map(|(_, a)| *a).unwrap_or_default()
}

fn set(list: &mut Vec<(String, Uint128)>, denom: &str, amount: Uint128) {
    match list.iter().position(|(d, _)| d == denom) {
        Some(i) if amount.is_zero() => {
            list.remove(i);
        }
        Some(i) => list[i].1 = amount,
        None if !amount.is_zero() => list.push((denom.to_string(), amount)),
        None => {}
    }
}

/// A liquidation waiting for the swap's reply. While it exists no other message is accepted.
#[cw_serde]
pub struct Pending {
    pub liquidator: Addr,
    pub denom: String,
    pub repay: Uint128,
    pub min_out: Uint128,
    /// Debt coin balance before the swap.
    pub before: Uint128,
}

pub const CONFIG: Item<Config> = Item::new("config");
/// Listed denoms, in the order of listing.
pub const DENOMS: Item<Vec<String>> = Item::new("denoms");
pub const ASSETS: Map<&str, Asset> = Map::new("assets");
pub const MARKETS: Map<&str, Market> = Map::new("markets");
pub const RATE_MARKS: Map<&str, RateMark> = Map::new("rate_marks");
pub const PRICE_MARKS: Map<&str, PriceMark> = Map::new("price_marks");
pub const PENDING_THRESHOLDS: Map<&str, PendingThresholds> = Map::new("pending_thresholds");
pub const PENDING_SIGNERS: Item<PendingSigners> = Item::new("pending_signers");
/// (collateral, debt) → pools of the swap.
pub const ROUTES: Map<(&str, &str), Vec<u64>> = Map::new("routes");
pub const LIQUIDATIONS_FROM: Item<Timestamp> = Item::new("liquidations_from");
pub const PENDING: Item<Pending> = Item::new("pending");
pub const ACCOUNTS: Map<&Addr, Account> = Map::new("accounts");
pub const SHARES: Map<(&Addr, &str), Uint128> = Map::new("shares");
/// (contract name, version) that last wrote the state.
pub const CONTRACT_INFO: Item<(String, String)> = Item::new("contract_info");
