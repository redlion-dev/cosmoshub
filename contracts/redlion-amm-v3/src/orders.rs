//! Limit orders: liquidity one grid step wide on one side of the price. Orders at the same step and side share
//! a lot. A swap that takes the price through the step closes the whole lot at once, so it cannot trade back.

use std::collections::BTreeMap;

use cosmwasm_std::{
    coin, Coin, Deps, DepsMut, Env, MessageInfo, Order, Response, StdResult, Uint128,
};
use cw_storage_plus::Bound;

use crate::contract::{
    accrued, admin_only, check_caps, check_range, coins_text, earned, load_pool, max_per_tick,
    no_funds, not_paused, pair, quote_add, send, shift_tick, update_tick, value_in, Change, End,
};
use crate::error::ContractError;
use crate::math;
use crate::msg::{OrderResponse, SimulateOrderResponse};
use crate::rewards;
use crate::state::{
    Fill, LimitOrder, Lot, OrderConfig, Pool, Tick, LOTS, MAX_CLAIMS, NEXT_LOT, NEXT_ORDER, ORDERS,
    ORDER_CONFIG, OWNED_ORDERS, POOLS, TICKS,
};

/// The tick the price has to reach, and the one behind it.
fn ends(lot: &Lot, spacing: u16) -> (i32, i32) {
    let upper = lot.lower_tick + i32::from(spacing);
    if lot.sell0 {
        (upper, lot.lower_tick)
    } else {
        (lot.lower_tick, upper)
    }
}

/// What `liquidity` of the lot has turned into once the price is through the step, rounded down.
fn proceeds(lot: &Lot, spacing: u16, liquidity: Uint128) -> Result<Uint128, ContractError> {
    let low = math::sqrt_price_at_tick(lot.lower_tick)?;
    let high = math::sqrt_price_at_tick(lot.lower_tick + i32::from(spacing))?;
    Ok(if lot.sell0 {
        math::amount1_delta(low, high, liquidity, false)?
    } else {
        math::amount0_delta(low, high, liquidity, false)?
    })
}

/// Fee growth inside the step of an open lot.
fn inside_now(
    deps: Deps,
    pool: &Pool,
    lot: &Lot,
) -> Result<(cosmwasm_std::Uint256, cosmwasm_std::Uint256), ContractError> {
    let upper_tick = lot.lower_tick + i32::from(pool.tick_spacing);
    let lower = TICKS.load(deps.storage, (lot.pool_id, lot.lower_tick))?;
    let upper = TICKS.load(deps.storage, (lot.pool_id, upper_tick))?;
    Ok(accrued(pool, (lot.lower_tick, upper_tick), &lower, &upper))
}

/// Closes a lot inside a swap, after the price has crossed `tick`, its far end. Changes only what is passed
/// in; the caller writes `ticks` and the returned lot. The second value is what leaves the pool balance for
/// the owners, in the coin they were buying.
pub(crate) fn fill(
    deps: Deps,
    pool: &Pool,
    lot_id: u64,
    tick: i32,
    record: &mut Tick,
    ticks: &mut BTreeMap<i32, Tick>,
) -> Result<(Lot, Uint128), ContractError> {
    let mut lot = LOTS.load(deps.storage, lot_id)?;
    let (_, near) = ends(&lot, pool.tick_spacing);
    let mut behind = match ticks.get(&near) {
        Some(t) => t.clone(),
        None => TICKS.load(deps.storage, (lot.pool_id, near))?,
    };
    let (far_end, near_end) = if lot.sell0 {
        record.sell0 = None;
        (End::Upper, End::Lower)
    } else {
        record.sell1 = None;
        (End::Lower, End::Upper)
    };
    let gone = Change::Remove(lot.liquidity);
    shift_tick(record, pool.tick_spacing, far_end, gone)?;
    shift_tick(&mut behind, pool.tick_spacing, near_end, gone)?;

    let (lower, upper) = if lot.sell0 {
        (&behind, &*record)
    } else {
        (&*record, &behind)
    };
    let range = (
        lot.lower_tick,
        lot.lower_tick + i32::from(pool.tick_spacing),
    );
    debug_assert!(tick == range.0 || tick == range.1);
    let (fee_inside0, fee_inside1) = accrued(pool, range, lower, upper);
    let amount = proceeds(&lot, pool.tick_spacing, lot.liquidity)?;
    lot.filled = Some(Fill {
        amount,
        fee_inside0,
        fee_inside1,
        reward_inside: rewards::inside(pool, range, lower, upper),
    });
    ticks.insert(near, behind);
    Ok((lot, amount))
}

