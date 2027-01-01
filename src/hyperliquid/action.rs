//! What is signed and sent: an action as one tree that yields both its MessagePack bytes (which
//! are hashed and signed) and its JSON text (which is sent).
//!
//! Hyperliquid reads the JSON, encodes the action again as MessagePack and recovers the signer from
//! that. So the two must hold the same fields with the same text in the same order, or the
//! signature belongs to an address nobody knows. Making both from one tree means they cannot
//! differ. The order of the fields is the one of the exchange endpoint's reference and of the
//! official Python SDK, whose signatures the tests compare with.

use rust_decimal::Decimal;

use crate::model::types::{Side, TriggerRole};

/// A value of an action. Fields keep the order they are written in.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Node {
    Map(Vec<(&'static str, Node)>),
    List(Vec<Node>),
    Text(String),
    Number(u64),
    Flag(bool),
}

impl Node {
    pub fn text(value: impl Into<String>) -> Self {
        Self::Text(value.into())
    }

    /// The MessagePack encoding, each value in its shortest form.
    pub fn pack(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(256);
        self.pack_into(&mut out);
        out
    }

    fn pack_into(&self, out: &mut Vec<u8>) {
        match self {
            Self::Map(fields) => {
                pack_length(out, fields.len(), 0x80, 16, [None, Some(0xde), Some(0xdf)]);
                for (name, value) in fields {
                    pack_text(out, name);
                    value.pack_into(out);
                }
            }
            Self::List(items) => {
                pack_length(out, items.len(), 0x90, 16, [None, Some(0xdc), Some(0xdd)]);
                for item in items {
                    item.pack_into(out);
                }
            }
            Self::Text(text) => pack_text(out, text),
            Self::Number(value) => pack_number(out, *value),
            Self::Flag(value) => out.push(if *value { 0xc3 } else { 0xc2 }),
        }
    }

    /// The JSON text, fields in the same order.
    pub fn json(&self) -> String {
        let mut out = String::with_capacity(256);
        self.json_into(&mut out);
        out
    }

    fn json_into(&self, out: &mut String) {
        match self {
            Self::Map(fields) => {
                out.push('{');
                for (index, (name, value)) in fields.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    out.push_str(&quoted(name));
                    out.push(':');
                    value.json_into(out);
                }
                out.push('}');
            }
            Self::List(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        out.push(',');
                    }
                    item.json_into(out);
                }
                out.push(']');
            }
            Self::Text(text) => out.push_str(&quoted(text)),
            Self::Number(value) => out.push_str(&value.to_string()),
            Self::Flag(value) => out.push_str(if *value { "true" } else { "false" }),
        }
    }
}

fn quoted(text: &str) -> String {
    serde_json::Value::from(text).to_string()
}

/// A length: in one byte with `short` when below `limit`, else after the marker for 8, 16 or 32
/// bits, whichever the type has and is the smallest that holds it.
fn pack_length(
    out: &mut Vec<u8>,
    length: usize,
    short: u8,
    limit: usize,
    markers: [Option<u8>; 3],
) {
    let [eight, sixteen, thirty_two] = markers;
    if length < limit {
        out.push(short | u8::try_from(length).unwrap_or(0));
    } else if let (Some(marker), Ok(length)) = (eight, u8::try_from(length)) {
        out.extend([marker, length]);
    } else if let (Some(marker), Ok(length)) = (sixteen, u16::try_from(length)) {
        out.push(marker);
        out.extend(length.to_be_bytes());
    } else if let Some(marker) = thirty_two {
        out.push(marker);
        out.extend(u32::try_from(length).unwrap_or(u32::MAX).to_be_bytes());
    }
}

fn pack_text(out: &mut Vec<u8>, text: &str) {
    pack_length(
        out,
        text.len(),
        0xa0,
        32,
        [Some(0xd9), Some(0xda), Some(0xdb)],
    );
    out.extend(text.as_bytes());
}

