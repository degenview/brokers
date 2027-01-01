//! Scenarios every adapter that trades on margin must pass besides those of
//! [`conformance`](super::conformance), driven through the runtime against the broker's mock
//! exchange. Nothing here names a broker.

use rust_decimal::Decimal;

use super::conformance::{Exchange, Fixture, wait_until};
use crate::error::{BrokerError, ErrorKind};
use crate::model::position::{Closes, LeverageChange, MarginMode, MarginTerms, MarketMargin};
use crate::model::reducer::NoticeKind;
use crate::model::types::{
    OrderDraft, OrderKind, OrderSize, OrderStatus, OrderType, PositionEffect, Side, TimeInForce,
    TriggerRole,
};

/// Control of a mock exchange whose market in [`Exchange::draft`] is traded on margin.
pub trait MarginExchange: Exchange {
    /// Makes the position in that market this large (negative for a short, zero for none), as if it
    /// was traded elsewhere. Announces nothing.
    fn set_position(&self, size: Decimal);
    fn position(&self) -> Decimal;
    /// A valid price below the market's, for the stop loss of a long.
    fn stop_price(&self) -> Decimal;
    /// A valid price above the market's, for a sell that waits.
    fn target_price(&self) -> Decimal;
    /// The market reaches the price of this order: it trades in full if it still waits.
    fn reach(&self, id: &str);
    /// The next change of leverage is lost before it arrives, and the leverage cannot be read
    /// afterwards.
    fn lose_leverage_for_good(&self);
    /// From now on the book holds only this much for a market sell.
    fn thin_book(&self, size: Decimal);
    /// From now on that market allows isolated margin only.
    fn allow_isolated_only(&self);
    fn refuse_next_leverage(&self);
    /// The exchange makes the next change of leverage and then the reply is lost on the wire.
    fn lose_next_leverage_reply(&self);
    /// The next request that changes anything is lost before it arrives.
    fn lose_next_request(&self);
    /// Changes of leverage the exchange received.
    fn leverage_requests(&self) -> usize;
    /// The position is closed elsewhere just before the next order is looked at.
    fn close_before_next_order(&self);
    /// Liquidates the position in several trades, cancels the orders in the market, and sends all
    /// of it down the stream.
    fn liquidate(&self);
}

/// Every scenario, each against a fresh exchange from `fresh`.
pub fn run_all(fresh: impl Fn() -> Box<dyn MarginExchange>) {
    type Scenario = fn(&dyn MarginExchange);
    let scenarios: &[(&str, Scenario)] = &[
        (
            "a close larger than the position is not sent",
            a_close_larger_than_the_position_is_not_sent,
        ),
        (
            "a position closed elsewhere stops the order",
            a_position_closed_elsewhere_stops_the_order,
        ),
        (
            "a close at once that is not reduce only is not sent",
            a_close_at_once_that_is_not_reduce_only_is_not_sent,
        ),
        (
            "an order that turns a position round opens no more than was shown",
            an_order_that_turns_a_position_round_opens_no_more_than_was_shown,
        ),
        (
            "an order that opens needs a leverage that was seen",
            an_order_that_opens_needs_a_leverage_that_was_seen,
        ),
        (
            "a listed order says whether it closes the position",
            a_listed_order_says_whether_it_closes_the_position,
        ),
        (
            "a leverage that changed stops an order that opens",
            a_leverage_that_changed_stops_an_order_that_opens,
        ),
        (
            "an order that waits against a position ends with it",
            an_order_that_waits_against_a_position_ends_with_it,
        ),
        ("a close fills in part", a_close_fills_in_part),
        (
            "a stop loss whose answer is lost is found",
            a_stop_loss_whose_answer_is_lost_is_found,
        ),
        (
            "a refused change of leverage changes nothing",
            a_refused_change_of_leverage_changes_nothing,
        ),
        (
            "a change of leverage whose answer is lost is looked up",
            a_change_of_leverage_whose_answer_is_lost_is_looked_up,
        ),
        (
            "a market with isolated margin only",
            a_market_with_isolated_margin_only,
        ),
        (
            "the exchange refuses a close with nothing to close",
            the_exchange_refuses_a_close_with_nothing_to_close,
        ),
        (
            "a liquidation while an order rests is told once",
            a_liquidation_while_an_order_rests_is_told_once,
        ),
        (
            "a position that changed while the stream was down is read",
            a_position_that_changed_while_the_stream_was_down_is_read,
        ),
    ];
    for (name, scenario) in scenarios {
        let exchange = fresh();
        eprintln!("margin conformance: {name}");
        scenario(exchange.as_ref());
    }
}

