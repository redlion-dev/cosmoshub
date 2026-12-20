//! Rewards for liquidity.

use std::collections::BTreeMap;

use super::*;
use crate::msg::{IncentivesResponse, OrderResponse};
use crate::state::{LOTS, MAX_DURATION, MIN_DURATION};

const DAY: u64 = 86_400;
const WEEK: u64 = 7 * DAY;
/// The reward coin of most tests; not a coin of pool 1.
const R: &str = OTHER;

impl World {
    /// Pool 1, with rewards allowed in the three coins.
    fn rewarded() -> World {
        let mut w = World::with_pool();
        for d in [R, ATOM, USDC] {
            w.allow(d, 1_000).unwrap();
        }
        w
    }

    fn allow(&mut self, denom: &str, min: u128) -> Result<Response, ContractError> {
        let admin = self.admin.clone();
        let msg = ExecuteMsg::SetRewardDenom {
            denom: denom.into(),
            min_amount: u(min),
        };
        self.run(&admin, &[], msg)
    }

    fn fund(
        &mut self,
        who: &Addr,
        pool_id: u64,
        denom: &str,
        amount: u128,
        duration_secs: u64,
    ) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::AddIncentive {
            pool_id,
            duration_secs,
        };
        self.run(who, &[coin(amount, denom)], msg)
    }

    fn reclaim(&mut self, who: &Addr, program_id: u64) -> Result<Response, ContractError> {
        let msg = ExecuteMsg::ReclaimIncentive {
            pool_id: 1,
            program_id,
        };
        self.run(who, &[], msg)
    }

    fn take_rewards(&mut self, who: &Addr) -> Response {
        self.run(who, &[], ExecuteMsg::ClaimRewards { denoms: None })
            .unwrap()
    }

    fn set_aside(&self, who: &Addr) -> Vec<Coin> {
        self.get(QueryMsg::RewardBalance {
            owner: who.to_string(),
        })
    }

    fn programs(&self) -> IncentivesResponse {
        self.get(QueryMsg::Incentives {
            pool_id: 1,
            ended_after: None,
            limit: None,
        })
    }

    fn reward_of(&self, position_id: u64, denom: &str) -> u128 {
        self.position(position_id)
            .rewards
            .iter()
            .filter(|c| c.denom == denom)
            .map(|c| c.amount.u128())
            .sum()
    }

    fn order_at(&mut self, who: &Addr, denom: &str, amount: u128, lower: i32) -> u64 {
        let msg = ExecuteMsg::PlaceOrder {
            pool_id: 1,
            lower_tick: lower,
        };
        let res = self.run(who, &[coin(amount, denom)], msg).unwrap();
        let id = res.attributes.iter().find(|a| a.key == "order_id").unwrap();
        id.value.parse().unwrap()
    }

    fn limit_order(&self, id: u64) -> OrderResponse {
        self.get(QueryMsg::Order { order_id: id })
    }

    fn held(&self, pool_id: u64, denom: &str) -> u128 {
        POOLS
            .load(&self.deps.storage, pool_id)
            .unwrap()
            .rewards
            .iter()
            .filter(|s| s.denom == denom)
            .map(|s| s.held.u128())
            .sum()
    }
}

impl World {
    /// Every position and order with its pool, range, liquidity (none once filled) and rewards shown.
    fn holders(&self) -> Vec<(u64, i32, i32, u128, Vec<Coin>)> {
        let mut all = vec![];
        for (id, p) in self.positions() {
            let shown = self.position(id).rewards;
            all.push((
                p.pool_id,
                p.lower_tick,
                p.upper_tick,
                p.liquidity.u128(),
                shown,
            ));
        }
        for (id, o) in crate::state::ORDERS
            .range(&self.deps.storage, None, None, Order::Ascending)
            .map(Result::unwrap)
        {
            let lot = LOTS.load(&self.deps.storage, o.lot_id).unwrap();
            let active = if lot.filled.is_some() {
                0
            } else {
                o.liquidity.u128()
            };
            let spacing = i32::from(
                POOLS
                    .load(&self.deps.storage, lot.pool_id)
                    .unwrap()
                    .tick_spacing,
            );
            let shown = self.limit_order(id).rewards;
            let upper = lot.lower_tick + spacing;
            all.push((lot.pool_id, lot.lower_tick, upper, active, shown));
        }
        all
    }

