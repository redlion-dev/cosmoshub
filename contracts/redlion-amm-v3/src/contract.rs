#[cfg(not(feature = "library"))]
use cosmwasm_std::entry_point;
use cosmwasm_std::{
    coin, to_json_binary, Addr, BankMsg, Binary, Coin, Deps, DepsMut, Env, Int128, MessageInfo,
    Order, Response, StdResult, Uint128, Uint256, Uint512,
};
use cw_storage_plus::Bound;

use crate::error::ContractError;
use crate::math::{self, MathError};
use crate::msg::{
    AddResponse, ExecuteMsg, InstantiateMsg, MigrateMsg, PoolResponse, PositionResponse, QueryMsg,
    SwapResponse, TickResponse,
};
use crate::orders;
use crate::rewards;
use crate::state::{
    Config, FeeTier, Oracle, OrderConfig, Pool, Position, Tick, CONFIG, CONTRACT_INFO,
    CONTRACT_NAME, FEE_CEIL_BPS, FEE_FLOOR_BPS, MAX_TICK_SPACING, MAX_TIERS, NEXT_POOL,
    NEXT_POSITION, ORACLES, ORDER_CONFIG, OWNED, POOLS, POSITIONS, PROTOCOL_SHARE_CEIL_BPS, TICKS,
};
use crate::swap;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const DEFAULT_PAGE: u32 = 30;
const MAX_PAGE: u32 = 100;

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = Config {
        admin: deps.api.addr_validate(&msg.admin)?,
        pending_admin: None,
        treasury: deps.api.addr_validate(&msg.treasury)?,
        public_creation: msg.public_creation,
        creation_fee: msg.creation_fee,
        fee_tiers: msg.fee_tiers,
        protocol_share_bps: msg.protocol_share_bps,
        min_position: msg.min_position,
        paused: false,
    };
    validate_config(&cfg, &env.contract.address)?;
    CONFIG.save(deps.storage, &cfg)?;
    ORDER_CONFIG.save(deps.storage, &first_order_config(&cfg))?;
    NEXT_POOL.save(deps.storage, &1)?;
    NEXT_POSITION.save(deps.storage, &1)?;
    CONTRACT_INFO.save(
        deps.storage,
        &(CONTRACT_NAME.to_string(), VERSION.to_string()),
    )?;
    Ok(Response::new().add_attribute("action", "instantiate"))
}

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn execute(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: ExecuteMsg,
) -> Result<Response, ContractError> {
    match msg {
        ExecuteMsg::CreatePool {
            denom0,
            denom1,
            fee_bps,
            sqrt_price,
        } => create_pool(deps, env, info, denom0, denom1, fee_bps, sqrt_price),
        ExecuteMsg::OpenPosition {
            pool_id,
            lower_tick,
            upper_tick,
            min0,
            min1,
        } => open_position(
            deps,
            env,
            info,
            pool_id,
            (lower_tick, upper_tick),
            (min0, min1),
        ),
        ExecuteMsg::Increase {
            position_id,
            min0,
            min1,
        } => increase(deps, env, info, position_id, (min0, min1)),
        ExecuteMsg::Decrease {
            position_id,
            liquidity,
            min0,
            min1,
        } => decrease(deps, env, info, position_id, liquidity, (min0, min1)),
        ExecuteMsg::Collect { position_id } => collect(deps, env, info, position_id),
        ExecuteMsg::Swap {
            route,
            min_out,
            receiver,
        } => swap::swap(deps, env, info, route, min_out, receiver),
        ExecuteMsg::PlaceOrder {
            pool_id,
            lower_tick,
        } => orders::place(deps, env, info, pool_id, lower_tick),
        ExecuteMsg::CancelOrder { order_id } => orders::cancel(deps, env, info, order_id),
        ExecuteMsg::ClaimOrders { order_ids } => orders::claim(deps, info, order_ids),
        ExecuteMsg::AddIncentive {
            pool_id,
            duration_secs,
        } => rewards::add(deps, env, info, pool_id, duration_secs),
        ExecuteMsg::ReclaimIncentive {
            pool_id,
            program_id,
        } => rewards::reclaim(deps, env, info, pool_id, program_id),
        ExecuteMsg::ClaimRewards { denoms } => rewards::claim(deps, info, denoms),
        ExecuteMsg::SetRewardDenom { denom, min_amount } => {
            rewards::set_denom(deps, info, denom, min_amount)
        }
        ExecuteMsg::RemoveRewardDenom { denom } => rewards::remove_denom(deps, info, denom),
        ExecuteMsg::UpdateOrderConfig {
            min_order,
            auto_claim,
        } => orders::update_config(deps, info, min_order, auto_claim),
        ExecuteMsg::UpdateConfig {
            treasury,
            public_creation,
            creation_fee,
            fee_tiers,
            protocol_share_bps,
            min_position,
        } => {
            let mut cfg = admin_only(deps.as_ref(), &info)?;
            if let Some(t) = treasury {
                cfg.treasury = deps.api.addr_validate(&t)?;
            }
            cfg.public_creation = public_creation.unwrap_or(cfg.public_creation);
            cfg.creation_fee = creation_fee.unwrap_or(cfg.creation_fee);
            cfg.fee_tiers = fee_tiers.unwrap_or(cfg.fee_tiers);
            cfg.protocol_share_bps = protocol_share_bps.unwrap_or(cfg.protocol_share_bps);
            cfg.min_position = min_position.unwrap_or(cfg.min_position);
            validate_config(&cfg, &env.contract.address)?;
            CONFIG.save(deps.storage, &cfg)?;
            Ok(Response::new().add_attribute("action", "update_config"))
        }
        ExecuteMsg::UpdatePool {
            pool_id,
            fee_bps,
            protocol_share_bps,
            max_reserve0,
            max_reserve1,
        } => {
            admin_only(deps.as_ref(), &info)?;
            let mut pool = load_pool(deps.as_ref(), pool_id)?;
            // the tick spacing stays; fees already earned are already counted per unit of liquidity
            pool.fee_bps = fee_bps.unwrap_or(pool.fee_bps);
            pool.protocol_share_bps = protocol_share_bps.unwrap_or(pool.protocol_share_bps);
            pool.max_reserve0 = max_reserve0.unwrap_or(pool.max_reserve0);
            pool.max_reserve1 = max_reserve1.unwrap_or(pool.max_reserve1);
            validate_fee(pool.fee_bps)?;
            validate_protocol_share(pool.protocol_share_bps)?;
            POOLS.save(deps.storage, pool_id, &pool)?;
            Ok(Response::new()
                .add_attribute("action", "update_pool")
                .add_attribute("pool_id", pool_id.to_string()))
        }
        ExecuteMsg::Pause { pool_id } => set_paused(deps, info, pool_id, true),
        ExecuteMsg::Unpause { pool_id } => set_paused(deps, info, pool_id, false),
        ExecuteMsg::ProposeAdmin { new_admin } => {
            let mut cfg = admin_only(deps.as_ref(), &info)?;
            cfg.pending_admin = Some(deps.api.addr_validate(&new_admin)?);
            CONFIG.save(deps.storage, &cfg)?;
            Ok(Response::new().add_attribute("action", "propose_admin"))
        }
        ExecuteMsg::AcceptAdmin {} => {
            no_funds(&info)?;
            let mut cfg = CONFIG.load(deps.storage)?;
            if cfg.pending_admin.as_ref() != Some(&info.sender) {
                return Err(ContractError::Unauthorized {});
            }
            cfg.admin = info.sender;
            cfg.pending_admin = None;
            CONFIG.save(deps.storage, &cfg)?;
            Ok(Response::new().add_attribute("action", "accept_admin"))
        }
    }
}

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn migrate(deps: DepsMut, _env: Env, _msg: MigrateMsg) -> Result<Response, ContractError> {
    let (name, from) = CONTRACT_INFO.load(deps.storage)?;
    let older =
        matches!((version_tuple(&from), version_tuple(VERSION)), (Some(a), Some(b)) if a <= b);
    if name != CONTRACT_NAME || !older {
        return Err(ContractError::WrongMigration {});
    }
    CONTRACT_INFO.save(deps.storage, &(name, VERSION.to_string()))?;
    if ORDER_CONFIG.may_load(deps.storage)?.is_none() {
        let cfg = CONFIG.load(deps.storage)?;
        ORDER_CONFIG.save(deps.storage, &first_order_config(&cfg))?;
    }
    Ok(Response::new()
        .add_attribute("action", "migrate")
        .add_attribute("from_version", from)
        .add_attribute("to_version", VERSION))
}

