#[cfg(not(feature = "library"))]
use cosmwasm_std::entry_point;
use cosmwasm_std::{
    coin, to_json_binary, Addr, BankMsg, Binary, Coin, Deps, DepsMut, Env, MessageInfo, QuerierWrapper, Reply, Response,
    SubMsg, Timestamp, Uint128, WasmMsg,
};
use serde::Serialize;

use crate::error::ContractError;
use crate::math::{self, ratio, Quote, BPS, ONE};
use crate::msg::{
    ExecuteMsg, InstantiateMsg, MarketResponse, MigrateMsg, PositionResponse, QueryMsg, SignedPrice, SupplierResponse,
};
use crate::state::*;
use crate::{hub, oracle};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SWAP_REPLY: u64 = 1;
/// The upward allowance of the rate guard grows for at most this long without a new anchor.
const MAX_ANCHOR_AGE_SECS: u64 = 14 * 86_400;

/// The one message of redlion-amm this contract sends.
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum AmmMsg {
    Swap {
        route: Vec<u64>,
        min_out: Uint128,
        receiver: Option<String>,
    },
}

fn invalid(reason: &str) -> ContractError {
    ContractError::InvalidConfig { reason: reason.to_string() }
}

fn blocked(reason: &str) -> ContractError {
    ContractError::Blocked { reason: reason.to_string() }
}

// ---------------------------------------------------------------- instantiate, migrate

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let (hub_addr, collateral_denom) = match msg.collateral {
        Collateral::Liatom { hub } => {
            let hub = deps.api.addr_validate(&hub)?;
            let hub_config = hub::config(&deps.querier, &hub)?;
            if (msg.debt_denom == hub_config.bond_denom) != msg.oracle.is_none() {
                return Err(invalid("an ATOM market has no oracle; every other debt coin needs one"));
            }
            (Some(hub), hub_config.liatom_denom)
        }
        Collateral::Coin { denom } => {
            if msg.oracle.is_none() {
                return Err(invalid("a coin as collateral needs an oracle"));
            }
            if deps.querier.query_supply(&denom)?.amount.is_zero() {
                return Err(invalid("the collateral coin does not exist"));
            }
            (None, denom)
        }
    };
    if msg.debt_denom == collateral_denom {
        return Err(invalid("the debt coin cannot be the collateral"));
    }
    if deps.querier.query_supply(&msg.debt_denom)?.amount.is_zero() {
        return Err(invalid("the debt coin does not exist"));
    }
    if let Some(o) = &msg.oracle {
        validate_oracle(o)?;
    }
    let cfg = Config {
        admin: deps.api.addr_validate(&msg.admin)?,
        pending_admin: None,
        treasury: deps.api.addr_validate(&msg.treasury)?,
        keeper: deps.api.addr_validate(&msg.keeper)?,
        hub: hub_addr,
        debt_denom: msg.debt_denom,
        collateral_denom,
        risk: msg.risk,
        rates: msg.rates,
        max_up_bps: msg.max_up_bps,
        max_down_bps: msg.max_down_bps,
        swap: msg.swap,
        oracle: msg.oracle,
        pause: None,
    };
    validate_config(deps.as_ref(), &cfg, &env.contract.address)?;
    CONFIG.save(deps.storage, &cfg)?;
    MARKET.save(
        deps.storage,
        &Market {
            cash: Uint128::zero(),
            scaled_debt: Uint128::zero(),
            index: Uint128::new(ONE),
            accrued_at: env.block.time,
            reserves: Uint128::zero(),
            shares: Uint128::zero(),
            collateral: Uint128::zero(),
            bad_debt: Uint128::zero(),
        },
    )?;
    let (num, den) = collateral_rate(&deps.querier, &cfg)?;
    RATE_MARK.save(deps.storage, &fresh_mark(num, den, env.block.time))?;
    CONTRACT_INFO.save(deps.storage, &(CONTRACT_NAME.to_string(), VERSION.to_string()))?;
    Ok(Response::new()
        .add_attribute("action", "instantiate")
        .add_attribute("debt_denom", cfg.debt_denom)
        .add_attribute("collateral_denom", cfg.collateral_denom))
}

/// Value of a collateral unit in the unit the price is quoted for, as (num, den): the hub rate for liATOM, one for
/// a coin the oracle prices itself. Nothing is asked of anybody in the second case.
fn collateral_rate(querier: &QuerierWrapper, cfg: &Config) -> Result<(Uint128, Uint128), ContractError> {
    match &cfg.hub {
        Some(addr) => hub::rate(querier, addr),
        None => Ok((Uint128::one(), Uint128::one())),
    }
}

fn hub_paused(querier: &QuerierWrapper, cfg: &Config) -> Result<bool, ContractError> {
    Ok(match &cfg.hub {
        Some(addr) => hub::config(querier, addr)?.pause.is_some(),
        None => false,
    })
}

fn fresh_mark(num: Uint128, den: Uint128, now: Timestamp) -> RateMark {
    RateMark { num, den, anchor_num: num, anchor_den: den, anchor_time: now }
}

fn validate_risk(r: &RiskParams) -> Result<(), ContractError> {
    if r.liq_threshold_bps > LIQ_THRESHOLD_CEIL_BPS {
        return Err(invalid("liq_threshold_bps is at most 9000"));
    }
    if r.open_threshold_bps < r.liq_threshold_bps || r.open_threshold_bps > OPEN_THRESHOLD_CEIL_BPS {
        return Err(invalid("open_threshold_bps is between liq_threshold_bps and 9500"));
    }
    if r.max_ltv_bps == 0 || u32::from(r.max_ltv_bps) + u32::from(LTV_GAP_BPS) > u32::from(r.liq_threshold_bps) {
        return Err(invalid("max_ltv_bps is at least 500 below liq_threshold_bps"));
    }
    if r.bonus_bps > BONUS_CEIL_BPS || r.min_bonus_bps > r.bonus_bps {
        return Err(invalid("bonus_bps is at most 1000 and min_bonus_bps at most bonus_bps"));
    }
    // at every threshold the collateral still covers the debt and the bonus
    if u128::from(r.open_threshold_bps) * (BPS + u128::from(r.bonus_bps)) >= BPS * BPS {
        return Err(invalid("open_threshold_bps times (1 + bonus) must be below 100%"));
    }
    if r.reserve_factor_bps > RESERVE_FACTOR_CEIL_BPS {
        return Err(invalid("reserve_factor_bps is at most 2500"));
    }
    if r.min_debt.is_zero() {
        return Err(invalid("min_debt must be positive"));
    }
    Ok(())
}

