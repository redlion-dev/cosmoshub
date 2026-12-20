# Review request: pools, lending and the price oracle

Codes 885 (pools) and 899 (lending, reviewed at 74d38db) are on Cosmos Hub. Our contracts from them are the pools
`cosmos18r97zyenuxa4jh4yzmh2dgsv2gzprzawfhwzyl6e54fg9k3pym5skkyx8y`, no longer used, and the ATOM
market `cosmos1dqflhg90v0vlp0ndlwg4p7evqtp2rfv9t9gvda0m5765y4j97sqsvr320a`, closed to new business.
Code 886 is an earlier lending build, replaced by 899.

## What changed since commit `33e4f36`: any coin as collateral

`git diff 33e4f36 -- contracts/redlion-lend`. Only redlion-lend changed. Instantiate takes `collateral` instead of
`hub`:

- `{"liatom":{"hub":"..."}}`: as before.
- `{"coin":{"denom":"..."}}`: any other coin. The rate is one to one for ever, nothing is asked of a hub, an oracle is
  mandatory (also when ATOM is lent), and its signers sign **debt units per unit of the collateral**.

Please look first at what this opens: markets that should be refused and are not, the guards with a constant rate
(`Poke`, `AcceptRate`, pauses), very large or very small prices and coins with other than 6 decimals, the swap route,
and liATOM markets behaving exactly as before.

## Three parts, in order of importance

1. `contracts/redlion-lend`: two lending markets, one wasm. Lenders supply one coin; borrowers lock liATOM (or, in
   a market made for it, any other coin) and borrow. liATOM is valued by the hub's own rate (pool value / supply), read by query; the injUSDC market also
   needs a signed ATOM price carried inside the transaction. A keeper may liquidate from `liq_threshold`, anybody from
   `open_threshold`. Once the collateral no longer covers the debt plus `min_bonus`, only the keeper may liquidate, so
   that only the keeper can write a loss off against the lenders. `LiquidateViaSwap` sells the seized liATOM through
   redlion-amm.
2. `contracts/redlion-amm`: constant-product (x*y=k) pools with multi-hop swaps. Only the admin creates pools for now.
3. `scripts/oracle`: the Python service that produces the signed prices.

`contracts/liatom-hub` is the deployed hub; it is in scope only for the queries redlion-lend relies on.

## Assumptions

- Cosmos Hub (gaia v29.1.0), block max_gas 75,000,000. liATOM is a tokenfactory denom with no force-transfer,
  burn-from or send hooks. A coin taken as collateral or lent has to be a plain bank coin in the same sense: the
  admin checks this before making a market.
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
- A price names no coins: it is bound to the market's address, and the signers have to be set up for the right pair.
  The service in `scripts/oracle` prices only ATOM in USDC so far.
- A coin with little liquidity can be moved cheaply and the liquidation bonus is at most 10%: such a market is a
  question of its limits. A cheap coin with many decimals loses price precision.
- A market with a coin as collateral must not be migrated to code 886, which cannot read its config (migrating
  forward again repairs it).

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
`scripts/dev/smoke-amm.sh`, `scripts/dev/smoke-lend.sh` and `scripts/dev/smoke-collateral.sh`.
