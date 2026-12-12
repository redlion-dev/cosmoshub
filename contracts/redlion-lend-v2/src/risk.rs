//! What an account is worth: hub rates, signed prices and the guards on both.

use cosmwasm_std::{Deps, DepsMut, Env, Uint128, Uint512};

use crate::error::ContractError;
use crate::math::{self, Px, BPS, ONE};
use crate::msg::AssetPrice;
use crate::state::*;
use crate::{hub, oracle};

/// The upward allowance of the rate guard grows for at most this long without a new anchor.
const MAX_ANCHOR_AGE_SECS: u64 = 14 * 86_400;

pub fn blocked(reason: &str) -> ContractError {
    ContractError::Blocked { reason: reason.to_string() }
}

fn bad_price(reason: String) -> ContractError {
    ContractError::BadPrice { reason }
}

/// A listed asset with the thresholds in force: a pending lowering counts once its time has come.
pub fn load_asset(deps: Deps, env: &Env, denom: &str) -> Result<Asset, ContractError> {
    let mut a = ASSETS
        .may_load(deps.storage, denom)?
        .ok_or_else(|| ContractError::UnknownAsset { denom: denom.to_string() })?;
    if let Some(p) = PENDING_THRESHOLDS.may_load(deps.storage, denom)? {
        if env.block.time >= p.at {
            a.liq_threshold_bps = p.liq_threshold_bps;
            a.open_threshold_bps = p.open_threshold_bps;
        }
    }
    Ok(a)
}

pub fn oracle_config(deps: Deps, env: &Env, cfg: &Config) -> Result<OracleConfig, ContractError> {
    let mut o = cfg.oracle.clone();
    if let Some(p) = PENDING_SIGNERS.may_load(deps.storage)? {
        if env.block.time >= p.at {
            o.signers = p.signers;
            o.threshold = p.threshold;
        }
    }
    Ok(o)
}

// ---------------------------------------------------------------- the hub rate guard

pub struct Rate {
    pub num: Uint128,
    pub den: Uint128,
    pub borrow_blocked: Option<&'static str>,
    pub liquidation_blocked: Option<&'static str>,
    /// Whether the marks may be moved to this rate.
    pub markable: bool,
}

/// Whether num/den is more than `bps` below the mark `base_num / base_den`.
fn fallen(num: Uint128, den: Uint128, base_num: Uint128, base_den: Uint128, bps: u16) -> bool {
    math::greater(
        &[base_num.u128(), den.u128(), BPS - u128::from(bps)],
        &[num.u128(), base_den.u128(), BPS],
    )
}

