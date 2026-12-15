use cosmwasm_std::{
    entry_point, to_json_binary, to_json_string, Addr, BankMsg, Binary, Coin, Deps, DepsMut, Env, IbcAcknowledgement,
    IbcBasicResponse, IbcDestinationCallbackMsg, IbcMsg, IbcPacket, IbcSourceCallbackMsg, IbcSrcCallback, IbcTimeout,
    MessageInfo, Response, StdResult, Uint128, Uint64, from_json,
};
use serde::{Deserialize, Serialize};

use crate::error::ContractError;
use crate::msg::{ConfigResponse, ExecuteMsg, InstantiateMsg, QueryMsg, QuoteResponse, MAX_FEE_BPS};
use crate::state::{Config, CONFIG, FEES_HELD};

/// How long an outbound transfer may take before it times out and everything goes back.
const TIMEOUT_SECONDS: u64 = 15 * 60;
/// Gas the Hub may spend on the confirmation callback of an outbound transfer.
const SOURCE_CALLBACK_GAS: u64 = 1_000_000;

// ---------- what travels in IBC packets ----------

/// ICS-20 packet data (version 1).
#[derive(Deserialize)]
struct TransferData {
    denom: String,
    amount: String,
    sender: String,
    receiver: String,
    #[serde(default)]
    memo: String,
}

/// The part of the memo that is ours; the rest (`dest_callback`, `src_callback`) belongs to the callbacks middleware.
#[derive(Serialize, Deserialize)]
struct InboundInfo {
    /// Who gets the USDC on the Hub.
    to: String,
    /// The most the sender accepts to pay; a higher fee makes the transfer fail and the sender gets it back.
    #[serde(default)]
    max_fee: Option<Uint128>,
}
#[derive(Deserialize)]
struct InboundMemo {
    redlion: Option<InboundInfo>,
}

#[derive(Serialize, Deserialize)]
struct OutboundInfo {
    /// Who gets everything back when the transfer fails.
    refund: String,
    /// The fee that waits in the contract until the transfer is confirmed.
    fee: Uint128,
}
#[derive(Serialize)]
struct OutboundMemo {
    src_callback: IbcSrcCallback,
    redlion: OutboundInfo,
}
#[derive(Deserialize)]
struct OutboundMemoIn {
    redlion: Option<OutboundInfo>,
}

// ---------- helpers ----------

/// The fee of an amount: rounded up, so that it is never zero while the rate is above zero.
pub fn fee_of(amount: Uint128, bps: u16) -> Result<Uint128, ContractError> {
    if bps == 0 || amount.is_zero() {
        return Ok(Uint128::zero());
    }
    let scaled = amount.checked_mul(Uint128::from(bps))?;
    Ok(scaled.checked_add(Uint128::new(9_999))?.checked_div(Uint128::new(10_000)).map_err(|e| cosmwasm_std::StdError::generic_err(e.to_string()))?)
}

/// A plain decimal number: digits only, no sign and no leading zero (Go's big.Int reads "010" as 8 and "0x10" as 16, Rust would read 10).
fn parse_amount(s: &str) -> Option<u128> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) || (s.len() > 1 && s.starts_with('0')) {
        return None;
    }
    s.parse::<u128>().ok()
}

const BECH32_CHARSET: &[u8] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";

fn bech32_polymod(values: &[u8]) -> u32 {
    const GEN: [u32; 5] = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
    let mut chk: u32 = 1;
    for v in values {
        let top = chk >> 25;
        chk = ((chk & 0x01ff_ffff) << 5) ^ u32::from(*v);
        for (i, g) in GEN.iter().enumerate() {
            if (top >> i) & 1 == 1 {
                chk ^= g;
            }
        }
    }
    chk
}

