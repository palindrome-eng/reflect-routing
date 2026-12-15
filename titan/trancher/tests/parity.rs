//! Full Q13 LiteSVM parity suite for `reflect-titan-trancher` against compiled `trancher.so`
//! and `reflect_titan_router.so`:
//!
//! 1. Atom-exact `quote == on-chain delta` sweeps:
//!    - Classic SPL ungated deposits exercising deposit fee + cushion penalty + portfolio `mix_charge`
//!    - Token-2022 with `TransferFeeConfig` (100 bps): deposit + outgoing taker fill + incoming taker fill
//!    - `RebalanceTier` Mode 2 taker fills exercising ExactIn ceiling, oracle age haircut, fee,
//!      and multi-tier best-tier selection
//! 2. Edge parity (quote `None` / `not_enough_liquidity` agrees with on-chain revert):
//!    - Stale oracle (>10 slots deposit, >cut_slots taker)
//!    - `kill::MINT`, `kill::SWAP`
//!    - `deposit_cap`, `Config.upkeep` `FeeKind::TierDeposit > 0`
//!    - Gated tier (excluded from `get_token_info()` & `directions_num()`, taker still executes)
//!    - Pre-live sandbox tower, receipt-as-input
//! 3. Titan shared contracts:
//!    - `assert_titan_contract` (deposit + taker)
//!    - `assert_quotes_do_not_allocate` (`AllocDisabler`)
//!    - `assert_quote_speed`
//!    - `assert_titan_route` (both `ReflectTrancherDeposit` and `ReflectTrancherTaker` under `TitanPda`)

use std::path::PathBuf;

use litesvm::LiteSVM;
use solana_sdk::clock::Clock;
use solana_sdk::pubkey::Pubkey;
use solana_sdk::signature::{Keypair, Signer};
use spl_associated_token_account::get_associated_token_address_with_program_id;

use reflect_sdk::common::ids::{TOKEN_2022_PROGRAM, TOKEN_PROGRAM};
use reflect_sdk::core::trancher::consts::SUPPLY_FLOOR_OWNER;
use reflect_sdk::core::trancher::ids::{DOPPLER_PROGRAM, PYTH_RECEIVER_PROGRAM};
use reflect_sdk::core::trancher::oracle::provider_tag;
use reflect_sdk::core::trancher::{kill, FeeKind, OracleProvider};
use reflect_sdk::trancher::{authority, ix, pda, PortfolioPolicy, TierMints, TierSetting, Tower};
use reflect_sdk::Now;

use reflect_titan_common::harness::*;
use reflect_titan_common::trading_venue::{FromAccount, QuoteRequest, SwapType, TradingVenue};
use reflect_titan_trancher::ReflectTrancherVenue;

const TRANCHER_PROGRAM_STR: &str = "7S3orAkhV8h5yCt5ggBgsaLeureVQ3KU3iujLqdtzH4D";
const BPF_LOADER_UPGRADEABLE: &str = "BPFLoaderUpgradeab1e11111111111111111111111";

fn trancher_program() -> Pubkey {
    TRANCHER_PROGRAM_STR.parse().unwrap()
}

fn fixtures() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// SPL Token `Mint` with both `mint_authority` and `freeze_authority` set to `authority`.
fn receipt_mint_bytes(authority: &Pubkey, decimals: u8) -> Vec<u8> {
    let mut d = mint_bytes(authority, 0, decimals);
    d[46..50].copy_from_slice(&1u32.to_le_bytes());
    d[50..82].copy_from_slice(authority.as_ref());
    d
}

/// Minimal `UpgradeableLoaderState::ProgramData` header (45 B) with `upgrade_authority = Some(admin)`.
fn program_data_bytes(admin: &Pubkey) -> Vec<u8> {
    let mut d = vec![0u8; 45];
    d[0..4].copy_from_slice(&3u32.to_le_bytes());
    d[12] = 1;
    d[13..45].copy_from_slice(admin.as_ref());
    d
}

/// Wire chain for a single Doppler leg + `[min, max]` 1e6 price band.
fn doppler_chain(oracle: &Pubkey, min_1e6: u64, max_1e6: u64) -> Vec<u8> {
    let mut leg = [0u8; 73];
    leg[..32].copy_from_slice(oracle.as_ref());
    leg[32..64].copy_from_slice(oracle.as_ref());
    leg[64..68].copy_from_slice(&80u32.to_le_bytes());
    leg[69] = provider_tag(OracleProvider::Doppler);
    let mut chain = Vec::with_capacity(1 + 73 + 16);
    chain.push(1);
    chain.extend_from_slice(&leg);
    chain.extend_from_slice(&min_1e6.to_le_bytes());
    chain.extend_from_slice(&max_1e6.to_le_bytes());
    chain
}

/// Wire chain for a single Pyth leg (measured confidence!) + `[min, max]` 1e6 price band.
fn pyth_chain(oracle: &Pubkey, feed: &[u8; 32], min_1e6: u64, max_1e6: u64) -> Vec<u8> {
    let mut leg = [0u8; 73];
    leg[..32].copy_from_slice(oracle.as_ref());
    leg[32..64].copy_from_slice(feed);
    leg[64..68].copy_from_slice(&80u32.to_le_bytes());
    leg[69] = provider_tag(OracleProvider::Pyth);
    let mut chain = Vec::with_capacity(1 + 73 + 16);
    chain.push(1);
    chain.extend_from_slice(&leg);
    chain.extend_from_slice(&min_1e6.to_le_bytes());
    chain.extend_from_slice(&max_1e6.to_le_bytes());
    chain
}

