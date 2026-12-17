#[path = "reference/vectors.rs"]
mod vectors;

use std::str::FromStr;

use cosmwasm_std::{Uint128, Uint256, Uint512};
use redlion_amm_v3::math::*;

fn big(s: &str) -> Uint256 {
    Uint256::from_str(s).unwrap()
}

fn price(tick: i32) -> Uint256 {
    sqrt_price_at_tick(tick).unwrap()
}

fn u(v: u128) -> Uint128 {
    Uint128::new(v)
}

/// xorshift: repeatable without a dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn range(&mut self, low: i64, high: i64) -> i64 {
        low + (self.next() % (high - low + 1) as u64) as i64
    }
    /// From 1 up to about 10^`digits`, small values as likely as large ones.
    fn size(&mut self, digits: u32) -> u128 {
        let d = (self.next() % u64::from(digits)) as u32 + 1;
        1 + u128::from(self.next()) % 10u128.pow(d)
    }
}

#[test]
fn ticks_match_the_exact_prices() {
    for (tick, exact) in vectors::TICKS {
        let (got, exact) = (price(*tick), big(exact));
        let diff = if got > exact {
            got - exact
        } else {
            exact - got
        };
        // 2 parts in 10^18, or one unit
        let allowed = exact / Uint256::from(500_000_000_000_000_000u128) + Uint256::one();
        assert!(diff <= allowed, "tick {tick}: {got} against {exact}");
    }
}

#[test]
fn the_ends_are_close_to_the_published_uniswap_constants() {
    for (tick, published) in [
        (MIN_TICK, "4295128739"),
        (
            MAX_TICK,
            "1461446703485210103287273052203988822378723970342",
        ),
    ] {
        let (got, published) = (price(tick), big(published));
        let diff = if got > published {
            got - published
        } else {
            published - got
        };
        assert!(
            diff <= published / Uint256::from(1_000_000_000u128),
            "tick {tick}: {got}"
        );
    }
    assert_eq!(price(0), Uint256::one() << 96);
}

#[test]
fn ticks_out_of_range_are_refused() {
    assert_eq!(sqrt_price_at_tick(MAX_TICK + 1), Err(MathError::Tick));
    assert_eq!(sqrt_price_at_tick(MIN_TICK - 1), Err(MathError::Tick));
    assert_eq!(
        tick_at_sqrt_price(price(MIN_TICK) - Uint256::one()),
        Err(MathError::Price)
    );
    assert_eq!(
        tick_at_sqrt_price(price(MAX_TICK) + Uint256::one()),
        Err(MathError::Price)
    );
}

#[test]
fn the_tick_of_a_price() {
    let mut rng = Rng(7);
    let mut ticks = vec![MIN_TICK, MIN_TICK + 1, -1, 0, 1, MAX_TICK - 1, MAX_TICK];
    ticks.extend((0..400).map(|_| rng.range(MIN_TICK.into(), MAX_TICK.into()) as i32));
    for t in ticks {
        assert_eq!(tick_at_sqrt_price(price(t)).unwrap(), t);
        if t > MIN_TICK {
            assert_eq!(
                tick_at_sqrt_price(price(t) - Uint256::one()).unwrap(),
                t - 1
            );
        }
        if t < MAX_TICK {
            assert!(price(t + 1) > price(t), "prices grow with ticks at {t}");
            assert_eq!(tick_at_sqrt_price(price(t) + Uint256::one()).unwrap(), t);
        }
    }
}

/// Every one of the 1.7 million ticks; slow in debug: `cargo test --release -- --ignored`.
#[test]
#[ignore]
fn every_tick_is_above_the_one_before() {
    let mut last = price(MIN_TICK);
    for t in MIN_TICK + 1..=MAX_TICK {
        let next = price(t);
        assert!(next > last, "tick {t}");
        last = next;
    }
}

#[test]
fn swap_steps_match_the_exact_arithmetic() {
    for &(p, target, liq, remaining, fee_bps, next, amount_in, amount_out, fee) in vectors::STEPS {
        let got = swap_step(big(p), big(target), u(liq), u(remaining), fee_bps).unwrap();
        let want = Step {
            price: big(next),
            amount_in: u(amount_in),
            amount_out: u(amount_out),
            fee: u(fee),
        };
        assert_eq!(
            got, want,
            "{p} -> {target}, L {liq}, {remaining}, {fee_bps}"
        );
    }
}

#[test]
fn a_step_never_takes_more_than_offered_or_passes_the_target() {
    let mut rng = Rng(11);
    for _ in 0..5_000 {
        let p = price(rng.range(-300_000, 300_000) as i32);
        let target = price(rng.range(-300_000, 300_000) as i32);
        let (liq, remaining) = (u(rng.size(19)), u(rng.size(18)));
        let fee = [1u16, 5, 10, 30, 100, 1_000][(rng.next() % 6) as usize];
        let Ok(s) = swap_step(p, target, liq, remaining, fee) else {
            continue; // the other coin does not fit in 128 bits
        };
        assert!(s.amount_in + s.fee <= remaining);
        assert!(s.price >= p.min(target) && s.price <= p.max(target));
        if s.price != target {
            assert_eq!(s.amount_in + s.fee, remaining);
        }
        // at least the fee rate of what was taken
        assert!(s.fee.full_mul(u(10_000)) >= (s.amount_in + s.fee).full_mul(u(fee.into())));
    }
}

