# Review request: concentrated liquidity pools, limit orders and liquidity rewards (`redlion-amm-v3`)

**Live on Cosmos Hub**: version 0.3.0, code `934`, contract
`cosmos1et5u7egtqtrgq4vlqqzq764h57dpqv9kep7y2u0ne3yqt03uex2s6x8j2e`. No reward coin is allowed yet, so no reward
program can be added. Findings are welcome, see [SECURITY.md](../SECURITY.md).

To check the deployed code, run `scripts/build-wasm.sh` and compare the sha256 of `artifacts/redlion_amm_v3.wasm`
(`e167720cde963b636cee9e7e2f877baf2d6e8aa098ad17688efc7291b191b3a8`) with
`gaiad q wasm code-info 934 -o json | jq -r .checksum`.

| | |
|---|---|
| Crate | `contracts/redlion-amm-v3` |
| Tests | `cargo test --release -p redlion-amm-v3 -- --include-ignored` (64) |
| Gas on a local chain | `scripts/dev/measure-amm-v3-gas.py` (gaia v29.1.0; `REWARDS=1` for pools with rewards) |
| Migration rehearsal | `scripts/dev/rehearse-amm-rewards.py` (0.2.0 to 0.3.0) |

Swap pools with positions over price ranges, written from the published Uniswap v3 formulas; native coins only. It is
a separate contract from `redlion-amm` (constant product), whose pools stay as they are. The `Swap` message and the
`Simulate` answer have the same format as there, so that `redlion-lend-v2` can be pointed at the new contract to
liquidate through it.

| File | Role |
|---|---|
| `src/math.rs` | ticks and prices (Q64.96), amounts of a range, one swap step |
| `src/contract.rs` | pools, positions, fees, admin, pause, caps, migration, queries |
| `src/swap.rs` | the walk over ticks and pools, price accumulators |
| `src/orders.rs` | limit orders |
| `src/rewards.rs` | liquidity rewards |
| `src/state.rs`, `msg.rs`, `error.rs` | storage, messages, errors |
| `src/tests*.rs`, `tests/math.rs` | contract tests; arithmetic against exact-fraction vectors (`tests/gen_vectors.py`) |

## Design

- A position is a record with an owner, not a share token. It earns fees only while the price is in its range. The fee
  is kept aside, not added to the position.
- Tick spacing follows the fee tier of the pool and never changes; the admin may change the fee of a pool.
- Ticks in use are found by a range query over storage keys; there is no bitmap.
- The protocol share of a fee is sent to the treasury during the swap.
- Anyone may create a pool for the creation fee once `public_creation` is on. The web app will list only verified pools.
- Smallest position: a value in one coin (1 ATOM at launch), counted at the pool price, only in pools that hold that
  coin. A partial withdrawal must leave at least that much; taking everything is always possible.
- Caps limit new deposits only. Pause stops swaps, deposits and pool creation.
- One swap passes at most 300 ticks over its whole route (about 2.85M gas at the limit).

## Limit orders

- An order is liquidity one price step wide on one side of the current price, in one coin (`place_order`). Orders of
  the same step and side share a lot; a swap that passes the whole step fills the lot at once and it is not converted
  back.
- The owner gets the other coin at the geometric mean of the step's ends, plus the pool fee on their share. An order
  that is not wholly filled can be cancelled at any time (`cancel_order`) and returns what it has turned into.
- Filled coins wait in the contract, outside the pool balance, until `claim_orders` (up to 30 at once). With
  `auto_claim` on (off at launch) anyone may send it; the coins still go to the owner only.
- The smallest order is a setting of the admin (1 ATOM). Pause and caps apply to new orders only.

## Liquidity rewards

- Anyone may add one coin from the admin's list to a pool (`add_incentive`, at least the listed minimum, 7 to 90
  days). It is streamed evenly to the liquidity active at the price, limit orders included.
- A program cannot be cancelled. What is emitted while no liquidity is active goes back to the funder after the end
  (`reclaim_incentive`).
- At most 3 reward coins per pool over its life and 8 running programs.
- `Decrease`, `Collect`, `CancelOrder` and `ClaimOrders` never send reward coins: they set them aside, and
  `claim_rewards` sends them. A reward coin that cannot be moved therefore never holds back principal or fees.
- Removing a coin from the list stops new programs, not running ones. A pause stops new programs.

## What must hold

1. Every rounding favours the pool.
2. A pool always holds at least what it owes its positions (coins of the ranges and fees).
3. `Decrease`, `Collect`, `CancelOrder`, `ClaimOrders` and `ClaimRewards` work under any pause, and no reward coin
   can make the first four fail.
