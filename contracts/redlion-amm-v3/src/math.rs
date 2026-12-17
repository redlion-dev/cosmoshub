//! Concentrated liquidity arithmetic, written from the published Uniswap v3 formulas.
//!
//! A price is `sqrt(coin1 / coin0)` in Q64.96, a tick `i` is the price `1.0001^i`. Every rounding favours
//! the pool: what is paid in is rounded up, what is paid out is rounded down.

use cosmwasm_std::{Uint128, Uint256, Uint512};
use thiserror::Error;

pub const MIN_TICK: i32 = -887_272;
pub const MAX_TICK: i32 = 887_272;
pub const BPS: u128 = 10_000;

/// `round(1.0001^(-2^k / 2) * 2^128)` for k = 0..20. Computed by `tests/gen_vectors.py`.
const FACTORS: [u128; 20] = [
    0xfffcb933bd6fad37aa2d162d1a594001,
    0xfff97272373d413259a46990580e213a,
    0xfff2e50f5f656932ef12357cf3c7fdcc,
    0xffe5caca7e10e4e61c3624eaa0941cd0,
    0xffcb9843d60f6159c9db58835c926644,
    0xff973b41fa98c081472e6896dfb254c0,
    0xff2ea16466c96a3843ec78b326b52861,
    0xfe5dee046a99a2a811c461f1969c3053,
    0xfcbe86c7900a88aedcffc83b479aa3a4,
    0xf987a7253ac413176f2b074cf7815e54,
    0xf3392b0822b70005940c7a398e4b70f3,
    0xe7159475a2c29b7443b29c7fa6e889d9,
    0xd097f3bdfd2022b8845ad8f792aa5825,
    0xa9f746462d870fdf8a65dc1f90e061e5,
    0x70d869a156d2a1b890bb3df62baf32f7,
    0x31be135f97d08fd981231505542fcfa6,
    0x09aa508b5b7a84e1c677de54f3e99bc9,
    0x005d6af8dedb81196699c329225ee604,
    0x00002216e584f5fa1ea926041bedfe98,
    0x00000000048a170391f7dc42444e8fa2,
];

#[derive(Error, Debug, PartialEq)]
pub enum MathError {
    #[error("tick out of range")]
    Tick,
    #[error("price out of range")]
    Price,
    #[error("no liquidity")]
    NoLiquidity,
    #[error("amount overflow")]
    Overflow,
}

fn q96() -> Uint256 {
    Uint256::one() << 96
}

fn narrow128(v: Uint512) -> Result<Uint128, MathError> {
    let v = Uint256::try_from(v).map_err(|_| MathError::Overflow)?;
    Uint128::try_from(v).map_err(|_| MathError::Overflow)
}

fn narrow256(v: Uint512) -> Result<Uint256, MathError> {
    Uint256::try_from(v).map_err(|_| MathError::Overflow)
}

fn div(n: Uint512, d: Uint512, round_up: bool) -> Uint512 {
    let q = n / d;
    if round_up && q * d != n {
        q + Uint512::one()
    } else {
        q
    }
}

/// The price at a tick, rounded up.
pub fn sqrt_price_at_tick(tick: i32) -> Result<Uint256, MathError> {
    if !(MIN_TICK..=MAX_TICK).contains(&tick) {
        return Err(MathError::Tick);
    }
    // 1.0001^(-|tick| / 2) in Q128, at most one
    let mut ratio = Uint256::one() << 128;
    let abs = tick.unsigned_abs();
    for (k, factor) in FACTORS.iter().enumerate() {
        if abs & (1 << k) != 0 {
            ratio = narrow256(ratio.full_mul(Uint256::from(*factor)) >> 128)?;
        }
    }
    let price = if tick > 0 {
        div(Uint512::one() << 224, Uint512::from(ratio), true)
    } else {
        div(Uint512::from(ratio), Uint512::one() << 32, true)
    };
    narrow256(price)
}

/// The greatest tick whose price is not above `price`.
pub fn tick_at_sqrt_price(price: Uint256) -> Result<i32, MathError> {
    if price < sqrt_price_at_tick(MIN_TICK)? || price > sqrt_price_at_tick(MAX_TICK)? {
        return Err(MathError::Price);
    }
    let (mut low, mut high) = (MIN_TICK, MAX_TICK);
    while low < high {
        let mid = low + (high - low + 1) / 2;
        if sqrt_price_at_tick(mid)? <= price {
            low = mid;
        } else {
            high = mid - 1;
        }
    }
    Ok(low)
}

fn sorted(a: Uint256, b: Uint256) -> Result<(Uint256, Uint256), MathError> {
    let (low, high) = if a <= b { (a, b) } else { (b, a) };
    if low.is_zero() {
        return Err(MathError::Price);
    }
    Ok((low, high))
}

/// Coin0 that `liquidity` holds between two prices: `L * (pb - pa) / (pa * pb)`.
fn amount0_wide(
    a: Uint256,
    b: Uint256,
    liquidity: Uint128,
    round_up: bool,
) -> Result<Uint512, MathError> {
    let (low, high) = sorted(a, b)?;
    let n = (Uint512::from(liquidity) << 96) * Uint512::from(high - low);
    // rounding twice in the same direction equals rounding the exact quotient once
    Ok(div(
        div(n, Uint512::from(high), round_up),
        Uint512::from(low),
        round_up,
    ))
}

