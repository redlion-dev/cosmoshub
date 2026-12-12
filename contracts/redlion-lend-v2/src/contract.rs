#[cfg(not(feature = "library"))]
use cosmwasm_std::entry_point;
use cosmwasm_std::{
    coin, to_json_binary, Addr, BankMsg, Binary, Coin, Deps, DepsMut, Env, MessageInfo, Reply, Response, SubMsg,
    Uint128, Uint512, WasmMsg,
};
use serde::Serialize;

use crate::error::ContractError;
use crate::hub;
use crate::math::{self, frac, ratio, BPS, ONE};
use crate::msg::*;
use crate::risk::{self, blocked, load_asset};
use crate::state::*;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const SWAP_REPLY: u64 = 1;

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

// ---------------------------------------------------------------- instantiate, migrate

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn instantiate(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    msg: InstantiateMsg,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    validate_oracle(&msg.oracle)?;
    let cfg = Config {
        admin: deps.api.addr_validate(&msg.admin)?,
        pending_admin: None,
        treasury: deps.api.addr_validate(&msg.treasury)?,
        keeper: deps.api.addr_validate(&msg.keeper)?,
        amm: msg.amm.map(|a| deps.api.addr_validate(&a)).transpose()?,
        max_up_bps: msg.max_up_bps,
        max_down_bps: msg.max_down_bps,
        hub: deps.api.addr_validate(&msg.hub)?,
        oracle: msg.oracle,
        pause: None,
    };
    validate_config(&cfg, &env.contract.address)?;
    CONFIG.save(deps.storage, &cfg)?;
    DENOMS.save(deps.storage, &vec![])?;
    CONTRACT_INFO.save(deps.storage, &(CONTRACT_NAME.to_string(), VERSION.to_string()))?;
    Ok(Response::new().add_attribute("action", "instantiate"))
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

fn validate_config(cfg: &Config, own: &Addr) -> Result<(), ContractError> {
    if cfg.max_up_bps > MAX_UP_CEIL_BPS || !(DOWN_FLOOR_BPS..=MAX_DOWN_CEIL_BPS).contains(&cfg.max_down_bps) {
        return Err(invalid("max_up_bps is at most 50, max_down_bps between 2 and 1000"));
    }
    if cfg.treasury == *own || cfg.keeper == *own {
        return Err(invalid("the treasury and the keeper cannot be the pool itself"));
    }
    Ok(())
}

fn validate_asset(a: &Asset) -> Result<(), ContractError> {
    if a.liq_threshold_bps > LIQ_THRESHOLD_CEIL_BPS {
        return Err(invalid("liq_threshold_bps is at most 9000"));
    }
    if a.open_threshold_bps < a.liq_threshold_bps || a.open_threshold_bps > OPEN_THRESHOLD_CEIL_BPS {
        return Err(invalid("open_threshold_bps is between liq_threshold_bps and 9500"));
    }
    // Zero backs no borrowing. With the thresholds at zero too the coin is retired: it no longer keeps a debt safe.
    if a.max_ltv_bps != 0 && u32::from(a.max_ltv_bps) + u32::from(LTV_GAP_BPS) > u32::from(a.liq_threshold_bps) {
        return Err(invalid("max_ltv_bps is zero or at least 500 below liq_threshold_bps"));
    }
    if a.bonus_bps > BONUS_CEIL_BPS || a.min_bonus_bps > a.bonus_bps {
        return Err(invalid("bonus_bps is at most 1000 and min_bonus_bps at most bonus_bps"));
    }
    // at every threshold the collateral still covers the debt and the bonus
    if u128::from(a.open_threshold_bps) * (BPS + u128::from(a.bonus_bps)) >= BPS * BPS {
        return Err(invalid("open_threshold_bps times (1 + bonus) must be below 100%"));
    }
    if a.reserve_factor_bps > RESERVE_FACTOR_CEIL_BPS {
        return Err(invalid("reserve_factor_bps is at most 2500"));
    }
    let r = &a.rates;
    if !(1_000..=9_500).contains(&r.optimal_util_bps)
        || r.base_bps > r.optimal_bps
        || r.optimal_bps > r.max_bps
        || r.max_bps > RATE_CEIL_BPS
    {
        return Err(invalid("rates: base <= optimal <= max <= 10000, optimal use between 10% and 95%"));
    }
    // the hub rate guard watches collateral: a debt in liATOM would be priced by a rate nobody has accepted
    if a.borrow_enabled && matches!(a.price, PriceKind::Liatom { .. }) {
        return Err(invalid("a liATOM coin is collateral only"));
    }
    if a.min_debt.is_zero() || a.min_first_supply < MIN_FIRST_SUPPLY_FLOOR {
        return Err(invalid("min_debt must be positive and min_first_supply at least 1000"));
    }
    if let PriceKind::Stable { target, band_bps } = a.price {
        if target.is_zero() || !(10..=1_000).contains(&band_bps) {
            return Err(invalid("a stable coin has a target and a band of 10..1000 bps"));
        }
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
        ExecuteMsg::Withdraw { denom, shares } => withdraw(deps, env, info, denom, shares),
        ExecuteMsg::AddCollateral {} => add_collateral(deps, env, info),
        ExecuteMsg::RemoveCollateral { denom, amount, prices } => {
            remove_collateral(deps, env, info, denom, amount, prices)
        }
        ExecuteMsg::SetCollateral { denom, enabled: true, prices: _ } => enable_collateral(deps, env, info, denom),
        ExecuteMsg::SetCollateral { denom, enabled: false, prices } => {
            disable_collateral(deps, env, info, denom, prices)
        }
        ExecuteMsg::Borrow { denom, amount, prices } => borrow(deps, env, info, denom, amount, prices),
        ExecuteMsg::Repay { borrower } => repay(deps, env, info, borrower),
        ExecuteMsg::Liquidate { borrower, collateral_denom, min_collateral, prices } => {
            liquidate(deps, env, info, borrower, collateral_denom, min_collateral, prices)
        }
        ExecuteMsg::LiquidateViaSwap {
            borrower,
            debt_denom,
            collateral_denom,
            max_repay,
            min_profit,
            prices,
        } => {
            no_funds(&info)?;
            let order = Order { borrower, debt_denom, collateral_denom, offered: max_repay.unwrap_or(Uint128::MAX) };
            liquidate_via_swap(deps, env, info.sender, order, min_profit, prices)
        }
        ExecuteMsg::CollectReserves { denom } => collect_reserves(deps, env, info, denom),
        ExecuteMsg::Poke { prices } => poke(deps, env, info, prices),
        ExecuteMsg::AddAsset { asset } => add_asset(deps, env, info, *asset),
        ExecuteMsg::UpdateAsset { asset } => update_asset(deps, env, info, *asset),
        ExecuteMsg::SetRoute { collateral_denom, debt_denom, route } => {
            set_route(deps, info, collateral_denom, debt_denom, route)
        }
        ExecuteMsg::UpdateConfig { treasury, keeper, amm, max_up_bps, max_down_bps, oracle_limits } => {
            let mut cfg = admin_only(deps.as_ref(), &info)?;
            if let Some(t) = treasury {
                cfg.treasury = deps.api.addr_validate(&t)?;
            }
            if let Some(k) = keeper {
                cfg.keeper = deps.api.addr_validate(&k)?;
            }
            if let Some(a) = amm {
                cfg.amm = Some(deps.api.addr_validate(&a)?);
            }
            cfg.max_up_bps = max_up_bps.unwrap_or(cfg.max_up_bps);
            cfg.max_down_bps = max_down_bps.unwrap_or(cfg.max_down_bps);
            if let Some(l) = oracle_limits {
                let o = &mut cfg.oracle;
                o.max_age_secs = l.max_age_secs;
                o.liq_max_age_secs = l.liq_max_age_secs;
                o.max_spread_bps = l.max_spread_bps;
                o.jump_bps = l.jump_bps;
                o.jump_window_secs = l.jump_window_secs;
                validate_oracle(o)?;
            }
            validate_config(&cfg, &env.contract.address)?;
            CONFIG.save(deps.storage, &cfg)?;
            Ok(Response::new().add_attribute("action", "update_config"))
        }
        ExecuteMsg::SetSigners { signers, threshold } => set_signers(deps, env, info, signers, threshold),
        ExecuteMsg::AcceptRate { denom } => {
            admin_only(deps.as_ref(), &info)?;
            let PriceKind::Liatom { hub } = load_asset(deps.as_ref(), &env, &denom)?.price else {
                return Err(invalid("only a liATOM coin has a hub rate"));
            };
            let (num, den) = hub::rate(&deps.querier, &deps.api.addr_validate(&hub)?)?;
            RATE_MARKS.save(deps.storage, &denom, &fresh_mark(num, den, &env))?;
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

/// The single attached coin.
fn single_coin(info: &MessageInfo) -> Result<(String, Uint128), ContractError> {
    match info.funds.as_slice() {
        [c] if !c.amount.is_zero() => Ok((c.denom.clone(), c.amount)),
        _ => Err(ContractError::WrongFunds { expected: "one listed coin".into() }),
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

// ---------------------------------------------------------------- interest and shares

/// The market of one coin with interest up to now.
fn load_market(deps: Deps, env: &Env, a: &Asset) -> Result<Market, ContractError> {
    let mut m = MARKETS.load(deps.storage, &a.denom)?;
    let seconds = env.block.time.seconds().saturating_sub(m.accrued_at.seconds());
    if seconds == 0 {
        return Ok(m);
    }
    let debt = math::debt_of(m.scaled_debt, m.index)?;
    let rate = math::borrow_rate(&a.rates, math::utilization(m.cash, debt, m.reserves));
    m.index = math::grow_index(m.index, rate, seconds)?;
    let interest = math::debt_of(m.scaled_debt, m.index)?.checked_sub(debt)?;
    let cut = ratio(&[interest.u128(), a.reserve_factor_bps.into()], &[BPS], false)?;
    m.reserves = m.reserves.checked_add(cut)?;
    m.accrued_at = env.block.time;
    Ok(m)
}

/// What all the shares own together.
fn value_of_shares(m: &Market) -> Result<Uint128, ContractError> {
    let debt = math::debt_of(m.scaled_debt, m.index)?;
    Ok(m.cash.checked_add(debt)?.saturating_sub(m.reserves))
}

fn under_supply_cap(a: &Asset, m: &Market, more: Uint128) -> Result<(), ContractError> {
    if value_of_shares(m)?.checked_add(m.collateral)?.checked_add(more)? > a.supply_cap {
        return Err(ContractError::CapExceeded { what: "supply".into(), max: a.supply_cap });
    }
    Ok(())
}

/// Shares for `amount`, and the total of shares afterwards.
fn shares_for(a: &Asset, m: &Market, amount: Uint128) -> Result<(Uint128, Uint128), ContractError> {
    let (minted, total) = if m.shares.is_zero() {
        if amount < a.min_first_supply {
            return Err(ContractError::FirstSupplyTooSmall { min: a.min_first_supply });
        }
        (amount - a.min_first_supply.multiply_ratio(1u128, 10u128), amount)
    } else {
        let value = value_of_shares(m)?;
        if value.is_zero() {
            return Err(ContractError::Wiped {});
        }
        let minted = ratio(&[amount.u128(), m.shares.u128()], &[value.u128()], false)?;
        (minted, m.shares.checked_add(minted)?)
    };
    if minted.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    Ok((minted, total))
}

fn shares_of(deps: Deps, who: &Addr, denom: &str) -> Result<Uint128, ContractError> {
    Ok(SHARES.may_load(deps.storage, (who, denom))?.unwrap_or_default())
}

fn supply(deps: DepsMut, env: Env, info: MessageInfo, min_shares: Uint128) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let (denom, amount) = single_coin(&info)?;
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    if cfg.pause.is_some() || a.paused {
        return Err(ContractError::Paused {});
    }
    if !a.borrow_enabled {
        return Err(ContractError::NotBorrowable { denom });
    }
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    let (minted, total) = shares_for(&a, &m, amount)?;
    if minted < min_shares {
        return Err(ContractError::Slippage { got: minted, min: min_shares });
    }
    under_supply_cap(&a, &m, amount)?;
    m.shares = total;
    m.cash = m.cash.checked_add(amount)?;
    MARKETS.save(deps.storage, &denom, &m)?;
    let mine = shares_of(deps.as_ref(), &info.sender, &denom)?.checked_add(minted)?;
    SHARES.save(deps.storage, (&info.sender, &denom), &mine)?;
    Ok(Response::new()
        .add_attribute("action", "supply")
        .add_attribute("supplier", info.sender)
        .add_attribute("denom", denom)
        .add_attribute("amount", amount)
        .add_attribute("shares", minted))
}

/// Burns `shares` of `who` and returns the coins they are worth, taken out of the free cash.
fn redeem(deps: DepsMut, m: &mut Market, who: &Addr, denom: &str, shares: Uint128) -> Result<Uint128, ContractError> {
    let have = shares_of(deps.as_ref(), who, denom)?;
    if shares > have {
        return Err(ContractError::InsufficientShares { have });
    }
    if shares.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let amount = ratio(&[shares.u128(), value_of_shares(m)?.u128()], &[m.shares.u128()], false)?;
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    if amount > m.cash {
        return Err(ContractError::NotEnoughCash { cash: m.cash });
    }
    m.cash -= amount;
    m.shares = m.shares.checked_sub(shares)?;
    if shares == have {
        SHARES.remove(deps.storage, (who, denom));
    } else {
        SHARES.save(deps.storage, (who, denom), &(have - shares))?;
    }
    Ok(amount)
}

fn withdraw(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    denom: String,
    shares: Uint128,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    let amount = redeem(deps.branch(), &mut m, &info.sender, &denom, shares)?;
    MARKETS.save(deps.storage, &denom, &m)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, amount, &denom))
        .add_attribute("action", "withdraw")
        .add_attribute("supplier", info.sender)
        .add_attribute("denom", denom)
        .add_attribute("amount", amount)
        .add_attribute("shares", shares))
}

fn collect_reserves(deps: DepsMut, env: Env, info: MessageInfo, denom: String) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    let amount = m.reserves.min(m.cash);
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    m.cash -= amount;
    m.reserves -= amount;
    MARKETS.save(deps.storage, &denom, &m)?;
    Ok(Response::new()
        .add_messages(send(&cfg.treasury, amount, &denom))
        .add_attribute("action", "collect_reserves")
        .add_attribute("denom", denom)
        .add_attribute("amount", amount))
}

// ---------------------------------------------------------------- accounts

fn account(deps: Deps, who: &Addr) -> Result<Account, ContractError> {
    Ok(ACCOUNTS.may_load(deps.storage, who)?.unwrap_or_default())
}

fn save_account(deps: DepsMut, who: &Addr, acc: &Account) -> Result<(), ContractError> {
    if acc.coins() == 0 {
        ACCOUNTS.remove(deps.storage, who);
    } else {
        ACCOUNTS.save(deps.storage, who, acc)?;
    }
    Ok(())
}

fn denoms_of(acc: &Account) -> Vec<String> {
    acc.collateral.iter().chain(&acc.debts).map(|(d, _)| d.clone()).collect()
}

/// The debts of an account in coins, with interest up to now.
fn owed(deps: Deps, env: &Env, acc: &Account) -> Result<Vec<(String, Uint128)>, ContractError> {
    acc.debts
        .iter()
        .map(|(denom, scaled)| {
            let m = load_market(deps, env, &load_asset(deps, env, denom)?)?;
            Ok((denom.clone(), math::debt_of(*scaled, m.index)?))
        })
        .collect()
}

/// Checks that `acc`, which has a debt, is within what its collateral allows, with all guards, and stores the
/// marks. The markets `acc` owes to must already be saved as they will be.
fn check_borrowing(
    deps: DepsMut,
    env: &Env,
    cfg: &Config,
    acc: &Account,
    prices: &[AssetPrice],
) -> Result<(), ContractError> {
    let v = risk::value(deps.as_ref(), env, cfg, &denoms_of(acc), prices, None)?;
    if let Some(reason) = &v.borrow_blocked {
        return Err(blocked(reason));
    }
    let t = risk::totals(&v, acc, &owed(deps.as_ref(), env, acc)?)?;
    if t.above(t.borrow) {
        return Err(ContractError::LtvTooHigh {});
    }
    v.save(deps, env, true)
}

/// A coin the oracle alone values backs nothing before it has been priced once: a silent coin is liquidated around
/// by its last price, so there has to be one.
fn priced_once(deps: Deps, a: &Asset) -> Result<(), ContractError> {
    let needs = matches!(a.price, PriceKind::Stable { .. } | PriceKind::Oracle {});
    if needs && !PRICE_MARKS.has(deps.storage, &a.denom) {
        return Err(blocked("the coin has no price yet; poke the pool with one"));
    }
    Ok(())
}

/// How much of `amount`, locked just now, is above the supply cap: it backs no borrowing.
fn above_cap(a: &Asset, m: &Market, amount: Uint128) -> Result<Uint128, ContractError> {
    Ok(value_of_shares(m)?.checked_add(m.collateral)?.saturating_sub(a.supply_cap).min(amount))
}

/// Puts `amount` of `denom` into the collateral of `acc`.
fn lock(acc: &mut Account, m: &mut Market, denom: &str, amount: Uint128) -> Result<(), ContractError> {
    if !acc.scaled(denom).is_zero() {
        return Err(ContractError::SameCoin {});
    }
    if acc.locked(denom).is_zero() && acc.coins() >= MAX_ACCOUNT_COINS {
        return Err(ContractError::TooManyCoins { max: MAX_ACCOUNT_COINS as u32 });
    }
    acc.set_locked(denom, acc.locked(denom).checked_add(amount)?);
    m.collateral = m.collateral.checked_add(amount)?;
    Ok(())
}

fn add_collateral(deps: DepsMut, env: Env, info: MessageInfo) -> Result<Response, ContractError> {
    let (denom, amount) = single_coin(&info)?;
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    if !a.collateral_enabled {
        return Err(ContractError::NotCollateral { denom });
    }
    priced_once(deps.as_ref(), &a)?;
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    let mut acc = account(deps.as_ref(), &info.sender)?;
    // While the coin allows it, whoever fills the cap does not stop a borrower from topping up what already backs
    // their debt. What goes over the cap this way protects against liquidation and backs no borrowing.
    let top_up = !acc.debts.is_empty() && !acc.locked(&denom).is_zero();
    if !(a.top_up_over_cap && top_up) {
        under_supply_cap(&a, &m, amount)?;
    }
    lock(&mut acc, &mut m, &denom, amount)?;
    acc.add_above_cap(&denom, above_cap(&a, &m, amount)?);
    MARKETS.save(deps.storage, &denom, &m)?;
    ACCOUNTS.save(deps.storage, &info.sender, &acc)?;
    Ok(Response::new()
        .add_attribute("action", "add_collateral")
        .add_attribute("borrower", info.sender)
        .add_attribute("denom", denom)
        .add_attribute("amount", amount))
}

/// Takes `amount` of `denom` out of the collateral, if what is left still allows the debt.
#[allow(clippy::too_many_arguments)]
fn unlock(
    mut deps: DepsMut,
    env: &Env,
    cfg: &Config,
    who: &Addr,
    m: &mut Market,
    denom: &str,
    amount: Uint128,
    prices: &[AssetPrice],
) -> Result<(), ContractError> {
    let mut acc = account(deps.as_ref(), who)?;
    let have = acc.locked(denom);
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    if amount > have {
        return Err(ContractError::InsufficientCollateral { have });
    }
    acc.set_locked(denom, have - amount);
    m.collateral = m.collateral.checked_sub(amount)?;
    // Without a debt the collateral is simply the owner's: no price, no pause, no hub.
    if !acc.debts.is_empty() {
        if cfg.pause == Some(PauseMode::Full) {
            return Err(ContractError::Paused {});
        }
        check_borrowing(deps.branch(), env, cfg, &acc, prices)?;
    }
    save_account(deps, who, &acc)
}

fn remove_collateral(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    denom: String,
    amount: Uint128,
    prices: Vec<AssetPrice>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    unlock(deps.branch(), &env, &cfg, &info.sender, &mut m, &denom, amount, &prices)?;
    MARKETS.save(deps.storage, &denom, &m)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, amount, &denom))
        .add_attribute("action", "remove_collateral")
        .add_attribute("borrower", info.sender)
        .add_attribute("denom", denom)
        .add_attribute("amount", amount))
}

