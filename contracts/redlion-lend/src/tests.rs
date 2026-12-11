use std::collections::BTreeMap;

use cosmwasm_std::testing::{message_info, mock_env, MockApi, MockStorage};
use cosmwasm_std::{
    coin, from_json, to_json_binary, Addr, BalanceResponse, BankMsg, BankQuery, Binary, Coin,
    ContractResult, CosmosMsg, Empty, Env, Order, OwnedDeps, Querier, QuerierResult, QueryRequest, Reply, Response,
    Storage, SubMsgResponse, SubMsgResult, SupplyResponse, SystemError, SystemResult, Uint128, WasmMsg, WasmQuery,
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
const M: u128 = 1_000_000;
const DAY: u64 = 86_400;

// ---------------------------------------------------------------- mock chain

/// The hub, the staking query and the bank.
#[derive(Clone)]
struct Chain {
    value: u128,
    supply: u128,
    pause: Option<String>,
    down: bool,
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
                let amount = if denom == ATOM || denom == USDC || denom == BTC { 1_000_000 * M } else { 0 };
                ok(to_json_binary(&SupplyResponse::new(coin(amount, denom))).unwrap())
            }
            _ if self.down => SystemResult::Err(SystemError::NoSuchContract { addr: "hub".into() }),
            QueryRequest::Wasm(WasmQuery::Smart { msg, .. }) => {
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
    treasury: Addr,
    keeper: Addr,
    amm: Addr,
    denom: &'static str,
    /// The collateral coin.
    token: &'static str,
    keys: Vec<SigningKey>,
    /// Debt units paid by the mock swap per liATOM unit, times 1e6.
    swap_price: u128,
}

fn key(n: u8) -> SigningKey {
    SigningKey::from_slice(&[n; 32]).unwrap()
}

fn public(k: &SigningKey) -> Binary {
    Binary::new(k.verifying_key().to_encoded_point(true).as_bytes().to_vec())
}

fn risk_atom() -> RiskParams {
    RiskParams {
        max_ltv_bps: 7500,
        liq_threshold_bps: 8500,
        open_threshold_bps: 9000,
        bonus_bps: 500,
        min_bonus_bps: 100,
        min_debt: Uint128::new(M),
        supply_cap: Uint128::new(1_000_000 * M),
        borrow_cap: Uint128::new(1_000_000 * M),
        reserve_factor_bps: 1000,
    }
}

fn risk_usdc() -> RiskParams {
    RiskParams {
        max_ltv_bps: 5000,
        liq_threshold_bps: 6500,
        open_threshold_bps: 7500,
        bonus_bps: 800,
        min_bonus_bps: 200,
        min_debt: Uint128::new(10 * M),
        ..risk_atom()
    }
}

impl World {
    fn new(denom: &'static str) -> World {
        World::with(denom, LIATOM)
    }

    /// A market with a coin as collateral. The hub of the mock chain is down throughout: such a market must not ask it.
    fn new_coin(denom: &'static str) -> World {
        World::with(denom, BTC)
    }

    fn with(denom: &'static str, token: &'static str) -> World {
        let api = MockApi::default();
        let chain = Chain { value: M, supply: M, pause: None, down: token != LIATOM, bank: BTreeMap::new() };
        let mut w = World {
            deps: OwnedDeps {
                storage: MockStorage::new(),
                api,
                querier: chain,
                custom_query_type: Default::default(),
            },
            env: mock_env(),
            admin: api.addr_make("admin"),
            treasury: api.addr_make("treasury"),
            keeper: api.addr_make("keeper"),
            amm: api.addr_make("amm"),
            denom,
            token,
            keys: vec![key(1), key(2), key(3)],
            swap_price: M,
        };
        let msg = w.init_msg();
        instantiate(w.deps.as_mut(), w.env.clone(), message_info(&w.admin, &[]), msg).unwrap();
        w
    }

    fn init_msg(&self) -> InstantiateMsg {
        let usdc = self.denom == USDC;
        InstantiateMsg {
            admin: self.admin.to_string(),
            treasury: self.treasury.to_string(),
            keeper: self.keeper.to_string(),
            collateral: if self.token == LIATOM {
                Collateral::Liatom { hub: self.deps.api.addr_make("hub").to_string() }
            } else {
                Collateral::Coin { denom: self.token.to_string() }
            },
            debt_denom: self.denom.to_string(),
            risk: if usdc { risk_usdc() } else { risk_atom() },
            rates: RateModel { base_bps: 200, optimal_util_bps: 8000, optimal_bps: 1000, max_bps: 6000 },
            max_up_bps: 20,
            max_down_bps: 600,
            swap: Some(SwapConfig { amm: self.amm.to_string(), route: vec![1] }),
            oracle: self.priced().then(|| OracleConfig {
                signers: self.keys.iter().map(public).collect(),
                threshold: 2,
                max_age_secs: 60,
                liq_max_age_secs: 30,
                max_spread_bps: 100,
                jump_bps: 1500,
                jump_window_secs: 600,
            }),
        }
    }

    /// Whether the market takes oracle prices.
    fn priced(&self) -> bool {
        self.denom == USDC || self.token != LIATOM
    }

    fn user(&self, name: &str) -> Addr {
        self.deps.api.addr_make(name)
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
        let me = self.env.contract.address.clone();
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
                CosmosMsg::Wasm(WasmMsg::Execute { contract_addr, msg, funds }) => {
                    assert_eq!(contract_addr, self.amm.to_string());
                    self.mock_swap(&msg, &funds)?;
                }
                other => panic!("unexpected message {other:?}"),
            }
        }
        Ok(response)
    }

    fn mock_swap(&mut self, msg: &Binary, funds: &[Coin]) -> Result<(), ContractError> {
        let (me, amm) = (self.env.contract.address.clone(), self.amm.clone());
        let json = String::from_utf8(msg.to_vec()).unwrap();
        assert!(json.starts_with(r#"{"swap":{"route":[1],"min_out":""#), "{json}");
        // nothing else may run in the market in between
        let keeper = self.keeper.clone();
        let nested = execute(self.deps.as_mut(), self.env.clone(), message_info(&keeper, &[]), ExecuteMsg::CollectReserves {});
        assert_eq!(nested.unwrap_err(), ContractError::Busy {});
        let sold = funds[0].amount.u128();
        self.transfer(&me, &amm, &funds[0]);
        let out = sold * self.swap_price / M;
        let denom = self.denom;
        self.mint(&amm, denom, out);
        self.transfer(&amm, &me, &coin(out, denom));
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

    fn market(&self) -> MarketResponse {
        from_json(query(self.deps.as_ref(), self.env.clone(), QueryMsg::Market {}).unwrap()).unwrap()
    }

    fn position(&self, who: &Addr) -> PositionResponse {
        let msg = QueryMsg::Position { address: who.to_string(), price: None };
        from_json(query(self.deps.as_ref(), self.env.clone(), msg).unwrap()).unwrap()
    }

    fn supplier(&self, who: &Addr) -> SupplierResponse {
        let msg = QueryMsg::Supplier { address: who.to_string() };
        from_json(query(self.deps.as_ref(), self.env.clone(), msg).unwrap()).unwrap()
    }

    fn later(&mut self, secs: u64) {
        self.env.block.time = self.env.block.time.plus_seconds(secs);
    }

    fn set_rate(&mut self, num: u128, den: u128) {
        self.deps.querier.value = num;
        self.deps.querier.supply = den;
    }

    fn sign_at(&self, key: usize, price: u128, time: u64, contract: &Addr) -> SignedPrice {
        let text = crate::oracle::message(&self.env.block.chain_id, contract, Uint128::new(price), time);
        let signature: Signature = self.keys[key].sign_prehash(&Sha256::digest(text.as_bytes())).unwrap();
        SignedPrice {
            signer: key as u8,
            price: price.into(),
            time,
            signature: Binary::new(signature.to_bytes().to_vec()),
        }
    }

    fn sign(&self, key: usize, price: u128) -> SignedPrice {
        self.sign_at(key, price, self.env.block.time.seconds(), &self.env.contract.address)
    }

    /// Two signatures for `price` (debt units per ATOM, in millionths), or nothing in the ATOM market.
    fn prices(&self, millionths: u128) -> Option<Vec<SignedPrice>> {
        let price = millionths * (ONE / M);
        self.priced().then(|| vec![self.sign(0, price), self.sign(1, price)])
    }

    // --- shorthands ---

    fn supply(&mut self, who: &Addr, amount: u128) -> Result<Response, ContractError> {
        let funds = [coin(amount, self.denom)];
        self.run(who, &funds, ExecuteMsg::Supply { min_shares: Uint128::zero() })
    }

    fn withdraw(&mut self, who: &Addr, shares: u128) -> Result<Response, ContractError> {
        self.run(who, &[], ExecuteMsg::Withdraw { shares: shares.into() })
    }

    fn collateral(&mut self, who: &Addr, amount: u128) -> Result<Response, ContractError> {
        self.run(who, &[coin(amount, self.token)], ExecuteMsg::AddCollateral {})
    }

    fn take_back(&mut self, who: &Addr, amount: u128, price: u128) -> Result<Response, ContractError> {
        let prices = self.prices(price);
        self.run(who, &[], ExecuteMsg::RemoveCollateral { amount: amount.into(), prices })
    }

    fn borrow(&mut self, who: &Addr, amount: u128, price: u128) -> Result<Response, ContractError> {
        let prices = self.prices(price);
        self.run(who, &[], ExecuteMsg::Borrow { amount: amount.into(), prices })
    }

    fn repay(&mut self, who: &Addr, amount: u128) -> Result<Response, ContractError> {
        let funds = [coin(amount, self.denom)];
        self.run(who, &funds, ExecuteMsg::Repay { borrower: None })
    }

    fn liquidate(&mut self, who: &Addr, borrower: &Addr, amount: u128, price: u128) -> Result<Response, ContractError> {
        let funds = [coin(amount, self.denom)];
        let msg = ExecuteMsg::Liquidate {
            borrower: borrower.to_string(),
            min_collateral: Uint128::zero(),
            prices: self.prices(price),
        };
        self.run(who, &funds, msg)
    }

    fn via_swap(&mut self, who: &Addr, borrower: &Addr, min_profit: u128, price: u128) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::LiquidateViaSwap {
            borrower: borrower.to_string(),
            max_repay: None,
            min_profit: min_profit.into(),
            prices: self.prices(price),
        };
        self.run(who, &[], msg)
    }

    fn admin(&mut self, msg: ExecuteMsg) -> Result<Response, ContractError> {
        let admin = self.admin.clone();
        self.run(&admin, &[], msg)
    }

    /// A supplier with `supplied` and a borrower who locked `locked` liATOM and borrowed `borrowed`.
    fn position_open(&mut self, supplied: u128, locked: u128, borrowed: u128) -> (Addr, Addr) {
        let (s, b) = (self.user("supplier"), self.user("borrower"));
        self.supply(&s, supplied).unwrap();
        self.collateral(&b, locked).unwrap();
        self.borrow(&b, borrowed, M).unwrap();
        (s, b)
    }

    fn check_books(&self, users: &[Addr]) {
        let me = &self.env.contract.address;
        let market = MARKET.load(&self.deps.storage).unwrap();
        assert!(self.balance(me, self.denom) >= market.cash.u128(), "cash is not there");
        let (mut collateral, mut scaled, mut shares) = (Uint128::zero(), Uint128::zero(), Uint128::zero());
        for u in users {
            let p = POSITIONS.may_load(&self.deps.storage, u).unwrap().unwrap_or_default();
            collateral += p.collateral;
            scaled += p.scaled_debt;
            shares += SHARES.may_load(&self.deps.storage, u).unwrap().unwrap_or_default();
        }
        assert_eq!(collateral, market.collateral);
        assert_eq!(scaled, market.scaled_debt);
        assert!(self.balance(me, self.token) >= collateral.u128(), "collateral is not there");
        if !market.shares.is_zero() {
            assert_eq!(shares + MINIMUM_SHARES, market.shares);
        }
    }

    /// (what the shares own, shares), with interest up to now.
    fn share_price(&self) -> (u128, u128) {
        let m = self.market();
        (m.cash.u128() + m.debt.u128() - m.reserves.u128(), m.shares.u128())
    }
}

fn blocked(r: Result<Response, ContractError>, text: &str) {
    match r {
        Err(ContractError::Blocked { reason }) => assert!(reason.contains(text), "{reason}"),
        other => panic!("expected a block about {text}, got {other:?}"),
    }
}

// ---------------------------------------------------------------- instantiate and basics

#[test]
fn instantiate_checks() {
    let mut w = World::new(ATOM);
    let admin = w.admin.clone();
    let try_init = |w: &mut World, change: &dyn Fn(&mut InstantiateMsg)| {
        let mut msg = w.init_msg();
        change(&mut msg);
        let state = w.snapshot();
        let r = instantiate(w.deps.as_mut(), w.env.clone(), message_info(&admin, &[]), msg);
        w.restore(state);
        r
    };
    assert!(try_init(&mut w, &|_| {}).is_ok());
    assert!(try_init(&mut w, &|m| m.debt_denom = LIATOM.into()).is_err());
    assert!(try_init(&mut w, &|m| m.debt_denom = USDC.into()).is_err(), "no oracle");
    assert!(try_init(&mut w, &|m| m.debt_denom = "nothing".into()).is_err());
    assert!(try_init(&mut w, &|m| m.risk.max_ltv_bps = 8100).is_err());
    assert!(try_init(&mut w, &|m| m.risk.liq_threshold_bps = 9100).is_err());
    assert!(try_init(&mut w, &|m| m.risk.open_threshold_bps = 8000).is_err());
    assert!(try_init(&mut w, &|m| {
        m.risk.open_threshold_bps = 9500;
        m.risk.bonus_bps = 600;
    })
    .is_err());
    assert!(try_init(&mut w, &|m| m.rates.max_bps = 10_001).is_err());
    assert!(try_init(&mut w, &|m| m.risk.min_bonus_bps = 501).is_err());
    assert!(try_init(&mut w, &|m| m.max_up_bps = 51).is_err());
    assert!(try_init(&mut w, &|m| m.rates.optimal_util_bps = 10_000).is_err());

    let mut u = World::new(USDC);
    assert!(try_init_usdc(&mut u, &|o| o.max_spread_bps = 201).is_err());
    assert!(try_init_usdc(&mut u, &|o| o.jump_bps = 5001).is_err());
    assert!(try_init_usdc(&mut u, &|o| o.liq_max_age_secs = 61).is_err());
    assert!(try_init_usdc(&mut u, &|o| o.threshold = 1).is_err());
    assert!(try_init_usdc(&mut u, &|o| o.threshold = 4).is_err());
    assert!(try_init_usdc(&mut u, &|o| o.signers[1] = o.signers[0].clone()).is_err());
    assert!(try_init_usdc(&mut u, &|o| o.signers[1] = Binary::new(vec![1; 20])).is_err());
}

fn try_init_usdc(w: &mut World, change: &dyn Fn(&mut OracleConfig)) -> Result<Response, ContractError> {
    let mut msg = w.init_msg();
    change(msg.oracle.as_mut().unwrap());
    let admin = w.admin.clone();
    instantiate(w.deps.as_mut(), w.env.clone(), message_info(&admin, &[]), msg)
}

#[test]
fn supply_and_withdraw() {
    let mut w = World::new(ATOM);
    let (a, b) = (w.user("a"), w.user("b"));
    assert!(matches!(w.supply(&a, 9 * M), Err(ContractError::FirstSupplyTooSmall { .. })));
    w.supply(&a, 100 * M).unwrap();
    assert_eq!(w.supplier(&a).shares.u128(), 99 * M);
    w.supply(&b, 50 * M).unwrap();
    assert_eq!(w.supplier(&b).value.u128(), 50 * M);
    assert!(matches!(w.withdraw(&b, 51 * M), Err(ContractError::InsufficientShares { .. })));
    w.withdraw(&a, 99 * M).unwrap();
    w.withdraw(&b, 50 * M).unwrap();
    assert_eq!(w.balance(&a, ATOM), 99 * M);
    assert_eq!(w.balance(&b, ATOM), 50 * M);
    // the dead shares stay, and the market keeps working
    assert_eq!(w.market().shares, MINIMUM_SHARES);
    w.supply(&b, 10 * M).unwrap();
    assert_eq!(w.supplier(&b).value.u128(), 10 * M);
    w.check_books(&[a, b]);
}

#[test]
fn caps_and_funds() {
    let mut w = World::new(ATOM);
    let mut risk = risk_atom();
    risk.supply_cap = (100 * M).into();
    risk.borrow_cap = (20 * M).into();
    w.admin(update_risk(risk)).unwrap();
    let (a, b) = (w.user("a"), w.user("b"));
    assert!(matches!(w.supply(&a, 101 * M), Err(ContractError::CapExceeded { .. })));
    w.supply(&a, 100 * M).unwrap();
    w.collateral(&b, 100 * M).unwrap();
    assert!(matches!(w.borrow(&b, 21 * M, M), Err(ContractError::CapExceeded { .. })));
    assert!(matches!(w.borrow(&b, M / 2, M), Err(ContractError::DebtTooSmall { .. })));
    w.borrow(&b, 20 * M, M).unwrap();
    let wrong = w.run(&a, &[coin(M, LIATOM)], ExecuteMsg::Supply { min_shares: Uint128::zero() });
    assert!(matches!(wrong, Err(ContractError::WrongFunds { .. })));
    let wrong = w.run(&a, &[coin(M, ATOM)], ExecuteMsg::AddCollateral {});
    assert!(matches!(wrong, Err(ContractError::WrongFunds { .. })));
    let wrong = w.run(&b, &[coin(M, ATOM)], ExecuteMsg::Borrow { amount: M.into(), prices: None });
    assert_eq!(wrong.unwrap_err(), ContractError::UnexpectedFunds {});
}

fn update_risk(risk: RiskParams) -> ExecuteMsg {
    ExecuteMsg::UpdateConfig {
        treasury: None,
        keeper: None,
        risk: Some(risk),
        rates: None,
        max_up_bps: None,
        max_down_bps: None,
        swap: None,
        oracle_limits: None,
    }
}

#[test]
fn ltv_limits_borrowing_and_withdrawal() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 20 * M, 10 * M);
    assert_eq!(w.borrow(&b, 5 * M + 1, M).unwrap_err(), ContractError::LtvTooHigh {});
    w.borrow(&b, 5 * M, M).unwrap();
    assert_eq!(w.take_back(&b, 1, M).unwrap_err(), ContractError::LtvTooHigh {});
    // a higher rate makes the same collateral worth more
    w.later(DAY);
    w.set_rate(1_002_000, M);
    w.take_back(&b, 20_000, M).unwrap();
}

