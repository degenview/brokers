//! FOREX.com (StoneX's CIAPI), **read only**: margin, open positions, stop and limit orders and
//! trade history of a margin account. No order is placed, changed or cancelled through it.
//!
//! Signing in needs the account's username and password and an AppKey StoneX gives out on
//! request. FOREX.com has no read-only credential, so the password could also trade; this
//! adapter only ever reads. Built from public descriptions of CIAPI and never run against the
//! service: see `docs/forexcom.md`.

mod api;
mod connection;
mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
mod mapping;
mod stream;
mod wire;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::Result;
use crate::model::types::ProductId;
use crate::secret::Credentials;

pub use connection::ForexComConnection;
pub use descriptor::{DESCRIPTOR, ID};

/// The keys of the credential fields.
pub use descriptor::{
    APP_KEY as FIELD_APP_KEY, PASSWORD as FIELD_PASSWORD, USERNAME as FIELD_USERNAME,
};

/// The id of the market FOREX.com names `name`: capitals, each run of anything but letters and
/// digits written as one `_` (`EUR/USD` is `EUR_USD`, `Germany 40` is `GERMANY_40`). The
/// application files its FOREX.com charts under the same ids.
fn market_id(name: &str) -> String {
    name.split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("_")
        .to_uppercase()
}

pub struct ForexCom;

impl Broker for ForexCom {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, market: &MarketRef) -> ProductResolution {
        let expected = DESCRIPTOR.market_source;
        if !market.source.eq_ignore_ascii_case(expected) {
            return ProductResolution::OtherSource { expected };
        }
        let id = market_id(&market.symbol);
        if id.is_empty() {
            ProductResolution::Unrecognised
        } else {
            ProductResolution::Market(ProductId::new(id))
        }
    }

    fn connect(&self, credentials: &Credentials, env: &Env) -> Result<Box<dyn Connection>> {
        ForexComConnection::open(credentials, env).map(|c| Box::new(c) as Box<dyn Connection>)
    }
}

#[cfg(test)]
mod tests;
