"""Gas of redlion-amm-v3 on the local test chain (test keys, test tokens). Argument: the wasm file.
With REWARDS=1 every measured pool pays rewards in three coins with eight programs running."""
import json
import os
import re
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


def wait(bcast):
    r = json.loads([x for x in bcast.splitlines() if x.startswith("{")][0])
    assert r["code"] == 0, r["raw_log"]
    for _ in range(30):
        time.sleep(1)
        p = run(["q", "tx", r["txhash"], "-o", "json"], check=False)
        if p.returncode == 0:
            res = json.loads(p.stdout)
            assert res["code"] == 0, res["raw_log"][:600]
            return res
    sys.exit("no tx")


def send(args, who="deployer"):
    return wait(run(["tx", *args, "--from", who, *KEY, "--gas", "auto", "--gas-adjustment", "1.5",
                     "-y", "-o", "json", "--broadcast-mode", "sync"]).stdout)


def attr(res, event, key):
    return [a["value"] for e in res["events"] if e["type"] == event for a in e["attributes"] if a["key"] == key]


def addr(name):
    return run(["keys", "show", name, "-a", "--keyring-backend", "test"]).stdout.strip()


ME = addr("deployer")
TREASURY = addr("alice")


def execute(msg, funds=None):
    args = ["wasm", "execute", CONTRACT, json.dumps(msg)]
    return send(args + (["--amount", funds] if funds else []))


def estimate(msg, funds=None):
    args = ["tx", "wasm", "execute", CONTRACT, json.dumps(msg), "--from", ME, *KEY, "--dry-run"]
    p = run(args + (["--amount", funds] if funds else []), check=False)
    found = re.search(r"gas estimate: (\d+)", p.stderr + p.stdout)
    return int(found.group(1)) if found else (p.stderr or p.stdout).strip().splitlines()[0][:160]


def query(msg):
    return json.loads(run(["q", "wasm", "contract-state", "smart", CONTRACT, json.dumps(msg), "-o", "json"]).stdout)["data"]


code = attr(send(["wasm", "store", sys.argv[1]]), "store_code", "code_id")[0]
init = {"admin": ME, "treasury": TREASURY, "public_creation": False,
        "creation_fee": {"denom": "uatom", "amount": "25000000"},
        "fee_tiers": [{"fee_bps": 30, "tick_spacing": 60}, {"fee_bps": 5, "tick_spacing": 10},
                      {"fee_bps": 100, "tick_spacing": 200}],
        "protocol_share_bps": 1000, "min_position": {"denom": "uatom", "amount": "1"}}
res = send(["wasm", "instantiate", code, json.dumps(init), "--label", f"v3-{int(time.time())}", "--admin", ME])
CONTRACT = attr(res, "instantiate", "_contract_address")[0]

sub = f"usdc{int(time.time())}"
send(["tokenfactory", "create-denom", sub])
USDC = f"factory/{ME}/{sub}"
send(["tokenfactory", "mint", f"100000000000{USDC}"])
for fee in (30, 5, 100):
    execute({"create_pool": {"denom0": "uatom", "denom1": USDC, "fee_bps": fee, "sqrt_price": str(Q96)}})
print("contract", CONTRACT, "code", code)

REWARD_COINS = []


def incentivize(pool_id):
    """The most a pool can carry: three reward coins and eight programs."""
    if not os.environ.get("REWARDS"):
        return
    if not REWARD_COINS:
        for k in range(3):
            name = f"rew{k}x{int(time.time())}"
            send(["tokenfactory", "create-denom", name])
            REWARD_COINS.append(f"factory/{ME}/{name}")
            send(["tokenfactory", "mint", f"100000000000{REWARD_COINS[k]}"])
            execute({"set_reward_denom": {"denom": REWARD_COINS[k], "min_amount": "1"}})
    for i in range(8):
        execute({"add_incentive": {"pool_id": pool_id, "duration_secs": 604800}}, f"1000000000{REWARD_COINS[i % 3]}")
    print(f"pool {pool_id}: 3 reward coins, 8 programs")


for pool_id in (1, 2, 3):
    incentivize(pool_id)


def open_msg(pool, lower, upper):
    return {"open_position": {"pool_id": pool, "lower_tick": lower, "upper_tick": upper, "min0": "0", "min1": "0"}}


U = 200_000
# one range after another below the price, many in one transaction
RANGES, BATCH = 300, 40
for first in range(0, RANGES, BATCH):
    txs = []
    for k in range(first, min(first + BATCH, RANGES)):
        p = run(["tx", "wasm", "execute", CONTRACT, json.dumps(open_msg(1, -60 * (k + 1), -60 * k)), "--amount",
                 f"{U}{USDC}", "--from", ME, *KEY, "--gas", "30000000", "--generate-only"])
        txs.append(json.loads(p.stdout))
    tx = txs[0]
    tx["body"]["messages"] = [m for t in txs for m in t["body"]["messages"]]
    tx["auth_info"]["fee"] = {"amount": [{"denom": "uatom", "amount": "60000000"}], "gas_limit": "30000000",
                              "payer": "", "granter": ""}
    open("unsigned.json", "w").write(json.dumps(tx))
    run(["tx", "sign", "unsigned.json", "--from", "deployer", "--keyring-backend", "test", "--chain-id",
         "liatom-local", "--output-document", "signed.json"])
    res = wait(run(["tx", "broadcast", "signed.json", "-o", "json", "--broadcast-mode", "sync"]).stdout)
    print(f"positions {first}..{min(first + BATCH, RANGES) - 1}: {res['gas_used']} gas in one tx", flush=True)


