//! One authenticated tastytrade session, trading in one account.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use super::Environment;
use super::api::Api;
use super::descriptor::{FIELD_ACCOUNT, FIELD_CLIENT_SECRET, FIELD_REFRESH_TOKEN};
use super::mapping::{self, spec_from, symbol_of};
use super::signer::{TastytradeSigner, Unsigned};
use super::stream;
use super::wire::{
    AccountEntry, BalanceDto, EquityDto, PositionDto, TradingStatusDto, decimal, time_ms,
};
use crate::adapter::{Clock, Connection, Env, Session, StreamHandle, StreamTiming};
use crate::auth::RequestSigner;
use crate::error::{BrokerError, ErrorKind, Result};
use crate::http::HttpClient;
use crate::model::capabilities::{Capabilities, Tradability};
use crate::model::events::EventSink;
use crate::model::orders::{
    CancelResult, EditOutcome, EditPreview, FeeSummary, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder,
};
use crate::model::types::{
    AccountId, AccountKind, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder,
    OrderDraft, OrderId, OrderType, Permissions, ProductId, ProductSpec, Quote, Side, TifKind,
};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::secret::Credentials;

/// How many instruments one page of the list asks for. No maximum is documented; the reply says
/// how many pages there are.
const INSTRUMENT_PAGE: usize = 1_000;
/// More pages than this is a list that does not end.
const MAX_INSTRUMENT_PAGES: usize = 60;

pub struct TastytradeConnection {
    pub(super) env: &'static Environment,
    pub(super) api: Arc<Api>,
    signer: Arc<TastytradeSigner>,
    session: Session,
    /// The account number, checked to be safe in a request path.
    pub(super) account: String,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    secrets: Vec<String>,
    /// Why this session places nothing, when it does not.
    block: Option<String>,
    /// Tickers this connection has read as stocks or ETFs: an order for one of them does not ask
    /// again.
    pub(super) listed: Mutex<HashSet<String>>,
}

pub(super) fn unreadable(label: &str, what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("{label} sent {what} that could not be read."),
    )
}

/// The rows of a list reply (`{"items": [...]}`) as `T`s; a row that cannot be read is skipped,
/// so one odd row never fails a whole list. `None` when there is no list at all.
pub(super) fn items_of<T: DeserializeOwned>(data: &Value) -> Option<Vec<T>> {
    Some(
        data.get("items")?
            .as_array()?
            .iter()
            .filter_map(|row| serde_json::from_value(row.clone()).ok())
            .collect(),
    )
}

pub(super) fn object_of<T: DeserializeOwned>(data: Value) -> Option<T> {
    serde_json::from_value(data).ok()
}