/// The switch on: all the sender's shares of `denom` become locked collateral.
fn enable_collateral(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    denom: String,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    if !a.collateral_enabled {
        return Err(ContractError::NotCollateral { denom });
    }
    priced_once(deps.as_ref(), &a)?;
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    let shares = shares_of(deps.as_ref(), &info.sender, &denom)?;
    let amount = redeem(deps.branch(), &mut m, &info.sender, &denom, shares)?;
    let mut acc = account(deps.as_ref(), &info.sender)?;
    lock(&mut acc, &mut m, &denom, amount)?;
    MARKETS.save(deps.storage, &denom, &m)?;
    ACCOUNTS.save(deps.storage, &info.sender, &acc)?;
    Ok(Response::new()
        .add_attribute("action", "enable_collateral")
        .add_attribute("borrower", info.sender)
        .add_attribute("denom", denom)
        .add_attribute("amount", amount))
}

/// The switch off: all locked `denom` goes back to the pool, or to the wallet if it cannot be lent now. What had
/// come in above the supply cap always goes to the wallet: it never becomes a supply, so the switch on, which only
/// moves supplies, has nothing to mark.
fn disable_collateral(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    denom: String,
    prices: Vec<AssetPrice>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    let acc = account(deps.as_ref(), &info.sender)?;
    let (amount, over) = (acc.locked(&denom), acc.above_cap(&denom));
    let back = amount.checked_sub(over)?;
    unlock(deps.branch(), &env, &cfg, &info.sender, &mut m, &denom, amount, &prices)?;

    let lendable = a.borrow_enabled && !a.paused && cfg.pause.is_none();
    let minted = if lendable { shares_for(&a, &m, back).ok() } else { None };
    let mut res = Response::new()
        .add_attribute("action", "disable_collateral")
        .add_attribute("borrower", info.sender.clone())
        .add_attribute("denom", denom.clone())
        .add_attribute("amount", amount);
    match minted {
        Some((minted, total)) => {
            m.shares = total;
            m.cash = m.cash.checked_add(back)?;
            let mine = shares_of(deps.as_ref(), &info.sender, &denom)?.checked_add(minted)?;
            SHARES.save(deps.storage, (&info.sender, &denom), &mine)?;
            res = res.add_messages(send(&info.sender, over, &denom)).add_attribute("shares", minted);
        }
        None => res = res.add_messages(send(&info.sender, amount, &denom)),
    }
    MARKETS.save(deps.storage, &denom, &m)?;
    Ok(res)
}