#[test]
fn splitting_a_swap_never_pays_out_more() {
    let mut rng = Rng(13);
    for _ in 0..3_000 {
        let p = price(rng.range(-100_000, 100_000) as i32);
        let zero_for_one = rng.next().is_multiple_of(2);
        let far = price(if zero_for_one { -400_000 } else { 400_000 });
        let liq = u(rng.size(18) + 1_000);
        let total = rng.size(15) + 1;
        let first = u128::from(rng.next()) % total;
        let Ok(whole) = swap_step(p, far, liq, u(total), 0) else {
            continue;
        };
        let a = swap_step(p, far, liq, u(first), 0).unwrap();
        let b = swap_step(a.price, far, liq, u(total - first), 0).unwrap();
        // one unit of rounding can fall either way on the price, never more than it is worth
        let unit = swap_step(p, far, liq, u(1), 0)
            .map(|s| s.amount_out)
            .unwrap_or_default();
        assert!(a.amount_out + b.amount_out <= whole.amount_out + unit + u(1));
    }
}

#[test]
fn there_and_back_gains_nothing() {
    let mut rng = Rng(17);
    for _ in 0..3_000 {
        let p = price(rng.range(-200_000, 200_000) as i32);
        let zero_for_one = rng.next().is_multiple_of(2);
        let liq = u(rng.size(18) + 1_000);
        let paid = u(rng.size(15));
        let (down, up) = (price(-400_000), price(400_000));
        let Ok(there) = swap_step(p, if zero_for_one { down } else { up }, liq, paid, 0) else {
            continue;
        };
        let Ok(back) = swap_step(
            there.price,
            if zero_for_one { up } else { down },
            liq,
            there.amount_out,
            0,
        ) else {
            continue;
        };
        assert!(
            back.amount_out <= paid,
            "{paid} came back as {}",
            back.amount_out
        );
    }
}

#[test]
fn a_deposit_and_withdrawal_gains_nothing() {
    let mut rng = Rng(19);
    for _ in 0..4_000 {
        let lower_tick = rng.range(-200_000, 199_000) as i32;
        let upper_tick = lower_tick + rng.range(1, 1_000) as i32;
        let (lower, upper) = (price(lower_tick), price(upper_tick));
        let p =
            price(rng.range(i64::from(lower_tick) - 2_000, i64::from(upper_tick) + 2_000) as i32);
        let (a0, a1) = (u(rng.size(18)), u(rng.size(18)));
        let Ok(liq) = liquidity_for_amounts(p, lower, upper, a0, a1) else {
            continue;
        };
        let take = amounts_for_liquidity(p, lower, upper, liq, true).unwrap();
        let back = amounts_for_liquidity(p, lower, upper, liq, false).unwrap();
        assert!(take.0 <= a0 && take.1 <= a1, "asks {take:?} for {a0}, {a1}");
        assert!(back.0 <= take.0 && back.1 <= take.1);
    }
}

#[test]
fn a_position_holds_one_coin_outside_its_range() {
    let (lower, upper) = (price(-1_000), price(1_000));
    let liq = u(1_000_000_000);
    let below = amounts_for_liquidity(price(-5_000), lower, upper, liq, true).unwrap();
    assert!(!below.0.is_zero() && below.1.is_zero());
    let above = amounts_for_liquidity(price(5_000), lower, upper, liq, true).unwrap();
    assert!(above.0.is_zero() && !above.1.is_zero());
    let inside = amounts_for_liquidity(price(0), lower, upper, liq, true).unwrap();
    assert!(inside.0 < below.0 && inside.1 < above.1 && !inside.0.is_zero() && !inside.1.is_zero());
}

#[test]
fn an_empty_range_is_crossed_for_free() {
    let (p, target) = (price(0), price(-500));
    let s = swap_step(p, target, Uint128::zero(), u(1_000), 30).unwrap();
    assert_eq!(
        s,
        Step {
            price: target,
            amount_in: u(0),
            amount_out: u(0),
            fee: u(0)
        }
    );
    assert_eq!(
        next_price_from_input(p, Uint128::zero(), u(1), true),
        Err(MathError::NoLiquidity)
    );
}

#[test]
fn extremes_return_errors_not_panics() {
    let (low, high) = (price(MIN_TICK), price(MAX_TICK));
    assert_eq!(
        amount0_delta(low, high, Uint128::MAX, true),
        Err(MathError::Overflow)
    );
    assert_eq!(
        amount1_delta(low, high, Uint128::MAX, true),
        Err(MathError::Overflow)
    );
    assert_eq!(
        liquidity_for_amounts(low, high - Uint256::one(), high, Uint128::MAX, u(0)),
        Err(MathError::Overflow)
    );
    for (from, to) in [(low, high), (high, low)] {
        for liq in [u(0), u(1), Uint128::MAX] {
            let _ = swap_step(from, to, liq, Uint128::MAX, 1_000);
        }
    }
    assert!(Uint512::from(high) > Uint512::from(low));
    assert_eq!(
        swap_step(low, high, u(1), u(1), 10_000),
        Err(MathError::Overflow)
    );
}
