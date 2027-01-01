//! Minimal READ COMMITTED postings for the MRP stand-in.
//!
//! Receipts lock the PO line, its release schedule, eligible allocation lines,
//! then any work order inputs referenced by the new reservations.
//! Builds lock the work order, its operation lines and downstream input lines
//! together, allocation lines, then source inventory.
//! A loss locks as a build does, and the operations of the order before their lines. It
//! locks every reservation of the order, because each of them can get smaller.
//! All three lock the unit types and then the items right after the lines of the order, so a
//! change to whole units waits for the posting.
//! Builds and losses use FOR NO KEY UPDATE. A plan that is being stored and a receipt take
//! key locks on the same rows in another order, so FOR UPDATE could stop one of them.
//! Each set is locked in ID order. Rollover locks allocation headers in ID order
//! before assigning new line numbers. Demand priority uses need dates in the
//! planning timezone, then creation timestamp and ID. Work inputs use the
//! operation start, then the work order start. Undated demand uses the local posting date.
//!
//! The catalog tracks release receipts through receipt lines until it adds a
//! release received total. Builds post balances directly. There are no build
//! tables or inv_trx ledger entries in this stand-in. Lost units never were in stock, so
//! only the parts that they used change the inventory.
//!
//! # Limits of the stand-in
//!
//! - The allocation command checks reservations against remaining demand.
//! - It also checks reservations against remaining inbound supply.
//! - Generic sales line locks use the line date. Extraction resolves their release dates.
//! - The allocation command checks that supply and demand belong to the allocation site.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Utc};
use mrp_core::qty;
use rust_decimal::Decimal;
use sqlx::{FromRow, PgConnection, PgPool};
use uuid::Uuid;

use crate::{Error, Reservation, error, whole_units};

/// One physical receipt against a purchase line.
#[derive(Debug, Clone)]
pub struct ReceivePoLine {
    /// Open purchase order line.
    pub line_id: Uuid,
    /// Optional scheduled release owned by the line.
    pub release_id: Option<Uuid>,
    /// Actual quantity received.
    pub quantity: Decimal,
    /// Unit of the actual receipt.
    pub uom_id: Uuid,
    /// Stockable destination at the order site.
    pub location_id: Uuid,
    /// Keep the stock unavailable pending inspection.
    pub inspection: bool,
    /// Physical receipt time.
    pub receipt_at: DateTime<Utc>,
}

/// A portion of one reservation moved to the new inventory identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rollover {
    /// Original inbound allocation line.
    pub inbound_id: Uuid,
    /// New on-hand allocation line.
    pub on_hand_id: Uuid,
    /// Moved quantity in the allocation line's unit.
    pub quantity: Decimal,
    /// Unit shared by both allocation lines.
    pub uom_id: Uuid,
}

/// Committed receipt identities and reservations in fulfillment order.
#[derive(Debug)]
pub struct ReceiptOutcome {
    /// Posted document.
    pub receipt_id: Uuid,
    /// Origin of any new inventory locks.
    pub receipt_line_id: Uuid,
    /// New stock identity for the full receipt.
    pub inventory_id: String,
    /// Reservations moved to stock.
    pub rolled: Vec<Rollover>,
}

/// Actual material taken from one inventory identity for a build.
#[derive(Debug, Clone)]
pub struct Consumption {
    /// Material input of the work order.
    pub input_line_id: Uuid,
    /// Stock to consume.
    pub inventory_id: String,
    /// Actual consumed quantity.
    pub quantity: Decimal,
    /// Unit of the consumption.
    pub uom_id: Uuid,
}

/// Good output and independently measured inputs of one build.
#[derive(Debug, Clone)]
pub struct PostBuild {
    /// Open work order.
    pub work_order_id: Uuid,
    /// Accepted primary product quantity.
    pub completed_quantity: Decimal,
    /// Unit of the completed quantity.
    pub uom_id: Uuid,
    /// Stockable destination at the work order site.
    pub location_id: Uuid,
    /// Physical completion time.
    pub completed_at: DateTime<Utc>,
    /// Actual input quantities.
    pub consumptions: Vec<Consumption>,
}

/// Committed output and reservations of a build.
#[derive(Debug)]
pub struct BuildOutcome {
    /// New inventory identity for the accepted output.
    pub inventory_id: String,
    /// Reservations moved from the work order to stock.
    pub rolled: Vec<Rollover>,
}

/// Units that an operation lost, and the parts that nobody has posted for them.
///
/// A build is the only other posting for used parts, and it refuses a closed order. If no
/// unit of the order is left, this call is the last chance to post the parts. Without them,
/// they stay in stock, and MRP plans too few. If some units are left, a later build can post
/// the parts too. Until then, MRP keeps their need.
#[derive(Debug, Clone)]
pub struct PostScrap {
    /// Open work order.
    pub work_order_id: Uuid,
    /// Operation of this order that lost the units. It can be closed already.
    pub operation_id: Uuid,
    /// Lost units.
    pub quantity: Decimal,
    /// Unit of the lost units.
    pub uom_id: Uuid,
    /// Physical time of the loss.
    pub scrapped_at: DateTime<Utc>,
    /// Used parts that no build has posted. It can be empty.
    ///
    /// The operation of each input must be open, as for a build. Post the parts of an
    /// operation before it closes.
    pub consumptions: Vec<Consumption>,
}

/// Units of one reservation that are free again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FreedReservation {
    /// Reservation that got smaller.
    pub allocation_line_id: Uuid,
    /// Freed quantity in the unit of the reservation.
    pub quantity: Decimal,
    /// Unit of the reservation.
    pub uom_id: Uuid,
}

/// Committed quantities of a work order after a loss.
#[derive(Debug)]
pub struct ScrapOutcome {
    /// New order quantity in the unit of the order.
    pub quantity: Decimal,
    /// All units that the order has lost until now, in the unit of the order.
    pub scrapped_quantity: Decimal,
    /// Whether the order closed, because no unit is in process any more.
    pub closed: bool,
    /// Reservations of parts, then reservations of the output.
    pub freed: Vec<FreedReservation>,
}

#[derive(FromRow)]
struct Order {
    id: Uuid,
    number: String,
    site_location_id: Uuid,
    item_id: Uuid,
    demand_pool_id: Uuid,
    uom_id: Uuid,
    open: bool,
}

#[derive(FromRow)]
struct Unit {
    compatible: bool,
    conversion_rate: Decimal,
    code: String,
    base_code: String,
    item_number: String,
    whole_units: bool,
}

async fn load_unit(db: &mut PgConnection, item: Uuid, unit: Uuid) -> Result<Unit, Error> {
    let found: Unit = sqlx::query_as(
        "SELECT i.uom_type_id = u.uom_type_id AS compatible, u.conversion_rate, u.code,
                coalesce(b.code, 'base units') AS base_code, i.number AS item_number, y.whole_units
         FROM item i JOIN unit_of_measure_type y ON y.id = i.uom_type_id
         LEFT JOIN unit_of_measure b ON b.uom_type_id = y.id AND b.base
         CROSS JOIN unit_of_measure u WHERE i.id = $1 AND u.id = $2",
    )
    .bind(item)
    .bind(unit)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| error::unknown("unit", unit))?;
    if !found.compatible {
        return Err(error::wrong_uom());
    }
    Ok(found)
}

