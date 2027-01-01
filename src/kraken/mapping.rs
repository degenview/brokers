//! Between this crate's trading vocabulary and Kraken's: symbols and assets in, order parameters
//! out, orders, trades and market rules back in.
//!
//! Everything about how Kraken spells things lives here. Money is a [`Decimal`] throughout and an
//! order goes out with exactly the digits the user confirmed.
//!
//! **Names.** The application, and this crate's [`ProductId`], say `BTC/USD` and `DOGE/EUR`: the
//! common tickers, base and quote joined by `/`. Kraken's own answers use older names in places:
//! `XXBT` and `ZUSD` as assets, `XXBTZUSD` as a pair key, `XBTUSD` as the alternate name an order
//! is sent with, `XBT/USD` as the WebSocket v1 name, balances with a suffix (`XBT.F`, `ETH2.S`).
//! Every translation between the two sets is in this file and nowhere else.

use rust_decimal::Decimal;

use super::wire::{AssetPairDto, OrderDto, TradeDto, parse_decimal, seconds_to_ms};
use crate::error::{BrokerError, Result};
use crate::model::types::{
    ClientOrderId, Liquidity, LiveFill, LiveOrder, OrderDraft, OrderId, OrderKind, OrderSize,
    OrderStatus, OrderType, ProductId, ProductSpec, Restrictions, Side, StopDirection, TimeInForce,
};

/// Assets Kraken still names with a leading `X` (crypto) or `Z` (fiat) in its internal names.
const LEGACY_PREFIXED: [&str; 17] = [
    "XXBT", "XETC", "XETH", "XLTC", "XMLN", "XREP", "XXDG", "XXLM", "XXMR", "XXRP", "XZEC", "ZAUD",
    "ZCAD", "ZEUR", "ZGBP", "ZJPY", "ZUSD",
];

/// The common ticker of a Kraken asset name, or `None` for what is not a tradable spot asset:
/// anything with a suffix (`XBT.F`, `ETH2.S`, `USD.HOLD`), or text that is not a ticker at all.
///
/// `XXBT`, `XBT` and `BTC` are one asset; so are `XXDG`, `XDG` and `DOGE`; `ZUSD` and `USD`.
pub fn common_asset(raw: &str) -> Option<String> {
    let upper = raw.trim().to_ascii_uppercase();
    if !(2..=12).contains(&upper.len()) || !upper.chars().all(|c| c.is_ascii_alphanumeric()) {
        return None;
    }
    let unprefixed = if LEGACY_PREFIXED.contains(&upper.as_str()) {
        upper[1..].to_owned()
    } else {
        upper
    };
    Some(
        match unprefixed.as_str() {
            "XBT" => "BTC",
            "XDG" => "DOGE",
            other => other,
        }
        .to_owned(),
    )
}

/// The ticker Kraken's alternate pair names use: `BTC` is `XBT` and `DOGE` is `XDG` there.
pub fn wire_asset(common: &str) -> &str {
    match common {
        "BTC" => "XBT",
        "DOGE" => "XDG",
        other => other,
    }
}

/// `BTC/USD` for `BTC/USD`, `btc-usd`, `XBT/USD` and `XXBT/ZUSD`. A bare `BTCUSD` is not read: the
/// split between its two assets is a guess, and a wrong guess trades another market.
pub fn symbol_of(text: &str) -> Option<String> {
    let text = text.trim();
    let (base, quote) = text.split_once(['/', '-'])?;
    if quote.contains(['/', '-']) {
        return None;
    }
    let (base, quote) = (common_asset(base)?, common_asset(quote)?);
    (base != quote).then(|| format!("{base}/{quote}"))
}

/// The alternate pair name for a product, as far as it can be known without Kraken's list:
/// `BTC/USD` is `XBTUSD`. Used only to ask for one market; orders use the name Kraken lists.
pub fn guessed_altname(product: &str) -> Option<String> {
    let (base, quote) = product.split_once('/')?;
    Some(format!("{}{}", wire_asset(base), wire_asset(quote)))
}

/// The asset a balance key is, or `None` for a variant that cannot be spent as it is: `.F` (earning
/// automatically), `.S` (staked), `.M` (opt-in rewards), `.B` (yield-bearing), `.T` (tokenized).
pub fn balance_asset(key: &str) -> Option<String> {
    if key.contains('.') {
        return None;
    }
    common_asset(key)
}