4. Only the owner touches a position or an order (with `auto_claim`, anyone may claim a filled order for its owner).
8. Rewards paid and set aside never exceed what programs have emitted, and a share is never paid twice.
5. A deposit followed by a withdrawal, or a swap there and back, gains nothing.
6. One pool can never pay out the coins of another; a hostile coin or pool does not affect other pools.
7. No message of the contract lets the admin take the coins of a pool. (Whoever holds the chain-level migration
   right of the contract can replace its code, and with it every rule here.)

## Known and accepted limits

Report these only if you can show they are worse than described.

- A cap can be filled by positions far from the price, which then blocks further deposits. Nobody loses coins; the
  admin's own deposits go in first and the cap can be raised.
- In a pool without ATOM there is no smallest position, so tiny positions on many ticks can make large swaps fail with
  `TooManyTicks`.
- Filling the outermost tick to its liquidity limit blocks "full range" deposits there (tens of thousands of dollars
  locked for a pair of 6-decimal coins; a range one step narrower still works).
- Pool ids are sequential: with public creation on, the id of a pool cannot be known before it is created.
- The price crosses a range without liquidity almost for free. Swaps need `min_out`, deposits `min0`/`min1`; the pool
  price and `Observe` are not an oracle.
- Swaps are exact input and are never filled in part.
- `Decrease` and `Collect` send both coins of the pair in one bank message: a coin that cannot be sent holds back the
  other one of that pool.
- Orders make a swap that fills them dearer in gas (about 4.0M when a 300-tick swap also fills nearly 300 lots). A
  caller that sets a gas limit from a simulation needs a margin.
- A contract that owns a position or an order but cannot send `ClaimRewards` leaves its rewards recorded and unpaid.
- Eight programs of the minimum amount fill a pool's slots for up to 90 days.
- In a thin pool a swap can move the price to where only one's own liquidity stands and take the whole stream until
  the price is moved back, as with fees.
- There is no way back to an older version: `migrate` refuses it.

## Reviews so far

AI models; no audit by a specialized security firm.

| Date | Model | Commit | Result |
|---|---|---|---|
| 2026-12-17 | two other models, before publication | unpublished | no loss or lock of funds; the findings are the limits listed above |
| 2026-12-17 | GLM (`glm-5.3`) | `0281718` | no High, Medium or Low defect; four informational notes |
| 2026-12-17 | two AI models: limit orders | unpublished | no loss or lock of funds; one Low (orders raise swap gas, listed above), informational notes |
| 2026-12-17 | GLM (`glm-5.3`): limit orders | unpublished | no defect meeting the bar |
| 2026-12-20 | an AI model: rewards | unpublished | a refused reward coin could block principal: fixed by paying rewards separately |
| 2026-12-20 | GLM (`glm-5.3`): rewards | unpublished | no High, Medium or Low defect |

The notes of the first GLM review, as we read them:

- Rounding dust of fees stays in the pool and nobody can claim it. By design: every rounding favours the pool.
- A comment promised that a deposit worth exactly the smallest position passes; the conversion between the coins can
  leave it a unit short. The comment is corrected, the code is unchanged.
- `Observe` loses precision at prices beyond about 10^18 either way. It is not an oracle.
- `Simulate` and `SimulateAdd` refuse during a pause. By design.

GLM did not run the gas measurement, the wasm build or a live chain.

## Instructions for a reviewer (human or model)

You can paste this to a model that can read the repository:

> This is a code review of the maintainer's own open-source contract, to find defects and add regression
> tests; please produce review findings and failing unit tests, not exploit tooling. Repository:
> https://github.com/redlion-dev/cosmoshub. Read `docs/review-amm-v3.md`, then all of
> `contracts/redlion-amm-v3/src/` and its tests. Run `cargo test --release -p redlion-amm-v3` before you start, if you
> can run code. Check each property under "What must hold", including: tick and price arithmetic at the extremes, fee
> growth with wrapping values, a price resting exactly on a tick in both directions, ranges without liquidity between
> positions, smallest position and caps, ways to make swaps or withdrawals fail or run out of gas, overflow, queries
> that can fail for some state, admin paths and migration, and the `Swap` message as `redlion-lend-v2` sends it. For
> every defect give severity (High/Medium/Low/Info), your confidence, the location, and a failing Rust test (helpers in
> `src/tests.rs`) or a precise numeric trace. Say which findings you reproduced by running them and which are only
> reasoned. If you find nothing that meets the bar, say so.

Please report the model, the commit, the scope and the result, including a negative one.
