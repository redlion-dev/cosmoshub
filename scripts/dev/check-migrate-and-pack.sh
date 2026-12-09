#!/usr/bin/env bash
# Local-chain check of (1) `migrate` from the deployed code (code_id 849) to the current code and (2) Pack mode
# against real chain behaviour: LSM inflow, exits, mode switches. Throwaway chain in ~/s2, never touches
# ~/liatom-dev.
# Usage: check-migrate-and-pack.sh /path/to/old849.wasm /path/to/new.wasm
set -uo pipefail
export PATH=$PATH:$HOME/src/gaia/build:$HOME/.cargo/bin
OLD=${1:?old wasm}; NEW=${2:?new wasm}
ROOT=$HOME/s2/chain; H=$ROOT/node; CHAIN=liatom-s2
Q="gaiad --home $H"
G="gaiad --home $H --keyring-backend test"
TX="--chain-id $CHAIN --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
say() { echo "[$(date +%H:%M:%S)] $*"; }
FAILS=0
check() { if [ "$2" = "$3" ]; then say "PASS $1"; else say "FAIL $1: got '$2' expected '$3'"; FAILS=$((FAILS+1)); fi; }
ok()    { if [ "$2" = 0 ]; then say "PASS $1"; else say "FAIL $1"; FAILS=$((FAILS+1)); fi; }

pkill -f "gaiad start --home $H" 2>/dev/null; sleep 1
rm -rf "$ROOT"; mkdir -p "$H"
gaiad init s2 --chain-id $CHAIN --home "$H" >/dev/null 2>&1
sed -i 's/"stake"/"uatom"/g' "$H/config/genesis.json"
for k in validator deployer alice bob keeper val2 val3 val4; do $G keys add $k >/dev/null 2>&1; done
addr() { $G keys show "$1" -a; }
gaiad genesis add-genesis-account "$(addr validator)" 1000000000000uatom --home "$H"
for k in deployer alice bob keeper; do gaiad genesis add-genesis-account "$(addr $k)" 100000000000uatom --home "$H"; done
for k in val2 val3 val4; do gaiad genesis add-genesis-account "$(addr $k)" 300000000000uatom --home "$H"; done
gaiad genesis gentx validator 900000000000uatom --chain-id $CHAIN --keyring-backend test --home "$H" >/dev/null 2>&1
gaiad genesis collect-gentxs --home "$H" >/dev/null 2>&1
GJ=$H/config/genesis.json
# The signing validator holds 75% of the power: the three others never sign, and a chain needs more than 2/3.
# Window so large that the never-signing validators stay bonded for the whole run.
jq '.app_state.staking.params.unbonding_time = "300s"
  | .app_state.staking.params.max_entries = 7
  | .app_state.staking.params.min_commission_rate = "0.000000000000000000"
  | .app_state.gov.params.voting_period = "60s"
  | .app_state.gov.params.expedited_voting_period = "30s"
  | .app_state.liquid.params.global_liquid_staking_cap = "0.25"
  | .app_state.liquid.params.validator_liquid_staking_cap = "0.25"
  | .app_state.slashing.params.signed_blocks_window = "100000"
  | .app_state.slashing.params.min_signed_per_window = "0.010000000000000000"' "$GJ" > $ROOT/g.tmp && mv $ROOT/g.tmp "$GJ"
sed -i 's/^minimum-gas-prices = .*/minimum-gas-prices = "0uatom"/' "$H/config/app.toml"
sed -i '/^\[api\]/,/^\[/ s/^enable = false/enable = true/' "$H/config/app.toml"
sed -i 's/^timeout_commit = .*/timeout_commit = "2s"/' "$H/config/config.toml"
gaiad genesis validate --home "$H" >/dev/null || exit 1
nohup gaiad start --home "$H" > $ROOT/node.log 2>&1 &
sleep 20