    /// Lets time pass and compares what every holder got with a count of its own: the programs' totals
    /// spread over time, shared by the liquidity whose range holds the price. Returns how many nonzero
    /// shares were compared.
    fn pass_and_check_shares(&mut self, seconds: u64) -> u32 {
        let now = mock_env().block.time.seconds() + self.later;
        let before = self.holders();
        self.later += seconds;
        let after = self.holders();
        let mut compared = 0;
        for pool_id in [1u64, 2] {
            let pool = POOLS.load(&self.deps.storage, pool_id).unwrap();
            let holds = |low: i32, high: i32| low <= pool.tick && pool.tick < high;
            let active: u128 = before
                .iter()
                .filter(|h| h.0 == pool_id && holds(h.1, h.2))
                .map(|h| h.3)
                .sum();
            assert_eq!(active, pool.liquidity.u128(), "pool {pool_id}");
            let programs = crate::state::PROGRAMS
                .may_load(&self.deps.storage, pool_id)
                .unwrap()
                .unwrap_or_default();
            for (slot, s) in pool.rewards.iter().enumerate() {
                // emitted in the interval, in millionths of a unit
                let emitted: u128 = programs
                    .iter()
                    .filter(|p| usize::from(p.slot) == slot)
                    .map(|p| {
                        let overlap = (now + seconds).min(p.end).saturating_sub(now.max(p.start));
                        p.total.u128() * 1_000_000 * u128::from(overlap)
                            / u128::from(p.end - p.start)
                    })
                    .sum();
                let of = |coins: &[Coin]| -> u128 {
                    coins
                        .iter()
                        .filter(|c| c.denom == s.denom)
                        .map(|c| c.amount.u128())
                        .sum()
                };
                for (old, new) in before.iter().zip(&after) {
                    if old.0 != pool_id {
                        continue;
                    }
                    let want = if holds(old.1, old.2) && old.3 > 0 {
                        (Uint256::from(emitted) * Uint256::from(old.3) / Uint256::from(active))
                            .to_string()
                            .parse::<u128>()
                            .unwrap()
                            / 1_000_000
                    } else {
                        0
                    };
                    let got = of(&new.4) - of(&old.4);
                    assert!(
                        got.abs_diff(want) <= 2,
                        "pool {pool_id} {}: range {}..{} at {} got {got}, want {want}",
                        s.denom,
                        old.1,
                        old.2,
                        pool.tick
                    );
                    compared += u32::from(want > 0);
                }
            }
        }
        compared
    }
}

/// `got` is `want` less at most a few units lost to rounding down.
fn close(got: u128, want: u128) {
    assert!(got <= want && want - got <= 3, "got {got}, want {want}");
}

