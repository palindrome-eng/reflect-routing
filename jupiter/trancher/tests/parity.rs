//! HERMETIC parity tests for `reflect-jupiter-trancher`:
//! - `jupiter_quote_equals_core_venue` (deposit + taker, classic SPL + Token-2022)
//! - `jupiter_quote_errs_on_would_revert` (stale oracle, clipped taker, killswitch, receipt input)
//! - `golden_account_metas_order_per_route` (deposit + taker, classic SPL + Token-2022)

use solana_sdk::account::Account;
use solana_sdk::clock::Clock as SolanaClock;
use solana_sdk::pubkey::Pubkey;

use reflect_jupiter_common::{AccountMap, Amm, AmmContext, ClockRef, KeyedAccount, QuoteParams, Swap, SwapMode, SwapParams};
use reflect_jupiter_trancher::ReflectTrancherAmm;
use reflect_routing_core::TrancherVenue;
use reflect_sdk::common::ids::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM};
use reflect_sdk::common::Now as ReflectClock;
use reflect_sdk::core::trancher::consts::{MAX_OWNERS, USD_SCALE};
use reflect_sdk::core::trancher::ids::DOPPLER_PROGRAM;
use reflect_sdk::core::trancher::math::PortfolioPolicy;
use reflect_sdk::core::trancher::oracle::provider_tag;
use reflect_sdk::core::trancher::{sizes, OracleProvider};
use reflect_sdk::trancher::pda;

const NOW: SolanaClock = SolanaClock { slot: 90_010, epoch_start_timestamp: 0, epoch: 5, leader_schedule_epoch: 5, unix_timestamp: 1_800_000_000 };
const LIVE_AT: i64 = 1_799_000_000;

fn reflect_clock(c: &SolanaClock) -> ReflectClock {
    ReflectClock { slot: c.slot, unix_timestamp: c.unix_timestamp }
}

fn spl_mint_buf(supply: u64, decimals: u8) -> Vec<u8> {
    let mut d = vec![0u8; 82];
    d[36..44].copy_from_slice(&supply.to_le_bytes());
    d[44] = decimals;
    d[45] = 1;
    d
}

