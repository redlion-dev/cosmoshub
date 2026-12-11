use cosmwasm_schema::cw_serde;
use cosmwasm_std::{Addr, Coin, Timestamp, Uint128, Uint256};
use cw_storage_plus::{Item, Map};

/// Shares the first depositor does not get: they stay in `total_shares` and belong to nobody.
pub const MINIMUM_SHARES: Uint128 = Uint128::new(1_000);
/// Smallest first deposit of each coin (10 units of a 6-decimal coin).
pub const MIN_FIRST_DEPOSIT: Uint128 = Uint128::new(10_000_000);

pub const FEE_FLOOR_BPS: u16 = 1;
pub const FEE_CEIL_BPS: u16 = 1_000;
pub const MAX_TIERS: usize = 10;
/// Longest swap route.
pub const MAX_HOPS: usize = 3;
pub const PROTOCOL_SHARE_CEIL_BPS: u16 = 2_000;
/// Fixed point of the cumulative prices.
pub const PRICE_SCALE: u128 = 1_000_000_000_000_000_000;

pub const CONTRACT_NAME: &str = "redlion-amm";

#[cw_serde]
pub struct Config {
    pub admin: Addr,
    pub pending_admin: Option<Addr>,
    pub treasury: Addr,
    /// Whether others than the admin may create pools.
    pub public_creation: bool,
    /// What a non-admin creator pays to the treasury.
    pub creation_fee: Coin,
    /// Swap fees a non-admin creator may choose from.
    pub fee_tiers: Vec<u16>,
    /// Protocol share of the swap fee that new pools start with.
    pub protocol_share_bps: u16,
    /// Stops every pool; withdrawing both coins still works.
    pub paused: bool,
}

#[cw_serde]
pub struct Pool {
    /// The pair; fixed at creation.
    pub denom0: String,
    pub denom1: String,
    /// Who may make the first deposit (and restart the pool once emptied). `None` is a pool of the admin:
    /// whoever is admin at that time.
    pub creator: Option<Addr>,
    pub fee_bps: u16,
    /// Part of every swap fee sent to the treasury.
    pub protocol_share_bps: u16,
    /// Caps on the reserves; they limit new deposits only.
    pub max_reserve0: Uint128,
    pub max_reserve1: Uint128,
    pub paused: bool,
}

/// Internal accounting of one pool. The bank balance of the contract (shared by all pools) never enters any
/// price, so coins sent to the contract directly change nothing and one pool cannot reach another's coins.
#[cw_serde]
#[derive(Default)]
pub struct Reserves {
    pub reserve0: Uint128,
    pub reserve1: Uint128,
    pub total_shares: Uint128,
    /// Sums of everything swapped in and of all fees, per coin, for statistics.
    pub volume0: Uint128,
    pub volume1: Uint128,
    pub fees0: Uint128,
    pub fees1: Uint128,
}

/// Time-weighted price accumulators (wrapping): `price0` is coin1 per coin0, times `PRICE_SCALE`, times
/// seconds. A time-weighted average is the difference of two readings over the time between them.
#[cw_serde]
pub struct Oracle {
    pub price0_cumulative: Uint256,
    pub price1_cumulative: Uint256,
    pub time: Timestamp,
}

pub const CONFIG: Item<Config> = Item::new("config");
pub const NEXT_ID: Item<u64> = Item::new("next_id");
pub const POOLS: Map<u64, Pool> = Map::new("pools");
pub const RESERVES: Map<u64, Reserves> = Map::new("reserves");
pub const ORACLES: Map<u64, Oracle> = Map::new("oracles");
pub const SHARES: Map<(u64, &Addr), Uint128> = Map::new("shares");
/// (contract name, version) that last wrote the state.
pub const CONTRACT_INFO: Item<(String, String)> = Item::new("contract_info");
