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

/// product(num) / product(den) for any number of factors, failing rather than wrapping.
pub fn frac(num: &[Uint512], den: &[Uint512], round_up: bool) -> Result<Uint128, ContractError> {
    let product = |f: &[Uint512]| {
        f.iter().try_fold(Uint512::one(), |a, x| {
            a.checked_mul(*x).map_err(|_| ContractError::from(StdError::generic_err("amount overflow")))
        })
    };
    let (n, d) = (product(num)?, product(den)?);
    if d.is_zero() {
        return Err(StdError::generic_err("division by zero").into());
    }
    let mut q = n / d;
    if round_up && q * d != n {
        q += Uint512::one();
    }
    Uint128::try_from(q).map_err(|_| StdError::generic_err("amount overflow").into())
}

/// Value of one base unit of a coin in the unit of account, as `n / d`.
#[derive(Clone, Copy, Debug)]
pub struct Px {
    pub n: Uint512,
    pub d: Uint512,
}

impl Px {
    /// `num / den` of the priced coin per unit (a staking rate, or one), times `price` with `ONE` as fixed point.
    pub fn new(num: Uint128, den: Uint128, price: Uint128) -> Self {
        Px { n: Uint512::from(num) * Uint512::from(price), d: Uint512::from(den) * Uint512::from(ONE) }
    }

    /// Value of `amount`; rounded down for collateral, up for debt.
    pub fn value(&self, amount: Uint128, round_up: bool) -> Result<Uint128, ContractError> {
        frac(&[amount.into(), self.n], &[self.d], round_up)
    }
}
