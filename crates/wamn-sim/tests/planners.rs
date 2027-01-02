//! The planner of the simulation against MRP and scheduling runs on the same database.

#![expect(clippy::expect_used, reason = "a failed step stops the test")]

#[path = "common/factory.rs"]
mod factory;

use std::cell::RefCell;
use std::collections::BTreeMap;

use chrono::NaiveDate;
use factory::{Factory, TestResult, midnight, settings};
use mrp_core::fixture::day;
use mrp_core::{CompactPlanningResult, OrderType, PlanningSnapshot};
use rust_decimal::Decimal;
use sched_core::material::MaterialScope;
use sched_core::{
    CapacityMode, Direction, LoadTarget, MaterialConstraintMode, PriorityPolicy, SchedTime,
    SchedulingResult, SchedulingSnapshot,
};
use sim_core::SimError;
use sim_core::assign::NewPlan;
use sim_core::engine::Planner;
use sim_core::fixture;
use sim_core::ids::{NeedKey, PegSupply, PurchaseId, SupplyKey, WorkRef};
use sim_core::input::{Case, StartData};
use sim_core::planner::{PlanWatch, PolicyPlanner, Stage};
use sim_core::settings::{
    ByGroup, Change, CombineDays, Condition, ItemSettings, PlanningChoice, Policy, PriorityRule,
    Range, RunSettings,
};
use sim_core::world::{QueuedOperation, World};
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::start_data;

/// Rows of a plan and of its schedule as text, without identifiers of a run.
#[derive(Debug, Default, PartialEq, Eq)]
struct Rows {
    orders: Vec<String>,
    needs: Vec<String>,
    pegs: Vec<String>,
    operations: Vec<String>,
    bookings: Vec<String>,
    transfers: Vec<String>,
    messages: Vec<String>,
}

fn optional<T: ToString>(value: Option<T>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| value.to_string())
}

fn number(value: Decimal) -> String {
    value.normalize().to_string()
}

/// Writes the name of an enum variant in lower case with underscores.
fn code(value: &impl std::fmt::Debug) -> String {
    let mut text = String::new();
    for (index, letter) in format!("{value:?}").chars().enumerate() {
        if letter.is_uppercase() && index > 0 {
            text.push('_');
        }
        text.extend(letter.to_lowercase());
    }
    text
}

fn seconds(at: Option<SchedTime>) -> String {
    optional(at.map(|at| at.0))
}

/// Collects the rows of one plan of the simulation.
struct Collector {
    purchases: Vec<String>,
    rows: RefCell<Rows>,
    schedule: RefCell<Option<SchedulingSnapshot>>,
}

impl Collector {
    fn new(data: &StartData, policy: usize) -> Self {
        let mut purchases: Vec<_> = data.bases[data.cases[policy].base]
            .opening
            .purchases
            .iter()
            .map(|row| row.durable_key.clone())
            .collect();
        purchases.sort();
        Self {
            purchases,
            rows: RefCell::default(),
            schedule: RefCell::default(),
        }
    }

    fn plan(&self, result: &CompactPlanningResult<'_>) {
        let mut rows = self.rows.borrow_mut();
        for order in result.planned_orders() {
            let order_type = code(&order.order_type);
            rows.orders.push(format!(
                "{} {} {} {} {} {order_type} {} {} {} {} {} {} {}",
                order.id.0,
                order.node.item_id.0,
                order.node.site_location_id.0,
                order.node.demand_pool_id.0,
                order.item_source_id.0,
                number(order.start_qty),
                number(order.quantity),
                order.split_index,
                order.release_date,
                order.receipt_date,
                order.available_date,
                optional(order.projected_available_date),
            ));
        }
        for need in result.requirements() {
            rows.needs.push(format!(
                "{} {} {} {} {} {} {} {}",
                need.id.0,
                need.node.item_id.0,
                need.node.site_location_id.0,
                need.need_date,
                number(need.required_qty),
                number(need.uncovered_qty),
                optional(need.projected_coverage_date),
                optional(need.parent_requirement_id.map(|id| id.0)),
            ));
        }
        for peg in result.peggings() {
            let supply = match PegSupply::from_ref(&peg.supply).expect("a known supply") {
                PegSupply::Stock => "inventory".to_owned(),
                PegSupply::Order(SupplyKey::Planned(id)) => format!("planned {}", id.0),
                PegSupply::Order(SupplyKey::Purchase(id)) => {
                    let index = usize::try_from(id.0).expect("a small number") - 1;
                    self.purchases[index].clone()
                }
                PegSupply::Order(SupplyKey::Job(_)) => "work_order".into(),
                PegSupply::Order(SupplyKey::Transfer(_)) => "transfer_in_transit".into(),
            };
            rows.pegs.push(format!(
                "{} {supply} {} {} {}",
                peg.requirement_id.0,
                number(peg.pegged_qty),
                optional(peg.effective_avail_date),
                peg.supply_uncertain,
            ));
        }
    }

    fn schedule(&self, result: &SchedulingResult) {
        let snapshot = self.schedule.borrow();
        let snapshot = snapshot.as_ref().expect("the input comes first");
        let mut rows = self.rows.borrow_mut();
        let mut lines = BTreeMap::new();
        for order in &snapshot.orders {
            for step in &order.operations {
                let key = (order.order_ref.clone(), step.op_id.clone());
                lines.insert(key, (order.durable_key.clone(), step.line_number));
            }
        }
        let place = |key: &sched_core::OpKey| {
            let (order, line) = &lines[&(key.order_ref.clone(), key.op_id.clone())];
            format!("{order} {line}")
        };
        for row in &result.operations {
            rows.operations.push(format!(
                "{} {} {} {} {} {} {} {}",
                place(&row.op_key),
                seconds(row.scheduled_start_at),
                seconds(row.scheduled_end_at),
                row.setup_s,
                row.run_s,
                row.late_s,
                code(&row.status),
                optional(row.status_reason.as_ref().map(code)),
            ));
        }
        for row in &result.bookings {
            let LoadTarget::Resource(station) = &row.target else {
                unreachable!("finite schedules book stations")
            };
            rows.bookings.push(format!(
                "{} {} {} {} {}",
                place(&row.op_key),
                station.0,
                code(&row.phase),
                row.start_at.0,
                row.end_at.0,
            ));
        }
        let transfers = snapshot.transfers.iter();
        let transfers: BTreeMap<_, _> = transfers
            .map(|row| (row.transfer_ref.clone(), row.durable_key.clone()))
            .collect();
        for row in &result.transfers {
            rows.transfers.push(format!(
                "{} {} {} {} {} {}",
                transfers[&row.transfer_ref],
                seconds(row.dispatch_at),
                seconds(row.arrival_at),
                row.late_s,
                code(&row.status),
                optional(row.status_reason.as_ref().map(code)),
            ));
        }
        for row in &result.exceptions {
            let place = match (&row.op_key, &row.transfer_ref) {
                (Some(key), _) => place(key),
                (None, Some(id)) => transfers[id].clone(),
                (None, None) => "-".to_owned(),
            };
            rows.messages
                .push(format!("{} {place}", code(&row.exception_type)));
        }
    }

