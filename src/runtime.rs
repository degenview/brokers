//! One broker, kept in sync, on one worker thread.
//!
//! [`BrokerRuntime`] owns the connection, the account stream and the [`Book`]. An interface never
//! calls the network: it sends a request and gets a [`Pending`] it polls, and it reads the latest
//! [`BrokerSnapshot`] (an `Arc`, replaced whole, so reading never blocks on a request).
//!
//! The broker is the source of truth. State is built from a REST read plus the live stream, and
//! read again whenever the two may have diverged: a reconnect, a missed message, the machine
//! waking from sleep, an order whose submission outcome is unknown, and on a slow timer as a
//! backstop. Stream messages that arrive while a read is running are applied after it, in order,
//! so nothing falls in the gap between the snapshot and the stream.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::adapter::{Broker, Clock, Connection, Env, Session, StreamHandle};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::capabilities::Capabilities;
use crate::model::events::{EventSink, StreamEvent};
use crate::model::orders::{
    CancelOutcome, CancelResult, EditOutcome, EditPreview, EditWorld, FeeSummary, FillFilter,
    HistoryFilter, OrderChange, OrderFingerprint, OrderPreview, Page, PlacedOrder,
};
use crate::model::pending::{PendingJournal, PendingSubmission, new_client_order_id};
use crate::model::position::{LeverageChange, MarginSummary, MarketMargin, Position};
use crate::model::quotes::QuoteBoard;
use crate::model::reducer::{Book, Notice, NoticeKind, OrderView, Source};
use crate::model::types::{
    AccountId, AccountRef, Balance, BrokerId, ClientOrderId, LiveFill, LiveOrder, OrderDraft,
    OrderId, OrderStatus, ProductId, ProductSpec, Quote,
};
use crate::model::validate::validate_draft;
use crate::secret::Credentials;
use crate::submit;

/// Each runtime started in this process gets the next number, so an interface can tell a runtime
/// that replaced another from one that is merely the same broker again.
static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);

/// Asked to redraw. Called from the worker thread; must not block.
pub trait Waker: Send + Sync {
    fn wake(&self);
}

/// Receives each [`Notice`] exactly once (never for the initial listing, never twice for a replayed
/// message).
pub trait NoticeSink: Send + Sync {
    fn notice(&self, notice: Notice);
}

#[derive(Clone)]
pub struct RuntimeConfig {
    pub env: Env,
    pub journal: Arc<dyn PendingJournal>,
    pub waker: Arc<dyn Waker>,
    pub notices: Arc<dyn NoticeSink>,
    /// State is read again this often while everything looks healthy.
    pub safety_poll: Duration,
    /// Unresolved submissions are looked up this often.
    pub reconcile_every: Duration,
    /// A gap this long between two ticks means the machine slept.
    pub wake_gap: Duration,
    /// How often the worker wakes with nothing to do.
    pub tick: Duration,
    /// The least time between two full reads, so a flapping stream cannot hammer the API.
    pub min_sync_gap: Duration,
    /// The least time between two reads of positions that are on screen.
    pub positions_every: Duration,
}

impl RuntimeConfig {
    pub fn new(
        env: Env,
        journal: Arc<dyn PendingJournal>,
        waker: Arc<dyn Waker>,
        notices: Arc<dyn NoticeSink>,
    ) -> Self {
        Self {
            env,
            journal,
            waker,
            notices,
            safety_poll: Duration::from_secs(60),
            reconcile_every: Duration::from_secs(15),
            wake_gap: Duration::from_secs(5),
            tick: Duration::from_secs(1),
            min_sync_gap: Duration::from_secs(5),
            positions_every: Duration::from_secs(5),
        }
    }

    /// Short intervals, for tests.
    #[must_use]
    pub fn fast(mut self) -> Self {
        self.safety_poll = Duration::from_millis(400);
        self.reconcile_every = Duration::from_millis(100);
        self.wake_gap = Duration::from_millis(300);
        self.tick = Duration::from_millis(15);
        self.min_sync_gap = Duration::from_millis(40);
        self.positions_every = Duration::from_millis(60);
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Status {
    /// Opening the connection.
    Connecting,
    /// Reading balances and orders.
    Syncing,
    /// In sync, and the stream is up.
    Live,
    /// The stream or the network is down; state shown may be behind. Trying again.
    Reconnecting {
        since_ms: i64,
        reason: String,
    },
    /// The broker refused the credentials, or they lack permission. Not retried: the user must act.
    Failed(BrokerError),
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PendingState {
    /// Being sent now.
    Sending,
    /// Sent, and we do not know whether the broker took it.
    Unknown,
}

/// An order that has been asked for and is not yet confirmed either way.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingView {
    pub client_id: ClientOrderId,
    pub draft: OrderDraft,
    pub created_ms: i64,
    pub state: PendingState,
}

/// Why a new order cannot be placed in a market through this connection right now. The checks are in
/// this order, and the first that fails is the reason, so the sentence an interface shows is always
/// the most basic thing wrong.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OrderBlock {
    /// Connecting, syncing, reconnecting or stopped: orders are paused until it is live again.
    NotLive,
    /// The broker refused the credentials or the connection failed for good: the user must act.
    NeedsAttention,
    /// The record of orders waiting for confirmation cannot be read, so an order that may be live
    /// could be missing from it.
    JournalUnreadable,
    /// The credential can view but not trade.
    ViewOnly,
    /// The market's rules have not been read yet.
    RulesNotRead,
    /// The market list is loaded and this market is not on it.
    MarketNotOffered,
    /// The broker's own words for why this market cannot be traded with this account.
    MarketNotTradable(&'static str),
}

/// Said when the broker marks a market untradable without saying why.
pub const NOT_TRADABLE: &str = "Trading is not available in this market right now.";

/// Everything an interface needs to draw, as of one moment.
#[derive(Clone, Debug)]
pub struct BrokerSnapshot {
    /// Rises whenever anything here changes.
    pub revision: u64,
    /// Which runtime this is: unique in the process, and never reused. A preview, a quote or a
    /// confirmation made against one generation says nothing about the next.
    pub generation: u64,
    /// How often this runtime has become live: it rises when the connection is back after it was
    /// lost, however short that was. Anything can have happened to the account in between, so what
    /// the broker said of an order before says nothing after.
    pub connected: u64,
    pub broker: BrokerId,
    pub status: Status,
    pub session: Option<Session>,
    /// The account this runtime trades in, once connected. Every order sent, previewed or edited
    /// through it is for this account and no other.
    pub account: Option<AccountRef>,
    /// Unconfirmed orders in the journal that belong to another account (or to none we can name).
    /// They are never looked up, settled or sent again from here; they wait for their own account.
    pub held_elsewhere: usize,
    pub balances: Vec<Balance>,
    pub balances_ms: Option<i64>,
    /// Open positions, as last read, and the margin behind them. Empty for a venue without
    /// positions. A read that fails keeps the last answer; `positions_ms` says how old it is.
    pub positions: Vec<Position>,
    pub margin: Vec<MarginSummary>,
    pub positions_ms: Option<i64>,
    pub orders: Vec<OrderView>,
    pub fills: Vec<LiveFill>,
    pub pending: Vec<PendingView>,
    pub products: Arc<Vec<ProductSpec>>,
    /// What can be done in each market in `products` with this credential, computed when the
    /// market's rules are read. A market missing here has not been read yet.
    pub capabilities: Arc<HashMap<ProductId, Capabilities>>,
    pub fees: Option<FeeSummary>,
    pub last_sync_ms: Option<i64>,
    pub last_error: Option<String>,
    /// The record of orders sent and not yet confirmed cannot be read. Orders that may be live are
    /// then invisible, so **no new order is accepted** until it can be read again; reading,
    /// cancelling and editing keep working.
    pub journal_error: Option<BrokerError>,
}

impl BrokerSnapshot {
    fn empty(broker: BrokerId) -> Self {
        Self {
            revision: 0,
            generation: 0,
            connected: 0,
            broker,
            status: Status::Connecting,
            session: None,
            account: None,
            held_elsewhere: 0,
            balances: Vec::new(),
            balances_ms: None,
            positions: Vec::new(),
            margin: Vec::new(),
            positions_ms: None,
            orders: Vec::new(),
            fills: Vec::new(),
            pending: Vec::new(),
            products: Arc::new(Vec::new()),
            capabilities: Arc::new(HashMap::new()),
            fees: None,
            last_sync_ms: None,
            last_error: None,
            journal_error: None,
        }
    }

    pub fn product(&self, id: &ProductId) -> Option<&ProductSpec> {
        self.products.iter().find(|p| &p.id == id)
    }

    pub fn capabilities_of(&self, id: &ProductId) -> Option<&Capabilities> {
        self.capabilities.get(id)
    }

    /// The order with this id, with the account, connection and market rules an edit of it is read
    /// against. The order is `None` when it is not in the book.
    pub fn edit_world(&self, order: &OrderId) -> EditWorld {
        let order = self
            .orders
            .iter()
            .find(|view| &view.order.id == order)
            .map(|view| view.order.clone());
        EditWorld {
            spec: order
                .as_ref()
                .and_then(|order| self.product(&order.product))
                .cloned(),
            order,
            account: self.account.as_ref().map(|account| account.id.clone()),
            generation: self.generation,
        }
    }

    /// Why a new order cannot be placed in `product` now, or `None` when it can: the connection must
    /// be live and healthy, the record of unconfirmed orders readable, the credential allowed to
    /// trade, and the broker must list the market and say it can be traded. (Whether a *chart's*
    /// market is this product, and replay, are the interface's questions.)
    pub fn order_block(&self, product: &ProductId) -> Option<OrderBlock> {
        match &self.status {
            Status::Live => {}
            Status::Failed(_) => return Some(OrderBlock::NeedsAttention),
            _ => return Some(OrderBlock::NotLive),
        }
        if self.journal_error.is_some() {
            return Some(OrderBlock::JournalUnreadable);
        }
        if !self
            .session
            .as_ref()
            .is_some_and(|session| session.permissions.can_trade)
        {
            return Some(OrderBlock::ViewOnly);
        }
        match self.capabilities_of(product) {
            // Not read yet is different from not on the list: once the market list is loaded, a
            // market missing from it never will be, so it must not read as "reading" for ever.
            None if self.capabilities.is_empty() => Some(OrderBlock::RulesNotRead),
            None => Some(OrderBlock::MarketNotOffered),
            Some(caps) if !caps.is_tradable() => Some(OrderBlock::MarketNotTradable(
                self.product(product)
                    .and_then(|spec| spec.restrictions.blocked_reason())
                    .unwrap_or(NOT_TRADABLE),
            )),
            Some(_) => None,
        }
    }

    pub fn working_orders(&self) -> impl Iterator<Item = &OrderView> {
        self.orders.iter().filter(|v| v.order.status.is_working())
    }

    /// Whether the broker is connected and in sync.
    pub fn is_live(&self) -> bool {
        self.status == Status::Live
    }

    /// Whether a new order may be sent now: connected, in sync, and the record of unconfirmed
    /// orders readable.
    pub fn can_send_orders(&self) -> bool {
        self.is_live() && self.journal_error.is_none()
    }
}

/// What looking an unconfirmed order up found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LookedUp {
    /// The broker has it, in this state: it may rest, have filled, or be over already.
    Found(OrderStatus),
    /// The broker does not have it, and has had its time to list it: past the end of an order that
    /// carries one, else two minutes of waiting. Its record is closed.
    NotPlaced,
    /// The broker does not list it, and it could still arrive. It stays unconfirmed.
    NotListedYet,
}

/// A request in flight. Poll it from the interface's frame loop.
pub struct Pending<T>(Receiver<Result<T>>);

impl<T> Pending<T> {
    #[cfg(test)]
    pub(crate) fn from_receiver(receiver: Receiver<Result<T>>) -> Self {
        Self(receiver)
    }