fn validate_oracle(o: &OracleConfig) -> Result<(), ContractError> {
    let n = o.signers.len();
    if n > MAX_SIGNERS || o.threshold < 2 || usize::from(o.threshold) > n {
        return Err(invalid("at most 5 signers and a threshold of at least 2"));
    }
    for (i, key) in o.signers.iter().enumerate() {
        if key.len() != 33 || !matches!(key[0], 2 | 3) {
            return Err(invalid("signers are 33-byte compressed secp256k1 keys"));
        }
        if o.signers[..i].contains(key) {
            return Err(invalid("a signer is listed twice"));
        }
    }
    if !(10..=180).contains(&o.max_age_secs) || !(10..=o.max_age_secs).contains(&o.liq_max_age_secs) {
        return Err(invalid("max_age_secs is between 10 and 180, liq_max_age_secs between 10 and max_age_secs"));
    }
    if o.max_spread_bps > 200 || !(100..=5_000).contains(&o.jump_bps) || !(60..=86_400).contains(&o.jump_window_secs) {
        return Err(invalid("spread at most 200 bps, jump 100..5000 bps, window 60..86400 s"));
    }
    Ok(())
}

fn validate_config(deps: Deps, cfg: &Config, own: &Addr) -> Result<(), ContractError> {
    validate_risk(&cfg.risk)?;
    let r = &cfg.rates;
    if !(1_000..=9_500).contains(&r.optimal_util_bps)
        || r.base_bps > r.optimal_bps
        || r.optimal_bps > r.max_bps
        || r.max_bps > RATE_CEIL_BPS
    {
        return Err(invalid("rates: base <= optimal <= max <= 10000, optimal use between 10% and 95%"));
    }
    if cfg.max_up_bps > MAX_UP_CEIL_BPS || !(DOWN_FLOOR_BPS..=MAX_DOWN_CEIL_BPS).contains(&cfg.max_down_bps) {
        return Err(invalid("max_up_bps is at most 50, max_down_bps between 2 and 1000"));
    }
    if let Some(s) = &cfg.swap {
        deps.api.addr_validate(&s.amm)?;
        if s.route.is_empty() || s.route.len() > 3 {
            return Err(invalid("a swap route has 1 to 3 pools"));
        }
    }
    if cfg.treasury == *own || cfg.keeper == *own {
        return Err(invalid("the treasury and the keeper cannot be the market itself"));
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

/// Plain `x.y.z` only.
fn version_tuple(v: &str) -> Option<Vec<u64>> {
    let parts: Vec<u64> = v.split('.').map(|p| p.parse().ok()).collect::<Option<_>>()?;
    (parts.len() == 3).then_some(parts)
}

// ---------------------------------------------------------------- execute

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn execute(deps: DepsMut, env: Env, info: MessageInfo, msg: ExecuteMsg) -> Result<Response, ContractError> {
    // nothing may run between the two halves of a liquidation through the swap
    if PENDING.may_load(deps.storage)?.is_some() {
        return Err(ContractError::Busy {});
    }
    match msg {
        ExecuteMsg::Supply { min_shares } => supply(deps, env, info, min_shares),
        ExecuteMsg::Withdraw { shares } => withdraw(deps, env, info, shares),
        ExecuteMsg::AddCollateral {} => add_collateral(deps, info),
        ExecuteMsg::RemoveCollateral { amount, prices } => remove_collateral(deps, env, info, amount, prices),
        ExecuteMsg::Borrow { amount, prices } => borrow(deps, env, info, amount, prices),
        ExecuteMsg::Repay { borrower } => repay(deps, env, info, borrower),
        ExecuteMsg::Liquidate { borrower, min_collateral, prices } => {
            liquidate(deps, env, info, borrower, min_collateral, prices)
        }
        ExecuteMsg::LiquidateViaSwap { borrower, max_repay, min_profit, prices } => {
            liquidate_via_swap(deps, env, info, borrower, max_repay, min_profit, prices)
        }
        ExecuteMsg::CollectReserves {} => collect_reserves(deps, env, info),
        ExecuteMsg::UpdateConfig { treasury, keeper, risk, rates, max_up_bps, max_down_bps, swap, oracle_limits } => {
            let update = Update { treasury, keeper, risk, rates, max_up_bps, max_down_bps, swap, oracle_limits };
            update_config(deps, env, info, update)
        }
        ExecuteMsg::SetSigners { signers, threshold } => set_signers(deps, env, info, signers, threshold),
        ExecuteMsg::Poke { prices } => poke(deps, env, info, prices),
        ExecuteMsg::AcceptRate {} => {
            let cfg = admin_only(deps.as_ref(), &info)?;
            let (num, den) = collateral_rate(&deps.querier, &cfg)?;
            RATE_MARK.save(deps.storage, &fresh_mark(num, den, env.block.time))?;
            Ok(Response::new()
                .add_attribute("action", "accept_rate")
                .add_attribute("num", num)
                .add_attribute("den", den))
        }
        ExecuteMsg::Pause { mode } => set_pause(deps, env, info, Some(mode)),
        ExecuteMsg::Unpause {} => set_pause(deps, env, info, None),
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

/// The amount of the single attached coin, which must be `denom`.
fn one_coin(info: &MessageInfo, denom: &str) -> Result<Uint128, ContractError> {
    match info.funds.as_slice() {
        [c] if c.denom == denom && !c.amount.is_zero() => Ok(c.amount),
        _ => Err(ContractError::WrongFunds { expected: denom.to_string() }),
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

fn send(to: &Addr, amount: Uint128, denom: &str) -> Option<BankMsg> {
    (!amount.is_zero()).then(|| BankMsg::Send { to_address: to.to_string(), amount: vec![coin(amount.u128(), denom)] })
}

// ---------------------------------------------------------------- interest

/// The market with interest up to `now`.
fn accrue(cfg: &Config, mut m: Market, now: Timestamp) -> Result<Market, ContractError> {
    let seconds = now.seconds().saturating_sub(m.accrued_at.seconds());
    if seconds == 0 {
        return Ok(m);
    }
    let debt = math::debt_of(m.scaled_debt, m.index)?;
    let rate = math::borrow_rate(&cfg.rates, math::utilization(m.cash, debt, m.reserves));
    m.index = math::grow_index(m.index, rate, seconds)?;
    let interest = math::debt_of(m.scaled_debt, m.index)?.checked_sub(debt)?;
    let cut = ratio(&[interest.u128(), cfg.risk.reserve_factor_bps.into()], &[BPS], false)?;
    m.reserves = m.reserves.checked_add(cut)?;
    m.accrued_at = now;
    Ok(m)
}

fn load_market(deps: Deps, env: &Env, cfg: &Config) -> Result<Market, ContractError> {
    accrue(cfg, MARKET.load(deps.storage)?, env.block.time)
}

/// What all the shares own together.
fn value_of_shares(m: &Market) -> Result<Uint128, ContractError> {
    let debt = math::debt_of(m.scaled_debt, m.index)?;
    Ok(m.cash.checked_add(debt)?.saturating_sub(m.reserves))
}

/// Thresholds in force: a pending lowering counts once its time has come.
fn thresholds(deps: Deps, env: &Env, cfg: &Config) -> Result<(u16, u16), ContractError> {
    Ok(match PENDING_THRESHOLDS.may_load(deps.storage)? {
        Some(p) if env.block.time >= p.at => (p.liq_threshold_bps, p.open_threshold_bps),
        _ => (cfg.risk.liq_threshold_bps, cfg.risk.open_threshold_bps),
    })
}

// ---------------------------------------------------------------- the hub rate guard and the price

struct Rate {
    num: Uint128,
    den: Uint128,
    borrow_blocked: Option<&'static str>,
    liquidation_blocked: Option<&'static str>,
    /// Whether the marks may be moved to this rate.
    markable: bool,
}

/// Whether num/den is more than `bps` below the mark `base_num / base_den`.
fn fallen(num: Uint128, den: Uint128, base_num: Uint128, base_den: Uint128, bps: u16) -> bool {
    math::greater(
        &[base_num.u128(), den.u128(), BPS - u128::from(bps)],
        &[num.u128(), base_den.u128(), BPS],
    )
}

/// Reads the hub rate and judges it. Fails if the hub does not answer.
///
/// A fall within `max_down_bps` (a slash) stops nothing: a lower rate only values the collateral lower. A deeper
/// fall below the recent rate (the anchor) looks like a fault in the hub and stops liquidations too. A deeper fall
/// below the highest rate ever seen, reached in smaller steps, stops only new risk until the admin accepts it.
fn hub_rate(deps: Deps, env: &Env, cfg: &Config) -> Result<Rate, ContractError> {
    let (num, den) = collateral_rate(&deps.querier, cfg)?;
    let mark = RATE_MARK.load(deps.storage)?;
    let mut out = Rate { num, den, borrow_blocked: None, liquidation_blocked: None, markable: false };
    if fallen(num, den, mark.anchor_num, mark.anchor_den, cfg.max_down_bps) {
        out.borrow_blocked = Some("the hub rate fell too far");
        out.liquidation_blocked = out.borrow_blocked;
        return Ok(out);
    }
    let age = env.block.time.seconds().saturating_sub(mark.anchor_time.seconds());
    let age = age.clamp(ANCHOR_PERIOD_SECS, MAX_ANCHOR_AGE_SECS);
    let day = u128::from(ANCHOR_PERIOD_SECS);
    let allowed = BPS * day + u128::from(cfg.max_up_bps) * u128::from(age);
    if math::greater(&[num.u128(), mark.anchor_den.u128(), BPS, day], &[mark.anchor_num.u128(), den.u128(), allowed]) {
        out.borrow_blocked = Some("the hub rate rose too fast");
        return Ok(out);
    }
    out.markable = true;
    if fallen(num, den, mark.num, mark.den, cfg.max_down_bps) {
        out.borrow_blocked = Some("the hub rate is far below its high; the admin has to accept it");
    }
    Ok(out)
}

/// Everything that must hold before more risk is taken: returns the rate, or why not.
fn rate_for_borrowing(deps: Deps, env: &Env, cfg: &Config) -> Result<Rate, ContractError> {
    let rate = hub_rate(deps, env, cfg)?;
    if let Some(reason) = rate.borrow_blocked {
        return Err(blocked(reason));
    }
    if hub_paused(&deps.querier, cfg)? {
        return Err(blocked("the hub is paused"));
    }
    Ok(rate)
}

/// The anchor follows a fall at once, so that falls which are each acceptable do not add up against an old mark.
/// Returns whether it moved.
fn lower_anchor(mark: &mut RateMark, rate: &Rate) -> bool {
    let lower = math::greater(&[mark.anchor_num.u128(), rate.den.u128()], &[rate.num.u128(), mark.anchor_den.u128()]);
    if lower {
        mark.anchor_num = rate.num;
        mark.anchor_den = rate.den;
    }
    lower
}

/// Moves the guard's marks after a rate passed it.
fn mark_rate(deps: DepsMut, env: &Env, rate: &Rate) -> Result<(), ContractError> {
    let mut mark = RATE_MARK.load(deps.storage)?;
    if math::greater(&[rate.num.u128(), mark.den.u128()], &[mark.num.u128(), rate.den.u128()]) {
        mark.num = rate.num;
        mark.den = rate.den;
    }
    if env.block.time.seconds().saturating_sub(mark.anchor_time.seconds()) >= ANCHOR_PERIOD_SECS {
        mark.anchor_num = rate.num;
        mark.anchor_den = rate.den;
        mark.anchor_time = env.block.time;
    } else {
        lower_anchor(&mut mark, rate);
    }
    RATE_MARK.save(deps.storage, &mark)?;
    Ok(())
}

/// Anybody may move the rate guard's marks to a rate that passes it. Only borrowing and withdrawing would do so
/// otherwise, and after a long quiet spell honest staking yield alone would exceed the allowance. With signed prices
/// it also moves the anchor of the price jump guard, by one step at most, towards a price that is beyond it.
fn poke(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    prices: Option<Vec<SignedPrice>>,
) -> Result<Response, ContractError> {
    if !info.funds.is_empty() {
        return Err(invalid("poke takes no funds"));
    }
    let cfg = CONFIG.load(deps.storage)?;
    let rate = hub_rate(deps.as_ref(), &env, &cfg)?;
    if !rate.markable {
        return Err(blocked(rate.borrow_blocked.unwrap_or("the hub rate is not accepted")));
    }
    // A paused market or hub may be paused because its rate is wrong: nothing is raised meanwhile. A fall is
    // still followed, since liquidations go on while the hub is paused. A fully paused market takes no price.
    let full = cfg.pause == Some(PauseMode::Full);
    let prices = prices.filter(|_| !full);
    let paused = if full {
        Some("paused")
    } else if hub_paused(&deps.querier, &cfg)? {
        Some("the hub is paused")
    } else {
        None
    };
    match paused {
        None => mark_rate(deps.branch(), &env, &rate)?,
        Some(reason) => {
            let mut mark = RATE_MARK.load(deps.storage)?;
            if lower_anchor(&mut mark, &rate) {
                RATE_MARK.save(deps.storage, &mark)?;
            } else if prices.is_none() {
                return Err(blocked(reason));
            }
        }
    }
    if prices.is_some() {
        walk_price(deps, &env, &cfg, &rate, prices)?;
    }
    Ok(Response::new().add_attribute("action", "poke"))
}

/// Takes a signed price into the price mark. One beyond the jump guard moves the anchor by `jump_bps` towards it,
/// once per window: borrowing reopens by itself after a real move, a forged price needs many visible transactions.
fn walk_price(
    deps: DepsMut,
    env: &Env,
    cfg: &Config,
    rate: &Rate,
    prices: Option<Vec<SignedPrice>>,
) -> Result<(), ContractError> {
    let p = priced(deps.as_ref(), env, cfg, rate, prices, false)?;
    let (Some(mut mark), Some(o)) = (p.mark, &cfg.oracle) else { return Ok(()) };
    let age = env.block.time.seconds().saturating_sub(mark.anchor_time.seconds());
    if p.jumped && age >= o.jump_window_secs {
        let step = mark.anchor_price.multiply_ratio(u128::from(o.jump_bps), BPS);
        mark.anchor_price = if mark.price > mark.anchor_price {
            mark.anchor_price.checked_add(step)?
        } else {
            mark.anchor_price.checked_sub(step)?
        };
        mark.anchor_time = env.block.time;
    }
    PRICE_MARK.save(deps.storage, &mark)?;
    Ok(())
}

fn oracle_config(deps: Deps, env: &Env, cfg: &Config) -> Result<Option<OracleConfig>, ContractError> {
    let Some(mut o) = cfg.oracle.clone() else { return Ok(None) };
    if let Some(p) = PENDING_SIGNERS.may_load(deps.storage)? {
        if env.block.time >= p.at {
            o.signers = p.signers;
            o.threshold = p.threshold;
        }
    }
    Ok(Some(o))
}

struct Priced {
    quote: Quote,
    /// New price mark to store, in a market with an oracle.
    mark: Option<PriceMark>,
    /// The price moved too far too fast: no new borrowing.
    jumped: bool,
}

fn priced(
    deps: Deps,
    env: &Env,
    cfg: &Config,
    rate: &Rate,
    prices: Option<Vec<SignedPrice>>,
    liquidating: bool,
) -> Result<Priced, ContractError> {
    let quote = |price| Quote { num: rate.num, den: rate.den, price };
    let signed = prices.unwrap_or_default();
    let Some(o) = oracle_config(deps, env, cfg)? else {
        if !signed.is_empty() {
            return Err(ContractError::BadPrice { reason: "this market takes no prices".into() });
        }
        return Ok(Priced { quote: quote(Uint128::new(ONE)), mark: None, jumped: false });
    };
    let max_age = if liquidating { o.liq_max_age_secs } else { o.max_age_secs };
    let (price, signed_at) = oracle::price(deps.api, env, &o, &signed, max_age)?;
    let mut mark = PriceMark { price, signed_at, anchor_price: price, anchor_time: env.block.time };
    let mut jumped = false;
    if let Some(last) = PRICE_MARK.may_load(deps.storage)? {
        if signed_at < last.signed_at {
            return Err(ContractError::BadPrice { reason: "older than a price already used".into() });
        }
        // The anchor is never forgotten: it follows a price within `jump_bps` of it, at most once per window.
        let moved = price.abs_diff(last.anchor_price);
        jumped = math::greater(&[moved.u128(), BPS], &[last.anchor_price.u128(), o.jump_bps.into()]);
        if jumped || env.block.time.seconds().saturating_sub(last.anchor_time.seconds()) < o.jump_window_secs {
            mark.anchor_price = last.anchor_price;
            mark.anchor_time = last.anchor_time;
        }
    }
    Ok(Priced { quote: quote(price), mark: Some(mark), jumped })
}

/// The quote for borrowing or taking collateral out, with all guards; stores the marks.
fn quote_for_borrowing(
    mut deps: DepsMut,
    env: &Env,
    cfg: &Config,
    prices: Option<Vec<SignedPrice>>,
) -> Result<Quote, ContractError> {
    let rate = rate_for_borrowing(deps.as_ref(), env, cfg)?;
    let p = priced(deps.as_ref(), env, cfg, &rate, prices, false)?;
    if p.jumped {
        return Err(blocked("the price moved too fast; poke the market with it and wait"));
    }
    if let Some(mark) = &p.mark {
        PRICE_MARK.save(deps.storage, mark)?;
    }
    mark_rate(deps.branch(), env, &rate)?;
    Ok(p.quote)
}

// ---------------------------------------------------------------- suppliers

fn supply(deps: DepsMut, env: Env, info: MessageInfo, min_shares: Uint128) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let amount = one_coin(&info, &cfg.debt_denom)?;
    if cfg.pause.is_some() {
        return Err(ContractError::Paused {});
    }
    let mut m = load_market(deps.as_ref(), &env, &cfg)?;
    let value = value_of_shares(&m)?;
    let (minted, total) = if m.shares.is_zero() {
        if amount < MIN_FIRST_SUPPLY {
            return Err(ContractError::FirstSupplyTooSmall { min: MIN_FIRST_SUPPLY });
        }
        (amount.checked_sub(MINIMUM_SHARES)?, amount)
    } else {
        if value.is_zero() {
            return Err(ContractError::Wiped {});
        }
        let minted = ratio(&[amount.u128(), m.shares.u128()], &[value.u128()], false)?;
        (minted, m.shares.checked_add(minted)?)
    };
    if minted.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    if minted < min_shares {
        return Err(ContractError::Slippage { got: minted, min: min_shares });
    }
    if value.checked_add(amount)? > cfg.risk.supply_cap {
        return Err(ContractError::CapExceeded { what: "supply".into(), max: cfg.risk.supply_cap });
    }
    m.shares = total;
    m.cash = m.cash.checked_add(amount)?;
    MARKET.save(deps.storage, &m)?;
    let mine = SHARES.may_load(deps.storage, &info.sender)?.unwrap_or_default().checked_add(minted)?;
    SHARES.save(deps.storage, &info.sender, &mine)?;
    Ok(Response::new()
        .add_attribute("action", "supply")
        .add_attribute("supplier", info.sender)
        .add_attribute("amount", amount)
        .add_attribute("shares", minted))
}

fn withdraw(deps: DepsMut, env: Env, info: MessageInfo, shares: Uint128) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let have = SHARES.may_load(deps.storage, &info.sender)?.unwrap_or_default();
    if shares > have {
        return Err(ContractError::InsufficientShares { have });
    }
    if shares.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let mut m = load_market(deps.as_ref(), &env, &cfg)?;
    let amount = ratio(&[shares.u128(), value_of_shares(&m)?.u128()], &[m.shares.u128()], false)?;
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    if amount > m.cash {
        return Err(ContractError::NotEnoughCash { cash: m.cash });
    }
    m.cash -= amount;
    m.shares = m.shares.checked_sub(shares)?;
    MARKET.save(deps.storage, &m)?;
    if shares == have {
        SHARES.remove(deps.storage, &info.sender);
    } else {
        SHARES.save(deps.storage, &info.sender, &(have - shares))?;
    }
    Ok(Response::new()
        .add_messages(send(&info.sender, amount, &cfg.debt_denom))
        .add_attribute("action", "withdraw")
        .add_attribute("supplier", info.sender)
        .add_attribute("amount", amount)
        .add_attribute("shares", shares))
}

fn collect_reserves(deps: DepsMut, env: Env, info: MessageInfo) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let mut m = load_market(deps.as_ref(), &env, &cfg)?;
    let amount = m.reserves.min(m.cash);
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    m.cash -= amount;
    m.reserves -= amount;
    MARKET.save(deps.storage, &m)?;
    Ok(Response::new()
        .add_messages(send(&cfg.treasury, amount, &cfg.debt_denom))
        .add_attribute("action", "collect_reserves")
        .add_attribute("amount", amount))
}

// ---------------------------------------------------------------- borrowers

fn position(deps: Deps, who: &Addr) -> Result<Position, ContractError> {
    Ok(POSITIONS.may_load(deps.storage, who)?.unwrap_or_default())
}

fn save_position(deps: DepsMut, who: &Addr, p: &Position) -> Result<(), ContractError> {
    if p.collateral.is_zero() && p.scaled_debt.is_zero() {
        POSITIONS.remove(deps.storage, who);
    } else {
        POSITIONS.save(deps.storage, who, p)?;
    }
    Ok(())
}

fn add_collateral(deps: DepsMut, info: MessageInfo) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let amount = one_coin(&info, &cfg.collateral_denom)?;
    let mut p = position(deps.as_ref(), &info.sender)?;
    p.collateral = p.collateral.checked_add(amount)?;
    // collateral does not enter the interest, so no accrual is needed
    let mut m = MARKET.load(deps.storage)?;
    m.collateral = m.collateral.checked_add(amount)?;
    MARKET.save(deps.storage, &m)?;
    POSITIONS.save(deps.storage, &info.sender, &p)?;
    Ok(Response::new()
        .add_attribute("action", "add_collateral")
        .add_attribute("borrower", info.sender)
        .add_attribute("amount", amount))
}

fn remove_collateral(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    amount: Uint128,
    prices: Option<Vec<SignedPrice>>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let mut p = position(deps.as_ref(), &info.sender)?;
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    if amount > p.collateral {
        return Err(ContractError::InsufficientCollateral { have: p.collateral });
    }
    p.collateral -= amount;
    let mut m = load_market(deps.as_ref(), &env, &cfg)?;
    // Without a debt the collateral is simply the owner's: no price, no pause, no hub.
    if !p.scaled_debt.is_zero() {
        if cfg.pause == Some(PauseMode::Full) {
            return Err(ContractError::Paused {});
        }
        let quote = quote_for_borrowing(deps.branch(), &env, &cfg, prices)?;
        if quote.above(math::debt_of(p.scaled_debt, m.index)?, p.collateral, cfg.risk.max_ltv_bps)? {
            return Err(ContractError::LtvTooHigh {});
        }
    }
    m.collateral = m.collateral.checked_sub(amount)?;
    MARKET.save(deps.storage, &m)?;
    save_position(deps, &info.sender, &p)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, amount, &cfg.collateral_denom))
        .add_attribute("action", "remove_collateral")
        .add_attribute("borrower", info.sender)
        .add_attribute("amount", amount))
}

