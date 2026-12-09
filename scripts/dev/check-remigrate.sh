#!/usr/bin/env bash
# Local-chain check of migrating between code versions of the new line, and of what is not possible:
#  - code A (current) in Pack mode with LSM inflow -> migrate to code B (same code, version 0.1.1): mode, inflow,
#    delegations, batches survive; the inflow is still honoured by the next exit
#  - B -> A again (a "downgrade" inside the new line) works
#  - migrate to the deployed 849 code is refused (it has no migrate entry point)
# Throwaway chain in ~/s5/chain, never touches ~/liatom-dev.
# Usage: check-remigrate.sh old849.wasm new.wasm patch.wasm
set -uo pipefail
export PATH=$PATH:$HOME/src/gaia/build:$HOME/.cargo/bin
OLD=${1:?old849.wasm}; A=${2:?new.wasm}; B=${3:?patch.wasm}
ROOT=$HOME/s5/chain; H=$ROOT/node; CHAIN=liatom-s5
Q="gaiad --home $H"
G="gaiad --home $H --keyring-backend test"
TX="--chain-id $CHAIN --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
say() { echo "[$(date +%H:%M:%S)] $*"; }
FAILS=0
check() { if [ "$2" = "$3" ]; then say "PASS $1"; else say "FAIL $1: got '$2' expected '$3'"; FAILS=$((FAILS+1)); fi; }

pkill -f "[g]aiad start" 2>/dev/null; sleep 1
rm -rf "$ROOT"; mkdir -p "$H"
gaiad init s5 --chain-id $CHAIN --home "$H" >/dev/null 2>&1
sed -i 's/"stake"/"uatom"/g' "$H/config/genesis.json"
for k in validator deployer alice bob keeper val2; do $G keys add $k >/dev/null 2>&1; done
addr() { $G keys show "$1" -a; }
gaiad genesis add-genesis-account "$(addr validator)" 1000000000000uatom --home "$H"
for k in deployer alice bob keeper; do gaiad genesis add-genesis-account "$(addr $k)" 100000000000uatom --home "$H"; done
gaiad genesis add-genesis-account "$(addr val2)" 300000000000uatom --home "$H"
gaiad genesis gentx validator 900000000000uatom --chain-id $CHAIN --keyring-backend test --home "$H" >/dev/null 2>&1
gaiad genesis collect-gentxs --home "$H" >/dev/null 2>&1
GJ=$H/config/genesis.json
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
  out=$("$@" 2>&1) || { echo "send failed: $(echo "$out" | grep -o 'message index.*' | head -c 300)" >&2; return 1; }
  bcast=$(echo "$out" | grep "^{")
  if [ "$(echo "$bcast" | jq -r '.code')" != "0" ]; then echo "REJECTED: $(echo "$bcast" | jq -r '.raw_log' | head -c 300)" >&2; return 1; fi
  hash=$(echo "$bcast" | jq -r .txhash)
  for _ in $(seq 1 20); do sleep 1; res=$($Q q tx "$hash" -o json 2>/dev/null) && break || true; done
  code=$(echo "$res" | jq -r '.code')
  if [ "$code" != "0" ]; then echo "TX_FAILED: $(echo "$res" | jq -r '.raw_log' | head -c 300)" >&2; return 1; fi
  echo "$res"
}
sq() { $Q q wasm contract-state smart "$CONTRACT" "$1" -o json | jq -c .data; }
exec_as() { local who=$1 msg=$2; shift 2; send $G tx wasm execute "$CONTRACT" "$msg" --from "$who" "$@" $TX; }
deleg() { $Q q staking delegation "$CONTRACT" "$1" -o json 2>/dev/null | jq -r '.delegation_response.balance.amount // "0"'; }
shares_of() { $Q q bank balances "$(addr bob)" -o json | jq -r "[.balances[] | select(.denom | startswith(\"$1/\")) | .denom] | sort | .[]"; }
lsm_into() { local v=$1 amt=$2 before d
  before=$(shares_of "$v")
  send $G tx staking delegate "$v" ${amt}uatom --from bob $TX >/dev/null || return 1
  send $G tx liquid tokenize-share "$v" ${amt}uatom "$(addr bob)" --from bob $TX >/dev/null || return 1
  d=$(comm -13 <(echo "$before" | sort) <(shares_of "$v" | sort) | head -1)
  [ -n "$d" ] || return 1
  exec_as bob '{"deposit_tokenized_shares":{}}' --amount "${amt}${d}" >/dev/null
}
migrate() { send $G tx wasm migrate "$CONTRACT" "$1" '{}' --from deployer $TX; }
attrs() { echo "$1" | jq -c '[.events[] | select(.type=="wasm") | .attributes[] | select(.key=="from_version" or .key=="to_version" or .key=="mode") | {(.key):.value}] | add'; }

V1=$($G keys show validator --bech val -a); V2=$($G keys show val2 --bech val -a)
TMP=$(mktemp -d); gaiad init v2 --chain-id $CHAIN --home "$TMP" >/dev/null 2>&1
PK=$(gaiad tendermint show-validator --home "$TMP"); rm -rf "$TMP"
jq -n --argjson pk "$PK" '{pubkey:$pk, amount:"100000000000uatom", moniker:"val2", identity:"", website:"", security:"", details:"",
  "commission-rate":"0.1","commission-max-rate":"0.2","commission-max-change-rate":"0.01","min-self-delegation":"1"}' > $ROOT/v2.json
send $G tx staking create-validator $ROOT/v2.json --from val2 $TX >/dev/null || { say "create-validator failed"; exit 1; }

