//! Rewards for liquidity: anyone adds coins that are paid out evenly over time to the liquidity that is
//! active at the price, counted the same way as the swap fees.
//!
//! Before anything changes the price or the liquidity of a pool, the pool is brought up to the block time:
//! what its programs emitted since then is shared over the liquidity that was active. A pool without
//! rewards is left untouched.
//!
//! Why the growth cannot overflow: a program holds less than 2^128 coins and the active liquidity it is shared
//! over is at least one unit, so what one program adds to a Q128 growth stays below 2^256, and what one holder
//! earns stays below 2^128.

use std::collections::BTreeMap;

use cosmwasm_std::{
    coin, Addr, Coin, Deps, DepsMut, Env, MessageInfo, Order, Response, Storage, Uint128, Uint256,
    Uint512,
};

use crate::contract::{admin_only, earned, load_pool, no_funds, not_paused, send};
use crate::error::ContractError;
use crate::math::MathError;
use crate::msg::{IncentivesResponse, ProgramResponse, RewardDenomResponse};
use crate::state::{
    Pool, Position, Program, RewardSlot, Tick, ENDED_PROGRAMS, MAX_DURATION, MAX_PROGRAMS,
    MAX_REWARD_DENOMS, MIN_DURATION, NEXT_PROGRAM, POOLS, PROGRAMS, REWARD_CREDITS, REWARD_DENOMS,
    REWARD_SCALE,
};

fn at(values: &[Uint256], i: usize) -> Uint256 {
    values.get(i).copied().unwrap_or_default()
}

// ---------------------------------------------------------------- the running account of a pool

/// Shares what `programs` emitted up to `now` into the pool's reward growth. Programs that have ended are
/// taken out of the list and returned.
pub(crate) fn advance(
    pool: &mut Pool,
    programs: &mut Vec<Program>,
    now: u64,
) -> Result<Vec<Program>, ContractError> {
    let since = pool.reward_time;
    if now <= since {
        return Ok(vec![]);
    }
    for p in programs.iter_mut() {
        let seconds = now.min(p.end).saturating_sub(since.max(p.start));
        if seconds == 0 {
            continue;
        }
        // at most the program's total times the scale
        let scaled = p
            .rate
            .checked_mul(Uint256::from(seconds))
            .map_err(|_| MathError::Overflow)?;
        if pool.liquidity.is_zero() {
            let emitted = Uint128::try_from(scaled / Uint256::from(REWARD_SCALE))
                .map_err(|_| MathError::Overflow)?;
            p.idle = p.idle.checked_add(emitted)?;
        } else {
            let per_unit = (Uint512::from(scaled) << 128)
                / (Uint512::from(pool.liquidity) * Uint512::from(REWARD_SCALE));
            let per_unit = Uint256::try_from(per_unit).map_err(|_| MathError::Overflow)?;
            let slot = &mut pool.rewards[usize::from(p.slot)];
            slot.growth = slot.growth.wrapping_add(per_unit);
        }
    }
    pool.reward_time = now;
    let (ended, running): (Vec<Program>, Vec<Program>) =
        programs.drain(..).partition(|p| p.end <= now);
    *programs = running;
    Ok(ended)
}

/// Brings the pool up to the block time and writes the programs; the caller writes the pool.
pub(crate) fn sync(
    storage: &mut dyn Storage,
    env: &Env,
    pool_id: u64,
    pool: &mut Pool,
) -> Result<(), ContractError> {
    let now = env.block.time.seconds();
    if pool.rewards.is_empty() || now <= pool.reward_time {
        return Ok(());
    }
    let mut programs = PROGRAMS.may_load(storage, pool_id)?.unwrap_or_default();
    if programs.is_empty() {
        pool.reward_time = now;
        return Ok(());
    }
    let ended = advance(pool, &mut programs, now)?;
    PROGRAMS.save(storage, pool_id, &programs)?;
    for p in ended {
        // only what nobody earned is kept, for its funder
        if !p.idle.is_zero() {
            ENDED_PROGRAMS.save(storage, (pool_id, p.id), &p)?;
        }
    }
    Ok(())
}

/// The pool as `sync` would leave it, for queries.
pub(crate) fn synced(
    deps: Deps,
    env: &Env,
    pool_id: u64,
    mut pool: Pool,
) -> Result<Pool, ContractError> {
    if !pool.rewards.is_empty() {
        let mut programs = PROGRAMS
            .may_load(deps.storage, pool_id)?
            .unwrap_or_default();
        advance(&mut pool, &mut programs, env.block.time.seconds())?;
    }
    Ok(pool)
}