fn borrow(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    amount: Uint128,
    prices: Option<Vec<SignedPrice>>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    if cfg.pause.is_some() {
        return Err(ContractError::Paused {});
    }
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let mut m = load_market(deps.as_ref(), &env, &cfg)?;
    let quote = quote_for_borrowing(deps.branch(), &env, &cfg, prices)?;
    if amount > m.cash {
        return Err(ContractError::NotEnoughCash { cash: m.cash });
    }
    let mut p = position(deps.as_ref(), &info.sender)?;
    let scaled = ratio(&[amount.u128(), ONE], &[m.index.u128()], true)?;
    p.scaled_debt = p.scaled_debt.checked_add(scaled)?;
    m.scaled_debt = m.scaled_debt.checked_add(scaled)?;
    m.cash -= amount;
    let debt = math::debt_of(p.scaled_debt, m.index)?;
    if debt < cfg.risk.min_debt {
        return Err(ContractError::DebtTooSmall { min: cfg.risk.min_debt });
    }
    if math::debt_of(m.scaled_debt, m.index)? > cfg.risk.borrow_cap {
        return Err(ContractError::CapExceeded { what: "borrow".into(), max: cfg.risk.borrow_cap });
    }
    if quote.above(debt, p.collateral, cfg.risk.max_ltv_bps)? {
        return Err(ContractError::LtvTooHigh {});
    }
    MARKET.save(deps.storage, &m)?;
    POSITIONS.save(deps.storage, &info.sender, &p)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, amount, &cfg.debt_denom))
        .add_attribute("action", "borrow")
        .add_attribute("borrower", info.sender)
        .add_attribute("amount", amount)
        .add_attribute("debt", debt))
}

