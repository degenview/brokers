# Brokers Crate

Broker adapters and a trading model for [DegenView](https://github.com/degenview/degenview).
Coinbase Advanced Trade, Binance, Kraken, OKX, Bitvavo, Bitpanda Fusion, Bybit, BingX, Bitget (spot), Hyperliquid (spot and perpetuals), Robinhood (crypto) and Alpaca (US stocks and ETFs). Blocking Rust: no UI, no database, no async runtime.

## Responsibilities

**This crate**

* Talks to the exchange: balances, markets, quotes, orders, fills, and a live account stream.
* Checks an order against the market's rules and suggests the nearest valid value. Never rounds.
* Sends an order once. If the result is unknown, only a lookup by `ClientOrderId` settles it.
* Keeps an order book in sync (REST plus stream) on one worker thread per broker.
* Keeps credentials out of errors, `Debug` output and logs.

**The application supplies**

* The UI, and the confirmation step before any order.
* `SecretStore`: where credentials live.
* `PendingJournal`: a durable record of orders sent and not yet confirmed (must survive a restart).
* `Waker` and `NoticeSink`: how the runtime asks for a redraw and reports events.

**Nobody does:** moving funds. There is no transfer, withdrawal or deposit code, and no adapter asks
for a permission that would allow it.

## Public API

| Item | What it is |
| --- | --- |
| `registry::{all, by_id, id_for}` | The brokers compiled in. |
| `Broker`, `Descriptor` | One exchange: its id, credential fields, rules; `resolve_market`, `connect`. |
| `Connection` | One blocking session: `balances`, `products`, `quote`, `preview`, `place`, `cancel`, `amend`, `order`, `open_orders`, `order_history`, `fills`, `find_by_client_id`, `open_stream`. |
| `Credentials`, `SecretStore` | A broker's secrets (redacted `Debug`) and where the app keeps them. |
| `Env` | Clock, stream timing, the `Network` to connect through, and loopback-only URL overrides (debug and test builds). |
| `Network`, `Route`, `Proxy`, `Direct` | How connections are made: the application answers `route(url)` (direct, or a proxy), `dial(host, port, timeout)` and, if it looks host names up itself, `resolve(host, port, timeout)`; the default `Direct` connects straight to the host. |
| `OrderDraft`, `validate` | What to place, and the check against `ProductSpec` rules. |
| `LiveOrder`, `LiveFill`, `Balance`, `ProductSpec`, `Quote` | The model. All amounts are `Decimal`. |
| `Capabilities` | What a credential can do in a market, and why not if it can't. |
| `BrokerError`, `ErrorKind` | One error type. `OutcomeUnknown` means look the order up, don't resend. |
| `submit::{submit, reconcile, retry}` | Record, send once, settle. Used by the runtime; usable alone. |
| `BrokerRuntime`, `RuntimeConfig` | The managed path: `start`, then `submit`, `preview`, `cancel`, `amend`, ... each returning `Pending<T>`. |
| `BrokerSnapshot` | What the UI reads: `status`, `orders`, `pending`, `balances`, `can_send_orders()`. |
| `model::pending::PendingJournal` | The journal trait the app implements. `MemoryJournal` for tests. |
| `auth`, `http`, `ws`, `Scrubber` | For adapter authors: signer trait, HTTP client, WebSocket plumbing. |
| `testing` (feature) | Loopback mock exchange and the conformance suite. Tests only. |

## Brokers

| Id | Money | Credentials |
| --- | --- | --- |
| `coinbase` | real | CDP API key: `name` and `private_key` |
| `coinbase-sandbox` | none (`real_money = false`) | none; canned answers |
| `binance` | real | HMAC API key: `api_key` and `secret_key` |
| `kraken` | real, `experimental` | API key + private key: `api_key` and `private_key` |
| `okx` | real, `experimental` | API key + secret key + passphrase: `api_key`, `secret_key` and `passphrase` |
| `alpaca` | real, `experimental` | API key ID + secret key: `key_id` and `secret_key` (a live-account key) |
| `alpaca-paper` | none (`real_money = false`), `experimental` | the same two fields, from a paper account |
| `bitvavo` | real, `experimental` | API key + API secret: `api_key` and `api_secret` (View + Trade, never Withdraw) |
| `robinhood` | real, `experimental`, `us_only` (US customers) | Crypto Trading API key and your Ed25519 private key: `api_key` and `private_key` |
| `bitpanda` | real, `experimental` | Bitpanda Fusion API key: `api_key` (Read + Trade, never Transfer) |
| `bybit` | real, `experimental` | Bybit (global, spot) HMAC API key: `api_key` and `secret_key` (Read-Write with Spot Trade, never Withdrawal or Transfer) |
| `bingx` | real, `experimental` | BingX (global, spot) API key: `api_key` and `secret_key` (read-only plus spot trading, never Withdrawal or any Transfer) |
| `bitget` | real, `experimental` | Bitget (global, spot, Unified Trading Account) API key: `api_key`, `secret_key` and `passphrase` (read-only, or read and write on Unified account trade; never Withdrawal or a transfer) |
| `bitget-demo` | **simulated**, `experimental` | Bitget demo trading (same feature): a Demo API key, secret key and passphrase |
| `hyperliquid` | real, `experimental` | Hyperliquid spot: the account's public address and an API wallet's private key: `account` and `api_wallet_key` (never the wallet's own key, which is refused) |
| `hyperliquid-testnet` | none (`real_money = false`), `experimental` | the same two fields, for the test network |
| `hyperliquid-perp` | real, `experimental` | Hyperliquid perpetuals, builders' markets included, with positions, leverage, stop loss and take profit: the same two fields |
| `hyperliquid-perp-testnet` | none (`real_money = false`), `experimental` | Hyperliquid's own perpetuals on the test network, with positions, leverage, stop loss and take profit: `account` and `api_wallet_key` |

Details and what was verified: [docs/coinbase.md](docs/coinbase.md), [docs/binance.md](docs/binance.md), [docs/kraken.md](docs/kraken.md), [docs/okx.md](docs/okx.md), [docs/alpaca.md](docs/alpaca.md), [docs/bitvavo.md](docs/bitvavo.md), [docs/robinhood.md](docs/robinhood.md), [docs/bitpanda.md](docs/bitpanda.md), [docs/bybit.md](docs/bybit.md), [docs/bingx.md](docs/bingx.md), [docs/bitget.md](docs/bitget.md), [docs/hyperliquid.md](docs/hyperliquid.md).
Positions, leverage and reduce-only orders: [docs/margin-trading.md](docs/margin-trading.md).
Adding a broker: [docs/adding-a-broker.md](docs/adding-a-broker.md).

## Example

```rust,no_run
use std::sync::Arc;
use degenview_brokers::model::pending::MemoryJournal;
use degenview_brokers::{registry, BrokerId, BrokerRuntime, Credentials, Env, RuntimeConfig};

let coinbase = registry::by_id(BrokerId::new("coinbase")).expect("compiled in");
let credentials = Credentials::new()
    .with("name", "organizations/…/apiKeys/…")
    .with("private_key", "-----BEGIN EC PRIVATE KEY-----\n…");

// One session, called directly.
let connection = coinbase.connect(&credentials, &Env::default())?;
for balance in connection.balances()? {
    println!("{} {}", balance.asset, balance.available);
}

// Or managed: a worker thread keeps the book current; the UI polls the snapshot.
# struct Redraw; impl degenview_brokers::Waker for Redraw { fn wake(&self) {} }
# struct Notices; impl degenview_brokers::NoticeSink for Notices { fn notice(&self, _: degenview_brokers::model::reducer::Notice) {} }
let config = RuntimeConfig::new(Env::default(), Arc::new(MemoryJournal::new()), Arc::new(Redraw), Arc::new(Notices));
let runtime = BrokerRuntime::start(coinbase, credentials, config);
let snapshot = runtime.snapshot();
println!("{:?}, can send orders: {}", snapshot.status, snapshot.can_send_orders());
# Ok::<(), degenview_brokers::BrokerError>(())
```

## Guarantees

* An order is never rounded; a value off its increment comes back with a suggestion.
* A write is sent once and never retried. Unfinished means `OutcomeUnknown`, and a 409 on a write counts as unfinished.
* An order that is about a position is sent only if it would still do to it what the user was told, and one that trades at once and only makes a position smaller must be reduce only. Leverage never changes with an order.
* An unconfirmed order belongs to the account that sent it; another account's records are held untouched.
* Requests go only to the broker's own host, redirects are not followed, and no secret reaches an error.
* Connections go through the `Network` the application supplies (`Env::with_network`). A proxy never changes the target host and TLS ends at the broker, so a proxy sees the host name and encrypted bytes only. Nothing reads `HTTP_PROXY`, `HTTPS_PROXY` or `ALL_PROXY` on its own: the default is direct. The route is asked again for every request, and an open stream reconnects within about a second of a change.
* Host names for HTTP requests are looked up through `Network::resolve`. It answers `None` unless the application has its own resolver (DNS over HTTPS, say); a failed lookup there sends nothing and does not fall back to the system.

## Development

```bash
cargo test --all-features
cargo clippy --all-targets --all-features -- -D warnings
cargo fmt --all -- --check
cargo deny check
```

Tests never reach the network or a real exchange. Licensed GPL-3.0-only.