#[test]
fn interest_accrues_and_splits() {
    let mut w = World::new(ATOM);
    let (s, b) = w.position_open(100 * M, 200 * M, 80 * M);
    assert_eq!(w.market().utilization_bps.u128(), 8000);
    assert_eq!(w.market().borrow_rate_bps.u128(), 1000);
    assert_eq!(w.market().supply_rate_bps.u128(), 720);
    w.later(365 * DAY);
    let m = w.market();
    assert_eq!(m.debt.u128(), 88 * M);
    assert_eq!(m.reserves.u128(), 800_000);
    assert_eq!(w.supplier(&s).value.u128(), (100 * M + 7_200_000) * 99 / 100);

    // part of the reserves can leave only as far as there is cash
    w.run(&b, &[], ExecuteMsg::CollectReserves {}).unwrap();
    assert_eq!(w.balance(&w.treasury.clone(), ATOM), 800_000);
    // a repayment over the debt comes back
    w.repay(&b, 100 * M).unwrap();
    assert_eq!(w.balance(&b, ATOM), 80 * M + 12 * M);
    assert_eq!(w.position(&b).debt.u128(), 0);
    w.take_back(&b, 200 * M, M).unwrap();
    w.check_books(&[s.clone(), b]);
    w.withdraw(&s, 99 * M).unwrap();
}