fn repay(deps: DepsMut, env: Env, info: MessageInfo, borrower: Option<String>) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let amount = one_coin(&info, &cfg.debt_denom)?;
    let borrower = match borrower {
        Some(b) => deps.api.addr_validate(&b)?,
        None => info.sender.clone(),
    };
    let mut m = load_market(deps.as_ref(), &env, &cfg)?;
    let mut p = position(deps.as_ref(), &borrower)?;
    let owed = math::debt_of(p.scaled_debt, m.index)?;
    if owed.is_zero() {
        return Err(ContractError::NoDebt {});
    }
    let paid = amount.min(owed);
    let reduced = if paid == owed {
        p.scaled_debt
    } else {
        if owed - paid < cfg.risk.min_debt {
            return Err(ContractError::DebtTooSmall { min: cfg.risk.min_debt });
        }
        ratio(&[paid.u128(), ONE], &[m.index.u128()], false)?
    };
    if reduced.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    p.scaled_debt -= reduced;
    m.scaled_debt = m.scaled_debt.checked_sub(reduced)?;
    m.cash = m.cash.checked_add(paid)?;
    MARKET.save(deps.storage, &m)?;
    save_position(deps, &borrower, &p)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, amount - paid, &cfg.debt_denom))
        .add_attribute("action", "repay")
        .add_attribute("borrower", borrower)
        .add_attribute("payer", info.sender)
        .add_attribute("amount", paid))
}

