//! Between this crate's trading vocabulary and BingX's: order parameters out, orders, fills and
//! market rules in.
//!
//! Everything about how BingX spells things lives here. Money is a [`Decimal`] throughout and an
//! order goes out with exactly the digits the user confirmed.

use rust_decimal::Decimal;

use super::wire::{FillDto, OrderDto, SymbolDto, parse_decimal, parse_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions, Side, TimeInForce,
};

/// The quote assets a market written without a separator is read to end in.
const QUOTES: [&str; 2] = ["USDT", "USDC"];

fn is_asset(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric())
}

/// BingX names a spot market `BASE-QUOTE`: `BTC-USDT`.
///
/// `btc/usdt` and `BTC-USDT` are one market, and so is `BTCUSDT` when it ends in a quote asset
/// BingX lists in bulk (USDT or USDC) after a base of at least two characters. Nothing else is
/// guessed: a bare coin has no quote, and a market whose base or quote holds anything but letters
/// and digits (BingX lists a few: `D.O.G.E.-USDT`, `$RIF-USDT`, `ZK-OLD-USDT`) is not supported.
pub fn symbol_of(text: &str) -> Option<String> {
    let upper = text.trim().to_ascii_uppercase().replace('/', "-");
    if upper.contains('-') {
        let (base, quote) = upper.split_once('-')?;
        return (is_asset(base) && is_asset(quote)).then(|| format!("{base}-{quote}"));
    }
    QUOTES.iter().find_map(|quote| {
        let base = upper.strip_suffix(quote)?;
        (base.len() >= 2 && is_asset(base)).then(|| format!("{base}-{quote}"))
    })
}

/// The base and quote asset of a market name, split at its last dash.
pub fn split_symbol(symbol: &str) -> Option<(&str, &str)> {
    let (base, quote) = symbol.rsplit_once('-')?;
    (is_asset(base) && is_asset(quote)).then_some((base, quote))
}

/// An order id is the market and BingX's number: cancelling and reading an order need the market,
/// so the id carries it (`BTC-USDT:1797949790285123456`).
pub fn compound_id(symbol: &str, order_id: &str) -> String {
    format!("{symbol}:{order_id}")
}

pub fn split_id(id: &str) -> Option<(&str, &str)> {
    let (symbol, number) = id.split_once(':')?;
    (!symbol.is_empty() && !number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
        .then_some((symbol, number))
}

/// Whether `id` has the shape of a UUID (`8-4-4-4-12`) joined by `separator`.
fn uuid_shaped(id: &str, separator: char) -> bool {
    id.len() == 36
        && id.chars().enumerate().all(|(index, c)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                c == separator
            } else {
                c.is_ascii_alphanumeric()
            }
        })
}

/// The `newClientOrderId` BingX is sent for our id. BingX takes 1 to 40 letters, digits and
/// underscores, and no dash, while the ids this crate makes are dashed UUIDs: those go out with
/// underscores and [`display_client_id`] puts the dashes back. Any other id goes out as it is when
/// it is made of what BingX takes. An id that would not come back the same (underscores where a
/// dashed UUID has dashes) is refused rather than sent.
pub fn wire_client_id(id: &str) -> Option<String> {
    if uuid_shaped(id, '-') {
        return Some(id.replace('-', "_"));
    }
    let takes = !id.is_empty()
        && id.len() <= 40
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    (takes && !uuid_shaped(id, '_')).then(|| id.to_owned())
}

/// Our id for a `clientOrderId` read from BingX (see [`wire_client_id`]).
pub fn display_client_id(wire: &str) -> String {
    if uuid_shaped(wire, '_') {
        wire.replace('_', "-")
    } else {
        wire.to_owned()
    }
}

fn side_text(side: Side) -> &'static str {
    match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    }
}

pub fn side_from(text: &str) -> Option<Side> {
    match text.trim().to_ascii_uppercase().as_str() {
        "BUY" => Some(Side::Buy),
        "SELL" => Some(Side::Sell),
        _ => None,
    }
}

