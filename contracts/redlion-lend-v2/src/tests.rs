use std::collections::BTreeMap;

use cosmwasm_std::testing::{message_info, mock_env, MockApi, MockStorage};
use cosmwasm_std::{
    coin, from_json, to_json_binary, Addr, BalanceResponse, BankMsg, BankQuery, Binary, BondedDenomResponse, Coin,
    ContractResult, CosmosMsg, Empty, Env, Order, OwnedDeps, Querier, QuerierResult, QueryRequest, Reply, Response,
    StakingQuery, Storage, SubMsgResponse, SubMsgResult, SupplyResponse, SystemResult, Uint128, WasmMsg, WasmQuery,
};
use k256::ecdsa::signature::hazmat::PrehashSigner;
use k256::ecdsa::{Signature, SigningKey};
use proptest::prelude::*;
use sha2::{Digest, Sha256};

use crate::contract::{execute, instantiate, migrate, query, reply};
use crate::error::ContractError;
use crate::hub::{HubConfig, HubPool};
use crate::math::{self, ONE};
use crate::msg::*;
use crate::state::*;

const ATOM: &str = "uatom";
const USDC: &str = "ibc/usdc";
const LIATOM: &str = "factory/hub/liatom";
const BTC: &str = "ibc/btc";
const COINS: [&str; 4] = [LIATOM, ATOM, USDC, BTC];
const M: u128 = 1_000_000;
const DAY: u64 = 86_400;

// ---------------------------------------------------------------- mock chain

/// The hub, the staking query and the bank.
struct Chain {
    value: u128,
    supply: u128,
    pause: Option<String>,
    /// The hub answers nothing.
    broken: bool,
    bank: BTreeMap<(String, String), u128>,
}

impl Querier for Chain {
    fn raw_query(&self, bin_request: &[u8]) -> QuerierResult {
        let request: QueryRequest<Empty> = from_json(bin_request).unwrap();
        let ok = |b: Binary| SystemResult::Ok(ContractResult::Ok(b));
        let balance = |a: &str, d: &str| self.bank.get(&(a.to_string(), d.to_string())).copied().unwrap_or(0);
        match request {
            QueryRequest::Bank(BankQuery::Balance { address, denom }) => {
                let amount = coin(balance(&address, &denom), denom);
                ok(to_json_binary(&BalanceResponse::new(amount)).unwrap())
            }
            QueryRequest::Bank(BankQuery::Supply { denom }) => {
                let amount = if COINS.contains(&denom.as_str()) { 1_000_000 * M } else { 0 };
                ok(to_json_binary(&SupplyResponse::new(coin(amount, denom))).unwrap())
            }
            QueryRequest::Staking(StakingQuery::BondedDenom {}) => {
                ok(to_json_binary(&BondedDenomResponse::new(ATOM.into())).unwrap())
            }
            QueryRequest::Wasm(WasmQuery::Smart { msg, .. }) => {
                if self.broken {
                    return SystemResult::Ok(ContractResult::Err("the hub is broken".into()));
                }
                let msg = String::from_utf8(msg.to_vec()).unwrap();
                ok(match msg.as_str() {
                    r#"{"config":{}}"# => to_json_binary(&HubConfig {
                        liatom_denom: LIATOM.into(),
                        bond_denom: ATOM.into(),
                        pause: self.pause.clone(),
                    }),
                    r#"{"pool":{}}"# => to_json_binary(&HubPool {
                        pool_value: self.value.into(),
                        liatom_supply: self.supply.into(),
                        pending_liatom: Uint128::zero(),
                    }),
                    other => panic!("unexpected hub query {other}"),
                }
                .unwrap())
            }
            other => panic!("unexpected query {other:?}"),
        }
    }
}

// ---------------------------------------------------------------- world

struct World {
    deps: OwnedDeps<MockStorage, MockApi, Chain>,
    env: Env,
    admin: Addr,
    keeper: Addr,
    amm: Addr,
    keys: Vec<SigningKey>,
    /// Oracle prices: millionths of a dollar per base unit, times 1e18.
    prices: BTreeMap<String, u128>,
    /// What the mock swap pays, in bps of the oracle value.
    swap_bps: u128,
    swap_to: String,
}

fn key(n: u8) -> SigningKey {
    SigningKey::from_slice(&[n; 32]).unwrap()
}

fn public(k: &SigningKey) -> Binary {
    Binary::new(k.verifying_key().to_encoded_point(true).as_bytes().to_vec())
}

fn u(x: u128) -> Uint128 {
    Uint128::new(x)
}

fn asset(denom: &str, price: PriceKind) -> Asset {
    let (ltv, liq, open) = match denom {
        USDC => (8000, 8500, 9000),
        BTC => (5000, 6500, 7500),
        _ => (7000, 7500, 8000),
    };
    Asset {
        denom: denom.into(),
        price,
        collateral_enabled: true,
        borrow_enabled: denom != LIATOM,
        max_ltv_bps: ltv,
        liq_threshold_bps: liq,
        open_threshold_bps: open,
        bonus_bps: 500,
        min_bonus_bps: 100,
        supply_cap: u(u64::MAX.into()),
        top_up_over_cap: true,
        borrow_cap: u(u64::MAX.into()),
        min_debt: u(if denom == BTC { 1_000 } else { M }),
        min_first_supply: u(if denom == BTC { 10_000 } else { 10 * M }),
        reserve_factor_bps: 1000,
        rates: RateModel { base_bps: 200, optimal_util_bps: 8000, optimal_bps: 1000, max_bps: 6000 },
        paused: false,
    }
}

impl World {
    /// The pool without any coin listed. liATOM is worth 1.00 ATOM, ATOM $1, USDC $1, BTC (8 decimals) $100,000.
    fn empty() -> World {
        let api = MockApi::default();
        let chain = Chain { value: M, supply: M, pause: None, broken: false, bank: BTreeMap::new() };
        let prices = [(ATOM, ONE), (USDC, ONE), (BTC, 1_000 * ONE)];
        let mut w = World {
            deps: OwnedDeps {
                storage: MockStorage::new(),
                api,
                querier: chain,
                custom_query_type: Default::default(),
            },
            env: mock_env(),
            admin: api.addr_make("admin"),
            keeper: api.addr_make("keeper"),
            amm: api.addr_make("amm"),
            keys: vec![key(1), key(2), key(3)],
            prices: prices.iter().map(|(d, p)| (d.to_string(), *p)).collect(),
            swap_bps: 10_000,
            swap_to: String::new(),
        };
        let msg = InstantiateMsg {
            admin: w.admin.to_string(),
            treasury: api.addr_make("treasury").to_string(),
            keeper: w.keeper.to_string(),
            amm: Some(w.amm.to_string()),
            hub: w.hub(),
            max_up_bps: 20,
            max_down_bps: 600,
            oracle: OracleConfig {
                signers: w.keys.iter().map(public).collect(),
                threshold: 2,
                max_age_secs: 60,
                liq_max_age_secs: 30,
                max_spread_bps: 100,
                jump_bps: 1500,
                jump_window_secs: 600,
            },
        };
        instantiate(w.deps.as_mut(), w.env.clone(), message_info(&w.admin, &[]), msg).unwrap();
        w
    }

    fn hub(&self) -> String {
        self.deps.api.addr_make("hub").to_string()
    }

    fn kind(&self, denom: &str) -> PriceKind {
        match denom {
            ATOM => PriceKind::Atom {},
            LIATOM => PriceKind::Liatom { hub: self.hub() },
            USDC => PriceKind::Stable { target: u(ONE), band_bps: 300 },
            _ => PriceKind::Oracle {},
        }
    }

    fn list(&mut self, a: Asset) -> Result<Response, ContractError> {
        let admin = self.admin.clone();
        self.run(&admin, &[], ExecuteMsg::AddAsset { asset: Box::new(a) })
    }

    /// All four coins listed, and a lender who has supplied plenty of the three that can be borrowed.
    fn new() -> World {
        let mut w = World::empty();
        for d in [ATOM, LIATOM, USDC, BTC] {
            let a = asset(d, w.kind(d));
            w.list(a).unwrap();
        }
        let prices = w.signed(&[ATOM, USDC, BTC]);
        w.admin(ExecuteMsg::Poke { prices }).unwrap();
        let lender = w.user("lender");
        w.supply(&lender, ATOM, 1_000 * M).unwrap();
        w.supply(&lender, USDC, 1_000 * M).unwrap();
        w.supply(&lender, BTC, 1_000_000).unwrap();
        w
    }

    fn user(&self, name: &str) -> Addr {
        self.deps.api.addr_make(name)
    }

    fn pool(&self) -> Addr {
        self.env.contract.address.clone()
    }

    fn balance(&self, who: &Addr, denom: &str) -> u128 {
        self.deps.querier.bank.get(&(who.to_string(), denom.to_string())).copied().unwrap_or(0)
    }

