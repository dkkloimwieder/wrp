//! Plants of `sim_core::fixture::plant` in a database, and a shop that does what the schedule says.
//!
//! The rows have the identifiers of the description, so the start data of both sides can be
//! equal. The shop runs MRP and the scheduler with the commands of the real system. Then it
//! reports the purchases, the work and the shipments of one day on time.
#![expect(clippy::expect_used, reason = "a failed step stops the test")]

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, Days, NaiveDate, NaiveTime, Utc};
use mrp_core::OrderType;
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{CapacityMode, Direction, MaterialConstraintMode, PriorityPolicy};
use sim_core::fixture::changes::{
    Day, Hours, NeedView, OrderView, PegView, Place, PlanView, Progress, User,
};
use sim_core::fixture::date;
use sim_core::fixture::plant::{PlantSpec, Row, Supply, id, part_of, sales_order_number};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::ops::{ReceivePoLine, receive_po_line};

pub type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn key(row: Row, position: usize) -> Uuid {
    Uuid::parse_str(&id(row, position)).expect("the description has valid identifiers")
}

fn at(day: NaiveDate) -> DateTime<Utc> {
    day.and_time(NaiveTime::MIN).and_utc()
}

fn units(value: u32) -> Decimal {
    value.into()
}

/// A plant in a database.
pub struct Shop<'a> {
    pool: &'a PgPool,
    plant: &'a PlantSpec,
    uom: Uuid,
    /// Stock location of each site.
    bins: Vec<Uuid>,
    sales: BTreeMap<String, String>,
    progress: Progress,
    /// Time of the shipment of each sale.
    pub shipped: BTreeMap<usize, DateTime<Utc>>,
}

/// One operation in a schedule.
#[derive(Debug, sqlx::FromRow)]
struct Work {
    planned_order: Option<Uuid>,
    work_order: Option<Uuid>,
    line_number: i32,
    start_at: Option<DateTime<Utc>>,
    end_at: Option<DateTime<Utc>>,
}

