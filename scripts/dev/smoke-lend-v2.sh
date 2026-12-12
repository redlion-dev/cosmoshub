#!/usr/bin/env bash
# On-chain check of redlion-lend-v2 together with liatom-hub and redlion-amm on the local testchain (see
# init-testchain.sh): several coins as collateral of one account, both liquidations, a written-off loss and the gas
# of an account with eight coins.
# Usage: smoke-lend-v2.sh HUB.wasm AMM.wasm LEND_V2.wasm
# NODE_HOME and RPC select another chain (defaults: ~/liatom-dev/node, tcp://127.0.0.1:26657).
set -euo pipefail
export PATH=$PATH:$HOME/src/gaia/build
HUB_WASM=${1:?liatom_hub.wasm}; AMM_WASM=${2:?redlion_amm.wasm}; LEND_WASM=${3:?redlion_lend_v2.wasm}
DIR=$(cd "$(dirname "$0")" && pwd)
H=${NODE_HOME:-$HOME/liatom-dev/node}; RPC=${RPC:-tcp://127.0.0.1:26657}; CHAIN=liatom-local
Q="gaiad --home $H"; G="gaiad --home $H --keyring-backend test"
TX="--node $RPC --chain-id $CHAIN --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
WORK=$(mktemp -d); trap 'rm -rf "$WORK"' EXIT
send() {
  local out b res=""
  out=$("$@" 2>&1) || { echo "REFUSED: $(echo "$out" | grep -o 'failed to execute message.*\|failed to .*' | head -1 | cut -c1-300)"; return 1; }
  b=$(echo "$out" | grep "^{"); [ "$(echo "$b" | jq -r .code)" = 0 ] || { echo "REFUSED: $(echo "$b" | jq -r .raw_log)"; return 1; }
  for _ in $(seq 1 20); do sleep 1; res=$($Q q tx "$(echo "$b" | jq -r .txhash)" --node $RPC -o json 2>/dev/null) && break || true; done
  [ "$(echo "$res" | jq -r .code)" = 0 ] || { echo "FAILED: $(echo "$res" | jq -r .raw_log)"; return 1; }
  echo "$res"
}
addr() { $G keys show "$1" -a; }
sq() { $Q q wasm contract-state smart "$1" "$2" --node $RPC -o json | jq -c .data; }
bal() { $Q q bank balances "$1" --node $RPC -o json | jq -r --arg d "$2" '[.balances[]|select(.denom==$d)|.amount][0] // "0"'; }
ex() { local c=$1 who=$2 msg=$3; shift 3; send $G tx wasm execute "$c" "$msg" --from "$who" "$@" $TX; }
ok() { local label=$1; shift; local r; if r=$(ex "$@"); then echo "ok    $label (gas $(echo "$r" | jq -r .gas_used))"; else echo "BAD   $label: $r"; exit 1; fi; }
no() { local label=$1 want=$2; shift 2; local r; if r=$(ex "$@"); then echo "BAD   $label went through"; exit 1; else
  echo "$r" | grep -q "$want" && echo "ok    $label refused: $want" || { echo "BAD   $label: $r"; exit 1; }; fi; }
is() { if [ "$2" = "$3" ]; then echo "ok    $1 = $3"; else echo "BAD   $1: got $2, expected $3"; exit 1; fi; }
store() { send $G tx wasm store "$1" --from deployer $TX | jq -r '.events[]|select(.type=="store_code")|.attributes[]|select(.key=="code_id")|.value'; }
inst() { send $G tx wasm instantiate "$1" "$2" --label "$3" --admin "$(addr deployer)" "${@:4}" --from deployer $TX >/dev/null
  $Q q wasm list-contract-by-code "$1" --node $RPC -o json | jq -r '.contracts[-1]'; }

sha256sum "$HUB_WASM" "$AMM_WASM" "$LEND_WASM" | cut -c1-16
D=$(addr deployer); K=$(addr keeper); BOB=$(addr bob); ALICE=$(addr alice)
VAL=$($G keys show validator --bech val -a)
for n in carol dave; do $G keys add $n >/dev/null 2>&1; send $G tx bank send deployer $(addr $n) 1000000000uatom $TX >/dev/null; done
CAROL=$(addr carol); DAVE=$(addr dave)

# --- test coins: a stand-in for injUSDC, one with 8 decimals, four more for a full account
for d in usdc tbtc c1 c2 c3 c4; do
  send $G tx tokenfactory create-denom $d --from deployer $TX >/dev/null
  send $G tx tokenfactory mint "1000000000000factory/$D/$d" --from deployer $TX >/dev/null
done
USDC="factory/$D/usdc"; BTC="factory/$D/tbtc"
for who in $K $ALICE $BOB $CAROL; do send $G tx bank send deployer $who "1000000000$USDC" $TX >/dev/null; done
for d in usdc tbtc c1 c2 c3; do send $G tx bank send deployer $DAVE "100000000factory/$D/$d" $TX >/dev/null; done

# --- hub, liATOM, pools
HUB=$(inst "$(store "$HUB_WASM")" "$(jq -nc --arg a "$D" --arg v "$VAL" '{admin:$a,treasury:$a,fee_bps:1000,epoch_secs:60,unbonding_secs:300,min_deposit:"1000000",max_tvl:"1000000000000",denom_creation_fee:"10000000",validators:[{validator:$v,weight_bps:10000}]}')" liatom --amount 20000000uatom)
LI="factory/$HUB/liatom"
ex $HUB deployer '{"deposit":{}}' --amount 6000000000uatom >/dev/null
for who in bob alice carol; do send $G tx bank send deployer $(addr $who) "500000000$LI" $TX >/dev/null; done
send $G tx bank send deployer $DAVE "100000000$LI" $TX >/dev/null
AMM=$(inst "$(store "$AMM_WASM")" "$(jq -nc --arg a "$D" '{admin:$a,treasury:$a,creation_fee:{denom:"uatom",amount:"25000000"},fee_tiers:[5,30,100],protocol_share_bps:1000}')" redlion-amm)
ex $AMM deployer "{\"create_pool\":{\"denom0\":\"uatom\",\"denom1\":\"$LI\",\"fee_bps\":30}}" >/dev/null
ex $AMM deployer "{\"create_pool\":{\"denom0\":\"uatom\",\"denom1\":\"$USDC\",\"fee_bps\":30}}" >/dev/null
ex $AMM deployer '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "2000000000$LI,2000000000uatom" >/dev/null
ex $AMM deployer '{"add_liquidity":{"pool_id":2,"min_shares":"0"}}' --amount "2000000000$USDC,2000000000uatom" >/dev/null

# --- the pool
for i in 1 2 3; do openssl ecparam -name secp256k1 -genkey -noout -out "$WORK/k$i.pem"; done
PUBS=$(for i in 1 2 3; do "$DIR/sign-price.sh" pubkey "$WORK/k$i.pem"; done | jq -R . | jq -sc .)
L=$(inst "$(store "$LEND_WASM")" "$(jq -nc --arg a "$D" --arg k "$K" --arg amm "$AMM" --arg h "$HUB" --argjson s "$PUBS" \
  '{admin:$a,treasury:$a,keeper:$k,amm:$amm,hub:$h,max_up_bps:20,max_down_bps:600,
    oracle:{signers:$s,threshold:2,max_age_secs:60,liq_max_age_secs:30,max_spread_bps:100,jump_bps:1500,jump_window_secs:600}}')" redlion-lend-v2)
echo "pool=$L"

asset() { # denom price-kind borrow ltv liq open min_debt min_first
  jq -nc --arg d "$1" --argjson p "$2" --argjson b "$3" --argjson ltv "$4" --argjson liq "$5" --argjson open "$6" --arg md "$7" --arg mf "$8" \
    '{add_asset:{asset:{denom:$d,price:$p,collateral_enabled:true,borrow_enabled:$b,max_ltv_bps:$ltv,liq_threshold_bps:$liq,
      open_threshold_bps:$open,bonus_bps:500,min_bonus_bps:100,supply_cap:"100000000000000",top_up_over_cap:true,borrow_cap:"100000000000000",
      min_debt:$md,min_first_supply:$mf,reserve_factor_bps:1000,paused:false,
      rates:{base_bps:200,optimal_util_bps:8000,optimal_bps:1000,max_bps:6000}}}}'; }
