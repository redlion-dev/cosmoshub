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

    /// Attach exactly one coin: a limit order selling it over the grid step that starts at `lower_tick`. A sell
    /// of coin0 goes above the price, a sell of coin1 below it.
    PlaceOrder {
        pool_id: u64,
        lower_tick: i32,
    },
    /// Returns what an order that is not filled holds now, with its fees.
    CancelOrder {
        order_id: u64,
    },
    /// Pays filled orders to their owners.
    ClaimOrders {
        order_ids: Vec<u64>,
    },

    /// Attach exactly one allowed coin: it is paid out evenly over `duration_secs` to the liquidity of the
    /// pool that is active at the price. It cannot be taken back.
    AddIncentive {
        pool_id: u64,
        duration_secs: u64,
    },
    /// After a program ended: what it emitted while no liquidity was active goes back to its funder.
    ReclaimIncentive {
        pool_id: u64,
        program_id: u64,
    },

    /// Sends the sender's rewards that positions and orders have set aside: all of them, or those in
    /// `denoms`. Withdrawing, collecting, cancelling and claiming only set rewards aside, so that a reward
    /// coin the bank refuses to move cannot hold back anything else.
    ClaimRewards {
        denoms: Option<Vec<String>>,
    },

    // --- admin ---
    /// Allows reward programs in a coin, with the smallest amount of one.
    SetRewardDenom {
        denom: String,
        min_amount: Uint128,
    },
    RemoveRewardDenom {
        denom: String,
    },
    UpdateOrderConfig {
        min_order: Option<Coin>,
        auto_claim: Option<bool>,
    },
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
    #[returns(crate::state::OrderConfig)]
    OrderConfig {},
    #[returns(OrderResponse)]
    Order { order_id: u64 },
    #[returns(Vec<OrderResponse>)]
    Orders {
        owner: String,
        start_after: Option<u64>,
        limit: Option<u32>,
    },
    /// What `PlaceOrder` with this coin would take and what it buys when filled, without fees. Fails where the
    /// message would.
    #[returns(SimulateOrderResponse)]
    SimulateOrder {
        pool_id: u64,
        lower_tick: i32,
        denom: String,
        amount: Uint128,
    },
    /// Running reward programs of a pool and ended ones with something left for their funder (paged by
    /// `ended_after`). A program that ended with nothing idle has nothing left to act on and is in neither
    /// list.
    #[returns(IncentivesResponse)]
    Incentives {
        pool_id: u64,
        ended_after: Option<u64>,
        limit: Option<u32>,
    },
    #[returns(Vec<RewardDenomResponse>)]
    RewardDenoms {},
    /// Rewards set aside for `owner` and not yet sent.
    #[returns(Vec<Coin>)]
    RewardBalance { owner: String },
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
    /// Rewards earned and not yet set aside, counted up to now.
    pub rewards: Vec<Coin>,
}

#[cw_serde]
pub struct OrderResponse {
    pub order_id: u64,
    pub pool_id: u64,
    pub owner: cosmwasm_std::Addr,
    pub lower_tick: i32,
    pub upper_tick: i32,
    /// The coin the order sells, how much of it, and what that buys when filled (without fees).
    pub sell: String,
    pub amount: Uint128,
    pub receive: Uint128,
    pub filled: bool,
    /// What cancelling (or claiming, once filled) would pay now, without the fees.
    pub amount0: Uint128,
    pub amount1: Uint128,
    pub fees0: Uint128,
    pub fees1: Uint128,
    pub rewards: Vec<Coin>,
}

#[cw_serde]
pub struct IncentivesResponse {
    pub running: Vec<ProgramResponse>,
    pub ended: Vec<ProgramResponse>,
}

#[cw_serde]
pub struct ProgramResponse {
    pub program_id: u64,
    pub funder: cosmwasm_std::Addr,
    /// The whole amount the program was given.
    pub reward: Coin,
    pub start: u64,
    pub end: u64,
    /// Emitted so far while no liquidity was active.
    pub idle: Uint128,
}

#[cw_serde]
pub struct RewardDenomResponse {
    pub denom: String,
    pub min_amount: Uint128,
}

#[cw_serde]
pub struct SimulateOrderResponse {
    pub amount: Uint128,
    pub receive: Uint128,
}

#[cw_serde]
pub struct AddResponse {
    pub liquidity: Uint128,
    pub amount0: Uint128,
    pub amount1: Uint128,
}
