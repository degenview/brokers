//! Placing, previewing and cancelling orders, on spot markets and perpetuals.
//!
//! Hyperliquid has no call that checks an order without placing it, so a preview is worked out
//! here from the book, the market's rules and the account's fee rates. It has no market order
//! either: one is sent as an immediate-or-cancel limit order at a bound measured from the middle of
//! the book.

use std::sync::Arc;

use rust_decimal::Decimal;
use serde_json::Value;

use super::account::{Account, lock, number};
use super::action::{self, Node};
use super::api::{Api, refusal, unreadable};
use super::approval::{Approval, Opened};
use super::connection::Rates;
use super::mapping::{
    Kind, Listing, MIN_VALUE, market_bound, order_terms, trigger_bound, wire_client_id,
};
use super::wire::{BookDto, LevelDto, PlacedDto};
use crate::adapter::Prepared;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::{CancelOutcome, CancelResult, OrderPreview, PlacedOrder, Problem};
use crate::model::types::{
    ClientOrderId, OrderDraft, OrderId, OrderKind, OrderStatus, PriceFigures, Side, TimeInForce,
};

/// How long the exchange may still accept an order after it was signed, and a change of leverage.
pub(super) const ORDER_LIVES_MS: i64 = 60_000;

/// What trading against one side of the book comes to.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Walk {
    size: Decimal,
    value: Decimal,
}

/// Whether `price` is worse than `limit` for an order of `side`.
fn is_worse(side: Side, price: Decimal, limit: Decimal) -> bool {
    match side {
        Side::Buy => price > limit,
        Side::Sell => price < limit,
    }
}

/// Takes up to `size` from `levels` (best first), no level worse than `limit`.
fn walk(levels: &[LevelDto], side: Side, size: Decimal, limit: Option<Decimal>) -> Walk {
    let mut taken = Walk::default();
    for level in levels {
        let part = (size - taken.size).min(level.sz);
        if limit.is_some_and(|limit| is_worse(side, level.px, limit)) || part <= Decimal::ZERO {
            break;
        }
        // Figures too large to add up end the walk: what is counted so far is still true.
        let Some(value) = part
            .checked_mul(level.px)
            .and_then(|value| value.checked_add(taken.value))
        else {
            break;
        };
        taken.size += part;
        taken.value = value;
    }
    taken
}

/// The side of the book an order of `side` trades against.
fn opposite(book: &BookDto, side: Side) -> &[LevelDto] {
    match side {
        Side::Buy => &book.levels[1],
        Side::Sell => &book.levels[0],
    }
}

fn best(levels: &[LevelDto]) -> Option<Decimal> {
    levels.first().map(|level| level.px)
}

/// The middle of the book. `None` when either side is empty.
fn middle(book: &BookDto) -> Option<Decimal> {
    let sum = best(&book.levels[0])?.checked_add(best(&book.levels[1])?)?;
    Some(sum / Decimal::TWO)
}

/// How far `price` is from the middle of the book, as a fraction of it.
fn distance(price: Decimal, middle: Decimal) -> Option<Decimal> {
    (price - middle).abs().checked_div(middle)
}

fn percent(fraction: Decimal) -> Decimal {
    fraction
        .checked_mul(Decimal::ONE_HUNDRED)
        .unwrap_or(fraction)
        .round_dp(1)
        .normalize()
}

/// A best price this far from the middle is told to the user before a market order.
const WIDE: Decimal = Decimal::from_parts(1, 0, 0, false, 2);

/// Why a market order cannot be given a price it is safe to send.
#[derive(Clone, Debug, PartialEq)]
enum NoMarketPrice {
    /// Nothing is offered on the other side.
    NothingThere,
    /// Nothing is offered on this side, so there is no telling what the asset is worth.
    NoMiddle,
    /// The best price there is is further from the middle than a market order may trade.
    TooWide { best: Decimal, middle: Decimal },
}

impl NoMarketPrice {
    fn problem(&self) -> Problem {
        match self {
            Self::NothingThere => problem(
                "NO_LIQUIDITY",
                "There is nothing on the other side of the book to trade against.",
            ),
            Self::NoMiddle => problem(
                "NO_MIDDLE",
                "Only one side of the book has orders, so there is no price to measure a market order by. Use a limit order.",
            ),
            Self::TooWide { best, middle } => problem(
                "BOOK_TOO_WIDE",
                format!(
                    "The best price is {best}, {}% from the middle of the book: too far for a market order. Use a limit order.",
                    distance(*best, *middle).map_or(Decimal::ZERO, percent)
                ),
            ),
        }
    }
}

