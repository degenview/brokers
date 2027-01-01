//! Between this crate's trading vocabulary and OKX's: symbols in, order parameters out, orders,
//! fills and market rules back in.
//!
//! Everything about how OKX spells things lives here. Money is a [`Decimal`] throughout and an
//! order goes out with exactly the digits the user confirmed.
//!
//! **Names.** OKX calls a market `BASE-QUOTE` (`BTC-USDT`) and that is this crate's [`ProductId`].
//! OKX finds, cancels and amends an order **by market and number**, so an order's id here is
//! `BTC-USDT:312269865356374016` (see [`compound_id`]). OKX's client order ids are 1 to 32 letters
//! and digits, without dashes; this crate's are UUIDs with dashes, so they go out without them and
//! come back with them (see [`wire_client_id`]).

use rust_decimal::Decimal;
use serde_json::{Map, Value, json};

use super::wire::{FillDto, InstrumentDto, OrderDto, parse_decimal, parse_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions, Side, TimeInForce,
};

/// A market as OKX names it, from the ways a chart may spell it: `BTC-USDT`, `btc/usdt`. A symbol
/// without a separator (`BTCUSDT`) is not read: where it splits into two assets is a guess, and a
/// wrong guess trades another market. Futures, swaps and options (`BTC-USDT-SWAP`) are not spot.
pub fn symbol_of(text: &str) -> Option<String> {
    let text = text.trim().to_ascii_uppercase();
    let mut parts = text.split(['-', '/']);
    let (base, quote) = (parts.next()?, parts.next()?);
    if parts.next().is_some() || base == quote {
        return None;
    }
    let asset = |part: &str| {
        !part.is_empty() && part.len() <= 20 && part.chars().all(|c| c.is_ascii_alphanumeric())
    };
    (asset(base) && asset(quote)).then(|| format!("{base}-{quote}"))
}

/// An order's id here: the market and OKX's number.
pub fn compound_id(inst_id: &str, ord_id: &str) -> String {
    format!("{inst_id}:{ord_id}")
}

/// The market and OKX's number of an order id, if it is one. OKX's numbers are decimal digits.
pub fn split_id(id: &str) -> Option<(&str, &str)> {
    let (inst_id, number) = id.split_once(':')?;
    let plausible = !number.is_empty()
        && number.len() <= 24
        && number.chars().all(|c| c.is_ascii_digit())
        && symbol_of(inst_id).as_deref() == Some(inst_id);
    plausible.then_some((inst_id, number))
}

/// A UUID with dashes (the shape this crate writes), as 32 hex digits. Other text is returned only
/// if OKX takes it as it is: 1 to 32 letters and digits.
pub fn wire_client_id(id: &str) -> Option<String> {
    let dashed = id.len() == 36
        && id.char_indices().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    if dashed {
        return Some(id.replace('-', "").to_ascii_lowercase());
    }
    let plain = !id.is_empty() && id.len() <= 32 && id.chars().all(|c| c.is_ascii_alphanumeric());
    plain.then(|| id.to_owned())
}

/// The id as this crate wrote it: 32 hex digits are a UUID's without its dashes.
pub fn display_client_id(wire: &str) -> String {
    let wire = wire.trim();
    if wire.len() == 32 && wire.chars().all(|c| c.is_ascii_hexdigit()) {
        let lower = wire.to_ascii_lowercase();
        format!(
            "{}-{}-{}-{}-{}",
            &lower[0..8],
            &lower[8..12],
            &lower[12..16],
            &lower[16..20],
            &lower[20..32]
        )
    } else {
        wire.to_owned()
    }
}

