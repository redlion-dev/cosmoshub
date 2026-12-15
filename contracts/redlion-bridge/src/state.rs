use cosmwasm_schema::cw_serde;
use cosmwasm_std::{Addr, Uint128};
use cw_storage_plus::Item;

#[cw_serde]
pub struct Config {
    pub admin: Addr,
    pub pending_admin: Option<Addr>,
    pub treasury: Addr,
    pub fee_bps: u16,
    pub usdc_denom: String,
    pub remote_denom: String,
    pub channel: String,
}

pub const CONFIG: Item<Config> = Item::new("config");
/// Fees of outbound transfers that are not confirmed yet.
pub const FEES_HELD: Item<Uint128> = Item::new("fees_held");
