//! Between this crate's trading vocabulary and Bybit's: order parameters out, orders, executions
//! and market rules in.
//!
//! Everything about how Bybit spells things lives here. Money is a [`Decimal`] throughout and an
//! order goes out with exactly the digits the user confirmed.

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::wire::{ExecutionDto, InstrumentDto, OrderDto, parse_decimal, parse_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions, Side, TimeInForce,
};

/// Bybit names a spot market by joining its two coins: `BTCUSDT`.
pub fn symbol_of(text: &str) -> Option<String> {
    let upper: String = text
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| !matches!(c, '/' | '-'))
        .collect();
    (upper.len() >= 5 && upper.chars().all(|c| c.is_ascii_alphanumeric())).then_some(upper)
}

/// An order id is the market and Bybit's number: cancelling, amending and finding an order need
/// the market, so the id carries it (`BTCUSDT:1321003749386327552`).
pub fn compound_id(symbol: &str, order_id: &str) -> String {
    format!("{symbol}:{order_id}")
}

pub fn split_id(id: &str) -> Option<(&str, &str)> {
    let (symbol, number) = id.split_once(':')?;
    (!symbol.is_empty() && !number.is_empty()).then_some((symbol, number))
}

fn side_text(side: Side) -> &'static str {
    match side {
        Side::Buy => "Buy",
        Side::Sell => "Sell",
    }
}

/// Whether Bybit takes `id` as an `orderLinkId`: up to 36 letters, digits, dashes and underscores.
pub fn client_id_is_valid(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 36
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

pub fn side_from(text: &str) -> Option<Side> {
    match text {
        "Buy" => Some(Side::Buy),
        "Sell" => Some(Side::Sell),
        _ => None,
    }
}

fn tif_text(tif: TimeInForce) -> Result<&'static str> {
    match tif {
        TimeInForce::GoodTilCancelled => Ok("GTC"),
        TimeInForce::ImmediateOrCancel => Ok("IOC"),
        TimeInForce::FillOrKill => Ok("FOK"),
        TimeInForce::GoodTilDate(_) => Err(BrokerError::unsupported(
            "Bybit has no good-till-date orders.",
        )),
        TimeInForce::Day => Err(BrokerError::unsupported(
            "Bybit has no day orders: they last until cancelled.",
        )),
    }
}

/// The body of an order, in Bybit's words. `client_id` is the id we chose for it. `unified` says
/// whether the account is a unified trading account: only there can a market order say which coin
/// its size is in, and a classic account's market buy is always an amount of the quote coin.
pub fn order_body(draft: &OrderDraft, client_id: Option<&str>, unified: bool) -> Result<Value> {
    let mut body = Map::new();
    body.insert("category".into(), json!("spot"));
    body.insert("symbol".into(), json!(draft.product.as_str()));
    body.insert("side".into(), json!(side_text(draft.side)));
    // Spot, not margin: an order never borrows.
    body.insert("isLeverage".into(), json!(0));
    body.insert("orderFilter".into(), json!("Order"));
    match &draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market { size } => {
            if !unified {
                return Err(BrokerError::unsupported(
                    "This Bybit account is a classic account: market orders are not placed from here. Use a limit order.",
                ));
            }
            body.insert("orderType".into(), json!("Market"));
            match size {
                OrderSize::Base(quantity) => {
                    body.insert("qty".into(), json!(quantity.to_string()));
                    body.insert("marketUnit".into(), json!("baseCoin"));
                }
                OrderSize::Quote(amount) => {
                    body.insert("qty".into(), json!(amount.to_string()));
                    body.insert("marketUnit".into(), json!("quoteCoin"));
                }
            }
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            let tif_word = if *post_only {
                // A post-only order is a time in force of its own at Bybit.
                if *tif != TimeInForce::GoodTilCancelled {
                    return Err(BrokerError::invalid(
                        "A post-only order stays until cancelled; it cannot be immediate-or-cancel or fill-or-kill.",
                    ));
                }
                "PostOnly"
            } else {
                tif_text(*tif)?
            };
            body.insert("orderType".into(), json!("Limit"));
            body.insert("qty".into(), json!(base_size.to_string()));
            body.insert("price".into(), json!(price.to_string()));
            body.insert("timeInForce".into(), json!(tif_word));
        }
        OrderKind::StopLimit { .. } => {
            return Err(BrokerError::unsupported(
                "Stop-limit orders are not placed from here: Bybit's spot stop orders are conditional orders that work differently.",
            ));
        }
    }
    if let Some(client_id) = client_id {
        body.insert("orderLinkId".into(), json!(client_id));
    }
    Ok(Value::Object(body))
}

