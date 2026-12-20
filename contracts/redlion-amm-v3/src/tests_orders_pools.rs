//! Limit orders over two pools and routes, checked against what the contract holds; from the Opus review.

use std::collections::BTreeMap;

use super::*;
use crate::math::{amount0_delta, amount1_delta};
use crate::msg::OrderResponse;
use crate::state::{Tick, LOTS, ORDERS};

/// The contract's bank balance as seen from the outside: funds in, bank messages out.
#[derive(Default)]
struct Ledger(BTreeMap<String, i128>);

impl Ledger {
    fn apply(&mut self, funds: &[Coin], res: &Response) {
        for c in funds {
            *self.0.entry(c.denom.clone()).or_default() += c.amount.u128() as i128;
        }
        for m in &res.messages {
            if let CosmosMsg::Bank(BankMsg::Send { amount, .. }) = &m.msg {
                for c in amount {
                    *self.0.entry(c.denom.clone()).or_default() -= c.amount.u128() as i128;
                }
            }
        }
    }
    fn get(&self, d: &str) -> i128 {
        self.0.get(d).copied().unwrap_or_default()
    }
}

struct R {
    w: World,
    bank: Ledger,
}

impl R {
    fn exec(
        &mut self,
        who: &Addr,
        funds: &[Coin],
        msg: ExecuteMsg,
    ) -> Result<Response, ContractError> {
        let res = self.w.run(who, funds, msg);
        if let Ok(r) = &res {
            self.bank.apply(funds, r);
        }
        res
    }

    fn pool_of(&self, id: u64) -> Pool {
        POOLS.load(&self.w.deps.storage, id).unwrap()
    }

    /// Every coin the contract holds is either in a pool balance or in a filled lot, exactly.
    fn check_bank(&self) {
        let mut held: BTreeMap<String, i128> = BTreeMap::new();
        let pools: Vec<(u64, Pool)> = POOLS
            .range(&self.w.deps.storage, None, None, Order::Ascending)
            .map(Result::unwrap)
            .collect();
        for (_, p) in &pools {
            *held.entry(p.denom0.clone()).or_default() += p.balance0.u128() as i128;
            *held.entry(p.denom1.clone()).or_default() += p.balance1.u128() as i128;
        }
        for (_, lot) in LOTS
            .range(&self.w.deps.storage, None, None, Order::Ascending)
            .map(Result::unwrap)
        {
            if let Some(f) = lot.filled {
                let p = &pools.iter().find(|(i, _)| *i == lot.pool_id).unwrap().1;
                let d = if lot.sell0 { &p.denom1 } else { &p.denom0 };
                *held.entry(d.clone()).or_default() += f.amount.u128() as i128;
            }
        }
        for d in [ATOM, USDC, OTHER] {
            assert_eq!(
                self.bank.get(d),
                held.get(d).copied().unwrap_or_default(),
                "bank of {d} differs from the books"
            );
        }
    }

