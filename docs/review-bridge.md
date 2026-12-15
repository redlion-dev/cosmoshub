# Review request: fee wrapper for USDC over IBC (`redlion-bridge`)

**Uploaded to Cosmos Hub as code `909`** (built from `dcfb944`, the bytes on chain have the sha256 below). Our contract
is `cosmos16e4s2mmvsnck0x4z2ykuznt5h83ylxdpekva9xz4wvx8z8uyuw2sgw2fv8` (fee 5 bps); treat any other contract running this
code as not ours. Findings are still welcome, see [SECURITY.md](../SECURITY.md).

| | |
|---|---|
| Crate | `contracts/redlion-bridge` |
| wasm sha256 | `3e7c684f9e01fb8d39e2b467f034c103beb83490f9ed6f6d4d70679f89c3dc23` (`bash scripts/build-wasm.sh`, the file `artifacts/redlion_bridge.wasm`) |
| Tests | `cargo test --release -p redlion-bridge` (28) |
| Stack | cosmwasm-std 2.2 with the `stargate` feature; Hub with wasmd v0.60.x and the ibc-go v10 callbacks middleware |

USDC reaches Injective with Circle CCTP. The Hub is not a CCTP chain, so the last leg to and from the Hub is an
ordinary ICS-20 transfer (Hub `channel-220`, Injective `channel-1`; the coin on the Hub is the IBC denom of
`transfer/channel-220/erc20:0xa00C59fF5a080D2b954d0c75e46E22a0c371235a`). This contract sits on that leg and takes a
fee: 0.05% by default, at most 1% (a constant in the code), set by the admin, possibly 0.

## Design

- **Inbound (Injective to Hub).** The user sends an ordinary transfer from Injective with the contract as receiver and
  the memo `{"dest_callback":{"address":"<contract>","gas_limit":"1000000"},"redlion":{"to":"<hub address>","max_fee":"<n>"}}`.
  After the delivery the Hub calls `ibc_destination_callback`: `to` gets the amount minus the fee, the treasury the fee.
  Whatever the contract cannot serve (wrong channel or coin, no or bad `to`, `to` equal to the contract, an amount that
  is not a plain decimal, an amount not above the fee, a fee above `max_fee`, coins that have not arrived) returns an
  error, so that ibc-go writes an error acknowledgement and the sender is refunded on Injective by the transfer module.
- **Outbound (Hub to Injective).** `Send {receiver, max_fee}` with the coin in funds. The fee is kept in the contract
  and counted in `FEES_HELD`; the rest goes out by `IbcMsg::Transfer` with a memo that carries a `src_callback` and the
  refund address and fee. `ibc_source_callback`: on a success acknowledgement the fee goes to the treasury; on an error
  acknowledgement or a timeout (15 minutes) the user gets the net amount and the fee back. Source callbacks are
  never retried by ibc-go.
- **Fee** is `ceil(amount * bps / 10000)` (zero only if the rate is zero). The user's `max_fee` caps it in both
  directions; the app fills it with the quoted fee.
- **Admin.** `UpdateConfig` (rate, treasury; the treasury cannot be the contract), a two-step admin handover, `Rescue`
  (take stuck coins, never what `FEES_HELD` counts), `Release` (lower `FEES_HELD` by an amount of a finished transfer
  whose callback failed, so that `Rescue` can pay it). There is deliberately **no per-transfer record** and **no
  `migrate` entry point** (the contract is migrated, if ever, by the wasm admin to another code).
- **Instantiate** checks the denom (`ibc/` and 64 upper-case hex digits), the channel (`channel-<number>`), a
  non-empty remote denom and the rate.
- The receiver on Injective is checked by the bech32 checksum (prefix `inj`, 20-byte address).

## Known and accepted

- `Release` is not tied to a packet: releasing the fee of a transfer that is only slow, not finished, pays it twice. It is
  handled by an admin procedure (release only after the packet is finished and its callback failed).
- The admin is also the wasm admin and can migrate the contract to any code; the limits of `Rescue` protect against a
  careless admin, not a compromised one.
- Only a live Hub can show: that the callbacks run for transfers sent and received by a contract, their real gas
  (the cap is 1,000,000), how Injective refunds an `erc20:` coin on an error acknowledgement, and its exact
  success acknowledgement.

## Reviews so far

- Two rounds by two Claude models (Opus and Sonnet): no finding of medium severity or higher; the fixes of both rounds
  are in the code (refund of every inbound transfer that does not fit, always refunding the net amount, `max_fee`,
  balance checks before payouts, the bech32 check, stricter instantiate and amount parsing). The model that wrote the
  code is among these reviewers.
- One review by an outside model, GLM-5.3, of this repository at `dcfb944`: **nothing of medium severity or higher**.
  It found one Low and two Info points, all accepted without a code change so that the binary all three reviews read is
  the one that was uploaded:
  - the contract's own address is accepted as admin at instantiate (the admin page cannot produce this, and the address
    does not exist before the contract does);
  - a `max_fee` written as a JSON number instead of a string makes the memo fail to parse, so the transfer is refused and
    refunded (safe; the app writes a string);
  - coins attached to the instantiate message are not refused (recoverable with `Rescue`).
  It also checked the bech32 test against BIP-173 vectors with an independent implementation and confirmed that the
  cost of a mistaken `Release` is one fee, borne by the treasury and never by a user.
- **Live test on mainnet, 15 December 2026, with 0.1 USDC each way** (tx `66BD7237…` inbound, `9A249414…` and `4AC1099D…`
  outbound): both directions worked as designed. The destination callback and both source callbacks (send and
  acknowledgement) ran with `callback_result: success` and used well under the 1,000,000 cap (the Hub's limits for them
  were 233,095, 275,136 and 171,313 gas); the user received 99,950 of 100,000, the treasury 50 per direction, and the
  contract ended with an empty balance and `fees_held` 0. Injective's success acknowledgement was accepted.
- Still open: Injective's refund of an `erc20:` coin after an error acknowledgement (a refused inbound transfer) and a
  timed-out outbound transfer have not been exercised on the live chain; both are covered by unit tests only.

## What to try to break

1. Theft or loss for users: taking or locking coins, taking a refund or an inbound payment that is not yours, avoiding
   or inflating the fee, making another user's legitimate transfer fail.
2. The accounting of `FEES_HELD` and the balance checks in both callbacks along every path: success, error, timeout,
   unknown acknowledgement, a skipped callback, `Release`, `Rescue`, coins sent directly to the contract.
3. What ibc-go and wasmd really do with callbacks and with an error in a destination callback; the memo parsing (extra
   keys, numbers as strings, a memo that names another contract, a packet with no `dest_callback`).
4. Arithmetic and parsing: the rounding of the fee, `u128` against Go's `big.Int` for amounts, the bech32 check, the
   denom and channel checks.
5. The admin surface: what the worst honest mistake of a signer can do.

A finding counts with a test (a Rust function for `tests.rs`) or a step-by-step scenario with numbers.
