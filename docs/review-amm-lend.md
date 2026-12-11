# Review request: pools, lending and the price oracle

None of this is on mainnet yet. This is the last review before the wasm is uploaded.

## Three parts, in order of importance

1. `contracts/redlion-lend`: two lending markets, one wasm. Lenders supply ATOM (or injUSDC); borrowers lock liATOM
   and borrow. liATOM is valued by the hub's own rate (pool value / supply), read by query; the injUSDC market also
   needs a signed ATOM price carried inside the transaction. A keeper may liquidate from `liq_threshold`, anybody from
   `open_threshold`. Once the collateral no longer covers the debt plus `min_bonus`, only the keeper may liquidate, so
   that only the keeper can write a loss off against the lenders. `LiquidateViaSwap` sells the seized liATOM through
   redlion-amm.
2. `contracts/redlion-amm`: constant-product (x*y=k) pools with multi-hop swaps. Only the admin creates pools for now.
3. `scripts/oracle`: the Python service that produces the signed prices.

`contracts/liatom-hub` is the deployed hub; it is in scope only for the queries redlion-lend relies on.

## Assumptions

- Cosmos Hub (gaia v29.1.0), block max_gas 75,000,000. liATOM is a tokenfactory denom with no force-transfer,
  burn-from or send hooks.
- The admin of each contract, including the wasm admin, is trusted (it can migrate).

## Known and accepted, do not report as new

- Whoever sends a transaction may choose any validly signed price within the age limit (shorter for liquidations).
- Two compromised oracle keys can set any price. The jump guard limits what borrowing accepts to one step per window
  (`Poke` with prices walks its anchor); liquidations do not use it.
- The very first price of a market has nothing to be compared with: the market is poked with a price before it takes
  deposits.
- A one-coin exit from a pool sells the other coin into what remains, at any price impact: the user's choice, to be
  warned about in the interface.
- The market does not look at the hub's validators: a slash shows in the hub rate, which every valuation uses. A fall
  of the rate within `max_down_bps` stops nothing; a deeper one below the recent rate stops borrowing and
  liquidations; the same depth below the highest rate stops borrowing only; a too fast rise stops borrowing.
- Parameter changes other than lowering thresholds and replacing signers act at once.
- Until a loss is written off, a lender can still withdraw in full at the others' expense.

## What to try to break

- A. Theft or loss for lenders or borrowers: rounding, share and debt-index arithmetic, first depositor, interest and
  reserves, bad debt write-off, any message order that leaves the market owing more than it has and is owed.
- B. Liquidation: can a healthy position be liquidated, can an unhealthy one become impossible to liquidate, can a
  non-keeper cause a loss to be booked (directly or in several steps), can anyone profit from the shrinking bonus, the
  half-liquidation rule or the minimum-debt rules?
- C. Oracle checks in the contract: signature reuse across chains, markets or time; signer rotation; the jump guard;
  anything that lets one signer decide the price.
- D. The Python service: can a faulty or hostile source, clock or network answer make it sign a wrong price or stop
  signing for good?
- E. `LiquidateViaSwap` and its reply: reentrancy, partial failure, funds left behind, a hostile route.
- F. The pools: LP share arithmetic, rounding direction, multi-hop slippage limits, donations, pause.
- G. Anything else.

## How to report

- A finding counts only with a test or a concrete step-by-step scenario with numbers. "Looks risky" is not a finding.
- For every finding give: severity, the exact file and function, the scenario, the funds at risk, the smallest fix.
- For each area say what you actually covered and how. Do not write "no issues found" without that.
- List separately what you suspect but could not show, and what you could not check.

## Building

`bash scripts/build-wasm.sh` builds all three contracts; `cargo test` runs their tests; the local-chain scenarios are
`scripts/dev/smoke-amm.sh` and `scripts/dev/smoke-lend.sh`.