// ---------------------------------------------------------------- ticks, ranges and what is owed

/// The record of a tick nobody used yet: by convention everything earned so far was earned below it.
pub(crate) fn new_tick_outside(pool: &Pool, tick: i32) -> Vec<Uint256> {
    if tick <= pool.tick {
        pool.rewards.iter().map(|s| s.growth).collect()
    } else {
        vec![]
    }
}

/// Turns the outside values of a tick over as the price crosses it.
// kept out of the caller: the Hub refuses a wasm function with more than 100 locals
#[inline(never)]
pub(crate) fn cross(pool: &Pool, tick: &mut Tick) {
    if pool.rewards.is_empty() {
        return;
    }
    tick.reward_outside = pool
        .rewards
        .iter()
        .enumerate()
        .map(|(i, s)| s.growth.wrapping_sub(at(&tick.reward_outside, i)))
        .collect();
}

/// Reward growth inside a range, one value per slot (wrapping, like the fees).
pub(crate) fn inside(
    pool: &Pool,
    (lower_tick, upper_tick): (i32, i32),
    lower: &Tick,
    upper: &Tick,
) -> Vec<Uint256> {
    pool.rewards
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let (low, high) = (at(&lower.reward_outside, i), at(&upper.reward_outside, i));
            let below = if pool.tick >= lower_tick {
                low
            } else {
                s.growth.wrapping_sub(low)
            };
            let above = if pool.tick < upper_tick {
                high
            } else {
                s.growth.wrapping_sub(high)
            };
            s.growth.wrapping_sub(below).wrapping_sub(above)
        })
        .collect()
}

/// Moves what the position earned since the last count into what it is owed.
pub(crate) fn accrue(position: &mut Position, inside: &[Uint256]) -> Result<(), ContractError> {
    if position.rewards.len() < inside.len() {
        position.rewards.resize_with(inside.len(), Default::default);
    }
    for (mark, now) in position.rewards.iter_mut().zip(inside) {
        if !position.liquidity.is_zero() {
            mark.owed = mark
                .owed
                .checked_add(earned(*now, mark.inside, position.liquidity)?)?;
        }
        mark.inside = *now;
    }
    Ok(())
}

/// What `liquidity` earned between the marks `then` and `now`, per slot.
pub(crate) fn between(
    now: &[Uint256],
    then: &[Uint256],
    liquidity: Uint128,
) -> Result<Vec<Uint128>, ContractError> {
    now.iter()
        .enumerate()
        .map(|(i, v)| earned(*v, at(then, i), liquidity))
        .collect()
}

/// The coins for amounts per slot, leaving out what is zero.
pub(crate) fn coins(pool: &Pool, amounts: &[Uint128]) -> Vec<Coin> {
    pool.rewards
        .iter()
        .zip(amounts)
        .filter(|(_, a)| !a.is_zero())
        .map(|(s, a)| coin(a.u128(), &s.denom))
        .collect()
}

/// Takes amounts per slot out of what the pool holds for rewards and returns them as coins. The reward coins
/// are kept apart from the pool balances, and a shortfall pays less instead of failing: rewards never
/// stand in the way of withdrawing.
pub(crate) fn take(pool: &mut Pool, amounts: &[Uint128]) -> Vec<Coin> {
    let paid: Vec<Uint128> = pool
        .rewards
        .iter_mut()
        .zip(amounts)
        .map(|(slot, amount)| {
            let pay = (*amount).min(slot.held);
            slot.held = slot.held.saturating_sub(pay);
            pay
        })
        .collect();
    coins(pool, &paid)
}

/// Everything a position is owed, taken out; its marks are left at zero owed.
pub(crate) fn take_owed(pool: &mut Pool, position: &mut Position) -> Vec<Coin> {
    let owed: Vec<Uint128> = position.rewards.iter().map(|m| m.owed).collect();
    for m in &mut position.rewards {
        m.owed = Uint128::zero();
    }
    take(pool, &owed)
}

// ---------------------------------------------------------------- what waits to be sent

/// Sets coins taken out of a pool aside for `owner`. Only the contract's own books change: nothing here can
/// fail because of the coin.
pub(crate) fn credit(
    storage: &mut dyn Storage,
    owner: &Addr,
    coins: &[Coin],
) -> Result<(), ContractError> {
    for c in coins {
        let key = (owner, c.denom.as_str());
        let had = REWARD_CREDITS.may_load(storage, key)?.unwrap_or_default();
        REWARD_CREDITS.save(storage, key, &had.checked_add(c.amount)?)?;
    }
    Ok(())
}