async fn rate(db: &mut PgConnection, item: Uuid, unit: Uuid) -> Result<Decimal, Error> {
    Ok(load_unit(db, item, unit).await?.conversion_rate)
}

fn exact_quantity(qty: Decimal, rate: Decimal) -> Option<Decimal> {
    // Each numeric(18, 6) movement must preserve the full base quantity.
    qty.checked_div(rate)
        .filter(|n| *n > Decimal::ZERO && *n < Decimal::from(1_000_000_000_000_i64))
        .filter(|n| n.normalize().scale() <= 6)
        // A rounded product can hide a rounded quotient.
        .filter(|n| crate::exact_base_quantity(*n, rate).ok() == Some(qty))
}

fn in_unit(
    qty: Decimal,
    rate: Decimal,
    unit: Uuid,
    record: impl std::fmt::Display,
) -> Result<Decimal, Error> {
    exact_quantity(qty, rate).ok_or_else(|| {
        error::posting_quantity(format_args!(
            "{record}, quantity {} in base units, target unit {unit}",
            qty.normalize()
        ))
    })
}

// The record and the field that a refusal of a posted quantity names.
struct Posted<'a> {
    id: Uuid,
    number: &'a str,
    field: &'static str,
}

// Each posted quantity comes through here, so no fraction of a whole item gets in.
// The caller has locked the unit type of the item.
async fn posting_quantity(
    db: &mut PgConnection,
    record: Posted<'_>,
    item: Uuid,
    qty: Decimal,
    unit: Uuid,
) -> Result<Decimal, Error> {
    let invalid = || {
        error::posting_quantity(format_args!(
            "record {}, quantity {qty} in unit {unit}",
            record.id
        ))
    };
    exact_quantity(qty, Decimal::ONE).ok_or_else(invalid)?;
    let found = load_unit(db, item, unit).await?;
    let base = crate::exact_base_quantity(qty, found.conversion_rate).map_err(|_| invalid())?;
    if found.whole_units && !base.fract().is_zero() {
        let reason = whole_units::refusal(
            record.number,
            &found.item_number,
            (&qty.normalize().to_string(), &found.code),
            (&base.normalize().to_string(), &found.base_code),
        );
        return Err(error::fraction(record.field, reason));
    }
    Ok(base)
}

async fn new_stock(
    db: &mut PgConnection,
    order: &Order,
    location: Uuid,
    qty: Decimal,
    inspection: bool,
) -> Result<String, Error> {
    let eligible: bool = sqlx::query_scalar(
        "SELECT t.stockable AND l.site_location_id = $2
         FROM location l JOIN location_type t ON t.id = l.type_id WHERE l.id = $1",
    )
    .bind(location)
    .bind(order.site_location_id)
    .fetch_optional(&mut *db)
    .await?
    .ok_or_else(|| error::unknown("location", location))?;
    if !eligible {
        return Err(error::location());
    }
    let stock: Option<Uuid> = sqlx::query_scalar("SELECT stock_uom_id FROM item WHERE id = $1")
        .bind(order.item_id)
        .fetch_one(&mut *db)
        .await?;
    let stock = stock.ok_or_else(error::wrong_uom)?;
    let amount = in_unit(
        qty,
        rate(db, order.item_id, stock).await?,
        stock,
        format_args!("stock for item {}", order.item_id),
    )?;
    Ok(sqlx::query_scalar(
        "INSERT INTO inventory
             (item_id, demand_pool_id, location_id, quantity, uom_id, type_id, status_id)
         VALUES ($1, $2, $3, $4, $5, (SELECT id FROM inventory_type WHERE code = 'stock'),
                 (SELECT id FROM inventory_status WHERE code = $6)) RETURNING id",
    )
    .bind(order.item_id)
    .bind(order.demand_pool_id)
    .bind(location)
    .bind(amount)
    .bind(stock)
    .bind(if inspection { "inspection" } else { "active" })
    .fetch_one(db)
    .await?)
}

/// Posts one purchase receipt, moving eligible reservations before leaving free stock.
///
/// A receipt without a release ID stays unnamed. Its quantity follows the
/// remaining schedule in date order for reservation rollover. A named receipt
/// cannot displace supply needed by reservations on another release.
pub async fn receive_po_line(
    pool: &PgPool,
    request: ReceivePoLine,
) -> Result<ReceiptOutcome, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let order: Order = sqlx::query_as(
        "SELECT p.id, l.number, p.site_location_id, l.item_id, l.demand_pool_id, l.uom_id,
                ps.open AND ls.open AS open
         FROM purchase_order_line l JOIN purchase_order p ON p.id = l.purchase_order_id
         JOIN purchase_order_status ps ON ps.id = p.status_id
         JOIN purchase_order_line_status ls ON ls.id = l.status_id
         WHERE l.id = $1 FOR UPDATE OF l",
    )
    .bind(request.line_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| error::unknown("purchase line", request.line_id))?;
    if !order.open {
        return Err(error::closed("purchase order or line"));
    }
    whole_units::lock_types(&mut tx, &[order.item_id]).await?;
    let qty = posting_quantity(
        &mut tx,
        Posted {
            id: request.line_id,
            number: &order.number,
            field: "quantity",
        },
        order.item_id,
        request.quantity,
        request.uom_id,
    )
    .await?;
    let line_rate = rate(&mut tx, order.item_id, order.uom_id).await?;
    let received = in_unit(
        qty,
        line_rate,
        order.uom_id,
        format_args!("purchase line {}", request.line_id),
    )?;
    let portions = receipt_portions(&mut tx, &request, line_rate, qty).await?;
    let at = request.receipt_at;
    let source = Source::Purchase(request.line_id, portions.keys().copied().collect());
    let locks = lock_allocations(&mut tx, source, &[], at).await?;
    let inventory_id = new_stock(
        &mut tx,
        &order,
        request.location_id,
        qty,
        request.inspection,
    )
    .await?;
    let receipt_id = sqlx::query_scalar(
        "INSERT INTO receipt
             (number, purchase_order_id, site_location_id, receipt_at, type_id, status_id)
         VALUES ('RC-' || uuidv7(), $1, $2, $3,
                 (SELECT id FROM receipt_type WHERE code = 'purchase'),
                 (SELECT id FROM receipt_status WHERE code = 'posted')) RETURNING id",
    )
    .bind(order.id)
    .bind(order.site_location_id)
    .bind(at)
    .fetch_one(&mut *tx)
    .await?;
    let receipt_line_id = sqlx::query_scalar(
        "INSERT INTO receipt_line
             (receipt_id, line_number, number, purchase_order_line_id,
              purchase_order_line_release_id, received_quantity, uom_id, location_id, status_id)
         SELECT id, 10, number || '-10', $2, $3, $4, $5, $6,
                (SELECT id FROM receipt_line_status WHERE code = 'posted')
         FROM receipt WHERE id = $1 RETURNING id",
    )
    .bind(receipt_id)
    .bind(request.line_id)
    .bind(request.release_id)
    .bind(request.quantity)
    .bind(request.uom_id)
    .bind(request.location_id)
    .fetch_one(&mut *tx)
    .await?;
    sqlx::query(
        "UPDATE purchase_order_line SET received_quantity = received_quantity + $2 WHERE id = $1",
    )
    .bind(request.line_id)
    .bind(received)
    .execute(&mut *tx)
    .await?;
    let rolled = rollover(
        &mut tx,
        &locks,
        &inventory_id,
        Some(receipt_line_id),
        qty,
        portions,
        at,
    )
    .await?;
    tx.commit().await?;
    Ok(ReceiptOutcome {
        receipt_id,
        receipt_line_id,
        inventory_id,
        rolled,
    })
}

