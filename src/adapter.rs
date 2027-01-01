//! What an exchange implements. A [`Broker`] is a stateless description plus a way to connect; a
//! [`Connection`] is one authenticated session. Both are blocking: they run on worker threads and
//! never on an interface thread.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use rust_decimal::Decimal;

use crate::error::{BrokerError, Result};
use crate::model::capabilities::Capabilities;
use crate::model::events::EventSink;
use crate::model::orders::{
    CancelResult, EditOutcome, EditPreview, FeeSummary, FillFilter, HistoryFilter, OrderChange,
    OrderPreview, Page, PlacedOrder,
};
use crate::model::pending::PendingSubmission;
use crate::model::position::{MarginSummary, MarginTerms, MarketMargin, Position};
use crate::model::types::{
    AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder, OrderDraft, OrderId,
    Permissions, ProductId, ProductSpec, Quote,
};
use crate::net::{Direct, Network};
use crate::secret::Credentials;

/// How a credential field is entered, so a form can render it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FieldKind {
    /// A short single-line value.
    Text,
    /// A multi-line PEM block.
    Pem,
    /// A base64 string.
    Base64,
    /// One of a fixed list, such as the region an account was registered in. The first entry is
    /// the default: a credential saved without a value for this field means the first entry, and
    /// [`Descriptor::missing_fields`] never reports it.
    Choice(&'static [FieldChoice]),
}

/// One entry of a [`FieldKind::Choice`] field.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FieldChoice {
    /// What is stored in the credential. Never shown.
    pub value: &'static str,
    /// What the interface shows.
    pub label: &'static str,
}

/// One input of a broker's connect form.
#[derive(Clone, Copy, Debug)]
pub struct CredentialField {
    /// The key in [`Credentials`].
    pub key: &'static str,
    pub label: &'static str,
    pub hint: &'static str,
    /// Hidden by default and never echoed.
    pub secret: bool,
    pub kind: FieldKind,
}

/// How a broker groups what a credential can see.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AccountModel {
    /// One account per credential.
    Flat,
    /// Portfolios under one login; a credential is scoped to one of them.
    Portfolios,
    /// Sub-accounts the user chooses between.
    SubAccounts,
}

/// The rules for the id we choose for an order before sending it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClientIdRules {
    pub max_len: usize,
    /// The broker returns the existing order when an id is reused, instead of creating a second.
    /// When `false`, a retry must look the order up first.
    pub idempotent: bool,
}

/// Static facts about a broker. The interface is drawn from these; nothing else in the application
/// needs to know a broker's name.
#[derive(Clone, Copy, Debug)]
pub struct Descriptor {
    pub id: BrokerId,
    pub display_name: &'static str,
    pub credential_fields: &'static [CredentialField],
    /// How to create a credential, one step per entry.
    pub setup_steps: &'static [&'static str],
    /// What to tick (and not tick) when creating it.
    pub permission_note: &'static str,
    pub docs_url: &'static str,
    pub client_id: ClientIdRules,
    /// The market-data source whose symbols this broker can trade (the application's own slug for
    /// it). A chart from any other source is not tradable here.
    pub market_source: &'static str,
    pub account_model: AccountModel,
    /// Whether orders sent here move real money. `false` for a test environment (a sandbox), so
    /// the interface does not call it live.
    pub real_money: bool,
    /// Whether this adapter is new and has not yet been checked against the exchange with a real
    /// key, so the interface can say so next to its name. `false` once it has been.
    pub experimental: bool,
    /// Whether the broker offers this API to customers in the United States only, so the
    /// interface can say so before anyone makes a key.
    pub us_only: bool,
    /// Whether the account holds positions on margin ([`Connection::positions`],
    /// [`Connection::margin`]) and not spot balances.
    pub positions: bool,
    /// Whether this adapter only reads. No order is placed, changed or cancelled through it, and
    /// the interface offers none of that.
    pub read_only: bool,
    /// The smallest gap between two requests to this broker's private endpoints.
    pub min_request_gap_ms: u64,
}

