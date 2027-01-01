# Adding a broker

A broker is one module and one line in the registry. Nothing outside the module may name it (a
guard test in `lib.rs` fails the build if it does), and the application's interface needs no
change: it draws from the broker's `Descriptor` and the neutral model.

## Steps

1. **Module.** `src/<broker>/` behind a Cargo feature of the same name. Add the feature to
   `Cargo.toml`, and one `#[cfg(feature = "<broker>")]` line to `registry::all()` and `lib.rs`.
2. **Descriptor.** A `static Descriptor`: id (lower-case ASCII), display name, the credential
   fields its form collects (key, label, hint, secret?, kind), setup steps and permission note for
   the user, docs URL, `ClientIdRules` (maximum length; whether reusing an id returns the existing
   order), the market-data source whose symbols it trades, its `AccountModel`, whether orders move
   real money (`real_money`; `false` for a sandbox or other test environment, so the interface does
   not call it live), whether it is still `experimental` (not yet checked with a real key), and the minimum gap between requests.
3. **Signer.** Implement `auth::RequestSigner` for the way it authenticates (a signed token, an
   HMAC over the query, an HMAC with a nonce). Per-broker signers live in the broker's module.
   Never include a secret in an error; build every error through `http::HttpClient` or a
   `Scrubber`.
4. **`impl Broker`.** `resolve_market` maps a chart's market to this broker's product with no
   network call and **never substitutes** a different quote currency or venue; `connect` validates
   the credentials with reads only and returns a `Connection`.
5. **`impl Connection`.** `balances`, `products`, `product`, `quote`, `capabilities` (pure: from the
   product's rules and the credential's permissions, and honest about what is *not* possible),
   `preview`, `place`, `cancel`, `preview_edit`, `amend`, `order`, `open_orders`, `order_history`,
   `fills`, `find_by_client_id`, `fee_summary`, `open_stream`.
   * A broker that keeps no id of yours answers `find_by_client_id` with `Unsupported` and
     overrides `find_pending`, which gets the whole recorded order (`docs/bitpanda.md`).
   * A lookup that has to search by time starts from the record's date, which is by this computer's
     clock. Look well before it as well: "not found" closes the record as never placed.
   * Where an order needs something read before it is sent (a price to bound it with), that belongs in
     `prepare`; `place_prepared` then sends and reads nothing.
   * If your orders carry a time after which the broker refuses them, say it in `order_deadline_ms`
     and the broker's own time in `venue_now_ms`, never this computer's: an order that is not listed is
     then called never placed only after that end. Without them two minutes of waiting decide.
   * `place` is sent once. Any failure that leaves the outcome unknown (transport error, a 5xx, an
     unreadable 2xx) is `ErrorKind::OutcomeUnknown`.
   * `amend` changes the order in place, or reports an atomic replace. It never cancels and places.
   * Where positions are traded on margin: `positions`, `positions_in`, `margin`, `market_margin` and
     `set_leverage`, the `position` part of the preview, and `Capabilities::margin`
     ([margin-trading.md](margin-trading.md)). Where positions are only read, the first and the third.
     Say in `LiveOrder::acts_on` what the broker states about the position an order is for, and nothing
     it does not.
   * Money is `Decimal`, parsed from the broker's strings; never round an order.
6. **Stream.** `open_stream` spawns a thread that turns the broker's account messages into
   `StreamEvent`s and reconnects by itself with `ws::Backoff`. Sign again on every reconnect.
7. **Mock exchange.** A stateful fake (REST, and a WebSocket server if there is a stream) built from
   the broker's *published specification*, labelled constructed. Implement
   `testing::conformance::Exchange` over it and call `run_all` from a test: the adapter must pass
   the same scenarios as every other. One that trades on margin implements `MarginExchange` too and
   passes `testing::margin_conformance`.
8. **Docs.** `docs/<broker>.md`: what was verified, what was inferred, what is not implemented, and
   what could not be tested against the live service.

## What the shared layers already give you

The `Book` reducer (idempotent, ordered, notifies once), the runtime (state read, stream applied
after it, re-read after gaps, sleep and unknown outcomes), the submit/reconcile flow with its
journal, validation against product rules, redacted credentials, and the HTTP client's retry and
no-redirect rules.

**Connections.** Never open a socket or build an HTTP agent yourself (a guard test fails the build
if you do): the consumer may route everything through a proxy. Build requests with
`HttpClient::new(.., Arc::clone(env.network()))`, and open the stream's socket with
`ws::connect(url, read_timeout, network)`, then give the `Health` it returns the route with
`watch_route(network, url, route)`, so the stream reconnects when the route changes. Keep the
`Arc<dyn Network>` from `Env` in your connection for that. `HttpClient` looks names up through
`Network::resolve`, and `dial` does its own, so an adapter resolves nothing itself. A failed dial over a proxy comes back
from `ws::connect` as a fixed message naming only the error's kind, never the `Network`'s own text
(it may quote the proxy's reply or credentials), so show what `connect` returns and nothing more
about the dial.

The first account of the `Session` your connection returns is the account every journal entry is
scoped to, so its id must be non-empty and the same for the same credential every time (a
portfolio id, not a random one); `Exchange::account` in the conformance suite must return it. A
broker with one account per credential still names it.

## What not to build

Transfers, withdrawals, deposits or conversions. Cancel-and-replace presented as an edit. An
automatic retry of a write. A base-URL override that works in a release build.
