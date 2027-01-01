//! Placing an order without ever placing it twice or losing track of it.
//!
//! The rules, in order:
//!
//! 1. Everything that has to be read is read first ([`Connection::prepare`]). Then the order is
//!    written to the [`PendingJournal`] with the time it ends, **before** it is sent. If it cannot be
//!    recorded it is not sent.
//! 2. It is sent exactly once. A write that did not finish ends as `OutcomeUnknown` and the journal
//!    entry stays.
//! 3. Only a lookup by [`ClientOrderId`] resolves an unknown outcome ([`reconcile`]). "Not found"
//!    is believed only once the order cannot appear any more: [`EXPIRED_MARGIN_MS`] past the end the
//!    order itself carries, on the venue's clock, or where it carries none after [`SETTLE_MS`] of
//!    waiting. Setting this computer's clock changes neither. (The record's own date is by that
//!    clock, and a lookup that has to search by time starts from it: an adapter allows for one that
//!    was wrong.)
//! 4. Sending again is an explicit act ([`retry`]), uses the **same** client order id, and looks
//!    first. It sends what was approved then, which can be long ago: an interface that offers to look
//!    an order up uses [`reconcile`] alone ([`crate::BrokerRuntime::look_up`]).
//! 5. A submission belongs to the **account** of the session that made it. Only a session on that
//!    account looks it up, settles it or sends it again; a session on another account (a different
//!    portfolio or sub-account, say) refuses, because the same client order id means nothing there and a
//!    "not found" would be a lie that deletes the only record of a live order.
//! 6. An order that is about a position (reduce only, or approved for what it does to one) is sent
//!    only if it would still do that, and one that opens or increases a position only at the leverage
//!    and margin mode that were approved. Both are read once more, the position last. One that would
//!    trade at once and only make a position smaller is not sent unless it is reduce only.
//! 7. "Not sent" is said only when nothing left the machine: the order could not be recorded, or
//!    the broker clearly refused it. Once the broker has accepted an order, failing to *update the
//!    journal* never takes that back: the order is returned as placed, with the failure alongside
//!    ([`Submitted::unsettled`]), and the entry stays until a lookup can settle it.

use std::time::Duration;

use rust_decimal::Decimal;

use crate::adapter::{ClientIdRules, Clock, Connection, Prepared};
use crate::error::{BrokerError, ErrorKind, Result};
use crate::model::orders::PlacedOrder;
use crate::model::pending::{JournalError, PendingJournal, PendingSubmission, SubmissionOutcome};
use crate::model::position::{
    NOT_REDUCE_ONLY, effect_of, lacks_reduce_only, position_of, reduce_problem,
};
use crate::model::types::{
    AccountId, AccountKind, ClientOrderId, LiveOrder, OrderDraft, PositionEffect,
};

/// How long a broker is given to list an order it accepted before "not listed" is believed.
pub const SETTLE_MS: i64 = 120_000;
/// The same, as [`reconcile`] is told how long it has been.
pub const SETTLE: Duration = Duration::from_millis(SETTLE_MS as u64);
/// How far before the submission a lookup starts, to allow for clock differences.
const LOOKBACK_MS: i64 = 60_000;
/// How long after an order's own end the venue is given to list it.
pub const EXPIRED_MARGIN_MS: i64 = 60_000;

fn journal_failure(error: impl std::fmt::Display) -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        "The order could not be recorded safely, so it was not sent.",
    )
    .with_detail(error.to_string())
}

/// The account this connection trades in. A connection that cannot name one cannot send an order:
/// the record could not say whose it is.
pub fn session_account(connection: &dyn Connection) -> Result<AccountId> {
    connection
        .session()
        .accounts
        .first()
        .map(|account| account.id.clone())
        .filter(|id| !id.as_str().is_empty())
        .ok_or_else(|| {
            BrokerError::new(
                ErrorKind::Invalid,
                "The connection does not name an account, so the order was not sent.",
            )
        })
}

fn other_account() -> BrokerError {
    BrokerError::new(
        ErrorKind::Invalid,
        "That order belongs to another account. Nothing was sent or changed.",
    )
}

