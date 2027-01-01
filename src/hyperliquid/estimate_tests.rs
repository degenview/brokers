use super::*;
use crate::model::types::{OrderSize, ProductId};

fn d(text: &str) -> Decimal {
    text.parse().unwrap()
}

/// Bids 89,999 (0.5) and 89,990 (2); asks 90,010 (0.4) and 90,020 (3).
fn book() -> BookDto {
    serde_json::from_value(serde_json::json!({"coin": "@142", "time": 1, "levels": [
        [{"px": "89999", "sz": "0.5", "n": 1}, {"px": "89990", "sz": "2", "n": 1}],
        [{"px": "90010", "sz": "0.4", "n": 1}, {"px": "90020", "sz": "3", "n": 1}]
    ]}))
    .unwrap()
}

fn empty() -> BookDto {
    let mut book = book();
    book.levels = vec![Vec::new(), Vec::new()];
    book
}

const RATES: Rates = Rates {
    maker: Decimal::from_parts(4, 0, 0, false, 4),
    taker: Decimal::from_parts(7, 0, 0, false, 4),
};

fn draft(side: Side, kind: OrderKind) -> OrderDraft {
    OrderDraft {
        product: ProductId::new("@142"),
        side,
        kind,
        approved: Default::default(),
        reduce_only: false,
    }
}

fn limit(side: Side, price: &str, size: &str, tif: TimeInForce, post_only: bool) -> OrderDraft {
    draft(
        side,
        OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif,
            post_only,
        },
    )
}

fn market(side: Side, size: &str) -> OrderDraft {
    draft(
        side,
        OrderKind::Market {
            size: OrderSize::Base(d(size)),
        },
    )
}

fn listing() -> Listing {
    Listing {
        asset: 10_142,
        base: "UBTC".to_owned(),
        quote: "USDC".to_owned(),
        size_step: d("0.00001"),
        figures: PriceFigures {
            digits: 5,
            finest: d("0.001"),
        },
    }
}

fn on(book: &BookDto, draft: &OrderDraft, rates: Option<Rates>) -> OrderPreview {
    estimate(draft, book, rates, &listing(), Kind::Spot)
}

fn preview(draft: &OrderDraft) -> OrderPreview {
    on(&book(), draft, Some(RATES))
}

fn codes(preview: &OrderPreview) -> Vec<&str> {
    preview
        .problems
        .iter()
        .filter_map(|p| p.code.as_deref())
        .collect()
}

const GTC: TimeInForce = TimeInForce::GoodTilCancelled;
const IOC: TimeInForce = TimeInForce::ImmediateOrCancel;

#[test]
fn a_resting_order_costs_its_own_price_and_the_maker_rate() {
    let rests = preview(&limit(Side::Buy, "90000", "0.1", GTC, false));
    assert!(rests.is_acceptable());
    assert_eq!(rests.quote_size, Some(d("9000")));
    assert_eq!(rests.fees, Some(d("3.6")));
    assert_eq!(rests.estimated_average_price, Some(d("90000")));
    assert_eq!(
        (rests.best_bid, rests.best_ask),
        (Some(d("89999")), Some(d("90010")))
    );
    assert_eq!(rests.worst_price, None);
    // A buyer pays the value and is told that the fee comes out of what arrives.
    assert_eq!(rests.order_total, Some(d("9000")));
    assert_eq!(rests.warnings.len(), 1);
    assert!(
        rests.warnings[0].contains("0.00004 UBTC less"),
        "{:?}",
        rests.warnings
    );
    // A seller receives what is left of the fee.
    let sells = preview(&limit(Side::Sell, "90100", "0.1", GTC, true));
    assert_eq!(sells.order_total, Some(d("9006.396")));
    assert!(sells.is_acceptable() && sells.warnings.is_empty());
}

#[test]
fn an_order_that_crosses_takes_what_is_there_and_rests_with_the_remainder() {
    let crosses = preview(&limit(Side::Buy, "90010", "1", GTC, false));
    assert!(crosses.is_acceptable());
    assert_eq!(crosses.quote_size, Some(d("90010")));
    // 0.4 at the taker rate, 0.6 at the maker rate.
    assert_eq!(
        crosses.fees,
        Some(d("36004") * d("0.0007") + d("54006") * d("0.0004"))
    );
    // Nothing waits in an immediate order: only what trades is counted.
    let immediate = preview(&limit(Side::Buy, "90010", "1", IOC, false));
    assert_eq!(immediate.quote_size, Some(d("36004")));
}

#[test]
fn a_market_order_walks_the_book_and_says_what_it_really_is() {
    let buy = preview(&market(Side::Buy, "1"));
    assert_eq!(buy.quote_size, Some(d("90016")));
    assert_eq!(buy.estimated_average_price, Some(d("90016")));
    // From the middle of the book, 90,004.5.
    assert_eq!(buy.slippage, Some(d("0.000128")));
    assert_eq!(buy.worst_price, Some(d("94504")));
    assert!(buy.is_acceptable());
    assert!(
        buy.warnings[0].contains("94504 USDC"),
        "{}",
        buy.warnings[0]
    );
    assert_eq!(
        preview(&market(Side::Sell, "1")).worst_price,
        Some(d("85505"))
    );
    // More than the book shows within the bound.
    let deep = preview(&market(Side::Buy, "5"));
    assert_eq!(deep.quote_size, Some(d("36004") + d("270060")));
    assert!(
        deep.warnings
            .iter()
            .any(|w| w.contains("3.4 of this order's 5"))
    );
}

fn wide(bid: &str, ask: &str) -> BookDto {
    serde_json::from_value(serde_json::json!({"coin": "@41", "time": 1, "levels": [
        [{"px": bid, "sz": "282.6", "n": 1}], [{"px": ask, "sz": "8859.8", "n": 1}]
    ]}))
    .unwrap()
}

