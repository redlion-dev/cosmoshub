# Review request: lending with shared collateral (`redlion-lend-v2`)

**Not uploaded to Cosmos Hub.** The code is meant to be uploaded once, and only after an outside review: after the
upcoming change of the Hub's upload permission, a bug may not be fixable with a new code. Findings are welcome, see
[SECURITY.md](../SECURITY.md).

| | |
|---|---|
| Crate | `contracts/redlion-lend-v2` |
| wasm sha256 | `e2a2d474d8780a8236e4f3dd6b47f325844feaf5aba774c5b56319570e7eb9d7` (`bash scripts/build-wasm.sh`) |
| Tests | `cargo test --release -p redlion-lend-v2` (38, with random histories over four coins) |
| Local chain | `scripts/dev/smoke-lend-v2.sh` with the real hub and pools; signing reference `scripts/dev/sign-price-v2.sh` |

It is a separate code with its own contract name, so a v1 market (`redlion-lend`, code 899) cannot be migrated to it
by mistake. Positions do not move between them.

## Design

- **One pool, a list of coins** (at most 16), listed by the admin. An account may use at most 8.
- A user's coins are in one of two places: **supplied** (lent out, earns interest, backs no debt) or **locked as
  collateral** (never lent, earns nothing, backs debts). `SetCollateral` moves a whole supply between the two.
- **Any borrowable coin against the sum of all collateral.** The risk is shared: a bad coin can drain the pool.
- A coin borrowed cannot be locked by the same account, and the other way round.
- liATOM is collateral only. The hub is fixed at instantiate.
- Coins are never removed, only disabled. Lower thresholds take effect after 7 days; `max_ltv` at once.
- Rates (kinked), `reserve_factor` (at most 25%), caps, thresholds and bonuses are per coin.

### Supply cap

`supply_cap` counts supplied plus locked. While a coin's `top_up_over_cap` is on, a borrower who already has that coin
locked may add to it although the cap is full, so that nobody can block a rescue top-up by filling the cap. What came
in above the cap is recorded per account (`over_cap`): it counts against liquidation, backs **no** borrowing, and goes
to the wallet rather than to supply when the collateral switch is turned off.

### Prices

- Per coin: `stable` (a signed dollar price; new borrowing stops outside 0.97 to 1.03), `atom`, `oracle` (signed price
  of the coin) or `liatom` (hub rate times the ATOM price).
- An account holding only ATOM and liATOM is valued in ATOM by the hub rate and needs **no oracle**. With any other
  coin everything is valued in dollars.
- Signed message: `redlion-oracle/v2|chain_id|contract|denom|price|time`; price is millionths of a dollar per base unit
  times 1e18. 2 of 3 signers, at most 60 s old (30 s in liquidation), a spread limit and a jump guard with a price
  anchor per coin. Prices travel inside the transaction; `Poke` walks the anchors.
