//! Limit orders.

use super::*;
use crate::msg::{OrderResponse, SimulateOrderResponse};
use crate::state::{OrderConfig, LOTS, ORDERS, ORDER_CONFIG};

impl World {
    /// Pool 1 with one wide position around price one.
    fn with_liquidity() -> World {
        let mut w = World::with_pool();
        let admin = w.admin.clone();
        w.open(&admin, 1_000_000_000, 1_000_000_000, -6000, 6000)
            .unwrap();
        w
    }

    fn place(
        &mut self,
        who: &Addr,
        denom: &str,
        amount: u128,
        lower: i32,
    ) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::PlaceOrder {
            pool_id: 1,
            lower_tick: lower,
        };
        self.run(who, &[coin(amount, denom)], msg)
    }

    fn cancel(&mut self, who: &Addr, id: u64) -> Result<Response, ContractError> {
        self.run(who, &[], ExecuteMsg::CancelOrder { order_id: id })
    }

    fn claim(&mut self, who: &Addr, ids: &[u64]) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::ClaimOrders {
            order_ids: ids.to_vec(),
        };
        self.run(who, &[], msg)
    }

    fn order(&self, id: u64) -> OrderResponse {
        self.get(QueryMsg::Order { order_id: id })
    }

    fn set_orders(&mut self, min: Option<Coin>, auto: Option<bool>) {
        let admin = self.admin.clone();
        let msg = ExecuteMsg::UpdateOrderConfig {
            min_order: min,
            auto_claim: auto,
        };
        self.run(&admin, &[], msg).unwrap();
    }

    fn order_ids(&self) -> Vec<u64> {
        ORDERS
            .keys(&self.deps.storage, None, None, Order::Ascending)
            .collect::<Result<_, _>>()
            .unwrap()
    }

    /// The pool holds enough for every position and open order; filled orders are covered by their lots; the
    /// ticks and the active liquidity match positions and open lots.
    fn check_all(&self) {
        let pool = self.pool();
        let spacing = i32::from(pool.tick_spacing);
        let (mut owe0, mut owe1, mut active) = (0u128, 0u128, 0u128);
        let mut ticks = std::collections::BTreeMap::<i32, (u128, i128)>::new();
        let mut add = |lower: i32, upper: i32, l: u128| {
            for (tick, sign) in [(lower, 1), (upper, -1)] {
                let t = ticks.entry(tick).or_default();
                t.0 += l;
                t.1 += sign * l as i128;
            }
            if lower <= pool.tick && pool.tick < upper {
                active += l;
            }
        };
        for (id, p) in self.positions() {
            let r = self.position(id);
            owe0 += (r.amount0 + r.fees0).u128();
            owe1 += (r.amount1 + r.fees1).u128();
            add(p.lower_tick, p.upper_tick, p.liquidity.u128());
        }
        for (_, lot) in LOTS
            .range(&self.deps.storage, None, None, Order::Ascending)
            .map(Result::unwrap)
        {
            if lot.filled.is_none() {
                add(
                    lot.lower_tick,
                    lot.lower_tick + spacing,
                    lot.liquidity.u128(),
                );
            }
        }
        let mut claims = std::collections::BTreeMap::<u64, u128>::new();
        for id in self.order_ids() {
            let r = self.order(id);
            owe0 += r.fees0.u128();
            owe1 += r.fees1.u128();
            if r.filled {
                let lot = ORDERS.load(&self.deps.storage, id).unwrap().lot_id;
                *claims.entry(lot).or_default() += (r.amount0 + r.amount1).u128();
            } else {
                owe0 += r.amount0.u128();
                owe1 += r.amount1.u128();
            }
        }
        for (lot_id, claimed) in claims {
            let kept = LOTS.load(&self.deps.storage, lot_id).unwrap();
            assert!(
                claimed <= kept.filled.unwrap().amount.u128(),
                "lot {lot_id}"
            );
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
        ticks.retain(|_, t| t.0 != 0);
        let stored: Vec<(i32, (u128, i128))> = TICKS
            .prefix(1)
            .range(&self.deps.storage, None, None, Order::Ascending)
            .map(|r| {
                r.map(|(k, t)| (k, (t.liquidity_gross.u128(), t.liquidity_net.i128())))
                    .unwrap()
            })
            .collect();
        assert_eq!(stored, ticks.into_iter().collect::<Vec<_>>());
    }
}

