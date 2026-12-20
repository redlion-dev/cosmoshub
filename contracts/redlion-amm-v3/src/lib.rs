//! Concentrated liquidity pools: positions over price ranges and swaps across them. Pause, caps and migration as in the constant
//! product contract.

pub mod contract;
pub mod error;
pub mod math;
pub mod msg;
mod orders;
mod rewards;
pub mod state;
mod swap;

#[cfg(test)]
mod tests;

pub use crate::error::ContractError;