// ---------------------------------------------------------------- liquidation

struct Liquidation {
    borrower: Addr,
    repay: Uint128,
    seize: Uint128,
    bad_debt: Uint128,
}

/// Checks that `liquidator` may liquidate `borrower` now, takes up to `max_repay` of the debt off the position
/// together with the collateral it buys, and writes off what has no collateral left. A loss for the suppliers can
/// only be booked by the keeper: others may liquidate while the collateral covers the debt and the smallest bonus. The market's cash is not
/// touched: the caller adds the repayment when it has it.
#[allow(clippy::too_many_arguments)]
fn take_collateral(
    mut deps: DepsMut,
    env: &Env,
    cfg: &Config,
    m: &mut Market,
    liquidator: &Addr,
    borrower: &str,
    max_repay: Uint128,
    prices: Option<Vec<SignedPrice>>,
) -> Result<Liquidation, ContractError> {
    if cfg.pause == Some(PauseMode::Full) {
        return Err(ContractError::Paused {});
    }
    if let Some(at) = LIQUIDATIONS_FROM.may_load(deps.storage)? {
        if env.block.time < at {
            return Err(ContractError::LiquidationGrace { at: at.seconds() });
        }
    }
    let borrower = deps.api.addr_validate(borrower)?;
    let rate = hub_rate(deps.as_ref(), env, cfg)?;
    if let Some(reason) = rate.liquidation_blocked {
        return Err(blocked(reason));
    }
    let Priced { quote, mark, .. } = priced(deps.as_ref(), env, cfg, &rate, prices, true)?;
    if let Some(mark) = &mark {
        PRICE_MARK.save(deps.storage, mark)?;
    }
    let mut p = position(deps.as_ref(), &borrower)?;
    let debt = math::debt_of(p.scaled_debt, m.index)?;
    if debt.is_zero() {
        return Err(ContractError::NoDebt {});
    }
    let (liq, open) = thresholds(deps.as_ref(), env, cfg)?;
    let threshold = if *liquidator == cfg.keeper { liq } else { open };
    if !quote.above(debt, p.collateral, threshold)? {
        return Err(ContractError::Healthy {});
    }

    let value = quote.value(p.collateral)?;
    let under_water = math::greater(&[debt.u128(), BPS + u128::from(cfg.risk.min_bonus_bps)], &[value.u128(), BPS]);
    if under_water && *liquidator != cfg.keeper {
        return Err(ContractError::KeeperOnly {});
    }

    // half of the debt, unless half would leave it unhealable or too small
    let half = debt / Uint128::new(2);
    let full = cfg.risk.bonus_bps;
    let deep = math::greater(&[debt.u128(), BPS + u128::from(full)], &[value.u128(), BPS]);
    // Collateral that no longer pays the full bonus over the debt pays what it has over it, so that suppliers
    // do not buy the liquidator's bonus out of a debt that is still covered.
    let spare = ratio(&[value.u128(), BPS], &[debt.u128()], false)?.u128().saturating_sub(BPS);
    let bonus = u16::try_from(spare).unwrap_or(u16::MAX).clamp(cfg.risk.min_bonus_bps, full);
    let allowed = if deep || debt - half < cfg.risk.min_debt { debt } else { half };
    let mut repay = max_repay.min(allowed);
    let mut seize = quote.seize(repay, bonus)?;
    if seize > p.collateral {
        seize = p.collateral;
        repay = quote.repay_for(p.collateral, bonus)?.min(repay);
    }
    if repay.is_zero() || seize.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let reduced =
        if repay >= debt { p.scaled_debt } else { ratio(&[repay.u128(), ONE], &[m.index.u128()], false)? };
    // the last dust of collateral may buy less than one unit of scaled debt: the rest is written off below
    if reduced.is_zero() && seize < p.collateral {
        return Err(ContractError::ZeroAmount {});
    }
    p.scaled_debt -= reduced;
    p.collateral -= seize;
    m.scaled_debt = m.scaled_debt.checked_sub(reduced)?;
    m.collateral = m.collateral.checked_sub(seize)?;

    let mut bad_debt = Uint128::zero();
    if !p.scaled_debt.is_zero() {
        let rest = math::debt_of(p.scaled_debt, m.index)?;
        if p.collateral.is_zero() {
            // rounding could otherwise let a stranger book a last crumb of loss
            if *liquidator != cfg.keeper {
                return Err(ContractError::KeeperOnly {});
            }
            bad_debt = rest;
            m.scaled_debt = m.scaled_debt.checked_sub(p.scaled_debt)?;
            p.scaled_debt = Uint128::zero();
            m.reserves = m.reserves.saturating_sub(rest);
            m.bad_debt = m.bad_debt.saturating_add(rest);
        } else if rest < cfg.risk.min_debt || quote.value(p.collateral)? < cfg.risk.min_debt {
            // neither a crumb of debt, nor a crumb of collateral that would keep a loss off the books
            return Err(ContractError::DebtTooSmall { min: cfg.risk.min_debt });
        }
    }
    save_position(deps.branch(), &borrower, &p)?;
    Ok(Liquidation { borrower, repay, seize, bad_debt })
}

