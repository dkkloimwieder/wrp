//! Planning policies, sources and opening balances.

use super::Fixture;
use super::manufacturing::Bom;
use rust_decimal::Decimal;
use sqlx::Result;
use uuid::Uuid;

/// Site-specific overrides for a lot-for-lot MRP policy.
#[derive(Debug, Default, Clone, Copy)]
pub struct Policy {
    /// Explode this item without creating a planned order.
    pub phantom: bool,
    /// Hold uncovered demand for engineering.
    pub requires_engineering_def: bool,
    /// Plan project demand separately.
    pub pool_isolated: bool,
    /// Working days from receipt to availability.
    pub gr_processing_days: i32,
}

/// Source lot limits in base units.
#[derive(Debug, Default, Clone, Copy)]
pub struct LotLimits {
    /// Minimum lot size.
    pub min: Decimal,
    /// Optional upper bound per order.
    pub max: Option<Decimal>,
    /// Optional lot increment.
    pub multiple: Option<Decimal>,
}

impl Fixture {
    /// Creates a stocked item with a default MRP policy at the current site.
    pub async fn item(&self, label: &str) -> Result<Uuid> {
        let item = sqlx::query_scalar(
            "INSERT INTO item (number, name, uom_type_id, stock_uom_id, type_id, status_id)
             SELECT $1, $1, uom_type_id, id, (SELECT id FROM item_type WHERE code = 'inventory'),
                    (SELECT id FROM item_status WHERE code = 'active')
             FROM unit_of_measure WHERE id = $2 RETURNING id",
        )
        .bind(self.number(label))
        .bind(self.uom)
        .fetch_one(&self.pool)
        .await?;
        self.policy(item, Policy::default()).await?;
        Ok(item)
    }

    /// Sets the policy flags or adds a policy for an existing item at another site.
    pub async fn policy(&self, item: Uuid, policy: Policy) -> Result<()> {
        sqlx::query(
            "INSERT INTO item_planning_policy
                 (item_id, site_location_id, planning_method, phantom, requires_engineering_def,
                  pool_isolated, gr_processing_days)
             VALUES ($1, $2, 'mrp', $3, $4, $5, $6)
             ON CONFLICT (item_id, site_location_id) DO UPDATE
             SET phantom = excluded.phantom,
                 requires_engineering_def = excluded.requires_engineering_def,
                 pool_isolated = excluded.pool_isolated,
                 gr_processing_days = excluded.gr_processing_days",
        )
        .bind(item)
        .bind(self.site.id)
        .bind(policy.phantom)
        .bind(policy.requires_engineering_def)
        .bind(policy.pool_isolated)
        .bind(policy.gr_processing_days)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Adds a forecast bucket in the current site, pool and unit.
    pub async fn forecast(
        &self,
        item: Uuid,
        scenario: &str,
        qty: impl Into<Decimal>,
        offset: i32,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO demand_forecast
                (id, item_id, site_location_id, demand_pool_id, bucket_date, quantity, uom_id, scenario)
             VALUES (uuidv7(), $1, $2, $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(item)
        .bind(self.site.id)
        .bind(self.demand_pool)
        .bind(mrp_core::fixture::day(offset))
        .bind(qty.into())
        .bind(self.uom)
        .bind(scenario)
        .fetch_one(&self.pool)
        .await
    }

    /// Adds a buy source without lot limits.
    pub async fn buy(&self, item: Uuid, lead_days: i32) -> Result<Uuid> {
        self.buy_with_limits(item, lead_days, LotLimits::default())
            .await
    }

    /// Adds a buy source with lot limits at the current vendor.
    pub async fn buy_with_limits(
        &self,
        item: Uuid,
        lead_days: i32,
        limits: LotLimits,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO item_source (id, item_id, site_location_id, source_type, vendor_id,
                                     lead_time_days, min_order_qty, max_order_qty, order_multiple)
             VALUES (uuidv7(), $1, $2, 'buy', $3, $4, $5, $6, $7) RETURNING id",
        )
        .bind(item)
        .bind(self.site.id)
        .bind(self.vendor)
        .bind(lead_days)
        .bind(limits.min)
        .bind(limits.max)
        .bind(limits.multiple)
        .fetch_one(&self.pool)
        .await
    }

    /// Adds a make source pinned to the given BOM revision.
    pub async fn make(&self, item: Uuid, bom: Bom, lead_days: i32) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO item_source (id, item_id, site_location_id, source_type, bom_id,
                                     bom_revision_id, lead_time_days)
             VALUES (uuidv7(), $1, $2, 'make', $3, $4, $5) RETURNING id",
        )
        .bind(item)
        .bind(self.site.id)
        .bind(bom.id)
        .bind(bom.revision)
        .bind(lead_days)
        .fetch_one(&self.pool)
        .await
    }

    /// Adds a transfer source supplying the current site.
    pub async fn transfer(&self, item: Uuid, origin: Uuid, lead_days: i32) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO item_source (id, item_id, site_location_id, source_type,
                                     src_site_location_id, lead_time_days)
             VALUES (uuidv7(), $1, $2, 'transfer', $3, $4) RETURNING id",
        )
        .bind(item)
        .bind(self.site.id)
        .bind(origin)
        .bind(lead_days)
        .fetch_one(&self.pool)
        .await
    }

    /// Adds active bin stock in the current demand pool.
    pub async fn stock(&self, label: &str, item: Uuid, qty: impl Into<Decimal>) -> Result<String> {
        self.inventory(label, item, qty.into(), self.site.bin, "active")
            .await
    }

    /// Adds active stock in a lot expiring at the start of the given day.
    pub async fn lot_stock(&self, lot: &str, item: Uuid, qty: i32, expiry: i32) -> Result<()> {
        let stock = self.stock(lot, item, qty).await?;
        sqlx::query(
            "WITH added AS (
                 INSERT INTO lot (id, item_id, status_id, expiration_at)
                 VALUES ($1, $2, (SELECT id FROM lot_status WHERE code = 'active'), $3)
                 RETURNING id
             )
             UPDATE inventory SET lot_id = added.id FROM added WHERE inventory.id = $4",
        )
        .bind(lot)
        .bind(item)
        .bind(super::at(expiry))
        .bind(stock)
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Adds stock awaiting inspection in the non-nettable location.
    pub async fn inspection_stock(
        &self,
        label: &str,
        item: Uuid,
        qty: impl Into<Decimal>,
    ) -> Result<String> {
        self.inventory(label, item, qty.into(), self.site.inspection, "inspection")
            .await
    }

    async fn inventory(
        &self,
        label: &str,
        item: Uuid,
        qty: Decimal,
        location: Uuid,
        status: &str,
    ) -> Result<String> {
        sqlx::query_scalar(
            "INSERT INTO inventory
                 (id, item_id, location_id, demand_pool_id, quantity, uom_id, type_id, status_id)
             VALUES ($1, $2, $3, $4, $5, $6, (SELECT id FROM inventory_type WHERE code = 'stock'),
                     (SELECT id FROM inventory_status WHERE code = $7)) RETURNING id",
        )
        .bind(self.number(label))
        .bind(item)
        .bind(location)
        .bind(self.demand_pool)
        .bind(qty)
        .bind(self.uom)
        .bind(status)
        .fetch_one(&self.pool)
        .await
    }
}