    fn mint(&mut self, who: &Addr, denom: &str, amount: u128) {
        *self.deps.querier.bank.entry((who.to_string(), denom.to_string())).or_default() += amount;
    }

    fn transfer(&mut self, from: &Addr, to: &Addr, c: &Coin) {
        let amount = c.amount.u128();
        let have = self.balance(from, &c.denom);
        assert!(have >= amount, "{from} lacks {amount}{}: has {have}", c.denom);
        self.deps.querier.bank.insert((from.to_string(), c.denom.clone()), have - amount);
        self.mint(to, &c.denom, amount);
    }

    fn snapshot(&self) -> Vec<(Vec<u8>, Vec<u8>)> {
        self.deps.storage.range(None, None, Order::Ascending).collect()
    }

    fn restore(&mut self, state: Vec<(Vec<u8>, Vec<u8>)>) {
        let keys: Vec<_> = self.snapshot().into_iter().map(|(k, _)| k).collect();
        for k in keys {
            self.deps.storage.remove(&k);
        }
        for (k, v) in state {
            self.deps.storage.set(&k, &v);
        }
    }

    /// Runs a message as a transaction: coins move and state stays only if everything succeeds. The funds are
    /// minted for the sender first, so tests only state what is attached.
    fn run(&mut self, who: &Addr, funds: &[Coin], msg: ExecuteMsg) -> Result<Response, ContractError> {
        let state = self.snapshot();
        let bank = self.deps.querier.bank.clone();
        let result = self.try_run(who, funds, msg);
        if result.is_err() {
            self.restore(state);
            self.deps.querier.bank = bank;
        }
        result
    }

    fn try_run(&mut self, who: &Addr, funds: &[Coin], msg: ExecuteMsg) -> Result<Response, ContractError> {
        let me = self.pool();
        for c in funds {
            self.mint(who, &c.denom, c.amount.u128());
            self.transfer(who, &me, c);
        }
        let response = execute(self.deps.as_mut(), self.env.clone(), message_info(who, funds), msg)?;
        for sub in response.messages.clone() {
            match sub.msg {
                CosmosMsg::Bank(BankMsg::Send { to_address, amount }) => {
                    let to = Addr::unchecked(to_address);
                    amount.iter().for_each(|c| self.transfer(&me, &to, c));
                }
                CosmosMsg::Wasm(WasmMsg::Execute { funds, .. }) => self.mock_swap(&funds)?,
                other => panic!("unexpected message {other:?}"),
            }
        }
        Ok(response)
    }

    fn mock_swap(&mut self, funds: &[Coin]) -> Result<(), ContractError> {
        let (me, amm) = (self.pool(), self.amm.clone());
        // nothing else may run in the pool in between
        let keeper = self.keeper.clone();
        let nested =
            execute(self.deps.as_mut(), self.env.clone(), message_info(&keeper, &[]), ExecuteMsg::Poke { prices: vec![] });
        assert_eq!(nested.unwrap_err(), ContractError::Busy {});
        let sold = funds[0].amount.u128();
        let to = self.swap_to.clone();
        let out = math::frac(
            &[sold.into(), self.unit(&funds[0].denom).into(), self.swap_bps.into()],
            &[self.unit(&to).into(), 10_000u128.into()],
            false,
        )?
        .u128();
        self.transfer(&me, &amm, &funds[0]);
        self.mint(&amm, &to, out);
        self.transfer(&amm, &me, &coin(out, to));
        #[allow(deprecated)]
        let result = SubMsgResult::Ok(SubMsgResponse { events: vec![], data: None, msg_responses: vec![] });
        let r = Reply { id: 1, payload: Binary::default(), gas_used: 0, result };
        let response = reply(self.deps.as_mut(), self.env.clone(), r)?;
        for sub in response.messages {
            let CosmosMsg::Bank(BankMsg::Send { to_address, amount }) = sub.msg else { panic!() };
            amount.iter().for_each(|c| self.transfer(&me, &Addr::unchecked(to_address.clone()), c));
        }
        Ok(())
    }

    /// Dollar value of a base unit, as the mock swap sees it.
    fn unit(&self, denom: &str) -> u128 {
        if denom == LIATOM {
            self.prices[ATOM] * self.deps.querier.value / self.deps.querier.supply
        } else {
            self.prices[denom]
        }
    }

    fn sign_text(&self, key: usize, denom: &str, price: u128, time: u64) -> SignedPrice {
        let text = crate::oracle::message(&self.env.block.chain_id, &self.pool(), denom, u(price), time);
        let signature: Signature = self.keys[key].sign_prehash(&Sha256::digest(text.as_bytes())).unwrap();
        SignedPrice { signer: key as u8, price: price.into(), time, signature: Binary::new(signature.to_bytes().to_vec()) }
    }

    /// Two signatures for the current price of each coin.
    fn signed(&self, denoms: &[&str]) -> Vec<AssetPrice> {
        let now = self.env.block.time.seconds();
        denoms
            .iter()
            .map(|d| AssetPrice {
                denom: d.to_string(),
                signatures: (0..2).map(|k| self.sign_text(k, d, self.prices[*d], now)).collect(),
            })
            .collect()
    }

    /// The prices an account holding `coins` needs.
    fn needed(&self, coins: &[String]) -> Vec<AssetPrice> {
        if coins.iter().all(|d| d == ATOM || d == LIATOM) {
            return vec![];
        }
        let mut denoms: Vec<&str> = coins.iter().map(|d| if d == LIATOM { ATOM } else { d.as_str() }).collect();
        denoms.sort();
        denoms.dedup();
        self.signed(&denoms)
    }

    fn view(&self, who: &Addr) -> AccountResponse {
        let prices = self.prices.iter().map(|(d, p)| QueryPrice { denom: d.clone(), price: u(*p) }).collect();
        let msg = QueryMsg::Account { address: who.to_string(), prices };
        from_json(query(self.deps.as_ref(), self.env.clone(), msg).unwrap()).unwrap()
    }

    fn assets(&self) -> Vec<AssetResponse> {
        from_json(query(self.deps.as_ref(), self.env.clone(), QueryMsg::Assets {}).unwrap()).unwrap()
    }

    fn market(&self, denom: &str) -> Market {
        self.assets().into_iter().find(|a| a.asset.denom == denom).unwrap().market
    }

    fn coins_of(&self, who: &Addr, more: &[&str], without: &[&str]) -> Vec<String> {
        let account = self.view(who).account;
        let mut coins: Vec<String> = account.collateral.iter().chain(&account.debts).map(|(d, _)| d.clone()).collect();
        coins.retain(|d| !without.contains(&d.as_str()));
        coins.extend(more.iter().map(|d| d.to_string()));
        coins
    }

    fn supply(&mut self, who: &Addr, denom: &str, amount: u128) -> Result<Response, ContractError> {
        self.run(who, &[coin(amount, denom)], ExecuteMsg::Supply { min_shares: u(0) })
    }

    fn withdraw(&mut self, who: &Addr, denom: &str, shares: u128) -> Result<Response, ContractError> {
        self.run(who, &[], ExecuteMsg::Withdraw { denom: denom.into(), shares: u(shares) })
    }

    fn lock(&mut self, who: &Addr, denom: &str, amount: u128) -> Result<Response, ContractError> {
        self.run(who, &[coin(amount, denom)], ExecuteMsg::AddCollateral {})
    }

    fn unlock(&mut self, who: &Addr, denom: &str, amount: u128) -> Result<Response, ContractError> {
        let full = self.view(who).account.locked(denom).u128() <= amount;
        let gone = [denom];
        let coins = self.coins_of(who, &[], if full { &gone } else { &[] });
        let prices = if self.view(who).debts.is_empty() { vec![] } else { self.needed(&coins) };
        self.run(who, &[], ExecuteMsg::RemoveCollateral { denom: denom.into(), amount: u(amount), prices })
    }

    fn switch(&mut self, who: &Addr, denom: &str, enabled: bool) -> Result<Response, ContractError> {
        let coins = self.coins_of(who, &[], &[denom]);
        let prices = if enabled || self.view(who).debts.is_empty() { vec![] } else { self.needed(&coins) };
        self.run(who, &[], ExecuteMsg::SetCollateral { denom: denom.into(), enabled, prices })
    }

    fn borrow(&mut self, who: &Addr, denom: &str, amount: u128) -> Result<Response, ContractError> {
        let held = self.view(who).account.scaled(denom).is_zero();
        let new = [denom];
        let coins = self.coins_of(who, if held { &new } else { &[] }, &[]);
        let prices = self.needed(&coins);
        self.run(who, &[], ExecuteMsg::Borrow { denom: denom.into(), amount: u(amount), prices })
    }

