//! The fake OKX exchange against plain `ureq` and `tungstenite` clients, with the requests signed by
//! a helper of its own (not the fake's, not the adapter's), so a mistake in any one is caught by the
//! others.

use std::net::TcpStream;
use std::time::{Duration, Instant};

use ring::hmac;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tungstenite::stream::MaybeTlsStream;
use tungstenite::{Message, WebSocket};

use super::*;
use crate::testing::conformance::Exchange as _;

const WAIT: Duration = Duration::from_secs(2);

fn dec(text: &str) -> Decimal {
    text.parse().expect("a decimal")
}

/// Base64 HMAC-SHA256, written again here on purpose.
fn sig(secret: &str, message: &str) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, secret.as_bytes());
    base64::engine::general_purpose::STANDARD.encode(hmac::sign(&key, message.as_bytes()).as_ref())
}

fn iso(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{:03}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        ms.rem_euclid(1000)
    )
}

fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
    let end = Instant::now() + WAIT;
    while Instant::now() < end {
        if ready() {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

struct Resp {
    status: u16,
    body: String,
    headers: Vec<(String, String)>,
}

impl Resp {
    fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap_or_else(|e| panic!("json: {e}: {}", self.body))
    }

    fn code(&self) -> String {
        self.json()["code"].as_str().unwrap_or_default().to_owned()
    }

    fn data(&self) -> Vec<Value> {
        self.json()["data"].as_array().cloned().unwrap_or_default()
    }

    fn row(&self) -> Value {
        self.data().into_iter().next().expect("a data row")
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// The `sCode` of a write.
    fn s_code(&self) -> String {
        self.row()["sCode"].as_str().unwrap_or_default().to_owned()
    }
}

/// A client of the fake. `skew` is how far its clock is ahead of the fake's.
struct Api {
    agent: ureq::Agent,
    base: String,
    skew: i64,
}

type Headers = Vec<(String, String)>;

impl Api {
    fn new(exchange: &OkxExchange) -> Self {
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build();
        Self {
            agent: ureq::Agent::new_with_config(config),
            base: exchange.rest.url().to_owned(),
            skew: 0,
        }
    }

    fn now(&self) -> i64 {
        SystemClock.now_ms() + self.skew
    }

    /// The four headers for a request, signed by the helper.
    fn headers(&self, method: &str, target: &str, body: &str) -> Headers {
        self.headers_at(&iso(self.now()), method, target, body)
    }

    fn headers_at(&self, timestamp: &str, method: &str, target: &str, body: &str) -> Headers {
        vec![
            ("OK-ACCESS-KEY".to_owned(), API_KEY.to_owned()),
            (
                "OK-ACCESS-SIGN".to_owned(),
                sig(SECRET_KEY, &format!("{timestamp}{method}{target}{body}")),
            ),
            ("OK-ACCESS-TIMESTAMP".to_owned(), timestamp.to_owned()),
            ("OK-ACCESS-PASSPHRASE".to_owned(), PASSPHRASE.to_owned()),
        ]
    }

    fn raw(&self, method: &str, target: &str, body: &str, headers: &[(String, String)]) -> Resp {
        let url = format!("{}{target}", self.base);
        let result = if method == "POST" {
            let mut request = self.agent.post(&url);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            request.send(body)
        } else {
            let mut request = self.agent.get(&url);
            for (name, value) in headers {
                request = request.header(name, value);
            }
            request.call()
        };
        let mut response = result.expect("an HTTP answer");
        Resp {
            status: response.status().as_u16(),
            headers: response
                .headers()
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_owned()))
                .collect(),
            body: response.body_mut().read_to_string().expect("a body"),
        }
    }

    fn public(&self, target: &str) -> Resp {
        self.raw("GET", target, "", &[])
    }

    fn get(&self, target: &str) -> Resp {
        let headers = self.headers("GET", target, "");
        self.raw("GET", target, "", &headers)
    }

    fn post_headers(&self, path: &str, body: &str) -> Headers {
        let mut headers = self.headers("POST", path, body);
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
        headers
    }

    fn post(&self, path: &str, body: &Value) -> Resp {
        let body = body.to_string();
        self.raw("POST", path, &body, &self.post_headers(path, &body))
    }

    fn place(&self, body: &Value) -> Resp {
        self.post("/api/v5/trade/order", body)
    }

    /// Places a good-til-cancelled buy of 0.001 BTC at `px`, with a client id.
    fn limit_buy(&self, cl_ord_id: &str, px: &str) -> String {
        let reply = self.place(
            &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
            "ordType": "limit", "sz": "0.001", "px": px, "clOrdId": cl_ord_id}),
        );
        assert_eq!(reply.s_code(), "0", "{}", reply.body);
        reply.row()["ordId"].as_str().unwrap().to_owned()
    }

    fn order(&self, ord_id: &str) -> Value {
        let reply = self.get(&format!(
            "/api/v5/trade/order?instId=BTC-USDT&ordId={ord_id}"
        ));
        assert_eq!(reply.code(), "0", "{}", reply.body);
        reply.row()
    }

    fn cancel(&self, ord_id: &str) -> Resp {
        self.post(
            "/api/v5/trade/cancel-order",
            &json!({"instId": "BTC-USDT", "ordId": ord_id}),
        )
    }

    fn amend(&self, body: &Value) -> Resp {
        self.post("/api/v5/trade/amend-order", body)
    }
}

fn ids(rows: &[Value], key: &str) -> Vec<String> {
    rows.iter()
        .map(|r| r[key].as_str().unwrap().to_owned())
        .collect()
}

fn text_of<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value[key].as_str()
}

// ---- WebSocket client --------------------------------------------------------------------------

struct Ws {
    socket: WebSocket<MaybeTlsStream<TcpStream>>,
}

impl Ws {
    fn connect(exchange: &OkxExchange) -> Self {
        let (mut socket, _) = tungstenite::connect(exchange.stream.url.as_str()).expect("connect");
        if let MaybeTlsStream::Plain(stream) = socket.get_mut() {
            stream
                .set_read_timeout(Some(Duration::from_millis(25)))
                .unwrap();
        }
        Self { socket }
    }

    fn send(&mut self, text: &str) {
        self.socket.send(Message::text(text)).expect("send");
    }

    fn next(&mut self, wait: Duration) -> Option<Message> {
        let end = Instant::now() + wait;
        while Instant::now() < end {
            match self.socket.read() {
                Ok(message) => return Some(message),
                Err(tungstenite::Error::Io(e))
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return None,
            }
        }
        None
    }

    fn text(&mut self, wait: Duration) -> Option<String> {
        match self.next(wait)? {
            Message::Text(text) => Some(text.as_str().to_owned()),
            other => panic!("expected text, got {other:?}"),
        }
    }

    fn json(&mut self, wait: Duration) -> Option<Value> {
        self.text(wait)
            .map(|t| serde_json::from_str(&t).expect("json"))
    }

    /// The next JSON frame that is a push on `channel`.
    fn push(&mut self, channel: &str) -> Value {
        let end = Instant::now() + WAIT;
        while Instant::now() < end {
            if let Some(value) = self.json(Duration::from_millis(100))
                && value["arg"]["channel"] == channel
            {
                return value;
            }
        }
        panic!("no push on {channel}");
    }

    /// The first row of the next `orders` push.
    fn order_row(&mut self) -> Value {
        self.push("orders")["data"][0].clone()
    }

    /// Reads until the server closes; the close code and reason.
    fn closed(&mut self, wait: Duration) -> Option<(u16, String)> {
        let end = Instant::now() + wait;
        while Instant::now() < end {
            if let Some(Message::Close(Some(frame))) = self.next(Duration::from_millis(100)) {
                return Some((u16::from(frame.code), frame.reason.to_string()));
            }
        }
        None
    }

    fn login_frame(timestamp: &str, secret: &str, passphrase: &str, key: &str) -> String {
        json!({"op": "login", "args": [{"apiKey": key, "passphrase": passphrase,
            "timestamp": timestamp,
            "sign": sig(secret, &format!("{timestamp}GET/users/self/verify"))}]})
        .to_string()
    }

    fn login(&mut self) -> Value {
        let timestamp = (SystemClock.now_ms() / 1000).to_string();
        self.send(&Self::login_frame(
            &timestamp, SECRET_KEY, PASSPHRASE, API_KEY,
        ));
        let reply = self.json(WAIT).expect("a login answer");
        assert_eq!(reply["event"], "login", "{reply}");
        reply
    }

