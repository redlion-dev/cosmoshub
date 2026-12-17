use cosmwasm_schema::{cw_serde, QueryResponses};
use cosmwasm_std::{Coin, Int128, Uint128, Uint256};

use crate::state::{FeeTier, Pool, Position};

#[cw_serde]
#[serde(deny_unknown_fields)]
pub struct InstantiateMsg {
    pub admin: String,
    pub treasury: String,
    pub public_creation: bool,
    pub creation_fee: Coin,
    pub fee_tiers: Vec<FeeTier>,
    pub protocol_share_bps: u16,
    pub min_position: Coin,
}

#[cw_serde]
#[serde(deny_unknown_fields)]
pub struct MigrateMsg {}

#[cw_serde]
#[serde(deny_unknown_fields)]
pub enum ExecuteMsg {
    /// New pool for a pair at a starting price. The admin creates for free, others pay the creation fee.
    CreatePool {
        denom0: String,
        denom1: String,
        fee_bps: u16,
        sqrt_price: Uint256,
    },
    /// Attach the coins of the pool (one is enough for a range away from the price). What the range does not
    /// take comes back. `min0` and `min1` are the least the position must take.
    OpenPosition {
        pool_id: u64,
        lower_tick: i32,
        upper_tick: i32,
        min0: Uint128,
        min1: Uint128,
    },
    Increase {
        position_id: u64,
        min0: Uint128,
        min1: Uint128,
    },
    /// Pays out the coins of `liquidity` and all fees of the position. `min0` and `min1` are about the coins,
    /// without the fees.
    Decrease {
        position_id: u64,
        liquidity: Uint128,
        min0: Uint128,
        min1: Uint128,
    },
    /// The fees only.
    Collect {
        position_id: u64,
    },

    /// Attach exactly one coin and swap it through the pools of `route` (up to 3); the result goes to
    /// `receiver` (the sender if absent). The same message as in the constant product contract.
    Swap {
        route: Vec<u64>,
        min_out: Uint128,
        receiver: Option<String>,
    },

    // --- admin ---
    UpdateConfig {
        treasury: Option<String>,
        public_creation: Option<bool>,
        creation_fee: Option<Coin>,
        fee_tiers: Option<Vec<FeeTier>>,
        protocol_share_bps: Option<u16>,
        min_position: Option<Coin>,
    },
    UpdatePool {
        pool_id: u64,
        fee_bps: Option<u16>,
        protocol_share_bps: Option<u16>,
        max_reserve0: Option<Uint128>,
        max_reserve1: Option<Uint128>,
    },
    /// All pools, or one.
    Pause {
        pool_id: Option<u64>,
    },
    Unpause {
        pool_id: Option<u64>,
    },
    ProposeAdmin {
        new_admin: String,
    },
    AcceptAdmin {},
}

#[cw_serde]
#[serde(deny_unknown_fields)]
#[derive(QueryResponses)]
pub enum QueryMsg {
    #[returns(crate::state::Config)]
    Config {},
    #[returns(PoolResponse)]
    Pool { pool_id: u64 },
    #[returns(Vec<PoolResponse>)]
    Pools {
        start_after: Option<u64>,
        limit: Option<u32>,
    },
    #[returns(PositionResponse)]
    Position { position_id: u64 },
    #[returns(Vec<PositionResponse>)]
    Positions {
        owner: String,
        start_after: Option<u64>,
        limit: Option<u32>,
    },
    /// What `OpenPosition` with these coins would take, or `Increase` of `position_id` (whose range must be
    /// the one asked about). Fails where the message would: pause, cap, smallest size, full tick.
    #[returns(AddResponse)]
    SimulateAdd {
        pool_id: u64,
        position_id: Option<u64>,
        lower_tick: i32,
        upper_tick: i32,
        amount0: Uint128,
        amount1: Uint128,
    },
    /// Result of `Swap` along `route` with `amount` of `denom` attached.
    #[returns(SwapResponse)]
    Simulate {
        route: Vec<u64>,
        denom: String,
        amount: Uint128,
    },
    /// Cumulative prices up to the current block.
    #[returns(crate::state::Oracle)]
    Observe { pool_id: u64 },
    /// Ticks where positions start or end, upwards; for drawing the liquidity of a pool.
    #[returns(Vec<TickResponse>)]
    Ticks {
        pool_id: u64,
        start_after: Option<i32>,
        limit: Option<u32>,
    },
}

#[cw_serde]
pub struct SwapResponse {
    pub out: Coin,
    /// Fee of every step, in the coin paid into it.
    pub fees: Vec<Coin>,
}

#[cw_serde]
pub struct TickResponse {
    pub tick: i32,
    pub liquidity_gross: Uint128,
    pub liquidity_net: Int128,
}

#[cw_serde]
pub struct PoolResponse {
    pub pool_id: u64,
    pub pool: Pool,
}

#[cw_serde]
pub struct PositionResponse {
    pub position_id: u64,
    pub position: Position,
    /// What withdrawing all of it would pay now, without the fees.
    pub amount0: Uint128,
    pub amount1: Uint128,
    /// Fees not yet paid out, counted up to now.
    pub fees0: Uint128,
    pub fees1: Uint128,
}

#[cw_serde]
pub struct AddResponse {
    pub liquidity: Uint128,
    pub amount0: Uint128,
    pub amount1: Uint128,
}