/// An Injective address: prefix `inj`, 20 bytes, with a valid bech32 checksum, so that a typo is refused here and not after a trip over IBC.
fn check_receiver(s: &str) -> Result<(), ContractError> {
    let bad = || ContractError::BadReceiver(s.to_string());
    if s.len() != 42 || !s.starts_with("inj1") {
        return Err(bad());
    }
    let mut values: Vec<u8> = vec![3, 3, 3, 0, 9, 14, 10]; // the prefix "inj" expanded
    for b in s.as_bytes()[4..].iter() {
        let pos = BECH32_CHARSET.iter().position(|c| c == b).ok_or_else(bad)?;
        values.push(pos as u8);
    }
    if bech32_polymod(&values) == 1 { Ok(()) } else { Err(bad()) }
}

#[derive(Deserialize)]
struct AckJson {
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    error: Option<String>,
}

#[derive(PartialEq, Debug)]
enum Ack {
    Success,
    Error,
    /// Neither a `result` nor an `error`: not understood, so nothing is done on it.
    Unknown,
}

fn ack_of(ack: &IbcAcknowledgement) -> Ack {
    match from_json::<AckJson>(&ack.data) {
        Ok(AckJson { result: Some(_), error: None }) => Ack::Success,
        Ok(AckJson { error: Some(_), result: None }) => Ack::Error,
        _ => Ack::Unknown,
    }
}

fn load_admin(deps: &DepsMut, info: &MessageInfo) -> Result<Config, ContractError> {
    let cfg = CONFIG.load(deps.storage)?;
    if info.sender != cfg.admin {
        return Err(ContractError::Unauthorized {});
    }
    Ok(cfg)
}

fn pay(to: &str, amount: Uint128, denom: &str) -> BankMsg {
    BankMsg::Send { to_address: to.to_string(), amount: vec![Coin { denom: denom.to_string(), amount }] }
}