#[test]
fn rewards_are_shared_by_active_liquidity_over_time() {
    let mut w = World::rewarded();
    let (alice, bob, admin) = (w.alice.clone(), w.bob.clone(), w.admin.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    w.fund(&admin, 1, R, 7_000_000, WEEK).unwrap();
    assert_eq!(w.reward_of(1, R), 0);
    w.later = DAY;
    close(w.reward_of(1, R), 1_000_000);
    // bob joins with the same: from now on half each
    w.open(&bob, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    w.later = 3 * DAY;
    close(w.reward_of(1, R), 2_000_000);
    close(w.reward_of(2, R), 1_000_000);
    let res = w.collect(&alice, 1).unwrap();
    assert_eq!(paid(&res, &alice, R), 0, "set aside, not sent");
    close(paid(&w.take_rewards(&alice), &alice, R), 2_000_000);
    assert_eq!(w.reward_of(1, R), 0);
    assert_eq!(
        w.collect(&alice, 1).unwrap_err(),
        ContractError::ZeroAmount {}
    );
    // after the end nothing more comes
    w.later = 30 * DAY;
    close(w.reward_of(1, R), 2_000_000);
    close(w.reward_of(2, R), 3_000_000);
    let all = w.position(2).position.liquidity;
    let res = w.decrease(&bob, 2, all).unwrap();
    assert_eq!(paid(&res, &bob, R), 0);
    close(paid(&w.take_rewards(&bob), &bob, R), 3_000_000);
    w.collect(&alice, 1).unwrap();
    assert!(w.held(1, R) <= 6, "dust {}", w.held(1, R));
    assert!(w.programs().running.is_empty());
    w.check();
}

#[test]
fn only_the_range_that_holds_the_price_earns() {
    let mut w = World::rewarded();
    let (alice, bob, admin) = (w.alice.clone(), w.bob.clone(), w.admin.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    // above the price: coin0 only
    w.open(&bob, 1_000_000_000, 0, 600, 1200).unwrap();
    w.fund(&admin, 1, R, 7_000_000, WEEK).unwrap();
    w.later = DAY;
    close(w.reward_of(1, R), 1_000_000);
    assert_eq!(w.reward_of(2, R), 0);
    // the price moves into bob's range
    w.swap(&admin, USDC, 1_300_000_000, &[1]).unwrap();
    assert!((600..1200).contains(&w.pool().tick), "{}", w.pool().tick);
    w.later = 3 * DAY;
    close(w.reward_of(1, R), 1_000_000);
    close(w.reward_of(2, R), 2_000_000);
    // and back again
    w.swap(&admin, ATOM, 800_000_000, &[1]).unwrap();
    assert!((-600..600).contains(&w.pool().tick), "{}", w.pool().tick);
    w.later = 7 * DAY;
    close(w.reward_of(1, R), 5_000_000);
    close(w.reward_of(2, R), 2_000_000);
    w.check();
}

#[test]
fn what_nobody_could_earn_goes_back_to_the_funder() {
    let mut w = World::rewarded();
    let (alice, bob) = (w.alice.clone(), w.bob.clone());
    w.fund(&bob, 1, R, 7_000_000, WEEK).unwrap();
    w.later = 2 * DAY;
    // nobody was there for two days
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    close(w.programs().running[0].idle.u128(), 2_000_000);
    assert_eq!(
        w.reclaim(&bob, 1).unwrap_err(),
        ContractError::ProgramRunning { program_id: 1 }
    );
    w.later = 8 * DAY;
    // ended, not yet written by any message
    let seen = w.programs();
    assert!(seen.running.is_empty());
    close(seen.ended[0].idle.u128(), 2_000_000);
    assert_eq!(
        w.reclaim(&alice, 1).unwrap_err(),
        ContractError::Unauthorized {}
    );
    let res = w.reclaim(&bob, 1).unwrap();
    close(paid(&res, &bob, R), 2_000_000);
    assert_eq!(
        w.reclaim(&bob, 1).unwrap_err(),
        ContractError::NoSuchProgram { program_id: 1 }
    );
    w.collect(&alice, 1).unwrap();
    close(paid(&w.take_rewards(&alice), &alice, R), 5_000_000);
}

#[test]
fn programs_run_side_by_side_and_a_small_one_dilutes_nothing() {
    let mut w = World::rewarded();
    let (alice, bob, admin) = (w.alice.clone(), w.bob.clone(), w.admin.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    w.fund(&admin, 1, R, 7_000_000, WEEK).unwrap();
    w.fund(&bob, 1, R, 9_000, MAX_DURATION).unwrap();
    w.later = DAY;
    close(w.reward_of(1, R), 1_000_000 + 100);
    assert_eq!(w.programs().running.len(), 2);
    assert_eq!(w.pool().rewards.len(), 1);
}

#[test]
fn a_reward_in_a_coin_of_the_pool_stays_apart_from_it() {
    let mut w = World::rewarded();
    let (alice, admin) = (w.alice.clone(), w.admin.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    let before = w.pool();
    w.fund(&admin, 1, ATOM, 7_000_000, WEEK).unwrap();
    assert_eq!(w.pool().balance0, before.balance0);
    w.earn(5_000, 0);
    w.later = WEEK;
    let held = w.position(1);
    let res = w.collect(&alice, 1).unwrap();
    // the fee leaves now, the reward when it is asked for
    assert_eq!(paid(&res, &alice, ATOM), held.fees0.u128());
    close(paid(&w.take_rewards(&alice), &alice, ATOM), 7_000_000);
    assert_eq!(w.pool().balance0, before.balance0 + u(5_000) - held.fees0);
    w.check();
}

#[test]
fn orders_earn_while_the_price_is_in_their_step() {
    let mut w = World::rewarded();
    let (alice, bob, admin) = (w.alice.clone(), w.bob.clone(), w.admin.clone());
    w.open(&admin, 1_000_000_000, 1_000_000_000, -6000, 6000)
        .unwrap();
    w.fund(&admin, 1, R, 7_000_000, WEEK).unwrap();
    let a = w.order_at(&alice, ATOM, 100_000_000, 60);
    let b = w.order_at(&bob, ATOM, 100_000_000, 60);
    w.later = DAY;
    assert!(w.limit_order(a).rewards.is_empty(), "ahead of the price");
    // into the step
    w.swap(&admin, USDC, 30_000_000, &[1]).unwrap();
    assert!((60..120).contains(&w.pool().tick), "{}", w.pool().tick);
    w.later = 2 * DAY;
    let got = w.limit_order(a).rewards[0].amount.u128();
    assert!(got > 100_000, "{got}");
    // cancelling pays it
    let res = w
        .run(&bob, &[], ExecuteMsg::CancelOrder { order_id: b })
        .unwrap();
    assert_eq!(paid(&res, &bob, R), 0);
    close(paid(&w.take_rewards(&bob), &bob, R), got);
    // through the step: filled, and nothing more after that
    w.swap(&admin, USDC, 400_000_000, &[1]).unwrap();
    assert!(w.limit_order(a).filled);
    let at_fill = w.limit_order(a).rewards[0].amount.u128();
    w.later = 6 * DAY;
    assert_eq!(w.limit_order(a).rewards[0].amount.u128(), at_fill);
    // claimed by somebody else: the reward is set aside for the owner, not for whoever called
    let auto = ExecuteMsg::UpdateOrderConfig {
        min_order: None,
        auto_claim: Some(true),
    };
    w.run(&admin, &[], auto).unwrap();
    let res = w
        .run(&bob, &[], ExecuteMsg::ClaimOrders { order_ids: vec![a] })
        .unwrap();
    assert!(w.set_aside(&bob).is_empty(), "bob has taken his own");
    assert_eq!(w.set_aside(&alice), vec![coin(at_fill, R)]);
    assert_eq!(paid(&res, &alice, R), 0);
    assert_eq!(paid(&w.take_rewards(&alice), &alice, R), at_fill);
}

#[test]
fn what_may_be_added_is_checked() {
    let mut w = World::rewarded();
    let (alice, admin) = (w.alice.clone(), w.admin.clone());
    assert_eq!(
        w.run(
            &alice,
            &[],
            ExecuteMsg::SetRewardDenom {
                denom: R.into(),
                min_amount: u(1)
            }
        )
        .unwrap_err(),
        ContractError::Unauthorized {}
    );
    assert!(w.allow("unothing", 1).is_err());
    assert!(matches!(
        w.fund(&alice, 1, "ujunk", 5_000, WEEK).unwrap_err(),
        ContractError::RewardDenomNotAllowed { .. }
    ));
    assert!(matches!(
        w.fund(&alice, 1, R, 999, WEEK).unwrap_err(),
        ContractError::IncentiveTooSmall { .. }
    ));
    for bad in [MIN_DURATION - 1, MAX_DURATION + 1] {
        assert!(matches!(
            w.fund(&alice, 1, R, 5_000, bad).unwrap_err(),
            ContractError::BadDuration { .. }
        ));
    }
    assert!(w.fund(&alice, 9, R, 5_000, WEEK).is_err());
    for _ in 0..8 {
        w.fund(&alice, 1, R, 5_000, WEEK).unwrap();
    }
    assert_eq!(
        w.fund(&alice, 1, R, 5_000, WEEK).unwrap_err(),
        ContractError::TooManyPrograms { max: 8 }
    );
    // ended ones make room
    w.later = WEEK;
    w.fund(&alice, 1, ATOM, 5_000, WEEK).unwrap();
    w.fund(&alice, 1, USDC, 5_000, WEEK).unwrap();
    w.deps.querier.bank.update_balance(
        &alice,
        vec![coin(1, ATOM), coin(1, USDC), coin(1, R), coin(1, "ufourth")],
    );
    w.allow("ufourth", 1).unwrap();
    assert_eq!(
        w.fund(&alice, 1, "ufourth", 5_000, WEEK).unwrap_err(),
        ContractError::TooManyRewards { max: 3 }
    );
    w.run(
        &admin,
        &[],
        ExecuteMsg::RemoveRewardDenom { denom: R.into() },
    )
    .unwrap();
    assert!(matches!(
        w.fund(&alice, 1, R, 5_000, WEEK).unwrap_err(),
        ContractError::RewardDenomNotAllowed { .. }
    ));
}

#[test]
fn a_pause_stops_new_programs_and_never_money_going_out() {
    let mut w = World::rewarded();
    let (alice, admin) = (w.alice.clone(), w.admin.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    w.fund(&admin, 1, R, 7_000_000, WEEK).unwrap();
    w.run(&admin, &[], ExecuteMsg::Pause { pool_id: None })
        .unwrap();
    assert_eq!(
        w.fund(&admin, 1, R, 7_000_000, WEEK).unwrap_err(),
        ContractError::Paused {}
    );
    w.later = DAY;
    w.collect(&alice, 1).unwrap();
    close(paid(&w.take_rewards(&alice), &alice, R), 1_000_000);
    let all = w.position(1).position.liquidity;
    w.decrease(&alice, 1, all).unwrap();
}

/// Nothing that returns a provider's own coins sends a reward coin with them, so a reward coin the bank
/// refuses to move holds nothing back; each coin can be taken alone.
#[test]
fn rewards_leave_only_when_asked_for() {
    let mut w = World::rewarded();
    let (alice, admin) = (w.alice.clone(), w.admin.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    w.fund(&admin, 1, R, 7_000_000, WEEK).unwrap();
    w.fund(&admin, 1, USDC, 7_000_000, WEEK).unwrap();
    w.later = WEEK;
    let all = w.position(1).position.liquidity;
    let res = w.decrease(&alice, 1, all).unwrap();
    assert_eq!(paid(&res, &alice, R), 0);
    let set = w.set_aside(&alice);
    assert_eq!(set.len(), 2);
    // taken during a pause too, one coin without the other
    w.run(&admin, &[], ExecuteMsg::Pause { pool_id: None })
        .unwrap();
    let only = ExecuteMsg::ClaimRewards {
        denoms: Some(vec![USDC.into(), USDC.into()]),
    };
    let res = w.run(&alice, &[], only.clone()).unwrap();
    close(paid(&res, &alice, USDC), 7_000_000);
    assert_eq!(paid(&res, &alice, R), 0);
    assert_eq!(
        w.run(&alice, &[], only).unwrap_err(),
        ContractError::ZeroAmount {}
    );
    close(paid(&w.take_rewards(&alice), &alice, R), 7_000_000);
    assert!(w.set_aside(&alice).is_empty());
    assert_eq!(
        w.run(&admin, &[], ExecuteMsg::ClaimRewards { denoms: None })
            .unwrap_err(),
        ContractError::ZeroAmount {}
    );
}

/// Records written before the rewards existed load, and positions opened then earn from the first program on.
#[test]
fn state_without_rewards_migrates_and_earns() {
    let mut w = World::with_pool();
    let (alice, admin) = (w.alice.clone(), w.admin.clone());
    w.open(&alice, 1_000_000_000, 1_000_000_000, -600, 600)
        .unwrap();
    w.earn(1_000, 1_000);
    // nothing of the new fields is written for a pool without rewards: its records stay as 0.2.0 wrote
    // them, and the code can be taken back
    let raw = |w: &World, key: &[u8]| String::from_utf8(w.deps.storage.get(key).unwrap()).unwrap();
    let tick_key = TICKS.key((1, -600)).to_vec();
    assert!(!raw(&w, &tick_key).contains("reward"));
    let position_key = POSITIONS.key(1).to_vec();
    assert!(!raw(&w, &position_key).contains("reward"));
    let pool_key = POOLS.key(1).to_vec();
    assert!(!raw(&w, &pool_key).contains("reward"));
    CONTRACT_INFO
        .save(
            &mut w.deps.storage,
            &("redlion-amm-v3".into(), "0.2.0".into()),
        )
        .unwrap();
    migrate(w.deps.as_mut(), mock_env(), MigrateMsg {}).unwrap();
    w.allow(R, 1).unwrap();
    w.later = DAY;
    w.fund(&admin, 1, R, 7_000_000, WEEK).unwrap();
    w.later = 2 * DAY;
    let res = w.collect(&alice, 1).unwrap();
    assert!(paid(&res, &alice, ATOM) > 0);
    close(paid(&w.take_rewards(&alice), &alice, R), 1_000_000);
    w.check();
}

/// Random positions, orders, swaps, programs and time over two pools. After every step the contract holds
/// exactly what its books say and every reward shown is covered; at the end everyone leaves and nearly every
/// coin added as a reward has reached somebody.
#[test]
fn random_rewards_keep_the_books() {
    for seed in [2, 7, 11, 13] {
        let mut rng = Rng(seed);
        let mut w = World::rewarded();
        let admin = w.admin.clone();
        w.create(&admin, &[], ATOM, R, 30, price(0)).unwrap();
        let owners = [w.alice.clone(), w.bob.clone(), w.admin.clone()];
        let mut bank = BTreeMap::<String, i128>::new();
        let mut added = BTreeMap::<String, u128>::new();
        let mut run =
            |w: &mut World, who: &Addr, funds: &[Coin], msg: ExecuteMsg| -> Option<Response> {
                let res = w.run(who, funds, msg).ok()?;
                for c in funds {
                    *bank.entry(c.denom.clone()).or_default() += c.amount.u128() as i128;
                }
                for m in &res.messages {
                    if let CosmosMsg::Bank(BankMsg::Send { amount, .. }) = &m.msg {
                        for c in amount {
                            *bank.entry(c.denom.clone()).or_default() -= c.amount.u128() as i128;
                        }
                    }
                }
                // what the books say the contract holds
                let mut books = BTreeMap::<String, i128>::new();
                let pools: BTreeMap<u64, Pool> = POOLS
                    .range(&w.deps.storage, None, None, Order::Ascending)
                    .map(Result::unwrap)
                    .collect();
                for p in pools.values() {
                    *books.entry(p.denom0.clone()).or_default() += p.balance0.u128() as i128;
                    *books.entry(p.denom1.clone()).or_default() += p.balance1.u128() as i128;
                    for s in &p.rewards {
                        *books.entry(s.denom.clone()).or_default() += s.held.u128() as i128;
                    }
                }
                for ((_, d), amount) in crate::state::REWARD_CREDITS
                    .range(&w.deps.storage, None, None, Order::Ascending)
                    .map(Result::unwrap)
                {
                    *books.entry(d).or_default() += amount.u128() as i128;
                }
                for (_, lot) in LOTS
                    .range(&w.deps.storage, None, None, Order::Ascending)
                    .map(Result::unwrap)
                {
                    if let Some(f) = lot.filled {
                        let p = &pools[&lot.pool_id];
                        let d = if lot.sell0 { &p.denom1 } else { &p.denom0 };
                        *books.entry(d.clone()).or_default() += f.amount.u128() as i128;
                    }
                }
                for d in [ATOM, USDC, R] {
                    assert_eq!(
                        bank.get(d).copied().unwrap_or_default(),
                        books.get(d).copied().unwrap_or_default(),
                        "bank of {d}"
                    );
                }
                Some(res)
            };
        let order_ids = |w: &World| -> Vec<u64> {
            crate::state::ORDERS
                .keys(&w.deps.storage, None, None, Order::Ascending)
                .map(Result::unwrap)
                .collect()
        };
        // every reward that is shown is there to be paid
        let covered = |w: &World| {
            let mut owed = BTreeMap::<(u64, String), u128>::new();
            for (id, p) in w.positions() {
                for c in w.position(id).rewards {
                    *owed.entry((p.pool_id, c.denom)).or_default() += c.amount.u128();
                }
            }
            for id in order_ids(w) {
                let o = w.limit_order(id);
                for c in o.rewards {
                    *owed.entry((o.pool_id, c.denom)).or_default() += c.amount.u128();
                }
            }
            for ((pool, denom), amount) in owed {
                // of what is held, the part no program has still to emit and nobody gets back
                let seen: IncentivesResponse = w.get(QueryMsg::Incentives {
                    pool_id: pool,
                    ended_after: None,
                    limit: Some(100),
                });
                let now = w.env().block.time.seconds();
                let spoken_for: u128 = seen
                    .running
                    .iter()
                    .chain(&seen.ended)
                    .filter(|p| p.reward.denom == denom)
                    .map(|p| {
                        let left = u128::from(p.end.saturating_sub(now));
                        p.idle.u128() + p.reward.amount.u128() * left / u128::from(p.end - p.start)
                    })
                    .sum();
                let free = w.held(pool, &denom).saturating_sub(spoken_for);
                assert!(
                    amount <= free,
                    "pool {pool} {denom}: owes {amount}, has {free} for it"
                );
            }
        };
        let (mut programs, mut rewarded, mut swaps) = (0u32, 0u32, 0u32);
        let mut checked_shares = 0u32;
        for _ in 0..700 {
            let who = owners[rng.range(0, 2) as usize].clone();
            let pool_id = rng.range(1, 2) as u64;
            let (denom0, denom1) = if pool_id == 1 {
                (ATOM, USDC)
            } else {
                (ATOM, R)
            };
            let tick = POOLS.load(&w.deps.storage, pool_id).unwrap().tick;
            let positions = w.positions();
            let pick = (!positions.is_empty())
                .then(|| positions[rng.range(0, positions.len() as i64 - 1) as usize].clone());
            let ids = order_ids(&w);
            let order = (!ids.is_empty()).then(|| ids[rng.range(0, ids.len() as i64 - 1) as usize]);
            let (a0, a1) = (
                rng.range(1, 50_000_000) as u128,
                rng.range(1, 50_000_000) as u128,
            );
            match rng.range(0, 12) {
                0 => {
                    let lower = (tick / 60 + rng.range(-12, 8) as i32) * 60;
                    let upper = lower + rng.range(1, 12) as i32 * 60;
                    run(
                        &mut w,
                        &who,
                        &[coin(a0, denom0), coin(a1, denom1)],
                        ExecuteMsg::OpenPosition {
                            pool_id,
                            lower_tick: lower,
                            upper_tick: upper,
                            min0: u(0),
                            min1: u(0),
                        },
                    );
                }
                1 => {
                    if let Some((id, p)) = pick {
                        let part = if rng.range(0, 1) == 0 {
                            p.liquidity
                        } else {
                            p.liquidity
                                .multiply_ratio(rng.range(1, 99) as u128, 100u128)
                        };
                        let msg = ExecuteMsg::Decrease {
                            position_id: id,
                            liquidity: part,
                            min0: u(0),
                            min1: u(0),
                        };
                        run(&mut w, &p.owner, &[], msg);
                    }
                }
                2 => {
                    if let Some((id, p)) = pick {
                        let had = !w.position(id).rewards.is_empty();
                        let msg = ExecuteMsg::Collect { position_id: id };
                        if run(&mut w, &p.owner, &[], msg).is_some() && had {
                            rewarded += 1;
                        }
                    }
                }
                3 => {
                    let sell0 = rng.range(0, 1) == 0;
                    let step = tick.div_euclid(60) * 60;
                    let lower = if sell0 {
                        step + rng.range(1, 4) as i32 * 60
                    } else {
                        step - rng.range(1, 4) as i32 * 60
                    };
                    let funds = if sell0 {
                        coin(a0, denom0)
                    } else {
                        coin(a1, denom1)
                    };
                    let msg = ExecuteMsg::PlaceOrder {
                        pool_id,
                        lower_tick: lower,
                    };
                    run(&mut w, &who, &[funds], msg);
                }
                4 => {
                    if let Some(id) = order {
                        let o = w.limit_order(id);
                        let msg = if o.filled {
                            ExecuteMsg::ClaimOrders {
                                order_ids: vec![id],
                            }
                        } else {
                            ExecuteMsg::CancelOrder { order_id: id }
                        };
                        run(&mut w, &o.owner, &[], msg);
                    }
                }
                5 => {
                    let denom = [ATOM, USDC, R][rng.range(0, 2) as usize];
                    let amount = rng.range(1_000, 5_000_000) as u128;
                    let msg = ExecuteMsg::AddIncentive {
                        pool_id,
                        duration_secs: WEEK + rng.range(0, 3) as u64 * DAY,
                    };
                    if run(&mut w, &who, &[coin(amount, denom)], msg).is_some() {
                        *added.entry(denom.into()).or_default() += amount;
                        programs += 1;
                    }
                }
                12 => {
                    let pick = rng.range(0, 3) as usize;
                    let denoms = [ATOM, USDC, R].get(pick).map(|d| vec![d.to_string()]);
                    run(&mut w, &who, &[], ExecuteMsg::ClaimRewards { denoms });
                }
                6 => {
                    let seconds = rng.range(1, (2 * DAY) as i64) as u64;
                    checked_shares += w.pass_and_check_shares(seconds);
                }
                _ => {
                    let amount = rng.range(1, 20_000_000) as u128;
                    let denom = if rng.range(0, 1) == 0 { denom0 } else { denom1 };
                    let msg = ExecuteMsg::Swap {
                        route: vec![pool_id],
                        min_out: u(0),
                        receiver: None,
                    };
                    if run(&mut w, &who, &[coin(amount, denom)], msg).is_some() {
                        swaps += 1;
                    }
                }
            }
            covered(&w);
        }
        assert!(
            checked_shares > 50,
            "seed {seed}: {checked_shares} shares checked"
        );
        assert!(
            programs > 20 && rewarded > 5 && swaps > 100,
            "seed {seed}: programs {programs} rewarded {rewarded} swaps {swaps}"
        );

        // all programs end, everyone takes everything and leaves
        w.later += MAX_DURATION;
        let admin = w.admin.clone();
        w.run(
            &admin,
            &[],
            ExecuteMsg::UpdateOrderConfig {
                min_order: None,
                auto_claim: Some(true),
            },
        )
        .unwrap();
        for id in order_ids(&w) {
            let o = w.limit_order(id);
            let msg = if o.filled {
                ExecuteMsg::ClaimOrders {
                    order_ids: vec![id],
                }
            } else {
                ExecuteMsg::CancelOrder { order_id: id }
            };
            run(&mut w, &o.owner, &[], msg).unwrap();
        }
        for (id, p) in w.positions() {
            let msg = ExecuteMsg::Decrease {
                position_id: id,
                liquidity: p.liquidity,
                min0: u(0),
                min1: u(0),
            };
            run(&mut w, &p.owner, &[], msg).unwrap();
        }
        for pool_id in [1u64, 2] {
            let seen: IncentivesResponse = w.get(QueryMsg::Incentives {
                pool_id,
                ended_after: None,
                limit: Some(100),
            });
            assert!(seen.running.is_empty());
            for p in seen.ended {
                let msg = ExecuteMsg::ReclaimIncentive {
                    pool_id,
                    program_id: p.program_id,
                };
                run(&mut w, &p.funder, &[], msg).unwrap();
            }
        }
        for who in &owners {
            if !w.set_aside(who).is_empty() {
                let msg = ExecuteMsg::ClaimRewards { denoms: None };
                run(&mut w, who, &[], msg).unwrap();
            }
        }
        for (denom, total) in &added {
            let left = w.held(1, denom) + w.held(2, denom);
            println!("seed {seed} {denom}: added {total}, left {left}");
            assert!(left < 2_000, "seed {seed} {denom}: {left} of {total} left");
        }
    }
}
