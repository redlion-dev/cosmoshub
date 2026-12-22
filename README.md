# Red Lion on Cosmos Hub

CosmWasm contracts and services that Red Lion builds for Cosmos Hub. This repository was called `liatom`.

| Part | Where | State |
|---|---|---|
| [liATOM](#liatom): liquid staking | `contracts/liatom-hub` | **live**, limited launch |
| [Pools](#pools-lending-and-the-price-oracle) (`redlion-amm`) | `contracts/redlion-amm` | code `885`; replaced by `redlion-amm-v3`, no longer used |
| [Lending](#pools-lending-and-the-price-oracle) (`redlion-lend`) | `contracts/redlion-lend` | code `899`; closed to new business, replaced by `redlion-lend-v2` |
| [Lending with shared collateral](docs/review-lend-v2.md) (`redlion-lend-v2`) | `contracts/redlion-lend-v2` | **live**: code `902`, pool `cosmos1y92d2eqhfdwddhph5dz3n9hv6fgrgn7crp2j838jjxyvvczsn5fsdfx88y` |
| [Fee wrapper for USDC over IBC](docs/review-bridge.md) (`redlion-bridge`) | `contracts/redlion-bridge` | **live**: code `909`, contract `cosmos16e4s2mmvsnck0x4z2ykuznt5h83ylxdpekva9xz4wvx8z8uyuw2sgw2fv8` (0.05% fee) |
| [Concentrated liquidity pools](docs/review-amm-v3.md) (`redlion-amm-v3`) | `contracts/redlion-amm-v3` | **live**: code `934` (0.3.0), contract `cosmos1et5u7egtqtrgq4vlqqzq764h57dpqv9kep7y2u0ne3yqt03uex2s6x8j2e`; liquidity rewards in ATOM, liATOM and USDC |
| [Price oracle](scripts/oracle/README.md) for lending | `scripts/oracle` | running |

## liATOM

Liquid staking for ATOM on Cosmos Hub, as a single CosmWasm contract (`contracts/liatom-hub`).
Deposit ATOM (or already staked ATOM, through LSM share tokens), receive `liATOM` (a tokenfactory denom) whose exchange rate grows with staking rewards (10% fee).
Redemptions run in 4-day epoch batches through the chain's 21-day unbonding; holders can also leave at once as staked ATOM
(LSM share tokens), but there is no instant redeem into liquid ATOM. The contract does not vote.

### Status: live on Cosmos Hub, limited launch

| | |
|---|---|
| Contract | `cosmos13mqp6tqu0pu4eeexshkx3k20hplf6z6z6pfkec3dqhdl73hg45mqmc79z0` |
| Code ID | `937`, built from commit `b9d05d0` of this repository |
| Code checksum (sha256) | `f71f261c5e3b36ba0a4fec426e7a819d63962a1349194157cfe9d690b50cf3f3` |
| Previous codes | `935`, commit `109e22a`, checksum `f5d243fcd9ab2c76b22135370cc4da543dec84a763c6a9caa2cb44a98a58483e` (no emergency sweep of rewards); `880`, commit `5936f0f`, checksum `8e3599b72cb6c95f2e85ae54e338000a45a3d4e611d635c25eb14ca0db54e39e` (a defect in how pending staking rewards were read, fixed in 935, see [docs/audit-log.md](docs/audit-log.md)); `849`, commit `afeb52e`, checksum `cf46886bc47a9a0767e22707375747d62ce7662ed59a37810be25c1ead68e1a5` (no Pack mode, no `migrate`) |
| Token | `factory/cosmos13mqp6tqu0pu4eeexshkx3k20hplf6z6z6pfkec3dqhdl73hg45mqmc79z0/liatom` (liATOM, 6 decimals) |
| Deposit cap | 300 ATOM for the whole pool (raised step by step) |
| Validator set | one validator at launch: Red Lion |

The build is reproducible: check out `b9d05d0`, run `bash scripts/build-wasm.sh` and compare
`sha256sum artifacts/liatom_hub.wasm` with the checksum the chain reports
(`gaiad q wasm code-info 937 -o json | jq -r .checksum`).
The contract at the address above runs the code that the table names as its code ID; see [docs/architecture.md](docs/architecture.md), section 12, for Pack mode and `migrate`.

The code is meant to be reviewed in public with any tools or models: start with [docs/ai-audit.md](docs/ai-audit.md),
results are tracked in [docs/audit-log.md](docs/audit-log.md), reporting rules are in [SECURITY.md](SECURITY.md).

```bash
cargo test --workspace          # unit tests and invariant tests (chain simulator)
bash scripts/build-wasm.sh      # wasm build + cosmwasm-check against Hub capabilities
bash scripts/dev/mutation-check.sh
```

## Pools, lending and the price oracle

**Anyone can instantiate an uploaded code, so treat any contract running code 885, 886, 899, 902, 909 or 934 as not ours
unless its address is listed here:**

- `redlion-amm`, no longer used: `cosmos18r97zyenuxa4jh4yzmh2dgsv2gzprzawfhwzyl6e54fg9k3pym5skkyx8y` (code `885`).
- `redlion-lend`, the ATOM market against liATOM, closed to new business: `cosmos1dqflhg90v0vlp0ndlwg4p7evqtp2rfv9t9gvda0m5765y4j97sqsvr320a` (code `899`).
- `redlion-lend-v2`, the lending pool with shared collateral: `cosmos1y92d2eqhfdwddhph5dz3n9hv6fgrgn7crp2j838jjxyvvczsn5fsdfx88y` (code `902`).
- `redlion-amm-v3`, the pools: `cosmos1et5u7egtqtrgq4vlqqzq764h57dpqv9kep7y2u0ne3yqt03uex2s6x8j2e` (code `934`).
- `redlion-bridge`, the fee wrapper for USDC: `cosmos16e4s2mmvsnck0x4z2ykuznt5h83ylxdpekva9xz4wvx8z8uyuw2sgw2fv8` (code `909`).

- `redlion-amm`: constant product (x*y=k) pools with routes of several hops.
- `redlion-lend`: one code, one market per pair of lent coin and collateral. First: ATOM or injUSDC against liATOM. Any
  other coin can be the collateral of a market of its own. Every market except ATOM against liATOM takes prices signed
  by several instances of the oracle service, all run by Red Lion.

| Code | Code ID | Built from | Checksum (sha256) |
|---|---|---|---|
| `redlion_amm.wasm` | `885` | `33e4f36` | `37dc2a68e35ea3120a410d17e1dccc698a5ba8709fba8e5787eb72babdb51f5c` |
| `redlion_lend.wasm` | `899` | `1f99ba9` | `25b70cc59a4c75fc1eef2494cc1a31ccb890487604d73c7e73e5ba50e2e40277` |
| `redlion_lend_v2.wasm` | `902` | `26ab4a8` | `e2a2d474d8780a8236e4f3dd6b47f325844feaf5aba774c5b56319570e7eb9d7` |
| `redlion_amm_v3.wasm` | `934` | `72b0d8b` | `e167720cde963b636cee9e7e2f877baf2d6e8aa098ad17688efc7291b191b3a8` |
| `redlion_bridge.wasm` | `909` | `dcfb944` | `3e7c684f9e01fb8d39e2b467f034c103beb83490f9ed6f6d4d70679f89c3dc23` |
| `redlion_lend.wasm`, replaced | `886` | `33e4f36` | `9b8e3dc4445b432cd15f0360e98246b59bc3242376a2c5aac387d7d54b9b36e5` |

Review request, assumptions and known limits: [docs/review-amm-lend.md](docs/review-amm-lend.md). They have been
reviewed by AI models; there was no audit by a specialized security firm.

`redlion-lend-v2` is one pool where several coins together are the collateral:
[design, known limits and reviews](docs/review-lend-v2.md).

Design reference: [Stride](https://github.com/Stride-Labs/stride). License: Apache-2.0.

## Documentation

Mostly about liATOM:

[Architecture](docs/architecture.md), [Hub capabilities](docs/hub-capabilities.md),
[review preparation and known limits](docs/audit-prep.md), [AI review guide](docs/ai-audit.md),
[audit log](docs/audit-log.md), [development environment](docs/dev-environment.md), [keeper bot](docs/keeper.md),
[web interface](docs/web.md).