/// The smallest order starts at the smallest position; filled orders are claimed by their owners.
fn first_order_config(cfg: &Config) -> OrderConfig {
    OrderConfig {
        min_order: cfg.min_position.clone(),
        auto_claim: false,
    }
}

/// Plain `x.y.z` only; pre-release and build suffixes are refused rather than guessed at.
fn version_tuple(v: &str) -> Option<Vec<u64>> {
    let parts: Vec<u64> = v
        .split('.')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    (parts.len() == 3).then_some(parts)
}

fn set_paused(
    deps: DepsMut,
    info: MessageInfo,
    pool_id: Option<u64>,
    paused: bool,
) -> Result<Response, ContractError> {
    let mut cfg = admin_only(deps.as_ref(), &info)?;
    let mut res = Response::new().add_attribute("action", if paused { "pause" } else { "unpause" });
    match pool_id {
        None => {
            cfg.paused = paused;
            CONFIG.save(deps.storage, &cfg)?;
        }
        Some(id) => {
            let mut pool = load_pool(deps.as_ref(), id)?;
            pool.paused = paused;
            POOLS.save(deps.storage, id, &pool)?;
            res = res.add_attribute("pool_id", id.to_string());
        }
    }
    Ok(res)
}

/// Refuses whatever puts money into a pool or trades in it while everything or this pool is stopped.
pub(crate) fn not_paused(deps: Deps, pool: &Pool) -> Result<(), ContractError> {
    if pool.paused || CONFIG.load(deps.storage)?.paused {
        return Err(ContractError::Paused {});
    }
    Ok(())
}

// ---------------------------------------------------------------- checks

fn validate_fee(fee_bps: u16) -> Result<(), ContractError> {
    if !(FEE_FLOOR_BPS..=FEE_CEIL_BPS).contains(&fee_bps) {
        return Err(invalid("a swap fee must be between 1 and 1000 bps"));
    }
    Ok(())
}

