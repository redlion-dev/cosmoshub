use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env, MockApi, MockQuerier};
use cosmwasm_std::{
    coin, from_json, Addr, BankMsg, Coin, CosmosMsg, Env, MemoryStorage, Order, OwnedDeps,
    Response, Storage, Uint128, Uint256,
};
use serde::de::DeserializeOwned;

use crate::contract::{execute, instantiate, migrate, query};
use crate::error::ContractError;
use crate::math::sqrt_price_at_tick;
use crate::msg::{
    AddResponse, ExecuteMsg, InstantiateMsg, MigrateMsg, PositionResponse, QueryMsg, SwapResponse,
    TickResponse,
};
use crate::state::{
    FeeTier, Oracle, Pool, Position, CONFIG, CONTRACT_INFO, MAX_CROSSINGS, POOLS, POSITIONS, TICKS,
};

const ATOM: &str = "uatom";
const USDC: &str = "uusdc";
const OTHER: &str = "uother";

type Deps = OwnedDeps<MemoryStorage, MockApi, MockQuerier>;

struct World {
    deps: Deps,
    admin: Addr,
    treasury: Addr,
    alice: Addr,
    bob: Addr,
    /// Seconds since `mock_env`.
    later: u64,
}

fn u(v: u128) -> Uint128 {
    Uint128::new(v)
}

fn price(tick: i32) -> Uint256 {
    sqrt_price_at_tick(tick).unwrap()
}

/// What a response sends to `to`, per coin.
fn paid(res: &Response, to: &Addr, denom: &str) -> u128 {
    res.messages
        .iter()
        .filter_map(|m| match &m.msg {
            CosmosMsg::Bank(BankMsg::Send { to_address, amount }) if to_address == to.as_str() => {
                Some(
                    amount
                        .iter()
                        .filter(|c| c.denom == denom)
                        .map(|c| c.amount.u128())
                        .sum::<u128>(),
                )
            }
            _ => None,
        })
        .sum()
}

impl World {
    fn new() -> World {
        let mut deps = mock_dependencies();
        let api = deps.api;
        let [admin, treasury, alice, bob] =
            ["admin", "treasury", "alice", "bob"].map(|n| api.addr_make(n));
        deps.querier
            .bank
            .update_balance(&alice, vec![coin(1, ATOM), coin(1, USDC), coin(1, OTHER)]);
        let msg = InstantiateMsg {
            admin: admin.to_string(),
            treasury: treasury.to_string(),
            public_creation: true,
            creation_fee: coin(25_000_000, ATOM),
            fee_tiers: [(5, 10), (10, 20), (30, 60), (100, 200)]
                .map(|(fee_bps, tick_spacing)| FeeTier {
                    fee_bps,
                    tick_spacing,
                })
                .to_vec(),
            protocol_share_bps: 1_000,
            min_position: coin(1_000_000, ATOM),
        };
        instantiate(deps.as_mut(), mock_env(), message_info(&admin, &[]), msg).unwrap();
        World {
            deps,
            admin,
            treasury,
            alice,
            bob,
            later: 0,
        }
    }

    fn env(&self) -> Env {
        let mut env = mock_env();
        env.block.time = env.block.time.plus_seconds(self.later);
        env
    }

    /// With pool 1 ATOM/USDC at price one, 0.3%.
    fn with_pool() -> World {
        let mut w = World::new();
        let admin = w.admin.clone();
        w.create(&admin, &[], ATOM, USDC, 30, price(0)).unwrap();
        w
    }

    fn run(
        &mut self,
        who: &Addr,
        funds: &[Coin],
        msg: ExecuteMsg,
    ) -> Result<Response, ContractError> {
        // as on chain, a refused message leaves nothing behind
        let before: Vec<_> = self
            .deps
            .storage
            .range(None, None, Order::Ascending)
            .collect();
        let env = self.env();
        let result = execute(self.deps.as_mut(), env, message_info(who, funds), msg);
        if result.is_err() {
            let mut storage = MemoryStorage::new();
            for (k, v) in before {
                storage.set(&k, &v);
            }
            self.deps.storage = storage;
        }
        result
    }

    fn get<T: DeserializeOwned>(&self, msg: QueryMsg) -> T {
        from_json(query(self.deps.as_ref(), self.env(), msg).unwrap()).unwrap()
    }

