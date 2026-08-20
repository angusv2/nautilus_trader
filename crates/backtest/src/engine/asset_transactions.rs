// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
// -------------------------------------------------------------------------------------------------

use indexmap::IndexMap;
use nautilus_common::msgbus::{self, switchboard};
use nautilus_core::UUID4;
use nautilus_model::{
    enums::{OmsType, PositionAdjustmentType},
    events::{PositionAdjusted, PositionEvent},
    identifiers::{AccountId, InstrumentId, PositionId, StrategyId},
    instruments::Instrument,
    position::Position,
    types::{AccountBalance, Currency, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::BacktestEngine;
use crate::asset_transaction::{SimulationAssetReservation, SimulationAssetReservationState};

impl BacktestEngine {
    /// Reserves cash and long-position inputs atomically for a simulation transaction.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid, unavailable, or differently replayed assets.
    ///
    /// # Panics
    ///
    /// Panics only if validated cache reservation arithmetic violates its internal invariant.
    pub fn reserve_assets(
        &mut self,
        transaction_id: String,
        account_id: AccountId,
        strategy_id: StrategyId,
        cash: IndexMap<Currency, Decimal>,
        positions: IndexMap<InstrumentId, Decimal>,
    ) -> anyhow::Result<SimulationAssetReservation> {
        if let Some(existing) = self.asset_reservations.get(&transaction_id) {
            if existing.account_id == account_id
                && existing.strategy_id == strategy_id
                && existing.cash == cash
                && existing.positions == positions
            {
                return Ok(existing.clone());
            }
            anyhow::bail!("transaction_id {transaction_id} was already used with different assets");
        }
        if transaction_id.is_empty() {
            anyhow::bail!("transaction_id must not be empty");
        }
        if cash.is_empty() && positions.is_empty() {
            anyhow::bail!("reservation must contain at least one asset");
        }
        if cash
            .values()
            .chain(positions.values())
            .any(|amount| amount.is_sign_negative() || amount.is_zero())
        {
            anyhow::bail!("reservation amounts must be positive");
        }
        let venue = account_id.get_issuer();
        let exchange = self
            .venues
            .get(&venue)
            .ok_or_else(|| anyhow::anyhow!("no simulated venue for account {account_id}"))?;
        if self.kernel.cache.borrow().account(&account_id).is_none() {
            exchange.borrow_mut().initialize_account();
        }
        {
            let cache = self.kernel.cache.borrow();
            let account = cache
                .account(&account_id)
                .ok_or_else(|| anyhow::anyhow!("account {account_id} not found"))?;
            for (currency, amount) in &cash {
                let balance = account.balance(Some(*currency)).ok_or_else(|| {
                    anyhow::anyhow!("account {account_id} has no {currency} balance")
                })?;
                if balance.free.as_decimal() < *amount {
                    anyhow::bail!(
                        "insufficient free {currency}: requested {amount}, available {}",
                        balance.free.as_decimal()
                    );
                }
            }
            for (instrument_id, amount) in &positions {
                let instrument = cache
                    .instrument(instrument_id)
                    .ok_or_else(|| anyhow::anyhow!("instrument {instrument_id} not found"))?;
                let quantity = Quantity::from_decimal(*amount)?;
                if quantity.as_decimal() != *amount
                    || amount.scale() > u32::from(instrument.size_precision())
                {
                    anyhow::bail!(
                        "{instrument_id} amount {amount} exceeds size precision {}",
                        instrument.size_precision()
                    );
                }
                let held = cache
                    .positions_open(
                        None,
                        Some(instrument_id),
                        Some(&strategy_id),
                        Some(&account_id),
                        None,
                    )
                    .iter()
                    .map(|position| position.signed_decimal_qty())
                    .sum::<Decimal>();
                #[cfg(feature = "high-precision")]
                let reserved_raw =
                    i128::try_from(cache.position_reserved_raw(account_id, *instrument_id))
                        .map_err(|_| {
                            anyhow::anyhow!(
                                "reserved {instrument_id} quantity exceeds Decimal range"
                            )
                        })?;
                #[cfg(not(feature = "high-precision"))]
                let reserved_raw =
                    i128::from(cache.position_reserved_raw(account_id, *instrument_id));
                let already_reserved = Decimal::from_i128_with_scale(
                    reserved_raw,
                    u32::from(instrument.size_precision()),
                );
                if held - already_reserved < *amount {
                    anyhow::bail!(
                        "insufficient {instrument_id} position: requested {amount}, available {}",
                        held - already_reserved
                    );
                }
            }
        }
        let ts_created = self.kernel.clock.borrow().timestamp_ns();
        exchange.borrow_mut().apply_asset_balance_deltas(
            account_id,
            &IndexMap::new(),
            &cash,
            ts_created,
        )?;
        {
            let mut cache = self.kernel.cache.borrow_mut();
            for (instrument_id, amount) in &positions {
                let precision = cache
                    .instrument(instrument_id)
                    .expect("instrument validated")
                    .size_precision();
                let quantity = Quantity::from_decimal(*amount).expect("quantity validated");
                let reserved = cache.position_reserved_raw(account_id, *instrument_id);
                cache.set_position_reserved_raw(
                    account_id,
                    *instrument_id,
                    reserved
                        .checked_add(quantity.raw)
                        .expect("reservation overflow validated"),
                );
                debug_assert_eq!(quantity.precision, precision);
            }
        }
        let reservation = SimulationAssetReservation {
            transaction_id: transaction_id.clone(),
            account_id,
            strategy_id,
            cash,
            positions,
            ts_created,
            state: SimulationAssetReservationState::Pending,
            ts_resolved: None,
            reason: None,
        };
        self.asset_reservations
            .insert(transaction_id, reservation.clone());
        Ok(reservation)
    }

    /// Releases a pending reservation. Repeated releases are idempotent.
    ///
    /// # Errors
    ///
    /// Returns an error if the reservation is unknown or its cash lock cannot be released.
    ///
    /// # Panics
    ///
    /// Panics only if a venue recorded by a pending reservation has been removed.
    pub fn release_asset_reservation(
        &mut self,
        transaction_id: &str,
        reason: String,
    ) -> anyhow::Result<SimulationAssetReservation> {
        let reservation = self
            .asset_reservations
            .get(transaction_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown asset reservation {transaction_id}"))?;
        if reservation.state != SimulationAssetReservationState::Pending {
            return Ok(reservation);
        }
        let ts = self.kernel.clock.borrow().timestamp_ns();
        let unlocks = reservation
            .cash
            .iter()
            .map(|(currency, amount)| (*currency, -*amount))
            .collect();
        self.venues
            .get(&reservation.account_id.get_issuer())
            .expect("venue validated at reserve")
            .borrow_mut()
            .apply_asset_balance_deltas(reservation.account_id, &IndexMap::new(), &unlocks, ts)?;
        self.clear_position_reservations(&reservation);
        let stored = self
            .asset_reservations
            .get_mut(transaction_id)
            .expect("reservation exists");
        stored.state = SimulationAssetReservationState::Released;
        stored.ts_resolved = Some(ts);
        stored.reason = Some(reason);
        Ok(stored.clone())
    }

    /// Commits cash and multiple position deltas against a reservation exactly once.
    ///
    /// # Errors
    ///
    /// Returns an error if the reservation, deltas, balances, positions, or cache are invalid.
    ///
    /// # Panics
    ///
    /// Panics only if a prevalidated transient-cache or account-state invariant is violated.
    pub fn commit_asset_reservation(
        &mut self,
        transaction_id: &str,
        cash_deltas: &IndexMap<Currency, Decimal>,
        position_deltas: &IndexMap<InstrumentId, Decimal>,
        reason: String,
    ) -> anyhow::Result<SimulationAssetReservation> {
        let reservation = self
            .asset_reservations
            .get(transaction_id)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("unknown asset reservation {transaction_id}"))?;
        if reservation.state != SimulationAssetReservationState::Pending {
            return Ok(reservation);
        }
        Self::validate_commit_deltas(&reservation, cash_deltas, position_deltas)?;
        self.validate_committed_balances(&reservation, cash_deltas)?;
        let ts = self.kernel.clock.borrow().timestamp_ns();
        let mut changes = Vec::with_capacity(position_deltas.len());
        {
            let cache = self.kernel.cache.borrow();
            for (instrument_id, delta) in position_deltas {
                let instrument = cache
                    .instrument(instrument_id)
                    .ok_or_else(|| anyhow::anyhow!("instrument {instrument_id} not found"))?;
                let quantity = Quantity::from_decimal(delta.abs())?;
                if quantity.as_decimal() != delta.abs()
                    || delta.scale() > u32::from(instrument.size_precision())
                {
                    anyhow::bail!("invalid {instrument_id} size precision");
                }
                let existing = cache
                    .positions_open(
                        None,
                        Some(instrument_id),
                        Some(&reservation.strategy_id),
                        Some(&reservation.account_id),
                        None,
                    )
                    .first()
                    .map(nautilus_common::cache::PositionRef::cloned);
                let current = existing
                    .as_ref()
                    .map_or(Decimal::ZERO, Position::signed_decimal_qty);
                if current + *delta < Decimal::ZERO {
                    anyhow::bail!("position {instrument_id} would become negative");
                }
                if current.is_zero() && delta.is_zero() {
                    continue;
                }
                let adjustment = PositionAdjusted::new(
                    self.trader_id(),
                    reservation.strategy_id,
                    *instrument_id,
                    existing.as_ref().map_or_else(
                        || PositionId::new(format!("ASSET-{}", UUID4::new())),
                        |position| position.id,
                    ),
                    reservation.account_id,
                    PositionAdjustmentType::Funding,
                    Some(*delta),
                    None,
                    Some(Ustr::from(&format!(
                        "asset_transaction:{transaction_id}:{reason}"
                    ))),
                    UUID4::new(),
                    ts,
                    ts,
                );
                let position = existing.map_or_else(
                    || Position::from_asset_adjustment(instrument, adjustment),
                    |mut position| {
                        position.apply_adjustment(adjustment);
                        position
                    },
                );
                changes.push((position, PositionEvent::PositionAdjusted(adjustment)));
            }
        }

        // Backtests never attach durable cache storage. With model validation complete, cache
        // position writes below have no fallible I/O; cash is applied only after they succeed.
        if self.kernel.cache.borrow().has_backing() {
            anyhow::bail!("asset transactions require a transient backtest cache");
        }
        for (position, event) in &changes {
            let exists = self.kernel.cache.borrow().position_exists(&position.id);
            if exists {
                self.kernel
                    .cache
                    .borrow_mut()
                    .update_position(position)
                    .expect("validated transient cache update is infallible");
            } else {
                self.kernel
                    .cache
                    .borrow_mut()
                    .add_position(position, OmsType::Netting)
                    .expect("validated transient cache insert is infallible");
            }
            self.kernel.portfolio.borrow_mut().update_position(event);
        }
        let unlocks = reservation
            .cash
            .iter()
            .map(|(currency, amount)| (*currency, -*amount))
            .collect();
        self.venues
            .get(&reservation.account_id.get_issuer())
            .expect("venue validated at reserve")
            .borrow_mut()
            .apply_asset_balance_deltas(reservation.account_id, cash_deltas, &unlocks, ts)
            .expect("account delta was fully validated before cache mutation");
        self.clear_position_reservations(&reservation);
        let stored = self
            .asset_reservations
            .get_mut(transaction_id)
            .expect("reservation exists");
        stored.state = SimulationAssetReservationState::Committed;
        stored.ts_resolved = Some(ts);
        stored.reason = Some(reason);
        let snapshot = stored.clone();
        for (_, event) in changes {
            let topic = switchboard::get_event_position_topic(reservation.strategy_id);
            msgbus::publish_position_event(topic, &event);
        }
        Ok(snapshot)
    }

    fn clear_position_reservations(&self, reservation: &SimulationAssetReservation) {
        let mut cache = self.kernel.cache.borrow_mut();
        for (instrument_id, amount) in &reservation.positions {
            let quantity = Quantity::from_decimal(*amount).expect("reserved quantity validated");
            let reserved = cache.position_reserved_raw(reservation.account_id, *instrument_id);
            cache.set_position_reserved_raw(
                reservation.account_id,
                *instrument_id,
                reserved
                    .checked_sub(quantity.raw)
                    .expect("reservation accounting underflow"),
            );
        }
    }

    fn validate_commit_deltas(
        reservation: &SimulationAssetReservation,
        cash_deltas: &IndexMap<Currency, Decimal>,
        position_deltas: &IndexMap<InstrumentId, Decimal>,
    ) -> anyhow::Result<()> {
        let expected_unit = reservation
            .cash
            .values()
            .chain(reservation.positions.values())
            .next()
            .copied()
            .expect("non-empty reservation");
        if reservation
            .cash
            .values()
            .chain(reservation.positions.values())
            .any(|amount| *amount != expected_unit)
        {
            anyhow::bail!("all reserved asset amounts must have the same unit quantity");
        }
        for (currency, amount) in &reservation.cash {
            if cash_deltas.get(currency) != Some(&-*amount) {
                anyhow::bail!("reserved {currency} must be consumed exactly");
            }
        }
        for (instrument_id, amount) in &reservation.positions {
            if position_deltas.get(instrument_id) != Some(&-*amount) {
                anyhow::bail!("reserved {instrument_id} must be consumed exactly");
            }
        }
        for (currency, delta) in cash_deltas {
            if !reservation.cash.contains_key(currency) && *delta != expected_unit {
                anyhow::bail!(
                    "output {currency} must equal reserved unit quantity {expected_unit}"
                );
            }
        }
        for (instrument_id, delta) in position_deltas {
            if !reservation.positions.contains_key(instrument_id) && *delta != expected_unit {
                anyhow::bail!(
                    "output {instrument_id} must equal reserved unit quantity {expected_unit}"
                );
            }
        }
        if cash_deltas.len() == reservation.cash.len()
            && position_deltas.len() == reservation.positions.len()
        {
            anyhow::bail!("commit must produce at least one output asset");
        }
        Ok(())
    }

    fn validate_committed_balances(
        &self,
        reservation: &SimulationAssetReservation,
        cash_deltas: &IndexMap<Currency, Decimal>,
    ) -> anyhow::Result<()> {
        let cache = self.kernel.cache.borrow();
        let account = cache
            .account(&reservation.account_id)
            .ok_or_else(|| anyhow::anyhow!("account {} not found", reservation.account_id))?;
        for (currency, delta) in cash_deltas {
            let balance = account.balance(Some(*currency)).ok_or_else(|| {
                anyhow::anyhow!(
                    "account {} has no {currency} balance",
                    reservation.account_id
                )
            })?;
            let total = balance
                .total
                .as_decimal()
                .checked_add(*delta)
                .ok_or_else(|| anyhow::anyhow!("{currency} total overflow"))?;
            let unlock = reservation.cash.get(currency).copied().unwrap_or_default();
            let locked = balance
                .locked
                .as_decimal()
                .checked_sub(unlock)
                .ok_or_else(|| anyhow::anyhow!("{currency} locked overflow"))?;
            if total.is_sign_negative() || locked.is_sign_negative() || locked > total {
                anyhow::bail!("invalid balance for {currency}: total={total}, locked={locked}");
            }
            AccountBalance::from_total_and_locked(total, locked, *currency)?;
        }
        Ok(())
    }
}