pub fn status(text: &str) -> OrderStatus {
    match text {
        "New" | "PartiallyFilled" | "Untriggered" | "Triggered" => OrderStatus::Open,
        "Filled" => OrderStatus::Filled,
        // Spot's "PartiallyFilledCanceled" is a cancelled order that traded in part.
        "Cancelled" | "PartiallyFilledCanceled" | "Deactivated" => OrderStatus::Cancelled,
        "Rejected" => OrderStatus::Failed,
        _ => OrderStatus::Unknown,
    }
}

/// `PostOnlyWillTakeLiquidity` or `EC_PostOnlyWillTakeLiquidity` as a sentence.
pub fn humanise(code: &str) -> String {
    let code = code.strip_prefix("EC_").unwrap_or(code);
    let mut words = String::new();
    for (index, c) in code.chars().enumerate() {
        if c == '_' {
            words.push(' ');
        } else if c.is_uppercase() && index > 0 && !words.ends_with(' ') {
            words.push(' ');
            words.extend(c.to_lowercase());
        } else if index == 0 {
            words.extend(c.to_uppercase());
        } else {
            words.push(c);
        }
    }
    words
}

/// Whether a reject reason means anything: Bybit writes "no reason" in several ways.
fn is_reason(text: &str) -> bool {
    !matches!(
        text.trim(),
        "" | "EC_NoError" | "EC_Others" | "NoError" | "UNKNOWN"
    )
}

/// Whether an order is a conditional or take-profit/stop-loss order, which is shown and cancelled
/// here but not placed.
fn is_conditional(dto: &OrderDto) -> bool {
    let kind = dto.stop_order_type.trim();
    let triggered_by_price = parse_decimal(&dto.trigger_price).is_some_and(|v| v > Decimal::ZERO);
    !(kind.is_empty() || kind.eq_ignore_ascii_case("UNKNOWN")) || triggered_by_price
}

pub fn live_order(dto: &OrderDto) -> Option<LiveOrder> {
    if dto.symbol.is_empty() || dto.order_id.is_empty() {
        return None;
    }
    let side = side_from(&dto.side)?;
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    let (order_type, post_only) = if is_conditional(dto) {
        (OrderType::Other, false)
    } else {
        match dto.order_type.as_str() {
            "Market" => (OrderType::Market, false),
            "Limit" => (OrderType::Limit, dto.time_in_force == "PostOnly"),
            _ => (OrderType::Other, false),
        }
    };
    // A spot market buy is sized in the quote coin unless the order says otherwise (a unified
    // account's `marketUnit`); a market sale is sized in the base coin.
    let size = positive(&dto.qty).map(|quantity| match order_type {
        OrderType::Market => {
            let in_quote = match dto.market_unit.as_str() {
                "quoteCoin" => true,
                "baseCoin" => false,
                _ => side == Side::Buy,
            };
            if in_quote {
                OrderSize::Quote(quantity)
            } else {
                OrderSize::Base(quantity)
            }
        }
        _ => OrderSize::Base(quantity),
    });
    let filled_size = parse_decimal(&dto.cum_exec_qty)
        .filter(|v| *v >= Decimal::ZERO)
        .unwrap_or(Decimal::ZERO);
    let average = positive(&dto.avg_price);
    // A classic account's list has no executed value: it is the average price times the quantity.
    let filled_value = parse_decimal(&dto.cum_exec_value)
        .filter(|v| *v > Decimal::ZERO)
        .or_else(|| average.and_then(|price| price.checked_mul(filled_size)))
        .unwrap_or(Decimal::ZERO);
    let status = status(&dto.order_status);
    Some(LiveOrder {
        id: OrderId::new(compound_id(&dto.symbol, &dto.order_id)),
        client_id: (!dto.order_link_id.is_empty()).then(|| ClientOrderId::new(&dto.order_link_id)),
        product: ProductId::new(&dto.symbol),
        side,
        order_type,
        status,
        tif: match (order_type, dto.time_in_force.as_str()) {
            (OrderType::Market | OrderType::Other, _) => None,
            (_, "GTC" | "PostOnly") => Some(TimeInForce::GoodTilCancelled),
            (_, "IOC") => Some(TimeInForce::ImmediateOrCancel),
            (_, "FOK") => Some(TimeInForce::FillOrKill),
            _ => None,
        },
        size,
        limit_price: match order_type {
            OrderType::Limit => positive(&dto.price),
            _ => None,
        },
        stop_price: None,
        stop_direction: None,
        post_only,
        filled_size,
        filled_value,
        average_price: average.or_else(|| {
            (filled_size > Decimal::ZERO)
                .then(|| filled_value.checked_div(filled_size))
                .flatten()
        }),
        // Bybit states a fee per execution, in the coin it was paid in, not per order.
        fees: Decimal::ZERO,
        created_ms: Some(parse_ms(&dto.created_time)).filter(|ms| *ms > 0),
        updated_ms: Some(parse_ms(&dto.updated_time)).filter(|ms| *ms > 0),
        reason: (status == OrderStatus::Failed || status == OrderStatus::Cancelled)
            .then_some(dto.reject_reason.as_str())
            .filter(|reason| is_reason(reason))
            .map(humanise),
        acts_on: Default::default(),
        stop_triggered: false,
    })
}