LIKIND=$(jq -nc --arg h "$HUB" '{liatom:{hub:$h}}')
no "liATOM before ATOM" "list ATOM first" $L deployer "$(asset "$LI" "$LIKIND" false 7000 7500 8000 1000000 10000000)"
ok "list ATOM"   $L deployer "$(asset uatom '{"atom":{}}' true 7000 7500 8000 1000000 10000000)"
ok "list liATOM" $L deployer "$(asset "$LI" "$LIKIND" false 7000 7500 8000 1000000 10000000)"
ok "list USDC"   $L deployer "$(asset "$USDC" '{"stable":{"target":"1000000000000000000","band_bps":300}}' true 8000 8500 9000 1000000 10000000)"
ok "list tbtc"   $L deployer "$(asset "$BTC" '{"oracle":{}}' true 5000 6500 7500 1000 10000)"
for d in c1 c2 c3 c4; do ex $L deployer "$(asset "factory/$D/$d" '{"oracle":{}}' true 5000 6500 7500 1000000 10000000)" >/dev/null; done

# prices "denom=millionths-of-a-dollar-per-base-unit ..." -> the signed list; tbtc is 1000 per unit
prices() {
  local t out="" item d p
  t=$(date +%s)
  for item in "$@"; do
    d=${item%=*}; p="${item##*=}000000000000"
    out="$out,{\"denom\":\"$d\",\"signatures\":[$("$DIR/sign-price-v2.sh" "$WORK/k1.pem" 0 $CHAIN $L "$d" "$p" $t),$("$DIR/sign-price-v2.sh" "$WORK/k2.pem" 1 $CHAIN $L "$d" "$p" $t)]}"
  done
  echo "[${out#,}]"
}
# six decimal places are appended above: 1000000 = one millionth of a dollar per unit, that is $1 for a 6-decimal coin
AT=1000000; US=1000000; BT=1000000000
borrow() { echo "{\"borrow\":{\"denom\":\"$1\",\"amount\":\"$2\",\"prices\":${3:-[]}}}"; }