    /// A request that is already answered: for an interface that has nothing to ask, and for tests.
    pub fn ready(result: Result<T>) -> Self {
        let (reply, receiver) = mpsc::channel();
        let _ = reply.send(result);
        Self(receiver)
    }

    /// `None` while the request is still running.
    pub fn poll(&self) -> Option<Result<T>> {
        match self.0.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(BrokerError::new(
                ErrorKind::Transient,
                "The connection to the broker was closed.",
            ))),
        }
    }

    /// Waits for the answer. For tests and for code already on a worker thread.
    pub fn wait(&self) -> Result<T> {
        self.0.recv().unwrap_or_else(|_| {
            Err(BrokerError::new(
                ErrorKind::Transient,
                "The connection to the broker was closed.",
            ))
        })
    }
}

type Reply<T> = Sender<Result<T>>;

enum Command {
    Submit(OrderDraft, AccountId, Reply<PlacedOrder>),
    Retry(ClientOrderId, AccountId, Reply<PlacedOrder>),
    LookUp(ClientOrderId, AccountId, Reply<LookedUp>),
    Preview(OrderDraft, AccountId, Reply<OrderPreview>),
    Cancel(Vec<OrderId>, Reply<Vec<CancelResult>>),
    PreviewEdit(OrderId, OrderChange, Reply<EditPreview>),
    Amend(
        OrderId,
        OrderChange,
        Box<OrderFingerprint>,
        Reply<EditOutcome>,
    ),
    History(HistoryFilter, Option<String>, Reply<Page<LiveOrder>>),
    Fills(FillFilter, Option<String>, Reply<Page<LiveFill>>),
    MarketMargin(ProductId, Reply<MarketMargin>),
    SetLeverage(ProductId, LeverageChange, AccountId, Reply<MarketMargin>),
    Quote(ProductId, Reply<Quote>),
    Product(ProductId, Reply<ProductSpec>),
    Refresh,
    Stop,
}

enum Message {
    Command(Command),
    Stream(StreamEvent),
}

struct ForwardSink(Sender<Message>);

impl EventSink for ForwardSink {
    fn event(&self, event: StreamEvent) {
        let _ = self.0.send(Message::Stream(event));
    }
}

struct Shared {
    /// When an interface last said it shows positions (milliseconds, by the runtime's clock).
    positions_wanted_ms: AtomicI64,
    snapshot: RwLock<Arc<BrokerSnapshot>>,
    revision: AtomicU64,
    generation: u64,
}

/// The markets wanted at this connection and the reads in flight for them.
#[derive(Default)]
struct QuotePump {
    board: QuoteBoard,
    out: HashMap<ProductId, Pending<Quote>>,
}

pub struct BrokerRuntime {
    shared: Arc<Shared>,
    sender: Sender<Message>,
    thread: Option<JoinHandle<()>>,
    clock: Arc<dyn Clock>,
    quotes: Mutex<QuotePump>,
}

impl BrokerRuntime {
    /// Starts connecting. Returns at once; watch [`BrokerRuntime::snapshot`] for the result.
    pub fn start(
        broker: &'static dyn Broker,
        credentials: Credentials,
        config: RuntimeConfig,
    ) -> Self {
        let id = broker.descriptor().id;
        let generation = NEXT_GENERATION.fetch_add(1, Ordering::AcqRel);
        let shared = Arc::new(Shared {
            snapshot: RwLock::new(Arc::new({
                let mut snapshot = BrokerSnapshot::empty(id);
                snapshot.generation = generation;
                snapshot
            })),
            revision: AtomicU64::new(0),
            generation,
            positions_wanted_ms: AtomicI64::new(0),
        });
        let clock = Arc::clone(&config.env.clock);
        let (sender, receiver) = mpsc::channel();
        let worker = Worker::new(
            broker,
            credentials,
            config,
            Arc::clone(&shared),
            sender.clone(),
        );
        let thread = std::thread::Builder::new()
            .name(format!("{id}-runtime"))
            .spawn(move || worker.run(&receiver))
            .expect("spawn the broker runtime");
        Self {
            shared,
            sender,
            thread: Some(thread),
            clock,
            quotes: Mutex::new(QuotePump::default()),
        }
    }

    pub fn snapshot(&self) -> Arc<BrokerSnapshot> {
        Arc::clone(&self.shared.snapshot.read().expect("snapshot lock"))
    }

    /// A cheap check for "has anything changed since I last drew".
    pub fn revision(&self) -> u64 {
        self.shared.revision.load(Ordering::Acquire)
    }

    fn ask<T>(&self, command: impl FnOnce(Reply<T>) -> Command) -> Pending<T> {
        let (reply, receiver) = mpsc::channel();
        let _ = self.sender.send(Message::Command(command(reply)));
        Pending(receiver)
    }

    /// Which runtime this is. See [`BrokerSnapshot::generation`].
    pub fn generation(&self) -> u64 {
        self.shared.generation
    }

    /// Validates, records and sends an order **for `account`**. If this runtime trades in another
    /// account (the credential was replaced since the order was reviewed) nothing is recorded or
    /// sent, and the answer is an `Invalid` error. See [`crate::submit`] for what the answer
    /// means; an `OutcomeUnknown` error means the order is shown as unconfirmed until it is looked
    /// up.
    pub fn submit(&self, draft: OrderDraft, account: AccountId) -> Pending<PlacedOrder> {
        self.ask(|reply| Command::Submit(draft, account, reply))
    }

    /// Looks an unconfirmed submission up now. **Nothing is sent**, whatever the answer: an order that
    /// never arrived was approved for the market and the position of another moment, and only the user
    /// can say, of a new preview, that they still want it. Refused unless `account` is this runtime's
    /// account and the submission is its own.
    pub fn look_up(&self, client_id: ClientOrderId, account: AccountId) -> Pending<LookedUp> {
        self.ask(|reply| Command::LookUp(client_id, account, reply))
    }

    /// **Sends** an unconfirmed submission again if it is not found, under its original client id. It
    /// is as it was approved then, however long ago: ask the user first, and prefer
    /// [`BrokerRuntime::look_up`] and a new order. Refused unless `account` is this runtime's account
    /// and the submission is its own.
    pub fn retry(&self, client_id: ClientOrderId, account: AccountId) -> Pending<PlacedOrder> {
        self.ask(|reply| Command::Retry(client_id, account, reply))
    }

    /// What the broker says an order would do, asked **for `account`**: refused if this runtime
    /// trades in another.
    pub fn preview(&self, draft: OrderDraft, account: AccountId) -> Pending<OrderPreview> {
        self.ask(|reply| Command::Preview(draft, account, reply))
    }

    /// The leverage and margin mode in force in one market, and what it allows, read now.
    pub fn market_margin(&self, product: ProductId) -> Pending<MarketMargin> {
        self.ask(|reply| Command::MarketMargin(product, reply))
    }

    /// Changes a market's leverage or margin mode, **for `account`** and only from what the user
    /// saw in force. It applies to the open position too, so it has its own confirmation and never
    /// goes along with an order. The answer is what is in force afterwards, read from the broker. If
    /// the broker's answer was lost, the setting itself says whether the change was made; when it was
    /// not (yet), the answer is an `OutcomeUnknown` error. It is never sent twice.
    pub fn set_leverage(
        &self,
        product: ProductId,
        change: LeverageChange,
        account: AccountId,
    ) -> Pending<MarketMargin> {
        self.ask(|reply| Command::SetLeverage(product, change, account, reply))
    }

