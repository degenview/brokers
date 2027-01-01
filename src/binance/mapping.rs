//! Between this crate's trading vocabulary and Binance's: order parameters out, orders, trades
//! and market rules in.
//!
//! Everything about how Binance spells things lives here. Money is a [`Decimal`] throughout and an
//! order goes out with exactly the digits the user confirmed.

use rust_decimal::Decimal;
use serde_json::Value;

use super::wire::{OrderDto, SymbolDto, TradeDto, parse_decimal};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::Execution;
use crate::model::types::{
    ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions, Side, StopDirection, TimeInForce,
};

/// Binance names a market by joining its two assets: `BTCUSDT`.
pub fn symbol_of(text: &str) -> Option<String> {
    let upper: String = text
        .trim()
        .to_ascii_uppercase()
        .chars()
        .filter(|c| !matches!(c, '/' | '-'))
        .collect();
    (upper.len() >= 5 && upper.chars().all(|c| c.is_ascii_alphanumeric())).then_some(upper)
}

/// An order id is the market and Binance's number: Binance finds, cancels and lists orders per
/// market, so the id carries the market (`BTCUSDT:4293153`).
pub fn compound_id(symbol: &str, order_id: i64) -> String {
    format!("{symbol}:{order_id}")
}

pub fn split_id(id: &str) -> Option<(&str, i64)> {
    let (symbol, number) = id.split_once(':')?;
    let number = number.parse::<i64>().ok()?;
    (!symbol.is_empty()).then_some((symbol, number))
}

fn side_text(side: Side) -> &'static str {
    match side {
        Side::Buy => "BUY",
        Side::Sell => "SELL",
    }
}

pub fn side_from(text: &str) -> Option<Side> {
    match text {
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
            "Binance has no good-till-date orders.",
        )),
        TimeInForce::Day => Err(BrokerError::unsupported(
            "Binance has no day orders: they last until cancelled.",
        )),
    }
}

/// The parameters of an order, in Binance's words. `client_id` is the id we chose for it.
pub fn order_params(
    draft: &OrderDraft,
    client_id: Option<&str>,
) -> Result<Vec<(&'static str, String)>> {
    let mut params = vec![
        ("symbol", draft.product.as_str().to_owned()),
        ("side", side_text(draft.side).to_owned()),
    ];
    match &draft.kind {
        OrderKind::Market { size } => {
            params.push(("type", "MARKET".to_owned()));
            match size {
                OrderSize::Base(quantity) => params.push(("quantity", quantity.to_string())),
                OrderSize::Quote(amount) => params.push(("quoteOrderQty", amount.to_string())),
            }
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            let tif_word = tif_text(*tif)?;
            if *post_only {
                // `LIMIT_MAKER` takes no time in force: it always rests until cancelled.
                if *tif != TimeInForce::GoodTilCancelled {
                    return Err(BrokerError::invalid(
                        "A post-only order stays until cancelled; it cannot be immediate-or-cancel or fill-or-kill.",
                    ));
                }
                params.push(("type", "LIMIT_MAKER".to_owned()));
            } else {
                params.push(("type", "LIMIT".to_owned()));
                params.push(("timeInForce", tif_word.to_owned()));
            }
            params.push(("quantity", base_size.to_string()));
            params.push(("price", price.to_string()));
        }
        OrderKind::StopLimit {
            base_size,
            stop_price,
            limit_price,
            direction,
            tif,
        } => {
            let kind = match (draft.side, direction) {
                (Side::Sell, StopDirection::Down) | (Side::Buy, StopDirection::Up) => {
                    "STOP_LOSS_LIMIT"
                }
                (Side::Sell, StopDirection::Up) | (Side::Buy, StopDirection::Down) => {
                    "TAKE_PROFIT_LIMIT"
                }
            };
            params.push(("type", kind.to_owned()));
            params.push(("timeInForce", tif_text(*tif)?.to_owned()));
            params.push(("quantity", base_size.to_string()));
            params.push(("price", limit_price.to_string()));
            params.push(("stopPrice", stop_price.to_string()));
        }
    }
    if let Some(client_id) = client_id {
        params.push(("newClientOrderId", client_id.to_owned()));
    }
    Ok(params)
}