    fn subscribe_both(&mut self) {
        self.send(r#"{"id":"1","op":"subscribe","args":[{"channel":"orders","instType":"SPOT"}]}"#);
        let ack = self.json(WAIT).unwrap();
        assert_eq!(ack["event"], "subscribe", "{ack}");
        assert_eq!(ack["id"], "1");
        assert_eq!(ack["arg"]["channel"], "orders");
        self.send(r#"{"id":"2","op":"subscribe","args":[{"channel":"account"}]}"#);
        let ack = self.json(WAIT).unwrap();
        assert_eq!(ack["event"], "subscribe", "{ack}");
        let snapshot = self.json(WAIT).unwrap();
        assert_eq!(snapshot["arg"]["channel"], "account");
        assert_eq!(snapshot["eventType"], "snapshot");
    }

    fn logged_in_both(exchange: &OkxExchange) -> Self {
        let mut ws = Self::connect(exchange);
        ws.login();
        ws.subscribe_both();
        ws
    }
}

// ---- Public endpoints --------------------------------------------------------------------------

#[test]
fn public_time_is_the_exchange_clock_in_milliseconds_and_follows_a_skew() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let reply = api.public("/api/v5/public/time");
    assert_eq!((reply.status, reply.code().as_str()), (200, "0"));
    let ts: i64 = reply.row()["ts"].as_str().unwrap().parse().unwrap();
    assert!((ts - SystemClock.now_ms()).abs() < 2000);
    exchange.rest.with_state(|s| s.clock_skew_ms = 120_000);
    let ts: i64 = api.public("/api/v5/public/time").row()["ts"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((ts - SystemClock.now_ms() - 120_000).abs() < 2000);
}

#[test]
fn instruments_list_the_markets_with_their_increments() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let all = api.public("/api/v5/public/instruments?instType=SPOT");
    let rows = all.data();
    assert!(rows.len() >= 5);
    let by_id = |id: &str| rows.iter().find(|r| r["instId"] == id).cloned().unwrap();
    let btc = by_id("BTC-USDT");
    assert_eq!(
        (
            text_of(&btc, "tickSz"),
            text_of(&btc, "lotSz"),
            text_of(&btc, "minSz")
        ),
        (Some("0.1"), Some("0.00000001"), Some("0.00001"))
    );
    assert_eq!(btc["state"], "live");
    assert_eq!(btc["instType"], "SPOT");
    let pepe = by_id("PEPE-USDT");
    assert_eq!(
        (text_of(&pepe, "lotSz"), text_of(&pepe, "minSz")),
        (Some("1"), Some("100000"))
    );
    assert!(rows.iter().any(|r| r["state"] != "live"), "one is not live");

    let one = api.public("/api/v5/public/instruments?instType=SPOT&instId=ETH-USDT");
    assert_eq!(one.data().len(), 1);
    assert_eq!(one.row()["instId"], "ETH-USDT");
    // Unknown parameters are ignored.
    let extra = api.public("/api/v5/public/instruments?instType=SPOT&nope=1");
    assert_eq!(extra.data().len(), rows.len());

    let missing = api.public("/api/v5/public/instruments");
    assert_eq!(missing.status, 400);
    assert_eq!(missing.json()["code"], "50014");
    assert_eq!(
        missing.json()["msg"],
        "Parameter instType can not be empty."
    );
    let bad = api.public("/api/v5/public/instruments?instType=BAD");
    assert_eq!((bad.status, bad.code().as_str()), (400, "51000"));
    let unknown = api.public("/api/v5/public/instruments?instType=SPOT&instId=NOPE-USDT");
    assert_eq!((unknown.status, unknown.code().as_str()), (200, "51001"));
    let swap = api.public("/api/v5/public/instruments?instType=SWAP");
    assert_eq!(swap.data().len(), 0);
}

#[test]
fn ticker_and_tickers_follow_the_mock_ticker() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let ticker = api.public("/api/v5/market/ticker?instId=BTC-USDT").row();
    assert_eq!(ticker["bidPx"], "89999.9");
    assert_eq!(ticker["askPx"], "90000.1");
    assert_eq!(ticker["last"], "90000");
    assert!(ticker["ts"].as_str().unwrap().parse::<i64>().unwrap() > 1_700_000_000_000);
    let missing = api.public("/api/v5/market/ticker");
    assert_eq!((missing.status, missing.code().as_str()), (400, "50014"));
    let unknown = api.public("/api/v5/market/ticker?instId=NOPE-USDT");
    assert_eq!((unknown.status, unknown.code().as_str()), (200, "51001"));
    assert!(
        api.public("/api/v5/market/tickers?instType=SPOT")
            .data()
            .len()
            >= 5
    );
    exchange
        .rest
        .set_ticker("BTC-USDT", Ticker::new("91000", "90999.5", "91000.5", "1"));
    let moved = api.public("/api/v5/market/ticker?instId=BTC-USDT").row();
    assert_eq!(
        (text_of(&moved, "bidPx"), text_of(&moved, "askPx")),
        (Some("90999.5"), Some("91000.5"))
    );
}

#[test]
fn unknown_paths_are_html_and_the_wrong_method_is_405() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let page = api.public("/api/v5/nope/nope");
    assert_eq!(page.status, 200);
    assert!(
        page.header("content-type")
            .unwrap()
            .starts_with("text/html")
    );
    let wrong = api.raw("POST", "/api/v5/public/time", "{}", &[]);
    assert_eq!(wrong.status, 405);
    assert_eq!(wrong.json()["code"], "50115");
}

// ---- Authentication ----------------------------------------------------------------------------

fn expect_auth_error(reply: &Resp, status: u16, code: &str) {
    assert_eq!(
        (reply.status, reply.code().as_str()),
        (status, code),
        "{}",
        reply.body
    );
    assert!(
        reply.json().get("data").is_none(),
        "auth errors have no data field: {}",
        reply.body
    );
}

#[test]
fn a_signed_request_is_accepted_and_the_four_headers_are_required_in_order() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let target = "/api/v5/account/config";
    assert_eq!(api.get(target).code(), "0");

    let all = api.headers("GET", target, "");
    let without =
        |name: &str| -> Headers { all.iter().filter(|(k, _)| k != name).cloned().collect() };
    for (name, code) in [
        ("OK-ACCESS-KEY", "50103"),
        ("OK-ACCESS-PASSPHRASE", "50104"),
        ("OK-ACCESS-SIGN", "50106"),
        ("OK-ACCESS-TIMESTAMP", "50107"),
    ] {
        let reply = api.raw("GET", target, "", &without(name));
        expect_auth_error(&reply, 401, code);
        assert_eq!(
            reply.json()["msg"],
            format!("Request header {name} can not be empty.")
        );
    }
    expect_auth_error(&api.raw("GET", target, "", &[]), 401, "50103");
}

#[test]
fn timestamps_are_checked_for_format_then_for_the_thirty_second_window() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let target = "/api/v5/account/config";
    let now = SystemClock.now_ms();
    let at = |timestamp: &str| {
        let headers = api.headers_at(timestamp, "GET", target, "");
        api.raw("GET", target, "", &headers)
    };
    // Accepted: with milliseconds, and without.
    assert_eq!(at(&iso(now)).code(), "0");
    assert_eq!(at(&format!("{}Z", &iso(now)[..19])).code(), "0");
    // Refused as malformed.
    for bad in [
        (now / 1000).to_string(),
        iso(now).replace('Z', "456Z"),
        iso(now).replace('Z', "+00:00"),
        iso(now).replace('Z', "z"),
        iso(now).replace('T', " "),
    ] {
        let reply = at(&bad);
        expect_auth_error(&reply, 401, "50112");
        assert_eq!(reply.json()["msg"], "Invalid OK-ACCESS-TIMESTAMP", "{bad}");
    }
    // An epoch in milliseconds is read, and found wrong.
    expect_auth_error(&at(&now.to_string()), 401, "50102");
    // The window: 29 s either way is fine, 31 s is not.
    for skew in [-29_000, 29_000] {
        let mut off = Api::new(&exchange);
        off.skew = skew;
        assert_eq!(off.get(target).code(), "0", "{skew}");
    }
    for skew in [-31_000, 31_000] {
        let mut off = Api::new(&exchange);
        off.skew = skew;
        let reply = off.get(target);
        expect_auth_error(&reply, 401, "50102");
        assert_eq!(reply.json()["msg"], "Timestamp request expired");
    }
    // The window is the exchange's clock, which a test can move.
    exchange.rest.with_state(|s| s.clock_skew_ms = 120_000);
    expect_auth_error(&api.get(target), 401, "50102");
    let mut synced = Api::new(&exchange);
    synced.skew = 120_000;
    assert_eq!(synced.get(target).code(), "0");
}

#[test]
fn key_signature_and_passphrase_are_each_checked() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let target = "/api/v5/account/balance";
    let timestamp = iso(SystemClock.now_ms());
    let headers = api.headers_at(&timestamp, "GET", target, "");
    let with = |name: &str, value: &str| -> Headers {
        let mut copy = headers.clone();
        copy.iter_mut().find(|(k, _)| k == name).unwrap().1 = value.to_owned();
        copy
    };
    let reply = api.raw(
        "GET",
        target,
        "",
        &with("OK-ACCESS-KEY", "00000000-0000-0000-0000-000000000000"),
    );
    expect_auth_error(&reply, 401, "50119");
    assert_eq!(reply.json()["msg"], "API key doesn't exist");
    let reply = api.raw("GET", target, "", &with("OK-ACCESS-PASSPHRASE", "wrong"));
    expect_auth_error(&reply, 401, "50105");
    let reply = api.raw("GET", target, "", &with("OK-ACCESS-SIGN", "AAAA"));
    expect_auth_error(&reply, 401, "50113");
    // A wrong secret is a wrong signature.
    let forged = sig("not-the-secret", &format!("{timestamp}GET{target}"));
    let reply = api.raw("GET", target, "", &with("OK-ACCESS-SIGN", &forged));
    expect_auth_error(&reply, 401, "50113");
    // The signature covers the query as sent, and the method.
    let signed_for_other = api.headers("GET", "/api/v5/account/balance?ccy=BTC", "");
    let reply = api.raw(
        "GET",
        "/api/v5/account/balance?ccy=ETH",
        "",
        &signed_for_other,
    );
    expect_auth_error(&reply, 401, "50113");
    let signed_as_post = api.headers("POST", target, "");
    expect_auth_error(&api.raw("GET", target, "", &signed_as_post), 401, "50113");
}

#[test]
fn a_post_is_signed_over_its_body_and_needs_a_json_content_type() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let path = "/api/v5/trade/order";
    let body = json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy", "ordType": "limit",
        "sz": "0.001", "px": "90000.0"})
    .to_string();
    // Signed over another body.
    let headers = api.post_headers(path, "{}");
    expect_auth_error(&api.raw("POST", path, &body, &headers), 401, "50113");
    // Not JSON: refused before anything else, even before the headers are looked at.
    let mut headers = api.headers("POST", path, &body);
    headers.push(("Content-Type".to_owned(), "text/plain".to_owned()));
    let reply = api.raw("POST", path, &body, &headers);
    expect_auth_error(&reply, 400, "50006");
    assert_eq!(
        reply.json()["msg"],
        "Invalid Content-Type, please use the application/json format"
    );
    expect_auth_error(&api.raw("POST", path, &body, &[]), 400, "50006");
    assert_eq!(
        exchange.rest.posts_to_create(),
        3,
        "every POST to the order endpoint is counted"
    );
    // Right.
    let headers = api.post_headers(path, &body);
    assert_eq!(api.raw("POST", path, &body, &headers).s_code(), "0");
}

#[test]
fn a_revoked_key_and_a_blocked_address_have_their_own_answers() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    exchange.rest.with_state(|s| s.ip_blocked = true);
    let reply = api.get("/api/v5/account/config");
    expect_auth_error(&reply, 401, "50110");
    assert!(reply.json()["msg"].as_str().unwrap().contains("IP"));
    exchange.rest.with_state(|s| s.ip_blocked = false);
    assert_eq!(api.get("/api/v5/account/config").code(), "0");
    exchange.revoke_key();
    expect_auth_error(&api.get("/api/v5/account/config"), 401, "50119");
    expect_auth_error(&api.post("/api/v5/trade/order", &json!({})), 401, "50119");
    // Public data stays public.
    assert_eq!(api.public("/api/v5/public/time").code(), "0");
}

