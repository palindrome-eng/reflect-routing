//! The Reflect trancher multi-asset insurance tower as a Titan [`TradingVenue`].
//!
//! [`ReflectTrancherVenue`] maps [`TrancherVenue`] onto Titan's contract:
//! - `FromAccount` from the tower PDA and its owning trancher program,
//! - three-phase async fetch via [`AccountsCache`] (seeds + Clock -> state accounts ->
//!   full discovery set including oracle legs and bucket mints),
//! - `TokenInfo::new` for every exposed mint (propagating Token-2022 `TransferFeeConfig`
//!   at `clock.epoch`),
//! - dynamic `directions_num()` (only pairs that currently quote; `vec![]` when idle),
//! - strictly zero-allocation `quote()`.

use async_trait::async_trait;
use solana_account::Account;
use solana_instruction::Instruction;
use solana_pubkey::Pubkey;

use reflect_sdk::common::ids::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM};
use reflect_sdk::common::Now;

use reflect_routing_core::{marginal_price, TrancherVenue};

use reflect_titan_common::account_caching::AccountsCache;
use reflect_titan_common::trading_venue::{
    error::TradingVenueError, protocol::PoolProtocol, token_info::TokenInfo, AddressLookupTableTrait, FromAccount, QuoteRequest, QuoteResult, TradingVenue,
};

/// Slippage baked into the built instruction's `min_out` for standalone venue calls.
const SLIPPAGE_BPS: u16 = 50;

/// The Clock sysvar id (`SysvarC1ock11111111111111111111111111111111`).
const CLOCK_SYSVAR: Pubkey = solana_program::sysvar::clock::ID;

fn venue_err<E: core::fmt::Debug>(e: E) -> TradingVenueError {
    TradingVenueError::AmmMethodError(format!("{e:?}").into())
}

/// Extract `Clock.epoch` (u64 LE @ bytes 16..24 of the 40-byte Clock sysvar).
fn clock_epoch(data: &[u8]) -> Result<u64, TradingVenueError> {
    let bytes: [u8; 8] = data.get(16..24).and_then(|s| s.try_into().ok()).ok_or_else(|| TradingVenueError::DeserializationFailed(CLOCK_SYSVAR.into()))?;
    Ok(u64::from_le_bytes(bytes))
}

/// [`TrancherVenue`] presented as a Titan venue.
pub struct ReflectTrancherVenue {
    venue: TrancherVenue,
    clock: Now,
    epoch: u64,
    /// Advisory fetch set surfaced to the framework: seeds before load, full discovery set after.
    keys: Vec<Pubkey>,
    /// All custody bucket mints + all ungated tiers' receipt mints.
    tokens: Vec<TokenInfo>,
    loaded: bool,
}

impl ReflectTrancherVenue {
    pub fn new(program_id: Pubkey, tower: Pubkey) -> Self {
        let venue = TrancherVenue::from_market(program_id, tower);
        let keys = venue.seeds();
        Self { venue, clock: Now { slot: 0, unix_timestamp: 0 }, epoch: 0, keys, tokens: vec![], loaded: false }
    }
}

impl FromAccount for ReflectTrancherVenue {
    fn from_account(pubkey: &Pubkey, account: &Account) -> Result<Self, TradingVenueError> {
        Ok(Self::new(account.owner, *pubkey))
    }
}

#[async_trait]
impl TradingVenue for ReflectTrancherVenue {
    fn initialized(&self) -> bool {
        self.loaded
    }

    fn program_id(&self) -> Pubkey {
        self.venue.program_id()
    }

    fn market_id(&self) -> Pubkey {
        self.venue.market()
    }

    fn program_dependencies(&self) -> Vec<Pubkey> {
        vec![TOKEN_PROGRAM, TOKEN_2022_PROGRAM]
    }

    fn protocol(&self) -> PoolProtocol {
        PoolProtocol::ReflectTrancher
    }

    fn get_token_info(&self) -> &[TokenInfo] {
        &self.tokens
    }

    /// Dynamically declare only pairs that currently have a valid quote (public deposits for
    /// ungated tiers + currently open Mode 2 taker pairs). Returns `vec![]` cleanly when idle.
    fn directions_num(&self) -> Vec<(u8, u8)> {
        if !self.loaded {
            return vec![];
        }
        let n = self.tokens.len();
        let mut dirs = Vec::new();
        for i in 0..n {
            let in_tok = self.tokens[i];
            let unit = 10u64.pow(in_tok.decimals.max(0) as u32);
            // Probe small + whole-unit + first-mint-sized amounts so neither small-cap taker fills
            // nor first-mint tiers are missed.
            let probes = [100u64, unit, 100_000];
            for j in 0..n {
                if i == j {
                    continue;
                }
                let out_mint = self.tokens[j].pubkey;
                let routable = probes.iter().any(|&amt| matches!(self.venue.quote(in_tok.pubkey, out_mint, amt, self.clock, self.epoch), Ok(Some(q)) if q.amount_out > 0));
                if routable {
                    dirs.push((i as u8, j as u8));
                }
            }
        }
        dirs
    }

    fn get_required_pubkeys_for_update(&self) -> Result<Vec<Pubkey>, TradingVenueError> {
        Ok(self.keys.clone())
    }

