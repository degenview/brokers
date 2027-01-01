//! Between this crate's trading vocabulary and Alpaca's: symbols in, order parameters out, orders,
//! fills and market rules back in.
//!
//! **Names.** Alpaca names a US stock or ETF by its ticker, upper case, with a dot for a share class
//! (`AAPL`, `BRK.B`). That is this crate's [`ProductId`]; the base asset is the ticker and the
//! quote asset is always `USD`. An order's id is Alpaca's own UUID.
//! Money is a [`Decimal`] throughout and an order goes out with exactly the digits the user
//! confirmed.

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::wire::{AssetDto, FillDto, OrderDto, opt_decimal, parse_time_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize, OrderStatus,
    OrderType, ProductId, ProductSpec, REPLACED_REASON, Restrictions, Side, StopDirection,
    TimeInForce,
};

/// A ticker as Alpaca names it, from the ways a chart may spell it: `aapl`, `BRK.B`. Anything
/// that is not a plain ticker (a crypto pair with a slash, a dash, a space) is not read: another
/// spelling is another market.
pub fn symbol_of(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_uppercase();
    let mut chars = text.chars();
    let first = chars.next()?;
    let plain = first.is_ascii_uppercase()
        && text.len() <= 10
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '.')
        && !text.ends_with('.')
        && !text.contains("..");
    plain.then_some(text)
}

/// Whether `id` is a UUID with dashes, the only shape of an Alpaca order id. Checked before an id
/// goes into a request path.
pub fn is_order_id(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// Alpaca's `client_order_id` is 1 to 128 characters; ours are UUIDs. Anything else printable and
/// short is passed as it is, anything else is refused before it is sent.
pub fn client_id_ok(id: &str) -> bool {
    !id.is_empty() && id.len() <= 128 && id.chars().all(|c| c.is_ascii_graphic())
}

fn side_text(side: Side) -> &'static str {
    match side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    }
}

pub fn side_from(text: &str) -> Option<Side> {
    match text {
        "buy" => Some(Side::Buy),
        // `sell_short` is how a fill that opens a short position is written.
        "sell" | "sell_short" => Some(Side::Sell),
        _ => None,
    }
}

fn tif_text(tif: TimeInForce) -> Result<&'static str> {
    match tif {
        TimeInForce::Day => Ok("day"),
        TimeInForce::GoodTilCancelled => Ok("gtc"),
        TimeInForce::ImmediateOrCancel => Ok("ioc"),
        TimeInForce::FillOrKill => Ok("fok"),
        TimeInForce::GoodTilDate(_) => Err(BrokerError::unsupported(
            "Alpaca has no good-till-date orders for stocks.",
        )),
    }
}

fn tif_from(text: &str) -> Option<TimeInForce> {
    match text {
        "day" => Some(TimeInForce::Day),
        "gtc" => Some(TimeInForce::GoodTilCancelled),
        "ioc" => Some(TimeInForce::ImmediateOrCancel),
        "fok" => Some(TimeInForce::FillOrKill),
        // On-open and on-close auctions (`opg`, `cls`) are not offered here.
        _ => None,
    }
}

/// The direction Alpaca gives a stop: a buy stop triggers when the price rises to it, a sell stop
/// when it falls to it. Alpaca has no other.
pub fn native_direction(side: Side) -> StopDirection {
    match side {
        Side::Buy => StopDirection::Up,
        Side::Sell => StopDirection::Down,
    }
}

fn whole(size: Decimal) -> bool {
    size == size.trunc()
}

/// Alpaca takes part of a share only in an order that lasts the day.
fn check_fractional(size: Decimal, tif: TimeInForce) -> Result<()> {
    if !whole(size) && tif != TimeInForce::Day {
        return Err(BrokerError::invalid(
            "Alpaca takes part of a share only in an order that lasts the day. Choose a day order, or a whole number of shares.",
        ));
    }
    Ok(())
}