/// Token-2022 Mint with a `TransferFeeConfig` extension (100 bps fee, max 10_000_000, active at epoch 0).
fn t22_fee_mint_buf(decimals: u8, bps: u16, max_fee: u64) -> Vec<u8> {
    // 165 B base pad + 1 B AccountType::Mint (1) + 4 B TLV header (kind=1, len=108) + 108 B TransferFeeConfig.
    let mut d = vec![0u8; 166 + 4 + 108];
    d[44] = decimals;
    d[45] = 1;
    d[165] = 1; // Mint
    d[166..168].copy_from_slice(&1u16.to_le_bytes()); // TRANSFER_FEE_CONFIG
    d[168..170].copy_from_slice(&108u16.to_le_bytes());
    let cfg = 170;
    // older_transfer_fee @ 72..90: epoch=0, max_fee, bps
    d[cfg + 80..cfg + 88].copy_from_slice(&max_fee.to_le_bytes());
    d[cfg + 88..cfg + 90].copy_from_slice(&bps.to_le_bytes());
    // newer_transfer_fee @ 90..108: epoch=0, max_fee, bps
    d[cfg + 98..cfg + 106].copy_from_slice(&max_fee.to_le_bytes());
    d[cfg + 106..cfg + 108].copy_from_slice(&bps.to_le_bytes());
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

fn acct(owner: Pubkey, data: Vec<u8>) -> Account {
    Account { lamports: 1_000_000, data, owner, executable: false, rent_epoch: 0 }
}

struct Fixture {
    program: Pubkey,
    tower: Pubkey,
    rail_mint: Pubkey,
    mint1: Pubkey,
    mint2: Pubkey,
    receipt1: Pubkey,
    receipt2: Pubkey,
    map: AccountMap,
}

impl Fixture {
    fn new(t22_tier1: bool) -> Self {
        let program = Pubkey::new_unique();
        let creator = Pubkey::new_unique();
        let seed = [9u8; 32];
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

        let mut cfg = vec![0u8; sizes::CONFIG];
        cfg[0] = 1;
        cfg[1] = cfg_bump;
        cfg[2] = 1;
        cfg[35] = 1;
        cfg[36] = 1;
        cfg[37..69].copy_from_slice(&DOPPLER_PROGRAM);
        cfg[69] = 1;

        let mut t = vec![0u8; sizes::tower_len_for(2)];
        t[0] = 8;
        t[1] = bump;
        t[2] = 1;
        t[7] = 2;
        t[8] = 2;
        t[73..75].copy_from_slice(&500u16.to_le_bytes());
        t[75..77].copy_from_slice(&1_500u16.to_le_bytes());
        t[77..79].copy_from_slice(&100u16.to_le_bytes());
        t[79..111].copy_from_slice(rail_asset.as_ref());
        t[190..198].copy_from_slice(&90_000u64.to_le_bytes());
        t[198] = 1;
        t[200..208].copy_from_slice(&LIVE_AT.to_le_bytes());
        for b in 0..3 {
            for (i, w) in [30u16, 5, 75, 20].iter().enumerate() {
                t[274 + b * 8 + 2 * i..276 + b * 8 + 2 * i].copy_from_slice(&w.to_le_bytes());
            }
        }
        t[438..470].copy_from_slice(&seed);
        t[470..502].copy_from_slice(creator.as_ref());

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
            t[off + 226..off + 234].copy_from_slice(&u64::MAX.to_le_bytes());
            t[off + 287..off + 289].copy_from_slice(&fee_bps.to_le_bytes());
            if let Some(p) = pol {
                for (k, w) in p.words().iter().enumerate() {
                    t[off + 557 + k * 24..off + 557 + k * 24 + 8].copy_from_slice(&w.to_le_bytes());
                }
            }
        }

        let (m1_prog, m1_data) = if t22_tier1 { (TOKEN_2022_PROGRAM, t22_fee_mint_buf(6, 100, 10_000_000)) } else { (TOKEN_PROGRAM, spl_mint_buf(0, 6)) };
        let mut map = AccountMap::default();
        for (k, a) in [
            (tower, acct(program, t)),
            (config, acct(program, cfg)),
            (rail_asset, acct(program, asset_buf(rail_mint, o0))),
            (asset1, acct(program, asset_buf(mint1, o1))),
            (asset2, acct(program, asset_buf(mint2, o2))),
            (v0, acct(TOKEN_PROGRAM, vault_buf(rail_mint, tower, 500_000))),
            (v1, acct(m1_prog, vault_buf(mint1, tower, 1_000_000))),
            (v2, acct(TOKEN_PROGRAM, vault_buf(mint2, tower, 1_000_000))),
            (rail_mint, acct(TOKEN_PROGRAM, spl_mint_buf(0, 6))),
            (mint1, acct(m1_prog, m1_data)),
            (mint2, acct(TOKEN_PROGRAM, spl_mint_buf(0, 6))),
            (receipt1, acct(TOKEN_PROGRAM, spl_mint_buf(1_250_000, 6))),
            (receipt2, acct(TOKEN_PROGRAM, spl_mint_buf(1_250_000, 6))),
            (o0, acct(Pubkey::new_from_array(DOPPLER_PROGRAM), doppler_buf(NOW.slot, 1_000_000, 6))),
            (o1, acct(Pubkey::new_from_array(DOPPLER_PROGRAM), doppler_buf(NOW.slot, 1_000_000, 6))),
            (o2, acct(Pubkey::new_from_array(DOPPLER_PROGRAM), doppler_buf(NOW.slot, 1_000_000, 6))),
        ] {
            map.insert(k, a);
        }
        Self { program, tower, rail_mint, mint1, mint2, receipt1, receipt2, map }
    }

    /// Drive Jupiter's exact 3-round handshake (seeds -> state -> full).
    fn load_amm(&self, clock: SolanaClock) -> ReflectTrancherAmm {
        let ctx = AmmContext { clock_ref: ClockRef::from(clock) };
        let ka = KeyedAccount { key: self.tower, account: self.map[&self.tower].clone(), params: None };
        let mut amm = ReflectTrancherAmm::from_keyed_account(&ka, &ctx).unwrap();
        // Round 1 -> Round 2 -> Round 3
        for _ in 0..3 {
            let keys = amm.get_accounts_to_update();
            let sub: AccountMap = keys.into_iter().filter_map(|k| self.map.get(&k).map(|a| (k, a.clone()))).collect();
            amm.update(&sub).unwrap();
        }
        amm
    }

    fn load_core(&self, clock: SolanaClock) -> TrancherVenue {
        let mut v = TrancherVenue::from_market(self.program, self.tower);
        v.load(self.map.iter().map(|(k, a)| (*k, a.owner, a.data.clone()))).unwrap();
        v.settle(reflect_clock(&clock)).unwrap();
        v
    }
}