fn order_config(deps: Deps) -> Result<OrderConfig, ContractError> {
    Ok(ORDER_CONFIG.load(deps.storage)?)
}

pub(crate) fn update_config(
    deps: DepsMut,
    info: MessageInfo,
    min_order: Option<Coin>,
    auto_claim: Option<bool>,
) -> Result<Response, ContractError> {
    admin_only(deps.as_ref(), &info)?;
    let mut cfg = order_config(deps.as_ref())?;
    cfg.min_order = min_order.unwrap_or(cfg.min_order);
    cfg.auto_claim = auto_claim.unwrap_or(cfg.auto_claim);
    if cfg.min_order.denom.is_empty() {
        return Err(ContractError::InvalidConfig {
            reason: "the smallest order needs a denom (the amount may be zero)".into(),
        });
    }
    ORDER_CONFIG.save(deps.storage, &cfg)?;
    Ok(Response::new().add_attribute("action", "update_order_config"))
}

/// What an order would be: its step, side, liquidity and the coins it takes.
struct Plan {
    pool: Pool,
    lot: Lot,
    liquidity: Uint128,
    take: (Uint128, Uint128),
}

fn plan(
    deps: Deps,
    pool_id: u64,
    lower_tick: i32,
    denom: &str,
    amount: Uint128,
) -> Result<Plan, ContractError> {
    let pool = load_pool(deps, pool_id)?;
    not_paused(deps, &pool)?;
    let sell0 = if denom == pool.denom0 {
        true
    } else if denom == pool.denom1 {
        false
    } else {
        return Err(ContractError::WrongFunds {
            expected: format!("{} or {}", pool.denom0, pool.denom1),
        });
    };
    let upper_tick = lower_tick.saturating_add(i32::from(pool.tick_spacing));
    check_range(lower_tick, upper_tick, pool.tick_spacing)?;
    let beyond = if sell0 {
        lower_tick > pool.tick
    } else {
        upper_tick <= pool.tick
    };
    if !beyond {
        return Err(ContractError::OrderPrice {});
    }
    let amounts = if sell0 {
        (amount, Uint128::zero())
    } else {
        (Uint128::zero(), amount)
    };
    let add = quote_add(&pool, (lower_tick, upper_tick), amounts)?;
    let min = order_config(deps)?.min_order;
    if let Some(v) = value_in(&pool, &min.denom, add.amount0, add.amount1) {
        if v < min.amount.into() {
            return Err(ContractError::OrderTooSmall {
                min: min.to_string(),
            });
        }
    }
    let lot = Lot {
        pool_id,
        lower_tick,
        sell0,
        liquidity: Uint128::zero(),
        filled: None,
    };
    // refuse here, so that the simulation and the message agree: a step or a lot with no room left
    let (far, near) = ends(&lot, pool.tick_spacing);
    let mut total = add.liquidity;
    for tick in [far, near] {
        if let Some(t) = TICKS.may_load(deps.storage, (pool_id, tick))? {
            if t.liquidity_gross.checked_add(add.liquidity)? > max_per_tick(pool.tick_spacing) {
                return Err(ContractError::TickFull {});
            }
            let open = if sell0 { t.sell0 } else { t.sell1 };
            if let (true, Some(id)) = (tick == far, open) {
                total = total.checked_add(LOTS.load(deps.storage, id)?.liquidity)?;
            }
        }
    }
    // at a price far out of any market the takings of the whole lot would not fit a number
    proceeds(&lot, pool.tick_spacing, total)?;
    Ok(Plan {
        pool,
        lot,
        liquidity: add.liquidity,
        take: (add.amount0, add.amount1),
    })
}

/// Reward growth inside the step of an open lot.
fn reward_inside_now(
    deps: Deps,
    pool: &Pool,
    lot: &Lot,
) -> Result<Vec<cosmwasm_std::Uint256>, ContractError> {
    if pool.rewards.is_empty() {
        return Ok(vec![]);
    }
    let upper_tick = lot.lower_tick + i32::from(pool.tick_spacing);
    let lower = TICKS.load(deps.storage, (lot.pool_id, lot.lower_tick))?;
    let upper = TICKS.load(deps.storage, (lot.pool_id, upper_tick))?;
    Ok(rewards::inside(
        pool,
        (lot.lower_tick, upper_tick),
        &lower,
        &upper,
    ))
}