    pub fn cancel(&self, orders: Vec<OrderId>) -> Pending<Vec<CancelResult>> {
        self.ask(|reply| Command::Cancel(orders, reply))
    }

    pub fn preview_edit(&self, order: OrderId, change: OrderChange) -> Pending<EditPreview> {
        self.ask(|reply| Command::PreviewEdit(order, change, reply))
    }

    /// Changes an open order, but only if it is still the order that was previewed: `base` is the
    /// [`EditPreview::base`] the user confirmed. If the order (or the account) has changed since,
    /// nothing is sent, the order is read again, and the answer is an `Invalid` error.
    pub fn amend(
        &self,
        order: OrderId,
        change: OrderChange,
        base: OrderFingerprint,
    ) -> Pending<EditOutcome> {
        self.ask(|reply| Command::Amend(order, change, Box::new(base), reply))
    }

    pub fn history(
        &self,
        filter: HistoryFilter,
        cursor: Option<String>,
    ) -> Pending<Page<LiveOrder>> {
        self.ask(|reply| Command::History(filter, cursor, reply))
    }

    pub fn fills(&self, filter: FillFilter, cursor: Option<String>) -> Pending<Page<LiveFill>> {
        self.ask(|reply| Command::Fills(filter, cursor, reply))
    }

    pub fn quote(&self, product: ProductId) -> Pending<Quote> {
        self.ask(|reply| Command::Quote(product, reply))
    }

    /// Says that something on screen wants this market's best prices. Cheap; call it every frame
    /// the prices are drawn. They are then read every couple of seconds (see
    /// [`crate::model::quotes`]) by [`BrokerRuntime::tick_quotes`], and not at all once this stops.
    pub fn want_quote(&self, product: &ProductId) {
        self.pump().board.want(product, Instant::now());
    }

    /// The market's best prices, when they are fresh by both clocks. A price that is too old is
    /// `None`, never shown as if it were current.
    pub fn fresh_quote(&self, product: &ProductId) -> Option<Quote> {
        self.pump()
            .board
            .fresh(product, Instant::now(), self.clock.now_ms())
    }

    /// Takes the prices that arrived and asks for the ones wanted. Call it once a frame; it never
    /// waits, a request is a message to the worker and its answer is picked up next time. Returns
    /// whether a price on show changed, so the caller can ask for a redraw.
    pub fn tick_quotes(&self) -> bool {
        let now = Instant::now();
        let wall_ms = self.clock.now_ms();
        let live = self.snapshot().is_live();
        let mut pump = self.pump();
        let pump = &mut *pump;
        let mut changed = false;
        let mut answered = Vec::new();
        for (product, pending) in &pump.out {
            if let Some(answer) = pending.poll() {
                answered.push((product.clone(), answer.ok()));
            }
        }
        for (product, answer) in answered {
            pump.out.remove(&product);
            changed |= pump.board.answered(&product, answer, now, wall_ms);
        }
        if live {
            for product in pump.board.due(now) {
                let pending = self.quote(product.clone());
                pump.out.insert(product, pending);
            }
        }
        pump.board.forget_idle(now);
        changed
    }

    fn pump(&self) -> std::sync::MutexGuard<'_, QuotePump> {
        self.quotes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Says that something on screen shows positions. Cheap; call it every frame they are
    /// drawn. Their prices and profit move with the market while the stream says nothing, so they
    /// are then read every few seconds, and only at the safety poll once this stops.
    pub fn want_positions(&self) {
        self.shared
            .positions_wanted_ms
            .store(self.clock.now_ms(), Ordering::Release);
    }

    /// One market's rules, fresh from the broker (and remembered).
    pub fn product(&self, product: ProductId) -> Pending<ProductSpec> {
        self.ask(|reply| Command::Product(product, reply))
    }

    /// Reads everything again now.
    pub fn refresh(&self) {
        let _ = self.sender.send(Message::Command(Command::Refresh));
    }

    /// Stops the worker and its stream, and waits for them.
    pub fn stop(mut self) {
        let _ = self.sender.send(Message::Command(Command::Stop));
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for BrokerRuntime {
    fn drop(&mut self) {
        // Ask it to stop; do not wait (a request may be in flight).
        let _ = self.sender.send(Message::Command(Command::Stop));
    }
}

fn unknown_view(entry: PendingSubmission) -> PendingView {
    PendingView {
        client_id: entry.client_id,
        draft: entry.draft,
        created_ms: entry.created_ms,
        state: PendingState::Unknown,
    }
}

fn journal_unreadable(error: &crate::model::pending::JournalError) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        "The record of orders waiting for confirmation cannot be read. Orders that may be live \
         could be missing from this list, so new orders are blocked until it can be read again. \
         Cancelling and editing still work.",
    )
    .with_detail(error.to_string())
}

fn journal_blocks_orders(error: &BrokerError) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        "No order was sent: the record of orders waiting for confirmation cannot be read, and an \
         order that may be live could be missing from it.",
    )
    .with_detail(error.detail.clone())
}

/// What the user is told when an order is live but its record could not be closed.
fn unsettled_record(error: &crate::model::pending::JournalError) -> BrokerError {
    BrokerError::new(
        ErrorKind::Transient,
        "The order was placed, but its record could not be updated. It will be checked again.",
    )
    .with_detail(error.to_string())
}

// ---- The worker ----------------------------------------------------------------------------------

/// Orders to read again, with when.
struct Refetch {
    id: OrderId,
    due_ms: i64,
    /// How many times a lookup of a replacement chain has already come up short.
    attempt: u8,
}

/// How often a lookup that could not follow an order to its replacement is tried again.
const MAX_REFETCH_ATTEMPTS: u8 = 12;

/// The wait before the next try of a lookup that came up short: one second, doubling, at most
/// thirty (about four minutes in all over [`MAX_REFETCH_ATTEMPTS`] tries).
fn retry_delay_ms(attempt: u8) -> i64 {
    (1_000_i64 << attempt.min(5)).min(30_000)
}

struct Worker {
    broker: &'static dyn Broker,
    credentials: Option<Credentials>,
    config: RuntimeConfig,
    shared: Arc<Shared>,
    sender: Sender<Message>,

    connection: Option<Arc<dyn Connection>>,
    stream: Option<StreamHandle>,
    book: Book,
    snapshot: BrokerSnapshot,

    catalogue: HashMap<ProductId, ProductSpec>,
    catalogue_ms: Option<i64>,
    pending: BTreeMap<String, PendingView>,
    /// Why the journal of unconfirmed orders cannot be read, while it cannot.
    journal_error: Option<BrokerError>,
    refetch: Vec<Refetch>,

    needs_resync: bool,
    /// What the last failed read of positions said, while it has not succeeded since.
    holdings_error: Option<String>,
    stream_was_down: bool,
    synced_once: bool,
    /// The time at the last look, to notice that the clock was set back.
    clock_ms: i64,
    last_sync_ms: i64,
    last_reconcile_ms: i64,
    /// Since when each unconfirmed order is waited for: its record's date, and the uptime then.
    waiting: HashMap<String, (i64, i64)>,
    next_connect_ms: i64,
    connect_failures: u32,
    balances_due_ms: Option<i64>,
    fills_due_ms: Option<i64>,
    /// When positions were last asked for, answered or not.
    positions_tried_ms: i64,
    /// When positions are to be read because something changed them.
    holdings_due_ms: Option<i64>,
    /// Until when the venue wants not to be asked for positions, by the uptime.
    holdings_blocked_until: Option<i64>,
    dirty: bool,
}

/// A clock that went back by more than this was set, and not just corrected.
const SET_BACK_MS: i64 = 1_000;
const CATALOGUE_TTL_MS: i64 = 10 * 60 * 1000;
/// How long after [`BrokerRuntime::want_positions`] positions still count as being on screen.
const POSITIONS_WANTED_MS: i64 = 15_000;

/// The refusal of anything that would change something at a venue that is only read.
fn read_only() -> BrokerError {
    BrokerError::unsupported("This connection only reads. Nothing was sent.")
}

impl Worker {
    fn new(
        broker: &'static dyn Broker,
        credentials: Credentials,
        config: RuntimeConfig,
        shared: Arc<Shared>,
        sender: Sender<Message>,
    ) -> Self {
        let now = config.env.clock.now_ms();
        let id = broker.descriptor().id;
        // The journal is not read here: whose records are ours depends on the account, which is
        // known only once connected (see `load_pending`), and reading it can wait on the store.
        let pending = BTreeMap::new();
        let journal_error = None;
        let generation = shared.generation;
        Self {
            broker,
            credentials: Some(credentials),
            config,
            shared,
            sender,
            connection: None,
            stream: None,
            book: Book::new(),
            snapshot: {
                let mut snapshot = BrokerSnapshot::empty(id);
                snapshot.generation = generation;
                snapshot
            },
            catalogue: HashMap::new(),
            catalogue_ms: None,
            pending,
            journal_error,
            refetch: Vec::new(),
            needs_resync: false,
            holdings_error: None,
            stream_was_down: false,
            synced_once: false,
            last_sync_ms: 0,
            last_reconcile_ms: now,
            clock_ms: now,
            waiting: HashMap::new(),
            next_connect_ms: 0,
            connect_failures: 0,
            balances_due_ms: None,
            fills_due_ms: None,
            positions_tried_ms: 0,
            holdings_due_ms: None,
            holdings_blocked_until: None,
            dirty: true,
        }
    }

    fn now(&self) -> i64 {
        self.config.env.clock.now_ms()
    }