#[test]
fn repay_keeps_the_minimum_debt() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 100 * M, 10 * M);
    assert!(matches!(w.repay(&b, 9 * M + 1), Err(ContractError::DebtTooSmall { .. })));
    w.repay(&b, 9 * M).unwrap();
    let other = w.user("friend");
    w.run(&other, &[coin(5 * M, ATOM)], ExecuteMsg::Repay { borrower: Some(b.to_string()) }).unwrap();
    assert_eq!(w.balance(&other, ATOM), 4 * M);
    assert_eq!(w.repay(&b, M).unwrap_err(), ContractError::NoDebt {});
}

#[test]
fn nobody_can_take_what_is_lent_out() {
    let mut w = World::new(ATOM);
    let (s, b) = w.position_open(100 * M, 200 * M, 100 * M);
    assert_eq!(w.market().utilization_bps.u128(), 10_000);
    assert_eq!(w.market().borrow_rate_bps.u128(), 6000);
    assert!(matches!(w.withdraw(&s, M), Err(ContractError::NotEnoughCash { .. })));
    assert!(matches!(w.borrow(&b, M, M), Err(ContractError::NotEnoughCash { .. })));
}

// ---------------------------------------------------------------- liquidation

#[test]
fn healthy_positions_are_safe_and_thresholds_rank_liquidators() {
    let mut w = World::new(USDC);
    let (_, b) = w.position_open(1000 * M, 200 * M, 100 * M); // LTV 50% at 1.0
    let (anyone, keeper) = (w.user("anyone"), w.keeper.clone());
    assert_eq!(w.liquidate(&keeper, &b, 50 * M, M).unwrap_err(), ContractError::Healthy {});
    w.later(700);
    // 100 / (200 * 0.74) = 67.6%: only the keeper
    assert_eq!(w.liquidate(&anyone, &b, 50 * M, 740_000).unwrap_err(), ContractError::Healthy {});
    let half = w.position(&b).debt.u128() / 2;
    w.liquidate(&keeper, &b, 100 * M, 740_000).unwrap();
    // half the debt, with 8% on top, at 0.74
    let seized = half * 108 / 100 * M / 740_000;
    assert!(w.balance(&keeper, LIATOM).abs_diff(seized) <= 1);
    assert_eq!(w.balance(&keeper, USDC), 100 * M - half);
    assert!(w.position(&b).debt.u128() >= 50 * M);
    w.later(700);
    // 50 / (127 * 0.5) = 78%: anyone
    w.liquidate(&anyone, &b, 100 * M, 500_000).unwrap();
    assert!(w.balance(&anyone, LIATOM) > 0);
    w.check_books(&[w.user("supplier"), b]);
}