    async fn update_state(&mut self, cache: &dyn AccountsCache) -> Result<(), TradingVenueError> {
        // Round 1: seeds ([tower, config]) + Clock sysvar.
        let seeds = self.venue.seeds();
        let mut p1 = seeds.clone();
        p1.push(CLOCK_SYSVAR);
        let base = cache.get_accounts(&p1).await?;
        let tower_acc = base[0].as_ref().ok_or_else(|| TradingVenueError::NoAccountFound(seeds[0].into()))?;
        let clock_acc = base[2].as_ref().ok_or_else(|| TradingVenueError::NoAccountFound(CLOCK_SYSVAR.into()))?;
        self.clock = Now::from_sysvar_bytes(&clock_acc.data).map_err(venue_err)?;
        self.epoch = clock_epoch(&clock_acc.data)?;

        // Round 2: tier Assets, exit Asset, receipt mints, custody vaults.
        let state_keys = self.venue.state_keys(&tower_acc.data).map_err(venue_err)?;
        let state_datas = cache.get_accounts(&state_keys).await?;
        let mut state_accounts = Vec::with_capacity(state_keys.len());
        for (k, a) in state_keys.iter().zip(state_datas) {
            let a = a.ok_or_else(|| TradingVenueError::NoAccountFound((*k).into()))?;
            state_accounts.push((*k, a.owner, a.data));
        }

        // Round 3: full discovery set (seeds + state + oracle legs + bucket mints).
        let keys = self.venue.discovery_keys(&tower_acc.data, &state_accounts).map_err(venue_err)?;
        let datas = cache.get_accounts(&keys).await?;
        let mut full_accounts: Vec<(Pubkey, Account)> = Vec::with_capacity(keys.len());
        for (k, a) in keys.iter().zip(datas) {
            if let Some(a) = a {
                full_accounts.push((*k, a));
            }
        }

        self.venue.load(full_accounts.iter().map(|(k, a)| (*k, a.owner, a.data.clone()))).map_err(venue_err)?;
        self.venue.settle(self.clock).map_err(venue_err)?;

        // Build Titan `TokenInfo` via `TokenInfo::new` for every exposed mint so Token-2022
        // `TransferFeeConfig` (bps & max_fee at `self.epoch`) is propagated cleanly.
        let mut tokens = Vec::new();
        for m in self.venue.mints() {
            let (_, mint_acc) = full_accounts.iter().find(|(k, _)| *k == m.pubkey).ok_or_else(|| TradingVenueError::NoAccountFound(m.pubkey.into()))?;
            tokens.push(TokenInfo::new(&m.pubkey, mint_acc, self.epoch)?);
        }

        self.tokens = tokens;
        self.keys = keys;
        self.loaded = true;
        Ok(())
    }

    fn quote(&self, request: QuoteRequest) -> Result<QuoteResult, TradingVenueError> {
        if !self.loaded {
            return Err(TradingVenueError::NotInitialized(self.venue.market().into()));
        }

        let q = |amount: u64| match self.venue.quote(request.input_mint, request.output_mint, amount, self.clock, self.epoch) {
            Ok(Some(q)) => Some(q.amount_out),
            _ => None,
        };
        let expected_output = q(request.amount).unwrap_or(0);
        let probe = 10u64.pow(self.get_token_info().iter().find(|t| t.pubkey == request.input_mint).map_or(0, |t| t.decimals.max(0) as u32));
        let price = marginal_price(q, request.amount, expected_output, probe).or_else(|| marginal_price(q, 0, 0, probe)).unwrap_or(0.0);

        Ok(QuoteResult {
            input_mint: request.input_mint,
            output_mint: request.output_mint,
            amount: request.amount,
            expected_output,
            not_enough_liquidity: expected_output == 0 && request.amount > 0,
            price,
        })
    }

    fn generate_swap_instruction(&self, request: QuoteRequest, user: Pubkey) -> Result<Instruction, TradingVenueError> {
        if !self.loaded {
            return Err(TradingVenueError::NotInitialized(self.venue.market().into()));
        }
        self.venue.build(user, request.input_mint, request.output_mint, request.amount, SLIPPAGE_BPS, self.clock, self.epoch).map_err(venue_err)
    }
}

#[async_trait]
impl AddressLookupTableTrait for ReflectTrancherVenue {
    async fn get_lookup_table_keys(&self, _accounts_cache: Option<&dyn AccountsCache>) -> Result<Vec<Pubkey>, TradingVenueError> {
        Ok(vec![])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use reflect_titan_common::trading_venue::SwapType;

    #[test]
    fn cold_venue_is_uninitialized_and_quote_errors() {
        let market = Pubkey::new_unique();
        let owner = Pubkey::new_unique();
        let acc = Account { lamports: 1, data: vec![0u8; 8], owner, executable: false, rent_epoch: 0 };
        let v = ReflectTrancherVenue::from_account(&market, &acc).unwrap();

        assert!(!v.initialized());
        assert_eq!(v.program_id(), owner);
        assert_eq!(v.market_id(), market);
        assert_eq!(v.protocol(), PoolProtocol::ReflectTrancher);
        assert_eq!(v.program_dependencies(), vec![TOKEN_PROGRAM, TOKEN_2022_PROGRAM]);
        assert!(v.get_token_info().is_empty());
        assert!(v.directions_num().is_empty());
        assert_eq!(v.get_required_pubkeys_for_update().unwrap().len(), 2);

        let req = QuoteRequest { input_mint: Pubkey::new_unique(), output_mint: Pubkey::new_unique(), amount: 1, swap_type: SwapType::ExactIn };
        assert!(matches!(v.quote(req).unwrap_err(), TradingVenueError::NotInitialized(_)));
    }
}