send() {
  local out bcast hash res code
  out=$("$@" 2>&1) || { echo "send failed: $(echo "$out" | head -c 500)" >&2; return 1; }
  bcast=$(echo "$out" | grep "^{")
  if [ "$(echo "$bcast" | jq -r '.code')" != "0" ]; then echo "REJECTED: $(echo "$bcast" | jq -r '.raw_log' | head -c 500)" >&2; return 1; fi
  hash=$(echo "$bcast" | jq -r .txhash)
  for _ in $(seq 1 20); do sleep 1; res=$($Q q tx "$hash" -o json 2>/dev/null) && break || true; done
  code=$(echo "$res" | jq -r '.code')
  if [ "$code" != "0" ]; then echo "TX_FAILED: $(echo "$res" | jq -r '.raw_log' | head -c 500)" >&2; return 1; fi
  echo "$res"
}
sq() { $Q q wasm contract-state smart "$CONTRACT" "$1" -o json | jq -c .data; }
exec_as() { local who=$1 msg=$2; shift 2; send $G tx wasm execute "$CONTRACT" "$msg" --from "$who" "$@" $TX; }
bal() { $Q q bank balances "$1" -o json | jq -r "[.balances[] | select(.denom==\"$2\") | .amount][0] // \"0\""; }
deleg() { $Q q staking delegation "$CONTRACT" "$1" -o json 2>/dev/null | jq -r '.delegation_response.balance.amount // "0"'; }
delegs() { echo "L=$(deleg $V1) 2=$(deleg $V2) 3=$(deleg $V3) 4=$(deleg $V4)"; }
shares_of() { $Q q bank balances "$(addr bob)" -o json | jq -r "[.balances[] | select(.denom | startswith(\"$1/\")) | .denom] | sort | .[]"; }
# bob delegates AMOUNT to validator V, tokenizes it and puts the share token into the hub; prints nothing
lsm_into() { local v=$1 amt=$2 before d
  before=$(shares_of "$v")
  send $G tx staking delegate "$v" ${amt}uatom --from bob $TX >/dev/null || return 1
  send $G tx liquid tokenize-share "$v" ${amt}uatom "$(addr bob)" --from bob $TX >/dev/null || return 1
  d=$(comm -13 <(echo "$before" | sort) <(shares_of "$v" | sort) | head -1)
  [ -n "$d" ] || return 1
  exec_as bob '{"deposit_tokenized_shares":{}}' --amount "${amt}${d}" >/dev/null
}

V1=$($G keys show validator --bech val -a)
V2=$($G keys show val2 --bech val -a); V3=$($G keys show val3 --bech val -a); V4=$($G keys show val4 --bech val -a)
for n in 2 3 4; do
  TMP=$(mktemp -d); gaiad init v$n --chain-id $CHAIN --home "$TMP" >/dev/null 2>&1
  PK=$(gaiad tendermint show-validator --home "$TMP"); rm -rf "$TMP"
  jq -n --argjson pk "$PK" --arg m "val$n" '{pubkey:$pk, amount:"100000000000uatom", moniker:$m, identity:"", website:"", security:"", details:"",
    "commission-rate":"0.1","commission-max-rate":"0.2","commission-max-change-rate":"0.01","min-self-delegation":"1"}' > $ROOT/v$n.json
  send $G tx staking create-validator $ROOT/v$n.json --from val$n $TX >/dev/null || { say "create-validator $n failed"; exit 1; }
done
say "validators: $V1 $V2 $V3 $V4"

say "=========== PART 1: the deployed code (849 wasm), one validator, like mainnet"
CODE_OLD=$(send $G tx wasm store "$OLD" --from deployer $TX | jq -r '.events[] | select(.type=="store_code") | .attributes[] | select(.key=="code_id") | .value')
INIT=$(jq -nc --arg a "$(addr deployer)" --arg v "$V1" '{admin:$a, treasury:$a, fee_bps:1000, epoch_secs:60, unbonding_secs:300,
  min_deposit:"1000000", max_tvl:"340282366920938463463374607431768211455", denom_creation_fee:"10000000", validators:[{validator:$v, weight_bps:10000}]}')
send $G tx wasm instantiate "$CODE_OLD" "$INIT" --label s2-old --admin "$(addr deployer)" --amount 20000000uatom --from deployer $TX >/dev/null || { say "instantiate failed"; exit 1; }
CONTRACT=$($Q q wasm list-contract-by-code "$CODE_OLD" -o json | jq -r '.contracts[-1]')
DENOM="factory/$CONTRACT/liatom"
say "contract $CONTRACT old code $CODE_OLD"
exec_as alice '{"deposit":{}}' --amount 50000000uatom >/dev/null
exec_as bob '{"deposit":{}}' --amount 30000000uatom >/dev/null
sleep 8
exec_as keeper '{"harvest":{}}' >/dev/null
exec_as alice '{"redeem":{}}' --amount "10000000$DENOM" >/dev/null
sleep 62
exec_as keeper '{"submit_unbonding":{}}' >/dev/null
# a second queue entry that is still open (not submitted) when the migration happens
exec_as bob '{"redeem":{}}' --amount "5000000$DENOM" >/dev/null
say "old code state: pool=$(sq '{"pool":{}}')"
say "old code config: $(sq '{"config":{}}')"

