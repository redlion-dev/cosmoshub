#!/usr/bin/env bash
# Gas of the heavy calls with the largest validator list the contract accepts (MAX_VALIDATORS = 50), against a
# block gas limit of 75 000 000 (the Hub value). Throwaway chain in ~/s4/chain, never touches ~/liatom-dev.
# Balanced mode (an exit touches every validator) and Pack mode (inflow sitting at every validator).
# Usage: measure-gas-50.sh /path/to/new.wasm
set -uo pipefail
export PATH=$PATH:$HOME/src/gaia/build:$HOME/.cargo/bin
NEW=${1:?new wasm}
N=50
ROOT=$HOME/s4/chain; H=$ROOT/node; CHAIN=liatom-s4
Q="gaiad --home $H"
G="gaiad --home $H --keyring-backend test"
TX="--chain-id $CHAIN --gas auto --gas-adjustment 1.3 --gas-prices 2uatom -y -o json --broadcast-mode sync"
say() { echo "[$(date +%H:%M:%S)] $*"; }

pkill -f "[g]aiad start" 2>/dev/null; sleep 1
rm -rf "$ROOT"; mkdir -p "$H"
gaiad init s4 --chain-id $CHAIN --home "$H" >/dev/null 2>&1
sed -i 's/"stake"/"uatom"/g' "$H/config/genesis.json"
for k in validator deployer alice bob keeper; do $G keys add $k >/dev/null 2>&1; done
for i in $(seq 2 $N); do $G keys add v$i >/dev/null 2>&1; done
addr() { $G keys show "$1" -a; }
gaiad genesis add-genesis-account "$(addr validator)" 5000000000000uatom --home "$H"
for k in deployer alice bob keeper; do gaiad genesis add-genesis-account "$(addr $k)" 500000000000uatom --home "$H"; done
for i in $(seq 2 $N); do gaiad genesis add-genesis-account "$(addr v$i)" 30000000000uatom --home "$H"; done
# signing validator: 4 000 000 ATOM against 49 x 20 000 ATOM of validators that never sign (80% of the power)
gaiad genesis gentx validator 4000000000000uatom --chain-id $CHAIN --keyring-backend test --home "$H" >/dev/null 2>&1
gaiad genesis collect-gentxs --home "$H" >/dev/null 2>&1
GJ=$H/config/genesis.json
jq '.app_state.staking.params.unbonding_time = "300s"
  | .app_state.staking.params.max_entries = 7
  | .app_state.staking.params.min_commission_rate = "0.000000000000000000"
  | .consensus.params.block.max_gas = "75000000"
  | .app_state.gov.params.voting_period = "60s"
  | .app_state.gov.params.expedited_voting_period = "30s"
  | .app_state.liquid.params.global_liquid_staking_cap = "0.25"
  | .app_state.liquid.params.validator_liquid_staking_cap = "0.25"
  | .app_state.slashing.params.signed_blocks_window = "100000"
  | .app_state.slashing.params.min_signed_per_window = "0.010000000000000000"' "$GJ" > $ROOT/g.tmp && mv $ROOT/g.tmp "$GJ"
sed -i 's/^minimum-gas-prices = .*/minimum-gas-prices = "0uatom"/' "$H/config/app.toml"
sed -i '/^\[api\]/,/^\[/ s/^enable = false/enable = true/' "$H/config/app.toml"
sed -i 's/^timeout_commit = .*/timeout_commit = "1s"/' "$H/config/config.toml"
gaiad genesis validate --home "$H" >/dev/null || exit 1
nohup gaiad start --home "$H" > $ROOT/node.log 2>&1 &
sleep 20
say "max_gas in the chain: $(curl -s localhost:26657/consensus_params | jq -r .result.consensus_params.block.max_gas)"

send() {
  local out bcast hash res code
  out=$("$@" 2>&1) || { echo "send failed: $(echo "$out" | grep -o 'message index.*' | head -c 300)" >&2; return 1; }
  bcast=$(echo "$out" | grep "^{")
  if [ "$(echo "$bcast" | jq -r '.code')" != "0" ]; then echo "REJECTED: $(echo "$bcast" | jq -r '.raw_log' | head -c 300)" >&2; return 1; fi
  hash=$(echo "$bcast" | jq -r .txhash)
  for _ in $(seq 1 30); do sleep 1; res=$($Q q tx "$hash" -o json 2>/dev/null) && break || true; done
  code=$(echo "$res" | jq -r '.code')
  if [ "$code" != "0" ]; then echo "TX_FAILED: $(echo "$res" | jq -r '.raw_log' | head -c 300)" >&2; return 1; fi
  echo "$res"
}
sq() { $Q q wasm contract-state smart "$CONTRACT" "$1" -o json | jq -c .data; }
exec_as() { local who=$1 msg=$2; shift 2; send $G tx wasm execute "$CONTRACT" "$msg" --from "$who" "$@" $TX; }
gas_of() { local label=$1; shift; local r; if r=$("$@" 2>$ROOT/err); then say "GAS $label: used $(echo "$r" | jq -r .gas_used) of limit $(echo "$r" | jq -r .gas_wanted)"; else say "GAS $label: FAILED $(head -c 300 $ROOT/err)"; fi; }
shares_of() { $Q q bank balances "$(addr bob)" -o json | jq -r "[.balances[] | select(.denom | startswith(\"$1/\")) | .denom] | sort | .[]"; }
lsm_into() { local v=$1 amt=$2 before d
  before=$(shares_of "$v")
  send $G tx staking delegate "$v" ${amt}uatom --from bob $TX >/dev/null || return 1
  send $G tx liquid tokenize-share "$v" ${amt}uatom "$(addr bob)" --from bob $TX >/dev/null || return 1
  d=$(comm -13 <(echo "$before" | sort) <(shares_of "$v" | sort) | head -1)
  [ -n "$d" ] || return 1
  exec_as bob '{"deposit_tokenized_shares":{}}' --amount "${amt}${d}" >/dev/null
}