pub(crate) fn place(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    pool_id: u64,
    lower_tick: i32,
) -> Result<Response, ContractError> {
    let [input] = info.funds.as_slice() else {
        return Err(ContractError::WrongFunds {
            expected: "exactly one coin".into(),
        });
    };
    let Plan {
        mut pool,
        mut lot,
        liquidity,
        take,
    } = plan(
        deps.as_ref(),
        pool_id,
        lower_tick,
        &input.denom,
        input.amount,
    )?;
    // before the ticks: a new one notes where the rewards stand
    rewards::sync(deps.storage, &env, pool_id, &mut pool)?;
    let sell0 = lot.sell0;
    let (far, near) = ends(&lot, pool.tick_spacing);

    let open = TICKS.may_load(deps.storage, (pool_id, far))?.and_then(|t| {
        if sell0 {
            t.sell0
        } else {
            t.sell1
        }
    });
    let lot_id = match open {
        Some(id) => {
            lot = LOTS.load(deps.storage, id)?;
            id
        }
        None => {
            let id = NEXT_LOT.may_load(deps.storage)?.unwrap_or(1);
            NEXT_LOT.save(deps.storage, &(id + 1))?;
            id
        }
    };
    let (far_end, near_end) = if sell0 {
        (End::Upper, End::Lower)
    } else {
        (End::Lower, End::Upper)
    };
    let add = Change::Add(liquidity);
    update_tick(&mut deps, pool_id, &pool, far, far_end, add)?;
    update_tick(&mut deps, pool_id, &pool, near, near_end, add)?;
    let mut record = TICKS.load(deps.storage, (pool_id, far))?;
    if sell0 {
        record.sell0 = Some(lot_id);
    } else {
        record.sell1 = Some(lot_id);
    }
    TICKS.save(deps.storage, (pool_id, far), &record)?;

    lot.liquidity = lot.liquidity.checked_add(liquidity)?;
    LOTS.save(deps.storage, lot_id, &lot)?;
    pool.balance0 = pool.balance0.checked_add(take.0)?;
    pool.balance1 = pool.balance1.checked_add(take.1)?;
    check_caps(&pool, take.0, take.1)?;
    POOLS.save(deps.storage, pool_id, &pool)?;

    let (fee_inside0, fee_inside1) = inside_now(deps.as_ref(), &pool, &lot)?;
    let reward_inside = reward_inside_now(deps.as_ref(), &pool, &lot)?;
    let order_id = NEXT_ORDER.may_load(deps.storage)?.unwrap_or(1);
    NEXT_ORDER.save(deps.storage, &(order_id + 1))?;
    let amount = take.0 + take.1;
    ORDERS.save(
        deps.storage,
        order_id,
        &LimitOrder {
            owner: info.sender.clone(),
            lot_id,
            liquidity,
            amount,
            fee_inside0,
            fee_inside1,
            reward_inside,
        },
    )?;
    OWNED_ORDERS.save(deps.storage, (&info.sender, order_id), &true)?;

    let rest = coin(input.amount.checked_sub(amount)?.u128(), &input.denom);
    Ok(Response::new()
        .add_messages(send(&info.sender, vec![rest]))
        .add_attribute("action", "place_order")
        .add_attribute("pool_id", pool_id.to_string())
        .add_attribute("order_id", order_id.to_string())
        .add_attribute("lot_id", lot_id.to_string())
        .add_attribute("owner", info.sender)
        .add_attribute("lower_tick", lower_tick.to_string())
        .add_attribute("amount", coin(amount.u128(), &input.denom).to_string()))
}

fn load_order(deps: Deps, order_id: u64) -> Result<LimitOrder, ContractError> {
    ORDERS
        .may_load(deps.storage, order_id)?
        .ok_or(ContractError::NoSuchOrder { order_id })
}