#[test]
fn an_order_goes_on_the_far_side_of_the_price() {
    let mut w = World::with_liquidity();
    let alice = w.alice.clone();
    // coin0 is sold above the price, coin1 below it
    for (denom, lower) in [(ATOM, 0), (ATOM, -60), (USDC, 0), (USDC, 60)] {
        let err = w.place(&alice, denom, 5_000_000, lower).unwrap_err();
        assert_eq!(err, ContractError::OrderPrice {}, "{denom} {lower}");
    }
    let err = w.place(&alice, ATOM, 5_000_000, 90).unwrap_err();
    assert_eq!(err, ContractError::BadRange { spacing: 60 });
    let err = w.place(&alice, OTHER, 5_000_000, 60).unwrap_err();
    assert!(matches!(err, ContractError::WrongFunds { .. }), "{err}");
    let err = w
        .run(
            &alice,
            &[coin(5_000_000, ATOM), coin(5_000_000, USDC)],
            ExecuteMsg::PlaceOrder {
                pool_id: 1,
                lower_tick: 60,
            },
        )
        .unwrap_err();
    assert!(matches!(err, ContractError::WrongFunds { .. }), "{err}");
    w.place(&alice, ATOM, 5_000_000, 60).unwrap();
    w.place(&alice, USDC, 5_000_000, -60).unwrap();
    w.check_all();
}

#[test]
fn a_filled_order_does_not_trade_back() {
    for (sell, buy, lower) in [(ATOM, USDC, 120), (USDC, ATOM, -180)] {
        let mut w = World::with_liquidity();
        let (alice, bob) = (w.alice.clone(), w.bob.clone());
        let active = w.pool().liquidity;
        let quote: SimulateOrderResponse = w.get(QueryMsg::SimulateOrder {
            pool_id: 1,
            lower_tick: lower,
            denom: sell.into(),
            amount: u(10_000_000),
        });
        w.place(&alice, sell, 10_000_000, lower).unwrap();
        let placed = w.order(1);
        assert_eq!(
            (placed.amount, placed.receive),
            (quote.amount, quote.receive)
        );
        assert!(!placed.filled);
        // ten coins at a price about 1.015 away from one
        assert!(quote.receive.u128() > 10_100_000, "{}", quote.receive);
        let err = w.claim(&alice, &[1]).unwrap_err();
        assert_eq!(err, ContractError::OrderNotFilled { order_id: 1 });

        // buy the coin the order sells until the price is well past it
        let q = w.simulate(&[1], buy, 80_000_000).unwrap();
        let res = w.swap(&bob, buy, 80_000_000, &[1]).unwrap();
        assert_eq!(paid(&res, &bob, sell), q.out.amount.u128());
        assert!(res.attributes.iter().any(|a| a.key == "filled_lot"));
        w.check_all();
        let done = w.order(1);
        assert!(done.filled);
        assert_eq!(done.amount0 + done.amount1, quote.receive);
        assert!(!(done.fees0 + done.fees1).is_zero());
        let err = w.cancel(&alice, 1).unwrap_err();
        assert_eq!(err, ContractError::OrderFilled { order_id: 1 });

        // and back again: the order keeps what it got
        w.swap(&bob, sell, 160_000_000, &[1]).unwrap();
        assert_eq!(w.order(1).amount0 + w.order(1).amount1, quote.receive);
        assert_eq!(w.pool().liquidity, active);
        w.check_all();

        let fees = (w.order(1).fees0, w.order(1).fees1);
        let res = w.claim(&alice, &[1]).unwrap();
        let (fee_sell, fee_buy) = if sell == ATOM {
            (fees.0, fees.1)
        } else {
            (fees.1, fees.0)
        };
        assert_eq!(paid(&res, &alice, sell), fee_sell.u128());
        assert_eq!(paid(&res, &alice, buy), (quote.receive + fee_buy).u128());
        assert!(w.order_ids().is_empty() && LOTS.is_empty(&w.deps.storage));
        w.check_all();
    }
}

