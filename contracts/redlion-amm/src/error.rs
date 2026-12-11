use cosmwasm_std::{OverflowError, StdError, Uint128};
use thiserror::Error;

#[derive(Error, Debug, PartialEq)]
pub enum ContractError {
    #[error("{0}")]
    Std(#[from] StdError),

    #[error("{0}")]
    Overflow(#[from] OverflowError),

    #[error("unauthorized")]
    Unauthorized {},

    #[error("pool is paused; withdrawing both coins still works")]
    Paused {},

    #[error("this message takes no funds")]
    UnexpectedFunds {},

    #[error("attach {expected}")]
    WrongFunds { expected: String },

    #[error("amount is too small, the result would be zero")]
    ZeroAmount {},

    #[error("the pool has no liquidity to swap against; to withdraw, receive both coins")]
    NoLiquidity {},

    #[error("would receive {got}, below the requested minimum {min}")]
    Slippage { got: Uint128, min: Uint128 },

    #[error("not enough shares: have {have}")]
    InsufficientShares { have: Uint128 },

    #[error("the first deposit needs both coins, at least {min} of each")]
    FirstDepositTooSmall { min: Uint128 },

    #[error("the deposit would lift the {denom} reserve to {after}, over the cap of {max}")]
    CapExceeded { denom: String, max: Uint128, after: Uint128 },

    #[error("no pool {pool_id}")]
    NoSuchPool { pool_id: u64 },

    #[error("the contract cannot be the receiver")]
    BadReceiver {},

    #[error("a route has 1 to 3 different pools")]
    BadRoute {},

    #[error("{denom} does not exist on this chain")]
    UnknownDenom { denom: String },

    #[error("invalid config: {reason}")]
    InvalidConfig { reason: String },

    #[error("cannot migrate from a different contract or a newer version")]
    WrongMigration {},
}