fn validate_protocol_share(bps: u16) -> Result<(), ContractError> {
    if bps > PROTOCOL_SHARE_CEIL_BPS {
        return Err(invalid("protocol_share_bps must be at most 2000"));
    }
    Ok(())
}

fn invalid(reason: &str) -> ContractError {
    ContractError::InvalidConfig {
        reason: reason.to_string(),
    }
}

pub(crate) fn no_funds(info: &MessageInfo) -> Result<(), ContractError> {
    if info.funds.is_empty() {
        Ok(())
    } else {
        Err(ContractError::UnexpectedFunds {})
    }
}

pub(crate) fn admin_only(deps: Deps, info: &MessageInfo) -> Result<Config, ContractError> {
    no_funds(info)?;
    let cfg = CONFIG.load(deps.storage)?;
    if info.sender != cfg.admin {
        return Err(ContractError::Unauthorized {});
    }
    Ok(cfg)
}

fn validate_config(cfg: &Config, own: &Addr) -> Result<(), ContractError> {
    if cfg.fee_tiers.is_empty() || cfg.fee_tiers.len() > MAX_TIERS {
        return Err(invalid("between 1 and 10 fee tiers"));
    }
    for (i, t) in cfg.fee_tiers.iter().enumerate() {
        validate_fee(t.fee_bps)?;
        if !(1..=MAX_TICK_SPACING).contains(&t.tick_spacing) {
            return Err(invalid("a tick spacing must be between 1 and 1000"));
        }
        if cfg.fee_tiers[..i].iter().any(|o| o.fee_bps == t.fee_bps) {
            return Err(invalid("one tier for each fee"));
        }
    }
    validate_protocol_share(cfg.protocol_share_bps)?;
    if cfg.creation_fee.denom.is_empty() || cfg.min_position.denom.is_empty() {
        return Err(invalid(
            "the creation fee and the smallest position need a denom (amounts may be zero)",
        ));
    }
    if cfg.treasury == *own {
        return Err(invalid("the treasury cannot be the contract itself"));
    }
    Ok(())
}

// ---------------------------------------------------------------- pools

fn create_pool(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    denom0: String,
    denom1: String,
    fee_bps: u16,
    sqrt_price: Uint256,
) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let mut res = Response::new();
    let by_admin = info.sender == cfg.admin;
    if by_admin {
        no_funds(&info)?;
    } else {
        if !cfg.public_creation {
            return Err(ContractError::Unauthorized {});
        }
        if cfg.paused {
            return Err(ContractError::Paused {});
        }
        let expected: Vec<Coin> = if cfg.creation_fee.amount.is_zero() {
            vec![]
        } else {
            vec![cfg.creation_fee.clone()]
        };
        if info.funds != expected {
            return Err(ContractError::WrongFunds {
                expected: format!("exactly the creation fee {}", cfg.creation_fee),
            });
        }
        res = res.add_messages(send(&cfg.treasury, expected));
    }
    let tier: FeeTier = *cfg
        .fee_tiers
        .iter()
        .find(|t| t.fee_bps == fee_bps)
        .ok_or_else(|| invalid("the fee is not one of the allowed tiers"))?;
    if denom0 == denom1 {
        return Err(invalid("the pair needs two different denoms"));
    }
    for d in [&denom0, &denom1] {
        if deps.querier.query_supply(d)?.amount.is_zero() {
            return Err(ContractError::UnknownDenom { denom: d.clone() });
        }
    }
    let tick = math::tick_at_sqrt_price(sqrt_price)?;
    let id = NEXT_POOL.load(deps.storage)?;
    NEXT_POOL.save(deps.storage, &(id + 1))?;
    let pool = Pool {
        denom0,
        denom1,
        creator: (!by_admin).then_some(info.sender),
        fee_bps,
        tick_spacing: tier.tick_spacing,
        protocol_share_bps: cfg.protocol_share_bps,
        sqrt_price,
        tick,
        liquidity: Uint128::zero(),
        fee_growth0: Uint256::zero(),
        fee_growth1: Uint256::zero(),
        balance0: Uint128::zero(),
        balance1: Uint128::zero(),
        volume0: Uint128::zero(),
        volume1: Uint128::zero(),
        fees0: Uint128::zero(),
        fees1: Uint128::zero(),
        max_reserve0: Uint128::MAX,
        max_reserve1: Uint128::MAX,
        paused: false,
        rewards: vec![],
        reward_time: 0,
    };
    POOLS.save(deps.storage, id, &pool)?;
    ORACLES.save(
        deps.storage,
        id,
        &Oracle {
            price0_cumulative: Uint256::zero(),
            price1_cumulative: Uint256::zero(),
            time: env.block.time,
        },
    )?;
    Ok(res
        .add_attribute("action", "create_pool")
        .add_attribute("pool_id", id.to_string())
        .add_attribute("denom0", pool.denom0)
        .add_attribute("denom1", pool.denom1)
        .add_attribute("fee_bps", fee_bps.to_string()))
}

pub(crate) fn load_pool(deps: Deps, pool_id: u64) -> Result<Pool, ContractError> {
    POOLS
        .may_load(deps.storage, pool_id)?
        .ok_or(ContractError::NoSuchPool { pool_id })
}