/// The worst price a market order of `side` is sent with on this book.
fn market_price(
    side: Side,
    book: &BookDto,
    figures: &PriceFigures,
) -> std::result::Result<Decimal, NoMarketPrice> {
    let best = best(opposite(book, side)).ok_or(NoMarketPrice::NothingThere)?;
    let middle = middle(book).ok_or(NoMarketPrice::NoMiddle)?;
    match market_bound(side, middle, figures) {
        Some(bound) if !is_worse(side, best, bound) => Ok(bound),
        _ => Err(NoMarketPrice::TooWide { best, middle }),
    }
}

pub(super) fn problem(code: &str, text: impl Into<String>) -> Problem {
    Problem {
        code: Some(code.to_owned()),
        text: text.into(),
    }
}

/// Works out what an order would come to on `book`. Pure. Where the market is a perpetual, what
/// the order does to a position is not part of it.
pub(super) fn estimate(
    draft: &OrderDraft,
    book: &BookDto,
    rates: Option<Rates>,
    listing: &Listing,
    kind: Kind,
) -> OrderPreview {
    let quote = listing.quote.as_str();
    let bound = matches!(draft.kind, OrderKind::Market { .. })
        .then(|| market_price(draft.side, book, &listing.figures));
    let worst = bound
        .as_ref()
        .and_then(|bound| bound.as_ref().ok())
        .copied();
    let mut preview = OrderPreview {
        best_bid: best(&book.levels[0]),
        best_ask: best(&book.levels[1]),
        worst_price: worst,
        ..OrderPreview::default()
    };
    if let Some(Err(reason)) = &bound {
        preview.problems.push(reason.problem());
        return preview;
    }
    let Some(size) = draft.base_size() else {
        return preview;
    };
    preview.base_size = Some(size);
    if let OrderKind::Trigger { trigger_price, .. } = &draft.kind {
        estimate_trigger(
            &mut preview,
            draft.side,
            size,
            *trigger_price,
            rates,
            listing,
        );
        return preview;
    }
    let limit = draft.working_price();
    let levels = opposite(book, draft.side);
    let taken = walk(levels, draft.side, size, limit.or(worst));
    let crosses = taken.size > Decimal::ZERO;
    let left = size - taken.size;

    // What trades at once does so at the book's prices; what rests does so at the order's own.
    let rests = match &draft.kind {
        OrderKind::Limit {
            tif: TimeInForce::GoodTilCancelled,
            ..
        } => left,
        _ => Decimal::ZERO,
    };
    let value = limit
        .unwrap_or_default()
        .checked_mul(rests)
        .and_then(|resting| resting.checked_add(taken.value))
        .filter(|_| taken.size + rests > Decimal::ZERO);
    if let Some(value) = value {
        preview.quote_size = Some(value.normalize());
        preview.estimated_average_price = value
            .checked_div(taken.size + rests)
            .map(|price| price.round_dp(8).normalize());
        let fees = rates.and_then(|rates| {
            let taking = taken.value.checked_mul(rates.taker)?;
            let making = (value - taken.value).checked_mul(rates.maker)?;
            taking.checked_add(making)
        });
        if let Some(fees) = fees {
            preview.fees = Some(fees.normalize());
            if kind == Kind::Spot {
                add_spot_total(&mut preview, draft.side, value, fees, &listing.base);
            }
        }
    }

    match &draft.kind {
        OrderKind::Market { .. } => {
            let middle = middle(book);
            let from_middle = |price: Option<Decimal>| distance(price?, middle?);
            preview.slippage = from_middle(taken.value.checked_div(taken.size))
                .map(|slippage| slippage.round_dp(6).normalize());
            if let Some(worst) = worst {
                preview.warnings.insert(0, format!(
                    "Hyperliquid has no market order. This is sent as an immediate-or-cancel limit order that trades no worse than {worst} {quote}, 5% from the middle of the book; what does not fill at once is cancelled."
                ));
            }
            if let Some(far) = from_middle(best(levels)).filter(|far| *far > WIDE) {
                preview.warnings.push(format!(
                    "The book is wide: the best price is {}% from its middle. A limit order may trade better.",
                    percent(far)
                ));
            }
            if crosses && left > Decimal::ZERO {
                preview.warnings.push(format!(
                    "The prices shown by the book hold {} of this order's {}. The rest may not fill.",
                    taken.size.normalize(),
                    size.normalize()
                ));
            }
        }
        OrderKind::Limit { post_only, tif, .. } => {
            if *post_only && crosses {
                preview.problems.push(problem(
                    "WOULD_TAKE",
                    "This order is post only and would trade at once at this price. Hyperliquid refuses it.",
                ));
            }
            if *tif == TimeInForce::ImmediateOrCancel && !crosses {
                preview.problems.push(problem(
                    "WOULD_NOT_FILL",
                    "Nothing on the book can fill this order at this price, and it may not wait.",
                ));
            }
        }
        OrderKind::StopLimit { .. } | OrderKind::Trigger { .. } => {}
    }
    // What closes a position is judged against that position (see `perp::add_position`).
    if !draft.reduce_only && is_too_small(limit.or(best(levels)), size) {
        preview.problems.push(problem(
            BELOW_MINIMUM,
            format!("An order must be worth at least {MIN_VALUE} {quote}."),
        ));
    }
    preview
}

