//! What OKX said about an amend after it accepted it.
//!
//! An amend's reply only says the request was taken in. Whether the order was changed is told on
//! the `orders` channel, in the push that carries the `reqId` the request was sent with and an
//! `amendResult` (`0` applied, `-1` refused, `1` refused and the order cancelled). The stream
//! records each result here and the amend that is waiting for it reads it.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How many results are kept. An amend reads its own within seconds.
const KEPT: usize = 64;

/// How OKX said an amend went.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Result {
    Applied,
    /// OKX's code and text for the refusal, and whether it also cancelled the order.
    Refused {
        code: String,
        msg: String,
        cancelled: bool,
    },
}

#[derive(Default)]
struct Inner {
    results: HashMap<String, Result>,
    order: VecDeque<String>,
}

/// The results the stream has seen, and whether it is connected to see more.
#[derive(Default)]
pub struct Amends {
    inner: Mutex<Inner>,
    arrived: Condvar,
    live: AtomicBool,
}

impl Amends {
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The stream is subscribed (or no longer is).
    pub fn set_live(&self, live: bool) {
        self.live.store(live, Ordering::Release);
    }

    /// Whether a result can be expected on the stream.
    pub fn is_live(&self) -> bool {
        self.live.load(Ordering::Acquire)
    }

    pub fn record(&self, req_id: &str, result: Result) {
        if req_id.is_empty() {
            return;
        }
        let mut inner = self.lock();
        if inner.results.insert(req_id.to_owned(), result).is_none() {
            inner.order.push_back(req_id.to_owned());
            while inner.order.len() > KEPT {
                if let Some(old) = inner.order.pop_front() {
                    inner.results.remove(&old);
                }
            }
        }
        self.arrived.notify_all();
    }

    /// The result for `req_id`, waiting up to `limit` for it to arrive.
    pub fn wait(&self, req_id: &str, limit: Duration) -> Option<Result> {
        let deadline = Instant::now() + limit;
        let mut inner = self.lock();
        loop {
            if let Some(result) = inner.results.get(req_id) {
                return Some(result.clone());
            }
            let left = deadline.checked_duration_since(Instant::now())?;
            inner = self
                .arrived
                .wait_timeout(inner, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn a_result_is_found_whether_it_came_before_or_during_the_wait() {
        let amends = Arc::new(Amends::default());
        amends.record("a", Result::Applied);
        assert_eq!(
            amends.wait("a", Duration::from_millis(1)),
            Some(Result::Applied)
        );
        assert_eq!(amends.wait("b", Duration::from_millis(5)), None);
        let writer = Arc::clone(&amends);
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            writer.record(
                "b",
                Result::Refused {
                    code: "51503".into(),
                    msg: "gone".into(),
                    cancelled: false,
                },
            );
        });
        assert!(matches!(
            amends.wait("b", Duration::from_secs(5)),
            Some(Result::Refused { .. })
        ));
        thread.join().unwrap();
    }

    #[test]
    fn only_the_newest_results_are_kept() {
        let amends = Amends::default();
        for n in 0..(KEPT + 10) {
            amends.record(&format!("r{n}"), Result::Applied);
        }
        assert_eq!(amends.wait("r0", Duration::ZERO), None);
        assert!(
            amends
                .wait(&format!("r{}", KEPT + 9), Duration::ZERO)
                .is_some()
        );
        amends.record("", Result::Applied);
        assert_eq!(amends.wait("", Duration::ZERO), None);
    }
}
