use std::collections::BTreeMap;

use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env, MockApi, MockQuerier, MockStorage};
use cosmwasm_std::{
    coin, from_json, Addr, BankMsg, Coin, CosmosMsg, Env, OwnedDeps, Response, Uint128, Uint512,
};
use proptest::prelude::*;

use crate::contract::{execute, instantiate, migrate, query};
use crate::error::ContractError;
use crate::math;
use crate::msg::*;
use crate::state::{Config, Oracle, Reserves, CONTRACT_INFO, CONTRACT_NAME, MINIMUM_SHARES, PRICE_SCALE};

const A: &str = "uatom";
const B: &str = "ibc/usdc";
const M: u128 = 1_000_000;

struct World {
    deps: OwnedDeps<MockStorage, MockApi, MockQuerier>,
    env: Env,
    admin: Addr,
    treasury: Addr,
    /// (address, denom) -> balance, for the pool and the users
    bank: BTreeMap<(Addr, String), u128>,
}

const C: &str = "factory/x/token";
const FEE_DENOM: &str = "uatom";

fn pool_update(
    pool_id: u64,
    fee_bps: Option<u16>,
    protocol_share_bps: Option<u16>,
    max0: Option<u128>,
    max1: Option<u128>,
) -> ExecuteMsg {
    ExecuteMsg::UpdatePool {
        pool_id,
        fee_bps,
        protocol_share_bps,
        max_reserve0: max0.map(Uint128::new),
        max_reserve1: max1.map(Uint128::new),
    }
}

fn open_creation(fee: u128) -> ExecuteMsg {
    ExecuteMsg::UpdateConfig {
        treasury: None,
        public_creation: Some(true),
        creation_fee: Some(coin(fee, FEE_DENOM)),
        fee_tiers: None,
        protocol_share_bps: None,
    }
}

fn create(denom0: &str, denom1: &str, fee_bps: u16) -> ExecuteMsg {
    ExecuteMsg::CreatePool { denom0: denom0.into(), denom1: denom1.into(), fee_bps }
}

impl World {
    fn new() -> World {
        let mut deps = mock_dependencies();
        // the denoms exist: somebody holds them
        let holder = deps.api.addr_make("holder");
        deps.querier.bank.update_balance(holder, vec![coin(M, A), coin(M, B), coin(M, C)]);
        let admin = deps.api.addr_make("admin");
        let treasury = deps.api.addr_make("treasury");
        let mut w = World { deps, env: mock_env(), admin: admin.clone(), treasury: treasury.clone(), bank: BTreeMap::new() };
        let msg = InstantiateMsg {
            admin: admin.to_string(),
            treasury: treasury.to_string(),
            creation_fee: coin(100 * M, FEE_DENOM),
            fee_tiers: vec![5, 30, 100],
            protocol_share_bps: 1000,
        };
        instantiate(w.deps.as_mut(), w.env.clone(), message_info(&admin, &[]), msg).unwrap();
        w.run(&admin, &[], create(A, B, 30)).unwrap(); // pool 1
        w
    }

    fn user(&self, name: &str) -> Addr {
        self.deps.api.addr_make(name)
    }

    fn balance(&self, who: &Addr, denom: &str) -> u128 {
        self.bank.get(&(who.clone(), denom.to_string())).copied().unwrap_or(0)
    }

    /// Runs a message and, if it succeeds, moves the coins. Users' balances count only what they receive.
    fn run(&mut self, who: &Addr, funds: &[Coin], msg: ExecuteMsg) -> Result<Response, ContractError> {
        let res = execute(self.deps.as_mut(), self.env.clone(), message_info(who, funds), msg)?;
        let pool = self.env.contract.address.clone();
        for c in funds {
            *self.bank.entry((pool.clone(), c.denom.clone())).or_default() += c.amount.u128();
        }
        for m in &res.messages {
            let CosmosMsg::Bank(BankMsg::Send { to_address, amount }) = &m.msg else {
                panic!("unexpected message {m:?}")
            };
            for c in amount {
                assert!(!c.amount.is_zero());
                let from = self.bank.entry((pool.clone(), c.denom.clone())).or_default();
                *from = from.checked_sub(c.amount.u128()).expect("the pool pays more than it holds");
                *self.bank.entry((Addr::unchecked(to_address), c.denom.clone())).or_default() += c.amount.u128();
            }
        }
        Ok(res)
    }