    fn rows(&self) -> Rows {
        let mut rows = self.rows.take();
        for list in [
            &mut rows.orders,
            &mut rows.needs,
            &mut rows.pegs,
            &mut rows.operations,
            &mut rows.bookings,
            &mut rows.transfers,
            &mut rows.messages,
        ] {
            list.sort();
        }
        rows
    }
}

impl PlanWatch for &Collector {
    fn stage(&self, _: NaiveDate, stage: Stage<'_>) {
        match stage {
            Stage::MrpInput | Stage::Mrp(_) | Stage::ScheduleInput => {}
            Stage::Plan(result) => self.plan(result),
            Stage::Schedule(input) => *self.schedule.borrow_mut() = Some(input.clone()),
            Stage::Factory(result) => self.schedule(result),
        }
    }
}

fn mrp_options(policy: &Policy, at: chrono::DateTime<chrono::Utc>) -> wamn_mrp::RunOptions {
    wamn_mrp::RunOptions {
        extract: wamn_mrp::ExtractOptions {
            display_horizon_days: policy.display_horizon_days,
            plan_capacity: policy.plan_capacity,
            capacity_buffer_days: policy.capacity_buffer_days,
            combine_days: policy.combine_days.map(|combine| match combine {
                CombineDays::Item => wamn_mrp::CombineDays::Item,
                CombineDays::Days(days) => wamn_mrp::CombineDays::Days(days),
            }),
            ..wamn_mrp::ExtractOptions::new(at)
        },
        run_type: wamn_mrp::RunType::Authoritative,
        snapshot_uri: None,
    }
}

fn schedule_options(
    policy: &Policy,
    at: chrono::DateTime<chrono::Utc>,
    mrp_run: Uuid,
) -> wamn_sched::ExtractOptions {
    wamn_sched::ExtractOptions {
        snapshot_at: at,
        horizon_end_at: at + chrono::Duration::days(policy.display_horizon_days.into()),
        capacity_mode: CapacityMode::Finite,
        direction: Direction::Forward,
        material_mode: MaterialConstraintMode::On,
        supply_links: Some(policy.supply_links),
        material_scope: policy.material_scope,
        max_days_early: policy.max_days_early,
        priority_policy: PriorityPolicy::from(policy.priority_policy),
        fail_fast: true,
        mrp_run_id: Some(mrp_run),
    }
}

async fn texts(pool: &PgPool, sql: &'static str, run: Uuid) -> sqlx::Result<Vec<String>> {
    let mut rows: Vec<String> = sqlx::query_scalar(sql).bind(run).fetch_all(pool).await?;
    rows.sort();
    Ok(rows)
}

/// Runs MRP and the scheduler on the database and reads the stored rows.
async fn stored(pool: &PgPool, policy: &Policy, date: NaiveDate) -> TestResult<Rows> {
    let at = midnight(pool, date).await?;
    let mrp = wamn_mrp::run(pool, &mrp_options(policy, at)).await?.run_id;
    let options = wamn_sched::RunOptions {
        extract: schedule_options(policy, at, mrp),
        run_type: wamn_sched::RunType::Simulation,
    };
    let schedule = wamn_sched::run(pool, &options).await?.run_id;
    Ok(Rows {
        orders: texts(
            pool,
            "SELECT concat_ws(' ', row_number() OVER (ORDER BY id), item_id, site_location_id,
                    demand_pool_id, item_source_id, order_type, trim_scale(start_qty), trim_scale(quantity),
                    split_index, release_date, receipt_date, available_date,
                    coalesce(projected_available_date::text, '-'))
             FROM mrp_planned_order WHERE mrp_run_id = $1",
            mrp,
        )
        .await?,
        needs: texts(
            pool,
            "WITH needs AS (
                 SELECT row_number() OVER (ORDER BY id) AS n, * FROM mrp_requirement WHERE mrp_run_id = $1
             )
             SELECT concat_ws(' ', r.n, r.item_id, r.site_location_id, r.need_date, trim_scale(r.required_qty),
                    trim_scale(r.uncovered_qty), coalesce(r.projected_coverage_date::text, '-'),
                    coalesce(p.n::text, '-'))
             FROM needs r LEFT JOIN needs p ON p.id = r.parent_requirement_id",
            mrp,
        )
        .await?,
        pegs: texts(
            pool,
            "WITH needs AS (
                 SELECT row_number() OVER (ORDER BY id) AS n, id FROM mrp_requirement WHERE mrp_run_id = $1
             ), orders AS (
                 SELECT row_number() OVER (ORDER BY id) AS n, id FROM mrp_planned_order WHERE mrp_run_id = $1
             )
             SELECT concat_ws(' ', r.n,
                    CASE WHEN o.id IS NOT NULL THEN 'planned ' || o.n
                         WHEN l.id IS NOT NULL
                         THEN 'order:' || l.purchase_order_id || '/' || lpad(l.line_number::text, 10, '0')
                         ELSE s.supply_type END,
                    trim_scale(p.pegged_qty), coalesce(p.effective_avail_date::text, '-'), p.supply_uncertain)
             FROM mrp_pegging p JOIN needs r ON r.id = p.requirement_id
             JOIN mrp_supply s ON s.id = p.supply_id
             LEFT JOIN orders o ON o.id = s.planned_order_id
             LEFT JOIN purchase_order_line l ON l.id = s.purchase_order_line_id
             WHERE p.mrp_run_id = $1",
            mrp,
        )
        .await?
        .into_iter()
        .map(|row| match row.strip_suffix(" t") {
            Some(start) => format!("{start} true"),
            None => row.strip_suffix(" f").map_or(row.clone(), |start| format!("{start} false")),
        })
        .collect(),
        operations: texts(
            pool,
            "SELECT concat_ws(' ', o.durable_key, s.line_number,
                    coalesce(extract(epoch FROM s.scheduled_start_at - r.snapshot_at)::bigint::text, '-'),
                    coalesce(extract(epoch FROM s.scheduled_end_at - r.snapshot_at)::bigint::text, '-'),
                    s.setup_s, s.run_s, s.late_s, s.status, coalesce(s.status_reason, '-'))
             FROM sched_operation_schedule s JOIN sched_order o ON o.id = s.sched_order_id
             JOIN sched_run r ON r.id = s.sched_run_id WHERE s.sched_run_id = $1",
            schedule,
        )
        .await?,
        bookings: texts(
            pool,
            "SELECT concat_ws(' ', o.durable_key, s.line_number, b.resource_id, b.phase,
                    extract(epoch FROM b.segment_start_at - r.snapshot_at)::bigint,
                    extract(epoch FROM b.segment_end_at - r.snapshot_at)::bigint)
             FROM sched_resource_booking b JOIN sched_operation_schedule s ON s.id = b.operation_schedule_id
             JOIN sched_order o ON o.id = s.sched_order_id
             JOIN sched_run r ON r.id = s.sched_run_id WHERE s.sched_run_id = $1",
            schedule,
        )
        .await?,
        transfers: texts(
            pool,
            "SELECT concat_ws(' ', t.durable_key,
                    coalesce(extract(epoch FROM t.dispatch_at - r.snapshot_at)::bigint::text, '-'),
                    coalesce(extract(epoch FROM t.arrival_at - r.snapshot_at)::bigint::text, '-'),
                    t.late_s, t.status, coalesce(t.status_reason, '-'))
             FROM sched_transfer t JOIN sched_run r ON r.id = t.sched_run_id WHERE t.sched_run_id = $1",
            schedule,
        )
        .await?,
        messages: texts(
            pool,
            "SELECT concat_ws(' ', m.exception_type,
                    coalesce(o.durable_key || ' ' || s.line_number, t.durable_key, '-'))
             FROM sched_exception_message m
             LEFT JOIN sched_operation_schedule s ON s.id = m.operation_schedule_id
             LEFT JOIN sched_order o ON o.id = s.sched_order_id
             LEFT JOIN sched_transfer t ON t.id = m.sched_transfer_id
             WHERE m.sched_run_id = $1",
            schedule,
        )
        .await?,
    })
}

