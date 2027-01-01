//! Bills of materials and firm work orders.

use super::{Fixture, at, snapshot_at};
use rust_decimal::Decimal;
use sqlx::Result;
use uuid::Uuid;
use wamn_mrp::ops::{Consumption, PostBuild};

/// Keys for a single-operation BOM.
#[derive(Debug, Clone, Copy)]
pub struct Bom {
    /// The reusable definition.
    pub id: Uuid,
    /// The active revision for this site.
    pub revision: Uuid,
    /// The operation owning the component lines.
    pub operation: Uuid,
}

/// Keys for a single-operation work order.
#[derive(Debug, Clone, Copy)]
pub struct WorkOrder {
    /// The supply document.
    pub id: Uuid,
    /// The operation owning the input demands.
    pub operation: Uuid,
}

impl Fixture {
    /// Creates a BOM for one item and site with revision A and one operation.
    pub async fn bom(&self, label: &str, item: Uuid) -> Result<Bom> {
        let number = self.number(label);
        let id = sqlx::query_scalar(
            "INSERT INTO bom (number, type_id, status_id)
             VALUES ($1, (SELECT id FROM bom_type WHERE code = 'standard'),
                     (SELECT id FROM bom_status WHERE code = 'active')) RETURNING id",
        )
        .bind(&number)
        .fetch_one(&self.pool)
        .await?;
        sqlx::query("INSERT INTO bom_item (bom_id, item_id) VALUES ($1, $2)")
            .bind(id)
            .bind(item)
            .execute(&self.pool)
            .await?;
        sqlx::query("INSERT INTO bom_site (bom_id, site_location_id) VALUES ($1, $2)")
            .bind(id)
            .bind(self.site.id)
            .execute(&self.pool)
            .await?;
        let revision = sqlx::query_scalar(
            "INSERT INTO bom_revision (bom_id, site_location_id, revision, number, status_id)
             SELECT $1, id, 'A', $3 || '-' || number || '-A',
                    (SELECT id FROM bom_revision_status WHERE code = 'active')
             FROM location WHERE id = $2 RETURNING id",
        )
        .bind(id)
        .bind(self.site.id)
        .bind(number)
        .fetch_one(&self.pool)
        .await?;
        let operation = sqlx::query_scalar(
            "INSERT INTO bom_operation
                 (bom_revision_id, line_number, number, work_center_id, type_id, status_id)
             SELECT id, 10, number || '-10', $2,
                    (SELECT id FROM bom_operation_type WHERE code = 'standard'),
                    (SELECT id FROM bom_operation_status WHERE code = 'active')
             FROM bom_revision WHERE id = $1 RETURNING id",
        )
        .bind(revision)
        .bind(self.site.work_center)
        .fetch_one(&self.pool)
        .await?;
        Ok(Bom {
            id,
            revision,
            operation,
        })
    }

