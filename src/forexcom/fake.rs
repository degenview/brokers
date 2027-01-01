//! A stand-in for CIAPI's reads, for tests. Its shapes are **constructed from StoneX's published
//! service description and public clients, not captured from the service**. Version 2 answers
//! (the session and the accounts) are `camelCase`, version 1 answers `PascalCase`. A test sets
//! what the account holds and what fails; the session headers are checked on every read.

use std::sync::{Arc, Mutex, PoisonError};

use serde_json::{Value, json};

use super::api;
use super::descriptor::{APP_KEY, PASSWORD, USERNAME};
use crate::adapter::{Env, StreamTiming};
use crate::secret::Credentials;
use crate::testing::mock::{MockServer, Reply};

pub const USER: &str = "trader-7741";
pub const SECRET: &str = "correct-horse-battery";
pub const KEY: &str = "appkey-99f1c3";
pub const CLIENT_ACCOUNT: i64 = 400_100_200;
pub const TRADING_ACCOUNT: i64 = 500_100_300;

pub fn credentials() -> Credentials {
    Credentials::new()
        .with(USERNAME, USER)
        .with(PASSWORD, SECRET)
        .with(APP_KEY, KEY)
}

/// What the fake account holds and how it misbehaves.
#[derive(Default)]
pub struct Account {
    pub positions: Vec<Value>,
    pub orders: Vec<Value>,
    pub order_history: Vec<Value>,
    pub trades: Vec<Value>,
    /// Sessions asked for so far; the latest is the only one taken.
    pub sessions: u32,
    /// Forget the latest session, as the host does after a while.
    pub expired: bool,
    /// Turn the next reads away as too many.
    pub throttled: bool,
    /// Answer the trade history that there is no data.
    pub no_trades: bool,
    /// Turn the duration lookup away.
    pub no_lookup: bool,
    /// Every request, as `METHOD path`.
    pub requests_seen: Vec<String>,
}

fn token(number: u32) -> String {
    format!("session-token-{number:04}")
}

/// An open position as the list writes it.
pub fn position(id: i64, market: &str, direction: &str, quantity: f64, price: f64) -> Value {
    json!({
        "OrderId": id, "MarketId": 401_484_347, "MarketName": market, "Direction": direction,
        "Quantity": quantity, "Price": price, "TradingAccountId": TRADING_ACCOUNT,
        "Currency": "USD", "Status": 3, "StopOrder": null, "LimitOrder": null,
        "AutoRollover": false, "LastChangedDateTimeUTC": "/Date(1700000000000)/",
    })
}

/// A working order as the stop and limit list writes it.
pub fn order(id: i64, market: &str, direction: &str, quantity: f64, trigger: f64) -> Value {
    json!({
        "OrderId": id, "ParentOrderId": null, "MarketId": 401_484_347, "MarketName": market,
        "Direction": direction, "Quantity": quantity, "TriggerPrice": trigger,
        "TradingAccountId": TRADING_ACCOUNT, "Type": 2, "Applicability": 2,
        "ExpiryDateTimeUTC": null, "Currency": "USD", "Status": 2, "StopOrder": null,
        "LimitOrder": null, "OcoOrder": null,
        "CreatedDateTimeUTC": "/Date(1700000000000)/",
        "LastChangedDateTimeUTC": "/Date(1700000000000)/",
    })
}

/// A trade as the history writes it.
pub fn trade(id: i64, market: &str, direction: &str, price: f64, time_ms: i64) -> Value {
    json!({
        "OrderId": id, "OpeningOrderIds": [], "MarketId": 401_484_347, "MarketName": market,
        "Direction": direction, "OriginalQuantity": 1000, "Quantity": 1000, "Price": price,
        "TradingAccountId": TRADING_ACCOUNT, "Currency": "USD", "RealisedPnl": null,
        "RealisedPnlCurrency": "USD",
        "LastChangedDateTimeUtc": format!("/Date({time_ms})/"),
        "ExecutedDateTimeUtc": format!("/Date({time_ms})/"),
    })
}

fn failure(status: u16, code: i64, message: &str) -> Reply {
    Reply::json(
        status,
        json!({"HttpStatus": status, "ErrorMessage": message, "ErrorCode": code}).to_string(),
    )
}

fn success(body: &Value) -> Reply {
    Reply::json(200, body.to_string())
}

