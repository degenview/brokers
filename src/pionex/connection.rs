//! One authenticated Pionex session.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rust_decimal::Decimal;
use serde_json::Value;

use super::api::{self, Api, is_unknown_market, is_unlisted};
use super::descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_API_SECRET};
use super::mapping::{spec_from, symbol_of};
use super::memory::{Catalogue, Memory};
use super::signer::PionexSigner;
use super::stream;
use super::wire::{BalanceDto, SymbolDto, list_of, parse_decimal, positive, read_rows, scalar};
use super::{BASE_URL, WS_URL};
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
    OrderDraft, OrderId, OrderType, Permissions, ProductId, ProductSpec, Quote, TifKind,
};
use crate::net::Network;
use crate::scrub::Scrubber;
use crate::secret::Credentials;

/// How long a list of markets just read is used again instead of reading another (a weight of 5):
/// connecting reads one, and so does whoever connected right after.
const CATALOGUE_FRESH_MS: i64 = 60_000;

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Pionex sent {what} that could not be read."),
    )
}

pub struct PionexConnection {
    pub(super) api: Arc<Api>,
    signer: Arc<PionexSigner>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    ws_url: String,
    timing: StreamTiming,
    network: Arc<dyn Network>,
    pub(super) memory: Arc<Mutex<Memory>>,
}

/// A name for the account that is the same for the same key every time and shows nothing of it:
/// Pionex documents no call that names the account, and the journal of unconfirmed orders is
/// scoped to whatever this is.
pub(super) fn account_fingerprint(api_key: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, api_key.trim().as_bytes());
    let hex: String = digest.as_ref()[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("key-{hex}")
}

impl PionexConnection {
    /// Checks the key by reading the balances. Reads only.
    pub fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        if !DESCRIPTOR.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "Enter the API key and the API secret.",
            ));
        }
        let key = credentials.get(FIELD_API_KEY).unwrap_or_default();
        let secret = credentials.get(FIELD_API_SECRET).unwrap_or_default();
        let signer = Arc::new(PionexSigner::new(key, secret));
        let unit = env.request_gap(DESCRIPTOR.min_request_gap_ms);
        let http = HttpClient::new(
            env.base_url().unwrap_or(BASE_URL),
            Arc::clone(&signer) as Arc<dyn RequestSigner>,
            Scrubber::new(credentials.secret_values()),
            // The weights set the pace (see `api::Pacer`).
            std::time::Duration::ZERO,
            Arc::clone(env.network()),
        );
        let connection = Self {
            api: Arc::new(Api::new(http, Arc::clone(&env.clock), unit)),
            session: Session {
                permissions: Permissions {
                    can_view: true,
                    // Nothing Pionex answers says whether a key may trade: a key that may not is
                    // refused when it tries (PERMISSION_DENIED).
                    can_trade: true,
                    trade_unstated: true,
                    // This crate never asks for, and never uses, the right to move funds.
                    can_transfer: false,
                },
                accounts: vec![AccountRef {
                    id: AccountId::new(account_fingerprint(signer.api_key())),
                    label: "Pionex trading account".to_owned(),
                    kind: AccountKind::Spot,
                }],
            },
            signer,
            clock: Arc::clone(&env.clock),
            ws_url: env.ws_url().unwrap_or(WS_URL).to_owned(),
            timing: env.stream_timing,
            network: Arc::clone(env.network()),
            memory: Arc::new(Mutex::new(Memory::default())),
        };
        connection.read_balances()?;
        // Which coin and which steps a market has is needed to read orders and to choose markets.
        // Whoever connected reads the markets next and is told if that fails.
        let _ = connection.read_catalogue();
        Ok(connection)
    }

    fn read_balances(&self) -> Result<Vec<BalanceDto>> {
        let data = self.api.read(api::BALANCES, &[])?;
        let rows: Vec<BalanceDto> =
            read_rows(list_of(&data, "balances").ok_or_else(|| unreadable("the balances"))?);
        lock(&self.memory).set_balances(&rows);
        Ok(rows)
    }

    fn read_catalogue(&self) -> Result<Vec<ProductSpec>> {
        let data = self.api.read(api::SYMBOLS, &[("type", "SPOT")])?;
        let rows: Vec<SymbolDto> =
            read_rows(list_of(&data, "symbols").ok_or_else(|| unreadable("the list of markets"))?);
        let specs = self.keep_rules(&rows);
        if specs.is_empty() {
            return Err(unreadable("the list of markets"));
        }
        lock(&self.memory).catalogue = Some(Catalogue {
            read_ms: self.clock.now_ms(),
            specs: specs.clone(),
        });
        Ok(specs)
    }

    fn keep_rules(&self, rows: &[SymbolDto]) -> Vec<ProductSpec> {
        let now = self.clock.now_ms();
        let mut memory = lock(&self.memory);
        let mut specs: Vec<ProductSpec> = rows
            .iter()
            .filter_map(|row| spec_from(row, now))
            .map(|(spec, rules)| {
                memory.set_rules(spec.id.as_str(), rules);
                spec
            })
            .collect();
        specs.sort_by(|a, b| a.id.cmp(&b.id));
        specs
    }

    /// The first row of `path`'s `tickers` for a market, or `None` when Pionex has no such market.
    fn ticker(&self, path: &str, market: &str) -> Result<Option<Value>> {
        match self.api.read(path, &[("symbol", market)]) {
            Ok(data) => Ok(list_of(&data, "tickers")
                .and_then(|rows| rows.iter().find(|row| row["symbol"] == market))
                .cloned()),
            Err(error) if is_unknown_market(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// What each market of `quote` traded in a day, in that coin. Nothing when it cannot be read:
    /// it only orders a search.
    pub(super) fn turnover(&self, quote: &str) -> HashMap<String, Decimal> {
        let Ok(data) = self.api.read(api::TICKERS, &[("type", "SPOT")]) else {
            return HashMap::new();
        };
        let ending = format!("_{quote}");
        list_of(&data, "tickers")
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let market = scalar(row.get("symbol")?);
                let amount = parse_decimal(&scalar(row.get("amount")?))?;
                market.ends_with(&ending).then_some((market, amount))
            })
            .collect()
    }
}