pub(crate) fn balance(deps: Deps, owner: &Addr) -> Result<Vec<Coin>, ContractError> {
    REWARD_CREDITS
        .prefix(owner)
        .range(deps.storage, None, None, Order::Ascending)
        .map(|r| {
            let (denom, amount) = r?;
            Ok(coin(amount.u128(), denom))
        })
        .collect()
}

/// Works during a pause, like every way out. A coin that cannot be moved is left out by naming the others.
pub(crate) fn claim(
    deps: DepsMut,
    info: MessageInfo,
    denoms: Option<Vec<String>>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let mut out = balance(deps.as_ref(), &info.sender)?;
    if let Some(wanted) = denoms {
        out.retain(|c| wanted.contains(&c.denom));
    }
    if out.is_empty() {
        return Err(ContractError::ZeroAmount {});
    }
    for c in &out {
        REWARD_CREDITS.remove(deps.storage, (&info.sender, &c.denom));
    }
    let text = out
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",");
    Ok(Response::new()
        .add_messages(send(&info.sender, out))
        .add_attribute("action", "claim_rewards")
        .add_attribute("owner", info.sender)
        .add_attribute("rewards", text))
}

// ---------------------------------------------------------------- programs

pub(crate) fn add(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    pool_id: u64,
    duration_secs: u64,
) -> Result<Response, ContractError> {
    let [input] = info.funds.as_slice() else {
        return Err(ContractError::WrongFunds {
            expected: "exactly one coin".into(),
        });
    };
    let min = REWARD_DENOMS
        .may_load(deps.storage, &input.denom)?
        .ok_or_else(|| ContractError::RewardDenomNotAllowed {
            denom: input.denom.clone(),
        })?;
    if input.amount < min {
        return Err(ContractError::IncentiveTooSmall {
            min: coin(min.u128(), &input.denom).to_string(),
        });
    }
    if !(MIN_DURATION..=MAX_DURATION).contains(&duration_secs) {
        return Err(ContractError::BadDuration {
            min: MIN_DURATION,
            max: MAX_DURATION,
        });
    }
    let mut pool = load_pool(deps.as_ref(), pool_id)?;
    not_paused(deps.as_ref(), &pool)?;
    sync(deps.storage, &env, pool_id, &mut pool)?;
    let now = env.block.time.seconds();
    // a slot is given once: ticks and positions refer to it for good
    let slot = match pool.rewards.iter().position(|s| s.denom == input.denom) {
        Some(i) => i,
        None => {
            if pool.rewards.len() >= MAX_REWARD_DENOMS {
                return Err(ContractError::TooManyRewards {
                    max: MAX_REWARD_DENOMS,
                });
            }
            pool.rewards.push(RewardSlot {
                denom: input.denom.clone(),
                growth: Uint256::zero(),
                held: Uint128::zero(),
            });
            pool.rewards.len() - 1
        }
    };
    pool.reward_time = now;
    let mut programs = PROGRAMS
        .may_load(deps.storage, pool_id)?
        .unwrap_or_default();
    if programs.len() >= MAX_PROGRAMS {
        return Err(ContractError::TooManyPrograms { max: MAX_PROGRAMS });
    }
    pool.rewards[slot].held = pool.rewards[slot].held.checked_add(input.amount)?;
    let id = NEXT_PROGRAM.may_load(deps.storage)?.unwrap_or(1);
    NEXT_PROGRAM.save(deps.storage, &(id + 1))?;
    let rate =
        Uint256::from(input.amount) * Uint256::from(REWARD_SCALE) / Uint256::from(duration_secs);
    programs.push(Program {
        id,
        funder: info.sender.clone(),
        slot: slot as u8,
        total: input.amount,
        rate,
        start: now,
        end: now + duration_secs,
        idle: Uint128::zero(),
    });
    PROGRAMS.save(deps.storage, pool_id, &programs)?;
    POOLS.save(deps.storage, pool_id, &pool)?;
    Ok(Response::new()
        .add_attribute("action", "add_incentive")
        .add_attribute("pool_id", pool_id.to_string())
        .add_attribute("program_id", id.to_string())
        .add_attribute("funder", info.sender.clone())
        .add_attribute("reward", input.to_string())
        .add_attribute("end", (now + duration_secs).to_string()))
}