fn size(text: &str) -> Decimal {
    text.parse().expect("a size")
}

/// A market sell of `amount` that may only reduce.
fn close(exchange: &dyn MarginExchange, amount: &str) -> OrderDraft {
    OrderDraft {
        side: Side::Sell,
        kind: OrderKind::Market {
            size: OrderSize::Base(size(amount)),
        },
        reduce_only: true,
        ..exchange.draft()
    }
}

/// A sell that waits above the market and may do more than reduce.
fn waiting_sell(exchange: &dyn MarginExchange, amount: &str) -> OrderDraft {
    OrderDraft {
        kind: OrderKind::Limit {
            base_size: size(amount),
            price: exchange.target_price(),
            tif: TimeInForce::GoodTilCancelled,
            post_only: false,
        },
        reduce_only: false,
        ..close(exchange, amount)
    }
}

fn stop_loss(exchange: &dyn MarginExchange, amount: &str) -> OrderDraft {
    OrderDraft {
        kind: OrderKind::Trigger {
            base_size: size(amount),
            trigger_price: exchange.stop_price(),
            role: TriggerRole::StopLoss,
        },
        ..close(exchange, amount)
    }
}

/// Starts with a long of `amount` that the runtime has read.
fn with_long<'a>(exchange: &'a dyn MarginExchange, amount: &str) -> Fixture<'a> {
    exchange.set_position(size(amount));
    let f = Fixture::start(exchange);
    f.wait_live();
    wait_until("the position", || shown(&f) == Some(size(amount)));
    f
}

/// The size of the position the runtime shows, if any.
fn shown(f: &Fixture<'_>) -> Option<Decimal> {
    f.snapshot().positions.first().map(|p| p.size)
}

fn previewed(f: &Fixture<'_>, draft: OrderDraft) -> OrderDraft {
    let preview = f
        .runtime
        .preview(draft.clone(), f.account())
        .wait()
        .expect("a preview");
    assert!(preview.is_acceptable(), "{:?}", preview.problems);
    OrderDraft {
        approved: preview.approved(),
        ..draft
    }
}

fn a_close_larger_than_the_position_is_not_sent(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let draft = close(exchange, "0.008");
    let preview = f
        .runtime
        .preview(draft.clone(), f.account())
        .wait()
        .expect("a preview");
    assert!(!preview.is_acceptable(), "the preview says so");
    let error = f.runtime.submit(draft, f.account()).wait().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert!(error.to_string().contains("0.005"), "{error}");
    assert_eq!(exchange.order_posts(), 0);
    assert_eq!(exchange.position(), size("0.005"));
    f.runtime.stop();
}

fn a_position_closed_elsewhere_stops_the_order(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let whole = previewed(&f, close(exchange, "0.005"));
    assert_eq!(whole.approved.effect, Some(PositionEffect::Closes));
    // One that waits, without the exchange's own guard: it would now open a short.
    let bare = previewed(&f, waiting_sell(exchange, "0.005"));
    exchange.set_position(Decimal::ZERO);
    for draft in [whole, bare] {
        let error = f.runtime.submit(draft, f.account()).wait().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
        assert!(error.to_string().contains("Nothing was sent"), "{error}");
    }
    assert_eq!(exchange.order_posts(), 0);
    assert!(
        f.snapshot().pending.is_empty(),
        "nothing waits to be confirmed"
    );
    f.runtime.stop();
}

/// Sent as it is it would close the position, and open one if that is gone a moment before. Neither the
/// preview nor the last look before sending lets it pass, whatever was approved.
fn a_close_at_once_that_is_not_reduce_only_is_not_sent(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    for amount in ["0.005", "0.002"] {
        let bare = OrderDraft {
            reduce_only: false,
            ..close(exchange, amount)
        };
        let preview = f.runtime.preview(bare.clone(), f.account()).wait();
        let preview = preview.expect("a preview");
        let said = |text: &str| preview.problems.iter().any(|p| p.text.contains(text));
        assert!(said("reduce only"), "{:?}", preview.problems);
        for approved in [preview.approved(), Default::default()] {
            let draft = OrderDraft {
                approved,
                ..bare.clone()
            };
            let error = f.runtime.submit(draft, f.account()).wait().unwrap_err();
            assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
            assert!(error.to_string().contains("reduce only"), "{error}");
        }
    }
    assert_eq!(exchange.order_posts(), 0);
    assert_eq!(exchange.position(), size("0.005"));
    f.runtime.stop();
}

