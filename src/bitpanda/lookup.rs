//! Finding an order whose reply was lost.
//!
//! Fusion keeps no id of ours, so the order is looked for by its own terms, as Fusion's
//! documentation says to: the same pair, side, type, size and prices, created around the time it
//! was sent. That time is read on Fusion's clock, so a computer whose clock is wrong does not look
//! in the wrong window and call a live order missing.
//!
//! An order this session was told of by name answers only the submission it was told for. Two identical
//! orders sent at the same moment by someone else cannot be told apart; the earliest is taken,
//! and both are in the order list either way.

use serde_json::Value;

use super::api::{self, MAX_PAGE};
use super::connection::{BitpandaConnection, lock, unreadable};
use super::mapping::{order_from, side_name, size_of};
use super::wire::{OrderDto, decimal};
use crate::error::Result;
use crate::model::pending::PendingSubmission;
use crate::model::types::{LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize};
use crate::submit::SETTLE_MS;
use crate::time::parse_rfc3339_ms;

/// How long before it was recorded an order may seem to have been created: two clock readings a
/// request apart, and timestamps cut to the millisecond.
const EARLY_MS: i64 = 10_000;

impl BitpandaConnection {
    /// How far Fusion's clock is ahead of this computer's.
    fn clock_offset(&self) -> Result<i64> {
        let server = self
            .api
            .read(api::TIME, &[])?
            .get("epochMs")
            .and_then(Value::as_i64)
            .ok_or_else(|| unreadable("its time"))?;
        Ok(server - self.clock.now_ms())
    }

    pub(super) fn do_find(&self, entry: &PendingSubmission) -> Result<Option<LiveOrder>> {
        // Already named to us (its record could not be closed then): read it by that name.
        let named = lock(&self.claimed)
            .iter()
            .find(|(_, client)| **client == entry.client_id)
            .map(|(order, _)| OrderId::new(order));
        if let Some(order) = named {
            return self.do_order(&order).map(Some);
        }
        let sent = entry.created_ms.saturating_add(self.clock_offset()?);
        let (from, to) = (sent - EARLY_MS, sent + SETTLE_MS);
        let start = (from.div_euclid(1000)).max(0).to_string();
        let rows = self.api.list(
            api::ORDERS,
            &[
                ("pair", entry.draft.product.as_str()),
                ("startTime", &start),
                ("limit", MAX_PAGE),
            ],
        )?;
        let mut claimed = lock(&self.claimed);
        let mut found: Option<(i64, OrderDto)> = None;
        for row in rows {
            // A row that cannot be read may be the order: it is never said to be missing then.
            let order: OrderDto =
                serde_json::from_value(row).map_err(|_| unreadable("a list of orders"))?;
            let created = order
                .created_at
                .as_deref()
                .and_then(parse_rfc3339_ms)
                .ok_or_else(|| unreadable("an order's time"))?;
            if created < from
                || created > to
                || claimed.contains_key(&order.id)
                || !is_of(&order, &entry.draft)
            {
                continue;
            }
            if found.as_ref().is_none_or(|(best, _)| created < *best) {
                found = Some((created, order));
            }
        }
        let Some((_, order)) = found else {
            return Ok(None);
        };
        let live = order_from(&order).ok_or_else(|| unreadable("an order"))?;
        claimed.insert(order.id, entry.client_id.clone());
        Ok(Some(live))
    }
}

/// Whether `order` has the terms of `draft`.
fn is_of(order: &OrderDto, draft: &OrderDraft) -> bool {
    let same = |value: &Value, wanted| decimal(value) == Some(wanted);
    if order.pair != draft.product.as_str() || order.side != side_name(draft.side) {
        return false;
    }
    match draft.kind {
        // Never sent from here.
        OrderKind::Trigger { .. } => false,
        OrderKind::Market { size } => order.kind == "Market" && size_of(order) == Some(size),
        OrderKind::Limit {
            base_size, price, ..
        } => {
            order.kind == "Limit"
                && size_of(order) == Some(OrderSize::Base(base_size))
                && same(&order.limit_price, price)
        }
        OrderKind::StopLimit {
            base_size,
            stop_price,
            limit_price,
            ..
        } => {
            order.kind == "StopLimit"
                && size_of(order) == Some(OrderSize::Base(base_size))
                && same(&order.limit_price, limit_price)
                && same(&order.trigger_price, stop_price)
        }
    }
}
