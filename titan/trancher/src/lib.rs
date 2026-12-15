#![allow(clippy::result_large_err)] // `TradingVenueError` is large; it is used everywhere.

//! `reflect-titan-trancher` — the Reflect trancher multi-asset insurance tower as a
//! Titan [`TradingVenue`](reflect_titan_common::trading_venue::TradingVenue).
//!
//! One tower = one market serving both public deposits (`underlying -> ungated
//! tier receipt`) and `RebalanceTier` Mode 2 taker fills (`dst_mint -> src_mint`).
//! Supports classic SPL Token and Token-2022 mints (with `TransferFeeConfig`).

pub mod reflect;

pub use reflect::ReflectTrancherVenue;