    fn repay(&mut self, who: &Addr, borrower: &Addr, denom: &str, amount: u128) -> Result<Response, ContractError> {
        self.run(who, &[coin(amount, denom)], ExecuteMsg::Repay { borrower: Some(borrower.to_string()) })
    }

    fn liquidate(
        &mut self,
        who: &Addr,
        borrower: &Addr,
        debt: &str,
        collateral: &str,
        amount: u128,
    ) -> Result<Response, ContractError> {
        let prices = self.needed(&self.coins_of(borrower, &[], &[]));
        let msg = ExecuteMsg::Liquidate {
            borrower: borrower.to_string(),
            collateral_denom: collateral.into(),
            min_collateral: u(0),
            prices,
        };
        self.run(who, &[coin(amount, debt)], msg)
    }

    fn via_swap(
        &mut self,
        who: &Addr,
        borrower: &Addr,
        debt: &str,
        collateral: &str,
        min_profit: u128,
    ) -> Result<Response, ContractError> {
        let prices = self.needed(&self.coins_of(borrower, &[], &[]));
        self.swap_to = debt.into();
        let msg = ExecuteMsg::LiquidateViaSwap {
            borrower: borrower.to_string(),
            debt_denom: debt.into(),
            collateral_denom: collateral.into(),
            max_repay: None,
            min_profit: u(min_profit),
            prices,
        };
        self.run(who, &[], msg)
    }

    fn admin(&mut self, msg: ExecuteMsg) -> Result<Response, ContractError> {
        let admin = self.admin.clone();
        self.run(&admin, &[], msg)
    }

    fn later(&mut self, secs: u64) {
        self.env.block.time = self.env.block.time.plus_seconds(secs);
    }

    /// 100 liATOM locked and 70 USDC borrowed: the whole of the limit.
    fn borrower(&mut self) -> Addr {
        let who = self.user("borrower");
        self.lock(&who, LIATOM, 100 * M).unwrap();
        self.borrow(&who, USDC, 70 * M).unwrap();
        who
    }
}

fn attr(r: &Response, key: &str) -> String {
    r.attributes.iter().find(|a| a.key == key).map(|a| a.value.clone()).unwrap_or_default()
}

fn blocked_for(r: Result<Response, ContractError>, what: &str) {
    match r {
        Err(ContractError::Blocked { reason }) => assert!(reason.contains(what), "{reason}"),
        other => panic!("expected a block for {what}: {other:?}"),
    }
}

fn bad_price(r: Result<Response, ContractError>, what: &str) {
    match r {
        Err(ContractError::BadPrice { reason }) => assert!(reason.contains(what), "{reason}"),
        other => panic!("expected a price error {what}: {other:?}"),
    }
}

// ---------------------------------------------------------------- listing

#[test]
fn only_the_admin_lists_coins_and_only_sound_ones() {
    let mut w = World::empty();
    let stranger = w.user("stranger");
    let atom = asset(ATOM, PriceKind::Atom {});
    let msg = ExecuteMsg::AddAsset { asset: Box::new(atom.clone()) };
    assert_eq!(w.run(&stranger, &[], msg).unwrap_err(), ContractError::Unauthorized {});

    let liatom = asset(LIATOM, w.kind(LIATOM));
    assert!(matches!(w.list(liatom.clone()), Err(ContractError::InvalidConfig { .. })), "ATOM comes first");
    assert!(w.list(asset(USDC, PriceKind::Atom {})).is_err(), "only the bond denom is ATOM");
    assert!(w.list(asset("nothing", PriceKind::Oracle {})).is_err(), "no supply");
    for bad in [
        Asset { max_ltv_bps: 7100, ..atom.clone() },
        Asset { open_threshold_bps: 9600, ..atom.clone() },
        Asset { bonus_bps: 1001, ..atom.clone() },
        Asset { reserve_factor_bps: 2501, ..atom.clone() },
        Asset { min_debt: u(0), ..atom.clone() },
    ] {
        assert!(matches!(w.list(bad), Err(ContractError::InvalidConfig { .. })));
    }
    w.list(atom.clone()).unwrap();
    assert_eq!(w.list(atom).unwrap_err(), ContractError::AlreadyListed { denom: ATOM.into() });
    w.list(liatom).unwrap();

    let stable = asset(USDC, w.kind(USDC));
    w.list(stable.clone()).unwrap();
    let repriced = Asset { price: PriceKind::Oracle {}, ..stable.clone() };
    assert!(w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(repriced) }).is_err(), "the pricing is fixed");
    let wider = Asset { price: PriceKind::Stable { target: u(ONE), band_bps: 500 }, ..stable };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(wider) }).unwrap();
}

// ---------------------------------------------------------------- supply and collateral

#[test]
fn the_switch_moves_coins_between_earning_and_backing() {
    let mut w = World::new();
    let a = w.user("a");
    w.supply(&a, ATOM, 100 * M).unwrap();
    let before = w.market(ATOM);
    w.switch(&a, ATOM, true).unwrap();
    let after = w.market(ATOM);
    assert_eq!(w.view(&a).account.locked(ATOM), u(100 * M));
    assert!(w.view(&a).supplied.is_empty());
    assert_eq!((before.cash - after.cash, after.collateral), (u(100 * M), u(100 * M)));

    w.switch(&a, ATOM, false).unwrap();
    assert_eq!(w.view(&a).supplied[0].amount, u(100 * M));
    assert_eq!(w.market(ATOM).collateral, u(0));
    assert_eq!(w.balance(&a, ATOM), 0);

    // liATOM cannot be lent: it can only be locked, and switching it off sends it back
    assert_eq!(w.supply(&a, LIATOM, M).unwrap_err(), ContractError::NotBorrowable { denom: LIATOM.into() });
    w.lock(&a, LIATOM, 10 * M).unwrap();
    w.switch(&a, LIATOM, false).unwrap();
    assert_eq!(w.balance(&a, LIATOM), 10 * M);
    assert_eq!(w.view(&a).account.coins(), 0);
}

#[test]
fn locked_collateral_is_never_lent_out() {
    let mut w = World::new();
    let (a, b) = (w.user("a"), w.user("b"));
    w.lock(&a, ATOM, 500 * M).unwrap();
    w.lock(&b, USDC, 2_000 * M).unwrap();
    // only the suppliers' 1000 ATOM can be borrowed, not the 500 locked
    assert_eq!(w.borrow(&b, ATOM, 1_001 * M).unwrap_err(), ContractError::NotEnoughCash { cash: u(1_000 * M) });
    w.borrow(&b, ATOM, 1_000 * M).unwrap();
    w.unlock(&a, ATOM, 500 * M).unwrap();
    assert_eq!(w.balance(&a, ATOM), 500 * M);
}

#[test]
fn one_coin_cannot_be_both_sides() {
    let mut w = World::new();
    let a = w.borrower();
    assert_eq!(w.lock(&a, USDC, M).unwrap_err(), ContractError::SameCoin {});
    assert_eq!(w.borrow(&a, LIATOM, M).unwrap_err(), ContractError::NotBorrowable { denom: LIATOM.into() });
    w.lock(&a, ATOM, 10 * M).unwrap();
    assert_eq!(w.borrow(&a, ATOM, M).unwrap_err(), ContractError::SameCoin {});
}

// ---------------------------------------------------------------- the limit and the prices

#[test]
fn an_account_of_atom_and_liatom_needs_no_price() {
    let mut w = World::new();
    w.deps.querier.value = 101 * M;
    w.deps.querier.supply = 100 * M;
    w.admin(ExecuteMsg::AcceptRate { denom: LIATOM.into() }).unwrap();
    let a = w.user("a");
    w.lock(&a, LIATOM, 100 * M).unwrap();
    let msg = ExecuteMsg::Borrow { denom: ATOM.into(), amount: u(M), prices: w.signed(&[ATOM]) };
    bad_price(w.run(&a, &[], msg), "not needed");
    // 101 ATOM of value, 70% of it
    assert_eq!(w.borrow(&a, ATOM, 70_700_001).unwrap_err(), ContractError::LtvTooHigh {});
    w.borrow(&a, ATOM, 70_700_000).unwrap();
    assert_eq!(w.view(&a).borrow_limit, Some(u(70_700_000)));
}