fn liquidation_response(action: &str, liquidator: &Addr, l: &Liquidation) -> Response {
    Response::new()
        .add_attribute("action", action)
        .add_attribute("borrower", &l.borrower)
        .add_attribute("liquidator", liquidator)
        .add_attribute("repaid", l.repay)
        .add_attribute("seized", l.seize)
        .add_attribute("bad_debt", l.bad_debt)
}

fn liquidate(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    borrower: String,
    min_collateral: Uint128,
    prices: Option<Vec<SignedPrice>>,
) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let offered = one_coin(&info, &cfg.debt_denom)?;
    let mut m = load_market(deps.as_ref(), &env, &cfg)?;
    let l = take_collateral(deps.branch(), &env, &cfg, &mut m, &info.sender, &borrower, offered, prices)?;
    if l.seize < min_collateral {
        return Err(ContractError::Slippage { got: l.seize, min: min_collateral });
    }
    m.cash = m.cash.checked_add(l.repay)?;
    MARKET.save(deps.storage, &m)?;
    Ok(liquidation_response("liquidate", &info.sender, &l)
        .add_messages(send(&info.sender, l.seize, &cfg.collateral_denom))
        .add_messages(send(&info.sender, offered - l.repay, &cfg.debt_denom)))
}

fn liquidate_via_swap(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    borrower: String,
    max_repay: Option<Uint128>,
    min_profit: Uint128,
    prices: Option<Vec<SignedPrice>>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let swap = cfg.swap.clone().ok_or(ContractError::NoSwapRoute {})?;
    let mut m = load_market(deps.as_ref(), &env, &cfg)?;
    let limit = max_repay.unwrap_or(Uint128::MAX);
    let l = take_collateral(deps.branch(), &env, &cfg, &mut m, &info.sender, &borrower, limit, prices)?;
    MARKET.save(deps.storage, &m)?;
    let min_out = l.repay.checked_add(min_profit)?;
    let before = deps.querier.query_balance(&env.contract.address, &cfg.debt_denom)?.amount;
    PENDING.save(deps.storage, &Pending { liquidator: info.sender.clone(), repay: l.repay, min_out, before })?;
    let msg = WasmMsg::Execute {
        contract_addr: swap.amm,
        msg: to_json_binary(&AmmMsg::Swap { route: swap.route, min_out, receiver: None })?,
        funds: vec![Coin { denom: cfg.collateral_denom, amount: l.seize }],
    };
    Ok(liquidation_response("liquidate_via_swap", &info.sender, &l).add_submessage(SubMsg::reply_on_success(msg, SWAP_REPLY)))
}