snap() { for q in '{"config":{}}' '{"validators":{}}' '{"pool":{}}' '{"exchange_rate":{}}' '{"batch":{"batch_id":1}}' '{"batch":{"batch_id":2}}' \
  "{\"claim\":{\"batch_id\":1,\"address\":\"$(addr alice)\"}}" "{\"claim\":{\"batch_id\":2,\"address\":\"$(addr bob)\"}}"; do echo "$q => $(sq "$q" 2>&1)"; done; }
BEFORE=$(snap)
SUPPLY0=$($Q q bank total-supply-of "$DENOM" -o json | jq -r .amount)
DEL0=$(deleg $V1); CB0=$(bal "$CONTRACT" uatom)

say "=========== PART 2: migrate to the new code"
CODE_NEW=$(send $G tx wasm store "$NEW" --from deployer $TX | jq -r '.events[] | select(.type=="store_code") | .attributes[] | select(.key=="code_id") | .value')
# a non-admin cannot migrate
if send $G tx wasm migrate "$CONTRACT" "$CODE_NEW" '{}' --from keeper $TX >/dev/null 2>&1; then say "FAIL non-admin migrated"; FAILS=$((FAILS+1)); else say "PASS non-admin cannot migrate"; fi
MIG=$(send $G tx wasm migrate "$CONTRACT" "$CODE_NEW" '{}' --from deployer $TX) || { say "MIGRATE FAILED"; exit 1; }
say "migrate gas used: $(echo "$MIG" | jq -r .gas_used)"
say "migrate attributes: $(echo "$MIG" | jq -c '[.events[] | select(.type=="wasm") | .attributes[] | select(.key=="action" or .key=="from_version" or .key=="to_version" or .key=="mode") | {(.key):.value}] | add')"
check "contract now runs the new code" "$($Q q wasm contract "$CONTRACT" -o json | jq -r .contract_info.code_id)" "$CODE_NEW"
AFTER=$(snap)
say "--- state diff before/after migrate (expected: config gains mode; rewards accrue with time)"
diff <(echo "$BEFORE") <(echo "$AFTER") | head -20
stable() { grep -v '"config"' | grep -v '"exchange_rate"' | sed -E 's/"unclaimed_rewards":"[0-9]+",//; s/"accrued_fee":"[0-9]+",//; s/"pool_value":"[0-9]+",//'; }
D=$(diff <(echo "$BEFORE" | stable) <(echo "$AFTER" | stable) | wc -l)
check "delegated, supply, validators, batches, claims unchanged by migrate" "$D" "0"
check "config reads mode=balanced" "$(sq '{"config":{}}' | jq -r .mode)" "balanced"
check "token supply unchanged" "$($Q q bank total-supply-of "$DENOM" -o json | jq -r .amount)" "$SUPPLY0"
check "delegation unchanged" "$(deleg $V1)" "$DEL0"
check "contract balance unchanged" "$(bal "$CONTRACT" uatom)" "$CB0"
say "--- the old state keeps working under the new code"
exec_as alice '{"deposit":{}}' --amount 5000000uatom >/dev/null; ok "deposit after migrate" $?
exec_as keeper '{"harvest":{}}' >/dev/null 2>$ROOT/h.err; if [ $? = 0 ] || grep -q 'nothing to harvest' $ROOT/h.err; then say "PASS harvest after migrate (works or says nothing to harvest)"; else say "FAIL harvest after migrate: $(head -c 300 $ROOT/h.err)"; FAILS=$((FAILS+1)); fi
sleep 62
exec_as keeper '{"submit_unbonding":{}}' >/dev/null; ok "submit_unbonding after migrate (the open queue entry)" $?
exec_as deployer '{"update_config":{"fee_bps":1000}}' >/dev/null; ok "update_config after migrate" $?

say "=========== PART 3: add validators, switch to pack"
exec_as deployer "$(jq -nc --arg a "$V1" --arg b "$V2" --arg c "$V3" --arg d "$V4" \
  '{update_validators:{validators:[{validator:$a,weight_bps:6000},{validator:$b,weight_bps:2000},{validator:$c,weight_bps:1000},{validator:$d,weight_bps:1000}]}}')" >/dev/null; ok "update_validators to 4" $?