// ---------- entry points ----------

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn instantiate(deps: DepsMut, env: Env, _info: MessageInfo, msg: InstantiateMsg) -> Result<Response, ContractError> {
    if msg.fee_bps > MAX_FEE_BPS {
        return Err(ContractError::FeeTooHigh { bps: msg.fee_bps, max: MAX_FEE_BPS });
    }
    // There is no migrate entry point and the coins cannot be told apart later: refuse a configuration that is obviously wrong.
    let hash_ok = msg.usdc_denom.strip_prefix("ibc/").is_some_and(|h| h.len() == 64 && h.bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)));
    if !hash_ok {
        return Err(ContractError::BadConfig("usdc_denom must be ibc/ and 64 upper-case hex digits".into()));
    }
    let channel_ok = msg.channel.strip_prefix("channel-").is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    if msg.remote_denom.is_empty() || !channel_ok {
        return Err(ContractError::BadConfig("remote_denom must be set and the channel must look like channel-123".into()));
    }
    let cfg = Config {
        admin: deps.api.addr_validate(&msg.admin)?,
        pending_admin: None,
        treasury: check_treasury(&deps, &env, &msg.treasury)?,
        fee_bps: msg.fee_bps,
        usdc_denom: msg.usdc_denom,
        remote_denom: msg.remote_denom,
        channel: msg.channel,
    };
    CONFIG.save(deps.storage, &cfg)?;
    FEES_HELD.save(deps.storage, &Uint128::zero())?;
    Ok(Response::new().add_attribute("action", "instantiate"))
}

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn execute(deps: DepsMut, env: Env, info: MessageInfo, msg: ExecuteMsg) -> Result<Response, ContractError> {
    match msg {
        ExecuteMsg::Send { receiver, max_fee } => {
            let cfg = CONFIG.load(deps.storage)?;
            check_receiver(&receiver)?;
            if info.funds.len() != 1 || info.funds[0].denom != cfg.usdc_denom || info.funds[0].amount.is_zero() {
                return Err(ContractError::WrongFunds { expected: cfg.usdc_denom });
            }
            let amount = info.funds[0].amount;
            let fee = fee_of(amount, cfg.fee_bps)?;
            if let Some(max) = max_fee {
                if fee > max {
                    return Err(ContractError::FeeAboveMax { fee, max });
                }
            }
            let net = amount.checked_sub(fee).map_err(|_| ContractError::TooSmall {})?;
            if net.is_zero() {
                return Err(ContractError::TooSmall {});
            }
            let held = FEES_HELD.load(deps.storage)?.checked_add(fee)?;
            FEES_HELD.save(deps.storage, &held)?;
            let memo = to_json_string(&OutboundMemo {
                src_callback: IbcSrcCallback { address: env.contract.address.clone(), gas_limit: Some(Uint64::new(SOURCE_CALLBACK_GAS)) },
                redlion: OutboundInfo { refund: info.sender.to_string(), fee },
            })?;
            Ok(Response::new()
                .add_message(IbcMsg::Transfer {
                    channel_id: cfg.channel,
                    to_address: receiver.clone(),
                    amount: Coin { denom: cfg.usdc_denom, amount: net },
                    timeout: IbcTimeout::with_timestamp(env.block.time.plus_seconds(TIMEOUT_SECONDS)),
                    memo: Some(memo),
                })
                .add_attribute("action", "send")
                .add_attribute("sender", info.sender)
                .add_attribute("receiver", receiver)
                .add_attribute("amount", amount)
                .add_attribute("fee", fee))
        }
        ExecuteMsg::UpdateConfig { fee_bps, treasury } => {
            let mut cfg = load_admin(&deps, &info)?;
            no_funds(&info)?;
            if let Some(bps) = fee_bps {
                if bps > MAX_FEE_BPS {
                    return Err(ContractError::FeeTooHigh { bps, max: MAX_FEE_BPS });
                }
                cfg.fee_bps = bps;
            }
            if let Some(t) = treasury {
                cfg.treasury = check_treasury(&deps, &env, &t)?;
            }
            CONFIG.save(deps.storage, &cfg)?;
            Ok(Response::new().add_attribute("action", "update_config").add_attribute("fee_bps", cfg.fee_bps.to_string()).add_attribute("treasury", cfg.treasury))
        }
        ExecuteMsg::ProposeAdmin { new_admin } => {
            let mut cfg = load_admin(&deps, &info)?;
            no_funds(&info)?;
            cfg.pending_admin = Some(deps.api.addr_validate(&new_admin)?);
            CONFIG.save(deps.storage, &cfg)?;
            Ok(Response::new().add_attribute("action", "propose_admin").add_attribute("new_admin", new_admin))
        }
        ExecuteMsg::AcceptAdmin {} => {
            let mut cfg = CONFIG.load(deps.storage)?;
            no_funds(&info)?;
            if cfg.pending_admin.as_ref() != Some(&info.sender) {
                return Err(ContractError::Unauthorized {});
            }
            cfg.admin = info.sender.clone();
            cfg.pending_admin = None;
            CONFIG.save(deps.storage, &cfg)?;
            Ok(Response::new().add_attribute("action", "accept_admin").add_attribute("admin", info.sender))
        }
        ExecuteMsg::Release { amount } => {
            load_admin(&deps, &info)?;
            no_funds(&info)?;
            let held = FEES_HELD.load(deps.storage)?;
            if amount.is_zero() || amount > held {
                return Err(ContractError::NotHeld { held });
            }
            FEES_HELD.save(deps.storage, &(held - amount))?;
            Ok(Response::new().add_attribute("action", "release").add_attribute("amount", amount))
        }
        ExecuteMsg::Rescue { denom, to, amount } => {
            let cfg = load_admin(&deps, &info)?;
            no_funds(&info)?;
            let to = deps.api.addr_validate(&to)?;
            let balance = deps.querier.query_balance(&env.contract.address, &denom)?.amount;
            let held = if denom == cfg.usdc_denom { FEES_HELD.load(deps.storage)? } else { Uint128::zero() };
            let free = balance.saturating_sub(held);
            if amount.is_zero() || amount > free {
                return Err(ContractError::NotFree { free });
            }
            Ok(Response::new().add_message(pay(to.as_str(), amount, &denom)).add_attribute("action", "rescue").add_attribute("to", to).add_attribute("amount", amount).add_attribute("denom", denom))
        }
    }
}