pub fn status(text: &str) -> OrderStatus {
    match text {
        "NEW" | "PARTIALLY_FILLED" => OrderStatus::Open,
        "PENDING_NEW" => OrderStatus::Pending,
        "PENDING_CANCEL" => OrderStatus::CancelQueued,
        "FILLED" => OrderStatus::Filled,
        "CANCELED" => OrderStatus::Cancelled,
        "EXPIRED" | "EXPIRED_IN_MATCH" => OrderStatus::Expired,
        "REJECTED" => OrderStatus::Failed,
        _ => OrderStatus::Unknown,
    }
}

fn order_type(text: &str) -> (OrderType, bool) {
    match text {
        "MARKET" => (OrderType::Market, false),
        "LIMIT" => (OrderType::Limit, false),
        "LIMIT_MAKER" => (OrderType::Limit, true),
        "STOP_LOSS_LIMIT" | "TAKE_PROFIT_LIMIT" => (OrderType::StopLimit, false),
        // Stop-market, trailing and the rest: shown and cancelled, not created here.
        _ => (OrderType::Other, false),
    }
}

fn stop_direction(kind: &str, side: Side) -> Option<StopDirection> {
    match (kind, side) {
        ("STOP_LOSS_LIMIT", Side::Sell) | ("TAKE_PROFIT_LIMIT", Side::Buy) => {
            Some(StopDirection::Down)
        }
        ("STOP_LOSS_LIMIT", Side::Buy) | ("TAKE_PROFIT_LIMIT", Side::Sell) => {
            Some(StopDirection::Up)
        }
        _ => None,
    }
}