impl Descriptor {
    /// The fields that are missing or blank, by key.
    pub fn missing_fields(&self, credentials: &Credentials) -> Vec<&'static str> {
        self.credential_fields
            .iter()
            .filter(|field| !matches!(field.kind, FieldKind::Choice(_)))
            .filter(|field| {
                credentials
                    .get(field.key)
                    .is_none_or(|value| value.trim().is_empty())
            })
            .map(|field| field.key)
            .collect()
    }
}

/// A market as the application names it: the data source's slug and the symbol it uses.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MarketRef {
    pub source: String,
    pub symbol: String,
}

/// Which broker market a chart's market is.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProductResolution {
    /// This broker's id for the same market.
    Market(ProductId),
    /// The chart's data comes from a source this broker does not trade. Nothing is substituted.
    OtherSource { expected: &'static str },
    /// The symbol cannot be read as a market of this broker.
    Unrecognised,
}

/// What a connection learned about the credential when it was opened.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Session {
    pub permissions: Permissions,
    pub accounts: Vec<AccountRef>,
}

/// A source of the current time in milliseconds since the Unix epoch, so wake-gap and staleness
/// logic can be tested without sleeping.
pub trait Clock: Send + Sync {
    fn now_ms(&self) -> i64;

    /// Milliseconds since some fixed moment. Setting the computer's clock does not move it, so it
    /// is what a wait is measured with that must not end early.
    fn uptime_ms(&self) -> i64 {
        static START: OnceLock<Instant> = OnceLock::new();
        let since = START.get_or_init(Instant::now).elapsed().as_millis();
        i64::try_from(since).unwrap_or(i64::MAX)
    }
}

/// What a connection read and decided about one order right before it is recorded and sent.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Prepared {
    /// The worst price a market order is sent with, where the venue has to be given one.
    pub worst_price: Option<Decimal>,
    /// The time, on the venue's clock, after which the venue refuses the order. Set by
    /// [`crate::submit`] from [`Connection::order_deadline_ms`], once nothing more has to be read.
    pub expires_ms: Option<i64>,
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| {
                i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
            })
    }
}

/// How an account stream paces itself. The defaults suit production; tests use
/// [`StreamTiming::fast`].
#[derive(Clone, Copy, Debug)]
pub struct StreamTiming {
    /// How long one blocking read waits before the stream checks its flags.
    pub read_timeout: Duration,
    /// How long without any data before the stream is considered dead.
    pub max_silence: Duration,
    pub backoff_initial: Duration,
    pub backoff_max: Duration,
}

impl Default for StreamTiming {
    fn default() -> Self {
        Self {
            read_timeout: Duration::from_secs(1),
            max_silence: Duration::from_secs(20),
            backoff_initial: Duration::from_secs(1),
            backoff_max: Duration::from_secs(30),
        }
    }
}

impl StreamTiming {
    /// Short intervals, for tests.
    pub fn fast() -> Self {
        Self {
            read_timeout: Duration::from_millis(50),
            max_silence: Duration::from_millis(600),
            backoff_initial: Duration::from_millis(30),
            backoff_max: Duration::from_millis(120),
        }
    }
}

/// The environment a connection runs in.
#[derive(Clone)]
pub struct Env {
    pub clock: Arc<dyn Clock>,
    pub stream_timing: StreamTiming,
    network: Arc<dyn Network>,
    base_url: Option<String>,
    ws_url: Option<String>,
    request_gap: Option<Duration>,
}

impl Default for Env {
    fn default() -> Self {
        Self {
            clock: Arc::new(SystemClock),
            stream_timing: StreamTiming::default(),
            network: Arc::new(Direct),
            base_url: None,
            ws_url: None,
            request_gap: None,
        }
    }
}

impl Env {
    pub fn with_clock(mut self, clock: Arc<dyn Clock>) -> Self {
        self.clock = clock;
        self
    }

    /// Routes every connection through `network` instead of connecting directly. The network is
    /// consulted again for each request, so it can change its answer while connections are open.
    #[must_use]
    pub fn with_network(mut self, network: Arc<dyn Network>) -> Self {
        self.network = network;
        self
    }