#[test]
fn deep_liquidation_writes_off_the_rest() {
    let mut w = World::new(USDC);
    let (s, b) = w.position_open(1000 * M, 200 * M, 100 * M);
    w.later(700);
    let before = w.supplier(&s).value;
    let keeper = w.keeper.clone();
    // collateral is worth 80 against a debt of 100
    w.liquidate(&keeper, &b, 200 * M, 400_000).unwrap();
    assert_eq!(w.balance(&keeper, LIATOM), 200 * M);
    let paid = 200 * M - w.balance(&keeper, USDC);
    // all of the collateral at the smallest bonus: 80 / 1.02
    assert!((78 * M..79 * M).contains(&paid), "{paid}");
    assert_eq!(w.position(&b).debt.u128(), 0);
    let m = w.market();
    assert!(m.bad_debt.u128() > 21 * M);
    assert!(w.supplier(&s).value < before);
    w.check_books(&[s, b]);
}

#[test]
fn collateral_worth_almost_nothing_is_cleared() {
    let mut w = World::new(USDC);
    let (_, b) = w.position_open(1000 * M, 200 * M, 100 * M);
    w.later(30 * DAY); // index above 1
    let keeper = w.keeper.clone();
    w.liquidate(&keeper, &b, M, 1).unwrap();
    assert_eq!(w.position(&b).debt.u128(), 0);
    assert_eq!(w.position(&b).collateral.u128(), 0);
    assert!(w.market().bad_debt.u128() > 99 * M);
}

#[test]
fn liquidation_cannot_leave_a_dust_debt() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 2 * M, 1_500_000);
    // a fall of the hub rate, accepted: 1.5 / 1.7 = 88%
    w.set_rate(850_000, M);
    w.admin(ExecuteMsg::AcceptRate {}).unwrap();
    let keeper = w.keeper.clone();
    let debt = w.position(&b).debt.u128();
    assert!(w.position(&b).ltv_bps.unwrap().u128() > 8500);
    // half would leave less than the minimum, so the whole debt may go, but not all but a crumb
    assert!(matches!(w.liquidate(&keeper, &b, debt - 500_000, M), Err(ContractError::DebtTooSmall { .. })));
    w.liquidate(&keeper, &b, debt, M).unwrap();
    assert_eq!(w.position(&b).debt.u128(), 0);
}

#[test]
fn liquidation_through_the_swap() {
    let mut w = World::new(USDC);
    let (s, b) = w.position_open(1000 * M, 200 * M, 100 * M);
    w.later(700);
    let keeper = w.keeper.clone();
    // seize = 50 * 1.08 / 0.74 = 72.97 liATOM; the swap pays 0.73
    w.swap_price = 730_000;
    assert!(matches!(w.via_swap(&keeper, &b, 4 * M, 740_000), Err(ContractError::Slippage { .. })));
    let debt = w.position(&b).debt.u128();
    assert!(debt < 101 * M, "a failed swap changes nothing");
    let cash = w.market().cash.u128();
    let half = debt / 2;
    let held = w.balance(&w.env.contract.address.clone(), LIATOM);
    w.via_swap(&keeper, &b, 3 * M, 740_000).unwrap();
    let seized = held - w.balance(&w.env.contract.address.clone(), LIATOM);
    assert!(seized.abs_diff(half * 108 / 100 * M / 740_000) <= 1);
    assert_eq!(w.balance(&keeper, USDC), seized * 730_000 / M - half);
    assert_eq!(w.balance(&keeper, LIATOM), 0);
    assert_eq!(w.market().cash.u128(), cash + half);
    assert!(PENDING.may_load(&w.deps.storage).unwrap().is_none());
    w.check_books(&[s, b]);
}

#[test]
fn only_the_amm_reply_finishes_a_liquidation() {
    let mut w = World::new(ATOM);
    #[allow(deprecated)]
    let result = SubMsgResult::Ok(SubMsgResponse { events: vec![], data: None, msg_responses: vec![] });
    for id in [0, 1, 2] {
        let r = Reply { id, payload: Binary::default(), gas_used: 0, result: result.clone() };
        assert!(reply(w.deps.as_mut(), w.env.clone(), r).is_err());
    }
}

// ---------------------------------------------------------------- guards

#[test]
fn slash_of_5_percent() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 100 * M, 75 * M);
    w.set_rate(950_000, M);
    // nothing stops; the collateral is simply worth less, so 75 of debt is now over the limit
    for r in [w.borrow(&b, M, M), w.take_back(&b, 1, M)] {
        assert!(!matches!(r, Ok(_) | Err(ContractError::Blocked { .. })), "{r:?}");
    }
    // 75 / 95 = 78.9%: still healthy
    let keeper = w.keeper.clone();
    assert_eq!(w.liquidate(&keeper, &b, 10 * M, M).unwrap_err(), ContractError::Healthy {});
    w.collateral(&b, 10 * M).unwrap();
    w.borrow(&b, M, M).unwrap();
}

#[test]
fn a_fall_too_deep_stops_liquidations() {
    let mut w = World::new(ATOM);
    let (s, b) = w.position_open(100 * M, 100 * M, 75 * M);
    w.set_rate(850_000, M);
    let keeper = w.keeper.clone();
    blocked(w.liquidate(&keeper, &b, 10 * M, M), "too far");
    // exits still work
    w.repay(&b, M).unwrap();
    w.withdraw(&s, 5 * M).unwrap();
    w.admin(ExecuteMsg::AcceptRate {}).unwrap();
    w.liquidate(&keeper, &b, 10 * M, M).unwrap();
}

#[test]
fn a_rate_that_rises_too_fast_stops_borrowing() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 100 * M, 10 * M);
    w.set_rate(1_003_000, M);
    blocked(w.borrow(&b, M, M), "rose");
    w.later(2 * DAY);
    w.borrow(&b, M, M).unwrap();
}

#[test]
fn hub_trouble_stops_risk_but_not_exits() {
    let mut w = World::new(ATOM);
    let (s, b) = w.position_open(100 * M, 100 * M, 10 * M);
    let free = w.user("free");
    w.collateral(&free, 5 * M).unwrap();

    w.deps.querier.pause = Some("deposits_only".into());
    blocked(w.borrow(&b, M, M), "paused");
    w.deps.querier.pause = None;

    w.deps.querier.down = true;
    let keeper = w.keeper.clone();
    assert!(w.borrow(&b, M, M).is_err());
    assert!(w.take_back(&b, 1, M).is_err());
    assert!(w.liquidate(&keeper, &b, M, M).is_err());
    w.later(DAY);
    w.take_back(&free, 5 * M, M).unwrap();
    w.supply(&s, M).unwrap();
    w.withdraw(&s, M).unwrap();
    w.collateral(&b, M).unwrap();
    w.repay(&b, 20 * M).unwrap();
    w.take_back(&b, 101 * M, M).unwrap();
    assert_eq!(w.market().borrow_blocked.unwrap(), "the hub does not answer");
}

#[test]
fn pauses() {
    let mut w = World::new(ATOM);
    let (s, b) = w.position_open(100 * M, 100 * M, 75 * M);
    let keeper = w.keeper.clone();
    w.later(800 * DAY); // interest takes it past 85%
    assert_eq!(w.run(&b, &[], ExecuteMsg::Pause { mode: PauseMode::Full }).unwrap_err(), ContractError::Unauthorized {});

    w.admin(ExecuteMsg::Pause { mode: PauseMode::NewBusiness }).unwrap();
    assert_eq!(w.supply(&s, M).unwrap_err(), ContractError::Paused {});
    assert_eq!(w.borrow(&b, M, M).unwrap_err(), ContractError::Paused {});

    w.admin(ExecuteMsg::Pause { mode: PauseMode::Full }).unwrap();
    assert_eq!(w.liquidate(&keeper, &b, M, M).unwrap_err(), ContractError::Paused {});
    assert_eq!(w.take_back(&b, 1, M).unwrap_err(), ContractError::Paused {});
    w.repay(&b, M).unwrap();
    w.collateral(&b, 1).unwrap();
    w.withdraw(&s, M).unwrap();

    w.admin(ExecuteMsg::Unpause {}).unwrap();
    assert!(matches!(w.liquidate(&keeper, &b, M, M), Err(ContractError::LiquidationGrace { .. })));
    w.later(LIQUIDATION_GRACE_SECS);
    w.liquidate(&keeper, &b, 10 * M, M).unwrap();
}