fn borrow(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    denom: String,
    amount: Uint128,
    prices: Vec<AssetPrice>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    if cfg.pause.is_some() || a.paused {
        return Err(ContractError::Paused {});
    }
    if !a.borrow_enabled {
        return Err(ContractError::NotBorrowable { denom });
    }
    if amount.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let mut acc = account(deps.as_ref(), &info.sender)?;
    if !acc.locked(&denom).is_zero() {
        return Err(ContractError::SameCoin {});
    }
    if acc.scaled(&denom).is_zero() && acc.coins() >= MAX_ACCOUNT_COINS {
        return Err(ContractError::TooManyCoins { max: MAX_ACCOUNT_COINS as u32 });
    }
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    if amount > m.cash {
        return Err(ContractError::NotEnoughCash { cash: m.cash });
    }
    let scaled = ratio(&[amount.u128(), ONE], &[m.index.u128()], true)?;
    acc.set_scaled(&denom, acc.scaled(&denom).checked_add(scaled)?);
    m.scaled_debt = m.scaled_debt.checked_add(scaled)?;
    m.cash -= amount;
    let debt = math::debt_of(acc.scaled(&denom), m.index)?;
    if debt < a.min_debt {
        return Err(ContractError::DebtTooSmall { min: a.min_debt });
    }
    if math::debt_of(m.scaled_debt, m.index)? > a.borrow_cap {
        return Err(ContractError::CapExceeded { what: "borrow".into(), max: a.borrow_cap });
    }
    MARKETS.save(deps.storage, &denom, &m)?;
    check_borrowing(deps.branch(), &env, &cfg, &acc, &prices)?;
    ACCOUNTS.save(deps.storage, &info.sender, &acc)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, amount, &denom))
        .add_attribute("action", "borrow")
        .add_attribute("borrower", info.sender)
        .add_attribute("denom", denom)
        .add_attribute("amount", amount)
        .add_attribute("debt", debt))
}