    fn add(&mut self, who: &Addr, a: u128, b: u128) -> Result<Response, ContractError> {
        let funds: Vec<Coin> = [coin(a, A), coin(b, B)].into_iter().filter(|c| !c.amount.is_zero()).collect();
        self.run(who, &funds, ExecuteMsg::AddLiquidity { pool_id: 1, min_shares: Uint128::zero() })
    }

    fn remove(&mut self, who: &Addr, shares: u128, receive: Receive) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::RemoveLiquidity {
            pool_id: 1,
            shares: shares.into(),
            receive,
            min0: Uint128::zero(),
            min1: Uint128::zero(),
        };
        self.run(who, &[], msg)
    }

    fn swap(&mut self, who: &Addr, amount: u128, denom: &str) -> Result<Response, ContractError> {
        self.route(who, amount, denom, &[1])
    }

    fn route(&mut self, who: &Addr, amount: u128, denom: &str, route: &[u64]) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::Swap { route: route.to_vec(), min_out: Uint128::zero(), receiver: None };
        self.run(who, &[coin(amount, denom)], msg)
    }

    fn ask<T: serde::de::DeserializeOwned>(&self, msg: QueryMsg) -> T {
        from_json(query(self.deps.as_ref(), self.env.clone(), msg).unwrap()).unwrap()
    }

    fn pool_n(&self, pool_id: u64) -> Reserves {
        self.ask::<PoolResponse>(QueryMsg::Pool { pool_id }).reserves
    }

    fn pool(&self) -> Reserves {
        self.pool_n(1)
    }

    fn shares(&self, who: &Addr) -> u128 {
        self.ask::<Uint128>(QueryMsg::Shares { pool_id: 1, address: who.to_string() }).u128()
    }

    /// The balance covers the reserves of all pools together.
    fn check(&self) {
        let all: Vec<PoolResponse> = self.ask(QueryMsg::Pools { start_after: None, limit: None });
        let mut need: BTreeMap<String, u128> = BTreeMap::new();
        for p in all {
            *need.entry(p.pool.denom0).or_default() += p.reserves.reserve0.u128();
            *need.entry(p.pool.denom1).or_default() += p.reserves.reserve1.u128();
        }
        for (denom, amount) in need {
            assert!(self.balance(&self.env.contract.address, &denom) >= amount, "{denom} not covered");
        }
    }
}

/// 100 of each from `lp`.
fn seeded() -> (World, Addr, Addr) {
    let mut w = World::new();
    let lp = w.admin.clone(); // the creator of pool 1
    let trader = w.user("trader");
    w.add(&lp, 100 * M, 100 * M).unwrap();
    (w, lp, trader)
}

#[test]
fn first_deposit() {
    let mut w = World::new();
    let lp = w.admin.clone();
    assert!(matches!(w.add(&lp, 100 * M, 0), Err(ContractError::FirstDepositTooSmall { .. })));
    assert!(matches!(w.add(&lp, 100 * M, 9 * M), Err(ContractError::FirstDepositTooSmall { .. })));
    assert_eq!(w.swap(&lp, M, A).unwrap_err(), ContractError::NoLiquidity {});
    w.add(&lp, 400 * M, 100 * M).unwrap();
    assert_eq!(w.pool().total_shares.u128(), 200 * M);
    assert_eq!(w.shares(&lp), 200 * M - MINIMUM_SHARES.u128());
    let shares = w.shares(&lp);
    assert!(matches!(w.remove(&lp, shares + 1, Receive::Both), Err(ContractError::InsufficientShares { .. })));
    w.remove(&lp, shares, Receive::Both).unwrap();
    assert_eq!(w.pool().total_shares, MINIMUM_SHARES);
    w.check();
}

#[test]
fn swap_follows_the_constant_product_and_charges_both_ways() {
    for (from, to) in [(A, B), (B, A)] {
        let (mut w, _, t) = seeded();
        w.swap(&t, 10 * M, from).unwrap();
        // fee 0.3% = 30_000; 100e6 * 9_970_000 / 109_970_000
        assert_eq!(w.balance(&t, to), 9_066_108);
        assert_eq!(w.balance(&w.treasury.clone(), from), 3_000);
        let r = w.pool();
        let (rin, rout, fees) = if from == A { (r.reserve0, r.reserve1, r.fees0) } else { (r.reserve1, r.reserve0, r.fees1) };
        assert_eq!(rin.u128(), 110 * M - 3_000);
        assert_eq!(rout.u128(), 100 * M - 9_066_108);
        assert_eq!(fees.u128(), 30_000);
        w.check();
    }
}