/// Reads the hub rate of the liATOM coin `denom` and judges it. Fails if the hub does not answer.
///
/// A fall within `max_down_bps` (a slash) stops nothing: a lower rate only values the collateral lower. A deeper
/// fall below the recent rate (the anchor) looks like a fault in the hub and stops liquidations too. A deeper fall
/// below the highest rate ever seen, reached in smaller steps, stops only new risk until the admin accepts it.
pub fn hub_rate(deps: Deps, env: &Env, cfg: &Config, denom: &str, hub_addr: &str) -> Result<Rate, ContractError> {
    let (num, den) = hub::rate(&deps.querier, &deps.api.addr_validate(hub_addr)?)?;
    let mark = RATE_MARKS.load(deps.storage, denom)?;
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

pub fn hub_paused(deps: Deps, hub_addr: &str) -> Result<bool, ContractError> {
    Ok(hub::config(&deps.querier, &deps.api.addr_validate(hub_addr)?)?.pause.is_some())
}

/// The anchor follows a fall at once, so that falls which are each acceptable do not add up against an old mark.
/// Returns whether it moved.
pub fn lower_anchor(mark: &mut RateMark, rate: &Rate) -> bool {
    let lower = math::greater(&[mark.anchor_num.u128(), rate.den.u128()], &[rate.num.u128(), mark.anchor_den.u128()]);
    if lower {
        mark.anchor_num = rate.num;
        mark.anchor_den = rate.den;
    }
    lower
}

/// Moves the guard's marks after a rate passed it.
pub fn mark_rate(deps: DepsMut, env: &Env, denom: &str, rate: &Rate) -> Result<(), ContractError> {
    let mut mark = RATE_MARKS.load(deps.storage, denom)?;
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
    RATE_MARKS.save(deps.storage, denom, &mark)?;
    Ok(())
}

// ---------------------------------------------------------------- signed prices

pub struct Signed {
    pub price: Uint128,
    /// The mark to store if the price is used.
    pub mark: PriceMark,
    /// The price moved too far too fast: no new borrowing.
    pub jumped: bool,
}


pub fn signed_price(
    deps: Deps,
    env: &Env,
    o: &OracleConfig,
    given: &AssetPrice,
    liquidating: bool,
) -> Result<Signed, ContractError> {
    let max_age = if liquidating { o.liq_max_age_secs } else { o.max_age_secs };
    let (price, signed_at) = oracle::price(deps.api, env, o, &given.denom, &given.signatures, max_age)?;
    let mut mark = PriceMark { price, signed_at, anchor_price: price, anchor_time: env.block.time };
    let mut jumped = false;
    if let Some(last) = PRICE_MARKS.may_load(deps.storage, &given.denom)? {
        if signed_at < last.signed_at {
            // Somebody showing a newer price first must not void a liquidation: an older one that is still within the
            // age window is as good, and the mark stays where it is.
            if liquidating && signed_at.saturating_add(o.liq_max_age_secs) >= last.signed_at {
                return Ok(Signed { price, mark: last, jumped: false });
            }
            return Err(bad_price(format!("{}: older than a price already used", given.denom)));
        }
        // The anchor is never forgotten: it follows a price within `jump_bps` of it, at most once per window.
        let moved = price.abs_diff(last.anchor_price);
        jumped = math::greater(&[moved.u128(), BPS], &[last.anchor_price.u128(), o.jump_bps.into()]);
        if jumped || env.block.time.seconds().saturating_sub(last.anchor_time.seconds()) < o.jump_window_secs {
            mark.anchor_price = last.anchor_price;
            mark.anchor_time = last.anchor_time;
        }
    }
    Ok(Signed { price, mark, jumped })
}

// ---------------------------------------------------------------- the value of an account

pub struct Valuation {
    /// Every coin of the account with its value per base unit.
    pub px: Vec<(Asset, Px)>,
    pub marks: Vec<(String, PriceMark)>,
    pub rates: Vec<(String, Rate)>,
    /// Why no new risk may be taken with these coins now.
    pub borrow_blocked: Option<String>,
    /// The coins of `px` that are counted by a bound in the borrower's favour, with what is certain about them: the
    /// least a collateral is worth, the most a debt is. The bound may say that an account is liquidatable; who may
    /// liquidate it and for what bonus is decided by the certain values.
    pub doubt: Vec<(String, Px)>,
}

impl Valuation {
    pub fn of(&self, denom: &str) -> Result<&(Asset, Px), ContractError> {
        self.px
            .iter()
            .find(|(a, _)| a.denom == denom)
            .ok_or_else(|| ContractError::UnknownAsset { denom: denom.to_string() })
    }

    /// Stores what was learned from a use that passed every check.
    pub fn save(&self, mut deps: DepsMut, env: &Env, rates: bool) -> Result<(), ContractError> {
        for (denom, mark) in &self.marks {
            PRICE_MARKS.save(deps.storage, denom, mark)?;
        }
        if rates {
            for (denom, rate) in &self.rates {
                mark_rate(deps.branch(), env, denom, rate)?;
            }
        }
        Ok(())
    }
}

/// The denom of the listed ATOM.
pub fn atom_denom(deps: Deps) -> Result<Option<String>, ContractError> {
    for denom in DENOMS.load(deps.storage)? {
        if ASSETS.load(deps.storage, &denom)?.price == (PriceKind::Atom {}) {
            return Ok(Some(denom));
        }
    }
    Ok(None)
}

/// A liquidation, which must not be stopped by a coin that does not change hands.
pub struct Liquidating<'a> {
    pub debt_denom: &'a str,
    pub collateral_denom: &'a str,
    /// The keeper alone may value a silent coin by its last price.
    pub keeper: bool,
    pub collateral: &'a [(String, Uint128)],
    /// In coins, not scaled.
    pub debts: &'a [(String, Uint128)],
}

/// The units of its price source that a coin is: the hub rate for liATOM, one for every other.
struct Unit {
    asset: Asset,
    source: String,
    num: Uint128,
    den: Uint128,
}

/// Which way a silent price has to be wrong to favour the borrower: up if, counted by it, the collateral that
/// hangs on it weighs more at the liquidation threshold than the debt does.
fn favours_up(units: &[Unit], l: &Liquidating, source: &str) -> Result<bool, ContractError> {
    let (mut held, mut owed) = (Uint512::zero(), Uint512::zero());
    for u in units.iter().filter(|u| u.source == source) {
        let count = |list: &[(String, Uint128)]| -> Result<Uint512, ContractError> {
            let amount = list.iter().find(|(d, _)| *d == u.asset.denom).map(|(_, x)| *x).unwrap_or_default();
            Ok(Uint512::from(Px::new(u.num, u.den, Uint128::new(ONE)).value(amount, false)?))
        };
        held += count(l.collateral)? * Uint512::from(u128::from(u.asset.liq_threshold_bps));
        owed += count(l.debts)? * Uint512::from(BPS);
    }
    Ok(held > owed)
}