/// A client id as this crate writes it: a UUID is lower case with dashes. Kraken takes a UUID with
/// or without its dashes, and may give it back either way, so a UUID is put into one form before
/// two ids are compared. Free text is left as it is.
pub fn normalise_client_id(text: &str) -> String {
    let text = text.trim();
    let hex = |part: &str| part.chars().all(|c| c.is_ascii_hexdigit());
    let plain = text.len() == 32 && hex(text);
    let dashed = text.len() == 36
        && text.char_indices().all(|(i, c)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                c == '-'
            } else {
                c.is_ascii_hexdigit()
            }
        });
    if plain {
        let lower = text.to_ascii_lowercase();
        format!(
            "{}-{}-{}-{}-{}",
            &lower[0..8],
            &lower[8..12],
            &lower[12..16],
            &lower[16..20],
            &lower[20..32]
        )
    } else if dashed {
        text.to_ascii_lowercase()
    } else {
        text.to_owned()
    }
}

/// Whether `got`, as Kraken lists it, is the id `wanted` that we sent.
pub fn client_id_matches(got: &str, wanted: &str) -> bool {
    !got.trim().is_empty() && normalise_client_id(got) == normalise_client_id(wanted)
}

/// Whether Kraken takes `id` as a client order id: a UUID with or without dashes, or up to 18
/// letters, digits, dashes and underscores. Anything else is refused here, before it is sent.
pub fn valid_client_id(id: &str) -> bool {
    let uuid_shaped = normalise_client_id(id).len() == 36
        && normalise_client_id(id)
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == '-');
    let short = !id.is_empty()
        && id.len() <= 18
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    uuid_shaped || short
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

/// The parameters of an order, in Kraken's words. `pair` is the alternate name Kraken lists for the
/// market. `client_id` is the id we chose; a `validate` order is only checked, never placed.
pub fn order_params(
    draft: &OrderDraft,
    pair: &str,
    client_id: Option<&str>,
    validate: bool,
) -> Result<Vec<(&'static str, String)>> {
    let mut params = vec![
        ("pair", pair.to_owned()),
        ("type", side_text(draft.side).to_owned()),
    ];
    let mut time_in_force = None;
    match &draft.kind {
        OrderKind::Trigger { .. } => return Err(OrderDraft::needs_a_position()),
        OrderKind::Market { size } => {
            let OrderSize::Base(quantity) = size else {
                return Err(BrokerError::unsupported(
                    "A Kraken market order is sized in the asset being bought or sold, not in an amount to spend.",
                ));
            };
            params.push(("ordertype", "market".to_owned()));
            params.push(("volume", quantity.to_string()));
        }
        OrderKind::Limit {
            base_size,
            price,
            tif,
            post_only,
        } => {
            if *post_only && *tif != TimeInForce::GoodTilCancelled {
                return Err(BrokerError::invalid(
                    "A post-only order stays until cancelled; it cannot be immediate-or-cancel or fill-or-kill.",
                ));
            }
            time_in_force = tif_text(*tif)?;
            params.push(("ordertype", "limit".to_owned()));
            params.push(("volume", base_size.to_string()));
            params.push(("price", price.to_string()));
            if *post_only {
                params.push(("oflags", "post".to_owned()));
            }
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
                    "stop-loss-limit"
                }
                (Side::Sell, StopDirection::Up) | (Side::Buy, StopDirection::Down) => {
                    "take-profit-limit"
                }
            };
            time_in_force = tif_text(*tif)?;
            params.push(("ordertype", kind.to_owned()));
            params.push(("volume", base_size.to_string()));
            // `price` is the trigger and `price2` the limit price of the order it becomes.
            params.push(("price", stop_price.to_string()));
            params.push(("price2", limit_price.to_string()));
        }
    }
    if let Some(tif) = time_in_force {
        params.push(("timeinforce", tif.to_owned()));
    }
    if let Some(client_id) = client_id {
        params.push(("cl_ord_id", client_id.to_owned()));
    }
    if validate {
        params.push(("validate", "true".to_owned()));
    }
    Ok(params)
}

/// `None` for good-til-cancelled: it is Kraken's default and is not sent.
fn tif_text(tif: TimeInForce) -> Result<Option<&'static str>> {
    match tif {
        TimeInForce::GoodTilCancelled => Ok(None),
        TimeInForce::ImmediateOrCancel => Ok(Some("IOC")),
        TimeInForce::FillOrKill => Ok(Some("FOK")),
        TimeInForce::GoodTilDate(_) => Err(BrokerError::unsupported(
            "Good-til-date orders are not available for Kraken here.",
        )),
        TimeInForce::Day => Err(BrokerError::unsupported(
            "Day orders are not available for Kraken: they last until cancelled.",
        )),
    }
}

