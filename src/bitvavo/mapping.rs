//! Between this crate's trading vocabulary and Bitvavo's: symbols in, order parameters out,
//! orders, fills and market rules back in.
//!
//! **Names.** Bitvavo names a market by its two assets, upper case, with a dash (`BTC-EUR`). That
//! is this crate's [`ProductId`]. An order's `orderId` is unique only within its market, so an
//! order's id here is `BTC-EUR:` and Bitvavo's UUID (see [`compound_id`]): the market it is in is
//! then never a guess, which every request about one order needs.
//!
//! Money is a [`Decimal`] throughout and an order goes out with exactly the digits the user
//! confirmed.

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::wire::{MarketDto, OrderDto, TradeDto, opt_decimal, value_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions, Side, StopDirection, TimeInForce,
};

/// The identifier Bitvavo asks every order request to carry for "the trader or the bot within
/// your account" that made it. This crate is one bot; the number is fixed so Bitvavo's records
/// name the same operator every time. (`docs/bitvavo.md` explains the choice.)
pub const OPERATOR_ID: u64 = 1;

/// A market as Bitvavo names it, from the ways a chart may spell it: `btc-eur`, `BTC/EUR`,
/// `BTC_EUR`. A name with no separator (`BTCEUR`) is not read: where it splits into two assets is
/// a guess, and a wrong guess trades another market.
pub fn symbol_of(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_uppercase();
    let (base, quote) = text.split_once(['-', '/', '_'])?;
    let asset = |asset: &str| {
        (1..=12).contains(&asset.len())
            && asset
                .chars()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    };
    (asset(base) && asset(quote)).then(|| format!("{base}-{quote}"))
}

/// Whether `id` is a UUID with dashes, the only shape of a Bitvavo order id and of the client ids
/// this crate makes. Checked before an id goes into a request.
pub fn is_uuid(id: &str) -> bool {
    id.len() == 36
        && id.char_indices().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        })
}

/// The id this crate gives an order: its market and Bitvavo's id. The UUID is lower-cased so the
/// same order always has the same id.
pub fn compound_id(market: &str, uuid: &str) -> String {
    format!("{market}:{}", uuid.to_ascii_lowercase())
}

/// The market and Bitvavo's id of an order id this crate made. `None` for anything else.
pub fn parse_id(id: &OrderId) -> Option<(String, String)> {
    let (market, uuid) = id.as_str().split_once(':')?;
    (symbol_of(market).as_deref() == Some(market) && is_uuid(uuid))
        .then(|| (market.to_owned(), uuid.to_owned()))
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
        "sell" => Some(Side::Sell),
        _ => None,
    }
}

fn tif_text(tif: TimeInForce) -> Result<&'static str> {
    match tif {
        TimeInForce::GoodTilCancelled => Ok("GTC"),
        TimeInForce::ImmediateOrCancel => Ok("IOC"),
        TimeInForce::FillOrKill => Ok("FOK"),
        TimeInForce::Day => Err(BrokerError::unsupported(
            "Bitvavo has no orders that last only for the day.",
        )),
        TimeInForce::GoodTilDate(_) => Err(BrokerError::unsupported(
            "Bitvavo has no good-till-date orders.",
        )),
    }
}

fn tif_from(text: &str) -> Option<TimeInForce> {
    match text {
        "GTC" => Some(TimeInForce::GoodTilCancelled),
        "IOC" => Some(TimeInForce::ImmediateOrCancel),
        "FOK" => Some(TimeInForce::FillOrKill),
        _ => None,
    }
}

/// Which way a stop of each kind triggers. A stop-loss triggers when the price gets worse for the
/// order (a buy when it rises to the stop, a sell when it falls to it); a take-profit when it gets
/// better. Both are offered, so a stop on either side of the market can be placed.
pub fn native_direction(side: Side) -> StopDirection {
    match side {
        Side::Buy => StopDirection::Up,
        Side::Sell => StopDirection::Down,
    }
}

/// The body of a place request, in Bitvavo's words. `client_id` is the id we chose for the order.
///
/// Self-trade prevention is set to cancel the new order: Bitvavo's default shrinks the resting
/// order instead, which would change an order the user did not touch.
pub fn order_body(draft: &OrderDraft, client_id: &str) -> Result<Value> {
    let mut body = Map::new();
    body.insert("market".into(), json!(draft.product.as_str()));
    body.insert("side".into(), json!(side_text(draft.side)));
    body.insert("operatorId".into(), json!(OPERATOR_ID));
    body.insert("clientOrderId".into(), json!(client_id));
    body.insert("selfTradePrevention".into(), json!("cancelNewest"));
    match &draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market { size } => {
            body.insert("orderType".into(), json!("market"));
            match size {
                OrderSize::Base(quantity) => {
                    body.insert("amount".into(), json!(quantity.to_string()));
                }
                OrderSize::Quote(amount) => {
                    body.insert("amountQuote".into(), json!(amount.to_string()));
                }
            }
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            let text = tif_text(*tif)?;
            if *post_only && *tif != TimeInForce::GoodTilCancelled {
                return Err(BrokerError::unsupported(
                    "A post-only order rests in the order book, so it must last until cancelled.",
                ));
            }
            body.insert("orderType".into(), json!("limit"));
            body.insert("amount".into(), json!(base_size.to_string()));
            body.insert("price".into(), json!(price.to_string()));
            body.insert("timeInForce".into(), json!(text));
            if *post_only {
                body.insert("postOnly".into(), json!(true));
            }
        }
        OrderKind::StopLimit {
            base_size,
            stop_price,
            limit_price,
            direction,
            tif,
        } => {
            if *tif != TimeInForce::GoodTilCancelled {
                return Err(BrokerError::unsupported(
                    "A stop-limit order at Bitvavo lasts until it is cancelled.",
                ));
            }
            let kind = if *direction == native_direction(draft.side) {
                "stopLossLimit"
            } else {
                "takeProfitLimit"
            };
            body.insert("orderType".into(), json!(kind));
            body.insert("amount".into(), json!(base_size.to_string()));
            body.insert("price".into(), json!(limit_price.to_string()));
            body.insert("triggerAmount".into(), json!(stop_price.to_string()));
            body.insert("triggerType".into(), json!("price"));
            body.insert("triggerReference".into(), json!("lastTrade"));
            body.insert("timeInForce".into(), json!("GTC"));
        }
    }
    Ok(Value::Object(body))
}