#[test]
fn the_rate_limit_is_a_429_with_the_short_body_and_no_retry_after() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    exchange.rate_limit_next(2);
    // Public requests do not use it up.
    assert_eq!(api.public("/api/v5/public/time").code(), "0");
    for _ in 0..2 {
        let reply = api.get("/api/v5/account/config");
        assert_eq!(reply.status, 429);
        assert_eq!(reply.body, r#"{"code":"50011","msg":"Too Many Requests"}"#);
        assert!(reply.header("retry-after").is_none());
        assert!(reply.header("x-ratelimit-remaining").is_none());
    }
    assert_eq!(api.get("/api/v5/account/config").code(), "0");
    // A limited order is counted as sent, and not created.
    exchange.rate_limit_next(1);
    let reply = api.place(&json!({"instId": "BTC-USDT"}));
    assert_eq!(reply.status, 429);
    assert_eq!(exchange.order_posts(), 1);
    assert_eq!(exchange.orders_created(), 0);
}

#[test]
fn faults_answer_the_next_request_and_do_nothing() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    exchange
        .rest
        .with_state(|s| s.fault_for_next_write = Some(Fault::Status(503)));
    assert_eq!(api.place(&json!({"instId": "BTC-USDT"})).status, 503);
    exchange.rest.with_state(|s| {
        s.fault_for_next_write = Some(Fault::SCode("51149".into(), "Order timed out".into()));
    });
    let reply = api.place(&json!({"instId": "BTC-USDT", "clOrdId": "abc"}));
    assert_eq!(
        (reply.code().as_str(), reply.s_code().as_str()),
        ("1", "51149")
    );
    assert_eq!(reply.row()["clOrdId"], "abc");
    exchange.rest.with_state(|s| {
        s.fault_for_next_request = Some(Fault::Error("50026".into(), "System error".into()));
    });
    let reply = api.get("/api/v5/account/balance");
    assert_eq!((reply.status, reply.code().as_str()), (200, "50026"));
    assert_eq!(api.get("/api/v5/account/balance").code(), "0");
    assert_eq!(exchange.orders_created(), 0);
}

// ---- Account -----------------------------------------------------------------------------------

#[test]
fn account_config_reports_a_stable_uid_and_a_configurable_permission() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let config = api.get("/api/v5/account/config").row();
    assert_eq!(config["uid"], uid_of(API_KEY).as_str());
    assert_eq!(config["uid"].as_str().unwrap().len(), 18);
    assert_eq!(config["mainUid"], config["uid"]);
    assert_eq!(config["perm"], "read_only,trade");
    assert_eq!(config["acctLv"], "1");
    // Stable across fakes, different for another key.
    let other = OkxExchange::start();
    assert_eq!(
        Api::new(&other).get("/api/v5/account/config").row()["uid"],
        config["uid"]
    );
    assert_ne!(uid_of("another-key"), uid_of(API_KEY));
    assert_eq!(exchange.account().as_str(), uid_of(API_KEY));

    exchange.rest.with_state(|s| {
        s.perm = "read_only".to_owned();
        s.acct_lv = 3;
    });
    let config = api.get("/api/v5/account/config").row();
    assert_eq!(
        (text_of(&config, "perm"), text_of(&config, "acctLv")),
        (Some("read_only"), Some("3"))
    );
}

#[test]
fn balance_lists_the_held_currencies_and_what_orders_freeze() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let reply = api.get("/api/v5/account/balance");
    let details = reply.row()["details"].as_array().cloned().unwrap();
    let usdt = details.iter().find(|r| r["ccy"] == "USDT").unwrap();
    assert_eq!(usdt["cashBal"], "10000");
    assert_eq!(usdt["availBal"], "10000");
    assert_eq!(usdt["frozenBal"], "0");
    assert!(
        details.iter().all(|r| r["ccy"] != "SOL"),
        "zero balances are not listed"
    );
    api.limit_buy("a1", "90000.0");
    let usdt = api.get("/api/v5/account/balance?ccy=USDT").row()["details"][0].clone();
    assert_eq!(usdt["cashBal"], "10000");
    assert_eq!(usdt["availBal"], "9910");
    assert_eq!(usdt["frozenBal"], "90");
    assert_eq!(usdt["ordFrozen"], "90");
    let only = api.get("/api/v5/account/balance?ccy=BTC,ETH");
    assert_eq!(
        ids(only.row()["details"].as_array().unwrap(), "ccy"),
        ["BTC", "ETH"]
    );
}

#[test]
fn trade_fee_needs_an_instrument_type_and_is_negative() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let missing = api.get("/api/v5/account/trade-fee");
    assert_eq!((missing.status, missing.code().as_str()), (400, "50014"));
    let fee = api.get("/api/v5/account/trade-fee?instType=SPOT").row();
    // The top-level rates are OKX's deprecated ones and the fake leaves them empty; the group's
    // are the schedule.
    let group = &fee["feeGroup"][0];
    assert_eq!(
        (text_of(group, "maker"), text_of(group, "taker")),
        (Some("-0.0008"), Some("-0.001"))
    );
    assert_eq!(fee["instType"], "SPOT");
    let unknown = api.get("/api/v5/account/trade-fee?instType=SPOT&instId=NOPE-USDT");
    assert_eq!(unknown.code(), "51001");
}

// ---- Placing -----------------------------------------------------------------------------------

#[test]
fn a_limit_order_is_placed_and_read_back_in_every_list() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let reply = api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
        "ordType": "limit", "sz": "0.001", "px": "90000.0", "clOrdId": "Mine1", "tag": "t1"}),
    );
    assert_eq!((reply.status, reply.code().as_str()), (200, "0"));
    let row = reply.row();
    assert_eq!(
        (text_of(&row, "sCode"), text_of(&row, "sMsg")),
        (Some("0"), Some(""))
    );
    assert_eq!(row["clOrdId"], "Mine1");
    let ord_id = row["ordId"].as_str().unwrap().to_owned();
    assert_eq!(ord_id.len(), 18);
    assert!(ord_id.bytes().all(|c| c.is_ascii_digit()));
    assert!(row["ts"].as_str().unwrap().parse::<i64>().unwrap() > 0);
    assert!(reply.json()["inTime"].is_string());

    let order = api.order(&ord_id);
    assert_eq!(order["state"], "live");
    assert_eq!(
        (text_of(&order, "px"), text_of(&order, "sz")),
        (Some("90000.0"), Some("0.001"))
    );
    assert_eq!(order["accFillSz"], "0");
    assert_eq!(
        order["avgPx"], "",
        "REST has no average price before a trade"
    );
    assert_eq!(
        (text_of(&order, "fee"), text_of(&order, "tgtCcy")),
        (Some("0"), Some(""))
    );
    assert_eq!(
        (
            text_of(&order, "tdMode"),
            text_of(&order, "side"),
            text_of(&order, "ordType")
        ),
        (Some("cash"), Some("buy"), Some("limit"))
    );
    assert_eq!(
        (
            text_of(&order, "instType"),
            text_of(&order, "tradeQuoteCcy")
        ),
        (Some("SPOT"), Some("USDT"))
    );

    // By client order id too.
    let by_client = api
        .get("/api/v5/trade/order?instId=BTC-USDT&clOrdId=Mine1")
        .row();
    assert_eq!(by_client["ordId"], ord_id.as_str());
    let pending = api.get("/api/v5/trade/orders-pending?instType=SPOT");
    assert_eq!(ids(&pending.data(), "ordId"), [ord_id.as_str()]);
    let count = |query: &str| {
        api.get(&format!("/api/v5/trade/orders-{query}"))
            .data()
            .len()
    };
    assert_eq!(count("pending"), 1);
    assert_eq!(count("pending?instId=ETH-USDT"), 0);
    assert_eq!(count("pending?ordType=market,post_only"), 0);
    assert_eq!(count("pending?ordType=limit&state=live"), 1);
    assert_eq!(count("history?instType=SPOT"), 0);
    let missing = api.get("/api/v5/trade/orders-history");
    assert_eq!((missing.status, missing.code().as_str()), (400, "50014"));
    let missing = api.get("/api/v5/trade/orders-history-archive");
    assert_eq!(missing.code(), "50014");

    // Lookups that miss.
    let unknown = api.get("/api/v5/trade/order?instId=BTC-USDT&ordId=123");
    assert_eq!((unknown.status, unknown.code().as_str()), (200, "51603"));
    assert_eq!(api.get("/api/v5/trade/order?ordId=1").code(), "50014");
    assert_eq!(
        api.get("/api/v5/trade/order?instId=BTC-USDT").code(),
        "51003"
    );
    assert_eq!(
        api.get("/api/v5/trade/order?instId=NOPE-USDT&ordId=1")
            .code(),
        "51001"
    );
}

#[test]
fn an_order_the_exchange_refuses_has_a_failed_envelope_and_no_order_id() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let base = json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy", "ordType": "limit",
        "sz": "0.001", "px": "90000.0"});
    let with = |key: &str, value: Value| {
        let mut body = base.clone();
        body[key] = value;
        body
    };
    let refused = |body: &Value, code: &str| {
        let reply = api.place(body);
        assert_eq!(
            (reply.status, reply.code().as_str()),
            (200, "1"),
            "{}",
            reply.body
        );
        assert_eq!(reply.s_code(), code, "{}", reply.body);
        assert_eq!(reply.row()["ordId"], "");
        assert!(!reply.row()["sMsg"].as_str().unwrap().is_empty());
    };
    refused(&with("instId", json!("NOPE-USDT")), "51001");
    refused(&with("sz", json!("0.000001")), "51020"); // below minSz 0.00001
    refused(&with("sz", json!("0.000010001")), "51121"); // not a multiple of lotSz
    refused(&with("px", json!("90000.05")), "51150"); // not a multiple of tickSz
    refused(&with("sz", json!("100")), "51008"); // 9,000,000 USDT is more than the account has
    refused(&with("tdMode", json!("cross")), "51010");
    refused(&with("clOrdId", json!("has-dash")), "51000");
    refused(&with("clOrdId", json!("x".repeat(33))), "51000");
    refused(&with("side", json!("hold")), "51000");
    refused(&with("ordType", json!("optimal_limit_ioc")), "51000");
    refused(&with("instId", json!("SHIB-USDT")), "51022");
    let mut no_px = base.clone();
    no_px.as_object_mut().unwrap().remove("px");
    refused(&no_px, "51204");
    let mut no_sz = base.clone();
    no_sz.as_object_mut().unwrap().remove("sz");
    refused(&no_sz, "51000");
    // Numbers are not strings.
    refused(&with("sz", json!(0.001)), "51000");
    assert_eq!(exchange.orders_created(), 0);

    // Other whole-coin markets: lot 1, minimum 100000.
    let pepe = |sz: &str| {
        api.place(
            &json!({"instId": "PEPE-USDT", "tdMode": "cash", "side": "buy",
            "ordType": "limit", "sz": sz, "px": "0.0000035000"}),
        )
    };
    assert_eq!(pepe("50000").s_code(), "51020");
    assert_eq!(pepe("100000.5").s_code(), "51121");
    assert_eq!(pepe("100000").s_code(), "0");

    // Body problems come before any order.
    let headers = api.post_headers("/api/v5/trade/order", "");
    let empty = api.raw("POST", "/api/v5/trade/order", "", &headers);
    assert_eq!((empty.status, empty.code().as_str()), (400, "50000"));
    let headers = api.post_headers("/api/v5/trade/order", "{oops");
    let broken = api.raw("POST", "/api/v5/trade/order", "{oops", &headers);
    assert_eq!((broken.status, broken.code().as_str()), (400, "50002"));
}