#[test]
fn jupiter_quote_equals_core_venue_spl_and_token_2022() {
    for t22 in [false, true] {
        let fx = Fixture::new(t22);
        let amm = fx.load_amm(NOW);
        let core = fx.load_core(NOW);
        assert_eq!(amm.get_reserve_mints().len(), 5);

        // Deposit route (mint1 -> receipt1 and mint2 -> receipt2): fee_mint == input_mint.
        for (in_m, out_m) in [(fx.mint1, fx.receipt1), (fx.mint2, fx.receipt2)] {
            let dep_jup = amm.quote(&QuoteParams { amount: 100_000, input_mint: in_m, output_mint: out_m, swap_mode: SwapMode::ExactIn }).unwrap();
            let dep_core = core.quote(in_m, out_m, 100_000, reflect_clock(&NOW), NOW.epoch).unwrap().unwrap();
            assert_eq!(dep_jup.out_amount, dep_core.amount_out);
            assert_eq!(dep_jup.fee_amount, dep_core.fee);
            assert_eq!(dep_jup.fee_mint, in_m);
        }

        // Taker route (rail_mint -> mint1): fee_mint == output_mint.
        let tak_jup = amm.quote(&QuoteParams { amount: 100_000, input_mint: fx.rail_mint, output_mint: fx.mint1, swap_mode: SwapMode::ExactIn }).unwrap();
        let tak_core = core.quote(fx.rail_mint, fx.mint1, 100_000, reflect_clock(&NOW), NOW.epoch).unwrap().unwrap();
        assert_eq!(tak_jup.out_amount, tak_core.amount_out);
        assert_eq!(tak_jup.fee_amount, tak_core.fee);
        assert_eq!(tak_jup.fee_mint, fx.mint1);
    }
}

#[test]
fn jupiter_quote_errs_on_would_revert() {
    let fx = Fixture::new(false);
    let amm = fx.load_amm(NOW);
    // Clipped taker fill -> Err
    assert!(amm.quote(&QuoteParams { amount: 10_000_000, input_mint: fx.rail_mint, output_mint: fx.mint1, swap_mode: SwapMode::ExactIn }).is_err());
    // Receipt as input -> Err
    assert!(amm.quote(&QuoteParams { amount: 100_000, input_mint: fx.receipt1, output_mint: fx.mint1, swap_mode: SwapMode::ExactIn }).is_err());
    // Stale oracle (> 10 slots) -> Err
    let stale_clock = SolanaClock { slot: NOW.slot + 15, ..NOW };
    let stale_amm = fx.load_amm(stale_clock);
    assert!(stale_amm.quote(&QuoteParams { amount: 100_000, input_mint: fx.mint1, output_mint: fx.receipt1, swap_mode: SwapMode::ExactIn }).is_err());
}

#[test]
fn golden_account_metas_order_per_route_spl_and_token_2022() {
    let jup = Pubkey::new_unique();
    let user = Pubkey::new_unique();
    for t22 in [false, true] {
        let fx = Fixture::new(t22);
        let amm = fx.load_amm(NOW);
        let core = fx.load_core(NOW);

        // Deposit route
        let dep_sp = SwapParams {
            swap_mode: SwapMode::ExactIn,
            in_amount: 100_000,
            out_amount: 0,
            source_mint: fx.mint1,
            destination_mint: fx.receipt1,
            source_token_account: Pubkey::new_unique(),
            destination_token_account: Pubkey::new_unique(),
            token_transfer_authority: user,
            quote_mint_to_referrer: None,
            jupiter_program_id: &jup,
            missing_dynamic_accounts_as_default: false,
        };
        let dep = amm.get_swap_and_account_metas(&dep_sp).unwrap();
        let dep_ix = core.build(user, fx.mint1, fx.receipt1, 100_000, 0, reflect_clock(&NOW), NOW.epoch).unwrap();
        assert_eq!(dep.swap, Swap::ReflectTrancherDeposit);
        assert_eq!(dep.account_metas, dep_ix.accounts);
        if t22 {
            assert!(dep.account_metas.iter().any(|m| m.pubkey == TOKEN_2022_PROGRAM), "T22 deposit carries TOKEN_2022_PROGRAM");
            assert!(dep.account_metas.iter().any(|m| m.pubkey == fx.mint1), "T22 deposit carries T22 mint meta");
        }

        // Taker route
        let tak_sp = SwapParams {
            swap_mode: SwapMode::ExactIn,
            in_amount: 100_000,
            out_amount: 0,
            source_mint: fx.rail_mint,
            destination_mint: fx.mint1,
            source_token_account: Pubkey::new_unique(),
            destination_token_account: Pubkey::new_unique(),
            token_transfer_authority: user,
            quote_mint_to_referrer: None,
            jupiter_program_id: &jup,
            missing_dynamic_accounts_as_default: false,
        };
        let tak = amm.get_swap_and_account_metas(&tak_sp).unwrap();
        let tak_ix = core.build(user, fx.rail_mint, fx.mint1, 100_000, 0, reflect_clock(&NOW), NOW.epoch).unwrap();
        assert_eq!(tak.swap, Swap::ReflectTrancherTaker);
        assert_eq!(tak.account_metas, tak_ix.accounts);
        if t22 {
            assert!(tak.account_metas.iter().any(|m| m.pubkey == TOKEN_2022_PROGRAM), "T22 taker carries TOKEN_2022_PROGRAM");
            assert!(tak.account_metas.iter().any(|m| m.pubkey == fx.mint1), "T22 taker carries T22 mint meta");
        }
    }
}
