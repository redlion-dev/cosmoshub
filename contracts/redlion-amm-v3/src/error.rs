use cosmwasm_std::{OverflowError, StdError, Uint128};
use thiserror::Error;

use crate::math::MathError;

#[derive(Error, Debug, PartialEq)]
pub enum ContractError {
    #[error("{0}")]
    Std(#[from] StdError),

    #[error("{0}")]
    Overflow(#[from] OverflowError),

    #[error("{0}")]
    Math(#[from] MathError),

    #[error("unauthorized")]
    Unauthorized {},

    #[error("paused; withdrawing and collecting still work")]
    Paused {},

    #[error("the deposit would lift the {denom} balance to {after}, over the cap of {max}")]
    CapExceeded {
        denom: String,
        max: Uint128,
        after: Uint128,
    },

    #[error("cannot migrate from a different contract or a newer version")]
    WrongMigration {},

    #[error("this message takes no funds")]
    UnexpectedFunds {},

    #[error("attach {expected}")]
    WrongFunds { expected: String },

    #[error("amount is too small, the result would be zero")]
    ZeroAmount {},

    #[error("would get {got}, below the requested minimum {min}")]
    Slippage { got: Uint128, min: Uint128 },

    #[error("not enough liquidity in the pool for this swap")]
    NoLiquidity {},

    #[error("a route has 1 to 3 different pools")]
    BadRoute {},

    #[error("the contract cannot be the receiver")]
    BadReceiver {},

    #[error("the swap would pass more than {max} price ranges; make it smaller")]
    TooManyTicks { max: u32 },

    #[error("no pool {pool_id}")]
    NoSuchPool { pool_id: u64 },

    #[error("no position {position_id}")]
    NoSuchPosition { position_id: u64 },

    #[error("the range must run from a lower to a higher tick, both multiples of {spacing}")]
    BadRange { spacing: u16 },

    #[error("too much liquidity on one tick")]
    TickFull {},

    #[error("the position holds {have} liquidity")]
    NotEnoughLiquidity { have: Uint128 },

    #[error("a position must be worth at least {min}; to leave, withdraw all of it")]
    PositionTooSmall { min: String },

    #[error("{denom} does not exist on this chain")]
    UnknownDenom { denom: String },

    #[error("no order {order_id}")]
    NoSuchOrder { order_id: u64 },

    #[error("the price of the order is already reached; a sell order goes above the current price, a buy order below")]
    OrderPrice {},

    #[error("an order must be worth at least {min}")]
    OrderTooSmall { min: String },

    #[error("order {order_id} is filled; claim it")]
    OrderFilled { order_id: u64 },

    #[error("order {order_id} is not filled yet")]
    OrderNotFilled { order_id: u64 },

    #[error("claim 1 to {max} orders at once")]
    BadClaim { max: usize },

    #[error("rewards cannot be added in {denom}")]
    RewardDenomNotAllowed { denom: String },

    #[error("a reward program needs at least {min}")]
    IncentiveTooSmall { min: String },

    #[error("a reward program runs from {min} to {max} seconds")]
    BadDuration { min: u64, max: u64 },

    #[error("a pool pays rewards in at most {max} coins")]
    TooManyRewards { max: usize },

    #[error("a pool has at most {max} reward programs running")]
    TooManyPrograms { max: usize },

    #[error("no ended program {program_id} with anything to take back")]
    NoSuchProgram { program_id: u64 },

    #[error("program {program_id} is still running")]
    ProgramRunning { program_id: u64 },

    #[error("invalid config: {reason}")]
    InvalidConfig { reason: String },
}