/// The body of a place request, in Alpaca's words. `client_id` is the id we chose for the order.
///
/// A market order always lasts the day (the only time in force a part of a share or an amount of
/// money may have, and the one a whole-share market order uses by default). Extended-hours
/// trading, brackets and trailing stops are not offered, so none of their fields are sent.
pub fn order_body(draft: &OrderDraft, client_id: &str) -> Result<Value> {
    // Stocks and ETFs only, spelt as Alpaca spells them: a crypto pair (`BTC/USD`) or another
    // spelling of a ticker is another asset, and sending it would trade that.
    if symbol_of(draft.product.as_str()).as_deref() != Some(draft.product.as_str()) {
        return Err(BrokerError::unsupported(format!(
            "{} is not a stock or ETF ticker, so it is not traded here.",
            draft.product
        )));
    }
    let mut body = Map::new();
    body.insert("symbol".into(), json!(draft.product.as_str()));
    body.insert("side".into(), json!(side_text(draft.side)));
    body.insert("client_order_id".into(), json!(client_id));
    // A sale only closes a position. Alpaca refuses a `sell_to_close` that would open a short
    // ("position intent mismatch"), so a position closed elsewhere between the preview and the
    // send cannot turn the confirmed sale into a short. (Measured on a paper account.)
    if draft.side == Side::Sell {
        body.insert("position_intent".into(), json!("sell_to_close"));
    }
    match &draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market { size } => {
            body.insert("type".into(), json!("market"));
            body.insert("time_in_force".into(), json!("day"));
            match size {
                OrderSize::Base(quantity) => {
                    body.insert("qty".into(), json!(quantity.to_string()));
                }
                OrderSize::Quote(amount) => {
                    if draft.side == Side::Sell {
                        return Err(BrokerError::invalid(
                            "A market sell is sized in shares, not in dollars.",
                        ));
                    }
                    body.insert("notional".into(), json!(amount.to_string()));
                }
            }
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            if *post_only {
                return Err(BrokerError::unsupported(
                    "Post-only orders are not available for stocks.",
                ));
            }
            let text = tif_text(*tif)?;
            check_fractional(*base_size, *tif)?;
            body.insert("type".into(), json!("limit"));
            body.insert("time_in_force".into(), json!(text));
            body.insert("qty".into(), json!(base_size.to_string()));
            body.insert("limit_price".into(), json!(price.to_string()));
        }
        OrderKind::StopLimit {
            base_size,
            stop_price,
            limit_price,
            direction,
            tif,
        } => {
            if *direction != native_direction(draft.side) {
                return Err(BrokerError::unsupported(
                    "Alpaca triggers a buy stop when the price rises to it and a sell stop when the price falls to it. A stop on the other side of the market cannot be placed here.",
                ));
            }
            if !matches!(tif, TimeInForce::Day | TimeInForce::GoodTilCancelled) {
                return Err(BrokerError::unsupported(
                    "A stop-limit order at Alpaca lasts the day or until cancelled.",
                ));
            }
            let text = tif_text(*tif)?;
            check_fractional(*base_size, *tif)?;
            body.insert("type".into(), json!("stop_limit"));
            body.insert("time_in_force".into(), json!(text));
            body.insert("qty".into(), json!(base_size.to_string()));
            body.insert("stop_price".into(), json!(stop_price.to_string()));
            body.insert("limit_price".into(), json!(limit_price.to_string()));
        }
    }
    Ok(Value::Object(body))
}

