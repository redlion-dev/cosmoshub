"""Reference values for tests/math.rs, computed with exact fractions and 90-digit decimals, independently of
the Rust code. Writes reference/vectors.rs:  python gen_vectors.py
"""
import math
import pathlib
import random
from decimal import Decimal, getcontext
from fractions import Fraction

getcontext().prec = 90
Q96 = 1 << 96
MAX_TICK = 887272
U128 = (1 << 128) - 1


def exact_price(tick):
    return int((Decimal("1.0001") ** (Decimal(tick) / 2) * Q96).to_integral_value(rounding="ROUND_CEILING"))


def up(x):
    return math.ceil(x)


def down(x):
    return math.floor(x)


def amount0(a, b, liq, rnd):
    lo, hi = sorted((a, b))
    return rnd(Fraction(liq * Q96 * (hi - lo), hi * lo))


def amount1(a, b, liq, rnd):
    lo, hi = sorted((a, b))
    return rnd(Fraction(liq * (hi - lo), Q96))


def step(price, target, liq, remaining, fee):
    zero_for_one = target <= price
    less = remaining * (10000 - fee) // 10000
    need = amount0(target, price, liq, up) if zero_for_one else amount1(price, target, liq, up)
    reached = less >= need
    if reached:
        nxt = target
    elif zero_for_one:
        nxt = up(Fraction(liq * Q96 * price, liq * Q96 + less * price))
    else:
        nxt = price + less * Q96 // liq
    if zero_for_one:
        paid, out = amount0(nxt, price, liq, up), amount1(nxt, price, liq, down)
    else:
        paid, out = amount1(price, nxt, liq, up), amount0(price, nxt, liq, down)
    charge = up(Fraction(paid * fee, 10000 - fee)) if reached else remaining - paid
    return nxt, paid, out, charge


def main():
    rnd = random.Random(20261217)
    ticks = [0, 1, -1, 2, -2, 10, -10, 887272, -887272, 887271, -887271]
    for k in range(20):
        ticks += [1 << k, -(1 << k), (1 << k) - 1, 1 - (1 << k)]
    ticks += [rnd.randint(-MAX_TICK, MAX_TICK) for _ in range(120)]
    ticks = sorted(set(t for t in ticks if abs(t) <= MAX_TICK))

    steps = []
    while len(steps) < 300:
        # prices of the kind real pools have, and liquidity and amounts from dust to large
        price = exact_price(rnd.randint(-200000, 200000))
        target = exact_price(rnd.randint(-200000, 200000)) if rnd.random() < 0.3 else price + rnd.choice([-1, 1]) * price // rnd.choice([10, 1000, 100000])
        liq = rnd.randint(1, 10 ** rnd.randint(1, 20))
        remaining = rnd.randint(0, 10 ** rnd.randint(1, 18))
        fee = rnd.choice([5, 10, 30, 100])
        result = step(price, target, liq, remaining, fee)
        if max(result[1:]) <= U128:
            steps.append((price, target, liq, remaining, fee) + result)

    out = ["// Written by gen_vectors.py, do not edit.", "#[rustfmt::skip]", "pub const TICKS: &[(i32, &str)] = &["]
    out += [f'    ({t}, "{exact_price(t)}"),' for t in ticks]
    out += ["];", "", "/// price, target, liquidity, remaining, fee_bps, next price, amount_in, amount_out, fee",
            "#[rustfmt::skip]", "#[allow(clippy::type_complexity)]",
            "pub const STEPS: &[(&str, &str, u128, u128, u16, &str, u128, u128, u128)] = &["]
    out += [f'    ("{p}", "{t}", {l}, {r}, {f}, "{n}", {i}, {o}, {c}),' for p, t, l, r, f, n, i, o, c in steps]
    out += ["];", ""]
    pathlib.Path(__file__).parent.joinpath("reference", "vectors.rs").write_text("\n".join(out), encoding="utf-8", newline="\n")
    print(len(ticks), "ticks,", len(steps), "steps")


main()