#[test]
fn simulate_min_out_and_receiver() {
    let (mut w, _, t) = seeded();
    let other = w.user("other");
    let q: SwapResponse = w.ask(QueryMsg::Simulate { route: vec![1], denom: A.into(), amount: (10 * M).into() });
    let msg = |min: Uint128| ExecuteMsg::Swap { route: vec![1], min_out: min, receiver: Some(other.to_string()) };
    let err = w.run(&t, &[coin(10 * M, A)], msg(q.out.amount + Uint128::one()));
    assert!(matches!(err, Err(ContractError::Slippage { .. })));
    w.run(&t, &[coin(10 * M, A)], msg(q.out.amount)).unwrap();
    assert_eq!(w.balance(&other, B), q.out.amount.u128());
    assert_eq!(w.balance(&t, B), 0);
}

#[test]
fn wrong_funds_are_rejected() {
    let (mut w, lp, t) = seeded();
    assert!(matches!(w.swap(&t, M, "uosmo"), Err(ContractError::WrongFunds { .. })));
    let swap = ExecuteMsg::Swap { route: vec![1], min_out: Uint128::zero(), receiver: None };
    assert!(matches!(w.run(&t, &[coin(M, A), coin(M, B)], swap.clone()), Err(ContractError::WrongFunds { .. })));
    assert!(matches!(w.run(&t, &[], swap), Err(ContractError::WrongFunds { .. })));
    let remove = ExecuteMsg::RemoveLiquidity {
        pool_id: 1,
        shares: M.into(),
        receive: Receive::Both,
        min0: Uint128::zero(),
        min1: Uint128::zero(),
    };
    assert_eq!(w.run(&lp, &[coin(1, A)], remove).unwrap_err(), ContractError::UnexpectedFunds {});
}

#[test]
fn deposit_in_proportion_is_free_and_one_sided_pays_a_swap_fee() {
    let (mut w, _, t) = seeded();
    let add: AddResponse = w.ask(QueryMsg::SimulateAdd { pool_id: 1, amount0: (10 * M).into(), amount1: (10 * M).into() });
    assert_eq!((add.shares.u128(), add.fee0.u128(), add.fee1.u128()), (10 * M, 0, 0));
    let add: AddResponse = w.ask(QueryMsg::SimulateAdd { pool_id: 1, amount0: (10 * M).into(), amount1: Uint128::zero() });
    assert!(add.fee0.u128() > 14_000 && add.fee0.u128() < 15_000, "{}", add.fee0); // about half of 0.3% of 10
    assert!(add.shares.u128() < 5 * M && add.shares.u128() > 4_800_000);
    w.add(&t, 10 * M, 0).unwrap();
    assert_eq!(w.shares(&t), add.shares.u128());
    w.check();
}

#[test]
fn one_coin_removal_equals_removal_then_swap() {
    for receive in [Receive::Token0, Receive::Token1] {
        let build = || {
            let (mut w, lp, t) = seeded();
            w.swap(&t, 30 * M, A).unwrap();
            (w, lp)
        };
        let (mut one, lp) = build();
        one.remove(&lp, 20 * M, receive).unwrap();
        let (mut two, lp2) = build();
        two.remove(&lp2, 20 * M, Receive::Both).unwrap();
        let from = if receive == Receive::Token0 { B } else { A };
        let amount = two.balance(&lp2, from);
        two.swap(&lp2, amount, from).unwrap();
        // the mock does not debit what a user pays in
        *two.bank.get_mut(&(lp2.clone(), from.to_string())).unwrap() -= amount;
        assert_eq!(one.balance(&lp, A), two.balance(&lp2, A));
        assert_eq!(one.balance(&lp, B), two.balance(&lp2, B));
        assert_eq!(one.pool(), two.pool());
    }
}

#[test]
fn pause_closes_everything_but_the_two_coin_exit() {
    let (mut w, lp, t) = seeded();
    let admin = w.admin.clone();
    assert_eq!(w.run(&t, &[], ExecuteMsg::Pause { pool_id: None }).unwrap_err(), ContractError::Unauthorized {});
    w.run(&admin, &[], ExecuteMsg::Pause { pool_id: None }).unwrap();
    assert_eq!(w.swap(&t, M, A).unwrap_err(), ContractError::Paused {});
    assert_eq!(w.add(&t, M, M).unwrap_err(), ContractError::Paused {});
    assert_eq!(w.remove(&lp, M, Receive::Token0).unwrap_err(), ContractError::Paused {});
    assert_eq!(w.remove(&lp, M, Receive::Token1).unwrap_err(), ContractError::Paused {});
    w.remove(&lp, M, Receive::Both).unwrap();
    w.run(&admin, &[], ExecuteMsg::Unpause { pool_id: None }).unwrap();
    w.swap(&t, M, A).unwrap();
    w.check();
}

