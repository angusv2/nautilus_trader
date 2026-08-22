// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
// -------------------------------------------------------------------------------------------------

//! Atomic, backtest-only asset reservation value objects.

use indexmap::IndexMap;
use nautilus_core::UnixNanos;
use nautilus_model::{
    identifiers::{AccountId, InstrumentId, StrategyId},
    types::Currency,
};
use rust_decimal::Decimal;

/// State of a simulation asset reservation.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SimulationAssetReservationState {
    /// Inputs are locked and the reservation can be committed or released.
    Pending,
    /// The transaction was committed exactly once.
    Committed,
    /// The inputs were released without applying deltas.
    Released,
}

/// Immutable snapshot of a backtest-only asset reservation.
#[derive(Clone, Debug, PartialEq)]
pub struct SimulationAssetReservation {
    /// Stable caller-provided idempotency key.
    pub transaction_id: String,
    /// Account whose assets are reserved.
    pub account_id: AccountId,
    /// Strategy which owns the reservation and resulting position events.
    pub strategy_id: StrategyId,
    /// Cash amounts locked by currency.
    pub cash: IndexMap<Currency, Decimal>,
    /// Long position quantities locked by instrument.
    pub positions: IndexMap<InstrumentId, Decimal>,
    /// Engine-clock timestamp at creation.
    pub ts_created: UnixNanos,
    /// Current terminal or pending state.
    pub state: SimulationAssetReservationState,
    /// Engine-clock timestamp of the terminal transition.
    pub ts_resolved: Option<UnixNanos>,
    /// Caller-supplied commit or release reason.
    pub reason: Option<String>,
}