pub(crate) fn cancel(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    order_id: u64,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let order = load_order(deps.as_ref(), order_id)?;
    if order.owner != info.sender {
        return Err(ContractError::Unauthorized {});
    }
    let mut lot = LOTS.load(deps.storage, order.lot_id)?;
    if lot.filled.is_some() {
        return Err(ContractError::OrderFilled { order_id });
    }
    let pool_id = lot.pool_id;
    let mut pool = load_pool(deps.as_ref(), pool_id)?;
    rewards::sync(deps.storage, &env, pool_id, &mut pool)?;
    let (lower, upper) = (
        lot.lower_tick,
        lot.lower_tick + i32::from(pool.tick_spacing),
    );
    let (amount0, amount1) = math::amounts_for_liquidity(
        pool.sqrt_price,
        math::sqrt_price_at_tick(lower)?,
        math::sqrt_price_at_tick(upper)?,
        order.liquidity,
        false,
    )?;
    let (inside0, inside1) = inside_now(deps.as_ref(), &pool, &lot)?;
    let fees0 = earned(inside0, order.fee_inside0, order.liquidity)?;
    let fees1 = earned(inside1, order.fee_inside1, order.liquidity)?;
    let reward = rewards::between(
        &reward_inside_now(deps.as_ref(), &pool, &lot)?,
        &order.reward_inside,
        order.liquidity,
    )?;

    let gone = Change::Remove(order.liquidity);
    update_tick(&mut deps, pool_id, &pool, lower, End::Lower, gone)?;
    update_tick(&mut deps, pool_id, &pool, upper, End::Upper, gone)?;
    if lower <= pool.tick && pool.tick < upper {
        pool.liquidity = pool.liquidity.checked_sub(order.liquidity)?;
    }
    lot.liquidity = lot.liquidity.checked_sub(order.liquidity)?;
    if lot.liquidity.is_zero() {
        let (far, _) = ends(&lot, pool.tick_spacing);
        if let Some(mut record) = TICKS.may_load(deps.storage, (pool_id, far))? {
            if lot.sell0 {
                record.sell0 = None;
            } else {
                record.sell1 = None;
            }
            TICKS.save(deps.storage, (pool_id, far), &record)?;
        }
        LOTS.remove(deps.storage, order.lot_id);
    } else {
        LOTS.save(deps.storage, order.lot_id, &lot)?;
    }
    let out0 = amount0.checked_add(fees0)?;
    let out1 = amount1.checked_add(fees1)?;
    pool.balance0 = pool.balance0.checked_sub(out0)?;
    pool.balance1 = pool.balance1.checked_sub(out1)?;
    let reward = rewards::take(&mut pool, &reward);
    rewards::credit(deps.storage, &info.sender, &reward)?;
    POOLS.save(deps.storage, pool_id, &pool)?;
    ORDERS.remove(deps.storage, order_id);
    OWNED_ORDERS.remove(deps.storage, (&info.sender, order_id));
    Ok(Response::new()
        .add_messages(send(&info.sender, pair(&pool, out0, out1)))
        .add_attribute("action", "cancel_order")
        .add_attribute("rewards", coins_text(&reward))
        .add_attribute("pool_id", pool_id.to_string())
        .add_attribute("order_id", order_id.to_string())
        .add_attribute("owner", info.sender)
        .add_attribute("amount0", amount0)
        .add_attribute("amount1", amount1)
        .add_attribute("fees0", fees0)
        .add_attribute("fees1", fees1))
}

pub(crate) fn claim(
    deps: DepsMut,
    info: MessageInfo,
    order_ids: Vec<u64>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    if order_ids.is_empty() || order_ids.len() > MAX_CLAIMS {
        return Err(ContractError::BadClaim { max: MAX_CLAIMS });
    }
    let auto = order_config(deps.as_ref())?.auto_claim;
    let mut res = Response::new().add_attribute("action", "claim_orders");
    // an id given twice is gone the second time, so it fails the whole message
    for order_id in order_ids {
        let order = load_order(deps.as_ref(), order_id)?;
        if order.owner != info.sender && !auto {
            return Err(ContractError::Unauthorized {});
        }
        let mut lot = LOTS.load(deps.storage, order.lot_id)?;
        let Some(mut done) = lot.filled.clone() else {
            return Err(ContractError::OrderNotFilled { order_id });
        };
        let mut pool = load_pool(deps.as_ref(), lot.pool_id)?;
        let principal = proceeds(&lot, pool.tick_spacing, order.liquidity)?.min(done.amount);
        let fees0 = earned(done.fee_inside0, order.fee_inside0, order.liquidity)?;
        let fees1 = earned(done.fee_inside1, order.fee_inside1, order.liquidity)?;
        let reward = rewards::between(&done.reward_inside, &order.reward_inside, order.liquidity)?;
        let reward = rewards::take(&mut pool, &reward);
        rewards::credit(deps.storage, &order.owner, &reward)?;
        pool.balance0 = pool.balance0.checked_sub(fees0)?;
        pool.balance1 = pool.balance1.checked_sub(fees1)?;
        done.amount = done.amount.checked_sub(principal)?;
        lot.liquidity = lot.liquidity.checked_sub(order.liquidity)?;
        if lot.liquidity.is_zero() {
            // what rounding left over goes back to the pool
            if lot.sell0 {
                pool.balance1 = pool.balance1.checked_add(done.amount)?;
            } else {
                pool.balance0 = pool.balance0.checked_add(done.amount)?;
            }
            LOTS.remove(deps.storage, order.lot_id);
        } else {
            lot.filled = Some(done);
            LOTS.save(deps.storage, order.lot_id, &lot)?;
        }
        let (out0, out1) = if lot.sell0 {
            (fees0, fees1.checked_add(principal)?)
        } else {
            (fees0.checked_add(principal)?, fees1)
        };
        POOLS.save(deps.storage, lot.pool_id, &pool)?;
        ORDERS.remove(deps.storage, order_id);
        OWNED_ORDERS.remove(deps.storage, (&order.owner, order_id));
        res = res
            .add_messages(send(&order.owner, pair(&pool, out0, out1)))
            .add_attribute("order_id", order_id.to_string())
            .add_attribute("rewards", coins_text(&reward))
            .add_attribute("owner", order.owner)
            .add_attribute("amount0", out0)
            .add_attribute("amount1", out1);
    }
    Ok(res)
}

