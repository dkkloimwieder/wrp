//! Hard allocations between operational documents.

use super::{Fixture, snapshot_at};
use rust_decimal::Decimal;
use sqlx::Result;
use uuid::Uuid;

/// Supply reserved by an allocation line.
#[derive(Debug, Clone, Copy)]
pub enum Supply<'a> {
    /// An individual inventory identity.
    Inventory(&'a str),
    /// A purchase line and optional release on that line.
    Purchase(Uuid, Option<Uuid>),
    /// The output of a work order.
    Work(Uuid),
    /// A transfer line at its destination.
    Transfer(Uuid),
}

/// Demand protected by an allocation line.
#[derive(Debug, Clone, Copy)]
pub enum Demand {
    /// A sales line and optional release on that line.
    Sales(Uuid, Option<Uuid>),
    /// A work order operation input line.
    WorkInput(Uuid),
    /// A transfer line at its origin.
    Transfer(Uuid),
}

impl Fixture {
    /// Creates an active allocation with type `order_commit` at the current site.
    pub async fn allocation(&self, label: &str) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO allocation (number, site_location_id, type_id, status_id, created_at)
             VALUES ($1, $2, (SELECT id FROM allocation_type WHERE code = 'order_commit'),
                     (SELECT id FROM allocation_status WHERE code = 'active'), $3) RETURNING id",
        )
        .bind(self.number(label))
        .bind(self.site.id)
        .bind(snapshot_at())
        .fetch_one(&self.pool)
        .await
    }

    /// Reserves a quantity in the current unit and demand pool.
    pub async fn lock(
        &self,
        allocation: Uuid,
        line: i32,
        item: Uuid,
        supply: Supply<'_>,
        demand: Demand,
        qty: impl Into<Decimal>,
    ) -> Result<Uuid> {
        let (inventory, purchase, purchase_release, work, inbound) = match supply {
            Supply::Inventory(id) => (Some(id), None, None, None, None),
            Supply::Purchase(id, release) => (None, Some(id), release, None, None),
            Supply::Work(id) => (None, None, None, Some(id), None),
            Supply::Transfer(id) => (None, None, None, None, Some(id)),
        };
        let (sales, sales_release, input, outbound) = match demand {
            Demand::Sales(id, release) => (Some(id), release, None, None),
            Demand::WorkInput(id) => (None, None, Some(id), None),
            Demand::Transfer(id) => (None, None, None, Some(id)),
        };
        sqlx::query_scalar(
            "INSERT INTO allocation_line
                 (allocation_id, line_number, number, item_id, demand_pool_id, quantity, uom_id,
                  supply_inventory_id, supply_purchase_order_line_id,
                  supply_purchase_order_line_release_id,
                  supply_work_order_id, supply_transfer_order_line_id,
                  demand_sales_order_line_id, demand_sales_order_line_release_id,
                  demand_work_order_operation_line_id, demand_transfer_order_line_id,
                  created_at, status_id)
             SELECT id, $2, number || '-' || $2::int, $3, $4, $5, $6,
                    $7, $8, $9, $10, $11, $12, $13, $14, $15, $16,
                    (SELECT id FROM allocation_line_status WHERE code = 'active')
             FROM allocation WHERE id = $1 RETURNING id",
        )
        .bind(allocation)
        .bind(line)
        .bind(item)
        .bind(self.demand_pool)
        .bind(qty.into())
        .bind(self.uom)
        .bind(inventory)
        .bind(purchase)
        .bind(purchase_release)
        .bind(work)
        .bind(inbound)
        .bind(sales)
        .bind(sales_release)
        .bind(input)
        .bind(outbound)
        .bind(snapshot_at())
        .fetch_one(&self.pool)
        .await
    }
}