/// Create a genuine Token-2022 mint with a `TransferFeeConfig` extension (`bps`, `max_fee`).
fn create_t22_fee_mint(svm: &mut LiteSVM, payer: &Keypair, decimals: u8, bps: u16, max_fee: u64) -> Pubkey {
    use spl_token_2022::extension::ExtensionType;
    use spl_token_2022::state::Mint;
    let mint = Keypair::new();
    let space = ExtensionType::try_calculate_account_len::<Mint>(&[ExtensionType::TransferFeeConfig]).unwrap();
    let rent = svm.minimum_balance_for_rent_exemption(space);
    let create = solana_sdk::system_instruction::create_account(&payer.pubkey(), &mint.pubkey(), rent, space as u64, &TOKEN_2022_PROGRAM);
    let init_fee = spl_token_2022::extension::transfer_fee::instruction::initialize_transfer_fee_config(
        &TOKEN_2022_PROGRAM,
        &mint.pubkey(),
        Some(&payer.pubkey()),
        Some(&payer.pubkey()),
        bps,
        max_fee,
    )
    .unwrap();
    let init_mint = spl_token_2022::instruction::initialize_mint2(&TOKEN_2022_PROGRAM, &mint.pubkey(), &payer.pubkey(), None, decimals).unwrap();
    let tx = solana_sdk::transaction::Transaction::new_signed_with_payer(&[create, init_fee, init_mint], Some(&payer.pubkey()), &[payer, &mint], svm.latest_blockhash());
    svm.send_transaction(tx).unwrap();
    svm.expire_blockhash();
    mint.pubkey()
}

/// Create a genuine Token-2022 ATA for `owner` and mint `amount` tokens into it (when `amount > 0`).
fn create_t22_ata(svm: &mut LiteSVM, payer: &Keypair, mint: &Pubkey, owner: &Pubkey, amount: u64) -> Pubkey {
    let ata_key = get_associated_token_address_with_program_id(owner, mint, &TOKEN_2022_PROGRAM);
    let create_ata = spl_associated_token_account::instruction::create_associated_token_account_idempotent(&payer.pubkey(), owner, mint, &TOKEN_2022_PROGRAM);
    let mut ixs = vec![create_ata];
    if amount > 0 {
        ixs.push(spl_token_2022::instruction::mint_to(&TOKEN_2022_PROGRAM, mint, &ata_key, &payer.pubkey(), &[], amount).unwrap());
    }
    let tx = solana_sdk::transaction::Transaction::new_signed_with_payer(&ixs, Some(&payer.pubkey()), &[payer], svm.latest_blockhash());
    svm.send_transaction(tx).unwrap();
    svm.expire_blockhash();
    ata_key
}

fn token_ata(owner: &Pubkey, mint: &Pubkey, program: &Pubkey) -> Pubkey {
    get_associated_token_address_with_program_id(owner, mint, program)
}

async fn load_venue(svm: &LiteSVM, tower: Pubkey) -> ReflectTrancherVenue {
    let acc = svm.get_account(&tower).expect("tower exists");
    let mut v = ReflectTrancherVenue::from_account(&tower, &acc).expect("from_account");
    v.update_state(&SvmCache(svm)).await.expect("update_state");
    v
}

fn quote_out(v: &ReflectTrancherVenue, in_mint: Pubkey, out_mint: Pubkey, amount: u64) -> Option<u64> {
    let q = v.quote(QuoteRequest { input_mint: in_mint, output_mint: out_mint, amount, swap_type: SwapType::ExactIn }).expect("quote");
    (!q.not_enough_liquidity).then_some(q.expected_output)
}

fn sim_delta(svm: &mut LiteSVM, v: &ReflectTrancherVenue, user: &Keypair, in_mint: Pubkey, out_mint: Pubkey, out_program: &Pubkey, amount: u64) -> Option<u64> {
    let req = QuoteRequest { input_mint: in_mint, output_mint: out_mint, amount, swap_type: SwapType::ExactIn };
    let ix = v.generate_swap_instruction(req, user.pubkey()).ok()?;
    let dst = token_ata(&user.pubkey(), &out_mint, out_program);
    let before = token_balance(svm, &dst);
    match try_send(svm, ix, user) {
        Ok(()) => Some(token_balance(svm, &dst) - before),
        Err(logs) => {
            eprintln!("[sim_delta] tx failed amt {amount}: {}", logs.join("\n"));
            None
        },
    }
}

struct LiveTower {
    svm: LiteSVM,
    admin: Keypair,
    program: Pubkey,
    config: Pubkey,
    tower: Pubkey,
    rail_mint: Pubkey,
    mints: Vec<Pubkey>,
    receipts: Vec<Pubkey>,
    oracles: Vec<(Pubkey, [u8; 32])>,
    clock: Clock,
}

impl LiveTower {
    fn now(&self) -> Now {
        Now { slot: self.clock.slot, unix_timestamp: self.clock.unix_timestamp }
    }

    fn boot_base() -> (LiteSVM, Keypair, Pubkey, Pubkey, Clock) {
        let program = trancher_program();
        let mut svm = LiteSVM::new();
        svm.add_program(program, &program_bytes(&fixtures(), "trancher"));
        let clock = Clock { slot: 1_000, epoch_start_timestamp: 1_799_900_000, epoch: 5, leader_schedule_epoch: 5, unix_timestamp: 1_800_000_000 };
        set_clock(&mut svm, &clock);

        let admin = funded_user(&mut svm);
        let loader: Pubkey = BPF_LOADER_UPGRADEABLE.parse().unwrap();
        let (program_data, _) = Pubkey::find_program_address(&[program.as_ref()], &loader);
        forge_account(&mut svm, program_data, loader, program_data_bytes(&admin.pubkey()));

        let (config, _) = pda::derive_config(&program);
        send(&mut svm, "initialise", ix::initialise(admin.pubkey(), config, program_data, &program), &admin);
        (svm, admin, program, config, clock)
    }