def amount_for(n):
    need = [U * 1.0001 ** (30 * (2 * k + 1)) for k in range(n)]
    return int((sum(need[:-1]) + need[-1] / 2) / 0.997)


def swap_msg(route):
    return {"swap": {"route": route, "min_out": "0", "receiver": None}}


print("\nswap through N ticks:")
for n in (1, 2, 10, 25, 50, 100, 150, 200, 300):
    print(f"  N={n:<4} {estimate(swap_msg([1]), f'{amount_for(n)}uatom')}")

for n in (100,):
    res = send(["wasm", "execute", CONTRACT, json.dumps(swap_msg([1])), "--amount", f"{amount_for(n)}uatom"])
    pool = query({"pool": {"pool_id": 1}})["pool"]
    print(f"real swap N={n}: gas used {res['gas_used']}, pool tick now {pool['tick']} (expect about {-60 * (n - 1) - 30})")
print("back up through the same ticks:", estimate(swap_msg([1]), f"{U * 98}{USDC}"))

print("\nother operations:")
print("  open, new ticks     ", estimate(open_msg(2, -600, 600), f"1000000uatom,1000000{USDC}"))
print("  open, outermost     ", estimate(open_msg(2, -887270, 887270), f"1000000uatom,1000000{USDC}"))
for pool, width in ((2, 887270), (3, 887200)):
    execute(open_msg(pool, -width, width), f"100000000uatom,100000000{USDC}")
execute(open_msg(2, -600, 600), f"100000000uatom,100000000{USDC}")
mine = query({"positions": {"owner": ME, "start_after": 300, "limit": 10}})
pid = mine[-1]["position_id"]
print("  increase            ", estimate({"increase": {"position_id": pid, "min0": "0", "min1": "0"}},
                                          f"1000000uatom,1000000{USDC}"))
execute(swap_msg([2]), "5000000uatom")
print("  collect             ", estimate({"collect": {"position_id": pid}}))
if os.environ.get("REWARDS"):
    time.sleep(6)
    execute({"collect": {"position_id": pid}})
    print("  claim rewards       ", estimate({"claim_rewards": {}}))
liq = query({"position": {"position_id": pid}})["position"]["liquidity"]
print("  decrease, all       ", estimate({"decrease": {"position_id": pid, "liquidity": liq, "min0": "0", "min1": "0"}}))
print("  swap, one pool      ", estimate(swap_msg([2]), "1000000uatom"))
print("  swap, three pools   ", estimate(swap_msg([2, 3, 1]), "1000000uatom"))

# limit orders: one lot after another above the price, then one swap that fills them all
sub2 = f"usdl{int(time.time())}"
send(["tokenfactory", "create-denom", sub2])
LIMIT = f"factory/{ME}/{sub2}"
send(["tokenfactory", "mint", f"100000000000{LIMIT}"])
execute({"create_pool": {"denom0": "uatom", "denom1": LIMIT, "fee_bps": 30, "sqrt_price": str(Q96)}})
ORDER_POOL = query({"pools": {"limit": 10}})[-1]["pool_id"]
ORDERS = 299
incentivize(ORDER_POOL)


def place_msg(k):
    return {"place_order": {"pool_id": ORDER_POOL, "lower_tick": 60 * k}}


print()
for first in range(1, ORDERS + 1, BATCH):
    txs = []
    for k in range(first, min(first + BATCH, ORDERS + 1)):
        p = run(["tx", "wasm", "execute", CONTRACT, json.dumps(place_msg(k)), "--amount", f"{U}uatom",
                 "--from", ME, *KEY, "--gas", "30000000", "--generate-only"])
        txs.append(json.loads(p.stdout))
    tx = txs[0]
    tx["body"]["messages"] = [m for t in txs for m in t["body"]["messages"]]
    tx["auth_info"]["fee"] = {"amount": [{"denom": "uatom", "amount": "60000000"}], "gas_limit": "30000000",
                              "payer": "", "granter": ""}
    open("unsigned.json", "w").write(json.dumps(tx))
    run(["tx", "sign", "unsigned.json", "--from", "deployer", "--keyring-backend", "test", "--chain-id",
         "liatom-local", "--output-document", "signed.json"])
    res = wait(run(["tx", "broadcast", "signed.json", "-o", "json", "--broadcast-mode", "sync"]).stdout)
    print(f"orders {first}..{min(first + BATCH, ORDERS + 1) - 1}: {res['gas_used']} gas in one tx", flush=True)


def through(n):
    need = [U * 1.0001 ** (60 * k + 30) for k in range(1, n + 1)]
    return int((sum(need[:-1]) + need[-1] * 1.5) / 0.997)


print("\nswap filling N orders:")
for n in (1, 2, 10, 50, 100, 150, 200, 298):
    print(f"  N={n:<4} {estimate(swap_msg([ORDER_POOL]), f'{through(n)}{LIMIT}')}")
res = send(["wasm", "execute", CONTRACT, json.dumps(swap_msg([ORDER_POOL])), "--amount", f"{through(100)}{LIMIT}"])
print(f"real swap filling 100: gas used {res['gas_used']}, lots filled {len(attr(res, 'wasm', 'filled_lot'))}")
first = query({"orders": {"owner": ME, "limit": 30}})
print("  claim 1             ", estimate({"claim_orders": {"order_ids": [first[0]["order_id"]]}}))
print("  claim 30            ", estimate({"claim_orders": {"order_ids": [o["order_id"] for o in first]}}))
last = query({"orders": {"owner": ME, "start_after": ORDERS - 1, "limit": 1}})[0]["order_id"]
print("  cancel              ", estimate({"cancel_order": {"order_id": last}}))
print("  place, new lot      ", estimate(place_msg(400), f"{U}uatom"))