/// The swap went through: take the repayment out of the proceeds and hand the rest to the liquidator.
#[cfg_attr(not(feature = "library"), entry_point)]
pub fn reply(deps: DepsMut, env: Env, msg: Reply) -> Result<Response, ContractError> {
    if msg.id != SWAP_REPLY {
        return Err(ContractError::Unauthorized {});
    }
    let pending = PENDING.load(deps.storage)?;
    PENDING.remove(deps.storage);
    let cfg = CONFIG.load(deps.storage)?;
    let now = deps.querier.query_balance(&env.contract.address, &cfg.debt_denom)?.amount;
    let got = now.saturating_sub(pending.before);
    if got < pending.min_out {
        return Err(ContractError::Slippage { got, min: pending.min_out });
    }
    let mut m = MARKET.load(deps.storage)?;
    m.cash = m.cash.checked_add(pending.repay)?;
    MARKET.save(deps.storage, &m)?;
    let profit = got - pending.repay;
    Ok(Response::new()
        .add_messages(send(&pending.liquidator, profit, &cfg.debt_denom))
        .add_attribute("action", "liquidation_swapped")
        .add_attribute("proceeds", got)
        .add_attribute("profit", profit))
}

// ---------------------------------------------------------------- admin

struct Update {
    treasury: Option<String>,
    keeper: Option<String>,
    risk: Option<RiskParams>,
    rates: Option<RateModel>,
    max_up_bps: Option<u16>,
    max_down_bps: Option<u16>,
    swap: Option<SwapConfig>,
    oracle_limits: Option<OracleLimits>,
}

fn update_config(deps: DepsMut, env: Env, info: MessageInfo, u: Update) -> Result<Response, ContractError> {
    let mut cfg = admin_only(deps.as_ref(), &info)?;
    // interest so far is counted at the old rates
    let m = load_market(deps.as_ref(), &env, &cfg)?;
    MARKET.save(deps.storage, &m)?;

    // fold a lowering whose time has come
    let (liq, open) = thresholds(deps.as_ref(), &env, &cfg)?;
    cfg.risk.liq_threshold_bps = liq;
    cfg.risk.open_threshold_bps = open;
    let mut pending = PENDING_THRESHOLDS.may_load(deps.storage)?.filter(|p| env.block.time < p.at);

    if let Some(new) = u.risk {
        validate_risk(&new)?;
        let lowering = new.liq_threshold_bps < liq || new.open_threshold_bps < open;
        pending = lowering.then(|| {
            // repeating the same lowering does not restart its clock
            let at = pending
                .filter(|p| {
                    (p.liq_threshold_bps, p.open_threshold_bps) == (new.liq_threshold_bps, new.open_threshold_bps)
                })
                .map_or(env.block.time.plus_seconds(CHANGE_DELAY_SECS), |p| p.at);
            PendingThresholds {
                liq_threshold_bps: new.liq_threshold_bps,
                open_threshold_bps: new.open_threshold_bps,
                at,
            }
        });
        // raises count at once, lowerings wait
        cfg.risk = RiskParams {
            liq_threshold_bps: new.liq_threshold_bps.max(liq),
            open_threshold_bps: new.open_threshold_bps.max(open),
            ..new
        };
    }
    match &pending {
        Some(p) => PENDING_THRESHOLDS.save(deps.storage, p)?,
        None => PENDING_THRESHOLDS.remove(deps.storage),
    }

    if let Some(t) = u.treasury {
        cfg.treasury = deps.api.addr_validate(&t)?;
    }
    if let Some(k) = u.keeper {
        cfg.keeper = deps.api.addr_validate(&k)?;
    }
    cfg.rates = u.rates.unwrap_or(cfg.rates);
    cfg.max_up_bps = u.max_up_bps.unwrap_or(cfg.max_up_bps);
    cfg.max_down_bps = u.max_down_bps.unwrap_or(cfg.max_down_bps);
    cfg.swap = u.swap.or(cfg.swap);
    if let Some(l) = u.oracle_limits {
        let o = cfg.oracle.as_mut().ok_or_else(|| invalid("this market has no oracle"))?;
        o.max_age_secs = l.max_age_secs;
        o.liq_max_age_secs = l.liq_max_age_secs;
        o.max_spread_bps = l.max_spread_bps;
        o.jump_bps = l.jump_bps;
        o.jump_window_secs = l.jump_window_secs;
        validate_oracle(o)?;
    }
    validate_config(deps.as_ref(), &cfg, &env.contract.address)?;
    CONFIG.save(deps.storage, &cfg)?;
    Ok(Response::new().add_attribute("action", "update_config"))
}

