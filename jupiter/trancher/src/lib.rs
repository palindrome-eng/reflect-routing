//! `reflect-jupiter-trancher` — the Reflect trancher multi-asset insurance tower
//! as a Jupiter `Amm`.
//!
//! One tower = one market serving both public deposits (`underlying -> ungated
//! tier receipt`, `Swap::ReflectTrancherDeposit`) and `RebalanceTier` Mode 2
//! taker fills (`dst_mint -> src_mint`, `Swap::ReflectTrancherTaker`).
//! All routing logic and gates live in `reflect-routing-core::TrancherVenue` +
//! `reflect-sdk`.

use std::sync::atomic::Ordering;

use anyhow::{bail, Result};
use solana_sdk::pubkey::Pubkey;

use reflect_jupiter_common::{AccountMap, Amm, AmmContext, ClockRef, KeyedAccount, Quote, QuoteParams, Swap, SwapAndAccountMetas, SwapParams};
use reflect_routing_core::{TrancherRoute, TrancherVenue};
use reflect_sdk::common::Now as ReflectClock;

/// [`TrancherVenue`] presented as a Jupiter market. Three-phase handshake:
/// seeds (`[tower, config]`) -> state accounts (`Asset`s, receipt mints,
/// custody vaults) -> full discovery set (+ oracle legs + bucket mints).
#[derive(Clone)]
pub struct ReflectTrancherAmm {
    venue: TrancherVenue,
    clock_ref: ClockRef,
    tower_data: Option<Vec<u8>>,
    state_accounts: Option<Vec<(Pubkey, Pubkey, Vec<u8>)>>,
}

impl ReflectTrancherAmm {
    fn clock(&self) -> ReflectClock {
        ReflectClock { slot: self.clock_ref.slot.load(Ordering::Relaxed), unix_timestamp: self.clock_ref.unix_timestamp.load(Ordering::Relaxed) }
    }

    fn epoch(&self) -> u64 {
        self.clock_ref.epoch.load(Ordering::Relaxed)
    }
}

impl Amm for ReflectTrancherAmm {
    fn from_keyed_account(ka: &KeyedAccount, ctx: &AmmContext) -> Result<Self> {
        Ok(Self {
            venue: TrancherVenue::from_market(ka.account.owner, ka.key),
            clock_ref: ctx.clock_ref.clone(),
            tower_data: Some(ka.account.data.clone()),
            state_accounts: None,
        })
    }

    fn label(&self) -> String {
        "Reflect".to_string()
    }

    fn program_id(&self) -> Pubkey {
        self.venue.program_id()
    }

    fn key(&self) -> Pubkey {
        self.venue.market()
    }

    fn get_reserve_mints(&self) -> Vec<Pubkey> {
        self.venue.mints().iter().map(|m| m.pubkey).collect()
    }

    fn requires_update_for_reserve_mints(&self) -> bool {
        true
    }

    fn has_dynamic_accounts(&self) -> bool {
        true
    }

    /// Three-phase handshake: cold returns `[tower, config]`; with tower bytes cached,
    /// seeds + state keys; with state accounts cached, the full discovery set.
    fn get_accounts_to_update(&self) -> Vec<Pubkey> {
        let seeds = self.venue.seeds();
        match (&self.tower_data, &self.state_accounts) {
            (Some(tower), Some(state)) => self.venue.discovery_keys(tower, state).unwrap_or_else(|_| seeds.clone()),
            (Some(tower), None) => match self.venue.state_keys(tower) {
                Ok(state_keys) => {
                    let mut out = seeds;
                    for k in state_keys {
                        if !out.contains(&k) {
                            out.push(k);
                        }
                    }
                    out
                },
                Err(_) => seeds,
            },
            (None, _) => seeds,
        }
    }

    fn update(&mut self, m: &AccountMap) -> Result<()> {
        let seeds = self.venue.seeds();
        self.tower_data = m.get(&seeds[0]).map(|a| a.data.clone());
        let Some(tower) = &self.tower_data else {
            return Ok(()); // round 1 pending
        };
        if !m.contains_key(&seeds[1]) {
            return Ok(()); // config seed pending
        }

        let state_keys = self.venue.state_keys(tower)?;
        let mut state_accs = Vec::with_capacity(state_keys.len());
        for k in &state_keys {
            let Some(a) = m.get(k) else {
                self.state_accounts = None;
                return Ok(()); // round 2 pending
            };
            state_accs.push((*k, a.owner, a.data.clone()));
        }
        self.state_accounts = Some(state_accs);

        let keys = self.venue.discovery_keys(tower, self.state_accounts.as_deref().unwrap())?;
        if keys.iter().any(|k| !m.contains_key(k)) {
            return Ok(()); // round 3 pending
        }
        self.venue.load(keys.iter().filter_map(|k| m.get(k).map(|a| (*k, a.owner, a.data.clone()))))?;
        self.venue.settle(self.clock())
    }

    fn quote(&self, p: &QuoteParams) -> Result<Quote> {
        let clock = self.clock();
        let epoch = self.epoch();
        match self.venue.quote(p.input_mint, p.output_mint, p.amount, clock, epoch)? {
            Some(q) => {
                // Q12: deposit fee is in input_mint; taker fill fee is in output_mint.
                let fee_mint = if self.venue.deposit_tier(p.input_mint, p.output_mint).is_some() { p.input_mint } else { p.output_mint };
                Ok(Quote { in_amount: p.amount, out_amount: q.amount_out, fee_amount: q.fee, fee_mint })
            },
            None => bail!("reflect trancher would revert: no route > bad route"),
        }
    }

    fn get_swap_and_account_metas(&self, sp: &SwapParams) -> Result<SwapAndAccountMetas> {
        let clock = self.clock();
        let epoch = self.epoch();
        let route = self.venue.route(sp.source_mint, sp.destination_mint, sp.in_amount, clock, epoch)?;
        let ix = self.venue.build(sp.token_transfer_authority, sp.source_mint, sp.destination_mint, sp.in_amount, 0, clock, epoch)?;
        let swap = match route {
            TrancherRoute::Deposit { .. } => Swap::ReflectTrancherDeposit,
            TrancherRoute::Taker { .. } => Swap::ReflectTrancherTaker,
        };
        Ok(SwapAndAccountMetas { swap, account_metas: ix.accounts })
    }

    fn supports_exact_out(&self) -> bool {
        false
    }

    fn clone_amm(&self) -> Box<dyn Amm + Send + Sync> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reflect_jupiter_common::SwapMode;
    use solana_sdk::account::Account;

    fn keyed(owner: Pubkey) -> KeyedAccount {
        KeyedAccount { key: Pubkey::new_unique(), account: Account { lamports: 1, data: vec![0u8; 8], owner, executable: false, rent_epoch: 0 }, params: None }
    }

    #[test]
    fn cold_amm_contract() {
        let ctx = AmmContext { clock_ref: ClockRef::default() };
        let amm = ReflectTrancherAmm::from_keyed_account(&keyed(Pubkey::new_unique()), &ctx).expect("from_keyed_account");
        assert!(amm.get_reserve_mints().is_empty());
        assert!(amm.requires_update_for_reserve_mints());
        assert!(amm.has_dynamic_accounts());
        assert!(!amm.supports_exact_out());
        assert_eq!(amm.get_accounts_to_update().len(), 2, "[tower, config]");
        assert!(amm.quote(&QuoteParams { amount: 1, input_mint: Pubkey::new_unique(), output_mint: Pubkey::new_unique(), swap_mode: SwapMode::ExactIn }).is_err());
    }
}
