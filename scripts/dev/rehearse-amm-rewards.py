"""Rehearsal on the local test chain (test keys, test tokens): redlion-amm-v3 as it is deployed, with a position
and limit orders, is migrated to the version with rewards; then a program runs.

Arguments: the deployed wasm (0.2.0), the new wasm.
"""
import json
import os
import subprocess
import sys
import time

HOME = os.path.expanduser("~")
GAIAD = [f"{HOME}/src/gaia/build/gaiad", "--home", f"{HOME}/liatom-dev/node"]
KEY = ["--keyring-backend", "test", "--chain-id", "liatom-local", "--gas-prices", "2uatom"]
Q96 = 79228162514264337593543950336


def run(args, check=True):
    p = subprocess.run(GAIAD + args, capture_output=True, text=True)
    if check and p.returncode:
        sys.exit(f"{args[:5]}: {p.stderr[-600:]}")
    return p


def send(args, who="deployer"):
    out = run(["tx", *args, "--from", who, *KEY, "--gas", "auto", "--gas-adjustment", "1.5",
               "-y", "-o", "json", "--broadcast-mode", "sync"]).stdout
    r = json.loads([x for x in out.splitlines() if x.startswith("{")][0])
    assert r["code"] == 0, r["raw_log"]
    for _ in range(30):
        time.sleep(1)
        p = run(["q", "tx", r["txhash"], "-o", "json"], check=False)
        if p.returncode == 0:
            res = json.loads(p.stdout)
            assert res["code"] == 0, res["raw_log"][:600]
            return res
    sys.exit("no tx")


def attr(res, event, key):
    return [a["value"] for e in res["events"] if e["type"] == event for a in e["attributes"] if a["key"] == key]


def addr(name):
    return run(["keys", "show", name, "-a", "--keyring-backend", "test"]).stdout.strip()


ME = addr("deployer")


def execute(msg, funds=None):
    args = ["wasm", "execute", CONTRACT, json.dumps(msg)]
    return send(args + (["--amount", funds] if funds else []))


def query(msg):
    return json.loads(run(["q", "wasm", "contract-state", "smart", CONTRACT, json.dumps(msg), "-o", "json"]).stdout)["data"]


def balances(who):
    out = json.loads(run(["q", "bank", "balances", who, "-o", "json"]).stdout)
    return {c["denom"]: int(c["amount"]) for c in out["balances"]}


def token(prefix):
    name = f"{prefix}{int(time.time())}"
    send(["tokenfactory", "create-denom", name])
    denom = f"factory/{ME}/{name}"
    send(["tokenfactory", "mint", f"100000000000{denom}"])
    return denom


def books(step):
    """The contract holds exactly the pool balances, what filled orders wait to claim, and the rewards."""
    pool = query({"pool": {"pool_id": 1}})["pool"]
    want = {pool["denom0"]: int(pool["balance0"]), pool["denom1"]: int(pool["balance1"])}
    for slot in pool.get("rewards", []):
        want[slot["denom"]] = want.get(slot["denom"], 0) + int(slot["held"])
    for o in query({"orders": {"owner": ME, "limit": 100}}):
        if o["filled"]:
            for denom, key in ((pool["denom0"], "amount0"), (pool["denom1"], "amount1")):
                want[denom] += int(o[key])
    for c in (query({"reward_balance": {"owner": ME}}) if pool.get("rewards") else []):
        want[c["denom"]] = want.get(c["denom"], 0) + int(c["amount"])
    have = balances(CONTRACT)
    for denom, amount in want.items():
        # a filled lot keeps up to a unit of rounding for its last claimer
        assert 0 <= have.get(denom, 0) - amount <= 2, f"{step}: {denom[-20:]} holds {have.get(denom, 0)}, books {amount}"
    print(f"  {step}: bank matches the books")


def open_msg(lower, upper):
    return {"open_position": {"pool_id": 1, "lower_tick": lower, "upper_tick": upper, "min0": "0", "min1": "0"}}


def swap(denom, amount):
    return execute({"swap": {"route": [1], "min_out": "0", "receiver": None}}, f"{amount}{denom}")