/// `INSUFFICIENT_BALANCES` as a sentence.
pub fn humanise(code: &str) -> String {
    let words = code.replace('_', " ").to_lowercase();
    let mut chars = words.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

/// An order as Binance describes it, whether a REST answer or a stream report said so.
#[derive(Default)]
pub struct RawOrder {
    pub symbol: String,
    pub order_id: i64,
    pub client_id: String,
    pub side: String,
    pub kind: String,
    pub tif: String,
    pub price: String,
    pub stop_price: String,
    pub orig_qty: String,
    pub executed_qty: String,
    pub executed_quote: String,
    pub quote_qty: String,
    pub status: String,
    pub created_ms: i64,
    pub updated_ms: i64,
    /// Whether the order is on the book (a stop order is not until it triggers). `None` when the
    /// source did not say.
    pub working: Option<bool>,
    pub reason: String,
}

impl From<&OrderDto> for RawOrder {
    fn from(dto: &OrderDto) -> Self {
        Self {
            symbol: dto.symbol.clone(),
            order_id: dto.order_id,
            client_id: dto.client_order_id.clone(),
            side: dto.side.clone(),
            kind: dto.order_type.clone(),
            tif: dto.time_in_force.clone(),
            price: dto.price.clone(),
            stop_price: dto.stop_price.clone(),
            orig_qty: dto.orig_qty.clone(),
            executed_qty: dto.executed_qty.clone(),
            executed_quote: dto.cummulative_quote_qty.clone(),
            quote_qty: dto.orig_quote_order_qty.clone(),
            status: dto.status.clone(),
            created_ms: dto.time,
            updated_ms: dto.update_time,
            working: Some(dto.is_working),
            reason: String::new(),
        }
    }
}

/// An `executionReport` from the account stream.
pub fn raw_from_report(event: &Value) -> Option<RawOrder> {
    let text = |key: &str| {
        event
            .get(key)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    };
    let number = |key: &str| event.get(key).and_then(Value::as_i64).unwrap_or(0);
    // The client id of a cancel is its own; the order's is in `C`.
    let original = text("C");
    let client_id = if original.is_empty() {
        text("c")
    } else {
        original
    };
    let order_id = event.get("i").and_then(Value::as_i64)?;
    Some(RawOrder {
        symbol: text("s"),
        order_id,
        client_id,
        side: text("S"),
        kind: text("o"),
        tif: text("f"),
        price: text("p"),
        stop_price: text("P"),
        orig_qty: text("q"),
        executed_qty: text("z"),
        executed_quote: text("Z"),
        quote_qty: text("Q"),
        status: text("X"),
        created_ms: number("O"),
        updated_ms: number("T"),
        working: event.get("w").and_then(Value::as_bool),
        reason: text("r"),
    })
}

pub fn live_order(raw: &RawOrder) -> Option<LiveOrder> {
    if raw.symbol.is_empty() {
        return None;
    }
    let side = side_from(&raw.side)?;
    let (kind, post_only) = order_type(&raw.kind);
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    // A market order placed by amount to spend carries that amount; its `origQty` can hold what was
    // bought, which is not what was asked for.
    let size = match (kind, positive(&raw.orig_qty), positive(&raw.quote_qty)) {
        (OrderType::Market, _, Some(quote)) => Some(OrderSize::Quote(quote)),
        (_, Some(base), _) => Some(OrderSize::Base(base)),
        (_, None, Some(quote)) => Some(OrderSize::Quote(quote)),
        (_, None, None) => None,
    };
    // Older orders can report a negative executed quote amount; that is no value at all.
    let filled_size = parse_decimal(&raw.executed_qty)
        .filter(|v| *v >= Decimal::ZERO)
        .unwrap_or(Decimal::ZERO);
    let filled_value = parse_decimal(&raw.executed_quote)
        .filter(|v| *v >= Decimal::ZERO)
        .unwrap_or(Decimal::ZERO);
    Some(LiveOrder {
        id: OrderId::new(compound_id(&raw.symbol, raw.order_id)),
        client_id: (!raw.client_id.is_empty()).then(|| ClientOrderId::new(&raw.client_id)),
        product: ProductId::new(&raw.symbol),
        side,
        order_type: kind,
        status: status(&raw.status),
        tif: match (kind, raw.tif.as_str()) {
            (OrderType::Market, _) => None,
            (_, "GTC") => Some(TimeInForce::GoodTilCancelled),
            (_, "IOC") => Some(TimeInForce::ImmediateOrCancel),
            (_, "FOK") => Some(TimeInForce::FillOrKill),
            _ if post_only => Some(TimeInForce::GoodTilCancelled),
            _ => None,
        },
        size,
        limit_price: match kind {
            OrderType::Limit | OrderType::StopLimit => positive(&raw.price),
            _ => None,
        },
        stop_price: positive(&raw.stop_price),
        stop_direction: stop_direction(&raw.kind, side),
        post_only,
        filled_size,
        filled_value,
        average_price: (filled_size > Decimal::ZERO).then(|| filled_value / filled_size),
        // Binance reports a fee per trade, in whatever asset it was paid in, not per order.
        fees: Decimal::ZERO,
        created_ms: (raw.created_ms > 0).then_some(raw.created_ms),
        updated_ms: (raw.updated_ms > 0).then_some(raw.updated_ms),
        reason: (!raw.reason.is_empty() && raw.reason != "NONE").then(|| humanise(&raw.reason)),
        stop_triggered: kind == OrderType::StopLimit
            && (raw.working.unwrap_or(false) || filled_size > Decimal::ZERO),
    })
}

pub fn order_from(dto: &OrderDto) -> Option<LiveOrder> {
    live_order(&RawOrder::from(dto))
}

/// One trade. The fee is in the quote asset: a fee paid in the base asset is converted at the
/// trade's price, and one paid in a third asset (BNB, with Binance's discount) is **not** converted
/// and shows as zero, because no price for that asset is known here.
pub fn fill_from(dto: &TradeDto, base: Option<&str>, quote: Option<&str>) -> Option<LiveFill> {
    if dto.symbol.is_empty() {
        return None;
    }
    let price = parse_decimal(&dto.price)?;
    let size = parse_decimal(&dto.qty)?;
    let commission = parse_decimal(&dto.commission).unwrap_or(Decimal::ZERO);
    let fee = if Some(dto.commission_asset.as_str()) == quote {
        commission
    } else if Some(dto.commission_asset.as_str()) == base {
        commission * price
    } else {
        Decimal::ZERO
    };
    Some(LiveFill {
        id: compound_id(&dto.symbol, dto.id.unwrap_or_default()),
        order_id: OrderId::new(compound_id(&dto.symbol, dto.order_id.unwrap_or_default())),
        product: ProductId::new(&dto.symbol),
        side: if dto.is_buyer.unwrap_or_default() {
            Side::Buy
        } else {
            Side::Sell
        },
        price,
        size,
        fee,
        liquidity: Some(if dto.is_maker.unwrap_or_default() {
            Liquidity::Maker
        } else {
            Liquidity::Taker
        }),
        time_ms: dto.time.unwrap_or_default(),
    })
}

/// One trade with the fee as Binance took it. `None` when any part of it is missing or cannot be
/// read: [`fill_from`] shows such a row as best it can, a ledger must not.
pub fn execution_from(
    dto: &TradeDto,
    base: Option<&str>,
    quote: Option<&str>,
) -> Option<Execution> {
    let fee_paid = parse_decimal(&dto.commission)?;
    dto.id
        .and(dto.order_id)
        .and(dto.time)
        .and(dto.is_buyer)
        .and(dto.is_maker)?;
    if dto.commission_asset.is_empty() {
        return None;
    }
    Some(Execution {
        fill: fill_from(dto, base, quote)?,
        fee_paid,
        fee_asset: dto.commission_asset.clone(),
    })
}

/// Which kinds of order a market takes, from its `orderTypes`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TypeSet {
    pub market: bool,
    pub limit: bool,
    pub limit_maker: bool,
    pub stop_limit: bool,
    /// A market order may be sized in the quote asset.
    pub quote_sized_market: bool,
}

