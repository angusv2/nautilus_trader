// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
// -------------------------------------------------------------------------------------------------

use std::{cell::RefCell, fmt::Debug, rc::Rc};

use indexmap::IndexMap;
use nautilus_common::{
    cache::Cache,
    clock::Clock,
    msgbus::{self, MessagingSwitchboard},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    events::{OrderCanceled, OrderEventAny},
    identifiers::{ClientOrderId, Venue},
    orders::Order,
};

use super::BacktestEngine;
use crate::exchange::SimulatedExchange;

/// Callback-silent handle for exact-boundary backtest order cleanup.
#[derive(Clone)]
pub struct AdministrativeCleanupService {
    cache: Rc<RefCell<Cache>>,
    clock: Rc<RefCell<dyn Clock>>,
    venues: IndexMap<Venue, Rc<RefCell<SimulatedExchange>>>,
}

impl Debug for AdministrativeCleanupService {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct(stringify!(AdministrativeCleanupService))
            .field("venue_count", &self.venues.len())
            .finish_non_exhaustive()
    }
}

impl AdministrativeCleanupService {
    pub(super) fn from_engine(engine: &BacktestEngine) -> Self {
        Self {
            cache: engine.kernel.cache.clone(),
            clock: engine.kernel.clock.clone(),
            venues: engine.venues.clone(),
        }
    }

    /// Atomically terminalizes every native open order at the current backtest timestamp.
    ///
    /// This bypasses venue latency, removes residual venue commands, updates native reports and
    /// account reservations, and publishes no ordinary order or account callback.
    ///
    /// # Errors
    ///
    /// Returns an error unless `client_order_ids` names every cached nonterminal order which has
    /// reached native execution, or if the timestamp or any order transition is invalid.
    pub fn terminalize_orders(
        &mut self,
        client_order_ids: &[ClientOrderId],
        occurred_at_ns: UnixNanos,
    ) -> anyhow::Result<()> {
        if client_order_ids.is_empty() {
            anyhow::bail!("administrative cleanup requires at least one order");
        }
        if self.clock.borrow().timestamp_ns() != occurred_at_ns {
            anyhow::bail!(
                "administrative cleanup timestamp {occurred_at_ns} does not match engine time {}",
                self.clock.borrow().timestamp_ns()
            );
        }
        if self.cache.borrow().has_backing() {
            anyhow::bail!("administrative cleanup requires a transient backtest cache");
        }

        let mut requested = indexmap::IndexSet::new();
        for client_order_id in client_order_ids {
            if !requested.insert(*client_order_id) {
                anyhow::bail!("duplicate client_order_id {client_order_id}");
            }
        }

        let (native_open, orders) = {
            let cache = self.cache.borrow();
            let native_open = cache
                .orders(None, None, None, None, None)
                .into_iter()
                .filter(|order| !order.is_closed() && order.account_id().is_some())
                .map(|order| order.client_order_id())
                .collect::<indexmap::IndexSet<_>>();
            let mut orders = Vec::with_capacity(client_order_ids.len());
            for client_order_id in client_order_ids {
                let order = cache
                    .order(client_order_id)
                    .ok_or_else(|| anyhow::anyhow!("order {client_order_id} not found"))?;
                if order.is_closed() {
                    anyhow::bail!("order {client_order_id} is already terminal");
                }
                if order.account_id().is_none() {
                    anyhow::bail!("order {client_order_id} has not reached native execution");
                }
                orders.push(order.clone());
            }
            (native_open, orders)
        };
        if requested != native_open {
            anyhow::bail!(
                "administrative cleanup order set does not match native open orders: requested={requested:?}, open={native_open:?}"
            );
        }

        let mut events = Vec::with_capacity(orders.len());
        for order in &orders {
            let event = OrderEventAny::Canceled(OrderCanceled::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                UUID4::new(),
                occurred_at_ns,
                occurred_at_ns,
                false,
                order.venue_order_id(),
                order.account_id(),
            ));
            let mut validated = order.clone();
            validated.apply(event.clone())?;
            events.push(event);
        }

        for venue in self.venues.values() {
            venue
                .borrow_mut()
                .prepare_administrative_order_cleanup(&requested);
        }
        for event in events {
            self.cache.borrow_mut().update_order(&event)?;
            msgbus::send_order_event(MessagingSwitchboard::portfolio_update_order(), event);
        }
        Ok(())
    }
}

