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

    #[error("attach exactly one coin: {expected}")]
    WrongFunds { expected: String },

    #[error("this message takes no funds")]
    UnexpectedFunds {},

    #[error("the fee {bps} bps is above the limit of {max} bps")]
    FeeTooHigh { bps: u16, max: u16 },

    #[error("the amount is too small: after the fee nothing is left")]
    TooSmall {},

    #[error("not an Injective address: {0}")]
    BadReceiver(String),

    /// The transfer is not for this contract or cannot be served. Returned from the destination callback so that the Hub
    /// writes an error acknowledgement and the sender is refunded on the other chain.
    #[error("cannot serve the transfer: {0}")]
    Inbound(String),

    #[error("the fee {fee} is above the maximum {max} the sender accepted")]
    FeeAboveMax { fee: Uint128, max: Uint128 },

    #[error("the treasury cannot be the contract itself")]
    BadTreasury {},

    #[error("bad configuration: {0}")]
    BadConfig(String),

    #[error("only {held} is held")]
    NotHeld { held: Uint128 },

    #[error("only {free} is free to rescue")]
    NotFree { free: Uint128 },
}