    /// What the pool owes: positions, open orders, fees of filled orders.
    fn check_owed(&self, pool_id: u64) {
        let pool = self.pool_of(pool_id);
        let (mut o0, mut o1) = (0u128, 0u128);
        for (id, p) in self.w.positions() {
            if p.pool_id != pool_id {
                continue;
            }
            let r = self.w.position(id);
            o0 += (r.amount0 + r.fees0).u128();
            o1 += (r.amount1 + r.fees1).u128();
        }
        let mut claims = BTreeMap::<u64, u128>::new();
        for id in self.w.order_ids() {
            let r: OrderResponse = self.w.order(id);
            if r.pool_id != pool_id {
                continue;
            }
            o0 += r.fees0.u128();
            o1 += r.fees1.u128();
            if r.filled {
                let lot = ORDERS.load(&self.w.deps.storage, id).unwrap().lot_id;
                *claims.entry(lot).or_default() += (r.amount0 + r.amount1).u128();
            } else {
                o0 += r.amount0.u128();
                o1 += r.amount1.u128();
            }
        }
        for (lot_id, c) in claims {
            let lot = LOTS.load(&self.w.deps.storage, lot_id).unwrap();
            assert!(c <= lot.filled.unwrap().amount.u128());
        }
        assert!(
            o0 <= pool.balance0.u128(),
            "pool {pool_id} coin0 owes {o0} has {}",
            pool.balance0
        );
        assert!(
            o1 <= pool.balance1.u128(),
            "pool {pool_id} coin1 owes {o1} has {}",
            pool.balance1
        );
        // active liquidity matches positions and open lots
        let spacing = i32::from(pool.tick_spacing);
        let mut active = 0u128;
        for (_, p) in self.w.positions() {
            if p.pool_id == pool_id && p.lower_tick <= pool.tick && pool.tick < p.upper_tick {
                active += p.liquidity.u128();
            }
        }
        for (_, lot) in LOTS
            .range(&self.w.deps.storage, None, None, Order::Ascending)
            .map(Result::unwrap)
        {
            if lot.pool_id == pool_id
                && lot.filled.is_none()
                && lot.lower_tick <= pool.tick
                && pool.tick < lot.lower_tick + spacing
            {
                active += lot.liquidity.u128();
            }
        }
        assert_eq!(
            pool.liquidity.u128(),
            active,
            "pool {pool_id} active liquidity"
        );
        assert!(price(pool.tick) <= pool.sqrt_price && pool.sqrt_price <= price(pool.tick + 1));
    }

    /// The exact amount that takes the price of `pool_id` onto the next initialized tick in the direction.
    fn exact_to_next(&self, pool_id: u64, down: bool) -> Option<(String, u128)> {
        let pool = self.pool_of(pool_id);
        if pool.liquidity.is_zero() {
            return None;
        }
        let next = if down {
            TICKS
                .prefix(pool_id)
                .range(
                    &self.w.deps.storage,
                    None,
                    Some(cw_storage_plus::Bound::inclusive(pool.tick)),
                    Order::Descending,
                )
                .next()
        } else {
            TICKS
                .prefix(pool_id)
                .range(
                    &self.w.deps.storage,
                    Some(cw_storage_plus::Bound::exclusive(pool.tick)),
                    None,
                    Order::Ascending,
                )
                .next()
        }?
        .unwrap()
        .0;
        let target = price(next);
        let amount_in = if down {
            amount0_delta(target, pool.sqrt_price, pool.liquidity, true).ok()?
        } else {
            amount1_delta(pool.sqrt_price, target, pool.liquidity, true).ok()?
        };
        if amount_in.is_zero() {
            return None;
        }
        let keep = 10_000 - u128::from(pool.fee_bps);
        let fee = (amount_in.u128() * u128::from(pool.fee_bps)).div_ceil(keep);
        let d = if down { pool.denom0 } else { pool.denom1 };
        Some((d, amount_in.u128() + fee))
    }
}

fn place_msg(pool_id: u64, lower: i32) -> ExecuteMsg {
    ExecuteMsg::PlaceOrder {
        pool_id,
        lower_tick: lower,
    }
}

fn setup(wrap: bool) -> R {
    let mut w = World::with_pool();
    let admin = w.admin.clone();
    w.create(&admin, &[], USDC, OTHER, 5, price(0)).unwrap();
    if wrap {
        // fee growth just below the wrap, as after a very long life
        for id in [1u64, 2] {
            let mut p = POOLS.load(&w.deps.storage, id).unwrap();
            p.fee_growth0 = Uint256::MAX - Uint256::from(12_345u128);
            p.fee_growth1 = Uint256::MAX - Uint256::from(777u128);
            POOLS.save(&mut w.deps.storage, id, &p).unwrap();
        }
    }
    w.set_orders(Some(coin(1_000, ATOM)), None);
    let mut r = R {
        w,
        bank: Ledger::default(),
    };
    let f1 = [coin(1_000_000_000, ATOM), coin(1_000_000_000, USDC)];
    r.exec(
        &admin,
        &f1,
        ExecuteMsg::OpenPosition {
            pool_id: 1,
            lower_tick: -6000,
            upper_tick: 6000,
            min0: u(0),
            min1: u(0),
        },
    )
    .unwrap();
    let f2 = [coin(1_000_000_000, USDC), coin(1_000_000_000, OTHER)];
    r.exec(
        &admin,
        &f2,
        ExecuteMsg::OpenPosition {
            pool_id: 2,
            lower_tick: -3000,
            upper_tick: 3000,
            min0: u(0),
            min1: u(0),
        },
    )
    .unwrap();
    r
}