    /// The network connections are made through ([`Direct`] unless [`Env::with_network`] set one).
    pub fn network(&self) -> &Arc<dyn Network> {
        &self.network
    }

    /// Points the adapter at a local mock exchange. Present only in debug and test builds, and
    /// even there only a loopback address is honoured (see [`Env::base_url`]): a signed token must
    /// never be sendable to another host because of a setting.
    #[cfg(any(test, feature = "testing", debug_assertions))]
    #[must_use]
    pub fn with_loopback_base_url(mut self, url: impl Into<String>) -> Self {
        self.base_url = Some(url.into());
        self
    }

    /// Points the account stream at a local mock. Same limits as
    /// [`Env::with_loopback_base_url`].
    #[cfg(any(test, feature = "testing", debug_assertions))]
    #[must_use]
    pub fn with_loopback_ws_url(mut self, url: impl Into<String>) -> Self {
        self.ws_url = Some(url.into());
        self
    }

    /// Spaces requests by less than the broker's minimum gap, so tests against a mock run fast.
    /// Present only in debug and test builds.
    #[cfg(any(test, feature = "testing", debug_assertions))]
    #[must_use]
    pub fn with_request_gap(mut self, gap: Duration) -> Self {
        self.request_gap = Some(gap);
        self
    }

    /// The gap between requests: the broker's own minimum unless a test lowered it.
    pub fn request_gap(&self, descriptor_ms: u64) -> Duration {
        self.request_gap
            .unwrap_or_else(|| Duration::from_millis(descriptor_ms))
    }

    #[must_use]
    pub fn with_stream_timing(mut self, timing: StreamTiming) -> Self {
        self.stream_timing = timing;
        self
    }

    /// The override, if there is one and it names a loopback host.
    pub fn base_url(&self) -> Option<&str> {
        self.base_url
            .as_deref()
            .filter(|url| crate::http::is_loopback_url(url))
    }

    /// The stream address override, if there is one and it names a loopback host.
    pub fn ws_url(&self) -> Option<&str> {
        self.ws_url
            .as_deref()
            .filter(|url| crate::http::is_loopback_url(url))
    }
}

/// A running account stream. Stopping it (or dropping it) ends its thread.
pub struct StreamHandle {
    stop: Arc<AtomicBool>,
    reconnect: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StreamHandle {
    pub fn new(stop: Arc<AtomicBool>, reconnect: Arc<AtomicBool>, thread: JoinHandle<()>) -> Self {
        Self {
            stop,
            reconnect,
            thread: Some(thread),
        }
    }

    /// Drops the current socket and connects again at once (after the machine woke, say).
    pub fn reconnect(&self) {
        self.reconnect.store(true, Ordering::SeqCst);
    }

    /// Stops the stream and waits for its thread.
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        // Do not wait for the thread here: it notices the flag within one read timeout.
        self.stop.store(true, Ordering::SeqCst);
    }
}

/// One exchange.
pub trait Broker: Send + Sync {
    fn descriptor(&self) -> &'static Descriptor;

    /// Maps a chart's market to this broker's product, without any network call.
    fn resolve_market(&self, market: &MarketRef) -> ProductResolution;

    /// Checks the credentials and opens a session. Reads only: nothing is placed or changed.
    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>>;
}

fn no_leverage() -> BrokerError {
    BrokerError::unsupported("Leverage cannot be read or changed here.")
}

/// One authenticated session with a broker.
pub trait Connection: Send + Sync {
    fn broker(&self) -> BrokerId;

    fn session(&self) -> &Session;

    /// Every holding in the credential's account(s), available and held separately.
    fn balances(&self) -> Result<Vec<Balance>>;

    /// Every open position, for a venue whose [`Descriptor::positions`] is set.
    fn positions(&self) -> Result<Vec<Position>> {
        Ok(Vec::new())
    }

