use cosmwasm_schema::{cw_serde, QueryResponses};
use cosmwasm_std::Uint128;

/// The most the admin can ever set: 1%.
pub const MAX_FEE_BPS: u16 = 100;

#[cw_serde]
pub struct InstantiateMsg {
    pub admin: String,
    pub treasury: String,
    /// Fee in basis points of the amount; 0 is allowed.
    pub fee_bps: u16,
    /// How the coin is called on the Hub: `ibc/...`.
    pub usdc_denom: String,
    /// How the coin is called in the packets that arrive from Injective: `erc20:0x...`.
    pub remote_denom: String,
    /// The Hub side of the channel to Injective (`channel-220`).
    pub channel: String,
}

#[cw_serde]
pub enum ExecuteMsg {
    /// Sends the attached USDC to an Injective address. The fee is kept aside and paid to the treasury when the transfer
    /// is confirmed; when the transfer fails or times out, everything goes back to the sender.
    /// `max_fee`: the most the sender accepts to pay; when the fee is higher the transfer is refused.
    Send { receiver: String, max_fee: Option<Uint128> },
    // --- admin ---
    UpdateConfig { fee_bps: Option<u16>, treasury: Option<String> },
    ProposeAdmin { new_admin: String },
    AcceptAdmin {},
    /// Takes `amount` off the fees that are counted as held. For a transfer whose confirmation never came (the callback failed):
    /// after that `Rescue` can pay the user or the treasury. Only the admin, and only after looking at the transfer.
    Release { amount: Uint128 },
    /// Sends coins that got stuck here (a transfer with a bad memo, a wrong coin) to `to`. Never touches the fees and refunds of transfers in flight.
    Rescue { denom: String, to: String, amount: Uint128 },
}

#[cw_serde]
#[derive(QueryResponses)]
pub enum QueryMsg {
    #[returns(ConfigResponse)]
    Config {},
    /// What a transfer of `amount` costs.
    #[returns(QuoteResponse)]
    Quote { amount: Uint128 },
}

#[cw_serde]
pub struct ConfigResponse {
    pub admin: String,
    pub pending_admin: Option<String>,
    pub treasury: String,
    pub fee_bps: u16,
    pub max_fee_bps: u16,
    pub usdc_denom: String,
    pub remote_denom: String,
    pub channel: String,
    /// Fees of transfers that are still in flight (kept in the contract until they are confirmed).
    pub fees_held: Uint128,
}

#[cw_serde]
pub struct QuoteResponse {
    pub fee: Uint128,
    pub net: Uint128,
}