fn load_position(deps: Deps, position_id: u64) -> Result<Position, ContractError> {
    POSITIONS
        .may_load(deps.storage, position_id)?
        .ok_or(ContractError::NoSuchPosition { position_id })
}

fn own_position(
    deps: Deps,
    info: &MessageInfo,
    position_id: u64,
) -> Result<Position, ContractError> {
    let position = load_position(deps, position_id)?;
    if position.owner != info.sender {
        return Err(ContractError::Unauthorized {});
    }
    Ok(position)
}

// ---------------------------------------------------------------- ticks and fees

pub(crate) fn check_range(lower: i32, upper: i32, spacing: u16) -> Result<(), ContractError> {
    let s = i32::from(spacing);
    let ok = lower < upper
        && lower % s == 0
        && upper % s == 0
        && lower >= math::MIN_TICK
        && upper <= math::MAX_TICK;
    if ok {
        Ok(())
    } else {
        Err(ContractError::BadRange { spacing })
    }
}

/// The most liquidity one tick may carry: with every tick of the grid full, the sum still fits.
pub(crate) fn max_per_tick(spacing: u16) -> Uint128 {
    let ticks = (math::MAX_TICK / i32::from(spacing)) * 2 + 1;
    Uint128::new(u128::MAX / ticks as u128)
}

#[derive(Clone, Copy)]
pub(crate) enum Change {
    Add(Uint128),
    Remove(Uint128),
}

#[derive(Clone, Copy)]
pub(crate) enum End {
    Lower,
    Upper,
}

/// Adds or removes a position's liquidity at one of its ends. A tick nobody uses is deleted.
pub(crate) fn update_tick(
    deps: &mut DepsMut,
    pool_id: u64,
    pool: &Pool,
    tick: i32,
    end: End,
    change: Change,
) -> Result<(), ContractError> {
    let mut t = match TICKS.may_load(deps.storage, (pool_id, tick))? {
        Some(t) => t,
        // by convention, everything earned so far was earned below a new tick
        None if tick <= pool.tick => Tick {
            fee_outside0: pool.fee_growth0,
            fee_outside1: pool.fee_growth1,
            reward_outside: rewards::new_tick_outside(pool, tick),
            ..Tick::default()
        },
        None => Tick::default(),
    };
    shift_tick(&mut t, pool.tick_spacing, end, change)?;
    if t.liquidity_gross.is_zero() {
        TICKS.remove(deps.storage, (pool_id, tick));
    } else {
        TICKS.save(deps.storage, (pool_id, tick), &t)?;
    }
    Ok(())
}

/// The change to one tick record itself.
pub(crate) fn shift_tick(
    t: &mut Tick,
    spacing: u16,
    end: End,
    change: Change,
) -> Result<(), ContractError> {
    let amount = match change {
        Change::Add(a) | Change::Remove(a) => a,
    };
    let signed = Int128::new(i128::try_from(amount.u128()).map_err(|_| MathError::Overflow)?);
    // crossing upwards enters a range at its lower end and leaves it at its upper end
    let net = match end {
        End::Lower => signed,
        End::Upper => Int128::zero().checked_sub(signed)?,
    };
    match change {
        Change::Add(a) => {
            t.liquidity_gross = t.liquidity_gross.checked_add(a)?;
            if t.liquidity_gross > max_per_tick(spacing) {
                return Err(ContractError::TickFull {});
            }
            t.liquidity_net = t.liquidity_net.checked_add(net)?;
        }
        Change::Remove(a) => {
            t.liquidity_gross = t.liquidity_gross.checked_sub(a)?;
            t.liquidity_net = t.liquidity_net.checked_sub(net)?;
        }
    }
    Ok(())
}

/// The same from tick records that are at hand.
pub(crate) fn accrued(
    pool: &Pool,
    (lower_tick, upper_tick): (i32, i32),
    lower: &Tick,
    upper: &Tick,
) -> (Uint256, Uint256) {
    let one = |global: Uint256, low: Uint256, high: Uint256| {
        let below = if pool.tick >= lower_tick {
            low
        } else {
            global.wrapping_sub(low)
        };
        let above = if pool.tick < upper_tick {
            high
        } else {
            global.wrapping_sub(high)
        };
        global.wrapping_sub(below).wrapping_sub(above)
    };
    (
        one(pool.fee_growth0, lower.fee_outside0, upper.fee_outside0),
        one(pool.fee_growth1, lower.fee_outside1, upper.fee_outside1),
    )
}

pub(crate) fn earned(
    now: Uint256,
    then: Uint256,
    liquidity: Uint128,
) -> Result<Uint128, ContractError> {
    let v = now.wrapping_sub(then).full_mul(Uint256::from(liquidity)) >> 128;
    let v = Uint256::try_from(v).map_err(|_| MathError::Overflow)?;
    Ok(Uint128::try_from(v).map_err(|_| MathError::Overflow)?)
}