/// What a spot order costs or brings in. A buyer pays the value and gets that much less of the
/// asset; a seller is paid less.
fn add_spot_total(
    preview: &mut OrderPreview,
    side: Side,
    value: Decimal,
    fees: Decimal,
    base: &str,
) {
    let total = match side {
        Side::Buy => value,
        Side::Sell => value - fees,
    };
    preview.order_total = Some(total.normalize());
    if side == Side::Buy
        && fees > Decimal::ZERO
        && let Some(less) = preview
            .estimated_average_price
            .and_then(|price| fees.checked_div(price))
    {
        preview.warnings.push(format!(
            "Hyperliquid takes the fee of a buy from what you buy: about {} {base} less arrives.",
            less.round_dp(8).normalize()
        ));
    }
}

/// A stop loss or take profit trades at a price nobody knows yet: only what it is worth at its
/// trigger is told.
fn estimate_trigger(
    preview: &mut OrderPreview,
    side: Side,
    size: Decimal,
    trigger: Decimal,
    rates: Option<Rates>,
    listing: &Listing,
) {
    let quote = listing.quote.as_str();
    let value = size.checked_mul(trigger);
    preview.quote_size = value.map(|value| value.normalize());
    preview.fees = rates
        .and_then(|rates| rates.taker.checked_mul(value?))
        .map(|fees| fees.normalize());
    if let Some(bound) = trigger_bound(side, trigger, &listing.figures) {
        preview.warnings.push(format!(
            "When the mark price reaches {} {quote}, this trades at once at the prices then on the book, no worse than {bound} {quote}. If the market jumps past that, it may not trade.",
            trigger.normalize()
        ));
    }
}

pub(super) const BELOW_MINIMUM: &str = "BELOW_MINIMUM";

/// Whether an order is worth less than the exchange takes. A value too large to work out is not.
pub(super) fn is_too_small(price: Option<Decimal>, size: Decimal) -> bool {
    price
        .and_then(|price| price.checked_mul(size))
        .is_some_and(|value| value < MIN_VALUE)
}

/// Places and cancels an account's orders, on spot markets and perpetuals alike.
pub(super) struct Desk {
    api: Arc<Api>,
    account: Arc<Account>,
    pub approval: Arc<Approval>,
}

impl Desk {
    pub fn new(opened: &Opened) -> Self {
        Self {
            api: Arc::clone(&opened.api),
            account: Arc::clone(&opened.account),
            approval: Arc::clone(&opened.approval),
        }
    }

    /// Signs an action and sends it, once.
    fn act(&self, action: &Node, expires_ms: Option<i64>) -> Result<Value> {
        self.api
            .act(&self.approval.signer, action, expires_ms)
            .inspect_err(|error| {
                if error.kind == ErrorKind::Auth {
                    self.approval.doubt();
                }
            })
    }