#[test]
fn caps_limit_deposits_not_swaps() {
    let (mut w, _, t) = seeded();
    let admin = w.admin.clone();
    w.run(&admin, &[], pool_update(1, None, None, Some(101 * M), Some(101 * M))).unwrap();
    assert!(matches!(w.add(&t, 2 * M, 2 * M), Err(ContractError::CapExceeded { .. })));
    w.add(&t, M, M).unwrap();
    w.swap(&t, 20 * M, A).unwrap();
    // the other reserve is below its cap, but a deposit may not push the full one further
    assert!(matches!(w.add(&t, M, M), Err(ContractError::CapExceeded { .. })));
}

#[test]
fn admin_rules_and_migration() {
    let (mut w, _, t) = seeded();
    let admin = w.admin.clone();
    for bad in [pool_update(1, Some(1001), None, None, None), pool_update(1, Some(0), None, None, None), pool_update(1, None, Some(2001), None, None)] {
        assert!(matches!(w.run(&admin, &[], bad), Err(ContractError::InvalidConfig { .. })));
    }
    w.run(&admin, &[], ExecuteMsg::ProposeAdmin { new_admin: t.to_string() }).unwrap();
    assert_eq!(w.run(&admin, &[], ExecuteMsg::AcceptAdmin {}).unwrap_err(), ContractError::Unauthorized {});
    w.run(&t, &[], ExecuteMsg::AcceptAdmin {}).unwrap();
    let cfg: Config = w.ask(QueryMsg::Config {});
    assert_eq!(cfg.admin, t);
    migrate(w.deps.as_mut(), w.env.clone(), MigrateMsg {}).unwrap();
}

#[test]
fn cumulative_price_gives_the_time_weighted_average() {
    let (mut w, _, t) = seeded();
    let start: Oracle = w.ask(QueryMsg::Observe { pool_id: 1 });
    w.env.block.time = w.env.block.time.plus_seconds(100); // price 1.0
    w.swap(&t, 100 * M, A).unwrap();
    let r = w.pool();
    w.env.block.time = w.env.block.time.plus_seconds(300); // new price
    let end: Oracle = w.ask(QueryMsg::Observe { pool_id: 1 });
    let sum = end.price0_cumulative - start.price0_cumulative;
    let after = r.reserve1.u128() * PRICE_SCALE / r.reserve0.u128();
    assert_eq!(sum.to_string(), (PRICE_SCALE * 100 + after * 300).to_string());
}

#[test]
fn coins_sent_directly_change_nothing() {
    let (mut w, _, _) = seeded();
    let ask = || QueryMsg::Simulate { route: vec![1], denom: A.into(), amount: (10 * M).into() };
    let before: SwapResponse = w.ask(ask());
    let pool = w.env.contract.address.clone();
    *w.bank.entry((pool, A.to_string())).or_default() += 1_000 * M;
    assert_eq!(before, w.ask(ask()));
}

#[test]
fn huge_amounts_do_not_overflow() {
    let mut w = World::new();
    let lp = w.admin.clone();
    let big = u128::MAX / 8;
    w.add(&lp, big, big).unwrap();
    w.swap(&lp, big, A).unwrap();
    w.add(&lp, big / 4, 0).unwrap();
    w.add(&lp, 0, big / 4).unwrap();
    let shares = w.shares(&lp);
    w.remove(&lp, shares / 2, Receive::Token0).unwrap();
    w.check();
}

#[test]
fn swap_part_balances_the_two_halves() {
    let x = Uint128::new(100 * M);
    let a = Uint128::new(10 * M);
    let s = math::swap_part(x, a, 30, 1000).unwrap();
    let q = math::quote(x, x, s, 30, 1000).unwrap();
    // what is left over what came out equals the reserves after the swap
    let left = (a - s).u128() as f64 / q.out.u128() as f64;
    let reserves = (x + s - q.protocol).u128() as f64 / (x - q.out).u128() as f64;
    assert!((left / reserves - 1.0).abs() < 1e-6, "{left} {reserves}");
}