#[test]
fn a_partly_filled_order_can_be_cancelled() {
    let mut w = World::with_liquidity();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.place(&alice, ATOM, 10_000_000, 60).unwrap();
    // to somewhere inside the step
    while w.pool().tick < 80 {
        w.swap(&bob, USDC, 500_000, &[1]).unwrap();
    }
    assert!(w.pool().tick < 120);
    let now = w.order(1);
    assert!(!now.filled && !now.amount0.is_zero() && !now.amount1.is_zero());
    let err = w.cancel(&bob, 1).unwrap_err();
    assert_eq!(err, ContractError::Unauthorized {});
    let res = w.cancel(&alice, 1).unwrap();
    assert_eq!(paid(&res, &alice, ATOM), (now.amount0 + now.fees0).u128());
    assert_eq!(paid(&res, &alice, USDC), (now.amount1 + now.fees1).u128());
    assert!(w.order_ids().is_empty() && LOTS.is_empty(&w.deps.storage));
    w.check_all();
    // nothing is left to fill
    let res = w.swap(&bob, USDC, 20_000_000, &[1]).unwrap();
    assert!(!res.attributes.iter().any(|a| a.key == "filled_lot"));
    w.check_all();
}

#[test]
fn orders_of_a_step_share_a_lot_until_it_is_filled() {
    let mut w = World::with_liquidity();
    let (alice, bob, admin) = (w.alice.clone(), w.bob.clone(), w.admin.clone());
    w.place(&alice, ATOM, 10_000_000, 60).unwrap();
    w.place(&bob, ATOM, 30_000_000, 60).unwrap();
    // the next step, so that one swap fills two lots whose ticks touch
    w.place(&alice, ATOM, 10_000_000, 120).unwrap();
    let lot = |w: &World, id| ORDERS.load(&w.deps.storage, id).unwrap().lot_id;
    assert_eq!(lot(&w, 1), lot(&w, 2));
    assert_ne!(lot(&w, 1), lot(&w, 3));
    w.check_all();

    w.swap(&bob, USDC, 100_000_000, &[1]).unwrap();
    assert!(w.order(1).filled && w.order(2).filled && w.order(3).filled);
    let (one, three) = (w.order(1).amount1.u128(), w.order(2).amount1.u128());
    assert!(three.abs_diff(3 * one) <= 3, "{one} {three}");
    w.check_all();

    // back under the step: a new order there opens a new lot and does not share the old one's takings
    w.swap(&bob, ATOM, 120_000_000, &[1]).unwrap();
    w.place(&admin, ATOM, 10_000_000, 60).unwrap();
    assert_ne!(lot(&w, 4), lot(&w, 1));
    assert!(!w.order(4).filled);
    w.check_all();
    w.claim(&alice, &[1, 3]).unwrap();
    w.claim(&bob, &[2]).unwrap();
    w.cancel(&admin, 4).unwrap();
    w.check_all();
}

#[test]
fn an_order_below_the_price_and_one_above_share_a_tick() {
    let mut w = World::with_liquidity();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.place(&alice, ATOM, 10_000_000, 60).unwrap();
    // fill it, then buy back below the same ticks
    w.swap(&bob, USDC, 100_000_000, &[1]).unwrap();
    w.place(&alice, USDC, 10_000_000, 60).unwrap();
    w.place(&alice, ATOM, 10_000_000, w.pool().tick / 60 * 60 + 60)
        .unwrap();
    w.check_all();
    w.swap(&bob, ATOM, 150_000_000, &[1]).unwrap();
    assert!(w.order(2).filled);
    w.check_all();
}

#[test]
fn only_the_owner_claims_unless_automatic() {
    let mut w = World::with_liquidity();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.place(&alice, ATOM, 10_000_000, 60).unwrap();
    w.place(&alice, ATOM, 10_000_000, 60).unwrap();
    w.swap(&bob, USDC, 100_000_000, &[1]).unwrap();
    let err = w.claim(&bob, &[1]).unwrap_err();
    assert_eq!(err, ContractError::Unauthorized {});
    let err = w.claim(&alice, &[1, 1]).unwrap_err();
    assert_eq!(err, ContractError::NoSuchOrder { order_id: 1 });
    let err = w.claim(&alice, &[]).unwrap_err();
    assert_eq!(err, ContractError::BadClaim { max: 30 });

    w.set_orders(None, Some(true));
    let receive = w.order(1).receive;
    let res = w.claim(&bob, &[1]).unwrap();
    assert!(paid(&res, &alice, USDC) >= receive.u128());
    assert_eq!(paid(&res, &bob, USDC), 0);
    // automatic claiming gives no right to cancel
    w.place(&alice, ATOM, 10_000_000, w.pool().tick / 60 * 60 + 60)
        .unwrap();
    let err = w.cancel(&bob, 3).unwrap_err();
    assert_eq!(err, ContractError::Unauthorized {});
    w.check_all();
}