fn check_treasury(deps: &DepsMut, env: &Env, s: &str) -> Result<Addr, ContractError> {
    let a = deps.api.addr_validate(s)?;
    if a == env.contract.address {
        return Err(ContractError::BadTreasury {});
    }
    Ok(a)
}

fn no_funds(info: &MessageInfo) -> Result<(), ContractError> {
    if info.funds.is_empty() { Ok(()) } else { Err(ContractError::UnexpectedFunds {}) }
}

/// USDC arrived from Injective with this contract as the receiver: pay the real receiver named in the memo, and the treasury.
/// A transfer that cannot be served (another coin or channel, no receiver in the memo, an amount that the fee eats, a fee above
/// the sender's maximum) makes this callback fail: the Hub then writes an error acknowledgement and the sender gets the coins
/// back on Injective by itself. A transfer that failed on the way is not our business and is left alone.
#[cfg_attr(not(feature = "library"), entry_point)]
pub fn ibc_destination_callback(deps: DepsMut, env: Env, msg: IbcDestinationCallbackMsg) -> Result<IbcBasicResponse, ContractError> {
    let no = |why: &str| ContractError::Inbound(why.to_string());
    match ack_of(&msg.ack) {
        Ack::Success => {}
        Ack::Error | Ack::Unknown => return Ok(IbcBasicResponse::new().add_attribute("action", "inbound_skipped").add_attribute("why", "the transfer did not succeed")),
    }
    let cfg = CONFIG.load(deps.storage)?;
    let data = from_json::<TransferData>(&msg.packet.data).map_err(|_| no("unreadable packet"))?;
    if msg.packet.dest.channel_id != cfg.channel || data.denom != cfg.remote_denom || data.receiver != env.contract.address.as_str() {
        return Err(no("not the USDC of our channel"));
    }
    let amount = Uint128::new(parse_amount(&data.amount).ok_or_else(|| no("bad amount"))?);
    let info = from_json::<InboundMemo>(data.memo.as_bytes()).ok().and_then(|m| m.redlion).ok_or_else(|| no("no receiver in the memo"))?;
    let to = deps.api.addr_validate(&info.to).map_err(|_| no("bad receiver in the memo"))?;
    if to == env.contract.address {
        return Err(no("the receiver cannot be the contract itself"));
    }
    let fee = fee_of(amount, cfg.fee_bps)?;
    if let Some(max) = info.max_fee {
        if fee > max {
            return Err(ContractError::FeeAboveMax { fee, max });
        }
    }
    let net = amount.saturating_sub(fee);
    if net.is_zero() {
        return Err(no("the amount is not above the fee"));
    }
    // What is paid out must have arrived: the fees of transfers in flight are not ours to spend.
    let balance = deps.querier.query_balance(&env.contract.address, &cfg.usdc_denom)?.amount;
    if balance < FEES_HELD.load(deps.storage)?.checked_add(amount)? {
        return Err(no("the coins have not arrived"));
    }
    let mut res = IbcBasicResponse::new().add_message(pay(to.as_str(), net, &cfg.usdc_denom));
    if !fee.is_zero() {
        res = res.add_message(pay(cfg.treasury.as_str(), fee, &cfg.usdc_denom));
    }
    Ok(res
        .add_attribute("action", "inbound")
        .add_attribute("sender", data.sender)
        .add_attribute("to", to)
        .add_attribute("amount", amount)
        .add_attribute("fee", fee))
}

/// The outcome of an outbound transfer: pay the fee to the treasury on success, give everything back otherwise.
#[cfg_attr(not(feature = "library"), entry_point)]
pub fn ibc_source_callback(deps: DepsMut, env: Env, msg: IbcSourceCallbackMsg) -> Result<IbcBasicResponse, ContractError> {
    let (packet, ack) = match msg {
        IbcSourceCallbackMsg::Acknowledgement(m) => (m.original_packet.clone(), ack_of(&m.acknowledgement)),
        IbcSourceCallbackMsg::Timeout(m) => (m.packet, Ack::Error),
    };
    settle(deps, &env, &packet, ack)
}