#[test]
fn two_pools_routes_and_exact_boundaries_keep_the_bank() {
    for (seed, wrap) in [
        (1u64, false),
        (4, true),
        (8, false),
        (21, true),
        (33, false),
        (57, true),
    ] {
        let mut rng = Rng(seed);
        let mut r = setup(wrap);
        let owners = [r.w.alice.clone(), r.w.bob.clone()];
        let (mut fills, mut exact, mut routes) = (0, 0, 0);
        for _ in 0..1200 {
            let who = owners[rng.range(0, 1) as usize].clone();
            let pool_id = rng.range(1, 2) as u64;
            let pool = r.pool_of(pool_id);
            let s = i32::from(pool.tick_spacing);
            let sell0 = rng.range(0, 1) == 0;
            let denom = if sell0 {
                pool.denom0.clone()
            } else {
                pool.denom1.clone()
            };
            match rng.range(0, 11) {
                0..=3 => {
                    let step = pool.tick.div_euclid(s);
                    let away = rng.range(0, 3) as i32;
                    let lower = if sell0 {
                        (step + 1 + away) * s
                    } else {
                        (step - 1 - away) * s
                    };
                    // dust too, in the pool without a minimum
                    let amount = if rng.range(0, 3) == 0 {
                        rng.range(1, 50) as u128
                    } else {
                        rng.range(2_000, 20_000_000) as u128
                    };
                    let _ = r.exec(&who, &[coin(amount, &denom)], place_msg(pool_id, lower));
                }
                4 => {
                    let ids = r.w.order_ids();
                    if !ids.is_empty() {
                        let id = ids[rng.range(0, ids.len() as i64 - 1) as usize];
                        let o = r.w.order(id);
                        let res = r.exec(&o.owner, &[], ExecuteMsg::CancelOrder { order_id: id });
                        assert_eq!(res.is_ok(), !o.filled);
                        if let Ok(res) = res {
                            // pays exactly what the query said
                            let (d0, d1) = {
                                let p = r.pool_of(o.pool_id);
                                (p.denom0, p.denom1)
                            };
                            assert_eq!(paid(&res, &o.owner, &d0), (o.amount0 + o.fees0).u128());
                            assert_eq!(paid(&res, &o.owner, &d1), (o.amount1 + o.fees1).u128());
                        }
                    }
                }
                5 => {
                    let ids = r.w.order_ids();
                    let filled: Vec<u64> = ids
                        .into_iter()
                        .filter(|i| r.w.order(*i).filled)
                        .take(30)
                        .collect();
                    if !filled.is_empty() {
                        let admin = r.w.admin.clone();
                        r.w.set_orders(None, Some(true));
                        r.exec(
                            &admin,
                            &[],
                            ExecuteMsg::ClaimOrders {
                                order_ids: filled.clone(),
                            },
                        )
                        .unwrap();
                        r.w.set_orders(None, Some(false));
                    }
                }
                6 => {
                    let lower = rng.range(-20, 19) as i32 * s;
                    let upper = lower + rng.range(1, 6) as i32 * s;
                    let (a0, a1) = (
                        rng.range(0, 50_000_000) as u128,
                        rng.range(0, 50_000_000) as u128,
                    );
                    let funds: Vec<Coin> = [coin(a0, &pool.denom0), coin(a1, &pool.denom1)]
                        .into_iter()
                        .filter(|c| !c.amount.is_zero())
                        .collect();
                    let _ = r.exec(
                        &who,
                        &funds,
                        ExecuteMsg::OpenPosition {
                            pool_id,
                            lower_tick: lower,
                            upper_tick: upper,
                            min0: u(0),
                            min1: u(0),
                        },
                    );
                }
                7 => {
                    let ps = r.w.positions();
                    let (id, p) = ps[rng.range(0, ps.len() as i64 - 1) as usize].clone();
                    if id > 2 {
                        r.exec(
                            &p.owner,
                            &[],
                            ExecuteMsg::Decrease {
                                position_id: id,
                                liquidity: p.liquidity,
                                min0: u(0),
                                min1: u(0),
                            },
                        )
                        .unwrap();
                    }
                }
                8 => {
                    // exactly onto the next tick, possibly the far end of a lot
                    let down = rng.range(0, 1) == 0;
                    if let Some((d, amount)) = r.exact_to_next(pool_id, down) {
                        let q = r.w.simulate(&[pool_id], &d, amount);
                        let res = r.exec(
                            &who,
                            &[coin(amount, &d)],
                            ExecuteMsg::Swap {
                                route: vec![pool_id],
                                min_out: u(0),
                                receiver: None,
                            },
                        );
                        assert_eq!(q.is_ok(), res.is_ok());
                        if let (Ok(q), Ok(res)) = (q, res) {
                            assert_eq!(paid(&res, &who, &q.out.denom), q.out.amount.u128());
                            fills += res
                                .attributes
                                .iter()
                                .filter(|a| a.key == "filled_lot")
                                .count();
                            exact += 1;
                        }
                    }
                }
                9 => {
                    // a route over both pools, either way
                    let (route, d) = if rng.range(0, 1) == 0 {
                        (vec![1u64, 2], ATOM)
                    } else {
                        (vec![2u64, 1], OTHER)
                    };
                    let amount = rng.range(1, 30_000_000) as u128;
                    let q = r.w.simulate(&route, d, amount);
                    let res = r.exec(
                        &who,
                        &[coin(amount, d)],
                        ExecuteMsg::Swap {
                            route,
                            min_out: u(0),
                            receiver: None,
                        },
                    );
                    assert_eq!(q.is_ok(), res.is_ok());
                    if let (Ok(q), Ok(res)) = (q, res) {
                        assert_eq!(paid(&res, &who, &q.out.denom), q.out.amount.u128());
                        fills += res
                            .attributes
                            .iter()
                            .filter(|a| a.key == "filled_lot")
                            .count();
                        routes += 1;
                    }
                }
                _ => {
                    let amount = rng.range(1, 30_000_000) as u128;
                    let q = r.w.simulate(&[pool_id], &denom, amount);
                    let res = r.exec(
                        &who,
                        &[coin(amount, &denom)],
                        ExecuteMsg::Swap {
                            route: vec![pool_id],
                            min_out: u(0),
                            receiver: None,
                        },
                    );
                    assert_eq!(q.is_ok(), res.is_ok());
                    if let (Ok(q), Ok(res)) = (q, res) {
                        assert_eq!(paid(&res, &who, &q.out.denom), q.out.amount.u128());
                        fills += res
                            .attributes
                            .iter()
                            .filter(|a| a.key == "filled_lot")
                            .count();
                    }
                }
            }
            r.check_bank();
            r.check_owed(1);
            r.check_owed(2);
        }
        assert!(
            fills > 50 && exact > 30 && routes > 30,
            "seed {seed}: fills {fills} exact {exact} routes {routes}"
        );
        // everyone leaves
        let admin = r.w.admin.clone();
        r.w.set_orders(None, Some(true));
        for id in r.w.order_ids() {
            let o = r.w.order(id);
            if o.filled {
                r.exec(
                    &admin,
                    &[],
                    ExecuteMsg::ClaimOrders {
                        order_ids: vec![id],
                    },
                )
                .unwrap();
            } else {
                r.exec(&o.owner, &[], ExecuteMsg::CancelOrder { order_id: id })
                    .unwrap();
            }
        }
        for (id, p) in r.w.positions() {
            r.exec(
                &p.owner,
                &[],
                ExecuteMsg::Decrease {
                    position_id: id,
                    liquidity: p.liquidity,
                    min0: u(0),
                    min1: u(0),
                },
            )
            .unwrap();
        }
        r.check_bank();
        assert!(LOTS.is_empty(&r.w.deps.storage));
        for id in [1u64, 2] {
            assert!(TICKS.prefix(id).is_empty(&r.w.deps.storage));
            let p = r.pool_of(id);
            println!(
                "seed {seed} pool {id}: dust left {} {}",
                p.balance0, p.balance1
            );
        }
    }
}