/// The body of an update request: the order, and every figure of it that is to be what was
/// reviewed (the new total size, the new price, the new stop).
pub fn update_body(
    market: &str,
    uuid: &str,
    size: Option<Decimal>,
    price: Option<Decimal>,
    stop: Option<Decimal>,
) -> Value {
    let mut body = Map::new();
    body.insert("market".into(), json!(market));
    body.insert("orderId".into(), json!(uuid));
    body.insert("operatorId".into(), json!(OPERATOR_ID));
    if let Some(size) = size {
        body.insert("amount".into(), json!(size.to_string()));
    }
    if let Some(price) = price {
        body.insert("price".into(), json!(price.to_string()));
    }
    if let Some(stop) = stop {
        body.insert("triggerAmount".into(), json!(stop.to_string()));
    }
    Value::Object(body)
}

/// What an order's `status` says, and the reason to show when it ended without a fill. A status
/// this crate does not know is `Unknown`, which is treated as still working, and says so in its
/// reason.
///
/// The documented statuses are `new`, `awaitingTrigger`, `partiallyFilled`, `filled`, `canceled`
/// and `expired`. Older ones and other clients' sources (ccxt, the Go client) also name how an
/// order was cancelled: `canceledAuction`, `canceledSelfTradePrevention`, `canceledIOC`,
/// `canceledFOK`, `canceledMarketProtection`, `canceledPostOnly`. Each of them is a final state,
/// and so is any status Bitvavo adds in the same family, so every status that starts with
/// `canceled` is a cancellation: reading one as still working would leave a dead order in the book
/// for ever.
pub fn status(text: &str, restatement: Option<&str>) -> (OrderStatus, Option<String>) {
    match text {
        // A stop that has not triggered is working: it is in the market's books of triggers.
        "new" | "partiallyFilled" | "awaitingTrigger" => (OrderStatus::Open, None),
        "filled" => (OrderStatus::Filled, None),
        "cancelled" => (OrderStatus::Cancelled, restatement.and_then(reason_of)),
        _ if text.starts_with("canceled") => (
            OrderStatus::Cancelled,
            restatement
                .and_then(reason_of)
                .or_else(|| cancel_reason(text)),
        ),
        "expired" => (
            OrderStatus::Expired,
            restatement.and_then(reason_of).or_else(|| {
                Some(
                    "Bitvavo expired the order: there was not enough in the order book or in the account to fill it."
                        .to_owned(),
                )
            }),
        ),
        "rejected" => (
            OrderStatus::Failed,
            Some("Bitvavo rejected the order.".to_owned()),
        ),
        other => (OrderStatus::Unknown, Some(unknown_status_reason(other))),
    }
}

/// The reason a `canceled...` status names, where it names one.
fn cancel_reason(status: &str) -> Option<String> {
    Some(
        match status {
            "canceledIOC" => "Bitvavo cancelled what was left of the immediate-or-cancel order.",
            "canceledFOK" => {
                "Bitvavo cancelled the fill-or-kill order because it could not be filled in full."
            }
            "canceledAuction" => {
                "Bitvavo cancelled the order when the market went into an auction."
            }
            "canceledSelfTradePrevention" => {
                "Bitvavo cancelled the order to stop it trading with another order of this account."
            }
            "canceledMarketProtection" => "Bitvavo's market protection cancelled the order.",
            "canceledPostOnly" => {
                "A post-only order was cancelled because it would have filled at once."
            }
            _ => return None,
        }
        .to_owned(),
    )
}

/// What to show for a status this crate does not know: the order is treated as working until a
/// status it does know arrives, and the word Bitvavo used is kept (cleaned, because it is
/// Bitvavo's) so that a new status is noticed.
fn unknown_status_reason(status: &str) -> String {
    let word: String = status
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(40)
        .collect();
    if word.is_empty() {
        "Bitvavo gave this order no status, so it is shown as still working.".to_owned()
    } else {
        format!(
            "Bitvavo gave this order a status this application does not know ({word}), so it is shown as still working."
        )
    }
}

/// Bitvavo's `restatementReason` as a sentence.
fn reason_of(reason: &str) -> Option<String> {
    Some(
        match reason {
            "decrementOnSelfTradePrevention" | "cancelOnSelfTradePrevention" => {
                "Bitvavo cancelled the order to stop it trading with another order of this account."
            }
            "cancelOnPlacementPriceProtection" => {
                "Bitvavo's price protection cancelled the order when it was placed."
            }
            "cancelOnExecutionPriceProtection" => {
                "Bitvavo's price protection cancelled the order while it filled."
            }
            "cancelOnSpreadProtection" => "Bitvavo's spread protection cancelled the order.",
            "cancelOnReferencePriceProtection" => {
                "Bitvavo's reference price protection cancelled the order."
            }
            "cancelPostOnlyOnAuctionMatching" | "cancelPostOnly" => {
                "A post-only order was cancelled because it would have filled at once."
            }
            "cancelOnMaintenance" => "Bitvavo cancelled the order for maintenance.",
            "cancelOnDisconnect" => "Bitvavo cancelled the order when the connection dropped.",
            "cancelOnDelisting" => "Bitvavo cancelled the order because the market was delisted.",
            "cancelOnLockPlaced" | "cancelOnAdminRequest" => "Bitvavo cancelled the order.",
            _ => return None,
        }
        .to_owned(),
    )
}