fn settle(deps: DepsMut, env: &Env, packet: &IbcPacket, ack: Ack) -> Result<IbcBasicResponse, ContractError> {
    let skip = |why: &str| Ok(IbcBasicResponse::new().add_attribute("action", "outbound_skipped").add_attribute("why", why.to_string()));
    let cfg = CONFIG.load(deps.storage)?;
    let Ok(data) = from_json::<TransferData>(&packet.data) else { return skip("unreadable packet") };
    if data.sender != env.contract.address.as_str() {
        return skip("not sent by this contract");
    }
    let Ok(memo) = from_json::<OutboundMemoIn>(data.memo.as_bytes()) else { return skip("no info in the memo") };
    let Some(info) = memo.redlion else { return skip("no info in the memo") };
    let Some(net) = parse_amount(&data.amount) else { return skip("bad amount") };
    if ack == Ack::Unknown {
        return skip("acknowledgement not understood");
    }
    let held = FEES_HELD.load(deps.storage)?;
    // After a `Release` of this transfer's fee the fee is no longer counted: then only the net amount is refunded, and a
    // confirmation pays nothing (the fee is already free for `Rescue`).
    let fee_counted = info.fee <= held;
    if ack == Ack::Success {
        if !fee_counted {
            return skip("the fee was released by the admin");
        }
        let balance = deps.querier.query_balance(&env.contract.address, &cfg.usdc_denom)?.amount;
        if balance < held {
            return skip("the fees are not in the contract");
        }
        FEES_HELD.save(deps.storage, &(held - info.fee))?;
        let mut res = IbcBasicResponse::new();
        if !info.fee.is_zero() {
            res = res.add_message(pay(cfg.treasury.as_str(), info.fee, &cfg.usdc_denom));
        }
        return Ok(res.add_attribute("action", "outbound_done").add_attribute("fee", info.fee));
    }
    // Failed or timed out: the net amount has just come back to the contract in the same transaction, so it is always refunded.
    let to: Addr = match deps.api.addr_validate(&info.refund) {
        Ok(a) => a,
        Err(_) => return skip("bad refund address"),
    };
    let mut back = Uint128::new(net);
    if fee_counted {
        back = back.checked_add(info.fee)?;
        FEES_HELD.save(deps.storage, &(held - info.fee))?;
    }
    Ok(IbcBasicResponse::new()
        .add_message(pay(to.as_str(), back, &cfg.usdc_denom))
        .add_attribute("action", "outbound_refunded")
        .add_attribute("refund", to)
        .add_attribute("amount", back))
}

#[cfg_attr(not(feature = "library"), entry_point)]
pub fn query(deps: Deps, _env: Env, msg: QueryMsg) -> StdResult<Binary> {
    match msg {
        QueryMsg::Config {} => {
            let c = CONFIG.load(deps.storage)?;
            to_json_binary(&ConfigResponse {
                admin: c.admin.to_string(),
                pending_admin: c.pending_admin.map(|a| a.to_string()),
                treasury: c.treasury.to_string(),
                fee_bps: c.fee_bps,
                max_fee_bps: MAX_FEE_BPS,
                usdc_denom: c.usdc_denom,
                remote_denom: c.remote_denom,
                channel: c.channel,
                fees_held: FEES_HELD.load(deps.storage)?,
            })
        }
        QueryMsg::Quote { amount } => {
            let c = CONFIG.load(deps.storage)?;
            let fee = fee_of(amount, c.fee_bps).map_err(|e| cosmwasm_std::StdError::generic_err(e.to_string()))?;
            to_json_binary(&QuoteResponse { fee, net: amount.saturating_sub(fee) })
        }
    }
}