/// The session's account, if `entry` is its own.
fn own_account(connection: &dyn Connection, entry: &PendingSubmission) -> Result<AccountId> {
    let account = session_account(connection)?;
    if entry.belongs_to(&account) {
        Ok(account)
    } else {
        Err(other_account())
    }
}

/// An order the broker accepted.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Submitted {
    pub placed: PlacedOrder,
    /// The journal entry could not be marked settled. The order is live all the same; the entry
    /// stays, and a later lookup settles it.
    pub unsettled: Option<JournalError>,
}

/// What a reconciliation found.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Reconciled {
    /// The broker has the order.
    Placed(Box<LiveOrder>),
    /// The broker has the order, and the journal entry could not be marked settled.
    PlacedUnsettled(Box<LiveOrder>, JournalError),
    /// The broker does not list it and has had long enough: it was not placed.
    NotPlaced,
    /// The broker does not list it yet. Ask again shortly; do not resend.
    NotListedYet,
}

fn placed_from(order: &LiveOrder) -> PlacedOrder {
    PlacedOrder {
        order_id: order.id.clone(),
        product: order.product.clone(),
        side: order.side,
    }
}

/// Whether the user approved an order that takes on risk: then the leverage counts too.
fn opens(draft: &OrderDraft) -> bool {
    !draft.reduce_only
        && matches!(
            draft.approved.effect,
            Some(PositionEffect::Opens | PositionEffect::Increases | PositionEffect::Flips)
        )
}

/// What an order is about could not be read, so it was not sent.
fn unread(what: &str, error: BrokerError) -> BrokerError {
    if matches!(error.kind, ErrorKind::Auth | ErrorKind::Permission) {
        return error;
    }
    BrokerError {
        kind: ErrorKind::Invalid,
        user_text: format!(
            "The {what} could not be read again ({}), so the order was not sent.",
            error.user_text.trim_end_matches('.')
        ),
        ..error
    }
}

/// Reads the leverage and the position an order is about and compares them with what the user was
/// told, the position last. An error means that nothing was sent, a failure to read included: it is
/// never an unknown outcome.
fn still_does_what_was_approved(connection: &dyn Connection, draft: &OrderDraft) -> Result<()> {
    if !draft.reduce_only && draft.approved.effect.is_none() && !trades_positions(connection) {
        return Ok(());
    }
    let refuse = |text: String| Err(BrokerError::invalid(format!("{text} Nothing was sent.")));
    let Some(size) = draft.base_size() else {
        return refuse("An order on a position is sized in the asset itself.".to_owned());
    };
    if opens(draft) {
        let Some(approved) = draft.approved.margin else {
            return refuse(
                "This order takes margin, and at what leverage was not said when it was checked. Check it again."
                    .to_owned(),
            );
        };
        let now = connection
            .market_margin(&draft.product)
            .map_err(|error| unread("leverage", error))?
            .terms;
        if now != approved {
            return refuse(format!(
                "The leverage changed since you checked this order: it was {approved} and is {now} now. Check it again."
            ));
        }
    }
    let open = connection
        .positions_in(&draft.product)
        .map_err(|error| unread("position", error))?;
    let position = position_of(draft, &open);
    if draft.reduce_only
        && let Some(problem) = reduce_problem(position, draft.side, size)
    {
        return refuse(problem.to_string());
    }
    let effect = effect_of(position, draft.side, size);
    let changed = |what: &str| {
        refuse(format!(
            "The position changed since you checked this order, which would now {what}. Check it again."
        ))
    };
    if draft
        .approved
        .effect
        .is_some_and(|approved| approved != effect)
    {
        return changed("do something else");
    }
    if lacks_reduce_only(draft, effect) {
        return refuse(NOT_REDUCE_ONLY.to_owned());
    }
    // One that opens or increases a position opens all of its size whatever there is, and one that
    // reduces opens nothing. What a flip opens is what the position leaves of it.
    let held = position.map_or(Decimal::ZERO, |position| position.size);
    if draft.approved.effect == Some(PositionEffect::Flips)
        && draft.approved.held.is_none_or(|approved| held < approved)
    {
        return changed("open a larger one the other way");
    }
    Ok(())
}