fn repay(deps: DepsMut, env: Env, info: MessageInfo, borrower: Option<String>) -> Result<Response, ContractError> {
    let (denom, amount) = single_coin(&info)?;
    let borrower = match borrower {
        Some(b) => deps.api.addr_validate(&b)?,
        None => info.sender.clone(),
    };
    let a = load_asset(deps.as_ref(), &env, &denom)?;
    let mut m = load_market(deps.as_ref(), &env, &a)?;
    let mut acc = account(deps.as_ref(), &borrower)?;
    let debt = math::debt_of(acc.scaled(&denom), m.index)?;
    if debt.is_zero() {
        return Err(ContractError::NoDebt {});
    }
    let paid = amount.min(debt);
    let reduced = if paid == debt {
        acc.scaled(&denom)
    } else {
        if debt - paid < a.min_debt {
            return Err(ContractError::DebtTooSmall { min: a.min_debt });
        }
        ratio(&[paid.u128(), ONE], &[m.index.u128()], false)?
    };
    if reduced.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    acc.set_scaled(&denom, acc.scaled(&denom).checked_sub(reduced)?);
    m.scaled_debt = m.scaled_debt.checked_sub(reduced)?;
    m.cash = m.cash.checked_add(paid)?;
    MARKETS.save(deps.storage, &denom, &m)?;
    save_account(deps, &borrower, &acc)?;
    Ok(Response::new()
        .add_messages(send(&info.sender, amount - paid, &denom))
        .add_attribute("action", "repay")
        .add_attribute("borrower", borrower)
        .add_attribute("payer", info.sender)
        .add_attribute("denom", denom)
        .add_attribute("amount", paid))
}

