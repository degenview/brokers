//! One signed-in session that reads a margin account.

use std::sync::{Arc, OnceLock};

use serde_json::Value;

use super::api::{self, Api, SessionSigner};
use super::descriptor::{DESCRIPTOR, ID, USERNAME};
use super::mapping::{
    Attached, Durations, attached_from, duration_is_numbered, durations_from, fill_from,
    finished_from, margin_from, position_from, working_from,
};
use super::{stream, wire};
use crate::adapter::{Connection, Env, Session, StreamHandle, StreamTiming};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::model::capabilities::Capabilities;
use crate::model::events::EventSink;
use crate::model::orders::{
    CancelResult, EditOutcome, EditPreview, FeeSummary, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder,
};
use crate::model::position::{MarginSummary, Position, PositionSide};
use crate::model::types::{
    AccountId, AccountKind, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder,
    OrderDraft, OrderId, Permissions, ProductId, ProductSpec, Quote,
};
use crate::scrub::Scrubber;
use crate::secret::Credentials;

const HOST: &str = "https://ciapi.cityindex.com";
/// The most rows asked of a history list, and the most CIAPI gives.
const HISTORY_ROWS: &str = "200";
const DEFAULT_FILLS: u32 = 100;
/// The culture lookup names are asked in: British English.
const CULTURE: &str = "69";

const NOT_OFFERED: &str = "FOREX.com orders are not placed from here. This connection only reads.";
const NO_MARKETS: &str = "Market rules and prices are not read while this connection only reads.";

fn not_offered() -> BrokerError {
    BrokerError::unsupported(NOT_OFFERED)
}

fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("FOREX.com sent {what} that could not be read."),
    )
}

/// The rows of the list `name` in an answer. `null` is an empty list; a missing one is not.
fn rows(answer: &Value, name: &str, what: &str) -> Result<Vec<Value>> {
    let map = answer.as_object().ok_or_else(|| unreadable(what))?;
    match map
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
        .map(|(_, list)| list)
    {
        Some(Value::Array(list)) => Ok(list.clone()),
        Some(Value::Null) => Ok(Vec::new()),
        _ => Err(unreadable(what)),
    }
}

/// A client account and the trading accounts under it.
#[derive(Clone, Debug)]
struct ClientAccount {
    id: AccountId,
    currency: String,
    trading: Vec<String>,
}

/// The reads of the signed-in login, shared with the polling thread.
pub(super) struct Reader {
    api: Api,
    accounts: Vec<ClientAccount>,
    /// Asked for when an order first carries its duration as a number.
    durations: OnceLock<Durations>,
}

impl Reader {
    /// What the duration numbers of `rows` mean. A lookup that fails leaves the durations out,
    /// never the orders, and is asked for again.
    fn durations(&self, rows: &[(&ClientAccount, Value)]) -> Durations {
        if let Some(known) = self.durations.get() {
            return known.clone();
        }
        let numbered = rows.iter().any(|(_, row)| {
            duration_is_numbered(row)
                || Attached::ALL
                    .iter()
                    .any(|(_, name)| wire::field(row, &[name]).is_some_and(duration_is_numbered))
        });
        if !numbered {
            return Durations::new();
        }
        let query = [
            ("LookupEntityName", "OrderApplicability"),
            ("CultureId", CULTURE),
        ];
        match self.api.read(api::LOOKUP, &query) {
            Ok(answer) => self
                .durations
                .get_or_init(|| durations_from(&answer))
                .clone(),
            Err(_) => Durations::new(),
        }
    }

    /// The `list` of `path` for every trading account, each row with its client account.
    fn each(
        &self,
        path: &str,
        list: &str,
        what: &str,
        extra: &[(&str, &str)],
    ) -> Result<Vec<(&ClientAccount, Value)>> {
        let mut all = Vec::new();
        for account in &self.accounts {
            for trading in &account.trading {
                let mut query = vec![("TradingAccountId", trading.as_str())];
                query.extend_from_slice(extra);
                let answer = self.api.read(path, &query)?;
                all.extend(
                    rows(&answer, list, what)?
                        .into_iter()
                        .map(|row| (account, row)),
                );
            }
        }
        Ok(all)
    }