/// Whether orders of this session are about positions.
fn trades_positions(connection: &dyn Connection) -> bool {
    let accounts = &connection.session().accounts;
    accounts
        .first()
        .is_some_and(|account| account.kind == AccountKind::Derivatives)
}

/// Records, sends and settles one order. See the module rules.
pub fn submit(
    connection: &dyn Connection,
    journal: &dyn PendingJournal,
    draft: &OrderDraft,
    client_id: &ClientOrderId,
    clock: &dyn Clock,
) -> Result<Submitted> {
    let account = session_account(connection)?;
    send(connection, journal, draft, client_id, account, clock)
}

/// An error from before anything was sent. Whatever its kind, it is never an unknown outcome.
pub(crate) fn nothing_sent(error: BrokerError) -> BrokerError {
    match error.kind {
        ErrorKind::Invalid
        | ErrorKind::Unsupported
        | ErrorKind::Rejected
        | ErrorKind::Auth
        | ErrorKind::Permission => error,
        _ => BrokerError {
            kind: ErrorKind::Invalid,
            user_text: format!(
                "{}. Nothing was sent.",
                error.user_text.trim_end_matches('.')
            ),
            ..error
        },
    }
}

/// Everything that takes time comes first; then the order's time starts, the record is written with
/// it, and the order goes out carrying it. A failure before the record leaves an older record of the
/// same order as it was.
fn send(
    connection: &dyn Connection,
    journal: &dyn PendingJournal,
    draft: &OrderDraft,
    client_id: &ClientOrderId,
    account: AccountId,
    clock: &dyn Clock,
) -> Result<Submitted> {
    let prepared = connection.prepare(draft).map_err(nothing_sent)?;
    // The position last: whatever took time before this cannot have made the answer old.
    still_does_what_was_approved(connection, draft)?;
    let prepared = Prepared {
        expires_ms: connection.order_deadline_ms(),
        ..prepared
    };
    let entry = PendingSubmission {
        broker: connection.broker(),
        account,
        client_id: client_id.clone(),
        draft: draft.clone(),
        created_ms: clock.now_ms(),
        expires_ms: prepared.expires_ms,
    };
    journal.record(&entry).map_err(journal_failure)?;
    match connection.place_prepared(draft, client_id, &prepared) {
        Ok(placed) => {
            // The broker has the order. Whatever happens to the journal, it is live.
            let unsettled = journal
                .resolve(
                    entry.broker,
                    &entry.account,
                    &entry.client_id,
                    &SubmissionOutcome::Placed(placed.order_id.clone()),
                )
                .err();
            Ok(Submitted { placed, unsettled })
        }
        // The broker said no, clearly, or nothing was sent: nothing is live. (`Invalid` from a
        // write means no request left: the HTTP layer reports every unreadable answer as
        // `OutcomeUnknown`.)
        Err(error)
            if matches!(
                error.kind,
                ErrorKind::Rejected
                    | ErrorKind::Invalid
                    | ErrorKind::Unsupported
                    | ErrorKind::Auth
                    | ErrorKind::Permission
            ) =>
        {
            let _ = journal.resolve(
                entry.broker,
                &entry.account,
                &entry.client_id,
                &SubmissionOutcome::NotPlaced,
            );
            Err(error)
        }
        // Anything else may have reached the broker: the entry stays until a lookup settles it.
        Err(error) => Err(BrokerError {
            kind: ErrorKind::OutcomeUnknown,
            ..error
        }),
    }
}

/// Whether an order that is not listed can still appear. Where the order carries the time it ends,
/// that decides, on the venue's clock. Otherwise it is how long this program has waited
/// (`waited`). This computer's clock has no say: setting it an hour ahead would call a live order
/// never placed, and it would be sent again.
fn has_had_its_time(
    connection: &dyn Connection,
    entry: &PendingSubmission,
    waited: Duration,
) -> bool {
    match entry.expires_ms {
        Some(expires) => connection
            .venue_now_ms()
            .is_some_and(|now| now >= expires.saturating_add(EXPIRED_MARGIN_MS)),
        None => waited >= SETTLE,
    }
}

