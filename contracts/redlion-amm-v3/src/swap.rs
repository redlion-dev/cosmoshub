//! Swaps: a walk over the ticks of a pool, then over the pools of a route. Planning only reads, so that
//! `Simulate` and `Swap` cannot differ.

use cosmwasm_std::{
    coin, Coin, Deps, DepsMut, Env, MessageInfo, Order, Response, Uint128, Uint256, Uint512,
};
use cw_storage_plus::Bound;

use crate::contract::{load_pool, not_paused, send};
use crate::error::ContractError;
use crate::math::{self, MathError, BPS};
use crate::state::{
    Oracle, Pool, Tick, CONFIG, MAX_CROSSINGS, MAX_HOPS, ORACLES, POOLS, PRICE_SCALE, TICKS,
};

/// What a swap through one pool would do.
struct Hop {
    pool_id: u64,
    before: Pool,
    after: Pool,
    /// Ticks the price passes, with their fee records turned over.
    crossed: Vec<(i32, Tick)>,
    out: Uint128,
    /// In the coin paid in, including the protocol part.
    fee: Coin,
    protocol: Coin,
}

fn add_growth(growth: Uint256, fee: Uint128, liquidity: Uint128) -> Uint256 {
    // the fee is below 2^128, so the shifted value fits
    growth.wrapping_add((Uint256::from(fee) << 128) / Uint256::from(liquidity))
}

fn add_net(liquidity: Uint128, net: i128, upwards: bool) -> Result<Uint128, ContractError> {
    let adds = (net >= 0) == upwards;
    let size = Uint128::new(net.unsigned_abs());
    Ok(if adds {
        liquidity.checked_add(size)?
    } else {
        liquidity.checked_sub(size)?
    })
}

/// Swaps exactly `amount` in one pool. `crossings` is what the whole route may still cross.
fn plan_pool(
    deps: Deps,
    pool_id: u64,
    denom_in: &str,
    amount: Uint128,
    crossings: &mut u32,
) -> Result<Hop, ContractError> {
    let before = load_pool(deps, pool_id)?;
    not_paused(deps, &before)?;
    // paying coin0 in pushes the price of coin0 down
    let down = if denom_in == before.denom0 {
        true
    } else if denom_in == before.denom1 {
        false
    } else {
        return Err(ContractError::WrongFunds {
            expected: format!("{} or {}", before.denom0, before.denom1),
        });
    };

    let mut pool = before.clone();
    let mut crossed = vec![];
    let (min, max, order) = if down {
        (None, Some(Bound::inclusive(pool.tick)), Order::Descending)
    } else {
        (Some(Bound::exclusive(pool.tick)), None, Order::Ascending)
    };
    let mut ticks = TICKS.prefix(pool_id).range(deps.storage, min, max, order);

    let mut remaining = amount;
    let (mut out, mut fees, mut protocol) = (Uint128::zero(), Uint128::zero(), Uint128::zero());
    while !remaining.is_zero() {
        let Some(next) = ticks.next() else {
            return Err(ContractError::NoLiquidity {});
        };
        let (tick, mut record) = next?;
        let target = math::sqrt_price_at_tick(tick)?;
        let start = pool.sqrt_price;
        let step = math::swap_step(start, target, pool.liquidity, remaining, pool.fee_bps)?;

        remaining = remaining.checked_sub(step.amount_in.checked_add(step.fee)?)?;
        out = out.checked_add(step.amount_out)?;
        let share = Uint128::new(pool.protocol_share_bps.into());
        let cut = step
            .fee
            .checked_multiply_ratio(share, Uint128::new(BPS))
            .map_err(|_| MathError::Overflow)?;
        fees = fees.checked_add(step.fee)?;
        protocol = protocol.checked_add(cut)?;
        if !pool.liquidity.is_zero() {
            let growth = if down {
                &mut pool.fee_growth0
            } else {
                &mut pool.fee_growth1
            };
            *growth = add_growth(*growth, step.fee - cut, pool.liquidity);
        }
        pool.sqrt_price = step.price;

        if step.price == target {
            *crossings = crossings
                .checked_sub(1)
                .ok_or(ContractError::TooManyTicks { max: MAX_CROSSINGS })?;
            record.fee_outside0 = pool.fee_growth0.wrapping_sub(record.fee_outside0);
            record.fee_outside1 = pool.fee_growth1.wrapping_sub(record.fee_outside1);
            pool.liquidity = add_net(pool.liquidity, record.liquidity_net.i128(), !down)?;
            pool.tick = if down { tick - 1 } else { tick };
            crossed.push((tick, record));
        } else if step.price != start {
            // stopped between two ticks
            pool.tick = math::tick_at_sqrt_price(step.price)?;
        }
    }
    if out.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }

    let paid = amount.checked_sub(protocol)?;
    if down {
        pool.balance0 = pool.balance0.checked_add(paid)?;
        pool.balance1 = pool.balance1.checked_sub(out)?;
        pool.volume0 = pool.volume0.saturating_add(amount);
        pool.fees0 = pool.fees0.saturating_add(fees);
    } else {
        pool.balance1 = pool.balance1.checked_add(paid)?;
        pool.balance0 = pool.balance0.checked_sub(out)?;
        pool.volume1 = pool.volume1.saturating_add(amount);
        pool.fees1 = pool.fees1.saturating_add(fees);
    }
    Ok(Hop {
        pool_id,
        before,
        after: pool,
        crossed,
        out,
        fee: coin(fees.u128(), denom_in),
        protocol: coin(protocol.u128(), denom_in),
    })
}

