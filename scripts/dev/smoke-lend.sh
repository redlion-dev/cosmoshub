#!/usr/bin/env bash
# On-chain check of redlion-lend together with liatom-hub and redlion-amm on the local testchain (see
# init-testchain.sh): an ATOM market and a market lending a stand-in for USDC with signed prices, including a
# liquidation through two of our pools.
# Usage: smoke-lend.sh HUB.wasm AMM.wasm LEND.wasm
# NODE_HOME and RPC select another chain (defaults: ~/liatom-dev/node, tcp://127.0.0.1:26657).
set -euo pipefail
export PATH=$PATH:$HOME/src/gaia/build
HUB_WASM=${1:?path to liatom_hub.wasm}; AMM_WASM=${2:?path to redlion_amm.wasm}; LEND_WASM=${3:?path to redlion_lend.wasm}
SIGN=$(cd "$(dirname "$0")" && pwd)/sign-price.sh
H=${NODE_HOME:-$HOME/liatom-dev/node}; RPC=${RPC:-tcp://127.0.0.1:26657}
Q="gaiad --home $H"; G="gaiad --home $H --keyring-backend test"
TX="--node $RPC --chain-id liatom-local --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
WORK=$(mktemp -d); trap 'rm -rf "$WORK"' EXIT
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
bal() { $Q q bank balances "$1" --node $RPC -o json | jq -r --arg d "$2" '[.balances[]|select(.denom==$d)|.amount][0] // "0"'; }
ex() { local c=$1 who=$2 msg=$3; shift 3; send $G tx wasm execute "$c" "$msg" --from "$who" "$@" $TX; }
ok() { local label=$1; shift; local r; if r=$(ex "$@"); then echo "ok    $label (gas $(echo "$r" | jq -r .gas_used))"; else echo "BAD   $label: $r"; exit 1; fi; }
no() { local label=$1 want=$2; shift 2; local r; if r=$(ex "$@"); then echo "BAD   $label went through"; exit 1; else
  echo "$r" | grep -q "$want" && echo "ok    $label refused: $want" || { echo "BAD   $label: $r"; exit 1; }; fi; }
store() { send $G tx wasm store "$1" --from deployer $TX | jq -r '.events[]|select(.type=="store_code")|.attributes[]|select(.key=="code_id")|.value'; }
inst() { send $G tx wasm instantiate "$1" "$2" --label "$3" --admin "$(addr deployer)" "${@:4}" --from deployer $TX >/dev/null
  $Q q wasm list-contract-by-code "$1" --node $RPC -o json | jq -r '.contracts[-1]'; }

sha256sum "$HUB_WASM" "$AMM_WASM" "$LEND_WASM" | cut -c1-16
D=$(addr deployer); KEEPER=$(addr keeper)
VAL=$($G keys show validator --bech val -a)

# --- a stand-in for injUSDC
send $G tx tokenfactory create-denom usdc --from deployer $TX >/dev/null
USDC="factory/$D/usdc"
send $G tx tokenfactory mint "100000000000$USDC" --from deployer $TX >/dev/null
send $G tx bank send deployer "$(addr keeper)" "1000000000$USDC" $TX >/dev/null
send $G tx bank send deployer "$(addr alice)" "1000000000$USDC" $TX >/dev/null

# --- hub, liATOM, pools
HUB=$(inst "$(store "$HUB_WASM")" "$(jq -nc --arg a "$D" --arg v "$VAL" '{admin:$a,treasury:$a,fee_bps:1000,epoch_secs:60,unbonding_secs:300,min_deposit:"1000000",max_tvl:"1000000000000",denom_creation_fee:"10000000",validators:[{validator:$v,weight_bps:10000}]}')" liatom --amount 20000000uatom)
LI="factory/$HUB/liatom"
for who in alice bob deployer; do ex $HUB $who '{"deposit":{}}' --amount 3000000000uatom >/dev/null; done
AMM=$(inst "$(store "$AMM_WASM")" "$(jq -nc --arg a "$D" '{admin:$a,treasury:$a,creation_fee:{denom:"uatom",amount:"25000000"},fee_tiers:[5,30,100],protocol_share_bps:1000}')" redlion-amm)
ex $AMM deployer "{\"create_pool\":{\"denom0\":\"uatom\",\"denom1\":\"$LI\",\"fee_bps\":30}}" >/dev/null
ex $AMM deployer "{\"create_pool\":{\"denom0\":\"uatom\",\"denom1\":\"$USDC\",\"fee_bps\":30}}" >/dev/null
ex $AMM deployer '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "2000000000$LI,2000000000uatom" >/dev/null
ex $AMM deployer '{"add_liquidity":{"pool_id":2,"min_shares":"0"}}' --amount "2000000000$USDC,2000000000uatom" >/dev/null

# --- the two markets, one code
for i in 1 2 3; do openssl ecparam -name secp256k1 -genkey -noout -out "$WORK/k$i.pem"; done
PUBS=$(for i in 1 2 3; do "$SIGN" pubkey "$WORK/k$i.pem"; done | jq -R . | jq -sc .)
CODE=$(store "$LEND_WASM")
init() { # debt min_debt max_ltv liq open bonus route oracle
  jq -nc --arg a "$D" --arg k "$KEEPER" --arg h "$HUB" --arg amm "$AMM" --arg d "$1" --arg md "$2" \
    --argjson ltv "$3" --argjson liq "$4" --argjson open "$5" --argjson bonus "$6" --argjson route "$7" --argjson oracle "$8" \
    '{admin:$a,treasury:$a,keeper:$k,collateral:{liatom:{hub:$h}},debt_denom:$d,
      risk:{max_ltv_bps:$ltv,liq_threshold_bps:$liq,open_threshold_bps:$open,bonus_bps:$bonus,min_bonus_bps:($bonus/4|floor),min_debt:$md,
            supply_cap:"100000000000",borrow_cap:"100000000000",reserve_factor_bps:1000},
      rates:{base_bps:200,optimal_util_bps:8000,optimal_bps:1000,max_bps:6000},
      max_up_bps:20,max_down_bps:600,swap:{amm:$amm,route:$route},oracle:$oracle}'; }
ORACLE=$(jq -nc --argjson s "$PUBS" '{signers:$s,threshold:2,max_age_secs:60,liq_max_age_secs:30,max_spread_bps:100,jump_bps:1500,jump_window_secs:600}')
LA=$(inst "$CODE" "$(init uatom 1000000 7500 8500 9000 500 '[1]' null)" redlion-lend-atom)
LU=$(inst "$CODE" "$(init "$USDC" 10000000 5000 6500 7500 800 '[1,2]' "$ORACLE")" redlion-lend-usdc)
echo "atom market=$LA"; echo "usdc market=$LU"

# prices NUM: two signatures for NUM/1e6 USDC per ATOM, dated now
sig() { "$SIGN" sign "$WORK/k$1.pem" $(($1 - 1)) liatom-local "$LU" "$2" "$3"; }
prices() { local t=${2:-$(date +%s)} p="${1}000000000000"; echo "[$(sig 1 $p $t),$(sig 2 $p $t)]"; }
borrow() { echo "{\"borrow\":{\"amount\":\"$1\",\"prices\":$2}}"; }
liq() { echo "{\"liquidate\":{\"borrower\":\"$1\",\"min_collateral\":\"0\",\"prices\":$2}}"; }
via() { echo "{\"liquidate_via_swap\":{\"borrower\":\"$1\",\"min_profit\":\"$2\",\"prices\":$3}}"; }

echo "--- ATOM market"
BOB=$(addr bob); ALICE=$(addr alice)
no "first supply below the minimum" "at least" $LA deployer '{"supply":{"min_shares":"0"}}' --amount 1000000uatom
ok "supply 1000 ATOM"        $LA deployer '{"supply":{"min_shares":"0"}}' --amount 1000000000uatom
ok "add collateral"          $LA bob '{"add_collateral":{}}' --amount "200000000$LI"
no "borrow over the limit" "loan-to-value" $LA bob '{"borrow":{"amount":"160000000"}}'
ok "borrow 140 ATOM"         $LA bob '{"borrow":{"amount":"140000000"}}'
no "liquidate a healthy position" "not liquidatable" $LA keeper "{\"liquidate\":{\"borrower\":\"$BOB\",\"min_collateral\":\"0\"}}" --amount 10000000uatom
no "take back too much" "loan-to-value" $LA bob '{"remove_collateral":{"amount":"20000000"}}'
ok "take back a little"      $LA bob '{"remove_collateral":{"amount":"5000000"}}'
ok "repay part"              $LA bob '{"repay":{}}' --amount 40000000uatom
ok "pause everything"        $LA deployer '{"pause":{"mode":"full"}}'
no "borrow while paused" "paused" $LA bob '{"borrow":{"amount":"1000000"}}'
ok "repay while paused"      $LA bob '{"repay":{}}' --amount 1000000uatom
ok "unpause"                 $LA deployer '{"unpause":{}}'
no "reserves of a few seconds round to nothing" "too small" $LA alice '{"collect_reserves":{}}'
ok "repay the rest"          $LA bob '{"repay":{}}' --amount 200000000uatom
ok "take back everything"    $LA bob '{"remove_collateral":{"amount":"195000000"}}'
ok "supplier withdraws"      $LA deployer "{\"withdraw\":{\"shares\":$(sq $LA "{\"supplier\":{\"address\":\"$D\"}}" | jq .shares)}}"
echo "market: $(sq $LA '{"market":{}}')"