    fn run(mut self, receiver: &Receiver<Message>) {
        self.publish();
        loop {
            let waiting_since = self.now();
            let received = receiver.recv_timeout(self.config.tick);
            self.check_wake(waiting_since);
            match received {
                Ok(Message::Command(Command::Stop)) => break,
                Ok(Message::Command(command)) => self.command(command),
                Ok(Message::Stream(event)) => self.stream_event(event),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            self.housekeeping();
            if self.dirty {
                self.publish();
            }
        }
        if let Some(mut stream) = self.stream.take() {
            stream.stop();
        }
        self.snapshot.status = Status::Stopped;
        self.publish();
    }

    fn publish(&mut self) {
        self.dirty = false;
        let revision = self.shared.revision.fetch_add(1, Ordering::AcqRel) + 1;
        self.snapshot.revision = revision;
        self.snapshot.orders = self.book.views();
        self.snapshot.fills = self.book.fills().to_vec();
        // An order whose answer was lost may be listed before it is looked up. It is live then, and
        // showing it as unconfirmed beside that would look like two orders.
        let orders = &self.snapshot.orders;
        let is_listed = |id: &ClientOrderId| {
            orders
                .iter()
                .any(|view| view.order.client_id.as_ref() == Some(id))
        };
        self.snapshot.pending = self
            .pending
            .values()
            .filter(|pending| !is_listed(&pending.client_id))
            .cloned()
            .collect();
        let snapshot = Arc::new(self.snapshot.clone());
        *self.shared.snapshot.write().expect("snapshot lock") = snapshot;
        self.config.waker.wake();
    }

    fn set_status(&mut self, status: Status) {
        if self.snapshot.status != status {
            if status == Status::Live {
                self.snapshot.connected += 1;
            }
            self.snapshot.status = status;
            self.dirty = true;
        }
    }

    fn note_error(&mut self, error: &BrokerError) {
        self.snapshot.last_error = Some(error.to_string());
        self.dirty = true;
    }

    // ---- Housekeeping -----------------------------------------------------------------------

    /// Waiting for a message is bounded by one tick. If it took far longer, the machine slept (or
    /// the clock jumped): everything we know may be behind, and the socket is probably dead. Time
    /// spent *working* is never counted: only time spent waiting.
    fn check_wake(&mut self, waiting_since: i64) {
        let now = self.now();
        let gap = i64::try_from(self.config.wake_gap.as_millis()).unwrap_or(i64::MAX);
        if now.saturating_sub(waiting_since) > gap && self.connection.is_some() {
            self.needs_resync = true;
            self.stream_was_down = true;
            if let Some(stream) = &self.stream {
                stream.reconnect();
            }
            self.set_status(Status::Reconnecting {
                since_ms: now,
                reason: "The computer woke from sleep.".to_owned(),
            });
        }
    }

    /// Everything here waits for a time on the computer's clock. When that is set back, what was
    /// due soon would wait for as long as it was set back, an unconfirmed order's lookup included:
    /// it is all due now instead.
    fn check_clock(&mut self, now: i64) {
        let went_back = self.clock_ms.saturating_sub(now) > SET_BACK_MS;
        self.clock_ms = now;
        if !went_back {
            return;
        }
        self.last_sync_ms = 0;
        self.last_reconcile_ms = 0;
        self.positions_tried_ms = 0;
        self.next_connect_ms = now;
        for due in [
            &mut self.holdings_due_ms,
            &mut self.balances_due_ms,
            &mut self.fills_due_ms,
        ] {
            *due = due.map(|_| now);
        }
        for refetch in &mut self.refetch {
            refetch.due_ms = now;
        }
    }

    fn housekeeping(&mut self) {
        let now = self.now();
        self.check_clock(now);
        if self.connection.is_none() {
            if matches!(self.snapshot.status, Status::Failed(_)) || now < self.next_connect_ms {
                return;
            }
            self.connect();
            if self.connection.is_none() {
                return;
            }
        }

        let gap = i64::try_from(self.config.min_sync_gap.as_millis()).unwrap_or(i64::MAX);
        let poll = i64::try_from(self.config.safety_poll.as_millis()).unwrap_or(i64::MAX);
        if matches!(self.snapshot.status, Status::Live) && now - self.last_sync_ms >= poll {
            self.needs_resync = true;
        }
        if self.needs_resync && (!self.synced_once || now - self.last_sync_ms >= gap) {
            self.sync();
        }
        if matches!(self.snapshot.status, Status::Failed(_)) {
            return;
        }

        self.process_refetches(now);
        self.poll_positions(now);
        if self.holdings_due_ms.is_some_and(|due| now >= due) && self.may_ask_for_holdings() {
            self.holdings_due_ms = None;
            if let Some(connection) = self.connection.clone() {
                self.read_holdings(connection.as_ref(), now);
            }
        }
        if self.balances_due_ms.is_some_and(|due| now >= due) {
            self.balances_due_ms = None;
            self.refresh_balances();
        }
        if self.fills_due_ms.is_some_and(|due| now >= due) {
            self.fills_due_ms = None;
            self.refresh_fills();
        }
        if self.book.expire_overlays(now) {
            self.dirty = true;
        }
        let reconcile = i64::try_from(self.config.reconcile_every.as_millis()).unwrap_or(i64::MAX);
        // Also with nothing pending: it is how an unreadable record is noticed, and how it is
        // noticed to have recovered.
        if now - self.last_reconcile_ms >= reconcile {
            self.last_reconcile_ms = now;
            self.reconcile_pending();
        }
    }

    fn connect(&mut self) {
        let Some(credentials) = self.credentials.clone() else {
            return;
        };
        self.set_status(Status::Connecting);
        match self.broker.connect(&credentials, &self.config.env) {
            Ok(connection) => {
                self.snapshot.session = Some(connection.session().clone());
                self.snapshot.account = connection.session().accounts.first().cloned();
                self.snapshot.last_error = None;
                let sink = Arc::new(ForwardSink(self.sender.clone()));
                match connection.open_stream(sink) {
                    Ok(stream) => self.stream = Some(stream),
                    Err(error) => self.note_error(&error),
                }
                self.connection = Some(Arc::from(connection));
                // The credentials are not needed again: the connection holds what it signs with.
                self.credentials = None;
                self.connect_failures = 0;
                self.needs_resync = true;
                self.dirty = true;
                // Now the account is known, the journal can be read for it.
                self.load_pending();
            }
            Err(error) => {
                self.note_error(&error);
                let permanent = matches!(
                    error.kind,
                    ErrorKind::Auth
                        | ErrorKind::Permission
                        | ErrorKind::Invalid
                        | ErrorKind::Unsupported
                );
                if permanent {
                    self.set_status(Status::Failed(error));
                } else {
                    self.connect_failures += 1;
                    let wait = 1_000_i64 << self.connect_failures.min(5);
                    self.next_connect_ms = self.now() + wait.min(30_000);
                    self.set_status(Status::Reconnecting {
                        since_ms: self.now(),
                        reason: error.to_string(),
                    });
                }
            }
        }
    }

    /// Reads balances, open orders and recent fills, and applies them. Stream messages that arrived
    /// meanwhile are waiting in the queue and apply after this, in order.
    fn sync(&mut self) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        self.needs_resync = false;
        if !self.synced_once {
            self.set_status(Status::Syncing);
        }
        let now = self.config.env.clock.now_ms();
        let mut unread_fills = None;
        let result = (|| -> Result<_> {
            let balances = connection.balances()?;
            let open = connection.open_orders()?;
            let fills = match connection.fills(
                &FillFilter {
                    limit: 100,
                    ..FillFilter::default()
                },
                None,
            ) {
                Ok(page) => page.items,
                // Where positions are held, a list of past trades that cannot be read must not
                // hide them. A lost key or a block still ends the read.
                Err(error)
                    if self.broker.descriptor().positions
                        && matches!(error.kind, ErrorKind::Invalid | ErrorKind::NotFound) =>
                {
                    unread_fills = Some(error);
                    Vec::new()
                }
                Err(error) => return Err(error),
            };
            let products = if self
                .catalogue_ms
                .is_none_or(|at| now - at > CATALOGUE_TTL_MS)
            {
                Some(connection.products()?)
            } else {
                None
            };
            let fees = if self.snapshot.fees.is_none() {
                connection.fee_summary().ok()
            } else {
                None
            };
            Ok((balances, open, fills, products, fees))
        })();

        let (balances, open, fills, products, fees) = match result {
            Ok(read) => read,
            Err(error) => return self.sync_failed(&error),
        };
        self.snapshot.balances = balances;
        self.snapshot.balances_ms = Some(now);
        if let Some(products) = products {
            self.catalogue = products.iter().map(|p| (p.id.clone(), p.clone())).collect();
            self.catalogue_ms = Some(now);
            self.snapshot.capabilities = Arc::new(
                products
                    .iter()
                    .map(|p| (p.id.clone(), connection.capabilities(p)))
                    .collect(),
            );
            self.snapshot.products = Arc::new(products);
        }
        if fees.is_some() {
            self.snapshot.fees = fees;
        }
        let (notices, missing) = self.book.apply_open_listing(open);
        self.deliver(notices);
        self.apply_fills(fills);
        // Orders we thought open that the listing lacks: ask how they ended.
        for id in missing {
            self.fetch_order(&id);
        }
        self.synced_once = true;
        self.last_sync_ms = now;
        self.snapshot.last_sync_ms = Some(now);
        self.snapshot.last_error = None;
        if let Some(error) = &unread_fills {
            self.note_error(error);
        }
        // Read on their own: a position that cannot be read must not hold back orders and fills.
        if self.broker.descriptor().positions {
            if self.may_ask_for_holdings() {
                self.read_holdings(connection.as_ref(), now);
            } else {
                self.holdings_changed(now);
            }
        }
        if !self.stream_was_down {
            self.set_status(Status::Live);
        } else {
            // Up again only when the stream says so (see `stream_event`).
            self.set_status(Status::Reconnecting {
                since_ms: now,
                reason: "Waiting for the live connection.".to_owned(),
            });
        }
        self.dirty = true;
    }