fn order_type(text: &str, flags: &str) -> (OrderType, bool) {
    match text {
        "market" => (OrderType::Market, false),
        "limit" => (OrderType::Limit, has_flag(flags, "post")),
        "stop-loss-limit" | "take-profit-limit" => (OrderType::StopLimit, false),
        // Stop-market, take-profit, iceberg, trailing and the rest: shown and cancelled, not
        // created here.
        _ => (OrderType::Other, false),
    }
}

fn has_flag(list: &str, flag: &str) -> bool {
    list.split(',').any(|item| item.trim() == flag)
}

fn stop_direction(kind: &str, side: Side) -> Option<StopDirection> {
    match (kind, side) {
        ("stop-loss-limit", Side::Sell) | ("take-profit-limit", Side::Buy) => {
            Some(StopDirection::Down)
        }
        ("stop-loss-limit", Side::Buy) | ("take-profit-limit", Side::Sell) => {
            Some(StopDirection::Up)
        }
        _ => None,
    }
}

/// What an order's REST `status` says.
pub fn status(text: &str, filled: Decimal) -> OrderStatus {
    match text {
        "pending" => OrderStatus::Pending,
        "open" => OrderStatus::Open,
        // Inferred: a closed order is a filled one. One that closed with nothing filled was ended
        // some other way, and is not reported as a fill.
        "closed" if filled > Decimal::ZERO => OrderStatus::Filled,
        "closed" => OrderStatus::Cancelled,
        "canceled" | "cancelled" => OrderStatus::Cancelled,
        "expired" => OrderStatus::Expired,
        _ => OrderStatus::Unknown,
    }
}

/// The ProductId of a market Kraken names `pair` in an order or a trade: any of the key, the
/// alternate name or the WebSocket name that the market list gave, else the name read as a pair
/// of tickers, else the text as it is (a market this adapter does not trade is still shown).
pub type PairLookup<'a> = &'a dyn Fn(&str) -> ProductId;

/// An order as Kraken's REST API describes it.
pub fn order_from(txid: &str, dto: &OrderDto, product: PairLookup<'_>) -> Option<LiveOrder> {
    if txid.is_empty() {
        return None;
    }
    let side = side_from(&dto.descr.side)?;
    let (kind, post_only) = order_type(&dto.descr.ordertype, &dto.oflags);
    let positive = |text: &str| parse_decimal(text).filter(|v| *v > Decimal::ZERO);
    let non_negative = |text: &str| {
        parse_decimal(text)
            .filter(|v| *v >= Decimal::ZERO)
            .unwrap_or(Decimal::ZERO)
    };
    let size = positive(&dto.vol).map(|volume| {
        if has_flag(&dto.oflags, "viqc") {
            OrderSize::Quote(volume)
        } else {
            OrderSize::Base(volume)
        }
    });
    let filled_size = non_negative(&dto.vol_exec);
    let filled_value = non_negative(&dto.cost);
    let average_price = positive(&dto.price).or_else(|| {
        (filled_size > Decimal::ZERO)
            .then(|| filled_value.checked_div(filled_size))
            .flatten()
    });
    let (limit_price, stop_price) = match kind {
        OrderType::Limit => (positive(&dto.descr.price), None),
        // `price` is the trigger, `price2` the limit.
        OrderType::StopLimit => (positive(&dto.descr.price2), positive(&dto.descr.price)),
        _ => (None, None),
    };
    let tif = match (kind, dto.time_in_force.to_ascii_lowercase().as_str()) {
        (OrderType::Market, _) => None,
        (_, "gtc" | "") => Some(TimeInForce::GoodTilCancelled),
        (_, "ioc") => Some(TimeInForce::ImmediateOrCancel),
        (_, "fok") => Some(TimeInForce::FillOrKill),
        (_, "gtd") => {
            let end = seconds_to_ms(dto.expiretm);
            (end > 0).then_some(TimeInForce::GoodTilDate(end))
        }
        _ => None,
    };
    let created = seconds_to_ms(dto.opentm);
    let closed = seconds_to_ms(dto.closetm);
    Some(LiveOrder {
        id: OrderId::new(txid),
        client_id: (!dto.cl_ord_id.is_empty())
            .then(|| ClientOrderId::new(normalise_client_id(&dto.cl_ord_id))),
        product: product(&dto.descr.pair),
        side,
        order_type: kind,
        status: status(&dto.status, filled_size),
        tif,
        size,
        limit_price,
        stop_price,
        stop_direction: stop_direction(&dto.descr.ordertype, side),
        post_only,
        filled_size,
        filled_value,
        average_price,
        // The order's fee, in the quote asset.
        fees: non_negative(&dto.fee),
        created_ms: (created > 0).then_some(created),
        updated_ms: (closed > 0).then_some(closed),
        reason: reason_text(&dto.reason),
        acts_on: Default::default(),
        stop_triggered: kind == OrderType::StopLimit
            && (has_flag(&dto.misc, "stopped")
                || has_flag(&dto.misc, "touched")
                || filled_size > Decimal::ZERO),
    })
}