/// Replaces the late seconds of an operation by whether it is late.
///
/// The simulation knows no clock change before its start. A due time before that
/// change is one hour off there. This moves no operation.
fn late_or_not(row: &str) -> String {
    let mut words: Vec<_> = row.split(' ').collect();
    let late = words.len() - 3;
    words[late] = if words[late] == "0" {
        "in time"
    } else {
        "late"
    };
    words.join(" ")
}

/// Compares the first plan of every policy with the runs on the database.
///
/// Set `winter_due` if a due time lies before a clock change before the start.
async fn compare(pool: &PgPool, mut settings: RunSettings, winter_due: bool) -> TestResult<Rows> {
    // The scheduler of the database places planned orders, so the simulation must do it too.
    for policy in &mut settings.policies {
        policy.release_days = Some(0);
    }
    let settings = factory::prepare(pool, settings).await?;
    let data = start_data(pool, &settings).await?;
    compare_data(pool, &data, winter_due).await
}

async fn compare_data(pool: &PgPool, data: &StartData, winter_due: bool) -> TestResult<Rows> {
    let start = data.settings.start_date;
    let mut seen = Rows::default();
    for (index, policy) in data.settings.policies.iter().enumerate() {
        let expected = stored(pool, policy, start).await?;
        // One condition, so the cases have the positions of the policies.
        let rows = first_plan(data, index)?;
        same_rows(&rows, &expected, &policy.name, winter_due);
        seen.orders.extend(rows.orders);
        seen.needs.extend(rows.needs);
        seen.pegs.extend(rows.pegs);
        seen.operations.extend(rows.operations);
        seen.transfers.extend(rows.transfers);
    }
    Ok(seen)
}

/// Returns the first plan of a case in its condition.
fn first_plan(data: &StartData, index: usize) -> Result<Rows, SimError> {
    let collector = Collector::new(data, index);
    let start = &data.cases[index];
    let Case { policy, condition } = start.case;
    let inputs = &data.inputs(start)?;
    let factory = &data.conditions[condition].factory;
    let known_days = data.settings.conditions[condition].known_days();
    let policy = &data.settings.policies[policy];
    let horizons = &start.horizons;
    let mut planner =
        PolicyPlanner::new(factory, inputs, horizons, known_days, policy, &collector)?;
    let start = data.settings.start_date;
    let mut world = World::new(inputs.opening.clone())?;
    let plan = planner.plan(start, SchedTime(0), &world)?;
    world.apply_plan(plan)?;
    planner.schedule(start, SchedTime(0), &world)?;
    Ok(collector.rows())
}

fn same_rows(rows: &Rows, expected: &Rows, name: &str, winter_due: bool) {
    assert_eq!(rows.orders, expected.orders, "{name}");
    assert_eq!(rows.needs, expected.needs, "{name}");
    assert_eq!(rows.pegs, expected.pegs, "{name}");
    let [mine, stored] = [&rows.operations, &expected.operations].map(|rows| {
        let rows = rows.iter();
        rows.map(|row| {
            if winter_due {
                late_or_not(row)
            } else {
                row.clone()
            }
        })
        .collect::<Vec<_>>()
    });
    assert_eq!(mine, stored, "{name}");
    assert_eq!(rows.bookings, expected.bookings, "{name}");
    assert_eq!(rows.transfers, expected.transfers, "{name}");
    assert_eq!(rows.messages, expected.messages, "{name}");
    assert!(!rows.messages.is_empty(), "{name}");
}

fn has(rows: &[String], text: &str) -> bool {
    rows.iter().any(|row| row.contains(text))
}

