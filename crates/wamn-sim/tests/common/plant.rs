//! Plants of `sim_core::fixture::plant` in a database, and a shop that follows the simulation.
//!
//! The rows have the identifiers of the description, so the start data of both sides can be
//! equal. The shop reports the purchases, the work and the shipments of the simulation. It
//! firms and converts the orders that the simulation makes real, with the functions of the
//! real system.
#![expect(clippy::expect_used, reason = "a failed step stops the test")]

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Days, NaiveDate, NaiveTime, TimeDelta, Utc};
use mrp_core::{
    DemandRef, ExtKey, OrderType, PlannedOrderId, PlanningSnapshot, ReleasedOperation, SupplyRef,
    SupplyType, plan_compact,
};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{
    CapacityMode, Direction, MaterialConstraintMode, OrderRef, PriorityPolicy, SchedTime,
};
use sim_core::fixture::changes::{
    Day, Hours, NeedView, OrderView, PegView, Place, PlanView, Progress, User,
};
use sim_core::fixture::date;
use sim_core::fixture::plant::{PlantSpec, Row, Supply, id, part_of, sales_order_number};
use sim_core::ids::{JobId, PurchaseId, TransferId, WorkRef};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::ops::{PostScrap, ReceivePoLine, post_scrap, receive_po_line};
use wamn_mrp::test_util::{PublishOutcome, admit, extract_for_run, persist_compact, publish};

use crate::record::{BookedDays, Event, Loss, Placed};

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

pub(super) fn key(row: Row, position: usize) -> Uuid {
    Uuid::parse_str(&id(row, position)).expect("the description has valid identifiers")
}

pub(super) fn at(day: NaiveDate) -> DateTime<Utc> {
    day.and_time(NaiveTime::MIN).and_utc()
}

fn units(value: u32) -> Decimal {
    value.into()
}

/// A plant in a database.
pub struct Shop<'a> {
    pub(super) pool: &'a PgPool,
    pub(super) plant: &'a PlantSpec,
    pub(super) uom: Uuid,
    /// Stock location of each site.
    pub(super) bins: Vec<Uuid>,
    sales: BTreeMap<String, String>,
    progress: Progress,
    /// Planned orders of the last plan in the order of their numbers.
    lots: Vec<Uuid>,
    jobs: BTreeMap<JobId, Uuid>,
    /// Shipping time of each sale of a shop that works alone.
    pub shipped: BTreeMap<usize, DateTime<Utc>>,
    /// Order and line of each purchase.
    purchases: BTreeMap<PurchaseId, (Uuid, Uuid)>,
    /// Order and line of each transfer.
    transfers: BTreeMap<TransferId, (Uuid, Uuid)>,
}

impl<'a> Shop<'a> {
    /// Fills an empty database with the plant. The planning time zone is UTC.
    pub async fn new(pool: &'a PgPool, plant: &'a PlantSpec) -> TestResult<Self> {
        Self::with_sales(pool, plant, plant.sales.len()).await
    }

    pub(super) async fn with_sales(
        pool: &'a PgPool,
        plant: &'a PlantSpec,
        count: usize,
    ) -> TestResult<Self> {
        let mut shop = Self {
            pool,
            plant,
            uom: Uuid::now_v7(),
            bins: Vec::new(),
            sales: plant.sale_names(),
            progress: Progress::default(),
            lots: Vec::new(),
            jobs: BTreeMap::new(),
            shipped: BTreeMap::new(),
            purchases: BTreeMap::new(),
            transfers: BTreeMap::new(),
        };
        shop.partners().await?;
        shop.sites().await?;
        shop.stations().await?;
        shop.items().await?;
        shop.routes().await?;
        shop.sales_orders(0..count).await?;
        Ok(shop)
    }