// A partial sum can exceed Decimal precision even when the total fits.
// Check each line first, then sum all releases or inputs in one numeric query.
async fn reservation_totals<'a>(
    db: &mut PgConnection,
    locks: impl Iterator<Item = (Uuid, &'a Reservation)>,
) -> Result<BTreeMap<Uuid, Decimal>, Error> {
    let mut ids = Vec::new();
    let mut quantities = Vec::new();
    for (id, lock) in locks {
        ids.push(id);
        quantities.push(lock.converted()?.0);
    }
    let totals: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT id, trim_scale(sum(qty))::text
         FROM unnest($1::uuid[], $2::numeric[]) AS locks(id, qty)
         GROUP BY id ORDER BY id",
    )
    .bind(ids)
    .bind(quantities)
    .fetch_all(db)
    .await?;
    totals
        .into_iter()
        .map(|(id, total)| {
            let qty = Decimal::from_str_exact(&total).map_err(|_| {
                error::posting_quantity(format_args!("reservation total {total} for {id}"))
            })?;
            Ok((id, qty))
        })
        .collect()
}

// A receipt can shrink a release through FIFO absorption or the parent cap.
// Only unnamed receipts can roll the difference on any affected release.
async fn receipt_portions(
    db: &mut PgConnection,
    request: &ReceivePoLine,
    rate: Decimal,
    qty: Decimal,
) -> Result<BTreeMap<Uuid, Decimal>, Error> {
    #[derive(FromRow)]
    struct Release {
        id: Uuid,
        open: bool,
        closed: bool,
        balance: Decimal,
        prior: Decimal,
        line_open: Option<Decimal>,
    }
    let rows: Vec<Release> = sqlx::query_as(
        "WITH locked AS (
             SELECT * FROM purchase_order_line_release
             WHERE purchase_order_line_id = $1 ORDER BY id FOR UPDATE
         ), named AS (
             SELECT rl.purchase_order_line_release_id AS id,
                    sum(rl.received_quantity * u.conversion_rate) AS qty
             FROM receipt_line rl
             JOIN receipt h ON h.id = rl.receipt_id
             JOIN receipt_status hs ON hs.id = h.status_id AND hs.code = 'posted'
             JOIN receipt_line_status ls ON ls.id = rl.status_id AND ls.code = 'posted'
             JOIN purchase_order_line l ON l.id = rl.purchase_order_line_id
                                       AND l.purchase_order_id = h.purchase_order_id
             JOIN item i ON i.id = l.item_id
             JOIN unit_of_measure u ON u.id = rl.uom_id AND u.uom_type_id = i.uom_type_id
             WHERE l.id = $1 AND rl.purchase_order_line_release_id IS NOT NULL
             GROUP BY rl.purchase_order_line_release_id
         )
         SELECT r.id, s.open, s.closed, greatest(0, r.quantity * $2 - coalesce(n.qty, 0)) AS balance,
                l.received_quantity * $2 - coalesce((SELECT sum(qty) FROM named), 0) AS prior,
                (l.ordered_quantity - l.received_quantity) * $2 AS line_open
         FROM locked r
         JOIN purchase_order_line l ON l.id = r.purchase_order_line_id
         JOIN purchase_order_line_release_status s ON s.id = r.status_id
         LEFT JOIN named n ON n.id = r.id
         WHERE s.open OR s.closed OR r.id = $3
         ORDER BY s.closed DESC, r.scheduled_at, r.release_number, r.id",
    )
    .bind(request.line_id)
    .bind(rate)
    .bind(request.release_id)
    .fetch_all(&mut *db)
    .await?;
    let mut portions = BTreeMap::new();
    let mut reserved = BTreeMap::new();
    if let Some(id) = request.release_id {
        let release = rows
            .iter()
            .find(|r| r.id == id)
            .ok_or_else(|| error::unknown("purchase release", id))?;
        if !release.open {
            return Err(error::closed("purchase release"));
        }
        portions.insert(id, qty);
        // Read active balances after locking the line and all its releases.
        let locks: Vec<Reservation> = sqlx::query_as(concat!(
            include_str!("extract/active_allocation_lines.sql"),
            " AND l.supply_purchase_order_line_id = $2 AND l.supply_purchase_order_line_release_id <> $3
              ORDER BY l.id"
        ))
        .bind(request.receipt_at)
        .bind(request.line_id)
        .bind(id)
        .fetch_all(&mut *db)
        .await?;
        if locks.is_empty() {
            return Ok(portions);
        }
        reserved = reservation_totals(
            db,
            locks
                .iter()
                .filter_map(|lock| Some((lock.supply_purchase_order_line_release_id?, lock))),
        )
        .await?;
    }
    let Some(line) = rows.first() else {
        return Ok(portions);
    };
    let mut prior = line.prior.max(Decimal::ZERO);
    // A named receipt increases both cumulative and named quantities equally.
    // The same unassigned units can then spill onto a later release.
    let mut posted = if request.release_id.is_some() {
        prior
    } else {
        line.prior
            .checked_add(qty)
            .ok_or_else(error::quantity)?
            .max(Decimal::ZERO)
    };
    let mut old_cap = line.line_open.map(|q| q.max(Decimal::ZERO));
    let mut new_cap = old_cap
        .map(|q| q.checked_sub(qty).ok_or_else(error::quantity))
        .transpose()?
        .map(|q| q.max(Decimal::ZERO));
    for row in rows {
        let (before, _) =
            crate::reconcile_release(row.balance, row.closed, &mut prior, &mut old_cap)?;
        let balance = if request.release_id == Some(row.id) {
            row.balance
                .checked_sub(qty)
                .ok_or_else(error::quantity)?
                .max(Decimal::ZERO)
        } else {
            row.balance
        };
        let (after, _) = crate::reconcile_release(balance, row.closed, &mut posted, &mut new_cap)?;
        if before <= after {
            continue;
        }
        if reserved.get(&row.id).is_some_and(|&locked| locked > after) {
            return Err(error::overallocated_release(row.id));
        }
        if request.release_id.is_none() {
            portions.insert(
                row.id,
                before.checked_sub(after).ok_or_else(error::quantity)?,
            );
        }
    }
    Ok(portions)
}

enum Source {
    Purchase(Uuid, Vec<Uuid>),
    Work(Uuid),
    // A work order and all its input lines.
    Loss(Uuid, Vec<Uuid>),
}

