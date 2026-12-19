//! What the interface needs to know about Kraken without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("kraken");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_PRIVATE_KEY: &str = "private_key";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "56 characters, ending in a letter or digit",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_PRIVATE_KEY,
        label: "Private key",
        hint: "Shown once, when the key is created: 88 characters ending in ==",
        secret: true,
        kind: FieldKind::Base64,
    },
];

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "Kraken",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to kraken.com and open the API settings of your account (Settings, then API).",
        "Create an API key. Tick Query Funds, Query open orders & trades and Query closed orders & trades: DegenView reads balances, orders and fills with them.",
        "To place orders from DegenView also tick Create & modify orders and Cancel & close orders, and under WebSocket interface choose On. Without WebSocket interface DegenView cannot follow an order live, so it does not trade with the key.",
        "Do not tick Deposit funds, Withdraw funds or Earn funds, or any permission to add or change withdrawal addresses. DegenView never moves funds and does not need them.",
        "Under IP address restriction, enter this computer's public IP address. Kraken then refuses the key anywhere else. Give the key an expiry date if you can.",
        "Copy the API key and the private key (shown once) into the fields below.",
    ],
    permission_note: "Query Funds, Query open orders & trades and Query closed orders & trades let DegenView read balances, orders and fills. Create & modify orders and Cancel & close orders let it place, change and cancel spot orders, and WebSocket interface lets it follow them live. Deposit, Withdraw and Earn are never needed.",
    docs_url: "https://docs.kraken.com/api/docs/guides/spot-rest-auth",
    client_id: ClientIdRules {
        // `cl_ord_id` is a UUID (36 characters with dashes, or 32 without) or free text of up to
        // 18 characters. The shared layer's ids are 36-character UUIDs.
        max_len: 36,
        // Kraken enforces uniqueness over *open* orders only, and its answer to a reused id is
        // not documented: it may refuse it, or accept it once the earlier order has finished.
        // Either way it never returns the existing order, so a retry looks first.
        idempotent: false,
    },
    market_source: "kraken",
    account_model: AccountModel::Flat,
    real_money: true,
    // Verified against recorded traffic and the public endpoints, not yet against a real key.
    experimental: true,
    us_only: false,
    // Kraken's call counter is per API key: 15 (Starter) or 20 (Intermediate, Pro), 1 per call
    // and 2 for trade history, draining 0.33 to 1 a second. A gap of one second keeps a burst of a
    // sync (about five calls, one of them costing two) well below that maximum. Sustained use at
    // this pace would still outrun a Starter key's drain, which the runtime's polling (a sync a
    // minute) does not. Public calls are spaced the same way; their own limit is not documented.
    min_request_gap_ms: 1000,
};
