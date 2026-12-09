//! Regression tests found by the independent reviews of code 879 (pack-mode dust in SubmitUnbonding, migrate from a 849-shaped config, SetMode round trip). Public API only.

use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env, MockApi, MockQuerier, MockStorage};
use cosmwasm_std::{
    coin, coins, Addr, CosmosMsg, Decimal, Env, FullDelegation, OwnedDeps, StakingMsg, Storage, Uint128,
    Validator,
};
use proptest::prelude::*;

use liatom_hub::contract::{execute, instantiate, migrate, query};
use liatom_hub::msg::{ExchangeRateResponse, ExecuteMsg, InstantiateMsg, MigrateMsg, QueryMsg};
use liatom_hub::rate::split_pack;
use liatom_hub::state::{Config, Mode, ValidatorWeight, BATCHES};
use liatom_hub::tokenfactory::{full_denom, TokenFactoryMsg};

type Deps = OwnedDeps<MockStorage, MockApi, MockQuerier>;
type Res = cosmwasm_std::Response<TokenFactoryMsg>;
const ATOM: &str = "uatom";

fn validator(addr: &str) -> Validator {
    Validator::create(addr.to_string(), Decimal::percent(5), Decimal::percent(20), Decimal::percent(1))
}

fn delegation(env: &Env, val: &str, amount: u128) -> FullDelegation {
    FullDelegation::create(env.contract.address.clone(), val.to_string(), coin(amount, ATOM), coin(amount, ATOM), vec![])
}

fn liatom(env: &Env) -> String {
    full_denom(env.contract.address.as_str(), "liatom")
}

fn w(v: &str, bps: u16) -> ValidatorWeight {
    ValidatorWeight { validator: v.into(), weight_bps: bps }
}

fn init_msg(deps: &Deps, admin: &Addr, weights: Vec<ValidatorWeight>) -> InstantiateMsg {
    InstantiateMsg {
        admin: admin.to_string(),
        treasury: deps.api.addr_make("treasury").to_string(),
        fee_bps: 1000,
        epoch_secs: 345_600,
        unbonding_secs: 1_814_400,
        min_deposit: Uint128::new(1_000_000),
        max_tvl: Uint128::MAX,
        denom_creation_fee: Uint128::new(10_000_000),
        validators: weights,
    }
}

/// Instantiated contract (10 ATOM seed on the first validator), then mode pack.
fn pack_setup(names: &[&str], weights: Vec<ValidatorWeight>) -> (Deps, Env, Addr) {
    let mut deps = mock_dependencies();
    let env = mock_env();
    let vals: Vec<Validator> = names.iter().map(|n| validator(n)).collect();
    deps.querier.staking.update(ATOM, &vals, &[]);
    let admin = deps.api.addr_make("admin");
    let msg = init_msg(&deps, &admin, weights);
    instantiate(deps.as_mut(), env.clone(), message_info(&admin, &coins(20_000_000, ATOM)), msg).unwrap();
    execute(deps.as_mut(), env.clone(), message_info(&admin, &[]), ExecuteMsg::SetMode { mode: Mode::Pack }).unwrap();
    (deps, env, admin)
}

/// Sets the delegations; the liATOM balances (contract holds `seed_held`) make the supply their sum.
fn set_stake(deps: &mut Deps, env: &Env, names: &[&str], parts: &[(&str, u128)]) {
    let vals: Vec<Validator> = names.iter().map(|n| validator(n)).collect();
    let ds: Vec<FullDelegation> = parts.iter().filter(|(_, a)| *a > 0).map(|(v, a)| delegation(env, v, *a)).collect();
    deps.querier.staking.update(ATOM, &vals, &ds);
}

fn undelegated(res: &Res) -> Vec<(String, u128)> {
    res.messages
        .iter()
        .filter_map(|m| match &m.msg {
            CosmosMsg::Staking(StakingMsg::Undelegate { validator, amount }) => {
                Some((validator.clone(), amount.amount.u128()))
            }
            _ => None,
        })
        .collect()
}

fn floor_of(left: u128, bps: u16) -> u128 {
    left * bps as u128 / 10_000
}