/// Moves the fees earned since the last count into what the position is owed. Its ticks must exist.
fn accrue(deps: Deps, position: &mut Position, pool: &Pool) -> Result<(), ContractError> {
    let range = (position.lower_tick, position.upper_tick);
    let lower = TICKS.load(deps.storage, (position.pool_id, range.0))?;
    let upper = TICKS.load(deps.storage, (position.pool_id, range.1))?;
    let (inside0, inside1) = accrued(pool, range, &lower, &upper);
    if !position.liquidity.is_zero() {
        position.owed0 = position.owed0.checked_add(earned(
            inside0,
            position.fee_inside0,
            position.liquidity,
        )?)?;
        position.owed1 = position.owed1.checked_add(earned(
            inside1,
            position.fee_inside1,
            position.liquidity,
        )?)?;
    }
    position.fee_inside0 = inside0;
    position.fee_inside1 = inside1;
    rewards::accrue(position, &rewards::inside(pool, range, &lower, &upper))
}

// ---------------------------------------------------------------- positions

fn in_range(pool: &Pool, position: &Position) -> bool {
    position.lower_tick <= pool.tick && pool.tick < position.upper_tick
}

/// The coins `liquidity` of the position stands for at the current price.
fn holdings(
    pool: &Pool,
    position: &Position,
    liquidity: Uint128,
    round_up: bool,
) -> Result<(Uint128, Uint128), ContractError> {
    Ok(math::amounts_for_liquidity(
        pool.sqrt_price,
        math::sqrt_price_at_tick(position.lower_tick)?,
        math::sqrt_price_at_tick(position.upper_tick)?,
        liquidity,
        round_up,
    )?)
}

/// What `amount0` and `amount1` buy in the range: the liquidity and the coins it takes.
pub(crate) fn quote_add(
    pool: &Pool,
    (lower, upper): (i32, i32),
    (amount0, amount1): (Uint128, Uint128),
) -> Result<AddResponse, ContractError> {
    let (low, high) = (
        math::sqrt_price_at_tick(lower)?,
        math::sqrt_price_at_tick(upper)?,
    );
    let liquidity = math::liquidity_for_amounts(pool.sqrt_price, low, high, amount0, amount1)?;
    if liquidity.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let (take0, take1) = math::amounts_for_liquidity(pool.sqrt_price, low, high, liquidity, true)?;
    Ok(AddResponse {
        liquidity,
        amount0: take0,
        amount1: take1,
    })
}

/// The value of `amount0` and `amount1` in `denom` at the pool price, if the pool holds that coin.
pub(crate) fn value_in(
    pool: &Pool,
    denom: &str,
    amount0: Uint128,
    amount1: Uint128,
) -> Option<Uint512> {
    let squared = Uint512::from(pool.sqrt_price) * Uint512::from(pool.sqrt_price);
    let (a0, a1) = (Uint512::from(amount0), Uint512::from(amount1));
    if denom == pool.denom0 {
        Some(a0 + (a1 << 192) / squared)
    } else if denom == pool.denom1 {
        Some(a1 + ((a0 * squared) >> 192))
    } else {
        None
    }
}

fn check_size(cfg: &Config, pool: &Pool, position: &Position) -> Result<(), ContractError> {
    // holdings rounded up; the conversion between the coins rounds down, so a deposit worth exactly the
    // minimum can fall a unit short of it
    let (a0, a1) = holdings(pool, position, position.liquidity, true)?;
    match value_in(pool, &cfg.min_position.denom, a0, a1) {
        Some(v) if v < Uint512::from(cfg.min_position.amount) => {
            Err(ContractError::PositionTooSmall {
                min: cfg.min_position.to_string(),
            })
        }
        _ => Ok(()),
    }
}

/// Only the coin a deposit adds is held to its cap: fees and swaps may leave a balance above it.
pub(crate) fn check_caps(
    pool: &Pool,
    added0: Uint128,
    added1: Uint128,
) -> Result<(), ContractError> {
    for (denom, added, after, max) in [
        (&pool.denom0, added0, pool.balance0, pool.max_reserve0),
        (&pool.denom1, added1, pool.balance1, pool.max_reserve1),
    ] {
        if !added.is_zero() && after > max {
            return Err(ContractError::CapExceeded {
                denom: denom.clone(),
                max,
                after,
            });
        }
    }
    Ok(())
}

/// The attached amounts of the pool's two coins; anything else would be stuck, so it is refused.
fn attached(info: &MessageInfo, pool: &Pool) -> Result<(Uint128, Uint128), ContractError> {
    let wrong = || ContractError::WrongFunds {
        expected: format!("{} and {}", pool.denom0, pool.denom1),
    };
    let (mut amount0, mut amount1) = (Uint128::zero(), Uint128::zero());
    for c in &info.funds {
        if c.denom == pool.denom0 {
            amount0 = amount0.checked_add(c.amount)?;
        } else if c.denom == pool.denom1 {
            amount1 = amount1.checked_add(c.amount)?;
        } else {
            return Err(wrong());
        }
    }
    if amount0.is_zero() && amount1.is_zero() {
        return Err(wrong());
    }
    Ok((amount0, amount1))
}

fn at_least(got: (Uint128, Uint128), min: (Uint128, Uint128)) -> Result<(), ContractError> {
    for (got, min) in [(got.0, min.0), (got.1, min.1)] {
        if got < min {
            return Err(ContractError::Slippage { got, min });
        }
    }
    Ok(())
}