/// What a program emitted while no liquidity was active goes back to its funder once it has ended. Works
/// during a pause, like every way out.
pub(crate) fn reclaim(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    pool_id: u64,
    program_id: u64,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let mut pool = load_pool(deps.as_ref(), pool_id)?;
    sync(deps.storage, &env, pool_id, &mut pool)?;
    let running = PROGRAMS
        .may_load(deps.storage, pool_id)?
        .unwrap_or_default();
    if running.iter().any(|p| p.id == program_id) {
        return Err(ContractError::ProgramRunning { program_id });
    }
    let program = ENDED_PROGRAMS
        .may_load(deps.storage, (pool_id, program_id))?
        .ok_or(ContractError::NoSuchProgram { program_id })?;
    if program.funder != info.sender {
        return Err(ContractError::Unauthorized {});
    }
    let mut amounts = vec![Uint128::zero(); pool.rewards.len()];
    amounts[usize::from(program.slot)] = program.idle;
    let out = take(&mut pool, &amounts);
    ENDED_PROGRAMS.remove(deps.storage, (pool_id, program_id));
    POOLS.save(deps.storage, pool_id, &pool)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, out))
        .add_attribute("action", "reclaim_incentive")
        .add_attribute("pool_id", pool_id.to_string())
        .add_attribute("program_id", program_id.to_string())
        .add_attribute("amount", program.idle))
}

pub(crate) fn set_denom(
    deps: DepsMut,
    info: MessageInfo,
    denom: String,
    min_amount: Uint128,
) -> Result<Response, ContractError> {
    admin_only(deps.as_ref(), &info)?;
    if min_amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    if deps.querier.query_supply(&denom)?.amount.is_zero() {
        return Err(ContractError::UnknownDenom { denom });
    }
    REWARD_DENOMS.save(deps.storage, &denom, &min_amount)?;
    Ok(Response::new()
        .add_attribute("action", "set_reward_denom")
        .add_attribute("denom", denom)
        .add_attribute("min_amount", min_amount))
}

/// Stops new programs in the coin; the running ones pay out and what was earned can be taken.
pub(crate) fn remove_denom(
    deps: DepsMut,
    info: MessageInfo,
    denom: String,
) -> Result<Response, ContractError> {
    admin_only(deps.as_ref(), &info)?;
    REWARD_DENOMS.remove(deps.storage, &denom);
    Ok(Response::new()
        .add_attribute("action", "remove_reward_denom")
        .add_attribute("denom", denom))
}

pub(crate) fn denoms(deps: Deps) -> Result<Vec<RewardDenomResponse>, ContractError> {
    REWARD_DENOMS
        .range(deps.storage, None, None, Order::Ascending)
        .map(|r| {
            let (denom, min_amount) = r?;
            Ok(RewardDenomResponse { denom, min_amount })
        })
        .collect()
}

/// Running programs of a pool, and ended ones that still hold something for their funder.
pub(crate) fn incentives(
    deps: Deps,
    env: &Env,
    pool_id: u64,
    ended_after: Option<u64>,
    limit: usize,
) -> Result<IncentivesResponse, ContractError> {
    let mut pool = load_pool(deps, pool_id)?;
    let mut programs = PROGRAMS
        .may_load(deps.storage, pool_id)?
        .unwrap_or_default();
    let just_ended = advance(&mut pool, &mut programs, env.block.time.seconds())?;
    let denoms: BTreeMap<usize, String> = pool
        .rewards
        .iter()
        .enumerate()
        .map(|(i, s)| (i, s.denom.clone()))
        .collect();
    let show = |p: Program| ProgramResponse {
        program_id: p.id,
        funder: p.funder,
        reward: coin(p.total.u128(), &denoms[&usize::from(p.slot)]),
        start: p.start,
        end: p.end,
        idle: p.idle,
    };
    let mut ended: BTreeMap<u64, Program> = ENDED_PROGRAMS
        .prefix(pool_id)
        .range(
            deps.storage,
            ended_after.map(cw_storage_plus::Bound::exclusive),
            None,
            Order::Ascending,
        )
        .take(limit)
        .map(|r| r.map(|(_, p)| (p.id, p)))
        .collect::<Result<_, _>>()?;
    // ended but not yet written by a message
    for p in just_ended {
        if !p.idle.is_zero() && ended_after.is_none_or(|a| p.id > a) {
            ended.insert(p.id, p);
        }
    }
    Ok(IncentivesResponse {
        running: programs.into_iter().map(show).collect(),
        ended: ended.into_values().take(limit).map(show).collect(),
    })
}
