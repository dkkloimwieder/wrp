//! Firm sales at their existing dates without changing production orders.

use std::collections::BTreeSet;

use sqlx::PgPool;
use uuid::Uuid;

use crate::{Error, control, error};

/// Firms lines at their promises and releases at their scheduled dates.
///
/// # Errors
/// Rejects the entire request for unknown or closed sales, a selected line
/// without a promise or a database failure.
pub async fn firm(pool: &PgPool, lines: &[Uuid], releases: &[Uuid]) -> Result<(), Error> {
    change(pool, lines, releases, true).await
}

/// Removes firm status and keeps the dates.
///
/// # Errors
/// Returns the same errors as [firm].
pub async fn unfirm(pool: &PgPool, lines: &[Uuid], releases: &[Uuid]) -> Result<(), Error> {
    change(pool, lines, releases, false).await
}

async fn change(pool: &PgPool, lines: &[Uuid], releases: &[Uuid], firm: bool) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    control::lock_planning_control(&mut tx).await?;
    let mut pending: BTreeSet<_> = lines.iter().copied().collect();
    let mut parents = pending.clone();
    parents.extend(
        sqlx::query_scalar::<_, Uuid>(
            "SELECT sales_order_line_id FROM sales_order_line_release WHERE id=ANY($1)",
        )
        .bind(releases)
        .fetch_all(&mut *tx)
        .await?,
    );
    let ids: Vec<_> = parents.iter().copied().collect();
    let orders: Vec<Uuid> = sqlx::query_scalar(
        "SELECT h.id FROM sales_order h JOIN sales_order_status s ON s.id=h.status_id
         WHERE s.open AND h.id IN (SELECT sales_order_id FROM sales_order_line WHERE id=ANY($1))
         ORDER BY h.id FOR SHARE OF h",
    )
    .bind(&ids)
    .fetch_all(&mut *tx)
    .await?;
    let rows: Vec<(Uuid, bool, bool)> = sqlx::query_as(
        "SELECT l.id, s.open AND l.sales_order_id=ANY($2), l.promised_at IS NOT NULL
         FROM sales_order_line l JOIN sales_order_line_status s ON s.id=l.status_id
         WHERE l.id=ANY($1) ORDER BY l.id FOR NO KEY UPDATE OF l",
    )
    .bind(&ids)
    .bind(orders)
    .fetch_all(&mut *tx)
    .await?;
    for (id, open, promised) in rows {
        if !open {
            return Err(error::closed("sales order or line"));
        }
        if pending.remove(&id) && !promised {
            return Err(error::missing_promise(id));
        }
    }
    if let Some(id) = pending.first() {
        return Err(error::unknown("sales line", id));
    }
    let mut pending: BTreeSet<_> = releases.iter().copied().collect();
    let rows: Vec<(Uuid, Uuid, bool)> = sqlx::query_as(
        "SELECT r.id,r.sales_order_line_id,s.open FROM sales_order_line_release r
         JOIN sales_order_line_release_status s ON s.id=r.status_id
         WHERE r.id=ANY($1) ORDER BY r.id FOR NO KEY UPDATE OF r",
    )
    .bind(releases)
    .fetch_all(&mut *tx)
    .await?;
    for (id, parent, open) in rows {
        if !parents.contains(&parent) {
            return Err(error::unknown("sales release", id));
        }
        if !open {
            return Err(error::closed("sales release"));
        }
        pending.remove(&id);
    }
    if let Some(id) = pending.first() {
        return Err(error::unknown("sales release", id));
    }

    let changed = sqlx::query(
        "UPDATE sales_order_line SET firmed_at=CASE WHEN $2 THEN now() END
         WHERE id=ANY($1) AND (firmed_at IS NULL)=$2",
    )
    .bind(lines)
    .bind(firm)
    .execute(&mut *tx)
    .await?;
    let released = sqlx::query(
        "UPDATE sales_order_line_release SET firmed_at=CASE WHEN $2 THEN now() END
         WHERE id=ANY($1) AND (firmed_at IS NULL)=$2",
    )
    .bind(releases)
    .bind(firm)
    .execute(&mut *tx)
    .await?;
    if changed.rows_affected() + released.rows_affected() > 0 {
        control::advance_firming_seq(&mut tx).await?;
    }
    tx.commit().await?;
    Ok(())
}
