//! Undo of firming under the publication lock.
//!
//! One call is one transaction. An order that cannot change is a refusal in the result
//! and does not stop the other orders. A database error undoes the complete call.
//!
//! No row is deleted, because the rows of stored runs name the firm orders. Planning
//! reads only firmed rows, so the next run plans the needs of a cancelled order again.
//!
//! The save of a run names firm orders and holds `FOR KEY SHARE` on them until it commits.
//! Lock these rows `FOR NO KEY UPDATE`. This mode does not conflict with the save.

use std::collections::BTreeSet;

use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::{Error, control};

/// The result of an undo for one firm planned order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Undone {
    /// ID from the request.
    pub firm_planned_order_id: Uuid,
    /// What the call did with this order.
    pub result: UndoResult,
}

/// What an undo did with one firm planned order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UndoResult {
    /// This call cancelled the firm planned order.
    Done,
    /// An earlier call cancelled it.
    AlreadyDone,
    /// The firm planned order did not change.
    Refused(Refusal),
}

/// Why an undo did not change an order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    /// The rule that refuses the undo.
    pub reason: RefusalReason,
    /// One sentence or more for the planner.
    pub message: String,
}

/// The rule that refuses an undo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalReason {
    /// No firm planned order has this ID.
    Unknown,
    /// The firm planned order already has a purchase, work or transfer order.
    Converted,
}

impl RefusalReason {
    /// Returns the stable name for programs.
    pub fn name(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Converted => "converted",
        }
    }
}

/// Cancels firm planned orders that have no operational order yet.
///
/// The next run plans their needs again. The frozen lines and hours stay, so
/// [firm_planned_order](crate::firm_planned_order) can firm the same planned order again
/// while its run is the published one. An authoritative run that read the firm orders
/// before this call ends as stale.
///
/// The result has one entry for each distinct ID, in ascending order.
///
/// # Errors
///
/// Returns database failures only. No order changed then.
pub async fn unfirm_planned_orders(pool: &PgPool, ids: &[Uuid]) -> Result<Vec<Undone>, Error> {
    let ids: Vec<Uuid> = BTreeSet::from_iter(ids.iter().copied())
        .into_iter()
        .collect();
    // A waiter must see the changes of the previous holder in its next statement.
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    control::lock_planning_control(&mut tx).await?;
    lock_firm_orders(&mut tx, &ids).await?;
    let results = unfirm(&mut tx, &ids).await?;
    if results.iter().any(|r| r.result == UndoResult::Done) {
        control::advance_firming_seq(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(results)
}

async fn lock_firm_orders(db: &mut PgConnection, ids: &[Uuid]) -> Result<(), Error> {
    sqlx::query(
        "SELECT FROM mrp_firm_planned_order WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE",
    )
    .bind(ids)
    .execute(db)
    .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Claim {
    id: Uuid,
    order_type: String,
    status: String,
    /// Number of the purchase, work or transfer order.
    number: Option<String>,
}

async fn unfirm(db: &mut PgConnection, ids: &[Uuid]) -> Result<Vec<Undone>, Error> {
    let claims: Vec<Claim> = sqlx::query_as(
        "SELECT f.id, f.order_type, f.status, coalesce(p.number, w.number, t.number) AS number
         FROM mrp_firm_planned_order f
         LEFT JOIN purchase_order p ON p.id = f.converted_purchase_order_id
         LEFT JOIN work_order w ON w.id = f.converted_work_order_id
         LEFT JOIN transfer_order t ON t.id = f.converted_transfer_order_id
         WHERE f.id = ANY($1) ORDER BY f.id",
    )
    .bind(ids)
    .fetch_all(&mut *db)
    .await?;
    sqlx::query(
        "UPDATE mrp_firm_planned_order SET status = 'cancelled'
         WHERE id = ANY($1) AND status = 'firmed'",
    )
    .bind(ids)
    .execute(db)
    .await?;
    let mut claims = claims.into_iter().peekable();
    let results = ids.iter().map(|&id| Undone {
        firm_planned_order_id: id,
        result: match claims.next_if(|claim| claim.id == id) {
            None => refused(
                RefusalReason::Unknown,
                format!("Unknown firm planned order {id}."),
            ),
            Some(claim) => unfirm_result(&claim),
        },
    });
    Ok(results.collect())
}

/// Decides from the status that the locked row had before the change.
fn unfirm_result(claim: &Claim) -> UndoResult {
    let Claim {
        id,
        order_type,
        status,
        number,
    } = claim;
    match (status.as_str(), number) {
        ("firmed", None) => UndoResult::Done,
        ("cancelled", None) => UndoResult::AlreadyDone,
        ("converted", Some(number)) => refused(
            RefusalReason::Converted,
            format!(
                "Firm planned order {id} is converted to {order_type} order {number}. \
                 Clear this order first."
            ),
        ),
        // The database requires an order exactly when the status is converted.
        _ => unreachable!("firm planned order {id} is {status} with the order {number:?}"),
    }
}

fn refused(reason: RefusalReason, message: String) -> UndoResult {
    UndoResult::Refused(Refusal { reason, message })
}
