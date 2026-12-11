//! What the market reads from the hub.
//!
//! The response types list only the fields the market uses and accept unknown ones, so a hub upgrade that
//! adds fields does not stop the market.

use cosmwasm_std::{Addr, QuerierWrapper, StdResult, Uint128};
use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::error::ContractError;

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HubQuery {
    Config {},
    Pool {},
}

#[derive(Deserialize, Serialize)]
pub struct HubConfig {
    pub liatom_denom: String,
    pub bond_denom: String,
    pub pause: Option<String>,
}

#[derive(Deserialize, Serialize)]
pub struct HubPool {
    pub pool_value: Uint128,
    pub liatom_supply: Uint128,
    pub pending_liatom: Uint128,
}

fn ask<T: DeserializeOwned>(querier: &QuerierWrapper, hub: &Addr, msg: &HubQuery) -> StdResult<T> {
    querier.query_wasm_smart(hub, msg)
}

pub fn config(querier: &QuerierWrapper, hub: &Addr) -> StdResult<HubConfig> {
    ask(querier, hub, &HubQuery::Config {})
}

/// The hub's price of liATOM as (num, den): pool value over the supply used for pricing.
pub fn rate(querier: &QuerierWrapper, hub: &Addr) -> Result<(Uint128, Uint128), ContractError> {
    let p: HubPool = ask(querier, hub, &HubQuery::Pool {})?;
    let den = p.liatom_supply.checked_add(p.pending_liatom)?;
    if p.pool_value.is_zero() || den.is_zero() {
        return Err(ContractError::Blocked { reason: "the hub has no rate".into() });
    }
    Ok((p.pool_value, den))
}