    fn sync_failed(&mut self, error: &BrokerError) {
        self.note_error(error);
        match error.kind {
            ErrorKind::Auth | ErrorKind::Permission => {
                // Revoked or narrowed while running: stop trading on stale state.
                if let Some(mut stream) = self.stream.take() {
                    stream.stop();
                }
                self.connection = None;
                self.set_status(Status::Failed(error.clone()));
            }
            ErrorKind::RateLimited { retry_after_ms } => {
                self.needs_resync = true;
                self.last_sync_ms =
                    self.now() + i64::try_from(retry_after_ms.unwrap_or(5_000)).unwrap_or(5_000);
                self.set_status(Status::Reconnecting {
                    since_ms: self.now(),
                    reason: error.to_string(),
                });
            }
            _ => {
                self.needs_resync = true;
                self.last_sync_ms = self.now();
                self.set_status(Status::Reconnecting {
                    since_ms: self.now(),
                    reason: error.to_string(),
                });
            }
        }
    }

    fn refresh_balances(&mut self) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        match connection.balances() {
            Ok(balances) => {
                self.snapshot.balances = balances;
                self.snapshot.balances_ms = Some(self.now());
                self.dirty = true;
            }
            Err(error) => self.note_error(&error),
        }
    }

    fn set_holdings(&mut self, positions: Vec<Position>, margin: Vec<MarginSummary>, now: i64) {
        self.snapshot.positions = positions;
        self.snapshot.margin = margin;
        self.snapshot.positions_ms = Some(now);
        self.positions_tried_ms = now;
        // What a failed read of them said is no longer so; any other error stays.
        if self
            .holdings_error
            .take()
            .is_some_and(|said| self.snapshot.last_error.as_ref() == Some(&said))
        {
            self.snapshot.last_error = None;
        }
        self.dirty = true;
    }

    /// Has positions read at `due`, where there are any.
    fn holdings_changed(&mut self, due: i64) {
        if self.broker.descriptor().positions {
            self.holdings_due_ms.get_or_insert(due);
        }
    }

    /// Whether the venue has not asked to be left alone, or that time is over.
    fn may_ask_for_holdings(&self) -> bool {
        let uptime = self.config.env.clock.uptime_ms();
        self.holdings_blocked_until.is_none_or(|end| uptime >= end)
    }

    /// Reads positions and margin again while they are on screen.
    fn poll_positions(&mut self, now: i64) {
        if !self.broker.descriptor().positions || !matches!(self.snapshot.status, Status::Live) {
            return;
        }
        let wanted = self.shared.positions_wanted_ms.load(Ordering::Acquire);
        let every = i64::try_from(self.config.positions_every.as_millis()).unwrap_or(i64::MAX);
        if wanted == 0
            || now.saturating_sub(wanted) > POSITIONS_WANTED_MS
            || now.saturating_sub(self.positions_tried_ms) < every
            || !self.may_ask_for_holdings()
        {
            return;
        }
        let Some(connection) = self.connection.clone() else {
            return;
        };
        self.read_holdings(connection.as_ref(), now);
    }

    /// Reads positions and margin. A failure keeps what was read before, whose age says how old it
    /// is.
    fn read_holdings(&mut self, connection: &dyn Connection, now: i64) {
        self.positions_tried_ms = now;
        self.holdings_blocked_until = None;
        match connection
            .positions()
            .and_then(|positions| Ok((positions, connection.margin()?)))
        {
            Ok((positions, margin)) => self.set_holdings(positions, margin, now),
            Err(error) => {
                // A venue that says to wait is waited for: asking again every few seconds is how
                // a short block becomes a longer one.
                if let ErrorKind::RateLimited { retry_after_ms } = error.kind {
                    let wait = i64::try_from(retry_after_ms.unwrap_or(5_000)).unwrap_or(5_000);
                    let uptime = self.config.env.clock.uptime_ms();
                    self.holdings_blocked_until = Some(uptime.saturating_add(wait));
                }
                self.note_error(&error);
                self.holdings_error = self.snapshot.last_error.clone();
            }
        }
    }

    fn refresh_fills(&mut self) {
        let Some(connection) = self.connection.clone() else {
            return;
        };
        match connection.fills(
            &FillFilter {
                limit: 100,
                ..FillFilter::default()
            },
            None,
        ) {
            Ok(page) => self.apply_fills(page.items),
            Err(error) => self.note_error(&error),
        }
    }

    /// Takes a list of trades, newest first, and tells of the ones the exchange made by itself. The
    /// first list describes the past, so nothing in it is news.
    fn apply_fills(&mut self, fills: Vec<LiveFill>) {
        let mut news = Vec::new();
        for fill in fills.into_iter().rev() {
            if self.book.apply_fill(fill.clone()) {
                self.dirty = true;
                news.push(fill);
            }
        }
        let notices = self.book.note_forced(&news);
        if self.synced_once {
            self.deliver(notices);
        }
    }

    fn deliver(&mut self, notices: Vec<Notice>) {
        for notice in notices {
            self.config.notices.notice(notice);
        }
    }

    fn apply_order(&mut self, order: LiveOrder, source: Source) {
        let applied = self.book.apply_order(order, source);
        if applied.changed {
            self.dirty = true;
        }
        self.deliver(applied.notices);
    }

    fn fetch_order(&mut self, id: &OrderId) {
        self.fetch_order_attempt(id, 0);
    }

    /// Reads an order and, if that left a replacement unread, tries again later: the retry is
    /// kept until the replacement is read or [`MAX_REFETCH_ATTEMPTS`] tries are spent.
    fn fetch_order_attempt(&mut self, id: &OrderId, attempt: u8) {
        if let Some(pending) = self.fetch_order_following(id, 0)
            && attempt < MAX_REFETCH_ATTEMPTS
        {
            self.schedule_refetch_attempt(pending, retry_delay_ms(attempt), attempt + 1);
        }
    }

    /// Reads an order; if it ended by being replaced under a new id, reads that one too (a lost
    /// answer to an edit leaves the new order unknown, and it may already have filled).
    ///
    /// The answer is the order still to be read when the chain could not be followed to its end:
    /// the replaced order, when the broker has not (yet) said what replaced it, or the
    /// replacement, when it could not be read. Neither is dropped: a replacement that already
    /// filled is not an open order, so no later listing would bring it back.
    fn fetch_order_following(&mut self, id: &OrderId, depth: u8) -> Option<OrderId> {
        let connection = self.connection.clone()?;
        match connection.order(id) {
            Ok(order) => {
                self.apply_order(order.clone(), Source::Refetch);
                if !order.was_replaced() || depth >= 4 {
                    return None;
                }
                match connection.replacement_of(&order) {
                    Ok(Some(next))
                        if self
                            .book
                            .get(&next)
                            .is_some_and(|known| known.status.is_terminal()) =>
                    {
                        None
                    }
                    Ok(Some(next)) => self.fetch_order_following(&next, depth + 1),
                    // Replaced, yet no successor named, or the lookup failed: ask again.
                    Ok(None) => Some(order.id),
                    Err(_) => Some(order.id),
                }
            }
            // A lookup that finds nothing is not a failure to report: the order is not visible
            // yet, or the broker keeps no such record. The next read of the order list says. A
            // replacement the broker named is there, though; not finding it yet is asked again.
            Err(error) if error.kind == ErrorKind::NotFound => (depth > 0).then(|| id.clone()),
            Err(error) => {
                self.note_error(&error);
                (depth > 0).then(|| id.clone())
            }
        }
    }

    fn schedule_refetch(&mut self, id: OrderId, after_ms: i64) {
        self.schedule_refetch_attempt(id, after_ms, 0);
    }

    fn schedule_refetch_attempt(&mut self, id: OrderId, after_ms: i64, attempt: u8) {
        self.refetch.push(Refetch {
            id,
            due_ms: self.now() + after_ms,
            attempt,
        });
    }

    fn process_refetches(&mut self, now: i64) {
        if self.refetch.is_empty() {
            return;
        }
        let (due, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.refetch)
            .into_iter()
            .partition(|r| r.due_ms <= now);
        self.refetch = later;
        for refetch in due {
            self.fetch_order_attempt(&refetch.id, refetch.attempt);
        }
    }

    /// The account this runtime trades in: the first account of the session it connected with.
    /// `None` until connected, and for a session that names none.
    fn account(&self) -> Option<AccountId> {
        self.snapshot
            .account
            .as_ref()
            .map(|account| account.id.clone())
            .filter(|id| !id.as_str().is_empty())
    }

    /// Refuses a request made for another account than this runtime's. Checked before anything is
    /// recorded or sent, so the interface's idea of "the account" can never reach a different one.
    fn expect_account(&self, expected: &AccountId) -> Result<()> {
        match self.account() {
            None => Err(Self::not_connected()),
            Some(account) if &account == expected => Ok(()),
            Some(_) => Err(BrokerError::new(
                ErrorKind::Invalid,
                "The account changed since this was set up. Nothing was sent. Check the order again.",
            )),
        }
    }

    /// This account's unresolved records. Records of any other account, and records of none, are
    /// counted in [`BrokerSnapshot::held_elsewhere`] and otherwise left alone: not shown as ours,
    /// not looked up, not settled, not sent again. `None` if the journal cannot be read (the error
    /// is published) or there is no account to read it for.
    fn own_records(&mut self) -> Option<Vec<PendingSubmission>> {
        let account = self.account()?;
        let id = self.broker.descriptor().id;
        match self.config.journal.unresolved(id) {
            Ok(entries) => {
                self.set_journal_error(None);
                let (own, other): (Vec<_>, Vec<_>) = entries
                    .into_iter()
                    .partition(|entry| entry.belongs_to(&account));
                if self.snapshot.held_elsewhere != other.len() {
                    self.snapshot.held_elsewhere = other.len();
                    self.dirty = true;
                }
                Some(own)
            }
            Err(error) => {
                self.set_journal_error(Some(journal_unreadable(&error)));
                None
            }
        }
    }

    /// Shows this account's unconfirmed orders. Called once connected.
    fn load_pending(&mut self) {
        if let Some(entries) = self.own_records() {
            for entry in entries {
                // From here on it is waited for, not only from the first lookup.
                self.waited(&entry);
                self.pending
                    .entry(entry.client_id.0.clone())
                    .or_insert_with(|| unknown_view(entry));
                self.dirty = true;
            }
        }
    }

    /// How long this program has known of a record since the order was last sent. It starts again
    /// for a record of a new attempt, and after a restart.
    fn waited(&mut self, entry: &PendingSubmission) -> Duration {
        let now = self.config.env.clock.uptime_ms();
        let known = self
            .waiting
            .entry(entry.client_id.0.clone())
            .or_insert((entry.created_ms, now));
        if known.0 != entry.created_ms {
            *known = (entry.created_ms, now);
        }
        Duration::from_millis(u64::try_from(now - known.1).unwrap_or_default())
    }

    fn reconcile_pending(&mut self) {
        if self.connection.is_none() {
            return;
        }
        let Some(entries) = self.own_records() else {
            return;
        };
        // Entries the journal holds that nothing on screen shows (it was unreadable at the start,
        // or an answer was lost) are shown again, as unconfirmed.
        for entry in &entries {
            if !self.pending.contains_key(&entry.client_id.0) {
                self.pending
                    .insert(entry.client_id.0.clone(), unknown_view(entry.clone()));
                self.dirty = true;
            }
        }
        self.waiting
            .retain(|id, _| entries.iter().any(|entry| &entry.client_id.0 == id));
        for entry in entries {
            if let Err(error) = self.settle(&entry) {
                self.note_error(&error);
            }
        }
    }

    /// Looks one submission up and settles it if the answer is final. Sends nothing.
    fn settle(&mut self, entry: &PendingSubmission) -> Result<LookedUp> {
        let connection = self.connection.clone().ok_or_else(Self::not_connected)?;
        let waited = self.waited(entry);
        let found = submit::reconcile(
            connection.as_ref(),
            self.config.journal.as_ref(),
            entry,
            waited,
        )?;
        let now = self.now();
        let (order, unsettled) = match found {
            submit::Reconciled::Placed(order) => (order, None),
            // The order is live and shown; only the record could not be closed, and it is looked at
            // again on the next round.
            submit::Reconciled::PlacedUnsettled(order, error) => (order, Some(error)),
            // The row leaves the screen, so the user is told why: once, as the journal has let go of
            // the entry and no later round sees it.
            submit::Reconciled::NotPlaced => {
                self.pending.remove(&entry.client_id.0);
                self.deliver(vec![Notice {
                    kind: NoticeKind::NotPlaced,
                    order: entry.never_placed(),
                }]);
                self.dirty = true;
                return Ok(LookedUp::NotPlaced);
            }
            submit::Reconciled::NotListedYet => return Ok(LookedUp::NotListedYet),
        };
        let status = order.status;
        self.pending.remove(&entry.client_id.0);
        self.apply_order(*order, Source::Refetch);
        self.fills_due_ms = Some(now);
        self.balances_due_ms = Some(now);
        self.dirty = true;
        if let Some(error) = &unsettled {
            self.note_error(&unsettled_record(error));
        }
        Ok(LookedUp::Found(status))
    }

    fn look_up_now(&mut self, client_id: &ClientOrderId) -> Result<LookedUp> {
        let entry = self.unresolved(client_id)?;
        self.settle(&entry)
    }

    /// The record of a submission that is not settled yet.
    fn unresolved(&mut self, client_id: &ClientOrderId) -> Result<PendingSubmission> {
        let id = self.broker.descriptor().id;
        self.config
            .journal
            .unresolved(id)
            .map_err(|error| {
                let error = journal_unreadable(&error);
                self.set_journal_error(Some(error.clone()));
                journal_blocks_orders(&error)
            })?
            .into_iter()
            .find(|entry| &entry.client_id == client_id)
            .ok_or_else(|| {
                BrokerError::new(ErrorKind::NotFound, "That order is no longer waiting.")
            })
    }

    fn set_journal_error(&mut self, error: Option<BrokerError>) {
        if self.journal_error != error {
            self.snapshot.journal_error.clone_from(&error);
            self.journal_error = error;
            self.dirty = true;
        }
    }

    /// After a submission or a retry ended in an error: the item leaves the screen only if the
    /// journal no longer holds it. If the journal still has it, or cannot be read, the order may
    /// be live and it stays, as unconfirmed.
    fn settle_view(&mut self, client_id: &ClientOrderId) {
        let held = match self.own_records() {
            Some(entries) => entries.iter().any(|entry| &entry.client_id == client_id),
            // Unreadable (or no account to read it for): the order may be live, so it stays.
            None => true,
        };
        if held {
            if let Some(view) = self.pending.get_mut(&client_id.0) {
                view.state = PendingState::Unknown;
            }
        } else {
            self.pending.remove(&client_id.0);
        }
    }

    // ---- Stream events ----------------------------------------------------------------------

    fn stream_event(&mut self, event: StreamEvent) {
        let now = self.now();
        match event {
            StreamEvent::Connected => {
                if self.stream_was_down {
                    // Whatever happened while it was down is not in the stream: read it.
                    self.stream_was_down = false;
                    self.needs_resync = true;
                }
                if self.synced_once && !self.needs_resync {
                    self.set_status(Status::Live);
                }
            }
            StreamEvent::Orders { orders, snapshot } => {
                let source = if snapshot {
                    Source::Snapshot
                } else {
                    Source::Stream
                };
                let mut moved = false;
                for order in orders {
                    let before = self.book.get(&order.id).map(|o| o.filled_size);
                    let finished = order.status.is_terminal();
                    moved |= finished || before.is_none_or(|b| order.filled_size > b);
                    self.apply_order(order, source);
                }
                if moved && !snapshot {
                    // Fills and balances change with these; the stream carries neither.
                    self.fills_due_ms.get_or_insert(now + 300);
                    self.balances_due_ms.get_or_insert(now + 300);
                    self.holdings_changed(now + 300);
                }
            }
            StreamEvent::Gap => {
                self.stream_was_down = false;
                self.needs_resync = true;
            }
            StreamEvent::Disconnected { reason } => {
                self.stream_was_down = true;
                if self.synced_once {
                    self.set_status(Status::Reconnecting {
                        since_ms: now,
                        reason,
                    });
                }
            }
        }
    }

    // ---- Commands ---------------------------------------------------------------------------

    fn not_connected() -> BrokerError {
        BrokerError::new(
            ErrorKind::Transient,
            "Not connected to the broker. Wait for the connection to come back.",
        )
    }

    /// Publishes anything that changed, then answers: a caller that reads the snapshot after its
    /// reply must see the state the request left behind.
    fn answer<T>(&mut self, reply: &Reply<T>, result: Result<T>) {
        if self.dirty {
            self.publish();
        }
        let _ = reply.send(result);
    }

    fn command(&mut self, command: Command) {
        // Checked here, before anything is recorded or sent, and not left to each adapter or to
        // an interface that might offer a button it should not.
        if self.broker.descriptor().read_only {
            match command {
                Command::Submit(_, _, reply) | Command::Retry(_, _, reply) => {
                    return self.answer(&reply, Err(read_only()));
                }
                Command::LookUp(_, _, reply) => return self.answer(&reply, Err(read_only())),
                Command::Preview(_, _, reply) => return self.answer(&reply, Err(read_only())),
                Command::Cancel(_, reply) => return self.answer(&reply, Err(read_only())),
                Command::PreviewEdit(_, _, reply) => return self.answer(&reply, Err(read_only())),
                Command::Amend(_, _, _, reply) => return self.answer(&reply, Err(read_only())),
                Command::SetLeverage(_, _, _, reply) => {
                    return self.answer(&reply, Err(read_only()));
                }
                other => return self.run_command(other),
            }
        }
        self.run_command(command);
    }

    fn run_command(&mut self, command: Command) {
        match command {
            Command::Submit(draft, account, reply) => {
                let result = self
                    .expect_account(&account)
                    .and_then(|()| self.submit(draft));
                self.answer(&reply, result);
            }
            Command::LookUp(client_id, account, reply) => {
                let result = self
                    .expect_account(&account)
                    .and_then(|()| self.look_up_now(&client_id));
                self.answer(&reply, result);
            }
            Command::Retry(client_id, account, reply) => {
                let result = self
                    .expect_account(&account)
                    .and_then(|()| self.retry(&client_id));
                self.answer(&reply, result);
            }
            Command::Preview(draft, account, reply) => {
                let result = self
                    .expect_account(&account)
                    .and_then(|()| self.with_connection(|c| c.preview(&draft)));
                self.answer(&reply, result);
            }
            Command::Cancel(ids, reply) => {
                let result = self.cancel(&ids);
                self.answer(&reply, result);
            }
            Command::PreviewEdit(id, change, reply) => {
                let account = self.account();
                let result = match (self.book.get(&id).cloned(), account) {
                    (Some(order), Some(account)) => {
                        let base = OrderFingerprint::of(&account, &order);
                        self.with_connection(|c| c.preview_edit(&order, &change))
                            .map(|preview| EditPreview {
                                base: Some(base),
                                ..preview
                            })
                    }
                    (None, _) => Err(BrokerError::new(
                        ErrorKind::NotFound,
                        "That order is not open.",
                    )),
                    (Some(_), None) => Err(Self::not_connected()),
                };
                self.answer(&reply, result);
            }
            Command::Amend(id, change, base, reply) => {
                let result = self.amend(&id, &change, &base);
                self.answer(&reply, result);
            }
            Command::History(filter, cursor, reply) => {
                let result = self.with_connection(|c| c.order_history(&filter, cursor.as_deref()));
                self.answer(&reply, result);
            }
            Command::Fills(filter, cursor, reply) => {
                let result = self.with_connection(|c| c.fills(&filter, cursor.as_deref()));
                self.answer(&reply, result);
            }
            Command::MarketMargin(product, reply) => {
                let result = self.with_connection(|c| c.market_margin(&product));
                self.answer(&reply, result);
            }
            Command::SetLeverage(product, change, account, reply) => {
                let result = self
                    .expect_account(&account)
                    .and_then(|()| self.set_leverage(&product, &change));
                self.answer(&reply, result);
            }
            Command::Quote(product, reply) => {
                let result = self.with_connection(|c| c.quote(&product));
                self.answer(&reply, result);
            }
            Command::Product(product, reply) => {
                let result = self.product(&product);
                self.answer(&reply, result);
            }
            Command::Refresh => self.needs_resync = true,
            Command::Stop => {}
        }
    }

    fn with_connection<T>(&mut self, call: impl FnOnce(&dyn Connection) -> Result<T>) -> Result<T> {
        let result = match self.connection.clone() {
            Some(connection) => call(connection.as_ref()),
            None => Err(Self::not_connected()),
        };
        if let Err(error) = &result
            && matches!(error.kind, ErrorKind::Auth | ErrorKind::Permission)
        {
            self.note_error(error);
        }
        result
    }

    /// A market's rules: remembered, and fetched again when old.
    fn product(&mut self, id: &ProductId) -> Result<ProductSpec> {
        let now = self.now();
        if let Some(spec) = self.catalogue.get(id)
            && !spec.is_stale(now)
        {
            return Ok(spec.clone());
        }
        let spec = self.with_connection(|c| c.product(id))?;
        self.catalogue.insert(id.clone(), spec.clone());
        let mut products: Vec<ProductSpec> = self.snapshot.products.as_ref().clone();
        match products.iter_mut().find(|p| p.id == spec.id) {
            Some(existing) => *existing = spec.clone(),
            None => products.push(spec.clone()),
        }
        self.snapshot.products = Arc::new(products);
        if let Some(connection) = self.connection.clone() {
            let mut capabilities = self.snapshot.capabilities.as_ref().clone();
            capabilities.insert(spec.id.clone(), connection.capabilities(&spec));
            self.snapshot.capabilities = Arc::new(capabilities);
        }
        self.dirty = true;
        Ok(spec)
    }

    fn submit(&mut self, draft: OrderDraft) -> Result<PlacedOrder> {
        if !self.snapshot.is_live() {
            return Err(Self::not_connected());
        }
        if let Some(error) = &self.journal_error {
            return Err(journal_blocks_orders(error));
        }
        let spec = self.product(&draft.product)?;
        let (caps, rules) = match self.connection.clone() {
            Some(connection) => (
                connection.capabilities(&spec),
                self.broker.descriptor().client_id,
            ),
            None => return Err(Self::not_connected()),
        };
        let now = self.now();
        if let Some(issue) = validate_draft(&spec, &caps, &draft, now).into_iter().next() {
            return Err(BrokerError::invalid(issue.to_string()));
        }
        let client_id = new_client_order_id(&rules).ok_or_else(|| {
            BrokerError::invalid("This broker's order ids are too short for the ids used here.")
        })?;
        self.pending.insert(
            client_id.0.clone(),
            PendingView {
                client_id: client_id.clone(),
                draft: draft.clone(),
                created_ms: now,
                state: PendingState::Sending,
            },
        );
        self.publish();
        let connection = self.connection.clone().ok_or_else(Self::not_connected)?;
        let result = submit::submit(
            connection.as_ref(),
            self.config.journal.as_ref(),
            &draft,
            &client_id,
            self.config.env.clock.as_ref(),
        );

        let result = match result {
            Ok(submitted) => {
                let placed = submitted.placed;
                self.pending.remove(&client_id.0);
                // Show the order at once, as the broker has it, rather than waiting for the stream.
                self.fetch_order(&placed.order_id);
                if self.book.get(&placed.order_id).is_none() {
                    self.schedule_refetch(placed.order_id.clone(), 1_000);
                }
                self.fills_due_ms = Some(now + 500);
                self.balances_due_ms = Some(now + 500);
                self.holdings_changed(now + 500);
                if let Some(error) = &submitted.unsettled {
                    // Live, and the user is told so; the record is closed on a later round.
                    self.note_error(&unsettled_record(error));
                    self.last_reconcile_ms = 0;
                }
                Ok(placed)
            }
            Err(error) => {
                if error.kind == ErrorKind::OutcomeUnknown {
                    if let Some(view) = self.pending.get_mut(&client_id.0) {
                        view.state = PendingState::Unknown;
                    }
                    self.last_reconcile_ms = 0;
                } else {
                    self.settle_view(&client_id);
                }
                Err(error)
            }
        };
        self.dirty = true;
        result
    }

    fn set_leverage(
        &mut self,
        product: &ProductId,
        change: &LeverageChange,
    ) -> Result<MarketMargin> {
        if !self.snapshot.is_live() {
            return Err(Self::not_connected());
        }
        let before = self.with_connection(|c| c.market_margin(product))?;
        if let Some(problem) = before.problem_with(change) {
            return Err(BrokerError::invalid(format!("{problem} Nothing was sent.")));
        }
        let sent = self.with_connection(|c| c.set_leverage(product, &change.to));
        let lost = match sent {
            Ok(()) => None,
            Err(error) if error.kind == ErrorKind::OutcomeUnknown => Some(error),
            Err(error) => return Err(error),
        };
        // The position's margin and liquidation price follow it.
        self.holdings_due_ms = Some(self.now());
        let after = self.with_connection(|c| c.market_margin(product));
        match (after, lost) {
            (Ok(now), None) => Ok(now),
            // It was made; only reading it back failed.
            (Err(_), None) => Ok(MarketMargin {
                terms: change.to,
                ..before
            }),
            (Ok(now), Some(_)) if now.terms == change.to => Ok(now),
            (Err(_), Some(error)) => Err(BrokerError {
                user_text: "The answer to the change of leverage was lost, and the leverage could not be read afterwards: it may or may not have changed. It was not sent again. Look at it before you order here.".to_owned(),
                ..error
            }),
            (_, Some(error)) => Err(BrokerError {
                user_text: "The answer to the change of leverage was lost, and it is not in force (yet). It was not sent again. Look at the leverage again in a minute, before you order here.".to_owned(),
                ..error
            }),
        }
    }

    fn retry(&mut self, client_id: &ClientOrderId) -> Result<PlacedOrder> {
        let entry = self.unresolved(client_id)?;
        let rules = self.broker.descriptor().client_id;
        let waited = self.waited(&entry);
        let connection = self.connection.clone().ok_or_else(Self::not_connected)?;
        let result = submit::retry(
            connection.as_ref(),
            self.config.journal.as_ref(),
            &rules,
            &entry,
            waited,
            self.config.env.clock.as_ref(),
        );

        let result = match result {
            Ok(submitted) => {
                let placed = submitted.placed;
                self.pending.remove(&client_id.0);
                self.fetch_order(&placed.order_id);
                if self.book.get(&placed.order_id).is_none() {
                    self.schedule_refetch(placed.order_id.clone(), 1_000);
                }
                if let Some(error) = &submitted.unsettled {
                    self.note_error(&unsettled_record(error));
                    self.last_reconcile_ms = 0;
                }
                Ok(placed)
            }
            // A lookup that failed, a refusal, anything: the item leaves only if the journal has
            // let go of it.
            Err(error) => {
                if error.kind != ErrorKind::OutcomeUnknown {
                    self.settle_view(client_id);
                }
                Err(error)
            }
        };
        self.dirty = true;
        result
    }

    fn cancel(&mut self, ids: &[OrderId]) -> Result<Vec<CancelResult>> {
        let results = match self.with_connection(|c| c.cancel(ids)) {
            Ok(results) => results,
            Err(error) => {
                // The request may have been carried out even though no answer came back: read
                // every order again to see.
                if error.kind == ErrorKind::OutcomeUnknown {
                    for id in ids {
                        self.schedule_refetch(id.clone(), 0);
                    }
                    self.dirty = true;
                }
                return Err(error);
            }
        };
        let now = self.now();
        for result in &results {
            match &result.outcome {
                // Asked, not done: the order stays, with a note.
                CancelOutcome::Requested => {
                    self.book.mark_cancel_requested(&result.order_id, now);
                    self.schedule_refetch(result.order_id.clone(), 1_500);
                }
                // The broker knows better than we do: read how it ended.
                CancelOutcome::AlreadyFilled
                | CancelOutcome::NotFound
                | CancelOutcome::BeingReplaced
                | CancelOutcome::Unknown(_) => {
                    self.schedule_refetch(result.order_id.clone(), 0);
                }
                CancelOutcome::Rejected(_) => {}
            }
        }
        self.dirty = true;
        Ok(results)
    }

    fn amend(
        &mut self,
        id: &OrderId,
        change: &OrderChange,
        base: &OrderFingerprint,
    ) -> Result<EditOutcome> {
        self.expect_account(&base.account)?;
        let order = self
            .book
            .get(id)
            .cloned()
            .ok_or_else(|| BrokerError::new(ErrorKind::NotFound, "That order is not open."))?;
        // The edit re-sends every figure of the order as we hold it. If what we hold is not what
        // was reviewed (a fill, an edit made elsewhere), the reviewed figures describe another
        // order: nothing is sent, and the order is read again so the next review is of the real one.
        if &OrderFingerprint::of(&base.account, &order) != base {
            self.schedule_refetch(id.clone(), 0);
            self.dirty = true;
            return Err(BrokerError::new(
                ErrorKind::Invalid,
                "The order changed since you reviewed it. Nothing was sent. Review the change again.",
            ));
        }
        let now = self.now();
        let result = self.with_connection(|c| c.amend(&order, change));
        match &result {
            Ok(EditOutcome::Native) => {
                self.book
                    .mark_edit_requested(id, change.price, change.size, now);
                self.schedule_refetch(id.clone(), 1_000);
            }
            Ok(EditOutcome::ReplacedAtomically(new_id)) => {
                self.schedule_refetch(id.clone(), 0);
                self.schedule_refetch(new_id.clone(), 0);
            }
            // The edit may have applied: read the order rather than assume.
            Err(error) if error.kind == ErrorKind::OutcomeUnknown => {
                self.schedule_refetch(id.clone(), 500);
            }
            Err(_) => {}
        }
        self.dirty = true;
        result
    }
}