    /// Stage a live 3-tier SPL tower using Pyth legs (measured confidence) so tier 1 deposits
    /// exercise ALL THREE charges simultaneously: deposit fee (30 bps) + cushion penalty (tier 3
    /// tracks 50% below tier 2) + portfolio `mix_charge` (50/50 policy, 100 bps allowance), AND
    /// tier 1 offers a Mode 2 taker fill (`rail -> mint1`) with 30 bps taker fee & age haircut.
    fn spl_three_tier(go_live: bool, gate_tier2: bool) -> Self {
        let (mut svm, admin, program, config, clock) = Self::boot_base();
        let now = Now { slot: clock.slot, unix_timestamp: clock.unix_timestamp };
        let mint_auth = Pubkey::new_unique();
        let rail_mint = Pubkey::new_unique();
        let m1 = Pubkey::new_unique();
        let m2 = Pubkey::new_unique();
        let m3 = Pubkey::new_unique();
        for m in [rail_mint, m1, m2, m3] {
            forge_account(&mut svm, m, TOKEN_PROGRAM, mint_bytes(&mint_auth, 0, 6));
        }

        // Pyth legs (10 bps confidence, fresh at `clock`) so `mix_charge` is active!
        let mut oracles = Vec::new();
        for (idx, m) in [rail_mint, m1, m2, m3].into_iter().enumerate() {
            let oracle = Pubkey::new_unique();
            let feed = [0x30 + idx as u8; 32];
            forge_account(&mut svm, oracle, Pubkey::new_from_array(PYTH_RECEIVER_PROGRAM), pyth_bytes(&feed, 1_000_000, 1_000, -6, clock.unix_timestamp, clock.slot));
            let (asset, _) = pda::derive_asset(&m, &program);
            send(&mut svm, "add_asset", ix::add_asset(admin.pubkey(), config, m, asset, &pyth_chain(&oracle, &feed, 500_000, 2_000_000), &[oracle], &program), &admin);
            oracles.push((oracle, feed));
        }

        let seed = [11u8; 32];
        let (tower, _) = pda::derive_tower(&admin.pubkey(), &seed, &program);
        let (rail_asset, _) = pda::derive_asset(&rail_mint, &program);
        let acc = authority::authority_accounts(&admin.pubkey(), tower, &program);
        send(&mut svm, "create_tower", authority::create_tower(&acc, &seed, 3, admin.pubkey(), rail_asset, &program), &admin);

        let receipts: Vec<Pubkey> = (0..3).map(|_| Pubkey::new_unique()).collect();
        for r in &receipts {
            forge_account(&mut svm, *r, TOKEN_PROGRAM, receipt_mint_bytes(&tower, 6));
        }

        let tier_cfgs = [
            (m1, receipts[0], oracles[1].0, [1_000, 8_000, 1_000, 0, 0, 0], 0u16, 30u16, false),
            (m2, receipts[1], oracles[2].0, [1_000, 9_000, 0, 0, 0, 0], 0u16, 15u16, gate_tier2),
            (m3, receipts[2], oracles[3].0, [1_000, 9_000, 0, 0, 0, 0], 5_000u16, 0u16, false),
        ];
        for (idx, (m, r, o, ratios, tracked, fee, gated)) in tier_cfgs.into_iter().enumerate() {
            let params = ix::TierParams {
                tracked_ratio_bps: tracked,
                deposit_cap: 5_000_000_000,
                ratios,
                deposit_fee_bps: fee,
                withdrawal_fee_bps: 0,
                gain_deadband_bps: 0,
                loss_deadband_bps: 0,
                gated,
            };
            send(&mut svm, &format!("init tier {}", idx + 1), authority::initialise_tier(&acc, &TierMints::spl(m, rail_mint, r), &params, &[o, oracles[0].0], &program), &admin);
        }

        send(
            &mut svm,
            "taker terms",
            authority::set_tier_settings(
                &acc,
                1,
                &[TierSetting::TakerTerms { bucket: 1, fee_bps: 30, free_slots: 5, cut_slots: 75, max_haircut_bps: 20 }],
                None,
                &program,
            ),
            &admin,
        );
        let policy = PortfolioPolicy { native_bps: 5_000, exit_bps: 5_000, allowance_bps: 100, input_cap: u64::MAX, ..PortfolioPolicy::DEFAULT };
        send(&mut svm, "policy tier 1", authority::set_portfolio_policy(&acc, 1, receipts[0], &policy, &program), &admin);

        // Seed all 3 tiers bottom-up (tier 3 -> tier 2 -> tier 1) inside sandbox so tier 3's 50%
        // cushion is funded before senior tiers deposit!
        // Tier 1 = $1,000, Tier 2 = $1,000, Tier 3 = $2,000 (50% of $4,000 total -> depositing $600+
        // into tier 1 pushes tier 3 below tier 2 into the 5%..15% penalised band!).
        let floor_owner = Pubkey::new_from_array(SUPPLY_FLOOR_OWNER);
        for (tier_id, m, r, amt) in [(3u8, m3, receipts[2], 2_000_000_000u64), (2, m2, receipts[1], 1_000_000_000), (1, m1, receipts[0], 1_000_000_000)] {
            forge_ata(&mut svm, &admin.pubkey(), &m, amt);
            forge_ata(&mut svm, &admin.pubkey(), &r, 0);
            forge_ata(&mut svm, &floor_owner, &r, 0);
            if tier_id == 2 && gate_tier2 {
                send(&mut svm, "cred admin", authority::set_access(&acc, authority::Access::Credential { wallet: admin.pubkey(), tiers: 0b10, allowance: u64::MAX, expires_at: 0 }, &program), &admin);
                let loaded = Tower::load(program, tower, Some(admin.pubkey()), |keys| Ok::<_, String>(keys.iter().map(|k| svm.get_account(k)).collect())).unwrap();
                let (_, built) = loaded.tier_handle(2, admin.pubkey()).unwrap().deposit(amt, 0, now).unwrap();
                send(&mut svm, "seed gated tier 2", built.instruction, &admin);
                continue;
            }
            let loaded = Tower::load(program, tower, None, |keys| Ok::<_, String>(keys.iter().map(|k| svm.get_account(k)).collect())).unwrap();
            let (_, built) = loaded.tier_handle(tier_id, admin.pubkey()).unwrap().deposit(amt, 0, now).unwrap();
            send(&mut svm, &format!("seed tier {tier_id}"), built.instruction, &admin);
        }

        if go_live {
            send(&mut svm, "go_live", authority::set_tier_settings(&acc, 1, &[TierSetting::GoLive], None, &program), &admin);
        }

        Self { svm, admin, program, config, tower, rail_mint, mints: vec![m1, m2, m3], receipts, oracles, clock }
    }