/// Old tick records (as written by 0.1.x) read and work with orders after the migration.
#[test]
fn old_tick_records_take_orders_after_the_migration() {
    let mut w = World::with_liquidity();
    // rewrite the stored ticks byte for byte in the old shape
    let keys: Vec<i32> = TICKS
        .prefix(1)
        .keys(&w.deps.storage, None, None, Order::Ascending)
        .map(Result::unwrap)
        .collect();
    for k in &keys {
        let t: Tick = TICKS.load(&w.deps.storage, (1, *k)).unwrap();
        let old = format!(
            r#"{{"liquidity_gross":"{}","liquidity_net":"{}","fee_outside0":"{}","fee_outside1":"{}"}}"#,
            t.liquidity_gross, t.liquidity_net, t.fee_outside0, t.fee_outside1
        );
        let key = TICKS.key((1, *k));
        w.deps.storage.set(&key, old.as_bytes());
    }
    CONTRACT_INFO
        .save(
            &mut w.deps.storage,
            &("redlion-amm-v3".into(), "0.1.0".into()),
        )
        .unwrap();
    crate::state::ORDER_CONFIG.remove(&mut w.deps.storage);
    migrate(w.deps.as_mut(), mock_env(), MigrateMsg {}).unwrap();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    // an order whose upper end is the old tick 6000
    w.place(&alice, ATOM, 5_000_000, 5940).unwrap();
    w.swap(&bob, USDC, 1_000_000_000, &[1])
        .unwrap_or_else(|e| panic!("{e}"));
    w.check_all();
}

