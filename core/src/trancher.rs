//! Reflect **trancher** routing: one tower = one market (`TrancherVenue`), serving both public
//! deposits (`underlying -> tier receipt`, `TierDeposit` disc 21) and `RebalanceTier` Mode 2
//! taker fills (`dst_mint -> src_mint`, disc 31).
//!
//! Receipt exits (`receipt -> underlying`) are never routed atomically (2-tx with hard same-slot
//! ban and multi-mint basket).
//!
//! All routing gates live here outside `reflect-sdk` (`TowerCore` / `Tower::quote` remain
//! unpoliced pure math for non-routing SDK callers). Every hot `quote()` path is strictly
//! zero-allocation once [`TrancherVenue::settle`] has run.

use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

use reflect_sdk::common::ids::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM};
use reflect_sdk::common::Now;
use reflect_sdk::core::trancher::consts::{MAX_BUCKETS, MAX_TIERS};
use reflect_sdk::core::trancher::{kill, AssetView, ClosePhase, FeeKind, TakerFill, TowerCore, TowerView};
use reflect_sdk::strategy::MintInfo;
use reflect_sdk::trancher::{leg_keys, state_keys, tower_keys, FetchedAccount, Tower};

use crate::{RouteQuote, Settled};

/// Which trancher operation an `(input_mint, output_mint)` pair maps to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrancherRoute {
    /// `underlying -> tier receipt` (`TierDeposit`, disc 21).
    Deposit { tier_number: u8 },
    /// `dst_mint -> src_mint` (`RebalanceTier` Mode 2, disc 31).
    Taker { tier_number: u8, source: usize, destination: usize },
}

#[derive(Clone, Copy)]
struct BucketMeta {
    mint: MintInfo,
}

impl Default for BucketMeta {
    fn default() -> Self {
        Self { mint: MintInfo { pubkey: Pubkey::default(), decimals: 0, token_program: TOKEN_PROGRAM } }
    }
}

#[derive(Clone, Copy)]
struct TierMeta {
    tier_number: u8,
    receipt: MintInfo,
    home: usize,
    gated: bool,
    supply: u64,
}

impl Default for TierMeta {
    fn default() -> Self {
        Self { tier_number: 0, receipt: MintInfo { pubkey: Pubkey::default(), decimals: 0, token_program: TOKEN_PROGRAM }, home: 0, gated: false, supply: 0 }
    }
}

/// One trancher tower presented as a single multi-mint routing venue.
///
/// Load is three-phase:
/// 1. [`seeds`](Self::seeds) -> `[tower, config]`
/// 2. [`state_keys`](Self::state_keys) -> tier `Asset`s, exit `Asset`, receipt mints, custody vaults
/// 3. [`discovery_keys`](Self::discovery_keys) -> seeds + state keys + oracle leg keys + bucket mints
/// -> [`load`](Self::load) -> [`settle`](Self::settle).
#[derive(Clone)]
pub struct TrancherVenue {
    program_id: Pubkey,
    market: Pubkey,
    loaded: Option<Arc<Tower>>,
    core: Settled<TowerCore>,
    buckets: [BucketMeta; MAX_BUCKETS],
    bucket_count: usize,
    tiers: [TierMeta; MAX_TIERS as usize],
    tier_count: usize,
    taker_terms: [[u16; 4]; MAX_BUCKETS],
    open_and_live: bool,
    mint_frozen: bool,
    swap_frozen: bool,
    deposit_upkeep_current: u64,
    deposit_upkeep_pending: Option<(u64, i64)>,
    /// True per tier when a minimal deposit at the settled clock sits in `Band::Free`
    /// (`charge_value == 0`). Stepping from `Band::Free` into `Band::Penalised` applies
    /// `penalty_size` to the entire deposit (a non-monotonic cliff), so quotes cap at the
    /// free-band edge when the tier starts in `Band::Free`, while a tier already in
    /// `Band::Penalised` routes smoothly across its penalised band.
    settled_free_band: [bool; MAX_TIERS as usize],
    mints: Vec<MintInfo>,
}

impl TrancherVenue {
    /// Construct cold from the `Tower` account the aggregator lists: `market` is the tower PDA,
    /// `program_id` is its owning trancher program.
    pub fn from_market(program_id: Pubkey, market: Pubkey) -> Self {
        Self {
            program_id,
            market,
            loaded: None,
            core: Settled::NONE,
            buckets: [BucketMeta::default(); MAX_BUCKETS],
            bucket_count: 0,
            tiers: [TierMeta::default(); MAX_TIERS as usize],
            tier_count: 0,
            taker_terms: [[0; 4]; MAX_BUCKETS],
            open_and_live: false,
            mint_frozen: false,
            swap_frozen: false,
            deposit_upkeep_current: 0,
            deposit_upkeep_pending: None,
            settled_free_band: [false; MAX_TIERS as usize],
            mints: Vec::new(),
        }
    }

    pub fn program_id(&self) -> Pubkey {
        self.program_id
    }

    pub fn market(&self) -> Pubkey {
        self.market
    }

    /// Round 1: `[tower, config]`.
    pub fn seeds(&self) -> Vec<Pubkey> {
        tower_keys(&self.market, &self.program_id).to_vec()
    }

    /// Round 2: every tier `Asset`, the exit `Asset`, every receipt mint, and every custody vault.
    ///
    /// # Errors
    /// If `tower_bytes` is not a valid `Tower`.
    pub fn state_keys(&self, tower_bytes: &[u8]) -> Result<Vec<Pubkey>> {
        let view = TowerView::from_bytes(tower_bytes).map_err(|e| anyhow!("tower: {e:?}"))?;
        state_keys(&view).map_err(|e| anyhow!("state_keys: {e:?}"))
    }