echo "--- USDC market"
ok "supply 1000 USDC"        $LU deployer '{"supply":{"min_shares":"0"}}' --amount "1000000000$USDC"
ok "bob locks 200 liATOM"    $LU bob '{"add_collateral":{}}' --amount "200000000$LI"
ok "alice locks 200 liATOM"  $LU alice '{"add_collateral":{}}' --amount "200000000$LI"
no "borrow without prices" "number of signatures" $LU bob '{"borrow":{"amount":"100000000"}}'
no "price from two minutes ago" "too old" $LU bob "$(borrow 100000000 "$(prices 1000000 $(($(date +%s) - 120)))")"
T=$(date +%s); S=$(sig 1 1000000000000000000 $T)
no "one signer twice" "twice" $LU bob "$(borrow 100000000 "[$S,$S]")"
no "price signed for the other market" "bad signature" $LU bob "$(borrow 100000000 "[$S,$("$SIGN" sign "$WORK/k2.pem" 1 liatom-local "$LA" 1000000000000000000 $T)]")"
ok "bob borrows 100 USDC"    $LU bob "$(borrow 100000000 "$(prices 1000000)")"
ok "alice borrows 100 USDC"  $LU alice "$(borrow 100000000 "$(prices 1000000)")"
no "borrow over the limit" "loan-to-value" $LU bob "$(borrow 5000000 "$(prices 1000000)")"
no "borrow on a jumped price" "moved too fast" $LU bob "$(borrow 5000000 "$(prices 1300000)")"
ok "poke with the jumped price" $LU alice "{\"poke\":{\"prices\":$(prices 1300000)}}"
[ "$(sq $LU '{"market":{}}' | jq -r .price_mark.anchor_price)" = 1000000000000000000 ] && echo "ok    anchor holds within the window" || { echo "BAD   anchor moved"; exit 1; }
no "liquidate a healthy position" "not liquidatable" $LU keeper "$(liq $BOB "$(prices 1000000)")" --amount "50000000$USDC"
no "stranger before the open threshold" "not liquidatable" $LU alice "$(liq $BOB "$(prices 740000)")" --amount "50000000$USDC"
L0=$(bal $KEEPER "$LI")
ok "keeper liquidates half"  $LU keeper "$(liq $BOB "$(prices 740000)")" --amount "50000000$USDC"
echo "      keeper received $(( $(bal $KEEPER "$LI") - L0 )) liATOM units"
no "swap liquidation, profit asked too high" "below the requested minimum" $LU keeper "$(via $ALICE 900000000 "$(prices 700000)")"
U0=$(bal $KEEPER "$USDC")
ok "keeper liquidates through pools 1 and 2" $LU keeper "$(via $ALICE 0 "$(prices 700000)")"
echo "      keeper profit $(( $(bal $KEEPER "$USDC") - U0 )) USDC units"
echo "market: $(sq $LU '{"market":{}}')"
echo "bob:    $(sq $LU "{\"position\":{\"address\":\"$BOB\"}}")"
echo "alice:  $(sq $LU "{\"position\":{\"address\":\"$ALICE\"}}")"
no "stranger on a position under water" "only the keeper" $LU alice "$(liq $BOB "$(prices 380000)")" --amount "50000000$USDC"
ok "bob repays"              $LU bob '{"repay":{}}' --amount "100000000$USDC"
ok "alice repays"            $LU alice '{"repay":{}}' --amount "100000000$USDC"
for who in bob alice; do
  C=$(sq $LU "{\"position\":{\"address\":\"$(addr $who)\"}}" | jq .collateral)
  ok "$who takes collateral back, no price needed" $LU $who "{\"remove_collateral\":{\"amount\":$C}}"
done
ok "supplier withdraws"      $LU deployer "{\"withdraw\":{\"shares\":$(sq $LU "{\"supplier\":{\"address\":\"$D\"}}" | jq .shares)}}"
M=$(sq $LU '{"market":{}}'); echo "market: $M"
CASH=$(echo $M | jq -r .cash)
if [ "$(bal $LU $USDC)" = "$CASH" ] && [ "$(bal $LU $LI)" = 0 ]; then echo "ok    balances equal the books"; else
  echo "BAD   balances: usdc=$(bal $LU $USDC) cash=$CASH liatom=$(bal $LU $LI)"; exit 1; fi