#[test]
fn several_coins_add_up_to_one_limit() {
    let mut w = World::new();
    w.deps.querier.value = 101 * M;
    w.deps.querier.supply = 100 * M;
    w.admin(ExecuteMsg::AcceptRate { denom: LIATOM.into() }).unwrap();
    w.prices.insert(ATOM.into(), ONE * 102 / 100);
    let a = w.user("a");
    w.lock(&a, LIATOM, 100 * M).unwrap();
    w.lock(&a, ATOM, 50 * M).unwrap();
    w.lock(&a, USDC, 40 * M).unwrap();
    // 103.02 × 70% + 51 × 70% + 40 × 80% = 139.814 dollars, borrowed in BTC at 1000 millionths a unit
    assert_eq!(w.borrow(&a, BTC, 139_815).unwrap_err(), ContractError::LtvTooHigh {});
    w.borrow(&a, BTC, 139_814).unwrap();
    let v = w.view(&a);
    assert_eq!((v.borrow_limit, v.debt_value), (Some(u(139_814_000)), Some(u(139_814_000))));
    // nothing can be taken back now, until the debt goes down
    assert_eq!(w.unlock(&a, USDC, M).unwrap_err(), ContractError::LtvTooHigh {});
    w.repay(&a, &a, BTC, 100_000).unwrap();
    w.unlock(&a, USDC, 40 * M).unwrap();
    assert_eq!(w.balance(&a, USDC), 40 * M);
}

#[test]
fn a_signature_is_good_for_one_coin_only() {
    let mut w = World::new();
    let a = w.user("a");
    w.lock(&a, LIATOM, 100 * M).unwrap();
    let mut prices = w.signed(&[ATOM, USDC]);
    // the USDC signatures offered as the price of ATOM
    prices[0].signatures = prices[1].signatures.clone();
    let msg = ExecuteMsg::Borrow { denom: USDC.into(), amount: u(M), prices };
    bad_price(w.run(&a, &[], msg), "bad signature");
    let msg = ExecuteMsg::Borrow { denom: USDC.into(), amount: u(M), prices: w.signed(&[ATOM]) };
    bad_price(w.run(&a, &[], msg), "missing");
}

#[test]
fn a_stable_coin_off_its_peg_stops_new_risk_but_not_liquidation() {
    let mut w = World::new();
    let a = w.borrower();
    w.prices.insert(USDC.into(), ONE * 105 / 100);
    w.later(1);
    blocked_for(w.borrow(&a, USDC, M), "off its peg");
    // the debt is worth 73.5 dollars now against a limit of 75: still healthy
    let k = w.keeper.clone();
    assert_eq!(w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap_err(), ContractError::Healthy {});
    w.prices.insert(ATOM.into(), ONE * 97 / 100);
    w.later(1);
    w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap();
}

#[test]
fn a_price_that_jumps_stops_borrowing_until_the_anchor_has_walked() {
    let mut w = World::new();
    let a = w.borrower();
    w.prices.insert(ATOM.into(), ONE * 14 / 10);
    w.later(1);
    blocked_for(w.borrow(&a, USDC, M), "moved too fast");
    for _ in 0..2 {
        w.later(600);
        let prices = w.signed(&[ATOM]);
        w.admin(ExecuteMsg::Poke { prices }).unwrap();
    }
    w.borrow(&a, USDC, M).unwrap();
}

#[test]
fn the_hub_rate_guard_applies() {
    let mut w = World::new();
    let a = w.borrower();
    w.deps.querier.value = M * 9 / 10;
    blocked_for(w.borrow(&a, USDC, M), "fell too far");
    let k = w.keeper.clone();
    blocked_for(w.liquidate(&k, &a, USDC, LIATOM, 70 * M), "fell too far");
    w.admin(ExecuteMsg::AcceptRate { denom: LIATOM.into() }).unwrap();
    w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap();
}

// ---------------------------------------------------------------- liquidation

#[test]
fn the_keeper_goes_first_and_takes_the_collateral_it_names() {
    let mut w = World::new();
    let a = w.borrower();
    let stranger = w.user("stranger");
    let k = w.keeper.clone();
    assert_eq!(w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap_err(), ContractError::Healthy {});
    w.prices.insert(ATOM.into(), ONE * 9 / 10);
    assert_eq!(w.liquidate(&stranger, &a, USDC, LIATOM, 70 * M).unwrap_err(), ContractError::Healthy {});
    let r = w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap();
    // half of the debt; 35 × 1.05 / 0.9
    assert_eq!((attr(&r, "repaid"), attr(&r, "seized")), ((35 * M).to_string(), "40833333".to_string()));
    assert_eq!(w.balance(&k, LIATOM), 40_833_333);
    assert_eq!(w.balance(&k, USDC), 35 * M);
    assert_eq!(w.view(&a).debts[0].amount, u(35 * M));
}

#[test]
fn only_the_keeper_books_a_loss() {
    let mut w = World::new();
    let a = w.borrower();
    let stranger = w.user("stranger");
    let k = w.keeper.clone();
    w.prices.insert(ATOM.into(), ONE * 7 / 10);
    assert_eq!(w.liquidate(&stranger, &a, USDC, LIATOM, 70 * M).unwrap_err(), ContractError::KeeperOnly {});
    let r = w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap();
    assert_eq!((attr(&r, "repaid"), attr(&r, "seized")), ("69306931".to_string(), (100 * M).to_string()));
    assert_eq!(attr(&r, "bad_debt"), format!("693069{USDC}"));
    assert_eq!(w.view(&a).account.coins(), 0);
    assert_eq!(w.market(USDC).bad_debt, u(693_069));
    assert_eq!(w.market(USDC).scaled_debt, u(0));
}

#[test]
fn several_debts_are_written_off_together_once_only_crumbs_are_left() {
    let mut w = World::new();
    let a = w.user("a");
    let k = w.keeper.clone();
    w.lock(&a, LIATOM, 100 * M).unwrap();
    w.borrow(&a, USDC, 30 * M).unwrap();
    w.borrow(&a, BTC, 30_000).unwrap();
    w.prices.insert(ATOM.into(), ONE / 10);
    // 10 dollars of collateral against 60 of debt: all of it goes for USDC, the BTC debt is written off with the rest
    let r = w.liquidate(&k, &a, USDC, LIATOM, 30 * M).unwrap();
    let lost = attr(&r, "bad_debt");
    assert!(lost.contains(USDC) && lost.contains(BTC), "{lost}");
    assert_eq!(w.view(&a).account.coins(), 0);
    assert_eq!(w.market(BTC).bad_debt, u(30_000));
}

#[test]
fn a_dust_collateral_of_another_coin_does_not_save_a_loss_from_being_booked() {
    let mut w = World::new();
    let a = w.borrower();
    let k = w.keeper.clone();
    w.lock(&a, ATOM, 1_000).unwrap();
    w.prices.insert(ATOM.into(), ONE / 2);
    w.later(1);
    let r = w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap();
    assert!(!attr(&r, "bad_debt").is_empty());
    assert_eq!(w.view(&a).debts.len(), 0);
    // the crumb stays with the borrower
    w.unlock(&a, ATOM, 1_000).unwrap();
}

#[test]
fn a_silent_coin_does_not_shield_an_account() {
    let mut w = World::new();
    let a = w.borrower();
    let k = w.keeper.clone();
    let stranger = w.user("stranger");
    // 20 dollars of BTC on top, then the oracle stops signing BTC
    w.lock(&a, BTC, 20_000).unwrap();
    w.later(SILENT_PRICE_SECS);
    w.prices.insert(ATOM.into(), ONE * 6 / 10);
    let prices = w.signed(&[ATOM, USDC]);
    let call = |w: &mut World, who: &Addr, collateral: &str| {
        let msg = ExecuteMsg::Liquidate {
            borrower: a.to_string(),
            collateral_denom: collateral.into(),
            min_collateral: u(0),
            prices: prices.clone(),
        };
        w.run(who, &[coin(70 * M, USDC)], msg)
    };
    bad_price(call(&mut w, &stranger, LIATOM), "missing");
    // the coin that is seized always needs a price
    bad_price(call(&mut w, &k, BTC), "missing");
    call(&mut w, &k, LIATOM).unwrap();
}

#[test]
fn a_silent_coin_counts_for_the_borrower_with_a_margin() {
    let mut w = World::new();
    let a = w.borrower();
    let k = w.keeper.clone();
    w.lock(&a, BTC, 100_000).unwrap();
    w.later(SILENT_PRICE_SECS);
    w.prices.insert(ATOM.into(), ONE * 6 / 10);
    let msg = |w: &World| ExecuteMsg::Liquidate {
        borrower: a.to_string(),
        collateral_denom: LIATOM.into(),
        min_collateral: u(0),
        prices: w.signed(&[ATOM, USDC]),
    };
    // 60 × 75% + 100 × 1.2 × 65% is far above the debt of 70
    let m = msg(&w);
    assert_eq!(w.run(&k, &[coin(70 * M, USDC)], m).unwrap_err(), ContractError::Healthy {});
    // and a price used less than an hour ago is not silence
    let prices = w.signed(&[BTC]);
    w.admin(ExecuteMsg::Poke { prices }).unwrap();
    let m = msg(&w);
    bad_price(w.run(&k, &[coin(70 * M, USDC)], m), "missing");
}