/// A message for the non-zero amounts, if there are any.
pub(crate) fn send(to: &Addr, coins: Vec<Coin>) -> Option<BankMsg> {
    let amount: Vec<Coin> = coins.into_iter().filter(|c| !c.amount.is_zero()).collect();
    (!amount.is_empty()).then(|| BankMsg::Send {
        to_address: to.to_string(),
        amount,
    })
}

pub(crate) fn pair(pool: &Pool, amount0: Uint128, amount1: Uint128) -> Vec<Coin> {
    let mut coins = vec![
        coin(amount0.u128(), &pool.denom0),
        coin(amount1.u128(), &pool.denom1),
    ];
    coins.sort_by(|a, b| a.denom.cmp(&b.denom));
    coins
}

/// Puts the attached coins into `position` and returns what the range does not take.
fn deposit(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    position_id: u64,
    mut pool: Pool,
    mut position: Position,
    min: (Uint128, Uint128),
) -> Result<Response, ContractError> {
    not_paused(deps.as_ref(), &pool)?;
    let (amount0, amount1) = attached(&info, &pool)?;
    let range = (position.lower_tick, position.upper_tick);
    let add = quote_add(&pool, range, (amount0, amount1))?;
    at_least((add.amount0, add.amount1), min)?;

    let pool_id = position.pool_id;
    rewards::sync(deps.storage, &env, pool_id, &mut pool)?;
    let change = Change::Add(add.liquidity);
    update_tick(
        &mut deps,
        pool_id,
        &pool,
        position.lower_tick,
        End::Lower,
        change,
    )?;
    update_tick(
        &mut deps,
        pool_id,
        &pool,
        position.upper_tick,
        End::Upper,
        change,
    )?;
    // counts nothing for an empty position, only notes where the fees stand
    accrue(deps.as_ref(), &mut position, &pool)?;
    position.liquidity = position.liquidity.checked_add(add.liquidity)?;
    if in_range(&pool, &position) {
        pool.liquidity = pool.liquidity.checked_add(add.liquidity)?;
    }
    pool.balance0 = pool.balance0.checked_add(add.amount0)?;
    pool.balance1 = pool.balance1.checked_add(add.amount1)?;
    check_size(&CONFIG.load(deps.storage)?, &pool, &position)?;
    check_caps(&pool, add.amount0, add.amount1)?;

    POOLS.save(deps.storage, pool_id, &pool)?;
    POSITIONS.save(deps.storage, position_id, &position)?;
    let rest = pair(
        &pool,
        amount0.checked_sub(add.amount0)?,
        amount1.checked_sub(add.amount1)?,
    );
    Ok(Response::new()
        .add_messages(send(&info.sender, rest))
        .add_attribute("pool_id", pool_id.to_string())
        .add_attribute("position_id", position_id.to_string())
        .add_attribute("owner", info.sender)
        .add_attribute("liquidity", add.liquidity)
        .add_attribute("amount0", add.amount0)
        .add_attribute("amount1", add.amount1))
}

fn open_position(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    pool_id: u64,
    (lower_tick, upper_tick): (i32, i32),
    min: (Uint128, Uint128),
) -> Result<Response, ContractError> {
    let pool = load_pool(deps.as_ref(), pool_id)?;
    check_range(lower_tick, upper_tick, pool.tick_spacing)?;
    let position_id = NEXT_POSITION.load(deps.storage)?;
    NEXT_POSITION.save(deps.storage, &(position_id + 1))?;
    OWNED.save(deps.storage, (&info.sender, position_id), &true)?;
    let position = Position {
        owner: info.sender.clone(),
        pool_id,
        lower_tick,
        upper_tick,
        liquidity: Uint128::zero(),
        fee_inside0: Uint256::zero(),
        fee_inside1: Uint256::zero(),
        owed0: Uint128::zero(),
        owed1: Uint128::zero(),
        rewards: vec![],
    };
    Ok(deposit(deps, env, info, position_id, pool, position, min)?
        .add_attribute("action", "open_position"))
}

fn increase(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    position_id: u64,
    min: (Uint128, Uint128),
) -> Result<Response, ContractError> {
    let position = own_position(deps.as_ref(), &info, position_id)?;
    let pool = load_pool(deps.as_ref(), position.pool_id)?;
    Ok(deposit(deps, env, info, position_id, pool, position, min)?
        .add_attribute("action", "increase"))
}