/// Kraken's own words for why an order ended, made safe to show: control characters dropped and
/// cut short.
pub fn reason_text(text: &str) -> Option<String> {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
    let cleaned = cleaned.trim();
    (!cleaned.is_empty()).then(|| cleaned.to_owned())
}

/// One trade. Kraken states its fee in the quote asset, which is what a fill carries.
pub fn fill_from(txid: &str, dto: &TradeDto, product: PairLookup<'_>) -> Option<LiveFill> {
    if txid.is_empty() || dto.ordertxid.is_empty() {
        return None;
    }
    Some(LiveFill {
        id: txid.to_owned(),
        order_id: OrderId::new(&dto.ordertxid),
        product: product(&dto.pair),
        side: side_from(&dto.side)?,
        // A trade has a price and a size above zero and a fee that is not a credit; a figure that
        // says otherwise is not read as a fill, rather than valuing a position at a negative
        // price. (An absent fee is none.)
        price: parse_decimal(&dto.price).filter(|price| *price > Decimal::ZERO)?,
        size: parse_decimal(&dto.vol).filter(|size| *size > Decimal::ZERO)?,
        fee: if dto.fee.trim().is_empty() {
            Decimal::ZERO
        } else {
            parse_decimal(&dto.fee).filter(|fee| *fee >= Decimal::ZERO)?
        },
        liquidity: Some(if dto.maker {
            Liquidity::Maker
        } else {
            Liquidity::Taker
        }),
        time_ms: seconds_to_ms(dto.time),
        cause: Default::default(),
    })
}

/// What can still be spent of an asset: `balance + credit - credit_used - hold_trade` (Kraken's
/// formula, `BalanceEx`), never below zero, or `None` if a figure is too large to add.
pub fn spendable(
    balance: Decimal,
    credit: Decimal,
    credit_used: Decimal,
    held: Decimal,
) -> Option<Decimal> {
    let available = balance
        .checked_add(credit)?
        .checked_sub(credit_used)?
        .checked_sub(held)?;
    Some(available.max(Decimal::ZERO))
}

/// What the connection needs to remember about a market besides its [`ProductSpec`].
#[derive(Clone, Debug)]
pub struct PairNames {
    /// The alternate name an order, a ticker and a trade-volume request are sent with (`XBTUSD`).
    pub altname: String,
    /// Every name Kraken may use for the market in an answer, the list's key included.
    pub aliases: Vec<String>,
}

fn decimals(places: Option<u32>) -> Option<Decimal> {
    places.filter(|p| *p <= 18).map(|p| Decimal::new(1, p))
}