// Lock both sides of a build or a loss in one ordered scan. Only inbound rows roll.
async fn lock_allocations(
    db: &mut PgConnection,
    source: Source,
    stock: &[String],
    at: DateTime<Utc>,
) -> Result<Vec<Uuid>, Error> {
    let (po, releases, wo, inputs) = match source {
        Source::Purchase(line, releases) => (Some(line), releases, None, Vec::new()),
        Source::Work(id) => (None, Vec::new(), Some(id), Vec::new()),
        Source::Loss(id, inputs) => (None, Vec::new(), Some(id), inputs),
    };
    let rows: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT l.id, l.supply_inventory_id IS NULL
         FROM allocation_line l JOIN allocation_line_status s ON s.id = l.status_id
         JOIN allocation a ON a.id = l.allocation_id
         JOIN allocation_status h ON h.id = a.status_id
         WHERE s.active AND h.code = 'active' AND l.quantity > l.consumed_quantity
           AND (a.expires_at IS NULL OR a.expires_at > $5)
           AND ((l.supply_purchase_order_line_id = $1 AND
                 (l.supply_purchase_order_line_release_id IS NULL
                  OR l.supply_purchase_order_line_release_id = ANY($2)))
                OR l.supply_work_order_id = $3 OR l.supply_inventory_id = ANY($4)
                OR l.demand_work_order_operation_line_id = ANY($6))
         ORDER BY l.id FOR NO KEY UPDATE OF l",
    )
    .bind(po)
    .bind(releases)
    .bind(wo)
    .bind(stock)
    .bind(at)
    .bind(inputs)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|(id, inbound)| inbound.then_some(id))
        .collect())
}

impl Reservation {
    // Return the movement in lock units and the unused balance in base units.
    fn take(&self, available: Decimal) -> Result<(Decimal, Decimal), Error> {
        let (open, unit) = self.converted()?;
        if open <= available {
            Ok((
                self.remaining,
                qty::checked_sub(available, open).map_err(|_| self.invalid_quantity())?,
            ))
        } else {
            let taken = in_unit(
                available,
                unit,
                self.uom_id,
                format_args!("allocation line {} ({})", self.number, self.id),
            )?;
            // in_unit checked the movement. The remaining lock must also convert exactly.
            let remaining =
                qty::checked_sub(self.remaining, taken).map_err(|_| self.invalid_quantity())?;
            self.exact_base_quantity(remaining, unit)?;
            Ok((taken, Decimal::ZERO))
        }
    }
}

async fn planning_timezone(db: &mut PgConnection) -> sqlx::Result<String> {
    sqlx::query_scalar("SELECT timezone FROM system_setting WHERE singleton_key")
        .fetch_one(db)
        .await
}

// The active reservations of these lines. The first need comes first.
async fn by_need(
    db: &mut PgConnection,
    lines: &[Uuid],
    timezone: &str,
    at: DateTime<Utc>,
) -> sqlx::Result<Vec<Reservation>> {
    sqlx::query_as(concat!(
        "WITH active_lines AS (",
        include_str!("extract/active_allocation_lines.sql"),
        ")
         SELECT l.* FROM active_lines l
         LEFT JOIN purchase_order_line_release p ON p.id = l.supply_purchase_order_line_release_id
         LEFT JOIN sales_order_line_release r ON r.id = l.demand_sales_order_line_release_id
         LEFT JOIN sales_order_line s ON s.id = l.demand_sales_order_line_id
         LEFT JOIN work_order_operation_line i ON i.id = l.demand_work_order_operation_line_id
         LEFT JOIN work_order_operation o ON o.id = i.work_order_operation_id
         LEFT JOIN work_order w ON w.id = o.work_order_id
         LEFT JOIN transfer_order_line t ON t.id = l.demand_transfer_order_line_id
         LEFT JOIN transfer_order x ON x.id = t.transfer_order_id
         WHERE l.id = ANY($2)
         ORDER BY p.scheduled_at, p.release_number, p.id,
                  (COALESCE(r.scheduled_at,
                            sales_line_date((SELECT sales_date FROM system_setting WHERE singleton_key),
                                            s.promised_at, s.requested_at), x.dispatch_at,
                            o.planned_start_at, w.planned_start_at, $1::timestamptz)
                   AT TIME ZONE $3::text)::date,
                  l.created_at, l.id"
    ))
    .bind(at)
    .bind(lines)
    .bind(timezone)
    .fetch_all(db)
    .await
}

async fn rollover(
    db: &mut PgConnection,
    locks: &[Uuid],
    inventory: &str,
    origin: Option<Uuid>,
    mut available: Decimal,
    mut portions: BTreeMap<Uuid, Decimal>,
    at: DateTime<Utc>,
) -> Result<Vec<Rollover>, Error> {
    let timezone = planning_timezone(db).await?;
    if locks.is_empty() {
        return Ok(Vec::new());
    }
    // Acquire the input FK locks before the header. Otherwise a receipt could
    // hold the header while a build holds the input and needs the same header.
    if origin.is_some() {
        sqlx::query(
            "SELECT id FROM work_order_operation_line WHERE id IN
                 (SELECT demand_work_order_operation_line_id FROM allocation_line
                  WHERE id = ANY($1))
             ORDER BY id FOR KEY SHARE",
        )
        .bind(locks)
        .execute(&mut *db)
        .await?;
    }
    // Two supplies can share a header. Serialize their MAX(line_number) reads.
    sqlx::query(
        "SELECT id FROM allocation WHERE id IN
             (SELECT allocation_id FROM allocation_line WHERE id = ANY($1))
         ORDER BY id FOR NO KEY UPDATE",
    )
    .bind(locks)
    .execute(&mut *db)
    .await?;
    let candidates = by_need(db, locks, &timezone, at).await?;
    let mut rolled = Vec::new();
    for lock in candidates {
        if available.is_zero() {
            break;
        }
        // A specific lock can use only its release's share. Parent locks
        // follow all specific locks and can use the entire unreserved rest.
        let quantity = if let Some(id) = lock.supply_purchase_order_line_release_id {
            let Some(portion) = portions.get_mut(&id) else {
                unreachable!("locked release {id} has no receipt portion");
            };
            if portion.is_zero() {
                continue;
            }
            let (quantity, left) = lock.take(*portion)?;
            let taken = qty::checked_sub(*portion, left).map_err(|_| lock.invalid_quantity())?;
            *portion = left;
            available = qty::checked_sub(available, taken).map_err(|_| lock.invalid_quantity())?;
            quantity
        } else {
            let (quantity, left) = lock.take(available)?;
            available = left;
            quantity
        };
        let on_hand_id = sqlx::query_scalar(
            "INSERT INTO allocation_line
                 (allocation_id, line_number, number, status_id, item_id, demand_pool_id, uom_id,
                  quantity, supply_inventory_id, origin_receipt_line_id, created_at,
                  demand_sales_order_line_id, demand_sales_order_line_release_id,
                  demand_work_order_operation_line_id, demand_transfer_order_line_id)
             SELECT a.id, n.next_line, a.number || '-' || n.next_line,
                    (SELECT id FROM allocation_line_status WHERE code = 'active'),
                    l.item_id, l.demand_pool_id, l.uom_id, $2, $3, $4, $5,
                    l.demand_sales_order_line_id, l.demand_sales_order_line_release_id,
                    l.demand_work_order_operation_line_id, l.demand_transfer_order_line_id
             FROM allocation_line l JOIN allocation a ON a.id = l.allocation_id
             CROSS JOIN LATERAL (SELECT max(line_number) + 1 AS next_line
                                 FROM allocation_line WHERE allocation_id = a.id) n
             WHERE l.id = $1 RETURNING id",
        )
        .bind(lock.id)
        .bind(quantity)
        .bind(inventory)
        .bind(origin)
        .bind(at)
        .fetch_one(&mut *db)
        .await?;
        if quantity == lock.remaining {
            sqlx::query(
                "UPDATE allocation_line SET status_id =
                     (SELECT id FROM allocation_line_status WHERE code = 'rolled_over')
                 WHERE id = $1",
            )
            .bind(lock.id)
            .execute(&mut *db)
            .await?;
        } else {
            sqlx::query("UPDATE allocation_line SET quantity = quantity - $2 WHERE id = $1")
                .bind(lock.id)
                .bind(quantity)
                .execute(&mut *db)
                .await?;
        }
        rolled.push(Rollover {
            inbound_id: lock.id,
            on_hand_id,
            quantity,
            uom_id: lock.uom_id,
        });
    }
    if !covers_reservations(db, inventory, at).await? {
        return Err(error::quantity());
    }
    Ok(rolled)
}