impl Default for TypeSet {
    /// Until the market's own list has been read, nothing is taken away.
    fn default() -> Self {
        Self {
            market: true,
            limit: true,
            limit_maker: true,
            stop_limit: true,
            quote_sized_market: true,
        }
    }
}

/// What the connection needs to know about a market that [`ProductSpec`] does not carry.
#[derive(Clone, Debug)]
pub struct Listing {
    pub base: String,
    pub quote: String,
    pub types: TypeSet,
}

fn filter<'a>(dto: &'a SymbolDto, name: &str) -> Option<&'a Value> {
    dto.filters
        .iter()
        .find(|f| f.get("filterType").and_then(Value::as_str) == Some(name))
}

fn field(filter: Option<&Value>, key: &str) -> Option<Decimal> {
    filter
        .and_then(|f| f.get(key))
        .and_then(Value::as_str)
        .and_then(parse_decimal)
}

/// The market's rules, or `None` when Binance did not state all of them. A missing rule is not
/// replaced by a neighbouring one and is not read as "no limit": the market is not offered.
pub fn spec_from(dto: &SymbolDto, now_ms: i64) -> Option<(ProductSpec, Listing)> {
    if dto.symbol.is_empty() || dto.base_asset.is_empty() || dto.quote_asset.is_empty() {
        return None;
    }
    let price = filter(dto, "PRICE_FILTER");
    let lot = filter(dto, "LOT_SIZE");
    let notional = filter(dto, "NOTIONAL").or_else(|| filter(dto, "MIN_NOTIONAL"));
    let price_increment = field(price, "tickSize").filter(|v| *v > Decimal::ZERO)?;
    let base_increment = field(lot, "stepSize").filter(|v| *v > Decimal::ZERO)?;
    let base_min = field(lot, "minQty").filter(|v| *v >= Decimal::ZERO)?;
    let quote_min = field(notional, "minNotional").filter(|v| *v >= Decimal::ZERO)?;
    let precision = dto.quote_asset_precision.unwrap_or(8).min(28);
    let types = if dto.order_types.is_empty() {
        TypeSet::default()
    } else {
        let has = |name: &str| dto.order_types.iter().any(|t| t == name);
        TypeSet {
            market: has("MARKET"),
            limit: has("LIMIT"),
            limit_maker: has("LIMIT_MAKER"),
            stop_limit: has("STOP_LOSS_LIMIT") && has("TAKE_PROFIT_LIMIT"),
            quote_sized_market: has("MARKET") && dto.quote_order_qty_market_allowed,
        }
    };
    let spec = ProductSpec {
        id: ProductId::new(&dto.symbol),
        base: dto.base_asset.clone(),
        quote: dto.quote_asset.clone(),
        display_name: format!("{}/{}", dto.base_asset, dto.quote_asset),
        price_increment,
        base_increment,
        // Binance states no step for an amount to spend, only how many places the quote asset has.
        quote_increment: Decimal::new(1, precision),
        base_min,
        base_max: field(lot, "maxQty").filter(|v| *v > Decimal::ZERO),
        quote_min,
        quote_max: field(notional, "maxNotional").filter(|v| *v > Decimal::ZERO),
        restrictions: Restrictions {
            trading_disabled: !dto.is_spot_trading_allowed,
            cancel_only: false,
            limit_only: !types.market,
            post_only: false,
            auction_mode: false,
            view_only: false,
            offline: dto.status != "TRADING",
        },
        fetched_ms: now_ms,
    };
    let listing = Listing {
        base: dto.base_asset.clone(),
        quote: dto.quote_asset.clone(),
        types,
    };
    Some((spec, listing))
}

/// Binance's error codes that mean the credentials do not work, whatever the HTTP status was.
const CREDENTIAL_CODES: [&str; 4] = ["-1022", "-2008", "-2014", "-2015"];