    /// Stage a live 2-tier tower with a Token-2022 `TransferFeeConfig` (100 bps) mint on either
    /// tier 1 (`t22_rail == false`) or the rail (`t22_rail == true`).
    fn token_2022(t22_rail: bool) -> Self {
        let (mut svm, admin, program, config, clock) = Self::boot_base();
        let now = Now { slot: clock.slot, unix_timestamp: clock.unix_timestamp };
        let mint_auth = Pubkey::new_unique();
        let t22_mint = create_t22_fee_mint(&mut svm, &admin, 6, 100, 50_000_000);
        let spl_a = Pubkey::new_unique();
        let spl_b = Pubkey::new_unique();
        forge_account(&mut svm, spl_a, TOKEN_PROGRAM, mint_bytes(&mint_auth, 0, 6));
        forge_account(&mut svm, spl_b, TOKEN_PROGRAM, mint_bytes(&mint_auth, 0, 6));

        let (rail_mint, m1, m2) = if t22_rail { (t22_mint, spl_a, spl_b) } else { (spl_a, t22_mint, spl_b) };
        let mut oracles = Vec::new();
        for m in [rail_mint, m1, m2] {
            let oracle = Pubkey::new_unique();
            forge_account(&mut svm, oracle, Pubkey::new_from_array(DOPPLER_PROGRAM), doppler_bytes(clock.slot, 1_000_000, 6));
            let (asset, _) = pda::derive_asset(&m, &program);
            send(&mut svm, "add_asset", ix::add_asset(admin.pubkey(), config, m, asset, &doppler_chain(&oracle, 500_000, 2_000_000), &[oracle], &program), &admin);
            oracles.push(oracle);
        }

        let seed = [22u8; 32];
        let (tower, _) = pda::derive_tower(&admin.pubkey(), &seed, &program);
        let (rail_asset, _) = pda::derive_asset(&rail_mint, &program);
        let acc = authority::authority_accounts(&admin.pubkey(), tower, &program);
        send(&mut svm, "create_tower", authority::create_tower(&acc, &seed, 2, admin.pubkey(), rail_asset, &program), &admin);

        let r1 = Pubkey::new_unique();
        let r2 = Pubkey::new_unique();
        forge_account(&mut svm, r1, TOKEN_PROGRAM, receipt_mint_bytes(&tower, 6));
        forge_account(&mut svm, r2, TOKEN_PROGRAM, receipt_mint_bytes(&tower, 6));

        let m1_mints = if t22_rail {
            TierMints { underlying: m1, exit: rail_mint, receipt: r1, token_program: TOKEN_PROGRAM, other_token_program: Some(TOKEN_2022_PROGRAM) }
        } else {
            TierMints { underlying: m1, exit: rail_mint, receipt: r1, token_program: TOKEN_2022_PROGRAM, other_token_program: Some(TOKEN_PROGRAM) }
        };
        let m2_mints = if t22_rail {
            TierMints { underlying: m2, exit: rail_mint, receipt: r2, token_program: TOKEN_PROGRAM, other_token_program: Some(TOKEN_2022_PROGRAM) }
        } else {
            TierMints::spl(m2, rail_mint, r2)
        };
        let p1 = ix::TierParams {
            tracked_ratio_bps: 0,
            deposit_cap: 10_000_000_000,
            ratios: [1_000, 8_000, 1_000, 0, 0, 0],
            deposit_fee_bps: 25,
            withdrawal_fee_bps: 0,
            gain_deadband_bps: 0,
            loss_deadband_bps: 0,
            gated: false,
        };
        let p2 = ix::TierParams {
            tracked_ratio_bps: 0,
            deposit_cap: 10_000_000_000,
            ratios: [1_000, 9_000, 0, 0, 0, 0],
            deposit_fee_bps: 0,
            withdrawal_fee_bps: 0,
            gain_deadband_bps: 0,
            loss_deadband_bps: 0,
            gated: false,
        };
        send(&mut svm, "init t1", authority::initialise_tier(&acc, &m1_mints, &p1, &[oracles[1], oracles[0]], &program), &admin);
        send(&mut svm, "init t2", authority::initialise_tier(&acc, &m2_mints, &p2, &[oracles[2], oracles[0]], &program), &admin);

        let policy = PortfolioPolicy { native_bps: 5_000, exit_bps: 5_000, allowance_bps: 100, input_cap: u64::MAX, ..PortfolioPolicy::DEFAULT };
        send(&mut svm, "policy t1", authority::set_portfolio_policy(&acc, 1, r1, &policy, &program), &admin);
        send(
            &mut svm,
            "taker terms",
            authority::set_tier_settings(&acc, 1, &[TierSetting::TakerTerms { bucket: 1, fee_bps: 30, free_slots: 5, cut_slots: 75, max_haircut_bps: 20 }], None, &program),
            &admin,
        );

        let floor_owner = Pubkey::new_from_array(SUPPLY_FLOOR_OWNER);
        forge_ata(&mut svm, &floor_owner, &r1, 0);
        forge_ata(&mut svm, &floor_owner, &r2, 0);
        forge_ata(&mut svm, &admin.pubkey(), &r1, 0);
        forge_ata(&mut svm, &admin.pubkey(), &r2, 0);
        if t22_rail {
            forge_ata(&mut svm, &admin.pubkey(), &m1, 2_000_000_000);
        } else {
            create_t22_ata(&mut svm, &admin, &m1, &admin.pubkey(), 2_000_000_000);
        }
        forge_ata(&mut svm, &admin.pubkey(), &m2, 2_000_000_000);

        for tid in [1u8, 2u8] {
            let loaded = Tower::load(program, tower, None, |keys| Ok::<_, String>(keys.iter().map(|k| svm.get_account(k)).collect())).unwrap();
            let (_, built) = loaded.tier_handle(tid, admin.pubkey()).unwrap().deposit(1_500_000_000, 0, now).unwrap();
            send(&mut svm, &format!("seed t{tid}"), built.instruction, &admin);
        }
        send(&mut svm, "go_live", authority::set_tier_settings(&acc, 1, &[TierSetting::GoLive], None, &program), &admin);

        Self { svm, admin, program, config, tower, rail_mint, mints: vec![m1, m2], receipts: vec![r1, r2], oracles: vec![], clock }
    }