# No Rebalance here on purpose: a redelegation in progress makes the chain refuse every tokenization at the
# validators involved for the whole unbonding time (the known limitation of RedeemToShares). New stake reaches the
# new validators through deposits instead (balanced mode sends a deposit to the validator furthest below its weight).
for i in 1 2 3 4; do exec_as alice '{"deposit":{}}' --amount 30000000uatom >/dev/null; done
say "delegations after deposits in balanced mode: $(delegs)"
exec_as deployer '{"set_mode":{"mode":"pack"}}' >/dev/null; ok "set_mode pack" $?
check "config mode is pack" "$(sq '{"config":{}}' | jq -r .mode)" "pack"
RB=$(exec_as deployer '{"rebalance":{}}' 2>&1 >/dev/null); if echo "$RB" | grep -q 'only available in balanced mode'; then say "PASS rebalance refused in pack (by the mode, not by authorization)"; else say "FAIL rebalance in pack: $RB"; FAILS=$((FAILS+1)); fi
exec_as alice '{"deposit":{}}' --amount 8000000uatom >/dev/null
say "after a deposit in pack: $(delegs)  (everything new goes to the leader L)"

say "=========== PART 4: real LSM inflow into a non-leader and exits"
S0=$(delegs)
lsm_into "$V3" 6000000; ok "LSM deposit of 6 ATOM into val3 (pack, no overweight band)" $?
S1=$(delegs); say "before: $S0"; say "after:  $S1"
D3a=$(deleg $V3)
# an exit that is smaller than the inflow must come out of val3
exec_as bob '{"redeem_to_shares":{}}' --amount "4000000$DENOM" >/dev/null; ok "RedeemToShares 4 liATOM right after the deposit" $?
S2=$(delegs); say "after exit: $S2"
D3b=$(deleg $V3)
say "val3: $D3a -> $D3b (expected to drop by about 4 ATOM: the inflow leaves first)"
[ $((D3a - D3b)) -ge 3900000 ] && [ $((D3a - D3b)) -le 4100000 ] && say "PASS exit took the inflow from val3" || { say "FAIL exit did not come out of val3"; FAILS=$((FAILS+1)); }
# the rest of the inflow, plus more: an exit bigger than what is left of the inflow continues with the pack order
exec_as bob '{"redeem_to_shares":{}}' --amount "5000000$DENOM" >/dev/null; ok "RedeemToShares 5 liATOM (inflow left about 2 ATOM)" $?
S3=$(delegs); say "after second exit: $S3"
say "gas of an exit with 4 validators: $(exec_as alice '{"redeem_to_shares":{}}' --amount "1000000$DENOM" | jq -r '.gas_used + " / wanted " + .gas_wanted')"

say "--- the queue takes the inflow first as well"
lsm_into "$V4" 5000000; ok "LSM deposit of 5 ATOM into val4" $?
D4a=$(deleg $V4)
exec_as bob '{"redeem":{}}' --amount "3000000$DENOM" >/dev/null; ok "Redeem 3 liATOM into the queue" $?
sleep 62
exec_as keeper '{"submit_unbonding":{}}' >/dev/null; ok "submit_unbonding in pack" $?
D4b=$(deleg $V4)
say "val4: $D4a -> $D4b"
[ $((D4a - D4b)) -ge 2500000 ] && say "PASS the queue took the inflow from val4" || { say "FAIL queue did not take from val4"; FAILS=$((FAILS+1)); }

say "--- an exit larger than the leader's liquid-staking room (cap 25% of its tokens)"
exec_as alice '{"redeem_to_shares":{}}' --amount "40000000$DENOM" >/dev/null 2>$ROOT/bigexit.err; RC=$?
say "big exit rc=$RC: $(head -c 300 $ROOT/bigexit.err)"
say "delegations: $(delegs)"

say "=========== PART 5: back to balanced, and on"
exec_as deployer '{"set_mode":{"mode":"balanced"}}' >/dev/null; ok "set_mode balanced" $?
exec_as deployer '{"rebalance":{}}' >/dev/null; ok "rebalance works again (admin, balanced mode)" $?
exec_as alice '{"deposit":{}}' --amount 3000000uatom >/dev/null; ok "deposit in balanced" $?
say "delegations: $(delegs)"
say "pool: $(sq '{"pool":{}}')"

say "=========== PART 6: pre-migration batch finalizes and pays out under the new code"
sleep 150
exec_as keeper '{"finalize_batch":{"batch_id":1}}' >/dev/null; ok "finalize old batch 1" $?
A0=$($Q q bank balance "$(addr alice)" uatom -o json | jq -r .balance.amount)
exec_as alice '{"claim":{"batch_id":1}}' >/dev/null; ok "claim old batch 1" $?
A1=$($Q q bank balance "$(addr alice)" uatom -o json | jq -r .balance.amount)
say "alice uatom: $A0 -> $A1 (about +10 ATOM minus about 0.5 ATOM fee of the claim tx)"
[ $((A1 - A0)) -ge 9400000 ] && say "PASS claim of a pre-migration batch paid" || { say "FAIL claim paid too little"; FAILS=$((FAILS+1)); }
say "SUMMARY: $FAILS failures"
say "DONE"
