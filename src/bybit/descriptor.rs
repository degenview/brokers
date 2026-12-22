//! What the interface needs to know about Bybit without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("bybit");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_SECRET_KEY: &str = "secret_key";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "Shown on the API page of your account",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_SECRET_KEY,
        label: "Secret key",
        hint: "Shown once, when the key is created",
        secret: true,
        kind: FieldKind::Text,
    },
];

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "Bybit",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to bybit.com and open Account > API. Only the global bybit.com works: accounts of Bybit's regional sites (such as the EU, Netherlands, Turkey or Kazakhstan sites) use other servers.",
        "Create a System-generated API key (HMAC). Self-generated (RSA) keys are not supported.",
        "Choose Read-Only, or Read-Write and tick Spot Trade if you want to place orders from DegenView.",
        "Do not tick Withdrawal, Account Transfer or Subaccount Transfer. DegenView never moves funds and does not need them.",
        "Under IP restrictions, link the key to this computer's public IP address. Bybit then refuses the key anywhere else, and expires keys that have no IP address after a while.",
        "Copy the API key and the secret key (shown once) into the fields below.",
    ],
    permission_note: "Read-Only lets DegenView read balances and orders. Read-Write with Spot Trade lets it place, change and cancel spot orders. Withdrawal and transfer permissions are never needed.",
    docs_url: "https://bybit-exchange.github.io/docs/v5/guide#authentication",
    client_id: ClientIdRules {
        // `orderLinkId` is at most 36 letters, digits, dashes and underscores.
        max_len: 36,
        // Bybit refuses a reused id of an order that is still open (`170141`) and does not return
        // that order, so a retry looks first.
        idempotent: false,
    },
    market_source: "bybit",
    account_model: AccountModel::Flat,
    real_money: true,
    // Checked against the published documentation and the public endpoints, not yet against a
    // real key.
    experimental: true,
    us_only: false,
    // Orders, amends and reads are limited per second and account: 10 a second for amends and
    // 20 a second for the rest of spot trading; all traffic from one address shares 600 requests
    // in 5 seconds. A gap of 120 ms (about 8 a second) keeps one sync, and a burst of cancels,
    // under the tightest of them.
    min_request_gap_ms: 120,
};
