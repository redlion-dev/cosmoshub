#[cfg(not(feature = "library"))]
use cosmwasm_std::entry_point;
use cosmwasm_std::{
    coin, to_json_binary, Addr, BankMsg, Binary, Coin, Deps, DepsMut, Env, MessageInfo, Order, Response, StdResult,
    Uint128, Uint256,
};
use cw_storage_plus::Bound;

use crate::error::ContractError;
use crate::math::{self, Quote};
use crate::msg::{
    AddResponse, ExecuteMsg, InstantiateMsg, MigrateMsg, PoolResponse, QueryMsg, Receive, RemoveResponse,
    SwapResponse,
};
use crate::state::{
    Config, Oracle, Pool, Reserves, CONFIG, CONTRACT_INFO, CONTRACT_NAME, FEE_CEIL_BPS, FEE_FLOOR_BPS, MAX_HOPS,
    MAX_TIERS, MINIMUM_SHARES, MIN_FIRST_DEPOSIT, NEXT_ID, ORACLES, POOLS, PRICE_SCALE, PROTOCOL_SHARE_CEIL_BPS,
    RESERVES, SHARES,
};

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
        public_creation: false,
        creation_fee: msg.creation_fee,
        fee_tiers: msg.fee_tiers,
        protocol_share_bps: msg.protocol_share_bps,
        paused: false,
    };
    validate_config(&cfg, &env.contract.address)?;
    CONFIG.save(deps.storage, &cfg)?;
    NEXT_ID.save(deps.storage, &1)?;
    CONTRACT_INFO.save(deps.storage, &(CONTRACT_NAME.to_string(), VERSION.to_string()))?;
    Ok(Response::new().add_attribute("action", "instantiate"))
}

fn invalid(reason: &str) -> ContractError {
    ContractError::InvalidConfig { reason: reason.to_string() }
}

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

fn validate_config(cfg: &Config, own: &Addr) -> Result<(), ContractError> {
    if cfg.fee_tiers.is_empty() || cfg.fee_tiers.len() > MAX_TIERS {
        return Err(invalid("between 1 and 10 fee tiers"));
    }
    for t in &cfg.fee_tiers {
        validate_fee(*t)?;
    }
    validate_protocol_share(cfg.protocol_share_bps)?;
    if cfg.creation_fee.denom.is_empty() {
        return Err(invalid("the creation fee needs a denom (the amount may be zero)"));
    }
    if cfg.treasury == *own {
        return Err(invalid("the treasury cannot be the contract itself"));
    }
    Ok(())
}

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn migrate(deps: DepsMut, _env: Env, _msg: MigrateMsg) -> Result<Response, ContractError> {
    let (name, from) = CONTRACT_INFO.load(deps.storage)?;
    let older = matches!((version_tuple(&from), version_tuple(VERSION)), (Some(a), Some(b)) if a <= b);
    if name != CONTRACT_NAME || !older {
        return Err(ContractError::WrongMigration {});
    }
    CONTRACT_INFO.save(deps.storage, &(name, VERSION.to_string()))?;
    Ok(Response::new()
        .add_attribute("action", "migrate")
        .add_attribute("from_version", from)
        .add_attribute("to_version", VERSION))
}