    /// The open positions in one market, read now: what an order is checked against right before it
    /// is sent. At most two, a long and a short, where the venue allows both.
    fn positions_in(&self, product: &ProductId) -> Result<Vec<Position>> {
        let mut positions = self.positions()?;
        positions.retain(|position| &position.product == product);
        Ok(positions)
    }

    /// The leverage and margin mode in force in one market, and what it allows.
    fn market_margin(&self, product: &ProductId) -> Result<MarketMargin> {
        let _ = product;
        Err(no_leverage())
    }

    /// Changes a market's leverage or margin mode, for the open position too. **Sent once, never
    /// retried.** The caller has checked the change against [`Connection::market_margin`]; a failure
    /// to complete the exchange is `ErrorKind::OutcomeUnknown`, which reading that again settles.
    fn set_leverage(&self, product: &ProductId, terms: &MarginTerms) -> Result<()> {
        let _ = (product, terms);
        Err(no_leverage())
    }

    /// The margin behind the positions, one entry for each settlement asset.
    fn margin(&self) -> Result<Vec<MarginSummary>> {
        Ok(Vec::new())
    }

    /// Every market the account may see, with its rules.
    fn products(&self) -> Result<Vec<ProductSpec>>;

    /// One market's rules, fresh from the broker.
    fn product(&self, id: &ProductId) -> Result<ProductSpec>;

    /// The best prices the broker would trade at now.
    fn quote(&self, id: &ProductId) -> Result<Quote>;

    /// What can be done in this market with this credential. Pure: computed from the spec and the
    /// session's permissions.
    fn capabilities(&self, spec: &ProductSpec) -> Capabilities;

    /// What the broker says `draft` would do. Places nothing.
    fn preview(&self, draft: &OrderDraft) -> Result<OrderPreview>;

    /// Places an order under `client_id`. **Sent once, never retried.** A failure to complete the
    /// exchange is `ErrorKind::OutcomeUnknown`; resolve it with [`Connection::find_by_client_id`]
    /// (see `submit`), never by sending again blindly.
    fn place(&self, draft: &OrderDraft, client_id: &ClientOrderId) -> Result<PlacedOrder>;

    /// Asks the broker to cancel orders. A `Requested` result is not a cancellation: the order
    /// stays live until its own status says otherwise.
    fn cancel(&self, orders: &[OrderId]) -> Result<Vec<CancelResult>>;

    /// What an edit would do. Places and changes nothing. An error of kind `Unsupported` says the
    /// order cannot be edited, with the reason.
    fn preview_edit(&self, order: &LiveOrder, change: &OrderChange) -> Result<EditPreview>;

    /// Changes an open order in place (or replaces it atomically). Never cancel-and-place.
    fn amend(&self, order: &LiveOrder, change: &OrderChange) -> Result<EditOutcome>;

    /// One order, fresh from the broker.
    fn order(&self, id: &OrderId) -> Result<LiveOrder>;

    /// Every order that may still trade.
    fn open_orders(&self) -> Result<Vec<LiveOrder>>;

    fn order_history(
        &self,
        filter: &HistoryFilter,
        cursor: Option<&str>,
    ) -> Result<Page<LiveOrder>>;

    fn fills(&self, filter: &FillFilter, cursor: Option<&str>) -> Result<Page<LiveFill>>;

    /// Reads and decides everything an order needs before it can be sent, and sends nothing: an
    /// error here means that nothing left this computer. What takes time belongs here and not in
    /// [`Connection::place_prepared`], since the order's time runs from the end of it.
    fn prepare(&self, draft: &OrderDraft) -> Result<Prepared> {
        let _ = draft;
        Ok(Prepared::default())
    }

    /// Until when, on the venue's own clock, it would accept an order sent now. `None` where an
    /// order carries no such limit. Asks nothing.
    fn order_deadline_ms(&self) -> Option<i64> {
        None
    }

    /// The venue's time, as far as it is known without asking, for comparing with
    /// [`Connection::order_deadline_ms`]. Never this computer's clock.
    fn venue_now_ms(&self) -> Option<i64> {
        None
    }

