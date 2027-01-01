//! What the interface needs to know about the venue.

use crate::adapter::{AccountModel, ClientIdRules, CredentialField, Descriptor, FieldKind};
use crate::model::types::BrokerId;

pub const ID: BrokerId = BrokerId::new("forexcom");

pub const USERNAME: &str = "username";
pub const PASSWORD: &str = "password";
pub const APP_KEY: &str = "app_key";

pub static DESCRIPTOR: Descriptor = Descriptor {
    id: ID,
    display_name: "FOREX.com",
    credential_fields: &[
        CredentialField {
            key: USERNAME,
            label: "Username",
            hint: "The one you sign in to FOREX.com with",
            secret: false,
            kind: FieldKind::Text,
        },
        CredentialField {
            key: PASSWORD,
            label: "Password",
            hint: "Your FOREX.com password",
            secret: true,
            kind: FieldKind::Text,
        },
        CredentialField {
            key: APP_KEY,
            label: "AppKey",
            hint: "Given out by FOREX.com on request",
            secret: true,
            kind: FieldKind::Text,
        },
    ],
    setup_steps: &[
        "Open a live account at FOREX.com. API access is not offered without one.",
        "Ask FOREX.com customer service for API access and an AppKey (PartnershipServices@cityindex.com handles requests). They may ask you to accept API terms.",
        "Enter your FOREX.com username, password and the AppKey in the fields below. Two-factor sign-in cannot be completed here.",
    ],
    permission_note: "FOREX.com has no read-only sign-in: this password can also trade. DegenView only reads the account and sends no order.",
    docs_url: "https://www.forex.com/en-us/trading-platforms/more-services/api-trading/",
    // Nothing is sent, so no id is ever made.
    client_id: ClientIdRules {
        max_len: 32,
        idempotent: false,
    },
    market_source: "forexcom",
    account_model: AccountModel::Flat,
    real_money: true,
    experimental: true,
    us_only: false,
    positions: true,
    read_only: true,
    // The host refuses more than 500 requests in 5 seconds.
    min_request_gap_ms: 200,
};