/// Whether `got`, as OKX lists it, is the id `wanted` that we sent.
pub fn client_id_matches(got: &str, wanted: &str) -> bool {
    !got.trim().is_empty() && display_client_id(got) == display_client_id(wanted)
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

/// The body of a place request, in OKX's words. `client_id` is the id we chose, as OKX takes it.
///
/// A market order is always sized in the asset being traded (`tgtCcy` is sent, because OKX's
/// default for a market buy is an amount of the quote asset to spend), and always with `banAmend`,
/// so that an order the funds do not cover is refused and not quietly made smaller.
pub fn order_body(draft: &OrderDraft, td_mode: &str, client_id: &str) -> Result<Value> {
    let mut body = Map::new();
    body.insert("instId".into(), json!(draft.product.as_str()));
    body.insert("tdMode".into(), json!(td_mode));
    body.insert("side".into(), json!(side_text(draft.side)));
    body.insert("clOrdId".into(), json!(client_id));
    match &draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market { size } => {
            let OrderSize::Base(quantity) = size else {
                return Err(BrokerError::unsupported(
                    "An OKX market order is sized in the asset being bought or sold, not in an amount to spend.",
                ));
            };
            body.insert("ordType".into(), json!("market"));
            body.insert("sz".into(), json!(quantity.to_string()));
            body.insert("tgtCcy".into(), json!("base_ccy"));
            body.insert("banAmend".into(), json!(true));
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            let kind = match (tif, post_only) {
                (TimeInForce::GoodTilCancelled, false) => "limit",
                (TimeInForce::GoodTilCancelled, true) => "post_only",
                (_, true) => {
                    return Err(BrokerError::invalid(
                        "A post-only order stays until cancelled; it cannot be immediate-or-cancel or fill-or-kill.",
                    ));
                }
                (TimeInForce::ImmediateOrCancel, false) => "ioc",
                (TimeInForce::FillOrKill, false) => "fok",
                (TimeInForce::Day, _) => {
                    return Err(BrokerError::unsupported(
                        "Day orders are not available for OKX: they last until cancelled.",
                    ));
                }
                (TimeInForce::GoodTilDate(_), _) => {
                    return Err(BrokerError::unsupported(
                        "Good-til-date orders are not available for OKX here.",
                    ));
                }
            };
            body.insert("ordType".into(), json!(kind));
            body.insert("sz".into(), json!(base_size.to_string()));
            body.insert("px".into(), json!(price.to_string()));
        }
        OrderKind::StopLimit { .. } => {
            return Err(BrokerError::unsupported(
                "Stop orders are not available for OKX here: OKX places them as separate trigger orders.",
            ));
        }
    }
    Ok(Value::Object(body))
}

/// What an order's `state` says.
pub fn status(state: &str) -> OrderStatus {
    match state {
        "live" | "partially_filled" => OrderStatus::Open,
        "filled" => OrderStatus::Filled,
        "canceled" | "cancelled" | "mmp_canceled" => OrderStatus::Cancelled,
        _ => OrderStatus::Unknown,
    }
}

/// `BTC` and `USDT` of `BTC-USDT`.
pub fn assets_of(inst_id: &str) -> Option<(&str, &str)> {
    inst_id
        .split_once('-')
        .filter(|(b, q)| !b.is_empty() && !q.contains('-') && !q.is_empty())
}

/// A fee as a positive amount in the quote asset. OKX states a fee as a negative number in the
/// asset it was charged in: the asset received, so the base asset on a purchase. A fee in another
/// asset (a discount token) cannot be valued here and is counted as none, and a rebate (positive)
/// is not a fee.
pub fn fee_in_quote(fee: &str, fee_ccy: &str, inst_id: &str, price: Option<Decimal>) -> Decimal {
    let Some(paid) = parse_decimal(fee).filter(|fee| *fee < Decimal::ZERO) else {
        return Decimal::ZERO;
    };
    let paid = -paid;
    let Some((base, quote)) = assets_of(inst_id) else {
        return Decimal::ZERO;
    };
    if fee_ccy == quote {
        paid
    } else if fee_ccy == base {
        price
            .and_then(|price| paid.checked_mul(price))
            .unwrap_or(Decimal::ZERO)
    } else {
        Decimal::ZERO
    }
}

/// OKX's reason code for a cancellation, as a sentence, for the codes that say something the
/// order's own state does not.
pub fn cancel_reason(source: &str) -> Option<String> {
    let text = match source.trim() {
        "13" => "Cancelled: a fill-or-kill order could not be filled in full.",
        "14" => "Cancelled: the rest of an immediate-or-cancel order was not filled.",
        "15" => "Cancelled: the price was beyond OKX's limit.",
        "27" => "Cancelled: the price was too far from the best price.",
        "31" => "Cancelled: a post-only order would have taken liquidity.",
        "32" => "Cancelled to prevent a trade with another order of this account.",
        "33" => "Cancelled: the order would have matched more than 1000 orders.",
        "0" => "Cancelled by OKX.",
        _ => return None,
    };
    Some(text.to_owned())
}