old_wasm, new_wasm = sys.argv[1], sys.argv[2]
old_code = attr(send(["wasm", "store", old_wasm]), "store_code", "code_id")[0]
init = {"admin": ME, "treasury": addr("alice"), "public_creation": False,
        "creation_fee": {"denom": "uatom", "amount": "25000000"},
        "fee_tiers": [{"fee_bps": 30, "tick_spacing": 60}],
        "protocol_share_bps": 1000, "min_position": {"denom": "uatom", "amount": "1"}}
res = send(["wasm", "instantiate", old_code, json.dumps(init), "--label", f"rw-{int(time.time())}", "--admin", ME])
CONTRACT = attr(res, "instantiate", "_contract_address")[0]
USDC = token("usdc")
REWARD = token("rew")
execute({"create_pool": {"denom0": "uatom", "denom1": USDC, "fee_bps": 30, "sqrt_price": str(Q96)}})
execute(open_msg(-6000, 6000), f"100000000uatom,100000000{USDC}")
execute({"place_order": {"pool_id": 1, "lower_tick": 120}}, "10000000uatom")
execute({"place_order": {"pool_id": 1, "lower_tick": 120}}, "5000000uatom")
swap(USDC, 1000000)
before = query({"position": {"position_id": 1}})
assert int(before["fees1"]) > 0
books("0.2.0 with a position, two orders and fees")

new_code = attr(send(["wasm", "store", new_wasm]), "store_code", "code_id")[0]
res = send(["wasm", "migrate", CONTRACT, new_code, "{}"])
print("migrated", attr(res, "wasm", "from_version"), "->", attr(res, "wasm", "to_version"))
after = query({"position": {"position_id": 1}})
assert (after["fees0"], after["fees1"], after["amount0"]) == (before["fees0"], before["fees1"], before["amount0"])
assert after["rewards"] == []
books("after the migration")

execute({"set_reward_denom": {"denom": REWARD, "min_amount": "1000"}})
res = execute({"add_incentive": {"pool_id": 1, "duration_secs": 604800}}, f"6048000000{REWARD}")
print("program", attr(res, "wasm", "program_id"), "10000 reward units a second")
time.sleep(8)
earned = int(query({"position": {"position_id": 1}})["rewards"][0]["amount"])
assert earned > 0
print("  position from before the migration has earned", earned)

# into the step of the orders: they earn too; then through it
swap(USDC, 2000000)
pool = query({"pool": {"pool_id": 1}})["pool"]
assert 120 <= pool["tick"] < 180, pool["tick"]
time.sleep(8)
order = query({"order": {"order_id": 1}})
assert int(order["rewards"][0]["amount"]) > 0
print("  order 1 in its step has earned", order["rewards"][0]["amount"])
had = balances(ME)[REWARD]
res = execute({"cancel_order": {"order_id": 2}})
assert balances(ME)[REWARD] == had
assert int(query({"reward_balance": {"owner": ME}})[0]["amount"]) > 0
books("after cancelling an order that earned")
swap(USDC, 15000000)
assert query({"order": {"order_id": 1}})["filled"]
filled = int(query({"order": {"order_id": 1}})["rewards"][0]["amount"])
aside = int(query({"reward_balance": {"owner": ME}})[0]["amount"])
execute({"claim_orders": {"order_ids": [1]}})
assert int(query({"reward_balance": {"owner": ME}})[0]["amount"]) - aside == filled
print("  claimed order set aside", filled)
execute({"collect": {"position_id": 1}})
aside = int(query({"reward_balance": {"owner": ME}})[0]["amount"])
had = balances(ME)[REWARD]
execute({"claim_rewards": {}})
assert balances(ME)[REWARD] - had == aside and query({"reward_balance": {"owner": ME}}) == []
print("  claim_rewards sent", aside)
books("after claim and collect")
liquidity = query({"position": {"position_id": 1}})["position"]["liquidity"]
execute({"decrease": {"position_id": 1, "liquidity": liquidity, "min0": "0", "min1": "0"}})
books("after leaving")
left = int(query({"pool": {"pool_id": 1}})["pool"]["rewards"][0]["held"])
running = query({"incentives": {"pool_id": 1}})["running"]
print(f"OK: {left} of 6048000000 still to be emitted, {len(running)} program running")