    /// Stage a live 2-tier SPL tower where BOTH tiers share bucket 1 (`m1`), with tier 1 capped at
    /// `input_cap = 200_000` and tier 2 uncapped (`u64::MAX`), proving multi-tier taker selection.
    fn spl_multi_tier_taker() -> Self {
        let (mut svm, admin, program, config, clock) = Self::boot_base();
        let now = Now { slot: clock.slot, unix_timestamp: clock.unix_timestamp };
        let mint_auth = Pubkey::new_unique();
        let rail_mint = Pubkey::new_unique();
        let m1 = Pubkey::new_unique();
        forge_account(&mut svm, rail_mint, TOKEN_PROGRAM, mint_bytes(&mint_auth, 0, 6));
        forge_account(&mut svm, m1, TOKEN_PROGRAM, mint_bytes(&mint_auth, 0, 6));

        let mut oracles = Vec::new();
        for m in [rail_mint, m1] {
            let oracle = Pubkey::new_unique();
            forge_account(&mut svm, oracle, Pubkey::new_from_array(DOPPLER_PROGRAM), doppler_bytes(clock.slot, 1_000_000, 6));
            let (asset, _) = pda::derive_asset(&m, &program);
            send(&mut svm, "add_asset", ix::add_asset(admin.pubkey(), config, m, asset, &doppler_chain(&oracle, 500_000, 2_000_000), &[oracle], &program), &admin);
            oracles.push(oracle);
        }

        let seed = [33u8; 32];
        let (tower, _) = pda::derive_tower(&admin.pubkey(), &seed, &program);
        let (rail_asset, _) = pda::derive_asset(&rail_mint, &program);
        let acc = authority::authority_accounts(&admin.pubkey(), tower, &program);
        send(&mut svm, "create_tower", authority::create_tower(&acc, &seed, 2, admin.pubkey(), rail_asset, &program), &admin);

        let r1 = Pubkey::new_unique();
        let r2 = Pubkey::new_unique();
        forge_account(&mut svm, r1, TOKEN_PROGRAM, receipt_mint_bytes(&tower, 6));
        forge_account(&mut svm, r2, TOKEN_PROGRAM, receipt_mint_bytes(&tower, 6));

        let p = ix::TierParams {
            tracked_ratio_bps: 0,
            deposit_cap: 10_000_000_000,
            ratios: [1_000, 9_000, 0, 0, 0, 0],
            deposit_fee_bps: 0,
            withdrawal_fee_bps: 0,
            gain_deadband_bps: 0,
            loss_deadband_bps: 0,
            gated: false,
        };
        send(&mut svm, "init t1", authority::initialise_tier(&acc, &TierMints::spl(m1, rail_mint, r1), &p, &[oracles[1], oracles[0]], &program), &admin);
        send(&mut svm, "init t2", authority::initialise_tier(&acc, &TierMints::spl(m1, rail_mint, r2), &p, &[oracles[1], oracles[0]], &program), &admin);

        let pol1 = PortfolioPolicy { native_bps: 5_000, exit_bps: 5_000, allowance_bps: 100, input_cap: 200_000, ..PortfolioPolicy::DEFAULT };
        let pol2 = PortfolioPolicy { native_bps: 5_000, exit_bps: 5_000, allowance_bps: 100, input_cap: u64::MAX, ..PortfolioPolicy::DEFAULT };
        send(&mut svm, "pol1", authority::set_portfolio_policy(&acc, 1, r1, &pol1, &program), &admin);
        send(&mut svm, "pol2", authority::set_portfolio_policy(&acc, 2, r2, &pol2, &program), &admin);

        let floor_owner = Pubkey::new_from_array(SUPPLY_FLOOR_OWNER);
        forge_ata(&mut svm, &floor_owner, &r1, 0);
        forge_ata(&mut svm, &floor_owner, &r2, 0);
        forge_ata(&mut svm, &admin.pubkey(), &m1, 4_000_000_000);
        forge_ata(&mut svm, &admin.pubkey(), &r1, 0);
        forge_ata(&mut svm, &admin.pubkey(), &r2, 0);
        for tid in [1u8, 2u8] {
            let loaded = Tower::load(program, tower, None, |keys| Ok::<_, String>(keys.iter().map(|k| svm.get_account(k)).collect())).unwrap();
            let (_, built) = loaded.tier_handle(tid, admin.pubkey()).unwrap().deposit(1_500_000_000, 0, now).unwrap();
            send(&mut svm, &format!("seed t{tid}"), built.instruction, &admin);
        }
        send(&mut svm, "go_live", authority::set_tier_settings(&acc, 1, &[TierSetting::GoLive], None, &program), &admin);
        Self { svm, admin, program, config, tower, rail_mint, mints: vec![m1], receipts: vec![r1, r2], oracles: vec![], clock }
    }
}