/// What an order's `status` says, and the reason to show when it ended without a fill. The
/// statuses are those of Alpaca's `OrderStatus`; one this crate does not know is `Unknown`, which
/// is treated as still working.
pub fn status(text: &str, fully_filled: bool) -> (OrderStatus, Option<String>) {
    match text {
        "new" | "partially_filled" | "done_for_day" => (OrderStatus::Open, None),
        // Received but not yet at an exchange (seen out of hours), or waiting on a review.
        "accepted" | "pending_new" | "accepted_for_bidding" | "pending_review" | "held" => {
            (OrderStatus::Pending, None)
        }
        "pending_cancel" => (OrderStatus::CancelQueued, None),
        "pending_replace" => (OrderStatus::EditQueued, None),
        "filled" => (OrderStatus::Filled, None),
        "canceled" => (OrderStatus::Cancelled, None),
        "expired" => (OrderStatus::Expired, None),
        "replaced" => (OrderStatus::Cancelled, Some(REPLACED_REASON.to_owned())),
        "rejected" => (
            OrderStatus::Failed,
            Some("Alpaca rejected the order.".to_owned()),
        ),
        // Finished for the day with settlement still to calculate: filled if it filled.
        "calculated" if fully_filled => (OrderStatus::Filled, None),
        _ => (OrderStatus::Unknown, None),
    }
}

fn order_type(dto: &OrderDto) -> OrderType {
    // A leg of a bracket or one-triggers-other order, or a multi-leg one, is shown and cancelled
    // but never edited here, whatever type it has.
    if matches!(
        dto.order_class.as_deref(),
        Some("bracket" | "oco" | "oto" | "mleg")
    ) {
        return OrderType::Other;
    }
    match dto.kind.as_str() {
        "market" => OrderType::Market,
        "limit" => OrderType::Limit,
        "stop_limit" => OrderType::StopLimit,
        // Stop-market, trailing stops and the rest.
        _ => OrderType::Other,
    }
}

/// An order of Alpaca's as this crate sees it. `None` when it is not a US stock or ETF order or is
/// unreadable.
pub fn order_from(dto: &OrderDto) -> Option<LiveOrder> {
    if dto.id.is_empty() || dto.symbol.is_empty() {
        return None;
    }
    if dto
        .asset_class
        .as_deref()
        .is_some_and(|class| !class.is_empty() && class != "us_equity")
    {
        return None;
    }
    let side = side_from(&dto.side)?;
    let quantity = opt_decimal(&dto.qty);
    let notional = opt_decimal(&dto.notional);
    let filled = opt_decimal(&dto.filled_qty).unwrap_or(Decimal::ZERO);
    let average = opt_decimal(&dto.filled_avg_price).filter(|price| *price > Decimal::ZERO);
    let (status, reason) = status(&dto.status, quantity.is_some_and(|q| filled >= q));
    let order_type = order_type(dto);
    let size = match (quantity, notional) {
        (Some(quantity), _) => Some(OrderSize::Base(quantity)),
        (None, Some(amount)) => Some(OrderSize::Quote(amount)),
        (None, None) => None,
    };
    let stop = matches!(order_type, OrderType::StopLimit);
    Some(LiveOrder {
        id: OrderId::new(dto.id.as_str()),
        client_id: dto
            .client_order_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(ClientOrderId::new),
        product: ProductId::new(dto.symbol.to_ascii_uppercase()),
        side,
        order_type,
        status,
        tif: tif_from(&dto.time_in_force),
        size,
        limit_price: opt_decimal(&dto.limit_price),
        stop_price: opt_decimal(&dto.stop_price),
        stop_direction: stop.then(|| native_direction(side)),
        post_only: false,
        filled_size: filled,
        filled_value: average.map_or(Decimal::ZERO, |price| filled * price),
        average_price: average,
        // Alpaca states no fee on an order: stock trades are commission-free, and the small
        // regulatory fees on a sale are billed later as account activities.
        fees: Decimal::ZERO,
        created_ms: dto
            .submitted_at
            .as_deref()
            .or(dto.created_at.as_deref())
            .and_then(parse_time_ms),
        updated_ms: dto.updated_at.as_deref().and_then(parse_time_ms),
        reason,
        // Alpaca does not say whether a stop has triggered.
        acts_on: Default::default(),
        stop_triggered: false,
    })
}