/// Plain `x.y.z` only; pre-release and build suffixes are refused rather than guessed at.
fn version_tuple(v: &str) -> Option<Vec<u64>> {
    let parts: Vec<u64> = v.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    (parts.len() == 3).then_some(parts)
}

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn execute(deps: DepsMut, env: Env, info: MessageInfo, msg: ExecuteMsg) -> Result<Response, ContractError> {
    match msg {
        ExecuteMsg::CreatePool { denom0, denom1, fee_bps } => create_pool(deps, env, info, denom0, denom1, fee_bps),
        ExecuteMsg::AddLiquidity { pool_id, min_shares } => add_liquidity(deps, env, info, pool_id, min_shares),
        ExecuteMsg::RemoveLiquidity { pool_id, shares, receive, min0, min1 } => {
            remove_liquidity(deps, env, info, pool_id, shares, receive, min0, min1)
        }
        ExecuteMsg::Swap { route, min_out, receiver } => swap(deps, env, info, route, min_out, receiver),
        ExecuteMsg::UpdateConfig { treasury, public_creation, creation_fee, fee_tiers, protocol_share_bps } => {
            let mut cfg = admin_only(deps.as_ref(), &info)?;
            if let Some(t) = treasury {
                cfg.treasury = deps.api.addr_validate(&t)?;
            }
            cfg.public_creation = public_creation.unwrap_or(cfg.public_creation);
            cfg.creation_fee = creation_fee.unwrap_or(cfg.creation_fee);
            cfg.fee_tiers = fee_tiers.unwrap_or(cfg.fee_tiers);
            cfg.protocol_share_bps = protocol_share_bps.unwrap_or(cfg.protocol_share_bps);
            validate_config(&cfg, &env.contract.address)?;
            CONFIG.save(deps.storage, &cfg)?;
            Ok(Response::new().add_attribute("action", "update_config"))
        }
        ExecuteMsg::UpdatePool { pool_id, fee_bps, protocol_share_bps, max_reserve0, max_reserve1 } => {
            admin_only(deps.as_ref(), &info)?;
            let mut pool = load_pool(deps.as_ref(), pool_id)?;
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

fn no_funds(info: &MessageInfo) -> Result<(), ContractError> {
    if info.funds.is_empty() {
        Ok(())
    } else {
        Err(ContractError::UnexpectedFunds {})
    }
}

fn admin_only(deps: Deps, info: &MessageInfo) -> Result<Config, ContractError> {
    no_funds(info)?;
    let cfg = CONFIG.load(deps.storage)?;
    if info.sender != cfg.admin {
        return Err(ContractError::Unauthorized {});
    }
    Ok(cfg)
}

fn load_pool(deps: Deps, pool_id: u64) -> Result<Pool, ContractError> {
    POOLS.may_load(deps.storage, pool_id)?.ok_or(ContractError::NoSuchPool { pool_id })
}

/// Pause everything (`None`) or one pool.
fn set_paused(deps: DepsMut, info: MessageInfo, pool_id: Option<u64>, paused: bool) -> Result<Response, ContractError> {
    let mut cfg = admin_only(deps.as_ref(), &info)?;
    match pool_id {
        None => {
            cfg.paused = paused;
            CONFIG.save(deps.storage, &cfg)?;
        }
        Some(id) => {
            let mut pool = load_pool(deps.as_ref(), id)?;
            pool.paused = paused;
            POOLS.save(deps.storage, id, &pool)?;
        }
    }
    Ok(Response::new().add_attribute("action", if paused { "pause" } else { "unpause" }))
}

/// The admin creates for free with any fee in bounds. Others only once `public_creation` is on, with a fee
/// from the tiers, paying exactly the creation fee to the treasury.
fn create_pool(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    denom0: String,
    denom1: String,
    fee_bps: u16,
) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let mut res = Response::new();
    let by_admin = info.sender == cfg.admin;
    if by_admin {
        no_funds(&info)?;
        validate_fee(fee_bps)?;
    } else {
        if !cfg.public_creation {
            return Err(ContractError::Unauthorized {});
        }
        if cfg.paused {
            return Err(ContractError::Paused {});
        }
        if !cfg.fee_tiers.contains(&fee_bps) {
            return Err(invalid("the fee is not one of the allowed tiers"));
        }
        let expected: Vec<Coin> =
            if cfg.creation_fee.amount.is_zero() { vec![] } else { vec![cfg.creation_fee.clone()] };
        if info.funds != expected {
            return Err(ContractError::WrongFunds {
                expected: format!("exactly the creation fee {}", cfg.creation_fee),
            });
        }
        res = res.add_messages(send(&cfg.treasury, expected));
    }
    if denom0 == denom1 {
        return Err(invalid("the pair needs two different denoms"));
    }
    for d in [&denom0, &denom1] {
        if deps.querier.query_supply(d)?.amount.is_zero() {
            return Err(ContractError::UnknownDenom { denom: d.clone() });
        }
    }
    let id = NEXT_ID.load(deps.storage)?;
    NEXT_ID.save(deps.storage, &(id + 1))?;
    let pool = Pool {
        denom0,
        denom1,
        creator: (!by_admin).then_some(info.sender),
        fee_bps,
        protocol_share_bps: cfg.protocol_share_bps,
        max_reserve0: Uint128::MAX,
        max_reserve1: Uint128::MAX,
        paused: false,
    };
    POOLS.save(deps.storage, id, &pool)?;
    RESERVES.save(deps.storage, id, &Reserves::default())?;
    ORACLES.save(
        deps.storage,
        id,
        &Oracle { price0_cumulative: Uint256::zero(), price1_cumulative: Uint256::zero(), time: env.block.time },
    )?;
    Ok(res
        .add_attribute("action", "create_pool")
        .add_attribute("pool_id", id.to_string())
        .add_attribute("denom0", pool.denom0)
        .add_attribute("denom1", pool.denom1)
        .add_attribute("fee_bps", fee_bps.to_string()))
}

// ---------------------------------------------------------------- price accumulators

/// The accumulators up to now, at the price the reserves have had since the last change.
fn observe(oracle: Oracle, res: &Reserves, env: &Env) -> Oracle {
    let elapsed = env.block.time.seconds().saturating_sub(oracle.time.seconds());
    if elapsed == 0 || res.reserve0.is_zero() || res.reserve1.is_zero() {
        return Oracle { time: env.block.time, ..oracle };
    }
    let add = |acc: Uint256, num: Uint128, den: Uint128| -> Uint256 {
        let price = num.full_mul(Uint128::new(PRICE_SCALE)) / Uint256::from(den);
        acc.wrapping_add(price.wrapping_mul(Uint256::from(elapsed)))
    };
    Oracle {
        price0_cumulative: add(oracle.price0_cumulative, res.reserve1, res.reserve0),
        price1_cumulative: add(oracle.price1_cumulative, res.reserve0, res.reserve1),
        time: env.block.time,
    }
}

/// Saves new reserves, first accumulating the price of the old ones.
fn save_reserves(
    deps: DepsMut,
    env: &Env,
    pool_id: u64,
    old: &Reserves,
    new: &Reserves,
) -> Result<(), ContractError> {
    let oracle = observe(ORACLES.load(deps.storage, pool_id)?, old, env);
    ORACLES.save(deps.storage, pool_id, &oracle)?;
    RESERVES.save(deps.storage, pool_id, new)?;
    Ok(())
}

// ---------------------------------------------------------------- planning (pure)

#[derive(Clone, Copy, PartialEq, Debug)]
enum Side {
    Zero,
    One,
}

impl Side {
    fn other(self) -> Side {
        match self {
            Side::Zero => Side::One,
            Side::One => Side::Zero,
        }
    }

    fn denom(self, cfg: &Pool) -> &str {
        match self {
            Side::Zero => &cfg.denom0,
            Side::One => &cfg.denom1,
        }
    }
}

/// Nobody holds shares: before the first deposit, or after everybody has withdrawn.
fn is_empty(res: &Reserves) -> bool {
    res.total_shares <= MINIMUM_SHARES
}

/// Swap `amount` of the `side` coin against `res`. Returns the quote and the reserves afterwards.
fn plan_swap(cfg: &Pool, res: &Reserves, side: Side, amount: Uint128) -> Result<(Quote, Reserves), ContractError> {
    // With only the ownerless shares left the reserves are dust: whatever is paid in would be lost.
    if is_empty(res) {
        return Err(ContractError::NoLiquidity {});
    }
    let (rin, rout) = match side {
        Side::Zero => (res.reserve0, res.reserve1),
        Side::One => (res.reserve1, res.reserve0),
    };
    let q = math::quote(rin, rout, amount, cfg.fee_bps, cfg.protocol_share_bps)?;
    let rin = rin.checked_add(amount - q.protocol)?;
    let rout = rout.checked_sub(q.out)?;
    let mut after = res.clone();
    match side {
        Side::Zero => {
            after.reserve0 = rin;
            after.reserve1 = rout;
            after.volume0 = after.volume0.saturating_add(amount);
            after.fees0 = after.fees0.saturating_add(q.fee);
        }
        Side::One => {
            after.reserve1 = rin;
            after.reserve0 = rout;
            after.volume1 = after.volume1.saturating_add(amount);
            after.fees1 = after.fees1.saturating_add(q.fee);
        }
    }
    Ok((q, after))
}

#[derive(Debug)]
struct Add {
    after: Reserves,
    shares: Uint128,
    /// Fee and protocol part of the swap inside a deposit that was not in proportion.
    fee0: Uint128,
    fee1: Uint128,
    protocol0: Uint128,
    protocol1: Uint128,
}

fn plan_add(cfg: &Pool, res: &Reserves, amount0: Uint128, amount1: Uint128) -> Result<Add, ContractError> {
    let zero = Uint128::zero();
    let mut add = Add {
        after: res.clone(),
        shares: zero,
        fee0: zero,
        fee1: zero,
        protocol0: zero,
        protocol1: zero,
    };
    if is_empty(res) {
        // Also for an emptied pool: a deposit into dust at a dust price could be taken almost entirely by
        // the next trader. The dust left over goes to this depositor.
        if amount0 < MIN_FIRST_DEPOSIT || amount1 < MIN_FIRST_DEPOSIT {
            return Err(ContractError::FirstDepositTooSmall { min: MIN_FIRST_DEPOSIT });
        }
        let total = math::geometric_mean(amount0, amount1)?;
        add.shares = total.checked_sub(MINIMUM_SHARES)?;
        add.after.reserve0 = res.reserve0.checked_add(amount0)?;
        add.after.reserve1 = res.reserve1.checked_add(amount1)?;
        add.after.total_shares = total;
    } else {
        // 1. the part in the pool's proportion, free of charge
        let by0 = math::mul_div(amount0, res.total_shares, res.reserve0)?;
        let by1 = math::mul_div(amount1, res.total_shares, res.reserve1)?;
        let matched = by0.min(by1);
        let used0 = math::mul_div_ceil(matched, res.reserve0, res.total_shares)?;
        let used1 = math::mul_div_ceil(matched, res.reserve1, res.total_shares)?;
        add.after.reserve0 = res.reserve0.checked_add(used0)?;
        add.after.reserve1 = res.reserve1.checked_add(used1)?;
        add.after.total_shares = res.total_shares.checked_add(matched)?;
        add.shares = matched;
        let (left0, left1) = (amount0 - used0, amount1 - used1);

        // 2. the rest of the coin there is too much of: swap a part of it, then deposit both in proportion.
        // What remains of the other coin is rounding and stays with the pool.
        let side = if left0.full_mul(add.after.reserve1) >= left1.full_mul(add.after.reserve0) {
            Side::Zero
        } else {
            Side::One
        };
        let (left, dust, reserve_in) = match side {
            Side::Zero => (left0, left1, add.after.reserve0),
            Side::One => (left1, left0, add.after.reserve1),
        };
        let part = math::swap_part(reserve_in, left, cfg.fee_bps, cfg.protocol_share_bps)?;
        let mut keep = left;
        let mut out = zero;
        if !part.is_zero() {
            let (q, swapped) = plan_swap(cfg, &add.after, side, part)?;
            if !q.out.is_zero() {
                add.after = swapped;
                keep = left - part;
                out = q.out;
                match side {
                    Side::Zero => (add.fee0, add.protocol0) = (q.fee, q.protocol),
                    Side::One => (add.fee1, add.protocol1) = (q.fee, q.protocol),
                }
            }
        }
        let (in0, in1) = match side {
            Side::Zero => (keep, out.checked_add(dust)?),
            Side::One => (out.checked_add(dust)?, keep),
        };
        let after = &mut add.after;
        let extra = math::mul_div(in0, after.total_shares, after.reserve0)?
            .min(math::mul_div(in1, after.total_shares, after.reserve1)?);
        after.reserve0 = after.reserve0.checked_add(in0)?;
        after.reserve1 = after.reserve1.checked_add(in1)?;
        after.total_shares = after.total_shares.checked_add(extra)?;
        add.shares = add.shares.checked_add(extra)?;
    }
    if add.shares.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    for (denom, before, after, max) in [
        (&cfg.denom0, res.reserve0, add.after.reserve0, cfg.max_reserve0),
        (&cfg.denom1, res.reserve1, add.after.reserve1, cfg.max_reserve1),
    ] {
        if after > before && after > max {
            return Err(ContractError::CapExceeded { denom: denom.clone(), max, after });
        }
    }
    Ok(add)
}

#[derive(Debug)]
struct Remove {
    after: Reserves,
    amount0: Uint128,
    amount1: Uint128,
    fee0: Uint128,
    fee1: Uint128,
    protocol0: Uint128,
    protocol1: Uint128,
}

fn plan_remove(cfg: &Pool, res: &Reserves, shares: Uint128, receive: Receive) -> Result<Remove, ContractError> {
    if shares.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    if res.total_shares.is_zero() {
        return Err(ContractError::NoLiquidity {});
    }
    let amount0 = math::mul_div(res.reserve0, shares, res.total_shares)?;
    let amount1 = math::mul_div(res.reserve1, shares, res.total_shares)?;
    let mut rest = res.clone();
    rest.total_shares = rest.total_shares.checked_sub(shares)?;
    rest.reserve0 -= amount0;
    rest.reserve1 -= amount1;
    let zero = Uint128::zero();
    let mut out = Remove {
        after: rest,
        amount0,
        amount1,
        fee0: zero,
        fee1: zero,
        protocol0: zero,
        protocol1: zero,
    };
    let sold = match receive {
        Receive::Both => return Ok(out),
        Receive::Token0 => Side::One,
        Receive::Token1 => Side::Zero,
    };
    let amount = match sold {
        Side::Zero => amount0,
        Side::One => amount1,
    };
    if amount.is_zero() {
        return Ok(out);
    }
    let (q, after) = plan_swap(cfg, &out.after, sold, amount)?;
    if q.out.is_zero() {
        return Ok(out); // too small to sell: pay both coins rather than give one away
    }
    out.after = after;
    match sold {
        Side::Zero => {
            out.amount0 = zero;
            out.amount1 = out.amount1.checked_add(q.out)?;
            (out.fee0, out.protocol0) = (q.fee, q.protocol);
        }
        Side::One => {
            out.amount1 = zero;
            out.amount0 = out.amount0.checked_add(q.out)?;
            (out.fee1, out.protocol1) = (q.fee, q.protocol);
        }
    }
    Ok(out)
}

// ---------------------------------------------------------------- operations

/// Amounts of (coin0, coin1) attached; nothing else is accepted.
fn pool_funds(pool: &Pool, info: &MessageInfo) -> Result<(Uint128, Uint128), ContractError> {
    let wrong = || ContractError::WrongFunds { expected: format!("{} and/or {}", pool.denom0, pool.denom1) };
    let (mut amount0, mut amount1) = (Uint128::zero(), Uint128::zero());
    for c in &info.funds {
        let slot = if c.denom == pool.denom0 {
            &mut amount0
        } else if c.denom == pool.denom1 {
            &mut amount1
        } else {
            return Err(wrong());
        };
        if c.amount.is_zero() || !slot.is_zero() {
            return Err(wrong());
        }
        *slot = c.amount;
    }
    if info.funds.is_empty() {
        return Err(wrong());
    }
    Ok((amount0, amount1))
}

/// A bank send of the non-zero coins, if there are any.
fn send(to: &Addr, coins: Vec<Coin>) -> Option<BankMsg> {
    let amount: Vec<Coin> = coins.into_iter().filter(|c| !c.amount.is_zero()).collect();
    (!amount.is_empty()).then(|| BankMsg::Send { to_address: to.to_string(), amount })
}

fn pair(pool: &Pool, amount0: Uint128, amount1: Uint128) -> Vec<Coin> {
    vec![coin(amount0.u128(), &pool.denom0), coin(amount1.u128(), &pool.denom1)]
}

fn add_liquidity(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    pool_id: u64,
    min_shares: Uint128,
) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let pool = load_pool(deps.as_ref(), pool_id)?;
    let (amount0, amount1) = pool_funds(&pool, &info)?;
    if cfg.paused || pool.paused {
        return Err(ContractError::Paused {});
    }
    let res = RESERVES.load(deps.storage, pool_id)?;
    // The first deposit sets the price, so nobody may slip in before the creator of the pool.
    // The admin has no such right over others' pools: a deposit meant for a pool of its own, sent with a
    // guessed pool id, fails instead of landing in a stranger's pool.
    if is_empty(&res) && info.sender != *pool.creator.as_ref().unwrap_or(&cfg.admin) {
        return Err(ContractError::Unauthorized {});
    }
    let add = plan_add(&pool, &res, amount0, amount1)?;
    if add.shares < min_shares {
        return Err(ContractError::Slippage { got: add.shares, min: min_shares });
    }
    SHARES.update(deps.storage, (pool_id, &info.sender), |s| -> StdResult<_> {
        Ok(s.unwrap_or_default().checked_add(add.shares)?)
    })?;
    save_reserves(deps, &env, pool_id, &res, &add.after)?;
    Ok(Response::new()
        .add_messages(send(&cfg.treasury, pair(&pool, add.protocol0, add.protocol1)))
        .add_attribute("action", "add_liquidity")
        .add_attribute("pool_id", pool_id.to_string())
        .add_attribute("provider", info.sender)
        .add_attribute("amount0", amount0)
        .add_attribute("amount1", amount1)
        .add_attribute("shares", add.shares)
        .add_attribute("fee0", add.fee0)
        .add_attribute("fee1", add.fee1))
}

#[allow(clippy::too_many_arguments)]
fn remove_liquidity(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    pool_id: u64,
    shares: Uint128,
    receive: Receive,
    min0: Uint128,
    min1: Uint128,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let pool = load_pool(deps.as_ref(), pool_id)?;
    // `Both` is the way out that is never closed.
    if (cfg.paused || pool.paused) && receive != Receive::Both {
        return Err(ContractError::Paused {});
    }
    let have = SHARES.may_load(deps.storage, (pool_id, &info.sender))?.unwrap_or_default();
    if shares > have {
        return Err(ContractError::InsufficientShares { have });
    }
    let res = RESERVES.load(deps.storage, pool_id)?;
    let out = plan_remove(&pool, &res, shares, receive)?;
    if out.amount0 < min0 {
        return Err(ContractError::Slippage { got: out.amount0, min: min0 });
    }
    if out.amount1 < min1 {
        return Err(ContractError::Slippage { got: out.amount1, min: min1 });
    }
    let payout = send(&info.sender, pair(&pool, out.amount0, out.amount1)).ok_or(ContractError::ZeroAmount {})?;
    let left = have - shares;
    if left.is_zero() {
        SHARES.remove(deps.storage, (pool_id, &info.sender));
    } else {
        SHARES.save(deps.storage, (pool_id, &info.sender), &left)?;
    }
    save_reserves(deps, &env, pool_id, &res, &out.after)?;
    Ok(Response::new()
        .add_message(payout)
        .add_messages(send(&cfg.treasury, pair(&pool, out.protocol0, out.protocol1)))
        .add_attribute("action", "remove_liquidity")
        .add_attribute("pool_id", pool_id.to_string())
        .add_attribute("provider", info.sender)
        .add_attribute("shares", shares)
        .add_attribute("amount0", out.amount0)
        .add_attribute("amount1", out.amount1)
        .add_attribute("fee0", out.fee0)
        .add_attribute("fee1", out.fee1))
}

/// One step of a route, already computed.
struct Hop {
    pool_id: u64,
    before: Reserves,
    after: Reserves,
    protocol: Coin,
    fee: Coin,
}

/// Walks `route` starting with `input`; every pool may appear once.
fn plan_route(deps: Deps, route: &[u64], input: Coin) -> Result<(Coin, Vec<Hop>), ContractError> {
    if route.is_empty() || route.len() > MAX_HOPS {
        return Err(ContractError::BadRoute {});
    }
    if CONFIG.load(deps.storage)?.paused {
        return Err(ContractError::Paused {});
    }
    let mut coin_in = input;
    let mut hops: Vec<Hop> = Vec::with_capacity(route.len());
    for &pool_id in route {
        if hops.iter().any(|h| h.pool_id == pool_id) {
            return Err(ContractError::BadRoute {});
        }
        let pool = load_pool(deps, pool_id)?;
        if pool.paused {
            return Err(ContractError::Paused {});
        }
        let side = if coin_in.denom == pool.denom0 {
            Side::Zero
        } else if coin_in.denom == pool.denom1 {
            Side::One
        } else {
            return Err(ContractError::WrongFunds { expected: format!("{} or {}", pool.denom0, pool.denom1) });
        };
        let before = RESERVES.load(deps.storage, pool_id)?;
        let (q, after) = plan_swap(&pool, &before, side, coin_in.amount)?;
        if q.out.is_zero() {
            return Err(ContractError::ZeroAmount {});
        }
        hops.push(Hop {
            pool_id,
            before,
            after,
            protocol: coin(q.protocol.u128(), &coin_in.denom),
            fee: coin(q.fee.u128(), &coin_in.denom),
        });
        coin_in = coin(q.out.u128(), side.other().denom(&pool));
    }
    Ok((coin_in, hops))
}

fn swap(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    route: Vec<u64>,
    min_out: Uint128,
    receiver: Option<String>,
) -> Result<Response, ContractError> {
    let [input] = info.funds.as_slice() else {
        return Err(ContractError::WrongFunds { expected: "exactly one coin".into() });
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
        return Err(ContractError::Slippage { got: out.amount, min: min_out });
    }
    let treasury = CONFIG.load(deps.storage)?.treasury;
    let mut res = Response::new().add_messages(send(&receiver, vec![out.clone()]));
    for hop in hops {
        save_reserves(deps.branch(), &env, hop.pool_id, &hop.before, &hop.after)?;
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

// ---------------------------------------------------------------- queries

fn pool_response(deps: Deps, pool_id: u64) -> Result<PoolResponse, ContractError> {
    Ok(PoolResponse {
        pool_id,
        pool: load_pool(deps, pool_id)?,
        reserves: RESERVES.load(deps.storage, pool_id)?,
    })
}

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn query(deps: Deps, env: Env, msg: QueryMsg) -> Result<Binary, ContractError> {
    Ok(match msg {
        QueryMsg::Config {} => to_json_binary(&CONFIG.load(deps.storage)?)?,
        QueryMsg::Pool { pool_id } => to_json_binary(&pool_response(deps, pool_id)?)?,
        QueryMsg::Pools { start_after, limit } => {
            let limit = limit.unwrap_or(DEFAULT_PAGE).min(MAX_PAGE) as usize;
            let ids: Vec<u64> = POOLS
                .keys(deps.storage, start_after.map(Bound::exclusive), None, Order::Ascending)
                .take(limit)
                .collect::<StdResult<_>>()?;
            let pools: Vec<PoolResponse> =
                ids.into_iter().map(|id| pool_response(deps, id)).collect::<Result<_, _>>()?;
            to_json_binary(&pools)?
        }
        QueryMsg::Shares { pool_id, address } => {
            let addr = deps.api.addr_validate(&address)?;
            to_json_binary(&SHARES.may_load(deps.storage, (pool_id, &addr))?.unwrap_or_default())?
        }
        QueryMsg::Simulate { route, denom, amount } => {
            let (out, hops) = plan_route(deps, &route, coin(amount.u128(), denom))?;
            to_json_binary(&SwapResponse { out, fees: hops.into_iter().map(|h| h.fee).collect() })?
        }
        QueryMsg::SimulateAdd { pool_id, amount0, amount1 } => {
            let pool = load_pool(deps, pool_id)?;
            let add = plan_add(&pool, &RESERVES.load(deps.storage, pool_id)?, amount0, amount1)?;
            to_json_binary(&AddResponse { shares: add.shares, fee0: add.fee0, fee1: add.fee1 })?
        }
        QueryMsg::SimulateRemove { pool_id, shares, receive } => {
            let pool = load_pool(deps, pool_id)?;
            let res = RESERVES.load(deps.storage, pool_id)?;
            let free = res.total_shares.saturating_sub(MINIMUM_SHARES);
            if shares > free {
                return Err(ContractError::InsufficientShares { have: free });
            }
            let out = plan_remove(&pool, &res, shares, receive)?;
            to_json_binary(&RemoveResponse {
                amount0: out.amount0,
                amount1: out.amount1,
                fee0: out.fee0,
                fee1: out.fee1,
            })?
        }
        QueryMsg::Observe { pool_id } => {
            let oracle = ORACLES.may_load(deps.storage, pool_id)?.ok_or(ContractError::NoSuchPool { pool_id })?;
            to_json_binary(&observe(oracle, &RESERVES.load(deps.storage, pool_id)?, &env))?
        }
    })
}