#[test]
fn only_the_admin_creates_until_creation_is_opened() {
    let (mut w, _, t) = seeded();
    let admin = w.admin.clone();
    assert_eq!(w.run(&t, &[], create(A, B, 30)).unwrap_err(), ContractError::Unauthorized {});
    // the admin may pick any fee in bounds and several pools per pair
    w.run(&admin, &[], create(A, B, 7)).unwrap();
    assert!(matches!(w.run(&admin, &[], create(A, A, 30)), Err(ContractError::InvalidConfig { .. })));
    assert!(matches!(w.run(&admin, &[], create(A, "unope", 30)), Err(ContractError::UnknownDenom { .. })));
    assert!(matches!(w.run(&admin, &[], create(A, B, 1001)), Err(ContractError::InvalidConfig { .. })));
    assert_eq!(w.run(&admin, &[coin(1, A)], create(A, B, 30)).unwrap_err(), ContractError::UnexpectedFunds {});

    w.run(&admin, &[], open_creation(50 * M)).unwrap();
    let paid = [coin(50 * M, FEE_DENOM)];
    for wrong in [vec![], vec![coin(49 * M, FEE_DENOM)], vec![coin(50 * M, B)], vec![coin(51 * M, FEE_DENOM)]] {
        assert!(matches!(w.run(&t, &wrong, create(A, C, 30)), Err(ContractError::WrongFunds { .. })));
    }
    assert!(matches!(w.run(&t, &paid, create(A, C, 7)), Err(ContractError::InvalidConfig { .. })));
    w.run(&t, &paid, create(A, C, 100)).unwrap(); // pool 3
    assert_eq!(w.balance(&w.treasury.clone(), FEE_DENOM), 50 * M);
    let p: PoolResponse = w.ask(QueryMsg::Pool { pool_id: 3 });
    assert_eq!((p.pool.creator.clone(), p.pool.fee_bps, p.pool.protocol_share_bps), (Some(t.clone()), 100, 1000));

    // a free creation takes no coins
    w.run(&admin, &[], open_creation(0)).unwrap();
    w.run(&t, &[], create(B, C, 5)).unwrap();
    assert!(matches!(w.run(&t, &paid, create(B, C, 5)), Err(ContractError::WrongFunds { .. })));
    let page: Vec<PoolResponse> = w.ask(QueryMsg::Pools { start_after: Some(2), limit: Some(1) });
    assert_eq!(page.iter().map(|p| p.pool_id).collect::<Vec<_>>(), vec![3]);

    w.run(&admin, &[], ExecuteMsg::Pause { pool_id: None }).unwrap();
    assert_eq!(w.run(&t, &[], create(B, C, 5)).unwrap_err(), ContractError::Paused {});
}

#[test]
fn the_first_deposit_belongs_to_the_creator() {
    let (mut w, _, t) = seeded();
    let admin = w.admin.clone();
    let creator = w.user("creator");
    w.run(&admin, &[], open_creation(0)).unwrap();
    w.run(&creator, &[], create(A, C, 30)).unwrap();
    let add = ExecuteMsg::AddLiquidity { pool_id: 2, min_shares: Uint128::zero() };
    let funds = [coin(20 * M, A), coin(20 * M, C)];
    assert_eq!(w.run(&t, &funds, add.clone()).unwrap_err(), ContractError::Unauthorized {});
    w.run(&creator, &funds, add.clone()).unwrap();
    w.run(&t, &funds, add).unwrap();
    w.check();
}

/// Pool 1 is A/B, pool 2 is B/C, both 100 + 100.
fn two_pools() -> (World, Addr) {
    let (mut w, _, t) = seeded();
    let admin = w.admin.clone();
    w.run(&admin, &[], create(B, C, 100)).unwrap();
    let add = ExecuteMsg::AddLiquidity { pool_id: 2, min_shares: Uint128::zero() };
    w.run(&admin, &[coin(100 * M, B), coin(100 * M, C)], add).unwrap();
    (w, t)
}

#[test]
fn a_route_equals_the_swaps_one_by_one() {
    let (mut one, t) = two_pools();
    let q: SwapResponse = one.ask(QueryMsg::Simulate { route: vec![1, 2], denom: A.into(), amount: (10 * M).into() });
    one.route(&t, 10 * M, A, &[1, 2]).unwrap();
    assert_eq!(one.balance(&t, C), q.out.amount.u128());
    assert_eq!(one.balance(&t, B), 0);

    let (mut two, t2) = two_pools();
    two.route(&t2, 10 * M, A, &[1]).unwrap();
    let got = two.balance(&t2, B);
    two.route(&t2, got, B, &[2]).unwrap();
    assert_eq!(two.balance(&t2, C), q.out.amount.u128());
    assert_eq!(one.pool_n(1), two.pool_n(1));
    assert_eq!(one.pool_n(2), two.pool_n(2));
    // the protocol part of each step is paid in the coin of that step
    let treasury = one.treasury.clone();
    assert!(one.balance(&treasury, A) > 0 && one.balance(&treasury, B) > 0);
    one.check();
}