/// Posts a build atomically, including input consumption and output reservations.
///
/// Withdrawals consume reservations on each inventory identity. Each input
/// line records the combined quantity in its own unit, without rounding.
///
/// Returns an [overallocated input](Error::is_overallocated_input) error if
/// consumption would leave more reserved than an input still needs.
pub async fn post_build(pool: &PgPool, request: PostBuild) -> Result<BuildOutcome, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let order = open_work_order(&mut tx, request.work_order_id).await?;
    lock_inputs(&mut tx, order.id).await?;
    let inputs: Vec<_> = request
        .consumptions
        .iter()
        .map(|c| c.input_line_id)
        .collect();
    let mut items: Vec<Uuid> = sqlx::query_scalar(
        "SELECT item_id FROM work_order_operation_line WHERE id = ANY($1) AND item_id IS NOT NULL",
    )
    .bind(inputs)
    .fetch_all(&mut *tx)
    .await?;
    items.push(order.item_id);
    whole_units::lock_types(&mut tx, &items).await?;
    let groups = group_consumptions(&mut tx, order.id, request.consumptions).await?;
    let stock: Vec<_> = groups.iter().map(|c| c.inventory_id.clone()).collect();
    let at = request.completed_at;
    let locks = lock_allocations(&mut tx, Source::Work(order.id), &stock, at).await?;
    // A missing source must never resolve to the output created below.
    lock_stock(&mut tx, &stock).await?;

    let qty = posting_quantity(
        &mut tx,
        Posted {
            id: order.id,
            number: &order.number,
            field: "completed_quantity",
        },
        order.item_id,
        request.completed_quantity,
        request.uom_id,
    )
    .await?;
    let built = in_unit(
        qty,
        rate(&mut tx, order.item_id, order.uom_id).await?,
        order.uom_id,
        format_args!("work order {}", order.id),
    )?;
    let inventory_id = new_stock(&mut tx, &order, request.location_id, qty, false).await?;
    sqlx::query("UPDATE work_order SET built_quantity = built_quantity + $2 WHERE id = $1")
        .bind(order.id)
        .bind(built)
        .execute(&mut *tx)
        .await?;
    // Groups are ordered by input line, then inventory identity.
    for line in groups.chunk_by(|a, b| a.input_line_id == b.input_line_id) {
        consume_input(&mut tx, &order, line, at).await?;
    }
    check_stock(&mut tx, &stock, at).await?;
    check_input_reservations(&mut tx, &groups, at).await?;
    let rolled = rollover(
        &mut tx,
        &locks,
        &inventory_id,
        None,
        qty,
        BTreeMap::new(),
        at,
    )
    .await?;
    tx.commit().await?;
    Ok(BuildOutcome {
        inventory_id,
        rolled,
    })
}

/// Posts units that an operation lost, atomically with the parts that they used.
///
/// The planned loss is used first. The order quantity falls only if fewer units are left
/// than the order asks for. Operations that did not take their parts yet need parts for
/// fewer units. Reservations above the new needs or above the new output become free. If no
/// unit is in process any more, the order closes, also if some of its units are good.
///
/// A loss must be exact with six decimal places in the unit of the work order. Used parts
/// must be exact in the units of the input line, the stock and each partly used reservation.
/// One piece of a carton of 12 is refused, and three pieces are accepted.
///
/// # Errors
///
/// Returns [more scrap than units in process](Error::is_scrap_above_process), a closed or
/// unknown order, an operation of another order, a wrong quantity, a wrong consumption or a
/// database failure. A refused call changes nothing.
pub async fn post_scrap(pool: &PgPool, request: PostScrap) -> Result<ScrapOutcome, Error> {
    let mut tx = pool
        .begin_with("BEGIN ISOLATION LEVEL READ COMMITTED")
        .await?;
    let order = open_work_order(&mut tx, request.work_order_id).await?;
    let operations: Vec<Uuid> = sqlx::query_scalar(
        "SELECT id FROM work_order_operation WHERE work_order_id = $1
         ORDER BY id FOR NO KEY UPDATE",
    )
    .bind(order.id)
    .fetch_all(&mut *tx)
    .await?;
    if !operations.contains(&request.operation_id) {
        return Err(error::unknown("work order operation", request.operation_id));
    }
    let inputs = lock_inputs(&mut tx, order.id).await?;
    // Every reservation of the order can change, so lock the types of all its items.
    let mut items: Vec<Uuid> = sqlx::query_scalar(
        "SELECT item_id FROM work_order_operation_line WHERE id = ANY($1) AND item_id IS NOT NULL",
    )
    .bind(&inputs)
    .fetch_all(&mut *tx)
    .await?;
    items.push(order.item_id);
    whole_units::lock_types(&mut tx, &items).await?;
    let groups = group_consumptions(&mut tx, order.id, request.consumptions).await?;
    let stock: Vec<_> = groups.iter().map(|c| c.inventory_id.clone()).collect();
    let at = request.scrapped_at;
    // A receipt that we waited for has moved reservations to new lines. Lock those too.
    for _ in 0..2 {
        let source = Source::Loss(order.id, inputs.clone());
        lock_allocations(&mut tx, source, &stock, at).await?;
    }
    lock_stock(&mut tx, &stock).await?;

    let lost = posting_quantity(
        &mut tx,
        Posted {
            id: order.id,
            number: &order.number,
            field: "quantity",
        },
        order.item_id,
        request.quantity,
        request.uom_id,
    )
    .await?;
    let order_rate = rate(&mut tx, order.item_id, order.uom_id).await?;
    let lost = in_unit(
        lost,
        order_rate,
        order.uom_id,
        format_args!("work order {}", order.id),
    )?;
    let units = lose_units(&mut tx, &order, request.operation_id, lost).await?;
    // Groups are ordered by input line, then inventory identity.
    for line in groups.chunk_by(|a, b| a.input_line_id == b.input_line_id) {
        consume_input(&mut tx, &order, line, at).await?;
    }
    let mut freed = free_inputs(&mut tx, &inputs, units.closed, at).await?;
    check_stock(&mut tx, &stock, at).await?;
    let output = if units.closed {
        Decimal::ZERO
    } else {
        units
            .quantity
            .checked_sub(units.built_quantity)
            .and_then(|n| n.max(Decimal::ZERO).checked_mul(order_rate))
            .ok_or_else(error::quantity)?
    };
    freed.extend(free_output(&mut tx, order.id, output, at).await?);
    tx.commit().await?;
    Ok(ScrapOutcome {
        quantity: units.quantity,
        scrapped_quantity: units.scrapped_quantity,
        closed: units.closed,
        freed,
    })
}