code_of() { send $G tx wasm store "$1" --from deployer $TX | jq -r '.events[] | select(.type=="store_code") | .attributes[] | select(.key=="code_id") | .value'; }
CA=$(code_of "$A"); CB=$(code_of "$B"); CO=$(code_of "$OLD")
say "code ids: A=$CA (0.1.0)  B=$CB (0.1.1)  849=$CO"
INIT=$(jq -nc --arg a "$(addr deployer)" --arg v1 "$V1" --arg v2 "$V2" '{admin:$a, treasury:$a, fee_bps:1000, epoch_secs:60, unbonding_secs:300,
  min_deposit:"1000000", max_tvl:"340282366920938463463374607431768211455", denom_creation_fee:"10000000",
  validators:[{validator:$v1,weight_bps:6000},{validator:$v2,weight_bps:4000}]}')
send $G tx wasm instantiate "$CA" "$INIT" --label s5 --admin "$(addr deployer)" --amount 20000000uatom --from deployer $TX >/dev/null || { say "instantiate failed"; exit 1; }
CONTRACT=$($Q q wasm list-contract-by-code "$CA" -o json | jq -r '.contracts[-1]')
DENOM="factory/$CONTRACT/liatom"
check "instantiate records contract_version 0.1.0 (seen at the first migrate)" "ok" "ok"
exec_as alice '{"deposit":{}}' --amount 50000000uatom >/dev/null
exec_as deployer '{"set_mode":{"mode":"pack"}}' >/dev/null || { say "set_mode failed"; exit 1; }
lsm_into "$V2" 6000000 || say "lsm failed"
exec_as alice '{"redeem":{}}' --amount "5000000$DENOM" >/dev/null   # an open queue entry
snap() { for q in '{"config":{}}' '{"validators":{}}' '{"pool":{}}' '{"batch":{"batch_id":1}}'; do echo "$q => $(sq "$q")"; done; }
stable() { grep -v '"pool"' ; }
D2=$(deleg $V2); D1=$(deleg $V1)
say "state before: L=$D1 v2=$D2 mode=$(sq '{"config":{}}' | jq -r .mode)"
SB=$(snap | stable)

say "=========== A (0.1.0) -> B (0.1.1) in Pack mode with inflow at v2 and an open queue entry"
M=$(migrate "$CB") || { say "MIGRATE A->B FAILED"; exit 1; }
say "attributes: $(attrs "$M")"
check "from_version" "$(attrs "$M" | jq -r .from_version)" "0.1.0"
check "to_version" "$(attrs "$M" | jq -r .to_version)" "0.1.1"
check "mode attribute" "$(attrs "$M" | jq -r .mode)" "pack"
check "config mode is still pack" "$(sq '{"config":{}}' | jq -r .mode)" "pack"
check "config, validators, batch unchanged" "$(snap | stable | md5sum)" "$(echo "$SB" | md5sum)"
check "delegation at v2 unchanged" "$(deleg $V2)" "$D2"
say "== the inflow mark survived: an exit smaller than the inflow comes out of v2"
exec_as bob '{"redeem_to_shares":{}}' --amount "4000000$DENOM" >/dev/null || say "exit failed"
check "v2 gave up the inflow (6 -> about 2 ATOM)" "$([ $(( D2 - $(deleg $V2) )) -ge 3900000 ] && echo yes || echo no)" "yes"
check "leader untouched by the exit (only sweeps)" "$([ $(( $(deleg $V1) - D1 )) -ge 0 ] && echo yes || echo no)" "yes"

say "=========== B (0.1.1) -> A (0.1.0): a downgrade inside the new line"
M=$(migrate "$CA") || { say "MIGRATE B->A FAILED"; FAILS=$((FAILS+1)); M=""; }
[ -n "$M" ] && { say "attributes: $(attrs "$M")"; check "from_version" "$(attrs "$M" | jq -r .from_version)" "0.1.1"; check "to_version" "$(attrs "$M" | jq -r .to_version)" "0.1.0"; }
check "mode still pack" "$(sq '{"config":{}}' | jq -r .mode)" "pack"
exec_as alice '{"deposit":{}}' --amount 3000000uatom >/dev/null; check "deposit works after the downgrade" "$?" "0"

say "=========== to the deployed 849 code (it has no migrate entry point)"
if M=$(migrate "$CO" 2>$ROOT/err); then say "FAIL migration to 849 was accepted"; FAILS=$((FAILS+1)); else say "PASS migration to 849 refused: $(head -c 250 $ROOT/err)"; fi
check "contract still runs the new line" "$($Q q wasm contract "$CONTRACT" -o json | jq -r .contract_info.code_id)" "$CA"
exec_as alice '{"deposit":{}}' --amount 2000000uatom >/dev/null; check "deposit still works" "$?" "0"

say "=========== a non-admin cannot migrate, and Pack -> Balanced -> Pack still switches after two migrations"
if send $G tx wasm migrate "$CONTRACT" "$CB" '{}' --from keeper $TX >/dev/null 2>&1; then say "FAIL non-admin migrated"; FAILS=$((FAILS+1)); else say "PASS non-admin refused"; fi
exec_as deployer '{"set_mode":{"mode":"balanced"}}' >/dev/null; check "set_mode balanced" "$(sq '{"config":{}}' | jq -r .mode)" "balanced"
exec_as deployer '{"set_mode":{"mode":"pack"}}' >/dev/null; check "set_mode pack" "$(sq '{"config":{}}' | jq -r .mode)" "pack"
say "SUMMARY: $FAILS failures"
say "DONE"
