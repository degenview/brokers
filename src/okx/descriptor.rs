//! What the interface needs to know about OKX without naming it anywhere else.

use super::region;
use crate::adapter::{
    AccountModel, ClientIdRules, CredentialField, Descriptor, FieldChoice, FieldKind,
};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("okx");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_SECRET_KEY: &str = "secret_key";
pub const FIELD_PASSPHRASE: &str = "passphrase";
pub const FIELD_REGION: &str = "region";

/// Global first: it is the default, and what a key saved before the choice existed means.
const REGIONS: &[FieldChoice] = &[
    FieldChoice {
        value: region::GLOBAL,
        label: "Global (okx.com)",
    },
    FieldChoice {
        value: region::US,
        label: "United States and Australia (app.okx.com)",
    },
    FieldChoice {
        value: region::EEA,
        label: "European Economic Area (my.okx.com)",
    },
];

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "A UUID, 36 characters with dashes",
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
    CredentialField {
        key: FIELD_PASSPHRASE,
        label: "Passphrase",
        hint: "The one you chose when you created the key",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_REGION,
        label: "Account region",
        hint: "Where the account was registered",
        secret: false,
        kind: FieldKind::Choice(REGIONS),
    },
];

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "OKX",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to OKX on the site your account was registered with (okx.com, app.okx.com for the US and Australia, or my.okx.com for the EEA) and open Profile > API (Trading > API). Choose the same region below: OKX runs a separate service for each, and a key works only on its own.",
        "Create an API key for trading (not a demo key). Choose a passphrase and keep it: OKX asks for it with every request and cannot show it again.",
        "Tick Read. Tick Trade only if you want to place orders from DegenView.",
        "Do not tick Withdraw. DegenView never moves funds and does not need it.",
        "Under IP access, link the key to this computer's public IP address. OKX then refuses the key anywhere else; OKX may also delete a key that has no IP address after a period of not being used.",
        "Copy the API key, the secret key (shown once) and the passphrase into the fields below.",
    ],
    permission_note: "Read lets DegenView read balances and orders. Trade lets it place, change and cancel spot orders. Withdraw is never needed.",
    docs_url: "https://www.okx.com/docs-v5/en/#overview-rest-authentication",
    client_id: ClientIdRules {
        // `clOrdId` is 1 to 32 letters and digits, case-sensitive. The shared layer's ids are
        // 36-character UUIDs, which are sent without their dashes (32 hex digits) and shown with
        // them again, so the longest id accepted here is the UUID's.
        max_len: 36,
        // OKX refuses a reused id of an order that still exists (51016) and never returns that
        // order, so a retry looks first.
        idempotent: false,
    },
    market_source: "okx",
    account_model: AccountModel::Flat,
    real_money: true,
    // Verified against the published specification, recorded traffic and the public endpoints,
    // not yet against a real key.
    experimental: true,
    us_only: false,
    // OKX limits per API key and per endpoint: orders 60 requests per 2 seconds, order lists and
    // balances 5 to 20 per 2 seconds. A gap of 250 ms keeps one sync (about five calls) and a burst
    // of cancels under the tightest of them.
    min_request_gap_ms: 250,
};
