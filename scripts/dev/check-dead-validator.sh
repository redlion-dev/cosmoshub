#!/usr/bin/env bash
# S1 check: a validator slashed to zero tokens (InvalidExRate). Throwaway local chain in ~/s1, never touches ~/liatom-dev.
set -uo pipefail
export PATH=$PATH:$HOME/src/gaia/build:$HOME/.cargo/bin
WASM=${1:?wasm}
ROOT=$HOME/s1
H=$ROOT/node
CHAIN=liatom-s1
Q="gaiad --home $H"
G="gaiad --home $H --keyring-backend test"
TX="--chain-id $CHAIN --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
say() { echo "[$(date +%H:%M:%S)] $*"; }

pkill -f "gaiad start --home $H" 2>/dev/null; sleep 1
rm -rf "$H"; mkdir -p "$H"
gaiad init s1 --chain-id $CHAIN --home "$H" >/dev/null 2>&1
sed -i 's/"stake"/"uatom"/g' "$H/config/genesis.json"
for k in validator deployer alice bob keeper; do $G keys add $k >/dev/null 2>&1; done
addr() { $G keys show "$1" -a; }
gaiad genesis add-genesis-account "$(addr validator)" 1000000000000uatom --home "$H"
for k in deployer alice bob keeper; do gaiad genesis add-genesis-account "$(addr $k)" 100000000000uatom --home "$H"; done
gaiad genesis gentx validator 500000000000uatom --chain-id $CHAIN --keyring-backend test --home "$H" >/dev/null 2>&1
gaiad genesis collect-gentxs --home "$H" >/dev/null 2>&1
GJ=$H/config/genesis.json
# window 100 blocks, 50% to stay signed: slashing only judges after the first full window, so val2 is jailed about 100
# blocks (3-4 minutes) after it is created; the
# downtime slash is 100% (tokens go to zero while the shares stay: the InvalidExRate state)
jq '.app_state.staking.params.unbonding_time = "300s"
  | .app_state.staking.params.max_entries = 7
  | .app_state.staking.params.min_commission_rate = "0.000000000000000000"
  | .app_state.gov.params.voting_period = "60s"
  | .app_state.gov.params.expedited_voting_period = "30s"
  | .app_state.liquid.params.global_liquid_staking_cap = "0.25"
  | .app_state.slashing.params.signed_blocks_window = "100"
  | .app_state.slashing.params.min_signed_per_window = "0.500000000000000000"
  | .app_state.slashing.params.slash_fraction_downtime = "1.000000000000000000"
  | .app_state.slashing.params.downtime_jail_duration = "3600s"' "$GJ" > $ROOT/g.tmp && mv $ROOT/g.tmp "$GJ"
sed -i 's/^minimum-gas-prices = .*/minimum-gas-prices = "0uatom"/' "$H/config/app.toml"
sed -i '/^\[api\]/,/^\[/ s/^enable = false/enable = true/' "$H/config/app.toml"
sed -i 's/^timeout_commit = .*/timeout_commit = "2s"/' "$H/config/config.toml"
gaiad genesis validate --home "$H" || exit 1
nohup gaiad start --home "$H" > $ROOT/node.log 2>&1 &
sleep 20
say "height $(curl -s localhost:26657/status | jq -r .result.sync_info.latest_block_height)"

send() {
  local out bcast hash res code
  out=$("$@" 2>&1) || { echo "send failed: $out" >&2; return 1; }
  bcast=$(echo "$out" | grep "^{")
  if [ "$(echo "$bcast" | jq -r '.code')" != "0" ]; then echo "REJECTED_AT_BROADCAST: $(echo "$bcast" | jq -r '.raw_log')" >&2; return 1; fi
  hash=$(echo "$bcast" | jq -r .txhash)
  for _ in $(seq 1 20); do sleep 1; res=$($Q q tx "$hash" -o json 2>/dev/null) && break || true; done
  code=$(echo "$res" | jq -r '.code')
  if [ "$code" != "0" ]; then echo "TX_FAILED code=$code: $(echo "$res" | jq -r '.raw_log' | cut -c1-300)" >&2; return 1; fi
  echo "$res"
}
sq() { $Q q wasm contract-state smart "$CONTRACT" "$1" -o json | jq -c .data; }
exec_as() { local who=$1 msg=$2; shift 2; send $G tx wasm execute "$CONTRACT" "$msg" --from "$who" "$@" $TX; }
# tries a call and prints OK or the failure line
try() { local label=$1; shift; if out=$("$@" 2>&1 >/dev/null); then say "$label: OK"; else say "$label: FAILED: $(echo "$out" | head -c 400)"; fi; }

