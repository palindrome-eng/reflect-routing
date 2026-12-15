# reflect-routing

Aggregator routing integrations for the Reflect protocol on Solana, built on [`reflect-sdk`](https://crates.io/crates/reflect-sdk).

## Workspace Layout

One shared venue crate (`core`) plus one thin adapter crate per `(aggregator, product)` cell:

| Crate | Path | Role |
|---|---|---|
| `reflect-routing-core` | `core/` | Shared account plumbing, discovery, clock-cached settlement (`Settled<K>`), marginal pricing, and `reflect-sdk` delegation for every product venue (`LendingVenue`, `BondVenue`, `RlpVenue`, `WhitelabelVenue`, `TrancherVenue`). |
| `reflect-jupiter-common` | `jupiter/common/` | Vendored Jupiter `Amm` trait (`jupiter-amm-interface` v0.6.1 shape on Solana 2.2) and unified `Swap` enum. |
| `reflect-jupiter-{lending,bonds,rlp,whitelabel,trancher}` | `jupiter/<product>/` | Thin Jupiter `Amm` shims over `reflect-routing-core`. |
| `reflect-titan-common` | `titan/common/` | Vendored Titan `TradingVenue` contract, bounds search, `swap_route_v3` leg builder, and LiteSVM parity harness. |
| `reflect-titan-{lending,bonds,rlp,whitelabel,trancher}` | `titan/<product>/` | Thin Titan `TradingVenue` shims over `reflect-routing-core`. |
| `reflect-titan-router` | `titan/program/` | Anchor 0.31 `titan-v3-venue-template` route program with Reflect venue CPI adapters under `TitanPda` custody. |

![Reflect Flow](image.png)

## Listing Contracts

The Jupiter and Titan shims in `jupiter/*` and `titan/*` list one market per on-chain state account. The account's owner selects the deployment; each venue re-checks ownership against the fetched bytes.

- **lending** (`jupiter/lending`, `titan/lending`): market is a lending `StrategyController` PDA. Two-round discovery (`[controller, pool_registry]` → full venue set). Routes `deposit ↔ receipt` (`mint_lending` / `redeem_lending`).
- **bonds** (`jupiter/bonds`, `titan/bonds`): market is an index `StrategyController` PDA. Two-round discovery (`[controller, asset_registry, multiocular, token_registry]` → full basket). Routes `asset → receipt` (mint), `receipt → asset` (redeem), and `asset → asset` (swap).
- **rlp** (`jupiter/rlp`, `titan/rlp`): market is a `LiquidityPool` PDA. The lister supplies the pool's asset mints (`params.asset_mints` on Jupiter, `ReflectRlpVenue::new` on Titan) because the pool lists registry indices while `Asset` PDAs are keyed by mint. Every asset must be `Public` and banded (`FLAG_CHAIN_RESOLVED`). Routes are `asset → LP` (deposit) and `asset → asset` (swap when `Action::Swap` is `Role::Public`); `LP → asset` is the two-transaction cooldown withdrawal and never routes. Swap fee (`swap_fee_bps`, after price impact) is reported in the output mint; deposits charge none.
- **whitelabel** (`jupiter/whitelabel`, `titan/whitelabel`): market is a `ProxyState` PDA. Three-round discovery (state → its `Asset` → vault, mints, and oracle legs). The asset must be active and its oracle chain resolved. Routes are `stablecoin ↔ branded` (wrap/unwrap); fee is reported as `0` because the crank folds it into pricing.
- **trancher** (`jupiter/trancher`, `titan/trancher`): market is a `Tower` PDA (one tower = one market). Three-round discovery (`[tower, config]` → tier/exit `Asset`s, receipt mints, custody vaults → oracle legs + bucket mints). Routes public deposits (`underlying → ungated tier receipt`, `TierDeposit` disc 21, fee in input mint) and `RebalanceTier` Mode 2 taker fills (`dst_mint → src_mint`, disc 31, strict ExactIn, best eligible tier by net output, fee in output mint) across both classic SPL Token and Token-2022 mints (with epoch-aware `TransferFeeConfig`). Receipt exits (`receipt → underlying`) are two-transaction with a same-slot ban and never route; pre-live sandbox towers, closing towers, gated tier deposits, active killswitches, open-claim backing tiers, and towers with `FeeKind::TierDeposit > 0` are gated out in `TrancherVenue`.

## Development & Verification

```bash
# Run workspace unit + LiteSVM parity tests (offline, over committed mainnet fixtures)
cargo test --workspace

# Rebuild the Titan route program SBF binary
cargo build-sbf --manifest-path titan/program/Cargo.toml
```

All parity suites run hermetically against committed program dumps and account snapshots under `titan/<product>/tests/fixtures/`.