#[test]
fn the_admin_sets_the_smallest_order() {
    let mut w = World::with_liquidity();
    let alice = w.alice.clone();
    let cfg: OrderConfig = w.get(QueryMsg::OrderConfig {});
    assert_eq!(
        (cfg.min_order, cfg.auto_claim),
        (coin(1_000_000, ATOM), false)
    );
    let err = w.place(&alice, ATOM, 900_000, 60).unwrap_err();
    assert!(matches!(err, ContractError::OrderTooSmall { .. }), "{err}");
    let err = w.place(&alice, USDC, 900_000, -120).unwrap_err();
    assert!(matches!(err, ContractError::OrderTooSmall { .. }), "{err}");
    let err = w
        .run(
            &alice,
            &[],
            ExecuteMsg::UpdateOrderConfig {
                min_order: Some(coin(1, ATOM)),
                auto_claim: None,
            },
        )
        .unwrap_err();
    assert_eq!(err, ContractError::Unauthorized {});
    w.set_orders(Some(coin(100_000, ATOM)), None);
    w.place(&alice, ATOM, 900_000, 60).unwrap();
    w.check_all();
}

#[test]
fn a_pause_and_the_caps_stop_new_orders_only() {
    let mut w = World::with_liquidity();
    let (alice, bob, admin) = (w.alice.clone(), w.bob.clone(), w.admin.clone());
    w.place(&alice, ATOM, 10_000_000, 60).unwrap();
    w.place(&alice, ATOM, 10_000_000, 600).unwrap();
    w.swap(&bob, USDC, 60_000_000, &[1]).unwrap();
    let held = w.pool().balance0.u128();
    w.run(&admin, &[], update_pool(None, None, Some(held), None))
        .unwrap();
    let err = w.place(&alice, ATOM, 5_000_000, 600).unwrap_err();
    assert!(matches!(err, ContractError::CapExceeded { .. }), "{err}");
    w.run(&admin, &[], ExecuteMsg::Pause { pool_id: None })
        .unwrap();
    let err = w.place(&alice, USDC, 5_000_000, -600).unwrap_err();
    assert_eq!(err, ContractError::Paused {});
    w.claim(&alice, &[1]).unwrap();
    w.cancel(&alice, 2).unwrap();
    w.check_all();
}

#[test]
fn migration_adds_the_order_settings_once() {
    let mut w = World::with_liquidity();
    ORDER_CONFIG.remove(&mut w.deps.storage);
    migrate(w.deps.as_mut(), mock_env(), MigrateMsg {}).unwrap();
    let cfg: OrderConfig = w.get(QueryMsg::OrderConfig {});
    assert_eq!(cfg.min_order, coin(1_000_000, ATOM));
    w.set_orders(Some(coin(5, ATOM)), Some(true));
    migrate(w.deps.as_mut(), mock_env(), MigrateMsg {}).unwrap();
    let cfg: OrderConfig = w.get(QueryMsg::OrderConfig {});
    assert_eq!((cfg.min_order, cfg.auto_claim), (coin(5, ATOM), true));
    // ticks without orders are stored as before the orders existed
    let raw = TICKS.key((1, -6000)).may_load(&w.deps.storage).unwrap();
    let text = String::from_utf8(cosmwasm_std::to_json_vec(&raw.unwrap()).unwrap()).unwrap();
    assert!(!text.contains("sell"), "{text}");
}

#[test]
fn an_order_the_contract_could_not_count_is_refused() {
    let mut w = World::with_liquidity();
    let alice = w.alice.clone();
    let ask = QueryMsg::SimulateOrder {
        pool_id: 1,
        lower_tick: 800_040,
        denom: ATOM.into(),
        amount: u(1_000_000_000),
    };
    assert!(query(w.deps.as_ref(), mock_env(), ask).is_err());
    let err = w.place(&alice, ATOM, 1_000_000_000, 800_040).unwrap_err();
    assert!(matches!(err, ContractError::Math(_)), "{err}");
    assert!(w.order_ids().is_empty());
    w.check_all();
}

