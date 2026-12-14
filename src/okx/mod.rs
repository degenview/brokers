//! OKX spot. The only module that names OKX.
//!
//! (Work in progress: the connection is not written yet.)

mod descriptor;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
pub mod signer;

use crate::adapter::{Broker, Connection, Descriptor, Env, MarketRef, ProductResolution};
use crate::error::{BrokerError, Result};
use crate::secret::Credentials;

pub use descriptor::{DESCRIPTOR, FIELD_API_KEY, FIELD_PASSPHRASE, FIELD_SECRET_KEY, ID};

pub struct Okx;

impl Broker for Okx {
    fn descriptor(&self) -> &'static Descriptor {
        &DESCRIPTOR
    }

    fn resolve_market(&self, _market: &MarketRef) -> ProductResolution {
        ProductResolution::Unrecognised
    }

    fn connect(&self, _credentials: &Credentials, _env: &Env) -> Result<Box<dyn Connection>> {
        Err(BrokerError::unsupported("not written yet"))
    }
}