    /// Sets a market's leverage and margin mode. An answer that is no plain "ok" says nothing about
    /// whether it was done.
    pub fn set_leverage(&self, asset: u64, is_cross: bool, leverage: u32) -> Result<()> {
        let action = action::update_leverage(asset, is_cross, leverage);
        let answer = self.act(&action, Some(self.deadline_ms()?))?;
        if answer["type"] == "default" {
            return Ok(());
        }
        Err(BrokerError::new(
            ErrorKind::OutcomeUnknown,
            "Hyperliquid answered the change of leverage without saying what became of it.",
        ))
    }

    /// The price a market order is sent with now: 5% from the middle of the book, and never worse
    /// than the one the user approved.
    fn price_to_send(&self, draft: &OrderDraft, figures: &PriceFigures) -> Result<Decimal> {
        let book = self.account.book(&draft.product)?;
        let bound = market_price(draft.side, &book, figures).map_err(|reason| {
            BrokerError::invalid(format!("{} Nothing was sent.", reason.problem().text))
        })?;
        let Some(approved) = draft.approved.worst_price else {
            return Ok(bound);
        };
        let best = best(opposite(&book, draft.side));
        if best.is_some_and(|best| is_worse(draft.side, best, approved)) {
            return Err(BrokerError::invalid(format!(
                "The price has moved past {approved}, the worst you approved. Nothing was sent. Check the order again."
            )));
        }
        Ok(if is_worse(draft.side, bound, approved) {
            approved
        } else {
            bound
        })
    }

    /// What an order needs to be read for: the price a market order goes out with.
    pub fn prepare(&self, draft: &OrderDraft, listing: &Listing) -> Result<Prepared> {
        Ok(Prepared {
            worst_price: match draft.kind {
                OrderKind::Market { .. } => Some(self.price_to_send(draft, &listing.figures)?),
                _ => None,
            },
            expires_ms: None,
        })
    }

    /// Until when the exchange would take an order that is signed now, by its own clock.
    pub fn deadline_ms(&self) -> Result<i64> {
        Ok(self.api.server_now_ms()?.saturating_add(ORDER_LIVES_MS))
    }

    /// Sends an order: one request, and no read before it.
    pub fn place(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
        listing: &Listing,
        prepared: &Prepared,
    ) -> Result<PlacedOrder> {
        let Some(cloid) = wire_client_id(client_id.as_str()) else {
            // It could not be looked up afterwards either.
            return Err(BrokerError::invalid(
                "This order's id is not one Hyperliquid accepts. Nothing was sent.",
            ));
        };
        let at_market = matches!(draft.kind, OrderKind::Market { .. });
        let terms = order_terms(draft, listing, prepared.worst_price, &cloid)?;
        if !at_market && !draft.reduce_only && is_too_small(Some(terms.price), terms.size) {
            return Err(BrokerError::invalid(format!(
                "An order must be worth at least {MIN_VALUE} {}. Nothing was sent.",
                listing.quote
            )));
        }
        if at_market {
            lock(&self.account.ledger).sent_at_market(&cloid);
        }
        let answer = self.act(&action::place(&terms), prepared.expires_ms)?;
        let id = match placed(&answer)? {
            PlacedDto::Resting { oid } => oid,
            PlacedDto::Filled {
                oid,
                total_sz,
                avg_px,
            } => {
                // Stated here before any list of trades has it: the notice of the fill needs it.
                lock(&self.account.ledger).note_average(oid, total_sz, avg_px);
                oid
            }
            PlacedDto::Error(text) => return Err(refusal(&text)),
        };
        Ok(PlacedOrder {
            order_id: OrderId::new(id.to_string()),
            product: draft.product.clone(),
            side: draft.side,
        })
    }