    fn position_rows(&self) -> Result<Vec<(&ClientAccount, Value)>> {
        self.each(api::POSITIONS, "OpenPositions", "positions", &[])
    }

    pub(super) fn positions(&self) -> Result<Vec<Position>> {
        let mut positions = Vec::new();
        for (account, row) in self.position_rows()? {
            let position = position_from(&row, &account.id, &account.currency)
                .map_err(|()| unreadable("a position"))?;
            positions.extend(position);
        }
        // No order is stated for the list, and rows that trade places between reads would be hard
        // to follow.
        positions.sort_by(|a, b| {
            (&a.product, a.side == PositionSide::Short, &a.id).cmp(&(
                &b.product,
                b.side == PositionSide::Short,
                &b.id,
            ))
        });
        Ok(positions)
    }

    /// Every working stop and limit order: the list of them, and those the positions carry, which
    /// also say which of the two each is. One that cannot be read fails the whole: left out, a
    /// resting stop would look cancelled.
    pub(super) fn open_orders(&self) -> Result<Vec<LiveOrder>> {
        let mut orders = Vec::new();
        let listed = self.each(api::ORDERS, "ActiveStopLimitOrders", "orders", &[])?;
        let durations = self.durations(&listed);
        for (_, row) in listed {
            let order = working_from(&row, &durations).ok_or_else(|| unreadable("an order"))?;
            orders.push(order);
        }
        let positions = self.position_rows()?;
        let durations = self.durations(&positions);
        for (_, row) in positions {
            for (kind, name) in Attached::ALL {
                let attached = attached_from(&row, kind, name, &durations)
                    .map_err(|()| unreadable("an order"))?;
                let Some(attached) = attached else {
                    continue;
                };
                match orders.iter_mut().find(|order| order.id == attached.id) {
                    Some(listed) => {
                        listed.order_type = attached.order_type;
                        listed.limit_price = attached.limit_price;
                        listed.stop_price = attached.stop_price;
                        listed.stop_direction = attached.stop_direction;
                    }
                    None => orders.push(attached),
                }
            }
        }
        orders.retain(|order| order.status.is_working());
        orders.sort_by(|a, b| (b.created_ms, &b.id).cmp(&(a.created_ms, &a.id)));
        Ok(orders)
    }

    fn finished_orders(&self) -> Result<Vec<LiveOrder>> {
        let listed = self.each(
            api::ORDER_HISTORY,
            "StopLimitOrderHistory",
            "past orders",
            &[("maxResults", HISTORY_ROWS)],
        )?;
        let durations = self.durations(&listed);
        let mut orders: Vec<LiveOrder> = listed
            .iter()
            .filter_map(|(_, row)| finished_from(row, &durations))
            .collect();
        if orders.is_empty() && !listed.is_empty() {
            return Err(unreadable("past orders"));
        }
        orders.sort_by(|a, b| (b.created_ms, &b.id).cmp(&(a.created_ms, &a.id)));
        Ok(orders)
    }

    fn trades(&self) -> Result<Vec<LiveFill>> {
        let listed = self.each(
            api::TRADE_HISTORY,
            "TradeHistory",
            "trades",
            &[("maxResults", HISTORY_ROWS)],
        )?;
        // One odd row is left out. None readable means the shape is not what is expected, which
        // must not look like an account that never traded.
        let mut fills: Vec<LiveFill> = listed
            .iter()
            .filter_map(|(_, row)| fill_from(row))
            .collect();
        if fills.is_empty() && !listed.is_empty() {
            return Err(unreadable("trades"));
        }
        fills.sort_by(|a, b| (b.time_ms, &b.id).cmp(&(a.time_ms, &a.id)));
        Ok(fills)
    }

    fn margin(&self) -> Result<Vec<MarginSummary>> {
        self.accounts
            .iter()
            .map(|account| {
                let answer = self
                    .api
                    .read(api::MARGIN, &[("ClientAccountId", account.id.as_str())])?;
                margin_from(&answer, &account.id, &account.currency)
                    .ok_or_else(|| unreadable("a margin balance"))
            })
            .collect()
    }
}