#[test]
fn lower_thresholds_wait_a_week() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 100 * M, 72 * M);
    let mut risk = risk_atom();
    risk.max_ltv_bps = 6000;
    risk.liq_threshold_bps = 7000;
    risk.open_threshold_bps = 8000;
    w.admin(update_risk(risk.clone())).unwrap();
    let keeper = w.keeper.clone();
    assert_eq!(w.liquidate(&keeper, &b, M, M).unwrap_err(), ContractError::Healthy {});
    assert_eq!(w.market().liq_threshold_bps, 8500);
    assert!(w.market().pending_thresholds.is_some());
    // sending the same change again does not restart the clock
    w.later(6 * DAY);
    w.admin(update_risk(risk)).unwrap();
    w.later(DAY);
    assert_eq!(w.market().liq_threshold_bps, 7000);
    assert!(w.market().pending_thresholds.is_none());
    w.liquidate(&keeper, &b, M, M).unwrap();
    // raising is immediate
    w.admin(update_risk(risk_atom())).unwrap();
    assert_eq!(w.market().liq_threshold_bps, 8500);
}

#[test]
fn admin_handover_and_migrate() {
    let mut w = World::new(ATOM);
    let next = w.user("next");
    w.admin(ExecuteMsg::ProposeAdmin { new_admin: next.to_string() }).unwrap();
    let other = w.user("other");
    assert_eq!(w.run(&other, &[], ExecuteMsg::AcceptAdmin {}).unwrap_err(), ContractError::Unauthorized {});
    w.run(&next, &[], ExecuteMsg::AcceptAdmin {}).unwrap();
    assert_eq!(w.admin(ExecuteMsg::AcceptRate {}).unwrap_err(), ContractError::Unauthorized {});

    migrate(w.deps.as_mut(), w.env.clone(), MigrateMsg {}).unwrap();
    for (name, version) in [("other", "0.1.0"), (CONTRACT_NAME, "9.0.0"), (CONTRACT_NAME, "0.0.1-rc")] {
        CONTRACT_INFO.save(&mut w.deps.storage, &(name.into(), version.into())).unwrap();
        assert_eq!(migrate(w.deps.as_mut(), w.env.clone(), MigrateMsg {}).unwrap_err(), ContractError::WrongMigration {});
    }
}

// ---------------------------------------------------------------- found in review

#[test]
fn collateral_that_covers_the_debt_leaves_no_bad_debt() {
    let mut w = World::new(USDC);
    let (s, b) = w.position_open(1000 * M, 100 * M, 50 * M);
    w.later(700);
    let before = w.supplier(&s).value;
    let keeper = w.keeper.clone();
    // worth 52.63 against a debt of 50: not enough for the 8% bonus, enough for the debt
    w.liquidate(&keeper, &b, 100 * M, 526_300).unwrap();
    assert_eq!(w.market().bad_debt.u128(), 0);
    assert_eq!(w.position(&b).debt.u128(), 0);
    assert!(w.supplier(&s).value >= before);
}

#[test]
fn a_liquidator_cannot_leave_dust_behind_to_hide_bad_debt() {
    let mut w = World::new(USDC);
    let (_, b) = w.position_open(1000 * M, 1000 * M, 500 * M);
    w.later(700);
    let keeper = w.keeper.clone();
    // far under water: whatever buys nearly all of the collateral must take all of it
    for short in [1, 1000, M, 5 * M] {
        let all_but = 1000 * M * 400_000 / M * 10_000 / 10_200 - short;
        let r = w.liquidate(&keeper, &b, all_but, 400_000);
        assert!(matches!(r, Err(ContractError::DebtTooSmall { .. })), "{short}: {r:?}");
    }
    w.liquidate(&keeper, &b, 500 * M, 400_000).unwrap();
    assert_eq!((w.position(&b).debt.u128(), w.position(&b).collateral.u128()), (0, 0));
}

#[test]
fn quiet_days_do_not_build_up_a_large_allowance() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 100 * M, 10 * M);
    let mut msg = update_risk(risk_atom());
    if let ExecuteMsg::UpdateConfig { risk, max_up_bps, .. } = &mut msg {
        *risk = None;
        *max_up_bps = Some(50);
    }
    w.admin(msg).unwrap();
    w.later(300 * DAY);
    w.set_rate(1_080_000, M);
    blocked(w.borrow(&b, M, M), "rose");
    w.set_rate(1_060_000, M);
    w.borrow(&b, M, M).unwrap();
}

#[test]
fn only_the_keeper_books_a_loss() {
    let mut w = World::new(USDC);
    let (s, b) = w.position_open(1000 * M, 100 * M, 50 * M);
    w.later(700);
    let (anyone, keeper) = (w.user("anyone"), w.keeper.clone());
    let before = w.supplier(&s).value;
    // 50 against 50.9: not even the smallest bonus of 2% is there
    for amount in [M, 25 * M, 100 * M] {
        assert_eq!(w.liquidate(&anyone, &b, amount, 509_000).unwrap_err(), ContractError::KeeperOnly {});
    }
    assert_eq!(w.via_swap(&anyone, &b, 0, 509_000).unwrap_err(), ContractError::KeeperOnly {});
    assert_eq!(w.supplier(&s).value, before);
    // while the collateral covers the debt and the bonus anybody may, and nobody loses
    w.liquidate(&anyone, &b, 25 * M, 520_000).unwrap();
    assert_eq!(w.market().bad_debt.u128(), 0);
    // under water again: only the keeper, who may book what is not covered
    assert_eq!(w.liquidate(&anyone, &b, 25 * M, 300_000).unwrap_err(), ContractError::KeeperOnly {});
    w.liquidate(&keeper, &b, 100 * M, 300_000).unwrap();
    assert!(!w.market().bad_debt.is_zero());
}

#[test]
fn the_liquidation_window_can_be_changed() {
    let mut w = World::new(USDC);
    let limits = |age, liq| ExecuteMsg::UpdateConfig {
        treasury: None,
        keeper: None,
        risk: None,
        rates: None,
        max_up_bps: None,
        max_down_bps: None,
        swap: None,
        oracle_limits: Some(OracleLimits {
            max_age_secs: age,
            liq_max_age_secs: liq,
            max_spread_bps: 100,
            jump_bps: 2000,
            jump_window_secs: 600,
        }),
    };
    for (age, liq) in [(90, 45), (20, 20)] {
        w.admin(limits(age, liq)).unwrap();
        let c: crate::state::Config = from_json(query(w.deps.as_ref(), w.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
        let o = c.oracle.unwrap();
        assert_eq!((o.max_age_secs, o.liq_max_age_secs), (age, liq));
    }
}

#[test]
fn poking_keeps_a_quiet_market_open() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 100 * M, 10 * M);
    let anyone = w.user("anyone");
    // 0.04% a day for half a year without a single loan
    let mut rate = M;
    for day in 1..=180 {
        w.later(DAY);
        rate += rate * 4 / 10_000;
        w.set_rate(rate, M);
        if day % 7 == 0 {
            w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }).unwrap();
        }
    }
    w.borrow(&b, M, M).unwrap();
    // a jump is not accepted by poking either
    w.set_rate(rate * 12 / 10, M);
    w.later(DAY);
    blocked(w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }), "rose");
    assert!(w.run(&anyone, &[coin(1, ATOM)], ExecuteMsg::Poke { prices: None }).is_err());
}

