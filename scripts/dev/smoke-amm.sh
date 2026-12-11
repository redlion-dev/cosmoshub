#!/usr/bin/env bash
# On-chain check of redlion-amm on the local testchain (see init-testchain.sh), pairing uatom with the liATOM
# of a freshly instantiated liatom-hub.
# Usage: smoke-amm.sh /path/to/liatom_hub.wasm /path/to/redlion_amm.wasm
# NODE_HOME and RPC select another chain (defaults: ~/liatom-dev/node, tcp://127.0.0.1:26657).
set -euo pipefail
export PATH=$PATH:$HOME/src/gaia/build
HUB_WASM=${1:?path to liatom_hub.wasm}; AMM_WASM=${2:?path to redlion_amm.wasm}
H=${NODE_HOME:-$HOME/liatom-dev/node}; RPC=${RPC:-tcp://127.0.0.1:26657}
Q="gaiad --home $H"; G="gaiad --home $H --keyring-backend test"
TX="--node $RPC --chain-id liatom-local --gas auto --gas-adjustment 1.6 --gas-prices 2uatom -y -o json --broadcast-mode sync"
send() {
  local out b hash res=""
  out=$("$@" 2>&1) || { echo "REFUSED: $(echo "$out" | grep -o 'failed to execute message.*' | head -1 | cut -c1-220)"; return 1; }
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

sha256sum "$HUB_WASM" "$AMM_WASM" | cut -c1-16
VAL=$($G keys show validator --bech val -a)
HUB=$(inst "$(store "$HUB_WASM")" "$(jq -nc --arg a "$(addr deployer)" --arg v "$VAL" '{admin:$a,treasury:$a,fee_bps:1000,epoch_secs:60,unbonding_secs:300,min_deposit:"1000000",max_tvl:"1000000000000",denom_creation_fee:"10000000",validators:[{validator:$v,weight_bps:10000}]}')" liatom --amount 20000000uatom)
LI="factory/$HUB/liatom"
for who in alice bob deployer; do ex $HUB $who '{"deposit":{}}' --amount 200000000uatom >/dev/null; done
AMM=$(inst "$(store "$AMM_WASM")" "$(jq -nc --arg a "$(addr deployer)" --arg t "$(addr keeper)" '{admin:$a,treasury:$t,creation_fee:{denom:"uatom",amount:"25000000"},fee_tiers:[5,30,100],protocol_share_bps:1000}')" redlion-amm)
echo "amm=$AMM"
pair() { jq -nc --arg d "$LI" --argjson f "$1" '{create_pool:{denom0:"uatom",denom1:$d,fee_bps:$f}}'; }
no "stranger creates a pool" "unauthorized" $AMM bob "$(pair 30)"
ok "admin creates pool 1 (0.3%)" $AMM deployer "$(pair 30)"
SWAP='{"swap":{"route":[1],"min_out":"0"}}'
NONE='"min0":"0","min1":"0"'

no "swap in an empty pool" "no liquidity" $AMM alice "$SWAP" --amount 1000000uatom
no "first deposit by a stranger" "unauthorized" $AMM alice '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "100000000$LI,100000000uatom"
ok "first deposit by the creator" $AMM deployer '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "100000000$LI,100000000uatom"
SIM=$(sq $AMM '{"simulate":{"route":[1],"denom":"uatom","amount":"10000000"}}'); echo "simulate 10 ATOM: $SIM"
L0=$(bal $(addr bob) "$LI"); T0=$(bal $(addr keeper) uatom)
ok "swap ATOM -> liATOM"  $AMM bob "{\"swap\":{\"route\":[1],\"min_out\":$(echo $SIM | jq .out.amount)}}" --amount 10000000uatom
echo "      bob received $(( $(bal $(addr bob) "$LI") - L0 )), treasury $(( $(bal $(addr keeper) uatom) - T0 )) uatom"
ok "swap liATOM -> ATOM"  $AMM bob "$SWAP" --amount "5000000$LI"
ok "swap to a receiver"   $AMM bob "{\"swap\":{\"route\":[1],\"min_out\":\"0\",\"receiver\":\"$(addr keeper)\"}}" --amount 1000000uatom
ok "add both"             $AMM alice '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "20000000$LI,20000000uatom"
ok "add ATOM only"        $AMM bob '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount 5000000uatom
ok "add liATOM only"      $AMM alice '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "5000000$LI"
ok "add both unevenly"    $AMM alice '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "7000000$LI,3000000uatom"
ok "remove as ATOM"       $AMM alice "{\"remove_liquidity\":{\"pool_id\":1,\"shares\":\"3000000\",\"receive\":\"token0\",$NONE}}"
ok "remove as liATOM"     $AMM alice "{\"remove_liquidity\":{\"pool_id\":1,\"shares\":\"3000000\",\"receive\":\"token1\",$NONE}}"
no "min_out too high" "below the requested minimum" $AMM bob '{"swap":{"route":[1],"min_out":"999999999"}}' --amount 1000000uatom
ok "pause"                $AMM deployer '{"pause":{"pool_id":null}}'
no "swap while paused" "pool is paused" $AMM bob "$SWAP" --amount 1000000uatom
ok "remove both while paused" $AMM alice "{\"remove_liquidity\":{\"pool_id\":1,\"shares\":\"1000000\",\"receive\":\"both\",$NONE}}"
ok "unpause"              $AMM deployer '{"unpause":{"pool_id":null}}'
no "non-admin pause" "unauthorized" $AMM bob '{"pause":{"pool_id":null}}'
for who in alice bob deployer; do
  ok "remove all of $who" $AMM $who "{\"remove_liquidity\":{\"pool_id\":1,\"shares\":$(sq $AMM "{\"shares\":{\"pool_id\":1,\"address\":\"$(addr $who)\"}}"),\"receive\":\"both\",$NONE}}"
done
ok "open creation to everyone" $AMM deployer '{"update_config":{"public_creation":true}}'
no "create without the fee" "creation fee" $AMM bob "$(pair 5)"
T0=$(bal $(addr keeper) uatom)
ok "stranger creates pool 2 for 25 ATOM" $AMM bob "$(pair 5)" --amount 25000000uatom
echo "      treasury received $(( $(bal $(addr keeper) uatom) - T0 )) uatom"
ok "first deposit of pool 2 by its creator" $AMM bob '{"add_liquidity":{"pool_id":2,"min_shares":"0"}}' --amount "20000000$LI,20000000uatom"
no "swap in the emptied pool" "no liquidity" $AMM alice "$SWAP" --amount 1000000uatom
no "stranger revives the emptied pool" "unauthorized" $AMM alice '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "20000000$LI,20000000uatom"
ok "creator revives pool 1" $AMM deployer '{"add_liquidity":{"pool_id":1,"min_shares":"0"}}' --amount "20000000$LI,20000000uatom"
no "contract as the receiver" "cannot be the receiver" $AMM bob "{\"swap\":{\"route\":[1],\"min_out\":\"0\",\"receiver\":\"$AMM\"}}" --amount 1000000uatom
ok "route through two pools" $AMM bob '{"swap":{"route":[1,2],"min_out":"0"}}' --amount 1000000uatom
echo "twap: $(sq $AMM '{"observe":{"pool_id":1}}')"
P=$(sq $AMM '{"pools":{}}'); echo "pools: $P"
SUM0=$(echo $P | jq '[.[].reserves.reserve0|tonumber]|add'); SUM1=$(echo $P | jq '[.[].reserves.reserve1|tonumber]|add')
echo "balances: atom=$(bal $AMM uatom) liatom=$(bal $AMM $LI)"
if [ "$(bal $AMM uatom)" = "$SUM0" ] && [ "$(bal $AMM $LI)" = "$SUM1" ]; then
  echo "ok    balances equal the reserves of all pools"; else echo "BAD   balances differ from reserves"; exit 1; fi