/// Looks the order up by client id and settles the journal entry if the answer is final.
/// `waited` is how long this program has known of the entry since it was last sent, measured with
/// [`Clock::uptime_ms`].
///
/// ```
/// # use degenview_brokers::{Connection, submit};
/// # use degenview_brokers::model::pending::{PendingJournal, PendingSubmission};
/// # fn f(to: &dyn Connection, journal: &dyn PendingJournal, entry: &PendingSubmission) {
/// let found = submit::reconcile(to, journal, entry, std::time::Duration::from_secs(5));
/// # }
/// ```
///
/// It is a length and not a time: a caller that still gives the time now would have every order
/// that is not listed yet called never placed.
///
/// ```compile_fail
/// # use degenview_brokers::{Connection, submit};
/// # use degenview_brokers::model::pending::{PendingJournal, PendingSubmission};
/// # fn f(to: &dyn Connection, journal: &dyn PendingJournal, entry: &PendingSubmission) {
/// let now_ms: i64 = 1_700_000_000_000;
/// let found = submit::reconcile(to, journal, entry, now_ms);
/// # }
/// ```
pub fn reconcile(
    connection: &dyn Connection,
    journal: &dyn PendingJournal,
    entry: &PendingSubmission,
    waited: Duration,
) -> Result<Reconciled> {
    own_account(connection, entry)?;
    // Judged before the lookup: one that began too early does not count, however long it took.
    let is_over = has_had_its_time(connection, entry, waited);
    let since = entry.created_ms.saturating_sub(LOOKBACK_MS);
    match connection.find_pending(entry, since)? {
        Some(order) => {
            // Found: it is live whether or not the journal can be told.
            match journal.resolve(
                entry.broker,
                &entry.account,
                &entry.client_id,
                &SubmissionOutcome::Placed(order.id.clone()),
            ) {
                Ok(()) => Ok(Reconciled::Placed(Box::new(order))),
                Err(error) => Ok(Reconciled::PlacedUnsettled(Box::new(order), error)),
            }
        }
        None if is_over => {
            journal
                .resolve(
                    entry.broker,
                    &entry.account,
                    &entry.client_id,
                    &SubmissionOutcome::NotPlaced,
                )
                .map_err(|error| {
                    // The broker does not have it; the entry stays and is looked at again.
                    BrokerError::new(
                        ErrorKind::Transient,
                        "The record of this order could not be updated. It will be checked again.",
                    )
                    .with_detail(error.to_string())
                })?;
            Ok(Reconciled::NotPlaced)
        }
        None => Ok(Reconciled::NotListedYet),
    }
}

/// Sends an unresolved submission again, at the user's request, under its original client order
/// id. It looks first, so an order that was in fact placed is found rather than doubled.
pub fn retry(
    connection: &dyn Connection,
    journal: &dyn PendingJournal,
    rules: &ClientIdRules,
    entry: &PendingSubmission,
    waited: Duration,
    clock: &dyn Clock,
) -> Result<Submitted> {
    let account = own_account(connection, entry)?;
    match reconcile(connection, journal, entry, waited)? {
        Reconciled::Placed(order) => {
            return Ok(Submitted {
                placed: placed_from(&order),
                unsettled: None,
            });
        }
        Reconciled::PlacedUnsettled(order, error) => {
            return Ok(Submitted {
                placed: placed_from(&order),
                unsettled: Some(error),
            });
        }
        Reconciled::NotListedYet if !rules.idempotent => {
            return Err(BrokerError::new(
                ErrorKind::OutcomeUnknown,
                "The order is not listed yet. Wait a little and check again before sending it again.",
            ));
        }
        Reconciled::NotListedYet | Reconciled::NotPlaced => {}
    }
    // Recorded again for the new attempt, dated anew: a lost reply to this one is judged by when it
    // was sent, not by when the first one was.
    send(
        connection,
        journal,
        &entry.draft,
        &entry.client_id,
        account,
        clock,
    )
}