/// Whether an account number may go into a request path.
fn account_ok(number: &str) -> bool {
    !number.is_empty() && number.len() <= 32 && number.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// The account to trade in: the one the user named, or the only one there is. With several and
/// none named nothing is guessed: the wrong one would be traded.
fn choose<'a>(
    accounts: &'a [AccountEntry],
    wanted: Option<&str>,
    label: &str,
) -> Result<&'a AccountEntry> {
    let open: Vec<&AccountEntry> = accounts
        .iter()
        .filter(|a| !a.account.is_closed && account_ok(&a.account.account_number))
        .collect();
    let numbers = || {
        open.iter()
            .map(|a| a.account.account_number.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match wanted.map(str::trim).filter(|w| !w.is_empty()) {
        Some(wanted) => open
            .iter()
            .find(|a| a.account.account_number.eq_ignore_ascii_case(wanted))
            .copied()
            .ok_or_else(|| {
                BrokerError::invalid(format!(
                    "{label} lists no open account with that number for this sign-in. It lists: {}.",
                    numbers()
                ))
            }),
        None => match open.as_slice() {
            [only] => Ok(only),
            [] => Err(BrokerError::invalid(format!(
                "{label} lists no open account for this sign-in."
            ))),
            _ => Err(BrokerError::invalid(format!(
                "This sign-in has more than one account ({}). Enter the number of the one to trade in.",
                numbers()
            ))),
        },
    }
}

impl TastytradeConnection {
    /// Signs in and reads what the account may do. Reads only.
    pub(super) fn open(
        environment: &'static Environment,
        credentials: &Credentials,
        env: &Env,
    ) -> Result<Self> {
        let label = environment.label;
        if !environment
            .descriptor
            .missing_fields(credentials)
            .is_empty()
        {
            return Err(BrokerError::invalid(
                "Enter the client secret and the refresh token.",
            ));
        }
        let client_secret = credentials.get(FIELD_CLIENT_SECRET).unwrap_or_default();
        let refresh_token = credentials.get(FIELD_REFRESH_TOKEN).unwrap_or_default();
        // The account number is not a secret, and errors name it.
        let secrets = vec![
            client_secret.trim().to_owned(),
            refresh_token.trim().to_owned(),
        ];
        // One scrubber for both clients: what either learns (the access token), both remove.
        let scrubber = Scrubber::new(secrets.iter().map(String::as_str));
        let gap = env.request_gap(environment.descriptor.min_request_gap_ms);
        let base = env.base_url().unwrap_or(environment.base_url);
        let client = |signer: Arc<dyn RequestSigner>| {
            HttpClient::new(
                base,
                signer,
                scrubber.clone(),
                gap,
                Arc::clone(env.network()),
            )
        };
        let signer = Arc::new(TastytradeSigner::new(
            client(Arc::new(Unsigned)),
            client_secret,
            refresh_token,
            Arc::clone(&env.clock),
            label,
            environment.versioned,
        ));
        let api = Arc::new(Api::new(
            client(Arc::clone(&signer) as Arc<dyn RequestSigner>),
            Arc::clone(&signer),
            label,
        ));

        let accounts: Vec<AccountEntry> = items_of(&api.read("/customers/me/accounts", &[])?)
            .ok_or_else(|| unreadable(label, "the list of accounts"))?;
        let chosen = choose(&accounts, credentials.get(FIELD_ACCOUNT), label)?;
        let account = chosen.account.account_number.clone();
        let status: TradingStatusDto =
            object_of(api.read(&format!("/accounts/{account}/trading-status"), &[])?)
                .ok_or_else(|| unreadable(label, "the account's trading status"))?;
        // The balance is read once here, so a sign-in that cannot read it is refused now and not
        // on the first sync.
        let balance: BalanceDto =
            object_of(api.read(&format!("/accounts/{account}/balances"), &[])?)
                .ok_or_else(|| unreadable(label, "the account's balance"))?;
        if decimal(&balance.cash_balance).is_none() {
            return Err(unreadable(label, "the account's cash"));
        }

        let may_trade = signer.may_trade();
        let block = if status.is_closed {
            Some(format!("{label} says this account is closed."))
        } else if status.is_frozen {
            Some(format!("{label} has frozen this account."))
        } else if chosen.authority_level.as_deref() == Some("read-only") {
            Some("This sign-in may only read this account.".to_owned())
        } else if may_trade == Some(false) {
            Some(format!(
                "This grant has no trade scope. Make a grant with read and trade at {label} to place orders."
            ))
        } else {
            None
        };
        let name = chosen
            .account
            .nickname
            .as_deref()
            .or(chosen.account.account_type_name.as_deref())
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .unwrap_or("Account");
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: block.is_none(),
                trade_unstated: block.is_none() && may_trade.is_none(),
                // The API has no endpoint that moves funds.
                can_transfer: false,
            },
            accounts: vec![AccountRef {
                id: AccountId::new(account.as_str()),
                label: format!("{} ({account})", api.safe(name)),
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            env: environment,
            api,
            signer,
            session,
            account,
            clock: Arc::clone(&env.clock),
            ws_url: env.ws_url().unwrap_or(environment.ws_url).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            secrets,
            block,
            listed: Mutex::new(HashSet::new()),
        })
    }

    pub(super) fn block_reason(&self) -> Option<&str> {
        self.block.as_deref()
    }

    pub(super) fn path(&self, rest: &str) -> String {
        format!("/accounts/{}/{rest}", self.account)
    }

    /// The shares held long, by ticker, with what the broker itself restricts.
    fn long_positions(&self) -> Result<Vec<(String, Decimal, Decimal)>> {
        let data = self.api.read(&self.path("positions"), &[])?;
        let rows: Vec<PositionDto> =
            items_of(&data).ok_or_else(|| unreadable(self.env.label, "the positions"))?;
        Ok(rows
            .iter()
            .filter(|p| p.instrument_type == mapping::EQUITY && p.quantity_direction == "Long")
            .filter_map(|p| {
                let quantity = decimal(&p.quantity).filter(|q| *q > Decimal::ZERO)?;
                let restricted = decimal(&p.restricted_quantity).unwrap_or(Decimal::ZERO);
                Some((symbol_of(&p.symbol)?, quantity, restricted))
            })
            .collect())
    }
}