#[test]
fn slashes_in_steps_never_stop_liquidations() {
    let mut w = World::new(ATOM);
    let (_, b) = w.position_open(100 * M, 100 * M, 75 * M);
    let (keeper, anyone) = (w.keeper.clone(), w.user("anyone"));
    let mut rate = M;
    // 5%, 2.5%, 3% and 3% again: together far more than max_down of 6%
    for bps in [500, 250, 300, 300] {
        w.later(2 * DAY);
        rate -= rate * bps / 10_000;
        w.set_rate(rate, M);
        w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }).unwrap();
        assert_eq!(w.market().liquidation_blocked, None);
    }
    w.liquidate(&keeper, &b, 10 * M, M).unwrap();
    // no new risk until the admin has looked
    blocked(w.borrow(&b, M, M), "far below");
    assert_eq!(w.market().rate_mark.num.u128(), M);
    w.admin(ExecuteMsg::AcceptRate {}).unwrap();
    assert_eq!(w.market().borrow_blocked, None);
}

#[test]
fn poke_remembers_nothing_during_a_pause() {
    let mut w = World::new(ATOM);
    let anyone = w.user("anyone");
    w.deps.querier.pause = Some("all".into());
    blocked(w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }), "hub is paused");
    w.deps.querier.pause = None;
    w.admin(ExecuteMsg::Pause { mode: PauseMode::Full }).unwrap();
    blocked(w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }), "paused");
}

#[test]
fn falls_close_together_or_during_a_hub_pause_do_not_add_up() {
    // two falls of 3.5% within one day, and two with the hub paused in between
    for (gap, paused) in [(DAY / 2, false), (2 * DAY, true)] {
        let mut w = World::new(ATOM);
        let anyone = w.user("anyone");
        w.later(2 * DAY);
        w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }).unwrap();
        if paused {
            w.deps.querier.pause = Some("all".into());
        }
        w.set_rate(965_000, M);
        w.later(3600);
        w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }).unwrap();
        w.later(gap);
        w.set_rate(931_000, M);
        assert_eq!(w.market().liquidation_blocked, None, "{paused}");
        w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }).unwrap();
        assert_eq!(w.market().rate_mark.anchor_num.u128(), 931_000);
        assert_eq!(w.market().rate_mark.num.u128(), M, "the high stays");
        // during a pause nothing goes up
        if paused {
            w.set_rate(932_000, M);
            w.later(2 * DAY);
            blocked(w.run(&anyone, &[], ExecuteMsg::Poke { prices: None }), "hub is paused");
        }
    }
}

// ---------------------------------------------------------------- oracle

fn price_error(r: Result<Response, ContractError>, text: &str) {
    match r {
        Err(ContractError::BadPrice { reason }) => assert!(reason.contains(text), "{reason}"),
        other => panic!("expected a price error about {text}, got {other:?}"),
    }
}

fn borrow_with(w: &mut World, who: &Addr, prices: Vec<SignedPrice>) -> Result<Response, ContractError> {
    w.run(who, &[], ExecuteMsg::Borrow { amount: (10 * M).into(), prices: Some(prices) })
}

#[test]
fn signed_prices() {
    let mut w = World::new(USDC);
    let (_, b) = w.position_open(1000 * M, 400 * M, 10 * M);
    w.later(700);
    let now = w.env.block.time.seconds();
    let me = w.env.contract.address.clone();
    let p = ONE;

    price_error(borrow_with(&mut w, &b, vec![]), "number");
    let one = vec![w.sign(0, p)];
    price_error(borrow_with(&mut w, &b, one), "number");
    let twice = vec![w.sign(0, p), w.sign(0, p)];
    price_error(borrow_with(&mut w, &b, twice), "twice");
    let old = vec![w.sign_at(0, p, now - 61, &me), w.sign(1, p)];
    price_error(borrow_with(&mut w, &b, old), "old");
    let future = vec![w.sign_at(0, p, now + 16, &me), w.sign(1, p)];
    price_error(borrow_with(&mut w, &b, future), "old");
    let elsewhere = vec![w.sign_at(0, p, now, &w.user("other-market")), w.sign(1, p)];
    price_error(borrow_with(&mut w, &b, elsewhere), "signature");
    let mut changed = vec![w.sign(0, p), w.sign(1, p)];
    changed[0].price = (p + 1).into();
    price_error(borrow_with(&mut w, &b, changed), "signature");
    let mut unknown = vec![w.sign(0, p), w.sign(1, p)];
    unknown[1].signer = 7;
    price_error(borrow_with(&mut w, &b, unknown), "unknown");
    let mut swapped = vec![w.sign(0, p), w.sign(1, p)];
    swapped[1].signer = 2;
    price_error(borrow_with(&mut w, &b, swapped), "signature");
    let apart = vec![w.sign(0, p), w.sign(1, p * 102 / 100)];
    price_error(borrow_with(&mut w, &b, apart), "apart");
    let zero = vec![w.sign(0, 0), w.sign(1, p)];
    price_error(borrow_with(&mut w, &b, zero), "zero");

    // a signature still good for borrowing is too old to liquidate with
    let keeper = w.keeper.clone();
    let aged = vec![w.sign_at(0, p, now - 31, &me), w.sign_at(1, p, now - 31, &me)];
    let msg = ExecuteMsg::Liquidate { borrower: b.to_string(), min_collateral: Uint128::zero(), prices: Some(aged) };
    price_error(w.run(&keeper, &[coin(10 * M, USDC)], msg), "old");

    // with three, one wild signer changes nothing: the median is used
    let three = vec![w.sign(0, p), w.sign(1, p), w.sign(2, p * 100)];
    borrow_with(&mut w, &b, three).unwrap();
    assert_eq!(PRICE_MARK.load(&w.deps.storage).unwrap().price.u128(), p);
    // an older price cannot follow a newer one
    let older = vec![w.sign_at(0, p, now - 5, &me), w.sign_at(1, p, now - 5, &me)];
    price_error(borrow_with(&mut w, &b, older), "older");

    let mut a = World::new(ATOM);
    let (_, b2) = a.position_open(100 * M, 100 * M, 10 * M);
    let any = vec![a.sign(0, p)];
    price_error(borrow_with(&mut a, &b2, any), "no prices");
}

#[test]
fn a_price_jump_stops_borrowing_but_not_liquidation() {
    let mut w = World::new(USDC);
    let (_, b) = w.position_open(1000 * M, 200 * M, 100 * M);
    w.later(60);
    blocked(w.borrow(&b, 10 * M, 1_200_000), "too fast");
    let keeper = w.keeper.clone();
    // down 30% within the window: borrowing and withdrawal stop, liquidation works
    blocked(w.take_back(&b, 1, 700_000), "too fast");
    w.liquidate(&keeper, &b, 50 * M, 700_000).unwrap();
    // waiting does not lift the guard, and a liquidation does not move its anchor
    w.later(600);
    w.collateral(&b, 200 * M).unwrap();
    blocked(w.borrow(&b, 10 * M, 700_000), "too fast");
    w.liquidate(&keeper, &b, M, 700_000).ok();
    assert_eq!(anchor(&w), M);
    poke_price(&mut w, 700_000).unwrap();
    assert_eq!(anchor(&w), 850_000);
    // 18% below the new anchor: one more step, a window later
    poke_price(&mut w, 700_000).unwrap();
    assert_eq!(anchor(&w), 850_000);
    w.later(600);
    poke_price(&mut w, 700_000).unwrap();
    assert_eq!(anchor(&w), 722_500);
    w.borrow(&b, 10 * M, 700_000).unwrap();
}

fn anchor(w: &World) -> u128 {
    w.market().price_mark.unwrap().anchor_price.u128() / (ONE / M)
}