fn tif_text(tif: TimeInForce) -> Result<&'static str> {
    match tif {
        TimeInForce::GoodTilCancelled => Ok("GTC"),
        TimeInForce::ImmediateOrCancel => Ok("IOC"),
        TimeInForce::FillOrKill => Ok("FOK"),
        TimeInForce::GoodTilDate(_) => Err(BrokerError::unsupported(
            "BingX has no good-till-date orders.",
        )),
        TimeInForce::Day => Err(BrokerError::unsupported(
            "BingX has no day orders: they last until cancelled.",
        )),
    }
}

/// The parameters of an order, in BingX's words. `client_id` is the `newClientOrderId` to send
/// (already in BingX's alphabet, see [`wire_client_id`]).
///
/// A market buy is placed as an amount to spend (`quoteOrderQty`) and never as a quantity: what
/// BingX takes a market buy's `quantity` for is not something that could be checked without
/// placing an order, and a size read as the wrong asset would buy the wrong amount. A market sale
/// is a quantity of the asset sold.
pub fn order_params(
    draft: &OrderDraft,
    client_id: Option<&str>,
) -> Result<Vec<(&'static str, String)>> {
    let mut params = vec![
        ("symbol", draft.product.as_str().to_owned()),
        ("side", side_text(draft.side).to_owned()),
    ];
    match &draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market { size } => {
            params.push(("type", "MARKET".to_owned()));
            match (draft.side, size) {
                (Side::Buy, OrderSize::Quote(amount)) => {
                    params.push(("quoteOrderQty", amount.to_string()));
                }
                (Side::Sell, OrderSize::Base(quantity)) => {
                    params.push(("quantity", quantity.to_string()));
                }
                (Side::Buy, OrderSize::Base(_)) => {
                    return Err(BrokerError::unsupported(
                        "A BingX market buy is placed as an amount to spend, not as a quantity of the asset. Enter the amount to spend, or use a limit order.",
                    ));
                }
                (Side::Sell, OrderSize::Quote(_)) => {
                    return Err(BrokerError::unsupported(
                        "A market sell is sized in the asset you are selling.",
                    ));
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
                // A post-only order is a time in force of its own at BingX.
                if *tif != TimeInForce::GoodTilCancelled {
                    return Err(BrokerError::invalid(
                        "A post-only order stays until cancelled; it cannot be immediate-or-cancel or fill-or-kill.",
                    ));
                }
                "PostOnly"
            } else {
                tif_text(*tif)?
            };
            params.push(("type", "LIMIT".to_owned()));
            params.push(("quantity", base_size.to_string()));
            params.push(("price", price.to_string()));
            params.push(("timeInForce", tif_word.to_owned()));
        }
        OrderKind::StopLimit { .. } => {
            return Err(BrokerError::unsupported(
                "Stop-limit orders are not placed from here: BingX's trigger orders work differently and have not been checked.",
            ));
        }
    }
    if let Some(client_id) = client_id {
        params.push(("newClientOrderId", client_id.to_owned()));
    }
    Ok(params)
}

pub fn status(text: &str) -> OrderStatus {
    match text.trim().to_ascii_uppercase().as_str() {
        "PENDING" => OrderStatus::Pending,
        "NEW" | "PARTIALLY_FILLED" => OrderStatus::Open,
        "FILLED" => OrderStatus::Filled,
        "CANCELED" | "CANCELLED" => OrderStatus::Cancelled,
        "EXPIRED" => OrderStatus::Expired,
        "FAILED" | "REJECTED" => OrderStatus::Failed,
        _ => OrderStatus::Unknown,
    }
}