    async fn partners(&self) -> TestResult {
        sqlx::query("UPDATE demand_pool SET id = $1 WHERE is_default")
            .bind(key(Row::Pool, 0))
            .execute(self.pool)
            .await?;
        sqlx::query("UPDATE system_setting SET timezone = 'UTC', plan_capacity = true, capacity_limit_pct = 100, combine_days = $1")
            .bind(i32::try_from(self.plant.combine_days)?)
            .execute(self.pool)
            .await?;
        sqlx::query(
            "WITH family AS (
                 INSERT INTO unit_of_measure_type (code, name, whole_units)
                 VALUES ('units', 'Units', $2) RETURNING id
             )
             INSERT INTO unit_of_measure (id, uom_type_id, code, name, base, conversion_rate)
             SELECT $1, id, 'each', 'Each', true, 1 FROM family",
        )
        .bind(self.uom)
        .bind(self.plant.whole_units)
        .execute(self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO subsidiary (id, number, name, status_id)
             SELECT $1, 'plant', 'Plant', id FROM subsidiary_status WHERE code = 'active'",
        )
        .bind(key(Row::Subsidiary, 0))
        .execute(self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO vendor (id, number, name, type_id, status_id)
             SELECT $1, 'vendor', 'Vendor', (SELECT id FROM vendor_type WHERE code = 'standard'), id
             FROM vendor_status WHERE code = 'active'",
        )
        .bind(key(Row::Vendor, 0))
        .execute(self.pool)
        .await?;
        sqlx::query(
            "INSERT INTO customer (number, name, type_id, status_id)
             SELECT 'customer', 'Customer', (SELECT id FROM customer_type WHERE code = 'standard'), id
             FROM customer_status WHERE code = 'active'",
        )
        .execute(self.pool)
        .await?;
        Ok(())
    }

    async fn sites(&mut self) -> TestResult {
        for (n, name) in self.plant.sites.iter().enumerate() {
            let site = key(Row::Site, n);
            sqlx::query(
                "INSERT INTO location (id, subsidiary_id, number, type_id, site, site_location_id, status_id)
                 SELECT $1, $2, $3, (SELECT id FROM location_type WHERE code = 'site'), true, $1, id
                 FROM location_status WHERE code = 'active'",
            )
            .bind(site)
            .bind(key(Row::Subsidiary, 0))
            .bind(name)
            .execute(self.pool)
            .await?;
            let bin = sqlx::query_scalar(
                "INSERT INTO location (subsidiary_id, number, type_id, parent_location_id,
                                       site_location_id, status_id)
                 SELECT subsidiary_id, number || '-bin', (SELECT id FROM location_type WHERE code = 'bin'),
                        id, id, status_id
                 FROM location WHERE id = $1 RETURNING id",
            )
            .bind(site)
            .fetch_one(self.pool)
            .await?;
            self.bins.push(bin);
            sqlx::query(
                "INSERT INTO calendar (id, code, name, workday_mask) VALUES ($1, $2, $2, $3)",
            )
            .bind(key(Row::Calendar, n))
            .bind(format!("{name} days"))
            .bind(i16::from(self.plant.workday_mask))
            .execute(self.pool)
            .await?;
            sqlx::query(
                "INSERT INTO location_calendar (site_location_id, calendar_id) VALUES ($1, $2)",
            )
            .bind(site)
            .bind(key(Row::Calendar, n))
            .execute(self.pool)
            .await?;
        }
        Ok(())
    }

    async fn stations(&self) -> TestResult {
        let shift = key(Row::Shift, 0);
        sqlx::query("INSERT INTO shift_calendar (id, code, name) VALUES ($1, 'day', 'Day')")
            .bind(shift)
            .execute(self.pool)
            .await?;
        let hour = |hour: u32| NaiveTime::from_hms_opt(hour, 0, 0).expect("an hour of a day");
        for weekday in (0_i16..7).filter(|day| self.plant.workday_mask & (1 << day) != 0) {
            sqlx::query(
                "INSERT INTO shift_calendar_window (id, shift_calendar_id, weekday, start_time, end_time)
                 VALUES (uuidv7(), $1, $2, $3, $4)",
            )
            .bind(shift)
            .bind(weekday)
            .bind(hour(self.plant.shift.0))
            .bind(hour(self.plant.shift.1))
            .execute(self.pool)
            .await?;
        }
        for (n, station) in self.plant.stations.iter().enumerate() {
            let center = key(Row::WorkCenter, n);
            sqlx::query(
                "INSERT INTO work_center (id, site_location_id, number, name, labor_rate, overhead_rate,
                                          type_id, status_id)
                 SELECT $1, $2, $3, $3, 30, 50, (SELECT id FROM work_center_type WHERE code = 'standard'), id
                 FROM work_center_status WHERE code = 'active'",
            )
            .bind(center)
            .bind(key(Row::Site, station.site))
            .bind(&station.name)
            .execute(self.pool)
            .await?;
            sqlx::query("INSERT INTO work_center_shift_calendar VALUES ($1, $2)")
                .bind(center)
                .bind(shift)
                .execute(self.pool)
                .await?;
            sqlx::query(
                "INSERT INTO sched_resource (id, site_location_id, code, name, shift_calendar_id,
                                             resource_type, work_center_id, efficiency_factor)
                 VALUES ($1, $2, $3, $3, $4, 'work_center', $5, 1)",
            )
            .bind(key(Row::Resource, n))
            .bind(key(Row::Site, station.site))
            .bind(&station.name)
            .bind(shift)
            .bind(center)
            .execute(self.pool)
            .await?;
        }
        Ok(())
    }

    async fn items(&self) -> TestResult {
        for (n, name) in self.plant.item_names().into_iter().enumerate() {
            sqlx::query(
                "INSERT INTO item (id, number, name, uom_type_id, stock_uom_id, unit_cost, type_id, status_id)
                 SELECT $1, $2, $2, uom_type_id, id, 4, (SELECT id FROM item_type WHERE code = 'inventory'),
                        (SELECT id FROM item_status WHERE code = 'active')
                 FROM unit_of_measure WHERE id = $3",
            )
            .bind(key(Row::Item, n))
            .bind(name)
            .bind(self.uom)
            .execute(self.pool)
            .await?;
        }
        for good in &self.plant.goods {
            let item = key(Row::Item, self.plant.item(&good.item));
            sqlx::query(
                "INSERT INTO item_planning_policy (item_id, site_location_id, planning_method, safety_stock_qty)
                 VALUES ($1, $2, 'mrp', $3)",
            )
            .bind(item)
            .bind(key(Row::Site, good.site))
            .bind(units(good.safety_stock))
            .execute(self.pool)
            .await?;
            if good.stock > 0 {
                self.add_stock(item, good.site, units(good.stock)).await?;
            }
        }
        Ok(())
    }

    async fn routes(&self) -> TestResult {
        for (n, good) in self.plant.goods.iter().enumerate() {
            let item = key(Row::Item, self.plant.item(&good.item));
            let site = key(Row::Site, good.site);
            let mut origin = None;
            match &good.supply {
                Supply::Buy => {}
                Supply::Transfer { from } => origin = Some(key(Row::Site, *from)),
                Supply::Make { .. } => self.route(n, item, site).await?,
            }
            let make = matches!(good.supply, Supply::Make { .. });
            let buy = matches!(good.supply, Supply::Buy);
            sqlx::query(
                "INSERT INTO item_source (id, item_id, site_location_id, source_type, vendor_id, bom_id,
                     bom_revision_id, src_site_location_id, lead_time_days, max_order_qty,
                     order_multiple, standard_lot_qty, yield_pct)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, $11, $12)",
            )
            .bind(key(Row::Source, n))
            .bind(item)
            .bind(site)
            .bind(match good.supply {
                Supply::Buy => "buy",
                Supply::Make { .. } => "make",
                Supply::Transfer { .. } => "transfer",
            })
            .bind(buy.then(|| key(Row::Vendor, 0)))
            .bind(make.then(|| key(Row::Bom, n)))
            .bind(make.then(|| key(Row::Revision, n)))
            .bind(origin)
            .bind(i32::try_from(good.lead_days)?)
            .bind(good.lot.map(units))
            .bind(good.lot.filter(|_| make).map(units))
            .bind(units(good.yield_pct))
            .execute(self.pool)
            .await?;
        }
        Ok(())
    }

    async fn route(&self, n: usize, item: Uuid, site: Uuid) -> TestResult {
        let good = &self.plant.goods[n];
        let Supply::Make { steps, parts } = &good.supply else {
            return Ok(());
        };
        let number = format!("{}-{}", good.item, self.plant.sites[good.site]);
        sqlx::query(
            "INSERT INTO bom (id, number, type_id, status_id)
             SELECT $1, $2, (SELECT id FROM bom_type WHERE code = 'standard'), id
             FROM bom_status WHERE code = 'active'",
        )
        .bind(key(Row::Bom, n))
        .bind(&number)
        .execute(self.pool)
        .await?;
        sqlx::query("INSERT INTO bom_item (bom_id, item_id) VALUES ($1, $2)")
            .bind(key(Row::Bom, n))
            .bind(item)
            .execute(self.pool)
            .await?;
        sqlx::query("INSERT INTO bom_site (bom_id, site_location_id) VALUES ($1, $2)")
            .bind(key(Row::Bom, n))
            .bind(site)
            .execute(self.pool)
            .await?;
        sqlx::query(
            "INSERT INTO bom_revision (id, bom_id, site_location_id, revision, number, status_id)
             SELECT $1, $2, $3, 'A', $4, id FROM bom_revision_status WHERE code = 'active'",
        )
        .bind(key(Row::Revision, n))
        .bind(key(Row::Bom, n))
        .bind(site)
        .bind(&number)
        .execute(self.pool)
        .await?;
        for (row, step) in steps.iter().enumerate() {
            sqlx::query(
                "INSERT INTO bom_operation (id, bom_revision_id, line_number, number, work_center_id,
                                            setup_time, run_rate, type_id, status_id)
                 SELECT $1, $2, $3, $4, $5, 0, $6,
                        (SELECT id FROM bom_operation_type WHERE code = 'standard'), id
                 FROM bom_operation_status WHERE code = 'active'",
            )
            .bind(key(Row::Operation, part_of(n, row)))
            .bind(key(Row::Revision, n))
            .bind(i32::try_from((row + 1) * 10)?)
            .bind(self.plant.operation_number(n, row))
            .bind(key(Row::WorkCenter, step.station))
            .bind(step.rate)
            .execute(self.pool)
            .await?;
        }
        for (row, part) in parts.iter().enumerate() {
            sqlx::query(
                "INSERT INTO bom_operation_line (id, bom_operation_id, line_number, number, item_id,
                     quantity_per_unit, scrap_allowance_rate, uom_id, type_id, status_id, requirement_id)
                 SELECT $1, $2, $3, $4, $5, $6, $7, $8,
                        (SELECT id FROM bom_operation_line_type WHERE code = 'input'), id,
                        (SELECT id FROM operation_requirement WHERE code = 'material')
                 FROM bom_operation_line_status WHERE code = 'active'",
            )
            .bind(key(Row::Line, part_of(n, row)))
            .bind(key(Row::Operation, part_of(n, part.step)))
            .bind(i32::try_from(row + 1)?)
            .bind(self.plant.line_number(n, row, part))
            .bind(key(Row::Item, self.plant.item(&part.item)))
            .bind(part.quantity)
            .bind(part.allowance)
            .bind(self.uom)
            .execute(self.pool)
            .await?;
        }
        Ok(())
    }

    pub(super) async fn sales_orders(&self, range: std::ops::Range<usize>) -> TestResult {
        for n in range {
            let sale = &self.plant.sales[n];
            let good = &self.plant.goods[sale.good];
            sqlx::query(
                "INSERT INTO sales_order (id, number, subsidiary_id, site_location_id, customer_id,
                                          issued_at, type_id, status_id)
                 SELECT $1, $2, $3, $4, (SELECT id FROM customer), $5,
                        (SELECT id FROM sales_order_type WHERE code = 'standard'), id
                 FROM sales_order_status WHERE code = 'open'",
            )
            .bind(key(Row::SalesOrder, n))
            .bind(sales_order_number(n))
            .bind(key(Row::Subsidiary, 0))
            .bind(key(Row::Site, good.site))
            .bind(at(date(0)))
            .execute(self.pool)
            .await?;
            sqlx::query(
                "INSERT INTO sales_order_line (id, sales_order_id, line_number, number, item_id, uom_id,
                     ordered_quantity, requested_at, promised_at, status_id)
                 SELECT $1, $2, 1, $3, $4, $5, $6, $7, $7, id
                 FROM sales_order_line_status WHERE code = 'open'",
            )
            .bind(key(Row::SalesLine, n))
            .bind(key(Row::SalesOrder, n))
            .bind(format!("{}-1", sales_order_number(n)))
            .bind(key(Row::Item, self.plant.item(&good.item)))
            .bind(self.uom)
            .bind(units(sale.quantity))
            .bind(at(date(sale.day)))
            .execute(self.pool)
            .await?;
        }
        Ok(())
    }

    async fn add_stock(&self, item: Uuid, site: usize, quantity: Decimal) -> TestResult {
        sqlx::query(
            "INSERT INTO inventory (item_id, location_id, quantity, uom_id, type_id, status_id)
             SELECT $1, $2, $3, $4, (SELECT id FROM inventory_type WHERE code = 'stock'), id
             FROM inventory_status WHERE code = 'active'",
        )
        .bind(item)
        .bind(self.bins[site])
        .bind(quantity)
        .bind(self.uom)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// Takes units out of the stock and returns whether there were enough of them.
    async fn take_stock(&self, item: Uuid, site: usize, quantity: Decimal) -> TestResult<bool> {
        let rows: Vec<(String, Decimal)> = sqlx::query_as(
            "SELECT id, quantity FROM inventory WHERE item_id = $1 AND location_id = $2 AND quantity > 0
             ORDER BY id",
        )
        .bind(item)
        .bind(self.bins[site])
        .fetch_all(self.pool)
        .await?;
        if rows.iter().map(|(_, units)| units).sum::<Decimal>() < quantity {
            return Ok(false);
        }
        let mut rest = quantity;
        for (row, units) in rows {
            let taken = units.min(rest);
            sqlx::query("UPDATE inventory SET quantity = quantity - $2 WHERE id = $1")
                .bind(row)
                .bind(taken)
                .execute(self.pool)
                .await?;
            rest -= taken;
        }
        Ok(true)
    }

    fn site(&self, id: Uuid) -> usize {
        let sites = 0..self.plant.sites.len();
        let mut sites = sites.filter(|n| key(Row::Site, *n) == id);
        sites.next().expect("the plant has the site")
    }

    /// Repeats an event of the factory. The plans and the schedules are not events of it.
    pub async fn repeat(&mut self, event: &Event) -> TestResult {
        let time = |at: SchedTime| self::at(date(0)) + TimeDelta::seconds(at.0);
        // The operations of the plants have the numbers 10, 20 and so on.
        let line = |step: usize| i32::try_from((step + 1) * 10);
        match event {
            Event::Plan { .. } | Event::Schedule(_) => {
                return Err("the test handles plans and schedules".into());
            }
            Event::Released(lot, job) => {
                let order = self
                    .convert(self.lots[usize::try_from(lot.0)? - 1], "WO")
                    .await?;
                self.jobs.insert(*job, order);
            }
            Event::Placed(lot, purchase) => {
                let order = self
                    .convert(self.lots[usize::try_from(lot.0)? - 1], "PO")
                    .await?;
                let line = sqlx::query_scalar(
                    "SELECT id FROM purchase_order_line WHERE purchase_order_id = $1",
                )
                .bind(order)
                .fetch_one(self.pool)
                .await?;
                self.purchases.insert(*purchase, (order, line));
            }
            Event::Received(purchase) => {
                let (order, line) = self.purchases[purchase];
                self.receive(order, line).await?;
            }
            Event::Ordered(lot, transfer) => {
                let order = self
                    .convert(self.lots[usize::try_from(lot.0)? - 1], "TO")
                    .await?;
                let line = sqlx::query_scalar(
                    "SELECT id FROM transfer_order_line WHERE transfer_order_id = $1",
                )
                .bind(order)
                .fetch_one(self.pool)
                .await?;
                self.transfers.insert(*transfer, (order, line));
            }
            Event::Dispatched(transfer) => {
                let line = self.transfers[transfer].1;
                let (item, origin, quantity): (Uuid, Uuid, Decimal) = sqlx::query_as(
                    "UPDATE transfer_order_line l SET fulfilled_quantity = quantity
                     FROM transfer_order t WHERE l.id = $1 AND t.id = l.transfer_order_id
                     RETURNING l.item_id, t.src_site_location_id, l.quantity",
                )
                .bind(line)
                .fetch_one(self.pool)
                .await?;
                let enough = self.take_stock(item, self.site(origin), quantity).await?;
                assert!(enough, "the origin has fewer units than the simulation");
            }
            Event::Arrived(transfer) => {
                let (order, line) = self.transfers[transfer];
                let (item, site, quantity): (Uuid, Uuid, Decimal) = sqlx::query_as(
                    "UPDATE transfer_order_line l SET received_quantity = quantity,
                            status_id = (SELECT id FROM transfer_order_line_status WHERE code = 'closed')
                     FROM transfer_order t WHERE l.id = $1 AND t.id = l.transfer_order_id
                     RETURNING l.item_id, t.dst_site_location_id, l.quantity",
                )
                .bind(line)
                .fetch_one(self.pool)
                .await?;
                self.add_stock(item, self.site(site), quantity).await?;
                self.progress.finished.insert(format!("TO-{order}"));
            }
            Event::Started(job, step, now) => {
                self.start(self.jobs[job], line(*step)?, time(*now)).await?;
            }
            Event::Ended(job, step, now) => {
                self.end(self.jobs[job], line(*step)?, time(*now)).await?;
            }
            Event::Scrapped(loss) => {
                self.scrap(loss, line(loss.step)?, time(loss.at)).await?;
            }
            Event::Shipped(sale) => {
                let enough = self.ship(Uuid::parse_str(&sale.0)?).await?;
                assert!(enough, "the database has fewer units than the simulation");
            }
        }
        Ok(())
    }

    pub(super) fn mrp_options(
        &self,
        today: NaiveDate,
        run_type: wamn_mrp::RunType,
    ) -> wamn_mrp::RunOptions {
        // MRP takes the capacity and the grouping from the system settings.
        wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions {
                display_horizon_days: self.plant.days,
                ..wamn_mrp::ExtractOptions::new(at(today))
            },
            run_type,
            snapshot_uri: None,
        }
    }

    pub(super) fn schedule_options(
        &self,
        today: NaiveDate,
        mrp: Uuid,
    ) -> wamn_sched::ExtractOptions {
        wamn_sched::ExtractOptions {
            snapshot_at: at(today),
            horizon_end_at: at(today + Days::new(self.plant.days.into())),
            capacity_mode: CapacityMode::Finite,
            direction: Direction::Forward,
            material_mode: MaterialConstraintMode::On,
            material_scope: MaterialScope::Operation,
            max_days_early: 0,
            priority_policy: PriorityPolicy::DueDate,
            fail_fast: true,
            mrp_run_id: Some(mrp),
        }
    }

    /// Plans one day with the plain command, which has no memory. Nobody publishes the plan.
    pub async fn plain_plan(&self, today: NaiveDate) -> TestResult<PlanView> {
        let options = self.mrp_options(today, wamn_mrp::RunType::Simulation);
        let run = wamn_mrp::run(self.pool, &options).await?.run_id;
        self.view(today, run).await
    }

    /// Plans one day with the memory of the simulation and publishes the plan.
    ///
    /// `simulated` is the MRP input of the simulation on this day.
    pub async fn plan(
        &mut self,
        today: NaiveDate,
        simulated: &PlanningSnapshot,
        finished: &[BookedDays],
    ) -> TestResult<Day> {
        let options = self.mrp_options(today, wamn_mrp::RunType::Authoritative);
        let mut run = admit(self.pool, &options).await?;
        let mut snapshot = extract_for_run(self.pool, &run).await?.snapshot;
        self.remember(&mut snapshot, simulated, finished).await?;
        persist_compact(self.pool, &run, plan_compact(&snapshot)?).await?;
        let outcome = publish(self.pool, &mut run).await?;
        assert_eq!(outcome, PublishOutcome::Published);
        self.lots = sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 ORDER BY id",
        )
        .bind(run.run_id())
        .fetch_all(self.pool)
        .await?;
        Ok(Day {
            view: self.view(today, run.run_id()).await?,
            progress: std::mem::take(&mut self.progress),
        })
    }

    /// Adds what only the simulation remembers to the input of MRP, with the keys of the database.
    ///
    /// This is the history of the orders, and the booked days of finished operations. The
    /// database stores neither of them.
    async fn remember(
        &self,
        snapshot: &mut PlanningSnapshot,
        simulated: &PlanningSnapshot,
        finished: &[BookedDays],
    ) -> TestResult {
        assert_eq!(snapshot.history, None);
        let mut history = simulated.history.clone().ok_or("a history")?;
        for order in &mut history.orders {
            let SupplyRef::External { supply_type, id } = &mut order.supply else {
                return Err(format!("{:?} is not a real order", order.supply).into());
            };
            let own = match supply_type {
                SupplyType::WorkOrder => self.jobs[&JobId::from_key(id).ok_or("a job")?],
                SupplyType::PurchaseOrderLine => {
                    self.purchases[&PurchaseId::from_key(id).ok_or("a purchase")?].1
                }
                SupplyType::TransferAwaitingDispatch | SupplyType::TransferInTransit => {
                    self.transfers[&TransferId::from_key(id).ok_or("a transfer")?].1
                }
                other => return Err(format!("no key for {other:?}").into()),
            };
            for part in &mut order.open_parts {
                let line: Uuid = sqlx::query_scalar(
                    "SELECT l.id FROM work_order_operation_line l
                     JOIN work_order_operation o ON o.id = l.work_order_operation_id
                     JOIN bom_operation_line b ON b.id = l.bom_operation_line_id
                     WHERE o.work_order_id = $1 AND b.number = $2",
                )
                .bind(own)
                .bind(part.line_path.last().ok_or("a line")?)
                .fetch_one(self.pool)
                .await?;
                part.demand = DemandRef::WorkOrderOperationLine(ExtKey(line.to_string()));
            }
            *id = ExtKey(own.to_string());
        }
        snapshot.history = Some(history);
        let today = snapshot.snapshot_date;
        let capacity = snapshot.capacity.as_mut().ok_or("a plan with hours")?;
        let rows = finished.iter().map(|(center, days)| ReleasedOperation {
            work_center_id: center,
            open_s: 0,
            booked: days,
        });
        capacity.add_released_order(rows, today)?;
        Ok(())
    }

    /// Runs the scheduler for a plan and returns its operations.
    async fn operations(&self, today: NaiveDate, mrp: Uuid) -> TestResult<Vec<Operation>> {
        let options = wamn_sched::RunOptions {
            extract: self.schedule_options(today, mrp),
            run_type: wamn_sched::RunType::Authoritative,
        };
        let schedule = wamn_sched::run(self.pool, &options).await?.run_id;
        Ok(sqlx::query_as(
            "SELECT o.planned_order_id AS planned_order, o.work_order_id AS work_order, s.line_number,
                    s.scheduled_start_at AS start_at, s.scheduled_end_at AS end_at
             FROM sched_operation_schedule s JOIN sched_order o ON o.id = s.sched_order_id
             WHERE s.sched_run_id = $1",
        )
        .bind(schedule)
        .fetch_all(self.pool)
        .await?)
    }

    /// Runs the scheduler for the published plan and returns its operations with the numbers
    /// of the simulation. The times count from midnight.
    pub async fn schedule(&self, today: NaiveDate) -> TestResult<Vec<Placed>> {
        let mrp: Uuid = sqlx::query_scalar("SELECT authoritative_run_id FROM mrp_planning_control")
            .fetch_one(self.pool)
            .await?;
        let seconds = |time: Option<DateTime<Utc>>| {
            time.map(|time| SchedTime((time - at(today)).num_seconds()))
        };
        let rows = self.operations(today, mrp).await?;
        let rows = rows.into_iter().map(|row| {
            let mut lots = self.lots.iter();
            let lot = lots.position(|id| Some(*id) == row.planned_order);
            let mut jobs = self.jobs.iter();
            let job = jobs.find(|(_, id)| Some(**id) == row.work_order);
            let work = match (lot, job) {
                (Some(lot), None) => WorkRef::Planned(PlannedOrderId(u64::try_from(lot)? + 1)),
                (None, Some((job, _))) => WorkRef::Job(*job),
                _ => return Err(format!("unknown work {row:?}").into()),
            };
            let times = (seconds(row.start_at), seconds(row.end_at));
            Ok((work, row.line_number, times.0, times.1))
        });
        rows.collect()
    }

    /// Runs one day with the plain commands, as a person who confirms orders on each day.
    ///
    /// The person makes every work order real that starts in the next days, and every
    /// purchase of today. No table tells which lots belong to one group. The work then
    /// follows the schedule on time.
    pub async fn day_alone(&mut self, today: NaiveDate, release_days: u32) -> TestResult<Day> {
        let arrived: Vec<(Uuid, Uuid)> = sqlx::query_as(
            "SELECT purchase_order_id, id FROM purchase_order_line
             WHERE received_quantity = 0 AND promised_at <= $1 ORDER BY id",
        )
        .bind(at(today))
        .fetch_all(self.pool)
        .await?;
        for (order, line) in arrived {
            self.receive(order, line).await?;
        }
        let options = self.mrp_options(today, wamn_mrp::RunType::Authoritative);
        let mrp = wamn_mrp::run(self.pool, &options).await?.run_id;
        let day = Day {
            view: self.view(today, mrp).await?,
            progress: std::mem::take(&mut self.progress),
        };
        let confirmed: Vec<(Uuid, String)> = sqlx::query_as(
            "SELECT id, order_type FROM mrp_planned_order
             WHERE mrp_run_id = $1
               AND release_date < CASE order_type WHEN 'work' THEN $2 ELSE $3 END
             ORDER BY id",
        )
        .bind(mrp)
        .bind(today + Days::new(release_days.into()))
        .bind(today + Days::new(1))
        .fetch_all(self.pool)
        .await?;
        for (lot, order_type) in confirmed {
            let prefix = if order_type == "work" { "WO" } else { "PO" };
            self.convert(lot, prefix).await?;
        }
        self.ship_due(at(today)).await?;
        self.work(today, mrp).await?;
        Ok(day)
    }

    /// Ships every due sale that the stock covers completely, the oldest need first.
    async fn ship_due(&mut self, now: DateTime<Utc>) -> TestResult {
        let mut due: Vec<_> = self.plant.sales.iter().enumerate().collect();
        due.retain(|(n, sale)| at(date(sale.day)) <= now && !self.shipped.contains_key(n));
        due.sort_by_key(|(n, sale)| (sale.day, *n));
        for (n, _) in due {
            if self.ship(key(Row::SalesLine, n)).await? {
                self.shipped.insert(n, now);
            }
        }
        Ok(())
    }

    /// Starts and ends the operations that the schedule has for this day.
    async fn work(&mut self, today: NaiveDate, mrp: Uuid) -> TestResult {
        let tomorrow = at(today + Days::new(1));
        let mut events = Vec::new();
        for row in self.operations(today, mrp).await? {
            let (Some(start), Some(end)) = (row.start_at, row.end_at) else {
                return Err(format!("no time for {row:?}").into());
            };
            if start >= tomorrow {
                continue;
            }
            assert!(
                end <= tomorrow,
                "work over midnight is not supported: {row:?}"
            );
            let order = row
                .work_order
                .ok_or("the person confirmed the work of today")?;
            // At one instant, all work ends before other work starts.
            events.extend([
                (start, true, order, row.line_number),
                (end, false, order, row.line_number),
            ]);
        }
        events.sort_unstable();
        for (now, starts, order, line) in events {
            if starts {
                self.start(order, line, now).await?;
            } else {
                self.end(order, line, now).await?;
                self.ship_due(now).await?;
            }
        }
        Ok(())
    }

    /// Runs MRP and the scheduler once with the plain commands, and returns both runs.
    pub async fn run_commands(&self, today: NaiveDate) -> TestResult<(Uuid, Uuid)> {
        let options = self.mrp_options(today, wamn_mrp::RunType::Authoritative);
        let mrp = wamn_mrp::run(self.pool, &options).await?.run_id;
        let options = wamn_sched::RunOptions {
            extract: self.schedule_options(today, mrp),
            run_type: wamn_sched::RunType::Authoritative,
        };
        Ok((mrp, wamn_sched::run(self.pool, &options).await?.run_id))
    }

    /// Makes a planned order real and returns the identifier of the order.
    pub(super) async fn convert(&mut self, lot: Uuid, prefix: &str) -> TestResult<Uuid> {
        let firm = wamn_mrp::firm_planned_order(self.pool, lot).await?;
        let order = wamn_mrp::convert_firm_planned_order(self.pool, firm.id).await?;
        assert!(firm.created && order.created, "the order was real before");
        self.progress.released.insert(
            format!("PLAN-{lot}"),
            format!("{prefix}-{}", order.order_id),
        );
        Ok(order.order_id)
    }

    /// Receives a purchase on its promised date.
    pub(super) async fn receive(&mut self, order: Uuid, line: Uuid) -> TestResult {
        let (site, quantity, promised): (Uuid, Decimal, DateTime<Utc>) = sqlx::query_as(
            "SELECT p.site_location_id, l.ordered_quantity, l.promised_at
             FROM purchase_order_line l JOIN purchase_order p ON p.id = l.purchase_order_id
             WHERE l.id = $1",
        )
        .bind(line)
        .fetch_one(self.pool)
        .await?;
        let receipt = ReceivePoLine {
            line_id: line,
            release_id: None,
            quantity,
            uom_id: self.uom,
            location_id: self.bins[self.site(site)],
            inspection: false,
            receipt_at: promised,
        };
        receive_po_line(self.pool, receipt).await?;
        self.progress.finished.insert(format!("PO-{order}"));
        Ok(())
    }

    /// Ships a sales line and returns whether the stock has enough units.
    pub(super) async fn ship(&self, line: Uuid) -> TestResult<bool> {
        let mut sales = self.plant.sales.iter().enumerate();
        let (_, sale) = sales
            .find(|(n, _)| key(Row::SalesLine, *n) == line)
            .ok_or("a sale of the plant")?;
        let good = &self.plant.goods[sale.good];
        let item = key(Row::Item, self.plant.item(&good.item));
        let enough = self
            .take_stock(item, good.site, units(sale.quantity))
            .await?;
        if enough {
            sqlx::query(
                "UPDATE sales_order_line SET fulfilled_quantity = ordered_quantity WHERE id = $1",
            )
            .bind(line)
            .execute(self.pool)
            .await?;
        }
        Ok(enough)
    }

    /// Reports the start of an operation, which takes its parts.
    pub(super) async fn start(&self, order: Uuid, line: i32, now: DateTime<Utc>) -> TestResult {
        let parts = self.open_parts(order).await?;
        for (_, part, item, site, quantity) in parts.into_iter().filter(|row| row.0 == line) {
            if !self.take_stock(item, self.site(site), quantity).await? {
                return Err(format!("order {order} starts at {now} without its parts").into());
            }
            sqlx::query(
                "UPDATE work_order_operation_line SET consumed_quantity = $2 WHERE id = $1",
            )
            .bind(part)
            .bind(quantity)
            .execute(self.pool)
            .await?;
        }
        sqlx::query(
            "WITH header AS (
                 INSERT INTO production_execution (number, site_location_id, started_at)
                 SELECT o.number, w.site_location_id, $3
                 FROM work_order_operation o JOIN work_order w ON w.id = o.work_order_id
                 WHERE w.id = $1 AND o.line_number = $2 RETURNING id
             )
             INSERT INTO production_execution_operation (production_execution_id, line_number, number,
                 work_order_operation_id, work_center_id, started_at)
             SELECT header.id, 1, o.number, o.id, o.work_center_id, $3
             FROM header, work_order_operation o WHERE o.work_order_id = $1 AND o.line_number = $2",
        )
        .bind(order)
        .bind(line)
        .bind(now)
        .execute(self.pool)
        .await?;
        Ok(())
    }

    /// Open needs of an order: line number of the operation, input line, item, site and units.
    async fn open_parts(&self, order: Uuid) -> TestResult<Vec<(i32, Uuid, Uuid, Uuid, Decimal)>> {
        let rows = sqlx::query_as(
            "SELECT o.line_number, l.id, l.item_id, w.site_location_id,
                    open_part_need(l.expected_quantity, l.quantity_per_unit, l.scrap_allowance_rate,
                                   l.consumed_quantity, 1, y.whole_units, w.start_qty,
                                   (SELECT coalesce(sum(b.scrapped_quantity), 0) FROM work_order_operation b
                                    WHERE b.work_order_id = w.id AND b.line_number < o.line_number))
             FROM work_order w JOIN work_order_operation o ON o.work_order_id = w.id
             JOIN work_order_operation_line l ON l.work_order_operation_id = o.id
             JOIN item i ON i.id = l.item_id JOIN unit_of_measure_type y ON y.id = i.uom_type_id
             WHERE w.id = $1 AND l.consumed_quantity = 0 ORDER BY o.line_number, l.line_number",
        );
        Ok(rows.bind(order).fetch_all(self.pool).await?)
    }

    /// Posts lost units and compares the order and its open needs with the simulation.
    async fn scrap(&mut self, loss: &Loss, line: i32, now: DateTime<Utc>) -> TestResult {
        let order = self.jobs[&loss.job];
        let operation = sqlx::query_scalar(
            "SELECT id FROM work_order_operation WHERE work_order_id = $1 AND line_number = $2",
        )
        .bind(order)
        .bind(line)
        .fetch_one(self.pool)
        .await?;
        let request = PostScrap {
            work_order_id: order,
            operation_id: operation,
            quantity: loss.units,
            uom_id: self.uom,
            scrapped_at: now,
            consumptions: Vec::new(),
        };
        let outcome = post_scrap(self.pool, request).await?;
        assert_eq!(outcome.quantity, loss.quantity, "{loss:?}");
        assert_eq!(outcome.closed, loss.left.is_zero(), "{loss:?}");
        let parts = self.open_parts(order).await?;
        let parts = parts.into_iter().map(|(.., units)| units);
        assert_eq!(parts.collect::<Vec<_>>(), loss.needs, "{loss:?}");
        if outcome.closed {
            self.progress.finished.insert(format!("WO-{order}"));
        }
        Ok(())
    }

    /// Reports the end of an operation. The last one brings the goods into stock.
    async fn end(&mut self, order: Uuid, line: i32, now: DateTime<Utc>) -> TestResult {
        self.finish_operation(order, line, now).await?;
        // Units of the planned loss that nobody lost are good too.
        let done: Option<(Uuid, Uuid, Decimal)> = sqlx::query_as(
            "UPDATE work_order w SET built_quantity = start_qty - scrapped_quantity,
                    status_id = (SELECT id FROM work_order_status WHERE code = 'closed')
             WHERE w.id = $1 AND w.scrapped_quantity < w.start_qty AND NOT EXISTS (
                 SELECT FROM work_order_operation o JOIN work_order_operation_status s ON s.id = o.status_id
                 WHERE o.work_order_id = w.id AND s.open)
             RETURNING w.item_id, w.site_location_id, w.built_quantity",
        )
        .bind(order)
        .fetch_optional(self.pool)
        .await?;
        if let Some((item, site, quantity)) = done {
            self.add_stock(item, self.site(site), quantity).await?;
            self.progress.finished.insert(format!("WO-{order}"));
        }
        Ok(())
    }
    pub(super) async fn finish_operation(
        &self,
        order: Uuid,
        line: i32,
        now: DateTime<Utc>,
    ) -> TestResult {
        sqlx::query(
            "WITH done AS (
                 UPDATE production_execution_operation e
                 SET ended_at = $3, completed_quantity = o.quantity - (
                     SELECT coalesce(sum(b.scrapped_quantity), 0) FROM work_order_operation b
                     WHERE b.work_order_id = $1 AND b.line_number < $2)
                 FROM work_order_operation o
                 WHERE o.id = e.work_order_operation_id AND o.work_order_id = $1 AND o.line_number = $2
                 RETURNING e.production_execution_id
             )
             UPDATE production_execution SET ended_at = $3 WHERE id IN (SELECT * FROM done)",
        )
        .bind(order)
        .bind(line)
        .bind(now)
        .execute(self.pool)
        .await?;
        sqlx::query(
            "UPDATE work_order_operation SET status_id =
                 (SELECT id FROM work_order_operation_status WHERE code = 'closed')
             WHERE work_order_id = $1 AND line_number = $2",
        )
        .bind(order)
        .bind(line)
        .execute(self.pool)
        .await?;
        Ok(())
    }
}