fn set_signers(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    signers: Vec<Binary>,
    threshold: u8,
) -> Result<Response, ContractError> {
    let mut cfg = admin_only(deps.as_ref(), &info)?;
    let current = oracle_config(deps.as_ref(), &env, &cfg)?.ok_or_else(|| invalid("this market has no oracle"))?;
    validate_oracle(&OracleConfig { signers: signers.clone(), threshold, ..current.clone() })?;
    cfg.oracle = Some(current);
    CONFIG.save(deps.storage, &cfg)?;
    let at = env.block.time.plus_seconds(CHANGE_DELAY_SECS);
    PENDING_SIGNERS.save(deps.storage, &PendingSigners { signers, threshold, at })?;
    Ok(Response::new().add_attribute("action", "set_signers").add_attribute("effective_at", at.seconds().to_string()))
}

fn set_pause(deps: DepsMut, env: Env, info: MessageInfo, mode: Option<PauseMode>) -> Result<Response, ContractError> {
    let mut cfg = admin_only(deps.as_ref(), &info)?;
    if cfg.pause == Some(PauseMode::Full) && mode != Some(PauseMode::Full) {
        LIQUIDATIONS_FROM.save(deps.storage, &env.block.time.plus_seconds(LIQUIDATION_GRACE_SECS))?;
    }
    cfg.pause = mode;
    CONFIG.save(deps.storage, &cfg)?;
    Ok(Response::new().add_attribute("action", if mode.is_some() { "pause" } else { "unpause" }))
}

// ---------------------------------------------------------------- queries

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn query(deps: Deps, env: Env, msg: QueryMsg) -> Result<Binary, ContractError> {
    let mut cfg = CONFIG.load(deps.storage)?;
    Ok(match msg {
        QueryMsg::Config {} => {
            // as in force now
            (cfg.risk.liq_threshold_bps, cfg.risk.open_threshold_bps) = thresholds(deps, &env, &cfg)?;
            cfg.oracle = oracle_config(deps, &env, &cfg)?;
            to_json_binary(&cfg)?
        }
        QueryMsg::Market {} => to_json_binary(&market_response(deps, &env, &cfg)?)?,
        QueryMsg::Position { address, price } => {
            let who = deps.api.addr_validate(&address)?;
            let p = position(deps, &who)?;
            let m = load_market(deps, &env, &cfg)?;
            let debt = math::debt_of(p.scaled_debt, m.index)?;
            let price = match &cfg.oracle {
                None => Some(Uint128::new(ONE)),
                Some(_) => match price {
                    Some(x) => Some(x),
                    None => PRICE_MARK.may_load(deps.storage)?.map(|k| k.price),
                },
            };
            let value = match (price, collateral_rate(&deps.querier, &cfg)) {
                (Some(price), Ok((num, den))) => Some(Quote { num, den, price }.value(p.collateral)?),
                _ => None,
            };
            let ltv_bps = match value {
                Some(v) if !v.is_zero() => Some(ratio(&[debt.u128(), BPS], &[v.u128()], true)?),
                _ => None,
            };
            to_json_binary(&PositionResponse { collateral: p.collateral, debt, value, ltv_bps })?
        }
        QueryMsg::Supplier { address } => {
            let who = deps.api.addr_validate(&address)?;
            let shares = SHARES.may_load(deps.storage, &who)?.unwrap_or_default();
            let m = load_market(deps, &env, &cfg)?;
            let value = if m.shares.is_zero() {
                Uint128::zero()
            } else {
                ratio(&[shares.u128(), value_of_shares(&m)?.u128()], &[m.shares.u128()], false)?
            };
            to_json_binary(&SupplierResponse { shares, value })?
        }
    })
}

fn market_response(deps: Deps, env: &Env, cfg: &Config) -> Result<MarketResponse, ContractError> {
    let m = load_market(deps, env, cfg)?;
    let debt = math::debt_of(m.scaled_debt, m.index)?;
    let u = math::utilization(m.cash, debt, m.reserves);
    let rate = math::borrow_rate(&cfg.rates, u);
    let supply_rate = rate * u / BPS * (BPS - u128::from(cfg.risk.reserve_factor_bps)) / BPS;
    let (liq_threshold_bps, open_threshold_bps) = thresholds(deps, env, cfg)?;

    let paused = |full_only: bool| match cfg.pause {
        Some(PauseMode::Full) => Some("paused".to_string()),
        Some(PauseMode::NewBusiness) if !full_only => Some("paused".to_string()),
        _ => None,
    };
    let grace = LIQUIDATIONS_FROM.may_load(deps.storage)?.filter(|at| env.block.time < *at);
    let (mut num, mut den) = (Uint128::zero(), Uint128::zero());
    let (borrow_blocked, liquidation_blocked) = match hub_rate(deps, env, cfg) {
        Ok(r) => {
            (num, den) = (r.num, r.den);
            (
                paused(false).or_else(|| rate_for_borrowing(deps, env, cfg).err().map(|e| e.to_string())),
                paused(true)
                    .or_else(|| grace.map(|at| format!("grace period until {}", at.seconds())))
                    .or_else(|| r.liquidation_blocked.map(str::to_string)),
            )
        }
        Err(_) => {
            let reason = Some("the hub does not answer".to_string());
            (reason.clone(), reason)
        }
    };
    Ok(MarketResponse {
        rate_mark: RATE_MARK.load(deps.storage)?,
        price_mark: PRICE_MARK.may_load(deps.storage)?,
        cash: m.cash,
        debt,
        reserves: m.reserves,
        shares: m.shares,
        collateral: m.collateral,
        bad_debt: m.bad_debt,
        utilization_bps: u.into(),
        borrow_rate_bps: rate.into(),
        supply_rate_bps: supply_rate.into(),
        rate_num: num,
        rate_den: den,
        liq_threshold_bps,
        open_threshold_bps,
        borrow_blocked,
        liquidation_blocked,
        pending_thresholds: PENDING_THRESHOLDS.may_load(deps.storage)?.filter(|p| env.block.time < p.at),
        pending_signers: PENDING_SIGNERS.may_load(deps.storage)?.filter(|p| env.block.time < p.at),
    })
}
