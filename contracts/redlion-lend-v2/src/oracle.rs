//! Prices signed off chain, carried by the transaction that needs them.

use cosmwasm_std::{Addr, Api, Env, Uint128};
use sha2::{Digest, Sha256};

use crate::error::ContractError;
use crate::math::{ratio, BPS};
use crate::msg::SignedPrice;
use crate::state::OracleConfig;

/// How far ahead of the block time a signature may be dated.
const MAX_AHEAD_SECS: u64 = 15;

/// What a signer signs (its sha256): chain, pool, coin, price and time, so that a signature is good for nothing else.
pub fn message(chain_id: &str, pool: &Addr, denom: &str, price: Uint128, time: u64) -> String {
    format!("redlion-oracle/v2|{chain_id}|{pool}|{denom}|{price}|{time}")
}

fn bad(reason: &str) -> ContractError {
    ContractError::BadPrice { reason: reason.to_string() }
}

/// The price the signatures agree on, and the time of the oldest of them. With two, their mean; with three or
/// more, the median: one signer alone can move the result by half the allowed spread at most.
pub fn price(
    api: &dyn Api,
    env: &Env,
    cfg: &OracleConfig,
    denom: &str,
    signed: &[SignedPrice],
    max_age_secs: u64,
) -> Result<(Uint128, u64), ContractError> {
    let now = env.block.time.seconds();
    if signed.len() < usize::from(cfg.threshold) || signed.len() > cfg.signers.len() {
        return Err(bad("wrong number of signatures"));
    }
    let mut seen = [false; 256];
    let mut prices = Vec::with_capacity(signed.len());
    let mut oldest = u64::MAX;
    for s in signed {
        let key = cfg.signers.get(usize::from(s.signer)).ok_or_else(|| bad("unknown signer"))?;
        if std::mem::replace(&mut seen[usize::from(s.signer)], true) {
            return Err(bad("a signer appears twice"));
        }
        if s.price.is_zero() {
            return Err(bad("zero price"));
        }
        if s.time.saturating_add(max_age_secs) < now || s.time > now + MAX_AHEAD_SECS {
            return Err(bad("too old or from the future"));
        }
        let hash = Sha256::digest(message(&env.block.chain_id, &env.contract.address, denom, s.price, s.time).as_bytes());
        if !api.secp256k1_verify(&hash, &s.signature, key)? {
            return Err(bad("bad signature"));
        }
        prices.push(s.price);
        oldest = oldest.min(s.time);
    }
    prices.sort();
    let n = prices.len();
    let result = if n == 2 {
        let (low, high) = (prices[0], prices[1]);
        let spread = ratio(&[(high - low).u128(), BPS], &[low.u128()], true)?;
        if spread.u128() > u128::from(cfg.max_spread_bps) {
            return Err(bad("the two prices are too far apart"));
        }
        low + (high - low) / Uint128::new(2)
    } else if n % 2 == 1 {
        prices[n / 2]
    } else {
        let (low, high) = (prices[n / 2 - 1], prices[n / 2]);
        low + (high - low) / Uint128::new(2)
    };
    Ok((result, oldest))
}