// ---- The stored plan ----

/// One operation in a schedule.
#[derive(Debug, sqlx::FromRow)]
struct Operation {
    planned_order: Option<Uuid>,
    work_order: Option<Uuid>,
    line_number: i32,
    start_at: Option<DateTime<Utc>>,
    end_at: Option<DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct OrderRow {
    id: Uuid,
    item: String,
    site: String,
    order_type: String,
    source: String,
    quantity: Decimal,
    release_date: NaiveDate,
    receipt_date: NaiveDate,
    due_at: DateTime<Utc>,
    split_index: i32,
    parts: Vec<(String, Decimal)>,
    hours: Vec<(String, NaiveDate, i64)>,
}

impl OrderRow {
    fn view(self, prefix: &str) -> TestResult<OrderView> {
        let hours = self.hours.into_iter();
        Ok(OrderView {
            id: format!("{prefix}-{}", self.id),
            place: (self.item, self.site),
            order_type: match self.order_type.as_str() {
                "purchase" => OrderType::Purchase,
                "work" => OrderType::Work,
                "transfer" => OrderType::Transfer,
                other => return Err(format!("unknown order type {other}").into()),
            },
            source: self.source,
            quantity: self.quantity,
            release_date: self.release_date,
            receipt_date: self.receipt_date,
            due_at: self.due_at.naive_utc(),
            parts: self.parts.into_iter().collect(),
            hours: hours.map(|(center, day, s)| ((center, day), s)).collect(),
            split_index: u32::try_from(self.split_index)?,
            need_date: None,
            group_need: None,
            needed: Decimal::ZERO,
            needs: BTreeSet::new(),
            users: BTreeSet::new(),
            lot: 0,
        })
    }
}

#[derive(sqlx::FromRow)]
struct NeedRow {
    id: Uuid,
    item: String,
    site: String,
    need_date: NaiveDate,
    sale: Option<Uuid>,
    planned_order: Option<Uuid>,
    work_order: Option<Uuid>,
    transfer: Option<Uuid>,
}

impl Shop<'_> {
    /// Reads the rows of an MRP run for the check between two runs.
    ///
    /// The due times and the order of the waiting work come from the input of the scheduler.
    async fn view(&self, today: NaiveDate, mrp: Uuid) -> TestResult<PlanView> {
        let planned: Vec<OrderRow> = sqlx::query_as(
            "SELECT p.id, i.number AS item, l.number AS site, p.order_type,
                    p.item_source_id::text AS source, p.quantity, p.release_date, p.receipt_date,
                    p.receipt_date::timestamp AT TIME ZONE 'UTC' AS due_at, p.split_index,
                    ARRAY(SELECT (c.number || '@' || cl.number, sum(r.required_qty)::numeric)
                          FROM mrp_requirement r JOIN item c ON c.id = r.item_id
                          JOIN location cl ON cl.id = r.site_location_id
                          WHERE r.mrp_run_id = $1 AND r.demand_planned_order_id = p.id
                            AND p.order_type = 'work'
                          GROUP BY c.number, cl.number) AS parts,
                    ARRAY(SELECT (w.number, h.load_date, sum(h.load_s)::bigint)
                          FROM mrp_planned_order_load h JOIN work_center w ON w.id = h.work_center_id
                          WHERE h.mrp_run_id = $1 AND h.planned_order_id = p.id
                          GROUP BY w.number, h.load_date) AS hours
             FROM mrp_planned_order p JOIN item i ON i.id = p.item_id
             JOIN location l ON l.id = p.site_location_id
             WHERE p.mrp_run_id = $1 ORDER BY p.id",
        )
        .bind(mrp)
        .fetch_all(self.pool)
        .await?;
        let planned = planned.into_iter().map(|row| row.view("PLAN"));
        let mut planned = planned.collect::<TestResult<Vec<_>>>()?;
        let options = self.schedule_options(today, mrp);
        let work = wamn_sched::extract(self.pool, &options).await?.snapshot;
        // First the work that the scheduler places first.
        let mut work: Vec<_> = work
            .orders
            .into_iter()
            .map(|order| {
                let id = match &order.order_ref {
                    OrderRef::PlannedOrder(id) => format!("PLAN-{}", id.0),
                    OrderRef::WorkOrder(id) => format!("WO-{}", id.0),
                    OrderRef::FirmPlannedOrder(id) => format!("FIRM-{}", id.0),
                };
                (order.due_at, order.durable_key, id)
            })
            .collect();
        work.sort();
        for order in &mut planned {
            if let Some((due, ..)) = work.iter().find(|(.., id)| *id == order.id) {
                order.due_at = (at(today) + TimeDelta::seconds(due.0)).naive_utc();
            }
        }
        let needs: Vec<NeedRow> = sqlx::query_as(
            "SELECT r.id, i.number AS item, l.number AS site, r.need_date,
                    r.demand_sales_order_line_id AS sale, r.demand_planned_order_id AS planned_order,
                    o.work_order_id AS work_order, t.transfer_order_id AS transfer
             FROM mrp_requirement r JOIN item i ON i.id = r.item_id
             JOIN location l ON l.id = r.site_location_id
             LEFT JOIN work_order_operation_line w ON w.id = r.demand_work_order_operation_line_id
             LEFT JOIN work_order_operation o ON o.id = w.work_order_operation_id
             LEFT JOIN transfer_order_line t ON t.id = r.demand_transfer_order_line_id
             WHERE r.mrp_run_id = $1 ORDER BY r.id",
        )
        .bind(mrp)
        .fetch_all(self.pool)
        .await?;
        let needs = needs.into_iter().map(|row| {
            let place: Place = (row.item, row.site);
            let user = match (row.sale, row.planned_order, row.work_order, row.transfer) {
                (Some(sale), ..) => User::Sale(self.sales[&sale.to_string()].clone()),
                (_, Some(order), ..) => User::Order(format!("PLAN-{order}")),
                (_, _, Some(order), _) => User::Order(format!("WO-{order}")),
                (.., Some(order)) => User::Order(format!("TO-{order}")),
                _ => return Err(format!("need {} has no user", row.id).into()),
            };
            Ok(NeedView {
                id: row.id.to_string(),
                place,
                need_date: row.need_date,
                user,
            })
        });
        let needs = needs.collect::<TestResult<Vec<_>>>()?;
        let pegs: Vec<(Uuid, Option<String>, Decimal)> = sqlx::query_as(
            "SELECT p.requirement_id,
                    coalesce('PLAN-' || s.planned_order_id, 'WO-' || s.work_order_id,
                             'PO-' || l.purchase_order_id, 'TO-' || t.transfer_order_id), p.pegged_qty
             FROM mrp_pegging p JOIN mrp_supply s ON s.id = p.supply_id AND s.mrp_run_id = p.mrp_run_id
             LEFT JOIN purchase_order_line l ON l.id = s.purchase_order_line_id
             LEFT JOIN transfer_order_line t ON t.id = s.transfer_order_line_id
             WHERE p.mrp_run_id = $1 ORDER BY p.id",
        )
        .bind(mrp)
        .fetch_all(self.pool)
        .await?;
        let pegs: Vec<_> = pegs
            .into_iter()
            .filter_map(|(need, order, quantity)| {
                Some(PegView {
                    need: need.to_string(),
                    order: order?,
                    quantity,
                })
            })
            .collect();
        let hours: Vec<(String, NaiveDate, i64)> = sqlx::query_as(
            "SELECT w.number, h.load_date, h.existing_s FROM mrp_capacity_load h
             JOIN work_center w ON w.id = h.work_center_id WHERE h.mrp_run_id = $1 AND h.existing_s > 0",
        )
        .bind(mrp)
        .fetch_all(self.pool)
        .await?;
        let hours: Hours = hours
            .into_iter()
            .map(|(center, day, seconds)| ((center, day), seconds))
            .collect();
        // Work without a report from the shop floor.
        let started: Vec<String> = sqlx::query_scalar(
            "SELECT DISTINCT 'WO-' || o.work_order_id FROM production_execution_operation e
             JOIN work_order_operation o ON o.id = e.work_order_operation_id",
        )
        .fetch_all(self.pool)
        .await?;
        let waiting = work.into_iter().map(|(.., id)| id);
        let waiting = waiting.filter(|id| !started.contains(id)).collect();
        let released = self.released().await?;
        Ok(PlanView::new(
            today,
            (planned, released),
            &needs,
            &pegs,
            waiting,
            hours,
        ))
    }