fn poke_price(w: &mut World, millionths: u128) -> Result<Response, ContractError> {
    let (anyone, prices) = (w.user("anyone"), w.prices(millionths));
    w.run(&anyone, &[], ExecuteMsg::Poke { prices })
}

#[test]
fn a_quiet_market_does_not_take_any_price() {
    let mut w = World::new(USDC);
    let (_, b) = w.position_open(1000 * M, 200 * M, 10 * M);
    for quiet in [600, 3600, 30 * DAY] {
        w.later(quiet);
        blocked(w.borrow(&b, 900 * M, 100 * M), "too fast");
        blocked(w.take_back(&b, 150 * M, 100 * M), "too fast");
        blocked(w.borrow(&b, M, 1_150_001), "too fast");
    }
    // a forged price walks the anchor by one step a window, no more
    poke_price(&mut w, 100 * M).unwrap();
    assert_eq!(anchor(&w), 1_150_000);
    blocked(w.borrow(&b, 900 * M, 100 * M), "too fast");
    // within the step the anchor follows the price
    w.later(600);
    w.borrow(&b, M, 1_100_000).unwrap();
    assert_eq!(anchor(&w), 1_100_000);
}

#[test]
fn poking_a_price_during_pauses() {
    let mut w = World::new(USDC);
    w.position_open(1000 * M, 200 * M, 10 * M);
    // the price has its own guard: a paused hub does not stop it
    w.later(600);
    w.deps.querier.pause = Some("all".into());
    poke_price(&mut w, 2 * M).unwrap();
    assert_eq!(anchor(&w), 1_150_000);
    // a fully paused market takes none
    w.deps.querier.pause = None;
    w.admin(ExecuteMsg::Pause { mode: PauseMode::Full }).unwrap();
    w.later(600);
    blocked(poke_price(&mut w, 2 * M), "paused");
    assert_eq!(anchor(&w), 1_150_000);

    let mut a = World::new(ATOM);
    let (anyone, signed) = (a.user("anyone"), vec![a.sign(0, ONE), a.sign(1, ONE)]);
    price_error(a.run(&anyone, &[], ExecuteMsg::Poke { prices: Some(signed) }), "no prices");
}

#[test]
fn new_signers_wait_a_week() {
    let mut w = World::new(USDC);
    let (_, b) = w.position_open(1000 * M, 400 * M, 10 * M);
    let new: Vec<SigningKey> = vec![key(4), key(5), key(6)];
    w.admin(ExecuteMsg::SetSigners { signers: new.iter().map(public).collect(), threshold: 2 }).unwrap();
    assert!(w.market().pending_signers.is_some());
    w.later(60);
    w.borrow(&b, 10 * M, M).unwrap();
    w.later(CHANGE_DELAY_SECS);
    price_error(w.borrow(&b, 10 * M, M), "signature");
    w.keys = new;
    w.borrow(&b, 10 * M, M).unwrap();

    // the other limits change at once, within bounds
    let limits = |age| {
        let mut msg = update_risk(risk_usdc());
        if let ExecuteMsg::UpdateConfig { risk, oracle_limits, .. } = &mut msg {
            *risk = None;
            *oracle_limits = Some(OracleLimits {
                max_age_secs: age,
                liq_max_age_secs: 30,
                max_spread_bps: 100,
                jump_bps: 1500,
                jump_window_secs: 600,
            });
        }
        msg
    };
    assert!(w.admin(limits(181)).is_err());
    assert!(w.admin(limits(29)).is_err(), "liquidation may not look further back than borrowing");
    w.admin(limits(120)).unwrap();
    assert_eq!(CONFIG.load(&w.deps.storage).unwrap().oracle.unwrap().max_age_secs, 120);

    let mut a = World::new(ATOM);
    assert!(a.admin(limits(120)).is_err());
    let signers = vec![public(&key(1)), public(&key(2))];
    assert!(a.admin(ExecuteMsg::SetSigners { signers, threshold: 2 }).is_err());
}

// ---------------------------------------------------------------- arithmetic

#[test]
fn rate_curve() {
    let m = RateModel { base_bps: 200, optimal_util_bps: 8000, optimal_bps: 1000, max_bps: 6000 };
    for (u, rate) in [(0, 200), (4000, 600), (8000, 1000), (9000, 3500), (10_000, 6000)] {
        assert_eq!(math::borrow_rate(&m, u), rate);
    }
    let u = |c: u128, d: u128, r: u128| math::utilization(c.into(), d.into(), r.into());
    assert_eq!(u(0, 0, 0), 0);
    assert_eq!(u(0, 10, 5), 10_000);
    assert_eq!(u(50, 50, 0), 5000);
}

// ---------------------------------------------------------------- any coin as collateral

