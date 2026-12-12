use cosmwasm_std::{OverflowError, StdError, Uint128, VerificationError};
use thiserror::Error;

#[derive(Error, Debug, PartialEq)]
pub enum ContractError {
    #[error("{0}")]
    Std(#[from] StdError),

    #[error("{0}")]
    Overflow(#[from] OverflowError),

    #[error("{0}")]
    Verification(#[from] VerificationError),

    #[error("unauthorized")]
    Unauthorized {},

    #[error("paused; repaying, adding collateral and withdrawing still work")]
    Paused {},

    #[error("this message takes no funds")]
    UnexpectedFunds {},

    #[error("attach exactly one coin: {expected}")]
    WrongFunds { expected: String },

    #[error("{denom} is not listed")]
    UnknownAsset { denom: String },

    #[error("{denom} is already listed")]
    AlreadyListed { denom: String },

    #[error("{denom} cannot be used as collateral")]
    NotCollateral { denom: String },

    #[error("{denom} cannot be borrowed")]
    NotBorrowable { denom: String },

    #[error("a coin cannot be both collateral and debt of one account")]
    SameCoin {},

    #[error("an account holds at most {max} different coins")]
    TooManyCoins { max: u32 },

    #[error("amount is too small, the result would be zero")]
    ZeroAmount {},

    #[error("would receive {got}, below the requested minimum {min}")]
    Slippage { got: Uint128, min: Uint128 },

    #[error("not enough shares: have {have}")]
    InsufficientShares { have: Uint128 },

    #[error("the first supply must be at least {min}")]
    FirstSupplyTooSmall { min: Uint128 },

    #[error("the pool lost all its value; nothing can be supplied to it")]
    Wiped {},

    #[error("over the {what} cap of {max}")]
    CapExceeded { what: String, max: Uint128 },

    #[error("only {cash} is free now")]
    NotEnoughCash { cash: Uint128 },

    #[error("not enough collateral: have {have}")]
    InsufficientCollateral { have: Uint128 },

    #[error("the debt would be above what the collateral allows")]
    LtvTooHigh {},

    #[error("a debt must be zero or at least {min}")]
    DebtTooSmall { min: Uint128 },

    #[error("there is no such debt")]
    NoDebt {},

    #[error("the account is not liquidatable for this sender")]
    Healthy {},

    #[error("the collateral no longer covers the debt: only the keeper may liquidate")]
    KeeperOnly {},

    #[error("liquidations open again at {at}")]
    LiquidationGrace { at: u64 },

    #[error("no swap route is configured")]
    NoSwapRoute {},

    #[error("not possible now: {reason}")]
    Blocked { reason: String },

    #[error("price: {reason}")]
    BadPrice { reason: String },

    #[error("the contract is in the middle of a liquidation")]
    Busy {},

    #[error("invalid config: {reason}")]
    InvalidConfig { reason: String },

    #[error("cannot migrate from a different contract or a newer version")]
    WrongMigration {},
}