/// Values the coins `denoms`. An account of ATOM and liATOM only is valued in ATOM, by the hub rate alone, and
/// takes no prices. Any other is valued in dollars. Borrowing takes exactly the signed prices it uses; a
/// liquidation ignores ones it does not need, so that a coin added in front of it cannot void it.
pub fn value(
    deps: Deps,
    env: &Env,
    cfg: &Config,
    denoms: &[String],
    prices: &[AssetPrice],
    liquidating: Option<&Liquidating>,
) -> Result<Valuation, ContractError> {
    let assets = denoms.iter().map(|d| load_asset(deps, env, d)).collect::<Result<Vec<_>, _>>()?;
    let in_atom = assets.iter().all(|a| matches!(a.price, PriceKind::Atom {} | PriceKind::Liatom { .. }));
    let atom = atom_denom(deps)?;
    let mut out = Valuation { px: vec![], marks: vec![], rates: vec![], borrow_blocked: None, doubt: vec![] };

    let mut units = Vec::new();
    for a in assets {
        let (source, num, den) = match &a.price {
            PriceKind::Liatom { hub } => {
                let source = atom.clone().ok_or_else(|| blocked("ATOM is not listed"))?;
                let traded = liquidating.is_some_and(|l| a.denom == l.collateral_denom || a.denom == l.debt_denom);
                let kept = liquidating.is_some() && !traded;
                match hub_rate(deps, env, cfg, &a.denom, hub) {
                    Ok(rate) if rate.liquidation_blocked.is_none() => {
                        if let Some(reason) = rate.borrow_blocked {
                            out.borrow_blocked = Some(reason.to_string());
                        }
                        if liquidating.is_none() && hub_paused(deps, hub)? {
                            out.borrow_blocked = Some("the hub is paused".to_string());
                        }
                        let (num, den) = (rate.num, rate.den);
                        out.rates.push((a.denom.clone(), rate));
                        (source, num, den)
                    }
                    // A liATOM that stays where it is counts at the highest rate seen, in the borrower's favour: a
                    // hub that fails must not shield the rest of an account.
                    _ if kept => {
                        let mark = RATE_MARKS.load(deps.storage, &a.denom)?;
                        // nothing about what it is worth now is certain
                        out.doubt.push((a.denom.clone(), Px::new(Uint128::zero(), Uint128::one(), Uint128::zero())));
                        (source, mark.num, mark.den)
                    }
                    Ok(rate) => {
                        let reason = rate.liquidation_blocked.unwrap_or("the hub rate is blocked");
                        if liquidating.is_some() {
                            return Err(blocked(reason));
                        }
                        out.borrow_blocked = Some(reason.to_string());
                        (source, rate.num, rate.den)
                    }
                    Err(e) => return Err(e),
                }
            }
            _ => (a.denom.clone(), Uint128::one(), Uint128::one()),
        };
        units.push(Unit { asset: a, source, num, den });
    }

    let mut needed: Vec<&str> = Vec::new();
    if !in_atom {
        for u in &units {
            if !needed.contains(&u.source.as_str()) {
                needed.push(&u.source);
            }
        }
    }
    for (i, p) in prices.iter().enumerate() {
        if prices[..i].iter().any(|q| q.denom == p.denom) {
            return Err(bad_price(format!("{}: given twice", p.denom)));
        }
        if liquidating.is_none() && !needed.contains(&p.denom.as_str()) {
            return Err(bad_price(format!("{}: not needed", p.denom)));
        }
    }

    let o = oracle_config(deps, env, cfg)?;
    let mut known: Vec<(&str, Uint128)> = Vec::new();
    for &d in &needed {
        if let Some(given) = prices.iter().find(|p| p.denom == d) {
            let s = signed_price(deps, env, &o, given, liquidating.is_some())?;
            if s.jumped {
                out.borrow_blocked = Some(format!("{d}: the price moved too fast; poke the pool with it and wait"));
            }
            if let PriceKind::Stable { target, band_bps } = load_asset(deps, env, d)?.price {
                let off = s.price.abs_diff(target);
                if math::greater(&[off.u128(), BPS], &[target.u128(), band_bps.into()]) {
                    out.borrow_blocked = Some(format!("{d}: off its peg"));
                }
            }
            out.marks.push((d.to_string(), s.mark));
            known.push((d, s.price));
            continue;
        }
        // The keeper's way past a silent coin. The two coins that change hands always need a signed price.
        let missing = || bad_price(format!("{d}: price missing"));
        let l = liquidating.filter(|l| l.keeper).ok_or_else(missing)?;
        let traded = |x: &str| units.iter().any(|u| u.asset.denom == x && u.source == d);
        if traded(l.debt_denom) || traded(l.collateral_denom) {
            return Err(missing());
        }
        let old = |m: &PriceMark| env.block.time.seconds() >= m.signed_at.saturating_add(SILENT_PRICE_SECS);
        let last = PRICE_MARKS.may_load(deps.storage, d)?.filter(old).ok_or_else(missing)?;
        // one price for every coin that hangs on it, so that the margin cannot pull two of them apart
        let up = favours_up(&units, l, d)?;
        let bps = if up { BPS + u128::from(SILENT_MARGIN_BPS) } else { BPS - u128::from(SILENT_MARGIN_BPS) };
        known.push((d, last.price.multiply_ratio(bps, BPS)));
        for u in units.iter().filter(|u| u.source == d) {
            // a liATOM counted by its rate mark is already certain of nothing
            if out.doubt.iter().any(|(x, _)| *x == u.asset.denom) {
                continue;
            }
            let owes = l.debts.iter().any(|(x, _)| *x == u.asset.denom);
            let bps = if owes { BPS + u128::from(SILENT_MARGIN_BPS) } else { BPS - u128::from(SILENT_MARGIN_BPS) };
            let px = Px::new(u.num, u.den, last.price.multiply_ratio(bps, BPS));
            out.doubt.push((u.asset.denom.clone(), px));
        }
    }

    for u in &units {
        let price = if in_atom {
            Uint128::new(ONE)
        } else {
            known.iter().find(|(d, _)| *d == u.source).map(|(_, p)| *p).ok_or_else(|| blocked("price missing"))?
        };
        out.px.push((u.asset.clone(), Px::new(u.num, u.den, price)));
    }
    Ok(out)
}