impl Connection for TastytradeConnection {
    fn broker(&self) -> BrokerId {
        self.env.descriptor.id
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let id = AccountId::new(self.account.as_str());
        let balance: BalanceDto = object_of(self.api.read(&self.path("balances"), &[])?)
            .ok_or_else(|| unreadable(self.env.label, "the account's balance"))?;
        // Cash is the dollars in the account. Buying power is not a balance: it can be several
        // times the cash on a margin account.
        let cash = decimal(&balance.cash_balance)
            .ok_or_else(|| unreadable(self.env.label, "the account's cash"))?;
        let mut balances = vec![Balance {
            account: id.clone(),
            asset: "USD".to_owned(),
            available: cash,
            held: Decimal::ZERO,
        }];
        let positions = self.long_positions()?;
        if positions.is_empty() {
            return Ok(balances);
        }
        // tastytrade states no free quantity: what working sales will take is counted here.
        let open = self.open_orders()?;
        for (symbol, quantity, restricted) in positions {
            let selling: Decimal = open
                .iter()
                .filter(|o| o.side == Side::Sell && o.product.as_str() == symbol)
                .filter_map(LiveOrder::remaining_base)
                .sum();
            let held = (selling + restricted).clamp(Decimal::ZERO, quantity);
            balances.push(Balance {
                account: id.clone(),
                asset: symbol,
                available: quantity - held,
                held,
            });
        }
        Ok(balances)
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        let now = self.clock.now_ms();
        let size = INSTRUMENT_PAGE.to_string();
        let mut specs = Vec::new();
        for page in 0..MAX_INSTRUMENT_PAGES {
            let offset = page.to_string();
            let reply = self.api.full_read(
                "/instruments/equities/active",
                &[("per-page", &size), ("page-offset", &offset)],
            )?;
            let rows: Vec<EquityDto> = reply
                .get("data")
                .and_then(items_of)
                .ok_or_else(|| unreadable(self.env.label, "the list of stocks"))?;
            specs.extend(rows.iter().filter_map(|dto| spec_from(dto, now)));
            let pages = reply
                .get("pagination")
                .and_then(|p| p.get("total-pages"))
                .and_then(Value::as_u64)
                .ok_or_else(|| unreadable(self.env.label, "the list of stocks"))?;
            if u64::try_from(page + 1).unwrap_or(u64::MAX) >= pages {
                specs.sort_by(|a, b| a.id.cmp(&b.id));
                specs.dedup_by(|a, b| a.id == b.id);
                return Ok(specs);
            }
        }
        // Better no list than one that quietly leaves stocks out.
        Err(BrokerError::new(
            ErrorKind::Transient,
            format!(
                "{} has more stocks than can be read at once.",
                self.env.label
            ),
        ))
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        let unavailable = || {
            BrokerError::unsupported(format!(
                "{id} is not a stock or ETF that {} lists, so it is not offered.",
                self.env.label
            ))
        };
        let Some(symbol) = symbol_of(id.as_str()) else {
            return Err(unavailable());
        };
        let path = format!("/instruments/equities/{}", mapping::path_segment(&symbol));
        let data = match self.api.read(&path, &[]) {
            Ok(data) => data,
            Err(error) if error.kind == ErrorKind::NotFound => return Err(unavailable()),
            Err(error) => return Err(error),
        };
        let dto: EquityDto =
            object_of(data).ok_or_else(|| unreadable(self.env.label, "the stock's rules"))?;
        spec_from(&dto, self.clock.now_ms())
            .filter(|spec| &spec.id == id)
            .ok_or_else(unavailable)
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let label = self.env.label;
        let none = || {
            BrokerError::new(
                ErrorKind::NotFound,
                "There are no prices for that stock.".to_owned(),
            )
        };
        if !self.env.has_quotes {
            return Err(BrokerError::unsupported(format!(
                "{label} serves no prices."
            )));
        }
        let symbol = symbol_of(id.as_str()).ok_or_else(none)?;
        let data = self
            .api
            .read("/market-data/by-type", &[("equity", &symbol)])?;
        let row = data
            .get("items")
            .and_then(Value::as_array)
            .and_then(|rows| {
                rows.iter()
                    .find(|r| r.get("symbol").and_then(Value::as_str) == Some(symbol.as_str()))
            })
            .ok_or_else(none)?;
        let price = |key: &str| {
            row.get(key)
                .and_then(decimal)
                .filter(|price| *price > Decimal::ZERO)
        };
        let (bid, ask, last) = (price("bid"), price("ask"), price("last"));
        if bid.is_none() && ask.is_none() && last.is_none() {
            return Err(none());
        }
        Ok(Quote {
            bid,
            ask,
            last,
            // tastytrade stamps its prices (an old stamp is how a closed market shows); one that
            // carries no time is stamped with when it was asked.
            time_ms: row
                .get("updated-at")
                .and_then(time_ms)
                .unwrap_or_else(|| self.clock.now_ms()),
        })
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if let Some(reason) = self.block_reason() {
            return Capabilities::blocked(reason);
        }
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        let tif = vec![TifKind::Day, TifKind::GoodTilCancelled];
        Capabilities {
            tradable: Tradability::Yes,
            order_types: vec![OrderType::Market, OrderType::Limit, OrderType::StopLimit],
            tif: tif.clone(),
            stop_limit_tif: tif,
            post_only: false,
            quote_sized_market: false,
            // PATCH replaces the order with a new one, atomically. Only the price changes.
            native_edit: true,
            atomic_replace: true,
            brackets: false,
        }
    }

