//! Pure constant product arithmetic. Every rounding favours the pool, so `sqrt(x * y) / shares` never falls.

use cosmwasm_std::{Isqrt, StdError, Uint128, Uint256, Uint512};

use crate::error::ContractError;

pub const BPS: u128 = 10_000;

fn overflow() -> ContractError {
    ContractError::Std(StdError::generic_err("amount overflow"))
}

fn narrow(v: Uint256) -> Result<Uint128, ContractError> {
    Uint128::try_from(v).map_err(|_| overflow())
}

/// floor(a * b / d), d > 0.
pub fn mul_div(a: Uint128, b: Uint128, d: Uint128) -> Result<Uint128, ContractError> {
    narrow(a.full_mul(b) / Uint256::from(d))
}

/// ceil(a * b / d), d > 0.
pub fn mul_div_ceil(a: Uint128, b: Uint128, d: Uint128) -> Result<Uint128, ContractError> {
    let n = a.full_mul(b);
    let d = Uint256::from(d);
    let q = n / d;
    narrow(if q * d == n { q } else { q + Uint256::one() })
}

/// floor(sqrt(a * b)).
pub fn geometric_mean(a: Uint128, b: Uint128) -> Result<Uint128, ContractError> {
    narrow(a.full_mul(b).isqrt())
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Quote {
    pub out: Uint128,
    /// In the coin paid in, including the protocol part.
    pub fee: Uint128,
    /// Part of the fee that leaves the pool.
    pub protocol: Uint128,
}

/// Swap `amount` into a pool holding `reserve_in` and `reserve_out`.
pub fn quote(
    reserve_in: Uint128,
    reserve_out: Uint128,
    amount: Uint128,
    fee_bps: u16,
    protocol_share_bps: u16,
) -> Result<Quote, ContractError> {
    let fee = mul_div_ceil(amount, Uint128::new(fee_bps.into()), Uint128::new(BPS))?;
    let net = amount.checked_sub(fee)?;
    let protocol = mul_div(fee, Uint128::new(protocol_share_bps.into()), Uint128::new(BPS))?;
    let out = if net.is_zero() {
        Uint128::zero()
    } else {
        mul_div(reserve_out, net, reserve_in.checked_add(net)?)?
    };
    Ok(Quote { out, fee, protocol })
}

/// How much of a one-sided deposit `amount` to swap, so that what is left and what comes out are in the
/// proportion of the pool after the swap. With `g = 1 - fee`, `k = 1 - fee * protocol_share` and the
/// reserve `x` of the deposited coin it is the positive root of `g*k*s^2 + (g+1)*x*s - amount*x = 0`.
pub fn swap_part(
    reserve_in: Uint128,
    amount: Uint128,
    fee_bps: u16,
    protocol_share_bps: u16,
) -> Result<Uint128, ContractError> {
    let bps = Uint512::from(BPS);
    let x = Uint512::from(reserve_in);
    let g = Uint512::from(BPS - u128::from(fee_bps)); // g * BPS
    let k = bps * bps - Uint512::from(u128::from(fee_bps) * u128::from(protocol_share_bps)); // k * BPS^2
    // the whole equation times BPS^3
    let a = g * k;
    let b = (g + bps) * bps * bps * x;
    let c = Uint512::from(amount) * x * bps * bps * bps;
    let root = (b * b + Uint512::from(4u128) * a * c).isqrt();
    let s = (root - b) / (Uint512::from(2u128) * a);
    Ok(Uint128::try_from(s).map_err(|_| overflow())?.min(amount))
}
