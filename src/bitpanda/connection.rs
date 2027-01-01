//! One authenticated Fusion session.

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use super::BASE_URL;
use super::api::{self, Api};
use super::descriptor::{DESCRIPTOR, FIELD_API_KEY};
use super::mapping::spec_from;
use super::signer::ApiKeySigner;
use super::stream;
use super::wire::{AccountDto, BalanceDto, BookDto, PairDto, decimal};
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
use crate::model::pending::PendingSubmission;
use crate::model::types::{
    AccountId, AccountKind, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder,
    OrderDraft, OrderId, OrderType, Permissions, ProductId, ProductSpec, Quote, TifKind,
};
use crate::scrub::Scrubber;
use crate::secret::Credentials;
use crate::time::parse_rfc3339_ms;

/// Fusion has no way to change an order.
const NO_EDIT: &str = "Bitpanda cannot change an open order. Cancel it and place a new one.";
/// How much of the key's digest names the account.
const ACCOUNT_DIGEST_BYTES: usize = 8;

pub(super) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(super) fn unreadable(what: &str) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        format!("Bitpanda sent {what} that could not be read."),
    )
}

/// Every row as a `T`; a row that cannot be read is skipped, so one odd row never fails a whole
/// list.
pub(super) fn rows_of<T: DeserializeOwned>(rows: Vec<Value>) -> Vec<T> {
    rows.into_iter()
        .filter_map(|row| serde_json::from_value(row).ok())
        .collect()
}

/// A plain array answer.
fn array(value: Value, what: &str) -> Result<Vec<Value>> {
    match value {
        Value::Array(rows) => Ok(rows),
        _ => Err(unreadable(what)),
    }
}

/// Fusion names no account. A key's own digest stands for it, so records made with one key are
/// never looked up, or cleared, with another's (which may be another person's account).
fn account_id(key: &str) -> AccountId {
    let digest = ring::digest::digest(&ring::digest::SHA256, key.trim().as_bytes());
    let mut id = String::from("key-");
    for byte in &digest.as_ref()[..ACCOUNT_DIGEST_BYTES] {
        let _ = write!(id, "{byte:02x}");
    }
    AccountId::new(id)
}

pub struct BitpandaConnection {
    pub(super) api: Arc<Api>,
    session: Session,
    pub(super) clock: Arc<dyn Clock>,
    timing: StreamTiming,
    /// The orders this session was told of by name, with the id each answers, so a lost order is
    /// never found as one that answers another.
    pub(super) claimed: Mutex<BTreeMap<String, ClientOrderId>>,
}

impl BitpandaConnection {
    /// Checks the key. Reads only.
    pub(super) fn open(credentials: &Credentials, env: &Env) -> Result<Self> {
        if !DESCRIPTOR.missing_fields(credentials).is_empty() {
            return Err(BrokerError::new(ErrorKind::Invalid, "Enter the API key."));
        }
        let key = credentials.get(FIELD_API_KEY).unwrap_or_default();
        let signer = Arc::new(ApiKeySigner::new(key)?);
        let api = Arc::new(Api::new(HttpClient::new(
            env.base_url().unwrap_or(BASE_URL),
            signer as Arc<dyn RequestSigner>,
            Scrubber::new(credentials.secret_values()),
            env.request_gap(DESCRIPTOR.min_request_gap_ms),
            Arc::clone(env.network()),
        )));
        api.read(api::ACCOUNT, &[])?;
        // Fusion states no scopes of a key. One without Trade is refused when it places.
        let session = Session {
            permissions: Permissions {
                can_view: true,
                can_trade: true,
                trade_unstated: true,
                // The Fusion API moves nothing out of an account.
                can_transfer: false,
            },
            accounts: vec![AccountRef {
                id: account_id(key),
                label: "Bitpanda Fusion account".to_owned(),
                kind: AccountKind::Spot,
            }],
        };
        Ok(Self {
            api,
            session,
            clock: Arc::clone(&env.clock),
            timing: env.stream_timing,
            claimed: Mutex::new(BTreeMap::new()),
        })
    }

    pub(super) fn account(&self) -> Result<AccountDto> {
        serde_json::from_value(self.api.read(api::ACCOUNT, &[])?)
            .map_err(|_| unreadable("an account"))
    }

    fn pairs(&self, query: &[(&str, &str)]) -> Result<Vec<ProductSpec>> {
        let now = self.clock.now_ms();
        let rows = array(self.api.read(api::PAIRS, query)?, "a list of markets")?;
        Ok(rows_of::<PairDto>(rows)
            .iter()
            .filter_map(|pair| spec_from(pair, now))
            .collect())
    }

