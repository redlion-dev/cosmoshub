use cosmwasm_schema::cw_serde;
use cosmwasm_std::{Addr, Coin, Int128, Timestamp, Uint128, Uint256};
use cw_storage_plus::{Item, Map};

pub const FEE_FLOOR_BPS: u16 = 1;
pub const FEE_CEIL_BPS: u16 = 1_000;
pub const MAX_TIERS: usize = 10;
pub const MAX_TICK_SPACING: u16 = 1_000;
pub const PROTOCOL_SHARE_CEIL_BPS: u16 = 2_000;

/// Longest swap route.
pub const MAX_HOPS: usize = 3;
/// Most ticks one swap may pass over its whole route; bounds the gas. About 2.85M gas at the limit
/// (`scripts/dev/measure-amm-v3-gas.py`); about 4.0M when nearly every one of them also fills a limit order.
pub const MAX_CROSSINGS: u32 = 300;
/// Most orders one `ClaimOrders` may name.
pub const MAX_CLAIMS: usize = 30;
/// Fixed point of the cumulative prices.
pub const PRICE_SCALE: u128 = 1_000_000_000_000_000_000;

pub const CONTRACT_NAME: &str = "redlion-amm-v3";

/// Most coins one pool can pay rewards in, over its whole life.
pub const MAX_REWARD_DENOMS: usize = 3;
/// Most reward programs running in one pool at once.
pub const MAX_PROGRAMS: usize = 8;
pub const MIN_DURATION: u64 = 7 * 86_400;
pub const MAX_DURATION: u64 = 90 * 86_400;
/// Fixed point of a program's coins per second.
pub const REWARD_SCALE: u128 = 1_000_000_000_000_000_000;

/// A swap fee a new pool may have, with the grid its ranges are set on.
#[cw_serde]
#[derive(Copy)]
pub struct FeeTier {
    pub fee_bps: u16,
    pub tick_spacing: u16,
}

#[cw_serde]
pub struct Config {
    pub admin: Addr,
    pub pending_admin: Option<Addr>,
    pub treasury: Addr,
    /// Whether others than the admin may create pools.
    pub public_creation: bool,
    /// What a non-admin creator pays to the treasury.
    pub creation_fee: Coin,
    pub fee_tiers: Vec<FeeTier>,
    /// Protocol share of the swap fee that new pools start with.
    pub protocol_share_bps: u16,
    /// Smallest position in a pool that holds this coin, counted in it at the pool price. Pools without the
    /// coin have no minimum.
    pub min_position: Coin,
    /// Stops every pool; withdrawing and collecting still work.
    pub paused: bool,
}

#[cw_serde]
pub struct Pool {
    pub denom0: String,
    pub denom1: String,
    /// `None` is a pool of the admin.
    pub creator: Option<Addr>,
    pub fee_bps: u16,
    pub tick_spacing: u16,
    pub protocol_share_bps: u16,
    /// Square root of the price of coin0 in coin1, Q64.96.
    pub sqrt_price: Uint256,
    pub tick: i32,
    /// Liquidity of the positions whose range holds the price.
    pub liquidity: Uint128,
    /// Fees earned by one unit of liquidity since the start, Q128 (wrapping).
    pub fee_growth0: Uint256,
    pub fee_growth1: Uint256,
    /// Coins that belong to this pool. The bank balance of the contract (shared by all pools) is never used.
    pub balance0: Uint128,
    pub balance1: Uint128,
    /// Sums of everything swapped in and of all fees, per coin, for statistics.
    pub volume0: Uint128,
    pub volume1: Uint128,
    pub fees0: Uint128,
    pub fees1: Uint128,
    /// Caps on the balances; they limit new deposits only.
    pub max_reserve0: Uint128,
    pub max_reserve1: Uint128,
    pub paused: bool,
    /// The coins this pool pays rewards in. Absent from pools without rewards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rewards: Vec<RewardSlot>,
    /// Up to when the rewards are counted, in seconds. Not written while there are none, so that such a
    /// record stays as the version before wrote it.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub reward_time: u64,
}

fn is_zero(v: &u64) -> bool {
    *v == 0
}

#[cw_serde]
pub struct RewardSlot {
    pub denom: String,
    /// Reward earned by one unit of liquidity, Q128 (wrapping).
    pub growth: Uint256,
    /// Coins added to programs and not paid out. They are not part of the pool balances.
    pub held: Uint128,
}

/// Coins paid out evenly from `start` to `end`.
#[cw_serde]
pub struct Program {
    pub id: u64,
    pub funder: Addr,
    pub slot: u8,
    pub total: Uint128,
    /// Coins per second, times `REWARD_SCALE`.
    pub rate: Uint256,
    pub start: u64,
    pub end: u64,
    /// What was emitted while no liquidity was active; goes back to the funder.
    pub idle: Uint128,
}

/// The reward side of a position in one slot.
#[cw_serde]
#[derive(Default)]
pub struct RewardMark {
    /// Reward growth inside the range when last counted.
    pub inside: Uint256,
    /// Counted and not yet paid out.
    pub owed: Uint128,
}