ok "poke: first prices" $L deployer "{\"poke\":{\"prices\":$(prices uatom=$AT "$USDC=$US" "$BTC=$BT" "factory/$D/c1=$US" "factory/$D/c2=$US" "factory/$D/c3=$US" "factory/$D/c4=$US")}}"
echo "--- supply"
ok "supply 1000 ATOM"  $L deployer '{"supply":{"min_shares":"0"}}' --amount 1000000000uatom
ok "supply 1000 USDC"  $L deployer '{"supply":{"min_shares":"0"}}' --amount "1000000000$USDC"
ok "supply tbtc"       $L deployer '{"supply":{"min_shares":"0"}}' --amount "10000000$BTC"
ok "supply c4"         $L deployer '{"supply":{"min_shares":"0"}}' --amount "1000000000factory/$D/c4"
no "liATOM cannot be lent" "cannot be borrowed" $L deployer '{"supply":{"min_shares":"0"}}' --amount "1000000$LI"

echo "--- ATOM and liATOM need no price"
ok "bob locks 200 liATOM"   $L bob '{"add_collateral":{}}' --amount "200000000$LI"
no "borrow over the limit" "collateral allows" $L bob "$(borrow uatom 150000000)"
ok "bob borrows 50 ATOM"    $L bob "$(borrow uatom 50000000)"
no "a price where none is needed" "not needed" $L bob "$(borrow uatom 1000000 "$(prices uatom=$AT)")"

echo "--- several coins back one account"
ok "bob locks 40 USDC"      $L bob '{"add_collateral":{}}' --amount "40000000$USDC"
no "borrow without prices" "price missing" $L bob "$(borrow "$BTC" 10000)"
ok "bob borrows tbtc"       $L bob "$(borrow "$BTC" 100000 "$(prices uatom=$AT "$USDC=$US" "$BTC=$BT")")"
no "a coin on both sides" "both" $L bob '{"add_collateral":{}}' --amount 1000000uatom
echo "bob: $(sq $L "{\"account\":{\"address\":\"$BOB\"}}" | jq -c '{borrow_limit,debt_value,collateral_value}')"

echo "--- the switch"
ok "alice supplies 100 USDC" $L alice '{"supply":{"min_shares":"0"}}' --amount "100000000$USDC"
ok "switch on"               $L alice "{\"set_collateral\":{\"denom\":\"$USDC\",\"enabled\":true}}"
ok "switch off"              $L alice "{\"set_collateral\":{\"denom\":\"$USDC\",\"enabled\":false}}"