/// A sell of 0.008 against a long of 0.005 opens a short of 0.003. If the long is only 0.002 by then,
/// it would open one of 0.006, which takes twice the margin.
fn an_order_that_turns_a_position_round_opens_no_more_than_was_shown(
    exchange: &dyn MarginExchange,
) {
    let f = with_long(exchange, "0.005");
    let round = OrderDraft {
        reduce_only: false,
        ..close(exchange, "0.008")
    };
    let seen = previewed(&f, round.clone());
    assert_eq!(seen.approved.effect, Some(PositionEffect::Flips));
    assert_eq!(seen.approved.held, Some(size("0.005")));
    exchange.set_position(size("0.002"));
    let mut unseen = seen.clone();
    unseen.approved.held = None;
    for draft in [seen.clone(), unseen] {
        let error = f.runtime.submit(draft, f.account()).wait().unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
        assert!(error.to_string().contains("position changed"), "{error}");
    }
    assert_eq!(exchange.order_posts(), 0);
    // A larger one is turned round as well, and less is opened than was shown.
    exchange.set_position(size("0.006"));
    let sent = f.runtime.submit(seen, f.account()).wait();
    assert!(sent.is_ok(), "{sent:?}");
    assert_eq!(exchange.position(), size("-0.002"));
    f.runtime.stop();
}

fn an_order_that_opens_needs_a_leverage_that_was_seen(exchange: &dyn MarginExchange) {
    let f = Fixture::start(exchange);
    f.wait_live();
    let mut draft = previewed(&f, exchange.draft());
    assert_eq!(draft.approved.effect, Some(PositionEffect::Opens));
    draft.approved.margin = None;
    let error = f.runtime.submit(draft, f.account()).wait().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    assert!(error.to_string().contains("leverage"), "{error}");
    assert_eq!(exchange.order_posts(), 0);
    f.runtime.stop();
}

fn a_listed_order_says_whether_it_closes_the_position(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let send = |draft| {
        let placed = f.runtime.submit(draft, f.account()).wait();
        placed.expect("the order is taken").order_id.0
    };
    let stop = send(previewed(&f, stop_loss(exchange, "0.005")));
    let bare = send(previewed(&f, waiting_sell(exchange, "0.005")));
    for (id, closes) in [(stop, Closes::Yes), (bare, Closes::No)] {
        f.wait_order(&id, "the order", |v| v.order.status == OrderStatus::Open);
        let snapshot = f.snapshot();
        let mut listed = snapshot.working_orders();
        let order = listed.find(|v| v.order.id.0 == id).expect("listed");
        assert_eq!(order.order.closes(&snapshot.positions[0]), closes);
    }
    f.runtime.stop();
}

/// Checked at one leverage, sent at another: changed on the exchange's own page, say.
fn a_leverage_that_changed_stops_an_order_that_opens(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let more = previewed(&f, exchange.draft());
    assert_eq!(more.approved.effect, Some(PositionEffect::Increases));
    let close = previewed(&f, close(exchange, "0.002"));
    let now = read_margin(&f).terms;
    assert_eq!(more.approved.margin, Some(now));
    set_leverage(&f, now, other(now)).expect("changed");
    let error = f
        .runtime
        .submit(more, f.account())
        .wait()
        .expect_err("not what was approved");
    assert_eq!(error.kind, ErrorKind::Invalid);
    let text = error.to_string();
    assert!(
        text.contains(&now.to_string()) && text.contains(&other(now).to_string()),
        "{text}"
    );
    assert_eq!(exchange.order_posts(), 0);
    // Closing takes no margin, so it is not held up.
    f.runtime
        .submit(close, f.account())
        .wait()
        .expect("a close is a close at any leverage");
    // Checked again, it goes out.
    let again = previewed(&f, exchange.draft());
    assert!(f.runtime.submit(again, f.account()).wait().is_ok());
    f.runtime.stop();
}