impl<'a> Shop<'a> {
    /// Fills an empty database with the plant. The planning time zone is UTC.
    pub async fn new(pool: &'a PgPool, plant: &'a PlantSpec) -> TestResult<Self> {
        let mut shop = Self {
            pool,
            plant,
            uom: Uuid::now_v7(),
            bins: Vec::new(),
            sales: plant.sale_names(),
            progress: Progress::default(),
            shipped: BTreeMap::new(),
        };
        shop.partners().await?;
        shop.sites().await?;
        shop.stations().await?;
        shop.items().await?;
        shop.routes().await?;
        shop.sales_orders().await?;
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
                 INSERT INTO unit_of_measure_type (code, name) VALUES ('units', 'Units') RETURNING id
             )
             INSERT INTO unit_of_measure (id, uom_type_id, code, name, base, conversion_rate)
             SELECT $1, id, 'each', 'Each', true, 1 FROM family",
        )
        .bind(self.uom)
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
                "INSERT INTO item_planning_policy (item_id, site_location_id, planning_method)
                 VALUES ($1, $2, 'mrp')",
            )
            .bind(item)
            .bind(key(Row::Site, good.site))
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
                     order_multiple, standard_lot_qty)
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $10, $11)",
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
                     quantity_per_unit, uom_id, type_id, status_id, requirement_id)
                 SELECT $1, $2, $3, $4, $5, $6, $7,
                        (SELECT id FROM bom_operation_line_type WHERE code = 'input'), id,
                        (SELECT id FROM operation_requirement WHERE code = 'material')
                 FROM bom_operation_line_status WHERE code = 'active'",
            )
            .bind(key(Row::Line, part_of(n, row)))
            .bind(key(Row::Operation, part_of(n, part.step)))
            .bind(i32::try_from(row + 1)?)
            .bind(self.plant.line_number(n, row, part))
            .bind(key(Row::Item, self.plant.item(&part.item)))
            .bind(units(part.quantity))
            .bind(self.uom)
            .execute(self.pool)
            .await?;
        }
        Ok(())
    }

    async fn sales_orders(&self) -> TestResult {
        for (n, sale) in self.plant.sales.iter().enumerate() {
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

    /// Runs one day: receipts, MRP, the schedule and then the work on time.
    pub async fn day(&mut self, today: NaiveDate) -> TestResult<Day> {
        self.receive(today).await?;
        let (mrp, schedule) = self.plan(today).await?;
        let day = Day {
            view: self.view(today, mrp, schedule).await?,
            progress: std::mem::take(&mut self.progress),
        };
        let purchases: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order
             WHERE mrp_run_id = $1 AND order_type = 'purchase' AND release_date = $2 ORDER BY id",
        )
        .bind(mrp)
        .bind(today)
        .fetch_all(self.pool)
        .await?;
        for lot in purchases {
            self.convert(lot, "PO").await?;
        }
        self.ship(at(today)).await?;
        self.work(today, schedule).await?;
        Ok(day)
    }

    async fn plan(&self, today: NaiveDate) -> TestResult<(Uuid, Uuid)> {
        // MRP takes the capacity and the grouping from the system settings.
        let options = wamn_mrp::RunOptions {
            extract: wamn_mrp::ExtractOptions {
                display_horizon_days: self.plant.days,
                ..wamn_mrp::ExtractOptions::new(at(today))
            },
            run_type: wamn_mrp::RunType::Authoritative,
            snapshot_uri: None,
        };
        let mrp = wamn_mrp::run(self.pool, &options).await?.run_id;
        let options = wamn_sched::RunOptions {
            extract: wamn_sched::ExtractOptions {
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
            },
            run_type: wamn_sched::RunType::Authoritative,
        };
        let schedule = wamn_sched::run(self.pool, &options).await?.run_id;
        Ok((mrp, schedule))
    }

    /// Makes a planned order real and returns the identifier of the order.
    async fn convert(&mut self, lot: Uuid, prefix: &str) -> TestResult<Uuid> {
        let firm = wamn_mrp::firm_planned_order(self.pool, lot).await?;
        let order = wamn_mrp::convert_firm_planned_order(self.pool, firm.id).await?;
        self.progress.released.insert(
            format!("PLAN-{lot}"),
            format!("{prefix}-{}", order.order_id),
        );
        Ok(order.order_id)
    }

    async fn receive(&mut self, today: NaiveDate) -> TestResult {
        let rows: Vec<(Uuid, Uuid, Uuid, Decimal)> = sqlx::query_as(
            "SELECT l.id, p.id, p.site_location_id, l.ordered_quantity
             FROM purchase_order_line l JOIN purchase_order p ON p.id = l.purchase_order_id
             WHERE l.received_quantity = 0 AND l.promised_at <= $1 ORDER BY l.id",
        )
        .bind(at(today))
        .fetch_all(self.pool)
        .await?;
        for (line, order, site, quantity) in rows {
            let receipt = ReceivePoLine {
                line_id: line,
                release_id: None,
                quantity,
                uom_id: self.uom,
                location_id: self.bins[self.site(site)],
                inspection: false,
                receipt_at: at(today),
            };
            receive_po_line(self.pool, receipt).await?;
            self.progress.finished.insert(format!("PO-{order}"));
        }
        Ok(())
    }

    /// Ships every due sale that the stock covers completely, the oldest need first.
    async fn ship(&mut self, now: DateTime<Utc>) -> TestResult {
        let mut due: Vec<_> = self.plant.sales.iter().enumerate().collect();
        due.retain(|(n, sale)| at(date(sale.day)) <= now && !self.shipped.contains_key(n));
        due.sort_by_key(|(n, sale)| (sale.day, *n));
        for (n, sale) in due {
            let good = &self.plant.goods[sale.good];
            let item = key(Row::Item, self.plant.item(&good.item));
            if self
                .take_stock(item, good.site, units(sale.quantity))
                .await?
            {
                sqlx::query("UPDATE sales_order_line SET fulfilled_quantity = ordered_quantity WHERE id = $1")
                    .bind(key(Row::SalesLine, n))
                    .execute(self.pool)
                    .await?;
                self.shipped.insert(n, now);
            }
        }
        Ok(())
    }

    /// Starts and ends the operations that the schedule has for this day.
    async fn work(&mut self, today: NaiveDate, schedule: Uuid) -> TestResult {
        let tomorrow = at(today + Days::new(1));
        let rows: Vec<Work> = sqlx::query_as(
            "SELECT o.planned_order_id AS planned_order, o.work_order_id AS work_order, s.line_number,
                    s.scheduled_start_at AS start_at, s.scheduled_end_at AS end_at
             FROM sched_operation_schedule s JOIN sched_order o ON o.id = s.sched_order_id
             WHERE s.sched_run_id = $1 AND s.scheduled_start_at < $2 ORDER BY o.durable_key, s.line_number",
        )
        .bind(schedule)
        .bind(tomorrow)
        .fetch_all(self.pool)
        .await?;
        // At one instant, all work ends before other work starts.
        let mut events = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let (Some(start), Some(end)) = (row.start_at, row.end_at) else {
                return Err(format!("no time for {row:?}").into());
            };
            if end > tomorrow {
                return Err(format!("work over midnight is not supported: {row:?}").into());
            }
            events.extend([(start, true, index), (end, false, index)]);
        }
        events.sort_unstable_by_key(|(time, starts, index)| (*time, *starts, *index));
        let mut orders = BTreeMap::new();
        for (now, starts, index) in events {
            let row = &rows[index];
            if !starts {
                self.end(
                    orders[&row.planned_order.or(row.work_order)],
                    row.line_number,
                    now,
                )
                .await?;
                self.ship(now).await?;
                continue;
            }
            let order = match (row.planned_order, row.work_order) {
                (Some(lot), _) => match orders.get(&Some(lot)) {
                    Some(order) => *order,
                    None => self.convert(lot, "WO").await?,
                },
                (None, Some(order)) => order,
                (None, None) => return Err("the schedule has a firm planned order".into()),
            };
            orders.insert(row.planned_order.or(row.work_order), order);
            self.start(order, row.line_number, now).await?;
        }
        Ok(())
    }

    /// Reports the start of an operation, which takes its parts.
    async fn start(&self, order: Uuid, line: i32, now: DateTime<Utc>) -> TestResult {
        let parts: Vec<(Uuid, Uuid, Uuid, Decimal)> = sqlx::query_as(
            "SELECT l.id, l.item_id, w.site_location_id, l.expected_quantity
             FROM work_order_operation_line l JOIN work_order_operation o ON o.id = l.work_order_operation_id
             JOIN work_order w ON w.id = o.work_order_id
             WHERE w.id = $1 AND o.line_number = $2 ORDER BY l.line_number",
        )
        .bind(order)
        .bind(line)
        .fetch_all(self.pool)
        .await?;
        for (part, item, site, quantity) in parts {
            if !self.take_stock(item, self.site(site), quantity).await? {
                return Err(format!("order {order} starts at {now} without its parts").into());
            }
            sqlx::query("UPDATE work_order_operation_line SET consumed_quantity = expected_quantity WHERE id = $1")
                .bind(part)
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

    /// Reports the end of an operation. The last one brings the goods into stock.
    async fn end(&mut self, order: Uuid, line: i32, now: DateTime<Utc>) -> TestResult {
        sqlx::query(
            "WITH done AS (
                 UPDATE production_execution_operation e SET ended_at = $3, completed_quantity = o.quantity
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
        let done: Option<(Uuid, Uuid, Decimal)> = sqlx::query_as(
            "UPDATE work_order w SET built_quantity = quantity,
                    status_id = (SELECT id FROM work_order_status WHERE code = 'closed')
             WHERE w.id = $1 AND NOT EXISTS (
                 SELECT FROM work_order_operation o JOIN work_order_operation_status s ON s.id = o.status_id
                 WHERE o.work_order_id = w.id AND s.open)
             RETURNING w.item_id, w.site_location_id, w.quantity",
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
}

// ---- The stored plan ----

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
}

impl Shop<'_> {
    /// Reads the rows of an MRP run and its schedule for the check between two runs.
    async fn view(&self, today: NaiveDate, mrp: Uuid, schedule: Uuid) -> TestResult<PlanView> {
        let planned: Vec<OrderRow> = sqlx::query_as(
            "SELECT p.id, i.number AS item, l.number AS site, p.order_type,
                    p.item_source_id::text AS source, p.quantity, p.release_date, p.receipt_date,
                    coalesce(o.due_at, p.receipt_date::timestamp AT TIME ZONE 'UTC') AS due_at, p.split_index,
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
             LEFT JOIN sched_order o ON o.planned_order_id = p.id AND o.sched_run_id = $2
             WHERE p.mrp_run_id = $1 ORDER BY p.id",
        )
        .bind(mrp)
        .bind(schedule)
        .fetch_all(self.pool)
        .await?;
        let planned = planned.into_iter().map(|row| row.view("PLAN"));
        let planned = planned.collect::<TestResult<Vec<_>>>()?;
        let needs: Vec<NeedRow> = sqlx::query_as(
            "SELECT r.id, i.number AS item, l.number AS site, r.need_date,
                    r.demand_sales_order_line_id AS sale, r.demand_planned_order_id AS planned_order,
                    o.work_order_id AS work_order
             FROM mrp_requirement r JOIN item i ON i.id = r.item_id
             JOIN location l ON l.id = r.site_location_id
             LEFT JOIN work_order_operation_line w ON w.id = r.demand_work_order_operation_line_id
             LEFT JOIN work_order_operation o ON o.id = w.work_order_operation_id
             WHERE r.mrp_run_id = $1 ORDER BY r.id",
        )
        .bind(mrp)
        .fetch_all(self.pool)
        .await?;
        let needs = needs.into_iter().map(|row| {
            let place: Place = (row.item, row.site);
            let user = match (row.sale, row.planned_order, row.work_order) {
                (Some(sale), ..) => User::Sale(self.sales[&sale.to_string()].clone()),
                (_, Some(order), _) => User::Order(format!("PLAN-{order}")),
                (.., Some(order)) => User::Order(format!("WO-{order}")),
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
                             'PO-' || l.purchase_order_id), p.pegged_qty
             FROM mrp_pegging p JOIN mrp_supply s ON s.id = p.supply_id AND s.mrp_run_id = p.mrp_run_id
             LEFT JOIN purchase_order_line l ON l.id = s.purchase_order_line_id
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
        // Work without a report from the shop floor, in the order of the scheduler.
        let waiting: Vec<String> = sqlx::query_scalar(
            "SELECT coalesce('PLAN-' || o.planned_order_id, 'WO-' || o.work_order_id) FROM sched_order o
             WHERE o.sched_run_id = $1 AND NOT EXISTS (
                 SELECT FROM production_execution_operation e
                 JOIN work_order_operation w ON w.id = e.work_order_operation_id
                 WHERE w.work_order_id = o.work_order_id)
             ORDER BY o.due_at, o.durable_key COLLATE \"C\"",
        )
        .bind(schedule)
        .fetch_all(self.pool)
        .await?;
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
        let work = work.into_iter().map(|row| row.view("WO"));
        let purchases = purchases.into_iter().map(|row| row.view("PO"));
        work.chain(purchases).collect()
    }
}