#[test]
fn a_retired_coin_stops_keeping_the_debt_and_is_not_taken_for_worthless() {
    let mut w = World::new();
    let a = w.user("a");
    let k = w.keeper.clone();
    let stranger = w.user("stranger");
    w.lock(&a, LIATOM, 100 * M).unwrap();
    w.lock(&a, BTC, 100_000).unwrap();
    w.borrow(&a, USDC, 110 * M).unwrap();
    // nobody signs BTC any more; the admin takes its thresholds to zero
    let retired = Asset {
        max_ltv_bps: 0,
        liq_threshold_bps: 0,
        open_threshold_bps: 0,
        collateral_enabled: false,
        ..asset(BTC, w.kind(BTC))
    };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(retired) }).unwrap();
    // at once it backs no new loan, and for a week it still keeps this one
    assert_eq!(w.view(&a).borrow_limit, Some(u(70 * M)));
    w.later(SILENT_PRICE_SECS);
    w.prices.insert(ATOM.into(), ONE / 2);
    let healthy = liq_with(&mut w, &k, &a, LIATOM, 110 * M, &[ATOM, USDC]);
    assert_eq!(healthy.unwrap_err(), ContractError::Healthy {});
    w.later(CHANGE_DELAY_SECS);
    bad_price(liq_with(&mut w, &stranger, &a, LIATOM, 110 * M, &[ATOM, USDC]), "missing");
    let r = liq_with(&mut w, &k, &a, LIATOM, 110 * M, &[ATOM, USDC]).unwrap();
    // the liATOM is sold; nobody has said what the BTC is worth, so nothing is written off and it stays
    assert!(attr(&r, "bad_debt").is_empty());
    let after = w.view(&a);
    assert!(!after.debts.is_empty());
    assert_eq!(after.account.locked(BTC), u(100_000));
    assert!(w.unlock(&a, BTC, 100_000).is_err());
    // the signers say it is worth next to nothing: the keeper takes it and the loss is booked
    w.prices.insert(BTC.into(), 1);
    let r = liq_with(&mut w, &k, &a, BTC, M, &[ATOM, USDC, BTC]).unwrap();
    assert!(!attr(&r, "bad_debt").is_empty());
    let after = w.view(&a);
    assert!(after.debts.is_empty());
    assert!(after.account.collateral.is_empty());
}

#[test]
fn a_coin_nobody_has_priced_backs_nothing() {
    let mut w = World::empty();
    let atom = asset(ATOM, PriceKind::Atom {});
    w.list(atom).unwrap();
    let btc = asset(BTC, w.kind(BTC));
    w.list(btc).unwrap();
    let a = w.user("a");
    blocked_for(w.lock(&a, BTC, 1_000), "no price yet");
    w.lock(&a, ATOM, M).unwrap();
    let prices = w.signed(&[BTC]);
    w.admin(ExecuteMsg::Poke { prices }).unwrap();
    w.lock(&a, BTC, 1_000).unwrap();
}

// ---------------------------------------------------------------- found by the reviews of 12.12

/// `keeper` or a stranger repays `amount` USDC of `a` for `collateral`, with prices signed for `denoms`.
fn liq_with(w: &mut World, who: &Addr, a: &Addr, collateral: &str, amount: u128, denoms: &[&str]) -> Result<Response, ContractError> {
    let msg = ExecuteMsg::Liquidate {
        borrower: a.to_string(),
        collateral_denom: collateral.into(),
        min_collateral: u(0),
        prices: w.signed(denoms),
    };
    w.run(who, &[coin(amount, USDC)], msg)
}

#[test]
fn a_silent_coin_never_raises_the_bonus() {
    let mut w = World::new();
    let a = w.borrower();
    let k = w.keeper.clone();
    // $12 of BTC: at ATOM $0.60 the account covers 72/70 of its debt, less than the full bonus
    w.lock(&a, BTC, 12_000).unwrap();
    w.later(SILENT_PRICE_SECS);
    w.prices.insert(ATOM.into(), ONE * 6 / 10);
    let r = liq_with(&mut w, &k, &a, LIATOM, 6 * M, &[ATOM, USDC]).unwrap();
    // the smallest bonus, 1%: 6 x 1.01 / 0.6
    assert_eq!(attr(&r, "seized"), "10100000");
}

#[test]
fn a_silent_price_is_one_price_for_both_sides() {
    let mut w = World::new();
    let a = w.user("loop");
    let k = w.keeper.clone();
    let prices = w.signed(&[BTC]);
    w.admin(ExecuteMsg::Poke { prices }).unwrap();
    w.lock(&a, LIATOM, 1_000 * M).unwrap();
    w.lock(&a, USDC, 200 * M).unwrap();
    w.borrow(&a, ATOM, 700 * M).unwrap();
    w.borrow(&a, BTC, 150_000).unwrap();
    w.later(SILENT_PRICE_SECS);
    // BTC doubles: the debt is 1000 against a limit of 920. ATOM is not signed; the account is short of ATOM on
    // balance by less than it holds of liATOM (750 weighted against 700), so the silent price goes up for both
    w.prices.insert(BTC.into(), 2_000 * ONE);
    let msg = ExecuteMsg::Liquidate {
        borrower: a.to_string(),
        collateral_denom: USDC.into(),
        min_collateral: u(0),
        prices: w.signed(&[USDC, BTC]),
    };
    // liATOM 900 + USDC 170 against 840 + 300: liquidatable, although each side margined on its own would hide it
    w.run(&k, &[coin(10_000, BTC)], msg).unwrap();
}

#[test]
fn dust_does_not_shield_an_account_when_the_hub_fails() {
    for broken in [true, false] {
        let mut w = World::new();
        let a = w.user("a");
        let k = w.keeper.clone();
        w.lock(&a, BTC, 200_000).unwrap();
        w.borrow(&a, USDC, 100 * M).unwrap();
        if broken {
            w.deps.querier.broken = true;
        } else {
            w.deps.querier.value = M * 9 / 10;
        }
        w.lock(&a, LIATOM, 1).unwrap();
        w.prices.insert(BTC.into(), 500 * ONE);
        liq_with(&mut w, &k, &a, BTC, 50 * M, &[ATOM, USDC, BTC]).unwrap();
        // the liATOM itself is not sold while its rate is in doubt
        let r = liq_with(&mut w, &k, &a, LIATOM, M, &[ATOM, USDC, BTC]);
        assert!(r.is_err(), "{r:?}");
        // and nothing new is borrowed
        assert!(w.borrow(&a, USDC, M).is_err());
    }
}

#[test]
fn a_hub_that_fails_does_not_stop_the_poke() {
    let mut w = World::new();
    w.deps.querier.broken = true;
    w.later(10);
    w.prices.insert(BTC.into(), 1_100 * ONE);
    let prices = w.signed(&[BTC]);
    w.admin(ExecuteMsg::Poke { prices }).unwrap();
    let btc = w.assets().into_iter().find(|x| x.asset.denom == BTC).unwrap();
    assert_eq!(btc.price_mark.unwrap().price, u(1_100 * ONE));
}

#[test]
fn a_liquidation_cannot_be_voided_from_in_front() {
    let mut w = World::new();
    let a = w.borrower();
    let k = w.keeper.clone();
    w.prices.insert(ATOM.into(), ONE * 6 / 10);
    let prepared = ExecuteMsg::Liquidate {
        borrower: a.to_string(),
        collateral_denom: LIATOM.into(),
        min_collateral: u(0),
        prices: w.signed(&[ATOM, USDC, BTC]),
    };
    // newer prices are shown first, and the account is given a coin it did not have
    w.later(5);
    let prices = w.signed(&[ATOM, USDC]);
    w.admin(ExecuteMsg::Poke { prices }).unwrap();
    w.lock(&a, BTC, 1).unwrap();
    let marks = |w: &World| w.assets().into_iter().map(|x| x.price_mark.map(|m| m.signed_at)).collect::<Vec<_>>();
    let before = marks(&w);
    // the older signatures still count, and the marks do not go back; the spare BTC price covers the new dust
    w.run(&k, &[coin(10 * M, USDC)], prepared.clone()).unwrap();
    assert_eq!(before, marks(&w));
    w.later(30);
    bad_price(w.run(&k, &[coin(10 * M, USDC)], prepared), "");
}

#[test]
fn only_the_hub_of_the_pool_prices_a_coin() {
    let mut w = World::empty();
    let atom = asset(ATOM, PriceKind::Atom {});
    w.list(atom).unwrap();
    let other = PriceKind::Liatom { hub: w.user("fake_hub").to_string() };
    let r = w.list(asset(LIATOM, other));
    assert!(matches!(r, Err(ContractError::InvalidConfig { .. })));
    let lendable = Asset { borrow_enabled: true, ..asset(LIATOM, w.kind(LIATOM)) };
    assert!(matches!(w.list(lendable), Err(ContractError::InvalidConfig { .. })));
    w.list(asset(LIATOM, w.kind(LIATOM))).unwrap();
}

