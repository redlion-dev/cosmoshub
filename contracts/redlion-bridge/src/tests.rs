use cosmwasm_std::testing::{message_info, mock_dependencies, mock_env, MockApi, MockQuerier, MockStorage};
use cosmwasm_std::{
    coin, from_json, to_json_binary, Addr, BankMsg, CosmosMsg, Env, IbcAckCallbackMsg, IbcAcknowledgement, IbcDestinationCallbackMsg,
    IbcEndpoint, IbcMsg, IbcPacket, IbcSourceCallbackMsg, IbcTimeout, IbcTimeoutCallbackMsg, OwnedDeps, StdAck, Timestamp, Uint128,
};

use crate::contract::*;
use crate::error::ContractError;
use crate::msg::*;

const USDC: &str = "ibc/E107DB3E8AABB49C87CB737A1ABBFDBA9803ECAE05E295D8D7A0B1A7FE83706C";
const REMOTE: &str = "erc20:0xa00C59fF5a080D2b954d0c75e46E22a0c371235a";
const INJ_RECEIVER: &str = "inj1qurswpc8qurswpc8qurswpc8qurswpc8e6s7je";

type Deps = OwnedDeps<MockStorage, MockApi, MockQuerier>;

struct Ctx { deps: Deps, env: Env, admin: Addr, treasury: Addr, user: Addr }

fn setup(fee_bps: u16) -> Ctx {
    let mut deps = mock_dependencies();
    let env = mock_env();
    let admin = deps.api.addr_make("admin");
    let treasury = deps.api.addr_make("treasury");
    let user = deps.api.addr_make("user");
    instantiate(
        deps.as_mut(), env.clone(), message_info(&admin, &[]),
        InstantiateMsg { admin: admin.to_string(), treasury: treasury.to_string(), fee_bps, usdc_denom: USDC.into(), remote_denom: REMOTE.into(), channel: "channel-220".into() },
    ).unwrap();
    Ctx { deps, env, admin, treasury, user }
}

fn bank_sends(msgs: &[cosmwasm_std::SubMsg]) -> Vec<(String, u128)> {
    msgs.iter().map(|m| match &m.msg {
        CosmosMsg::Bank(BankMsg::Send { to_address, amount }) => { assert_eq!(amount[0].denom, USDC); (to_address.clone(), amount[0].amount.u128()) }
        other => panic!("unexpected message {other:?}"),
    }).collect()
}

// ---- outbound send ----

fn send(c: &mut Ctx, funds: &[cosmwasm_std::Coin], receiver: &str) -> Result<cosmwasm_std::Response, ContractError> {
    execute(c.deps.as_mut(), c.env.clone(), message_info(&c.user, funds), ExecuteMsg::Send { receiver: receiver.into(), max_fee: None })
}

