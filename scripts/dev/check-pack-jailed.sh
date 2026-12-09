#!/usr/bin/env bash
# Local-chain check of Pack mode when a validator that holds LSM inflow gets JAILED (downtime). Question: does the
# chain refuse tokenization at a jailed validator, and if so does that block RedeemToShares (the exit takes the
# inflow of that validator first)? Throwaway chain in ~/s3/chain, never touches ~/liatom-dev.
# Usage: check-pack-jailed.sh /path/to/new.wasm
set -uo pipefail
export PATH=$PATH:$HOME/src/gaia/build:$HOME/.cargo/bin
NEW=${1:?new wasm}
ROOT=$HOME/s3/chain; H=$ROOT/node; CHAIN=liatom-s3
Q="gaiad --home $H"
G="gaiad --home $H --keyring-backend test"
TX="--chain-id $CHAIN --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
say() { echo "[$(date +%H:%M:%S)] $*"; }

pkill -f "[g]aiad start" 2>/dev/null; sleep 1
rm -rf "$ROOT"; mkdir -p "$H"
gaiad init s3 --chain-id $CHAIN --home "$H" >/dev/null 2>&1
sed -i 's/"stake"/"uatom"/g' "$H/config/genesis.json"
for k in validator deployer alice bob keeper val2 val3; do $G keys add $k >/dev/null 2>&1; done
addr() { $G keys show "$1" -a; }
gaiad genesis add-genesis-account "$(addr validator)" 1000000000000uatom --home "$H"
for k in deployer alice bob keeper; do gaiad genesis add-genesis-account "$(addr $k)" 100000000000uatom --home "$H"; done
for k in val2 val3; do gaiad genesis add-genesis-account "$(addr $k)" 300000000000uatom --home "$H"; done
# the signing validator holds well over 2/3 of the power: val2 and val3 never sign
gaiad genesis gentx validator 900000000000uatom --chain-id $CHAIN --keyring-backend test --home "$H" >/dev/null 2>&1
gaiad genesis collect-gentxs --home "$H" >/dev/null 2>&1
GJ=$H/config/genesis.json
# window of 100 blocks, 50% to stay signed: val2 and val3 are jailed about 4 minutes after they are created;
# the downtime slash is the real Hub value (0.01%), the jail lasts an hour
jq '.app_state.staking.params.unbonding_time = "300s"
  | .app_state.staking.params.max_entries = 7
  | .app_state.staking.params.min_commission_rate = "0.000000000000000000"
  | .app_state.gov.params.voting_period = "60s"
  | .app_state.gov.params.expedited_voting_period = "30s"
  | .app_state.liquid.params.global_liquid_staking_cap = "0.25"
  | .app_state.liquid.params.validator_liquid_staking_cap = "0.25"
  | .app_state.slashing.params.signed_blocks_window = "100"
  | .app_state.slashing.params.min_signed_per_window = "0.500000000000000000"
  | .app_state.slashing.params.slash_fraction_downtime = "0.000100000000000000"
  | .app_state.slashing.params.downtime_jail_duration = "3600s"' "$GJ" > $ROOT/g.tmp && mv $ROOT/g.tmp "$GJ"
sed -i 's/^minimum-gas-prices = .*/minimum-gas-prices = "0uatom"/' "$H/config/app.toml"
sed -i '/^\[api\]/,/^\[/ s/^enable = false/enable = true/' "$H/config/app.toml"
sed -i 's/^timeout_commit = .*/timeout_commit = "2s"/' "$H/config/config.toml"
gaiad genesis validate --home "$H" >/dev/null || exit 1
nohup gaiad start --home "$H" > $ROOT/node.log 2>&1 &
sleep 20

send() {
  local out bcast hash res code
  out=$("$@" 2>&1) || { echo "send failed: $(echo "$out" | grep -o 'message index.*' | head -c 400)" >&2; return 1; }
  bcast=$(echo "$out" | grep "^{")
  if [ "$(echo "$bcast" | jq -r '.code')" != "0" ]; then echo "REJECTED: $(echo "$bcast" | jq -r '.raw_log' | head -c 400)" >&2; return 1; fi
  hash=$(echo "$bcast" | jq -r .txhash)
  for _ in $(seq 1 20); do sleep 1; res=$($Q q tx "$hash" -o json 2>/dev/null) && break || true; done
  code=$(echo "$res" | jq -r '.code')
  if [ "$code" != "0" ]; then echo "TX_FAILED: $(echo "$res" | jq -r '.raw_log' | head -c 400)" >&2; return 1; fi
  echo "$res"
}
sq() { $Q q wasm contract-state smart "$CONTRACT" "$1" -o json | jq -c .data; }
exec_as() { local who=$1 msg=$2; shift 2; send $G tx wasm execute "$CONTRACT" "$msg" --from "$who" "$@" $TX; }
bal() { $Q q bank balances "$1" -o json | jq -r "[.balances[] | select(.denom==\"$2\") | .amount][0] // \"0\""; }
deleg() { $Q q staking delegation "$CONTRACT" "$1" -o json 2>/dev/null | jq -r '.delegation_response.balance.amount // "0"'; }
delegs() { echo "L=$(deleg $V1) v2=$(deleg $V2) v3=$(deleg $V3)"; }
jailed() { $Q q staking validators -o json | jq -r ".validators[] | select(.operator_address==\"$1\") | (.jailed // false)"; }
shares_of() { $Q q bank balances "$(addr bob)" -o json | jq -r "[.balances[] | select(.denom | startswith(\"$1/\")) | .denom] | sort | .[]"; }
try() { local label=$1; shift; if out=$("$@" 2>&1 >/dev/null); then say "$label: OK"; else say "$label: FAILED: $(echo "$out" | head -c 400)"; fi; }
lsm_into() { local v=$1 amt=$2 before d
  before=$(shares_of "$v")
  send $G tx staking delegate "$v" ${amt}uatom --from bob $TX >/dev/null || return 1
  send $G tx liquid tokenize-share "$v" ${amt}uatom "$(addr bob)" --from bob $TX >/dev/null || return 1
  d=$(comm -13 <(echo "$before" | sort) <(shares_of "$v" | sort) | head -1)
  [ -n "$d" ] || return 1
  exec_as bob '{"deposit_tokenized_shares":{}}' --amount "${amt}${d}" >/dev/null
}