#[test]
fn a_full_tick_fails_the_simulation_like_the_message() {
    let mut w = World::with_liquidity();
    let alice = w.alice.clone();
    let full = crate::contract::max_per_tick(60);
    let record = crate::state::Tick {
        liquidity_gross: full,
        ..Default::default()
    };
    TICKS.save(&mut w.deps.storage, (1, 120), &record).unwrap();
    let ask = QueryMsg::SimulateOrder {
        pool_id: 1,
        lower_tick: 60,
        denom: ATOM.into(),
        amount: u(10_000_000),
    };
    let err = query(w.deps.as_ref(), mock_env(), ask).unwrap_err();
    assert_eq!(err, ContractError::TickFull {});
    let err = w.place(&alice, ATOM, 10_000_000, 60).unwrap_err();
    assert_eq!(err, ContractError::TickFull {});
}

#[path = "tests_orders_pools.rs"]
mod pools;

#[test]
fn random_orders_positions_and_swaps_keep_the_books() {
    for seed in [2, 7, 11, 13] {
        let mut rng = Rng(seed);
        let mut w = World::with_liquidity();
        w.set_orders(Some(coin(1_000, ATOM)), None);
        let owners = [w.alice.clone(), w.bob.clone()];
        let (mut placed, mut claimed, mut cancelled) = (0, 0, 0);
        for _ in 0..900 {
            let who = owners[rng.range(0, 1) as usize].clone();
            let ids = w.order_ids();
            let pick = (!ids.is_empty()).then(|| {
                let id = ids[rng.range(0, ids.len() as i64 - 1) as usize];
                (id, w.order(id))
            });
            let denom = if rng.range(0, 1) == 0 { ATOM } else { USDC };
            match (rng.range(0, 9), pick) {
                (0..=2, _) => {
                    // near the price, on the side the coin goes
                    let step = w.pool().tick.div_euclid(60);
                    let away = rng.range(0, 4) as i32;
                    let lower = if denom == ATOM {
                        (step + 1 + away) * 60
                    } else {
                        (step - 1 - away) * 60
                    };
                    let amount = rng.range(2_000, 20_000_000) as u128;
                    placed += u32::from(w.place(&who, denom, amount, lower).is_ok());
                }
                (3, Some((id, o))) => {
                    if w.cancel(&o.owner, id).is_ok() {
                        assert!(!o.filled);
                        cancelled += 1;
                    } else {
                        assert!(o.filled);
                    }
                }
                (4, Some((id, o))) => {
                    assert_eq!(w.claim(&o.owner, &[id]).is_ok(), o.filled);
                    claimed += u32::from(o.filled);
                }
                (5, _) => {
                    let lower = rng.range(-20, 19) as i32 * 60;
                    let upper = lower + rng.range(1, 20) as i32 * 60;
                    let (a0, a1) = (
                        rng.range(0, 50_000_000) as u128,
                        rng.range(0, 50_000_000) as u128,
                    );
                    let _ = w.open(&who, a0, a1, lower, upper);
                }
                (6, _) => {
                    let positions = w.positions();
                    let at = rng.range(0, positions.len() as i64 - 1) as usize;
                    let (id, p) = positions[at].clone();
                    if id != 1 {
                        w.decrease(&p.owner, id, p.liquidity).unwrap();
                    }
                }
                _ => {
                    let amount = rng.range(1, 40_000_000) as u128;
                    let quote = w.simulate(&[1], denom, amount);
                    let res = w.swap(&who, denom, amount, &[1]);
                    assert_eq!(quote.is_ok(), res.is_ok());
                    if let (Ok(q), Ok(r)) = (quote, res) {
                        assert_eq!(paid(&r, &who, &q.out.denom), q.out.amount.u128());
                    }
                    w.check_price();
                }
            }
            w.check_all();
        }
        assert!(
            placed > 150 && claimed > 15 && cancelled > 20,
            "seed {seed}: {placed} placed, {claimed} claimed, {cancelled} cancelled"
        );

        // everyone can leave
        for id in w.order_ids() {
            let o = w.order(id);
            if o.filled {
                w.claim(&o.owner, &[id]).unwrap();
            } else {
                w.cancel(&o.owner, id).unwrap();
            }
        }
        for (id, p) in w.positions() {
            w.decrease(&p.owner, id, p.liquidity).unwrap();
        }
        assert!(LOTS.is_empty(&w.deps.storage));
        assert!(w.pool().liquidity.is_zero() && TICKS.prefix(1).is_empty(&w.deps.storage));
    }
}