    fn create(
        &mut self,
        who: &Addr,
        funds: &[Coin],
        denom0: &str,
        denom1: &str,
        fee_bps: u16,
        sqrt_price: Uint256,
    ) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::CreatePool {
            denom0: denom0.into(),
            denom1: denom1.into(),
            fee_bps,
            sqrt_price,
        };
        self.run(who, funds, msg)
    }

    fn open(
        &mut self,
        who: &Addr,
        a0: u128,
        a1: u128,
        lower: i32,
        upper: i32,
    ) -> Result<Response, ContractError> {
        let funds: Vec<Coin> = [coin(a0, ATOM), coin(a1, USDC)]
            .into_iter()
            .filter(|c| !c.amount.is_zero())
            .collect();
        let msg = ExecuteMsg::OpenPosition {
            pool_id: 1,
            lower_tick: lower,
            upper_tick: upper,
            min0: u(0),
            min1: u(0),
        };
        self.run(who, &funds, msg)
    }

    fn increase(
        &mut self,
        who: &Addr,
        id: u64,
        a0: u128,
        a1: u128,
    ) -> Result<Response, ContractError> {
        let funds: Vec<Coin> = [coin(a0, ATOM), coin(a1, USDC)]
            .into_iter()
            .filter(|c| !c.amount.is_zero())
            .collect();
        self.run(
            who,
            &funds,
            ExecuteMsg::Increase {
                position_id: id,
                min0: u(0),
                min1: u(0),
            },
        )
    }

    fn decrease(
        &mut self,
        who: &Addr,
        id: u64,
        liquidity: Uint128,
    ) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::Decrease {
            position_id: id,
            liquidity,
            min0: u(0),
            min1: u(0),
        };
        self.run(who, &[], msg)
    }

    fn collect(&mut self, who: &Addr, id: u64) -> Result<Response, ContractError> {
        self.run(who, &[], ExecuteMsg::Collect { position_id: id })
    }

    fn pool(&self) -> Pool {
        POOLS.load(&self.deps.storage, 1).unwrap()
    }

    fn position(&self, id: u64) -> PositionResponse {
        self.get(QueryMsg::Position { position_id: id })
    }

    /// What a swap would do to the books: fees paid into the pool, shared over the active liquidity.
    fn earn(&mut self, fee0: u128, fee1: u128) {
        let mut pool = self.pool();
        let share = |fee: u128| (Uint256::from(fee) << 128) / Uint256::from(pool.liquidity);
        pool.fee_growth0 = pool.fee_growth0.wrapping_add(share(fee0));
        pool.fee_growth1 = pool.fee_growth1.wrapping_add(share(fee1));
        pool.balance0 += u(fee0);
        pool.balance1 += u(fee1);
        POOLS.save(&mut self.deps.storage, 1, &pool).unwrap();
    }

    fn positions(&self) -> Vec<(u64, Position)> {
        POSITIONS
            .range(&self.deps.storage, None, None, Order::Ascending)
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The books: the pool holds enough for every position, and ticks and active liquidity match the positions.
    fn check(&self) {
        let pool = self.pool();
        let (mut owe0, mut owe1, mut active) = (0u128, 0u128, 0u128);
        let mut ticks = std::collections::BTreeMap::<i32, (u128, i128)>::new();
        // pool 1 alone: its books are what is checked here
        for (id, p) in self.positions().into_iter().filter(|(_, p)| p.pool_id == 1) {
            let r = self.position(id);
            owe0 += (r.amount0 + r.fees0).u128();
            owe1 += (r.amount1 + r.fees1).u128();
            let l = p.liquidity.u128();
            if p.lower_tick <= pool.tick && pool.tick < p.upper_tick {
                active += l;
            }
            for (tick, sign) in [(p.lower_tick, 1), (p.upper_tick, -1)] {
                let t = ticks.entry(tick).or_default();
                t.0 += l;
                t.1 += sign * l as i128;
            }
        }
        assert!(
            owe0 <= pool.balance0.u128(),
            "coin0: owes {owe0}, has {}",
            pool.balance0
        );
        assert!(
            owe1 <= pool.balance1.u128(),
            "coin1: owes {owe1}, has {}",
            pool.balance1
        );
        assert_eq!(pool.liquidity.u128(), active);
        let stored: Vec<(i32, (u128, i128))> = TICKS
            .prefix(1)
            .range(&self.deps.storage, None, None, Order::Ascending)
            .map(|r| {
                r.map(|(k, t)| (k, (t.liquidity_gross.u128(), t.liquidity_net.i128())))
                    .unwrap()
            })
            .collect();
        // also shows that negative ticks sort before positive ones
        assert_eq!(stored, ticks.into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn the_admin_creates_for_free_and_others_pay() {
    let mut w = World::new();
    let (admin, alice, treasury) = (w.admin.clone(), w.alice.clone(), w.treasury.clone());
    w.create(&admin, &[], ATOM, USDC, 30, price(100)).unwrap();
    let pool = w.pool();
    assert_eq!(
        (pool.tick, pool.tick_spacing, pool.creator),
        (100, 60, None)
    );

    let fee = coin(25_000_000, ATOM);
    let err = w.create(&alice, &[], ATOM, USDC, 30, price(0)).unwrap_err();
    assert!(matches!(err, ContractError::WrongFunds { .. }));
    let res = w
        .create(&alice, std::slice::from_ref(&fee), ATOM, USDC, 10, price(0))
        .unwrap();
    assert_eq!(paid(&res, &treasury, ATOM), 25_000_000);
    assert_eq!(
        POOLS.load(&w.deps.storage, 2).unwrap().creator,
        Some(alice.clone())
    );

    w.run(
        &admin,
        &[],
        ExecuteMsg::UpdateConfig {
            treasury: None,
            public_creation: Some(false),
            creation_fee: None,
            fee_tiers: None,
            protocol_share_bps: None,
            min_position: None,
        },
    )
    .unwrap();
    assert_eq!(
        w.create(&alice, &[fee], ATOM, USDC, 30, price(0))
            .unwrap_err(),
        ContractError::Unauthorized {}
    );
}

#[test]
fn bad_pools_are_refused() {
    let mut w = World::new();
    let admin = w.admin.clone();
    assert!(w.create(&admin, &[], ATOM, ATOM, 30, price(0)).is_err());
    assert!(w
        .create(&admin, &[], ATOM, "unothing", 30, price(0))
        .is_err());
    assert!(w.create(&admin, &[], ATOM, USDC, 31, price(0)).is_err());
    assert!(w
        .create(&admin, &[], ATOM, USDC, 30, Uint256::zero())
        .is_err());
    assert!(w
        .create(
            &admin,
            &[],
            ATOM,
            USDC,
            30,
            price(crate::math::MAX_TICK) + Uint256::one()
        )
        .is_err());
}

#[test]
fn settings_are_checked_and_only_the_admin_changes_them() {
    let mut w = World::new();
    let (admin, alice) = (w.admin.clone(), w.alice.clone());
    let tiers = |t: Vec<(u16, u16)>| ExecuteMsg::UpdateConfig {
        treasury: None,
        public_creation: None,
        creation_fee: None,
        fee_tiers: Some(
            t.into_iter()
                .map(|(fee_bps, tick_spacing)| FeeTier {
                    fee_bps,
                    tick_spacing,
                })
                .collect(),
        ),
        protocol_share_bps: None,
        min_position: None,
    };
    assert_eq!(
        w.run(&alice, &[], tiers(vec![(30, 60)])).unwrap_err(),
        ContractError::Unauthorized {}
    );
    for bad in [
        vec![],
        vec![(0, 10)],
        vec![(1_001, 10)],
        vec![(30, 0)],
        vec![(30, 1_001)],
        vec![(30, 60), (30, 10)],
    ] {
        assert!(w.run(&admin, &[], tiers(bad.clone())).is_err(), "{bad:?}");
    }
    w.run(&admin, &[], tiers(vec![(1, 1)])).unwrap();

    w.run(
        &admin,
        &[],
        ExecuteMsg::ProposeAdmin {
            new_admin: alice.to_string(),
        },
    )
    .unwrap();
    let bob = w.bob.clone();
    assert!(w.run(&bob, &[], ExecuteMsg::AcceptAdmin {}).is_err());
    w.run(&alice, &[], ExecuteMsg::AcceptAdmin {}).unwrap();
    assert_eq!(CONFIG.load(&w.deps.storage).unwrap().admin, alice);
}

#[test]
fn a_position_takes_what_fits_and_returns_the_rest() {
    let mut w = World::with_pool();
    let alice = w.alice.clone();
    // around price one a symmetric range takes the two coins about equally
    let res = w.open(&alice, 10_000_000, 30_000_000, -600, 600).unwrap();
    let pool = w.pool();
    assert!(pool.balance0.u128() > 9_999_900 && pool.balance0.u128() <= 10_000_000);
    assert!(pool.balance1.u128() > 9_999_000 && pool.balance1.u128() < 10_001_000);
    assert_eq!(paid(&res, &alice, ATOM), 10_000_000 - pool.balance0.u128());
    assert_eq!(paid(&res, &alice, USDC), 30_000_000 - pool.balance1.u128());
    assert!(!pool.liquidity.is_zero());
    w.check();

    let quote: AddResponse = w.get(QueryMsg::SimulateAdd {
        pool_id: 1,
        position_id: None,
        lower_tick: -600,
        upper_tick: 600,
        amount0: u(10_000_000),
        amount1: u(30_000_000),
    });
    assert_eq!(
        (quote.amount0, quote.amount1, quote.liquidity),
        (pool.balance0, pool.balance1, pool.liquidity)
    );

    let all = w.position(1).position.liquidity;
    let res = w.decrease(&alice, 1, all).unwrap();
    // back within one unit of rounding, never more
    assert!(pool.balance0.u128() - paid(&res, &alice, ATOM) <= 1);
    assert!(pool.balance1.u128() - paid(&res, &alice, USDC) <= 1);
    assert!(w.positions().is_empty() && w.pool().liquidity.is_zero());
    assert!(TICKS.prefix(1).is_empty(&w.deps.storage));
    assert!(w
        .get::<Vec<PositionResponse>>(QueryMsg::Positions {
            owner: alice.to_string(),
            start_after: None,
            limit: None,
        })
        .is_empty());
}

#[test]
fn a_range_away_from_the_price_takes_one_coin() {
    let mut w = World::with_pool();
    let alice = w.alice.clone();
    w.open(&alice, 5_000_000, 0, 600, 1_200).unwrap(); // above: only coin0
    assert!(w.pool().liquidity.is_zero() && w.pool().balance1.is_zero());
    w.open(&alice, 0, 5_000_000, -1_200, -600).unwrap(); // below: only coin1
    assert!(w.pool().liquidity.is_zero());
    w.check();
    // the wrong coin buys nothing there
    assert_eq!(
        w.open(&alice, 0, 5_000_000, 600, 1_200).unwrap_err(),
        ContractError::ZeroAmount {}
    );
}

#[test]
fn bad_ranges_and_coins_are_refused() {
    let mut w = World::with_pool();
    let alice = w.alice.clone();
    for (lower, upper) in [
        (60, 60),
        (600, -600),
        (-30, 60),
        (0, 90),
        (-887_280, 0),
        (0, 887_280),
    ] {
        let err = w
            .open(&alice, 1_000_000, 1_000_000, lower, upper)
            .unwrap_err();
        assert!(
            matches!(err, ContractError::BadRange { .. }),
            "{lower} {upper}: {err}"
        );
    }
    let open = ExecuteMsg::OpenPosition {
        pool_id: 1,
        lower_tick: -60,
        upper_tick: 60,
        min0: u(0),
        min1: u(0),
    };
    let err = w
        .run(&alice, &[coin(5_000_000, OTHER)], open.clone())
        .unwrap_err();
    assert!(matches!(err, ContractError::WrongFunds { .. }));
    assert!(matches!(
        w.run(&alice, &[], open).unwrap_err(),
        ContractError::WrongFunds { .. }
    ));
    let strict = ExecuteMsg::OpenPosition {
        pool_id: 1,
        lower_tick: -60,
        upper_tick: 60,
        min0: u(5_000_000),
        min1: u(5_000_000),
    };
    let err = w
        .run(
            &alice,
            &[coin(5_000_000, ATOM), coin(1_000_000, USDC)],
            strict,
        )
        .unwrap_err();
    assert!(matches!(err, ContractError::Slippage { .. }));
}

#[test]
fn only_the_owner_touches_a_position() {
    let mut w = World::with_pool();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.open(&alice, 5_000_000, 5_000_000, -600, 600).unwrap();
    w.earn(1_000, 1_000);
    assert_eq!(
        w.increase(&bob, 1, 1_000_000, 1_000_000).unwrap_err(),
        ContractError::Unauthorized {}
    );
    assert_eq!(
        w.decrease(&bob, 1, u(1)).unwrap_err(),
        ContractError::Unauthorized {}
    );
    assert_eq!(
        w.collect(&bob, 1).unwrap_err(),
        ContractError::Unauthorized {}
    );
    assert!(matches!(
        w.collect(&bob, 2).unwrap_err(),
        ContractError::NoSuchPosition { .. }
    ));
    let have = w.position(1).position.liquidity;
    assert!(matches!(
        w.decrease(&alice, 1, have + u(1)).unwrap_err(),
        ContractError::NotEnoughLiquidity { .. }
    ));
}

#[test]
fn a_position_has_a_smallest_size() {
    let mut w = World::with_pool();
    let alice = w.alice.clone();
    let err = w.open(&alice, 400_000, 400_000, -600, 600).unwrap_err();
    assert!(
        matches!(err, ContractError::PositionTooSmall { .. }),
        "{err}"
    );
    // counted over both coins, in ATOM
    w.open(&alice, 600_000, 600_000, -600, 600).unwrap();
    // one coin only, the other one than ATOM
    let err = w.open(&alice, 0, 900_000, -1_200, -600).unwrap_err();
    assert!(matches!(err, ContractError::PositionTooSmall { .. }));

    // what stays behind must not be dust; taking everything is always possible
    let all = w.position(1).position.liquidity;
    let err = w.decrease(&alice, 1, all - u(10)).unwrap_err();
    assert!(matches!(err, ContractError::PositionTooSmall { .. }));
    w.decrease(&alice, 1, all).unwrap();
}

#[test]
fn a_pool_without_the_minimum_coin_has_no_minimum() {
    let mut w = World::new();
    let admin = w.admin.clone();
    w.create(&admin, &[], OTHER, USDC, 30, price(0)).unwrap();
    let open = ExecuteMsg::OpenPosition {
        pool_id: 1,
        lower_tick: -60,
        upper_tick: 60,
        min0: u(0),
        min1: u(0),
    };
    w.run(&admin, &[coin(100, OTHER), coin(100, USDC)], open)
        .unwrap();
}

#[test]
fn fees_go_to_those_in_range_by_their_share() {
    let mut w = World::with_pool();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.open(&alice, 10_000_000, 10_000_000, -600, 600).unwrap();
    w.open(&bob, 30_000_000, 30_000_000, -600, 600).unwrap();
    w.open(&bob, 10_000_000, 0, 600, 1_200).unwrap(); // out of range
    w.earn(400_000, 800_000);
    w.check();
    let (a, b, c) = (w.position(1), w.position(2), w.position(3));
    assert!((99_990..=100_000).contains(&a.fees0.u128()), "{}", a.fees0);
    assert!((299_990..=300_000).contains(&b.fees0.u128()), "{}", b.fees0);
    assert!((199_990..=200_000).contains(&a.fees1.u128()));
    assert!(c.fees0.is_zero() && c.fees1.is_zero());

    let before = w.pool().balance0;
    let res = w.collect(&alice, 1).unwrap();
    assert_eq!(paid(&res, &alice, ATOM), a.fees0.u128());
    assert_eq!(w.pool().balance0, before - a.fees0);
    assert_eq!(
        w.collect(&alice, 1).unwrap_err(),
        ContractError::ZeroAmount {}
    );
    assert_eq!(w.position(1).position.liquidity, a.position.liquidity);
    w.check();
}

#[test]
fn joining_later_earns_nothing_from_before_and_adding_keeps_the_fees() {
    let mut w = World::with_pool();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.open(&alice, 10_000_000, 10_000_000, -600, 600).unwrap();
    w.earn(1_000_000, 0);
    w.open(&bob, 10_000_000, 10_000_000, -600, 600).unwrap();
    assert!(w.position(2).fees0.is_zero());

    let owed = w.position(1).fees0;
    let res = w.increase(&alice, 1, 10_000_000, 10_000_000).unwrap();
    assert!(paid(&res, &alice, ATOM) < 10_000_000); // only the rest of the deposit, not the fees
    assert_eq!(w.position(1).fees0, owed);
    w.earn(900_000, 0);
    // alice holds two thirds since
    let (a, b) = (w.position(1).fees0.u128(), w.position(2).fees0.u128());
    assert!((1_599_990..=1_600_000).contains(&a), "{a}");
    assert!((299_990..=300_000).contains(&b), "{b}");
    w.check();

    let all = w.position(1).position.liquidity;
    let held = w.position(1);
    let res = w.decrease(&alice, 1, all).unwrap();
    assert_eq!(paid(&res, &alice, ATOM), (held.amount0 + held.fees0).u128());
    w.check();
}

/// xorshift: repeatable without a dependency.
struct Rng(u64);

impl Rng {
    fn range(&mut self, low: i64, high: i64) -> i64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        low + (self.0 % (high - low + 1) as u64) as i64
    }
}

#[test]
fn random_deposits_fees_and_withdrawals_keep_the_books() {
    for seed in [3, 5, 9] {
        let mut rng = Rng(seed);
        let mut w = World::with_pool();
        let owners = [w.alice.clone(), w.bob.clone()];
        let (mut done, mut swaps) = (0, 0);
        for _ in 0..600 {
            let who = owners[rng.range(0, 1) as usize].clone();
            let positions = w.positions();
            let pick = (!positions.is_empty())
                .then(|| positions[rng.range(0, positions.len() as i64 - 1) as usize].clone());
            let (a0, a1) = (
                rng.range(0, 50_000_000) as u128,
                rng.range(0, 50_000_000) as u128,
            );
            let ok = match (rng.range(0, 7), pick) {
                (0, _) | (_, None) => {
                    let lower = rng.range(-20, 19) as i32 * 60;
                    let upper = lower + rng.range(1, 20) as i32 * 60;
                    w.open(&who, a0, a1, lower, upper).is_ok()
                }
                (1, Some((id, p))) => w.increase(&p.owner, id, a0, a1).is_ok(),
                (2, Some((id, p))) => {
                    let part = if rng.range(0, 1) == 0 {
                        p.liquidity
                    } else {
                        p.liquidity
                            .multiply_ratio(rng.range(1, 99) as u128, 100u128)
                    };
                    w.decrease(&p.owner, id, part).is_ok()
                }
                (3, Some((id, p))) => w.collect(&p.owner, id).is_ok(),
                _ => {
                    let amount = rng.range(1, 40_000_000) as u128;
                    let denom = if rng.range(0, 1) == 0 { ATOM } else { USDC };
                    let quote = w.simulate(&[1], denom, amount);
                    let res = w.swap(&who, denom, amount, &[1]);
                    assert_eq!(quote.is_ok(), res.is_ok());
                    w.check_price();
                    if let (Ok(q), Ok(r)) = (quote, res) {
                        assert_eq!(paid(&r, &who, &q.out.denom), q.out.amount.u128());
                        swaps += 1;
                        true
                    } else {
                        false
                    }
                }
            };
            done += u32::from(ok);
            w.check();
        }
        assert!(
            done > 300 && swaps > 80,
            "seed {seed}: {done} operations, {swaps} swaps"
        );

        // everyone can leave
        for (id, p) in w.positions() {
            w.decrease(&p.owner, id, p.liquidity).unwrap();
        }
        assert!(w.pool().liquidity.is_zero() && TICKS.prefix(1).is_empty(&w.deps.storage));
    }
}

// ---------------------------------------------------------------- swaps

impl World {
    fn swap(
        &mut self,
        who: &Addr,
        denom: &str,
        amount: u128,
        route: &[u64],
    ) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::Swap {
            route: route.to_vec(),
            min_out: u(0),
            receiver: None,
        };
        self.run(who, &[coin(amount, denom)], msg)
    }

    fn simulate(
        &self,
        route: &[u64],
        denom: &str,
        amount: u128,
    ) -> Result<SwapResponse, ContractError> {
        let msg = QueryMsg::Simulate {
            route: route.to_vec(),
            denom: denom.into(),
            amount: u(amount),
        };
        query(self.deps.as_ref(), mock_env(), msg).map(|b| from_json(b).unwrap())
    }

    /// The price lies in the tick the pool says it is in.
    fn check_price(&self) {
        let pool = self.pool();
        assert!(price(pool.tick) <= pool.sqrt_price && pool.sqrt_price <= price(pool.tick + 1));
    }
}

/// The outermost ticks a pool of spacing 60 allows.
const FULL: i32 = 887_220;

#[test]
fn a_full_range_position_trades_like_a_constant_product_pool() {
    let mut w = World::with_pool();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -FULL, FULL)
        .unwrap();
    for (denom, other, amount) in [
        (ATOM, USDC, 1_000_000u128),
        (USDC, ATOM, 250_000_000),
        (ATOM, USDC, 7),
    ] {
        // what the position holds, without the fees set aside: the reserves of the same x * y = k pool
        let held = w.position(1);
        let (rin, rout) = if denom == ATOM {
            (held.amount0, held.amount1)
        } else {
            (held.amount1, held.amount0)
        };
        // 0.3% fee, then x * y = k
        let net = amount - (amount * 30).div_ceil(10_000);
        let expected = rout.u128() * net / (rin.u128() + net);
        let res = w.swap(&bob, denom, amount, &[1]).unwrap();
        let got = paid(&res, &bob, other);
        assert!(
            got.abs_diff(expected) <= 2,
            "{amount} {denom}: {got} against {expected}"
        );
        w.check();
        w.check_price();
    }
}