#[test]
fn a_client_id_is_unique_among_pending_orders_only() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let first = api.limit_buy("Same1", "90000.0");
    let body = json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy", "ordType": "limit",
        "sz": "0.001", "px": "90000.0", "clOrdId": "Same1"});
    let second = api.place(&body);
    assert_eq!(
        (second.code().as_str(), second.s_code().as_str()),
        ("1", "51016")
    );
    assert_eq!(exchange.orders_created(), 1);
    api.cancel(&first);
    let again = api.place(&body);
    assert_eq!(again.s_code(), "0", "a finished order's id may be reused");
    // The latest order is the one a lookup by client id returns.
    let found = api
        .get("/api/v5/trade/order?instId=BTC-USDT&clOrdId=Same1")
        .row();
    assert_eq!(found["ordId"], again.row()["ordId"]);
    assert_eq!(found["state"], "live");
    assert_ne!(first, again.row()["ordId"].as_str().unwrap());
}

#[test]
fn the_order_type_follows_the_account_level_and_the_key_permission() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    exchange.rest.with_state(|s| s.acct_lv = 3);
    let body = |mode: &str| {
        json!({"instId": "BTC-USDT", "tdMode": mode, "side": "buy", "ordType": "limit",
            "sz": "0.001", "px": "90000.0"})
    };
    assert_eq!(api.place(&body("cash")).s_code(), "51010");
    assert_eq!(api.place(&body("cross")).s_code(), "0");
    exchange
        .rest
        .with_state(|s| s.perm = "read_only".to_owned());
    let reply = api.place(&body("cross"));
    assert_eq!((reply.status, reply.code().as_str()), (200, "50120"));
    // Reading still works, cancelling and amending do not.
    assert_eq!(
        api.get("/api/v5/trade/orders-pending?instType=SPOT")
            .data()
            .len(),
        1
    );
    let ord_id = exchange.order_ids()[0].clone();
    assert_eq!(api.cancel(&ord_id).code(), "50120");
    let amend = api.amend(&json!({"instId": "BTC-USDT", "ordId": ord_id, "newPx": "89000"}));
    assert_eq!(amend.code(), "50120");
    assert_eq!(exchange.orders_created(), 1);
}

#[test]
fn a_market_buy_spends_quote_by_default_and_pays_its_fee_in_base() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let reply = api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
        "ordType": "market", "sz": "100"}),
    );
    assert_eq!(reply.s_code(), "0", "{}", reply.body);
    let order = api.order(reply.row()["ordId"].as_str().unwrap());
    assert_eq!(order["tgtCcy"], "quote_ccy");
    assert_eq!(
        (
            text_of(&order, "state"),
            text_of(&order, "sz"),
            text_of(&order, "px")
        ),
        (Some("filled"), Some("100"), Some(""))
    );
    let base = dec(order["accFillSz"].as_str().unwrap());
    assert_eq!(
        base,
        dec("0.00111110"),
        "100 / 90000.1 down to the lot size"
    );
    assert_eq!(order["avgPx"], "90000.1");
    assert_eq!(order["feeCcy"], "BTC");
    let fee = dec(order["fee"].as_str().unwrap());
    assert!(fee < Decimal::ZERO);
    assert_eq!(
        fee,
        -(base * dec("0.001")).round_dp(8),
        "the taker rate on what was received"
    );
    let fills = api.get("/api/v5/trade/fills?instType=SPOT").data();
    assert_eq!(fills.len(), 1);
    assert_eq!(
        (
            text_of(&fills[0], "execType"),
            text_of(&fills[0], "feeCcy"),
            text_of(&fills[0], "subType")
        ),
        (Some("T"), Some("BTC"), Some("1"))
    );
    assert_eq!(fills[0]["feeRate"], "-0.001");
    assert_eq!(fills[0]["tradeId"], order["tradeId"]);
    let (btc, usdt) = exchange
        .rest
        .with_state(|s| (s.cash("BTC"), s.cash("USDT")));
    assert_eq!(
        btc,
        dec("0.6") + base + fee,
        "the fee comes out of what was bought"
    );
    assert_eq!(usdt, dec("10000") - base * dec("90000.1"));
    // It cannot be amended.
    let amend = api.amend(&json!({"instId": "BTC-USDT", "ordId": order["ordId"], "newSz": "200"}));
    assert_eq!(amend.s_code(), "51503", "filled orders are finished");
}

#[test]
fn market_sells_pay_in_quote_tgt_ccy_is_honoured_and_short_funds_shrink_or_refuse() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let market = |side: &str, sz: &str, extra: Value| {
        let mut body = json!({"instId": "BTC-USDT", "tdMode": "cash", "side": side,
            "ordType": "market", "sz": sz});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        api.place(&body)
    };
    let sell = market("sell", "0.1", json!({}));
    let order = api.order(sell.row()["ordId"].as_str().unwrap());
    assert_eq!(
        (
            text_of(&order, "tgtCcy"),
            text_of(&order, "accFillSz"),
            text_of(&order, "avgPx")
        ),
        (Some("base_ccy"), Some("0.1"), Some("89999.9"))
    );
    assert_eq!(order["feeCcy"], "USDT");
    assert_eq!(
        dec(order["fee"].as_str().unwrap()),
        dec("-8.99999"),
        "0.1% of 8999.99 USDT"
    );
    // A buy sized in base.
    let buy = market("buy", "0.002", json!({"tgtCcy": "base_ccy"}));
    let order = api.order(buy.row()["ordId"].as_str().unwrap());
    assert_eq!(
        (
            text_of(&order, "tgtCcy"),
            text_of(&order, "accFillSz"),
            text_of(&order, "sz")
        ),
        (Some("base_ccy"), Some("0.002"), Some("0.002"))
    );
    // A sell sized in quote.
    let sell = market("sell", "900", json!({"tgtCcy": "quote_ccy"}));
    let order = api.order(sell.row()["ordId"].as_str().unwrap());
    assert_eq!(
        order["accFillSz"], "0.01000001",
        "900 / 89999.9 down to the lot size"
    );
    // What the account lacks: refused with banAmend, shrunk without.
    exchange.rest.set_balance("USDT", "50");
    let strict = market("buy", "100", json!({"banAmend": true}));
    assert_eq!(
        (strict.code().as_str(), strict.s_code().as_str()),
        ("1", "51008")
    );
    let shrunk = market("buy", "100", json!({}));
    assert_eq!(shrunk.s_code(), "0");
    let order = api.order(shrunk.row()["ordId"].as_str().unwrap());
    assert_eq!(
        order["sz"], "50",
        "the size shrank to what the account holds"
    );
    exchange.rest.set_balance("USDT", "0");
    assert_eq!(market("buy", "100", json!({})).s_code(), "51008");
}

#[test]
fn post_only_ioc_and_fok_end_as_the_specification_says() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    exchange.rest.set_balance("USDT", "1000000");
    let place = |ord_type: &str, side: &str, sz: &str, px: &str| {
        let reply = api.place(
            &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": side,
            "ordType": ord_type, "sz": sz, "px": px}),
        );
        assert_eq!(reply.s_code(), "0", "{}", reply.body);
        api.order(reply.row()["ordId"].as_str().unwrap())
    };
    let outcome = |order: &Value| {
        (
            order["state"].as_str().unwrap().to_owned(),
            order["cancelSource"].as_str().unwrap().to_owned(),
            order["accFillSz"].as_str().unwrap().to_owned(),
        )
    };
    let owned = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());
    // A post-only that would cross is accepted, then cancelled with source 31.
    let crossed = place("post_only", "buy", "0.001", "90000.1");
    assert_eq!(outcome(&crossed), owned("canceled", "31", "0"));
    let resting = place("post_only", "buy", "0.001", "90000.0");
    assert_eq!(outcome(&resting), owned("live", "", "0"));
    // IOC: the part the ticker shows (2.5 BTC at the ask) trades, the rest is cancelled with 14.
    let ioc = place("ioc", "buy", "3", "90000.1");
    assert_eq!(outcome(&ioc), owned("canceled", "14", "2.5"));
    assert_eq!(ioc["avgPx"], "90000.1");
    let ioc_miss = place("ioc", "buy", "0.001", "89000.0");
    assert_eq!(outcome(&ioc_miss), owned("canceled", "14", "0"));
    // FOK: all or nothing.
    let fok_big = place("fok", "buy", "3", "90000.1");
    assert_eq!(outcome(&fok_big), owned("canceled", "13", "0"));
    let fok = place("fok", "buy", "1", "90000.1");
    assert_eq!(outcome(&fok), owned("filled", "", "1"));
    // A limit that crosses fills at once as a taker; a sell crossing the bid too.
    let taker = place("limit", "buy", "0.5", "90010.0");
    assert_eq!(
        (text_of(&taker, "state"), text_of(&taker, "avgPx")),
        (Some("filled"), Some("90000.1"))
    );
    let sell = place("limit", "sell", "0.5", "89990.0");
    assert_eq!(
        (
            text_of(&sell, "state"),
            text_of(&sell, "avgPx"),
            text_of(&sell, "feeCcy")
        ),
        (Some("filled"), Some("89999.9"), Some("USDT"))
    );
}