/// Withdrawing works whatever else is stopped. The only admin setting it looks at is the smallest size of
/// what stays behind; taking everything is always allowed.
fn decrease(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    position_id: u64,
    liquidity: Uint128,
    min: (Uint128, Uint128),
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let mut position = own_position(deps.as_ref(), &info, position_id)?;
    if liquidity.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    if liquidity > position.liquidity {
        return Err(ContractError::NotEnoughLiquidity {
            have: position.liquidity,
        });
    }
    let pool_id = position.pool_id;
    let mut pool = load_pool(deps.as_ref(), pool_id)?;
    rewards::sync(deps.storage, &env, pool_id, &mut pool)?;
    accrue(deps.as_ref(), &mut position, &pool)?;
    let (amount0, amount1) = holdings(&pool, &position, liquidity, false)?;
    at_least((amount0, amount1), min)?;

    let change = Change::Remove(liquidity);
    update_tick(
        &mut deps,
        pool_id,
        &pool,
        position.lower_tick,
        End::Lower,
        change,
    )?;
    update_tick(
        &mut deps,
        pool_id,
        &pool,
        position.upper_tick,
        End::Upper,
        change,
    )?;
    if in_range(&pool, &position) {
        pool.liquidity = pool.liquidity.checked_sub(liquidity)?;
    }
    position.liquidity = position.liquidity.checked_sub(liquidity)?;
    let (fees0, fees1) = (position.owed0, position.owed1);
    position.owed0 = Uint128::zero();
    position.owed1 = Uint128::zero();
    let out0 = amount0.checked_add(fees0)?;
    let out1 = amount1.checked_add(fees1)?;
    pool.balance0 = pool.balance0.checked_sub(out0)?;
    pool.balance1 = pool.balance1.checked_sub(out1)?;
    let reward = rewards::take_owed(&mut pool, &mut position);
    rewards::credit(deps.storage, &info.sender, &reward)?;
    let reward_text = coins_text(&reward);

    if position.liquidity.is_zero() {
        POSITIONS.remove(deps.storage, position_id);
        OWNED.remove(deps.storage, (&info.sender, position_id));
    } else {
        check_size(&CONFIG.load(deps.storage)?, &pool, &position)?;
        POSITIONS.save(deps.storage, position_id, &position)?;
    }
    POOLS.save(deps.storage, pool_id, &pool)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, pair(&pool, out0, out1)))
        .add_attribute("rewards", reward_text)
        .add_attribute("action", "decrease")
        .add_attribute("pool_id", pool_id.to_string())
        .add_attribute("position_id", position_id.to_string())
        .add_attribute("owner", info.sender)
        .add_attribute("liquidity", liquidity)
        .add_attribute("amount0", amount0)
        .add_attribute("amount1", amount1)
        .add_attribute("fees0", fees0)
        .add_attribute("fees1", fees1))
}