/// One execution. The fee is in the quote coin: a fee paid in the base coin is converted at the
/// execution's price, and one paid in a third coin is **not** converted and shows as zero, because
/// no price for that coin is known here. A list that names no fee coin (a classic account's) gets
/// the coin Bybit's own rule gives for a positive maker rate: the coin received.
pub fn fill_from(dto: &ExecutionDto, base: Option<&str>, quote: Option<&str>) -> Option<LiveFill> {
    if dto.symbol.is_empty() || dto.exec_id.is_empty() || dto.order_id.is_empty() {
        return None;
    }
    // Spot has only trades (and block trades); anything else on the list is not a fill.
    if matches!(
        dto.exec_type.as_str(),
        "Funding" | "Settle" | "Delivery" | "AdlTrade" | "BustTrade"
    ) {
        return None;
    }
    let side = side_from(&dto.side)?;
    let price = parse_decimal(&dto.exec_price)?;
    let size = parse_decimal(&dto.exec_qty)?;
    let paid = parse_decimal(&dto.exec_fee).unwrap_or(Decimal::ZERO);
    let currency = if dto.fee_currency.is_empty() {
        match side {
            Side::Buy => base,
            Side::Sell => quote,
        }
    } else {
        Some(dto.fee_currency.as_str())
    };
    let fee = if currency.is_some() && currency == quote {
        paid
    } else if currency.is_some() && currency == base {
        paid.checked_mul(price).unwrap_or(Decimal::ZERO)
    } else {
        Decimal::ZERO
    };
    Some(LiveFill {
        id: dto.exec_id.clone(),
        order_id: OrderId::new(compound_id(&dto.symbol, &dto.order_id)),
        product: ProductId::new(&dto.symbol),
        side,
        price,
        size,
        fee,
        liquidity: Some(if dto.is_maker {
            Liquidity::Maker
        } else {
            Liquidity::Taker
        }),
        time_ms: parse_ms(&dto.exec_time),
        cause: Default::default(),
    })
}

/// What the connection needs to know about a market that [`ProductSpec`] does not carry.
#[derive(Clone, Debug)]
pub struct Listing {
    pub base: String,
    pub quote: String,
}