/// A long with a stop loss, and a limit sell added to take the profit. The stop fires. The limit has
/// nothing left to sell and must not open a short.
fn an_order_that_waits_against_a_position_ends_with_it(exchange: &dyn MarginExchange) {
    use crate::model::ticket::{TicketContext, TicketDraft};
    let f = with_long(exchange, "0.005");
    let send = |draft| {
        let placed = f.runtime.submit(draft, f.account()).wait();
        placed.expect("the order is taken").order_id.0
    };
    let stop = send(previewed(&f, stop_loss(exchange, "0.005")));

    // As the interface makes it: nobody touched the switch.
    let mut ticket = TicketDraft::new(Side::Sell);
    ticket.size_text = "0.005".to_owned();
    ticket.price_text = exchange.target_price().to_string();
    let snapshot = f.snapshot();
    let product = exchange.draft().product;
    let spec = snapshot.product(&product).expect("the market").clone();
    let ctx = TicketContext {
        spec: &spec,
        caps: snapshot.capabilities_of(&product).expect("its rules"),
        quote: None,
        balances: &[],
        positions: &snapshot.positions,
        fees: None,
        now_ms: spec.fetched_ms,
    };
    assert!(ticket.only_reduces(&ctx), "by itself");
    let limit = send(previewed(&f, ticket.build(&ctx).expect("an order")));

    exchange.reach(&stop);
    assert_eq!(exchange.position(), Decimal::ZERO);
    exchange.reach(&limit);
    assert_eq!(exchange.position(), Decimal::ZERO, "no short was opened");
    f.runtime.refresh();
    f.wait_order(&limit, "the end of the limit order", |v| {
        v.order.status == OrderStatus::Cancelled && v.order.filled_size.is_zero()
    });
    f.runtime.stop();
}

fn a_close_fills_in_part(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    exchange.thin_book(size("0.002"));
    let draft = previewed(&f, close(exchange, "0.005"));
    let placed = f
        .runtime
        .submit(draft, f.account())
        .wait()
        .expect("the order is taken");
    f.wait_order(&placed.order_id.0, "the end of the close", |v| {
        v.order.status == OrderStatus::Cancelled && v.order.filled_size == size("0.002")
    });
    wait_until("what is left of the position", || {
        shown(&f) == Some(size("0.003"))
    });
    assert!(
        !f.notices.kinds().contains(&NoticeKind::Filled),
        "it is not called filled"
    );
    f.runtime.stop();
}

fn a_stop_loss_whose_answer_is_lost_is_found(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let draft = previewed(&f, stop_loss(exchange, "0.005"));
    exchange.lose_next_order_reply();
    let error = f.runtime.submit(draft, f.account()).wait().unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    wait_until("the stop loss to be found", || {
        f.snapshot().pending.is_empty()
            && f.snapshot().working_orders().any(|v| {
                v.order.order_type == OrderType::StopMarket
                    && v.order.stop_price == Some(exchange.stop_price())
            })
    });
    assert_eq!(exchange.orders_created(), 1);
    assert_eq!(exchange.order_posts(), 1, "it is never sent again");
    f.runtime.stop();
}

fn read_margin(f: &Fixture<'_>) -> MarketMargin {
    f.runtime
        .market_margin(f.exchange.draft().product)
        .wait()
        .expect("the leverage")
}

fn set_leverage(
    f: &Fixture<'_>,
    from: MarginTerms,
    to: MarginTerms,
) -> Result<MarketMargin, BrokerError> {
    let change = LeverageChange { from, to };
    f.runtime
        .set_leverage(f.exchange.draft().product, change, f.account())
        .wait()
}

/// Another leverage than the one in force, that the market allows.
fn other(now: MarginTerms) -> MarginTerms {
    MarginTerms {
        leverage: if now.leverage == 2 { 3 } else { 2 },
        ..now
    }
}

fn a_refused_change_of_leverage_changes_nothing(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let before = read_margin(&f);
    let now = before.terms;
    exchange.refuse_next_leverage();
    let error = set_leverage(&f, now, other(now)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected, "{error}");
    assert_eq!(read_margin(&f).terms, now);
    assert_eq!(exchange.leverage_requests(), 1);
    // What could only be refused, and what is about something else than the user saw, is not sent.
    for (from, leverage) in [
        (now, 0),
        (now, before.max_leverage + 1),
        (now, now.leverage),
        (other(now), before.max_leverage),
    ] {
        let to = MarginTerms { leverage, ..now };
        let error = set_leverage(&f, from, to).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid, "{error}");
    }
    assert_eq!(exchange.leverage_requests(), 1);
    // And one that is taken is in force, for the position too.
    let after = set_leverage(&f, now, other(now)).expect("changed");
    assert_eq!(after.terms, other(now));
    wait_until("the position's own leverage", || {
        f.snapshot().positions.first().and_then(|p| p.leverage)
            == Some(Decimal::from(other(now).leverage))
    });
    f.runtime.stop();
}