- The hub rate is guarded in both directions, as in v1. While it is blocked, or the hub does not answer, liATOM that a
  liquidation does not seize counts at the highest rate seen (in the borrower's favour); who may liquidate and for what
  bonus counts it as nothing.

### Liquidation

- The keeper from `liq_threshold`, anybody from `open_threshold`. One debt and one collateral per call, up to half of
  the debt (all of it when the collateral no longer covers the debt with the full bonus, or the rest is below
  `min_debt`).
- The bonus shrinks with the spare collateral down to `min_bonus`. Below that only the keeper may liquidate.
- When only crumbs of collateral are left (less than `min_debt` of the repaid coin), **all** debts of the account are
  written off: reserves first, then the suppliers of those coins. Keeper only. The crumbs stay with the borrower.
- `LiquidateViaSwap` needs no money: the collateral is swapped through `redlion-amm` on a route the admin sets, the
  debt repaid, the surplus paid to the caller.

### A coin without a fresh price

If a coin's price has not been **used on chain for an hour** (which does not mean that nobody signs it), the keeper,
and only the keeper, may leave it out of a liquidation. The last accepted price is then used with a 20% margin in the
borrower's favour. The repaid coin and the seized coin always need a fresh price. One margin applies per price source,
by the account's net exposure. The margin decides only whether a liquidation may happen; who else may liquidate and the
bonus are decided by the cautious values (silent collateral 20% lower, silent debt 20% higher).

### Retiring a coin

The admin may take a coin's `max_ltv` and thresholds to zero. It backs no new debt at once, and after 7 days it no
longer keeps one, so the rest of the collateral can be liquidated. Debts are **not** written off while such a coin is
in the account with a price above a crumb, the last known price included. For a dead coin the signers have to sign its
real price, the keeper seizes it for that, and only then is the loss booked.

## Admin

`AddAsset`, `UpdateAsset`, `SetRoute`, `SetSigners` (after 7 days), `AcceptRate`, `Pause`/`Unpause` (all or one coin),
`UpdateConfig` (treasury, keeper, pools contract, rate guards, oracle limits; at once), two-step admin transfer. No
message takes users' funds. A pause never stops `Repay`, `AddCollateral`, `Withdraw` or removing collateral without a
debt.

`UpdateAsset` carries every field of the coin: while lower thresholds are waiting, sending the old ones cancels them.

## Trust and known limits

Accepted, please say if you disagree with any:

1. **Oracle:** two of the three signing keys can take everything that can be lent.
2. **Keeper:** it may leave out a live price that nobody used for an hour. If that price has moved more than 20% in the
   borrower's favour, it can liquidate a position that is healthy at the true price. Prices are meant to be poked more
   than once an hour; that service is not built yet.
3. **A dead coin** stays at its last price until somebody signs a real one. If it is the only collateral of a loan,
   nothing can be seized or written off without that signature. The tool for signing by hand is not built yet.
4. **Retiring a coin is a forced close:** after the 7 days anybody can liquidate the accounts that needed it, at the
   full bonus, although the coin may still be worth its price.
5. An account is not valued without a price for every coin of its own. A crumb of a coin without a price turns an
   ATOM/liATOM account into one that needs the oracle, and during an oracle outage strangers cannot liquidate it.
6. A lowered supply cap does not stop existing supplies being switched into collateral (`collateral_enabled` or
   `max_ltv` 0 does). The mark `over_cap` stays until that part is taken out, even if the cap is raised.
7. Collateral above the cap still keeps a loan alive: the loss is bounded by the loan, not by the cap.
8. While the hub does not answer, the `Account` query values liATOM at the highest rate seen without saying so.
9. The write-off threshold is that of the debt coin the keeper chose to repay.
10. Coins with 18 decimals and a very low price have coarse or zero integer prices; check before listing.

## Where to look first

1. The per-account `over_cap` accounting (`add_collateral`, `SetCollateral`, `set_locked`, the borrow limit).
2. The two valuations in liquidation: the one in the borrower's favour and the cautious one (`risk.rs`).
3. The silent price rule, the hub fallback and the write-off, alone and combined.
4. Retiring and restoring coins while positions exist.
5. Anything that lets one account hurt another or the suppliers: caps, dust, rounding, order of transactions.

## Reviews so far

Four rounds of internal AI review (two reviewers per round, models of the same family as the code's author, so **not
independent**). No review by people, none from outside yet. The third round found nothing of medium severity or higher;
the changes after it were covered by the fourth round, which found one medium issue, fixed by removing code. That
removal has been tested but not reviewed.

| Found (severity where rated medium or higher) | State |
|---|---|
| Two admin keys could list the "liATOM" of a fake hub and borrow out the pool | fixed: the hub is fixed at instantiate |
| One unit of liATOM made an account unliquidatable while the hub rate was blocked | fixed |
| The silent price margin raised the liquidator's bonus and left bad debt; one price was margined two ways | fixed |
| A full supply cap stopped a borrower from topping up | fixed, the fix needed the three rows below |
| High: with that top-up a coin backed loans far above its cap | fixed: `over_cap` backs no borrowing |
| One account over the cap stopped everybody holding the coin from borrowing | fixed |
| A value in the borrower's favour let a stranger liquidate into a shortfall | fixed: cautious values decide |
| `Poke` failed for every coin when a hub did not answer; liquidations voided by dust or a newer price | fixed |
| Medium: a retired coin without a price counted as nothing, so debts were written off while the borrower kept it | fixed: the rule is removed |
| Dead coin as only collateral cannot be written off without a signed price | open, operational (limit 3) |