    /// Adds a material input with its quantity and component yield.
    pub async fn component(
        &self,
        bom: Bom,
        line: i32,
        item: Uuid,
        per_unit: impl Into<Decimal>,
        component_yield_pct: impl Into<Decimal>,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO bom_operation_line
                 (bom_operation_id, line_number, number, item_id, quantity_per_unit, uom_id,
                  component_yield_pct,
                  type_id, status_id, requirement_id)
             SELECT id, $2, number || '-' || $2::int, $3, $4, $5, $6,
                    (SELECT id FROM bom_operation_line_type WHERE code = 'input'),
                    (SELECT id FROM bom_operation_line_status WHERE code = 'active'),
                    (SELECT id FROM operation_requirement WHERE code = 'material')
             FROM bom_operation WHERE id = $1 RETURNING id",
        )
        .bind(bom.operation)
        .bind(line)
        .bind(item)
        .bind(per_unit.into())
        .bind(self.uom)
        .bind(component_yield_pct.into())
        .fetch_one(&self.pool)
        .await
    }

    /// Creates a work order and its operation together for the planned start and end days.
    pub async fn work_order(
        &self,
        label: &str,
        item: Uuid,
        qty: impl Into<Decimal>,
        built: impl Into<Decimal>,
        start: i32,
        end: i32,
    ) -> Result<WorkOrder> {
        let mut tx = self.pool.begin().await?;
        let id = sqlx::query_scalar(
            "INSERT INTO work_order
                 (number, subsidiary_id, site_location_id, item_id, demand_pool_id, uom_id,
                  quantity, start_qty, built_quantity, planned_start_at, planned_end_at,
                  required_completion_at, issued_at, type_id, status_id)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $7, $8, $9, $10, $10, $11,
                     (SELECT id FROM work_order_type WHERE code = 'standard'),
                     (SELECT id FROM work_order_status WHERE code = $12)) RETURNING id",
        )
        .bind(self.number(label))
        .bind(self.site.subsidiary)
        .bind(self.site.id)
        .bind(item)
        .bind(self.demand_pool)
        .bind(self.uom)
        .bind(qty.into())
        .bind(built.into())
        .bind(at(start))
        .bind(at(end))
        .bind(snapshot_at())
        .bind(self.order_status)
        .fetch_one(&mut *tx)
        .await?;
        let operation = sqlx::query_scalar(
            "INSERT INTO work_order_operation
                 (work_order_id, line_number, number, work_center_id, quantity, uom_id,
                  planned_start_at, planned_end_at, type_id, status_id)
             SELECT id, 10, number || '-10', $2, quantity, uom_id, planned_start_at, planned_end_at,
                    (SELECT id FROM work_order_operation_type WHERE code = 'standard'),
                    (SELECT id FROM work_order_operation_status WHERE code = $3)
             FROM work_order WHERE id = $1 RETURNING id",
        )
        .bind(id)
        .bind(self.site.work_center)
        .bind(self.operation_status)
        .fetch_one(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(WorkOrder { id, operation })
    }

    /// Adds an input due at operation start with expected and already consumed quantities.
    pub async fn work_order_input(
        &self,
        order: WorkOrder,
        line: i32,
        item: Uuid,
        expected: impl Into<Decimal>,
        consumed: impl Into<Decimal>,
        component_yield_pct: impl Into<Decimal>,
    ) -> Result<Uuid> {
        sqlx::query_scalar(
            "INSERT INTO work_order_operation_line
                 (work_order_operation_id, line_number, number, item_id, demand_pool_id, uom_id,
                  expected_quantity, consumed_quantity, component_yield_pct,
                  type_id, status_id, requirement_id)
             SELECT id, $2, number || '-' || $2::int, $3, $4, $5, $6, $7, $8,
                    (SELECT id FROM work_order_operation_line_type WHERE code = 'input'),
                    (SELECT id FROM work_order_operation_line_status WHERE code = $9),
                    (SELECT id FROM operation_requirement WHERE code = 'material')
             FROM work_order_operation WHERE id = $1 RETURNING id",
        )
        .bind(order.operation)
        .bind(line)
        .bind(item)
        .bind(self.demand_pool)
        .bind(self.uom)
        .bind(expected.into())
        .bind(consumed.into())
        .bind(component_yield_pct.into())
        .bind(self.order_status)
        .fetch_one(&self.pool)
        .await
    }

    /// Prepares a partial build that issues the entire rounded input including scrap.
    pub async fn rounded_gross_build(&self) -> Result<(WorkOrder, PostBuild)> {
        let pump = self.item("pump").await?;
        let motor = self.item("motor").await?;
        self.buy(pump, 0).await?;
        self.buy(motor, 0).await?;
        let job = self.work_order("job", pump, 2, 0, 0, 2).await?;
        let input = self
            .work_order_input(
                job,
                1,
                motor,
                Decimal::new(1_000_001, 6),
                0,
                Decimal::new(90_909_091, 6),
            )
            .await?;
        let gross = Decimal::new(1_100_001, 6);
        let stock = self.stock("motors", motor, gross).await?;
        sqlx::query("UPDATE work_order_operation SET run_rate = 1 WHERE id = $1")
            .bind(job.operation)
            .execute(&self.pool)
            .await?;
        Ok((
            job,
            PostBuild {
                work_order_id: job.id,
                completed_quantity: Decimal::ONE,
                uom_id: self.uom,
                location_id: self.site.bin,
                completed_at: at(0),
                consumptions: vec![Consumption {
                    input_line_id: input,
                    inventory_id: stock,
                    quantity: gross,
                    uom_id: self.uom,
                }],
            },
        ))
    }
}
