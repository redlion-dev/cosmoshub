# Review log

Thirteen series of independent AI review passes were run on this contract before the repository was published in
its current form. Findings of the earlier series were fixed, covered by tests and by deliberate breakages
(`scripts/dev/mutation-check.sh`); their reports are not kept here. This log lists the latest (13th) series.

| Date | Reviewer | Commit | Scope | Result |
|---|---|---|---|---|
| 2026-11-24 | sonnet (13th series) | `e896e13` | differential testing against an independent reference model | no disagreement that is a contract bug (5,000 cases, every transaction compared); the model is part of the simulator; documentation ambiguities clarified |
| 2026-11-24 | opus (13th series) | `e896e13` | build, keeper, web, supply chain | wasm build not reproducible (fixed), keeper service could not sign and its gas price was far above the network floor (fixed), contract address now shown in the web page, jailed validators accepted by the validator list (documented) |
| 2026-11-24 | haiku (13th series) | `e896e13` | parsing, serialisation, fuzzing | unknown JSON fields were ignored (fixed), unknown protobuf fields were rejected (fixed), unreachable panics in pure functions documented |
| 2026-12-09 | GLM-5.2 (external report, fourth model family) | `afeb52e` (code 849) | whole deployed contract, nine properties, seven attacker roles, arithmetic, message order | No findings. Five informational suspicions, none reproduced: a `Delegate` to a validator slashed to zero tokens fails the sweep (checked on a local chain: exits are not blocked, only balanced-mode `Deposit` and `Harvest` revert until the validator is removed from the list; one Hub infraction slashes at most 5%, so the state is not reachable); rounding dust of at most 1 uatom per claim; a sweep priced before the redemption (no accounting effect); liATOM sent outside `Redeem` stays locked (self-harm); an over-stated `denom_creation_fee` at instantiate leaves ownerless ATOM |
| 2026-12-09 | opus, sonnet, haiku (Pack mode round) | `337bf65` | Pack mode: leader and pack, `split_pack`, sweep to the leader, `migrate` | No critical or high. Medium (all three, reproduced): in `pack` mode a tokenized-share deposit followed by an immediate exit was not neutral for the validator, reopening limit 17 of audit-prep.md. Low: a small exit takes little from the leader (accepted, documented); the pro-rata comment in `execute_redeem_to_shares` did not hold in `pack`. Suspicions: tokenization refused at the first validator of an exit plan (checked on a local chain: jailed validators still allow it; a redelegation in progress does not), a chain liquid-staking cap on `Delegate` (not triggered with 25% caps), no dust folding in `SubmitUnbonding`, no name or version guard in `migrate` (not needed: only the wasm admin can migrate and the chain checks the code id) | Medium fixed in `6612a58`: exits take the LSM inflow first (`LSM_INFLOW`), with unit tests and a simulator cycle test; dust folding added to `SubmitUnbonding` in `pack` mode |
| 2026-12-09 | local chain, not a review | `c5f100a` and later | migration from the real code 849 wasm (rebuilt from source, checksum equal to mainnet), `pack` mode with real LSM inflow, jailed validators, migrations inside the new line, gas at 50 validators (`scripts/dev/check-*.sh`, `measure-gas-50.sh`) | No defects. `migrate` costs 192k gas, keeps config, validators, batches, delegations and balances, a batch opened by code 849 finalizes and pays out under the new code; `pack` exits and the queue take the inflow first; jailed validators holding inflow do not block exits; A to B to A migrations inside the new line keep mode and inflow; migration to code 849 is refused by the chain; the wasm built from a clean archive has a stable checksum. Gas per call in architecture.md section 12 | Gas is now measured. Open: a deposit of a share token into a jailed validator was not exercised |

If you run a pass of your own, please report it (model, commit, scope, result, including a negative result) as an
issue using the template in [ai-audit.md](ai-audit.md).

## Open items

- `unbonding_secs` should equal the chain's unbonding time. A longer value only slows redemptions (the early ATOM waits
  until `mature_at`); a value shorter than the chain's by more than 7 days makes late ATOM look like slashing. The keeper
  bot logs an error as soon as the two differ; it can be lowered only to 7/8 of its initial value.
- Real slashing, Redelegate limits, multi-validator tokenization in one transaction and the real LSM caps were never
  exercised on a live network. Gas is measured at 50 validators only on a local chain (architecture.md section 12).
- No pass by a fourth model family yet.
- The known limits are listed in audit-prep.md section 6.