#[test]
fn fees_of_a_swap_split_between_the_treasury_and_the_positions() {
    let mut w = World::with_pool();
    let (alice, bob, treasury) = (w.alice.clone(), w.bob.clone(), w.treasury.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    let quote = w.simulate(&[1], ATOM, 10_000_000).unwrap();
    assert_eq!(quote.fees, vec![coin(30_000, ATOM)]);
    let res = w.swap(&bob, ATOM, 10_000_000, &[1]).unwrap();
    assert_eq!(paid(&res, &treasury, ATOM), 3_000);
    assert_eq!(paid(&res, &bob, USDC), quote.out.amount.u128());
    assert!((26_999..=27_000).contains(&w.position(1).fees0.u128()));
    assert!(w.position(1).fees1.is_zero());
    let pool = w.pool();
    assert_eq!((pool.volume0, pool.fees0), (u(10_000_000), u(30_000)));
    assert!(pool.tick < 0);
    w.check();
    w.check_price();
}

#[test]
fn a_swap_walks_from_range_to_range_and_back() {
    let mut w = World::with_pool();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.open(&alice, 100_000_000, 100_000_000, -600, 600).unwrap();
    w.open(&bob, 0, 100_000_000, -1_800, -1_200).unwrap(); // below, with a gap between
    let near = w.position(1).position.liquidity;
    let far = w.position(2).position.liquidity;

    // past the end of the first range, over the gap, into the second
    let res = w.swap(&bob, ATOM, 120_000_000, &[1]).unwrap();
    let pool = w.pool();
    assert!(pool.tick < -1_200 && pool.tick >= -1_800, "{}", pool.tick);
    assert_eq!(pool.liquidity, far);
    assert!(paid(&res, &bob, USDC) > 100_000_000);
    let (a, b) = (w.position(1), w.position(2));
    assert!(a.amount1.is_zero() && !a.amount0.is_zero());
    assert!(!a.fees0.is_zero() && !b.fees0.is_zero());
    w.check();
    w.check_price();

    // back up: the first range works again, the second stops earning
    let kept = w.position(2).fees1;
    w.swap(&bob, USDC, 130_000_000, &[1]).unwrap();
    let pool = w.pool();
    assert!(pool.tick > -600 && pool.tick < 600, "{}", pool.tick);
    assert_eq!(pool.liquidity, near);
    let (a, b) = (w.position(1), w.position(2));
    assert!(!a.fees1.is_zero());
    w.swap(&bob, USDC, 1_000_000, &[1]).unwrap();
    assert_eq!(w.position(2).fees1, b.fees1);
    assert!(b.fees1 >= kept);
    w.check();
    w.check_price();

    for (id, p) in w.positions() {
        w.decrease(&p.owner, id, p.liquidity).unwrap();
    }
    // only rounding dust stays behind
    let pool = w.pool();
    assert!(
        pool.balance0.u128() < 10 && pool.balance1.u128() < 10,
        "{} {}",
        pool.balance0,
        pool.balance1
    );
}

#[test]
fn a_price_resting_on_a_boundary_works_both_ways() {
    let mut w = World::with_pool();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.open(&alice, 100_000_000, 100_000_000, -600, 600).unwrap();
    w.open(&alice, 100_000_000, 100_000_000, -1_200, 1_200)
        .unwrap();
    // exactly as much as takes the price down to -600
    let both = w.pool().liquidity;
    let need = crate::math::amount0_delta(price(-600), price(0), both, true)
        .unwrap()
        .u128();
    let mut amount = need * 10_000 / 9_970;
    while amount - (amount * 30).div_ceil(10_000) < need {
        amount += 1;
    }
    w.swap(&bob, ATOM, amount, &[1]).unwrap();
    let pool = w.pool();
    assert_eq!((pool.sqrt_price, pool.tick), (price(-600), -601));
    assert!(pool.liquidity < both);
    w.check();

    // a new position ending exactly here, then on downwards and back up over the same tick
    w.open(&alice, 0, 100_000_000, -1_200, -600).unwrap();
    w.check();
    w.swap(&bob, USDC, 10, &[1]).unwrap_or_default();
    w.check();
    w.swap(&bob, ATOM, 5_000_000, &[1]).unwrap();
    w.check();
    w.check_price();
    w.swap(&bob, USDC, 40_000_000, &[1]).unwrap();
    assert!(w.pool().tick >= -600);
    w.check();
    w.check_price();
}

#[test]
fn a_refused_swap_changes_nothing() {
    let mut w = World::with_pool();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    assert_eq!(
        w.swap(&bob, ATOM, 1_000, &[1]).unwrap_err(),
        ContractError::NoLiquidity {}
    );
    w.open(&alice, 10_000_000, 10_000_000, -600, 600).unwrap();
    let before = w.pool();
    assert_eq!(
        w.swap(&bob, ATOM, 1_000_000_000, &[1]).unwrap_err(),
        ContractError::NoLiquidity {}
    );
    assert!(w.simulate(&[1], ATOM, 1_000_000_000).is_err());
    let msg = ExecuteMsg::Swap {
        route: vec![1],
        min_out: u(1_000_000),
        receiver: None,
    };
    let err = w.run(&bob, &[coin(1_000_000, ATOM)], msg).unwrap_err();
    assert!(matches!(err, ContractError::Slippage { .. }));
    assert_eq!(
        w.swap(&bob, ATOM, 1, &[1]).unwrap_err(),
        ContractError::ZeroAmount {}
    );
    assert!(matches!(
        w.swap(&bob, OTHER, 1_000, &[1]).unwrap_err(),
        ContractError::WrongFunds { .. }
    ));
    for route in [vec![], vec![1, 1], vec![1, 2, 3, 4]] {
        assert_eq!(
            w.swap(&bob, ATOM, 1_000, &route).unwrap_err(),
            ContractError::BadRoute {}
        );
    }
    let own = mock_env().contract.address.to_string();
    let msg = ExecuteMsg::Swap {
        route: vec![1],
        min_out: u(0),
        receiver: Some(own),
    };
    assert_eq!(
        w.run(&bob, &[coin(1_000, ATOM)], msg).unwrap_err(),
        ContractError::BadReceiver {}
    );
    assert_eq!(w.pool(), before);
}

#[test]
fn a_route_goes_through_two_pools() {
    let mut w = World::with_pool();
    let (admin, alice, bob) = (w.admin.clone(), w.alice.clone(), w.bob.clone());
    w.open(&alice, 100_000_000, 100_000_000, -600, 600).unwrap();
    w.create(&admin, &[], USDC, OTHER, 5, price(0)).unwrap();
    let open = ExecuteMsg::OpenPosition {
        pool_id: 2,
        lower_tick: -600,
        upper_tick: 600,
        min0: u(0),
        min1: u(0),
    };
    w.run(
        &alice,
        &[coin(100_000_000, USDC), coin(100_000_000, OTHER)],
        open,
    )
    .unwrap();

    let quote = w.simulate(&[1, 2], ATOM, 1_000_000).unwrap();
    assert_eq!((quote.out.denom.as_str(), quote.fees.len()), (OTHER, 2));
    let receiver = w.deps.api.addr_make("carol");
    let msg = ExecuteMsg::Swap {
        route: vec![1, 2],
        min_out: quote.out.amount,
        receiver: Some(receiver.to_string()),
    };
    let res = w.run(&bob, &[coin(1_000_000, ATOM)], msg).unwrap();
    assert_eq!(paid(&res, &receiver, OTHER), quote.out.amount.u128());
    assert_eq!(paid(&res, &bob, OTHER), 0);
}

#[test]
fn a_swap_passes_a_bounded_number_of_ticks() {
    let mut w = World::with_pool();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    // one narrow range after another
    for i in 0..=MAX_CROSSINGS as i32 {
        w.open(&alice, 0, 2_000_000, -60 * (i + 1), -60 * i)
            .unwrap();
    }
    // what takes the price through the first `n` ranges and half of the next, the fee included
    let through = |n: i32| {
        let need = |k: i32| 2_000_000.0 * 1.0001f64.powi(30 * (2 * k + 1));
        (((0..n).map(need).sum::<f64>() + need(n) / 2.0) / 0.997) as u128
    };
    let err = w
        .swap(&bob, ATOM, through(MAX_CROSSINGS as i32), &[1])
        .unwrap_err();
    assert_eq!(err, ContractError::TooManyTicks { max: MAX_CROSSINGS });
    w.swap(&bob, ATOM, through(MAX_CROSSINGS as i32 - 2), &[1])
        .unwrap();
    w.check();
    w.check_price();
}

#[test]
fn prices_accumulate_over_time_and_ticks_are_listed() {
    let mut w = World::with_pool();
    let alice = w.alice.clone();
    w.open(&alice, 10_000_000, 10_000_000, -600, 600).unwrap();
    let mut later = mock_env();
    later.block.time = later.block.time.plus_seconds(100);
    let read: Oracle =
        from_json(query(w.deps.as_ref(), later, QueryMsg::Observe { pool_id: 1 }).unwrap())
            .unwrap();
    // price one for 100 seconds
    let expected = Uint256::from(100u128 * 1_000_000_000_000_000_000);
    assert_eq!(
        (read.price0_cumulative, read.price1_cumulative),
        (expected, expected)
    );

    let ticks: Vec<TickResponse> = w.get(QueryMsg::Ticks {
        pool_id: 1,
        start_after: None,
        limit: None,
    });
    assert_eq!(
        ticks.iter().map(|t| t.tick).collect::<Vec<_>>(),
        vec![-600, 600]
    );
    assert_eq!(
        ticks[0].liquidity_net.i128(),
        -ticks[1].liquidity_net.i128()
    );
    let ticks: Vec<TickResponse> = w.get(QueryMsg::Ticks {
        pool_id: 1,
        start_after: Some(-600),
        limit: None,
    });
    assert_eq!(ticks.len(), 1);
}

// ---------------------------------------------------------------- pause, caps, migration

fn update_pool(
    fee_bps: Option<u16>,
    share: Option<u16>,
    max0: Option<u128>,
    max1: Option<u128>,
) -> ExecuteMsg {
    ExecuteMsg::UpdatePool {
        pool_id: 1,
        fee_bps,
        protocol_share_bps: share,
        max_reserve0: max0.map(u),
        max_reserve1: max1.map(u),
    }
}

#[test]
fn a_pause_stops_money_coming_in_and_never_money_going_out() {
    for pool_id in [None, Some(1)] {
        let mut w = World::with_pool();
        let (admin, alice, bob) = (w.admin.clone(), w.alice.clone(), w.bob.clone());
        w.open(&alice, 10_000_000, 10_000_000, -600, 600).unwrap();
        w.swap(&bob, ATOM, 1_000_000, &[1]).unwrap();
        assert_eq!(
            w.run(&bob, &[], ExecuteMsg::Pause { pool_id }).unwrap_err(),
            ContractError::Unauthorized {}
        );
        w.run(&admin, &[], ExecuteMsg::Pause { pool_id }).unwrap();

        let paused = ContractError::Paused {};
        assert_eq!(w.swap(&bob, ATOM, 1_000, &[1]).unwrap_err(), paused);
        assert_eq!(w.simulate(&[1], ATOM, 1_000).unwrap_err(), paused);
        assert_eq!(
            w.open(&bob, 5_000_000, 5_000_000, -600, 600).unwrap_err(),
            paused
        );
        assert_eq!(
            w.increase(&alice, 1, 5_000_000, 5_000_000).unwrap_err(),
            paused
        );
        // a new pool only while everything runs
        let fee = [coin(25_000_000, ATOM)];
        let new = w.create(&alice, &fee, ATOM, USDC, 5, price(0));
        assert_eq!(new.is_err(), pool_id.is_none());

        w.collect(&alice, 1).unwrap();
        let half = w
            .position(1)
            .position
            .liquidity
            .multiply_ratio(1u128, 2u128);
        w.decrease(&alice, 1, half).unwrap();
        let rest = w.position(1).position.liquidity;
        w.decrease(&alice, 1, rest).unwrap();

        w.run(&admin, &[], ExecuteMsg::Unpause { pool_id }).unwrap();
        w.open(&bob, 5_000_000, 5_000_000, -600, 600).unwrap();
        w.swap(&bob, ATOM, 1_000, &[1]).unwrap();
    }
}

#[test]
fn caps_limit_deposits_only() {
    let mut w = World::with_pool();
    let (admin, alice, bob) = (w.admin.clone(), w.alice.clone(), w.bob.clone());
    let cap = update_pool(None, None, Some(20_000_000), Some(20_000_000));
    assert_eq!(
        w.run(&alice, &[], cap.clone()).unwrap_err(),
        ContractError::Unauthorized {}
    );
    w.run(&admin, &[], cap).unwrap();
    w.open(&alice, 15_000_000, 15_000_000, -600, 600).unwrap();
    let err = w.open(&bob, 6_000_000, 6_000_000, -600, 600).unwrap_err();
    assert!(matches!(err, ContractError::CapExceeded { .. }), "{err}");
    // a swap may take a balance over its cap
    w.swap(&bob, ATOM, 8_000_000, &[1]).unwrap();
    assert!(w.pool().balance0 > u(20_000_000));
    // then only the other coin still goes in
    w.open(&bob, 0, 2_000_000, -1_200, -600).unwrap();
    let err = w.open(&bob, 2_000_000, 0, 600, 1_200).unwrap_err();
    assert!(matches!(err, ContractError::CapExceeded { .. }));
    let all = w.position(1).position.liquidity;
    w.decrease(&alice, 1, all).unwrap();
    w.check();
}

#[test]
fn a_pool_setting_changes_only_what_comes_after() {
    let mut w = World::with_pool();
    let (admin, alice, bob) = (w.admin.clone(), w.alice.clone(), w.bob.clone());
    w.open(&alice, 100_000_000, 100_000_000, -600, 600).unwrap();
    w.swap(&bob, ATOM, 1_000_000, &[1]).unwrap();
    let earned = w.position(1).fees0;
    for bad in [
        update_pool(Some(0), None, None, None),
        update_pool(Some(1_001), None, None, None),
        update_pool(None, Some(2_001), None, None),
    ] {
        assert!(matches!(
            w.run(&admin, &[], bad).unwrap_err(),
            ContractError::InvalidConfig { .. }
        ));
    }
    w.run(&admin, &[], update_pool(Some(100), Some(0), None, None))
        .unwrap();
    assert_eq!(w.position(1).fees0, earned);
    assert_eq!(
        w.simulate(&[1], ATOM, 1_000_000).unwrap().fees,
        vec![coin(10_000, ATOM)]
    );
    let res = w.swap(&bob, ATOM, 1_000_000, &[1]).unwrap();
    assert_eq!(paid(&res, &w.treasury, ATOM), 0);
    assert!(w.position(1).fees0 >= earned + u(9_999));
    assert_eq!(w.pool().tick_spacing, 60);
    w.check();
}

#[test]
fn migration_only_from_this_contract_and_not_backwards() {
    let mut w = World::new();
    migrate(w.deps.as_mut(), mock_env(), MigrateMsg {}).unwrap();
    for (name, version) in [
        ("redlion-amm", "0.1.0"),
        ("redlion-amm-v3", "9.0.0"),
        ("redlion-amm-v3", "0.1.0-rc"),
    ] {
        CONTRACT_INFO
            .save(
                &mut w.deps.storage,
                &(name.to_string(), version.to_string()),
            )
            .unwrap();
        let err = migrate(w.deps.as_mut(), mock_env(), MigrateMsg {}).unwrap_err();
        assert_eq!(err, ContractError::WrongMigration {}, "{name} {version}");
    }
}

#[test]
fn a_simulated_deposit_fails_where_the_real_one_would() {
    let mut w = World::with_pool();
    let (admin, alice) = (w.admin.clone(), w.alice.clone());
    let ask = |w: &World, position_id: Option<u64>, amount: u128| {
        let msg = QueryMsg::SimulateAdd {
            pool_id: 1,
            position_id,
            lower_tick: -600,
            upper_tick: 600,
            amount0: u(amount),
            amount1: u(amount),
        };
        query(w.deps.as_ref(), mock_env(), msg).map(|b| from_json::<AddResponse>(b).unwrap())
    };
    assert!(matches!(
        ask(&w, None, 400_000),
        Err(ContractError::PositionTooSmall { .. })
    ));
    w.open(&alice, 5_000_000, 5_000_000, -600, 600).unwrap();
    // adding to a position counts what it already holds
    let small = ask(&w, Some(1), 400_000).unwrap();
    w.increase(&alice, 1, 400_000, 400_000).unwrap();
    assert!(!small.liquidity.is_zero());
    assert!(matches!(
        ask(&w, Some(9), 400_000),
        Err(ContractError::NoSuchPosition { .. })
    ));

    w.run(
        &admin,
        &[],
        update_pool(None, None, Some(10_000_000), Some(10_000_000)),
    )
    .unwrap();
    assert!(matches!(
        ask(&w, None, 6_000_000),
        Err(ContractError::CapExceeded { .. })
    ));
    ask(&w, None, 4_000_000).unwrap();
    w.run(&admin, &[], ExecuteMsg::Pause { pool_id: None })
        .unwrap();
    assert_eq!(
        ask(&w, None, 4_000_000).unwrap_err(),
        ContractError::Paused {}
    );
}

#[path = "tests_orders.rs"]
mod orders;

#[path = "tests_rewards.rs"]
mod incentives;