V1=$($G keys show validator --bech val -a); V2=$($G keys show val2 --bech val -a); V3=$($G keys show val3 --bech val -a)
for n in 2 3; do
  TMP=$(mktemp -d); gaiad init v$n --chain-id $CHAIN --home "$TMP" >/dev/null 2>&1
  PK=$(gaiad tendermint show-validator --home "$TMP"); rm -rf "$TMP"
  jq -n --argjson pk "$PK" --arg m "val$n" '{pubkey:$pk, amount:"100000000000uatom", moniker:$m, identity:"", website:"", security:"", details:"",
    "commission-rate":"0.1","commission-max-rate":"0.2","commission-max-change-rate":"0.01","min-self-delegation":"1"}' > $ROOT/v$n.json
  send $G tx staking create-validator $ROOT/v$n.json --from val$n $TX >/dev/null || { say "create-validator $n failed"; exit 1; }
done
T0=$(date +%s)

CODE=$(send $G tx wasm store "$NEW" --from deployer $TX | jq -r '.events[] | select(.type=="store_code") | .attributes[] | select(.key=="code_id") | .value')
INIT=$(jq -nc --arg a "$(addr deployer)" --arg v1 "$V1" --arg v2 "$V2" --arg v3 "$V3" '{admin:$a, treasury:$a, fee_bps:1000, epoch_secs:60,
  unbonding_secs:300, min_deposit:"1000000", max_tvl:"340282366920938463463374607431768211455", denom_creation_fee:"10000000",
  validators:[{validator:$v1,weight_bps:6000},{validator:$v2,weight_bps:2000},{validator:$v3,weight_bps:2000}]}')
send $G tx wasm instantiate "$CODE" "$INIT" --label s3 --admin "$(addr deployer)" --amount 20000000uatom --from deployer $TX >/dev/null || { say "instantiate failed"; exit 1; }
CONTRACT=$($Q q wasm list-contract-by-code "$CODE" -o json | jq -r '.contracts[-1]')
DENOM="factory/$CONTRACT/liatom"
exec_as deployer '{"set_mode":{"mode":"pack"}}' >/dev/null || { say "set_mode failed"; exit 1; }
exec_as alice '{"deposit":{}}' --amount 60000000uatom >/dev/null
say "pack mode, deposit done: $(delegs)"
lsm_into "$V2" 6000000; say "LSM 6 ATOM into v2 rc=$?"
lsm_into "$V3" 4000000; say "LSM 4 ATOM into v3 rc=$?"
say "delegations with inflow: $(delegs)   ($(( $(date +%s) - T0 )) s after validators were created)"
# bob keeps a plain delegation at v2 so that we can test the chain's own tokenization there
send $G tx staking delegate "$V2" 3000000uatom --from bob $TX >/dev/null

say "== waiting for val2 and val3 to be jailed"
for i in $(seq 1 90); do
  [ "$(jailed $V2)" = true ] && [ "$(jailed $V3)" = true ] && break
  sleep 10
done
say "jailed: v2=$(jailed $V2) v3=$(jailed $V3); status v2: $($Q q staking validators -o json | jq -r ".validators[] | select(.operator_address==\"$V2\") | .status")"
say "delegations: $(delegs)"
say "pool: $(sq '{"pool":{}}')"

say "== the chain itself: tokenize at a jailed validator"
try "bob tokenize-share 1 ATOM at jailed v2" send $G tx liquid tokenize-share "$V2" 1000000uatom "$(addr bob)" --from bob $TX
say "== a new LSM deposit into the jailed validator"
try "LSM deposit 2 ATOM into jailed v2" lsm_into "$V2" 2000000

say "== exits in pack mode with the inflow sitting at jailed validators"
try "RedeemToShares 3 liATOM (inflow of v2 and v3 first)" exec_as alice '{"redeem_to_shares":{}}' --amount "3000000$DENOM"
say "delegations: $(delegs)"
try "RedeemToShares 12 liATOM (bigger than the inflow)" exec_as alice '{"redeem_to_shares":{}}' --amount "12000000$DENOM"
say "delegations: $(delegs)"
say "== the queue path"
try "Redeem 5 liATOM into the queue" exec_as alice '{"redeem":{}}' --amount "5000000$DENOM"
sleep 62
try "submit_unbonding" exec_as keeper '{"submit_unbonding":{}}'
say "delegations: $(delegs)"
say "== other entry points"
try "Deposit 3 ATOM" exec_as alice '{"deposit":{}}' --amount 3000000uatom
try "Harvest" exec_as keeper '{"harvest":{}}'
say "== the admin's way out: drop v2 and v3 from the list"
try "update_validators to the leader only" exec_as deployer "$(jq -nc --arg a "$V1" '{update_validators:{validators:[{validator:$a,weight_bps:10000}]}}')"
try "RedeemToShares 4 liATOM after the removal" exec_as alice '{"redeem_to_shares":{}}' --amount "4000000$DENOM"
say "delegations: $(delegs)"
say "pool: $(sq '{"pool":{}}')"
say "DONE"