/// Walks `route` starting with `input`; every pool may appear once.
fn plan_route(deps: Deps, route: &[u64], input: Coin) -> Result<(Coin, Vec<Hop>), ContractError> {
    if route.is_empty() || route.len() > MAX_HOPS {
        return Err(ContractError::BadRoute {});
    }
    let mut coin_in = input;
    let mut crossings = MAX_CROSSINGS;
    let mut hops: Vec<Hop> = Vec::with_capacity(route.len());
    for &pool_id in route {
        if hops.iter().any(|h| h.pool_id == pool_id) {
            return Err(ContractError::BadRoute {});
        }
        let hop = plan_pool(
            deps,
            pool_id,
            &coin_in.denom,
            coin_in.amount,
            &mut crossings,
        )?;
        let other = if coin_in.denom == hop.before.denom0 {
            &hop.before.denom1
        } else {
            &hop.before.denom0
        };
        coin_in = coin(hop.out.u128(), other);
        hops.push(hop);
    }
    Ok((coin_in, hops))
}

pub(crate) fn simulate(
    deps: Deps,
    route: &[u64],
    denom: String,
    amount: Uint128,
) -> Result<(Coin, Vec<Coin>), ContractError> {
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let (out, hops) = plan_route(deps, route, coin(amount.u128(), denom))?;
    Ok((out, hops.into_iter().map(|h| h.fee).collect()))
}

pub(crate) fn swap(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    route: Vec<u64>,
    min_out: Uint128,
    receiver: Option<String>,
) -> Result<Response, ContractError> {
    let [input] = info.funds.as_slice() else {
        return Err(ContractError::WrongFunds {
            expected: "exactly one coin".into(),
        });
    };
    if input.amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let receiver = match receiver {
        Some(r) => deps.api.addr_validate(&r)?,
        None => info.sender.clone(),
    };
    if receiver == env.contract.address {
        return Err(ContractError::BadReceiver {});
    }
    let (out, hops) = plan_route(deps.as_ref(), &route, input.clone())?;
    if out.amount < min_out {
        return Err(ContractError::Slippage {
            got: out.amount,
            min: min_out,
        });
    }
    let treasury = CONFIG.load(deps.storage)?.treasury;
    let mut res = Response::new().add_messages(send(&receiver, vec![out.clone()]));
    for hop in hops {
        // the price the pool had since the last change goes into the accumulators first
        let oracle = observe(ORACLES.load(deps.storage, hop.pool_id)?, &hop.before, &env)?;
        ORACLES.save(deps.storage, hop.pool_id, &oracle)?;
        for (tick, record) in &hop.crossed {
            TICKS.save(deps.storage, (hop.pool_id, *tick), record)?;
        }
        POOLS.save(deps.storage, hop.pool_id, &hop.after)?;
        res = res
            .add_messages(send(&treasury, vec![hop.protocol]))
            .add_attribute("pool_id", hop.pool_id.to_string())
            .add_attribute("fee", hop.fee.to_string());
    }
    Ok(res
        .add_attribute("action", "swap")
        .add_attribute("trader", &info.sender)
        .add_attribute("receiver", receiver)
        .add_attribute("in", input.to_string())
        .add_attribute("out", out.to_string()))
}

/// The accumulators up to now, at the price the pool has had since the last swap. Same meaning as in the
/// constant product contract: coin1 per coin0 (and back), times `PRICE_SCALE`, times seconds.
pub(crate) fn observe(oracle: Oracle, pool: &Pool, env: &Env) -> Result<Oracle, ContractError> {
    let elapsed = env
        .block
        .time
        .seconds()
        .saturating_sub(oracle.time.seconds());
    if elapsed == 0 {
        return Ok(Oracle {
            time: env.block.time,
            ..oracle
        });
    }
    let sqrt = Uint512::from(pool.sqrt_price);
    let squared = sqrt * sqrt;
    let scale = Uint512::from(PRICE_SCALE);
    let narrow = |v: Uint512| Uint256::try_from(v).map_err(|_| MathError::Overflow);
    let price0 = narrow((squared * scale) >> 192)?;
    let price1 = narrow((scale << 192) / squared)?;
    let add =
        |acc: Uint256, price: Uint256| acc.wrapping_add(price.wrapping_mul(Uint256::from(elapsed)));
    Ok(Oracle {
        price0_cumulative: add(oracle.price0_cumulative, price0),
        price1_cumulative: add(oracle.price1_cumulative, price1),
        time: env.block.time,
    })
}