pub fn live_order(dto: &OrderDto) -> Option<LiveOrder> {
    if dto.symbol.is_empty() || dto.order_id.is_empty() {
        return None;
    }
    let side = side_from(&dto.side)?;
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    let order_type = match dto.kind.trim().to_ascii_uppercase().as_str() {
        "MARKET" => OrderType::Market,
        "LIMIT" => OrderType::Limit,
        // Trigger and take-profit/stop orders are shown, not placed.
        _ => OrderType::Other,
    };
    let size = match order_type {
        OrderType::Market => positive(&dto.orig_quote_order_qty)
            .map(OrderSize::Quote)
            .or_else(|| positive(&dto.orig_qty).map(OrderSize::Base)),
        _ => positive(&dto.orig_qty).map(OrderSize::Base),
    };
    let filled_size = parse_decimal(&dto.executed_qty)
        .filter(|v| *v >= Decimal::ZERO)
        .unwrap_or(Decimal::ZERO);
    let filled_value = parse_decimal(&dto.cummulative_quote_qty)
        .filter(|v| *v >= Decimal::ZERO)
        .unwrap_or(Decimal::ZERO);
    let created = parse_ms(&dto.time);
    let updated = parse_ms(&dto.update_time);
    let transacted = parse_ms(&dto.transact_time);
    let wire_client = dto.client_order_id.trim();
    Some(LiveOrder {
        id: OrderId::new(compound_id(&dto.symbol, &dto.order_id)),
        client_id: (!wire_client.is_empty())
            .then(|| ClientOrderId::new(display_client_id(wire_client))),
        product: ProductId::new(&dto.symbol),
        side,
        order_type,
        status: status(&dto.status),
        // BingX's order lists state no time in force, so none is claimed.
        tif: None,
        size,
        limit_price: match order_type {
            OrderType::Limit => positive(&dto.price),
            _ => None,
        },
        stop_price: None,
        stop_direction: None,
        post_only: false,
        filled_size,
        filled_value,
        average_price: (filled_size > Decimal::ZERO)
            .then(|| filled_value.checked_div(filled_size))
            .flatten()
            .filter(|price| *price > Decimal::ZERO),
        // BingX states a fee per fill, in the asset it was paid in, and one per order only when
        // the order is read on its own; the fills are the source.
        fees: Decimal::ZERO,
        created_ms: [created, transacted].into_iter().find(|ms| *ms > 0),
        updated_ms: [updated, transacted, created]
            .into_iter()
            .find(|ms| *ms > 0),
        reason: None,
        acts_on: Default::default(),
        stop_triggered: false,
    })
}

/// One fill. The fee is in the quote asset: a fee paid in the base asset is converted at the
/// fill's price, and one paid in a third asset is **not** converted and shows as zero, because no
/// price for that asset is known here. BingX may write a fee as a negative number; its size is
/// what was paid.
pub fn fill_from(dto: &FillDto, base: Option<&str>, quote: Option<&str>) -> Option<LiveFill> {
    if dto.symbol.is_empty() || dto.id.is_empty() || dto.order_id.is_empty() {
        return None;
    }
    let price = parse_decimal(&dto.price)?;
    let size = parse_decimal(&dto.qty)?;
    let paid = parse_decimal(&dto.commission)
        .unwrap_or(Decimal::ZERO)
        .abs();
    let currency = dto.commission_asset.trim();
    let fee = if !currency.is_empty() && Some(currency) == quote {
        paid
    } else if !currency.is_empty() && Some(currency) == base {
        paid.checked_mul(price).unwrap_or(Decimal::ZERO)
    } else {
        Decimal::ZERO
    };
    let flag = |text: &str| text.trim().eq_ignore_ascii_case("true");
    Some(LiveFill {
        id: compound_id(&dto.symbol, &dto.id),
        order_id: OrderId::new(compound_id(&dto.symbol, &dto.order_id)),
        product: ProductId::new(&dto.symbol),
        side: if flag(&dto.is_buyer) {
            Side::Buy
        } else {
            Side::Sell
        },
        price,
        size,
        fee,
        liquidity: Some(if flag(&dto.is_maker) {
            Liquidity::Maker
        } else {
            Liquidity::Taker
        }),
        time_ms: parse_ms(&dto.time),
        cause: Default::default(),
    })
}

/// What the connection needs to know about a market that [`ProductSpec`] does not carry.
#[derive(Clone, Debug)]
pub struct Listing {
    pub base: String,
    pub quote: String,
}