    fn preview(&self, draft: &OrderDraft) -> Result<OrderPreview> {
        self.do_preview(draft)
    }

    fn place(&self, draft: &OrderDraft, client_id: &ClientOrderId) -> Result<PlacedOrder> {
        self.do_place(draft, client_id)
    }

    fn cancel(&self, orders: &[OrderId]) -> Result<Vec<CancelResult>> {
        self.do_cancel(orders)
    }

    fn preview_edit(&self, order: &LiveOrder, change: &OrderChange) -> Result<EditPreview> {
        self.do_preview_edit(order, change)
    }

    fn amend(&self, order: &LiveOrder, change: &OrderChange) -> Result<EditOutcome> {
        self.do_amend(order, change)
    }

    fn order(&self, id: &OrderId) -> Result<LiveOrder> {
        self.do_order(id)
    }

    fn open_orders(&self) -> Result<Vec<LiveOrder>> {
        self.do_open_orders()
    }

    fn order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>> {
        self.do_order_history(filter, cursor)
    }

    fn fills(&self, filter: &FillFilter, cursor: Option<&str>) -> Result<Page<LiveFill>> {
        self.do_fills(filter, cursor)
    }

    fn find_by_client_id(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        self.do_find(client_id, since_ms)
    }

    fn replacement_of(&self, order: &LiveOrder) -> Result<Option<OrderId>> {
        self.do_replacement_of(order)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        Ok(FeeSummary {
            tier: "Commission-free US stocks and ETFs".to_owned(),
            maker_rate: Some(Decimal::ZERO),
            taker_rate: Some(Decimal::ZERO),
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                account: self.account.clone(),
                scrubber: Scrubber::new(self.secrets.iter().map(String::as_str)),
                signer: Arc::clone(&self.signer),
                timing: self.timing,
                network: Arc::clone(&self.network),
                name: self.env.stream_name,
            },
            sink,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire::AccountDto;
    use super::*;

    fn entry(number: &str, closed: bool) -> AccountEntry {
        AccountEntry {
            account: AccountDto {
                account_number: number.to_owned(),
                is_closed: closed,
                ..AccountDto::default()
            },
            authority_level: Some("owner".to_owned()),
        }
    }

    #[test]
    fn with_several_accounts_none_is_guessed() {
        let two = [entry("5WT00001", false), entry("5WT00002", false)];
        let error = choose(&two, None, "X").map(|_| ()).unwrap_err();
        assert!(error.to_string().contains("5WT00001, 5WT00002"), "{error}");
        let chosen = choose(&two, Some(" 5wt00002 "), "X").unwrap();
        assert_eq!(chosen.account.account_number, "5WT00002");
        assert!(choose(&two, Some("nope"), "X").is_err());
        // A closed account is not one of them.
        let one = [entry("5WT00001", true), entry("5WT00002", false)];
        assert_eq!(
            choose(&one, None, "X").unwrap().account.account_number,
            "5WT00002"
        );
        assert!(choose(&[entry("../x", false)], None, "X").is_err());
    }
}