/// The market's rules, or `None` when Bybit did not state all of them. A missing rule is not
/// replaced by a neighbouring one and is not read as "no limit": the market is not offered.
///
/// The size limits are the limit order's; Bybit gives market orders a lower maximum
/// (`maxMarketOrderQty`) which is not applied here, so a large market order can still be refused
/// by Bybit with its own message.
pub fn spec_from(dto: &InstrumentDto, now_ms: i64) -> Option<(ProductSpec, Listing)> {
    if dto.symbol.is_empty() || dto.base_coin.is_empty() || dto.quote_coin.is_empty() {
        return None;
    }
    let lot = &dto.lot_size_filter;
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    let price_increment = positive(&dto.price_filter.tick_size)?;
    let base_increment = positive(&lot.base_precision)?;
    let quote_increment = positive(&lot.quote_precision)?;
    let base_min = parse_decimal(&lot.min_order_qty).filter(|v| *v >= Decimal::ZERO)?;
    let quote_min = parse_decimal(&lot.min_order_amt).filter(|v| *v >= Decimal::ZERO)?;
    let spec = ProductSpec {
        id: ProductId::new(&dto.symbol),
        base: dto.base_coin.clone(),
        quote: dto.quote_coin.clone(),
        display_name: format!("{}/{}", dto.base_coin, dto.quote_coin),
        price_increment,
        price_figures: None,
        base_increment,
        quote_increment,
        base_min,
        base_max: positive(&lot.max_limit_order_qty).or_else(|| positive(&lot.max_order_qty)),
        quote_min,
        quote_max: positive(&lot.max_order_amt),
        restrictions: Restrictions {
            offline: dto.status != "Trading",
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    };
    let listing = Listing {
        base: dto.base_coin.clone(),
        quote: dto.quote_coin.clone(),
    };
    Some((spec, listing))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bybit::wire::{LotSizeFilter, PriceFilter};
    use crate::model::types::StopDirection;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn draft(kind: OrderKind, side: Side) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTCUSDT"),
            side,
            kind,
            approved: Default::default(),
            reduce_only: false,
        }
    }

    fn dto(json: &str) -> OrderDto {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn symbols_are_read_in_any_spelling_and_never_guessed() {
        for (text, symbol) in [
            ("BTCUSDT", "BTCUSDT"),
            ("btc/usdt", "BTCUSDT"),
            ("ETH-BTC", "ETHBTC"),
        ] {
            assert_eq!(symbol_of(text).as_deref(), Some(symbol), "{text}");
        }
        for bad in ["", "BTC", "BTC USDT", "BTCUSDT.P", "BTC_USDT", "BT"] {
            assert_eq!(symbol_of(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn order_ids_carry_their_market() {
        assert_eq!(compound_id("BTCUSDT", "42"), "BTCUSDT:42");
        assert_eq!(
            split_id("BTCUSDT:14bad3a1-6454"),
            Some(("BTCUSDT", "14bad3a1-6454"))
        );
        for bad in ["42", ":42", "BTCUSDT:", ""] {
            assert_eq!(split_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_ids_bybit_takes_are_sent() {
        assert!(client_id_is_valid("0f8fad5b-d9cb-469f-a165-70867728950e"));
        assert!(client_id_is_valid("a_B-1"));
        for bad in ["", "has space", "ü", &"x".repeat(37), "a:b", "a/b"] {
            assert!(!client_id_is_valid(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_limit_order_goes_out_with_exactly_the_confirmed_digits() {
        let order = draft(
            OrderKind::Limit {
                base_size: d("0.00100"),
                price: d("90000.10"),
                tif: TimeInForce::ImmediateOrCancel,
                post_only: false,
            },
            Side::Buy,
        );
        let body = order_body(&order, Some("cid-1"), true).unwrap();
        assert_eq!(
            body,
            json!({"category": "spot", "symbol": "BTCUSDT", "side": "Buy", "isLeverage": 0,
                "orderFilter": "Order", "orderType": "Limit", "qty": "0.00100",
                "price": "90000.10", "timeInForce": "IOC", "orderLinkId": "cid-1"})
        );
        let post = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::GoodTilCancelled,
                post_only: true,
            },
            Side::Sell,
        );
        let body = order_body(&post, None, true).unwrap();
        assert_eq!(body["timeInForce"], "PostOnly");
        assert_eq!(body["side"], "Sell");
        assert!(body.get("orderLinkId").is_none());
    }

    #[test]
    fn a_market_order_names_the_coin_its_size_is_in() {
        let by_size = draft(
            OrderKind::Market {
                size: OrderSize::Base(d("0.5")),
            },
            Side::Buy,
        );
        let body = order_body(&by_size, None, true).unwrap();
        assert_eq!(
            (body["qty"].as_str(), body["marketUnit"].as_str()),
            (Some("0.5"), Some("baseCoin"))
        );
        assert!(body.get("timeInForce").is_none() && body.get("price").is_none());
        let by_spend = draft(
            OrderKind::Market {
                size: OrderSize::Quote(d("250")),
            },
            Side::Buy,
        );
        let body = order_body(&by_spend, None, true).unwrap();
        assert_eq!(
            (body["qty"].as_str(), body["marketUnit"].as_str()),
            (Some("250"), Some("quoteCoin"))
        );
        // A classic account cannot say, so nothing is sent for it.
        assert!(order_body(&by_size, None, false).is_err());
    }

    #[test]
    fn what_bybit_cannot_do_is_refused_before_anything_is_sent() {
        let tif = |tif| {
            draft(
                OrderKind::Limit {
                    base_size: d("1"),
                    price: d("1"),
                    tif,
                    post_only: false,
                },
                Side::Buy,
            )
        };
        assert!(order_body(&tif(TimeInForce::GoodTilDate(1)), None, true).is_err());
        assert!(order_body(&tif(TimeInForce::Day), None, true).is_err());
        let post_ioc = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::ImmediateOrCancel,
                post_only: true,
            },
            Side::Buy,
        );
        assert!(order_body(&post_ioc, None, true).is_err());
        let stop = draft(
            OrderKind::StopLimit {
                base_size: d("1"),
                stop_price: d("1"),
                limit_price: d("1"),
                direction: StopDirection::Down,
                tif: TimeInForce::GoodTilCancelled,
            },
            Side::Sell,
        );
        assert!(order_body(&stop, None, true).is_err());
    }

    #[test]
    fn statuses_map_and_unknown_ones_stay_working() {
        for (text, expected) in [
            ("New", OrderStatus::Open),
            ("PartiallyFilled", OrderStatus::Open),
            ("Untriggered", OrderStatus::Open),
            ("Filled", OrderStatus::Filled),
            ("Cancelled", OrderStatus::Cancelled),
            ("PartiallyFilledCanceled", OrderStatus::Cancelled),
            ("Deactivated", OrderStatus::Cancelled),
            ("Rejected", OrderStatus::Failed),
            ("Mystery", OrderStatus::Unknown),
        ] {
            assert_eq!(status(text), expected, "{text}");
        }
        assert!(status("Mystery").is_working());
    }

    #[test]
    fn reasons_are_sentences() {
        assert_eq!(
            humanise("EC_PostOnlyWillTakeLiquidity"),
            "Post only will take liquidity"
        );
        assert_eq!(humanise("EC_Others"), "Others");
        assert!(!is_reason("EC_NoError") && !is_reason("") && is_reason("EC_PerCancelRequest"));
    }

    const LIMIT: &str = r#"{"orderId":"1","orderLinkId":"cid","symbol":"BTCUSDT","price":"90000",
        "qty":"0.002","side":"Buy","orderStatus":"PartiallyFilled","orderType":"Limit",
        "timeInForce":"GTC","stopOrderType":"","triggerPrice":"0.00","avgPrice":"89999",
        "cumExecQty":"0.001","cumExecValue":"89.999","createdTime":"10","updatedTime":"20"}"#;

    #[test]
    fn an_open_limit_order_is_read_with_its_progress() {
        let order = live_order(&dto(LIMIT)).unwrap();
        assert_eq!(order.id.as_str(), "BTCUSDT:1");
        assert_eq!(order.order_type, OrderType::Limit);
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.size, Some(OrderSize::Base(d("0.002"))));
        assert_eq!(order.limit_price, Some(d("90000")));
        assert_eq!(order.filled_size, d("0.001"));
        assert_eq!(order.filled_value, d("89.999"));
        assert_eq!(order.average_price, Some(d("89999")));
        assert_eq!(order.tif, Some(TimeInForce::GoodTilCancelled));
        assert_eq!((order.created_ms, order.updated_ms), (Some(10), Some(20)));
        assert!(!order.post_only);
    }

    #[test]
    fn a_post_only_order_is_a_limit_order_that_says_so() {
        let mut order = dto(LIMIT);
        order.time_in_force = "PostOnly".into();
        let order = live_order(&order).unwrap();
        assert!(order.post_only);
        assert_eq!(order.tif, Some(TimeInForce::GoodTilCancelled));
    }

    #[test]
    fn a_market_orders_size_is_in_the_coin_it_was_given_in() {
        let mut market = dto(LIMIT);
        market.order_type = "Market".into();
        market.price = "0".into();
        // No unit stated: a buy is an amount of the quote coin, a sale of the base coin.
        assert_eq!(
            live_order(&market).unwrap().size,
            Some(OrderSize::Quote(d("0.002")))
        );
        market.side = "Sell".into();
        assert_eq!(
            live_order(&market).unwrap().size,
            Some(OrderSize::Base(d("0.002")))
        );
        market.market_unit = "quoteCoin".into();
        assert_eq!(
            live_order(&market).unwrap().size,
            Some(OrderSize::Quote(d("0.002")))
        );
        market.side = "Buy".into();
        market.market_unit = "baseCoin".into();
        let order = live_order(&market).unwrap();
        assert_eq!(order.size, Some(OrderSize::Base(d("0.002"))));
        assert_eq!((order.limit_price, order.tif), (None, None));
    }

    #[test]
    fn a_conditional_order_is_shown_but_is_not_a_limit_order() {
        let mut stop = dto(LIMIT);
        stop.stop_order_type = "tpslOrder".into();
        stop.order_status = "Untriggered".into();
        let order = live_order(&stop).unwrap();
        assert_eq!(order.order_type, OrderType::Other);
        assert_eq!(order.status, OrderStatus::Open);
        let mut by_price = dto(LIMIT);
        by_price.trigger_price = "89000".into();
        assert_eq!(live_order(&by_price).unwrap().order_type, OrderType::Other);
        let mut plain = dto(LIMIT);
        plain.stop_order_type = "UNKNOWN".into();
        assert_eq!(live_order(&plain).unwrap().order_type, OrderType::Limit);
    }

    #[test]
    fn a_classic_accounts_list_without_a_value_still_has_one() {
        let mut classic = dto(LIMIT);
        classic.cum_exec_value = String::new();
        let order = live_order(&classic).unwrap();
        assert_eq!(order.filled_value, d("89.999"));
        let mut fresh = dto(LIMIT);
        fresh.cum_exec_qty = "0".into();
        fresh.cum_exec_value = "0".into();
        fresh.avg_price = String::new();
        fresh.order_status = "New".into();
        let order = live_order(&fresh).unwrap();
        assert_eq!(
            (order.filled_value, order.average_price),
            (Decimal::ZERO, None)
        );
    }

    #[test]
    fn a_rejection_carries_its_reason_and_an_ordinary_cancel_does_not() {
        let mut rejected = dto(LIMIT);
        rejected.order_status = "Rejected".into();
        rejected.reject_reason = "EC_PostOnlyWillTakeLiquidity".into();
        let order = live_order(&rejected).unwrap();
        assert_eq!(order.status, OrderStatus::Failed);
        assert_eq!(
            order.reason.as_deref(),
            Some("Post only will take liquidity")
        );
        let mut cancelled = dto(LIMIT);
        cancelled.order_status = "Cancelled".into();
        cancelled.reject_reason = "EC_NoError".into();
        assert_eq!(live_order(&cancelled).unwrap().reason, None);
    }

    #[test]
    fn an_order_without_an_id_a_market_or_a_known_side_is_not_one() {
        for broken in [
            r#"{"symbol":"BTCUSDT","side":"Buy"}"#,
            r#"{"orderId":"1","side":"Buy"}"#,
            r#"{"orderId":"1","symbol":"BTCUSDT","side":"Hold"}"#,
        ] {
            assert!(live_order(&dto(broken)).is_none(), "{broken}");
        }
    }

    fn execution(fee: &str, currency: &str, side: &str) -> ExecutionDto {
        ExecutionDto {
            symbol: "BTCUSDT".into(),
            order_id: "9".into(),
            side: side.into(),
            exec_id: "e1".into(),
            exec_price: "90000".into(),
            exec_qty: "0.002".into(),
            exec_fee: fee.into(),
            fee_currency: currency.into(),
            exec_type: "Trade".into(),
            exec_time: "1000".into(),
            is_maker: true,
        }
    }

    #[test]
    fn a_fee_is_in_the_quote_coin_when_it_can_be_and_zero_when_it_cannot() {
        let (base, quote) = (Some("BTC"), Some("USDT"));
        assert_eq!(
            fill_from(&execution("0.18", "USDT", "Sell"), base, quote)
                .unwrap()
                .fee,
            d("0.18")
        );
        // Paid in the base coin: converted at the execution's price.
        assert_eq!(
            fill_from(&execution("0.000002", "BTC", "Buy"), base, quote)
                .unwrap()
                .fee,
            d("0.18")
        );
        // Paid in a third coin: not converted.
        assert_eq!(
            fill_from(&execution("3", "BYBIT", "Buy"), base, quote)
                .unwrap()
                .fee,
            Decimal::ZERO
        );
        // No coin named: the one Bybit's rule gives (received coin).
        assert_eq!(
            fill_from(&execution("0.000002", "", "Buy"), base, quote)
                .unwrap()
                .fee,
            d("0.18")
        );
        assert_eq!(
            fill_from(&execution("0.18", "", "Sell"), base, quote)
                .unwrap()
                .fee,
            d("0.18")
        );
        // Markets not known: no fee guessed.
        assert_eq!(
            fill_from(&execution("0.18", "", "Sell"), None, None)
                .unwrap()
                .fee,
            Decimal::ZERO
        );
        let fill = fill_from(&execution("0.18", "USDT", "Sell"), base, quote).unwrap();
        assert_eq!(fill.order_id.as_str(), "BTCUSDT:9");
        assert_eq!(
            (fill.price, fill.size, fill.time_ms),
            (d("90000"), d("0.002"), 1000)
        );
        assert_eq!(fill.liquidity, Some(Liquidity::Maker));
    }

    #[test]
    fn only_trades_are_fills() {
        let mut funding = execution("0", "", "Buy");
        funding.exec_type = "Funding".into();
        assert!(fill_from(&funding, None, None).is_none());
        let mut nameless = execution("0", "", "Buy");
        nameless.exec_id.clear();
        assert!(fill_from(&nameless, None, None).is_none());
    }

    fn instrument() -> InstrumentDto {
        // As the public endpoint answers (read from the live service).
        InstrumentDto {
            symbol: "BTCUSDT".into(),
            base_coin: "BTC".into(),
            quote_coin: "USDT".into(),
            status: "Trading".into(),
            lot_size_filter: LotSizeFilter {
                base_precision: "0.000001".into(),
                quote_precision: "0.0000001".into(),
                min_order_qty: "0.000001".into(),
                max_order_qty: "210".into(),
                max_limit_order_qty: "200".into(),
                min_order_amt: "5".into(),
                max_order_amt: "8000000".into(),
            },
            price_filter: PriceFilter {
                tick_size: "0.1".into(),
            },
        }
    }

    #[test]
    fn a_markets_rules_are_all_taken_from_what_bybit_states() {
        let (spec, listing) = spec_from(&instrument(), 7).unwrap();
        assert_eq!(spec.price_increment, d("0.1"));
        assert_eq!(spec.base_increment, d("0.000001"));
        assert_eq!(spec.quote_increment, d("0.0000001"));
        assert_eq!(
            (spec.base_min, spec.base_max),
            (d("0.000001"), Some(d("200")))
        );
        assert_eq!(
            (spec.quote_min, spec.quote_max),
            (d("5"), Some(d("8000000")))
        );
        assert_eq!(spec.display_name, "BTC/USDT");
        assert!(!spec.restrictions.offline);
        assert_eq!(
            (listing.base.as_str(), listing.quote.as_str()),
            ("BTC", "USDT")
        );
        let mut halted = instrument();
        halted.status = "Closed".into();
        assert!(spec_from(&halted, 0).unwrap().0.restrictions.offline);
    }

    #[test]
    fn a_market_with_a_rule_missing_is_not_offered() {
        for strip in 0..5 {
            let mut broken = instrument();
            match strip {
                0 => broken.price_filter.tick_size.clear(),
                1 => broken.lot_size_filter.base_precision.clear(),
                2 => broken.lot_size_filter.min_order_qty.clear(),
                3 => broken.lot_size_filter.min_order_amt.clear(),
                _ => broken.lot_size_filter.quote_precision.clear(),
            }
            assert!(spec_from(&broken, 0).is_none(), "{strip}");
        }
        // A maximum that is missing is no maximum; it is not another rule's value.
        let mut open = instrument();
        open.lot_size_filter.max_limit_order_qty.clear();
        assert_eq!(spec_from(&open, 0).unwrap().0.base_max, Some(d("210")));
        open.lot_size_filter.max_order_qty.clear();
        assert_eq!(spec_from(&open, 0).unwrap().0.base_max, None);
    }
}