// ---------------------------------------------------------------- liquidation

struct Order {
    borrower: String,
    debt_denom: String,
    collateral_denom: String,
    /// The most that may be repaid.
    offered: Uint128,
}

struct Liquidation {
    borrower: Addr,
    repay: Uint128,
    seize: Uint128,
    /// Debts written off, in coins.
    bad_debt: Vec<(String, Uint128)>,
    /// The market of the repaid coin, to be given the repayment and saved.
    market: Market,
}

/// Checks that `liquidator` may liquidate now, takes up to `offered` of one debt off the account together with the
/// collateral it buys, and writes all debts off once only crumbs of collateral are left. A loss for the suppliers
/// can only be booked by the keeper: others may liquidate while the collateral covers the debt and the smallest
/// bonus. The repaid market's cash is not touched: the caller adds the repayment when it has it.
fn take_collateral(
    mut deps: DepsMut,
    env: &Env,
    cfg: &Config,
    liquidator: &Addr,
    order: &Order,
    prices: &[AssetPrice],
) -> Result<Liquidation, ContractError> {
    if cfg.pause == Some(PauseMode::Full) {
        return Err(ContractError::Paused {});
    }
    if let Some(at) = LIQUIDATIONS_FROM.may_load(deps.storage)? {
        if env.block.time < at {
            return Err(ContractError::LiquidationGrace { at: at.seconds() });
        }
    }
    let borrower = deps.api.addr_validate(&order.borrower)?;
    let (debt_denom, coll_denom) = (order.debt_denom.as_str(), order.collateral_denom.as_str());
    let mut acc = account(deps.as_ref(), &borrower)?;
    if acc.scaled(debt_denom).is_zero() {
        return Err(ContractError::NoDebt {});
    }
    let have = acc.locked(coll_denom);
    if have.is_zero() {
        return Err(ContractError::InsufficientCollateral { have });
    }

    let debts = owed(deps.as_ref(), env, &acc)?;
    let how = risk::Liquidating {
        debt_denom,
        collateral_denom: coll_denom,
        keeper: *liquidator == cfg.keeper,
        collateral: &acc.collateral,
        debts: &debts,
    };
    let v = risk::value(deps.as_ref(), env, cfg, &denoms_of(&acc), prices, Some(&how))?;
    v.save(deps.branch(), env, false)?;
    let t = risk::totals(&v, &acc, &debts)?;
    let limit = if *liquidator == cfg.keeper { t.liquidation } else { t.open };
    if !t.above(limit) {
        return Err(ContractError::Healthy {});
    }
    // a stranger may not book a loss that only a bound hides
    if t.surely_covers_less_than(t.min_bonus_bps) && *liquidator != cfg.keeper {
        return Err(ContractError::KeeperOnly {});
    }

    let (debt_asset, debt_px) = v.of(debt_denom)?;
    let (coll_asset, coll_px) = v.of(coll_denom)?;
    let mut m = load_market(deps.as_ref(), env, debt_asset)?;
    let scaled = acc.scaled(debt_denom);
    let debt = math::debt_of(scaled, m.index)?;

    // half of the debt, unless half would leave it too small or the collateral no longer pays the full bonus
    let half = debt / Uint128::new(2);
    let full = coll_asset.bonus_bps;
    // Collateral that no longer pays the full bonus over the debt pays what it has over it, so that suppliers
    // do not buy the liquidator's bonus out of a debt that is still covered.
    let spare = ratio(&[t.sure_collateral.u128(), BPS], &[t.sure_debt.u128()], false)?.u128().saturating_sub(BPS);
    let bonus = u16::try_from(spare).unwrap_or(u16::MAX).clamp(coll_asset.min_bonus_bps, full);
    let allowed = if t.covers_less_than(full) || debt - half < debt_asset.min_debt { debt } else { half };
    let mut repay = order.offered.min(allowed);
    let with_bonus = Uint512::from(BPS + u128::from(bonus));
    let bps = Uint512::from(BPS);
    let mut seize = frac(&[repay.into(), debt_px.n, with_bonus, coll_px.d], &[debt_px.d, bps, coll_px.n], false)?;
    if seize > have {
        seize = have;
        let buys = frac(&[have.into(), coll_px.n, debt_px.d, bps], &[coll_px.d, debt_px.n, with_bonus], true)?;
        repay = repay.min(buys);
    }
    if repay.is_zero() || seize.is_zero() {
        return Err(ContractError::ZeroAmount {});
    }
    let reduced = if repay >= debt { scaled } else { ratio(&[repay.u128(), ONE], &[m.index.u128()], false)? };
    // the last dust of collateral may buy less than one unit of scaled debt: the rest is written off below
    if reduced.is_zero() && seize < have {
        return Err(ContractError::ZeroAmount {});
    }
    acc.set_scaled(debt_denom, scaled - reduced);
    acc.set_locked(coll_denom, have - seize);
    m.scaled_debt = m.scaled_debt.checked_sub(reduced)?;
    let mut coll = load_market(deps.as_ref(), env, coll_asset)?;
    coll.collateral = coll.collateral.checked_sub(seize)?;
    MARKETS.save(deps.storage, coll_denom, &coll)?;

    let mut bad_debt = vec![];
    if !acc.debts.is_empty() {
        MARKETS.save(deps.storage, debt_denom, &m)?;
        let left = owed(deps.as_ref(), env, &acc)?;
        let after = risk::totals(&v, &acc, &left)?;
        let crumb = debt_px.value(debt_asset.min_debt, true)?;
        let rest = math::debt_of(acc.scaled(debt_denom), m.index)?;
        if after.collateral < crumb && after.debt >= after.collateral {
            // rounding could otherwise let a stranger book a last crumb of loss
            if *liquidator != cfg.keeper {
                return Err(ContractError::KeeperOnly {});
            }
            for (denom, amount) in left {
                let a = load_asset(deps.as_ref(), env, &denom)?;
                let mut lost = load_market(deps.as_ref(), env, &a)?;
                lost.scaled_debt = lost.scaled_debt.checked_sub(acc.scaled(&denom))?;
                lost.reserves = lost.reserves.saturating_sub(amount);
                lost.bad_debt = lost.bad_debt.saturating_add(amount);
                MARKETS.save(deps.storage, &denom, &lost)?;
                acc.set_scaled(&denom, Uint128::zero());
                if denom == debt_denom {
                    m = lost;
                }
                bad_debt.push((denom, amount));
            }
        } else if !rest.is_zero() && rest < debt_asset.min_debt && seize < have {
            return Err(ContractError::DebtTooSmall { min: debt_asset.min_debt });
        }
    }
    save_account(deps, &borrower, &acc)?;
    Ok(Liquidation { borrower, repay, seize, bad_debt, market: m })
}