/// Totals of an account: debts rounded up, collateral down.
pub struct Totals {
    pub debt: Uint128,
    pub collateral: Uint128,
    /// The same with every coin counted by a bound at its certain value instead: what a liquidator is paid by.
    pub sure_debt: Uint128,
    pub sure_collateral: Uint128,
    /// Collateral weighted by `max_ltv`, the liquidation and the open threshold, still times `BPS`.
    pub borrow: Uint512,
    pub liquidation: Uint512,
    pub open: Uint512,
    /// The largest `min_bonus` among the collaterals.
    pub min_bonus_bps: u16,
}

impl Totals {
    /// Whether the debt is above the weighted collateral `limit`.
    pub fn above(&self, limit: Uint512) -> bool {
        Uint512::from(self.debt) * Uint512::from(BPS) > limit
    }

    /// Whether the collateral covers less than the debt and `bonus_bps` over it.
    pub fn covers_less_than(&self, bonus_bps: u16) -> bool {
        math::greater(&[self.debt.u128(), BPS + u128::from(bonus_bps)], &[self.collateral.u128(), BPS])
    }

    /// The same by certain values only.
    pub fn surely_covers_less_than(&self, bonus_bps: u16) -> bool {
        math::greater(&[self.sure_debt.u128(), BPS + u128::from(bonus_bps)], &[self.sure_collateral.u128(), BPS])
    }
}

/// `debts` in coins, not scaled.
pub fn totals(v: &Valuation, acc: &Account, debts: &[(String, Uint128)]) -> Result<Totals, ContractError> {
    let certain = |denom: &str, px: &Px| v.doubt.iter().find(|(d, _)| d == denom).map_or(*px, |(_, p)| *p);
    let mut t = Totals {
        debt: Uint128::zero(),
        collateral: Uint128::zero(),
        sure_debt: Uint128::zero(),
        sure_collateral: Uint128::zero(),
        borrow: Uint512::zero(),
        liquidation: Uint512::zero(),
        open: Uint512::zero(),
        min_bonus_bps: 0,
    };
    for (denom, amount) in &acc.collateral {
        let (a, px) = v.of(denom)?;
        let value = px.value(*amount, false)?;
        t.sure_collateral = t.sure_collateral.checked_add(certain(denom, px).value(*amount, false)?)?;
        // what came in above the cap backs no borrowing
        let counted = px.value(amount.saturating_sub(acc.above_cap(denom)), false)?;
        let weighted = |bps: u16| Uint512::from(value) * Uint512::from(u128::from(bps));
        t.collateral = t.collateral.checked_add(value)?;
        if !a.paused && a.collateral_enabled {
            t.borrow += Uint512::from(counted) * Uint512::from(u128::from(a.max_ltv_bps));
        }
        t.liquidation += weighted(a.liq_threshold_bps);
        t.open += weighted(a.open_threshold_bps);
        t.min_bonus_bps = t.min_bonus_bps.max(a.min_bonus_bps);
    }
    for (denom, amount) in debts {
        let (_, px) = v.of(denom)?;
        t.debt = t.debt.checked_add(px.value(*amount, true)?)?;
        t.sure_debt = t.sure_debt.checked_add(certain(denom, px).value(*amount, true)?)?;
    }
    Ok(t)
}