// ---- Lifecycle, REST and WebSocket together ----------------------------------------------------

#[test]
fn place_partial_fill_fill_gives_the_same_rows_to_rest_and_the_stream() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let ord_id = api.limit_buy("Life1", "90000.0");
    assert!(
        ws.json(Duration::from_millis(150)).is_none(),
        "nothing is pushed for a creation unless asked to"
    );

    exchange.change_order(&ord_id, "OPEN", "0.0004", true);
    let push = ws.push("orders");
    assert_eq!(push["arg"]["instType"], "SPOT");
    assert_eq!(push["arg"]["instId"], "BTC-USDT");
    assert_eq!(push["arg"]["uid"], uid_of(API_KEY).as_str());
    let ws_row = push["data"][0].clone();
    let rest_row = api.order(&ord_id);
    assert_eq!(ws_row["state"], "partially_filled");
    for key in [
        "ordId",
        "clOrdId",
        "state",
        "accFillSz",
        "avgPx",
        "fee",
        "feeCcy",
        "px",
        "sz",
        "cTime",
        "side",
        "ordType",
    ] {
        assert_eq!(ws_row[key], rest_row[key], "{key}");
    }
    assert_eq!(ws_row["accFillSz"], "0.0004");
    assert_eq!(ws_row["avgPx"], "90000");
    // This update's trade, the same as REST's last one.
    assert_eq!(
        (
            text_of(&ws_row, "fillSz"),
            text_of(&ws_row, "fillPx"),
            text_of(&ws_row, "execType")
        ),
        (Some("0.0004"), Some("90000"), Some("M"))
    );
    assert_eq!(ws_row["tradeId"], rest_row["tradeId"]);
    assert_eq!(ws_row["fillFee"], "-0.00000032");
    assert_eq!(ws_row["fillFeeCcy"], "BTC");
    assert_eq!(ws_row["reqId"], "");
    assert_eq!(ws_row["amendResult"], "");
    assert_eq!(ws_row["cancelSource"], "");
    // The account moved with it.
    let account = ws.push("account");
    assert_eq!(account["eventType"], "event_update");
    let details = account["data"][0]["details"].as_array().unwrap().clone();
    let usdt = details.iter().find(|d| d["ccy"] == "USDT").unwrap();
    let btc = details.iter().find(|d| d["ccy"] == "BTC").unwrap();
    assert_eq!(usdt["cashBal"], "9964", "10000 - 0.0004 * 90000");
    assert_eq!(usdt["frozenBal"], "54", "0.0006 * 90000 still held");
    assert_eq!(btc["cashBal"], "0.60039968");
    let balance = api.get("/api/v5/account/balance?ccy=USDT,BTC").row();
    let rest_usdt = balance["details"]
        .as_array()
        .unwrap()
        .iter()
        .find(|d| d["ccy"] == "USDT")
        .unwrap()
        .clone();
    assert_eq!(rest_usdt["cashBal"], "9964");

    // The rest of it.
    exchange.change_order(&ord_id, "FILLED", "0.001", true);
    let ws_row = ws.order_row();
    let rest_row = api.order(&ord_id);
    assert_eq!(ws_row["state"], "filled");
    assert_eq!(
        (text_of(&ws_row, "fillSz"), text_of(&ws_row, "accFillSz")),
        (Some("0.0006"), Some("0.001"))
    );
    assert_eq!(ws_row["fee"], "-0.0000008");
    for key in ["state", "accFillSz", "avgPx", "fee", "tradeId"] {
        assert_eq!(ws_row[key], rest_row[key], "{key}");
    }
    let fills = api
        .get(&format!("/api/v5/trade/fills?instType=SPOT&ordId={ord_id}"))
        .data();
    assert_eq!(fills.len(), 2);
    assert_eq!(fills[0]["tradeId"], ws_row["tradeId"], "newest first");
    let total: Decimal = fills
        .iter()
        .map(|f| dec(f["fillSz"].as_str().unwrap()))
        .sum();
    assert_eq!(total, dec("0.001"));
    let fees: Decimal = fills.iter().map(|f| dec(f["fee"].as_str().unwrap())).sum();
    assert_eq!(fees, dec(rest_row["fee"].as_str().unwrap()));
    assert_eq!(fills[0]["clOrdId"], "Life1");
    let count = |query: &str| {
        api.get(&format!("/api/v5/trade/orders-{query}"))
            .data()
            .len()
    };
    assert_eq!(count("pending?instType=SPOT"), 0);
    assert_eq!(count("history?instType=SPOT"), 1);
    assert_eq!(count("history-archive?instType=SPOT"), 1);
    // Nothing frozen any more.
    let balance = api.get("/api/v5/account/balance?ccy=USDT");
    assert_eq!(balance.row()["details"][0]["frozenBal"], "0");
}

#[test]
fn a_change_that_is_not_announced_shows_in_rest_only() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let ord_id = api.limit_buy("Quiet", "90000.0");
    exchange.change_order(&ord_id, "FILLED", "0.001", false);
    assert!(ws.json(Duration::from_millis(200)).is_none());
    assert_eq!(api.order(&ord_id)["state"], "filled");
    // Cancelling a filled order is refused as finished (51400), and by the switch for any.
    assert_eq!(api.cancel(&ord_id).s_code(), "51400");
    exchange.cancel_will_fail_because_filled();
    let other = api.limit_buy("Other", "90000.0");
    assert_eq!(api.cancel(&other).s_code(), "51400");
}

#[test]
fn duplicates_and_stale_events_repeat_the_trade_ids_they_belong_to() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let ord_id = api.limit_buy("Dup", "90000.0");
    exchange.change_order(&ord_id, "OPEN", "0.0004", true);
    let first = ws.order_row();
    exchange.announce_again(&ord_id, "OPEN", "0.0004");
    let again = ws.order_row();
    assert_eq!(again["tradeId"], first["tradeId"]);
    assert_eq!(again["accFillSz"], "0.0004");
    exchange.announce_again(&ord_id, "OPEN", "0.0001");
    let stale = ws.order_row();
    assert_eq!(
        (
            text_of(&stale, "accFillSz"),
            text_of(&stale, "tradeId"),
            text_of(&stale, "fillSz")
        ),
        (Some("0.0001"), Some(""), Some("0"))
    );
    // REST is untouched by what the stream repeats.
    assert_eq!(api.order(&ord_id)["accFillSz"], "0.0004");
}

#[test]
fn cancel_is_requested_then_visible_and_a_second_cancel_is_51400() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let ord_id = api.limit_buy("Cx1", "90000.0");
    let reply = api.cancel(&ord_id);
    assert_eq!((reply.code().as_str(), reply.s_code().as_str()), ("0", "0"));
    assert_eq!(reply.row()["ordId"], ord_id.as_str());
    assert_eq!(reply.row()["clOrdId"], "Cx1");
    assert!(
        ws.json(Duration::from_millis(150)).is_none(),
        "the suite announces the cancel itself"
    );
    let order = api.order(&ord_id);
    assert_eq!(
        (text_of(&order, "state"), text_of(&order, "cancelSource")),
        (Some("canceled"), Some("1"))
    );
    assert_eq!(order["cancelSourceReason"], "Cancelled by user");
    let again = api.cancel(&ord_id);
    assert_eq!(
        (again.status, again.code().as_str(), again.s_code().as_str()),
        (200, "1", "51400")
    );
    // Announced by the exchange.
    exchange.change_order(&ord_id, "CANCELLED", "0", true);
    let row = ws.order_row();
    assert_eq!(
        (
            text_of(&row, "state"),
            text_of(&row, "cancelSource"),
            text_of(&row, "avgPx")
        ),
        (Some("canceled"), Some("1"), Some("0"))
    );
    // Unknown, or no id at all.
    let unknown = api.post(
        "/api/v5/trade/cancel-order",
        &json!({"instId": "BTC-USDT", "ordId": "1"}),
    );
    assert_eq!(unknown.s_code(), "51400");
    let neither = api.post("/api/v5/trade/cancel-order", &json!({"instId": "BTC-USDT"}));
    assert_eq!(neither.s_code(), "51407");
    let no_inst = api.post("/api/v5/trade/cancel-order", &json!({"ordId": ord_id}));
    assert_eq!(no_inst.s_code(), "51000");
    // By client id.
    api.limit_buy("Cx2", "90000.0");
    let by_client = api.post(
        "/api/v5/trade/cancel-order",
        &json!({"instId": "BTC-USDT", "clOrdId": "Cx2"}),
    );
    assert_eq!(by_client.s_code(), "0");
}

#[test]
fn creations_and_cancels_can_be_pushed_by_the_exchange_itself() {
    let exchange = OkxExchange::start_pushing();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let ord_id = api.limit_buy("Px1", "90000.0");
    let live = ws.order_row();
    assert_eq!(
        (text_of(&live, "state"), text_of(&live, "ordId")),
        (Some("live"), Some(ord_id.as_str()))
    );
    assert_eq!(live["avgPx"], "0");
    api.cancel(&ord_id);
    let row = ws.order_row();
    assert_eq!(
        (text_of(&row, "state"), text_of(&row, "cancelSource")),
        (Some("canceled"), Some("1"))
    );
    // A post-only that crosses is cancelled by the engine with source 31.
    let reply = api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
        "ordType": "post_only", "sz": "0.001", "px": "90000.1"}),
    );
    assert_eq!(reply.s_code(), "0");
    assert_eq!(ws.order_row()["state"], "live");
    let row = ws.order_row();
    assert_eq!(
        (text_of(&row, "state"), text_of(&row, "cancelSource")),
        (Some("canceled"), Some("31"))
    );
}

#[test]
fn engine_events_are_pushed_without_being_asked_for() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
        "ordType": "post_only", "sz": "0.001", "px": "90000.1"}),
    );
    let row = ws.order_row();
    assert_eq!(
        (text_of(&row, "state"), text_of(&row, "cancelSource")),
        (Some("canceled"), Some("31"))
    );
}

