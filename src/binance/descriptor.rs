//! What the interface needs to know about Binance without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("binance");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_SECRET_KEY: &str = "secret_key";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "64 letters and digits",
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
    display_name: "Binance",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to binance.com and open Account > API Management.",
        "Create an API key and choose System generated (HMAC). Other key types are not supported.",
        "Tick Enable Reading, and Enable Spot & Margin Trading only if you want to place orders from DegenView.",
        "Do not tick Enable Withdrawals or any transfer permission. DegenView never moves funds and does not need them.",
        "Under IP access restrictions, restrict the key to this computer's public IP address. Binance then refuses the key anywhere else.",
        "Copy the API key and the secret key (shown once) into the fields below.",
    ],
    permission_note: "Reading lets DegenView read balances and orders. Spot & Margin Trading lets it place and cancel spot orders. Withdrawals and transfers are never needed.",
    docs_url: "https://developers.binance.com/docs/binance-spot-api-docs/rest-api/request-security",
    client_id: ClientIdRules {
        // `newClientOrderId` is 1 to 36 characters from `[.A-Za-z0-9:/_-]`.
        max_len: 36,
        // An id may be reused once the earlier order with it is filled, and a reused id of an open
        // order is refused: Binance never returns the existing order, so a retry looks first.
        idempotent: false,
    },
    market_source: "binance",
    account_model: AccountModel::Flat,
    real_money: true,
    experimental: false,
    us_only: false,
    // The limit is 6000 request weight a minute (100 a second) and the heaviest reads weigh 20-80.
    min_request_gap_ms: 200,
};