// Lock the row first and then read it. A posting that waited here must see an order that
// closed in the meantime.
async fn open_work_order(db: &mut PgConnection, id: Uuid) -> Result<Order, Error> {
    sqlx::query("SELECT id FROM work_order WHERE id = $1 FOR NO KEY UPDATE")
        .bind(id)
        .execute(&mut *db)
        .await?;
    let order: Order = sqlx::query_as(
        "SELECT w.id, w.number, w.site_location_id, w.item_id, w.demand_pool_id, w.uom_id, s.open
         FROM work_order w JOIN work_order_status s ON s.id = w.status_id WHERE w.id = $1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| error::unknown("work order", id))?;
    if !order.open {
        return Err(error::closed("work order"));
    }
    Ok(order)
}

// Lock the input lines of a work order and return them. Include downstream demand keys in
// the same ordering, even for two work orders that supply each other's inputs.
async fn lock_inputs(db: &mut PgConnection, order: Uuid) -> sqlx::Result<Vec<Uuid>> {
    let rows: Vec<(Uuid, bool)> = sqlx::query_as(
        "SELECT l.id, o.work_order_id = $1 FROM work_order_operation_line l
         JOIN work_order_operation o ON o.id = l.work_order_operation_id
         WHERE o.work_order_id = $1 OR l.id IN (
             SELECT a.demand_work_order_operation_line_id FROM allocation_line a
             JOIN allocation_line_status s ON s.id = a.status_id
             WHERE a.supply_work_order_id = $1 AND s.active)
         ORDER BY l.id FOR NO KEY UPDATE OF l",
    )
    .bind(order)
    .fetch_all(db)
    .await?;
    let own = rows.into_iter().filter_map(|(id, own)| own.then_some(id));
    Ok(own.collect())
}

async fn lock_stock(db: &mut PgConnection, stock: &[String]) -> Result<(), Error> {
    let locked: BTreeSet<String> = sqlx::query_scalar(
        "SELECT id FROM inventory WHERE id = ANY($1) ORDER BY id FOR NO KEY UPDATE",
    )
    .bind(stock)
    .fetch_all(db)
    .await?
    .into_iter()
    .collect();
    match stock.iter().find(|id| !locked.contains(*id)) {
        Some(missing) => Err(error::unknown("individual inventory", missing)),
        None => Ok(()),
    }
}

/// Quantities of a work order after a loss, in the unit of the order.
#[derive(FromRow)]
struct UnitsLeft {
    quantity: Decimal,
    scrapped_quantity: Decimal,
    built_quantity: Decimal,
    closed: bool,
}

async fn lose_units(
    db: &mut PgConnection,
    order: &Order,
    operation: Uuid,
    lost: Decimal,
) -> Result<UnitsLeft, Error> {
    let process: Decimal = sqlx::query_scalar(
        "SELECT greatest(0, start_qty - scrapped_quantity - built_quantity)
         FROM work_order WHERE id = $1",
    )
    .bind(order.id)
    .fetch_one(&mut *db)
    .await?;
    if lost > process {
        return Err(error::scrap_above_process(&order.number, lost, process));
    }
    sqlx::query(
        "UPDATE work_order_operation SET scrapped_quantity = scrapped_quantity + $2 WHERE id = $1",
    )
    .bind(operation)
    .bind(lost)
    .execute(&mut *db)
    .await?;
    Ok(sqlx::query_as(
        "UPDATE work_order SET scrapped_quantity = scrapped_quantity + $2,
             quantity = least(quantity, start_qty - scrapped_quantity - $2),
             status_id = CASE WHEN $3 THEN (SELECT id FROM work_order_status WHERE code = 'closed')
                              ELSE status_id END
         WHERE id = $1 RETURNING quantity, scrapped_quantity, built_quantity, $3 AS closed",
    )
    .bind(order.id)
    .bind(lost)
    .bind(lost == process)
    .fetch_one(db)
    .await?)
}

// Free what the inputs of a work order do not need any more. Coming orders lose their
// reservations before the stock does, and new reservations before old ones.
async fn free_inputs(
    db: &mut PgConnection,
    inputs: &[Uuid],
    closed: bool,
    at: DateTime<Utc>,
) -> Result<Vec<FreedReservation>, Error> {
    let locks = input_reservations(db, inputs, at).await?;
    let mut freed = Vec::new();
    for lines in locks.chunk_by(|a, b| a.input_id == b.input_id) {
        let need = if closed {
            Decimal::ZERO
        } else if let Some(need) = lines[0].need {
            need.max(Decimal::ZERO)
        } else {
            // Nobody knows the need, so the loss does not change it.
            continue;
        };
        freed.extend(free_above(db, lines.iter().map(|row| &row.lock), need).await?);
    }
    Ok(freed)
}

// Free the output of a work order that nobody will build. The last needs lose first.
async fn free_output(
    db: &mut PgConnection,
    order: Uuid,
    output: Decimal,
    at: DateTime<Utc>,
) -> Result<Vec<FreedReservation>, Error> {
    let lines: Vec<Uuid> =
        sqlx::query_scalar("SELECT id FROM allocation_line WHERE supply_work_order_id = $1")
            .bind(order)
            .fetch_all(&mut *db)
            .await?;
    if lines.is_empty() {
        return Ok(Vec::new());
    }
    let timezone = planning_timezone(db).await?;
    let locks = by_need(db, &lines, &timezone, at).await?;
    free_above(db, locks.iter(), output).await
}

// Keep the first reservations up to this quantity in base units and free the others. Return
// the freed ones from the last to the first.
async fn free_above(
    db: &mut PgConnection,
    locks: impl Iterator<Item = &Reservation>,
    mut keep: Decimal,
) -> Result<Vec<FreedReservation>, Error> {
    let mut freed = Vec::new();
    for lock in locks {
        let (open, unit) = lock.converted()?;
        if open <= keep {
            keep = qty::checked_sub(keep, open).map_err(|_| lock.invalid_quantity())?;
            continue;
        }
        // Five pieces are no exact number of cartons. Then keep fewer pieces, because an
        // error would refuse a real loss. The next reservations can keep the rest.
        let kept = match exact_quantity(keep, unit) {
            Some(kept) => kept,
            None => keep
                .checked_div(unit)
                .ok_or_else(|| lock.invalid_quantity())?
                .trunc(),
        };
        keep = kept
            .checked_mul(unit)
            .and_then(|kept| keep.checked_sub(kept))
            .ok_or_else(|| lock.invalid_quantity())?
            .max(Decimal::ZERO);
        sqlx::query(
            "UPDATE allocation_line SET
                 quantity = CASE WHEN consumed_quantity + $2 > 0 THEN consumed_quantity + $2
                                 ELSE quantity END,
                 status_id = CASE WHEN $2 > 0 THEN status_id
                                  ELSE (SELECT id FROM allocation_line_status WHERE code =
                                        CASE WHEN consumed_quantity > 0 THEN 'closed'
                                             ELSE 'cancelled' END) END
             WHERE id = $1",
        )
        .bind(lock.id)
        .bind(kept)
        .execute(&mut *db)
        .await?;
        freed.push(FreedReservation {
            allocation_line_id: lock.id,
            quantity: qty::checked_sub(lock.remaining, kept)
                .map_err(|_| lock.invalid_quantity())?,
            uom_id: lock.uom_id,
        });
    }
    freed.reverse();
    Ok(freed)
}

