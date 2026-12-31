//! Between this crate's trading vocabulary and Pionex's: an order's body out, orders, fills and
//! market rules in.
//!
//! Everything about how Pionex spells things lives here. Money is a [`Decimal`] throughout and an
//! order goes out with exactly the digits the user confirmed.

use rust_decimal::Decimal;
use serde_json::{Value, json};

use super::memory::Rules;
use super::wire::{FillDto, OrderDto, SymbolDto, parse_decimal, parse_ms, positive};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions, Side, TimeInForce,
};

/// The coins Pionex quotes spot markets in (all 387 of them, read 2026-12-31), in the order a
/// market written without a separator is tried.
pub const QUOTES: [&str; 4] = ["USDT", "USDC", "BTC", "ETH"];

/// The most decimal places a market's rules are believed to have.
const MAX_PLACES: u32 = 18;

fn is_asset(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_alphanumeric())
}

/// Pionex names a spot market `BASE_QUOTE`: `BTC_USDT`.
///
/// `btc/usdt`, `BTC-USDT` and `BTCUSDT` are the same market. Nothing else is guessed: a bare coin
/// has no quote (`WBTC` is a coin, not a market in BTC), and a perpetual (`BTCUSDT.P`,
/// `BTC_USDT_PERP`) is another market.
pub fn symbol_of(text: &str) -> Option<String> {
    let upper = text.trim().to_ascii_uppercase().replace(['/', '-'], "_");
    if let Some((base, quote)) = upper.split_once('_') {
        return (is_asset(base) && QUOTES.contains(&quote)).then(|| format!("{base}_{quote}"));
    }
    QUOTES.iter().find_map(|quote| {
        let base = upper.strip_suffix(quote)?;
        // One-letter coins are listed against USDT only.
        let least = if quote.starts_with("USD") { 1 } else { 2 };
        (base.len() >= least && is_asset(base)).then(|| format!("{base}_{quote}"))
    })
}

/// The two halves of a market's name.
pub fn split_symbol(symbol: &str) -> Option<(&str, &str)> {
    let (base, quote) = symbol.split_once('_')?;
    (is_asset(base) && is_asset(quote)).then_some((base, quote))
}

/// An order id is the market and Pionex's number: cancelling an order needs the market, so the id
/// carries it (`BTC_USDT:1234567890`).
pub fn compound_id(symbol: &str, order_id: &str) -> String {
    format!("{symbol}:{order_id}")
}

pub fn split_id(id: &str) -> Option<(&str, u64)> {
    let (symbol, number) = id.split_once(':')?;
    split_symbol(symbol)?;
    (!number.is_empty() && number.chars().all(|c| c.is_ascii_digit()))
        .then(|| number.parse().ok().map(|number| (symbol, number)))
        .flatten()
}