    /// Cancels orders in one signed action. Hyperliquid answers for each of them.
    /// `asset_of` gives the number of a market.
    pub fn cancel(
        &self,
        orders: &[OrderId],
        asset_of: impl Fn(&str) -> Result<u64>,
    ) -> Result<Vec<CancelResult>> {
        let mut outcomes: Vec<Option<CancelOutcome>> = vec![None; orders.len()];
        let mut sent: Vec<usize> = Vec::new();
        let mut pairs: Vec<(u64, u64)> = Vec::new();
        for (index, id) in orders.iter().enumerate() {
            match self.address_of(id, &asset_of) {
                Ok(pair) => {
                    sent.push(index);
                    pairs.push(pair);
                }
                Err(error) if error.kind == ErrorKind::NotFound => {
                    outcomes[index] = Some(CancelOutcome::NotFound);
                }
                Err(error) => {
                    outcomes[index] = Some(CancelOutcome::Rejected(format!(
                        "Not sent: {}",
                        error.user_text
                    )));
                }
            }
        }
        if !pairs.is_empty() {
            let answers = match self.act(&action::cancel(&pairs), None) {
                Ok(answer) => cancelled(&answer, pairs.len()),
                Err(error) if error.kind == ErrorKind::OutcomeUnknown => {
                    vec![CancelOutcome::Unknown(error.user_text.clone()); pairs.len()]
                }
                // Refused as a whole, the way a single cancel is.
                Err(error) if error.kind == ErrorKind::Rejected => {
                    vec![CancelOutcome::Rejected(error.user_text.clone()); pairs.len()]
                }
                Err(error) => return Err(error),
            };
            for (index, outcome) in sent.into_iter().zip(answers) {
                outcomes[index] = Some(match outcome {
                    CancelOutcome::Rejected(text) => self.why_not_open(&orders[index], text),
                    other => other,
                });
            }
        }
        Ok(orders
            .iter()
            .zip(outcomes)
            .map(|(id, outcome)| CancelResult {
                order_id: id.clone(),
                outcome: outcome
                    .unwrap_or_else(|| CancelOutcome::Unknown("No answer was given.".to_owned())),
            })
            .collect())
    }

    /// The market number and order number a cancel names.
    fn address_of(
        &self,
        id: &OrderId,
        asset_of: impl Fn(&str) -> Result<u64>,
    ) -> Result<(u64, u64)> {
        let coin = self.account.coin_of(id)?;
        let number = number(id).ok_or_else(|| unreadable("an order"))?;
        Ok((asset_of(&coin)?, number))
    }

    /// Hyperliquid has one text for "never placed, already canceled, or filled": the order itself
    /// says which.
    fn why_not_open(&self, id: &OrderId, text: String) -> CancelOutcome {
        match self.account.order(id) {
            Ok(order) => match order.status {
                OrderStatus::Filled => CancelOutcome::AlreadyFilled,
                OrderStatus::Cancelled | OrderStatus::Expired | OrderStatus::Failed => {
                    CancelOutcome::NotFound
                }
                _ => CancelOutcome::Rejected(text),
            },
            Err(error) if error.kind == ErrorKind::NotFound => CancelOutcome::NotFound,
            Err(_) => CancelOutcome::Rejected(text),
        }
    }
}

/// The one state in the answer to one order. An answer that says anything else may still mean the
/// order is live.
fn placed(answer: &Value) -> Result<PlacedDto> {
    answer
        .pointer("/data/statuses/0")
        .and_then(|state| serde_json::from_value(state.clone()).ok())
        .ok_or_else(|| {
            BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "Hyperliquid answered the order without saying what became of it. It must be looked up.",
            )
        })
}

/// What became of each of `count` cancels.
fn cancelled(answer: &Value, count: usize) -> Vec<CancelOutcome> {
    let states = answer
        .pointer("/data/statuses")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    (0..count)
        .map(|index| match states.get(index) {
            // Carried out, but the order's own state is what says so.
            Some(Value::String(text)) if text == "success" => CancelOutcome::Requested,
            Some(state) => match state.get("error").and_then(Value::as_str) {
                Some(text) => CancelOutcome::Rejected(refusal(text).user_text),
                None => unanswered(),
            },
            // One error for several orders: it was the action that was refused.
            None => match states.first().and_then(|state| state.get("error")) {
                Some(Value::String(text)) if states.len() == 1 => {
                    CancelOutcome::Rejected(refusal(text).user_text)
                }
                _ => unanswered(),
            },
        })
        .collect()
}

fn unanswered() -> CancelOutcome {
    CancelOutcome::Unknown("Hyperliquid did not say what became of this cancel.".to_owned())
}

#[cfg(test)]
#[path = "estimate_tests.rs"]
mod tests;