#[derive(FromRow)]
struct Input {
    number: String,
    item_id: Uuid,
    demand_pool_id: Uuid,
    uom_id: Uuid,
    open: bool,
}

#[derive(FromRow)]
struct Stock {
    item_id: Uuid,
    demand_pool_id: Uuid,
    uom_id: Uuid,
    quantity: Decimal,
    site_location_id: Uuid,
    available: bool,
}

struct ConsumptionGroup {
    input_line_id: Uuid,
    inventory_id: String,
    input: Input,
    base_qty: Decimal,
}

// Each input and inventory pair has its own withdrawal and reservations.
async fn group_consumptions(
    db: &mut PgConnection,
    order_id: Uuid,
    consumptions: Vec<Consumption>,
) -> Result<Vec<ConsumptionGroup>, Error> {
    let mut pairs = BTreeMap::new();
    for c in consumptions {
        pairs
            .entry((c.input_line_id, c.inventory_id))
            .or_insert_with(Vec::new)
            .push((c.uom_id, c.quantity));
    }
    let mut groups = Vec::with_capacity(pairs.len());
    for ((input_line_id, inventory_id), amounts) in pairs {
        let input = load_input(db, order_id, input_line_id).await?;
        let mut base_qty = Decimal::ZERO;
        for (unit, quantity) in amounts {
            let record = Posted {
                id: input_line_id,
                number: &input.number,
                field: "consumed_quantity",
            };
            let qty = posting_quantity(db, record, input.item_id, quantity, unit).await?;
            base_qty = qty::checked_add(base_qty, qty).map_err(|_| {
                error::posting_quantity(format_args!(
                    "work order input {input_line_id}, inventory {inventory_id}, {base_qty} + {qty} base units"
                ))
            })?;
        }
        groups.push(ConsumptionGroup {
            input_line_id,
            inventory_id,
            input,
            base_qty,
        });
    }
    Ok(groups)
}

async fn load_input(
    db: &mut PgConnection,
    order_id: Uuid,
    input_line_id: Uuid,
) -> Result<Input, Error> {
    let input: Input = sqlx::query_as(
        "SELECT l.number, l.item_id, l.demand_pool_id, l.uom_id,
                s.open AND os.open AS open
         FROM work_order_operation_line l
         JOIN work_order_operation o ON o.id = l.work_order_operation_id
         JOIN work_order_operation_status os ON os.id = o.status_id
         JOIN work_order_operation_line_status s ON s.id = l.status_id
         JOIN work_order_operation_line_type t ON t.id = l.type_id
         WHERE l.id = $1 AND o.work_order_id = $2 AND t.code = 'input'
           AND l.item_id IS NOT NULL AND l.uom_id IS NOT NULL",
    )
    .bind(input_line_id)
    .bind(order_id)
    .fetch_optional(db)
    .await?
    .ok_or_else(|| error::unknown("work order input", input_line_id))?;
    if !input.open {
        return Err(error::closed("work order input"));
    }
    Ok(input)
}

async fn consume_input(
    db: &mut PgConnection,
    order: &Order,
    line: &[ConsumptionGroup],
    at: DateTime<Utc>,
) -> Result<(), Error> {
    let mut total = Decimal::ZERO;
    for c in line {
        withdraw(db, order, c, at).await?;
        total = qty::checked_add(total, c.base_qty).map_err(|_| {
            error::posting_quantity(format_args!(
                "work order input {}, {total} + {} base units",
                c.input_line_id, c.base_qty
            ))
        })?;
    }
    // Only the line total must be representable in the input unit.
    let first = &line[0];
    let input = &first.input;
    let used = in_unit(
        total,
        rate(db, input.item_id, input.uom_id).await?,
        input.uom_id,
        format_args!("work order input {}", first.input_line_id),
    )?;
    sqlx::query(
        "UPDATE work_order_operation_line SET consumed_quantity = consumed_quantity + $2
         WHERE id = $1",
    )
    .bind(first.input_line_id)
    .bind(used)
    .execute(db)
    .await?;
    Ok(())
}

async fn withdraw(
    db: &mut PgConnection,
    order: &Order,
    c: &ConsumptionGroup,
    at: DateTime<Utc>,
) -> Result<(), Error> {
    let input = &c.input;
    let stock: Stock = sqlx::query_as(
        "SELECT i.item_id, i.demand_pool_id, i.uom_id, i.quantity, l.site_location_id,
                s.active AND t.nettable AND t.stockable AND (
                    i.lot_id IS NULL OR (ls.active AND (
                        lot.expiration_at IS NULL OR
                        (lot.expiration_at AT TIME ZONE cfg.timezone)::date >
                        ($2::timestamptz AT TIME ZONE cfg.timezone)::date
                    ))
                ) AS available
         FROM inventory i JOIN inventory_status s ON s.id = i.status_id
         JOIN location l ON l.id = i.location_id JOIN location_type t ON t.id = l.type_id
         LEFT JOIN lot ON lot.id = i.lot_id
         LEFT JOIN lot_status ls ON ls.id = lot.status_id
         LEFT JOIN system_setting cfg ON cfg.singleton_key
         WHERE i.id = $1 AND NOT i.composite",
    )
    .bind(&c.inventory_id)
    .bind(at)
    .fetch_optional(&mut *db)
    .await?
    .ok_or_else(|| error::unknown("individual inventory", &c.inventory_id))?;
    if input.item_id != stock.item_id {
        return Err(error::item());
    }
    if input.demand_pool_id != stock.demand_pool_id {
        return Err(error::pool());
    }
    if order.site_location_id != stock.site_location_id {
        return Err(error::location());
    }
    let item = input.item_id;
    let qty = c.base_qty;
    let stock_rate = rate(db, item, stock.uom_id).await?;
    let withdrawn = in_unit(
        qty,
        stock_rate,
        stock.uom_id,
        format_args!("inventory {}", c.inventory_id),
    )?;
    let balance = stock
        .quantity
        .checked_mul(stock_rate)
        .ok_or_else(error::quantity)?;
    if !stock.available || balance < qty {
        return Err(error::stock(&c.inventory_id));
    }
    consume_reservations(db, c, at).await?;
    sqlx::query("UPDATE inventory SET quantity = quantity - $2 WHERE id = $1")
        .bind(&c.inventory_id)
        .bind(withdrawn)
        .execute(&mut *db)
        .await?;
    Ok(())
}