fn pack_number(out: &mut Vec<u8>, value: u64) {
    if let Ok(small) = u8::try_from(value) {
        if small >= 0x80 {
            out.push(0xcc);
        }
        out.push(small);
    } else if let Ok(value) = u16::try_from(value) {
        out.push(0xcd);
        out.extend(value.to_be_bytes());
    } else if let Ok(value) = u32::try_from(value) {
        out.push(0xce);
        out.extend(value.to_be_bytes());
    } else {
        out.push(0xcf);
        out.extend(value.to_be_bytes());
    }
}

/// How long an order may rest, in Hyperliquid's words.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Tif {
    /// Good until cancelled.
    Gtc,
    /// Immediate or cancel.
    Ioc,
    /// Add liquidity only: post only.
    Alo,
}

impl Tif {
    fn text(self) -> &'static str {
        match self {
            Self::Gtc => "Gtc",
            Self::Ioc => "Ioc",
            Self::Alo => "Alo",
        }
    }
}

/// When an order trades.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Working {
    /// At once or while it rests.
    Limit(Tif),
    /// Once the mark price reaches `price`: it then trades at once, no worse than the order's own
    /// price.
    Trigger { price: Decimal, role: TriggerRole },
}

/// One order.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OrderTerms {
    /// Hyperliquid's number for the market.
    pub asset: u64,
    pub side: Side,
    pub price: Decimal,
    pub size: Decimal,
    /// It may only make a position smaller. For perpetuals; a spot order has nothing to reduce.
    pub reduce_only: bool,
    pub working: Working,
    /// The client order id as Hyperliquid writes it (`0x` and 32 hex digits).
    pub cloid: String,
}

/// A price or size as it must be signed: no trailing zeros, no exponent.
pub fn number(value: Decimal) -> String {
    value.normalize().to_string()
}

fn working(working: &Working) -> (&'static str, Node) {
    match working {
        Working::Limit(tif) => ("limit", Node::Map(vec![("tif", Node::text(tif.text()))])),
        Working::Trigger { price, role } => (
            "trigger",
            Node::Map(vec![
                ("isMarket", Node::Flag(true)),
                ("triggerPx", Node::Text(number(*price))),
                (
                    "tpsl",
                    Node::text(match role {
                        TriggerRole::StopLoss => "sl",
                        TriggerRole::TakeProfit => "tp",
                    }),
                ),
            ]),
        ),
    }
}

/// The action that sets a market's leverage and margin mode, for the open position too.
pub fn update_leverage(asset: u64, is_cross: bool, leverage: u32) -> Node {
    Node::Map(vec![
        ("type", Node::text("updateLeverage")),
        ("asset", Node::Number(asset)),
        ("isCross", Node::Flag(is_cross)),
        ("leverage", Node::Number(u64::from(leverage))),
    ])
}

/// The action that places one order.
pub fn place(order: &OrderTerms) -> Node {
    Node::Map(vec![
        ("type", Node::text("order")),
        (
            "orders",
            Node::List(vec![Node::Map(vec![
                ("a", Node::Number(order.asset)),
                ("b", Node::Flag(order.side == Side::Buy)),
                ("p", Node::Text(number(order.price))),
                ("s", Node::Text(number(order.size))),
                ("r", Node::Flag(order.reduce_only)),
                ("t", Node::Map(vec![working(&order.working)])),
                ("c", Node::text(&order.cloid)),
            ])]),
        ),
        ("grouping", Node::text("na")),
    ])
}

