use cosmwasm_schema::{cw_serde, QueryResponses};
use cosmwasm_std::{Coin, Uint128};

use crate::state::{Config, Oracle, Pool, Reserves};

#[cw_serde]
#[serde(deny_unknown_fields)]
pub struct InstantiateMsg {
    pub admin: String,
    pub treasury: String,
    /// Paid by non-admin creators once public creation is on; the amount may be zero.
    pub creation_fee: Coin,
    pub fee_tiers: Vec<u16>,
    pub protocol_share_bps: u16,
}

#[cw_serde]
pub struct MigrateMsg {}

/// What `RemoveLiquidity` pays out.
#[cw_serde]
#[derive(Copy)]
pub enum Receive {
    /// The pro rata part of both reserves. Works in every state.
    Both,
    /// `Both`, then the coin1 part is swapped in the remaining pool.
    Token0,
    /// `Both`, then the coin0 part is swapped in the remaining pool.
    Token1,
}

#[cw_serde]
#[serde(deny_unknown_fields)]
pub enum ExecuteMsg {
    /// New pool for a pair. Several pools for one pair with different fees are allowed.
    CreatePool {
        denom0: String,
        denom1: String,
        fee_bps: u16,
    },
    /// Attach both coins or one of them. The first deposit is the creator's and takes both.
    AddLiquidity { pool_id: u64, min_shares: Uint128 },
    RemoveLiquidity {
        pool_id: u64,
        shares: Uint128,
        receive: Receive,
        min0: Uint128,
        min1: Uint128,
    },
    /// Attach exactly one coin and swap it through the pools of `route` (up to 3); the result goes to
    /// `receiver` (the sender if absent).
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
        fee_tiers: Option<Vec<u16>>,
        protocol_share_bps: Option<u16>,
    },
    UpdatePool {
        pool_id: u64,
        fee_bps: Option<u16>,
        protocol_share_bps: Option<u16>,
        max_reserve0: Option<Uint128>,
        max_reserve1: Option<Uint128>,
    },
    /// All pools, or one.
    Pause { pool_id: Option<u64> },
    Unpause { pool_id: Option<u64> },
    ProposeAdmin { new_admin: String },
    AcceptAdmin {},
}

#[cw_serde]
#[serde(deny_unknown_fields)]
#[derive(QueryResponses)]
pub enum QueryMsg {
    #[returns(Config)]
    Config {},
    #[returns(PoolResponse)]
    Pool { pool_id: u64 },
    #[returns(Vec<PoolResponse>)]
    Pools {
        start_after: Option<u64>,
        limit: Option<u32>,
    },
    #[returns(Uint128)]
    Shares { pool_id: u64, address: String },
    /// Result of `Swap` along `route` with `amount` of `denom` attached.
    #[returns(SwapResponse)]
    Simulate {
        route: Vec<u64>,
        denom: String,
        amount: Uint128,
    },
    #[returns(AddResponse)]
    SimulateAdd {
        pool_id: u64,
        amount0: Uint128,
        amount1: Uint128,
    },
    #[returns(RemoveResponse)]
    SimulateRemove {
        pool_id: u64,
        shares: Uint128,
        receive: Receive,
    },
    /// Cumulative prices up to the current block.
    #[returns(Oracle)]
    Observe { pool_id: u64 },
}

#[cw_serde]
pub struct PoolResponse {
    pub pool_id: u64,
    pub pool: Pool,
    pub reserves: Reserves,
}

#[cw_serde]
pub struct SwapResponse {
    pub out: Coin,
    /// Fee of every step, in the coin paid into it.
    pub fees: Vec<Coin>,
}

#[cw_serde]
pub struct AddResponse {
    pub shares: Uint128,
    pub fee0: Uint128,
    pub fee1: Uint128,
}

#[cw_serde]
pub struct RemoveResponse {
    pub amount0: Uint128,
    pub amount1: Uint128,
    pub fee0: Uint128,
    pub fee1: Uint128,
}