pub(crate) fn describe(
    deps: Deps,
    env: &Env,
    order_id: u64,
) -> Result<OrderResponse, ContractError> {
    let order = load_order(deps, order_id)?;
    let lot = LOTS.load(deps.storage, order.lot_id)?;
    let pool = load_pool(deps, lot.pool_id)?;
    let pool = rewards::synced(deps, env, lot.pool_id, pool)?;
    let reward_now = match &lot.filled {
        Some(done) => done.reward_inside.clone(),
        None => reward_inside_now(deps, &pool, &lot)?,
    };
    let reward = rewards::between(&reward_now, &order.reward_inside, order.liquidity)?;
    let (amount0, amount1, inside0, inside1) = match &lot.filled {
        Some(done) => {
            let got = proceeds(&lot, pool.tick_spacing, order.liquidity)?.min(done.amount);
            let (a0, a1) = if lot.sell0 {
                (Uint128::zero(), got)
            } else {
                (got, Uint128::zero())
            };
            (a0, a1, done.fee_inside0, done.fee_inside1)
        }
        None => {
            let (a0, a1) = math::amounts_for_liquidity(
                pool.sqrt_price,
                math::sqrt_price_at_tick(lot.lower_tick)?,
                math::sqrt_price_at_tick(lot.lower_tick + i32::from(pool.tick_spacing))?,
                order.liquidity,
                false,
            )?;
            let (i0, i1) = inside_now(deps, &pool, &lot)?;
            (a0, a1, i0, i1)
        }
    };
    Ok(OrderResponse {
        order_id,
        pool_id: lot.pool_id,
        owner: order.owner.clone(),
        lower_tick: lot.lower_tick,
        upper_tick: lot.lower_tick + i32::from(pool.tick_spacing),
        sell: if lot.sell0 {
            pool.denom0.clone()
        } else {
            pool.denom1.clone()
        },
        amount: order.amount,
        receive: proceeds(&lot, pool.tick_spacing, order.liquidity)?,
        filled: lot.filled.is_some(),
        amount0,
        amount1,
        fees0: earned(inside0, order.fee_inside0, order.liquidity)?,
        fees1: earned(inside1, order.fee_inside1, order.liquidity)?,
        rewards: rewards::coins(&pool, &reward),
    })
}

pub(crate) fn list(
    deps: Deps,
    env: &Env,
    owner: String,
    start_after: Option<u64>,
    limit: usize,
) -> Result<Vec<OrderResponse>, ContractError> {
    let owner = deps.api.addr_validate(&owner)?;
    let ids: Vec<u64> = OWNED_ORDERS
        .prefix(&owner)
        .keys(
            deps.storage,
            start_after.map(Bound::exclusive),
            None,
            Order::Ascending,
        )
        .take(limit)
        .collect::<StdResult<_>>()?;
    ids.into_iter().map(|id| describe(deps, env, id)).collect()
}

pub(crate) fn simulate(
    deps: Deps,
    pool_id: u64,
    lower_tick: i32,
    denom: String,
    amount: Uint128,
) -> Result<SimulateOrderResponse, ContractError> {
    let p = plan(deps, pool_id, lower_tick, &denom, amount)?;
    let take = p.take.0 + p.take.1;
    check_caps(
        &Pool {
            balance0: p.pool.balance0.checked_add(p.take.0)?,
            balance1: p.pool.balance1.checked_add(p.take.1)?,
            ..p.pool.clone()
        },
        p.take.0,
        p.take.1,
    )?;
    Ok(SimulateOrderResponse {
        amount: take,
        receive: proceeds(&p.lot, p.pool.tick_spacing, p.liquidity)?,
    })
}