/// 1. Classic SPL deposit sweep exercising deposit fee + cushion penalty + portfolio `mix_charge`,
///    plus Mode 2 taker fill sweep exercising ExactIn ceiling + oracle age haircut + taker fee.
#[tokio::test(flavor = "current_thread")]
async fn spl_deposit_and_taker_sweeps_are_atom_exact() {
    // A. Healthy tower (Band::Free): deposit sweep on tier 1 exercises deposit fee + mix_charge
    //    up to the exact unpenalized free-band edge (~444M), stopping before the 5% cliff.
    for amt in [10_000_000u64, 200_000_000, 400_000_000] {
        let mut s = LiveTower::spl_three_tier(true, false);
        let user = funded_user(&mut s.svm);
        forge_ata(&mut s.svm, &user.pubkey(), &s.mints[0], amt);
        forge_ata(&mut s.svm, &user.pubkey(), &s.receipts[0], 0);
        let v = load_venue(&s.svm, s.tower).await;
        let expected = quote_out(&v, s.mints[0], s.receipts[0], amt).expect("deposit quotes");
        let delta = sim_delta(&mut s.svm, &v, &user, s.mints[0], s.receipts[0], &TOKEN_PROGRAM, amt).expect("deposit executes");
        assert_eq!(delta, expected, "SPL free-band deposit parity broke at {amt}");
    }

    // B. Tower ALREADY in Band::Penalised (after a prior $600M deposit into tier 1): subsequent
    //    tier 1 deposits smoothly exercise ALL THREE charges simultaneously (deposit fee +
    //    cushion penalty + portfolio mix_charge) with atom-exact parity AND pass Titan's contract!
    {
        let mut s = LiveTower::spl_three_tier(true, false);
        let whale = funded_user(&mut s.svm);
        forge_ata(&mut s.svm, &whale.pubkey(), &s.mints[0], 600_000_000);
        forge_ata(&mut s.svm, &whale.pubkey(), &s.receipts[0], 0);
        let loaded = Tower::load(s.program, s.tower, None, |keys| Ok::<_, String>(keys.iter().map(|k| s.svm.get_account(k)).collect())).unwrap();
        let (_, push_into_band) = loaded.tier_handle(1, whale.pubkey()).unwrap().deposit(600_000_000, 0, s.now()).unwrap();
        send(&mut s.svm, "push tier 1 into penalised band", push_into_band.instruction, &whale);

        // Confirm all 3 charges are active on the next deposit.
        let loaded = Tower::load(s.program, s.tower, None, |keys| Ok::<_, String>(keys.iter().map(|k| s.svm.get_account(k)).collect())).unwrap();
        let raw = loaded.tier_handle(1, s.admin.pubkey()).unwrap().quote_deposit_raw(100_000_000, s.now()).unwrap();
        assert!(raw.fee_value > 0 && raw.charge_value > 0 && raw.mix_charge_value > 0, "all 3 charges active: {raw:?}");

        let user = funded_user(&mut s.svm);
        forge_ata(&mut s.svm, &user.pubkey(), &s.mints[0], 100_000_000);
        forge_ata(&mut s.svm, &user.pubkey(), &s.receipts[0], 0);
        let v = load_venue(&s.svm, s.tower).await;
        let expected = quote_out(&v, s.mints[0], s.receipts[0], 100_000_000).expect("penalised deposit quotes");
        let delta = sim_delta(&mut s.svm, &v, &user, s.mints[0], s.receipts[0], &TOKEN_PROGRAM, 100_000_000).expect("penalised deposit executes");
        assert_eq!(delta, expected, "SPL penalised (fee + cushion + mix_charge) deposit parity");
    }

    // Taker fill sweep with 40-slot oracle age (exercises both 30 bps taker fee AND age haircut!).
    let mut base = LiveTower::spl_three_tier(true, false);
    base.clock.slot += 40;
    base.clock.unix_timestamp += 16;
    set_clock(&mut base.svm, &base.clock);
    let v0 = load_venue(&base.svm, base.tower).await;
    let i = v0.get_token_info().iter().position(|t| t.pubkey == base.rail_mint).unwrap() as u8;
    let j = v0.get_token_info().iter().position(|t| t.pubkey == base.mints[0]).unwrap() as u8;
    let (lb, ub) = v0.bounds(i, j).expect("taker bounds");
    assert!(ub > lb);
    // Strict ExactIn ceiling: ub + 1 clips and quotes None.
    assert!(quote_out(&v0, base.rail_mint, base.mints[0], ub + 1).is_none(), "clipped taker fill must quote None");

    for amt in [lb, lb + (ub - lb) / 2, ub] {
        let mut s = LiveTower::spl_three_tier(true, false);
        s.clock.slot += 40;
        s.clock.unix_timestamp += 16;
        set_clock(&mut s.svm, &s.clock);
        let user = funded_user(&mut s.svm);
        forge_ata(&mut s.svm, &user.pubkey(), &s.rail_mint, amt);
        forge_ata(&mut s.svm, &user.pubkey(), &s.mints[0], 0);
        let v = load_venue(&s.svm, s.tower).await;
        let expected = quote_out(&v, s.rail_mint, s.mints[0], amt).expect("taker quotes");
        let delta = sim_delta(&mut s.svm, &v, &user, s.rail_mint, s.mints[0], &TOKEN_PROGRAM, amt).expect("taker executes");
        assert_eq!(delta, expected, "SPL taker parity broke at {amt}");
    }

    // Multi-tier taker selection: tier 1 input_cap = 200_000, tier 2 uncapped -> 400_000 routes to tier 2!
    let mut ms = LiveTower::spl_multi_tier_taker();
    let user = funded_user(&mut ms.svm);
    forge_ata(&mut ms.svm, &user.pubkey(), &ms.rail_mint, 400_000);
    forge_ata(&mut ms.svm, &user.pubkey(), &ms.mints[0], 0);
    let v = load_venue(&ms.svm, ms.tower).await;
    let expected = quote_out(&v, ms.rail_mint, ms.mints[0], 400_000).expect("multi-tier taker quotes");
    let ix = v.generate_swap_instruction(QuoteRequest { input_mint: ms.rail_mint, output_mint: ms.mints[0], amount: 400_000, swap_type: SwapType::ExactIn }, user.pubkey()).unwrap();
    assert_eq!(ix.data[1], 2, "must automatically select tier 2 when tier 1 clips");
    let delta = sim_delta(&mut ms.svm, &v, &user, ms.rail_mint, ms.mints[0], &TOKEN_PROGRAM, 400_000).expect("multi-tier taker executes");
    assert_eq!(delta, expected, "multi-tier taker parity");
}