// ---------------------------------------------------------------------------------------------
// 1. split_pack: exact sum, bounds, floors (pure function, random inputs)
// ---------------------------------------------------------------------------------------------

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]

    #[test]
    fn split_pack_is_exact_bounded_and_keeps_floors(
        n in 1usize..=5,
        stakes in proptest::collection::vec(0u128..=1_000_000_000u128, 5),
        raw_w in proptest::collection::vec(1u16..=5000u16, 5),
        amount_pick in 0u128..=10_000_000_000u128,
        over in any::<bool>(),
    ) {
        let names: Vec<String> = (0..n).map(|i| format!("v{i}")).collect();
        let mut weights: Vec<ValidatorWeight> = (0..n).map(|i| ValidatorWeight { validator: names[i].clone(), weight_bps: raw_w[i] }).collect();
        let lead_w = weights.iter().map(|w| w.weight_bps).max().unwrap();
        weights[0].weight_bps = lead_w;
        let stakes_v: Vec<(String, Uint128)> = (0..n).map(|i| (names[i].clone(), Uint128::new(stakes[i]))).collect();
        let total: u128 = stakes[..n].iter().sum();
        let amount = if over { total + 1 + amount_pick % 7 } else { amount_pick % (total + 1) };
        let got = split_pack(Uint128::new(amount), &weights, &stakes_v, &[]);

        if amount > total {
            prop_assert!(got.is_none());
            return Ok(());
        }
        let parts = got.expect("amount within total must split");
        let sum: u128 = parts.iter().map(|(_, a)| a.u128()).sum();
        prop_assert_eq!(sum, amount, "parts must sum to the requested amount: {:?}", parts);
        for (i, (v, a)) in parts.iter().enumerate() {
            prop_assert!(!a.is_zero());
            prop_assert!(parts[..i].iter().all(|(u, _)| u != v), "duplicate validator {}", v);
            let st = stakes[names.iter().position(|x| x == v).unwrap()];
            prop_assert!(a.u128() <= st, "{} gives {} above its stake {}", v, a, st);
        }
        // Floors hold when the inflow is empty and the pack plus the leader cover the exit (no fallback).
        let left = total - amount;
        let excess_sum: u128 = (1..n).map(|i| stakes[i].saturating_sub(floor_of(left, weights[i].weight_bps))).sum();
        if excess_sum + stakes[0] >= amount {
            for i in 1..n {
                let taken = parts.iter().find(|(v, _)| *v == names[i]).map(|(_, a)| a.u128()).unwrap_or(0);
                let remaining = stakes[i] - taken;
                prop_assert!(remaining >= stakes[i].min(floor_of(left, weights[i].weight_bps)),
                    "pack {} left at {} below its floor: {:?}", names[i], remaining, parts);
            }
        }
    }
}

// ---------------------------------------------------------------------------------------------
// 2. SubmitUnbonding in pack: undelegations must add up to the batch's atom_expected
// ---------------------------------------------------------------------------------------------

/// Leader holds LST; three unlisted (pack, floor 0) validators hold 5 uatom each. A batch of LST+12 liATOM
/// takes all three 5-uatom excesses (dust, under MIN_TOKENIZE_PART) and LST-3 from the leader. The leader has
/// no room left for the dust, so fold_dust drops it: the batch expects LST+12 but undelegates LST-3.
fn dust_batch_setup() -> (Deps, Env, Addr) {
    let lst: u128 = 100_000_000;
    let names = ["lead-0", "dust-1", "dust-2", "dust-3"];
    let (mut deps, env, _admin) = pack_setup(&names, vec![w("lead-0", 10_000)]);
    set_stake(&mut deps, &env, &names, &[("lead-0", lst), ("dust-1", 5), ("dust-2", 5), ("dust-3", 5)]);
    // contract holds 3 liATOM (seed), alice holds LST+12: supply LST+15 = pool LST+15, rate 1
    let alice = deps.api.addr_make("alice");
    deps.querier.bank.update_balance(alice.to_string(), coins(lst + 12, liatom(&env)));
    deps.querier.bank.update_balance(env.contract.address.to_string(), coins(3, liatom(&env)));
    execute(deps.as_mut(), env.clone(), message_info(&alice, &coins(lst + 12, liatom(&env))), ExecuteMsg::Redeem {}).unwrap();
    // the chain burns what was sent
    deps.querier.bank.update_balance(alice.to_string(), vec![]);
    (deps, env, alice)
}

#[test]
fn pack_submit_unbonding_expects_exactly_what_it_undelegates() {
    let lst: u128 = 100_000_000;
    let (mut deps, mut env, alice) = dust_batch_setup();
    env.block.time = env.block.time.plus_seconds(10);
    let res = execute(deps.as_mut(), env.clone(), message_info(&alice, &[]), ExecuteMsg::SubmitUnbonding {}).unwrap();
    let got: u128 = undelegated(&res).iter().map(|(_, a)| *a).sum();
    let expected = BATCHES.load(&deps.storage, 1).unwrap().atom_expected.unwrap();
    assert_eq!(got, expected.u128(), "undelegations must add up to atom_expected: {:?}", undelegated(&res));
    assert_eq!(expected.u128(), lst - 3, "the dust no part had room for stays in the pool");
}

