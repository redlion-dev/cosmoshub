//! Fee wrapper for the USDC route between the Cosmos Hub and Injective.
//!
//! Inbound (Injective to the Hub): the sender on Injective makes an ordinary IBC transfer to this contract with a memo
//! that names the real receiver. The Hub calls `ibc_destination_callback`; the contract pays the receiver and the treasury.
//! Outbound (the Hub to Injective): the user calls `Send`; the contract takes the fee after the transfer succeeded
//! (`ibc_source_callback`) and gives everything back when it fails or times out.
pub mod contract;
pub mod error;
pub mod msg;
pub mod state;

#[cfg(test)]
mod tests;

pub use crate::error::ContractError;