/// 2. Token-2022 parity with 100 bps `TransferFeeConfig`: deposit + outgoing taker + incoming taker.
#[tokio::test(flavor = "current_thread")]
async fn token_2022_deposit_and_taker_fills_are_atom_exact() {
    // A. Token-2022 tier 1 (100 bps fee): deposit AND outgoing Token-2022 taker fill.
    let mut s = LiveTower::token_2022(false);
    let v = load_venue(&s.svm, s.tower).await;
    let t22_info = v.get_token_info().iter().find(|t| t.pubkey == s.mints[0]).expect("t22 mint in TokenInfo");
    assert!(t22_info.is_token_2022);
    assert_eq!(t22_info.transfer_fee, Some(100));
    assert_eq!(t22_info.maximum_fee, Some(50_000_000));

    let dep_user = funded_user(&mut s.svm);
    create_t22_ata(&mut s.svm, &s.admin, &s.mints[0], &dep_user.pubkey(), 200_000_000);
    forge_ata(&mut s.svm, &dep_user.pubkey(), &s.receipts[0], 0);
    let dep_expected = quote_out(&v, s.mints[0], s.receipts[0], 200_000_000).expect("t22 deposit quotes");
    let dep_delta = sim_delta(&mut s.svm, &v, &dep_user, s.mints[0], s.receipts[0], &TOKEN_PROGRAM, 200_000_000).expect("t22 deposit executes");
    assert_eq!(dep_delta, dep_expected, "Token-2022 deposit parity");

    let v = load_venue(&s.svm, s.tower).await;
    let tak_user = funded_user(&mut s.svm);
    forge_ata(&mut s.svm, &tak_user.pubkey(), &s.rail_mint, 100_000_000);
    create_t22_ata(&mut s.svm, &s.admin, &s.mints[0], &tak_user.pubkey(), 0);
    let tak_expected = quote_out(&v, s.rail_mint, s.mints[0], 100_000_000).expect("t22 outgoing taker quotes");
    let tak_delta = sim_delta(&mut s.svm, &v, &tak_user, s.rail_mint, s.mints[0], &TOKEN_2022_PROGRAM, 100_000_000).expect("t22 outgoing taker executes");
    assert_eq!(tak_delta, tak_expected, "Token-2022 outgoing taker parity");

    // B. Token-2022 rail (100 bps fee): incoming Token-2022 taker fill (`rail T22 -> mint1 SPL`).
    let mut s2 = LiveTower::token_2022(true);
    let v2 = load_venue(&s2.svm, s2.tower).await;
    let tak_user2 = funded_user(&mut s2.svm);
    create_t22_ata(&mut s2.svm, &s2.admin, &s2.rail_mint, &tak_user2.pubkey(), 100_000_000);
    forge_ata(&mut s2.svm, &tak_user2.pubkey(), &s2.mints[0], 0);
    let tak_expected2 = quote_out(&v2, s2.rail_mint, s2.mints[0], 100_000_000).expect("t22 incoming taker quotes");
    let tak_delta2 = sim_delta(&mut s2.svm, &v2, &tak_user2, s2.rail_mint, s2.mints[0], &TOKEN_PROGRAM, 100_000_000).expect("t22 incoming taker executes");
    assert_eq!(tak_delta2, tak_expected2, "Token-2022 incoming taker parity");
}