    async fn released(&self) -> TestResult<Vec<OrderView>> {
        let work: Vec<OrderRow> = sqlx::query_as(
            "SELECT w.id, i.number AS item, l.number AS site, 'work' AS order_type,
                    coalesce(f.item_source_id::text, '') AS source, w.quantity,
                    w.planned_start_at::date AS release_date, w.planned_end_at::date AS receipt_date,
                    w.required_completion_at AS due_at, 0 AS split_index,
                    ARRAY(SELECT (c.number || '@' || l.number, sum(p.expected_quantity)::numeric)
                          FROM work_order_operation_line p JOIN item c ON c.id = p.item_id
                          JOIN work_order_operation o ON o.id = p.work_order_operation_id
                          WHERE o.work_order_id = w.id GROUP BY c.number) AS parts,
                    '{}'::record[] AS hours
             FROM work_order w JOIN work_order_status s ON s.id = w.status_id AND s.open
             JOIN item i ON i.id = w.item_id JOIN location l ON l.id = w.site_location_id
             LEFT JOIN mrp_firm_planned_order f ON f.converted_work_order_id = w.id ORDER BY w.id",
        )
        .fetch_all(self.pool)
        .await?;
        let purchases: Vec<OrderRow> = sqlx::query_as(
            "SELECT p.id, i.number AS item, l.number AS site, 'purchase' AS order_type,
                    coalesce(f.item_source_id::text, '') AS source, o.ordered_quantity AS quantity,
                    p.issued_at::date AS release_date, o.promised_at::date AS receipt_date,
                    o.promised_at AS due_at, 0 AS split_index, '{}'::record[] AS parts, '{}'::record[] AS hours
             FROM purchase_order p JOIN purchase_order_line o ON o.purchase_order_id = p.id
             JOIN item i ON i.id = o.item_id JOIN location l ON l.id = p.site_location_id
             LEFT JOIN mrp_firm_planned_order f ON f.converted_purchase_order_id = p.id
             WHERE o.received_quantity = 0 ORDER BY p.id",
        )
        .fetch_all(self.pool)
        .await?;
        let transfers: Vec<OrderRow> = sqlx::query_as(
            "SELECT t.id, i.number AS item, l.number AS site, 'transfer' AS order_type,
                    coalesce(f.item_source_id::text, '') AS source, o.quantity,
                    t.dispatch_at::date AS release_date, t.delivery_at::date AS receipt_date,
                    t.delivery_at AS due_at, 0 AS split_index, '{}'::record[] AS parts, '{}'::record[] AS hours
             FROM transfer_order t JOIN transfer_order_line o ON o.transfer_order_id = t.id
             JOIN item i ON i.id = o.item_id JOIN location l ON l.id = t.dst_site_location_id
             LEFT JOIN mrp_firm_planned_order f ON f.converted_transfer_order_id = t.id
             WHERE o.received_quantity = 0 ORDER BY t.id",
        )
        .fetch_all(self.pool)
        .await?;
        let work = work.into_iter().map(|row| row.view("WO"));
        let purchases = purchases.into_iter().map(|row| row.view("PO"));
        let transfers = transfers.into_iter().map(|row| row.view("TO"));
        work.chain(purchases).chain(transfers).collect()
    }
}