// Check each used stock after all withdrawals. A loss frees its own reservations first,
// because the used parts can be the ones that a later operation no longer needs.
async fn check_stock(
    db: &mut PgConnection,
    stock: &[String],
    at: DateTime<Utc>,
) -> Result<(), Error> {
    for inventory in stock {
        if !covers_reservations(db, inventory, at).await? {
            return Err(error::stock(inventory));
        }
    }
    Ok(())
}

#[derive(FromRow)]
struct InputLock {
    #[sqlx(flatten)]
    lock: Reservation,
    input_id: Uuid,
    input_number: String,
    /// Open need of the input in base units. It is unknown without a quantity or a unit.
    need: Option<Decimal>,
}

// The active reservations of these inputs, by input. Stock comes before coming orders, and
// old reservations come before new ones.
async fn input_reservations(
    db: &mut PgConnection,
    inputs: &[Uuid],
    at: DateTime<Utc>,
) -> sqlx::Result<Vec<InputLock>> {
    sqlx::query_as(concat!(
        "WITH active_lines AS (",
        include_str!("extract/active_allocation_lines.sql"),
        ")
         SELECT l.*, i.id AS input_id, i.number AS input_number,
                open_part_need(i.expected_quantity, i.quantity_per_unit, i.component_yield_pct,
                               i.consumed_quantity, u.conversion_rate, y.whole_units, w.start_qty,
                               lost.scrapped_before,i.ratio_numerator,i.ratio_denominator) AS need
         FROM work_order_operation_line i
         JOIN work_order_operation o ON o.id = i.work_order_operation_id
         JOIN work_order w ON w.id = o.work_order_id
         LEFT JOIN unit_of_measure u ON u.id = i.uom_id
         LEFT JOIN unit_of_measure_type y ON y.id = u.uom_type_id
         JOIN active_lines l ON l.demand_work_order_operation_line_id = i.id
         CROSS JOIN LATERAL (
             -- OFFSET 0 keeps one result for each row. Without it, PostgreSQL calls open_part_need
             -- for each line or repeats this sum. Most orders have no scrap.
             SELECT route_loss(w.start_qty,
                    array_agg(CASE WHEN st.open THEN b.operation_yield_pct ELSE 100 END ORDER BY b.line_number),
                    array_agg(b.scrapped_quantity ORDER BY b.line_number),
                    array_agg(CASE WHEN st.open AND b.operation_yield_pct < 100 THEN (
                        SELECT sum(e.completed_quantity * u.conversion_rate) / wu.conversion_rate
                        FROM production_execution_operation e
                        JOIN unit_of_measure u ON u.id=coalesce(e.uom_id,b.uom_id,w.uom_id)
                        JOIN unit_of_measure wu ON wu.id=w.uom_id AND wu.uom_type_id=u.uom_type_id
                        WHERE e.work_order_operation_id=b.id GROUP BY wu.conversion_rate
                    ) END ORDER BY b.line_number)) AS scrapped_before,
                    coalesce(sum(b.scrapped_quantity),0) AS posted
             FROM work_order_operation b JOIN work_order_operation_status st ON st.id=b.status_id
             WHERE b.work_order_id=w.id AND b.line_number < o.line_number
               AND (b.scrapped_quantity > 0 OR b.operation_yield_pct < 100) OFFSET 0
         ) lost
         WHERE i.id = ANY($2)
         ORDER BY i.id, l.supply_inventory_id IS NULL, l.created_at, l.id"
    ))
    .bind(at)
    .bind(inputs)
    .fetch_all(db)
    .await
}

// Check each consumed input across all supplies after applying every withdrawal.
async fn check_input_reservations(
    db: &mut PgConnection,
    groups: &[ConsumptionGroup],
    at: DateTime<Utc>,
) -> Result<(), Error> {
    if groups.is_empty() {
        return Ok(());
    }
    let inputs: Vec<_> = groups.iter().map(|c| c.input_line_id).collect();
    let locks = input_reservations(db, &inputs, at).await?;
    if locks.is_empty() {
        return Ok(());
    }
    let totals = reservation_totals(db, locks.iter().map(|row| (row.input_id, &row.lock))).await?;
    for lines in locks.chunk_by(|a, b| a.input_id == b.input_id) {
        let input = &lines[0];
        let need = input.need.unwrap_or_default().max(Decimal::ZERO);
        if totals[&input.input_id] > need {
            return Err(error::overallocated_input(
                input.input_number.clone(),
                input.input_id,
            ));
        }
    }
    Ok(())
}

// Read after locking and applying changes.
async fn covers_reservations(
    db: &mut PgConnection,
    inventory: &str,
    at: DateTime<Utc>,
) -> Result<bool, Error> {
    let locks: Vec<Reservation> = sqlx::query_as(concat!(
        include_str!("extract/active_allocation_lines.sql"),
        " AND l.supply_inventory_id = $2 ORDER BY l.id"
    ))
    .bind(at)
    .bind(inventory)
    .fetch_all(&mut *db)
    .await?;
    if locks.is_empty() {
        return Ok(true);
    }
    let quantities = locks
        .iter()
        .map(|lock| Ok(lock.converted()?.0))
        .collect::<Result<Vec<_>, Error>>()?;
    Ok(sqlx::query_scalar(
        "SELECT i.quantity * stock.conversion_rate >=
                (SELECT sum(qty) FROM unnest($2::numeric[]) AS locks(qty))
         FROM inventory i JOIN unit_of_measure stock ON stock.id = i.uom_id WHERE i.id = $1",
    )
    .bind(inventory)
    .bind(quantities)
    .fetch_one(db)
    .await?)
}

async fn consume_reservations(
    db: &mut PgConnection,
    c: &ConsumptionGroup,
    at: DateTime<Utc>,
) -> Result<(), Error> {
    let mut qty = c.base_qty;
    let locks: Vec<Reservation> = sqlx::query_as(concat!(
        include_str!("extract/active_allocation_lines.sql"),
        " AND l.supply_inventory_id = $2 AND l.demand_work_order_operation_line_id = $3
          ORDER BY l.created_at, l.id"
    ))
    .bind(at)
    .bind(&c.inventory_id)
    .bind(c.input_line_id)
    .fetch_all(&mut *db)
    .await?;
    for lock in locks {
        if qty.is_zero() {
            break;
        }
        let (taken, left) = lock.take(qty)?;
        qty = left;
        sqlx::query(
            "UPDATE allocation_line SET consumed_quantity = consumed_quantity + $2,
                 status_id = CASE WHEN consumed_quantity + $2 = quantity
                             THEN (SELECT id FROM allocation_line_status WHERE code = 'closed')
                             ELSE status_id END
             WHERE id = $1",
        )
        .bind(lock.id)
        .bind(taken)
        .execute(&mut *db)
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Decimal, exact_quantity};

    #[test]
    fn reverse_conversion_rejects_a_rounded_product() -> Result<(), rust_decimal::Error> {
        let qty = Decimal::from_str_exact("999999999989.999999")?;
        let rate = Decimal::from_str_exact("0.99999999999")?;
        // 999999999999.999999 times this rate is 999999999989.99999900000000001.
        assert_eq!(exact_quantity(qty, rate), None);
        Ok(())
    }
}