/// An account by id, for callers that group balances.
pub fn balances_of<'a>(
    snapshot: &'a BrokerSnapshot,
    account: &'a AccountId,
) -> impl Iterator<Item = &'a Balance> {
    snapshot
        .balances
        .iter()
        .filter(move |b| &b.account == account)
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use super::*;
    use crate::model::types::{AccountKind, OrderSize, OrderStatus, OrderType, Restrictions, Side};

    fn d(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn order(id: &str) -> LiveOrder {
        LiveOrder {
            id: OrderId::new(id),
            client_id: None,
            product: ProductId::new("BTC-USD"),
            side: Side::Sell,
            order_type: OrderType::Limit,
            status: OrderStatus::Open,
            tif: None,
            size: Some(OrderSize::Base(d("1"))),
            limit_price: Some(d("100")),
            stop_price: None,
            stop_direction: None,
            post_only: false,
            filled_size: d("0"),
            filled_value: d("0"),
            average_price: None,
            fees: d("0"),
            created_ms: Some(0),
            updated_ms: None,
            reason: None,
            acts_on: Default::default(),
            stop_triggered: false,
        }
    }

    fn spec() -> ProductSpec {
        ProductSpec {
            id: ProductId::new("BTC-USD"),
            base: "BTC".to_owned(),
            quote: "USD".to_owned(),
            display_name: "BTC-USD".to_owned(),
            price_increment: d("0.01"),
            price_figures: None,
            base_increment: d("0.001"),
            quote_increment: d("0.01"),
            base_min: d("0.01"),
            base_max: None,
            quote_min: d("1"),
            quote_max: None,
            restrictions: Restrictions::default(),
            fetched_ms: 0,
        }
    }

    fn snapshot() -> BrokerSnapshot {
        let mut snapshot = BrokerSnapshot::empty(BrokerId::new("test"));
        snapshot.generation = 7;
        snapshot.account = Some(AccountRef {
            id: AccountId::new("acct"),
            label: "Main".to_owned(),
            kind: AccountKind::Spot,
        });
        snapshot.products = Arc::new(vec![spec()]);
        snapshot.orders = vec![OrderView {
            order: order("o-1"),
            overlay: None,
        }];
        snapshot
    }

    #[test]
    fn an_edit_world_holds_the_order_its_account_its_connection_and_its_markets_rules() {
        let world = snapshot().edit_world(&OrderId::new("o-1"));
        assert_eq!(world.order, Some(order("o-1")));
        assert_eq!(world.account, Some(AccountId::new("acct")));
        assert_eq!(world.generation, 7);
        assert_eq!(world.spec, Some(spec()));
    }

    #[test]
    fn an_order_that_is_not_in_the_book_has_no_world_but_still_names_the_account() {
        let world = snapshot().edit_world(&OrderId::new("gone"));
        assert_eq!(world.order, None);
        assert_eq!(world.spec, None);
        assert_eq!(world.account, Some(AccountId::new("acct")));
        assert_eq!(world.generation, 7);
    }

    #[test]
    fn without_an_account_the_world_names_none() {
        let mut snapshot = snapshot();
        snapshot.account = None;
        assert_eq!(snapshot.edit_world(&OrderId::new("o-1")).account, None);
    }
}