/// Same setup, one step further: the batch matures, the chain returns what was undelegated (LST-3) and nothing
/// was slashed. The 15 uatom deficit is above the 10 uatom rounding tolerance of one undelegation, so
/// FinalizeBatch refuses to settle and waits for the 7-day shortfall grace.
#[test]
fn pack_dust_drop_does_not_make_a_matured_batch_wait_for_a_slash() {
    let lst: u128 = 100_000_000;
    let names = ["lead-0", "dust-1", "dust-2", "dust-3"];
    let (mut deps, mut env, alice) = dust_batch_setup();
    env.block.time = env.block.time.plus_seconds(10);
    let submit = env.block.time;
    execute(deps.as_mut(), env.clone(), message_info(&alice, &[]), ExecuteMsg::SubmitUnbonding {}).unwrap();

    // chain after the unbonding: leader keeps 3, the dust validators keep 5 each, the balance receives LST-3
    set_stake(&mut deps, &env, &names, &[("lead-0", 3), ("dust-1", 5), ("dust-2", 5), ("dust-3", 5)]);
    deps.querier.bank.update_balance(
        env.contract.address.to_string(),
        vec![coin(lst - 3, ATOM), coin(3, liatom(&env))],
    );
    env.block.time = submit.plus_seconds(1_814_400 + 120);
    let r = execute(deps.as_mut(), env.clone(), message_info(&alice, &[]), ExecuteMsg::FinalizeBatch { batch_id: 1 });
    let settled = BATCHES.load(&deps.storage, 1).unwrap().atom_received.is_some();
    assert!(r.is_ok() && settled, "a matured batch with no slash must settle now, got {:?}", r.err().map(|e| e.to_string()));
}

// ---------------------------------------------------------------------------------------------
// 3. SetMode round trip with stake and an open batch: the rate does not move
// ---------------------------------------------------------------------------------------------

#[test]
fn set_mode_round_trip_keeps_the_rate() {
    let names = ["lead-0", "pack-1", "pack-2"];
    let weights = vec![w("lead-0", 6000), w("pack-1", 2500), w("pack-2", 1500)];
    let (mut deps, env, admin) = pack_setup(&names, weights);
    set_stake(&mut deps, &env, &names, &[("lead-0", 60_000_000), ("pack-1", 25_000_000), ("pack-2", 15_000_000)]);
    let rate_of = |deps: &Deps| -> String {
        let r: ExchangeRateResponse =
            cosmwasm_std::from_json(query(deps.as_ref(), env.clone(), QueryMsg::ExchangeRate {}).unwrap()).unwrap();
        r.rate.to_string()
    };
    let before = rate_of(&deps);
    execute(deps.as_mut(), env.clone(), message_info(&admin, &[]), ExecuteMsg::SetMode { mode: Mode::Balanced }).unwrap();
    let mid = rate_of(&deps);
    execute(deps.as_mut(), env.clone(), message_info(&admin, &[]), ExecuteMsg::SetMode { mode: Mode::Pack }).unwrap();
    let after = rate_of(&deps);
    assert_eq!(before, mid);
    assert_eq!(before, after);
}

// ---------------------------------------------------------------------------------------------
// 4. migrate from a code-849-shaped Config (stored JSON without `mode`)
// ---------------------------------------------------------------------------------------------

#[test]
fn migrate_from_849_shaped_config_reads_balanced_and_keeps_the_rest() {
    let mut deps = mock_dependencies();
    let env = mock_env();
    let vals: Vec<Validator> = ["val1", "val2"].iter().map(|n| validator(n)).collect();
    deps.querier.staking.update(ATOM, &vals, &[]);
    let admin = deps.api.addr_make("admin");
    let msg = init_msg(&deps, &admin, vec![w("val1", 6000), w("val2", 4000)]);
    instantiate(deps.as_mut(), env.clone(), message_info(&admin, &coins(20_000_000, ATOM)), msg).unwrap();
    let cfg: Config = cosmwasm_std::from_json(query(deps.as_ref(), env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
    assert_eq!(cfg.mode, Mode::Balanced);
    // rewrite the stored config as code 849 wrote it: the same JSON without `mode`
    let mut v: serde_json::Value = serde_json::from_slice(&cosmwasm_std::to_json_vec(&cfg).unwrap()).unwrap();
    v.as_object_mut().unwrap().remove("mode");
    deps.storage.set(b"config", &serde_json::to_vec(&v).unwrap());
    deps.storage.remove(b"contract_version");

    let r = migrate(deps.as_mut(), env.clone(), MigrateMsg {}).unwrap();
    let attr = |k: &str| r.attributes.iter().find(|a| a.key == k).map(|a| a.value.clone());
    assert_eq!(attr("from_version").as_deref(), Some("unrecorded"));
    assert_eq!(attr("mode").as_deref(), Some("balanced"));
    let cfg2: Config = cosmwasm_std::from_json(query(deps.as_ref(), env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
    assert_eq!(cfg2.mode, Mode::Balanced);
    assert_eq!(cfg2.admin, cfg.admin);
    assert_eq!(cfg2.min_unbonding_secs, cfg.min_unbonding_secs);
    assert_eq!(cfg2.pause, None);
}

#[test]
fn set_mode_message_spelling_as_used_by_dev_scripts() {
    let lower: Result<ExecuteMsg, _> = cosmwasm_std::from_json(br#"{"set_mode":{"mode":"pack"}}"#);
    let upper: Result<ExecuteMsg, _> = cosmwasm_std::from_json(br#"{"set_mode":{"mode":"Pack"}}"#);
    println!("lowercase accepted: {} ; capitalised accepted: {}", lower.is_ok(), upper.is_ok());
    assert!(lower.is_ok(), "scripts/dev/check-pack-jailed.sh sends the lowercase spelling");
}