#[test]
fn market_orders_push_their_trade_or_the_quirk_of_the_specification() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let buy = || {
        api.place(
            &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
            "ordType": "market", "sz": "100"}),
        )
    };
    buy();
    let row = ws.order_row();
    assert_eq!(row["state"], "filled");
    assert!(!row["tradeId"].as_str().unwrap().is_empty());
    assert_eq!(row["execType"], "T");
    exchange
        .rest
        .with_state(|s| s.market_push_without_trade = true);
    buy();
    let row = ws.order_row();
    assert_eq!(
        (
            text_of(&row, "state"),
            text_of(&row, "tradeId"),
            text_of(&row, "fillSz")
        ),
        (Some("filled"), Some(""), Some("0"))
    );
    assert!(
        dec(row["accFillSz"].as_str().unwrap()) > Decimal::ZERO,
        "the totals are in accFillSz"
    );
}

#[test]
fn moving_the_ticker_through_a_resting_order_fills_it_as_a_maker() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let ord_id = api.limit_buy("Rest", "90000.0");
    exchange
        .rest
        .set_ticker("BTC-USDT", Ticker::new("89990", "89989.9", "89990.1", "5"));
    let row = ws.order_row();
    assert_eq!(
        (
            text_of(&row, "state"),
            text_of(&row, "fillPx"),
            text_of(&row, "execType")
        ),
        (Some("filled"), Some("90000"), Some("M"))
    );
    let rest = api.order(&ord_id);
    assert_eq!(
        (text_of(&rest, "state"), text_of(&rest, "avgPx")),
        (Some("filled"), Some("90000"))
    );
    // A sell resting above the market fills when the bid reaches it.
    let sell = api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "sell",
        "ordType": "limit", "sz": "0.01", "px": "90500.0"}),
    );
    assert_eq!(sell.s_code(), "0");
    exchange
        .rest
        .set_ticker("BTC-USDT", Ticker::new("90500", "90500.0", "90500.1", "5"));
    let row = ws.order_row();
    assert_eq!(
        (
            text_of(&row, "side"),
            text_of(&row, "state"),
            text_of(&row, "fillFeeCcy")
        ),
        (Some("sell"), Some("filled"), Some("USDT"))
    );
}

#[test]
fn amend_changes_the_order_in_place_and_the_outcome_comes_on_the_stream() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let ord_id = api.limit_buy("Am1", "90000.0");
    exchange.change_order(&ord_id, "OPEN", "0.0003", true);
    ws.order_row();
    let reply = api.amend(
        &json!({"instId": "BTC-USDT", "ordId": ord_id, "newSz": "0.002",
        "newPx": "89000.0", "reqId": "Req1"}),
    );
    assert_eq!((reply.code().as_str(), reply.s_code().as_str()), ("0", "0"));
    assert_eq!(
        reply.row()["ordId"],
        ord_id.as_str(),
        "in place: the id does not change"
    );
    assert_eq!(reply.row()["reqId"], "Req1");
    let row = ws.order_row();
    assert_eq!(
        (
            text_of(&row, "reqId"),
            text_of(&row, "amendResult"),
            text_of(&row, "code")
        ),
        (Some("Req1"), Some("0"), Some("0"))
    );
    assert_eq!(
        (
            text_of(&row, "sz"),
            text_of(&row, "px"),
            text_of(&row, "state")
        ),
        (Some("0.002"), Some("89000.0"), Some("partially_filled"))
    );
    assert_eq!(row["amendSource"], "1");
    assert_eq!(row["accFillSz"], "0.0003");
    let order = api.order(&ord_id);
    assert_eq!(
        (text_of(&order, "sz"), text_of(&order, "px")),
        (Some("0.002"), Some("89000.0"))
    );
    assert_eq!(
        api.get("/api/v5/trade/orders-pending?instType=SPOT")
            .data()
            .len(),
        1
    );
    // `newSz` is the new total: at or below what traded, the order is done.
    let done = api.amend(&json!({"instId": "BTC-USDT", "clOrdId": "Am1", "newSz": "0.0003"}));
    assert_eq!(done.s_code(), "0");
    assert_eq!(api.order(&ord_id)["state"], "filled");
    let late = api.amend(&json!({"instId": "BTC-USDT", "ordId": ord_id, "newPx": "89500"}));
    assert_eq!(late.s_code(), "51503");
}

#[test]
fn amend_refusals_and_a_later_failure() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::logged_in_both(&exchange);
    let ord_id = api.limit_buy("Am2", "90000.0");
    let code = |body: Value| api.amend(&body).s_code();
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": ord_id})),
        "51500"
    );
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "newPx": "89000"})),
        "51003"
    );
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": "1", "newPx": "89000"})),
        "51603"
    );
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": ord_id, "newPx": "89000.05"})),
        "51150"
    );
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": ord_id, "newSz": "0.000001"})),
        "51020"
    );
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": ord_id, "newSz": "100"})),
        "51502"
    );
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": ord_id, "newPx": "89000", "reqId": "no-dash"})),
        "51000"
    );
    assert_eq!(api.order(&ord_id)["px"], "90000.0", "nothing changed");
    // Accepted, then refused later: sCode 0, and the stream says no.
    exchange.rest.with_state(|s| {
        s.amend_fails_later = Some(("51511".into(), "Not possible".into()));
    });
    let accepted = api
        .amend(&json!({"instId": "BTC-USDT", "ordId": ord_id, "newPx": "89000", "reqId": "Late1"}));
    assert_eq!(accepted.s_code(), "0");
    let row = ws.order_row();
    assert_eq!(
        (
            text_of(&row, "reqId"),
            text_of(&row, "amendResult"),
            text_of(&row, "code"),
            text_of(&row, "state")
        ),
        (Some("Late1"), Some("-1"), Some("51511"), Some("live"))
    );
    assert_eq!(api.order(&ord_id)["px"], "90000.0");
    // With cxlOnFail the order is cancelled and the result is 1.
    exchange.rest.with_state(|s| {
        s.amend_fails_later = Some(("51511".into(), "Not possible".into()));
    });
    api.amend(
        &json!({"instId": "BTC-USDT", "ordId": ord_id, "newPx": "89000",
        "reqId": "Late2", "cxlOnFail": true}),
    );
    let row = ws.order_row();
    assert_eq!(
        (text_of(&row, "amendResult"), text_of(&row, "state")),
        (Some("1"), Some("canceled"))
    );
    // Market orders and post-only prices.
    let market = api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
        "ordType": "market", "sz": "10"}),
    );
    let market_id = market.row()["ordId"].clone();
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": market_id, "newSz": "20"})),
        "51503"
    );
    let post = api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
        "ordType": "post_only", "sz": "0.001", "px": "90000.0"}),
    );
    let post_id = post.row()["ordId"].clone();
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": post_id, "newPx": "90000.1"})),
        "51511"
    );
    // A limit amended through the ticker trades at once.
    let limit = api.limit_buy("Am3", "89000.0");
    assert_eq!(
        code(json!({"instId": "BTC-USDT", "ordId": limit, "newPx": "90010.0"})),
        "0"
    );
    assert_eq!(api.order(&limit)["state"], "filled");
}

// ---- Lists and pages ---------------------------------------------------------------------------

#[test]
fn order_history_pages_newest_first_by_order_id() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut placed = Vec::new();
    for n in 0..5 {
        let id = api.limit_buy(&format!("H{n}"), "90000.0");
        api.cancel(&id);
        placed.push(id);
    }
    let base_time = SystemClock.now_ms() - 2 * 86_400_000;
    exchange.rest.with_state(|s| {
        for (n, order) in s.orders.iter_mut().enumerate() {
            order.c_time = base_time + i64::try_from(n).unwrap() * 1000;
        }
    });
    let newest_first: Vec<String> = placed.iter().rev().cloned().collect();
    let page = |query: &str| {
        ids(
            &api.get(&format!(
                "/api/v5/trade/orders-history?instType=SPOT{query}"
            ))
            .data(),
            "ordId",
        )
    };
    assert_eq!(page(""), newest_first);
    assert_eq!(page("&limit=2"), newest_first[..2]);
    assert_eq!(
        page(&format!("&limit=2&after={}", newest_first[1])),
        newest_first[2..4]
    );
    assert_eq!(
        page(&format!("&limit=2&after={}", newest_first[3])),
        newest_first[4..]
    );
    assert!(page(&format!("&after={}", newest_first[4])).is_empty());
    // `before`: what is newer, the closest first.
    assert_eq!(
        page(&format!("&limit=2&before={}", newest_first[4])),
        newest_first[2..4]
    );
    assert!(page(&format!("&before={}", newest_first[0])).is_empty());
    assert_eq!(
        page("&limit=1000").len(),
        5,
        "the limit is capped, not refused"
    );
    assert_eq!(
        api.get("/api/v5/trade/orders-history?instType=SPOT&limit=0")
            .status,
        400
    );
    assert_eq!(
        api.get("/api/v5/trade/orders-history?instType=SPOT&after=abc")
            .code(),
        "51000"
    );
    // State, type and market filters, and the other instrument types.
    assert_eq!(page("&state=filled").len(), 0);
    assert_eq!(page("&state=canceled").len(), 5);
    assert_eq!(page("&ordType=market").len(), 0);
    assert_eq!(page("&instId=ETH-USDT").len(), 0);
    let swap = api.get("/api/v5/trade/orders-history?instType=SWAP");
    assert_eq!(swap.data().len(), 0);
    let bad = api.get("/api/v5/trade/orders-history?instType=NOPE");
    assert_eq!(bad.code(), "51000");
    // begin and end bound the creation time.
    let (low, high) = (base_time, base_time + 4000);
    assert_eq!(page(&format!("&begin={}", high + 1)).len(), 0);
    assert_eq!(page(&format!("&begin={low}&end={high}")).len(), 5);
    assert_eq!(
        page(&format!("&begin={}&end={}", low + 1000, low + 2000)).len(),
        2
    );
    assert_eq!(page(&format!("&end={}", low - 1)).len(), 0);
}