/// The type of an order and, for a stop, which way it triggers.
fn order_type(kind: &str, side: Side) -> (OrderType, Option<StopDirection>) {
    match kind {
        "market" => (OrderType::Market, None),
        "limit" => (OrderType::Limit, None),
        "stopLossLimit" => (OrderType::StopLimit, Some(native_direction(side))),
        "takeProfitLimit" => (
            OrderType::StopLimit,
            Some(native_direction(side.opposite())),
        ),
        // Stops that become market orders (`stopLoss`, `takeProfit`) are shown and cancelled, not
        // edited.
        _ => (OrderType::Other, None),
    }
}

fn is_stop(kind: &str) -> bool {
    matches!(
        kind,
        "stopLoss" | "stopLossLimit" | "takeProfit" | "takeProfitLimit"
    )
}

/// An order of Bitvavo's as this crate sees it. `None` when it is unreadable. `market` is the
/// market the request named, for a reply that does not repeat it.
pub fn order_from(dto: &OrderDto, market: Option<&str>) -> Option<LiveOrder> {
    let market = symbol_of(if dto.market.is_empty() {
        market?
    } else {
        &dto.market
    })?;
    if !is_uuid(&dto.order_id) {
        return None;
    }
    let side = side_from(&dto.side)?;
    let (base, quote) = market.split_once('-').unwrap_or(("", ""));
    let (status, reason) = status(&dto.status, dto.restatement_reason.as_deref());
    let (order_type, stop_direction) = order_type(&dto.order_type, side);
    let size = match (opt_decimal(&dto.amount), opt_decimal(&dto.amount_quote)) {
        (Some(amount), _) => Some(OrderSize::Base(amount)),
        (None, Some(amount)) => Some(OrderSize::Quote(amount)),
        (None, None) => None,
    };
    let filled = opt_decimal(&dto.filled_amount).unwrap_or(Decimal::ZERO);
    let filled_value = opt_decimal(&dto.filled_amount_quote).unwrap_or(Decimal::ZERO);
    let average =
        (filled > Decimal::ZERO && filled_value > Decimal::ZERO).then(|| filled_value / filled);
    let fee = fee_in_quote(
        &dto.fee_paid,
        dto.fee_currency.as_deref(),
        base,
        quote,
        average,
    );
    let stop_order = is_stop(&dto.order_type);
    Some(LiveOrder {
        id: OrderId::new(compound_id(&market, &dto.order_id)),
        client_id: dto
            .client_order_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .map(ClientOrderId::new),
        product: ProductId::new(market),
        side,
        order_type,
        status,
        tif: dto.time_in_force.as_deref().and_then(tif_from),
        size,
        limit_price: opt_decimal(&dto.price),
        stop_price: if stop_order {
            opt_decimal(&dto.trigger_amount).or_else(|| opt_decimal(&dto.trigger_price))
        } else {
            None
        },
        stop_direction,
        post_only: dto.post_only.unwrap_or(false),
        filled_size: filled,
        filled_value,
        average_price: average,
        fees: fee,
        created_ms: value_ms(&dto.created),
        updated_ms: value_ms(&dto.updated),
        reason,
        // A stop that is working or finished has triggered; one waiting has not.
        acts_on: Default::default(),
        stop_triggered: stop_order
            && matches!(dto.status.as_str(), "new" | "partiallyFilled" | "filled"),
    })
}

/// Which side our part of a trade was on, as far as the trade itself says: Bitvavo's `side` is the
/// taker's, so ours is the other when we were the maker. (The order's own side is better, and is
/// used when it is known: see `orders.rs`.)
pub fn trade_side(dto: &TradeDto) -> Option<Side> {
    let taker_side = side_from(&dto.side)?;
    Some(match dto.taker {
        Some(false) => taker_side.opposite(),
        _ => taker_side,
    })
}

/// A trade as this crate sees it, on `side`. `None` when it is unreadable.
pub fn fill_from(dto: &TradeDto, side: Side) -> Option<LiveFill> {
    let market = symbol_of(&dto.market)?;
    if dto.id.is_empty() || !is_uuid(&dto.order_id) {
        return None;
    }
    let (base, quote) = market.split_once('-').unwrap_or(("", ""));
    let price = opt_decimal(&dto.price).filter(|price| *price > Decimal::ZERO)?;
    // The fee is known only once the trade has settled.
    let fee = fee_in_quote(
        &dto.fee,
        dto.fee_currency.as_deref(),
        base,
        quote,
        Some(price),
    );
    Some(LiveFill {
        id: dto.id.clone(),
        order_id: OrderId::new(compound_id(&market, &dto.order_id)),
        product: ProductId::new(market),
        side,
        price,
        size: opt_decimal(&dto.amount).filter(|size| *size > Decimal::ZERO)?,
        fee,
        liquidity: dto.taker.map(|taker| {
            if taker {
                Liquidity::Taker
            } else {
                Liquidity::Maker
            }
        }),
        time_ms: value_ms(&dto.timestamp)?,
        cause: Default::default(),
    })
}

