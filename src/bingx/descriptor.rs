//! What the interface needs to know about BingX without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("bingx");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_SECRET_KEY: &str = "secret_key";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "Shown on the API management page of your account",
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
    display_name: "BingX",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to bingx.com and open the API management page of your account (Account > API management).",
        "Create a new API key. BingX makes a new key read-only: it can read balances and orders and nothing else.",
        "To place orders from DegenView, also enable spot trading for the key. Leave futures trading off: DegenView trades spot only.",
        "Do not enable withdrawals, universal (account-to-account) transfers or internal transfers. DegenView never moves funds and does not need them.",
        "Restrict the key to this computer's public IP address. BingX then refuses the key from anywhere else.",
        "Copy the API key and the secret key (shown once) into the fields below.",
    ],
    permission_note: "Read-only lets DegenView read balances and orders. Enabling spot trading lets it place and cancel spot orders. Withdrawal and transfer permissions are never needed.",
    docs_url: "https://developers.bingx.com/api-docs",
    client_id: ClientIdRules {
        // `newClientOrderId` is 1 to 40 letters, digits and underscores, so the dashes of the
        // 36-character id this crate makes are sent as underscores and read back as dashes (see
        // `mapping::wire_client_id`).
        max_len: 36,
        // A reused id of an order that is still active is refused, and the order is not returned,
        // so a retry looks first.
        idempotent: false,
    },
    market_source: "bingx",
    account_model: AccountModel::Flat,
    real_money: true,
    // Checked against the published documentation and the public endpoints, not yet against a
    // real key.
    experimental: true,
    us_only: false,
    // BingX counts per account and endpoint: 10 orders a second, 5 cancels, trade lists and
    // balance reads a second, 2 fee-rate reads a second, and 1 market-list read a second per
    // address (the connection spaces that one further). Going over blocks that endpoint for a
    // fixed 300 seconds, so the pace is kept well under: a gap of 250 ms is 4 requests a second.
    min_request_gap_ms: 250,
};