#[test]
fn history_windows_and_the_two_hour_rule() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let old = api.limit_buy("Old", "90000.0");
    let forgotten = api.limit_buy("Gone", "90000.0");
    let filled = api.limit_buy("Kept", "90000.0");
    api.cancel(&old);
    api.cancel(&forgotten);
    exchange.change_order(&filled, "FILLED", "0.001", false);
    let now = SystemClock.now_ms();
    exchange.rest.with_state(|s| {
        for order in &mut s.orders {
            if order.ord_id == old {
                // Placed and ended 30 days ago, but it traded: the archive's, not the week's.
                order.c_time = now - 30 * 86_400_000;
                order.u_time = now - 30 * 86_400_000 + 5;
                order.acc_fill_sz = dec("0.0001");
            }
            if order.ord_id == forgotten {
                order.u_time = now - 3 * 3_600_000;
            }
        }
    });
    let week = ids(
        &api.get("/api/v5/trade/orders-history?instType=SPOT").data(),
        "ordId",
    );
    assert_eq!(
        week,
        [filled.as_str()],
        "a cancelled order that never traded is gone after two hours"
    );
    let archive = ids(
        &api.get("/api/v5/trade/orders-history-archive?instType=SPOT")
            .data(),
        "ordId",
    );
    assert_eq!(archive, [filled.as_str(), old.as_str()]);
    let gone = api.get(&format!(
        "/api/v5/trade/order?instId=BTC-USDT&ordId={forgotten}"
    ));
    assert_eq!(gone.code(), "51603");
    assert_eq!(api.order(&filled)["state"], "filled");
    assert_eq!(api.order(&old)["state"], "canceled");
}

#[test]
fn fills_page_by_bill_id_and_the_two_endpoints_differ_in_what_they_require() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let ord_id = api.limit_buy("F1", "90000.0");
    for (status, filled) in [
        ("OPEN", "0.0001"),
        ("OPEN", "0.0003"),
        ("OPEN", "0.0006"),
        ("FILLED", "0.001"),
    ] {
        exchange.change_order(&ord_id, status, filled, false);
    }
    let all = api.get("/api/v5/trade/fills");
    assert_eq!(all.code(), "0", "instType is optional here");
    let rows = all.data();
    assert_eq!(rows.len(), 4);
    let sizes: Vec<&str> = rows.iter().map(|r| r["fillSz"].as_str().unwrap()).collect();
    assert_eq!(
        sizes,
        ["0.0004", "0.0003", "0.0002", "0.0001"],
        "newest first"
    );
    let bills = ids(&rows, "billId");
    assert!(bills.iter().all(|b| b.len() == 18));
    let page = |path: &str, query: &str| {
        ids(
            &api.get(&format!("{path}?instType=SPOT{query}")).data(),
            "billId",
        )
    };
    assert_eq!(page("/api/v5/trade/fills", "&limit=3"), bills[..3]);
    assert_eq!(
        page(
            "/api/v5/trade/fills",
            &format!("&limit=3&after={}", bills[2])
        ),
        bills[3..]
    );
    assert_eq!(
        page(
            "/api/v5/trade/fills-history",
            &format!("&limit=2&after={}", bills[0])
        ),
        bills[1..3]
    );
    assert_eq!(
        page("/api/v5/trade/fills", &format!("&before={}", bills[3])),
        bills[..3]
    );
    let history = api.get("/api/v5/trade/fills-history");
    assert_eq!((history.status, history.code().as_str()), (400, "50014"));
    let first = &rows[3];
    assert_eq!(first["subType"], "1");
    assert_eq!(first["instId"], "BTC-USDT");
    assert_eq!(first["tradeId"].as_str().unwrap().len(), 9);
    assert_ne!(
        first["tradeId"], first["billId"],
        "the cursor is the billId, not the tradeId"
    );
    // begin and end bound the time.
    let time = |row: &Value| row["ts"].as_str().unwrap().parse::<i64>().unwrap();
    let latest = time(&rows[0]);
    let after_all = api.get(&format!("/api/v5/trade/fills?begin={}", latest + 1));
    assert_eq!(after_all.data().len(), 0);
    let before_all = api.get(&format!("/api/v5/trade/fills?end={}", time(&rows[3]) - 1));
    assert_eq!(before_all.data().len(), 0);
    // Three days for the short one, three months for the long one.
    exchange
        .rest
        .with_state(|s| s.fills[0].time_ms -= 5 * 86_400_000);
    assert_eq!(api.get("/api/v5/trade/fills").data().len(), 3);
    let long = api.get("/api/v5/trade/fills-history?instType=SPOT");
    assert_eq!(long.data().len(), 4);
    exchange
        .rest
        .with_state(|s| s.fills[0].time_ms -= 100 * 86_400_000);
    let long = api.get("/api/v5/trade/fills-history?instType=SPOT");
    assert_eq!(long.data().len(), 3);
}

// ---- WebSocket ---------------------------------------------------------------------------------

#[test]
fn login_succeeds_with_a_seconds_timestamp_and_answers_a_connection_id() {
    let exchange = OkxExchange::start();
    let mut ws = Ws::connect(&exchange);
    let reply = ws.login();
    assert_eq!(
        (text_of(&reply, "code"), text_of(&reply, "msg")),
        (Some("0"), Some(""))
    );
    assert!(!reply["connId"].as_str().unwrap().is_empty());
    assert_eq!(exchange.stream.connections(), 1);
    assert_eq!(exchange.rest.with_state(|s| s.hub.logged_in()), 1);
    // A second login on the same socket is refused and the socket stays.
    let timestamp = (SystemClock.now_ms() / 1000).to_string();
    ws.send(&Ws::login_frame(
        &timestamp, SECRET_KEY, PASSPHRASE, API_KEY,
    ));
    assert_eq!(ws.json(WAIT).unwrap()["code"], "60031");
    ws.send("ping");
    assert_eq!(ws.text(WAIT).as_deref(), Some("pong"));
}

#[test]
fn every_failed_login_is_an_error_then_close_4001() {
    let exchange = OkxExchange::start();
    let now_s = SystemClock.now_ms() / 1000;
    let cases: Vec<(String, &str, &str)> = vec![
        (
            Ws::login_frame(
                &now_s.to_string(),
                SECRET_KEY,
                PASSPHRASE,
                "00000000-0000-0000-0000-000000000000",
            ),
            "60032",
            "unknown key",
        ),
        (
            Ws::login_frame(&now_s.to_string(), "not-the-secret", PASSPHRASE, API_KEY),
            "60007",
            "wrong secret",
        ),
        (
            Ws::login_frame(&now_s.to_string(), SECRET_KEY, "wrong", API_KEY),
            "60024",
            "wrong passphrase",
        ),
        (
            Ws::login_frame(&(now_s - 40).to_string(), SECRET_KEY, PASSPHRASE, API_KEY),
            "60006",
            "expired",
        ),
        (
            Ws::login_frame(&(now_s + 40).to_string(), SECRET_KEY, PASSPHRASE, API_KEY),
            "60006",
            "ahead",
        ),
        (
            Ws::login_frame(&(now_s * 1000).to_string(), SECRET_KEY, PASSPHRASE, API_KEY),
            "60006",
            "milliseconds",
        ),
        (
            Ws::login_frame(&iso(now_s * 1000), SECRET_KEY, PASSPHRASE, API_KEY),
            "60004",
            "iso text",
        ),
        (
            json!({"op": "login", "args": [{}]}).to_string(),
            "60005",
            "nothing",
        ),
    ];
    for (frame, code, what) in cases {
        let mut ws = Ws::connect(&exchange);
        ws.send(&frame);
        let error = ws.json(WAIT).unwrap_or_else(|| panic!("{what}: no answer"));
        assert_eq!(
            (text_of(&error, "event"), text_of(&error, "code")),
            (Some("error"), Some(code)),
            "{what}: {error}"
        );
        assert!(!error["msg"].as_str().unwrap().is_empty());
        assert_eq!(
            ws.closed(WAIT),
            Some((4001, "Login failed.".to_owned())),
            "{what}"
        );
    }
    // A signature over the REST prehash is wrong for a login.
    let mut ws = Ws::connect(&exchange);
    let timestamp = now_s.to_string();
    let wrong = sig(
        SECRET_KEY,
        &format!("{timestamp}GET/api/v5/users/self/verify"),
    );
    ws.send(
        &json!({"op": "login", "args": [{"apiKey": API_KEY, "passphrase": PASSPHRASE,
            "timestamp": timestamp, "sign": wrong}]})
        .to_string(),
    );
    assert_eq!(ws.json(WAIT).unwrap()["code"], "60007");
    // A revoked key cannot log in.
    exchange.revoke_key();
    let mut ws = Ws::connect(&exchange);
    ws.send(&Ws::login_frame(
        &now_s.to_string(),
        SECRET_KEY,
        PASSPHRASE,
        API_KEY,
    ));
    assert_eq!(ws.json(WAIT).unwrap()["code"], "60032");
    assert_eq!(ws.closed(WAIT).map(|c| c.0), Some(4001));
}

#[test]
fn the_login_uses_the_exchange_clock() {
    let exchange = OkxExchange::start();
    exchange.rest.with_state(|s| s.clock_skew_ms = 3_600_000);
    let mut ws = Ws::connect(&exchange);
    let now_s = SystemClock.now_ms() / 1000;
    ws.send(&Ws::login_frame(
        &now_s.to_string(),
        SECRET_KEY,
        PASSPHRASE,
        API_KEY,
    ));
    assert_eq!(ws.json(WAIT).unwrap()["code"], "60006");
    let mut ws = Ws::connect(&exchange);
    ws.send(&Ws::login_frame(
        &(now_s + 3600).to_string(),
        SECRET_KEY,
        PASSPHRASE,
        API_KEY,
    ));
    assert_eq!(ws.json(WAIT).unwrap()["event"], "login");
}