fn liquidation_response(action: &str, liquidator: &Addr, order: &Order, l: &Liquidation) -> Response {
    let lost = l.bad_debt.iter().map(|(d, a)| format!("{a}{d}")).collect::<Vec<_>>().join(",");
    let res = Response::new()
        .add_attribute("action", action)
        .add_attribute("borrower", &l.borrower)
        .add_attribute("liquidator", liquidator)
        .add_attribute("debt_denom", &order.debt_denom)
        .add_attribute("repaid", l.repay)
        .add_attribute("collateral_denom", &order.collateral_denom)
        .add_attribute("seized", l.seize);
    if lost.is_empty() {
        res
    } else {
        res.add_attribute("bad_debt", lost)
    }
}

fn liquidate(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    borrower: String,
    collateral_denom: String,
    min_collateral: Uint128,
    prices: Vec<AssetPrice>,
) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let (debt_denom, offered) = single_coin(&info)?;
    let order = Order { borrower, debt_denom, collateral_denom, offered };
    let l = take_collateral(deps.branch(), &env, &cfg, &info.sender, &order, &prices)?;
    if l.seize < min_collateral {
        return Err(ContractError::Slippage { got: l.seize, min: min_collateral });
    }
    let mut m = l.market.clone();
    m.cash = m.cash.checked_add(l.repay)?;
    MARKETS.save(deps.storage, &order.debt_denom, &m)?;
    Ok(liquidation_response("liquidate", &info.sender, &order, &l)
        .add_messages(send(&info.sender, l.seize, &order.collateral_denom))
        .add_messages(send(&info.sender, offered - l.repay, &order.debt_denom)))
}

fn liquidate_via_swap(
    mut deps: DepsMut,
    env: Env,
    liquidator: Addr,
    order: Order,
    min_profit: Uint128,
    prices: Vec<AssetPrice>,
) -> Result<Response, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    let route = ROUTES.may_load(deps.storage, (&order.collateral_denom, &order.debt_denom))?;
    let (Some(amm), Some(route)) = (cfg.amm.clone(), route) else {
        return Err(ContractError::NoSwapRoute {});
    };
    let l = take_collateral(deps.branch(), &env, &cfg, &liquidator, &order, &prices)?;
    MARKETS.save(deps.storage, &order.debt_denom, &l.market)?;
    let min_out = l.repay.checked_add(min_profit)?;
    let before = deps.querier.query_balance(&env.contract.address, &order.debt_denom)?.amount;
    let pending =
        Pending { liquidator: liquidator.clone(), denom: order.debt_denom.clone(), repay: l.repay, min_out, before };
    PENDING.save(deps.storage, &pending)?;
    let msg = WasmMsg::Execute {
        contract_addr: amm.into_string(),
        msg: to_json_binary(&AmmMsg::Swap { route, min_out, receiver: None })?,
        funds: vec![Coin { denom: order.collateral_denom.clone(), amount: l.seize }],
    };
    Ok(liquidation_response("liquidate_via_swap", &liquidator, &order, &l)
        .add_submessage(SubMsg::reply_on_success(msg, SWAP_REPLY)))
}

/// The swap went through: take the repayment out of the proceeds and hand the rest to the liquidator.
#[cfg_attr(not(feature = "library"), entry_point)]
pub fn reply(deps: DepsMut, env: Env, msg: Reply) -> Result<Response, ContractError> {
    if msg.id != SWAP_REPLY {
        return Err(ContractError::Unauthorized {});
    }
    let pending = PENDING.load(deps.storage)?;
    PENDING.remove(deps.storage);
    let now = deps.querier.query_balance(&env.contract.address, &pending.denom)?.amount;
    let got = now.saturating_sub(pending.before);
    if got < pending.min_out {
        return Err(ContractError::Slippage { got, min: pending.min_out });
    }
    let mut m = MARKETS.load(deps.storage, &pending.denom)?;
    m.cash = m.cash.checked_add(pending.repay)?;
    MARKETS.save(deps.storage, &pending.denom, &m)?;
    let profit = got - pending.repay;
    Ok(Response::new()
        .add_messages(send(&pending.liquidator, profit, &pending.denom))
        .add_attribute("action", "liquidation_swapped")
        .add_attribute("proceeds", got)
        .add_attribute("profit", profit))
}

// ---------------------------------------------------------------- poke

fn fresh_mark(num: Uint128, den: Uint128, env: &Env) -> RateMark {
    RateMark { num, den, anchor_num: num, anchor_den: den, anchor_time: env.block.time }
}