/// A fee as an amount of the market's quote asset, which is what this crate's fees are in.
///
/// Bitvavo charges the fee in the quote asset (EUR) except where it takes it out of what was
/// bought: a market buy of BTC-EUR may carry its fee in BTC. A fee in the market's base asset is
/// converted with `price`, the price it was charged at (the fill's own, or an order's average); a
/// fee in any other asset, or in the base asset where no price is known, cannot be added to a
/// quote amount and is left out as `0`, which is how this crate says a fee is not known (the
/// reducer keeps the larger fee of two copies of a fill, so a later one that is known replaces
/// it). A fee with no currency is read as in the quote asset.
fn fee_in_quote(
    fee: &Option<String>,
    currency: Option<&str>,
    base: &str,
    quote: &str,
    price: Option<Decimal>,
) -> Decimal {
    let fee = opt_decimal(fee).unwrap_or(Decimal::ZERO);
    match currency.filter(|currency| !currency.is_empty()) {
        None => fee,
        Some(currency) if currency.eq_ignore_ascii_case(quote) => fee,
        Some(currency) if !base.is_empty() && currency.eq_ignore_ascii_case(base) => price
            .filter(|price| *price > Decimal::ZERO)
            .and_then(|price| fee.checked_mul(price))
            .unwrap_or(Decimal::ZERO),
        Some(_) => Decimal::ZERO,
    }
}

/// 10 to the minus `decimals`: the smallest step of an amount with that many decimals.
fn step(decimals: u32) -> Decimal {
    Decimal::new(1, decimals.min(28))
}

