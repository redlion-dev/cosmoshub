#!/usr/bin/env bash
# End to end: two real redlion-oracle instances, fed by the real exchanges, sign prices that redlion-lend accepts
# on the local testchain (see init-testchain.sh). Needs internet access; ports 9117 and 9118.
# Usage: oracle-e2e.sh HUB.wasm LEND.wasm /path/to/redlion_oracle.py
set -euo pipefail
export PATH=$PATH:$HOME/src/gaia/build
HUB_WASM=${1:?path to liatom_hub.wasm}; LEND_WASM=${2:?path to redlion_lend.wasm}; ORACLE=${3:?path to redlion_oracle.py}
H=${NODE_HOME:-$HOME/liatom-dev/node}; RPC=${RPC:-tcp://127.0.0.1:26657}
Q="gaiad --home $H"; G="gaiad --home $H --keyring-backend test"
TX="--node $RPC --chain-id liatom-local --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
WORK=$(mktemp -d); PIDS=()
trap 'for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null || true; done; rm -rf "$WORK"' EXIT
send() {
  local out b hash res=""
  out=$("$@" 2>&1) || { echo "REFUSED: $(echo "$out" | grep -o 'failed to execute message.*' | head -1 | cut -c1-260)"; return 1; }
  b=$(echo "$out" | grep "^{"); [ "$(echo "$b" | jq -r .code)" = 0 ] || { echo "REFUSED: $(echo "$b" | jq -r .raw_log)"; return 1; }
  hash=$(echo "$b" | jq -r .txhash)
  for _ in $(seq 1 20); do sleep 1; res=$($Q q tx "$hash" --node $RPC -o json 2>/dev/null) && break || true; done
  [ "$(echo "$res" | jq -r .code)" = 0 ] || { echo "FAILED: $(echo "$res" | jq -r .raw_log)"; return 1; }
  echo "$res"
}
addr() { $G keys show "$1" -a; }
sq() { $Q q wasm contract-state smart "$1" "$2" --node $RPC -o json | jq -c .data; }
ex() { local c=$1 who=$2 msg=$3; shift 3; send $G tx wasm execute "$c" "$msg" --from "$who" "$@" $TX; }
ok() { local label=$1; shift; local r; if r=$(ex "$@"); then echo "ok    $label (gas $(echo "$r" | jq -r .gas_used))"; else echo "BAD   $label: $r"; exit 1; fi; }
no() { local label=$1 want=$2; shift 2; local r; if r=$(ex "$@"); then echo "BAD   $label went through"; exit 1; else
  echo "$r" | grep -q "$want" && echo "ok    $label refused: $want" || { echo "BAD   $label: $r"; exit 1; }; fi; }
store() { send $G tx wasm store "$1" --from deployer $TX | jq -r '.events[]|select(.type=="store_code")|.attributes[]|select(.key=="code_id")|.value'; }
inst() { send $G tx wasm instantiate "$1" "$2" --label "$3" --admin "$(addr deployer)" "${@:4}" --from deployer $TX >/dev/null
  $Q q wasm list-contract-by-code "$1" --node $RPC -o json | jq -r '.contracts[-1]'; }

D=$(addr deployer)
VAL=$($G keys show validator --bech val -a)
send $G tx tokenfactory create-denom e2eusd --from deployer $TX >/dev/null
USDC="factory/$D/e2eusd"
send $G tx tokenfactory mint "100000000000$USDC" --from deployer $TX >/dev/null

PUBS=()
for i in 0 1 2; do PUBS+=("$(python3 -B "$ORACLE" keygen "$WORK/k$i.pem")"); done
HUB=$(inst "$(store "$HUB_WASM")" "$(jq -nc --arg a "$D" --arg v "$VAL" '{admin:$a,treasury:$a,fee_bps:1000,epoch_secs:60,unbonding_secs:300,min_deposit:"1000000",max_tvl:"1000000000000",denom_creation_fee:"10000000",validators:[{validator:$v,weight_bps:10000}]}')" liatom --amount 20000000uatom)
LI="factory/$HUB/liatom"
ex $HUB bob '{"deposit":{}}' --amount 500000000uatom >/dev/null
INIT=$(jq -nc --arg a "$D" --arg k "$(addr keeper)" --arg h "$HUB" --arg d "$USDC" --arg k0 "${PUBS[0]}" --arg k1 "${PUBS[1]}" --arg k2 "${PUBS[2]}" \
  '{admin:$a,treasury:$a,keeper:$k,collateral:{liatom:{hub:$h}},debt_denom:$d,
    risk:{max_ltv_bps:5000,liq_threshold_bps:6500,open_threshold_bps:7500,bonus_bps:800,min_bonus_bps:200,min_debt:"10000000",
          supply_cap:"100000000000",borrow_cap:"100000000000",reserve_factor_bps:1000},
    rates:{base_bps:200,optimal_util_bps:8000,optimal_bps:1000,max_bps:8000},
    max_up_bps:20,max_down_bps:600,swap:null,
    oracle:{signers:[$k0,$k1,$k2],threshold:2,max_age_secs:60,liq_max_age_secs:30,max_spread_bps:100,jump_bps:1500,jump_window_secs:600}}')
LU=$(inst "$(store "$LEND_WASM")" "$INIT" redlion-lend-usdc)
echo "market=$LU"

# two of the three signers run
for i in 0 1; do
  jq -nc --argjson s $i --arg k "$WORK/k$i.pem" --arg m "$LU" --arg l "127.0.0.1:911$((7 + i))" \
    '{chain_id:"liatom-local",signer:$s,key:$k,listen:$l,markets:[{address:$m,debt_decimals:6}]}' > "$WORK/c$i.json"
  python3 -B "$ORACLE" run "$WORK/c$i.json" > "$WORK/o$i.log" 2>&1 &
  PIDS+=($!)
done
for port in 9117 9118; do
  for _ in $(seq 1 30); do curl -sf "http://127.0.0.1:$port/status" > "$WORK/st" && break; sleep 1; done
  echo "oracle $port: $(cat "$WORK/st")"
done
signed() { curl -sf "http://127.0.0.1:$1/v1/price?market=$LU" | jq -c --arg m "$LU" '.markets[$m]'; }
prices() { echo "[$(signed 9117),$(signed 9118)]"; }
borrow() { echo "{\"borrow\":{\"amount\":\"$1\",\"prices\":$2}}"; }

ok "supply"            $LU deployer '{"supply":{"min_shares":"0"}}' --amount "1000000000$USDC"
ok "lock 200 liATOM"   $LU bob '{"add_collateral":{}}' --amount "200000000$LI"
no "one signature" "number of signatures" $LU bob "$(borrow 50000000 "[$(signed 9117)]")"
ok "borrow with two live signatures" $LU bob "$(borrow 50000000 "$(prices)")"
sleep 6
ok "withdraw collateral with newer ones" $LU bob "{\"remove_collateral\":{\"amount\":\"1000000\",\"prices\":$(prices)}}"
echo "position: $(sq $LU "{\"position\":{\"address\":\"$(addr bob)\"}}")"