    /// [`Connection::place`] with what [`Connection::prepare`] found. The same promises: sent once,
    /// never repeated.
    fn place_prepared(
        &self,
        draft: &OrderDraft,
        client_id: &ClientOrderId,
        prepared: &Prepared,
    ) -> Result<PlacedOrder> {
        let _ = prepared;
        self.place(draft, client_id)
    }

    /// The order placed under `client_id` at or after `since_ms`, if the broker lists one.
    fn find_by_client_id(
        &self,
        client_id: &ClientOrderId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>>;

    /// [`Connection::find_by_client_id`] for an order that was meant for `product`. A broker whose
    /// lookups are per market needs to be told which; the default ignores it.
    fn find_submission(
        &self,
        client_id: &ClientOrderId,
        product: &ProductId,
        since_ms: i64,
    ) -> Result<Option<LiveOrder>> {
        let _ = product;
        self.find_by_client_id(client_id, since_ms)
    }

    /// The order an unresolved submission led to, at or after `since_ms`. The default asks by
    /// client order id ([`Connection::find_submission`]). A broker that keeps no id of ours has
    /// only the order's own terms to go by, and overrides this.
    fn find_pending(&self, entry: &PendingSubmission, since_ms: i64) -> Result<Option<LiveOrder>> {
        self.find_submission(&entry.client_id, &entry.draft.product, since_ms)
    }

    /// The order that replaced `order`, for a broker whose edit ends the old order under a new id.
    /// Used when the answer to an edit was lost: the runtime follows it, so the new order (which
    /// may already have filled) is not missed. The default knows of none.
    fn replacement_of(&self, order: &LiveOrder) -> Result<Option<OrderId>> {
        let _ = order;
        Ok(None)
    }

    fn fee_summary(&self) -> Result<FeeSummary>;

    /// Starts the live account stream. Events arrive on the stream's own thread through `sink`;
    /// it reconnects by itself (with backoff and jitter) until the handle is stopped.
    fn open_stream(&self, sink: Arc<dyn EventSink>) -> Result<StreamHandle>;
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIELDS: &[CredentialField] = &[
        CredentialField {
            key: "a",
            label: "A",
            hint: "",
            secret: false,
            kind: FieldKind::Text,
        },
        CredentialField {
            key: "b",
            label: "B",
            hint: "",
            secret: true,
            kind: FieldKind::Pem,
        },
    ];

    fn descriptor() -> Descriptor {
        Descriptor {
            id: BrokerId::new("test"),
            display_name: "Test",
            credential_fields: FIELDS,
            setup_steps: &[],
            permission_note: "",
            docs_url: "",
            client_id: ClientIdRules {
                max_len: 64,
                idempotent: true,
            },
            market_source: "test",
            account_model: AccountModel::Flat,
            real_money: true,
            experimental: false,
            us_only: false,
            positions: false,
            read_only: false,
            min_request_gap_ms: 100,
        }
    }

    #[test]
    fn missing_fields_lists_blank_and_absent_keys() {
        let descriptor = descriptor();
        assert_eq!(
            descriptor.missing_fields(&Credentials::new()),
            vec!["a", "b"]
        );
        let partial = Credentials::new().with("a", "x").with("b", "  ");
        assert_eq!(descriptor.missing_fields(&partial), vec!["b"]);
        let full = Credentials::new().with("a", "x").with("b", "y");
        assert!(descriptor.missing_fields(&full).is_empty());
    }

    #[test]
    fn a_base_url_override_is_honoured_for_loopback_only() {
        let local = Env::default().with_loopback_base_url("http://127.0.0.1:9999");
        assert_eq!(local.base_url(), Some("http://127.0.0.1:9999"));
        let remote = Env::default().with_loopback_base_url("https://evil.example.com");
        assert_eq!(remote.base_url(), None);
        let sneaky = Env::default().with_loopback_base_url("http://127.0.0.1.evil.example.com");
        assert_eq!(sneaky.base_url(), None);
        assert_eq!(Env::default().base_url(), None);
    }
}