#[test]
fn a_full_cap_does_not_stop_a_top_up_and_what_is_over_it_backs_no_loan() {
    let mut w = World::new();
    let a = w.user("a");
    let other = w.user("other");
    let k = w.keeper.clone();
    w.lock(&a, LIATOM, 100 * M).unwrap();
    w.borrow(&a, USDC, 60 * M).unwrap();
    let capped = Asset { supply_cap: u(200 * M), ..asset(LIATOM, w.kind(LIATOM)) };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(capped) }).unwrap();
    w.lock(&other, LIATOM, 100 * M).unwrap();
    assert!(matches!(w.lock(&other, LIATOM, M), Err(ContractError::CapExceeded { .. })));
    w.lock(&a, LIATOM, 20 * M).unwrap();
    assert_eq!(w.view(&a).account.above_cap(LIATOM), u(20 * M));
    // the limit is that of the 100 liATOM within the cap, for this account alone
    assert_eq!(w.view(&a).borrow_limit, Some(u(70 * M)));
    assert_eq!(w.borrow(&a, USDC, 11 * M).unwrap_err(), ContractError::LtvTooHigh {});
    w.borrow(&a, USDC, 10 * M).unwrap();
    w.borrow(&other, USDC, 70 * M).unwrap();
    // yet all 120 count against liquidation: 70 of debt, 90 of threshold
    assert_eq!(liq_with(&mut w, &k, &a, LIATOM, M, &[ATOM, USDC]).unwrap_err(), ContractError::Healthy {});
    // what is taken out comes off the part over the cap first
    w.repay(&a, &a, USDC, 30 * M).unwrap();
    w.unlock(&a, LIATOM, 15 * M).unwrap();
    assert_eq!(w.view(&a).account.above_cap(LIATOM), u(5 * M));
    w.unlock(&a, LIATOM, 5 * M).unwrap();
    assert!(w.view(&a).account.over_cap.is_empty());
}

#[test]
fn topping_up_over_the_cap_can_be_switched_off_and_on() {
    let mut w = World::new();
    let a = w.user("a");
    w.lock(&a, LIATOM, 100 * M).unwrap();
    w.borrow(&a, USDC, 60 * M).unwrap();
    let set = |w: &mut World, top_up_over_cap: bool| {
        let new = Asset { supply_cap: u(100 * M), top_up_over_cap, ..asset(LIATOM, w.kind(LIATOM)) };
        w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(new) }).unwrap();
    };
    set(&mut w, false);
    assert!(matches!(w.lock(&a, LIATOM, M), Err(ContractError::CapExceeded { .. })));
    set(&mut w, true);
    w.lock(&a, LIATOM, M).unwrap();
    // switching it off leaves what is already there as it is
    set(&mut w, false);
    assert!(matches!(w.lock(&a, LIATOM, M), Err(ContractError::CapExceeded { .. })));
    assert_eq!(w.view(&a).account.above_cap(LIATOM), u(M));
}

#[test]
fn the_switch_does_not_launder_what_is_over_the_cap() {
    let mut w = World::new();
    let a = w.user("a");
    w.lock(&a, ATOM, 100 * M).unwrap();
    w.lock(&a, USDC, 10 * M).unwrap();
    w.borrow(&a, BTC, 60_000).unwrap();
    // the lender's 1000 USDC and these 10 fill the cap
    let capped = Asset { supply_cap: u(1_010 * M), ..asset(USDC, w.kind(USDC)) };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(capped) }).unwrap();
    w.lock(&a, USDC, 700 * M).unwrap();
    let limit = w.view(&a).borrow_limit;
    for enabled in [false, true] {
        // off: the prices of what stays; on: none are read
        let prices = if enabled { vec![] } else { w.signed(&[ATOM, BTC]) };
        w.run(&a, &[], ExecuteMsg::SetCollateral { denom: USDC.into(), enabled, prices }).unwrap();
    }
    assert_eq!(w.view(&a).borrow_limit, limit);
    // what was over the cap went to the wallet, the rest round the pool and back
    assert_eq!(w.balance(&a, USDC), 700 * M);
    assert_eq!(w.view(&a).account.locked(USDC), u(10 * M));
    // and the ATOM cannot be taken out to leave the loan on what is over the cap
    assert_eq!(w.unlock(&a, ATOM, 100 * M).unwrap_err(), ContractError::LtvTooHigh {});
}

#[test]
fn what_one_account_has_over_the_cap_is_not_charged_to_another() {
    let mut w = World::new();
    let (a, b) = (w.user("a"), w.user("b"));
    w.lock(&a, ATOM, 100 * M).unwrap();
    w.lock(&a, USDC, 10 * M).unwrap();
    w.borrow(&a, BTC, 10_000).unwrap();
    let capped = Asset { supply_cap: u(1_110 * M), ..asset(USDC, w.kind(USDC)) };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(capped) }).unwrap();
    w.supply(&b, USDC, 100 * M).unwrap();
    w.lock(&a, USDC, 500 * M).unwrap();
    // b's supply was within the cap and stays so when it becomes collateral
    w.switch(&b, USDC, true).unwrap();
    assert!(w.view(&b).account.over_cap.is_empty());
    assert_eq!(w.view(&b).borrow_limit, Some(u(80 * M)));
}

#[test]
fn a_stranger_is_paid_and_stopped_by_certain_values() {
    for (btc, fair) in [(200_000u128, true), (20_000, false)] {
        let mut w = World::new();
        let a = w.user("a");
        let stranger = w.user("stranger");
        w.lock(&a, BTC, btc).unwrap();
        w.lock(&a, LIATOM, 1_000 * M).unwrap();
        w.borrow(&a, USDC, 100 * M).unwrap();
        w.deps.querier.value = M * 9 / 10;
        // ATOM nearly worthless: the liATOM counts, at its old rate, for 20 dollars
        w.prices.insert(ATOM.into(), ONE * 2 / 100);
        w.prices.insert(BTC.into(), 540 * ONE);
        let r = liq_with(&mut w, &stranger, &a, BTC, 10 * M, &[ATOM, USDC, BTC]);
        if fair {
            // 108 dollars of BTC cover the 100 of debt whatever the liATOM is worth, and pay the full bonus
            assert_eq!(attr(&r.unwrap(), "seized"), "19444");
        } else {
            assert_eq!(r.unwrap_err(), ContractError::KeeperOnly {});
        }
    }
}

#[test]
fn the_shares_a_supplier_withdraws_by_can_be_read() {
    let mut w = World::new();
    let a = w.user("a");
    w.supply(&a, USDC, 100 * M).unwrap();
    w.later(DAY);
    let shares = w.view(&a).supplied[0].shares.u128();
    w.withdraw(&a, USDC, shares).unwrap();
    assert!(w.view(&a).supplied.is_empty());
}

#[test]
fn through_the_swap_no_money_is_needed() {
    let mut w = World::new();
    let a = w.borrower();
    let bot = w.user("bot");
    let k = w.keeper.clone();
    w.prices.insert(ATOM.into(), ONE * 85 / 100);
    w.later(1);
    assert_eq!(w.via_swap(&k, &a, USDC, LIATOM, 0).unwrap_err(), ContractError::NoSwapRoute {});
    let route = ExecuteMsg::SetRoute { collateral_denom: LIATOM.into(), debt_denom: USDC.into(), route: vec![1, 2] };
    w.admin(route).unwrap();
    assert!(w.via_swap(&bot, &a, USDC, LIATOM, 10 * M).unwrap_err().to_string().contains("below"));
    w.swap_bps = 9_000;
    assert!(matches!(w.via_swap(&bot, &a, USDC, LIATOM, 0), Err(ContractError::Slippage { .. })));
    w.swap_bps = 10_000;
    let cash = w.market(USDC).cash;
    w.via_swap(&bot, &a, USDC, LIATOM, M).unwrap();
    assert_eq!(w.market(USDC).cash, cash + u(35 * M));
    // 5% of the 35 repaid, less rounding
    assert!(w.balance(&bot, USDC) >= 1_749_999);
}

// ---------------------------------------------------------------- admin

#[test]
fn a_full_pause_stops_liquidations_and_leaves_time_to_repay() {
    let mut w = World::new();
    let a = w.borrower();
    let k = w.keeper.clone();
    w.prices.insert(ATOM.into(), ONE * 85 / 100);
    w.admin(ExecuteMsg::Pause { mode: PauseMode::Full }).unwrap();
    assert_eq!(w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap_err(), ContractError::Paused {});
    assert_eq!(w.unlock(&a, LIATOM, M).unwrap_err(), ContractError::Paused {});
    w.lock(&a, ATOM, M).unwrap();
    w.repay(&a, &a, USDC, M).unwrap();
    w.admin(ExecuteMsg::Unpause {}).unwrap();
    assert!(matches!(w.liquidate(&k, &a, USDC, LIATOM, 70 * M), Err(ContractError::LiquidationGrace { .. })));
    w.later(LIQUIDATION_GRACE_SECS);
    w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap();
}