    /// Round 3: full fetch set — `[tower, config]`, all round-2 state keys, all oracle leg keys,
    /// and all custody bucket mint accounts (needed for Token-2022 `TransferFeeConfig` and Titan's
    /// `TokenInfo::new`).
    ///
    /// # Errors
    /// If `tower_bytes` or any required `Asset`/vault account cannot be decoded.
    pub fn discovery_keys(&self, tower_bytes: &[u8], state_accounts: &[(Pubkey, Pubkey, Vec<u8>)]) -> Result<Vec<Pubkey>> {
        let view = TowerView::from_bytes(tower_bytes).map_err(|e| anyhow!("tower: {e:?}"))?;
        let state = state_keys(&view).map_err(|e| anyhow!("state_keys: {e:?}"))?;

        let mut asset_keys = Vec::with_capacity(view.tier_counter() as usize + 1);
        for t in view.tiers() {
            let k = Pubkey::new_from_array(t.asset());
            if !asset_keys.contains(&k) {
                asset_keys.push(k);
            }
        }
        let exit_asset = Pubkey::new_from_array(view.indemnification_asset());
        if !asset_keys.contains(&exit_asset) {
            asset_keys.push(exit_asset);
        }

        let mut asset_views = Vec::with_capacity(asset_keys.len());
        for k in &asset_keys {
            let (_, _, data) = state_accounts.iter().find(|(ak, _, _)| ak == k).with_context(|| format!("asset account {k} missing"))?;
            asset_views.push(AssetView::from_bytes(data).map_err(|e| anyhow!("asset {k}: {e:?}"))?);
        }
        let legs = leg_keys(&asset_views).map_err(|e| anyhow!("leg_keys: {e:?}"))?;

        let custody = view.custody();
        let mut bucket_mints = Vec::with_capacity(custody.buckets());
        for b in 0..custody.buckets() {
            let vault_key = Pubkey::new_from_array(custody.key(b).map_err(|e| anyhow!("custody key {b}: {e:?}"))?);
            let (_, _, data) = state_accounts.iter().find(|(ak, _, _)| *ak == vault_key).with_context(|| format!("vault {vault_key} missing"))?;
            let mint_bytes: [u8; 32] = data.get(0..32).context("vault account too short")?.try_into().expect("32 bytes");
            let mint = Pubkey::new_from_array(mint_bytes);
            if !bucket_mints.contains(&mint) {
                bucket_mints.push(mint);
            }
        }

        let mut keys = self.seeds();
        for k in state.into_iter().chain(legs).chain(bucket_mints) {
            if !keys.contains(&k) {
                keys.push(k);
            }
        }
        Ok(keys)
    }

    /// Ingest the fetched `(key, owner, data)` set: verify ownership, construct `Tower`, and
    /// cache fixed-size metadata for zero-allocation quoting.
    ///
    /// # Errors
    /// If the tower or config is missing, owned by another program, or malformed.
    pub fn load(&mut self, accounts: impl IntoIterator<Item = (Pubkey, Pubkey, Vec<u8>)>) -> Result<()> {
        let fetched: Vec<(Pubkey, Pubkey, Vec<u8>)> = accounts.into_iter().collect();
        let (_, owner, _) = fetched.iter().find(|(k, _, _)| *k == self.market).context("tower account missing")?;
        if *owner != self.program_id {
            bail!("tower owner {owner} is not the trancher program {}", self.program_id);
        }
        let config_key = self.seeds()[1];
        let (_, cfg_owner, _) = fetched.iter().find(|(k, _, _)| *k == config_key).context("config account missing")?;
        if *cfg_owner != self.program_id {
            bail!("config owner {cfg_owner} is not the trancher program {}", self.program_id);
        }

        let bytes = fetched.iter().map(|(k, o, d)| FetchedAccount { key: *k, owner: *o, data: d.clone() }).collect();
        let tower = Tower::from_accounts(self.program_id, self.market, bytes).map_err(|e| anyhow!("from_accounts: {e:?}"))?;

        let header = tower.header().map_err(|e| anyhow!("tower header: {e:?}"))?;
        let config = tower.config().map_err(|e| anyhow!("config: {e:?}"))?;
        let custody = header.custody();
        let bucket_count = custody.buckets();
        let tier_count = header.tier_counter() as usize;
        if !(2..=MAX_TIERS as usize).contains(&tier_count) || bucket_count == 0 || bucket_count > MAX_BUCKETS {
            bail!("invalid tower shape: tiers={tier_count} buckets={bucket_count}");
        }

        let mut buckets = [BucketMeta::default(); MAX_BUCKETS];
        let mut taker_terms = [[0u16; 4]; MAX_BUCKETS];
        for b in 0..bucket_count {
            let vault_key = tower.vault(b).map_err(|e| anyhow!("vault {b}: {e:?}"))?;
            let (_, vault_owner, vault_data) = fetched.iter().find(|(k, _, _)| *k == vault_key).with_context(|| format!("vault {vault_key} missing"))?;
            let mint_bytes: [u8; 32] = vault_data.get(0..32).context("vault too short")?.try_into().expect("32 bytes");
            let mint = Pubkey::new_from_array(mint_bytes);
            let token_program = if *vault_owner == TOKEN_2022_PROGRAM { TOKEN_2022_PROGRAM } else { TOKEN_PROGRAM };
            let (_, _, mint_data) = fetched.iter().find(|(k, _, _)| *k == mint).with_context(|| format!("bucket mint {mint} missing"))?;
            let decimals = *mint_data.get(44).context("bucket mint too short")?;
            buckets[b] = BucketMeta { mint: MintInfo { pubkey: mint, decimals, token_program } };
            taker_terms[b] = header.taker_terms(b).map_err(|e| anyhow!("taker_terms {b}: {e:?}"))?;
        }

        let gated_bits = header.gated();
        let mut tiers = [TierMeta::default(); MAX_TIERS as usize];
        for (idx, tv) in header.tiers().enumerate() {
            let tier_number = tv.sequential_id();
            let receipt_mint = Pubkey::new_from_array(tv.receipt_mint());
            let (supply, r_decimals) = tower.receipt_supply(tier_number).map_err(|e| anyhow!("receipt_supply {tier_number}: {e:?}"))?;
            tiers[idx] = TierMeta {
                tier_number,
                receipt: MintInfo { pubkey: receipt_mint, decimals: r_decimals, token_program: TOKEN_PROGRAM },
                home: tv.home() as usize,
                gated: gated_bits & (1u8 << (tier_number - 1)) != 0,
                supply,
            };
        }

        // Mints exposed to aggregators: all custody bucket mints + ungated tiers' receipt mints
        // (gated receipt mints excluded per Q15; all bucket mints kept for permissionless taker fills).
        let mut mints = Vec::with_capacity(bucket_count + tier_count);
        for b in 0..bucket_count {
            let m = buckets[b].mint;
            if !mints.iter().any(|x: &MintInfo| x.pubkey == m.pubkey) {
                mints.push(m);
            }
        }
        for idx in 0..tier_count {
            if !tiers[idx].gated {
                let r = tiers[idx].receipt;
                if !mints.iter().any(|x: &MintInfo| x.pubkey == r.pubkey) {
                    mints.push(r);
                }
            }
        }

        let cfg_ks = config.killswitch();
        let twr_ks = header.killswitch();
        self.open_and_live = header.close_phase() == Ok(ClosePhase::Open) && header.is_live();
        self.mint_frozen = cfg_ks.is_frozen(kill::MINT) || twr_ks.is_frozen(kill::MINT);
        self.swap_frozen = cfg_ks.is_frozen(kill::SWAP) || twr_ks.is_frozen(kill::SWAP);
        self.deposit_upkeep_current = config.fee(FeeKind::TierDeposit, 0).0;
        self.deposit_upkeep_pending = config.pending_fee(FeeKind::TierDeposit);
        self.buckets = buckets;
        self.bucket_count = bucket_count;
        self.tiers = tiers;
        self.tier_count = tier_count;
        self.taker_terms = taker_terms;
        self.mints = mints;
        self.loaded = Some(Arc::new(tower));
        self.core = Settled::NONE;
        self.settled_free_band = [false; MAX_TIERS as usize];
        Ok(())
    }