impl Connection for PionexConnection {
    fn broker(&self) -> BrokerId {
        super::descriptor::ID
    }

    fn session(&self) -> &Session {
        &self.session
    }

    /// The trading account's coins. What sits in bots and in earn products is not part of it.
    fn balances(&self) -> Result<Vec<Balance>> {
        let account = self
            .session
            .accounts
            .first()
            .map(|account| account.id.clone())
            .unwrap_or_default();
        Ok(self
            .read_balances()?
            .into_iter()
            .filter_map(|row| {
                let available = parse_decimal(&row.free)?;
                let held = parse_decimal(&row.frozen).unwrap_or(Decimal::ZERO);
                (!row.coin.is_empty() && (available > Decimal::ZERO || held > Decimal::ZERO)).then(
                    || Balance {
                        account: account.clone(),
                        asset: row.coin.to_ascii_uppercase(),
                        available,
                        held,
                    },
                )
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        let now = self.clock.now_ms();
        if let Some(catalogue) = &lock(&self.memory).catalogue
            && (0..CATALOGUE_FRESH_MS).contains(&(now - catalogue.read_ms))
        {
            return Ok(catalogue.specs.clone());
        }
        self.read_catalogue()
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        let unavailable = || {
            BrokerError::new(
                ErrorKind::Unsupported,
                format!("{id} is not a spot market that Pionex lists, so it is not offered."),
            )
        };
        let market = symbol_of(id.as_str())
            .filter(|market| market == id.as_str())
            .ok_or_else(unavailable)?;
        let data = match self.api.read(api::SYMBOLS, &[("symbols", &market)]) {
            Ok(data) => data,
            Err(error) if is_unlisted(&error) => {
                lock(&self.memory).forget(&market);
                return Err(unavailable());
            }
            Err(error) => return Err(error),
        };
        let rows: Vec<SymbolDto> =
            read_rows(list_of(&data, "symbols").ok_or_else(|| unreadable("the market's rules"))?);
        self.keep_rules(&rows)
            .into_iter()
            .find(|spec| &spec.id == id)
            .ok_or_else(unavailable)
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        let none = || BrokerError::new(ErrorKind::NotFound, "There are no prices for that market.");
        let market = symbol_of(id.as_str())
            .filter(|market| market == id.as_str())
            .ok_or_else(none)?;
        let book = self.ticker(api::BOOK_TICKERS, &market)?.ok_or_else(none)?;
        let price = |row: &Value, name: &str| row.get(name).map(scalar).and_then(|p| positive(&p));
        let (bid, ask) = (price(&book, "bidPrice"), price(&book, "askPrice"));
        // The last price is a second request; the best prices are what an order needs, so a
        // failure of it is not one of the quote.
        let last = self
            .ticker(api::TICKERS, &market)
            .ok()
            .flatten()
            .and_then(|row| price(&row, "close"));
        if bid.is_none() && ask.is_none() && last.is_none() {
            return Err(none());
        }
        Ok(Quote {
            bid,
            ask,
            last,
            time_ms: self.clock.now_ms(),
        })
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

    fn preview_edit(&self, _: &LiveOrder, _: &OrderChange) -> Result<EditPreview> {
        Err(no_edits())
    }

    fn amend(&self, _: &LiveOrder, _: &OrderChange) -> Result<EditOutcome> {
        Err(no_edits())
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
        self.do_find(client_id, None, since_ms)
    }

    fn find_submission(
        &self,
        client_id: &ClientOrderId,
        product: &ProductId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        self.do_find(client_id, Some(product), since_ms)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        Err(BrokerError::unsupported(
            "Pionex does not tell applications which fee rates an account pays. Each trade states its fee.",
        ))
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                url: self.ws_url.clone(),
                api: Arc::clone(&self.api),
                signer: Arc::clone(&self.signer),
                timing: self.timing,
                network: Arc::clone(&self.network),
                memory: Arc::clone(&self.memory),
            },
            sink,
        ))
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        Capabilities {
            tradable: Tradability::Yes,
            order_types: vec![OrderType::Market, OrderType::Limit],
            tif: vec![TifKind::GoodTilCancelled, TifKind::ImmediateOrCancel],
            stop_limit_tif: Vec::new(),
            post_only: false,
            // A market buy is an amount to spend.
            quote_sized_market: true,
            native_edit: false,
            atomic_replace: false,
            brackets: false,
        }
    }
}

fn no_edits() -> BrokerError {
    BrokerError::unsupported("Pionex cannot change an order. Cancel this one and place a new one.")
}