#[cfg(test)]
mod order_block_tests {
    use super::*;
    use crate::model::capabilities::Tradability;
    use crate::model::test_support::d;
    use crate::model::types::{AccountRef, Permissions, Restrictions};

    fn id() -> BrokerId {
        BrokerId::new("acme")
    }

    fn product() -> ProductId {
        ProductId::new("BTC-USD")
    }

    fn spec(restrictions: Restrictions) -> ProductSpec {
        ProductSpec {
            id: product(),
            base: "BTC".to_owned(),
            quote: "USD".to_owned(),
            display_name: "BTC-USD".to_owned(),
            price_increment: d("0.01"),
            price_figures: None,
            base_increment: d("0.0001"),
            quote_increment: d("0.01"),
            base_min: d("0.0001"),
            base_max: None,
            quote_min: d("1"),
            quote_max: None,
            restrictions,
            fetched_ms: 0,
        }
    }

    fn caps(tradable: bool) -> Capabilities {
        let mut caps = Capabilities::blocked("no");
        if tradable {
            caps.tradable = Tradability::Yes;
        }
        caps
    }

    /// A live, healthy, trading connection that lists BTC-USD as tradable.
    fn ready() -> BrokerSnapshot {
        let mut snapshot = BrokerSnapshot::empty(id());
        snapshot.status = Status::Live;
        snapshot.session = Some(Session {
            permissions: Permissions {
                can_view: true,
                can_trade: true,
                trade_unstated: false,
                can_transfer: false,
            },
            accounts: Vec::<AccountRef>::new(),
        });
        snapshot.products = Arc::new(vec![spec(Restrictions::default())]);
        snapshot.capabilities = Arc::new(HashMap::from([(product(), caps(true))]));
        snapshot
    }