echo "--- liquidations"
ok "alice locks 200 liATOM"  $L alice '{"add_collateral":{}}' --amount "200000000$LI"
ok "alice borrows 135 USDC"  $L alice "$(borrow "$USDC" 135000000 "$(prices uatom=$AT "$USDC=$US")")"
liq() { echo "{\"liquidate\":{\"borrower\":\"$1\",\"collateral_denom\":\"$2\",\"min_collateral\":\"0\",\"prices\":$3}}"; }
via() { echo "{\"liquidate_via_swap\":{\"borrower\":\"$1\",\"debt_denom\":\"$USDC\",\"collateral_denom\":\"$LI\",\"max_repay\":\"$2\",\"min_profit\":\"$3\",\"prices\":$4}}"; }
no "healthy position" "not liquidatable" $L keeper "$(liq $ALICE "$LI" "$(prices uatom=$AT "$USDC=$US")")" --amount "10000000$USDC"
no "stranger before the open threshold" "not liquidatable" $L deployer "$(liq $ALICE "$LI" "$(prices uatom=890000 "$USDC=$US")")" --amount "10000000$USDC"
L0=$(bal $K "$LI")
ok "keeper liquidates 5 USDC" $L keeper "$(liq $ALICE "$LI" "$(prices uatom=890000 "$USDC=$US")")" --amount "5000000$USDC"
# 5 x 1.05 / 0.89, less what one liATOM earned over one ATOM since the chain started
GOT=$(( $(bal $K "$LI") - L0 ))
if [ $GOT -le 5898876 ] && [ $GOT -ge 5897500 ]; then echo "ok    liATOM received: $GOT"; else echo "BAD   liATOM received: $GOT"; exit 1; fi
no "no route yet" "no swap route" $L keeper "$(via $ALICE 20000000 0 "$(prices uatom=890000 "$USDC=$US")")"
ok "set the route"           $L deployer "{\"set_route\":{\"collateral_denom\":\"$LI\",\"debt_denom\":\"$USDC\",\"route\":[1,2]}}"
no "profit that the pools cannot give" "failed" $L keeper "$(via $ALICE 20000000 100000000 "$(prices uatom=890000 "$USDC=$US")")"
U0=$(bal $K "$USDC")
ok "keeper liquidates through two pools" $L keeper "$(via $ALICE 20000000 0 "$(prices uatom=890000 "$USDC=$US")")"
echo "      keeper profit $(( $(bal $K "$USDC") - U0 )) USDC units"

echo "--- a loss"
ok "carol locks 100 liATOM"  $L carol '{"add_collateral":{}}' --amount "100000000$LI"
ok "carol borrows 70 USDC"   $L carol "$(borrow "$USDC" 70000000 "$(prices uatom=$AT "$USDC=$US")")"
no "a stranger may not book it" "only the keeper" $L deployer "$(liq $CAROL "$LI" "$(prices uatom=500000 "$USDC=$US")")" --amount "70000000$USDC"
ok "keeper takes all, the rest is written off" $L keeper "$(liq $CAROL "$LI" "$(prices uatom=500000 "$USDC=$US")")" --amount "70000000$USDC"
is "carol owes nothing" "$(sq $L "{\"account\":{\"address\":\"$CAROL\"}}" | jq -r '.debts|length')" 0

echo "--- eight coins in one account"
ok "dave locks liATOM" $L dave '{"add_collateral":{}}' --amount "100000000$LI"
ok "dave locks ATOM"   $L dave '{"add_collateral":{}}' --amount 100000000uatom
for d in usdc tbtc c1 c2 c3; do ex $L dave '{"add_collateral":{}}' --amount "10000000factory/$D/$d" >/dev/null; done
ALL() { prices uatom=$1 "$USDC=$US" "$BTC=$BT" "factory/$D/c1=$US" "factory/$D/c2=$US" "factory/$D/c3=$US" "factory/$D/c4=$US"; }
ok "dave borrows with 7 collaterals and 14 signatures" $L dave "$(borrow "factory/$D/c4" 100000000 "$(ALL $AT)")"
ok "dave takes some back"    $L dave "{\"remove_collateral\":{\"denom\":\"factory/$D/c1\",\"amount\":\"1000000\",\"prices\":$(ALL $AT)}}"

echo "--- repay, pause, the books"
send $G tx bank send deployer $BOB "100$BTC" $TX >/dev/null
ok "bob repays tbtc, change returned" $L bob '{"repay":{}}' --amount "100100$BTC"
is "bob owes no tbtc" "$(sq $L "{\"account\":{\"address\":\"$BOB\"}}" | jq -r --arg d "$BTC" '[.debts[]|select(.denom==$d)]|length')" 0
ok "pause everything"        $L deployer '{"pause":{"mode":"full"}}'
no "borrow while paused" "paused" $L bob "$(borrow uatom 1000000)"
ok "repay while paused"      $L bob '{"repay":{}}' --amount 51000000uatom
ok "take collateral without debt while paused" $L bob "{\"remove_collateral\":{\"denom\":\"$LI\",\"amount\":\"200000000\"}}"
ok "unpause"                 $L deployer '{"unpause":{}}'
ASSETS=$(sq $L '{"assets":{}}')
for row in $(echo "$ASSETS" | jq -r '.[]|[.asset.denom,.market.cash,.market.collateral]|join(",")'); do
  IFS=, read -r d cash coll <<<"$row"
  [ "$(bal $L "$d")" -ge "$((cash + coll))" ] && echo "ok    balance covers the books: ${d##*/}" || { echo "BAD   ${d##*/}: $(bal $L "$d") < $cash + $coll"; exit 1; }
done
echo "all passed"
