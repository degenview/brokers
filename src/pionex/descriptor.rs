//! What the interface needs to know about Pionex without naming it anywhere else.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("pionex");

pub const FIELD_API_KEY: &str = "api_key";
pub const FIELD_API_SECRET: &str = "api_secret";

const FIELDS: &[CredentialField] = &[
    CredentialField {
        key: FIELD_API_KEY,
        label: "API key",
        hint: "Shown on the API Management page of your account",
        secret: true,
        kind: FieldKind::Text,
    },
    CredentialField {
        key: FIELD_API_SECRET,
        label: "API secret",
        hint: "Created together with the API key",
        secret: true,
        kind: FieldKind::Text,
    },
];

/// The time one unit of Pionex's request weight takes here. Pionex allows 10 a second for each
/// address and for each account, and bans for 60 seconds (longer with every further request) when
/// that is exceeded. An application's Pionex charts share the address's allowance, so this adapter
/// keeps to half of it: 5 a second (see `api.rs`).
const WEIGHT_UNIT_MS: u64 = 200;

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "Pionex",
    credential_fields: FIELDS,
    setup_steps: &[
        "Sign in to pionex.com and open Account, then API Management (pionex.com/my-account/api).",
        "Click Create API. Turn on Enable reading, which lets DegenView read balances and orders, and Enable trading, which lets it place and cancel spot orders.",
        "Leave Enable transfer and every bot, earn and institutional permission off. DegenView never moves funds and does not need them.",
        "If you restrict the key to certain IP addresses, add this computer's public address, or Pionex refuses every request.",
        "Copy the API key and the API secret into the fields below.",
    ],
    permission_note: "Enable reading is needed to connect, and Enable trading to place and cancel spot orders. Pionex does not tell DegenView whether a key may trade, so a key without that permission is only noticed when an order is refused. Never turn on Enable transfer: DegenView does not use it.",
    docs_url: "https://www.pionex.com/docs/api-docs/references/api-key-guide",
    client_id: ClientIdRules {
        // Letters, digits and hyphens.
        max_len: 64,
        // A reused id is refused (TRADE_REPEAT_CLIENT_ORDER_ID) and the earlier order is not
        // returned, so a retry looks the order up first.
        idempotent: false,
    },
    market_source: "pionex",
    account_model: AccountModel::Flat,
    real_money: true,
    // Built from the published documentation and checked against the service only without a valid
    // key (markets, prices, how it refuses a key it does not know).
    experimental: true,
    us_only: false,
    positions: false,
    read_only: false,
    min_request_gap_ms: WEIGHT_UNIT_MS,
};
