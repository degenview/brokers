//! A stand-in for BingX's perpetual futures reads and account socket, for tests. Its shapes are
//! **constructed from the swap pages of BingX's `api-ai-skills` repository, not captured from the
//! service**: nothing that needs a key was ever read. A test sets what the account holds and what
//! fails; requests are signed and checked as the spot fake checks them.

use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use super::super::fake::{
    API_KEY, FakeStream, KeyRing, SECRET_KEY, State, UID, authenticate, listen_key, parameters,
    refusal, success,
};
use super::super::signer::{LISTEN_KEY_PATH, is_public};
use crate::adapter::Env;
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, Reply};

pub fn credentials() -> Credentials {
    crate::bingx::fake::credentials()
}

/// The secret the fake signs with, for tests that look for leaks.
pub const SECRET: &str = SECRET_KEY;

/// What the fake account holds and how it misbehaves.
#[derive(Default)]
pub struct Account {
    /// Rows of the position list, as BingX would write them.
    pub positions: Vec<Value>,
    /// Orders, open and finished, as BingX would write them.
    pub orders: Vec<Value>,
    pub fills: Vec<Value>,
    /// What `apiPermissions` says.
    pub permissions: Vec<i64>,
    /// Refuse the position list, as a key without the right to see it would be.
    pub refuse_positions: bool,
    /// Refuse the position list as asked for too often, naming no time: that is a block of minutes.
    pub block_positions: bool,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
}

/// An open long, as the position list writes it.
pub fn position(symbol: &str, side: &str, amount: &str, liquidation: f64) -> Value {
    json!({
        "positionId": "1735000000000000052", "symbol": symbol, "currency": "USDT",
        "positionAmt": amount, "availableAmt": amount, "positionSide": side, "isolated": true,
        "avgPrice": "90000.0", "initialMargin": "180.0", "leverage": 5,
        "unrealizedProfit": "-1.25", "realisedProfit": "-0.45", "liquidationPrice": liquidation
    })
}

/// An order as the futures lists write it.
pub fn order(id: i64, kind: &str, status: &str, stop: &str, time_ms: i64) -> Value {
    json!({
        "symbol": "BTC-USDT", "orderId": id, "side": "SELL", "positionSide": "LONG",
        "type": kind, "origQty": "0.01", "executedQty": "0", "price": "95000.0",
        "stopPrice": stop, "avgPrice": "0", "status": status, "time": time_ms,
        "updateTime": time_ms
    })
}

pub struct FakePerp {
    pub server: MockServer,
    pub stream: FakeStream,
    pub account: Arc<Mutex<Account>>,
}

impl FakePerp {
    pub fn start() -> Self {
        let keys = KeyRing::default();
        let account = Arc::new(Mutex::new(Account {
            permissions: vec![2],
            ..Account::default()
        }));
        let shared = Arc::clone(&account);
        let ring = Arc::clone(&keys);
        let server = MockServer::start(move |request| {
            let mut account = shared.lock().expect("fake account");
            let path = request.path();
            account
                .requests_seen
                .push(format!("{} {path}", request.method));
            let params = parameters(request);
            if path == LISTEN_KEY_PATH {
                return listen_key(&mut State::default(), request, &params, &ring);
            }
            if !is_public(path)
                && let Some(refused) = authenticate(request, &mut State::default(), &params)
            {
                return refused;
            }
            // Nothing here changes anything: every endpoint of this fake is a read.
            if request.method != "GET" {
                return refusal(100_400, "Endpoint does not exist.");
            }
            route(&account, path, &params)
        });
        Self {
            server,
            stream: FakeStream::start_swap(keys),
            account,
        }
    }

    pub fn with_account<R>(&self, f: impl FnOnce(&mut Account) -> R) -> R {
        f(&mut self.account.lock().expect("fake account"))
    }

    /// An environment that talks to this fake.
    pub fn env(&self) -> Env {
        Env::default()
            .with_loopback_base_url(self.server.url.clone())
            .with_loopback_ws_url(self.stream.url.clone())
            .with_request_gap(std::time::Duration::from_millis(1))
            .with_stream_timing(crate::adapter::StreamTiming::fast())
    }

    pub fn requests_to(&self, path: &str) -> usize {
        self.with_account(|a| a.requests_seen.iter().filter(|r| r.ends_with(path)).count())
    }

    /// The socket says that something changed, as BingX does.
    pub fn announce(&self) {
        self.stream
            .push_raw(&json!({"e": "ACCOUNT_UPDATE", "E": 1, "a": {"m": "ORDER"}}).to_string());
    }
}

fn number(params: &[(String, String)], name: &str) -> Option<i64> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .and_then(|(_, value)| value.parse().ok())
}

const WEEK_MS: i64 = 7 * 24 * 60 * 60 * 1000;

fn value_of<'a>(params: &'a [(String, String)], name: &str) -> Option<&'a str> {
    params
        .iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.as_str())
}