fn a_change_of_leverage_whose_answer_is_lost_is_looked_up(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let now = read_margin(&f).terms;
    exchange.lose_next_leverage_reply();
    let after = set_leverage(&f, now, other(now)).expect("found to be done");
    assert_eq!(after.terms, other(now));
    assert_eq!(exchange.leverage_requests(), 1);
    // One that never arrived is not called done, and not repeated.
    let now = after.terms;
    exchange.lose_next_request();
    let error = set_leverage(&f, now, other(now)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert!(error.to_string().contains("not in force"), "{error}");
    assert_eq!(read_margin(&f).terms, now);
    assert_eq!(exchange.leverage_requests(), 2);
    // Nor is anything claimed when it cannot be read either.
    exchange.lose_leverage_for_good();
    let error = set_leverage(&f, now, other(now)).unwrap_err();
    assert_eq!(error.kind, ErrorKind::OutcomeUnknown);
    assert!(error.to_string().contains("may or may not"), "{error}");
    f.runtime.stop();
}

fn a_market_with_isolated_margin_only(exchange: &dyn MarginExchange) {
    exchange.allow_isolated_only();
    let f = with_long(exchange, "0.005");
    let margin = read_margin(&f);
    assert_eq!(margin.modes, [MarginMode::Isolated]);
    assert_eq!(margin.terms.mode, MarginMode::Isolated);
    let cross = MarginTerms {
        mode: MarginMode::Cross,
        ..margin.terms
    };
    let error = set_leverage(&f, margin.terms, cross).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Invalid);
    assert_eq!(exchange.leverage_requests(), 0);
    // Its leverage can be changed all the same.
    assert!(set_leverage(&f, margin.terms, other(margin.terms)).is_ok());
    f.runtime.stop();
}

fn the_exchange_refuses_a_close_with_nothing_to_close(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let draft = previewed(&f, close(exchange, "0.005"));
    // After the last look at the position, so only the exchange can stop it.
    exchange.close_before_next_order();
    let error = f.runtime.submit(draft, f.account()).wait().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Rejected, "{error}");
    assert_eq!(exchange.orders_created(), 0);
    assert_eq!(exchange.position(), Decimal::ZERO, "no position was opened");
    assert!(f.snapshot().pending.is_empty());
    f.runtime.stop();
}

fn a_liquidation_while_an_order_rests_is_told_once(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let draft = previewed(&f, stop_loss(exchange, "0.005"));
    let placed = f
        .runtime
        .submit(draft, f.account())
        .wait()
        .expect("the stop loss is taken");
    f.wait_order(&placed.order_id.0, "the stop loss", |v| {
        v.order.status == OrderStatus::Open
    });
    exchange.liquidate();
    wait_until("the position to be gone", || shown(&f).is_none());
    f.wait_order(&placed.order_id.0, "the end of the stop loss", |v| {
        v.order.status == OrderStatus::Cancelled && v.order.reason.is_some()
    });
    let told = || {
        let notices = f.notices.0.lock().expect("notices");
        notices
            .iter()
            .filter(|n| n.kind == NoticeKind::Liquidated)
            .map(|n| (n.order.side, n.order.filled_size))
            .collect::<Vec<_>>()
    };
    wait_until("the notice", || !told().is_empty());
    f.runtime.refresh();
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert_eq!(
        told(),
        [(Side::Sell, size("0.005"))],
        "one notice for the whole of it"
    );
    f.runtime.stop();
}

fn a_position_that_changed_while_the_stream_was_down_is_read(exchange: &dyn MarginExchange) {
    let f = with_long(exchange, "0.005");
    let connections = exchange.stream_connections();
    exchange.drop_stream();
    exchange.set_position(size("-0.002"));
    wait_until("a second stream connection", || {
        exchange.stream_connections() > connections
    });
    wait_until("the new position", || {
        f.snapshot().positions.first().is_some_and(|p| {
            p.size == size("0.002") && p.side == crate::model::position::PositionSide::Short
        })
    });
    wait_until("live again", || f.snapshot().is_live());
    f.runtime.stop();
}