/// A filled lot keeps its fee snapshot when its ticks are deleted and created again for a new lot.
#[test]
fn ticks_deleted_and_made_again_leave_a_filled_order_alone() {
    let mut w = World::with_liquidity();
    let (alice, bob, admin) = (w.alice.clone(), w.bob.clone(), w.admin.clone());
    w.place(&alice, ATOM, 10_000_000, 60).unwrap();
    w.swap(&bob, USDC, 100_000_000, &[1]).unwrap();
    let a = w.order(1);
    assert!(a.filled);
    // the step's ticks were used by the lot only, so they are gone
    assert!(TICKS.may_load(&w.deps.storage, (1, 60)).unwrap().is_none());
    assert!(TICKS.may_load(&w.deps.storage, (1, 120)).unwrap().is_none());
    // back below, new lot on the same step, many swaps through and around it
    w.swap(&bob, ATOM, 150_000_000, &[1]).unwrap();
    w.place(&admin, ATOM, 10_000_000, 60).unwrap();
    for i in 0..40 {
        let d = if i % 2 == 0 { USDC } else { ATOM };
        let _ = w.swap(&bob, d, 4_000_000, &[1]);
    }
    w.check_all();
    // the first order is paid what it showed at the fill
    let res = w.claim(&alice, &[1]).unwrap();
    assert_eq!(paid(&res, &alice, USDC), (a.amount1 + a.fees1).u128());
    assert_eq!(paid(&res, &alice, ATOM), a.fees0.u128());
    w.check_all();
}