    /// The mints this venue exposes (empty until loaded): all custody bucket mints followed by
    /// all ungated tiers' receipt mints.
    pub fn mints(&self) -> Vec<MintInfo> {
        self.mints.clone()
    }

    fn loaded(&self) -> Result<&Tower> {
        self.loaded.as_deref().context("venue not loaded")
    }

    /// Settle the loaded tower at `now`: resolves all oracle chains and settles ledgers once so
    /// every subsequent quote at `now` is zero-allocation pure arithmetic.
    ///
    /// # Errors
    /// If the venue is not loaded.
    pub fn settle(&mut self, now: Now) -> Result<()> {
        let core = self.loaded()?.core(now).ok();
        let mut free_band = [false; MAX_TIERS as usize];
        if let Some(ref c) = core {
            for idx in 0..self.tier_count {
                let t = self.tiers[idx];
                free_band[idx] = self.starts_in_free_band(c, &t);
            }
        }
        self.settled_free_band = free_band;
        self.core.set(now, core);
        Ok(())
    }

    fn starts_in_free_band(&self, core: &TowerCore, tier: &TierMeta) -> bool {
        let probe = if tier.supply == 0 {
            100_000
        } else {
            10u64.pow(self.buckets[tier.home].mint.decimals as u32).max(1_000)
        };
        core.quote_deposit(tier.tier_number, probe, 0).is_ok_and(|q| q.charge_value == 0)
    }

    fn deposit_upkeep_fee(&self, now: i64) -> u64 {
        match self.deposit_upkeep_pending {
            Some((raise, at)) if now >= at => raise,
            _ => self.deposit_upkeep_current,
        }
    }

    fn bucket_of(&self, mint: Pubkey) -> Option<usize> {
        (0..self.bucket_count).find(|&b| self.buckets[b].mint.pubkey == mint)
    }

    fn tier_by_receipt(&self, receipt_mint: Pubkey) -> Option<&TierMeta> {
        (0..self.tier_count).map(|i| &self.tiers[i]).find(|t| t.receipt.pubkey == receipt_mint)
    }

    /// True if `mint` is any tier's receipt mint (including gated tiers).
    fn is_receipt_mint(&self, mint: Pubkey) -> bool {
        self.tier_by_receipt(mint).is_some()
    }

    /// Returns `Some(tier_number)` when `(in_mint, out_mint)` is an ungated deposit pair
    /// (`tier.home` bucket mint -> `tier.receipt_mint`).
    pub fn deposit_tier(&self, in_mint: Pubkey, out_mint: Pubkey) -> Option<u8> {
        let t = self.tier_by_receipt(out_mint)?;
        if !t.gated && self.buckets[t.home].mint.pubkey == in_mint { Some(t.tier_number) } else { None }
    }

    /// Evaluate the best eligible taker fill for `(dst_bucket -> src_bucket)` across all tiers
    /// (highest net output after outgoing Token-2022 transfer fee; lowest `tier_number` tie-break).
    fn best_taker_fill(&self, core: &TowerCore, loaded: &Tower, dst: usize, src: usize, amount: u64, epoch: u64) -> Option<(u8, TakerFill, u64)> {
        let in_mint = self.buckets[dst].mint.pubkey;
        let out_mint = self.buckets[src].mint.pubkey;
        let terms = self.taker_terms[src];
        let mut best: Option<(u8, TakerFill, u64)> = None;

        for idx in 0..self.tier_count {
            let t = self.tiers[idx];
            let Ok(ts) = core.tier(t.tier_number) else { continue };
            if ts.backs_claim {
                continue;
            }
            let Ok(fill) = core.taker_fill_net(t.tier_number, src, dst, amount, terms, |gross| loaded.net_received_at(&in_mint, gross, epoch)) else {
                continue;
            };
            // Q4: Strict ExactIn — reject any clipped fill.
            if fill.amount_in != amount {
                continue;
            }
            // Q14: Open-claim guard — when in an open claim, the tier must not lose mark value.
            if core.in_open_claim(t.tier_number) {
                let received = loaded.net_received_at(&in_mint, amount, epoch);
                let Ok(got) = core.marks().value(dst, received as u128) else { continue };
                let Ok(spent) = core.marks().value(src, fill.amount_out as u128) else { continue };
                if got < spent {
                    continue;
                }
            }
            // Q6: Realized taker output net of outgoing Token-2022 transfer fee.
            let net_out = loaded.net_received_at(&out_mint, fill.amount_out, epoch);
            if net_out == 0 {
                continue;
            }
            if best.is_none_or(|(_, _, b_out)| net_out > b_out) {
                best = Some((t.tier_number, fill, net_out));
            }
        }
        best
    }