/// The action that cancels orders, each named by its market's number and its own.
pub fn cancel(orders: &[(u64, u64)]) -> Node {
    Node::Map(vec![
        ("type", Node::text("cancel")),
        (
            "cancels",
            Node::List(
                orders
                    .iter()
                    .map(|(asset, order)| {
                        Node::Map(vec![
                            ("a", Node::Number(*asset)),
                            ("o", Node::Number(*order)),
                        ])
                    })
                    .collect(),
            ),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    pub(super) fn order() -> OrderTerms {
        OrderTerms {
            asset: 10_107,
            side: Side::Buy,
            price: "63.6110".parse().unwrap(),
            size: "1.25".parse().unwrap(),
            reduce_only: false,
            working: Working::Limit(Tif::Alo),
            cloid: "0x0123456789abcdef0123456789abcdef".to_owned(),
        }
    }

    /// The bytes Python's `msgpack` makes of the same order.
    #[test]
    fn an_order_packs_as_the_reference_does() {
        assert_eq!(
            hex(&place(&order()).pack()),
            "83a474797065a56f72646572a66f72646572739187a161cd277ba162c3a170a636332e363131a173a4312e\
             3235a172c2a17481a56c696d697481a3746966a3416c6fa163d92230783031323334353637383961626364\
             656630313233343536373839616263646566a867726f7570696e67a26e61"
        );
    }

    #[test]
    fn the_json_sent_has_the_same_fields_in_the_same_order() {
        assert_eq!(
            place(&order()).json(),
            r#"{"type":"order","orders":[{"a":10107,"b":true,"p":"63.611","s":"1.25","r":false,"t":{"limit":{"tif":"Alo"}},"c":"0x0123456789abcdef0123456789abcdef"}],"grouping":"na"}"#
        );
        assert_eq!(
            cancel(&[(10_107, 645_329_477_169), (10_000, 7)]).json(),
            r#"{"type":"cancel","cancels":[{"a":10107,"o":645329477169},{"a":10000,"o":7}]}"#
        );
        assert_eq!(Node::text("a\"b\n").json(), r#""a\"b\n""#);
    }

    /// The bytes Python's `msgpack` makes of the SDK's own wire form of these.
    #[test]
    fn a_stop_loss_and_a_change_of_leverage_pack_as_the_reference_does() {
        let stop = OrderTerms {
            asset: 3,
            side: Side::Sell,
            price: "76500.0".parse().unwrap(),
            size: "0.0125".parse().unwrap(),
            reduce_only: true,
            working: Working::Trigger {
                price: "85000.0".parse().unwrap(),
                role: TriggerRole::StopLoss,
            },
            ..order()
        };
        assert_eq!(
            hex(&place(&stop).pack()),
            "83a474797065a56f72646572a66f72646572739187a16103a162c2a170a53736353030a173a6302e30313235\
             a172c3a17481a77472696767657283a869734d61726b6574c3a9747269676765725078a53835303030a4\
             7470736ca2736ca163d92230783031323334353637383961626364656630313233343536373839616263\
             646566a867726f7570696e67a26e61"
        );
        assert_eq!(
            hex(&update_leverage(3, true, 20).pack()),
            "84a474797065ae7570646174654c65766572616765a5617373657403a7697343726f7373c3a86c65766572\
             61676514"
        );
        assert_eq!(
            update_leverage(110_000, false, 3).json(),
            r#"{"type":"updateLeverage","asset":110000,"isCross":false,"leverage":3}"#
        );
    }

    #[test]
    fn numbers_take_their_shortest_form() {
        for (value, bytes) in [
            (0, "00"),
            (127, "7f"),
            (128, "cc80"),
            (255, "ccff"),
            (256, "cd0100"),
            (65_535, "cdffff"),
            (65_536, "ce00010000"),
            (4_294_967_295, "ceffffffff"),
            (4_294_967_296, "cf0000000100000000"),
        ] {
            assert_eq!(hex(&Node::Number(value).pack()), bytes, "{value}");
        }
    }

    #[test]
    fn long_texts_and_lists_say_their_length() {
        assert_eq!(Node::text("a".repeat(31)).pack()[0], 0xbf);
        assert_eq!(Node::text("a".repeat(32)).pack()[..2], [0xd9, 32]);
        assert_eq!(Node::text("a".repeat(256)).pack()[..3], [0xda, 1, 0]);
        let list = |n| Node::List(vec![Node::Flag(true); n]).pack();
        assert_eq!(list(15)[0], 0x9f);
        assert_eq!(list(16)[..3], [0xdc, 0, 16]);
        assert_eq!(list(200)[..3], [0xdc, 0, 200]);
    }

    #[test]
    fn a_number_is_signed_without_trailing_zeros_or_an_exponent() {
        for (value, text) in [
            ("1.0", "1"),
            ("100", "100"),
            ("0.00001000", "0.00001"),
            ("63.6110", "63.611"),
            ("90000.00", "90000"),
        ] {
            assert_eq!(number(value.parse().unwrap()), text);
        }
    }
}