pub(crate) fn coins_text(coins: &[Coin]) -> String {
    coins
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

fn collect(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    position_id: u64,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let mut position = own_position(deps.as_ref(), &info, position_id)?;
    let mut pool = load_pool(deps.as_ref(), position.pool_id)?;
    rewards::sync(deps.storage, &env, position.pool_id, &mut pool)?;
    accrue(deps.as_ref(), &mut position, &pool)?;
    let (fees0, fees1) = (position.owed0, position.owed1);
    let reward = rewards::take_owed(&mut pool, &mut position);
    if fees0.is_zero() && fees1.is_zero() && reward.is_empty() {
        return Err(ContractError::ZeroAmount {});
    }
    position.owed0 = Uint128::zero();
    position.owed1 = Uint128::zero();
    pool.balance0 = pool.balance0.checked_sub(fees0)?;
    pool.balance1 = pool.balance1.checked_sub(fees1)?;
    POSITIONS.save(deps.storage, position_id, &position)?;
    POOLS.save(deps.storage, position.pool_id, &pool)?;
    rewards::credit(deps.storage, &info.sender, &reward)?;
    let reward_text = coins_text(&reward);
    Ok(Response::new()
        .add_messages(send(&info.sender, pair(&pool, fees0, fees1)))
        .add_attribute("rewards", reward_text)
        .add_attribute("action", "collect")
        .add_attribute("pool_id", position.pool_id.to_string())
        .add_attribute("position_id", position_id.to_string())
        .add_attribute("owner", info.sender)
        .add_attribute("fees0", fees0)
        .add_attribute("fees1", fees1))
}

// ---------------------------------------------------------------- queries

fn describe(deps: Deps, env: &Env, position_id: u64) -> Result<PositionResponse, ContractError> {
    let position = load_position(deps, position_id)?;
    let pool = load_pool(deps, position.pool_id)?;
    let pool = rewards::synced(deps, env, position.pool_id, pool)?;
    let (amount0, amount1) = holdings(&pool, &position, position.liquidity, false)?;
    let mut counted = position.clone();
    accrue(deps, &mut counted, &pool)?;
    let owed: Vec<Uint128> = counted.rewards.iter().map(|m| m.owed).collect();
    Ok(PositionResponse {
        position_id,
        position,
        amount0,
        amount1,
        fees0: counted.owed0,
        fees1: counted.owed1,
        rewards: rewards::coins(&pool, &owed),
    })
}

/// `deposit` without the writes.
fn simulate_add(
    deps: Deps,
    pool_id: u64,
    position_id: Option<u64>,
    (lower, upper): (i32, i32),
    amounts: (Uint128, Uint128),
) -> Result<AddResponse, ContractError> {
    let mut pool = load_pool(deps, pool_id)?;
    check_range(lower, upper, pool.tick_spacing)?;
    not_paused(deps, &pool)?;
    let mut position = match position_id {
        Some(id) => {
            let p = load_position(deps, id)?;
            if (p.pool_id, p.lower_tick, p.upper_tick) != (pool_id, lower, upper) {
                return Err(ContractError::NoSuchPosition { position_id: id });
            }
            p
        }
        // only the range and the liquidity are looked at
        None => Position {
            owner: Addr::unchecked(""),
            pool_id,
            lower_tick: lower,
            upper_tick: upper,
            liquidity: Uint128::zero(),
            fee_inside0: Uint256::zero(),
            fee_inside1: Uint256::zero(),
            owed0: Uint128::zero(),
            owed1: Uint128::zero(),
            rewards: vec![],
        },
    };
    let add = quote_add(&pool, (lower, upper), amounts)?;
    for tick in [lower, upper] {
        let gross = TICKS
            .may_load(deps.storage, (pool_id, tick))?
            .map(|t| t.liquidity_gross)
            .unwrap_or_default();
        if gross.checked_add(add.liquidity)? > max_per_tick(pool.tick_spacing) {
            return Err(ContractError::TickFull {});
        }
    }
    position.liquidity = position.liquidity.checked_add(add.liquidity)?;
    check_size(&CONFIG.load(deps.storage)?, &pool, &position)?;
    pool.balance0 = pool.balance0.checked_add(add.amount0)?;
    pool.balance1 = pool.balance1.checked_add(add.amount1)?;
    check_caps(&pool, add.amount0, add.amount1)?;
    Ok(add)
}

fn page(limit: Option<u32>) -> usize {
    limit.unwrap_or(DEFAULT_PAGE).min(MAX_PAGE) as usize
}

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn query(deps: Deps, env: Env, msg: QueryMsg) -> Result<Binary, ContractError> {
    let out = match msg {
        QueryMsg::Config {} => to_json_binary(&CONFIG.load(deps.storage)?)?,
        QueryMsg::Pool { pool_id } => to_json_binary(&PoolResponse {
            pool_id,
            pool: load_pool(deps, pool_id)?,
        })?,
        QueryMsg::Pools { start_after, limit } => {
            let pools: Vec<PoolResponse> = POOLS
                .range(
                    deps.storage,
                    start_after.map(Bound::exclusive),
                    None,
                    Order::Ascending,
                )
                .take(page(limit))
                .map(|r| r.map(|(pool_id, pool)| PoolResponse { pool_id, pool }))
                .collect::<StdResult<_>>()?;
            to_json_binary(&pools)?
        }
        QueryMsg::Position { position_id } => to_json_binary(&describe(deps, &env, position_id)?)?,
        QueryMsg::Positions {
            owner,
            start_after,
            limit,
        } => {
            let owner = deps.api.addr_validate(&owner)?;
            let ids: Vec<u64> = OWNED
                .prefix(&owner)
                .keys(
                    deps.storage,
                    start_after.map(Bound::exclusive),
                    None,
                    Order::Ascending,
                )
                .take(page(limit))
                .collect::<StdResult<_>>()?;
            let positions = ids
                .into_iter()
                .map(|id| describe(deps, &env, id))
                .collect::<Result<Vec<_>, _>>()?;
            to_json_binary(&positions)?
        }
        QueryMsg::Simulate {
            route,
            denom,
            amount,
        } => {
            let (out, fees) = swap::simulate(deps, &route, denom, amount)?;
            to_json_binary(&SwapResponse { out, fees })?
        }
        QueryMsg::OrderConfig {} => to_json_binary(&ORDER_CONFIG.load(deps.storage)?)?,
        QueryMsg::Order { order_id } => to_json_binary(&orders::describe(deps, &env, order_id)?)?,
        QueryMsg::Incentives {
            pool_id,
            ended_after,
            limit,
        } => to_json_binary(&rewards::incentives(
            deps,
            &env,
            pool_id,
            ended_after,
            page(limit),
        )?)?,
        QueryMsg::RewardDenoms {} => to_json_binary(&rewards::denoms(deps)?)?,
        QueryMsg::RewardBalance { owner } => {
            let owner = deps.api.addr_validate(&owner)?;
            to_json_binary(&rewards::balance(deps, &owner)?)?
        }
        QueryMsg::Orders {
            owner,
            start_after,
            limit,
        } => to_json_binary(&orders::list(deps, &env, owner, start_after, page(limit))?)?,
        QueryMsg::SimulateOrder {
            pool_id,
            lower_tick,
            denom,
            amount,
        } => to_json_binary(&orders::simulate(deps, pool_id, lower_tick, denom, amount)?)?,
        QueryMsg::Observe { pool_id } => {
            let pool = load_pool(deps, pool_id)?;
            to_json_binary(&swap::observe(
                ORACLES.load(deps.storage, pool_id)?,
                &pool,
                &env,
            )?)?
        }
        QueryMsg::Ticks {
            pool_id,
            start_after,
            limit,
        } => {
            load_pool(deps, pool_id)?;
            let ticks: Vec<TickResponse> = TICKS
                .prefix(pool_id)
                .range(
                    deps.storage,
                    start_after.map(Bound::exclusive),
                    None,
                    Order::Ascending,
                )
                .take(page(limit))
                .map(|r| {
                    r.map(|(tick, t)| TickResponse {
                        tick,
                        liquidity_gross: t.liquidity_gross,
                        liquidity_net: t.liquidity_net,
                    })
                })
                .collect::<StdResult<_>>()?;
            to_json_binary(&ticks)?
        }
        QueryMsg::SimulateAdd {
            pool_id,
            position_id,
            lower_tick,
            upper_tick,
            amount0,
            amount1,
        } => {
            let range = (lower_tick, upper_tick);
            to_json_binary(&simulate_add(
                deps,
                pool_id,
                position_id,
                range,
                (amount0, amount1),
            )?)?
        }
    };
    Ok(out)
}