#[test]
fn bad_routes_and_paused_pools() {
    let (mut w, t) = two_pools();
    let admin = w.admin.clone();
    for route in [vec![], vec![1, 2, 1], vec![1, 1], vec![1, 2, 3, 4]] {
        assert_eq!(w.route(&t, M, A, &route).unwrap_err(), ContractError::BadRoute {}, "{route:?}");
    }
    assert_eq!(w.route(&t, M, A, &[9]).unwrap_err(), ContractError::NoSuchPool { pool_id: 9 });
    assert!(matches!(w.route(&t, M, A, &[2]), Err(ContractError::WrongFunds { .. })));
    w.run(&admin, &[], ExecuteMsg::Pause { pool_id: Some(2) }).unwrap();
    assert_eq!(w.route(&t, M, A, &[1, 2]).unwrap_err(), ContractError::Paused {});
    w.route(&t, M, A, &[1]).unwrap();
    w.run(&admin, &[], ExecuteMsg::Unpause { pool_id: Some(2) }).unwrap();
    w.route(&t, M, A, &[1, 2]).unwrap();
    w.run(&admin, &[], ExecuteMsg::Pause { pool_id: None }).unwrap();
    assert_eq!(w.route(&t, M, A, &[1]).unwrap_err(), ContractError::Paused {});
}

#[test]
fn an_emptied_pool_takes_nothing_until_it_starts_over() {
    let (mut w, lp, t) = seeded();
    let all = w.shares(&lp);
    // the last provider cannot sell into the dust that would remain
    assert_eq!(w.remove(&lp, all, Receive::Token0).unwrap_err(), ContractError::NoLiquidity {});
    w.remove(&lp, all, Receive::Both).unwrap();
    assert_eq!(w.swap(&t, 10 * M, A).unwrap_err(), ContractError::NoLiquidity {});
    assert_eq!(w.add(&t, 100 * M, 100 * M).unwrap_err(), ContractError::Unauthorized {});
    assert!(matches!(w.add(&lp, 100 * M, 0), Err(ContractError::FirstDepositTooSmall { .. })));
    // a new price; the dust goes to the new depositor
    let dust = w.pool();
    w.add(&lp, 100 * M, 400 * M).unwrap();
    let r = w.pool();
    assert_eq!(r.total_shares.u128(), 200 * M);
    assert_eq!(r.reserve0, dust.reserve0 + Uint128::new(100 * M));
    assert_eq!(r.reserve1, dust.reserve1 + Uint128::new(400 * M));
    w.add(&t, 10 * M, 0).unwrap();
    w.check();
}

/// A one-sided deposit far larger than the pool moves its price far, and the next trader takes the
/// difference. The contract cannot know the market: `min_shares` worked out from the price before the
/// deposit is what refuses it.
#[test]
fn min_shares_from_the_price_refuses_a_deposit_that_swamps_the_pool() {
    let (mut w, _, t) = seeded();
    let r = w.pool();
    let amount = 10_000 * M;
    // one-sided, small price impact: amount * shares / (2 * reserve)
    let fair = amount * r.total_shares.u128() / (2 * r.reserve0.u128());
    let msg = ExecuteMsg::AddLiquidity { pool_id: 1, min_shares: (fair * 99 / 100).into() };
    assert!(matches!(w.run(&t, &[coin(amount, A)], msg), Err(ContractError::Slippage { .. })));
}

#[test]
fn a_sale_too_small_to_return_anything_is_not_made() {
    let mut w = World::new();
    let lp = w.admin.clone();
    // one unit of A is worth 100 units of B, so a tiny share of the B side buys no A
    w.add(&lp, 10 * M, 1_000 * M).unwrap();
    let preview: RemoveResponse =
        w.ask(QueryMsg::SimulateRemove { pool_id: 1, shares: 5u128.into(), receive: Receive::Token0 });
    assert_eq!((preview.fee1.u128(), preview.amount1.is_zero()), (0, false));
}