// Row 23 of the order.
#[sqlx::test(migrations = "../../migrations")]
async fn row_23_the_first_plan_equals_the_runs_on_the_database(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    f.demand().await?;
    // Two equal lots must have different schedule keys.
    sqlx::query("UPDATE item_source SET max_order_qty = 2 WHERE item_id = $1")
        .bind(f.pump)
        .execute(&pool)
        .await?;
    let names = [
        "operation",
        "operation early",
        "order",
        "order early",
        "capacity",
        "capacity early",
    ];
    let mut settings = settings(20, &names);
    for (index, policy) in settings.policies.iter_mut().enumerate() {
        policy.max_days_early = if index % 2 == 0 { 0 } else { -1 };
        if index / 2 == 1 {
            policy.material_scope = MaterialScope::Order;
        }
        policy.plan_capacity = Some(index >= 4);
        policy.capacity_buffer_days = Some(2);
        if index % 2 == 1 {
            policy.priority_policy = PriorityRule::LatestStart;
        }
        if index == 5 {
            policy.combine_days = Some(CombineDays::Days(9));
        }
    }
    let seen = compare(&pool, settings, false).await?;
    // The factory must have every case that the comparison is for.
    for order_type in [OrderType::Purchase, OrderType::Work, OrderType::Transfer] {
        assert!(has(&seen.orders, &format!(" {} ", code(&order_type))));
    }
    assert!(has(&seen.pegs, " order:") && has(&seen.pegs, " inventory "));
    assert!(has(&seen.operations, "#2") && has(&seen.operations, " unscheduled "));
    assert!(has(&seen.transfers, "#2") && has(&seen.transfers, " scheduled "));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_23_a_late_purchase_gives_the_plan_of_the_database(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    // This purchase comes on the start date, and its key is before the key of the late one.
    sqlx::query(
        "UPDATE purchase_order_line SET requested_at = '2026-01-05T17:00Z',
                promised_at = '2026-01-05T17:00Z' WHERE id = $1",
    )
    .bind(f.demand().await?)
    .execute(&pool)
    .await?;
    let late = f.west.purchase_order("late").await?;
    let line = f.west.purchase_line(late, 1, f.shell, 4, 0, -3).await?;
    for (requested, promised) in [
        ("2026-01-02T17:00Z", "2026-01-02T17:00Z"),
        ("2025-12-23T17:00Z", "2026-01-02T17:00Z"),
    ] {
        sqlx::query(
            "UPDATE purchase_order_line SET requested_at = $2::text::timestamptz,
                    promised_at = $3::text::timestamptz WHERE id = $1",
        )
        .bind(line)
        .bind(requested)
        .bind(promised)
        .execute(&pool)
        .await?;
        let mut settings = settings(20, &["base", "capacity"]);
        settings.policies[1].plan_capacity = Some(true);
        let seen = compare(&pool, settings, false).await?;
        // MRP uses the late goods first.
        assert!(has(&seen.pegs, &format!(" order:{late}")), "{requested}");
    }
    Ok(())
}

/// Writes the changed items of a case to the database, as a user could do it.
async fn store_items(pool: &PgPool, changed: &PlanningSnapshot) -> TestResult {
    let id = |key: &mrp_core::ExtKey| Uuid::try_parse(&key.0);
    let days = |days: u32| i32::try_from(days);
    for row in &changed.policies {
        sqlx::query(
            "UPDATE item_planning_policy SET planning_method = $3, lot_sizing_rule = $4,
                    fixed_order_qty = $5, period_order_days = $6, combine_days = $7,
                    safety_stock_qty = $8, reorder_point_qty = $9, max_stock_qty = $10
             WHERE item_id = $1 AND site_location_id = $2",
        )
        .bind(id(&row.item_id)?)
        .bind(id(&row.site_location_id)?)
        .bind(code(&row.planning_method))
        .bind(code(&row.lot_sizing_rule))
        .bind(row.fixed_order_qty)
        .bind(row.period_order_days.map(days).transpose()?)
        .bind(days(row.combine_days)?)
        .bind(row.safety_stock_qty)
        .bind(row.reorder_point_qty)
        .bind(row.max_stock_qty)
        .execute(pool)
        .await?;
    }
    for source in &changed.sources {
        sqlx::query("UPDATE bom_operation SET operation_yield_pct=$2 WHERE id=(SELECT o.id FROM bom_operation o JOIN item_source s ON s.bom_revision_id=o.bom_revision_id WHERE s.id=$1 ORDER BY o.line_number DESC LIMIT 1)")
            .bind(id(&source.id)?)
            .bind(source.item_yield())
            .execute(pool)
            .await?;
    }
    for line in changed.boms.iter().flat_map(|bom| &bom.components) {
        sqlx::query("UPDATE bom_operation_line SET component_yield_pct = $2 WHERE id = $1")
            .bind(id(&line.bom_operation_line_id)?)
            .bind(line.component_yield_pct)
            .execute(pool)
            .await?;
    }
    Ok(())
}

/// Compares the plans with changed items with the plans of a changed database.
///
/// The policies have the same items, first without capacity and then with it.
async fn compare_changed_items(pool: &PgPool, items: ItemSettings) -> TestResult<Rows> {
    let mut settings = settings(20, &["without capacity", "capacity"]);
    for (policy, capacity) in settings.policies.iter_mut().zip([false, true]) {
        policy.item_settings = items.clone();
        policy.plan_capacity = Some(capacity);
        policy.combine_days = Some(CombineDays::Item);
        policy.release_days = Some(0);
    }
    let range = || vec![Range::normal(0.into(), 5.into())];
    settings.event_variants.assembly_scrap_pct = range();
    settings.event_variants.part_use_pct = range();
    let settings = factory::prepare(pool, settings).await?;
    let data = start_data(pool, &settings).await?;
    let changed = data.inputs(&data.cases[0])?;
    assert_ne!(changed.snapshot, data.bases[0].snapshot);
    let start = data.settings.start_date;
    let before = stored(pool, &data.settings.policies[0], start).await?;
    store_items(pool, &changed.snapshot).await?;
    let seen = compare_data(pool, &data, false).await?;
    let after = stored(pool, &data.settings.policies[0], start).await?;
    assert_ne!(before.orders, after.orders);
    assert!(has(&seen.orders, " purchase ") && has(&seen.orders, " work "));
    Ok(seen)
}

fn set_percent(text: &str) -> Option<ByGroup<Change<Decimal>>> {
    Some(ByGroup::All(Change::Set(factory::decimal(text))))
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_23_changed_items_give_the_plan_of_a_changed_database(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    f.demand().await?;
    let set = |days| Some(ByGroup::All(Change::Set(days)));
    let items = ItemSettings {
        safety_stock_days: set(4),
        order_period_days: set(6),
        planned_yield_pct: set_percent("80"),
        scrap_allowance_pct: set_percent("10"),
        planning_method: Some(ByGroup::All(Change::Set(PlanningChoice::Rop))),
        fixed_order_qty: Some(ByGroup::All(Change::Percent(factory::decimal("50")))),
        ..ItemSettings::default()
    };
    compare_changed_items(&pool, items).await?;
    Ok(())
}

// Test 26 of the whole units.
#[sqlx::test(migrations = "../../migrations")]
async fn row_23_whole_items_with_losses_give_the_orders_of_the_database(
    pool: PgPool,
) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    f.demand().await?;
    // No order multiple may hide a missing rule for whole units.
    sqlx::raw_sql(
        "UPDATE unit_of_measure_type SET whole_units = true;
         UPDATE item_source SET order_multiple = NULL WHERE source_type = 'make';",
    )
    .execute(&pool)
    .await?;
    let items = ItemSettings {
        planned_yield_pct: set_percent("95"),
        scrap_allowance_pct: set_percent("2"),
        ..ItemSettings::default()
    };
    let seen = compare_changed_items(&pool, items).await?;
    let mut losses = 0;
    for order in &seen.orders {
        let words: Vec<_> = order.split(' ').collect();
        let [start, quantity] = [6, 7].map(|n| words[n].parse::<Decimal>());
        let (start, quantity) = (start?, quantity?);
        assert!(start.is_integer() && quantity.is_integer(), "{order}");
        losses += usize::from(start > quantity);
    }
    assert!(losses > 3, "{losses} orders with a planned loss");
    let mut units = seen.needs.iter().map(|need| need.split(' ').nth(4));
    assert!(!seen.needs.is_empty());
    assert!(units.all(|units| units.is_some_and(|units| !units.contains('.'))));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_23_a_clock_change_moves_no_operation(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    f.demand().await?;
    sqlx::raw_sql("DELETE FROM purchase_order_line; DELETE FROM purchase_order")
        .execute(&pool)
        .await?;
    // The clock goes forward on March 8 and back on November 1. All sales are overdue.
    for (year, month, date) in [(2026, 3, 4), (2026, 10, 28)] {
        let mut settings = settings(20, &["base", "order"]);
        settings.start_date = NaiveDate::from_ymd_opt(year, month, date).ok_or("date")?;
        settings.policies[1].material_scope = MaterialScope::Order;
        settings.policies[1].plan_capacity = Some(true);
        // On October 28, the sales of January are due before the change in March.
        let seen = compare(&pool, settings, month == 10).await?;
        assert!(has(&seen.transfers, " scheduled ") && has(&seen.operations, " scheduled "));
    }
    Ok(())
}

/// Keeps the inputs of one plan.
#[derive(Default)]
struct Snapshots {
    mrp: RefCell<Option<PlanningSnapshot>>,
    schedule: RefCell<Option<SchedulingSnapshot>>,
}

impl PlanWatch for &Snapshots {
    fn stage(&self, _: NaiveDate, stage: Stage<'_>) {
        match stage {
            Stage::Mrp(input) => *self.mrp.borrow_mut() = Some(input.clone()),
            Stage::Schedule(input) => *self.schedule.borrow_mut() = Some(input.clone()),
            _ => {}
        }
    }
}

/// Replaces identifiers by names and removes zeros at the end of decimals.
fn renamed(text: &str, names: &[(String, String)]) -> String {
    let mut text = text.to_owned();
    for (id, name) in names {
        text = text.replace(id, name);
    }
    let digits = |letter: char| letter.is_ascii_digit() || letter == '.';
    let mut result = String::new();
    while let Some(start) = text.find(digits) {
        let rest = &text[start..];
        let end = rest.find(|letter| !digits(letter)).unwrap_or(rest.len());
        let word = &rest[..end];
        result.push_str(&text[..start]);
        match word.split_once('.') {
            Some((whole, _)) if !whole.is_empty() => {
                result.push_str(word.trim_end_matches('0').trim_end_matches('.'));
            }
            _ => result.push_str(word),
        }
        text = rest[end..].to_owned();
    }
    result + &text
}

fn sorted<T: std::fmt::Debug>(rows: &[T], names: &[(String, String)]) -> Vec<String> {
    let mut rows: Vec<_> = rows
        .iter()
        .map(|row| renamed(&format!("{row:?}"), names))
        .collect();
    rows.sort();
    rows
}

/// Every setting of a condition, with changes that a database can store.
fn changed_world() -> Condition {
    let percent = |percent: i64| Change::Percent(percent.into());
    Condition {
        supplier_lead_time_days: Some(Change::Percent(100.into())),
        transfer_days: Some(Change::Set(4)),
        setup_time: Some(percent(-50)),
        sales_qty: Some(percent(100)),
        sales_known_days: Some(Change::Set(14)),
        ..Condition::new("changed")
    }
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_condition_plans_as_the_runs_on_a_changed_database(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    f.demand().await?;
    let mut settings = settings(20, &["base", "capacity"]);
    settings.policies[1].plan_capacity = Some(true);
    settings.policies[1].max_days_early = -1;
    for policy in &mut settings.policies {
        // The scheduler of the database places planned orders.
        policy.release_days = Some(0);
    }
    let mut both = settings.clone();
    both.conditions.push(changed_world());
    let both = start_data(&pool, &factory::prepare(&pool, both).await?).await?;
    // The first condition still plans with the stored data.
    let plain = start_data(&pool, &factory::prepare(&pool, settings).await?).await?;
    for policy in 0..2 {
        let start = both.settings.start_date;
        let expected = stored(&pool, &both.settings.policies[policy], start).await?;
        let rows = first_plan(&both, policy * 2)?;
        same_rows(&rows, &expected, "stored data", false);
        assert_eq!(rows, first_plan(&plain, policy)?);
    }

    // The first plan does not know the sales after day 14.
    sqlx::raw_sql(
        "UPDATE item_source SET lead_time_days = lead_time_days * 2 WHERE source_type = 'buy';
         UPDATE item_source SET lead_time_days = 4 WHERE source_type = 'transfer';
         UPDATE bom_operation SET setup_time = setup_time / 2;
         UPDATE sales_order_line SET ordered_quantity = ordered_quantity * 2;
         UPDATE sales_order_line_release SET quantity = quantity * 2;
         UPDATE sales_order_line SET ordered_quantity = 0
             WHERE (coalesce(promised_at, requested_at) AT TIME ZONE 'UTC')::date > '2026-01-19'",
    )
    .execute(&pool)
    .await?;
    for (index, policy) in both.settings.policies.iter().enumerate() {
        let expected = stored(&pool, policy, both.settings.start_date).await?;
        let rows = first_plan(&both, index * 2 + 1)?;
        same_rows(&rows, &expected, &policy.name, false);
        assert_ne!(rows, first_plan(&plain, index)?);
    }
    Ok(())
}

// Row 24 of the order.
#[sqlx::test(migrations = "../../migrations")]
async fn row_24_open_orders_give_the_same_rows_as_the_database(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "America/New_York").await?;
    let purchase_line = f.demand().await?;
    sqlx::query("UPDATE purchase_order_line SET promised_at = '2026-01-10T17:00Z'")
        .execute(&pool)
        .await?;
    let mut settings = settings(20, &["base", "order"]);
    settings.policies[1].material_scope = MaterialScope::Order;
    settings.policies[1].priority_policy = PriorityRule::LatestStart;
    for policy in &mut settings.policies {
        policy.plan_capacity = Some(true);
        // As in the database, the schedule also has the planned orders.
        policy.release_days = Some(0);
    }
    let settings = factory::prepare(&pool, settings).await?;
    let data = start_data(&pool, &settings).await?;

    // On day 1, a job of five pumps has finished its first operation, and four motors left.
    let inputs = &data.bases[0];
    let factory = &data.conditions[0].factory;
    let key = |id: Uuid| mrp_core::ExtKey(id.to_string());
    let source = |item: Uuid, site: Uuid| {
        let sources = &inputs.snapshot.sources;
        let mut sources = sources.iter();
        let found = sources.find(|s| s.item_id == key(item) && s.site_location_id == key(site));
        found.expect("a source").clone()
    };
    let node = |item: Uuid, site: Uuid| mrp_core::PoolNodeKey {
        item_id: key(item),
        site_location_id: key(site),
        demand_pool_id: inputs.snapshot.common_pool_id.clone(),
    };
    let (west, east) = (f.west.site.id, f.east.site.id);
    let pump = source(f.pump, west);
    let mut job = fixture::lot(1, OrderType::Work, &node(f.pump, west), Decimal::new(45, 1));
    job.item_source_id = pump.id.clone();
    job.bom_revision_id = pump.bom_revision_id.clone();
    job.start_qty = 5.into();
    job.release_date = day(0);
    job.receipt_date = day(4);
    let zone = |date| factory.clock.day(date).map(|day| day.local.start_at);
    job.due_at = Some(zone(day(4))?);
    let mut trip = fixture::lot(2, OrderType::Transfer, &node(f.motor, west), 4);
    trip.item_source_id = source(f.motor, west).id;
    trip.receipt_date = day(3);
    let mut needs = Vec::new();
    // As in a conversion, the parts of the kit belong to the first operation.
    for (rank, (operation, item, quantity)) in [
        (0, f.shell, Decimal::new(51, 1)),
        (0, f.bolt, 20.into()),
        (1, f.motor, 5.into()),
    ]
    .into_iter()
    .enumerate()
    {
        let rank = u64::try_from(rank)? + 1;
        needs.push(fixture::part(
            &mut job,
            rank,
            operation,
            &node(item, west),
            quantity,
        ));
    }
    job.lines[2].path = vec!["test-pump-test-site-A-10-next-2".into()];
    job.operations = 2;
    let sent = NeedKey::PlannedTransfer(trip.id, 0);
    needs.push(fixture::need(sent, 4, &node(f.motor, east), 4));
    // The factory needs a bit more stock for this job and this transfer.
    let mut opening = inputs.opening.clone();
    opening.stock.push((node(f.motor, east), 4.into()));
    opening
        .stock
        .push((node(f.shell, west), Decimal::new(1, 1)));
    let (job_lot, trip_lot) = (job.id, trip.id);
    let hour = |hours: i64| SchedTime(hours * 3_600);
    let station = |key: &str| {
        let mut resources = factory.schedule.resources.iter();
        let found = resources.find(|row| row.durable_key == key);
        found.expect("a station").id.clone()
    };
    let machine = station("test-site/test-site-center");
    let press = station("test-site/test-press");
    let queued = |operation, from, to| QueuedOperation {
        work: WorkRef::Planned(job_lot),
        operation,
        start_at: hour(from),
        end_at: hour(to),
    };
    let none = |_: &mrp_core::PoolNodeKey, _: Decimal| Ok(Decimal::ZERO);
    let arrival = SchedTime(zone(day(3))?.0 + 10 * 3_600);
    let trip_row = trip;
    let trip = sched_core::Trip {
        dispatch_at: hour(10),
        arrival_at: arrival,
    };
    let state = |started: bool| -> TestResult<_> {
        let mut world = World::new(opening.clone())?;
        world.apply_plan(NewPlan {
            links: sched_core::shared::SupplyLinks::Shared,
            lots: vec![job.clone(), trip_row.clone()],
            needs: needs.clone(),
            pegs: Vec::new(),
        })?;
        world.set_queues(
            BTreeMap::from([
                (machine.clone(), vec![queued(0, 6, 9)]),
                (press.clone(), vec![queued(1, 30, 33)]),
            ]),
            Vec::new(),
        );
        let id = world.create_job(job_lot);
        if started {
            world.take_parts(id, 0, MaterialScope::Operation, none)?;
            let run = fixture::run(Some(&machine.0), hour(6), hour(9));
            world.start_operation(id, 0, run);
            world.end_operation(id, 0);
        }
        let transfer = world.order_transfer(trip_lot);
        world.dispatch(transfer, trip, none)?;
        world.manual_orders()?;
        world.check();
        Ok((world, id, transfer))
    };
    let (world, id, transfer) = state(true)?;

    // The same state in the database.
    let west_f = &f.west;
    let order = west_f.transfer_order("motors", east, 0, 3).await?;
    let transfer_line = west_f.transfer_line(order, 1, f.motor, 4, 4, 0).await?;
    sqlx::query("UPDATE transfer_order SET dispatch_at = $1, delivery_at = $2")
        .bind(midnight(&pool, day(0)).await? + chrono::Duration::hours(10))
        .bind(midnight(&pool, day(3)).await? + chrono::Duration::hours(10))
        .execute(&pool)
        .await?;
    let start = midnight(&pool, day(0)).await?;
    let number = format!("WO-{id}");
    let work_order: Uuid = sqlx::query_scalar(
        "INSERT INTO work_order (number, subsidiary_id, site_location_id, item_id, demand_pool_id,
             uom_id, bom_id, bom_revision_id, quantity, start_qty, built_quantity,
             planned_start_at, planned_end_at, required_completion_at, issued_at, type_id, status_id)
         SELECT $1, l.subsidiary_id, l.id, $2, default_demand_pool_id(), $3, $4, $5, 4.5, 5, 0,
                $6, $7, $7, $6, (SELECT id FROM work_order_type WHERE code = 'standard'),
                (SELECT id FROM work_order_status WHERE code = 'open')
         FROM location l WHERE l.id = $8 RETURNING id",
    )
    .bind(&number)
    .bind(f.pump)
    .bind(west_f.uom)
    .bind(f.pump_bom.id)
    .bind(f.pump_bom.revision)
    .bind(start)
    .bind(midnight(&pool, day(4)).await?)
    .bind(west)
    .fetch_one(&pool)
    .await?;
    // The number of an operation is its sort key, so it equals the one of the BOM.
    let operations: Vec<(Uuid, Uuid)> = sqlx::query_as(
        "INSERT INTO work_order_operation (work_order_id, line_number, number, work_center_id,
             setup_time, run_rate, bom_operation_id, planned_start_at, type_id, status_id)
         SELECT $1, o.line_number, o.number, o.work_center_id, o.setup_time, o.run_rate, o.id,
                $3,
                (SELECT id FROM work_order_operation_type WHERE code = 'standard'),
                (SELECT id FROM work_order_operation_status
                 WHERE code = CASE o.line_number WHEN 10 THEN 'closed' ELSE 'open' END)
         FROM bom_operation o WHERE o.bom_revision_id = $2 ORDER BY o.line_number
         RETURNING id, bom_operation_id",
    )
    .bind(work_order)
    .bind(f.pump_bom.revision)
    // As in a conversion, the operation has the need date of its parts. In the
    // simulation, the second operation is scheduled for the next day.
    .bind(start)
    .fetch_all(&pool)
    .await?;
    let mut lines = Vec::new();
    for (operation, line, item, quantity, consumed, bom_line) in [
        (0, 1, f.shell, "5.1", "5.1", f.pump_lines[0]),
        (0, 2, f.bolt, "20", "20", f.pump_lines[1]),
        (1, 3, f.motor, "5", "0", f.pump_lines[2]),
    ] {
        let id: Uuid = sqlx::query_scalar(
            "INSERT INTO work_order_operation_line (work_order_operation_id, line_number, number,
                 item_id, uom_id, expected_quantity, consumed_quantity, bom_operation_line_id,
                 type_id, status_id, requirement_id)
             VALUES ($1, $2, $3, $4, $5, $6::text::numeric, $7::text::numeric, $8,
                     (SELECT id FROM work_order_operation_line_type WHERE code = 'input'),
                     (SELECT id FROM work_order_operation_line_status WHERE code = 'open'),
                     (SELECT id FROM operation_requirement WHERE code = 'material')) RETURNING id",
        )
        .bind(operations[operation].0)
        .bind(line)
        .bind(format!("{number}-{line}"))
        .bind(item)
        .bind(west_f.uom)
        .bind(quantity)
        .bind(consumed)
        .bind(bom_line)
        .fetch_one(&pool)
        .await?;
        lines.push(id);
    }
    // The shells are gone, and five bolts are left.
    sqlx::raw_sql(
        "DELETE FROM inventory WHERE id = 'test-shells';
         UPDATE inventory SET quantity = 5 WHERE id = 'test-bolts'",
    )
    .execute(&pool)
    .await?;

    let purchase_order: Uuid =
        sqlx::query_scalar("SELECT purchase_order_id FROM purchase_order_line WHERE id = $1")
            .bind(purchase_line)
            .fetch_one(&pool)
            .await?;
    let stored_names = [
        (work_order.to_string(), "JOB".to_owned()),
        (id.to_string(), "JOB".into()),
        (lines[2].to_string(), "JOB/2".into()),
        (purchase_line.to_string(), "PURCHASE".into()),
        (purchase_order.to_string(), "PURCHASE".into()),
        (transfer_line.to_string(), "TRANSFER".into()),
        (order.to_string(), "TRANSFER".into()),
        (operations[1].0.to_string(), operations[1].1.to_string()),
    ];
    let simulated_names = [
        (id.to_string(), "JOB".to_owned()),
        (transfer.to_string(), "TRANSFER".into()),
        (PurchaseId(1).to_string(), "PURCHASE".into()),
    ];

    let today = day(1);
    let now = zone(today)?;
    let at = midnight(&pool, today).await?;
    let mut policies = data.settings.policies.clone();
    for policy in &mut policies {
        policy.supply_links = sched_core::shared::SupplyLinks::Fixed;
    }
    for policy in data.settings.policies.iter().chain(&policies) {
        let watch = Snapshots::default();
        let horizons = &data.cases[0].horizons;
        let mut planner = PolicyPlanner::new(factory, inputs, horizons, None, policy, &watch)?;
        planner.plan_by_date(today, now, &world)?;
        let mrp = watch.mrp.take().ok_or("no input of MRP")?;
        let schedule = watch.schedule.take().ok_or("no input of the scheduler")?;

        let options = mrp_options(policy, at);
        let extracted = wamn_mrp::extract(&pool, &options.extract).await?.snapshot;
        assert_eq!(mrp.snapshot_date, extracted.snapshot_date);
        assert_eq!(mrp.calc_horizon_date, extracted.calc_horizon_date);
        assert_eq!(mrp.retained_orders, extracted.retained_orders);
        let [simulated, stored] = [
            (&mrp, &simulated_names[..]),
            (&extracted, &stored_names[..]),
        ]
        .map(|(data, names)| {
            let capacity = data.capacity.as_ref().expect("capacity is on");
            assert!(capacity.stored_operations.is_empty());
            [
                sorted(&data.supplies, names),
                sorted(&data.demands, names),
                sorted(&capacity.existing_orders, names),
                sorted(&data.opening_stock, names),
            ]
        });
        assert_eq!(simulated, stored);
        assert_eq!(simulated[0].len(), 3);

        let run = wamn_mrp::run(&pool, &options).await?.run_id;
        let options = schedule_options(policy, at, run);
        let mut stored = wamn_sched::extract(&pool, &options).await?.snapshot;
        // Only a message about an overdue start uses this date.
        for order in &mut stored.orders {
            for step in &mut order.operations {
                step.prior_planned_start_at = None;
            }
        }
        let planned: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1 ORDER BY id",
        )
        .bind(run)
        .fetch_all(&pool)
        .await?;
        let mut names = stored_names.to_vec();
        // The scheduler sorts by keys, so the identifiers can differ.
        let ids = planned.iter().zip(1..);
        names.extend(ids.map(|(id, n)| (id.to_string(), format!("PLAN {n}"))));
        let ids = 1..=planned.len();
        let mut own = simulated_names.to_vec();
        own.extend(ids.map(|n| {
            (
                format!("PlannedOrder(ExtKey(\"{n:012}\"))"),
                format!("PlannedOrder(ExtKey(\"PLAN {n}\"))"),
            )
        }));
        own.rotate_left(simulated_names.len());
        if policy.supply_links == sched_core::shared::SupplyLinks::Fixed {
            assert!(schedule.precedence_edges.len() > 3);
        } else {
            let needs = |s: &SchedulingSnapshot| {
                s.pools
                    .iter()
                    .flat_map(|p| &p.needs)
                    .map(|(key, q)| (key.clone(), q.normalize()))
                    .collect::<Vec<_>>()
            };
            // Line and release indices are local to each explanation.
            let sales = |s: &SchedulingSnapshot| {
                let mut rows: Vec<_> = s
                    .pools
                    .iter()
                    .flat_map(|p| {
                        p.sales
                            .iter()
                            .map(|&(date, _, _, q)| (p.item_id.clone(), date, q.normalize()))
                    })
                    .collect();
                rows.sort();
                rows
            };
            assert!(!sales(&schedule).is_empty());
            assert_eq!(sales(&schedule), sales(&stored));
            let simulated = needs(&schedule);
            assert!(simulated.len() > 3);
            assert_eq!(sorted(&simulated, &own), sorted(&needs(&stored), &names));
        }
        for (simulated, stored) in [
            (
                sorted(&schedule.orders, &own),
                sorted(&stored.orders, &names),
            ),
            (
                sorted(&schedule.transfers, &own),
                sorted(&stored.transfers, &names),
            ),
            (
                sorted(&schedule.precedence_edges, &own),
                sorted(&stored.precedence_edges, &names),
            ),
            (
                sorted(&schedule.calendars, &own),
                sorted(&stored.calendars, &names),
            ),
            (
                sorted(&schedule.site_day_tables, &own),
                sorted(&stored.site_day_tables, &names),
            ),
            (
                sorted(&schedule.resources, &own),
                sorted(&stored.resources, &names),
            ),
        ] {
            assert_eq!(simulated.len(), stored.len());
            for (simulated, stored) in simulated.iter().zip(&stored) {
                assert_eq!(simulated, stored, "{}", policy.name);
            }
        }
        assert_eq!(schedule.local_days, stored.local_days);
    }

    // The day after the planned end of the job.
    let today = day(5);
    for started in [true, false] {
        if !started {
            west_f
                .stock("shells-back", f.shell, Decimal::new(51, 1))
                .await?;
            sqlx::raw_sql(
                "UPDATE inventory SET quantity = 25 WHERE id = 'test-bolts';
                 UPDATE work_order_operation_line SET consumed_quantity = 0;
                 UPDATE work_order_operation SET status_id =
                     (SELECT id FROM work_order_operation_status WHERE code = 'open')",
            )
            .execute(&pool)
            .await?;
        }
        let (world, ..) = state(started)?;
        for (index, policy) in data.settings.policies.iter().enumerate() {
            let expected = stored(&pool, policy, today).await?;
            let collector = Collector::new(&data, index);
            // One condition, so the cases have the positions of the policies.
            let factory = &data.conditions[0].factory;
            let horizons = &data.cases[index].horizons;
            let mut planner =
                PolicyPlanner::new(factory, inputs, horizons, None, policy, &collector)?;
            planner.plan_by_date(today, zone(today)?, &world)?;
            let rows = collector.rows();
            let name = format!("{}, started {started}", policy.name);
            assert_eq!(rows.orders, expected.orders, "{name}");
            assert_eq!(rows.pegs, expected.pegs, "{name}");
            assert!(has(&rows.pegs, " work_order "), "{name}: {:?}", rows.pegs);
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_24_orders_beyond_the_calculation_horizon(pool: PgPool) -> TestResult {
    let f = Factory::new(&pool, "UTC").await?;
    let sale = f.west.sales_order("pumps").await?;
    f.west.sales_line(sale, 1, f.pump, 4, 0, 12).await?;
    let mut settings = settings(20, &["plain", "capacity"]);
    let at = midnight(&pool, day(0)).await?;
    let run = wamn_mrp::run(&pool, &mrp_options(&settings.policies[0], at)).await?;
    let order: Uuid = sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1 AND item_id=$2 LIMIT 1",
    )
    .bind(run.run_id)
    .bind(f.pump)
    .fetch_one(&pool)
    .await?;
    let firm = wamn_mrp::firm_planned_order(&pool, order).await?;
    wamn_mrp::convert_firm_planned_order(&pool, firm.id).await?;
    sqlx::query("UPDATE work_order SET planned_start_at = $1, planned_end_at = $2, required_completion_at = $2")
        .bind(midnight(&pool, day(512)).await?)
        .bind(midnight(&pool, day(514)).await?)
        .execute(&pool).await?;
    sqlx::query("UPDATE work_order_operation SET planned_start_at = NULL, planned_end_at = NULL")
        .execute(&pool)
        .await?;
    let trip = f
        .west
        .transfer_order("later", f.east.site.id, 490, 500)
        .await?;
    f.west.transfer_line(trip, 1, f.motor, 2, 0, 0).await?;
    settings.policies[0].plan_capacity = Some(false);
    settings.policies[1].plan_capacity = Some(true);
    let settings = factory::prepare(&pool, settings).await?;
    let data = start_data(&pool, &settings).await?;
    for (index, policy) in data.settings.policies.iter().enumerate() {
        let inputs = data.inputs(&data.cases[index])?;
        let watch = Snapshots::default();
        let mut planner = PolicyPlanner::new(
            &data.conditions[0].factory,
            &inputs,
            &data.cases[index].horizons,
            None,
            policy,
            &watch,
        )?;
        planner.plan(day(0), SchedTime(0), &World::new(inputs.opening.clone())?)?;
        let simulated = watch.mrp.take().ok_or("no MRP input")?;
        let stored = wamn_mrp::extract(&pool, &mrp_options(policy, at).extract)
            .await?
            .snapshot;
        let orders = |snapshot: &PlanningSnapshot| -> TestResult<Vec<_>> {
            Ok(mrp_core::plan(snapshot)?
                .planned_orders
                .into_iter()
                .map(|o| (o.node, o.quantity, o.release_date, o.receipt_date))
                .collect())
        };
        assert_eq!(orders(&simulated)?, orders(&stored)?, "{}", policy.name);
    }
    Ok(())
}