fn route(account: &Account, path: &str, params: &[(String, String)]) -> Reply {
    let symbol = value_of(params, "symbol");
    let time_of = |row: &Value, name: &str| row[name].as_i64().unwrap_or(0);
    let open = |row: &&Value| {
        matches!(
            row["status"].as_str(),
            Some("NEW" | "PENDING" | "PARTIALLYFILLED")
        )
    };
    match path {
        "/openApi/swap/v2/server/time" => success(&json!({
            "serverTime": crate::adapter::Clock::now_ms(&crate::adapter::SystemClock)
        })),
        "/openApi/account/v1/uid" => success(&json!({"uid": UID})),
        "/openApi/v1/account/apiPermissions" => Reply::json(
            200,
            json!({"apiKey": API_KEY, "permissions": account.permissions}).to_string(),
        ),
        "/openApi/swap/v3/user/balance" => success(&json!([{
            "asset": "USDT", "balance": "1000.5", "equity": "999.25",
            "unrealizedProfit": "-1.25", "availableMargin": "819.25", "usedMargin": "180.0",
            "shortUid": UID
        }, {
            "asset": "USDC", "balance": "", "equity": "", "unrealizedProfit": "",
            "availableMargin": "", "usedMargin": "", "shortUid": UID
        }])),
        "/openApi/swap/v2/user/positions" if account.refuse_positions => refusal(
            100_004,
            "Permission denied as the API key was created without the permission",
        ),
        "/openApi/swap/v2/user/positions" if account.block_positions => {
            refusal(109_429, "too many requests")
        }
        "/openApi/swap/v2/user/positions" => success(&Value::Array(account.positions.clone())),
        "/openApi/swap/v2/quote/premiumIndex" => {
            success(&json!([{"symbol": "BTC-USDT", "markPrice": "89875.0"}]))
        }
        "/openApi/swap/v2/quote/contracts" => success(&json!([{
            "symbol": "BTC-USDT", "quantityPrecision": 4, "pricePrecision": 1,
            "tradeMinQuantity": 0.0001, "tradeMinUSDT": 2, "status": 1
        }])),
        // As the public service writes it.
        "/openApi/swap/v2/quote/bookTicker" => success(&json!({"book_ticker": {
            "symbol": "BTC-USDT", "bid_price": 89999.5, "bid_qty": 29.8239,
            "ask_price": 90000.5, "ask_qty": 19.7045, "lastUpdateId": 788571477,
            "time": crate::adapter::Clock::now_ms(&crate::adapter::SystemClock)
        }})),
        "/openApi/swap/v2/user/commissionRate" => success(&json!({"commission": {
            "takerCommissionRate": 0.0005, "makerCommissionRate": 0.0002
        }})),
        "/openApi/swap/v2/trade/openOrders" => success(&json!({
            "orders": account.orders.iter().filter(open).collect::<Vec<_>>()
        })),
        "/openApi/swap/v2/trade/allOrders" => {
            let from = number(params, "startTime").unwrap_or(0);
            let to = number(params, "endTime").unwrap_or(i64::MAX);
            if to.saturating_sub(from) > WEEK_MS {
                return refusal(109_400, "the query range is more than seven days");
            }
            let mut rows: Vec<&Value> = account
                .orders
                .iter()
                .filter(|row| (from..=to).contains(&time_of(row, "time")))
                .collect();
            rows.sort_by_key(|row| row["orderId"].as_i64());
            // The newest of too many, oldest of them first.
            let limit = number(params, "limit").unwrap_or(500) as usize;
            rows.drain(..rows.len().saturating_sub(limit));
            success(&json!({"orders": rows}))
        }
        "/openApi/swap/v2/trade/order" => {
            match account.orders.iter().find(|row| {
                row["orderId"].as_i64() == number(params, "orderId")
                    && row["symbol"].as_str() == symbol
            }) {
                Some(row) => success(&json!({"order": row})),
                None => refusal(100_404, "Order not exist"),
            }
        }
        // As documented: a week, after `startTs` and up to `endTs`, one settlement asset (USDT
        // unless named), oldest first, so a page too short leaves out the newest.
        "/openApi/swap/v2/trade/fillHistory" => {
            let week = crate::adapter::Clock::now_ms(&crate::adapter::SystemClock) - WEEK_MS;
            let from = number(params, "startTs").unwrap_or(0).max(week);
            let to = number(params, "endTs").unwrap_or(i64::MAX);
            let named = value_of(params, "currency");
            if named.is_some_and(|c| c != "USDT" && c != "USDC") {
                return Reply::json(200, r#"{"code":109400,"msg":"invalid currency"}"#);
            }
            let mut rows: Vec<&Value> = account
                .fills
                .iter()
                .filter(|row| {
                    let time = time_of(row, "filledTime");
                    time > from && time <= to
                })
                // Unnamed is USDT, or on the demo host its own money: one account stands for both.
                .filter(|row| {
                    let asset = row["commissionAsset"].as_str().unwrap_or("USDT");
                    named.map_or(asset == "USDT" || asset == "VST", |c| asset == c)
                })
                .filter(|row| symbol.is_none_or(|s| row["symbol"].as_str() == Some(s)))
                .collect();
            rows.sort_by_key(|row| time_of(row, "filledTime"));
            let total = rows.len();
            rows.truncate(number(params, "pageSize").unwrap_or(100) as usize);
            success(&json!({"fill_history_orders": rows, "total": total}))
        }
        _ => Reply::json(404, "{}"),
    }
}