/// A fill (an `activity_type` of `FILL`) as this crate sees it. `None` when unreadable.
pub fn fill_from(dto: &FillDto) -> Option<LiveFill> {
    if dto.id.is_empty() || dto.order_id.is_empty() || dto.symbol.is_empty() {
        return None;
    }
    // Corrections and busts are other activity types; only trades are fills.
    if !dto.kind.is_empty() && !matches!(dto.kind.as_str(), "fill" | "partial_fill") {
        return None;
    }
    Some(LiveFill {
        id: dto.id.clone(),
        order_id: OrderId::new(dto.order_id.as_str()),
        product: ProductId::new(dto.symbol.to_ascii_uppercase()),
        side: side_from(&dto.side)?,
        price: opt_decimal(&dto.price).filter(|price| *price > Decimal::ZERO)?,
        size: opt_decimal(&dto.qty).filter(|size| *size > Decimal::ZERO)?,
        fee: Decimal::ZERO,
        liquidity: None,
        time_ms: dto.transaction_time.as_deref().and_then(parse_time_ms)?,
        cause: Default::default(),
    })
}

/// The smallest part of a share Alpaca trades: nine decimal places.
pub fn fraction_step() -> Decimal {
    Decimal::new(1, 9)
}

/// A stock's rules. The tick is a cent: Alpaca (like the exchanges) quotes stocks at or above a
/// dollar in cents and below it in hundredths of a cent, and prices below a dollar are not
/// offered at their finer tick here, because the asset list carries no price to tell which a stock
/// is. A stock that cannot be traded is listed with the reason.
pub fn spec_from(dto: &AssetDto, now_ms: i64) -> Option<ProductSpec> {
    let symbol = symbol_of(&dto.symbol)?;
    if !dto.class.is_empty() && dto.class != "us_equity" {
        return None;
    }
    let fractional = dto.fractionable;
    let step = if fractional {
        fraction_step()
    } else {
        Decimal::ONE
    };
    let ipo = dto.attributes.iter().any(|attribute| attribute == "ipo");
    Some(ProductSpec {
        id: ProductId::new(symbol.clone()),
        base: symbol.clone(),
        quote: "USD".to_owned(),
        display_name: if dto.name.trim().is_empty() {
            symbol
        } else {
            dto.name.trim().to_owned()
        },
        price_increment: Decimal::new(1, 2),
        price_figures: None,
        base_increment: step,
        base_min: step,
        base_max: None,
        // Alpaca takes an amount of money from a dollar up, in cents.
        quote_increment: Decimal::new(1, 2),
        quote_min: Decimal::ONE,
        quote_max: None,
        restrictions: Restrictions {
            trading_disabled: !dto.tradable,
            offline: dto.status != "active",
            // A stock that has not begun to trade takes limit orders only.
            limit_only: ipo,
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::StopDirection;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn draft(kind: OrderKind, side: Side) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("AAPL"),
            side,
            kind,
            approved: Default::default(),
            reduce_only: false,
        }
    }

    fn limit(size: &str, price: &str, tif: TimeInForce) -> OrderKind {
        OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif,
            post_only: false,
        }
    }

    #[test]
    fn tickers_are_read_whatever_their_case_and_nothing_else_is() {
        assert_eq!(symbol_of("aapl").as_deref(), Some("AAPL"));
        assert_eq!(symbol_of(" BRK.B ").as_deref(), Some("BRK.B"));
        for bad in [
            "",
            "BTC/USD",
            "BRK-B",
            "A B",
            "1AAPL",
            "AAPL.",
            "A..B",
            "TOOLONGTICKER",
            "AAPL;",
            "../etc",
            "AAPL/orders",
        ] {
            assert_eq!(symbol_of(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_a_uuid_goes_into_a_request_path() {
        assert!(is_order_id("61e69015-8549-4bfd-b9c3-01e75843f47d"));
        for bad in [
            "",
            "abc",
            "../v2/account",
            "61e69015-8549-4bfd-b9c3-01e75843f47",
            "61e69015-8549-4bfd-b9c3-01e75843f47d/x",
        ] {
            assert!(!is_order_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_limit_order_goes_out_with_the_digits_the_user_confirmed() {
        let body = order_body(
            &draft(
                limit("10", "150.10", TimeInForce::GoodTilCancelled),
                Side::Buy,
            ),
            "c1",
        )
        .unwrap();
        assert_eq!(
            body,
            json!({"symbol":"AAPL","side":"buy","client_order_id":"c1","type":"limit",
                "time_in_force":"gtc","qty":"10","limit_price":"150.10"})
        );
    }

    #[test]
    fn a_market_order_lasts_the_day_and_is_sized_in_shares_or_dollars() {
        let by_shares = order_body(
            &draft(
                OrderKind::Market {
                    size: OrderSize::Base(d("2.5")),
                },
                Side::Sell,
            ),
            "c",
        )
        .unwrap();
        assert_eq!(by_shares["type"], "market");
        assert_eq!(by_shares["time_in_force"], "day");
        assert_eq!(by_shares["qty"], "2.5");
        assert!(by_shares.get("notional").is_none());
        let by_dollars = order_body(
            &draft(
                OrderKind::Market {
                    size: OrderSize::Quote(d("25.00")),
                },
                Side::Buy,
            ),
            "c",
        )
        .unwrap();
        assert_eq!(by_dollars["notional"], "25.00");
        assert!(by_dollars.get("qty").is_none());
        assert!(
            order_body(
                &draft(
                    OrderKind::Market {
                        size: OrderSize::Quote(d("25"))
                    },
                    Side::Sell
                ),
                "c"
            )
            .is_err()
        );
    }

    #[test]
    fn part_of_a_share_is_a_day_order_only() {
        assert!(
            order_body(
                &draft(limit("0.5", "150", TimeInForce::Day), Side::Buy),
                "c"
            )
            .is_ok()
        );
        for tif in [
            TimeInForce::GoodTilCancelled,
            TimeInForce::ImmediateOrCancel,
            TimeInForce::FillOrKill,
        ] {
            let error = order_body(&draft(limit("0.5", "150", tif), Side::Buy), "c").unwrap_err();
            assert!(error.to_string().contains("day"), "{error}");
        }
        // A whole number of shares may last until cancelled.
        assert!(
            order_body(
                &draft(
                    limit("2.0", "150", TimeInForce::GoodTilCancelled),
                    Side::Buy
                ),
                "c"
            )
            .is_ok()
        );
    }

    #[test]
    fn what_alpaca_cannot_do_is_refused_before_anything_is_sent() {
        let post_only = OrderKind::Limit {
            base_size: d("1"),
            price: d("1"),
            tif: TimeInForce::GoodTilCancelled,
            post_only: true,
        };
        assert!(order_body(&draft(post_only, Side::Buy), "c").is_err());
        assert!(
            order_body(
                &draft(limit("1", "1", TimeInForce::GoodTilDate(1)), Side::Buy),
                "c"
            )
            .is_err()
        );
    }

    #[test]
    fn a_stop_triggers_the_way_alpaca_triggers_it() {
        let stop = |side, direction| {
            order_body(
                &draft(
                    OrderKind::StopLimit {
                        base_size: d("3"),
                        stop_price: d("140"),
                        limit_price: d("139.50"),
                        direction,
                        tif: TimeInForce::GoodTilCancelled,
                    },
                    side,
                ),
                "c",
            )
        };
        let sell = stop(Side::Sell, StopDirection::Down).unwrap();
        assert_eq!(sell["type"], "stop_limit");
        assert_eq!(sell["stop_price"], "140");
        assert_eq!(sell["limit_price"], "139.50");
        assert!(stop(Side::Buy, StopDirection::Up).is_ok());
        // A sell stop above the market (a take-profit) and a buy stop below it are not Alpaca's.
        assert!(stop(Side::Sell, StopDirection::Up).is_err());
        assert!(stop(Side::Buy, StopDirection::Down).is_err());
    }

    #[test]
    fn statuses_are_told_apart_and_the_unknown_ones_stay_working() {
        use OrderStatus as S;
        for (text, expected) in [
            ("new", S::Open),
            ("partially_filled", S::Open),
            ("accepted", S::Pending),
            ("pending_new", S::Pending),
            ("pending_cancel", S::CancelQueued),
            ("pending_replace", S::EditQueued),
            ("filled", S::Filled),
            ("canceled", S::Cancelled),
            ("expired", S::Expired),
            ("rejected", S::Failed),
            ("replaced", S::Cancelled),
            ("stopped", S::Unknown),
            ("suspended", S::Unknown),
            ("something-new", S::Unknown),
        ] {
            assert_eq!(status(text, false).0, expected, "{text}");
        }
        assert_eq!(status("calculated", true).0, S::Filled);
        assert_eq!(status("calculated", false).0, S::Unknown);
        assert!(OrderStatus::Unknown.is_working());
    }

    fn dto(json: &str) -> OrderDto {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn an_order_is_read_with_its_size_prices_and_fill() {
        let order = order_from(&dto(
            r#"{"id":"61e69015-8549-4bfd-b9c3-01e75843f47d","client_order_id":"c-1","symbol":"AAPL",
                "side":"buy","type":"limit","status":"partially_filled","time_in_force":"gtc",
                "qty":"10","filled_qty":"4","filled_avg_price":"150.25","limit_price":"150.50",
                "submitted_at":"2022-02-02T18:55:09.981482Z","updated_at":"2022-02-02T18:56:00Z",
                "asset_class":"us_equity","order_class":"simple"}"#,
        ))
        .unwrap();
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.order_type, OrderType::Limit);
        assert_eq!(order.size, Some(OrderSize::Base(d("10"))));
        assert_eq!(order.filled_size, d("4"));
        assert_eq!(order.filled_value, d("601.00"));
        assert_eq!(order.average_price, Some(d("150.25")));
        assert_eq!(order.limit_price, Some(d("150.50")));
        assert_eq!(order.tif, Some(TimeInForce::GoodTilCancelled));
        assert_eq!(order.created_ms, Some(1_643_828_109_981));
        assert_eq!(
            order.client_id.as_ref().map(ClientOrderId::as_str),
            Some("c-1")
        );
        assert_eq!(order.remaining_base(), Some(d("6")));
    }

    #[test]
    fn a_dollar_sized_order_has_no_share_size_until_it_fills() {
        let order = order_from(&dto(
            r#"{"id":"a","symbol":"AAPL","side":"buy","type":"market","status":"new",
                "time_in_force":"day","qty":null,"notional":"25","filled_qty":"0"}"#,
        ))
        .unwrap();
        assert_eq!(order.size, Some(OrderSize::Quote(d("25"))));
        assert_eq!(order.remaining_base(), None);
    }

    #[test]
    fn a_stop_limit_has_alpacas_direction_and_other_kinds_are_not_edited() {
        let stop = order_from(&dto(
            r#"{"id":"a","symbol":"AAPL","side":"sell","type":"stop_limit","status":"new",
                "time_in_force":"gtc","qty":"1","stop_price":"140","limit_price":"139"}"#,
        ))
        .unwrap();
        assert_eq!(stop.order_type, OrderType::StopLimit);
        assert_eq!(stop.stop_direction, Some(StopDirection::Down));
        for json in [
            r#"{"id":"a","symbol":"AAPL","side":"sell","type":"stop","status":"new","qty":"1"}"#,
            r#"{"id":"a","symbol":"AAPL","side":"sell","type":"trailing_stop","status":"new","qty":"1"}"#,
            r#"{"id":"a","symbol":"AAPL","side":"sell","type":"limit","order_class":"bracket","status":"new","qty":"1"}"#,
        ] {
            assert_eq!(
                order_from(&dto(json)).unwrap().order_type,
                OrderType::Other,
                "{json}"
            );
        }
    }

    #[test]
    fn a_replaced_order_ends_with_the_reason_that_raises_no_notice() {
        let order = order_from(&dto(
            r#"{"id":"a","symbol":"AAPL","side":"buy","type":"limit","status":"replaced","qty":"1"}"#,
        ))
        .unwrap();
        assert_eq!(order.status, OrderStatus::Cancelled);
        assert!(order.was_replaced());
    }

    #[test]
    fn orders_of_other_asset_classes_and_unreadable_ones_are_left_out() {
        assert!(order_from(&dto(r#"{"id":"a","symbol":"BTC/USD","side":"buy","type":"limit","status":"new","asset_class":"crypto"}"#)).is_none());
        assert!(order_from(&dto(r#"{"id":"","symbol":"AAPL","side":"buy"}"#)).is_none());
        assert!(order_from(&dto(r#"{"id":"a","symbol":"AAPL","side":"sideways"}"#)).is_none());
    }

    #[test]
    fn a_fill_is_read_and_a_correction_is_not_one() {
        let fill = |json: &str| fill_from(&serde_json::from_str::<FillDto>(json).unwrap());
        let read = fill(
            r#"{"id":"20220202135509981::2d7be4ff","order_id":"b5ab","symbol":"AAPL","side":"buy",
                "qty":"2","price":"174.78","transaction_time":"2022-02-02T18:55:09.981482Z","type":"fill"}"#,
        )
        .unwrap();
        assert_eq!((read.size, read.price), (d("2"), d("174.78")));
        assert_eq!(read.time_ms, 1_643_828_109_981);
        assert_eq!(read.fee, Decimal::ZERO);
        assert!(fill(r#"{"id":"a","order_id":"b","symbol":"AAPL","side":"buy","qty":"1","price":"1","transaction_time":"2022-02-02T18:55:09Z","type":"trade_bust"}"#).is_none());
        assert!(fill(r#"{"id":"a","order_id":"b","symbol":"AAPL","side":"buy","qty":"0","price":"1","transaction_time":"2022-02-02T18:55:09Z"}"#).is_none());
    }

    #[test]
    fn a_stocks_rules_follow_whether_it_splits() {
        let asset = |json: &str| spec_from(&serde_json::from_str::<AssetDto>(json).unwrap(), 5);
        let whole_only = asset(r#"{"symbol":"BRK.A","name":"Berkshire","class":"us_equity","status":"active","tradable":true,"fractionable":false}"#).unwrap();
        assert_eq!(
            (whole_only.base_increment, whole_only.base_min),
            (Decimal::ONE, Decimal::ONE)
        );
        assert_eq!(whole_only.price_increment, d("0.01"));
        assert_eq!(whole_only.quote, "USD");
        let split = asset(r#"{"symbol":"AAPL","name":"Apple Inc.","class":"us_equity","status":"active","tradable":true,"fractionable":true}"#).unwrap();
        assert_eq!(split.base_increment, d("0.000000001"));
        assert_eq!(split.display_name, "Apple Inc.");
        assert_eq!(split.restrictions.blocked_reason(), None);
        let halted =
            asset(r#"{"symbol":"HALT","class":"us_equity","status":"active","tradable":false}"#)
                .unwrap();
        assert!(halted.restrictions.blocked_reason().is_some());
        let ipo = asset(r#"{"symbol":"NEWCO","class":"us_equity","status":"active","tradable":true,"attributes":["ipo"]}"#).unwrap();
        assert!(ipo.restrictions.limit_only);
        assert!(
            asset(r#"{"symbol":"BTC/USD","class":"crypto","status":"active","tradable":true}"#)
                .is_none()
        );
    }
}