/// The client accounts of a login, each with its trading accounts that are not closed.
fn accounts_from(answer: &Value) -> Result<Vec<ClientAccount>> {
    let what = "the accounts";
    let trading = rows(answer, "TradingAccounts", what)?;
    let mut accounts = Vec::new();
    for row in rows(answer, "ClientAccounts", what)? {
        let id = wire::integer(&row, &["ClientAccountId"]).ok_or_else(|| unreadable(what))?;
        let held: Vec<String> = trading
            .iter()
            .filter(|t| wire::integer(t, &["ClientAccountId"]).is_none_or(|owner| owner == id))
            .filter(|t| {
                !wire::text(t, &["TradingAccountStatus"])
                    .is_some_and(|status| status.eq_ignore_ascii_case("closed"))
            })
            .map(|t| {
                wire::integer(t, &["TradingAccountId"])
                    .map(|id| id.to_string())
                    .ok_or_else(|| unreadable(what))
            })
            .collect::<Result<_>>()?;
        if held.is_empty() {
            continue;
        }
        accounts.push(ClientAccount {
            id: AccountId::new(id.to_string()),
            currency: wire::text(&row, &["ClientAccountCurrency"])
                .unwrap_or_default()
                .to_owned(),
            trading: held,
        });
    }
    if accounts.is_empty() {
        return Err(BrokerError::new(
            ErrorKind::Permission,
            "This FOREX.com login has no open trading account.",
        ));
    }
    // The first is the one records are kept under: it must not depend on the answer's order.
    accounts.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(accounts)
}

pub struct ForexComConnection {
    reader: Arc<Reader>,
    session: Session,
    timing: StreamTiming,
}

impl ForexComConnection {
    /// Signs in and reads which accounts the login holds.
    pub(super) fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        if !DESCRIPTOR.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the username, the password and the AppKey.",
            ));
        }
        let value = |key: &str| credentials.get(key).unwrap_or_default();
        let signer = Arc::new(SessionSigner::new(value(USERNAME))?);
        let http = HttpClient::new(
            env.base_url().unwrap_or(HOST),
            Arc::clone(&signer) as Arc<dyn crate::auth::RequestSigner>,
            Scrubber::new(credentials.secret_values()),
            env.request_gap(DESCRIPTOR.min_request_gap_ms),
            Arc::clone(env.network()),
        );
        let api = Api::new(http, signer, credentials, env.sessions());
        api.sign_in(None)?;
        let accounts = accounts_from(&api.read(api::ACCOUNTS, &[])?)?;
        let session = Session {
            permissions: Permissions {
                can_view: true,
                // The login is the account's own: it can trade, though nothing here does.
                can_trade: true,
                trade_unstated: true,
                can_transfer: false,
            },
            accounts: accounts
                .iter()
                .map(|account| AccountRef {
                    id: account.id.clone(),
                    label: "Margin account".to_owned(),
                    kind: AccountKind::Derivatives,
                })
                .collect(),
        };
        Ok(Self {
            reader: Arc::new(Reader {
                api,
                accounts,
                durations: OnceLock::new(),
            }),
            session,
            timing: env.stream_timing,
        })
    }
}

impl Connection for ForexComConnection {
    fn broker(&self) -> BrokerId {
        ID
    }

    fn session(&self) -> &Session {
        &self.session
    }

    /// A margin account holds margin, not assets: see [`Connection::margin`].
    fn balances(&self) -> Result<Vec<Balance>> {
        Ok(Vec::new())
    }

    fn margin(&self) -> Result<Vec<MarginSummary>> {
        self.reader.margin()
    }

    fn positions(&self) -> Result<Vec<Position>> {
        self.reader.positions()
    }

    /// CIAPI has no whole market list to read.
    fn products(&self) -> Result<Vec<ProductSpec>> {
        Ok(Vec::new())
    }

    fn product(&self, _id: &ProductId) -> Result<ProductSpec> {
        Err(BrokerError::unsupported(NO_MARKETS))
    }

    fn quote(&self, _id: &ProductId) -> Result<Quote> {
        Err(BrokerError::unsupported(NO_MARKETS))
    }