#[test]
fn a_paused_coin_adds_nothing_to_the_limit_but_is_not_liquidated_for_it() {
    let mut w = World::new();
    let a = w.borrower();
    let k = w.keeper.clone();
    let paused = Asset { paused: true, ..asset(LIATOM, w.kind(LIATOM)) };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(paused) }).unwrap();
    assert_eq!(w.borrow(&a, USDC, M).unwrap_err(), ContractError::LtvTooHigh {});
    assert_eq!(w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap_err(), ContractError::Healthy {});
    let off = Asset { collateral_enabled: false, ..asset(LIATOM, w.kind(LIATOM)) };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(off) }).unwrap();
    assert_eq!(w.borrow(&a, USDC, M).unwrap_err(), ContractError::LtvTooHigh {});
    assert_eq!(w.lock(&a, LIATOM, M).unwrap_err(), ContractError::NotCollateral { denom: LIATOM.into() });
}

#[test]
fn a_lower_threshold_waits_a_week() {
    let mut w = World::new();
    let a = w.borrower();
    let k = w.keeper.clone();
    let lower =
        Asset { max_ltv_bps: 5000, liq_threshold_bps: 6000, open_threshold_bps: 6500, ..asset(LIATOM, w.kind(LIATOM)) };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(lower) }).unwrap();
    assert_eq!(w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap_err(), ContractError::Healthy {});
    w.later(CHANGE_DELAY_SECS);
    w.liquidate(&k, &a, USDC, LIATOM, 70 * M).unwrap();
}

#[test]
fn a_raised_bonus_cannot_meet_a_threshold_that_is_still_high() {
    let mut w = World::new();
    let high = Asset { max_ltv_bps: 8000, liq_threshold_bps: 9000, open_threshold_bps: 9500, ..asset(LIATOM, w.kind(LIATOM)) };
    w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(high) }).unwrap();
    // sound once the lower thresholds are in force, not during the week before
    let new = Asset { bonus_bps: 1000, ..asset(LIATOM, w.kind(LIATOM)) };
    let r = w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(new) });
    assert!(matches!(r, Err(ContractError::InvalidConfig { .. })));
}

#[test]
fn new_signers_wait_a_week() {
    let mut w = World::new();
    let a = w.user("a");
    w.lock(&a, LIATOM, 100 * M).unwrap();
    let signers: Vec<Binary> = [key(4), key(5)].iter().map(public).collect();
    w.admin(ExecuteMsg::SetSigners { signers, threshold: 2 }).unwrap();
    w.borrow(&a, USDC, M).unwrap();
    w.later(CHANGE_DELAY_SECS);
    bad_price(w.borrow(&a, USDC, M), "bad signature");
}

#[test]
fn migrate_takes_the_same_version_only_of_this_contract() {
    let mut w = World::new();
    migrate(w.deps.as_mut(), w.env.clone(), MigrateMsg {}).unwrap();
    CONTRACT_INFO.save(&mut w.deps.storage, &("redlion-lend".to_string(), "0.1.0".to_string())).unwrap();
    assert_eq!(migrate(w.deps.as_mut(), w.env.clone(), MigrateMsg {}).unwrap_err(), ContractError::WrongMigration {});
    CONTRACT_INFO.save(&mut w.deps.storage, &(CONTRACT_NAME.to_string(), "0.2.0".to_string())).unwrap();
    assert_eq!(migrate(w.deps.as_mut(), w.env.clone(), MigrateMsg {}).unwrap_err(), ContractError::WrongMigration {});
}

// ---------------------------------------------------------------- random histories

#[derive(Debug, Clone)]
enum Op {
    Supply(usize, usize, u16),
    Withdraw(usize, usize, u16),
    Lock(usize, usize, u16),
    Unlock(usize, usize, u16),
    Switch(usize, usize, bool),
    Borrow(usize, usize, u16),
    Repay(usize, usize, u16),
    Liquidate(bool, usize, usize, usize, u16),
    ViaSwap(bool, usize, usize, usize),
    Price(usize, u16),
    Rate(u16),
    Wait(u32),
    Poke,
    Reserves(usize),
    /// The keeper's liquidation an hour later, signing only the coins that change hands.
    Silent(usize, usize, usize, u16),
    /// The admin turns the top-up over the cap of a coin on or off.
    TopUp(usize, bool),
    /// The admin retires a coin, or takes it back.
    Retire(usize, bool),
    Hub(bool),
}

fn op() -> impl Strategy<Value = Op> {
    let who = 0..3usize;
    let c = 0..4usize;
    let part = 1..=10_000u16;
    prop_oneof![
        2 => (who.clone(), c.clone(), part.clone()).prop_map(|(a, b, x)| Op::Supply(a, b, x)),
        1 => (who.clone(), c.clone(), part.clone()).prop_map(|(a, b, x)| Op::Withdraw(a, b, x)),
        4 => (who.clone(), c.clone(), part.clone()).prop_map(|(a, b, x)| Op::Lock(a, b, x)),
        2 => (who.clone(), c.clone(), part.clone()).prop_map(|(a, b, x)| Op::Unlock(a, b, x)),
        1 => (who.clone(), c.clone(), any::<bool>()).prop_map(|(a, b, x)| Op::Switch(a, b, x)),
        5 => (who.clone(), c.clone(), part.clone()).prop_map(|(a, b, x)| Op::Borrow(a, b, x)),
        1 => (who.clone(), c.clone(), part.clone()).prop_map(|(a, b, x)| Op::Repay(a, b, x)),
        4 => (any::<bool>(), who.clone(), c.clone(), c.clone(), part.clone())
            .prop_map(|(k, a, d, e, x)| Op::Liquidate(k, a, d, e, x)),
        1 => (any::<bool>(), who.clone(), c.clone(), c.clone()).prop_map(|(k, a, d, e)| Op::ViaSwap(k, a, d, e)),
        6 => (0..3usize, 6_000..13_000u16).prop_map(|(a, x)| Op::Price(a, x)),
        1 => (9_300..10_300u16).prop_map(Op::Rate),
        2 => (1..5 * DAY as u32).prop_map(Op::Wait),
        1 => Just(Op::Poke),
        1 => c.clone().prop_map(Op::Reserves),
        4 => (who.clone(), c.clone(), c.clone(), part.clone()).prop_map(|(a, d, e, x)| Op::Silent(a, d, e, x)),
        1 => (c.clone(), any::<bool>()).prop_map(|(c, on)| Op::TopUp(c, on)),
        1 => (c.clone(), any::<bool>()).prop_map(|(c, on)| Op::Retire(c, on)),
        1 => any::<bool>().prop_map(Op::Hub),
    ]
}

/// The largest amount of a coin an operation of the history moves.
fn most(denom: &str) -> u128 {
    if denom == BTC {
        100_000
    } else {
        100 * M
    }
}

fn part(of: u128, x: u16) -> u128 {
    (of * u128::from(x) / 10_000).max(1)
}

fn pick(list: &[Holding], i: usize) -> Option<Holding> {
    (!list.is_empty()).then(|| list[i % list.len()].clone())
}

/// What must hold after anything.
fn check(w: &World, who: &[Addr]) {
    for a in w.assets() {
        let d = a.asset.denom.as_str();
        let m = &a.market;
        let accounts: Vec<Account> = who.iter().map(|u| w.view(u).account).collect();
        let locked: Uint128 = accounts.iter().map(|x| x.locked(d)).sum();
        let scaled: Uint128 = accounts.iter().map(|x| x.scaled(d)).sum();
        assert_eq!(locked, m.collateral, "{d}: locked");
        assert_eq!(scaled, m.scaled_debt, "{d}: debts");
        assert!(w.balance(&w.pool(), d) >= (m.cash + m.collateral).u128(), "{d}: the balance covers the books");
        let shares: Uint128 =
            who.iter().map(|u| SHARES.may_load(&w.deps.storage, (u, d)).unwrap().unwrap_or_default()).sum();
        assert!(shares <= m.shares, "{d}: shares");
    }
    for u in who {
        let account = w.view(u).account;
        assert!(account.coins() <= MAX_ACCOUNT_COINS);
        assert!(account.collateral.iter().all(|(d, _)| account.scaled(d).is_zero()), "a coin on both sides");
        assert!(account.debts.is_empty() || !account.collateral.is_empty(), "a debt with nothing behind it");
        for (d, over) in &account.over_cap {
            assert!(!over.is_zero() && *over <= account.locked(d), "{d}: more above the cap than locked");
        }
    }
}