    /// The order book of `id`, `depth` levels a side.
    pub(super) fn book(&self, id: &ProductId, depth: &str) -> Result<BookDto> {
        // The pair is part of the path: nothing but a pair may go there.
        if super::mapping::pair_of(id.as_str()).as_deref() != Some(id.as_str()) {
            return Err(BrokerError::new(
                ErrorKind::NotFound,
                "Bitpanda does not list this market.",
            ));
        }
        serde_json::from_value(
            self.api
                .read(&api::book(id.as_str()), &[("depth", depth)])?,
        )
        .map_err(|_| unreadable("a price"))
    }

    pub(super) fn quote_of(&self, book: &BookDto) -> Quote {
        let best = |levels: &[super::wire::LevelDto]| {
            levels.first().and_then(|level| decimal(&level.price))
        };
        Quote {
            bid: best(&book.bids),
            ask: best(&book.asks),
            last: None,
            time_ms: book
                .timestamp
                .as_deref()
                .and_then(parse_rfc3339_ms)
                .unwrap_or_else(|| self.clock.now_ms()),
        }
    }
}

impl Connection for BitpandaConnection {
    fn broker(&self) -> BrokerId {
        DESCRIPTOR.id
    }

    fn session(&self) -> &Session {
        &self.session
    }

    fn balances(&self) -> Result<Vec<Balance>> {
        let account = self.session.accounts[0].id.clone();
        let rows = array(self.api.read(api::BALANCES, &[])?, "balances")?;
        Ok(rows_of::<BalanceDto>(rows)
            .into_iter()
            .map(|row| Balance {
                account: account.clone(),
                asset: row.symbol.to_ascii_uppercase(),
                available: decimal(&row.available).unwrap_or(Decimal::ZERO),
                held: decimal(&row.locked).unwrap_or(Decimal::ZERO),
            })
            .collect())
    }

    fn products(&self) -> Result<Vec<ProductSpec>> {
        self.pairs(&[])
    }

    fn product(&self, id: &ProductId) -> Result<ProductSpec> {
        self.pairs(&[("pair", id.as_str())])?
            .into_iter()
            .find(|spec| &spec.id == id)
            .ok_or_else(|| {
                BrokerError::new(ErrorKind::NotFound, "Bitpanda does not list this market.")
            })
    }

    fn quote(&self, id: &ProductId) -> Result<Quote> {
        Ok(self.quote_of(&self.book(id, "1")?))
    }

    fn capabilities(&self, spec: &ProductSpec) -> Capabilities {
        if let Some(reason) = spec.restrictions.blocked_reason() {
            return Capabilities::blocked(reason);
        }
        Capabilities {
            tradable: Tradability::Yes,
            order_types: vec![OrderType::Market, OrderType::Limit, OrderType::StopLimit],
            // Good til date exists too, but the ticket has no date to give it.
            tif: vec![TifKind::GoodTilCancelled],
            stop_limit_tif: vec![TifKind::GoodTilCancelled],
            post_only: false,
            quote_sized_market: true,
            native_edit: false,
            atomic_replace: false,
            brackets: false,
            margin: None,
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

    fn preview_edit(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditPreview> {
        Err(BrokerError::unsupported(NO_EDIT))
    }

    fn amend(&self, _order: &LiveOrder, _change: &OrderChange) -> Result<EditOutcome> {
        Err(BrokerError::unsupported(NO_EDIT))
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
        self.do_history(filter, cursor)
    }

    fn fills(&self, filter: &FillFilter, cursor: Option<&str>) -> Result<Page<LiveFill>> {
        self.do_fills(filter, cursor)
    }

    fn find_by_client_id(
        &self,
        _client_id: &ClientOrderId,
        _since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        // Never "not found": that would clear the record of an order that may be live.
        Err(BrokerError::unsupported(
            "Bitpanda keeps no order id of ours to look an order up by.",
        ))
    }

    fn find_pending(&self, entry: &PendingSubmission, _since_ms: i64) -> Result<Option<LiveOrder>> {
        self.do_find(entry)
    }

    fn fee_summary(&self) -> Result<FeeSummary> {
        let tier = self.account()?.current_tier;
        let rate = tier.as_ref().and_then(|tier| decimal(&tier.fee));
        Ok(FeeSummary {
            tier: tier
                .and_then(|tier| tier.name)
                .unwrap_or_else(|| "Bitpanda Fusion fee tier".to_owned()),
            maker_rate: rate,
            taker_rate: rate,
        })
    }

    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle> {
        Ok(stream::spawn(
            stream::Config {
                api: Arc::clone(&self.api),
                clock: Arc::clone(&self.clock),
                timing: self.timing,
            },
            sink,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_key_names_the_same_account_every_time_and_never_shows_itself() {
        let id = account_id("secret-key");
        assert_eq!(id, account_id(" secret-key "));
        assert_ne!(id, account_id("other-key"));
        assert!(!id.as_str().contains("secret"));
        assert_eq!(id.as_str().len(), "key-".len() + 2 * ACCOUNT_DIGEST_BYTES);
    }
}