/// An order as OKX describes it, on REST or on the `orders` channel.
pub fn order_from(dto: &OrderDto) -> Option<LiveOrder> {
    if dto.inst_id.is_empty() || dto.ord_id.is_empty() {
        return None;
    }
    let side = side_from(&dto.side)?;
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    let non_negative = |text: &str| {
        parse_decimal(text)
            .filter(|v| *v >= Decimal::ZERO)
            .unwrap_or(Decimal::ZERO)
    };
    let (order_type, tif, post_only) = match dto.ord_type.as_str() {
        "market" => (OrderType::Market, None, false),
        "limit" => (OrderType::Limit, Some(TimeInForce::GoodTilCancelled), false),
        "post_only" => (OrderType::Limit, Some(TimeInForce::GoodTilCancelled), true),
        "ioc" => (
            OrderType::Limit,
            Some(TimeInForce::ImmediateOrCancel),
            false,
        ),
        "fok" => (OrderType::Limit, Some(TimeInForce::FillOrKill), false),
        // Optimal-limit, market-maker protection and the rest: shown and cancelled, not created
        // here.
        _ => (OrderType::Other, None, false),
    };
    let size = positive(&dto.sz).map(|amount| {
        // A spot market order is sized in the quote asset by default on a purchase.
        let quote_sized = order_type == OrderType::Market
            && (dto.tgt_ccy == "quote_ccy" || (dto.tgt_ccy.is_empty() && side == Side::Buy));
        if quote_sized {
            OrderSize::Quote(amount)
        } else {
            OrderSize::Base(amount)
        }
    });
    let filled_size = non_negative(&dto.acc_fill_sz);
    // OKX sends `0` (on the stream) or nothing (on REST) for the average price of an order that
    // has not filled.
    let average_price = positive(&dto.avg_px).filter(|_| filled_size > Decimal::ZERO);
    let filled_value = average_price
        .and_then(|price| price.checked_mul(filled_size))
        .unwrap_or(Decimal::ZERO);
    let created = parse_ms(&dto.c_time);
    let updated = parse_ms(&dto.u_time);
    Some(LiveOrder {
        id: OrderId::new(compound_id(&dto.inst_id, &dto.ord_id)),
        client_id: (!dto.cl_ord_id.trim().is_empty())
            .then(|| ClientOrderId::new(display_client_id(&dto.cl_ord_id))),
        product: ProductId::new(&dto.inst_id),
        side,
        order_type,
        status: status(&dto.state),
        tif,
        size,
        limit_price: match order_type {
            OrderType::Limit => positive(&dto.px),
            _ => None,
        },
        stop_price: None,
        stop_direction: None,
        post_only,
        filled_size,
        filled_value,
        average_price,
        fees: fee_in_quote(&dto.fee, &dto.fee_ccy, &dto.inst_id, average_price),
        created_ms: (created > 0).then_some(created),
        updated_ms: (updated > 0).then_some(updated),
        reason: cancel_reason(&dto.cancel_source),
        acts_on: Default::default(),
        stop_triggered: false,
    })
}

/// One fill. The fee is stated in the asset it was charged in and is a fill's cost in the quote
/// asset here (see [`fee_in_quote`]).
pub fn fill_from(dto: &FillDto) -> Option<LiveFill> {
    if dto.inst_id.is_empty() || dto.trade_id.is_empty() || dto.ord_id.is_empty() {
        return None;
    }
    // A fill has a price and a size above zero.
    let price = parse_decimal(&dto.fill_px).filter(|price| *price > Decimal::ZERO)?;
    let size = parse_decimal(&dto.fill_sz).filter(|size| *size > Decimal::ZERO)?;
    Some(LiveFill {
        id: compound_id(&dto.inst_id, &dto.trade_id),
        order_id: OrderId::new(compound_id(&dto.inst_id, &dto.ord_id)),
        product: ProductId::new(&dto.inst_id),
        side: side_from(&dto.side)?,
        price,
        size,
        fee: fee_in_quote(&dto.fee, &dto.fee_ccy, &dto.inst_id, Some(price)),
        liquidity: match dto.exec_type.as_str() {
            "M" => Some(Liquidity::Maker),
            "T" => Some(Liquidity::Taker),
            _ => None,
        },
        time_ms: parse_ms(&dto.fill_time),
        cause: Default::default(),
    })
}