    /// Classify `(in_mint, out_mint)` at `(amount, clock, epoch)`.
    ///
    /// # Errors
    /// If the venue is not loaded, `in_mint` is a receipt mint (2-tx exit), `in_mint == out_mint`,
    /// the pair does not belong to this tower, or no tier offers a valid taker fill at `amount`.
    pub fn route(&self, in_mint: Pubkey, out_mint: Pubkey, amount: u64, clock: Now, epoch: u64) -> Result<TrancherRoute> {
        let loaded = self.loaded()?;
        if in_mint == out_mint {
            bail!("input and output mints must differ");
        }
        if self.is_receipt_mint(in_mint) {
            bail!("trancher receipt exits are 2-tx async and not routable");
        }
        if let Some(t) = self.tier_by_receipt(out_mint) {
            if t.gated {
                bail!("tier {} is gated and not publicly routable", t.tier_number);
            }
            if self.buckets[t.home].mint.pubkey != in_mint {
                bail!("mint {in_mint} is not tier {}'s underlying mint", t.tier_number);
            }
            return Ok(TrancherRoute::Deposit { tier_number: t.tier_number });
        }
        let dst = self.bucket_of(in_mint).with_context(|| format!("input mint {in_mint} is not in this tower"))?;
        let src = self.bucket_of(out_mint).with_context(|| format!("output mint {out_mint} is not in this tower"))?;
        let core = self.core.at(clock, || loaded.core(clock).ok()).context("tower did not settle at this clock")?;
        let (tier_number, _, _) = self.best_taker_fill(&core, loaded, dst, src, amount, epoch).context("no eligible taker fill for pair at amount")?;
        Ok(TrancherRoute::Taker { tier_number, source: src, destination: dst })
    }

    /// Quote `amount` of `in_mint` into `out_mint`, ExactIn.
    ///
    /// Returns `Ok(None)` when the route is currently gated or would revert on-chain (not live /
    /// sandbox, closing, killswitch, gated tier, `backs_claim`, `FeeKind::TierDeposit > 0`,
    /// `deposit_cap`, stale oracle, clipped taker fill, or `out == 0`).
    /// `amount == 0` returns `Ok(Some(zero))` for any structurally valid pair.
    ///
    /// Strictly zero-allocation when `clock` matches the settled clock.
    ///
    /// # Errors
    /// If the venue is not loaded, `in_mint == out_mint`, `in_mint` is a receipt mint, or either
    /// mint is unknown to this tower.
    pub fn quote(&self, in_mint: Pubkey, out_mint: Pubkey, amount: u64, clock: Now, epoch: u64) -> Result<Option<RouteQuote>> {
        let loaded = self.loaded()?;
        if in_mint == out_mint {
            bail!("input and output mints must differ");
        }
        if self.is_receipt_mint(in_mint) {
            bail!("trancher receipt exits are 2-tx async and not routable");
        }

        // Structurally classify the pair first (zero allocations).
        let deposit_tier = self.tier_by_receipt(out_mint);
        let taker_pair = if let Some(t) = deposit_tier {
            if self.buckets[t.home].mint.pubkey != in_mint {
                bail!("mint {in_mint} is not tier {}'s underlying mint", t.tier_number);
            }
            None
        } else {
            let dst = self.bucket_of(in_mint).with_context(|| format!("input mint {in_mint} is not in this tower"))?;
            let src = self.bucket_of(out_mint).with_context(|| format!("output mint {out_mint} is not in this tower"))?;
            Some((dst, src))
        };

        if amount == 0 {
            return Ok(Some(RouteQuote { amount_out: 0, fee: 0 }));
        }
        // Tower-wide gate: Open + Live (rejects pre-live sandbox and Closing/Closed towers).
        if !self.open_and_live {
            return Ok(None);
        }

        let now = clock.unix_timestamp;
        let Some(core) = self.core.at(clock, || loaded.core(clock).ok()) else {
            return Ok(None);
        };

        if let Some(t) = deposit_tier {
            // Deposit gates (Q5, Q9, Q14).
            if t.gated || self.mint_frozen {
                return Ok(None);
            }
            if self.deposit_upkeep_fee(now) > 0 {
                return Ok(None);
            }
            // Any tier backing an open claim blocks all deposits on the tower.
            for idx in 0..self.tier_count {
                let Ok(ts) = core.tier(self.tiers[idx].tier_number) else { return Ok(None) };
                if ts.backs_claim {
                    return Ok(None);
                }
            }
            let credited = loaded.net_received_at(&in_mint, amount, epoch);
            if credited == 0 {
                return Ok(None);
            }
            let Ok(q) = core.quote_deposit(t.tier_number, credited, 0) else {
                return Ok(None);
            };
            if q.shares == 0 {
                return Ok(None);
            }
            // Prevent crossing the convex kink at `gross_value > booked` (>100% of tier TVL in one
            // swap) when `deposit_fee_bps > 0`, where `fee_first` saturates and marginal price jumps up.
            if t.supply > 0 && q.fee_first < q.fee_value {
                return Ok(None);
            }
            // Prevent crossing the non-monotonic `Band::Free -> Band::Penalised` cliff where
            // `penalty_size` is levied on the entire deposit (output drops for larger input).
            if q.charge_value > 0 {
                let idx = t.tier_number as usize - 1;
                let in_free = match &core {
                    std::borrow::Cow::Borrowed(_) => self.settled_free_band[idx],
                    std::borrow::Cow::Owned(c) => self.starts_in_free_band(c, t),
                };
                if in_free {
                    return Ok(None);
                }
            }
            let Ok(ts) = core.tier(t.tier_number) else { return Ok(None) };
            let cap = ts.deposit_cap.effective(now);
            if t.supply.checked_add(q.minted).is_none_or(|new_supply| new_supply > cap) {
                return Ok(None);
            }
            Ok(Some(RouteQuote { amount_out: q.shares, fee: q.fee_tokens }))
        } else {
            let (dst, src) = taker_pair.expect("classified above");
            // Taker gates (Q4, Q6, Q9, Q14, Q15).
            if self.swap_frozen {
                return Ok(None);
            }
            let Some((_, fill, net_out)) = self.best_taker_fill(&core, loaded, dst, src, amount, epoch) else {
                return Ok(None);
            };
            Ok(Some(RouteQuote { amount_out: net_out, fee: fill.fee }))
        }
    }