/// Anybody may move the rate guard's marks to a rate that passes it, and the anchor of a price jump guard by one
/// step at most towards a signed price beyond it.
fn poke(
    mut deps: DepsMut,
    env: Env,
    info: MessageInfo,
    prices: Vec<AssetPrice>,
) -> Result<Response, ContractError> {
    no_funds(&info)?;
    let cfg = CONFIG.load(deps.storage)?;
    // A paused pool or hub may be paused because a rate is wrong: nothing is raised meanwhile. A fall is still
    // followed. A fully paused pool takes no price.
    let full = cfg.pause == Some(PauseMode::Full);
    for denom in DENOMS.load(deps.storage)? {
        let PriceKind::Liatom { hub } = load_asset(deps.as_ref(), &env, &denom)?.price else { continue };
        // a hub that does not answer must not stop the prices of everything else from being refreshed
        let Ok(rate) = risk::hub_rate(deps.as_ref(), &env, &cfg, &denom, &hub) else { continue };
        if !rate.markable {
            continue;
        }
        if !full && !risk::hub_paused(deps.as_ref(), &hub).unwrap_or(true) {
            risk::mark_rate(deps.branch(), &env, &denom, &rate)?;
        } else {
            let mut mark = RATE_MARKS.load(deps.storage, &denom)?;
            if risk::lower_anchor(&mut mark, &rate) {
                RATE_MARKS.save(deps.storage, &denom, &mark)?;
            }
        }
    }
    if full {
        return Ok(Response::new().add_attribute("action", "poke"));
    }
    let o = risk::oracle_config(deps.as_ref(), &env, &cfg)?;
    for (i, given) in prices.iter().enumerate() {
        if prices[..i].iter().any(|p| p.denom == given.denom) {
            return Err(ContractError::BadPrice { reason: format!("{}: given twice", given.denom) });
        }
        load_asset(deps.as_ref(), &env, &given.denom)?;
        let s = risk::signed_price(deps.as_ref(), &env, &o, given, false)?;
        let mut mark = s.mark;
        let age = env.block.time.seconds().saturating_sub(mark.anchor_time.seconds());
        if s.jumped && age >= o.jump_window_secs {
            let step = mark.anchor_price.multiply_ratio(u128::from(o.jump_bps), BPS);
            mark.anchor_price = if mark.price > mark.anchor_price {
                mark.anchor_price.checked_add(step)?
            } else {
                mark.anchor_price.checked_sub(step)?
            };
            mark.anchor_time = env.block.time;
        }
        PRICE_MARKS.save(deps.storage, &given.denom, &mark)?;
    }
    Ok(Response::new().add_attribute("action", "poke"))
}

// ---------------------------------------------------------------- admin

fn add_asset(deps: DepsMut, env: Env, info: MessageInfo, a: Asset) -> Result<Response, ContractError> {
    let cfg = admin_only(deps.as_ref(), &info)?;
    validate_asset(&a)?;
    let mut denoms = DENOMS.load(deps.storage)?;
    if denoms.contains(&a.denom) {
        return Err(ContractError::AlreadyListed { denom: a.denom });
    }
    if denoms.len() >= MAX_ASSETS {
        return Err(invalid("the pool lists at most 16 coins"));
    }
    if deps.querier.query_supply(&a.denom)?.amount.is_zero() {
        return Err(invalid("the coin does not exist"));
    }
    let atom = risk::atom_denom(deps.as_ref())?;
    match &a.price {
        PriceKind::Atom {} => {
            if atom.is_some() || a.denom != deps.querier.query_bonded_denom()? {
                return Err(invalid("ATOM is the bond denom, listed once"));
            }
        }
        PriceKind::Liatom { hub } => {
            let hub = deps.api.addr_validate(hub)?;
            if hub != cfg.hub {
                return Err(invalid("only the hub the pool was created with prices a coin"));
            }
            let hub_config = hub::config(&deps.querier, &hub)?;
            if atom.as_deref() != Some(hub_config.bond_denom.as_str()) || hub_config.liatom_denom != a.denom {
                return Err(invalid("list ATOM first; a liATOM coin is the token of its hub"));
            }
            let (num, den) = hub::rate(&deps.querier, &hub)?;
            RATE_MARKS.save(deps.storage, &a.denom, &fresh_mark(num, den, &env))?;
        }
        PriceKind::Stable { .. } | PriceKind::Oracle {} => {}
    }
    ASSETS.save(deps.storage, &a.denom, &a)?;
    MARKETS.save(
        deps.storage,
        &a.denom,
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
    denoms.push(a.denom.clone());
    DENOMS.save(deps.storage, &denoms)?;
    Ok(Response::new().add_attribute("action", "add_asset").add_attribute("denom", a.denom))
}

/// Whether the new way of pricing is the old one; only the band of a stable coin may differ.
fn same_price_kind(old: &PriceKind, new: &PriceKind) -> bool {
    match (old, new) {
        (PriceKind::Stable { target: a, .. }, PriceKind::Stable { target: b, .. }) => a == b,
        _ => old == new,
    }
}

fn update_asset(deps: DepsMut, env: Env, info: MessageInfo, new: Asset) -> Result<Response, ContractError> {
    admin_only(deps.as_ref(), &info)?;
    validate_asset(&new)?;
    // with a lowering whose time has come already folded in
    let old = load_asset(deps.as_ref(), &env, &new.denom)?;
    if !same_price_kind(&old.price, &new.price) {
        return Err(invalid("the way a coin is priced cannot change"));
    }
    // interest so far is counted at the old rates
    let m = load_market(deps.as_ref(), &env, &old)?;
    MARKETS.save(deps.storage, &new.denom, &m)?;

    let (liq, open) = (old.liq_threshold_bps, old.open_threshold_bps);
    let pending = PENDING_THRESHOLDS.may_load(deps.storage, &new.denom)?.filter(|p| env.block.time < p.at);
    if new.liq_threshold_bps < liq || new.open_threshold_bps < open {
        // repeating the same lowering does not restart its clock
        let at = pending
            .filter(|p| {
                (p.liq_threshold_bps, p.open_threshold_bps) == (new.liq_threshold_bps, new.open_threshold_bps)
            })
            .map_or(env.block.time.plus_seconds(CHANGE_DELAY_SECS), |p| p.at);
        let waiting = PendingThresholds {
            liq_threshold_bps: new.liq_threshold_bps,
            open_threshold_bps: new.open_threshold_bps,
            at,
        };
        PENDING_THRESHOLDS.save(deps.storage, &new.denom, &waiting)?;
    } else {
        PENDING_THRESHOLDS.remove(deps.storage, &new.denom);
    }
    // raises count at once, lowerings wait
    let stored = Asset {
        liq_threshold_bps: new.liq_threshold_bps.max(liq),
        open_threshold_bps: new.open_threshold_bps.max(open),
        ..new
    };
    // what is in force during the week has to be sound as well
    validate_asset(&stored)?;
    ASSETS.save(deps.storage, &stored.denom, &stored)?;
    Ok(Response::new().add_attribute("action", "update_asset").add_attribute("denom", stored.denom))
}

fn set_route(
    deps: DepsMut,
    info: MessageInfo,
    collateral_denom: String,
    debt_denom: String,
    route: Vec<u64>,
) -> Result<Response, ContractError> {
    admin_only(deps.as_ref(), &info)?;
    for d in [&collateral_denom, &debt_denom] {
        if !ASSETS.has(deps.storage, d) {
            return Err(ContractError::UnknownAsset { denom: d.clone() });
        }
    }
    if collateral_denom == debt_denom || route.len() > 3 {
        return Err(invalid("a route of at most 3 pools between two coins"));
    }
    if route.is_empty() {
        ROUTES.remove(deps.storage, (&collateral_denom, &debt_denom));
    } else {
        ROUTES.save(deps.storage, (&collateral_denom, &debt_denom), &route)?;
    }
    Ok(Response::new().add_attribute("action", "set_route"))
}

fn set_signers(
    deps: DepsMut,
    env: Env,
    info: MessageInfo,
    signers: Vec<Binary>,
    threshold: u8,
) -> Result<Response, ContractError> {
    let mut cfg = admin_only(deps.as_ref(), &info)?;
    let current = risk::oracle_config(deps.as_ref(), &env, &cfg)?;
    validate_oracle(&OracleConfig { signers: signers.clone(), threshold, ..current.clone() })?;
    cfg.oracle = current;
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
            cfg.oracle = risk::oracle_config(deps, &env, &cfg)?;
            to_json_binary(&ConfigResponse {
                config: cfg,
                pending_signers: PENDING_SIGNERS.may_load(deps.storage)?.filter(|p| env.block.time < p.at),
                liquidations_from: LIQUIDATIONS_FROM
                    .may_load(deps.storage)?
                    .filter(|at| env.block.time < *at)
                    .map(|at| at.seconds()),
            })?
        }
        QueryMsg::Assets {} => {
            let list = DENOMS
                .load(deps.storage)?
                .iter()
                .map(|d| asset_response(deps, &env, d))
                .collect::<Result<Vec<_>, _>>()?;
            to_json_binary(&list)?
        }
        QueryMsg::Account { address, prices } => {
            let who = deps.api.addr_validate(&address)?;
            to_json_binary(&account_response(deps, &env, &who, &prices)?)?
        }
    })
}

