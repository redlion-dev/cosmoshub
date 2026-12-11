#!/usr/bin/env bash
# redlion-lend with a coin as collateral on the local testchain: such markets are priced by the oracle alone. An 8-decimal test coin against a test USDC and against ATOM, and ATOM against the test USDC.
# Usage: smoke-collateral.sh AMM.wasm LEND.wasm
set -euo pipefail
export PATH=$PATH:$HOME/src/gaia/build
AW=${1:?redlion_amm.wasm}; LW=${2:?redlion_lend.wasm}
SIGN=$(cd "$(dirname "$0")" && pwd)/sign-price.sh
H=${NODE_HOME:-$HOME/liatom-dev/node}; RPC=${RPC:-tcp://127.0.0.1:26657}; CHAIN=liatom-local
Q="gaiad --home $H"; G="gaiad --home $H --keyring-backend test"
TX="--node $RPC --chain-id $CHAIN --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
WORK=$(mktemp -d); trap 'rm -rf "$WORK"' EXIT
send() {
  local out b res=""
  out=$("$@" 2>&1) || { echo "REFUSED: $(echo "$out" | grep -o 'failed to execute message.*\|failed to .*' | head -1 | cut -c1-260)"; return 1; }
  b=$(echo "$out" | grep "^{"); [ "$(echo "$b" | jq -r .code)" = 0 ] || { echo "REFUSED: $(echo "$b" | jq -r .raw_log)"; return 1; }
  for _ in $(seq 1 20); do sleep 1; res=$($Q q tx "$(echo "$b" | jq -r .txhash)" --node $RPC -o json 2>/dev/null) && break || true; done
  [ "$(echo "$res" | jq -r .code)" = 0 ] || { echo "FAILED: $(echo "$res" | jq -r .raw_log)"; return 1; }
  echo "$res"
}
addr() { $G keys show "$1" -a; }
sq() { $Q q wasm contract-state smart "$1" "$2" --node $RPC -o json | jq -c .data; }
bal() { $Q q bank balances "$1" --node $RPC -o json | jq -r --arg d "$2" '[.balances[]|select(.denom==$d)|.amount][0] // "0"'; }
ex() { local c=$1 who=$2 msg=$3; shift 3; send $G tx wasm execute "$c" "$msg" --from "$who" "$@" $TX; }
ok() { local label=$1; shift; local r; if r=$(ex "$@"); then echo "ok    $label"; else echo "BAD   $label: $r"; exit 1; fi; }
no() { local label=$1 want=$2; shift 2; local r; if r=$(ex "$@"); then echo "BAD   $label went through"; exit 1; else
  echo "$r" | grep -q "$want" && echo "ok    $label refused: $want" || { echo "BAD   $label: $r"; exit 1; }; fi; }
is() { if [ "$2" = "$3" ]; then echo "ok    $1 = $3"; else echo "BAD   $1: got $2, expected $3"; exit 1; fi; }
store() { send $G tx wasm store "$1" --from deployer $TX | jq -r '.events[]|select(.type=="store_code")|.attributes[]|select(.key=="code_id")|.value'; }
last() { $Q q wasm list-contract-by-code "$1" --node $RPC -o json | jq -r '.contracts[-1]'; }
inst() { send $G tx wasm instantiate "$1" "$2" --label "$3" "${@:4}" --from deployer $TX >/dev/null || return 1; last "$1"; }

D=$(addr deployer); BOB=$(addr bob); K=$(addr keeper)
for d in tbtc tusd; do send $G tx tokenfactory create-denom $d --from deployer $TX >/dev/null; done
BTC="factory/$D/tbtc"; USD="factory/$D/tusd"
send $G tx tokenfactory mint "100000000000$BTC" --from deployer $TX >/dev/null
send $G tx tokenfactory mint "1000000000000$USD" --from deployer $TX >/dev/null
send $G tx bank send deployer $BOB "10000000$BTC" $TX >/dev/null
send $G tx bank send deployer $K "100000000000$USD" $TX >/dev/null

CL=$(store "$LW")
AMM=$(inst "$(store "$AW")" "{\"admin\":\"$D\",\"treasury\":\"$D\",\"creation_fee\":{\"denom\":\"uatom\",\"amount\":\"0\"},\"fee_tiers\":[30],\"protocol_share_bps\":1000}" amm --admin $D)
ex $AMM deployer "{\"create_pool\":{\"denom0\":\"$BTC\",\"denom1\":\"$USD\",\"fee_bps\":30}}" >/dev/null
# 1 tbtc = 100 000 tusd, so one base unit of tbtc (8 decimals) = 1000 base units of tusd (6 decimals)
ex $AMM deployer '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "1000000000$BTC,1000000000000$USD" >/dev/null 2>&1 || \
ex $AMM deployer '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "100000000$BTC,100000000000$USD" >/dev/null

for i in 1 2 3; do openssl ecparam -name secp256k1 -genkey -noout -out "$WORK/k$i.pem"; done
PUBS=$(for i in 1 2 3; do "$SIGN" pubkey "$WORK/k$i.pem"; done | jq -R . | jq -sc .)
ORACLE=$(jq -nc --argjson s "$PUBS" '{signers:$s,threshold:2,max_age_secs:60,liq_max_age_secs:30,max_spread_bps:100,jump_bps:1500,jump_window_secs:600}')
market() { # collateral-denom debt route oracle
  jq -nc --arg a "$D" --arg k "$K" --arg c "$1" --arg d "$2" --argjson route "$3" --arg amm "$AMM" --argjson oracle "$4" \
    '{admin:$a,treasury:$a,keeper:$k,collateral:{coin:{denom:$c}},debt_denom:$d,
      risk:{max_ltv_bps:5000,liq_threshold_bps:6500,open_threshold_bps:7500,bonus_bps:800,min_bonus_bps:200,min_debt:"10000000",
            supply_cap:"100000000000",borrow_cap:"100000000000",reserve_factor_bps:1000},
      rates:{base_bps:200,optimal_util_bps:8000,optimal_bps:1000,max_bps:8000},max_up_bps:20,max_down_bps:600,
      swap:(if $route == null then null else {amm:$amm,route:$route} end),oracle:$oracle}'; }

echo "--- tbtc collateral, tusd debt"
if inst "$CL" "$(market factory/nothing/here "$USD" null "$ORACLE")" none --admin $D >/dev/null 2>&1; then echo "BAD   unknown collateral accepted"; exit 1; else echo "ok    unknown collateral refused"; fi
for pair in "$USD" uatom; do
  if inst "$CL" "$(market "$BTC" "$pair" null null)" noor --admin $D >/dev/null 2>&1; then echo "BAD   a market without an oracle was created"; exit 1; else echo "ok    no market without an oracle (debt ${pair##*/})"; fi
done
if inst "$CL" "$(market "$BTC" "$BTC" null "$ORACLE")" same --admin $D >/dev/null 2>&1; then echo "BAD   debt = collateral"; exit 1; else echo "ok    debt cannot be the collateral"; fi
LB=$(inst "$CL" "$(market "$BTC" "$USD" '[1]' "$ORACLE")" lend-tusd-tbtc --admin $D)
LA=$(inst "$CL" "$(market "$BTC" uatom null "$ORACLE")" lend-atom-tbtc --admin $D)
# price LIST: MARKET PRICE(debt base units per collateral base unit)
prices() { local t p="${2}000000000000000000"; t=$(date +%s); echo "[$("$SIGN" sign "$WORK/k1.pem" 0 $CHAIN "$1" "$p" "$t"),$("$SIGN" sign "$WORK/k2.pem" 1 $CHAIN "$1" "$p" "$t")]"; }
borrow() { echo "{\"borrow\":{\"amount\":\"$1\",\"prices\":$2}}"; }

ok "supply 10000 tusd" $LB deployer '{"supply":{"min_shares":"0"}}' --amount "10000000000$USD"
ok "bob locks 0.01 tbtc (1000 tusd)" $LB bob '{"add_collateral":{}}' --amount "1000000$BTC"
no "borrow 501" "loan-to-value" $LB bob "$(borrow 501000000 "$(prices $LB 1000)")"
ok "borrow 499" $LB bob "$(borrow 499000000 "$(prices $LB 1000)")"
P=$(sq $LB "{\"position\":{\"address\":\"$BOB\",\"price\":\"1000000000000000000000\"}}")
is "collateral value in tusd units" "$(echo $P | jq -r .value)" 1000000000
no "liquidate while healthy" "not liquidatable" $LB keeper "{\"liquidate\":{\"borrower\":\"$BOB\",\"min_collateral\":\"0\",\"prices\":$(prices $LB 1000)}}" --amount "100000000$USD"
B0=$(bal $K "$BTC")
ok "keeper liquidates 100 tusd after a 25% fall" $LB keeper "{\"liquidate\":{\"borrower\":\"$BOB\",\"min_collateral\":\"0\",\"prices\":$(prices $LB 750)}}" --amount "100000000$USD"
is "keeper received collateral worth 108 tusd" "$(( $(bal $K "$BTC") - B0 ))" 144000
U0=$(bal $K "$USD")
ok "keeper liquidates through the tbtc pool" $LB keeper "{\"liquidate_via_swap\":{\"borrower\":\"$BOB\",\"max_repay\":\"50000000\",\"min_profit\":\"0\",\"prices\":$(prices $LB 700)}}"
echo "      keeper profit $(( $(bal $K "$USD") - U0 )) tusd units"
ok "bob repays" $LB bob '{"repay":{}}' --amount "400000000$USD"
C=$(sq $LB "{\"position\":{\"address\":\"$BOB\"}}" | jq -r .collateral)
ok "bob takes the collateral back" $LB bob "{\"remove_collateral\":{\"amount\":\"$C\"}}"
M=$(sq $LB '{"market":{}}'); is "balance equals the books" "$(bal $LB $USD)" "$(echo $M | jq -r .cash)"

echo "--- tbtc collateral, ATOM debt"
ok "supply 100 ATOM" $LA deployer '{"supply":{"min_shares":"0"}}' --amount 100000000uatom
ok "bob locks 0.001 tbtc (100 ATOM)" $LA bob '{"add_collateral":{}}' --amount "100000$BTC"
ok "borrow 40 ATOM" $LA bob "$(borrow 40000000 "$(prices $LA 1000)")"
ok "repay" $LA bob '{"repay":{}}' --amount 41000000uatom

echo "--- ATOM collateral, tusd debt"
LU=$(inst "$CL" "$(market uatom "$USD" null "$ORACLE")" lend-tusd-atom --admin $D)
ok "supply" $LU deployer '{"supply":{"min_shares":"0"}}' --amount "1000000000$USD"
ok "bob locks 100 ATOM" $LU bob '{"add_collateral":{}}' --amount 100000000uatom
ok "borrow 90 tusd at 2 tusd per ATOM" $LU bob "$(borrow 90000000 "$(prices $LU 2)")"
no "take collateral beyond the limit" "loan-to-value" $LU bob "{\"remove_collateral\":{\"amount\":\"20000000\",\"prices\":$(prices $LU 2)}}"
ok "poke" $LU keeper "{\"poke\":{\"prices\":$(prices $LU 2)}}"
ok "repay" $LU bob '{"repay":{}}' --amount "91000000$USD"
ok "take ATOM back" $LU bob '{"remove_collateral":{"amount":"100000000"}}'
is "market holds no collateral" "$(bal $LU uatom)" 0
echo "all passed"
