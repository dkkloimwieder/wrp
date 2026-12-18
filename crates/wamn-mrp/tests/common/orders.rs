//! Purchase, sales and transfer orders.

use super::{Fixture, at, snapshot_at};
use rust_decimal::Decimal;
use sqlx::Result;
use uuid::Uuid;

impl Fixture {
    /// Creates a purchase order from the current vendor.
    pub async fn purchase_order(&self, label: &str) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO purchase_order
                 (number, subsidiary_id, site_location_id, vendor_id, issued_at, type_id, status_id)
             VALUES ($1, $2, $3, $4, $5,
                     (SELECT id FROM purchase_order_type WHERE code = 'standard'),
                     (SELECT id FROM purchase_order_status WHERE code = $6)) RETURNING id",
        )
        .bind(self.number(label))
        .bind(self.site.subsidiary)
        .bind(self.site.id)
        .bind(self.vendor)
        .bind((self.order_status != "draft").then(snapshot_at))
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }

    /// Adds a purchase line with cumulative receipts and the requested and promised receipt day.
    pub async fn purchase_line(
        &self,
        order: Uuid,
        line: i32,
        item: Uuid,
        ordered: impl Into<Decimal>,
        received: impl Into<Decimal>,
        receipt: i32,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO purchase_order_line
                 (purchase_order_id, line_number, number, item_id, demand_pool_id, uom_id,
                  ordered_quantity, received_quantity, requested_at, promised_at, status_id)
             SELECT id, $2, number || '-' || $2::int, $3, $4, $5, $6, $7, $8, $8,
                    (SELECT id FROM purchase_order_line_status WHERE code = $9)
             FROM purchase_order WHERE id = $1 RETURNING id",
        )
        .bind(order)
        .bind(line)
        .bind(item)
        .bind(self.demand_pool)
        .bind(self.uom)
        .bind(ordered.into())
        .bind(received.into())
        .bind(at(receipt))
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }

    /// Schedules a numbered purchase release for a receipt day.
    pub async fn purchase_release(
        &self,
        line: Uuid,
        release: i32,
        qty: impl Into<Decimal>,
        receipt: i32,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO purchase_order_line_release
                 (purchase_order_line_id, release_number, number, quantity, scheduled_at, issued_at,
                  type_id, status_id)
             SELECT id, $2, number || '-' || $2::int, $3, $4, $5,
                    (SELECT id FROM purchase_order_line_release_type WHERE code = 'standard'),
                    (SELECT id FROM purchase_order_line_release_status WHERE code = $6)
             FROM purchase_order_line WHERE id = $1 RETURNING id",
        )
        .bind(line)
        .bind(release)
        .bind(qty.into())
        .bind(at(receipt))
        .bind(snapshot_at())
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }

    /// Creates a sales order for the current customer.
    pub async fn sales_order(&self, label: &str) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO sales_order
                 (number, subsidiary_id, site_location_id, customer_id, issued_at,
                  type_id, status_id)
             VALUES ($1, $2, $3, $4, $5,
                     (SELECT id FROM sales_order_type WHERE code = 'standard'),
                     (SELECT id FROM sales_order_status WHERE code = $6)) RETURNING id",
        )
        .bind(self.number(label))
        .bind(self.site.subsidiary)
        .bind(self.site.id)
        .bind(self.customer)
        .bind((self.order_status != "draft").then(snapshot_at))
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }

    /// Adds a sales line with cumulative fulfillment and the requested and promised delivery day.
    pub async fn sales_line(
        &self,
        order: Uuid,
        line: i32,
        item: Uuid,
        ordered: impl Into<Decimal>,
        fulfilled: impl Into<Decimal>,
        need: i32,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO sales_order_line
                 (sales_order_id, line_number, number, item_id, demand_pool_id, uom_id,
                  ordered_quantity, fulfilled_quantity, requested_at, promised_at, status_id)
             SELECT id, $2, number || '-' || $2::int, $3, $4, $5, $6, $7, $8, $8,
                    (SELECT id FROM sales_order_line_status WHERE code = $9)
             FROM sales_order WHERE id = $1 RETURNING id",
        )
        .bind(order)
        .bind(line)
        .bind(item)
        .bind(self.demand_pool)
        .bind(self.uom)
        .bind(ordered.into())
        .bind(fulfilled.into())
        .bind(at(need))
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }

    /// Schedules a numbered sales release for a delivery day.
    pub async fn sales_release(
        &self,
        line: Uuid,
        release: i32,
        qty: impl Into<Decimal>,
        need: i32,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO sales_order_line_release
                 (sales_order_line_id, release_number, number, quantity, scheduled_at, issued_at,
                  type_id, status_id)
             SELECT id, $2, number || '-' || $2::int, $3, $4, $5,
                    (SELECT id FROM sales_order_line_release_type WHERE code = 'standard'),
                    (SELECT id FROM sales_order_line_release_status WHERE code = $6)
             FROM sales_order_line WHERE id = $1 RETURNING id",
        )
        .bind(line)
        .bind(release)
        .bind(qty.into())
        .bind(at(need))
        .bind(snapshot_at())
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }

    /// Creates an inbound transfer with dispatch and delivery days.
    pub async fn transfer_order(
        &self,
        label: &str,
        origin: Uuid,
        dispatch: i32,
        delivery: i32,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO transfer_order
                 (number, src_site_location_id, dst_site_location_id, dispatch_at, delivery_at,
                  issued_at, type_id, status_id)
             VALUES ($1, $2, $3, $4, $5, $6,
                     (SELECT id FROM transfer_order_type WHERE code = 'standard'),
                     (SELECT id FROM transfer_order_status WHERE code = $7)) RETURNING id",
        )
        .bind(self.number(label))
        .bind(origin)
        .bind(self.site.id)
        .bind(at(dispatch))
        .bind(at(delivery))
        .bind(snapshot_at())
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }

    /// Adds a transfer line with cumulative dispatches and receipts.
    pub async fn transfer_line(
        &self,
        order: Uuid,
        line: i32,
        item: Uuid,
        qty: impl Into<Decimal>,
        dispatched: impl Into<Decimal>,
        received: impl Into<Decimal>,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO transfer_order_line
                 (transfer_order_id, line_number, number, item_id, demand_pool_id, uom_id,
                  quantity, fulfilled_quantity, received_quantity, status_id)
             SELECT id, $2, number || '-' || $2::int, $3, $4, $5, $6, $7, $8,
                    (SELECT id FROM transfer_order_line_status WHERE code = $9)
             FROM transfer_order WHERE id = $1 RETURNING id",
        )
        .bind(order)
        .bind(line)
        .bind(item)
        .bind(self.demand_pool)
        .bind(self.uom)
        .bind(qty.into())
        .bind(dispatched.into())
        .bind(received.into())
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }
}