    #[test]
    fn a_live_healthy_trading_connection_with_a_tradable_market_has_no_block() {
        assert_eq!(ready().order_block(&product()), None);
    }

    #[test]
    fn the_connection_comes_first() {
        let mut snapshot = ready();
        snapshot.status = Status::Syncing;
        assert_eq!(snapshot.order_block(&product()), Some(OrderBlock::NotLive));
        snapshot.status = Status::Reconnecting {
            since_ms: 0,
            reason: String::new(),
        };
        assert_eq!(snapshot.order_block(&product()), Some(OrderBlock::NotLive));
        snapshot.status = Status::Failed(BrokerError::new(ErrorKind::Auth, "revoked"));
        assert_eq!(
            snapshot.order_block(&product()),
            Some(OrderBlock::NeedsAttention)
        );
        // A failed connection outranks every later reason.
        snapshot.session = None;
        assert_eq!(
            snapshot.order_block(&product()),
            Some(OrderBlock::NeedsAttention)
        );
    }

    #[test]
    fn an_unreadable_journal_then_a_view_only_key_then_the_market() {
        let mut snapshot = ready();
        snapshot.journal_error = Some(BrokerError::new(ErrorKind::Invalid, "unreadable"));
        snapshot.session = None;
        assert_eq!(
            snapshot.order_block(&product()),
            Some(OrderBlock::JournalUnreadable)
        );
        snapshot.journal_error = None;
        assert_eq!(snapshot.order_block(&product()), Some(OrderBlock::ViewOnly));
        snapshot.session = ready().session.map(|mut session| {
            session.permissions.can_trade = false;
            session
        });
        assert_eq!(snapshot.order_block(&product()), Some(OrderBlock::ViewOnly));
    }

    #[test]
    fn a_market_not_read_yet_is_told_from_one_that_is_not_offered() {
        let mut snapshot = ready();
        snapshot.capabilities = Arc::new(HashMap::new());
        assert_eq!(
            snapshot.order_block(&product()),
            Some(OrderBlock::RulesNotRead),
            "no market has been read yet"
        );
        snapshot.capabilities = Arc::new(HashMap::from([(ProductId::new("ETH-USD"), caps(true))]));
        assert_eq!(
            snapshot.order_block(&product()),
            Some(OrderBlock::MarketNotOffered),
            "the list is loaded and this market is not on it"
        );
    }

    #[test]
    fn an_untradable_market_says_why_in_the_brokers_words_or_a_plain_default() {
        let mut snapshot = ready();
        snapshot.capabilities = Arc::new(HashMap::from([(product(), caps(false))]));
        assert_eq!(
            snapshot.order_block(&product()),
            Some(OrderBlock::MarketNotTradable(NOT_TRADABLE))
        );
        snapshot.products = Arc::new(vec![spec(Restrictions {
            cancel_only: true,
            ..Restrictions::default()
        })]);
        assert_eq!(
            snapshot.order_block(&product()),
            Some(OrderBlock::MarketNotTradable(
                "This market only accepts cancellations right now."
            ))
        );
    }

    #[test]
    fn it_agrees_with_can_send_orders_about_the_connection() {
        let mut snapshot = ready();
        assert!(snapshot.can_send_orders());
        snapshot.journal_error = Some(BrokerError::new(ErrorKind::Invalid, "unreadable"));
        assert!(!snapshot.can_send_orders());
        assert!(snapshot.order_block(&product()).is_some());
        snapshot.journal_error = None;
        snapshot.status = Status::Stopped;
        assert!(!snapshot.can_send_orders());
        assert!(snapshot.order_block(&product()).is_some());
    }
}