#[test]
fn subscribing_needs_a_login_and_orders_have_no_snapshot() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let mut ws = Ws::connect(&exchange);
    ws.send(r#"{"id":"1","op":"subscribe","args":[{"channel":"orders","instType":"SPOT"}]}"#);
    let error = ws.json(WAIT).unwrap();
    assert_eq!(
        (
            text_of(&error, "event"),
            text_of(&error, "code"),
            text_of(&error, "msg"),
            text_of(&error, "id")
        ),
        (
            Some("error"),
            Some("60011"),
            Some("Please log in"),
            Some("1")
        )
    );
    // The socket stays open: log in now.
    ws.login();
    // A live order exists before the subscription; nothing about it is sent.
    api.limit_buy("Before", "90000.0");
    ws.send(r#"{"id":"2","op":"subscribe","args":[{"channel":"orders","instType":"SPOT"}]}"#);
    let ack = ws.json(WAIT).unwrap();
    assert_eq!(
        (
            text_of(&ack, "event"),
            text_of(&ack, "id"),
            text_of(&ack["arg"], "instType")
        ),
        (Some("subscribe"), Some("2"), Some("SPOT"))
    );
    assert!(
        ws.json(Duration::from_millis(250)).is_none(),
        "no snapshot of orders"
    );
    // The account channel has one.
    ws.send(r#"{"op":"subscribe","args":[{"channel":"account"}]}"#);
    assert_eq!(ws.json(WAIT).unwrap()["event"], "subscribe");
    let snapshot = ws.json(WAIT).unwrap();
    assert_eq!(
        (
            text_of(&snapshot, "eventType"),
            snapshot["curPage"].as_i64(),
            snapshot["lastPage"].as_bool()
        ),
        (Some("snapshot"), Some(1), Some(true))
    );
    let details = snapshot["data"][0]["details"].as_array().unwrap();
    let usdt = details.iter().find(|d| d["ccy"] == "USDT").unwrap();
    assert_eq!(
        (text_of(usdt, "availBal"), text_of(usdt, "frozenBal")),
        (Some("9910"), Some("90"))
    );
    let subscribers = exchange
        .rest
        .with_state(|s| (s.hub.orders_subscribers(), s.hub.account_subscribers()));
    assert_eq!(subscribers, (1, 1));
}

#[test]
fn bad_subscriptions_and_frames_are_errors_that_leave_the_socket_open() {
    let exchange = OkxExchange::start();
    let mut ws = Ws::connect(&exchange);
    ws.login();
    let code = |ws: &mut Ws, frame: &str| {
        ws.send(frame);
        let reply = ws.json(WAIT).unwrap();
        assert_eq!(reply["event"], "error", "{reply}");
        reply["code"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        code(
            &mut ws,
            r#"{"op":"subscribe","args":[{"channel":"orders"}]}"#
        ),
        "60012"
    );
    assert_eq!(
        code(
            &mut ws,
            r#"{"op":"subscribe","args":[{"channel":"tickers","instId":"BTC-USDT"}]}"#
        ),
        "60018"
    );
    assert_eq!(code(&mut ws, r#"{"op":"subscribe"}"#), "60012");
    assert_eq!(code(&mut ws, "not json"), "60012");
    assert_eq!(code(&mut ws, "PING"), "60012");
    assert_eq!(code(&mut ws, r#"{"op":"ping"}"#), "60019");
    assert_eq!(code(&mut ws, r#"{"op":"order","args":[{}]}"#), "60019");
    exchange.stream.refuse_subscriptions(true);
    assert_eq!(
        code(
            &mut ws,
            r#"{"op":"subscribe","args":[{"channel":"account"}]}"#
        ),
        "60012"
    );
    exchange.stream.refuse_subscriptions(false);
    ws.send(r#"{"op":"subscribe","args":[{"channel":"account"}]}"#);
    assert_eq!(ws.json(WAIT).unwrap()["event"], "subscribe");
    ws.send(r#"{"op":"unsubscribe","args":[{"channel":"account"}]}"#);
    wait_for("the unsubscription", || {
        exchange.rest.with_state(|s| s.hub.account_subscribers()) == 0
    });
    // Every frame was kept as received.
    assert!(exchange.stream.frames().contains(&"PING".to_owned()));
    assert!(
        exchange
            .stream
            .requests()
            .iter()
            .any(|r| r["op"] == "unsubscribe")
    );
}

#[test]
fn ping_is_answered_pong_even_before_login() {
    let exchange = OkxExchange::start();
    let mut ws = Ws::connect(&exchange);
    ws.send("ping");
    assert_eq!(ws.text(WAIT).as_deref(), Some("pong"));
    ws.login();
    ws.send("ping");
    assert_eq!(ws.text(WAIT).as_deref(), Some("pong"));
    let pings = exchange
        .stream
        .frames()
        .iter()
        .filter(|f| *f == "ping")
        .count();
    assert_eq!(pings, 2);
}

#[test]
fn a_silent_socket_is_closed_4004_and_traffic_keeps_it_alive() {
    let exchange = OkxExchange::start();
    exchange.stream.set_idle_timeout(Duration::from_millis(400));
    let mut ws = Ws::connect(&exchange);
    ws.login();
    let closed = ws.closed(WAIT).expect("closed for silence");
    assert_eq!(closed, (4004, "No data received in 30s.".to_owned()));
    // A ping every 150 ms keeps a socket open for twice the limit.
    let mut ws = Ws::connect(&exchange);
    ws.login();
    let end = Instant::now() + Duration::from_millis(900);
    while Instant::now() < end {
        ws.send("ping");
        assert_eq!(ws.text(Duration::from_millis(300)).as_deref(), Some("pong"));
        std::thread::sleep(Duration::from_millis(150));
    }
    assert_eq!(ws.closed(WAIT).map(|c| c.0), Some(4004));
    assert_eq!(
        IDLE_CLOSE,
        Duration::from_secs(30),
        "the real limit is OKX's"
    );
}

#[test]
fn a_dead_feed_says_nothing_and_a_dropped_one_can_be_reconnected() {
    let exchange = OkxExchange::start();
    let mut ws = Ws::logged_in_both(&exchange);
    exchange.stream.go_silent(true);
    ws.send("ping");
    assert!(ws.text(Duration::from_millis(250)).is_none());
    exchange.stream.go_silent(false);
    ws.send("ping");
    assert_eq!(ws.text(WAIT).as_deref(), Some("pong"));

    let before = exchange.stream_connections();
    exchange.drop_stream();
    assert_eq!(ws.closed(WAIT).map(|c| c.0), Some(1001));
    let mut again = Ws::connect(&exchange);
    again.login();
    assert_eq!(exchange.stream_connections(), before + 1);
    exchange
        .stream
        .close_connections(4004, "No data received in 30s.");
    assert_eq!(
        again.closed(WAIT),
        Some((4004, "No data received in 30s.".to_owned()))
    );
}

#[test]
fn pushes_made_before_anyone_subscribed_are_held_for_the_next_subscriber_unless_told_not_to() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let ord_id = api.limit_buy("Held", "90000.0");
    exchange.change_order(&ord_id, "OPEN", "0.0004", true);
    let mut ws = Ws::connect(&exchange);
    ws.login();
    ws.send(r#"{"op":"subscribe","args":[{"channel":"orders","instType":"SPOT"}]}"#);
    assert_eq!(ws.json(WAIT).unwrap()["event"], "subscribe");
    assert_eq!(ws.order_row()["accFillSz"], "0.0004");

    // Without the switch a push with nobody subscribed is lost, as on the real exchange.
    exchange
        .rest
        .with_state(|s| s.hold_pushes_while_unsubscribed = false);
    drop(ws);
    wait_for("the socket to go", || {
        exchange.rest.with_state(|s| s.hub.orders_subscribers()) == 0
    });
    exchange.change_order(&ord_id, "FILLED", "0.001", true);
    let mut ws = Ws::connect(&exchange);
    ws.login();
    ws.send(r#"{"op":"subscribe","args":[{"channel":"orders","instType":"SPOT"}]}"#);
    assert_eq!(ws.json(WAIT).unwrap()["event"], "subscribe");
    assert!(ws.json(Duration::from_millis(250)).is_none());
    // A raw push reaches logged-in sockets as it is.
    exchange
        .stream
        .push_raw(r#"{"event":"notice","code":"64008"}"#);
    assert_eq!(ws.json(WAIT).unwrap()["code"], "64008");
}

// ---- The conformance controls ------------------------------------------------------------------

#[test]
fn the_controls_the_conformance_suite_uses_do_what_it_expects() {
    let exchange = OkxExchange::start();
    let api = Api::new(&exchange);
    let draft = exchange.draft();
    assert_eq!(draft.product.as_str(), "BTC-USDT");
    // The draft's order rests: a buy at 90000.0 under an ask of 90000.1.
    let ord_id = api.limit_buy("Conf1", "90000.0");
    assert_eq!(exchange.order_ids(), std::slice::from_ref(&ord_id));
    assert_eq!((exchange.orders_created(), exchange.order_posts()), (1, 1));

    // A reply lost: the order exists, the client sees no answer, the post is counted once.
    exchange.lose_next_order_reply();
    let body = json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy", "ordType": "limit",
        "sz": "0.001", "px": "90000.0", "clOrdId": "Lost1"})
    .to_string();
    let url = format!("{}/api/v5/trade/order", api.base);
    let mut request = api.agent.post(&url);
    for (k, v) in &api.post_headers("/api/v5/trade/order", &body) {
        request = request.header(k, v);
    }
    assert!(
        request.send(body.as_str()).is_err(),
        "the connection was dropped"
    );
    assert_eq!((exchange.orders_created(), exchange.order_posts()), (2, 2));
    // It can be found by client id, as the adapter's lookup does.
    let found = api.get("/api/v5/trade/order?instId=BTC-USDT&clOrdId=Lost1");
    assert_eq!(found.row()["state"], "live");

    // A refusal creates nothing.
    exchange.refuse_next_order();
    let refused = api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
        "ordType": "limit", "sz": "0.001", "px": "90000.0"}),
    );
    assert_eq!(
        (refused.code().as_str(), refused.s_code().as_str()),
        ("1", "51008")
    );
    assert_eq!((exchange.orders_created(), exchange.order_posts()), (2, 3));

    // An off-increment draft is off the tick of 0.1.
    let off = api.place(
        &json!({"instId": "BTC-USDT", "tdMode": "cash", "side": "buy",
        "ordType": "limit", "sz": "0.001", "px": "90000.05"}),
    );
    assert_eq!(off.s_code(), "51150");
    assert!(format!("{:?}", exchange.off_increment_draft()).contains("90000.05"));

    // Revoking: every private request is 50119 from then on.
    exchange.revoke_key();
    expect_auth_error(
        &api.get("/api/v5/trade/orders-pending?instType=SPOT"),
        401,
        "50119",
    );
    assert_eq!(exchange.orders_created(), 2);
    exchange.rest.with_state(|s| s.revoked = false);

    // The account id is the config's uid, and the env points at both servers.
    assert_eq!(
        api.get("/api/v5/account/config").row()["uid"],
        exchange.account().as_str()
    );
    let env = exchange.env(std::sync::Arc::new(crate::testing::ManualClock::new(0)));
    assert_eq!(env.base_url(), Some(exchange.rest.url()));
    assert_eq!(env.ws_url(), Some(exchange.stream.url.as_str()));
}