/// The market's rules, or `None` when BingX did not state all of them or the market is one this
/// crate does not read (see [`symbol_of`]). A missing rule is not replaced by a neighbouring one
/// and is not read as "no limit": the market is not offered.
///
/// BingX states no step for an amount to spend, so a market buy's amount is held to the price
/// step, which is the coarser of the two; the limits are `minNotional` and, for a market order,
/// `maxMarketNotional` (`-1` is no limit).
pub fn spec_from(dto: &SymbolDto, now_ms: i64) -> Option<(ProductSpec, Listing)> {
    let (base, quote) = split_symbol(&dto.symbol)?;
    if symbol_of(&dto.symbol).as_deref() != Some(dto.symbol.as_str()) {
        return None;
    }
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    let price_increment = positive(&dto.tick_size)?;
    let base_increment = positive(&dto.step_size)?;
    let base_min = parse_decimal(&dto.min_qty).filter(|v| *v >= Decimal::ZERO)?;
    let quote_min = parse_decimal(&dto.min_notional).filter(|v| *v >= Decimal::ZERO)?;
    let online = dto.status == "1";
    // Orders sent through the API may be switched off for a market that is listed.
    let api_off = dto.api_state_buy.eq_ignore_ascii_case("false")
        || dto.api_state_sell.eq_ignore_ascii_case("false");
    let spec = ProductSpec {
        id: ProductId::new(&dto.symbol),
        base: base.to_owned(),
        quote: quote.to_owned(),
        display_name: format!("{base}/{quote}"),
        price_increment,
        price_figures: None,
        base_increment,
        quote_increment: price_increment,
        base_min,
        base_max: positive(&dto.max_qty),
        quote_min,
        quote_max: positive(&dto.max_market_notional),
        restrictions: Restrictions {
            offline: !online,
            trading_disabled: api_off,
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    };
    let listing = Listing {
        base: base.to_owned(),
        quote: quote.to_owned(),
    };
    Some((spec, listing))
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
            product: ProductId::new("BTC-USDT"),
            side,
            kind,
            approved: Default::default(),
            reduce_only: false,
        }
    }

    fn dto(json: &str) -> OrderDto {
        serde_json::from_str(json).unwrap()
    }

    fn params(draft: &OrderDraft, client: Option<&str>) -> Vec<(String, String)> {
        order_params(draft, client)
            .unwrap()
            .into_iter()
            .map(|(name, value)| (name.to_owned(), value))
            .collect()
    }

    #[test]
    fn symbols_are_read_in_any_spelling_and_never_guessed() {
        for (text, symbol) in [
            ("BTC-USDT", "BTC-USDT"),
            ("btc-usdt", "BTC-USDT"),
            ("btc/usdt", "BTC-USDT"),
            ("BTCUSDT", "BTC-USDT"),
            ("ethusdc", "ETH-USDC"),
            ("ETH-BTC", "ETH-BTC"),
            ("1INCH-USDT", "1INCH-USDT"),
        ] {
            assert_eq!(symbol_of(text).as_deref(), Some(symbol), "{text}");
        }
        for bad in [
            "",
            "BTC",
            "USDT",
            "BTC USDT",
            "BTCUSDT.P",
            "BTC_USDT",
            "ETHBTC",
            "XUSDT",
            "-USDT",
            "BTC-",
            "ZK-OLD-USDT",
            "D.O.G.E.-USDT",
            "$RIF-USDT",
            "MØTH-USDT",
        ] {
            assert_eq!(symbol_of(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_market_name_splits_at_its_last_dash() {
        assert_eq!(split_symbol("BTC-USDT"), Some(("BTC", "USDT")));
        assert_eq!(split_symbol("ZK-OLD-USDT"), None);
        assert_eq!(split_symbol("BTCUSDT"), None);
    }

    #[test]
    fn order_ids_carry_their_market() {
        assert_eq!(
            compound_id("BTC-USDT", "1797949790285123456"),
            "BTC-USDT:1797949790285123456"
        );
        assert_eq!(split_id("BTC-USDT:42"), Some(("BTC-USDT", "42")));
        for bad in ["42", ":42", "BTC-USDT:", "", "BTC-USDT:4x"] {
            assert_eq!(split_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_dashed_uuid_travels_with_underscores_and_comes_back_whole() {
        let id = "0f8fad5b-d9cb-469f-a165-70867728950e";
        let wire = wire_client_id(id).unwrap();
        assert_eq!(wire, "0f8fad5b_d9cb_469f_a165_70867728950e");
        assert_eq!(display_client_id(&wire), id);
        // An id BingX takes as it is goes out as it is, and an id of ours that could not come back
        // the same is not sent.
        assert_eq!(wire_client_id("order_1").as_deref(), Some("order_1"));
        assert_eq!(display_client_id("order_1"), "order_1");
        for bad in [
            "",
            "has space",
            "ü",
            "a-b",
            "a:b",
            &"x".repeat(41),
            "0f8fad5b_d9cb_469f_a165_70867728950e",
        ] {
            assert_eq!(wire_client_id(bad), None, "{bad:?}");
        }
        assert_eq!(wire_client_id(&"x".repeat(40)).map(|id| id.len()), Some(40));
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
        let sent = params(&order, Some("cid_1"));
        let find = |name: &str| {
            sent.iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.as_str())
        };
        assert_eq!(find("symbol"), Some("BTC-USDT"));
        assert_eq!(find("side"), Some("BUY"));
        assert_eq!(find("type"), Some("LIMIT"));
        assert_eq!(find("quantity"), Some("0.00100"));
        assert_eq!(find("price"), Some("90000.10"));
        assert_eq!(find("timeInForce"), Some("IOC"));
        assert_eq!(find("newClientOrderId"), Some("cid_1"));
        let post = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::GoodTilCancelled,
                post_only: true,
            },
            Side::Sell,
        );
        let sent = params(&post, None);
        assert!(sent.contains(&("timeInForce".to_owned(), "PostOnly".to_owned())));
        assert!(sent.contains(&("side".to_owned(), "SELL".to_owned())));
        assert!(sent.iter().all(|(name, _)| name != "newClientOrderId"));
    }

    #[test]
    fn a_market_buy_is_an_amount_to_spend_and_a_sale_a_quantity() {
        let spend = draft(
            OrderKind::Market {
                size: OrderSize::Quote(d("250")),
            },
            Side::Buy,
        );
        let sent = params(&spend, None);
        assert!(sent.contains(&("quoteOrderQty".to_owned(), "250".to_owned())));
        assert!(sent.iter().all(|(name, _)| name != "quantity"));
        let sale = draft(
            OrderKind::Market {
                size: OrderSize::Base(d("0.5")),
            },
            Side::Sell,
        );
        let sent = params(&sale, None);
        assert!(sent.contains(&("quantity".to_owned(), "0.5".to_owned())));
        assert!(
            sent.iter()
                .all(|(name, _)| name != "price" && name != "timeInForce")
        );
        // A market buy by quantity is not sent: what BingX makes of it was not verified.
        let by_quantity = draft(
            OrderKind::Market {
                size: OrderSize::Base(d("0.5")),
            },
            Side::Buy,
        );
        assert!(order_params(&by_quantity, None).is_err());
        let sell_by_spend = draft(
            OrderKind::Market {
                size: OrderSize::Quote(d("5")),
            },
            Side::Sell,
        );
        assert!(order_params(&sell_by_spend, None).is_err());
    }

    #[test]
    fn what_bingx_cannot_do_is_refused_before_anything_is_sent() {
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
        assert!(order_params(&tif(TimeInForce::GoodTilDate(1)), None).is_err());
        assert!(order_params(&tif(TimeInForce::Day), None).is_err());
        let post_ioc = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::ImmediateOrCancel,
                post_only: true,
            },
            Side::Buy,
        );
        assert!(order_params(&post_ioc, None).is_err());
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
        assert!(order_params(&stop, None).is_err());
    }

    #[test]
    fn statuses_are_read_as_bingx_writes_them() {
        for (text, expected) in [
            ("PENDING", OrderStatus::Pending),
            ("NEW", OrderStatus::Open),
            ("PARTIALLY_FILLED", OrderStatus::Open),
            ("FILLED", OrderStatus::Filled),
            ("CANCELED", OrderStatus::Cancelled),
            ("EXPIRED", OrderStatus::Expired),
            ("FAILED", OrderStatus::Failed),
            ("SOMETHING_NEW", OrderStatus::Unknown),
        ] {
            assert_eq!(status(text), expected, "{text}");
        }
    }

    #[test]
    fn a_resting_limit_order_is_read() {
        let order = live_order(&dto(
            r#"{"symbol":"BTC-USDT","orderId":1797949790285123456,"price":"90000","origQty":"0.001",
            "executedQty":"0.0004","cummulativeQuoteQty":"36","status":"PARTIALLY_FILLED",
            "type":"LIMIT","side":"BUY","time":1797949790285,"updateTime":1797949790999,
            "clientOrderId":"0f8fad5b_d9cb_469f_a165_70867728950e"}"#,
        ))
        .unwrap();
        assert_eq!(order.id.as_str(), "BTC-USDT:1797949790285123456");
        assert_eq!(
            order.client_id.as_ref().map(ClientOrderId::as_str),
            Some("0f8fad5b-d9cb-469f-a165-70867728950e")
        );
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.order_type, OrderType::Limit);
        assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
        assert_eq!(order.limit_price, Some(d("90000")));
        assert_eq!(
            (order.filled_size, order.filled_value),
            (d("0.0004"), d("36"))
        );
        assert_eq!(order.average_price, Some(d("90000")));
        assert_eq!(order.created_ms, Some(1_797_949_790_285));
        assert_eq!(order.updated_ms, Some(1_797_949_790_999));
    }

    #[test]
    fn a_market_buy_by_amount_is_sized_in_the_quote_asset() {
        let order = live_order(&dto(
            r#"{"symbol":"BTC-USDT","orderId":"9","origQty":"0","origQuoteOrderQty":"250",
            "type":"MARKET","side":"BUY","status":"FILLED","executedQty":"0.00277",
            "cummulativeQuoteQty":"249.9"}"#,
        ))
        .unwrap();
        assert_eq!(order.size, Some(OrderSize::Quote(d("250"))));
        assert_eq!(order.limit_price, None);
        assert_eq!(order.status, OrderStatus::Filled);
        let sale = live_order(&dto(
            r#"{"symbol":"BTC-USDT","orderId":"10","origQty":"0.5","type":"MARKET","side":"SELL"}"#,
        ))
        .unwrap();
        assert_eq!(sale.size, Some(OrderSize::Base(d("0.5"))));
    }

    #[test]
    fn a_trigger_order_is_shown_but_has_no_price_or_time_in_force() {
        let order = live_order(&dto(
            r#"{"symbol":"BTC-USDT","orderId":"11","price":"1","origQty":"1","type":"TRIGGER_LIMIT",
            "side":"SELL","status":"NEW"}"#,
        ))
        .unwrap();
        assert_eq!(order.order_type, OrderType::Other);
        assert_eq!(order.limit_price, None);
        assert_eq!(order.tif, None);
    }

    #[test]
    fn a_row_that_names_no_order_is_no_order() {
        assert!(live_order(&dto(r#"{"symbol":"BTC-USDT","side":"BUY"}"#)).is_none());
        assert!(live_order(&dto(r#"{"orderId":"1","side":"BUY"}"#)).is_none());
        assert!(live_order(&dto(r#"{"symbol":"BTC-USDT","orderId":"1","side":"?"}"#)).is_none());
    }

    #[test]
    fn a_fee_is_counted_in_the_quote_asset_whatever_its_sign() {
        let fill = |asset: &str, side: &str| FillDto {
            symbol: "BTC-USDT".to_owned(),
            id: "5".to_owned(),
            order_id: "9".to_owned(),
            price: "90000".to_owned(),
            qty: "0.001".to_owned(),
            commission: "-0.000001".to_owned(),
            commission_asset: asset.to_owned(),
            time: "1797949790285".to_owned(),
            is_buyer: side.to_owned(),
            is_maker: "true".to_owned(),
        };
        let quote = fill_from(&fill("USDT", "true"), Some("BTC"), Some("USDT")).unwrap();
        assert_eq!(quote.fee, d("0.000001"));
        assert_eq!(quote.side, Side::Buy);
        assert_eq!(quote.liquidity, Some(Liquidity::Maker));
        assert_eq!(quote.id, "BTC-USDT:5");
        assert_eq!(quote.order_id.as_str(), "BTC-USDT:9");
        let base = fill_from(&fill("BTC", "false"), Some("BTC"), Some("USDT")).unwrap();
        assert_eq!(base.fee, d("0.09"));
        assert_eq!(base.side, Side::Sell);
        let other = fill_from(&fill("BNB", "true"), Some("BTC"), Some("USDT")).unwrap();
        assert_eq!(other.fee, Decimal::ZERO);
    }

    fn symbol(json: &str) -> SymbolDto {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn a_market_list_row_gives_the_trading_rules() {
        let (spec, listing) = spec_from(
            &symbol(
                r#"{"symbol":"BTC-USDT","minQty":0.0001826,"maxQty":18.2663756,"minNotional":0.5,
                "maxNotional":7588825.16352942,"maxMarketNotional":7588825.16352942,"status":1,
                "tickSize":0.01,"stepSize":1e-06,"apiStateSell":true,"apiStateBuy":true}"#,
            ),
            7,
        )
        .unwrap();
        assert_eq!(
            (listing.base.as_str(), listing.quote.as_str()),
            ("BTC", "USDT")
        );
        assert_eq!(spec.id.as_str(), "BTC-USDT");
        assert_eq!(spec.price_increment, d("0.01"));
        assert_eq!(spec.base_increment, d("0.000001"));
        assert_eq!(spec.base_min, d("0.0001826"));
        assert_eq!(spec.quote_min, d("0.5"));
        assert_eq!(spec.base_max, Some(d("18.2663756")));
        assert_eq!(spec.quote_max, Some(d("7588825.16352942")));
        assert_eq!(spec.restrictions, Restrictions::default());
        assert_eq!(spec.fetched_ms, 7);
    }

    #[test]
    fn an_offline_or_api_disabled_market_is_restricted_not_dropped() {
        let row = |status: u8, buy: bool, sell: bool| {
            symbol(&format!(
                r#"{{"symbol":"RE-USDT","minQty":2.34,"maxQty":100,"minNotional":1,
                "maxMarketNotional":-1,"status":{status},"tickSize":0.0001,"stepSize":0.01,
                "apiStateBuy":{buy},"apiStateSell":{sell}}}"#
            ))
        };
        let offline = spec_from(&row(0, true, true), 0).unwrap().0;
        assert!(offline.restrictions.offline);
        let closed = spec_from(&row(1, false, false), 0).unwrap().0;
        assert!(closed.restrictions.trading_disabled && !closed.restrictions.offline);
        // One side only is not enough to trade: the market is blocked.
        assert!(
            spec_from(&row(1, true, false), 0)
                .unwrap()
                .0
                .restrictions
                .trading_disabled
        );
        // `-1` is no limit.
        assert_eq!(spec_from(&row(1, true, true), 0).unwrap().0.quote_max, None);
    }

    #[test]
    fn a_market_with_a_missing_rule_or_an_unread_name_is_not_offered() {
        assert!(spec_from(&symbol(r#"{"symbol":"BTC-USDT","status":1}"#), 0).is_none());
        for name in ["ZK-OLD-USDT", "D.O.G.E.-USDT", "$RIF-USDT"] {
            let row = symbol(&format!(
                r#"{{"symbol":"{name}","minQty":1,"minNotional":1,"status":1,"tickSize":0.1,"stepSize":1}}"#
            ));
            assert!(spec_from(&row, 0).is_none(), "{name}");
        }
    }
}