say "== second validator (never signs)"
$G keys add val2 >/dev/null 2>&1; VAL2=$($G keys show val2 -a)
VALOPER2=$($G keys show val2 --bech val -a)
VALOPER1=$($G keys show validator --bech val -a)
send $G tx bank send validator "$VAL2" 105000000000uatom --from validator $TX >/dev/null
TMP=$(mktemp -d); gaiad init v2 --chain-id $CHAIN --home "$TMP" >/dev/null 2>&1
PK=$(gaiad tendermint show-validator --home "$TMP"); rm -rf "$TMP"
JSON=$ROOT/v2.json
jq -n --argjson pk "$PK" '{pubkey:$pk, amount:"100000000000uatom", moniker:"val2", identity:"", website:"", security:"", details:"",
  "commission-rate":"0.1","commission-max-rate":"0.2","commission-max-change-rate":"0.01","min-self-delegation":"1"}' > $JSON
send $G tx staking create-validator $JSON --from val2 $TX >/dev/null || { say "create-validator failed"; exit 1; }
T0=$(date +%s)
say "val2 created: $VALOPER2"

say "== contract"
CODE=$(send $G tx wasm store "$WASM" --from deployer $TX | jq -r '.events[] | select(.type=="store_code") | .attributes[] | select(.key=="code_id") | .value')
INIT=$(jq -nc --arg a "$(addr deployer)" --arg v1 "$VALOPER1" --arg v2 "$VALOPER2" '{
  admin:$a, treasury:$a, fee_bps:1000, epoch_secs:60, unbonding_secs:300, min_deposit:"1000000", max_tvl:"340282366920938463463374607431768211455",
  denom_creation_fee:"10000000", validators:[{validator:$v1, weight_bps:5000},{validator:$v2, weight_bps:5000}]}')
send $G tx wasm instantiate "$CODE" "$INIT" --label s1 --admin "$(addr deployer)" --amount 20000000uatom --from deployer $TX >/dev/null || { say "instantiate failed"; exit 1; }
CONTRACT=$($Q q wasm list-contract-by-code "$CODE" -o json | jq -r '.contracts[-1]')
DENOM="factory/$CONTRACT/liatom"
say "contract $CONTRACT code $CODE"
for i in 1 2 3; do exec_as alice '{"deposit":{}}' --amount 20000000uatom >/dev/null; done
say "delegations: $($Q q staking delegations "$CONTRACT" -o json | jq -c '[.delegation_responses[] | {v:.delegation.validator_address[-6:], tokens:.balance.amount, shares:.delegation.shares}]')"
say "pool: $(sq '{"pool":{}}')"
say "val2 now: $($Q q staking validators -o json | jq -c '.validators[] | select(.description.moniker=="val2") | {status,jailed,tokens,delegator_shares}')"

say "== waiting for val2 to be jailed and slashed (up to 20 minutes)"
for i in $(seq 1 90); do
  J=$($Q q staking validators -o json | jq -r '.validators[] | select(.description.moniker=="val2") | .jailed // false')
  [ "$J" = "true" ] && break
  sleep 10
done
say "val2 after: $($Q q staking validators -o json | jq -c '.validators[] | select(.description.moniker=="val2") | {status,jailed,tokens,delegator_shares}')"
say "contract delegations: $($Q q staking delegations "$CONTRACT" -o json | jq -c '[.delegation_responses[] | {v:.delegation.validator_address[-6:], tokens:.balance.amount, shares:.delegation.shares}]')"
say "pool: $(sq '{"pool":{}}')"

say "== T1: plain delegation to the dead validator"
try "alice delegate to val2" send $G tx staking delegate "$VALOPER2" 1000000uatom --from alice $TX
say "== T2 (balanced): Deposit (picks the validator furthest below its weight)"
try "deposit 5 ATOM" exec_as alice '{"deposit":{}}' --amount 5000000uatom
say "== T3 (balanced): Harvest"
try "harvest" exec_as keeper '{"harvest":{}}'
say "== T4 (balanced): RedeemToShares"
try "redeem_to_shares 3 liATOM" exec_as alice '{"redeem_to_shares":{}}' --amount "3000000$DENOM"
say "== T5 (balanced): Redeem then SubmitUnbonding"
try "redeem 3 liATOM" exec_as alice '{"redeem":{}}' --amount "3000000$DENOM"
try "submit_unbonding" exec_as keeper '{"submit_unbonding":{}}'
say "batch 1: $(sq '{"batch":{"batch_id":1}}')"

say "== T6 (pack): SetMode and the same calls"
try "set_mode pack" exec_as deployer '{"set_mode":{"mode":"pack"}}'
try "deposit 5 ATOM (pack)" exec_as alice '{"deposit":{}}' --amount 5000000uatom
try "harvest (pack)" exec_as keeper '{"harvest":{}}'
try "redeem_to_shares 3 liATOM (pack)" exec_as alice '{"redeem_to_shares":{}}' --amount "3000000$DENOM"
sleep 62
try "redeem 3 liATOM (pack)" exec_as alice '{"redeem":{}}' --amount "3000000$DENOM"
try "submit_unbonding (pack)" exec_as keeper '{"submit_unbonding":{}}'
say "final delegations: $($Q q staking delegations "$CONTRACT" -o json | jq -c '[.delegation_responses[] | {v:.delegation.validator_address[-6:], tokens:.balance.amount}]')"
say "pool: $(sq '{"pool":{}}')"
say "DONE"