#[test]
fn the_contract_cannot_receive_a_swap_and_statistics_cannot_stop_it() {
    let (mut w, _, t) = seeded();
    let own = w.env.contract.address.to_string();
    let msg = ExecuteMsg::Swap { route: vec![1], min_out: Uint128::zero(), receiver: Some(own) };
    assert_eq!(w.run(&t, &[coin(M, A)], msg).unwrap_err(), ContractError::BadReceiver {});
    let mut r = w.pool();
    r.volume0 = Uint128::MAX;
    r.fees0 = Uint128::MAX;
    crate::state::RESERVES.save(w.deps.as_mut().storage, 1, &r).unwrap();
    w.swap(&t, M, A).unwrap();
}

#[test]
fn the_right_to_start_a_pool_follows_the_admin_and_stays_out_of_others_pools() {
    let (mut w, lp, t) = seeded();
    let old = w.admin.clone();
    // a stranger's empty pool is not the admin's to seed
    w.run(&old, &[], open_creation(0)).unwrap();
    w.run(&t, &[], create(A, C, 30)).unwrap();
    let add = |pool_id| ExecuteMsg::AddLiquidity { pool_id, min_shares: Uint128::zero() };
    let funds = [coin(20 * M, A), coin(20 * M, C)];
    assert_eq!(w.run(&old, &funds, add(2)).unwrap_err(), ContractError::Unauthorized {});
    // after a change of admin the old key keeps nothing
    let new = w.user("new-admin");
    w.run(&old, &[], ExecuteMsg::ProposeAdmin { new_admin: new.to_string() }).unwrap();
    w.run(&new, &[], ExecuteMsg::AcceptAdmin {}).unwrap();
    let all = w.shares(&lp);
    w.remove(&lp, all, Receive::Both).unwrap();
    assert_eq!(w.add(&old, 10 * M, 10 * M).unwrap_err(), ContractError::Unauthorized {});
    w.add(&new, 10 * M, 10 * M).unwrap();
}

#[test]
fn migration_refuses_newer_and_unusual_versions() {
    let mut w = World::new();
    for (version, ok) in [("0.0.9", true), ("0.1.0", true), ("0.1.1", false), ("0.1.1-rc", false), ("0.1.0+x", false), ("1", false)] {
        let info = (CONTRACT_NAME.to_string(), version.to_string());
        CONTRACT_INFO.save(w.deps.as_mut().storage, &info).unwrap();
        assert_eq!(migrate(w.deps.as_mut(), w.env.clone(), MigrateMsg {}).is_ok(), ok, "{version}");
    }
}

// ---------------------------------------------------------------- properties

#[derive(Debug, Clone)]
enum Op {
    Add(usize, u128, u128),
    Remove(usize, u16, u8),
    Swap(usize, u128, bool),
}

fn amount() -> impl Strategy<Value = u128> {
    prop_oneof![1u128..1_000, 1u128..500 * M]
}

fn op() -> impl Strategy<Value = Op> {
    let user = 0..3usize;
    prop_oneof![
        (user.clone(), amount(), amount(), 0..3u8).prop_map(|(u, a, b, k)| match k {
            0 => Op::Add(u, a, 0),
            1 => Op::Add(u, 0, b),
            _ => Op::Add(u, a, b),
        }),
        (user.clone(), 1u16..=10_000, 0..3u8).prop_map(|(u, p, r)| Op::Remove(u, p, r)),
        (user, amount(), any::<bool>()).prop_map(|(u, a, side)| Op::Swap(u, a, side)),
    ]
}

/// True if sqrt(x*y)/shares did not fall from `before` to `after`.
fn share_value_kept(before: &Reserves, after: &Reserves) -> bool {
    let side = |r: &Reserves, s: &Reserves| {
        Uint512::from(r.reserve0) * Uint512::from(r.reserve1) * Uint512::from(s.total_shares) * Uint512::from(s.total_shares)
    };
    side(after, before) >= side(before, after)
}