/// The market's rules, or `None` when Kraken did not state all of them or the market is not one of
/// this adapter's (a tokenized stock, another venue). A missing rule is not replaced by a
/// neighbouring one and is not read as "no limit": the market is not offered.
pub fn spec_from(key: &str, dto: &AssetPairDto, now_ms: i64) -> Option<(ProductSpec, PairNames)> {
    let spot = |class: &str| class.is_empty() || class == "currency";
    if !spot(&dto.aclass_base)
        || !spot(&dto.aclass_quote)
        || !(dto.execution_venue.is_empty() || dto.execution_venue == "international")
    {
        return None;
    }
    let (base, quote) = (common_asset(&dto.base)?, common_asset(&dto.quote)?);
    if base == quote || dto.altname.is_empty() {
        return None;
    }
    // A price is valid when it is a multiple of the tick, and has no more places than the pair's.
    // (These agree for every market in Kraken's own examples; the coarser rule is used if not.)
    let tick = parse_decimal(&dto.tick_size).filter(|v| *v > Decimal::ZERO)?;
    let price_increment = tick.max(decimals(dto.pair_decimals)?);
    let base_increment = decimals(dto.lot_decimals)?;
    let base_min = parse_decimal(&dto.ordermin).filter(|v| *v >= Decimal::ZERO)?;
    let quote_min = parse_decimal(&dto.costmin).filter(|v| *v >= Decimal::ZERO)?;
    let restrictions = match dto.status.as_str() {
        "online" | "" => Restrictions::default(),
        "cancel_only" => Restrictions {
            cancel_only: true,
            ..Restrictions::default()
        },
        "post_only" => Restrictions {
            post_only: true,
            ..Restrictions::default()
        },
        "limit_only" => Restrictions {
            limit_only: true,
            ..Restrictions::default()
        },
        "reduce_only" => Restrictions {
            trading_disabled: true,
            ..Restrictions::default()
        },
        // A state this adapter does not know is not tradable.
        _ => Restrictions {
            offline: true,
            ..Restrictions::default()
        },
    };
    let id = format!("{base}/{quote}");
    let mut aliases = vec![
        key.to_owned(),
        dto.altname.clone(),
        dto.wsname.clone(),
        id.clone(),
    ];
    aliases.retain(|alias| !alias.is_empty());
    let spec = ProductSpec {
        id: ProductId::new(&id),
        base: base.clone(),
        quote: quote.clone(),
        display_name: id,
        price_increment,
        price_figures: None,
        base_increment,
        // No amount to spend is sent, so this step is never used to place anything.
        quote_increment: decimals(dto.cost_decimals).unwrap_or_else(|| Decimal::new(1, 8)),
        base_min,
        base_max: None,
        quote_min,
        quote_max: None,
        restrictions,
        fetched_ms: now_ms,
    };
    Some((
        spec,
        PairNames {
            altname: dto.altname.clone(),
            aliases,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::types::StopDirection;
    use serde_json::json;

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn draft(kind: OrderKind, side: Side) -> OrderDraft {
        OrderDraft {
            product: ProductId::new("BTC/USD"),
            side,
            kind,
            approved: Default::default(),
            reduce_only: false,
        }
    }

    fn get<'a>(params: &'a [(&'static str, String)], key: &str) -> Option<&'a str> {
        params
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.as_str())
    }

    #[test]
    fn legacy_and_common_names_are_one_market() {
        for text in [
            "BTC/USD",
            "btc/usd",
            "BTC-USD",
            "XBT/USD",
            "xbt-usd",
            "XXBT/ZUSD",
            " BTC/USD ",
        ] {
            assert_eq!(symbol_of(text).as_deref(), Some("BTC/USD"), "{text}");
        }
        assert_eq!(symbol_of("XDG/EUR").as_deref(), Some("DOGE/EUR"));
        assert_eq!(symbol_of("XXDG/ZEUR").as_deref(), Some("DOGE/EUR"));
        assert_eq!(symbol_of("DOGE/EUR").as_deref(), Some("DOGE/EUR"));
        assert_eq!(symbol_of("ETH/XBT").as_deref(), Some("ETH/BTC"));
        assert_eq!(symbol_of("ETH/BTC").as_deref(), Some("ETH/BTC"));
        assert_eq!(symbol_of("1INCH/USD").as_deref(), Some("1INCH/USD"));
    }

    #[test]
    fn odd_symbols_are_never_guessed() {
        for bad in [
            "",
            "BTC",
            "BTCUSD",
            "XBTUSD",
            "BTC USD",
            "BTC/",
            "/USD",
            "BTC/USD/EUR",
            "BTC/BTC",
            "XBT/BTC",
            "BTC_USD",
            "BTC/USD.F",
            "BTC/US$",
            "BTC/USD-PERP",
        ] {
            assert_eq!(symbol_of(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn kraken_names_map_to_common_tickers_and_back() {
        for (raw, common) in [
            ("XXBT", "BTC"),
            ("XBT", "BTC"),
            ("BTC", "BTC"),
            ("ZUSD", "USD"),
            ("ZEUR", "EUR"),
            ("XETH", "ETH"),
            ("XXDG", "DOGE"),
            ("XDG", "DOGE"),
            ("USDT", "USDT"),
            ("SOL", "SOL"),
            ("ZEUS", "ZEUS"),
            ("XION", "XION"),
        ] {
            assert_eq!(common_asset(raw).as_deref(), Some(common), "{raw}");
        }
        assert_eq!(wire_asset("BTC"), "XBT");
        assert_eq!(wire_asset("DOGE"), "XDG");
        assert_eq!(wire_asset("ETH"), "ETH");
        assert_eq!(guessed_altname("BTC/USD").as_deref(), Some("XBTUSD"));
        assert_eq!(guessed_altname("DOGE/EUR").as_deref(), Some("XDGEUR"));
        assert_eq!(guessed_altname("ETH/BTC").as_deref(), Some("ETHXBT"));
    }

    #[test]
    fn balance_variants_are_not_spendable_assets() {
        for variant in [
            "XBT.F", "XXBT.M", "ETH2.S", "USD.F", "USDT.B", "AAPL.T", "USD.HOLD",
        ] {
            assert_eq!(balance_asset(variant), None, "{variant}");
        }
        assert_eq!(balance_asset("XXBT").as_deref(), Some("BTC"));
        assert_eq!(balance_asset("ZUSD").as_deref(), Some("USD"));
        assert_eq!(balance_asset("KFEE").as_deref(), Some("KFEE"));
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
        let sent = order_params(&order, "XBTUSD", Some("cid-1"), false).unwrap();
        assert_eq!(get(&sent, "pair"), Some("XBTUSD"));
        assert_eq!(get(&sent, "type"), Some("buy"));
        assert_eq!(get(&sent, "ordertype"), Some("limit"));
        assert_eq!(get(&sent, "volume"), Some("0.00100"));
        assert_eq!(get(&sent, "price"), Some("90000.10"));
        assert_eq!(get(&sent, "timeinforce"), Some("IOC"));
        assert_eq!(get(&sent, "cl_ord_id"), Some("cid-1"));
        assert_eq!(get(&sent, "validate"), None);
        assert_eq!(get(&sent, "oflags"), None);
        // Good-til-cancelled is Kraken's default and is not sent; a preview is validated only.
        let gtc = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("10"),
                tif: TimeInForce::GoodTilCancelled,
                post_only: true,
            },
            Side::Sell,
        );
        let sent = order_params(&gtc, "XBTUSD", None, true).unwrap();
        assert_eq!(get(&sent, "timeinforce"), None);
        assert_eq!(get(&sent, "oflags"), Some("post"));
        assert_eq!(get(&sent, "validate"), Some("true"));
        assert_eq!(get(&sent, "cl_ord_id"), None);
    }

    #[test]
    fn market_and_stop_orders_use_krakens_types_and_two_prices() {
        let market = draft(
            OrderKind::Market {
                size: OrderSize::Base(d("0.5")),
            },
            Side::Sell,
        );
        let sent = order_params(&market, "XBTUSD", None, false).unwrap();
        assert_eq!(get(&sent, "ordertype"), Some("market"));
        assert_eq!(get(&sent, "volume"), Some("0.5"));
        assert_eq!(get(&sent, "price"), None);
        let stop = |side, direction| {
            draft(
                OrderKind::StopLimit {
                    base_size: d("1"),
                    stop_price: d("95"),
                    limit_price: d("94.5"),
                    direction,
                    tif: TimeInForce::GoodTilCancelled,
                },
                side,
            )
        };
        let sent = order_params(
            &stop(Side::Sell, StopDirection::Down),
            "XBTUSD",
            None,
            false,
        )
        .unwrap();
        assert_eq!(get(&sent, "ordertype"), Some("stop-loss-limit"));
        assert_eq!(get(&sent, "price"), Some("95"), "the trigger");
        assert_eq!(get(&sent, "price2"), Some("94.5"), "the limit");
        for (side, direction, kind) in [
            (Side::Buy, StopDirection::Up, "stop-loss-limit"),
            (Side::Sell, StopDirection::Up, "take-profit-limit"),
            (Side::Buy, StopDirection::Down, "take-profit-limit"),
        ] {
            let sent = order_params(&stop(side, direction), "XBTUSD", None, false).unwrap();
            assert_eq!(get(&sent, "ordertype"), Some(kind));
        }
    }

    #[test]
    fn what_cannot_be_sent_exactly_is_refused_before_anything_goes_out() {
        let quote_sized = draft(
            OrderKind::Market {
                size: OrderSize::Quote(d("25")),
            },
            Side::Buy,
        );
        let error = order_params(&quote_sized, "XBTUSD", None, false).unwrap_err();
        assert_eq!(error.kind, crate::error::ErrorKind::Unsupported);
        let dated = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::GoodTilDate(1),
                post_only: false,
            },
            Side::Buy,
        );
        assert!(order_params(&dated, "XBTUSD", None, false).is_err());
        let post_ioc = draft(
            OrderKind::Limit {
                base_size: d("1"),
                price: d("1"),
                tif: TimeInForce::ImmediateOrCancel,
                post_only: true,
            },
            Side::Buy,
        );
        assert_eq!(
            order_params(&post_ioc, "XBTUSD", None, false)
                .unwrap_err()
                .kind,
            crate::error::ErrorKind::Invalid
        );
    }

    fn product(pair: &str) -> ProductId {
        match pair {
            "XBTUSD" | "XXBTZUSD" => ProductId::new("BTC/USD"),
            other => ProductId::new(other),
        }
    }

    #[test]
    fn an_order_is_read_from_krakens_description() {
        let dto: OrderDto = serde_json::from_value(json!({
            "status": "open", "opentm": 1688666559.8974, "cl_ord_id": "c-1",
            "descr": {"pair": "XBTUSD", "type": "sell", "ordertype": "stop-loss-limit",
                "price": "60000.0", "price2": "59900.0"},
            "time_in_force": "GTC", "vol": "0.50000000", "vol_exec": "0.10000000",
            "cost": "6000.00000", "fee": "9.60000", "price": "60000.0", "misc": "partial",
            "oflags": "fciq"
        }))
        .unwrap();
        let order = order_from("OAAAA-BBBBB-CCCCCC", &dto, &product).unwrap();
        assert_eq!(order.id.as_str(), "OAAAA-BBBBB-CCCCCC");
        assert_eq!(order.product.as_str(), "BTC/USD");
        assert_eq!(order.order_type, OrderType::StopLimit);
        assert_eq!(order.stop_price, Some(d("60000.0")));
        assert_eq!(order.limit_price, Some(d("59900.0")));
        assert_eq!(order.stop_direction, Some(StopDirection::Down));
        assert_eq!(order.size, Some(OrderSize::Base(d("0.5"))));
        assert_eq!(order.filled_size, d("0.1"));
        assert_eq!(order.fees, d("9.6"));
        assert_eq!(order.status, OrderStatus::Open);
        assert!(order.stop_triggered, "part of it has traded");
        assert_eq!(order.created_ms, Some(1_688_666_559_897));
        assert_eq!(order.client_id.unwrap().as_str(), "c-1");
    }

    #[test]
    fn client_ids_compare_as_uuids_and_are_checked_before_sending() {
        let ours = "0f8fad5b-d9cb-469f-a165-70867728950e";
        for same in [
            "0f8fad5b-d9cb-469f-a165-70867728950e",
            "0f8fad5bd9cb469fa16570867728950e",
            "0F8FAD5B-D9CB-469F-A165-70867728950E",
        ] {
            assert!(client_id_matches(same, ours), "{same}");
        }
        assert!(!client_id_matches("", ours));
        assert!(!client_id_matches(
            "0f8fad5b-d9cb-469f-a165-70867728950f",
            ours
        ));
        assert!(client_id_matches("my-order_1", "my-order_1"));
        assert!(valid_client_id(ours));
        assert!(valid_client_id("0f8fad5bd9cb469fa16570867728950e"));
        assert!(valid_client_id("abc-123_x"));
        for bad in [
            "",
            "a b",
            "nineteen-characters",
            "x&nonce=1",
            "0f8fad5b-d9cb-469f-a165-70867728950",
        ] {
            assert!(!valid_client_id(bad), "{bad:?}");
        }
    }

    #[test]
    fn closed_means_filled_only_if_something_was_filled() {
        assert_eq!(status("closed", d("0.1")), OrderStatus::Filled);
        assert_eq!(status("closed", d("0")), OrderStatus::Cancelled);
        assert_eq!(status("canceled", d("0")), OrderStatus::Cancelled);
        assert_eq!(status("expired", d("0")), OrderStatus::Expired);
        assert_eq!(status("pending", d("0")), OrderStatus::Pending);
        assert_eq!(status("whatever", d("0")), OrderStatus::Unknown);
    }

    #[test]
    fn a_market_in_a_state_we_do_not_know_is_not_tradable() {
        let pair = |status: &str| {
            serde_json::from_value::<AssetPairDto>(json!({
                "altname": "XBTUSD", "wsname": "XBT/USD", "aclass_base": "currency",
                "base": "XXBT", "aclass_quote": "currency", "quote": "ZUSD",
                "pair_decimals": 1, "cost_decimals": 5, "lot_decimals": 8,
                "ordermin": "0.00005", "costmin": "0.5", "tick_size": "0.1", "status": status
            }))
            .unwrap()
        };
        let (spec, names) = spec_from("XXBTZUSD", &pair("online"), 7).unwrap();
        assert_eq!(spec.id.as_str(), "BTC/USD");
        assert_eq!(spec.price_increment, d("0.1"));
        assert_eq!(spec.base_increment, d("0.00000001"));
        assert_eq!(spec.base_min, d("0.00005"));
        assert_eq!(spec.quote_min, d("0.5"));
        assert_eq!(names.altname, "XBTUSD");
        assert!(names.aliases.contains(&"XXBTZUSD".to_owned()));
        assert!(names.aliases.contains(&"XBT/USD".to_owned()));
        assert_eq!(spec.restrictions.blocked_reason(), None);
        let (cancel_only, _) = spec_from("k", &pair("cancel_only"), 7).unwrap();
        assert!(cancel_only.restrictions.cancel_only);
        let (post_only, _) = spec_from("k", &pair("post_only"), 7).unwrap();
        assert!(post_only.restrictions.post_only);
        let (odd, _) = spec_from("k", &pair("quantum"), 7).unwrap();
        assert!(odd.restrictions.offline);
    }

    /// The `XXBTZUSD` entry copied from the real `GET /0/public/AssetPairs` on 2026-12-14. The whole
    /// answer (1438 pairs) was decoded then with none refused and 1421 offered. Note `fees` is an
    /// empty list there, not a schedule: the rates come from `TradeVolume`.
    #[test]
    fn a_real_asset_pair_is_read_with_its_legacy_names() {
        let real = |body: serde_json::Value| serde_json::from_value::<AssetPairDto>(body).unwrap();
        let btc = real(json!({
            "altname": "XBTUSD", "wsname": "XBT/USD", "aclass_base": "currency", "base": "XXBT",
            "aclass_quote": "currency", "quote": "ZUSD", "lot": "unit", "cost_decimals": 5,
            "pair_decimals": 1, "lot_decimals": 8, "lot_multiplier": 1,
            "leverage_buy": [2, 3, 4, 5, 6, 7, 8, 9, 10], "leverage_sell": [2, 3, 4, 5, 6, 7, 8, 9, 10],
            "fees": [], "fees_maker": [], "fee_volume_currency": "ZUSD", "margin_call": 80,
            "margin_stop": 40, "ordermin": "0.00006", "costmin": "0.5", "tick_size": "0.1",
            "status": "online", "execution_venue": "international",
            "long_position_limit": 350, "short_position_limit": 250
        }));
        let (spec, names) = spec_from("XXBTZUSD", &btc, 0).unwrap();
        assert_eq!(spec.id.as_str(), "BTC/USD");
        assert_eq!(spec.price_increment, d("0.1"));
        assert_eq!(spec.base_min, d("0.00006"));
        assert_eq!(names.altname, "XBTUSD");
    }

    #[test]
    fn a_market_with_a_missing_rule_or_another_class_is_not_offered() {
        let full = json!({
            "altname": "XBTUSD", "wsname": "XBT/USD", "aclass_base": "currency",
            "base": "XXBT", "aclass_quote": "currency", "quote": "ZUSD",
            "pair_decimals": 1, "cost_decimals": 5, "lot_decimals": 8,
            "ordermin": "0.00005", "costmin": "0.5", "tick_size": "0.1", "status": "online"
        });
        let with = |key: &str, value: serde_json::Value| {
            let mut body = full.clone();
            body[key] = value;
            serde_json::from_value::<AssetPairDto>(body).unwrap()
        };
        for dropped in [
            "tick_size",
            "ordermin",
            "costmin",
            "lot_decimals",
            "pair_decimals",
        ] {
            let mut body = full.clone();
            body.as_object_mut().unwrap().remove(dropped);
            let dto: AssetPairDto = serde_json::from_value(body).unwrap();
            assert!(spec_from("k", &dto, 0).is_none(), "{dropped}");
        }
        assert!(spec_from("k", &with("aclass_base", json!("tokenized_asset")), 0).is_none());
        assert!(
            spec_from(
                "k",
                &with("execution_venue", json!("bitnomial_exchange")),
                0
            )
            .is_none()
        );
        assert!(spec_from("k", &with("base", json!("ETH2.S")), 0).is_none());
    }
}