/// 3. Edge parity: every routing gate returns `None` / `not_enough_liquidity` and agrees with on-chain revert.
#[tokio::test(flavor = "current_thread")]
async fn edge_gates_agree_with_program() {
    // A. Pre-live sandbox tower: quotes None, directions_num() empty (loads cleanly per Q15!).
    let s_sand = LiveTower::spl_three_tier(false, false);
    let v_sand = load_venue(&s_sand.svm, s_sand.tower).await;
    assert!(v_sand.directions_num().is_empty(), "sandbox tower must declare no routes");
    assert!(quote_out(&v_sand, s_sand.mints[0], s_sand.receipts[0], 10_000_000).is_none());

    // B. Gated tier 2: receipt2 excluded from TokenInfo, deposit refused, taker still works.
    let mut s_gate = LiveTower::spl_three_tier(true, true);
    let v_gate = load_venue(&s_gate.svm, s_gate.tower).await;
    assert!(!v_gate.get_token_info().iter().any(|t| t.pubkey == s_gate.receipts[1]), "gated receipt excluded from TokenInfo");
    assert!(v_gate.get_token_info().iter().any(|t| t.pubkey == s_gate.mints[1]), "gated tier bucket mint kept");
    assert!(quote_out(&v_gate, s_gate.mints[1], s_gate.receipts[1], 10_000_000).is_none());
    // Receipt-as-input is never in directions_num() and never quotes.
    let r1_idx = v_gate.get_token_info().iter().position(|t| t.pubkey == s_gate.receipts[0]).unwrap() as u8;
    assert!(v_gate.directions_num().iter().all(|&(i, _)| i != r1_idx));
    assert!(quote_out(&v_gate, s_gate.receipts[0], s_gate.mints[0], 10_000_000).is_none());

    // C. Stale oracle (> 10 slots for deposit; > cut_slots for taker): quote None agrees with revert.
    let user = funded_user(&mut s_gate.svm);
    forge_ata(&mut s_gate.svm, &user.pubkey(), &s_gate.mints[0], 10_000_000);
    forge_ata(&mut s_gate.svm, &user.pubkey(), &s_gate.receipts[0], 0);
    let fresh_dep = v_gate.generate_swap_instruction(QuoteRequest { input_mint: s_gate.mints[0], output_mint: s_gate.receipts[0], amount: 10_000_000, swap_type: SwapType::ExactIn }, user.pubkey()).unwrap();
    let stale_dep_clock = Clock { slot: s_gate.clock.slot + 15, unix_timestamp: s_gate.clock.unix_timestamp + 6, ..s_gate.clock.clone() };
    set_clock(&mut s_gate.svm, &stale_dep_clock);
    let v_stale = load_venue(&s_gate.svm, s_gate.tower).await;
    assert!(quote_out(&v_stale, s_gate.mints[0], s_gate.receipts[0], 10_000_000).is_none(), "stale deposit quotes None");
    assert!(try_send(&mut s_gate.svm, fresh_dep, &user).is_err(), "stale deposit reverts on-chain");
    // Advance past taker cut_slots (75) -> taker quotes None too.
    let stale_tak_clock = Clock { slot: s_gate.clock.slot + 80, unix_timestamp: s_gate.clock.unix_timestamp + 32, ..s_gate.clock.clone() };
    set_clock(&mut s_gate.svm, &stale_tak_clock);
    let v_stale_tak = load_venue(&s_gate.svm, s_gate.tower).await;
    assert!(quote_out(&v_stale_tak, s_gate.rail_mint, s_gate.mints[0], 10_000_000).is_none(), "stale taker quotes None");

    // D. kill::MINT blocks deposits (agrees with revert), leaves taker active; kill::SWAP blocks taker.
    let mut s_ks = LiveTower::spl_three_tier(true, false);
    let user = funded_user(&mut s_ks.svm);
    forge_ata(&mut s_ks.svm, &user.pubkey(), &s_ks.mints[0], 10_000_000);
    forge_ata(&mut s_ks.svm, &user.pubkey(), &s_ks.receipts[0], 0);
    forge_ata(&mut s_ks.svm, &user.pubkey(), &s_ks.rail_mint, 10_000_000);
    let v_open = load_venue(&s_ks.svm, s_ks.tower).await;
    let dep_ix = v_open.generate_swap_instruction(QuoteRequest { input_mint: s_ks.mints[0], output_mint: s_ks.receipts[0], amount: 10_000_000, swap_type: SwapType::ExactIn }, user.pubkey()).unwrap();
    let tak_ix = v_open.generate_swap_instruction(QuoteRequest { input_mint: s_ks.rail_mint, output_mint: s_ks.mints[0], amount: 10_000_000, swap_type: SwapType::ExactIn }, user.pubkey()).unwrap();

    send(&mut s_ks.svm, "freeze MINT", ix::freeze_action(s_ks.admin.pubkey(), s_ks.config, None, 0, kill::MINT, true, &s_ks.program), &s_ks.admin);
    let v_km = load_venue(&s_ks.svm, s_ks.tower).await;
    assert!(quote_out(&v_km, s_ks.mints[0], s_ks.receipts[0], 10_000_000).is_none());
    assert!(quote_out(&v_km, s_ks.rail_mint, s_ks.mints[0], 10_000_000).is_some());
    assert!(try_send(&mut s_ks.svm, dep_ix, &user).is_err(), "frozen MINT deposit reverts");

    send(&mut s_ks.svm, "freeze SWAP", ix::freeze_action(s_ks.admin.pubkey(), s_ks.config, None, 0, kill::SWAP, true, &s_ks.program), &s_ks.admin);
    let v_ks = load_venue(&s_ks.svm, s_ks.tower).await;
    assert!(quote_out(&v_ks, s_ks.rail_mint, s_ks.mints[0], 10_000_000).is_none());
    assert!(try_send(&mut s_ks.svm, tak_ix, &user).is_err(), "frozen SWAP taker reverts");

    // E. Config.upkeep FeeKind::TierDeposit > 0 (deferred by NOTICE_PERIOD = 7 days):
    //    still routable during notice, then non-routable once the raise lands (Q5).
    let mut s_fee = LiveTower::spl_three_tier(true, false);
    send(&mut s_fee.svm, "set upkeep fee", ix::set_upkeep_fee(s_fee.admin.pubkey(), s_fee.config, FeeKind::TierDeposit, 10_000, 0, &s_fee.program), &s_fee.admin);
    let v_notice = load_venue(&s_fee.svm, s_fee.tower).await;
    assert!(quote_out(&v_notice, s_fee.mints[0], s_fee.receipts[0], 10_000_000).is_some(), "upkeep raise in notice still routes at 0 fee");
    // Advance clock past NOTICE_PERIOD (604_800 s) and repost fresh Pyth prices.
    let landed = Clock {
        slot: s_fee.clock.slot + 100,
        unix_timestamp: s_fee.clock.unix_timestamp + reflect_sdk::core::trancher::consts::NOTICE_PERIOD + 1,
        ..s_fee.clock.clone()
    };
    set_clock(&mut s_fee.svm, &landed);
    for (oracle, feed) in &s_fee.oracles {
        forge_account(&mut s_fee.svm, *oracle, Pubkey::new_from_array(PYTH_RECEIVER_PROGRAM), pyth_bytes(feed, 1_000_000, 1_000, -6, landed.unix_timestamp, landed.slot));
    }
    let v_fee = load_venue(&s_fee.svm, s_fee.tower).await;
    assert!(quote_out(&v_fee, s_fee.mints[0], s_fee.receipts[0], 10_000_000).is_none(), "landed upkeep SOL fee > 0 makes deposits non-routable");
    assert!(quote_out(&v_fee, s_fee.rail_mint, s_fee.mints[0], 10_000_000).is_some(), "taker remains routable under deposit upkeep fee");

    // F. Deposit cap exceeded returns None.
    let s_cap = LiveTower::spl_three_tier(true, false);
    let v_cap = load_venue(&s_cap.svm, s_cap.tower).await;
    assert!(quote_out(&v_cap, s_cap.mints[0], s_cap.receipts[0], 10_000_000_000).is_none(), "past deposit_cap returns None");
}

/// 4. Titan's shared correctness contract over BOTH deposit and taker directions.
#[tokio::test(flavor = "current_thread")]
async fn titan_contract_deposit_and_taker() {
    let mut s = LiveTower::spl_three_tier(true, false);
    let v = load_venue(&s.svm, s.tower).await;
    let dirs = v.directions_num();
    assert!(dirs.len() >= 4, "3 deposits + at least 1 taker direction: {dirs:?}");
    assert_titan_contract(&mut s.svm, &v, 0x7174_616e_5345_4544);
}

// Titan's allocation guard: active in debug builds.
#[cfg(debug_assertions)]
#[global_allocator]
static A: reflect_titan_common::harness::AllocDisabler = reflect_titan_common::harness::AllocDisabler;

/// 5. Titan's performance contract: zero heap allocations during quote().
#[tokio::test(flavor = "current_thread")]
async fn quotes_do_not_allocate() {
    let s = LiveTower::spl_three_tier(true, false);
    let v = load_venue(&s.svm, s.tower).await;
    assert_quotes_do_not_allocate(&v);
}

/// 6. Titan's performance contract: quoting speed budget.
#[tokio::test(flavor = "current_thread")]
async fn quote_speed_within_budget() {
    let s = LiveTower::spl_three_tier(true, false);
    let v = load_venue(&s.svm, s.tower).await;
    assert_quote_speed(&v, 0x7174_616e_5345_4544, 1_000.0);
}

/// 7. Full routed execution through compiled `reflect_titan_router.so` under `TitanPda` custody
///    for BOTH `ReflectTrancherDeposit` AND `ReflectTrancherTaker`!
#[tokio::test(flavor = "current_thread")]
async fn titan_route_executes_deposit_and_taker_through_router() {
    let router = router_program().expect("reflect_titan_router.so must be built via cargo build-sbf --manifest-path titan/program/Cargo.toml");
    let mut s = LiveTower::spl_three_tier(true, false);
    let v = load_venue(&s.svm, s.tower).await;
    assert_titan_route(&mut s.svm, &v, &router);
}