proptest! {
    // `PROPTEST_CASES` raises the number of cases; impossible trades are skipped
    #![proptest_config(ProptestConfig { max_global_rejects: 1_000_000, ..ProptestConfig::default() })]

    #[test]
    fn share_value_never_falls(
        start0 in 10 * M..1_000 * M, start1 in 10 * M..1_000 * M, ops in prop::collection::vec(op(), 1..40),
    ) {
        let mut w = World::new();
        let users = [w.admin.clone(), w.user("b"), w.user("c")];
        w.add(&users[0], start0, start1).unwrap();
        for o in ops {
            let before = w.pool();
            let _ = match o {
                Op::Add(u, a, b) => w.add(&users[u], a, b),
                Op::Remove(u, part, r) => {
                    let shares = w.shares(&users[u]) * u128::from(part) / 10_000;
                    let receive = [Receive::Both, Receive::Token0, Receive::Token1][usize::from(r)];
                    w.remove(&users[u], shares, receive)
                }
                Op::Swap(u, a, side) => w.swap(&users[u], a, if side { A } else { B }),
            };
            // the ownerless shares of an emptied pool are not anybody's value
            if before.total_shares > MINIMUM_SHARES {
                prop_assert!(share_value_kept(&before, &w.pool()), "{before:?} -> {:?}", w.pool());
            }
            w.check();
        }
        for u in &users {
            let shares = w.shares(u);
            if shares > 0 {
                match w.remove(u, shares, Receive::Both) {
                    Ok(_) => prop_assert_eq!(w.shares(u), 0),
                    // only dust worth less than one unit of either coin cannot leave
                    Err(e) => {
                        let r = w.pool();
                        prop_assert_eq!(e, ContractError::ZeroAmount {});
                        prop_assert!(r.reserve0.u128() * shares < r.total_shares.u128());
                        prop_assert!(r.reserve1.u128() * shares < r.total_shares.u128());
                    }
                }
            }
        }
    }

    /// Deposit and immediate withdrawal in any form, with any fee settings, never ends ahead.
    #[test]
    fn round_trips_do_not_pay(
        fee in 5u16..=100, protocol in 0u16..=2000, moved in 1u128..300 * M,
        a in prop_oneof![Just(0u128), 1u128..500 * M], b in prop_oneof![Just(0u128), 1u128..500 * M],
        receive in 0..3usize,
    ) {
        prop_assume!(a + b > 0);
        let build = || {
            let (mut w, _, t) = seeded();
            let admin = w.admin.clone();
            w.run(&admin, &[], pool_update(1, Some(fee), Some(protocol), None, None)).unwrap();
            w.swap(&t, moved, A).unwrap();
            w
        };
        let mut w = build();
        let u = w.user("u");
        prop_assume!(w.add(&u, a, b).is_ok());
        let shares = w.shares(&u);
        let receive = [Receive::Both, Receive::Token0, Receive::Token1][receive];
        prop_assume!(w.remove(&u, shares, receive).is_ok());
        let (got_a, got_b) = (w.balance(&u, A), w.balance(&u, B));
        // not more of one coin without less of the other
        prop_assert!(got_a <= a || got_b < b, "{a},{b} -> {got_a},{got_b}");
        prop_assert!(got_b <= b || got_a < a, "{a},{b} -> {got_a},{got_b}");
        // and turning one coin into the other this way is no better than swapping (up to 1% of the fee)
        let trade = if got_a > a { Some((B, b - got_b, got_a - a)) } else if got_b > b { Some((A, a - got_a, got_b - b)) } else { None };
        if let Some((denom, paid, gained)) = trade {
            let direct: SwapResponse = build().ask(QueryMsg::Simulate { route: vec![1], denom: denom.into(), amount: paid.into() });
            let slack = direct.out.amount.u128() * u128::from(fee) / 1_000_000 + 2;
            prop_assert!(gained <= direct.out.amount.u128() + slack, "gained {gained} for {paid}, a swap gives {}", direct.out.amount);
        }
        w.check();
    }

    /// Routes through two pools that share a coin: neither pool loses value and the shared balance covers both.
    #[test]
    fn routes_keep_every_pool_whole(
        swaps in prop::collection::vec((amount(), any::<bool>()), 1..20),
    ) {
        let (mut w, t) = two_pools();
        for (a, forward) in swaps {
            let before = (w.pool_n(1), w.pool_n(2));
            let _ = if forward { w.route(&t, a, A, &[1, 2]) } else { w.route(&t, a, C, &[2, 1]) };
            prop_assert!(share_value_kept(&before.0, &w.pool_n(1)));
            prop_assert!(share_value_kept(&before.1, &w.pool_n(2)));
            w.check();
        }
    }

    /// A swap there and back loses the fees.
    #[test]
    fn swapping_back_does_not_pay(amount in 1u128..1_000 * M, from_a in any::<bool>()) {
        let (mut w, _, t) = seeded();
        let (from, to) = if from_a { (A, B) } else { (B, A) };
        prop_assume!(w.swap(&t, amount, from).is_ok());
        let got = w.balance(&t, to);
        prop_assume!(w.swap(&t, got, to).is_ok());
        prop_assert!(w.balance(&t, from) <= amount);
    }
}