/// A market's rules. `None` when the market lacks what an order needs (its tick or its decimals).
pub fn spec_from(dto: &MarketDto, now_ms: i64) -> Option<ProductSpec> {
    let id = symbol_of(&dto.market)?;
    let tick = opt_decimal(&dto.tick_size).filter(|tick| *tick > Decimal::ZERO)?;
    let base_increment = step(dto.quantity_decimals?);
    let quote_increment = step(dto.notional_decimals?);
    let types = dto.order_types.as_deref().unwrap_or_default();
    // A market that lists its order types and not `market` takes limit orders only.
    let limit_only = !types.is_empty() && !types.iter().any(|t| t == "market");
    Some(ProductSpec {
        id: ProductId::new(id.clone()),
        base: dto.base.to_ascii_uppercase(),
        quote: dto.quote.to_ascii_uppercase(),
        display_name: format!(
            "{}/{}",
            dto.base.to_ascii_uppercase(),
            dto.quote.to_ascii_uppercase()
        ),
        price_increment: tick,
        price_figures: None,
        base_increment,
        quote_increment,
        base_min: opt_decimal(&dto.min_order_in_base)
            .unwrap_or(base_increment)
            .max(base_increment),
        base_max: opt_decimal(&dto.max_order_in_base),
        quote_min: opt_decimal(&dto.min_order_in_quote)
            .unwrap_or(quote_increment)
            .max(quote_increment),
        quote_max: opt_decimal(&dto.max_order_in_quote),
        restrictions: Restrictions {
            // Halted: nothing is taken, not even a cancel.
            trading_disabled: dto.status == "halted",
            cancel_only: dto.status == "cancelOnly",
            limit_only,
            auction_mode: matches!(dto.status.as_str(), "auction" | "auctionMatching"),
            // A status this crate does not know is not trusted to take an order.
            offline: !matches!(
                dto.status.as_str(),
                "trading" | "halted" | "cancelOnly" | "auction" | "auctionMatching"
            ),
            ..Restrictions::default()
        },
        fetched_ms: now_ms,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    const UUID: &str = "1be6d0df-d5dc-4b53-a250-3376f3b393e6";

    fn draft(kind: OrderKind, side: Side) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTC-EUR"),
            side,
            kind,
            approved: Default::default(),
            reduce_only: false,
        }
    }

    fn limit(size: &str, price: &str, tif: TimeInForce, post_only: bool) -> OrderKind {
        OrderKind::Limit {
            base_size: d(size),
            price: d(price),
            tif,
            post_only,
        }
    }

    #[test]
    fn markets_are_read_whatever_their_separator_and_nothing_else_is() {
        for (text, expected) in [
            ("BTC-EUR", "BTC-EUR"),
            ("btc-eur", "BTC-EUR"),
            ("BTC/EUR", "BTC-EUR"),
            (" btc_usdc ", "BTC-USDC"),
            ("1INCH-EUR", "1INCH-EUR"),
        ] {
            assert_eq!(symbol_of(text).as_deref(), Some(expected), "{text}");
        }
        for bad in [
            "",
            "BTCEUR",
            "BTC-",
            "-EUR",
            "BTC-EUR-X",
            "BTC EUR",
            "BTC-EUR:1",
            "../x",
            "THISASSETISTOOLONG-EUR",
            "BTC-EUR;",
            "BTC--EUR",
        ] {
            assert_eq!(symbol_of(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn an_order_id_names_its_market_and_only_such_ids_are_read() {
        let id = OrderId::new(compound_id("BTC-EUR", &UUID.to_ascii_uppercase()));
        assert_eq!(
            id.as_str(),
            format!("BTC-EUR:{UUID}"),
            "one spelling per order"
        );
        assert_eq!(parse_id(&id), Some(("BTC-EUR".to_owned(), UUID.to_owned())));
        for bad in [
            "".to_owned(),
            UUID.to_owned(),
            format!("BTC:{UUID}"),
            format!("btc-eur:{UUID}"),
            "BTC-EUR:not-a-uuid".to_owned(),
            format!("BTC-EUR:{UUID}/x"),
            format!("BTC-EUR:{UUID}:1"),
        ] {
            assert_eq!(parse_id(&OrderId::new(bad.clone())), None, "{bad}");
        }
        assert!(is_uuid(UUID) && !is_uuid("x") && !is_uuid(&UUID.replace('-', "_")));
    }

    #[test]
    fn a_limit_order_goes_out_with_exactly_the_confirmed_digits() {
        let body = order_body(
            &draft(
                limit("0.01500", "40000.50", TimeInForce::GoodTilCancelled, false),
                Side::Buy,
            ),
            UUID,
        )
        .unwrap();
        assert_eq!(
            body,
            json!({
                "market": "BTC-EUR", "side": "buy", "operatorId": 1, "clientOrderId": UUID,
                "selfTradePrevention": "cancelNewest", "orderType": "limit",
                "amount": "0.01500", "price": "40000.50", "timeInForce": "GTC"
            })
        );
        let post = order_body(
            &draft(
                limit("1", "5", TimeInForce::GoodTilCancelled, true),
                Side::Sell,
            ),
            UUID,
        )
        .unwrap();
        assert_eq!(post["postOnly"], json!(true));
        assert_eq!(post["side"], "sell");
        let ioc = order_body(
            &draft(
                limit("1", "5", TimeInForce::ImmediateOrCancel, false),
                Side::Buy,
            ),
            UUID,
        )
        .unwrap();
        assert_eq!(ioc["timeInForce"], "IOC");
        assert!(ioc.get("postOnly").is_none());
    }

    #[test]
    fn market_orders_are_sized_in_the_base_or_the_quote_asset() {
        let base = order_body(
            &draft(
                OrderKind::Market {
                    size: OrderSize::Base(d("0.5")),
                },
                Side::Sell,
            ),
            UUID,
        )
        .unwrap();
        assert_eq!(base["orderType"], "market");
        assert_eq!(base["amount"], "0.5");
        assert!(base.get("amountQuote").is_none() && base.get("timeInForce").is_none());
        let quote = order_body(
            &draft(
                OrderKind::Market {
                    size: OrderSize::Quote(d("25.00")),
                },
                Side::Buy,
            ),
            UUID,
        )
        .unwrap();
        assert_eq!(quote["amountQuote"], "25.00");
        assert!(quote.get("amount").is_none());
    }

    #[test]
    fn a_stop_on_either_side_of_the_market_is_a_stop_loss_or_a_take_profit() {
        let stop = |side, direction| {
            order_body(
                &draft(
                    OrderKind::StopLimit {
                        base_size: d("1"),
                        stop_price: d("100"),
                        limit_price: d("99"),
                        direction,
                        tif: TimeInForce::GoodTilCancelled,
                    },
                    side,
                ),
                UUID,
            )
            .unwrap()
        };
        // A sell that triggers as the price falls, a buy as it rises: the stop-loss.
        assert_eq!(
            stop(Side::Sell, StopDirection::Down)["orderType"],
            "stopLossLimit"
        );
        assert_eq!(
            stop(Side::Buy, StopDirection::Up)["orderType"],
            "stopLossLimit"
        );
        // The other way round is the take-profit.
        assert_eq!(
            stop(Side::Sell, StopDirection::Up)["orderType"],
            "takeProfitLimit"
        );
        assert_eq!(
            stop(Side::Buy, StopDirection::Down)["orderType"],
            "takeProfitLimit"
        );
        let body = stop(Side::Sell, StopDirection::Down);
        assert_eq!(body["triggerAmount"], "100");
        assert_eq!(body["price"], "99");
        assert_eq!(body["triggerType"], "price");
        assert_eq!(body["triggerReference"], "lastTrade");
    }

    #[test]
    fn what_bitvavo_cannot_do_is_refused_before_anything_is_sent() {
        for (tif, post_only) in [
            (TimeInForce::Day, false),
            (TimeInForce::GoodTilDate(1), false),
            (TimeInForce::ImmediateOrCancel, true),
            (TimeInForce::FillOrKill, true),
        ] {
            let error =
                order_body(&draft(limit("1", "5", tif, post_only), Side::Buy), UUID).unwrap_err();
            assert_eq!(error.kind, crate::error::ErrorKind::Unsupported, "{tif:?}");
        }
        let stop = OrderKind::StopLimit {
            base_size: d("1"),
            stop_price: d("5"),
            limit_price: d("5"),
            direction: StopDirection::Down,
            tif: TimeInForce::ImmediateOrCancel,
        };
        assert!(order_body(&draft(stop, Side::Sell), UUID).is_err());
    }

    #[test]
    fn an_update_names_the_order_and_only_what_changes() {
        let body = update_body("BTC-EUR", UUID, Some(d("2")), None, Some(d("90")));
        assert_eq!(
            body,
            json!({"market": "BTC-EUR", "orderId": UUID, "operatorId": 1,
                   "amount": "2", "triggerAmount": "90"})
        );
        assert!(
            update_body("BTC-EUR", UUID, None, Some(d("5")), None)
                .get("amount")
                .is_none()
        );
    }

    #[test]
    fn statuses_and_the_reason_an_order_ended() {
        assert_eq!(status("new", None).0, OrderStatus::Open);
        assert_eq!(status("partiallyFilled", None).0, OrderStatus::Open);
        assert_eq!(status("awaitingTrigger", None).0, OrderStatus::Open);
        assert_eq!(status("filled", None), (OrderStatus::Filled, None));
        let (cancelled, reason) = status("canceled", Some("cancelOnSelfTradePrevention"));
        assert_eq!(cancelled, OrderStatus::Cancelled);
        assert!(reason.unwrap().contains("another order of this account"));
        assert_eq!(status("canceled", None), (OrderStatus::Cancelled, None));
        let (expired, reason) = status("expired", None);
        assert_eq!(expired, OrderStatus::Expired);
        assert!(reason.is_some());
        let (new, reason) = status("somethingNew", None);
        assert_eq!(new, OrderStatus::Unknown);
        assert!(
            reason.unwrap().contains("somethingNew"),
            "a status that is not known is shown, not hidden"
        );
        // Whatever the word, it is cleaned before it is shown.
        let (_, odd) = status("bad status\n<x>", None);
        assert!(odd.unwrap().contains("(badstatusx)"));
    }

    /// Bitvavo's other cancellation statuses (named by the Go client and ccxt; the documentation
    /// lists only `canceled`) are final: read as working they would stay in the book for ever.
    #[test]
    fn every_status_that_starts_with_canceled_is_a_cancellation() {
        for text in [
            "canceledIOC",
            "canceledFOK",
            "canceledAuction",
            "canceledSelfTradePrevention",
            "canceledMarketProtection",
            "canceledPostOnly",
            // One Bitvavo has not added yet.
            "canceledSomethingNew",
        ] {
            let (state, _) = status(text, None);
            assert_eq!(state, OrderStatus::Cancelled, "{text}");
            assert!(!state.is_working(), "{text}");
        }
        assert!(
            status("canceledIOC", None)
                .1
                .unwrap()
                .contains("immediate-or-cancel")
        );
        // The restatement reason, when there is one, is the better explanation.
        let (_, reason) = status("canceledIOC", Some("cancelOnSelfTradePrevention"));
        assert!(reason.unwrap().contains("another order of this account"));
        // A status only looks like a cancellation when it starts with the word.
        assert_eq!(status("notCanceled", None).0, OrderStatus::Unknown);
    }

    fn order_dto(extra: Value) -> OrderDto {
        let mut base = json!({
            "orderId": UUID, "clientOrderId": "2be7d0df-d8dc-7b93-a550-8876f3b393e9",
            "market": "BTC-EUR", "created": 1_706_100_650_751_i64, "updated": 1_706_100_651_000_i64,
            "status": "partiallyFilled", "side": "buy", "orderType": "limit", "amount": "2",
            "amountRemaining": "1.5", "price": "5000", "filledAmount": "0.5",
            "filledAmountQuote": "2500", "feePaid": "6.25", "feeCurrency": "EUR",
            "timeInForce": "GTC", "postOnly": false
        });
        for (key, value) in extra.as_object().unwrap() {
            base[key] = value.clone();
        }
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn a_limit_order_is_read_with_its_fill_average_and_fee() {
        let order = order_from(&order_dto(json!({})), None).unwrap();
        assert_eq!(order.id.as_str(), format!("BTC-EUR:{UUID}"));
        assert_eq!(order.product.as_str(), "BTC-EUR");
        assert_eq!(order.status, OrderStatus::Open);
        assert_eq!(order.order_type, OrderType::Limit);
        assert_eq!(order.size, Some(OrderSize::Base(d("2"))));
        assert_eq!(order.limit_price, Some(d("5000")));
        assert_eq!(order.filled_size, d("0.5"));
        assert_eq!(order.filled_value, d("2500"));
        assert_eq!(order.average_price, Some(d("5000")));
        assert_eq!(order.fees, d("6.25"));
        assert_eq!(order.tif, Some(TimeInForce::GoodTilCancelled));
        assert_eq!(order.created_ms, Some(1_706_100_650_751));
        assert_eq!(order.updated_ms, Some(1_706_100_651_000));
        assert_eq!(
            order.client_id.as_ref().unwrap().as_str(),
            "2be7d0df-d8dc-7b93-a550-8876f3b393e9"
        );
        assert_eq!(order.remaining_base(), Some(d("1.5")));
        assert!(!order.stop_triggered);
    }

    #[test]
    fn a_reply_that_leaves_out_the_market_is_read_in_the_market_it_was_asked_of() {
        let mut dto = order_dto(json!({}));
        dto.market = String::new();
        assert!(order_from(&dto, None).is_none());
        assert_eq!(
            order_from(&dto, Some("btc-eur")).unwrap().product.as_str(),
            "BTC-EUR"
        );
        let mut bad = order_dto(json!({}));
        bad.order_id = "x".into();
        assert!(order_from(&bad, None).is_none());
        assert!(order_from(&order_dto(json!({"side": "hold"})), None).is_none());
    }

    #[test]
    fn a_market_order_in_money_and_a_fee_in_another_asset() {
        let order = order_from(
            &order_dto(
                json!({"orderType": "market", "amount": null, "amountQuote": "100",
                "price": null, "status": "filled", "feeCurrency": "XYZ"}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(order.order_type, OrderType::Market);
        assert_eq!(order.size, Some(OrderSize::Quote(d("100"))));
        assert_eq!(order.limit_price, None);
        assert_eq!(
            order.fees,
            Decimal::ZERO,
            "a fee in an unrelated asset is not added to euros, and is not known"
        );
    }

    /// A market buy may take its fee out of what it bought (bitcoin-dca reads a `feePaid` in BTC
    /// from a BTC-EUR market buy in production). Counting that as 0 would understate every fee of
    /// such an order; it is the fee in the base asset times the price it was charged at.
    #[test]
    fn a_fee_in_the_base_asset_is_worth_its_price_in_the_quote_asset() {
        // 0.5 BTC bought for 2500 EUR (an average of 5000), fee 0.001 BTC: 5 EUR.
        let order = order_from(
            &order_dto(
                json!({"orderType": "market", "amount": null, "amountQuote": "2500",
                "price": null, "status": "filled", "feePaid": "0.001", "feeCurrency": "BTC"}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(order.fees, d("5.000"));
        // The currency is compared without regard to case.
        let lower = order_from(
            &order_dto(json!({"feePaid": "0.001", "feeCurrency": "btc"})),
            None,
        )
        .unwrap();
        assert_eq!(lower.fees, d("5.000"));
        // Nothing filled, so there is no price to convert with: not known, not made up.
        let nothing = order_from(
            &order_dto(
                json!({"feePaid": "0.001", "feeCurrency": "BTC", "filledAmount": "0",
                "filledAmountQuote": "0"}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(nothing.fees, Decimal::ZERO);
        // The quote asset, and no currency at all, are taken as they are.
        let euros = order_from(
            &order_dto(json!({"feePaid": "6.25", "feeCurrency": "EUR"})),
            None,
        )
        .unwrap();
        assert_eq!(euros.fees, d("6.25"));
        let bare = order_from(&order_dto(json!({"feeCurrency": null})), None).unwrap();
        assert_eq!(bare.fees, d("6.25"));
    }

    #[test]
    fn stops_know_their_direction_their_stop_and_whether_they_triggered() {
        let waiting = order_from(
            &order_dto(json!({"orderType": "stopLossLimit", "side": "sell", "status": "awaitingTrigger",
                "triggerAmount": "4000", "triggerPrice": "4001", "filledAmount": "0", "filledAmountQuote": "0"})),
            None,
        )
        .unwrap();
        assert_eq!(waiting.order_type, OrderType::StopLimit);
        assert_eq!(waiting.stop_price, Some(d("4000")));
        assert_eq!(waiting.stop_direction, Some(StopDirection::Down));
        assert!(!waiting.stop_triggered);
        assert_eq!(waiting.average_price, None);
        let take = order_from(
            &order_dto(
                json!({"orderType": "takeProfitLimit", "side": "sell", "status": "new",
                "triggerAmount": "6000"}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(take.stop_direction, Some(StopDirection::Up));
        assert!(take.stop_triggered);
        let market_stop = order_from(
            &order_dto(
                json!({"orderType": "stopLoss", "status": "awaitingTrigger", "triggerAmount": "1"}),
            ),
            None,
        )
        .unwrap();
        assert_eq!(market_stop.order_type, OrderType::Other);
        assert_eq!(market_stop.stop_price, Some(d("1")));
    }

    fn market_dto() -> MarketDto {
        serde_json::from_value(json!({
            "market": "BTC-EUR", "status": "trading", "base": "BTC", "quote": "EUR",
            "minOrderInBaseAsset": "0.00012497", "minOrderInQuoteAsset": "5.00",
            "maxOrderInBaseAsset": "24993.76982287", "maxOrderInQuoteAsset": "1000000000.00",
            "quantityDecimals": 8, "notionalDecimals": 2, "tickSize": "1.00",
            "orderTypes": ["market", "limit", "stopLoss", "stopLossLimit", "takeProfit", "takeProfitLimit"]
        }))
        .unwrap()
    }

    #[test]
    fn a_markets_rules_come_from_its_tick_and_its_decimals() {
        let spec = spec_from(&market_dto(), 7).unwrap();
        assert_eq!(spec.id.as_str(), "BTC-EUR");
        assert_eq!((spec.base.as_str(), spec.quote.as_str()), ("BTC", "EUR"));
        assert_eq!(spec.price_increment, d("1.00"));
        assert_eq!(spec.base_increment, d("0.00000001"));
        assert_eq!(spec.quote_increment, d("0.01"));
        assert_eq!(spec.base_min, d("0.00012497"));
        assert_eq!(spec.base_max, Some(d("24993.76982287")));
        assert_eq!(spec.quote_min, d("5.00"));
        assert_eq!(spec.fetched_ms, 7);
        assert_eq!(spec.restrictions.blocked_reason(), None);
        assert!(!spec.restrictions.limit_only);
    }

    #[test]
    fn a_market_that_is_not_trading_says_so_and_one_without_rules_is_not_listed() {
        for (status, blocked) in [
            ("halted", true),
            ("cancelOnly", true),
            ("auction", true),
            ("auctionMatching", true),
            ("somethingNew", true),
            ("trading", false),
        ] {
            let mut dto = market_dto();
            dto.status = status.to_owned();
            let spec = spec_from(&dto, 0).unwrap();
            assert_eq!(
                spec.restrictions.blocked_reason().is_some(),
                blocked,
                "{status}"
            );
        }
        let mut limit_only = market_dto();
        limit_only.order_types = Some(vec!["limit".to_owned()]);
        assert!(spec_from(&limit_only, 0).unwrap().restrictions.limit_only);
        let mut no_tick = market_dto();
        no_tick.tick_size = None;
        assert!(spec_from(&no_tick, 0).is_none());
        let mut no_decimals = market_dto();
        no_decimals.quantity_decimals = None;
        assert!(spec_from(&no_decimals, 0).is_none());
        let mut odd = market_dto();
        odd.market = "BTCEUR".to_owned();
        assert!(spec_from(&odd, 0).is_none());
    }

    fn trade_dto(side: &str, taker: Option<bool>) -> TradeDto {
        serde_json::from_value(json!({
            "id": "108c3633-0276-4480-a902-17a01829deae", "orderId": UUID, "market": "BTC-EUR",
            "timestamp": 1_542_967_486_256_i64, "side": side, "amount": "0.005", "price": "5000.1",
            "taker": taker, "fee": "0.03", "feeCurrency": "EUR", "settled": true
        }))
        .unwrap()
    }

    #[test]
    fn a_trade_is_a_fill_on_the_side_we_were_on() {
        let fill = fill_from(&trade_dto("buy", Some(true)), Side::Buy).unwrap();
        assert_eq!(fill.order_id.as_str(), format!("BTC-EUR:{UUID}"));
        assert_eq!(fill.price, d("5000.1"));
        assert_eq!(fill.size, d("0.005"));
        assert_eq!(fill.fee, d("0.03"));
        assert_eq!(fill.liquidity, Some(Liquidity::Taker));
        assert_eq!(fill.time_ms, 1_542_967_486_256);
        // Bitvavo's side is the taker's: as the maker, ours is the other.
        assert_eq!(trade_side(&trade_dto("buy", Some(true))), Some(Side::Buy));
        assert_eq!(trade_side(&trade_dto("buy", Some(false))), Some(Side::Sell));
        assert_eq!(trade_side(&trade_dto("sell", None)), Some(Side::Sell));
        assert_eq!(trade_side(&trade_dto("hold", None)), None);
        let maker = fill_from(&trade_dto("sell", Some(false)), Side::Buy).unwrap();
        assert_eq!(maker.liquidity, Some(Liquidity::Maker));
    }

    #[test]
    fn a_trade_fee_in_the_base_asset_is_converted_at_the_trades_price() {
        // 0.005 BTC at 5000.1 EUR; a fee of 0.00001 BTC is 0.050001 EUR.
        let mut base_fee = trade_dto("buy", Some(true));
        base_fee.fee = Some("0.00001".into());
        base_fee.fee_currency = Some("BTC".into());
        assert_eq!(
            fill_from(&base_fee, Side::Buy).unwrap().fee,
            d("0.050001"),
            "a market buy's fee in BTC is no zero"
        );
        // A fee in the quote asset is untouched, and one in a third asset is unknown (0), which
        // a later copy of the fill with a fee in euros replaces (the reducer keeps the larger).
        let mut third = trade_dto("buy", Some(true));
        third.fee_currency = Some("XYZ".into());
        assert_eq!(fill_from(&third, Side::Buy).unwrap().fee, Decimal::ZERO);
        assert_eq!(
            fill_from(&trade_dto("buy", Some(true)), Side::Buy)
                .unwrap()
                .fee,
            d("0.03")
        );
    }

    #[test]
    fn an_unreadable_trade_is_no_fill() {
        let mut no_price = trade_dto("buy", Some(true));
        no_price.price = Some("0".into());
        assert!(fill_from(&no_price, Side::Buy).is_none());
        let mut no_time = trade_dto("buy", Some(true));
        no_time.timestamp = None;
        assert!(fill_from(&no_time, Side::Buy).is_none());
        let mut no_order = trade_dto("buy", Some(true));
        no_order.order_id = "x".into();
        assert!(fill_from(&no_order, Side::Buy).is_none());
        let mut other_fee = trade_dto("buy", Some(true));
        other_fee.fee_currency = Some("XYZ".into());
        assert_eq!(fill_from(&other_fee, Side::Buy).unwrap().fee, Decimal::ZERO);
        let mut unsettled = trade_dto("buy", Some(true));
        unsettled.fee = None;
        unsettled.fee_currency = None;
        assert_eq!(fill_from(&unsettled, Side::Buy).unwrap().fee, Decimal::ZERO);
    }

    /// Markets as the live service listed them (read without a key on 2026-12-16): every row
    /// becomes a market with the tick it names, and the halted one is not tradable.
    #[test]
    fn markets_as_the_live_service_lists_them_are_read() {
        let rows: Vec<MarketDto> =
            serde_json::from_str(include_str!("testdata/public_markets.json")).unwrap();
        assert_eq!(rows.len(), 5);
        let specs: Vec<ProductSpec> = rows.iter().filter_map(|row| spec_from(row, 1)).collect();
        assert_eq!(specs.len(), 5, "no row is dropped");
        let by = |id: &str| specs.iter().find(|s| s.id.as_str() == id).unwrap();
        let btc = by("BTC-EUR");
        assert_eq!(btc.price_increment, d("1.00"));
        assert_eq!(btc.base_increment, d("0.00000001"));
        assert_eq!(btc.quote_increment, d("0.01"));
        assert_eq!(btc.base_min, d("0.00012497"));
        assert_eq!(btc.quote_min, d("5.00"));
        assert!(btc.restrictions.blocked_reason().is_none() && !btc.restrictions.limit_only);
        assert_eq!(by("ETH-EUR").price_increment, d("0.010"));
        assert_eq!(by("BTC-USDC").quote, "USDC");
        assert_eq!(by("BTC-USDC").quote_increment, d("0.000001"));
        // A price step far below a cent, and a market sized in whole coins.
        assert_eq!(by("MOG-EUR").price_increment, d("0.000000000001"));
        assert_eq!(by("MOG-EUR").base_increment, Decimal::ONE);
        assert!(by("AF-EUR").restrictions.blocked_reason().is_some());
    }

    #[test]
    fn the_live_best_prices_are_strings_the_quote_reads() {
        let book: Value = serde_json::from_str(include_str!("testdata/ticker_book.json")).unwrap();
        let price = |key: &str| {
            book.get(key)
                .and_then(Value::as_str)
                .and_then(super::super::wire::parse_decimal)
        };
        assert_eq!(price("bid"), Some(d("40239")));
        assert_eq!(price("ask"), Some(d("40240")));
    }
}