/// Puts a failure in this crate's terms. Binance reports several credential problems as a plain
/// 400; they are authentication errors, and the key's own limits (an address restriction, a missing
/// permission) are named because Binance gives them one code.
pub fn translate(error: BrokerError) -> BrokerError {
    let Some(code) = error
        .code
        .as_deref()
        .filter(|c| CREDENTIAL_CODES.contains(c))
    else {
        return error;
    };
    let text = match code {
        "-2015" => {
            "Binance refused this key. It may be wrong or revoked, restricted to another IP address, or lack a permission this needs."
        }
        "-2014" | "-2008" => "The API key is not one Binance recognises.",
        _ => {
            "Binance did not accept the signature of this request. Check that the secret key belongs to this API key."
        }
    };
    BrokerError {
        kind: ErrorKind::Auth,
        user_text: text.to_owned(),
        ..error
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn draft(kind: OrderKind, side: Side) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTCUSDT"),
            side,
            kind,
        }
    }

    fn params(draft: &OrderDraft) -> Vec<(String, String)> {
        order_params(draft, Some("cid-1"))
            .unwrap()
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect()
    }

    fn get<'a>(params: &'a [(String, String)], key: &str) -> Option<&'a str> {
        params
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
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
        assert_eq!(compound_id("BTCUSDT", 42), "BTCUSDT:42");
        assert_eq!(split_id("BTCUSDT:42"), Some(("BTCUSDT", 42)));
        for bad in ["42", ":42", "BTCUSDT:", "BTCUSDT:x", ""] {
            assert_eq!(split_id(bad), None, "{bad:?}");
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
        let sent = params(&order);
        assert_eq!(get(&sent, "type"), Some("LIMIT"));
        assert_eq!(get(&sent, "timeInForce"), Some("IOC"));
        assert_eq!(get(&sent, "quantity"), Some("0.00100"));
        assert_eq!(get(&sent, "price"), Some("90000.10"));
        assert_eq!(get(&sent, "side"), Some("BUY"));
        assert_eq!(get(&sent, "newClientOrderId"), Some("cid-1"));
    }

    #[test]
    fn post_only_is_a_limit_maker_without_a_time_in_force() {
        let mut order = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("10"),
                tif: TimeInForce::GoodTilCancelled,
                post_only: true,
            },
            Side::Sell,
        );
        let sent = params(&order);
        assert_eq!(get(&sent, "type"), Some("LIMIT_MAKER"));
        assert_eq!(get(&sent, "timeInForce"), None);
        if let OrderKind::Limit { tif, .. } = &mut order.kind {
            *tif = TimeInForce::FillOrKill;
        }
        let error = order_params(&order, None).unwrap_err();
        assert_eq!(error.kind, ErrorKind::Invalid);
    }

    #[test]
    fn a_good_til_date_order_is_refused_before_anything_is_sent() {
        let order = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("10"),
                tif: TimeInForce::GoodTilDate(1),
                post_only: false,
            },
            Side::Buy,
        );
        assert_eq!(
            order_params(&order, None).unwrap_err().kind,
            ErrorKind::Unsupported
        );
    }

    #[test]
    fn market_orders_are_sized_in_base_or_quote_never_both() {
        let base = params(&draft(
            OrderKind::Market {
                size: OrderSize::Base(d("0.5")),
            },
            Side::Sell,
        ));
        assert_eq!(get(&base, "quantity"), Some("0.5"));
        assert_eq!(get(&base, "quoteOrderQty"), None);
        let quote = params(&draft(
            OrderKind::Market {
                size: OrderSize::Quote(d("25")),
            },
            Side::Buy,
        ));
        assert_eq!(get(&quote, "quoteOrderQty"), Some("25"));
        assert_eq!(get(&quote, "quantity"), None);
        assert_eq!(get(&quote, "type"), Some("MARKET"));
    }

    #[test]
    fn a_stop_picks_binances_type_from_the_side_and_the_direction() {
        let stop = |side, direction| {
            params(&draft(
                OrderKind::StopLimit {
                    base_size: d("1"),
                    stop_price: d("95"),
                    limit_price: d("94"),
                    direction,
                    tif: TimeInForce::GoodTilCancelled,
                },
                side,
            ))
        };
        for (side, direction, kind) in [
            (Side::Sell, StopDirection::Down, "STOP_LOSS_LIMIT"),
            (Side::Buy, StopDirection::Up, "STOP_LOSS_LIMIT"),
            (Side::Sell, StopDirection::Up, "TAKE_PROFIT_LIMIT"),
            (Side::Buy, StopDirection::Down, "TAKE_PROFIT_LIMIT"),
        ] {
            let sent = stop(side, direction);
            assert_eq!(get(&sent, "type"), Some(kind), "{side:?} {direction:?}");
            assert_eq!(get(&sent, "stopPrice"), Some("95"));
            assert_eq!(get(&sent, "price"), Some("94"));
            assert_eq!(get(&sent, "timeInForce"), Some("GTC"));
            // And back: what Binance lists maps to the direction that was asked for.
            assert_eq!(stop_direction(kind, side), Some(direction));
        }
        assert_eq!(stop_direction("LIMIT", Side::Sell), None);
    }

    fn rest_order(extra: Value) -> OrderDto {
        let mut base = json!({
            "symbol": "BTCUSDT", "orderId": 7, "clientOrderId": "cid-7", "price": "90000.00",
            "origQty": "0.00100000", "executedQty": "0.00040000",
            "cummulativeQuoteQty": "36.00000000", "status": "PARTIALLY_FILLED",
            "timeInForce": "GTC", "type": "LIMIT", "side": "BUY", "stopPrice": "0.00000000",
            "time": 1_700_000_000_000_i64, "updateTime": 1_700_000_001_000_i64,
            "isWorking": true, "origQuoteOrderQty": "0.00000000"
        });
        for (key, value) in extra.as_object().unwrap() {
            base[key] = value.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn a_listed_order_becomes_a_live_order() {
        let order = order_from(&rest_order(json!({}))).unwrap();
        assert_eq!(order.id.as_str(), "BTCUSDT:7");
        assert_eq!(order.client_id.unwrap().as_str(), "cid-7");
        assert_eq!(order.product.as_str(), "BTCUSDT");
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.order_type, OrderType::Limit);
        assert_eq!(order.size, Some(OrderSize::Base(d("0.001"))));
        assert_eq!(order.limit_price, Some(d("90000")));
        assert_eq!(order.stop_price, None);
        assert_eq!(order.filled_size, d("0.0004"));
        assert_eq!(order.average_price, Some(d("90000")));
        assert_eq!(order.created_ms, Some(1_700_000_000_000));
        assert_eq!(order.tif, Some(TimeInForce::GoodTilCancelled));
        assert!(!order.post_only && !order.stop_triggered);
    }

    #[test]
    fn statuses_map_and_an_unknown_one_stays_unknown() {
        for (text, expected) in [
            ("NEW", OrderStatus::Open),
            ("PARTIALLY_FILLED", OrderStatus::Open),
            ("FILLED", OrderStatus::Filled),
            ("CANCELED", OrderStatus::Cancelled),
            ("PENDING_CANCEL", OrderStatus::CancelQueued),
            ("REJECTED", OrderStatus::Failed),
            ("EXPIRED", OrderStatus::Expired),
            ("EXPIRED_IN_MATCH", OrderStatus::Expired),
            ("SOMETHING_NEW", OrderStatus::Unknown),
        ] {
            assert_eq!(status(text), expected, "{text}");
        }
    }

    #[test]
    fn a_quote_sized_market_order_keeps_its_amount_to_spend() {
        let order = order_from(&rest_order(json!({
            "type": "MARKET", "price": "0.00000000", "origQty": "0.00000000",
            "origQuoteOrderQty": "25.00000000", "status": "FILLED", "timeInForce": "GTC"
        })))
        .unwrap();
        assert_eq!(order.size, Some(OrderSize::Quote(d("25"))));
        assert_eq!(order.limit_price, None);
        assert_eq!(order.tif, None);
        assert_eq!(order.order_type, OrderType::Market);
    }

    #[test]
    fn a_stop_limit_triggers_when_it_starts_working() {
        let waiting = order_from(&rest_order(json!({
            "type": "STOP_LOSS_LIMIT", "side": "SELL", "stopPrice": "89000.00",
            "executedQty": "0.00000000", "cummulativeQuoteQty": "0.00000000",
            "status": "NEW", "isWorking": false
        })))
        .unwrap();
        assert_eq!(waiting.order_type, OrderType::StopLimit);
        assert_eq!(waiting.stop_direction, Some(StopDirection::Down));
        assert!(!waiting.stop_triggered);
        assert_eq!(waiting.marker_price(), Some(d("89000")));
        let working = order_from(&rest_order(json!({
            "type": "STOP_LOSS_LIMIT", "side": "SELL", "stopPrice": "89000.00",
            "executedQty": "0.00000000", "status": "NEW", "isWorking": true
        })))
        .unwrap();
        assert!(working.stop_triggered);
    }

    #[test]
    fn a_limit_maker_is_a_post_only_limit_and_other_types_are_kept_as_other() {
        let maker = order_from(&rest_order(json!({"type": "LIMIT_MAKER"}))).unwrap();
        assert!(maker.post_only);
        assert_eq!(maker.order_type, OrderType::Limit);
        let other = order_from(&rest_order(json!({"type": "STOP_LOSS"}))).unwrap();
        assert_eq!(other.order_type, OrderType::Other);
    }

    #[test]
    fn an_order_without_a_readable_side_or_market_is_dropped() {
        assert!(order_from(&rest_order(json!({"side": "SIDEWAYS"}))).is_none());
        assert!(order_from(&rest_order(json!({"symbol": ""}))).is_none());
    }

    #[test]
    fn a_stream_report_maps_like_a_listed_order() {
        let report = json!({
            "e": "executionReport", "E": 1, "s": "BTCUSDT", "c": "cancel-request",
            "C": "cid-7", "S": "BUY", "o": "LIMIT", "f": "GTC", "q": "0.00100000",
            "p": "90000.00", "P": "0.00000000", "x": "CANCELED", "X": "CANCELED",
            "r": "NONE", "i": 7, "z": "0.00040000", "Z": "36.00000000", "T": 1_700_000_002_000_i64,
            "O": 1_700_000_000_000_i64, "w": false, "Q": "0.00000000"
        });
        let order = live_order(&raw_from_report(&report).unwrap()).unwrap();
        assert_eq!(order.id.as_str(), "BTCUSDT:7");
        assert_eq!(
            order.client_id,
            Some(ClientOrderId::new("cid-7")),
            "the order's own id, not the cancel's"
        );
        assert_eq!(order.status, OrderStatus::Cancelled);
        assert_eq!(order.filled_size, d("0.0004"));
        assert_eq!(order.updated_ms, Some(1_700_000_002_000));
        assert!(order.reason.is_none());
        let rejected = json!({"s":"BTCUSDT","c":"x","S":"BUY","o":"LIMIT","X":"REJECTED",
            "r":"INSUFFICIENT_BALANCES","i":9,"q":"1","p":"1"});
        let order = live_order(&raw_from_report(&rejected).unwrap()).unwrap();
        assert_eq!(order.status, OrderStatus::Failed);
        assert_eq!(order.reason.as_deref(), Some("Insufficient balances"));
        assert!(raw_from_report(&json!({"s": "BTCUSDT"})).is_none());
    }

    fn trade(asset: &str) -> TradeDto {
        serde_json::from_value(json!({
            "symbol": "BTCUSDT", "id": 3, "orderId": 7, "price": "90000.00", "qty": "0.001",
            "commission": "0.00000100", "commissionAsset": asset, "time": 5,
            "isBuyer": true, "isMaker": false
        }))
        .unwrap()
    }

    #[test]
    fn a_fee_is_in_the_quote_asset_or_not_converted_at_all() {
        let base = Some("BTC");
        let quote = Some("USDT");
        let fill = fill_from(&trade("USDT"), base, quote).unwrap();
        assert_eq!(fill.fee, d("0.000001"));
        let fill = fill_from(&trade("BTC"), base, quote).unwrap();
        assert_eq!(fill.fee, d("0.09"), "0.000001 BTC at 90000");
        let fill = fill_from(&trade("BNB"), base, quote).unwrap();
        assert_eq!(fill.fee, Decimal::ZERO, "no price for BNB is known");
        assert_eq!(fill.id, "BTCUSDT:3");
        assert_eq!(fill.order_id.as_str(), "BTCUSDT:7");
        assert_eq!(fill.liquidity, Some(Liquidity::Taker));
        assert_eq!(fill.side, Side::Buy);
    }

    fn symbol(extra: Value) -> SymbolDto {
        let mut base = json!({
            "symbol": "BTCUSDT", "status": "TRADING", "baseAsset": "BTC", "quoteAsset": "USDT",
            "quoteAssetPrecision": 8, "isSpotTradingAllowed": true,
            "quoteOrderQtyMarketAllowed": true,
            "orderTypes": ["LIMIT","LIMIT_MAKER","MARKET","STOP_LOSS_LIMIT","TAKE_PROFIT_LIMIT"],
            "filters": [
                {"filterType":"PRICE_FILTER","minPrice":"0.01","maxPrice":"1000000.00","tickSize":"0.01"},
                {"filterType":"LOT_SIZE","minQty":"0.00001","maxQty":"9000.00","stepSize":"0.00001"},
                {"filterType":"NOTIONAL","minNotional":"5.00","applyMinToMarket":true,"maxNotional":"9000000.00"}
            ]
        });
        for (key, value) in extra.as_object().unwrap() {
            base[key] = value.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn a_market_is_read_from_its_filters() {
        let (spec, listing) = spec_from(&symbol(json!({})), 9).unwrap();
        assert_eq!(spec.id.as_str(), "BTCUSDT");
        assert_eq!(spec.display_name, "BTC/USDT");
        assert_eq!(spec.price_increment, d("0.01"));
        assert_eq!(spec.base_increment, d("0.00001"));
        assert_eq!(spec.base_min, d("0.00001"));
        assert_eq!(spec.base_max, Some(d("9000")));
        assert_eq!(spec.quote_min, d("5"));
        assert_eq!(spec.quote_max, Some(d("9000000")));
        assert_eq!(spec.quote_increment, d("0.00000001"));
        assert_eq!(spec.fetched_ms, 9);
        assert_eq!(spec.restrictions, Restrictions::default());
        assert_eq!(listing.base, "BTC");
        assert!(listing.types.stop_limit && listing.types.quote_sized_market);
    }

    #[test]
    fn a_market_with_a_rule_missing_is_not_offered() {
        for name in ["PRICE_FILTER", "LOT_SIZE", "NOTIONAL"] {
            let mut dto = symbol(json!({}));
            dto.filters
                .retain(|f| f["filterType"].as_str() != Some(name));
            assert!(spec_from(&dto, 0).is_none(), "{name} missing");
        }
        // An older market states its minimum as MIN_NOTIONAL.
        let mut legacy = symbol(json!({}));
        for f in &mut legacy.filters {
            if f["filterType"] == "NOTIONAL" {
                f["filterType"] = "MIN_NOTIONAL".into();
            }
        }
        assert!(spec_from(&legacy, 0).is_some());
        // A disabled price filter (a tick of zero) is no rule to trade by.
        let mut zero = symbol(json!({}));
        zero.filters[0]["tickSize"] = "0.00000000".into();
        assert!(spec_from(&zero, 0).is_none());
    }

    #[test]
    fn restrictions_follow_status_permission_and_order_types() {
        let (halted, _) = spec_from(&symbol(json!({"status": "BREAK"})), 0).unwrap();
        assert!(halted.restrictions.offline);
        let (closed, _) = spec_from(&symbol(json!({"isSpotTradingAllowed": false})), 0).unwrap();
        assert!(closed.restrictions.trading_disabled);
        let (limit_only, listing) =
            spec_from(&symbol(json!({"orderTypes": ["LIMIT", "LIMIT_MAKER"]})), 0).unwrap();
        assert!(limit_only.restrictions.limit_only);
        assert!(!listing.types.market && !listing.types.stop_limit);
    }

    #[test]
    fn credential_codes_are_authentication_errors_whatever_the_status() {
        for code in CREDENTIAL_CODES {
            let error = translate(BrokerError::new(ErrorKind::Rejected, "x").with_code(code));
            assert_eq!(error.kind, ErrorKind::Auth, "{code}");
        }
        let other = translate(BrokerError::new(ErrorKind::Rejected, "x").with_code("-1013"));
        assert_eq!(other.kind, ErrorKind::Rejected);
        assert_eq!(other.to_string(), "x");
    }

    #[test]
    fn a_quote_sized_market_keeps_its_spend_and_a_negative_value_is_no_value() {
        // Once filled, Binance can put what was bought in `origQty` as well.
        let raw = RawOrder {
            symbol: "BTCUSDT".into(),
            order_id: 1,
            side: "BUY".into(),
            kind: "MARKET".into(),
            status: "FILLED".into(),
            orig_qty: "0.00027".into(),
            quote_qty: "25.00000000".into(),
            executed_qty: "0.00027".into(),
            executed_quote: "-1".into(),
            ..RawOrder::default()
        };
        let order = live_order(&raw).unwrap();
        assert_eq!(order.size, Some(OrderSize::Quote(d("25"))));
        assert_eq!(order.filled_value, Decimal::ZERO);
    }
}