/// FUN/USDC as it stood on 2026-12-30: the best offer was 31% above the middle, and a bound measured
/// from that offer another 5%.
#[test]
fn a_market_order_on_a_wide_book_is_refused_and_on_a_rather_wide_one_warned_of() {
    let order = market(Side::Buy, "8000");
    let refused = on(&wide("0.0018306", "0.003469"), &order, Some(RATES));
    assert_eq!(codes(&refused), ["BOOK_TOO_WIDE"]);
    assert!(
        refused.problems[0].text.contains("30.9%"),
        "{}",
        refused.problems[0].text
    );
    assert_eq!(refused.worst_price, None);

    let warned = on(&wide("100", "104"), &market(Side::Buy, "1"), None);
    assert!(warned.is_acceptable());
    assert_eq!(warned.slippage, Some(d("0.019608")));
    assert!(
        warned
            .warnings
            .iter()
            .any(|w| w.contains("2% from its middle"))
    );
    // Nothing on its own side: no middle, so no idea of a fair price.
    let mut alone = wide("100", "101");
    alone.levels[0].clear();
    assert_eq!(
        codes(&on(&alone, &market(Side::Buy, "1"), None)),
        ["NO_MIDDLE"]
    );
}

#[test]
fn an_empty_book_has_nothing_for_a_market_order() {
    let nothing = on(&empty(), &market(Side::Sell, "1"), Some(RATES));
    assert_eq!(codes(&nothing), ["NO_LIQUIDITY"]);
    assert_eq!((nothing.order_total, nothing.quote_size), (None, None));
    // A limit order can be the first on the book.
    let first = limit(Side::Sell, "90000", "1", GTC, false);
    assert!(on(&empty(), &first, None).is_acceptable());
}

/// A figure past what a decimal can hold ends in "not known", never in a stopped worker.
#[test]
fn absurd_figures_are_survived() {
    let mut book = book();
    for level in book.levels.iter_mut().flatten() {
        level.px = Decimal::MAX;
        level.sz = Decimal::MAX;
    }
    let huge = "7922816251426433759354395033";
    for order in [
        market(Side::Buy, huge),
        limit(Side::Buy, huge, huge, GTC, false),
        limit(Side::Sell, "1", huge, IOC, false),
    ] {
        let _ = on(&book, &order, Some(RATES));
    }
}

#[test]
fn what_hyperliquid_would_refuse_is_said_before_it_is_sent() {
    let takes = preview(&limit(Side::Buy, "90010", "1", GTC, true));
    assert_eq!(codes(&takes), ["WOULD_TAKE"]);
    let waits = preview(&limit(Side::Sell, "90000", "1", IOC, false));
    assert_eq!(codes(&waits), ["WOULD_NOT_FILL"]);
    let small = preview(&limit(Side::Buy, "90000", "0.0001", GTC, false));
    assert_eq!(codes(&small), ["BELOW_MINIMUM"]);
    assert!(small.problems[0].text.contains("10 USDC"));
    assert_eq!(
        codes(&preview(&market(Side::Buy, "0.0001"))),
        ["BELOW_MINIMUM"]
    );
    // Ten exactly is enough.
    assert!(preview(&limit(Side::Buy, "80000", "0.000125", GTC, false)).is_acceptable());
}

#[test]
fn without_the_accounts_rates_no_fee_and_no_total_is_guessed() {
    let order = limit(Side::Buy, "90000", "0.1", GTC, false);
    let unknown = on(&book(), &order, None);
    assert_eq!((unknown.fees, unknown.order_total), (None, None));
    assert_eq!(unknown.quote_size, Some(d("9000")));
}

#[test]
fn an_answer_that_says_nothing_known_leaves_the_outcome_open() {
    let read = |json: serde_json::Value| placed(&json);
    let state = |state: serde_json::Value| serde_json::json!({"type": "order", "data": {"statuses": [state]}});
    assert!(matches!(
        read(state(
            serde_json::json!({"resting": {"oid": 5, "cloid": "0x"}})
        )),
        Ok(PlacedDto::Resting { oid: 5 })
    ));
    for odd in [
        serde_json::Value::Null,
        serde_json::json!({"type": "default"}),
        serde_json::json!({"type": "order", "data": {"statuses": []}}),
        state(serde_json::json!("waitingForFill")),
        state(serde_json::json!({"resting": {}})),
    ] {
        assert_eq!(
            read(odd.clone()).unwrap_err().kind,
            ErrorKind::OutcomeUnknown,
            "{odd}"
        );
    }
}

#[test]
fn each_cancel_has_its_own_answer_and_a_missing_one_is_unknown() {
    let answer = |states: serde_json::Value| serde_json::json!({"data": {"statuses": states}});
    let gone = serde_json::json!({"error": "Order was never placed, already canceled, or filled."});
    let mixed = cancelled(&answer(serde_json::json!(["success", gone, 5])), 3);
    assert_eq!(mixed[0], CancelOutcome::Requested);
    assert!(matches!(mixed[1], CancelOutcome::Rejected(_)));
    assert!(matches!(mixed[2], CancelOutcome::Unknown(_)));
    // One error for the whole action.
    let whole = cancelled(&answer(serde_json::json!([gone])), 3);
    assert!(
        whole
            .iter()
            .all(|o| matches!(o, CancelOutcome::Rejected(_)))
    );
    // One success says nothing of the others.
    let short = cancelled(&answer(serde_json::json!(["success"])), 2);
    assert!(matches!(short[1], CancelOutcome::Unknown(_)));
}