/// Whether Pionex takes `id` as a `clientOrderId`: 1 to 64 letters, digits and hyphens.
pub fn is_client_id(id: &str) -> bool {
    (1..=64).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn side_from(text: &str) -> Option<Side> {
    match text.to_ascii_uppercase().as_str() {
        "BUY" => Some(Side::Buy),
        "SELL" => Some(Side::Sell),
        _ => None,
    }
}

/// The body of an order, in Pionex's words. What Pionex has no order for is refused here, before
/// anything is sent.
///
/// A market buy is an amount to spend (`amount`) and a market sale a quantity (`size`): Pionex
/// takes no other form.
pub fn order_body(draft: &OrderDraft, client_id: &str) -> Result<Value> {
    let mut body = json!({
        "clientOrderId": client_id,
        "symbol": draft.product.as_str(),
        "side": match draft.side {
            Side::Buy => "BUY",
            Side::Sell => "SELL",
        },
    });
    match &draft.kind {
        OrderKind::Market { size } => {
            body["type"] = json!("MARKET");
            match (draft.side, size) {
                (Side::Buy, OrderSize::Quote(amount)) => body["amount"] = json!(amount.to_string()),
                (Side::Sell, OrderSize::Base(size)) => body["size"] = json!(size.to_string()),
                (Side::Buy, OrderSize::Base(_)) => {
                    return Err(BrokerError::unsupported(
                        "A Pionex market buy is placed as an amount to spend, not as a quantity of the asset. Enter the amount to spend, or use a limit order.",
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
            if *post_only {
                return Err(BrokerError::unsupported("Pionex has no post-only orders."));
            }
            let ioc = match tif {
                TimeInForce::GoodTilCancelled => false,
                TimeInForce::ImmediateOrCancel => true,
                TimeInForce::FillOrKill => {
                    return Err(BrokerError::unsupported(
                        "Pionex has no fill-or-kill orders.",
                    ));
                }
                TimeInForce::GoodTilDate(_) | TimeInForce::Day => {
                    return Err(BrokerError::unsupported(
                        "Pionex orders last until they are cancelled: they cannot end on a date.",
                    ));
                }
            };
            body["type"] = json!("LIMIT");
            body["size"] = json!(base_size.to_string());
            body["price"] = json!(price.to_string());
            body["IOC"] = json!(ioc);
        }
        OrderKind::StopLimit { .. } => {
            return Err(BrokerError::unsupported(
                "Pionex has no stop orders in its trading API.",
            ));
        }
    }
    Ok(body)
}

/// Why an order's size is one Pionex would refuse. A limit order and a market sale have limits of
/// their own, and [`ProductSpec`] has room for one pair.
pub fn size_issue(draft: &OrderDraft, rules: &Rules) -> Option<String> {
    let (size, least, most, what) = match &draft.kind {
        OrderKind::Limit { base_size, .. } => (
            *base_size,
            rules.min_limit,
            rules.max_limit,
            "a limit order",
        ),
        OrderKind::Market {
            size: OrderSize::Base(size),
        } => (*size, rules.min_sale, rules.max_sale, "a market sale"),
        _ => return None,
    };
    if let Some(least) = least.filter(|least| size < *least) {
        return Some(format!(
            "The size is below this market's minimum of {} for {what}.",
            least.normalize()
        ));
    }
    most.filter(|most| size > *most).map(|most| {
        format!(
            "The size is above this market's maximum of {} for {what}.",
            most.normalize()
        )
    })
}

/// What Pionex's two statuses mean for an order. `OPEN` is open; `CLOSED` says only that the order
/// is over, so how it ended is read from what it traded:
///
/// * an order for a size is filled when all of that size traded, and otherwise it was cancelled
///   (or, immediate-or-cancel, ran out of a counterparty): `Cancelled`, with whatever it filled;
/// * without a readable traded size nobody can tell: `Unknown`;
/// * a market buy is for an amount of money and cannot spend it to the last digit, since what it
///   buys comes in steps of `step`: it is filled when what is left would not buy one more step.
///   Without its amount (the account stream leaves it out) or the step, `Unknown`.
fn status_of(dto: &OrderDto, size: Option<OrderSize>, step: Option<Decimal>) -> OrderStatus {
    match dto.status.to_ascii_uppercase().as_str() {
        "OPEN" => return OrderStatus::Open,
        "CLOSED" => {}
        _ => return OrderStatus::Unknown,
    }
    if parse_decimal(&dto.filled_size).is_none() {
        return OrderStatus::Unknown;
    }
    let filled = positive(&dto.filled_size);
    let spent = positive(&dto.filled_amount);
    let done = match (size, filled) {
        (_, None) => false,
        (Some(OrderSize::Base(size)), Some(filled)) => filled >= size,
        (Some(OrderSize::Quote(amount)), Some(filled)) => {
            let Some(spent) = spent else {
                return OrderStatus::Unknown;
            };
            if spent < amount {
                let Some(one_step) = step
                    .zip(spent.checked_div(filled))
                    .and_then(|(step, price)| step.checked_mul(price))
                else {
                    return OrderStatus::Unknown;
                };
                amount - spent < one_step
            } else {
                true
            }
        }
        (None, Some(_)) => return OrderStatus::Unknown,
    };
    if done {
        OrderStatus::Filled
    } else {
        OrderStatus::Cancelled
    }
}

/// An order as Pionex reports it; `step` is the smallest size its market trades in.
pub fn live_order(dto: &OrderDto, step: Option<Decimal>) -> Option<LiveOrder> {
    split_symbol(&dto.symbol)?;
    let id = compound_id(&dto.symbol, &dto.order_id);
    split_id(&id)?;
    let side = side_from(&dto.side)?;
    let order_type = match dto.kind.to_ascii_uppercase().as_str() {
        "MARKET" => OrderType::Market,
        "LIMIT" => OrderType::Limit,
        _ => OrderType::Other,
    };
    let size = match (order_type, side) {
        (OrderType::Market, Side::Buy) => positive(&dto.amount).map(OrderSize::Quote),
        _ => positive(&dto.size).map(OrderSize::Base),
    };
    let filled_size = positive(&dto.filled_size).unwrap_or(Decimal::ZERO);
    let filled_value = positive(&dto.filled_amount).unwrap_or(Decimal::ZERO);
    let created_ms = parse_ms(&dto.create_time);
    Some(LiveOrder {
        id: OrderId::new(id),
        client_id: (!dto.client_order_id.is_empty())
            .then(|| ClientOrderId::new(&dto.client_order_id)),
        product: ProductId::new(&dto.symbol),
        side,
        order_type,
        status: status_of(dto, size, step),
        tif: match (order_type, dto.ioc) {
            (OrderType::Limit, Some(true)) => Some(TimeInForce::ImmediateOrCancel),
            (OrderType::Limit, Some(false)) => Some(TimeInForce::GoodTilCancelled),
            _ => None,
        },
        size,
        limit_price: (order_type == OrderType::Limit)
            .then(|| positive(&dto.price))
            .flatten(),
        stop_price: None,
        stop_direction: None,
        post_only: false,
        filled_size,
        filled_value,
        average_price: (filled_size > Decimal::ZERO)
            .then(|| filled_value.checked_div(filled_size))
            .flatten()
            .filter(|price| *price > Decimal::ZERO),
        // The fee is in whatever coin it was paid in; the fills, which state a price as well, are
        // the source.
        fees: Decimal::ZERO,
        created_ms,
        updated_ms: parse_ms(&dto.update_time).or(created_ms),
        reason: None,
        stop_triggered: false,
    })
}

/// One fill. The fee is in the quote coin: a fee paid in the base coin is converted at the fill's
/// price, and one paid in a third coin is **not** converted and shows as zero, because no price for
/// that coin is known here. `base` is the coin the market trades, which for a few markets is not
/// the first half of its name (`8BALL_USDT` trades EIGHTBALL).
///
/// An order that traded against another of the same account has two records with one trade number,
/// so a fill is named by its order as well.
pub fn fill_from(dto: &FillDto, base: Option<&str>) -> Option<LiveFill> {
    let (named, quote) = split_symbol(&dto.symbol)?;
    if dto.id.is_empty() {
        return None;
    }
    let order = compound_id(&dto.symbol, &dto.order_id);
    split_id(&order)?;
    let price = parse_decimal(&dto.price)?;
    let paid = parse_decimal(&dto.fee).unwrap_or(Decimal::ZERO).abs();
    let coin = dto.fee_coin.to_ascii_uppercase();
    let fee = if coin == quote {
        paid
    } else if coin == base.unwrap_or(named) {
        paid.checked_mul(price).unwrap_or(Decimal::ZERO)
    } else {
        Decimal::ZERO
    };
    Some(LiveFill {
        id: format!("{order}:{}", dto.id),
        order_id: OrderId::new(order),
        product: ProductId::new(&dto.symbol),
        side: side_from(&dto.side)?,
        price,
        size: parse_decimal(&dto.size)?,
        fee,
        liquidity: match dto.role.to_ascii_uppercase().as_str() {
            "MAKER" => Some(Liquidity::Maker),
            "TAKER" => Some(Liquidity::Taker),
            _ => None,
        },
        time_ms: parse_ms(&dto.timestamp)?,
    })
}

/// The market's rules, or `None` when Pionex did not state all of them or the market is not a spot
/// market this crate reads (see [`symbol_of`]). A missing rule is not replaced by a neighbouring
/// one and is not read as "no limit": the market is not offered.
pub fn spec_from(dto: &SymbolDto, now_ms: i64) -> Option<(ProductSpec, Rules)> {
    if dto.kind != "SPOT" || symbol_of(&dto.symbol).as_deref() != Some(dto.symbol.as_str()) {
        return None;
    }
    let (name, quote) = split_symbol(&dto.symbol)?;
    if !is_asset(&dto.base_currency) || dto.quote_currency != quote {
        return None;
    }
    let step = |places: Option<u32>| {
        places
            .filter(|places| *places <= MAX_PLACES)
            .map(|places| Decimal::new(1, places))
    };
    let base_increment = step(dto.base_precision)?;
    let least = |text: &str| parse_decimal(text).filter(|v| *v >= Decimal::ZERO);
    let (min_limit, min_sale) = (least(&dto.min_trade_size)?, least(&dto.min_trade_dumping)?);
    let (max_limit, max_sale) = (
        positive(&dto.max_trade_size)?,
        positive(&dto.max_trade_dumping)?,
    );
    let spec = ProductSpec {
        id: ProductId::new(&dto.symbol),
        base: dto.base_currency.clone(),
        quote: quote.to_owned(),
        display_name: format!("{name}/{quote}"),
        price_increment: step(dto.quote_precision)?,
        base_increment,
        quote_increment: step(dto.amount_precision)?,
        base_min: min_limit.min(min_sale),
        base_max: Some(max_limit.max(max_sale)),
        quote_min: least(&dto.min_amount)?,
        // Pionex states no greatest value.
        quote_max: None,
        restrictions: Restrictions {
            trading_disabled: dto.enable != Some(true),
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    };
    let rules = Rules {
        base: dto.base_currency.clone(),
        quote: quote.to_owned(),
        base_step: base_increment,
        min_limit: Some(min_limit),
        max_limit: Some(max_limit),
        min_sale: Some(min_sale),
        max_sale: Some(max_sale),
        buy_ceiling: positive(&dto.buy_ceiling),
        sell_floor: positive(&dto.sell_floor),
    };
    Some((spec, rules))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::StopDirection;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn draft(side: Side, kind: OrderKind) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTC_USDT"),
            side,
            kind,
        }
    }

    fn limit(tif: TimeInForce, post_only: bool) -> OrderDraft {
        draft(
            Side::Buy,
            OrderKind::Limit {
                base_size: d("0.00100"),
                price: d("90000.10"),
                tif,
                post_only,
            },
        )
    }

    fn market(side: Side, size: OrderSize) -> OrderDraft {
        draft(side, OrderKind::Market { size })
    }

    #[test]
    fn a_bare_coin_is_no_market() {
        for coin in ["WBTC", "BTC", "ETH", "USDC"] {
            assert_eq!(symbol_of(coin), None, "{coin}");
        }
        assert_eq!(symbol_of("AUSDT").as_deref(), Some("A_USDT"));
        assert_eq!(symbol_of("wbtcbtc").as_deref(), Some("WBTC_BTC"));
    }

    #[test]
    fn order_ids_carry_their_market() {
        let id = compound_id("BTC_USDT", "1234567890123456789");
        assert_eq!(
            split_id(&id),
            Some(("BTC_USDT", 1_234_567_890_123_456_789_u64))
        );
        for bad in ["42", ":42", "BTC_USDT:", "", "BTC_USDT:4x", "BTCUSDT:4"] {
            assert_eq!(split_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn client_ids_are_letters_digits_and_hyphens() {
        assert!(is_client_id("0f8fad5b-d9cb-469f-a165-70867728950e"));
        assert!(is_client_id(&"x".repeat(64)));
        for bad in ["", "a b", "a_b", "ü", &"x".repeat(65)] {
            assert!(!is_client_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn a_limit_order_goes_out_with_exactly_the_confirmed_digits() {
        assert_eq!(
            order_body(&limit(TimeInForce::GoodTilCancelled, false), "cid-1").unwrap(),
            json!({"clientOrderId": "cid-1", "symbol": "BTC_USDT", "side": "BUY", "type": "LIMIT",
                "size": "0.00100", "price": "90000.10", "IOC": false})
        );
        let ioc = order_body(&limit(TimeInForce::ImmediateOrCancel, false), "c").unwrap();
        assert_eq!(ioc["IOC"], true);
    }

    #[test]
    fn a_market_buy_is_an_amount_to_spend_and_a_sale_a_quantity() {
        assert_eq!(
            order_body(&market(Side::Buy, OrderSize::Quote(d("250"))), "c").unwrap(),
            json!({"clientOrderId": "c", "symbol": "BTC_USDT", "side": "BUY", "type": "MARKET",
                "amount": "250"})
        );
        assert_eq!(
            order_body(&market(Side::Sell, OrderSize::Base(d("0.5"))), "c").unwrap(),
            json!({"clientOrderId": "c", "symbol": "BTC_USDT", "side": "SELL", "type": "MARKET",
                "size": "0.5"})
        );
    }

    #[test]
    fn what_pionex_cannot_do_is_refused_before_anything_is_sent() {
        let stop = draft(
            Side::Sell,
            OrderKind::StopLimit {
                base_size: d("1"),
                stop_price: d("1"),
                limit_price: d("1"),
                direction: StopDirection::Down,
                tif: TimeInForce::GoodTilCancelled,
            },
        );
        for refused in [
            limit(TimeInForce::GoodTilCancelled, true),
            limit(TimeInForce::FillOrKill, false),
            limit(TimeInForce::Day, false),
            limit(TimeInForce::GoodTilDate(1), false),
            market(Side::Buy, OrderSize::Base(d("1"))),
            market(Side::Sell, OrderSize::Quote(d("1"))),
            stop,
        ] {
            assert!(order_body(&refused, "c").is_err(), "{refused:?}");
        }
    }

    fn order(json: Value) -> LiveOrder {
        live_order(&serde_json::from_value(json).unwrap(), Some(d("0.000001"))).unwrap()
    }

    #[test]
    fn a_resting_limit_order_is_read() {
        let order = order(
            json!({"orderId": 1_234_567_890_123_456_789_i64, "symbol": "BTC_USDT",
            "type": "LIMIT", "side": "SELL", "price": "90000", "size": "0.001",
            "filledSize": "0.0004", "filledAmount": "36", "fee": "0.018", "feeCoin": "USDT",
            "status": "OPEN", "IOC": false, "clientOrderId": "c-1", "source": "API",
            "createTime": 1_797_949_790_285_i64, "updateTime": 1_797_949_790_999_i64}),
        );
        assert_eq!(order.id.as_str(), "BTC_USDT:1234567890123456789");
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
        assert_eq!(order.average_price, Some(d("90000")));
        assert_eq!(order.tif, Some(TimeInForce::GoodTilCancelled));
        assert_eq!(order.created_ms, Some(1_797_949_790_285));
        assert_eq!(order.updated_ms, Some(1_797_949_790_999));
    }

    #[test]
    fn how_a_closed_order_ended_is_read_from_what_it_traded() {
        let sized = |kind: &str, side: &str, filled: &str| {
            order(
                json!({"orderId": 1, "symbol": "BTC_USDT", "type": kind, "side": side,
                "size": "0.001", "price": "90000", "filledSize": filled,
                "filledAmount": "1", "status": "CLOSED"}),
            )
            .status
        };
        assert_eq!(sized("LIMIT", "BUY", "0.001"), OrderStatus::Filled);
        assert_eq!(sized("LIMIT", "BUY", "0.0004"), OrderStatus::Cancelled);
        assert_eq!(sized("LIMIT", "BUY", "0"), OrderStatus::Cancelled);
        assert_eq!(sized("MARKET", "SELL", "0.001"), OrderStatus::Filled);

        let bought = |amount: Option<&str>, filled: &str, spent: &str| {
            let mut row = json!({"orderId": 1, "symbol": "BTC_USDT", "type": "MARKET",
                "side": "BUY", "filledSize": filled, "filledAmount": spent, "status": "CLOSED"});
            if let Some(amount) = amount {
                row["amount"] = json!(amount);
            }
            order(row).status
        };
        // At 90000 one step of 0.000001 costs 0.09.
        assert_eq!(bought(Some("50"), "0.000555", "49.95"), OrderStatus::Filled);
        assert_eq!(bought(Some("50"), "0.0005", "45"), OrderStatus::Cancelled);
        assert_eq!(bought(Some("50"), "0", "0"), OrderStatus::Cancelled);
        // Without the market's step, or without what was traded, it is not guessed.
        let bare = |filled: Option<&str>| {
            let mut row = json!({"orderId": 1, "symbol": "BTC_USDT", "type": "MARKET",
                "side": "BUY", "amount": "50", "filledAmount": "49.95", "status": "CLOSED"});
            if let Some(filled) = filled {
                row["filledSize"] = json!(filled);
            }
            live_order(&serde_json::from_value(row).unwrap(), None)
                .unwrap()
                .status
        };
        assert_eq!(bare(Some("0.000555")), OrderStatus::Unknown);
        assert_eq!(bare(None), OrderStatus::Unknown);
        // The stream leaves the amount out: not guessed.
        assert_eq!(bought(None, "0.000555", "49.95"), OrderStatus::Unknown);
        assert_eq!(bought(None, "0", "0"), OrderStatus::Cancelled);
    }

    #[test]
    fn a_row_that_names_no_order_and_a_status_never_seen_are_not_guessed() {
        let read = |json: Value| live_order(&serde_json::from_value(json).unwrap(), None);
        assert!(read(json!({"symbol": "BTC_USDT", "side": "BUY"})).is_none());
        assert!(read(json!({"orderId": 1, "side": "BUY"})).is_none());
        assert!(read(json!({"orderId": 1, "symbol": "BTC_USDT", "side": "?"})).is_none());
        let odd = read(
            json!({"orderId": 1, "symbol": "BTC_USDT", "side": "BUY", "size": "1",
            "type": "LIMIT", "status": "FROZEN"}),
        )
        .unwrap();
        assert_eq!(odd.status, OrderStatus::Unknown);
    }

    #[test]
    fn a_fee_is_counted_in_the_quote_coin() {
        let fill = |symbol: &str, coin: &str, base: Option<&str>| {
            let dto = serde_json::from_value(json!({"id": 5, "orderId": 9, "symbol": symbol,
                "side": "BUY", "role": "MAKER", "price": "90000", "size": "0.001",
                "fee": "0.000001", "feeCoin": coin, "timestamp": 1_797_949_790_285_i64}))
            .unwrap();
            fill_from(&dto, base).unwrap()
        };
        let quote = fill("BTC_USDT", "USDT", Some("BTC"));
        assert_eq!(quote.fee, d("0.000001"));
        assert_eq!(quote.liquidity, Some(Liquidity::Maker));
        assert_eq!(quote.id, "BTC_USDT:9:5");
        assert_eq!(quote.order_id.as_str(), "BTC_USDT:9");
        assert_eq!(fill("BTC_USDT", "BTC", None).fee, d("0.09"));
        assert_eq!(fill("BTC_USDT", "BNB", None).fee, Decimal::ZERO);
        // The coin a market trades is not always the one in its name.
        assert_eq!(
            fill("8BALL_USDT", "EIGHTBALL", Some("EIGHTBALL")).fee,
            d("0.09")
        );
    }

    fn row() -> Value {
        json!({"symbol": "XTZ_USDT", "type": "SPOT", "baseCurrency": "XTZ",
            "quoteCurrency": "USDT", "basePrecision": 2, "quotePrecision": 4,
            "amountPrecision": 8, "minAmount": "10", "minTradeSize": "0.1",
            "maxTradeSize": "1000000", "minTradeDumping": "0.01", "maxTradeDumping": "100000",
            "enable": true, "buyCeiling": "1.1", "sellFloor": "0.9"})
    }

    fn spec(row: Value) -> Option<(ProductSpec, Rules)> {
        spec_from(&serde_json::from_value(row).unwrap(), 7)
    }

    #[test]
    fn a_limit_order_and_a_market_sale_keep_their_own_limits() {
        let (spec, rules) = spec(row()).unwrap();
        assert_eq!(
            (
                spec.price_increment,
                spec.base_increment,
                spec.quote_increment
            ),
            (d("0.0001"), d("0.01"), d("0.00000001"))
        );
        assert_eq!(spec.quote_min, d("10"));
        assert!(spec.restrictions.blocked_reason().is_none());
        // The specification takes what either allows; the order's own limit decides.
        assert_eq!(
            (spec.base_min, spec.base_max),
            (d("0.01"), Some(d("1000000")))
        );
        let sized = |size: &str, limit: bool| {
            let size = d(size);
            let kind = if limit {
                OrderKind::Limit {
                    base_size: size,
                    price: d("1"),
                    tif: TimeInForce::GoodTilCancelled,
                    post_only: false,
                }
            } else {
                OrderKind::Market {
                    size: OrderSize::Base(size),
                }
            };
            size_issue(&draft(Side::Sell, kind), &rules)
        };
        assert!(sized("0.05", true).unwrap().contains("minimum of 0.1"));
        assert_eq!(sized("0.05", false), None);
        assert_eq!(sized("200000", true), None);
        assert!(
            sized("200000", false)
                .unwrap()
                .contains("maximum of 100000")
        );
    }

    #[test]
    fn a_market_that_is_shut_is_restricted_and_one_not_fully_stated_is_not_offered() {
        let with = |key: &str, value: Value| {
            let mut changed = row();
            changed[key] = value;
            spec(changed)
        };
        for off in [json!(false), Value::Null] {
            let (spec, _) = with("enable", off).unwrap();
            assert!(spec.restrictions.trading_disabled);
        }
        for (key, value) in [
            ("type", json!("PERP")),
            ("symbol", json!("XTZ_USDT_PERP")),
            ("quoteCurrency", json!("USDC")),
            ("minAmount", Value::Null),
            ("maxTradeSize", json!("0")),
            ("basePrecision", Value::Null),
            ("quotePrecision", json!(99)),
        ] {
            assert!(with(key, value.clone()).is_none(), "{key}: {value}");
        }
    }
}