impl BacktestEngine {
    /// Returns a callback-silent handle for exact-boundary order cleanup.
    #[must_use]
    pub fn administrative_cleanup_service(&self) -> AdministrativeCleanupService {
        AdministrativeCleanupService::from_engine(self)
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use indexmap::IndexMap;
    use nautilus_common::{cache::Cache, clock::TestClock};
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        enums::{LiquiditySide, OrderStatus, OrderType},
        events::{OrderEventAny, OrderPendingCancel, OrderPendingUpdate},
        identifiers::{AccountId, ClientOrderId, VenueOrderId},
        instruments::{Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
        orders::{Order, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Price, Quantity},
    };

    use super::AdministrativeCleanupService;

    const END_NS: u64 = 1_735_689_600_000_000_100;

    fn service() -> AdministrativeCleanupService {
        let clock = TestClock::new();
        clock.set_time(UnixNanos::from(END_NS));
        AdministrativeCleanupService {
            cache: Rc::new(RefCell::new(Cache::default())),
            clock: Rc::new(RefCell::new(clock)),
            venues: IndexMap::new(),
        }
    }

    fn seed_order(
        service: &AdministrativeCleanupService,
        client_order_id: &str,
        status: OrderStatus,
    ) -> ClientOrderId {
        let account_id = AccountId::from("BINANCE-001");
        let venue_order_id = VenueOrderId::from(format!("V-{client_order_id}").as_str());
        let instrument = crypto_perpetual_ethusdt();
        let instrument_any = InstrumentAny::CryptoPerpetual(instrument.clone());
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from(client_order_id))
            .quantity(Quantity::from("2.000"))
            .price(Price::from("1.00"))
            .build();
        let id = order.client_order_id();
        let mut cache = service.cache.borrow_mut();
        cache.add_order(order.clone(), None, None, false).unwrap();
        cache
            .update_order(&TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        if status == OrderStatus::Submitted {
            return id;
        }
        let submitted = cache.order_owned(&id).unwrap();
        cache
            .update_order(&TestOrderEventStubs::accepted(
                &submitted,
                account_id,
                venue_order_id,
            ))
            .unwrap();
        if status == OrderStatus::Accepted {
            return id;
        }
        let accepted = cache.order_owned(&id).unwrap();
        let event = match status {
            OrderStatus::PendingCancel => OrderEventAny::PendingCancel(OrderPendingCancel::new(
                accepted.trader_id(),
                accepted.strategy_id(),
                accepted.instrument_id(),
                id,
                accepted.account_id(),
                UUID4::new(),
                UnixNanos::from(END_NS - 1),
                UnixNanos::from(END_NS - 1),
                false,
                accepted.venue_order_id(),
            )),
            OrderStatus::PendingUpdate => OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                accepted.trader_id(),
                accepted.strategy_id(),
                accepted.instrument_id(),
                id,
                accepted.account_id(),
                UUID4::new(),
                UnixNanos::from(END_NS - 1),
                UnixNanos::from(END_NS - 1),
                false,
                accepted.venue_order_id(),
            )),
            OrderStatus::PartiallyFilled => TestOrderEventStubs::filled(
                &accepted,
                &instrument_any,
                None,
                None,
                Some(Price::from("1.00")),
                Some(Quantity::from("1.000")),
                Some(LiquiditySide::Taker),
                None,
                Some(UnixNanos::from(END_NS - 1)),
                Some(account_id),
            ),
            _ => panic!("unsupported seeded status {status}"),
        };
        cache.update_order(&event).unwrap();
        assert_eq!(cache.order(&id).unwrap().status(), status);
        id
    }

    #[test]
    fn terminalizes_every_native_nonterminal_status_atomically() {
        let mut service = service();
        let ids = [
            seed_order(&service, "O-SUBMITTED", OrderStatus::Submitted),
            seed_order(&service, "O-ACCEPTED", OrderStatus::Accepted),
            seed_order(&service, "O-PENDING-CANCEL", OrderStatus::PendingCancel),
            seed_order(&service, "O-PENDING-UPDATE", OrderStatus::PendingUpdate),
            seed_order(&service, "O-PARTIAL", OrderStatus::PartiallyFilled),
        ];

        service
            .terminalize_orders(&ids, UnixNanos::from(END_NS))
            .unwrap();

        let cache = service.cache.borrow();
        for id in ids {
            let order = cache.order(&id).unwrap();
            assert_eq!(order.status(), OrderStatus::Canceled);
            assert_eq!(order.ts_last(), UnixNanos::from(END_NS));
        }
        assert_eq!(
            cache.order(&ids[4]).unwrap().filled_qty(),
            Quantity::from("1.000")
        );
    }

    #[test]
    fn invalid_or_partial_requests_do_not_mutate_any_order() {
        let mut service = service();
        let first = seed_order(&service, "O-FIRST", OrderStatus::Accepted);
        let second = seed_order(&service, "O-SECOND", OrderStatus::PendingCancel);
        let missing = ClientOrderId::from("O-MISSING");

        for (ids, timestamp) in [
            (vec![], END_NS),
            (vec![first, first], END_NS),
            (vec![first, missing], END_NS),
            (vec![first], END_NS),
            (vec![first, second], END_NS - 1),
        ] {
            assert!(
                service
                    .terminalize_orders(&ids, UnixNanos::from(timestamp))
                    .is_err()
            );
            let cache = service.cache.borrow();
            assert_eq!(cache.order(&first).unwrap().status(), OrderStatus::Accepted);
            assert_eq!(
                cache.order(&second).unwrap().status(),
                OrderStatus::PendingCancel
            );
        }
    }

    #[test]
    fn rejects_terminal_order_without_mutation() {
        let mut service = service();
        let id = seed_order(&service, "O-TERMINAL", OrderStatus::Accepted);
        let account_id = AccountId::from("BINANCE-001");
        let order = service.cache.borrow().order_owned(&id).unwrap();
        service
            .cache
            .borrow_mut()
            .update_order(&TestOrderEventStubs::canceled(
                &order,
                account_id,
                order.venue_order_id(),
            ))
            .unwrap();

        let result = service.terminalize_orders(&[id], UnixNanos::from(END_NS));

        assert!(result.unwrap_err().to_string().contains("already terminal"));
        assert_eq!(
            service.cache.borrow().order(&id).unwrap().status(),
            OrderStatus::Canceled
        );
    }
}