/// Coin1 that `liquidity` holds between two prices: `L * (pb - pa)`.
fn amount1_wide(
    a: Uint256,
    b: Uint256,
    liquidity: Uint128,
    round_up: bool,
) -> Result<Uint512, MathError> {
    let (low, high) = sorted(a, b)?;
    let n = Uint512::from(liquidity) * Uint512::from(high - low);
    Ok(div(n, Uint512::from(q96()), round_up))
}

pub fn amount0_delta(
    a: Uint256,
    b: Uint256,
    liquidity: Uint128,
    round_up: bool,
) -> Result<Uint128, MathError> {
    narrow128(amount0_wide(a, b, liquidity, round_up)?)
}

pub fn amount1_delta(
    a: Uint256,
    b: Uint256,
    liquidity: Uint128,
    round_up: bool,
) -> Result<Uint128, MathError> {
    narrow128(amount1_wide(a, b, liquidity, round_up)?)
}

/// Coins of a position between `lower` and `upper` when the pool stands at `price`. Round up what a deposit
/// takes, down what a withdrawal returns.
pub fn amounts_for_liquidity(
    price: Uint256,
    lower: Uint256,
    upper: Uint256,
    liquidity: Uint128,
    round_up: bool,
) -> Result<(Uint128, Uint128), MathError> {
    if lower >= upper {
        return Err(MathError::Price);
    }
    let inside = price.max(lower).min(upper);
    Ok((
        amount0_delta(inside, upper, liquidity, round_up)?,
        amount1_delta(lower, inside, liquidity, round_up)?,
    ))
}

/// The most liquidity that `amount0` and `amount1` pay for.
pub fn liquidity_for_amounts(
    price: Uint256,
    lower: Uint256,
    upper: Uint256,
    amount0: Uint128,
    amount1: Uint128,
) -> Result<Uint128, MathError> {
    if lower.is_zero() || lower >= upper {
        return Err(MathError::Price);
    }
    let from0 = |a: Uint256| -> Uint512 {
        let n = Uint512::from(amount0) * Uint512::from(a) * Uint512::from(upper);
        n / (Uint512::from(upper - a) << 96)
    };
    let from1 =
        |b: Uint256| -> Uint512 { (Uint512::from(amount1) << 96) / Uint512::from(b - lower) };
    let liquidity = if price <= lower {
        from0(lower)
    } else if price >= upper {
        from1(upper)
    } else {
        from0(price).min(from1(price))
    };
    narrow128(liquidity)
}

/// The price after `amount` is paid in. Rounded so that the pool never gives more than it was paid for.
pub fn next_price_from_input(
    price: Uint256,
    liquidity: Uint128,
    amount: Uint128,
    zero_for_one: bool,
) -> Result<Uint256, MathError> {
    if liquidity.is_zero() {
        return Err(MathError::NoLiquidity);
    }
    if price.is_zero() {
        return Err(MathError::Price);
    }
    if zero_for_one {
        let scaled = Uint512::from(liquidity) << 96;
        let denominator = scaled + Uint512::from(amount) * Uint512::from(price);
        narrow256(div(scaled * Uint512::from(price), denominator, true))
    } else {
        let step = (Uint512::from(amount) << 96) / Uint512::from(liquidity);
        narrow256(Uint512::from(price) + step)
    }
}

/// One stretch of a swap with constant liquidity.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Step {
    pub price: Uint256,
    /// Paid into the pool, without the fee.
    pub amount_in: Uint128,
    pub amount_out: Uint128,
    pub fee: Uint128,
}

/// Swap up to `remaining` from `price` towards `target` (the next tick or a limit). A target below the price
/// means coin0 is paid in. `amount_in + fee` never exceeds `remaining`; if the target is not reached, they
/// use all of it.
pub fn swap_step(
    price: Uint256,
    target: Uint256,
    liquidity: Uint128,
    remaining: Uint128,
    fee_bps: u16,
) -> Result<Step, MathError> {
    let fee_bps = u128::from(fee_bps);
    if fee_bps >= BPS {
        return Err(MathError::Overflow);
    }
    let zero_for_one = target <= price;
    let keep = Uint128::new(BPS - fee_bps);
    let less_fee = narrow128(Uint512::from(remaining) * Uint512::from(keep) / Uint512::from(BPS))?;
    let to_target = if zero_for_one {
        amount0_wide(target, price, liquidity, true)?
    } else {
        amount1_wide(price, target, liquidity, true)?
    };

    let reached = Uint512::from(less_fee) >= to_target;
    let next = if reached {
        target
    } else {
        next_price_from_input(price, liquidity, less_fee, zero_for_one)?
    };
    let (amount_in, amount_out) = if zero_for_one {
        (
            amount0_delta(next, price, liquidity, true)?,
            amount1_delta(next, price, liquidity, false)?,
        )
    } else {
        (
            amount1_delta(price, next, liquidity, true)?,
            amount0_delta(price, next, liquidity, false)?,
        )
    };
    let fee = if reached {
        narrow128(div(
            Uint512::from(amount_in) * Uint512::from(fee_bps),
            Uint512::from(keep),
            true,
        ))?
    } else {
        remaining
            .checked_sub(amount_in)
            .map_err(|_| MathError::Overflow)?
    };
    Ok(Step {
        price: next,
        amount_in,
        amount_out,
        fee,
    })
}