declare -a VAL
VAL[1]=$($G keys show validator --bech val -a)
for i in $(seq 2 $N); do VAL[$i]=$($G keys show v$i --bech val -a); done
for i in $(seq 2 $N); do
  TMP=$(mktemp -d); gaiad init n$i --chain-id $CHAIN --home "$TMP" >/dev/null 2>&1
  PK=$(gaiad tendermint show-validator --home "$TMP"); rm -rf "$TMP"
  jq -n --argjson pk "$PK" --arg m "v$i" '{pubkey:$pk, amount:"20000000000uatom", moniker:$m, identity:"", website:"", security:"", details:"",
    "commission-rate":"0.1","commission-max-rate":"0.2","commission-max-change-rate":"0.01","min-self-delegation":"1"}' > $ROOT/v.json
  send $G tx staking create-validator $ROOT/v.json --from v$i $TX >/dev/null || { say "create-validator $i failed"; exit 1; }
done
say "bonded validators: $($Q q staking validators -o json | jq -r '[.validators[] | select(.status=="BOND_STATUS_BONDED")] | length')"

CODE=$(send $G tx wasm store "$NEW" --from deployer $TX | jq -r '.events[] | select(.type=="store_code") | .attributes[] | select(.key=="code_id") | .value')
# leader 2013 bps, the 49 others 163 bps each
WEIGHTS=$(for i in $(seq 1 $N); do if [ $i = 1 ]; then w=2013; else w=163; fi; echo "{\"validator\":\"${VAL[$i]}\",\"weight_bps\":$w}"; done | jq -sc .)
INIT=$(jq -nc --arg a "$(addr deployer)" --argjson v "$WEIGHTS" '{admin:$a, treasury:$a, fee_bps:1000, epoch_secs:60, unbonding_secs:300,
  min_deposit:"1000000", max_tvl:"340282366920938463463374607431768211455", denom_creation_fee:"10000000", validators:$v}')
send $G tx wasm instantiate "$CODE" "$INIT" --label s4 --admin "$(addr deployer)" --amount 50000000uatom --from deployer $TX >/dev/null || { say "instantiate failed"; exit 1; }
CONTRACT=$($Q q wasm list-contract-by-code "$CODE" -o json | jq -r '.contracts[-1]')
DENOM="factory/$CONTRACT/liatom"
say "contract $CONTRACT with $N validators"
deleg() { $Q q staking delegation "$CONTRACT" "$1" -o json 2>/dev/null | jq -r '.delegation_response.balance.amount // "0"'; }
nonzero() { local c=0; for i in $(seq 1 $N); do [ "$(deleg ${VAL[$i]})" != 0 ] && c=$((c+1)); done; echo $c; }

say "== balanced: spread stake over the validators with deposits (each goes to the one furthest below its weight)"
for i in $(seq 1 60); do exec_as alice '{"deposit":{}}' --amount 100000000uatom >/dev/null || say "deposit $i failed"; done
say "validators with stake: $(nonzero) of $N; pool: $(sq '{"pool":{}}')"
gas_of "Deposit (balanced, 50 validators)" exec_as alice '{"deposit":{}}' --amount 100000000uatom
sleep 20
gas_of "Harvest (balanced, 50 validators)" exec_as keeper '{"harvest":{}}'
gas_of "RedeemToShares 1000 liATOM (balanced: proportional, touches every validator)" exec_as alice '{"redeem_to_shares":{}}' --amount "1000000000$DENOM"
exec_as alice '{"redeem":{}}' --amount "500000000$DENOM" >/dev/null
sleep 62
gas_of "SubmitUnbonding (balanced, 500 liATOM into 50 undelegations)" exec_as keeper '{"submit_unbonding":{}}'
gas_of "UpdateValidators (same 50)" exec_as deployer "$(jq -nc --argjson v "$WEIGHTS" '{update_validators:{validators:$v}}')"
say "validators with stake: $(nonzero)"

say "== pack: LSM inflow into all $((N-1)) non-leaders"
exec_as deployer '{"set_mode":{"mode":"pack"}}' >/dev/null || { say "set_mode failed"; exit 1; }
for i in $(seq 2 $N); do lsm_into "${VAL[$i]}" 30000000 || say "lsm into $i failed"; done
say "validators with stake: $(nonzero); pool: $(sq '{"pool":{}}')"
gas_of "Deposit (pack, 50 validators)" exec_as alice '{"deposit":{}}' --amount 100000000uatom
gas_of "Harvest (pack, 50 validators)" exec_as keeper '{"harvest":{}}'
gas_of "RedeemToShares 1470 liATOM (pack: takes the inflow of all 49)" exec_as alice '{"redeem_to_shares":{}}' --amount "1470000000$DENOM"
say "validators with stake: $(nonzero)"
exec_as alice '{"redeem":{}}' --amount "400000000$DENOM" >/dev/null
sleep 62
gas_of "SubmitUnbonding (pack)" exec_as keeper '{"submit_unbonding":{}}'
say "DONE"