    fn capabilities(&self, _spec: &ProductSpec) -> Capabilities {
        Capabilities::blocked(NOT_OFFERED)
    }

    fn preview(&self, _draft: &OrderDraft) -> Result<OrderPreview> {
        Err(not_offered())
    }

    fn place(&self, _draft: &OrderDraft, _client_id: &ClientOrderId) -> Result<PlacedOrder> {
        Err(not_offered())
    }

    fn cancel(&self, _orders: &[OrderId]) -> Result<Vec<CancelResult>> {
        Err(not_offered())
    }

    fn preview_edit(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditPreview> {
        Err(not_offered())
    }

    fn amend(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditOutcome> {
        Err(not_offered())
    }

    fn order(&self, id: &OrderId) -> Result<LiveOrder> {
        let found = |orders: Vec<LiveOrder>| orders.into_iter().find(|order| &order.id == id);
        if let Some(order) = found(self.reader.open_orders()?) {
            return Ok(order);
        }
        found(self.reader.finished_orders()?)
            .ok_or_else(|| BrokerError::new(ErrorKind::NotFound, "FOREX.com lists no such order."))
    }

    fn open_orders(&self) -> Result<Vec<LiveOrder>> {
        self.reader.open_orders()
    }

    /// The latest finished stop and limit orders, in one page: how CIAPI pages further back is
    /// not documented.
    fn order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        if cursor.is_some_and(|c| !c.is_empty()) {
            return Err(BrokerError::invalid(
                "That page marker does not belong to this list of orders.",
            ));
        }
        let mut items = self.reader.finished_orders()?;
        items.retain(|order| {
            order.status.is_terminal()
                && (filter.statuses.is_empty() || filter.statuses.contains(&order.status))
                && filter.product.as_ref().is_none_or(|p| p == &order.product)
                && filter
                    .start_ms
                    .is_none_or(|ms| order.created_ms.is_none_or(|at| at >= ms))
                && filter
                    .end_ms
                    .is_none_or(|ms| order.created_ms.is_none_or(|at| at <= ms))
        });
        Ok(Page {
            items,
            next_cursor: None,
        })
    }

    /// The latest trades, newest first, as far back as one answer goes.
    fn fills(&self, filter: &FillFilter, cursor: Option<&str>) -> Result<Page<LiveFill>> {
        // Where the last page ended: the time of its oldest trade and that trade's id.
        let after = match cursor.filter(|c| !c.is_empty()) {
            Some(text) => Some(
                text.split_once('/')
                    .and_then(|(time, id)| Some((time.parse::<i64>().ok()?, id.to_owned())))
                    .ok_or_else(|| {
                        BrokerError::invalid(
                            "That page marker does not belong to this list of fills.",
                        )
                    })?,
            ),
            None => None,
        };
        let limit = match filter.limit {
            0 => DEFAULT_FILLS,
            n => n,
        } as usize;
        let mut items = self.reader.trades()?;
        items.retain(|fill| {
            filter.product.as_ref().is_none_or(|p| p == &fill.product)
                && filter.order.as_ref().is_none_or(|o| o == &fill.order_id)
                && filter.start_ms.is_none_or(|ms| fill.time_ms >= ms)
                && filter.end_ms.is_none_or(|ms| fill.time_ms <= ms)
                && after
                    .as_ref()
                    .is_none_or(|(time, id)| (fill.time_ms, &fill.id) < (*time, id))
        });
        let next_cursor = (items.len() > limit).then(|| {
            items.truncate(limit);
            items
                .last()
                .map(|fill| format!("{}/{}", fill.time_ms, fill.id))
                .unwrap_or_default()
        });
        Ok(Page { items, next_cursor })
    }

    fn find_by_client_id(
        &self,
        _client_id: &ClientOrderId,
        _since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        // Nothing is sent from here, so there is nothing to look for. "Not found" would settle a
        // record as never placed, so it is not said.
        Err(not_offered())
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        Err(BrokerError::unsupported(
            "FOREX.com's charges are in its spread and are not listed.",
        ))
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                reader: Arc::clone(&self.reader),
                timing: self.timing,
            },
            sink,
        ))
    }
}