    /// Build the `TierDeposit` or `RebalanceTier` Mode 2 instruction for `user`.
    ///
    /// # Errors
    /// If the venue is not loaded, the route is currently gated / unavailable, or building fails.
    #[allow(clippy::too_many_arguments)]
    pub fn build(&self, user: Pubkey, in_mint: Pubkey, out_mint: Pubkey, amount: u64, slippage_bps: u16, clock: Now, epoch: u64) -> Result<Instruction> {
        let loaded = self.loaded()?;
        // Re-check gates via `quote` before building so callers never emit a guaranteed revert.
        if self.quote(in_mint, out_mint, amount, clock, epoch)?.is_none() {
            bail!("trancher route unavailable at amount {amount}");
        }
        if let Some(tier_number) = self.deposit_tier(in_mint, out_mint) {
            let (_, built) = loaded
                .tier_handle(tier_number, user)
                .map_err(|e| anyhow!("tier_handle {tier_number}: {e:?}"))?
                .deposit(amount, slippage_bps, clock)
                .map_err(|e| anyhow!("deposit build: {e:?}"))?;
            Ok(built.instruction)
        } else {
            let dst = self.bucket_of(in_mint).context("unknown input mint")?;
            let src = self.bucket_of(out_mint).context("unknown output mint")?;
            let core = self.core.at(clock, || loaded.core(clock).ok()).context("tower did not settle")?;
            let (_, fill, _) = self.best_taker_fill(&core, loaded, dst, src, amount, epoch).context("no eligible taker fill")?;
            let (_, built) = loaded.taker(user).build_fill(fill, slippage_bps).map_err(|e| anyhow!("taker build_fill: {e:?}"))?;
            Ok(built.instruction)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reflect_sdk::core::trancher::consts::{MAX_OWNERS, USD_SCALE};
    use reflect_sdk::core::trancher::ids::DOPPLER_PROGRAM;
    use reflect_sdk::core::trancher::math::PortfolioPolicy;
    use reflect_sdk::core::trancher::oracle::provider_tag;
    use reflect_sdk::core::trancher::{sizes, OracleProvider};
    use reflect_sdk::trancher::pda;

    const NOW: Now = Now { slot: 90_010, unix_timestamp: 1_800_000_000 };
    const LIVE_AT: i64 = 1_799_000_000;

    fn mint_buf(supply: u64, decimals: u8) -> Vec<u8> {
        let mut d = vec![0u8; 82];
        d[36..44].copy_from_slice(&supply.to_le_bytes());
        d[44] = decimals;
        d[45] = 1;
        d
    }

    fn vault_buf(mint: Pubkey, owner: Pubkey, amount: u64) -> Vec<u8> {
        let mut d = vec![0u8; 165];
        d[0..32].copy_from_slice(mint.as_ref());
        d[32..64].copy_from_slice(owner.as_ref());
        d[64..72].copy_from_slice(&amount.to_le_bytes());
        d[108] = 1;
        d
    }

    fn doppler_buf(slot: u64, price: u64, precision: u8) -> Vec<u8> {
        let mut d = vec![0u8; 17];
        d[0..8].copy_from_slice(&slot.to_le_bytes());
        d[8..16].copy_from_slice(&price.to_le_bytes());
        d[16] = precision;
        d
    }

    fn asset_buf(mint: Pubkey, oracle: Pubkey) -> Vec<u8> {
        let mut d = vec![0u8; sizes::asset_len_for(1)];
        d[0] = 2;
        d[1] = 254;
        d[2..34].copy_from_slice(mint.as_ref());
        d[34] = 6;
        d[35] = 1;
        let mut leg = [0u8; 73];
        leg[0..32].copy_from_slice(oracle.as_ref());
        leg[32..64].copy_from_slice(oracle.as_ref());
        leg[64..68].copy_from_slice(&80u32.to_le_bytes());
        leg[69] = provider_tag(OracleProvider::Doppler);
        d[54..54 + 73].copy_from_slice(&leg);
        d
    }

    struct Synth {
        program: Pubkey,
        tower: Pubkey,
        config: Pubkey,
        rail_mint: Pubkey,
        mint1: Pubkey,
        mint2: Pubkey,
        receipt1: Pubkey,
        receipt2: Pubkey,
        accounts: Vec<(Pubkey, Pubkey, Vec<u8>)>,
    }

    impl Synth {
        fn new() -> Self {
            let program = Pubkey::new_unique();
            let creator = Pubkey::new_unique();
            let seed = [7u8; 32];
            let (tower, bump) = pda::derive_tower(&creator, &seed, &program);
            let (config, cfg_bump) = pda::derive_config(&program);

            let rail_mint = Pubkey::new_unique();
            let mint1 = Pubkey::new_unique();
            let mint2 = Pubkey::new_unique();
            let receipt1 = Pubkey::new_unique();
            let receipt2 = Pubkey::new_unique();

            let (rail_asset, _) = pda::derive_asset(&rail_mint, &program);
            let (asset1, _) = pda::derive_asset(&mint1, &program);
            let (asset2, _) = pda::derive_asset(&mint2, &program);
            let (v0, _) = pda::derive_vault(&tower, &rail_mint, &program);
            let (v1, _) = pda::derive_vault(&tower, &mint1, &program);
            let (v2, _) = pda::derive_vault(&tower, &mint2, &program);
            let (o0, o1, o2) = (Pubkey::new_unique(), Pubkey::new_unique(), Pubkey::new_unique());

            // Config (disc = 1, bump, version = 1, externals_enabled = 1, Doppler active).
            let mut cfg = vec![0u8; sizes::CONFIG];
            cfg[0] = 1;
            cfg[1] = cfg_bump;
            cfg[2] = 1; // version::CONFIG
            cfg[35] = 1; // externals_enabled
            cfg[36] = 1; // external_count
            cfg[37..69].copy_from_slice(&DOPPLER_PROGRAM);
            cfg[69] = 1; // active

            // Live 2-tier tower with tier 1 offering a 50/50 native/exit taker fill.
            let mut t = vec![0u8; sizes::tower_len_for(2)];
            t[0] = 8;
            t[1] = bump;
            t[2] = 1; // is_live
            t[7] = 2; // tiers_supported
            t[8] = 2; // tier_counter
            t[73..75].copy_from_slice(&500u16.to_le_bytes());
            t[75..77].copy_from_slice(&1_500u16.to_le_bytes());
            t[77..79].copy_from_slice(&100u16.to_le_bytes());
            t[79..111].copy_from_slice(rail_asset.as_ref());
            t[190..198].copy_from_slice(&90_000u64.to_le_bytes());
            t[198] = 1; // LastSettle::Complete
            t[200..208].copy_from_slice(&LIVE_AT.to_le_bytes());
            // Default taker terms: 30 bps fee on bucket 1, 5 free, 75 cut, 20 max haircut.
            for b in 0..3 {
                let terms: [u16; 4] = [30, 5, 75, 20];
                for (i, w) in terms.iter().enumerate() {
                    t[274 + b * 8 + 2 * i..276 + b * 8 + 2 * i].copy_from_slice(&w.to_le_bytes());
                }
            }
            t[438..470].copy_from_slice(&seed);
            t[470..502].copy_from_slice(creator.as_ref());

            // Custody grid at 535..1_461: 2 tiers, 3 buckets.
            let mut cust = [0u8; sizes::CUSTODY];
            cust[0] = 2;
            cust[1] = 3;
            let b_off = |b: usize| 2 + b * sizes::CUSTODY_BUCKET;
            for (b, vk) in [v0, v1, v2].into_iter().enumerate() {
                cust[b_off(b)..b_off(b) + 32].copy_from_slice(vk.as_ref());
            }
            let mut set_c = |b: usize, owner: usize, units: u64| {
                let at = b_off(b) + 32 + owner * 16;
                cust[at..at + 8].copy_from_slice(&units.to_le_bytes());
                cust[at + 8..at + 16].copy_from_slice(&units.to_le_bytes());
            };
            let _ = MAX_OWNERS;
            set_c(0, 0, 250_000);
            set_c(0, 1, 250_000);
            set_c(1, 0, 1_000_000);
            set_c(2, 1, 1_000_000);
            t[535..1_461].copy_from_slice(&cust);

            let policy = PortfolioPolicy { native_bps: 5_000, exit_bps: 5_000, allowance_bps: 100, input_cap: u64::MAX, ..PortfolioPolicy::DEFAULT };
            for (idx, (id, asset_k, rcpt_k, home, fee_bps, pol)) in [
                (1u8, asset1, receipt1, 1u8, 30u16, Some(policy)),
                (2u8, asset2, receipt2, 2u8, 0u16, None),
            ]
            .into_iter()
            .enumerate()
            {
                let off = sizes::TOWER_HEADER + idx * sizes::TIER;
                t[off] = id;
                let val = 1_250_000u128 * USD_SCALE / 1_000_000;
                t[off + 1..off + 17].copy_from_slice(&val.to_le_bytes());
                t[off + 33..off + 49].copy_from_slice(&val.to_le_bytes());
                t[off + 49..off + 65].copy_from_slice(&1_000_000_000_000u128.to_le_bytes());
                t[off + 67..off + 69].copy_from_slice(&10_000u16.to_le_bytes());
                t[off + 161..off + 193].copy_from_slice(asset_k.as_ref());
                t[off + 193] = home;
                t[off + 194..off + 226].copy_from_slice(rcpt_k.as_ref());
                t[off + 226..off + 234].copy_from_slice(&u64::MAX.to_le_bytes()); // deposit_cap
                t[off + 287..off + 289].copy_from_slice(&fee_bps.to_le_bytes()); // deposit_fee
                if let Some(p) = pol {
                    for (k, w) in p.words().iter().enumerate() {
                        t[off + 557 + k * 24..off + 557 + k * 24 + 8].copy_from_slice(&w.to_le_bytes());
                    }
                }
            }

            let accounts = vec![
                (tower, program, t),
                (config, program, cfg),
                (rail_asset, program, asset_buf(rail_mint, o0)),
                (asset1, program, asset_buf(mint1, o1)),
                (asset2, program, asset_buf(mint2, o2)),
                (v0, TOKEN_PROGRAM, vault_buf(rail_mint, tower, 500_000)),
                (v1, TOKEN_PROGRAM, vault_buf(mint1, tower, 1_000_000)),
                (v2, TOKEN_PROGRAM, vault_buf(mint2, tower, 1_000_000)),
                (rail_mint, TOKEN_PROGRAM, mint_buf(0, 6)),
                (mint1, TOKEN_PROGRAM, mint_buf(0, 6)),
                (mint2, TOKEN_PROGRAM, mint_buf(0, 6)),
                (receipt1, TOKEN_PROGRAM, mint_buf(1_250_000, 6)),
                (receipt2, TOKEN_PROGRAM, mint_buf(1_250_000, 6)),
                (o0, Pubkey::new_from_array(DOPPLER_PROGRAM), doppler_buf(NOW.slot, 1_000_000, 6)),
                (o1, Pubkey::new_from_array(DOPPLER_PROGRAM), doppler_buf(NOW.slot, 1_000_000, 6)),
                (o2, Pubkey::new_from_array(DOPPLER_PROGRAM), doppler_buf(NOW.slot, 1_000_000, 6)),
            ];
            Self { program, tower, config, rail_mint, mint1, mint2, receipt1, receipt2, accounts }
        }

        fn tower_mut(&mut self) -> &mut Vec<u8> {
            &mut self.accounts.iter_mut().find(|(k, _, _)| *k == self.tower).unwrap().2
        }

        fn config_mut(&mut self) -> &mut Vec<u8> {
            &mut self.accounts.iter_mut().find(|(k, _, _)| *k == self.config).unwrap().2
        }

        fn load_venue(&self) -> TrancherVenue {
            let mut v = TrancherVenue::from_market(self.program, self.tower);
            let t_bytes = &self.accounts[0].2;
            let s_keys = v.state_keys(t_bytes).unwrap();
            let s_accs: Vec<_> = self.accounts.iter().filter(|(k, _, _)| s_keys.contains(k)).cloned().collect();
            let d_keys = v.discovery_keys(t_bytes, &s_accs).unwrap();
            let full: Vec<_> = self.accounts.iter().filter(|(k, _, _)| d_keys.contains(k)).cloned().collect();
            v.load(full).unwrap();
            v.settle(NOW).unwrap();
            v
        }
    }

    #[test]
    fn cold_contract_and_wrong_owner_rejection() {
        let s = Synth::new();
        let mut v = TrancherVenue::from_market(s.program, s.tower);
        assert!(v.mints().is_empty());
        assert_eq!(v.seeds(), vec![s.tower, s.config]);
        assert!(v.quote(s.mint1, s.receipt1, 100, NOW, 0).is_err());

        let mut bad = s.accounts.clone();
        bad[0].1 = Pubkey::new_unique();
        assert!(v.load(bad).is_err());
    }

    #[test]
    fn deposit_and_taker_quote_and_receipt_as_input_rejected() {
        let s = Synth::new();
        let v = s.load_venue();
        assert_eq!(v.mints().len(), 5, "3 buckets + 2 ungated receipts");

        let dep = v.quote(s.mint1, s.receipt1, 100_000, NOW, 0).unwrap().expect("deposit quotes");
        assert!(dep.amount_out > 0 && dep.fee == 300);

        // Taker fill: rail -> mint1 (tier 1 holds $1.00 native, $0.25 exit against 50/50 policy).
        let taker = v.quote(s.rail_mint, s.mint1, 100_000, NOW, 0).unwrap().expect("taker quotes");
        assert!(taker.amount_out > 0 && taker.fee > 0);
        // Q4: Strict ExactIn rejects oversized clipped taker fill.
        assert!(v.quote(s.rail_mint, s.mint1, 10_000_000, NOW, 0).unwrap().is_none(), "clipped taker fill must return None");

        // Receipt as input is always an error (2-tx async exit).
        assert!(v.quote(s.receipt1, s.mint1, 100_000, NOW, 0).is_err());
        assert!(v.route(s.receipt1, s.mint1, 100_000, NOW, 0).is_err());
    }

    #[test]
    fn gated_tier_excludes_receipt_from_mints_but_allows_taker_fill() {
        let mut s = Synth::new();
        // Gate tier 1 (bit 0 of tower byte 396).
        s.tower_mut()[396] = 0b01;
        let v = s.load_venue();
        assert!(!v.mints().iter().any(|m| m.pubkey == s.receipt1), "gated receipt excluded from mints");
        assert!(v.mints().iter().any(|m| m.pubkey == s.mint1), "bucket mint stays in mints");
        assert!(v.mints().iter().any(|m| m.pubkey == s.receipt2), "ungated tier 2 receipt stays");
        assert!(v.quote(s.mint1, s.receipt1, 100_000, NOW, 0).unwrap().is_none(), "gated deposit refused");
        assert!(v.quote(s.rail_mint, s.mint1, 100_000, NOW, 0).unwrap().is_some(), "permissionless taker fill allowed on gated tier");
    }

    #[test]
    fn routing_gates_sandbox_closing_killswitch_upkeep_cap_backs_claim() {
        // 1. Pre-live sandbox tower rejected (Q14): `live_at == 0` -> `!header.is_live()`.
        let mut s = Synth::new();
        s.tower_mut()[200..208].copy_from_slice(&0i64.to_le_bytes());
        let v = s.load_venue();
        assert!(v.quote(s.mint1, s.receipt1, 100_000, NOW, 0).unwrap().is_none());
        assert!(v.quote(s.rail_mint, s.mint1, 100_000, NOW, 0).unwrap().is_none());

        // 2. Closing tower rejected.
        let mut s = Synth::new();
        s.tower_mut()[199] = 1; // ClosePhase::Closing
        let v = s.load_venue();
        assert!(v.quote(s.mint1, s.receipt1, 100_000, NOW, 0).unwrap().is_none());
        assert!(v.quote(s.rail_mint, s.mint1, 100_000, NOW, 0).unwrap().is_none());

        // 3. Config kill::MINT freezes deposits only; kill::SWAP freezes taker only.
        let mut s = Synth::new();
        // Config killswitch at offset 1_129: u16 bitmask (`1 << bit`).
        s.config_mut()[1_129..1_131].copy_from_slice(&(1u16 << kill::MINT).to_le_bytes());
        let v = s.load_venue();
        assert!(v.quote(s.mint1, s.receipt1, 100_000, NOW, 0).unwrap().is_none());
        assert!(v.quote(s.rail_mint, s.mint1, 100_000, NOW, 0).unwrap().is_some());

        let mut s = Synth::new();
        s.config_mut()[1_129..1_131].copy_from_slice(&(1u16 << kill::SWAP).to_le_bytes());
        let v = s.load_venue();
        assert!(v.quote(s.mint1, s.receipt1, 100_000, NOW, 0).unwrap().is_some());
        assert!(v.quote(s.rail_mint, s.mint1, 100_000, NOW, 0).unwrap().is_none());

        // 4. Upkeep FeeKind::TierDeposit > 0 rejects deposits only (Q5).
        let mut s = Synth::new();
        // OFF_UPKEEP = 565, FeeKind::TierDeposit as usize = 3 -> 565 + 30 = 595.
        let off = 565 + FeeKind::TierDeposit as usize * 10;
        s.config_mut()[off..off + 8].copy_from_slice(&1_000u64.to_le_bytes());
        let v = s.load_venue();
        assert!(v.quote(s.mint1, s.receipt1, 100_000, NOW, 0).unwrap().is_none());
        assert!(v.quote(s.rail_mint, s.mint1, 100_000, NOW, 0).unwrap().is_some());

        // 5. Deposit cap exceeded returns None.
        let mut s = Synth::new();
        let cap_off = sizes::TOWER_HEADER + 226;
        s.tower_mut()[cap_off..cap_off + 8].copy_from_slice(&1_260_000u64.to_le_bytes()); // room = 10_000
        let v = s.load_venue();
        assert!(v.quote(s.mint1, s.receipt1, 5_000, NOW, 0).unwrap().is_some());
        assert!(v.quote(s.mint1, s.receipt1, 50_000, NOW, 0).unwrap().is_none());
    }

    #[test]
    fn multi_tier_taker_selects_highest_output_with_lowest_tier_tie_break() {
        let mut s = Synth::new();
        // Make tier 2 share bucket 1 (same underlying mint as tier 1) so BOTH tiers offer rail -> mint1.
        s.tower_mut()[535 + 1] = 2; // custody.buckets = 2 (exit + shared bucket 1)
        let b2_start = 535 + 2 + 2 * sizes::CUSTODY_BUCKET;
        s.tower_mut()[b2_start..b2_start + sizes::CUSTODY_BUCKET].fill(0);
        let t2 = sizes::TOWER_HEADER + sizes::TIER;
        let t1_asset: [u8; 32] = s.tower_mut()[sizes::TOWER_HEADER + 161..sizes::TOWER_HEADER + 193].try_into().unwrap();
        s.tower_mut()[t2 + 161..t2 + 193].copy_from_slice(&t1_asset);
        s.tower_mut()[t2 + 193] = 1; // home = bucket 1
        // Give tier 2 custody in bucket 1 too (and update vault v1 balance to 2_000_000).
        let b1_owner1 = 535 + 2 + sizes::CUSTODY_BUCKET + 32 + 16;
        s.tower_mut()[b1_owner1..b1_owner1 + 8].copy_from_slice(&1_000_000u64.to_le_bytes());
        s.tower_mut()[b1_owner1 + 8..b1_owner1 + 16].copy_from_slice(&1_000_000u64.to_le_bytes());
        let b2_owner1 = 535 + 2 + 2 * sizes::CUSTODY_BUCKET + 32 + 16;
        s.tower_mut()[b2_owner1..b2_owner1 + 16].copy_from_slice(&0u128.to_le_bytes());
        // Update vault v1 balance to 2_000_000 and v2 to 0.
        let (v1, _) = pda::derive_vault(&s.tower, &s.mint1, &s.program);
        let (v2, _) = pda::derive_vault(&s.tower, &s.mint2, &s.program);
        for (k, _, d) in &mut s.accounts {
            if *k == v1 {
                d[64..72].copy_from_slice(&2_000_000u64.to_le_bytes());
            } else if *k == v2 {
                d[64..72].copy_from_slice(&0u64.to_le_bytes());
            }
        }
        // Give tier 2 the same 50/50 policy -> equal quote, so lowest tier_number (tier 1) must win tie-break.
        let pol = PortfolioPolicy { native_bps: 5_000, exit_bps: 5_000, allowance_bps: 100, input_cap: u64::MAX, ..PortfolioPolicy::DEFAULT };
        for (k, w) in pol.words().iter().enumerate() {
            s.tower_mut()[t2 + 557 + k * 24..t2 + 557 + k * 24 + 8].copy_from_slice(&w.to_le_bytes());
        }
        let v = s.load_venue();
        assert_eq!(v.route(s.rail_mint, s.mint1, 50_000, NOW, 0).unwrap(), TrancherRoute::Taker { tier_number: 1, source: 1, destination: 0 });

        // Tightening tier 1's input_cap below 50_000 causes tier 1 to clip, so tier 2 wins.
        let pol_small = PortfolioPolicy { native_bps: 5_000, exit_bps: 5_000, allowance_bps: 100, input_cap: 20_000, ..PortfolioPolicy::DEFAULT };
        for (k, w) in pol_small.words().iter().enumerate() {
            s.tower_mut()[sizes::TOWER_HEADER + 557 + k * 24..sizes::TOWER_HEADER + 557 + k * 24 + 8].copy_from_slice(&w.to_le_bytes());
        }
        let v2 = s.load_venue();
        assert_eq!(v2.route(s.rail_mint, s.mint1, 50_000, NOW, 0).unwrap(), TrancherRoute::Taker { tier_number: 2, source: 1, destination: 0 });
    }
}