#[test]
fn send_takes_the_fee_aside_and_transfers_the_rest() {
    let mut c = setup(5);
    let res = send(&mut c, &[coin(1_000_000, USDC)], INJ_RECEIVER).unwrap();
    match &res.messages[0].msg {
        CosmosMsg::Ibc(IbcMsg::Transfer { channel_id, to_address, amount, memo, .. }) => {
            assert_eq!(channel_id, "channel-220");
            assert_eq!(to_address, INJ_RECEIVER);
            assert_eq!(amount, &coin(999_500, USDC));
            let memo = memo.clone().unwrap();
            let v: serde_json_wasm_free::Json = serde_json_wasm_free::parse(&memo);
            assert_eq!(v.src_callback_address, c.env.contract.address.to_string());
            assert_eq!(v.refund, c.user.to_string());
            assert_eq!(v.fee, "500");
        }
        other => panic!("{other:?}"),
    }
    let cfg: ConfigResponse = from_json(query(c.deps.as_ref(), c.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
    assert_eq!(cfg.fees_held, Uint128::new(500));
}

/// Tiny hand reader of the memo so that the tests do not depend on a JSON crate.
mod serde_json_wasm_free {
    pub struct Json { pub src_callback_address: String, pub refund: String, pub fee: String }
    fn field(s: &str, key: &str) -> String {
        let k = format!("\"{key}\":\"");
        let i = s.find(&k).unwrap() + k.len();
        s[i..].split('"').next().unwrap().to_string()
    }
    pub fn parse(s: &str) -> Json {
        let after_src = &s[s.find("\"src_callback\"").unwrap()..];
        Json { src_callback_address: field(after_src, "address"), refund: field(s, "refund"), fee: field(s, "fee") }
    }
}

#[test]
fn fee_rounds_up_and_is_zero_only_at_rate_zero() {
    assert_eq!(fee_of(Uint128::new(1_000_000), 5).unwrap(), Uint128::new(500));
    assert_eq!(fee_of(Uint128::new(1_000), 5).unwrap(), Uint128::new(1));
    assert_eq!(fee_of(Uint128::new(1), 5).unwrap(), Uint128::new(1));
    assert_eq!(fee_of(Uint128::new(1_000_000), 0).unwrap(), Uint128::zero());
    assert_eq!(fee_of(Uint128::new(20_001), 5).unwrap(), Uint128::new(11));
}

#[test]
fn rate_zero_sends_everything() {
    let mut c = setup(0);
    let res = send(&mut c, &[coin(1_000_000, USDC)], INJ_RECEIVER).unwrap();
    match &res.messages[0].msg {
        CosmosMsg::Ibc(IbcMsg::Transfer { amount, .. }) => assert_eq!(amount.amount, Uint128::new(1_000_000)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn send_refuses_bad_input() {
    let mut c = setup(5);
    assert!(matches!(send(&mut c, &[], INJ_RECEIVER), Err(ContractError::WrongFunds { .. })));
    assert!(matches!(send(&mut c, &[coin(10, "uatom")], INJ_RECEIVER), Err(ContractError::WrongFunds { .. })));
    assert!(matches!(send(&mut c, &[coin(10, USDC), coin(10, "uatom")], INJ_RECEIVER), Err(ContractError::WrongFunds { .. })));
    assert!(matches!(send(&mut c, &[coin(1_000_000, USDC)], "cosmos1abc"), Err(ContractError::BadReceiver(_))));
    assert!(matches!(send(&mut c, &[coin(1_000_000, USDC)], "inj1short"), Err(ContractError::BadReceiver(_))));
    // 1 micro-USDC: the fee takes it all
    assert!(matches!(send(&mut c, &[coin(1, USDC)], INJ_RECEIVER), Err(ContractError::TooSmall {})));
}

// ---- IBC packets ----

fn transfer_json(denom: &str, amount: &str, sender: &str, receiver: &str, memo: &str) -> Vec<u8> {
    let memo = memo.replace('\\', "\\\\").replace('"', "\\\"");
    format!(r#"{{"denom":"{denom}","amount":"{amount}","sender":"{sender}","receiver":"{receiver}","memo":"{memo}"}}"#).into_bytes()
}

fn packet(data: Vec<u8>, src: &str, dst: &str) -> IbcPacket {
    IbcPacket::new(
        data,
        IbcEndpoint { port_id: "transfer".into(), channel_id: src.into() },
        IbcEndpoint { port_id: "transfer".into(), channel_id: dst.into() },
        1,
        IbcTimeout::with_timestamp(Timestamp::from_seconds(1)),
    )
}

fn ok_ack() -> IbcAcknowledgement { IbcAcknowledgement::encode_json(&StdAck::success(b"\x01")).unwrap() }
fn err_ack() -> IbcAcknowledgement { IbcAcknowledgement::encode_json(&StdAck::error("nope")).unwrap() }

/// The coins have arrived in the contract before the callback runs.
fn credit(c: &mut Ctx, amount: u128) {
    c.deps.querier.bank.update_balance(c.env.contract.address.as_str(), vec![coin(amount, USDC)]);
}

fn try_inbound(c: &mut Ctx, data: Vec<u8>, channel: &str, ack: IbcAcknowledgement) -> Result<cosmwasm_std::IbcBasicResponse, ContractError> {
    let msg = IbcDestinationCallbackMsg { packet: packet(data, "channel-1", channel), ack };
    ibc_destination_callback(c.deps.as_mut(), c.env.clone(), msg)
}

fn inbound(c: &mut Ctx, data: Vec<u8>, channel: &str, ack: IbcAcknowledgement) -> cosmwasm_std::IbcBasicResponse {
    credit(c, 1_000_000);
    try_inbound(c, data, channel, ack).unwrap()
}

fn memo_for(to: &Addr, contract: &Addr) -> String {
    format!(r#"{{"dest_callback":{{"address":"{contract}","gas_limit":"400000"}},"redlion":{{"to":"{to}"}}}}"#)
}

#[test]
fn inbound_pays_the_receiver_and_the_treasury() {
    let mut c = setup(5);
    let memo = memo_for(&c.user, &c.env.contract.address);
    let data = transfer_json(REMOTE, "1000000", INJ_RECEIVER, c.env.contract.address.as_str(), &memo);
    let res = inbound(&mut c, data, "channel-220", ok_ack());
    assert_eq!(bank_sends(&res.messages), vec![(c.user.to_string(), 999_500), (c.treasury.to_string(), 500)]);
}

#[test]
fn inbound_at_rate_zero_pays_only_the_receiver() {
    let mut c = setup(0);
    let memo = memo_for(&c.user, &c.env.contract.address);
    let data = transfer_json(REMOTE, "1000000", INJ_RECEIVER, c.env.contract.address.as_str(), &memo);
    let res = inbound(&mut c, data, "channel-220", ok_ack());
    assert_eq!(bank_sends(&res.messages), vec![(c.user.to_string(), 1_000_000)]);
}

#[test]
fn inbound_that_does_not_fit_fails_so_that_the_sender_is_refunded() {
    let mut c = setup(5);
    credit(&mut c, 1_000_000);
    let contract = c.env.contract.address.clone();
    let memo = memo_for(&c.user, &contract);
    let good = transfer_json(REMOTE, "1000000", INJ_RECEIVER, contract.as_str(), &memo);
    // a transfer that already failed is left alone (nothing to refund from here)
    assert!(try_inbound(&mut c, good.clone(), "channel-220", err_ack()).unwrap().messages.is_empty());
    let fails = |c: &mut Ctx, d: Vec<u8>, ch: &str| matches!(try_inbound(c, d, ch, ok_ack()), Err(ContractError::Inbound(_)) | Err(ContractError::FeeAboveMax { .. }));
    // another channel, another coin, another receiver of the packet
    assert!(fails(&mut c, good.clone(), "channel-5"));
    assert!(fails(&mut c, transfer_json("erc20:0xdead", "1000000", INJ_RECEIVER, contract.as_str(), &memo), "channel-220"));
    let user = c.user.clone();
    assert!(fails(&mut c, transfer_json(REMOTE, "1000000", INJ_RECEIVER, user.as_str(), &memo), "channel-220"));
    // no memo, a broken memo, a bad receiver, a bad amount, garbage
    for bad in ["", "not json", r#"{"redlion":{"to":"x"}}"#, r#"{"dest_callback":{}}"#] {
        assert!(fails(&mut c, transfer_json(REMOTE, "1000000", INJ_RECEIVER, contract.as_str(), bad), "channel-220"), "memo {bad}");
    }
    assert!(fails(&mut c, transfer_json(REMOTE, "abc", INJ_RECEIVER, contract.as_str(), &memo), "channel-220"));
    assert!(fails(&mut c, b"garbage".to_vec(), "channel-220"));
    // not above the fee
    assert!(fails(&mut c, transfer_json(REMOTE, "1", INJ_RECEIVER, contract.as_str(), &memo), "channel-220"));
}

#[test]
fn an_ack_that_is_neither_result_nor_error_is_left_alone() {
    let mut c = setup(5);
    credit(&mut c, 1_000_000);
    let memo = memo_for(&c.user, &c.env.contract.address);
    let data = transfer_json(REMOTE, "1000000", INJ_RECEIVER, c.env.contract.address.as_str(), &memo);
    let odd = IbcAcknowledgement::new(b"{\"something\":1}".to_vec());
    assert!(try_inbound(&mut c, data, "channel-220", odd).unwrap().messages.is_empty());
}

#[test]
fn inbound_pays_only_what_has_arrived() {
    let mut c = setup(5);
    let memo = memo_for(&c.user, &c.env.contract.address);
    let data = transfer_json(REMOTE, "1000000", INJ_RECEIVER, c.env.contract.address.as_str(), &memo);
    // a transfer in flight holds 500 of fees; only 1_000_000 in the contract, so the new 1_000_000 has not arrived
    send(&mut c, &[coin(1_000_000, USDC)], INJ_RECEIVER).unwrap();
    credit(&mut c, 1_000_000);
    assert!(matches!(try_inbound(&mut c, data.clone(), "channel-220", ok_ack()), Err(ContractError::Inbound(_))));
    credit(&mut c, 1_000_500);
    assert!(try_inbound(&mut c, data, "channel-220", ok_ack()).is_ok());
}

#[test]
fn the_sender_can_cap_the_fee_inbound_and_outbound() {
    let mut c = setup(5);
    credit(&mut c, 1_000_000);
    let contract = c.env.contract.address.clone();
    let user = c.user.clone();
    let capped = |max: u64| format!(r#"{{"dest_callback":{{"address":"{contract}"}},"redlion":{{"to":"{user}","max_fee":"{max}"}}}}"#);
    let d = |max: u64| transfer_json(REMOTE, "1000000", INJ_RECEIVER, contract.as_str(), &capped(max));
    assert!(try_inbound(&mut c, d(500), "channel-220", ok_ack()).is_ok());
    assert!(matches!(try_inbound(&mut c, d(499), "channel-220", ok_ack()), Err(ContractError::FeeAboveMax { .. })));
    let go = |c: &mut Ctx, max: u128| execute(c.deps.as_mut(), c.env.clone(), message_info(&user, &[coin(1_000_000, USDC)]),
        ExecuteMsg::Send { receiver: INJ_RECEIVER.into(), max_fee: Some(Uint128::new(max)) });
    assert!(go(&mut c, 500).is_ok());
    assert!(matches!(go(&mut c, 499), Err(ContractError::FeeAboveMax { .. })));
}

#[test]
fn a_mistyped_injective_address_is_refused() {
    let mut c = setup(5);
    assert!(send(&mut c, &[coin(1_000_000, USDC)], INJ_RECEIVER).is_ok());
    // one character changed
    let typo = "inj1qurswpc8qurswpc8qurswpc8qurswpc8e6s7jq";
    assert!(matches!(send(&mut c, &[coin(1_000_000, USDC)], typo), Err(ContractError::BadReceiver(_))));
    // upper case
    assert!(matches!(send(&mut c, &[coin(1_000_000, USDC)], &INJ_RECEIVER.to_uppercase()), Err(ContractError::BadReceiver(_))));
}

#[test]
fn bad_configuration_and_treasury_are_refused() {
    let mut deps = mock_dependencies();
    let env = mock_env();
    let a = deps.api.addr_make("a").to_string();
    let ok = InstantiateMsg { admin: a.clone(), treasury: a.clone(), fee_bps: 5, usdc_denom: USDC.into(), remote_denom: REMOTE.into(), channel: "channel-220".into() };
    let init = |deps: &mut Deps, m: InstantiateMsg| instantiate(deps.as_mut(), env.clone(), message_info(&Addr::unchecked("x"), &[]), m);
    assert!(matches!(init(&mut deps, InstantiateMsg { usdc_denom: "uatom".into(), ..ok.clone() }), Err(ContractError::BadConfig(_))));
    assert!(matches!(init(&mut deps, InstantiateMsg { channel: "".into(), ..ok.clone() }), Err(ContractError::BadConfig(_))));
    assert!(matches!(init(&mut deps, InstantiateMsg { remote_denom: "".into(), ..ok.clone() }), Err(ContractError::BadConfig(_))));
    assert!(matches!(init(&mut deps, InstantiateMsg { treasury: env.contract.address.to_string(), ..ok.clone() }), Err(ContractError::BadTreasury {})));
    assert!(init(&mut deps, ok).is_ok());
    // and the same on UpdateConfig
    let admin = Addr::unchecked(&a);
    let r = execute(deps.as_mut(), env.clone(), message_info(&admin, &[]), ExecuteMsg::UpdateConfig { fee_bps: None, treasury: Some(env.contract.address.to_string()) });
    assert!(matches!(r, Err(ContractError::BadTreasury {})));
}

#[test]
fn release_lowers_the_held_fees_and_then_rescue_can_pay_them() {
    let mut c = setup(5);
    send(&mut c, &[coin(1_000_000, USDC)], INJ_RECEIVER).unwrap(); // holds 500
    c.deps.querier.bank.update_balance(c.env.contract.address.as_str(), vec![coin(500, USDC)]);
    let (admin, user) = (c.admin.clone(), c.user.clone());
    let to = c.deps.api.addr_make("someone").to_string();
    let resc = |c: &mut Ctx, who: &Addr, n: u128| execute(c.deps.as_mut(), c.env.clone(), message_info(who, &[]), ExecuteMsg::Rescue { denom: USDC.into(), to: to.clone(), amount: Uint128::new(n) });
    let rel = |c: &mut Ctx, who: &Addr, n: u128| execute(c.deps.as_mut(), c.env.clone(), message_info(who, &[]), ExecuteMsg::Release { amount: Uint128::new(n) });
    assert!(matches!(resc(&mut c, &admin, 1), Err(ContractError::NotFree { .. })));
    assert!(matches!(rel(&mut c, &user, 500), Err(ContractError::Unauthorized {})));
    assert!(matches!(rel(&mut c, &admin, 501), Err(ContractError::NotHeld { .. })));
    assert!(rel(&mut c, &admin, 500).is_ok());
    assert!(resc(&mut c, &admin, 500).is_ok());
}

#[test]
fn a_callback_that_cannot_be_covered_changes_nothing() {
    let mut c = setup(5);
    let (p, _) = outbound_packet(&mut c, 5); // holds 500, net 999_500 left the contract
    // a confirmation while the contract does not hold the fees it counts: nothing is paid, nothing is changed
    c.deps.querier.bank.update_balance(c.env.contract.address.as_str(), vec![coin(100, USDC)]);
    let msg = IbcSourceCallbackMsg::Acknowledgement(IbcAckCallbackMsg::new(ok_ack(), p, Addr::unchecked("relayer")));
    assert!(ibc_source_callback(c.deps.as_mut(), c.env.clone(), msg).unwrap().messages.is_empty());
    let cfg: ConfigResponse = from_json(query(c.deps.as_ref(), c.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
    assert_eq!(cfg.fees_held, Uint128::new(500));
}

fn outbound_packet(c: &mut Ctx, fee_bps: u16) -> (IbcPacket, u128) {
    let _ = fee_bps;
    let res = send(c, &[coin(1_000_000, USDC)], INJ_RECEIVER).unwrap();
    let (memo, amount) = match &res.messages[0].msg {
        CosmosMsg::Ibc(IbcMsg::Transfer { memo, amount, .. }) => (memo.clone().unwrap(), amount.amount.u128()),
        other => panic!("{other:?}"),
    };
    let data = transfer_json(&format!("transfer/channel-220/{REMOTE}"), &amount.to_string(), c.env.contract.address.as_str(), INJ_RECEIVER, &memo);
    (packet(data, "channel-220", "channel-1"), amount)
}

#[test]
fn confirmed_transfer_pays_the_fee_to_the_treasury() {
    let mut c = setup(5);
    let (p, _) = outbound_packet(&mut c, 5);
    credit(&mut c, 500); // only the fee is left in the contract
    let msg = IbcSourceCallbackMsg::Acknowledgement(IbcAckCallbackMsg::new(ok_ack(), p, Addr::unchecked("relayer")));
    let res = ibc_source_callback(c.deps.as_mut(), c.env.clone(), msg).unwrap();
    assert_eq!(bank_sends(&res.messages), vec![(c.treasury.to_string(), 500)]);
    let cfg: ConfigResponse = from_json(query(c.deps.as_ref(), c.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
    assert_eq!(cfg.fees_held, Uint128::zero());
}

#[test]
fn failed_and_timed_out_transfers_give_everything_back() {
    for timeout in [false, true] {
        let mut c = setup(5);
        let (p, _) = outbound_packet(&mut c, 5);
        credit(&mut c, 1_000_000); // the refund of the net amount is back, the fee waited
        let msg = if timeout {
            IbcSourceCallbackMsg::Timeout(IbcTimeoutCallbackMsg::new(p, Addr::unchecked("relayer")))
        } else {
            IbcSourceCallbackMsg::Acknowledgement(IbcAckCallbackMsg::new(err_ack(), p, Addr::unchecked("relayer")))
        };
        let res = ibc_source_callback(c.deps.as_mut(), c.env.clone(), msg).unwrap();
        assert_eq!(bank_sends(&res.messages), vec![(c.user.to_string(), 1_000_000)]);
        let cfg: ConfigResponse = from_json(query(c.deps.as_ref(), c.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
        assert_eq!(cfg.fees_held, Uint128::zero());
    }
}

#[test]
fn a_changed_rate_does_not_touch_transfers_in_flight() {
    let mut c = setup(5);
    let (p, _) = outbound_packet(&mut c, 5);
    credit(&mut c, 500);
    execute(c.deps.as_mut(), c.env.clone(), message_info(&c.admin, &[]), ExecuteMsg::UpdateConfig { fee_bps: Some(0), treasury: None }).unwrap();
    let msg = IbcSourceCallbackMsg::Acknowledgement(IbcAckCallbackMsg::new(ok_ack(), p, Addr::unchecked("relayer")));
    let res = ibc_source_callback(c.deps.as_mut(), c.env.clone(), msg).unwrap();
    assert_eq!(bank_sends(&res.messages), vec![(c.treasury.to_string(), 500)]);
}

#[test]
fn source_callback_ignores_packets_the_contract_did_not_send() {
    let mut c = setup(5);
    let data = transfer_json(REMOTE, "1000", c.user.as_str(), INJ_RECEIVER, r#"{"redlion":{"refund":"x","fee":"5"}}"#);
    let msg = IbcSourceCallbackMsg::Timeout(IbcTimeoutCallbackMsg::new(packet(data, "channel-220", "channel-1"), Addr::unchecked("relayer")));
    assert!(ibc_source_callback(c.deps.as_mut(), c.env.clone(), msg).unwrap().messages.is_empty());
}

// ---- admin ----

#[test]
fn admin_sets_the_rate_up_to_the_limit_and_to_zero() {
    let mut c = setup(5);
    let set = |c: &mut Ctx, who: &Addr, bps: u16| execute(c.deps.as_mut(), c.env.clone(), message_info(who, &[]), ExecuteMsg::UpdateConfig { fee_bps: Some(bps), treasury: None });
    let (admin, user) = (c.admin.clone(), c.user.clone());
    assert!(set(&mut c, &admin, 0).is_ok());
    assert!(set(&mut c, &admin, 100).is_ok());
    assert!(matches!(set(&mut c, &admin, 101), Err(ContractError::FeeTooHigh { .. })));
    assert!(matches!(set(&mut c, &user, 1), Err(ContractError::Unauthorized {})));
    let q: QuoteResponse = from_json(query(c.deps.as_ref(), c.env.clone(), QueryMsg::Quote { amount: Uint128::new(1_000_000) }).unwrap()).unwrap();
    assert_eq!((q.fee.u128(), q.net.u128()), (10_000, 990_000));
}

#[test]
fn instantiate_refuses_a_rate_above_the_limit() {
    let mut deps = mock_dependencies();
    let a = deps.api.addr_make("a").to_string();
    let r = instantiate(deps.as_mut(), mock_env(), message_info(&Addr::unchecked(&a), &[]),
        InstantiateMsg { admin: a.clone(), treasury: a, fee_bps: 101, usdc_denom: USDC.into(), remote_denom: REMOTE.into(), channel: "channel-220".into() });
    assert!(matches!(r, Err(ContractError::FeeTooHigh { .. })));
}

#[test]
fn admin_change_takes_two_steps_and_only_the_admin_can_start_it() {
    let mut c = setup(5);
    let new = c.deps.api.addr_make("new");
    let (admin, user) = (c.admin.clone(), c.user.clone());
    let propose = |c: &mut Ctx, who: &Addr| execute(c.deps.as_mut(), c.env.clone(), message_info(who, &[]), ExecuteMsg::ProposeAdmin { new_admin: new.to_string() });
    assert!(matches!(propose(&mut c, &user), Err(ContractError::Unauthorized {})));
    propose(&mut c, &admin).unwrap();
    assert!(matches!(execute(c.deps.as_mut(), c.env.clone(), message_info(&user, &[]), ExecuteMsg::AcceptAdmin {}), Err(ContractError::Unauthorized {})));
    execute(c.deps.as_mut(), c.env.clone(), message_info(&new, &[]), ExecuteMsg::AcceptAdmin {}).unwrap();
    let cfg: ConfigResponse = from_json(query(c.deps.as_ref(), c.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
    assert_eq!(cfg.admin, new.to_string());
    assert_eq!(cfg.pending_admin, None);
}

#[test]
fn rescue_cannot_touch_the_fees_held() {
    let mut c = setup(5);
    send(&mut c, &[coin(1_000_000, USDC)], INJ_RECEIVER).unwrap(); // holds 500
    // pretend the contract holds 500 (fee) + 300 (stuck coins)
    c.deps.querier.bank.update_balance(c.env.contract.address.as_str(), vec![coin(800, USDC), coin(70, "uatom")]);
    let admin = c.admin.clone();
    let to = c.deps.api.addr_make("rescued").to_string();
    let rescue = |c: &mut Ctx, denom: &str, amount: u128, who: &Addr| execute(c.deps.as_mut(), c.env.clone(), message_info(who, &[]),
        ExecuteMsg::Rescue { denom: denom.into(), to: to.clone(), amount: Uint128::new(amount) });
    assert!(matches!(rescue(&mut c, USDC, 301, &admin), Err(ContractError::NotFree { .. })));
    assert!(rescue(&mut c, USDC, 300, &admin).is_ok());
    assert!(rescue(&mut c, "uatom", 70, &admin).is_ok());
    let user = c.user.clone();
    assert!(matches!(rescue(&mut c, USDC, 1, &user), Err(ContractError::Unauthorized {})));
    let _ = to_json_binary(&0u8);
}

#[test]
fn the_instantiate_json_of_the_launch_page_parses() {
    // The exact message the adm page builds (ops/admin-ui/src/bridge.ts)
    let json = r#"{"admin":"cosmos1pqyqszqgpqyqszqgpqyqszqgpqyqszqgut4wyc","treasury":"cosmos1pyysjzgfpyysjzgfpyysjzgfpyysjzgfam50we","fee_bps":5,"usdc_denom":"ibc/E107DB3E8AABB49C87CB737A1ABBFDBA9803ECAE05E295D8D7A0B1A7FE83706C","remote_denom":"erc20:0xa00C59fF5a080D2b954d0c75e46E22a0c371235a","channel":"channel-220"}"#;
    let m: InstantiateMsg = from_json(json.as_bytes()).unwrap();
    assert_eq!((m.fee_bps, m.channel.as_str()), (5, "channel-220"));
    let upd = r#"{"update_config":{"fee_bps":0}}"#;
    assert!(matches!(from_json::<ExecuteMsg>(upd.as_bytes()).unwrap(), ExecuteMsg::UpdateConfig { fee_bps: Some(0), treasury: None }));
    let resc = r#"{"rescue":{"denom":"uatom","to":"cosmos1x","amount":"5"}}"#;
    assert!(matches!(from_json::<ExecuteMsg>(resc.as_bytes()).unwrap(), ExecuteMsg::Rescue { .. }));
}

#[test]
fn after_a_release_a_failed_transfer_still_refunds_the_net_amount() {
    let mut c = setup(5);
    let (p, _) = outbound_packet(&mut c, 5); // net 999_500 left, fee 500 held
    let admin = c.admin.clone();
    execute(c.deps.as_mut(), c.env.clone(), message_info(&admin, &[]), ExecuteMsg::Release { amount: Uint128::new(500) }).unwrap();
    credit(&mut c, 999_500); // the net amount came back
    let msg = IbcSourceCallbackMsg::Timeout(IbcTimeoutCallbackMsg::new(p, Addr::unchecked("relayer")));
    let res = ibc_source_callback(c.deps.as_mut(), c.env.clone(), msg).unwrap();
    assert_eq!(bank_sends(&res.messages), vec![(c.user.to_string(), 999_500)]);
    let cfg: ConfigResponse = from_json(query(c.deps.as_ref(), c.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
    assert_eq!(cfg.fees_held, Uint128::zero());
}

#[test]
fn after_a_release_a_confirmation_pays_nothing() {
    let mut c = setup(5);
    let (p, _) = outbound_packet(&mut c, 5);
    let admin = c.admin.clone();
    execute(c.deps.as_mut(), c.env.clone(), message_info(&admin, &[]), ExecuteMsg::Release { amount: Uint128::new(500) }).unwrap();
    let msg = IbcSourceCallbackMsg::Acknowledgement(IbcAckCallbackMsg::new(ok_ack(), p, Addr::unchecked("relayer")));
    assert!(ibc_source_callback(c.deps.as_mut(), c.env.clone(), msg).unwrap().messages.is_empty());
}

#[test]
fn a_bad_refund_address_changes_nothing() {
    let mut c = setup(5);
    let memo = r#"{"redlion":{"refund":"not an address","fee":"500"}}"#;
    c.deps.querier.bank.update_balance(c.env.contract.address.as_str(), vec![coin(1_000_000, USDC)]);
    execute(c.deps.as_mut(), c.env.clone(), message_info(&c.user, &[coin(1_000_000, USDC)]), ExecuteMsg::Send { receiver: INJ_RECEIVER.into(), max_fee: None }).unwrap();
    let data = transfer_json("transfer/channel-220/erc20:x", "999500", c.env.contract.address.as_str(), INJ_RECEIVER, memo);
    let msg = IbcSourceCallbackMsg::Timeout(IbcTimeoutCallbackMsg::new(packet(data, "channel-220", "channel-1"), Addr::unchecked("relayer")));
    assert!(ibc_source_callback(c.deps.as_mut(), c.env.clone(), msg).unwrap().messages.is_empty());
    let cfg: ConfigResponse = from_json(query(c.deps.as_ref(), c.env.clone(), QueryMsg::Config {}).unwrap()).unwrap();
    assert_eq!(cfg.fees_held, Uint128::new(500));
}

#[test]
fn amounts_must_be_plain_decimals_and_the_receiver_cannot_be_the_contract() {
    let mut c = setup(5);
    credit(&mut c, 1_000_000);
    let contract = c.env.contract.address.clone();
    let memo = memo_for(&c.user, &contract);
    for bad in ["0100000", "+1000000", "0x10", " 1000000", "1e6"] {
        let d = transfer_json(REMOTE, bad, INJ_RECEIVER, contract.as_str(), &memo);
        assert!(matches!(try_inbound(&mut c, d, "channel-220", ok_ack()), Err(ContractError::Inbound(_))), "amount {bad}");
    }
    let to_self = memo_for(&contract, &contract);
    let d = transfer_json(REMOTE, "1000000", INJ_RECEIVER, contract.as_str(), &to_self);
    assert!(matches!(try_inbound(&mut c, d, "channel-220", ok_ack()), Err(ContractError::Inbound(_))));
}

#[test]
fn instantiate_checks_the_shape_of_the_hash_and_the_channel() {
    let mut deps = mock_dependencies();
    let env = mock_env();
    let a = deps.api.addr_make("a").to_string();
    let ok = InstantiateMsg { admin: a.clone(), treasury: a, fee_bps: 5, usdc_denom: USDC.into(), remote_denom: REMOTE.into(), channel: "channel-220".into() };
    let init = |deps: &mut Deps, m: InstantiateMsg| instantiate(deps.as_mut(), env.clone(), message_info(&Addr::unchecked("x"), &[]), m);
    let zz = format!("ibc/{}", "Z".repeat(64));
    assert!(matches!(init(&mut deps, InstantiateMsg { usdc_denom: zz, ..ok.clone() }), Err(ContractError::BadConfig(_))));
    let lower = USDC.to_lowercase();
    assert!(matches!(init(&mut deps, InstantiateMsg { usdc_denom: lower, ..ok.clone() }), Err(ContractError::BadConfig(_))));
    assert!(matches!(init(&mut deps, InstantiateMsg { channel: "channel-".into(), ..ok.clone() }), Err(ContractError::BadConfig(_))));
    assert!(matches!(init(&mut deps, InstantiateMsg { channel: "channel-2x".into(), ..ok.clone() }), Err(ContractError::BadConfig(_))));
    assert!(init(&mut deps, ok).is_ok());
}