pub struct FakeForexCom {
    pub server: MockServer,
    pub account: Arc<Mutex<Account>>,
}

impl FakeForexCom {
    pub fn start() -> Self {
        let account = Arc::new(Mutex::new(Account::default()));
        let shared = Arc::clone(&account);
        let server = MockServer::start(move |request| {
            let mut account = shared.lock().unwrap_or_else(PoisonError::into_inner);
            let path = request.path().to_owned();
            account
                .requests_seen
                .push(format!("{} {path}", request.method));
            if path == api::SESSION {
                let body: Value = serde_json::from_str(&request.body).unwrap_or_default();
                if request.method != "POST"
                    || body["UserName"] != USER
                    || body["Password"] != SECRET
                    || body["AppKey"] != KEY
                {
                    return failure(401, 4010, "InvalidCredentials");
                }
                account.sessions += 1;
                account.expired = false;
                return success(&json!({
                    "session": token(account.sessions), "passwordChangeRequired": false,
                    "allowedAccountOperator": true, "statusCode": 1, "is2FAEnabled": false,
                    "twoFAToken": null, "additional2FAMethods": null
                }));
            }
            // Nothing here changes anything: every other endpoint of this fake is a read.
            if request.method != "GET" {
                return failure(404, 0, "NotFound");
            }
            if account.expired
                || request.header("UserName") != Some(USER)
                || request.header("Session") != Some(token(account.sessions).as_str())
            {
                return failure(401, 4011, "Session is not valid");
            }
            if account.throttled {
                return failure(429, 5002, "Throttled");
            }
            route(&account, &path, request.query())
        });
        Self { server, account }
    }

    pub fn with_account<R>(&self, f: impl FnOnce(&mut Account) -> R) -> R {
        f(&mut self.account.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// An environment that talks to this fake.
    pub fn env(&self) -> Env {
        Env::default()
            .with_loopback_base_url(self.server.url.clone())
            .with_request_gap(std::time::Duration::from_millis(1))
            .with_stream_timing(StreamTiming::fast())
    }

    pub fn requests_to(&self, path: &str) -> usize {
        self.with_account(|a| a.requests_seen.iter().filter(|r| r.ends_with(path)).count())
    }
}

fn route(account: &Account, path: &str, query: &str) -> Reply {
    let trading = format!("TradingAccountId={TRADING_ACCOUNT}");
    let ours = query.split('&').any(|pair| pair == trading);
    let list = |name: &str, rows: &[Value]| {
        if ours {
            success(&json!({ name: rows }))
        } else {
            failure(400, 4000, "Unknown trading account")
        }
    };
    match path {
        api::ACCOUNTS => success(&json!({
            "clientAccounts": [
                {"clientAccountId": CLIENT_ACCOUNT, "clientAccountCurrency": "USD"}
            ],
            "tradingAccounts": [
                {
                    "clientAccountId": CLIENT_ACCOUNT, "tradingAccountId": TRADING_ACCOUNT,
                    "tradingAccountType": "CFD", "tradingAccountStatus": "Open"
                },
                {
                    "clientAccountId": CLIENT_ACCOUNT, "tradingAccountId": 1,
                    "tradingAccountType": "CFD", "tradingAccountStatus": "Closed"
                }
            ]
        })),
        api::MARGIN => success(&json!({
            "Cash": 10_000.5, "Margin": 250, "NetEquity": 10_120.75,
            "OpenTradeEquity": 120.25, "TradableFunds": 9_870.75, "CurrencyIsoCode": "USD"
        })),
        api::LOOKUP if account.no_lookup => failure(400, 4002, "InvalidParameterValue"),
        api::LOOKUP => success(&json!({
            "CultureId": 69, "LookupEntityName": "OrderApplicability",
            "ApiLookupDTOList": [
                {"Id": 1, "Description": "GFD"},
                {"Id": 2, "Description": "GTC"},
                {"Id": 3, "Description": "GTD"}
            ]
        })),
        api::POSITIONS => list("OpenPositions", &account.positions),
        api::ORDERS => list("ActiveStopLimitOrders", &account.orders),
        api::ORDER_HISTORY => list("StopLimitOrderHistory", &account.order_history),
        api::TRADE_HISTORY if account.no_trades => failure(400, 5001, "NoDataAvailable"),
        api::TRADE_HISTORY => list("TradeHistory", &account.trades),
        _ => failure(404, 0, "NotFound"),
    }
}