fn asset_response(deps: Deps, env: &Env, denom: &str) -> Result<AssetResponse, ContractError> {
    let asset = load_asset(deps, env, denom)?;
    let m = load_market(deps, env, &asset)?;
    let debt = math::debt_of(m.scaled_debt, m.index)?;
    let u = math::utilization(m.cash, debt, m.reserves);
    let rate = math::borrow_rate(&asset.rates, u);
    let supply_rate = rate * u / BPS * (BPS - u128::from(asset.reserve_factor_bps)) / BPS;
    Ok(AssetResponse {
        market: m,
        debt,
        utilization_bps: u.into(),
        borrow_rate_bps: rate.into(),
        supply_rate_bps: supply_rate.into(),
        price_mark: PRICE_MARKS.may_load(deps.storage, denom)?,
        rate_mark: RATE_MARKS.may_load(deps.storage, denom)?,
        pending_thresholds: PENDING_THRESHOLDS.may_load(deps.storage, denom)?.filter(|p| env.block.time < p.at),
        asset,
    })
}

/// Values an account with the given prices, or the last accepted ones; no signature or guard is looked at.
fn account_totals(
    deps: Deps,
    env: &Env,
    acc: &Account,
    prices: &[QueryPrice],
) -> Result<risk::Totals, ContractError> {
    let denoms = denoms_of(acc);
    let assets = denoms.iter().map(|d| load_asset(deps, env, d)).collect::<Result<Vec<_>, _>>()?;
    let in_atom = assets.iter().all(|a| matches!(a.price, PriceKind::Atom {} | PriceKind::Liatom { .. }));
    let price_of = |d: &str| -> Result<Uint128, ContractError> {
        match prices.iter().find(|p| p.denom == d) {
            Some(p) => Ok(p.price),
            None => Ok(PRICE_MARKS.load(deps.storage, d)?.price),
        }
    };
    let atom_price = if in_atom {
        Uint128::new(ONE)
    } else {
        match risk::atom_denom(deps)? {
            Some(d) if assets.iter().any(|a| matches!(a.price, PriceKind::Atom {} | PriceKind::Liatom { .. })) => {
                price_of(&d)?
            }
            _ => Uint128::zero(),
        }
    };
    let one = Uint128::one();
    let mut v =
        risk::Valuation { px: vec![], marks: vec![], rates: vec![], borrow_blocked: None, doubt: vec![] };
    for a in assets {
        let px = match &a.price {
            PriceKind::Atom {} => math::Px::new(one, one, atom_price),
            PriceKind::Liatom { hub } => {
                // a hub that does not answer leaves the highest rate seen, so that accounts can still be looked at
                let (num, den) = match hub::rate(&deps.querier, &deps.api.addr_validate(hub)?) {
                    Ok(rate) => rate,
                    Err(_) => {
                        let mark = RATE_MARKS.load(deps.storage, &a.denom)?;
                        (mark.num, mark.den)
                    }
                };
                math::Px::new(num, den, atom_price)
            }
            _ => math::Px::new(one, one, price_of(&a.denom)?),
        };
        v.px.push((a, px));
    }
    risk::totals(&v, acc, &owed(deps, env, acc)?)
}

fn account_response(
    deps: Deps,
    env: &Env,
    who: &Addr,
    prices: &[QueryPrice],
) -> Result<AccountResponse, ContractError> {
    let acc = account(deps, who)?;
    let holding = |(denom, amount): &(String, Uint128)| Holding { denom: denom.clone(), amount: *amount };
    let mut supplied = vec![];
    for denom in DENOMS.load(deps.storage)? {
        let shares = shares_of(deps, who, &denom)?;
        if shares.is_zero() {
            continue;
        }
        let m = load_market(deps, env, &load_asset(deps, env, &denom)?)?;
        let amount = ratio(&[shares.u128(), value_of_shares(&m)?.u128()], &[m.shares.u128()], false)?;
        supplied.push(Supplied { denom, amount, shares });
    }
    let t = if acc.coins() == 0 { None } else { account_totals(deps, env, &acc, prices).ok() };
    let weighted = |w: Uint512| Uint128::try_from(w / Uint512::from(BPS)).ok();
    Ok(AccountResponse {
        collateral: acc.collateral.iter().map(holding).collect(),
        debts: owed(deps, env, &acc)?.iter().map(holding).collect(),
        supplied,
        borrow_limit: t.as_ref().and_then(|t| weighted(t.borrow)),
        liquidation_limit: t.as_ref().and_then(|t| weighted(t.liquidation)),
        open_limit: t.as_ref().and_then(|t| weighted(t.open)),
        collateral_value: t.as_ref().map(|t| t.collateral),
        debt_value: t.as_ref().map(|t| t.debt),
        account: acc,
    })
}
