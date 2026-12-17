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

    #[error("invalid config: {reason}")]
    InvalidConfig { reason: String },
}