/// Time-weighted price accumulators (wrapping). A time-weighted average is the difference of two readings
/// over the time between them.
#[cw_serde]
pub struct Oracle {
    pub price0_cumulative: Uint256,
    pub price1_cumulative: Uint256,
    pub time: Timestamp,
}

/// A price at which some positions start or end.
#[cw_serde]
#[derive(Default)]
pub struct Tick {
    /// Liquidity of all positions touching this tick.
    pub liquidity_gross: Uint128,
    /// Added to the active liquidity when the price crosses upwards.
    pub liquidity_net: Int128,
    /// Fee growth on the other side of this tick from the price (wrapping).
    pub fee_outside0: Uint256,
    pub fee_outside1: Uint256,
    /// The same for the rewards, one value per slot of the pool; missing is zero.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reward_outside: Vec<Uint256>,
    /// The open lot of limit orders selling coin0 that is filled when the price reaches this tick from below.
    /// Absent from ticks without orders, so their records look as before the orders existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sell0: Option<u64>,
    /// The same for coin1, filled when the price reaches this tick from above.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sell1: Option<u64>,
}

/// Limit orders at one grid step and side; they are filled together.
#[cw_serde]
pub struct Lot {
    pub pool_id: u64,
    pub lower_tick: i32,
    pub sell0: bool,
    /// Sum of the orders not yet cancelled or claimed.
    pub liquidity: Uint128,
    pub filled: Option<Fill>,
}

#[cw_serde]
pub struct Fill {
    /// Coins the orders bought and have not claimed. They are not part of the pool balance any more.
    pub amount: Uint128,
    /// Fee growth inside the step when it was filled.
    pub fee_inside0: Uint256,
    pub fee_inside1: Uint256,
    /// Reward growth inside the step when it was filled.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reward_inside: Vec<Uint256>,
}

#[cw_serde]
pub struct LimitOrder {
    pub owner: Addr,
    pub lot_id: u64,
    pub liquidity: Uint128,
    /// Coins the order sells.
    pub amount: Uint128,
    /// Fee growth inside the step when the order was placed.
    pub fee_inside0: Uint256,
    pub fee_inside1: Uint256,
    /// The same for the rewards.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reward_inside: Vec<Uint256>,
}

#[cw_serde]
pub struct OrderConfig {
    /// Smallest order in a pool that holds this coin, counted in it at the pool price.
    pub min_order: Coin,
    /// Lets anyone claim a filled order; the coins still go to its owner only.
    pub auto_claim: bool,
}

#[cw_serde]
pub struct Position {
    pub owner: Addr,
    pub pool_id: u64,
    pub lower_tick: i32,
    pub upper_tick: i32,
    pub liquidity: Uint128,
    /// Fee growth inside the range when the fees were last counted.
    pub fee_inside0: Uint256,
    pub fee_inside1: Uint256,
    /// Fees counted and not yet paid out.
    pub owed0: Uint128,
    pub owed1: Uint128,
    /// One entry per reward slot of the pool.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rewards: Vec<RewardMark>,
}

pub const CONFIG: Item<Config> = Item::new("config");
pub const NEXT_POOL: Item<u64> = Item::new("next_pool");
pub const NEXT_POSITION: Item<u64> = Item::new("next_position");
pub const POOLS: Map<u64, Pool> = Map::new("pools");
/// Keys sort by pool and then tick, so the next tick in use is one step of a range query.
pub const TICKS: Map<(u64, i32), Tick> = Map::new("ticks");
pub const ORACLES: Map<u64, Oracle> = Map::new("oracles");
pub const POSITIONS: Map<u64, Position> = Map::new("positions");
pub const OWNED: Map<(&Addr, u64), bool> = Map::new("owned");
pub const ORDER_CONFIG: Item<OrderConfig> = Item::new("order_config");
pub const NEXT_LOT: Item<u64> = Item::new("next_lot");
pub const NEXT_ORDER: Item<u64> = Item::new("next_order");
pub const LOTS: Map<u64, Lot> = Map::new("lots");
pub const ORDERS: Map<u64, LimitOrder> = Map::new("orders");
pub const OWNED_ORDERS: Map<(&Addr, u64), bool> = Map::new("owned_orders");
/// Coins programs may be added in, with the smallest amount of one program.
pub const REWARD_DENOMS: Map<&str, Uint128> = Map::new("reward_denoms");
pub const NEXT_PROGRAM: Item<u64> = Item::new("next_program");
/// The running programs of a pool, one record.
pub const PROGRAMS: Map<u64, Vec<Program>> = Map::new("programs");
/// Ended programs that still hold something for their funder, by pool and program.
pub const ENDED_PROGRAMS: Map<(u64, u64), Program> = Map::new("ended_programs");
/// Rewards that left their pool for their owner and wait to be sent, by owner and coin.
pub const REWARD_CREDITS: Map<(&Addr, &str), Uint128> = Map::new("reward_credits");
/// (contract name, version) that last wrote the state.
pub const CONTRACT_INFO: Item<(String, String)> = Item::new("contract_info");
