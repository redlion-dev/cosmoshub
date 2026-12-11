//! Pure arithmetic. Every rounding favours the market.

use cosmwasm_std::{StdError, Uint128, Uint512};

use crate::error::ContractError;
use crate::state::RateModel;

pub const BPS: u128 = 10_000;
/// Fixed point of the borrow index and of oracle prices.
pub const ONE: u128 = 1_000_000_000_000_000_000;
pub const YEAR: u128 = 31_536_000;

/// product(num) / product(den). Up to four u128 factors fit in 512 bits.
pub fn ratio(num: &[u128], den: &[u128], round_up: bool) -> Result<Uint128, ContractError> {
    debug_assert!(num.len() <= 4 && den.len() <= 4);
    let product = |f: &[u128]| f.iter().fold(Uint512::one(), |a, x| a * Uint512::from(*x));
    let (n, d) = (product(num), product(den));
    if d.is_zero() {
        return Err(StdError::generic_err("division by zero").into());
    }
    let mut q = n / d;
    if round_up && q * d != n {
        q += Uint512::one();
    }
    Uint128::try_from(q).map_err(|_| StdError::generic_err("amount overflow").into())
}

pub fn greater(left: &[u128], right: &[u128]) -> bool {
    let product = |f: &[u128]| f.iter().fold(Uint512::one(), |a, x| a * Uint512::from(*x));
    product(left) > product(right)
}

pub fn debt_of(scaled: Uint128, index: Uint128) -> Result<Uint128, ContractError> {
    ratio(&[scaled.u128(), index.u128()], &[ONE], true)
}

/// Debt used over everything the suppliers own, in bps, at most 100%.
pub fn utilization(cash: Uint128, debt: Uint128, reserves: Uint128) -> u128 {
    let value = cash.saturating_add(debt).saturating_sub(reserves);
    if debt.is_zero() {
        return 0;
    }
    if value <= debt {
        return BPS;
    }
    ratio(&[debt.u128(), BPS], &[value.u128()], false).map(|u| u.u128()).unwrap_or(BPS)
}

/// Yearly borrow rate in bps at utilization `u` (bps).
pub fn borrow_rate(m: &RateModel, u: u128) -> u128 {
    let (base, opt_u, opt, max) =
        (u128::from(m.base_bps), u128::from(m.optimal_util_bps), u128::from(m.optimal_bps), u128::from(m.max_bps));
    if u <= opt_u {
        base + (opt - base) * u / opt_u
    } else {
        opt + (max - opt) * (u - opt_u) / (BPS - opt_u)
    }
}

/// The index after `seconds` at `rate_bps` a year.
pub fn grow_index(index: Uint128, rate_bps: u128, seconds: u64) -> Result<Uint128, ContractError> {
    let add = ratio(&[index.u128(), rate_bps, seconds.into()], &[BPS, YEAR], true)?;
    Ok(index.checked_add(add)?)
}

/// Value of `collateral` liATOM in debt units: `rate = num/den` ATOM per liATOM, `price` debt units per
/// ATOM times `ONE`.
#[derive(Clone, Copy, Debug)]
pub struct Quote {
    pub num: Uint128,
    pub den: Uint128,
    pub price: Uint128,
}

impl Quote {
    pub fn value(&self, collateral: Uint128) -> Result<Uint128, ContractError> {
        ratio(&[collateral.u128(), self.num.u128(), self.price.u128()], &[self.den.u128(), ONE], false)
    }

    /// Whether `debt` is above `bps` of the value of `collateral`.
    pub fn above(&self, debt: Uint128, collateral: Uint128, bps: u16) -> Result<bool, ContractError> {
        Ok(greater(&[debt.u128(), BPS], &[self.value(collateral)?.u128(), bps.into()]))
    }

    /// Collateral handed out for `repay`, with the bonus.
    pub fn seize(&self, repay: Uint128, bonus_bps: u16) -> Result<Uint128, ContractError> {
        ratio(
            &[repay.u128(), BPS + u128::from(bonus_bps), self.den.u128(), ONE],
            &[BPS, self.num.u128(), self.price.u128()],
            false,
        )
    }

    /// Repayment that buys all of `collateral`, rounded up.
    pub fn repay_for(&self, collateral: Uint128, bonus_bps: u16) -> Result<Uint128, ContractError> {
        let value = ratio(&[collateral.u128(), self.num.u128(), self.price.u128()], &[self.den.u128(), ONE], true)?;
        ratio(&[value.u128(), BPS], &[BPS + u128::from(bonus_bps)], true)
    }
}