/// The market's rules, or `None` when OKX did not state all of them or the market is not one this
/// adapter trades. A missing rule is not replaced by a neighbouring one and is not read as "no
/// limit": the market is not offered.
pub fn spec_from(dto: &InstrumentDto, now_ms: i64) -> Option<ProductSpec> {
    if dto.base_ccy.is_empty()
        || dto.quote_ccy.is_empty()
        || dto.inst_id != format!("{}-{}", dto.base_ccy, dto.quote_ccy)
    {
        return None;
    }
    // Only ordinary markets: a pre-market or rebase one has other rules.
    if !(dto.rule_type.is_empty() || dto.rule_type == "normal") {
        return None;
    }
    let price_increment = parse_decimal(&dto.tick_sz).filter(|v| *v > Decimal::ZERO)?;
    let base_increment = parse_decimal(&dto.lot_sz).filter(|v| *v > Decimal::ZERO)?;
    let base_min = parse_decimal(&dto.min_sz).filter(|v| *v >= Decimal::ZERO)?;
    let base_max = parse_decimal(&dto.max_lmt_sz).filter(|v| *v > Decimal::ZERO);
    // A market still in its call auction or pre-quote phase takes limit orders only until its
    // switch time.
    let auction = parse_ms(&dto.cont_td_sw_time) > now_ms && dto.open_type != "fix_price";
    let restrictions = match dto.state.as_str() {
        "live" | "" => Restrictions {
            auction_mode: auction,
            ..Restrictions::default()
        },
        "post_only" => Restrictions {
            post_only: true,
            limit_only: true,
            ..Restrictions::default()
        },
        "suspend" => Restrictions {
            trading_disabled: true,
            ..Restrictions::default()
        },
        // `preopen`, `rebase`, `test` and a state not known here: not tradable.
        _ => Restrictions {
            offline: true,
            ..Restrictions::default()
        },
    };
    Some(ProductSpec {
        id: ProductId::new(&dto.inst_id),
        base: dto.base_ccy.clone(),
        quote: dto.quote_ccy.clone(),
        display_name: format!("{}/{}", dto.base_ccy, dto.quote_ccy),
        price_increment,
        price_figures: None,
        base_increment,
        // No amount to spend is sent, so this step is never used to place anything.
        quote_increment: Decimal::new(1, 8),
        base_min,
        base_max,
        quote_min: Decimal::ZERO,
        quote_max: None,
        restrictions,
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
            product: ProductId::new("BTC-USDT"),
            side,
            kind,
            approved: Default::default(),
            reduce_only: false,
        }
    }

    fn limit(tif: TimeInForce, post_only: bool) -> OrderDraft {
        draft(
            OrderKind::Limit {
                base_size: d("0.00100"),
                price: d("90000.10"),
                tif,
                post_only,
            },
            Side::Buy,
        )
    }

    #[test]
    fn spellings_of_a_market_are_one_market() {
        for text in ["BTC-USDT", "btc-usdt", "btc/usdt", " BTC/USDT ", "Btc-Usdt"] {
            assert_eq!(symbol_of(text).as_deref(), Some("BTC-USDT"), "{text}");
        }
        assert_eq!(symbol_of("1INCH-USDT").as_deref(), Some("1INCH-USDT"));
        assert_eq!(symbol_of("ETH/BTC").as_deref(), Some("ETH-BTC"));
    }

    #[test]
    fn odd_symbols_are_never_guessed() {
        for bad in [
            "",
            "BTC",
            "BTCUSDT",
            "BTC USDT",
            "BTC_USDT",
            "BTC-",
            "-USDT",
            "BTC-BTC",
            "BTC-USDT-SWAP",
            "BTC-USD-240628",
            "BTC-US$",
            "BTC-USDT.P",
        ] {
            assert_eq!(symbol_of(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn order_ids_carry_the_market_and_reject_anything_else() {
        let id = compound_id("BTC-USDT", "312269865356374016");
        assert_eq!(id, "BTC-USDT:312269865356374016");
        assert_eq!(split_id(&id), Some(("BTC-USDT", "312269865356374016")));
        for bad in [
            "",
            "312269865356374016",
            "BTC-USDT:",
            "BTC-USDT:abc",
            "BTCUSDT:123",
            ":123",
            "BTC-USDT:1/../2",
            "BTC-USDT:12345678901234567890123456",
        ] {
            assert_eq!(split_id(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn a_uuid_goes_out_without_dashes_and_comes_back_with_them() {
        let id = "0f8d3b2a-7c1e-4d6f-9a52-3b1c2d4e5f60";
        let wire = wire_client_id(id).unwrap();
        assert_eq!(wire, "0f8d3b2a7c1e4d6f9a523b1c2d4e5f60");
        assert_eq!(wire.len(), 32);
        assert_eq!(display_client_id(&wire), id);
        assert!(client_id_matches(&wire, id));
        assert!(client_id_matches(&wire.to_uppercase(), id));
        // Text that is already an OKX id is sent as it is and shown as it is.
        assert_eq!(wire_client_id("abc123").as_deref(), Some("abc123"));
        assert_eq!(display_client_id("abc123"), "abc123");
        for bad in ["", "a-b", "a_b", "x".repeat(33).as_str(), "no way"] {
            assert_eq!(wire_client_id(bad), None, "{bad:?}");
        }
        assert!(!client_id_matches("", ""));
    }

    #[test]
    fn a_limit_order_goes_out_with_exactly_the_confirmed_digits() {
        let body =
            order_body(&limit(TimeInForce::GoodTilCancelled, false), "cash", "cid1").unwrap();
        assert_eq!(body["instId"], "BTC-USDT");
        assert_eq!(body["tdMode"], "cash");
        assert_eq!(body["side"], "buy");
        assert_eq!(body["ordType"], "limit");
        assert_eq!(body["sz"], "0.00100");
        assert_eq!(body["px"], "90000.10");
        assert_eq!(body["clOrdId"], "cid1");
        assert!(body.get("tgtCcy").is_none() && body.get("banAmend").is_none());
        for (tif, post_only, kind) in [
            (TimeInForce::GoodTilCancelled, true, "post_only"),
            (TimeInForce::ImmediateOrCancel, false, "ioc"),
            (TimeInForce::FillOrKill, false, "fok"),
        ] {
            let body = order_body(&limit(tif, post_only), "cash", "c").unwrap();
            assert_eq!(body["ordType"], kind);
        }
    }

    #[test]
    fn a_market_order_names_its_unit_and_is_refused_not_shrunk() {
        let market = |size| draft(OrderKind::Market { size }, Side::Buy);
        let body = order_body(&market(OrderSize::Base(d("0.5"))), "cash", "c").unwrap();
        assert_eq!(body["ordType"], "market");
        assert_eq!(body["sz"], "0.5");
        assert_eq!(body["tgtCcy"], "base_ccy");
        assert_eq!(body["banAmend"], true);
        assert!(body.get("px").is_none());
        let by_value = order_body(&market(OrderSize::Quote(d("100"))), "cash", "c");
        assert_eq!(
            by_value.unwrap_err().kind,
            crate::error::ErrorKind::Unsupported
        );
    }

    #[test]
    fn orders_that_cannot_be_made_are_refused_before_anything_is_sent() {
        let stop = draft(
            OrderKind::StopLimit {
                base_size: d("1"),
                stop_price: d("90"),
                limit_price: d("89"),
                direction: StopDirection::Down,
                tif: TimeInForce::GoodTilCancelled,
            },
            Side::Sell,
        );
        assert!(order_body(&stop, "cash", "c").is_err());
        assert!(order_body(&limit(TimeInForce::GoodTilDate(1), false), "cash", "c").is_err());
        assert!(order_body(&limit(TimeInForce::ImmediateOrCancel, true), "cash", "c").is_err());
    }

    fn order_dto(json: Value) -> OrderDto {
        serde_json::from_value(json).unwrap()
    }

    #[test]
    fn a_market_buy_is_read_in_the_unit_it_was_sized_in() {
        // The docs' sample: a market buy of 100 USDT, filled; the fee is in BTC.
        let order = order_from(&order_dto(json!({
            "instId": "BTC-USDT", "ordId": "680800019749904384", "clOrdId": "",
            "ordType": "market", "side": "buy", "tgtCcy": "quote_ccy", "px": "", "sz": "100",
            "state": "filled", "accFillSz": "0.00192834", "avgPx": "51858",
            "fee": "-0.00000192834", "feeCcy": "BTC", "cTime": "1708587373361",
            "uTime": "1708587373362"
        })))
        .unwrap();
        assert_eq!(order.id.as_str(), "BTC-USDT:680800019749904384");
        assert_eq!(order.order_type, OrderType::Market);
        assert_eq!(order.size, Some(OrderSize::Quote(d("100"))));
        assert_eq!(order.status, OrderStatus::Filled);
        assert_eq!(order.filled_size, d("0.00192834"));
        assert_eq!(order.average_price, Some(d("51858")));
        assert_eq!(order.filled_value, d("0.00192834") * d("51858"));
        // 0.00000192834 BTC at the average price, in USDT.
        assert_eq!(order.fees, d("0.00000192834") * d("51858"));
        assert_eq!(order.client_id, None);
        assert_eq!(order.created_ms, Some(1_708_587_373_361));
        assert_eq!(order.limit_price, None);
        // Without `tgtCcy` a buy is sized in the quote asset and a sell in the base asset.
        let buy = order_from(&order_dto(json!({
            "instId": "BTC-USDT", "ordId": "1", "ordType": "market", "side": "buy", "sz": "5"
        })))
        .unwrap();
        assert_eq!(buy.size, Some(OrderSize::Quote(d("5"))));
        let sell = order_from(&order_dto(json!({
            "instId": "BTC-USDT", "ordId": "1", "ordType": "market", "side": "sell", "sz": "5"
        })))
        .unwrap();
        assert_eq!(sell.size, Some(OrderSize::Base(d("5"))));
    }

    #[test]
    fn a_resting_limit_and_a_post_only_cancellation_are_told_apart() {
        let resting = order_from(&order_dto(json!({
            "instId": "BTC-USDT", "ordId": "7", "clOrdId": "0f8d3b2a7c1e4d6f9a523b1c2d4e5f60",
            "ordType": "limit", "side": "sell", "px": "31527.1", "sz": "0.001", "state": "live",
            "accFillSz": "0", "avgPx": "0", "fee": "0"
        })))
        .unwrap();
        assert_eq!(resting.status, OrderStatus::Open);
        assert_eq!(resting.limit_price, Some(d("31527.1")));
        assert_eq!(resting.size, Some(OrderSize::Base(d("0.001"))));
        assert_eq!(resting.average_price, None);
        assert_eq!(resting.fees, Decimal::ZERO);
        assert_eq!(
            resting.client_id.unwrap().as_str(),
            "0f8d3b2a-7c1e-4d6f-9a52-3b1c2d4e5f60"
        );
        assert_eq!(resting.tif, Some(TimeInForce::GoodTilCancelled));
        let crossed = order_from(&order_dto(json!({
            "instId": "BTC-USDT", "ordId": "8", "ordType": "post_only", "side": "buy",
            "px": "100", "sz": "1", "state": "canceled", "accFillSz": "0", "cancelSource": "31"
        })))
        .unwrap();
        assert_eq!(crossed.status, OrderStatus::Cancelled);
        assert!(crossed.post_only);
        assert!(crossed.reason.unwrap().contains("post-only"));
    }

    #[test]
    fn partial_fills_fees_and_odd_states_are_read_carefully() {
        let part = order_from(&order_dto(json!({
            "instId": "ETH-USDT", "ordId": "9", "ordType": "limit", "side": "sell",
            "px": "2000", "sz": "2", "state": "partially_filled", "accFillSz": "0.5",
            "avgPx": "2001", "fee": "-1.0005", "feeCcy": "USDT"
        })))
        .unwrap();
        assert_eq!(part.status, OrderStatus::Open);
        assert_eq!(part.filled_size, d("0.5"));
        assert_eq!(part.fees, d("1.0005"));
        // A fee in a token that is neither asset cannot be valued, and a rebate is not a fee.
        let token = order_from(&order_dto(json!({
            "instId": "ETH-USDT", "ordId": "9", "ordType": "limit", "side": "sell",
            "px": "2000", "sz": "2", "state": "live", "fee": "-3", "feeCcy": "OKB"
        })))
        .unwrap();
        assert_eq!(token.fees, Decimal::ZERO);
        assert_eq!(fee_in_quote("0.5", "USDT", "ETH-USDT", None), Decimal::ZERO);
        let odd = order_from(&order_dto(json!({
            "instId": "ETH-USDT", "ordId": "9", "ordType": "optimal_limit_ioc", "side": "buy",
            "sz": "1", "state": "something-new"
        })))
        .unwrap();
        assert_eq!(odd.order_type, OrderType::Other);
        assert_eq!(odd.status, OrderStatus::Unknown);
        assert!(order_from(&order_dto(json!({"instId": "ETH-USDT"}))).is_none());
        assert!(
            order_from(&order_dto(
                json!({"instId": "E-U", "ordId": "1", "side": "up"})
            ))
            .is_none()
        );
    }

    #[test]
    fn a_fill_is_a_fill_only_with_a_price_a_size_and_a_trade() {
        let fill = fill_from(
            &serde_json::from_value(json!({
                "instId": "BTC-USDT", "side": "buy", "ordId": "680800019749904384",
                "tradeId": "744876980", "billId": "680800019754098688", "fillPx": "51858",
                "fillSz": "0.00192834", "fee": "-0.00000192834", "feeCcy": "BTC",
                "execType": "T", "fillTime": "1708587373361"
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(fill.id, "BTC-USDT:744876980");
        assert_eq!(fill.order_id.as_str(), "BTC-USDT:680800019749904384");
        assert_eq!(fill.side, Side::Buy);
        assert_eq!(fill.liquidity, Some(Liquidity::Taker));
        assert_eq!(fill.fee, d("0.00000192834") * d("51858"));
        assert_eq!(fill.time_ms, 1_708_587_373_361);
        let broken = |patch: Value| {
            let mut base = json!({
                "instId": "BTC-USDT", "side": "buy", "ordId": "1", "tradeId": "2",
                "fillPx": "1", "fillSz": "1", "fee": "0", "feeCcy": "USDT", "execType": "M"
            });
            base.as_object_mut()
                .unwrap()
                .extend(patch.as_object().unwrap().clone());
            fill_from(&serde_json::from_value(base).unwrap())
        };
        assert!(broken(json!({})).is_some());
        assert_eq!(
            broken(json!({"execType": "M"})).unwrap().liquidity,
            Some(Liquidity::Maker)
        );
        assert!(broken(json!({"fillPx": "0"})).is_none());
        assert!(broken(json!({"fillSz": ""})).is_none());
        assert!(broken(json!({"tradeId": ""})).is_none());
        assert!(broken(json!({"side": "x"})).is_none());
    }

    fn instrument(patch: Value) -> InstrumentDto {
        let mut base = json!({
            "instId": "BTC-USDT", "baseCcy": "BTC", "quoteCcy": "USDT", "tickSz": "0.1",
            "lotSz": "0.00000001", "minSz": "0.00001", "maxLmtSz": "9999999999",
            "state": "live", "ruleType": "normal", "openType": "fix_price",
            "contTdSwTime": ""
        });
        base.as_object_mut()
            .unwrap()
            .extend(patch.as_object().unwrap().clone());
        serde_json::from_value(base).unwrap()
    }

    #[test]
    fn market_rules_come_from_the_instrument_and_nothing_is_guessed() {
        let spec = spec_from(&instrument(json!({})), 1000).unwrap();
        assert_eq!(spec.id.as_str(), "BTC-USDT");
        assert_eq!(spec.price_increment, d("0.1"));
        assert_eq!(spec.base_increment, d("0.00000001"));
        assert_eq!(spec.base_min, d("0.00001"));
        assert_eq!(spec.base_max, Some(d("9999999999")));
        assert_eq!(spec.restrictions, Restrictions::default());
        assert_eq!(spec.display_name, "BTC/USDT");
        // The lot-of-one market of the docs.
        let pepe = spec_from(
            &instrument(json!({
                "instId": "PEPE-USDT", "baseCcy": "PEPE", "tickSz": "0.0000000001",
                "lotSz": "1", "minSz": "100000"
            })),
            0,
        )
        .unwrap();
        assert_eq!(pepe.base_increment, Decimal::ONE);
        assert_eq!(pepe.base_min, d("100000"));
        for missing in ["tickSz", "lotSz", "minSz"] {
            assert!(
                spec_from(&instrument(json!({ missing: "" })), 0).is_none(),
                "{missing}"
            );
        }
        assert!(spec_from(&instrument(json!({"lotSz": "0"})), 0).is_none());
        assert!(spec_from(&instrument(json!({"ruleType": "pre_market"})), 0).is_none());
        assert!(spec_from(&instrument(json!({"instId": "BTC-USD"})), 0).is_none());
    }

    #[test]
    fn a_market_that_is_not_plainly_open_says_so() {
        let state = |state: &str| spec_from(&instrument(json!({ "state": state })), 0).unwrap();
        assert!(state("suspend").restrictions.trading_disabled);
        assert!(state("preopen").restrictions.offline);
        assert!(state("test").restrictions.offline);
        assert!(state("never-seen").restrictions.offline);
        let post_only = state("post_only").restrictions;
        assert!(post_only.post_only && post_only.limit_only);
        let auction = spec_from(
            &instrument(json!({"openType": "call_auction", "contTdSwTime": "5000"})),
            1000,
        )
        .unwrap();
        assert!(auction.restrictions.auction_mode);
        let after = spec_from(
            &instrument(json!({"openType": "call_auction", "contTdSwTime": "500"})),
            1000,
        )
        .unwrap();
        assert!(!after.restrictions.auction_mode);
    }

    /// Rows of the public market list as OKX answered on 2026-12-14 (trimmed to the fields read),
    /// including the markets with a lot of one coin, ten-decimal ticks and a billion-coin minimum.
    #[test]
    fn real_instruments_read_as_the_rules_they_state() {
        let answer: Value =
            serde_json::from_str(include_str!("testdata/public_instruments.json")).unwrap();
        let now = 1_797_270_000_000;
        let specs: Vec<ProductSpec> = answer["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let dto: InstrumentDto = serde_json::from_value(row.clone()).unwrap();
                spec_from(&dto, now).unwrap_or_else(|| panic!("{} is offered", dto.inst_id))
            })
            .collect();
        assert_eq!(specs.len(), 7);
        let by = |id: &str| specs.iter().find(|s| s.id.as_str() == id).unwrap();
        assert_eq!(by("BTC-USDT").price_increment, d("0.1"));
        assert_eq!(by("BTC-USDT").base_min, d("0.00001"));
        assert_eq!(by("PEPE-USDT").base_increment, Decimal::ONE);
        assert_eq!(by("PEPE-USDT").base_min, d("100000"));
        assert_eq!(by("PEPE-USDT").price_increment, d("0.0000000001"));
        assert_eq!(by("BABYDOGE-USDT").base_min, d("1000000000"));
        assert_eq!(by("AEON-USDT").base_increment, d("0.1"));
        assert!(
            specs
                .iter()
                .all(|s| s.restrictions == Restrictions::default())
        );
    }

    #[test]
    fn a_real_ticker_reads_as_a_quote() {
        let answer: Value = serde_json::from_str(include_str!("testdata/ticker.json")).unwrap();
        let ticker: super::super::wire::TickerDto =
            serde_json::from_value(answer["data"][0].clone()).unwrap();
        assert_eq!(parse_decimal(&ticker.bid_px), Some(d("46663")));
        assert_eq!(parse_decimal(&ticker.ask_px), Some(d("46663.1")));
        assert_eq!(parse_ms(&ticker.ts), 1_797_270_889_870);
    }
}