#[test]
fn a_coin_as_collateral_needs_an_oracle_and_has_to_exist() {
    for denom in [ATOM, USDC] {
        let mut w = World::new_coin(denom);
        let admin = w.admin.clone();
        let cfg: Config = from_json(query(w.deps.as_ref(), w.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
        assert_eq!((cfg.hub, cfg.collateral_denom.as_str()), (None, BTC));
        let try_init = |w: &mut World, change: &dyn Fn(&mut InstantiateMsg)| {
            let mut msg = w.init_msg();
            change(&mut msg);
            instantiate(w.deps.as_mut(), w.env.clone(), message_info(&admin, &[]), msg)
        };
        assert!(try_init(&mut w, &|m| m.oracle = None).is_err());
        assert!(try_init(&mut w, &|m| m.collateral = Collateral::Coin { denom: "ibc/nothing".into() }).is_err());
        assert!(try_init(&mut w, &|m| m.collateral = Collateral::Coin { denom: m.debt_denom.clone() }).is_err());
        assert!(try_init(&mut w, &|_| {}).is_ok());
    }
}

#[test]
fn a_coin_is_valued_by_the_oracle_alone() {
    let mut w = World::new_coin(ATOM);
    let (s, b) = (w.user("supplier"), w.user("borrower"));
    w.supply(&s, 1000 * M).unwrap();
    w.collateral(&b, 100 * M).unwrap();
    // at 2 ATOM per coin 100 coins are worth 200 ATOM
    assert_eq!(w.borrow(&b, 151 * M, 2 * M).unwrap_err(), ContractError::LtvTooHigh {});
    w.borrow(&b, 150 * M, 2 * M).unwrap();
    assert_eq!(w.position(&b).value.unwrap().u128(), 200 * M);
    let market = w.market();
    assert_eq!((market.rate_num, market.rate_den), (Uint128::one(), Uint128::one()));
    assert_eq!((market.borrow_blocked, market.liquidation_blocked), (None, None));
    let keeper = w.keeper.clone();
    assert_eq!(w.liquidate(&keeper, &b, 10 * M, 2 * M).unwrap_err(), ContractError::Healthy {});
    // the price falls to 1.7: 150 of 170 is above the 85% threshold
    w.later(601);
    w.liquidate(&keeper, &b, 10 * M, 1_700_000).unwrap();
    assert_eq!(w.balance(&keeper, BTC), 10 * M * 105 / 100 * 10 / 17);
    w.admin(ExecuteMsg::AcceptRate {}).unwrap();
    w.run(&keeper, &[], ExecuteMsg::Poke { prices: None }).unwrap();
    w.repay(&b, 200 * M).unwrap();
    let left = w.position(&b).collateral.u128();
    w.take_back(&b, left, M).unwrap();
    assert_eq!(w.balance(&b, BTC), left);
    w.check_books(&[s, b]);
}

// ---------------------------------------------------------------- random histories

#[derive(Debug, Clone)]
enum Op {
    Supply(usize, u128),
    Withdraw(usize, u16),
    Collateral(usize, u128),
    TakeBack(usize, u16),
    Borrow(usize, u128),
    /// Borrow everything the limit allows, so that liquidations happen.
    BorrowMax(usize),
    Repay(usize, u128),
    Liquidate(bool, usize, u128),
    ViaSwap(usize, u32),
    Wait(u32),
    Price(u32),
    Slash(u16),
    Collect,
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        (0..4usize, 1..200 * M).prop_map(|(u, a)| Op::Supply(u, a)),
        (0..4usize, 1..=10_000u16).prop_map(|(u, a)| Op::Withdraw(u, a)),
        (0..4usize, 1..200 * M).prop_map(|(u, a)| Op::Collateral(u, a)),
        (0..4usize, 1..=10_000u16).prop_map(|(u, a)| Op::TakeBack(u, a)),
        (0..4usize, 1..100 * M).prop_map(|(u, a)| Op::Borrow(u, a)),
        (0..4usize).prop_map(Op::BorrowMax),
        (0..4usize).prop_map(Op::BorrowMax),
        (0..4usize, 1..100 * M).prop_map(|(u, a)| Op::Repay(u, a)),
        (any::<bool>(), 0..4usize, 1..200 * M).prop_map(|(k, u, a)| Op::Liquidate(k, u, a)),
        (0..4usize, 400_000..1_500_000u32).prop_map(|(u, p)| Op::ViaSwap(u, p)),
        (1..60 * 86_400u32).prop_map(Op::Wait),
        (300_000..2_000_000u32).prop_map(Op::Price),
        (1..1500u16).prop_map(Op::Slash),
        Just(Op::Collect),
    ]
}

fn history(denom: &'static str, token: &'static str, ops: Vec<Op>) {
    let mut w = World::with(denom, token);
    let users: Vec<Addr> = (0..4).map(|i| w.user(&format!("u{i}"))).collect();
    w.supply(&users[0], 500 * M).unwrap();
    for u in &users[1..] {
        w.collateral(u, 100 * M).unwrap();
        w.borrow(u, 40 * M, M).unwrap();
    }
    let mut price = M;
    for o in ops {
        let before = w.share_price();
        let written_off = w.market().bad_debt;
        let by_keeper = matches!(o, Op::Liquidate(true, ..) | Op::ViaSwap(..));
        let target = match o {
            Op::Liquidate(_, u, _) | Op::ViaSwap(u, _) => Some(w.position(&users[u])),
            _ => None,
        };
        // every price is a fresh one, outside the jump window of the last
        if denom == USDC {
            w.later(601);
        }
        let result = match o.clone() {
            Op::Supply(u, a) => w.supply(&users[u], a),
            Op::Withdraw(u, part) => {
                let have = w.supplier(&users[u]).shares.u128();
                w.withdraw(&users[u], have * u128::from(part) / 10_000)
            }
            Op::Collateral(u, a) => w.collateral(&users[u], a),
            Op::TakeBack(u, part) => {
                let have = w.position(&users[u]).collateral.u128();
                w.take_back(&users[u], have * u128::from(part) / 10_000, price)
            }
            Op::Borrow(u, a) => w.borrow(&users[u], a, price),
            Op::BorrowMax(u) => {
                let p = w.position(&users[u]);
                let (quoted, max) = if denom == USDC { (price, 5000) } else { (M, 7500) };
                let value = p.collateral.u128() * w.deps.querier.value / w.deps.querier.supply * quoted / M;
                let room = (value * max / 10_000).saturating_sub(p.debt.u128() + 2);
                w.borrow(&users[u], room.min(w.market().cash.u128()), price)
            }
            Op::Repay(u, a) => w.repay(&users[u], a),
            Op::Liquidate(keeper, u, a) => {
                let who = if keeper { w.keeper.clone() } else { w.user("stranger") };
                w.liquidate(&who, &users[u], a, price)
            }
            Op::ViaSwap(u, swap) => {
                w.swap_price = u128::from(swap);
                let who = w.keeper.clone();
                w.via_swap(&who, &users[u], 0, price)
            }
            Op::Wait(s) => {
                w.later(s.into());
                continue;
            }
            Op::Price(p) => {
                price = p.into();
                continue;
            }
            // a coin priced by the oracle has no hub to be slashed
            Op::Slash(_) if token != LIATOM => continue,
            Op::Slash(bps) => {
                let value = w.deps.querier.value * u128::from(10_000 - bps) / 10_000;
                w.deps.querier.value = value.max(1000);
                let _ = w.admin(ExecuteMsg::AcceptRate {});
                continue;
            }
            Op::Collect => {
                let who = w.user("stranger");
                w.run(&who, &[], ExecuteMsg::CollectReserves {})
            }
        };
        w.check_books(&users);
        if w.market().bad_debt > written_off {
            let p = target.expect("only a liquidation writes debt off");
            assert!(by_keeper, "{o:?}: a stranger booked a loss");
            let (quoted, min_bonus) = if denom == USDC { (price, 10_200) } else { (M, 10_100) };
            let quote = math::Quote {
                num: w.deps.querier.value.into(),
                den: w.deps.querier.supply.into(),
                price: (quoted * (ONE / M)).into(),
            };
            let value = quote.value(p.collateral).unwrap();
            assert!(math::greater(&[p.debt.u128(), min_bonus], &[value.u128(), 10_000]), "{o:?}: {p:?} {value}");
        }
        let after = w.share_price();
        if w.market().bad_debt == written_off && before.1 > 0 {
            // the value of a share never goes down (interest between the two looks included)
            assert!(
                math::greater(&[after.0, before.1], &[before.0, after.1]) || after.0 * before.1 == before.0 * after.1,
                "{o:?}: {before:?} -> {after:?}"
            );
        }
        if result.is_ok() {
            if let Op::Borrow(u, _) | Op::BorrowMax(u) | Op::TakeBack(u, _) = o {
                let p = w.position(&users[u]);
                if !p.debt.is_zero() {
                    let quoted = if denom == USDC { price } else { M };
                    let quote = math::Quote {
                        num: w.deps.querier.value.into(),
                        den: w.deps.querier.supply.into(),
                        price: (quoted * (ONE / M)).into(),
                    };
                    let max = if denom == USDC { 5000 } else { 7500 };
                    assert!(!quote.above(p.debt, p.collateral, max).unwrap(), "{o:?}: {p:?}");
                }
            }
        }
    }
}

proptest! {
    #[test]
    fn histories_atom(ops in prop::collection::vec(op(), 1..60)) {
        history(ATOM, LIATOM, ops);
    }

    #[test]
    fn histories_usdc(ops in prop::collection::vec(op(), 1..60)) {
        history(USDC, LIATOM, ops);
    }

    #[test]
    fn histories_coin(ops in prop::collection::vec(op(), 1..60)) {
        history(USDC, BTC, ops);
    }

    /// While the debt is covered with the bonus, liquidating lowers the loan-to-value.
    #[test]
    fn liquidation_heals(locked in 100..500u128, price in 541_000..769_000u128, part in 1..=10_000u128) {
        let mut w = World::new(USDC);
        let (_, b) = w.position_open(1000 * M, locked * M, locked * M / 2);
        w.later(700);
        let debt = w.position(&b).debt.u128();
        let value = locked * price;
        prop_assume!(debt * 10_000 > value * 6500);
        prop_assume!(debt * 10_800 <= value * 10_000);
        let ltv = |p: &PositionResponse| (p.debt.u128(), p.collateral.u128());
        let before = ltv(&w.position(&b));
        let keeper = w.keeper.clone();
        if w.liquidate(&keeper, &b, (debt * part / 10_000).max(1), price).is_ok() {
            let after = ltv(&w.position(&b));
            // debt / collateral did not grow (up to a unit of rounding)
            prop_assert!(after.0.saturating_sub(1) * before.1 <= before.0 * after.1, "{before:?} -> {after:?}");
        }
    }
}