fn history(ops: Vec<Op>) {
    let mut w = World::new();
    let who: Vec<Addr> = ["lender", "u0", "u1", "u2"].iter().map(|n| w.user(n)).collect();
    let bot = w.user("bot");
    // caps low enough to be reached: what is topped up over them must count only against liquidation
    let mut top_up = [true; 4];
    let mut retired = [false; 4];
    let set = |w: &mut World, c: usize, top_up: bool, retired: bool| {
        let d = COINS[c];
        let mut a = Asset { top_up_over_cap: top_up, ..asset(d, w.kind(d)) };
        if d == LIATOM || d == USDC {
            a.supply_cap = u(if d == LIATOM { 150 * M } else { 1_100 * M });
        }
        if retired {
            (a.max_ltv_bps, a.liq_threshold_bps, a.open_threshold_bps) = (0, 0, 0);
        }
        w.admin(ExecuteMsg::UpdateAsset { asset: Box::new(a) }).unwrap();
    };
    for c in 0..4 {
        set(&mut w, c, true, false);
    }
    for (c, d) in [
        (LIATOM, USDC),
        (LIATOM, ATOM),
        (LIATOM, BTC),
        (ATOM, USDC),
        (ATOM, BTC),
        (BTC, USDC),
        (BTC, ATOM),
        (USDC, ATOM),
        (USDC, BTC),
    ] {
        let route = ExecuteMsg::SetRoute { collateral_denom: c.into(), debt_denom: d.into(), route: vec![1] };
        w.admin(route).unwrap();
    }
    for o in ops {
        let before = w.assets();
        let keeper = w.keeper.clone();
        // Ok(true) after a step that took new risk and so must have left the account within its limit
        let outcome: Option<(Addr, bool)> = match o {
            Op::Supply(a, c, x) => w.supply(&who[a + 1], COINS[c], part(most(COINS[c]), x)).ok().map(|_| (who[a + 1].clone(), false)),
            Op::Withdraw(a, c, x) => {
                let have = SHARES.may_load(&w.deps.storage, (&who[a], COINS[c])).unwrap().unwrap_or_default();
                w.withdraw(&who[a], COINS[c], part(have.u128(), x)).ok().map(|_| (who[a].clone(), false))
            }
            Op::Lock(a, c, x) => w.lock(&who[a + 1], COINS[c], part(most(COINS[c]), x)).ok().map(|_| (who[a + 1].clone(), false)),
            Op::Unlock(a, c, x) => {
                let have = w.view(&who[a + 1]).account.locked(COINS[c]).u128();
                w.unlock(&who[a + 1], COINS[c], part(have, x)).ok().map(|_| (who[a + 1].clone(), true))
            }
            Op::Switch(a, c, on) => w.switch(&who[a + 1], COINS[c], on).ok().map(|_| (who[a + 1].clone(), !on)),
            Op::Borrow(a, c, x) => {
                // a share of what the limit still allows, so that positions end up near the thresholds
                let v = w.view(&who[a + 1]);
                let room = v.borrow_limit.map_or(0, |l| l.u128().saturating_sub(v.debt_value.unwrap().u128()));
                let amount = part(room * ONE / w.unit(COINS[c]).max(1), x.max(8_000));
                w.borrow(&who[a + 1], COINS[c], amount).ok().map(|_| (who[a + 1].clone(), true))
            }
            Op::Repay(a, c, x) => {
                w.repay(&bot, &who[a + 1], COINS[c], part(most(COINS[c]), x)).ok().map(|_| (who[a + 1].clone(), false))
            }
            Op::Liquidate(k, a, d, c, x) => {
                let by = if k { keeper.clone() } else { bot.clone() };
                let account = w.view(&who[a + 1]);
                pick(&account.debts, d).zip(pick(&account.collateral, c)).and_then(|(debt, coll)| {
                    let amount = part(debt.amount.u128() * 2, x);
                    w.liquidate(&by, &who[a + 1], &debt.denom, &coll.denom, amount).ok().map(|_| (by, false))
                })
            }
            Op::ViaSwap(k, a, d, c) => {
                let by = if k { keeper.clone() } else { bot.clone() };
                let account = w.view(&who[a + 1]);
                pick(&account.debts, d).zip(pick(&account.collateral, c)).and_then(|(debt, coll)| {
                    w.via_swap(&by, &who[a + 1], &debt.denom, &coll.denom, 0).ok().map(|_| (by, false))
                })
            }
            Op::Price(a, bps) => {
                let d = [ATOM, USDC, BTC][a];
                let base = if d == BTC { 1_000 * ONE } else { ONE };
                // USDC stays near its peg
                let bps = if d == USDC { 9_800 + bps % 400 } else { bps };
                w.prices.insert(d.into(), base / 10_000 * u128::from(bps));
                w.later(1);
                None
            }
            Op::Rate(bps) => {
                w.deps.querier.value = M * u128::from(bps) / 10_000;
                None
            }
            Op::Wait(secs) => {
                w.later(secs.into());
                None
            }
            Op::Poke => {
                w.later(600);
                let prices = w.signed(&[ATOM, USDC, BTC]);
                w.admin(ExecuteMsg::Poke { prices }).ok();
                None
            }
            Op::Reserves(c) => {
                w.admin(ExecuteMsg::CollectReserves { denom: COINS[c].into() }).ok();
                None
            }
            Op::Silent(a, d, c, x) => {
                let account = w.view(&who[a + 1]);
                pick(&account.debts, d).zip(pick(&account.collateral, c)).and_then(|(debt, coll)| {
                    // half of the time the collateral has crashed, so that losses get booked on this path too
                    let source = if coll.denom == LIATOM { ATOM } else { coll.denom.as_str() };
                    if x % 2 == 0 && source != USDC {
                        let price = w.prices[source] * u128::from(x) / 100_000 + 1;
                        w.prices.insert(source.into(), price);
                    }
                    w.later(SILENT_PRICE_SECS);
                    let traded: Vec<String> = [&debt.denom, &coll.denom]
                        .iter()
                        .map(|x| if x.as_str() == LIATOM { ATOM.to_string() } else { x.to_string() })
                        .collect();
                    let mut denoms: Vec<&str> = traded.iter().map(String::as_str).collect();
                    denoms.dedup();
                    let msg = ExecuteMsg::Liquidate {
                        borrower: who[a + 1].to_string(),
                        collateral_denom: coll.denom.clone(),
                        min_collateral: u(0),
                        prices: w.signed(&denoms),
                    };
                    let amount = part(debt.amount.u128() * 2, x);
                    w.run(&keeper, &[coin(amount, &debt.denom)], msg).ok().map(|_| (keeper.clone(), false))
                })
            }
            Op::TopUp(c, on) => {
                top_up[c] = on;
                set(&mut w, c, on, retired[c]);
                None
            }
            Op::Retire(c, on) => {
                retired[c] = on;
                set(&mut w, c, top_up[c], on);
                None
            }
            Op::Hub(broken) => {
                w.deps.querier.broken = broken;
                None
            }
        };
        check(&w, &who);
        // whoever books a loss leaves no debt behind
        for u in &who {
            let booked = w.assets().iter().zip(&before).any(|(new, old)| new.market.bad_debt != old.market.bad_debt);
            let liquidated = matches!(o, Op::Liquidate(_, a, ..) | Op::ViaSwap(_, a, ..) | Op::Silent(a, ..) if who[a + 1] == *u);
            if booked && liquidated {
                assert!(w.view(u).account.debts.is_empty(), "a debt left after a write-off: {o:?}");
            }
        }
        if let Some((actor, new_risk)) = outcome {
            let v = w.view(&actor);
            if new_risk && !v.debts.is_empty() {
                assert!(v.debt_value.unwrap() <= v.borrow_limit.unwrap(), "over the limit after {o:?}: {v:?}");
            }
        }
        for (old, new) in before.iter().zip(w.assets()) {
            let (m0, m1) = (&old.market, &new.market);
            // a stranger never books a loss
            if let Op::Liquidate(false, ..) | Op::ViaSwap(false, ..) = o {
                assert_eq!(m0.bad_debt, m1.bad_debt, "a loss booked by a stranger: {o:?}");
            }
            // what a share owns does not shrink, except by a written-off loss
            if m0.bad_debt == m1.bad_debt && !m0.shares.is_zero() && !m1.shares.is_zero() {
                let value = |m: &Market| (m.cash + math::debt_of(m.scaled_debt, m.index).unwrap()).saturating_sub(m.reserves);
                // one unit of rounding between the debts of single accounts and the total
                assert!(
                    math::greater(
                        &[value(m1).u128() + 2, m0.shares.u128()],
                        &[value(m0).u128(), m1.shares.u128()]
                    ),
                    "{}: a share lost value in {o:?}: {m0:?} {m1:?}",
                    new.asset.denom
                );
            }
        }
    }
}

proptest! {
    #[test]
    fn histories(ops in prop::collection::vec(op(), 1..80)) {
        history(ops);
    }
}
