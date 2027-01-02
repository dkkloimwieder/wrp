mod common;

use common::allocation::{Demand, Supply};
use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{
    ActionType, DemandOccurrence, DemandRef, EnabledSupply, ExtKey, PoolNodeKey, SupplyOccurrence,
    SupplyRef, SupplyType, plan,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::ops::{Consumption, PostBuild, post_build};
use wamn_mrp::{ExtractOptions, RunOptions, RunType, extract, run};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn options() -> ExtractOptions {
    ExtractOptions::new(snapshot_at())
}

fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

fn node(f: &Fixture, item: Uuid) -> PoolNodeKey {
    PoolNodeKey {
        item_id: key(item),
        site_location_id: key(f.site.id),
        demand_pool_id: key(f.demand_pool),
    }
}

async fn setup(pool: &PgPool) -> sqlx::Result<(Fixture, Uuid, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    let assembly = f.item("assembly").await?;
    let motor = f.item("motor").await?;
    // Current sourcing can differ from the existing job.
    f.buy(assembly, 10).await?;
    f.buy(motor, 2).await?;
    Ok((f, assembly, motor))
}

#[sqlx::test(migrations = "../../migrations")]
async fn tied_inputs_follow_work_order_ids_then_planned_lots(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let kit = f.item("kit").await?;
    let part = f.item("part").await?;
    let bom = f.bom("kit-bom", kit).await?;
    f.component(bom, 1, part, 1, 100).await?;
    f.make(kit, bom, 1).await?;
    f.buy(part, 0).await?;
    let first = f.work_order("Z", kit, 1, 0, 2, 3).await?;
    let second = f.work_order("A", kit, 1, 0, 2, 3).await?;
    assert!(first.id < second.id);
    // Insert inputs in reverse order as well.
    f.work_order_input(second, 1, part, 1, 0, 100).await?;
    f.work_order_input(first, 1, part, 1, 0, 100).await?;
    f.sales_line(f.sales_order("sale").await?, 1, kit, 3, 0, 3)
        .await?;

    let result = plan(&extract(&pool, &options()).await?.snapshot)?;
    let inputs = result
        .requirements
        .iter()
        .filter(|r| r.node.item_id == key(part))
        .map(|r| (r.need_date, r.enables_supply.clone()))
        .collect::<Vec<_>>();
    assert_eq!(
        inputs,
        [
            (day(2), Some(EnabledSupply::WorkOrder(key(first.id)))),
            (day(2), Some(EnabledSupply::WorkOrder(key(second.id)))),
            (
                day(2),
                Some(EnabledSupply::PlannedOrder(result.planned_orders[0].id))
            ),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn unstarted_manual_job_keeps_its_full_production_day(pool: PgPool) -> TestResult {
    let (f, assembly, _) = setup(&pool).await?;
    f.work_order("WO", assembly, 1, 0, -1, 0).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, assembly, 1, 0, 0)
        .await?;

    let snapshot = extract(&pool, &options()).await?.snapshot;
    let result = plan(&snapshot)?;
    let customer = result
        .requirement(&DemandRef::SalesOrderLine(key(sale)))
        .ok_or("missing sale")?;
    assert_eq!(
        (
            snapshot.supplies[0].remaining_run_days,
            customer.projected_coverage_date
        ),
        (Some(1), Some(day(1)))
    );
    assert_eq!(customer.covered_late_qty, Decimal::ONE);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn either_built_output_or_consumed_input_counts_as_progress(pool: PgPool) -> TestResult {
    let (mut f, assembly, motor) = setup(&pool).await?;
    f.uom = f.case;
    let built = f.work_order("built", assembly, 2, 1, -1, 1).await?;
    let issued = f.work_order("issued", assembly, 2, 0, -1, 1).await?;
    f.work_order_input(issued, 1, motor, 1, 1, 100).await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    for (job, received) in [(issued, 0), (built, 12)] {
        let output = snapshot
            .supplies
            .iter()
            .find(|s| s.id == key(job.id))
            .ok_or("missing job")?;
        assert_eq!(output.remaining_run_days, Some(1));
        assert_eq!(output.received_qty, received.into());
        assert!(output.started);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn partial_job_uses_site_workdays_and_input_line_pool(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    sqlx::query("UPDATE calendar SET workday_mask = 31 WHERE id = $1")
        .bind(f.site.calendar)
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
                 VALUES ($1, $2, false)",
    )
    .bind(f.site.calendar)
    .bind(day(2))
    .execute(&pool)
    .await?;
    f.policy(
        assembly,
        Policy {
            gr_processing_days: 2,
            ..Policy::default()
        },
    )
    .await?;
    let mut project = f.clone();
    project.demand_pool = f.project_pool("project").await?;
    let job = project.work_order("WO", assembly, 10, 3, -4, 4).await?;
    sqlx::query("UPDATE work_order SET required_completion_at = $2 WHERE id = $1")
        .bind(job.id)
        .bind(at(12))
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order_operation SET planned_start_at = $2 WHERE id = $1")
        .bind(job.operation)
        .bind(at(1))
        .execute(&pool)
        .await?;
    let manual = f.work_order_input(job, 1, motor, 20, 6, 100).await?;
    f.work_order_input(job, 2, motor, 3, 4, 100).await?;
    f.work_order_input(job, 3, motor, 5, 5, 100).await?;

    let s = extract(&pool, &options()).await?.snapshot;
    // From Monday Day 0 only Tue, Thu and Fri count. Wednesday is closed.
    // Two processing days after Friday put availability on Tuesday Day 8.
    assert_eq!(
        s.supplies,
        [SupplyOccurrence {
            mrp_dates: None,
            durable_key: format!("order:{}", job.id),
            supply_type: SupplyType::WorkOrder,
            id: key(job.id),
            node: node(&project, assembly),
            remaining_qty: 7.into(),
            received_qty: 3.into(),
            withheld_qty: Decimal::ZERO,
            start_qty: None,
            started: true,
            fixed_receipt_date: Some(day(4)),
            wanted_date: None,
            revised_eta_date: None,
            available_date: Some(day(8)),
            start_date: Some(day(-4)),
            remaining_run_days: Some(3),
            gr_processing_days: 2,
            firm_planned_order_type: None,
            src_site_location_id: None,
            item_source_id: None,
            vendor_id: None,
            bom_id: None,
            vendor_calendar_id: None,
        }]
    );
    assert_eq!(
        s.demands,
        [DemandOccurrence {
            durable_key: format!("order:{}/0000000010/0000000001", job.id),
            demand: DemandRef::WorkOrderOperationLine(key(manual)),
            node: node(&f, motor),
            need_date: day(1),
            quantity: 14.into(),
            fulfilled_qty: Decimal::ZERO,
            priority: 0,
            enables_supply: Some(EnabledSupply::WorkOrder(key(job.id))),
            parent: None,
            bom_operation_line_id: None,
        }]
    );
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn saturday_start_projects_tuesday_without_a_component_delay(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    sqlx::query("UPDATE calendar SET workday_mask = 31 WHERE id = $1")
        .bind(f.site.calendar)
        .execute(&pool)
        .await?;
    let job = f.work_order("WO", assembly, 1, 0, 5, 8).await?;
    f.work_order_input(job, 1, motor, 2, 0, 100).await?;
    f.stock("motors", motor, 2).await?;

    let mut s = extract(&pool, &options()).await?.snapshot;
    let sale = DemandRef::SalesOrderLine(ExtKey("sale".into()));
    s.demands.push(DemandOccurrence {
        durable_key: String::new(),
        demand: sale.clone(),
        node: node(&f, assembly),
        quantity: 1.into(),
        fulfilled_qty: Decimal::ZERO,
        need_date: day(8),
        priority: 0,
        enables_supply: None,
        parent: None,
        bom_operation_line_id: None,
    });
    let result = plan(&s)?;
    let customer = result.requirement(&sale).ok_or("missing sale")?;
    assert_eq!(customer.projected_coverage_date, Some(day(8)));
    assert!(result.pegs(customer.id).any(|peg| peg.supply
        == SupplyRef::External {
            supply_type: SupplyType::WorkOrder,
            id: key(job.id),
        }));
    assert!(
        !result
            .actions
            .iter()
            .any(|a| a.action_type == ActionType::LateComponent)
    );
    assert_eq!(s.supplies[0].start_date, Some(day(5)));
    assert_eq!(s.supplies[0].remaining_run_days, Some(1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn loaded_make_route_does_not_replace_edited_job_inputs(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let assembly = f.item("assembly").await?;
    let motor = f.item("motor").await?;
    f.buy(motor, 2).await?;
    let bom = f.bom("current", assembly).await?;
    let original = f.component(bom, 1, motor, 99, 100).await?;
    f.make(assembly, bom, 3).await?;
    let job = f.work_order("WO", assembly, 1, 0, 2, 5).await?;
    sqlx::query("UPDATE work_order SET bom_id = $2, bom_revision_id = $3 WHERE id = $1")
        .bind(job.id)
        .bind(bom.id)
        .bind(bom.revision)
        .execute(&pool)
        .await?;
    let line = f.work_order_input(job, 1, motor, 2, 0, 100).await?;
    sqlx::query("UPDATE work_order_operation_line SET bom_operation_line_id = $2 WHERE id = $1")
        .bind(line)
        .bind(original)
        .execute(&pool)
        .await?;
    f.stock("motors", motor, 2).await?;

    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.boms[0].components[0].quantity_per_unit, 99.into());
    assert_eq!(s.demands.len(), 1);
    assert_eq!(
        s.demands[0].demand,
        DemandRef::WorkOrderOperationLine(key(line))
    );
    assert_eq!(s.demands[0].quantity, 2.into());
    let result = plan(&s)?;
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(result.requirements[0].demand, s.demands[0].demand);
    assert_eq!(result.requirements[0].required_qty, 2.into());
    assert!(result.planned_orders.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn incompatible_input_unit_identifies_the_work_order_and_line(pool: PgPool) -> TestResult {
    let (mut f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 1, 0, 2, 6).await?;
    (f.uom, _) = f.units("length").await?;
    f.work_order_input(job, 7, motor, 2, 0, 100).await?;

    let Err(error) = extract(&pool, &options()).await else {
        return Err("extraction accepted an incompatible work order input unit".into());
    };
    assert!(error.is_wrong_uom());
    let message = error.to_string();
    assert!(
        message.contains("test-WO")
            && message.contains("operation 10")
            && message.contains("line 7"),
        "{message}"
    );
    assert!(message.contains(&f.uom.to_string()), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn future_only_output_lock_does_not_pull_in_unreserved_inputs(pool: PgPool) -> TestResult {
    let (mut f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 1, 0, 20, 21).await?;
    let sale = f
        .sales_line(f.sales_order("SO").await?, 1, assembly, 1, 0, 21)
        .await?;
    f.lock(
        f.allocation("lock").await?,
        1,
        assembly,
        Supply::Work(job.id),
        Demand::Sales(sale, None),
        1,
    )
    .await?;
    // Neither the sale nor the unreserved input needs evaluation by Day 11.
    (f.uom, _) = f.units("length").await?;
    f.work_order_input(job, 1, motor, 1, 0, 100).await?;
    let mut opts = options();
    opts.display_horizon_days = 1;
    let s = extract(&pool, &opts).await?.snapshot;
    assert!(s.demands.is_empty());
    assert!(s.hard_allocations.is_empty());
    assert_eq!(s.supplies[0].remaining_qty, Decimal::ZERO);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn reserved_future_input_with_wrong_unit_stops_extraction(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let opts = ExtractOptions {
        display_horizon_days: 0, // The ten-day assembly route extends calculation to Day 10.
        ..options()
    };
    let stock = f.stock("A", motor, 5).await?;
    let sale = f.sales_order("SO").await?;
    f.sales_line(sale, 1, motor, 5, 0, 2).await?;
    let job = f.work_order("WO", assembly, 1, 0, 20, 21).await?;
    let mut length = f.clone();
    (length.uom, _) = f.units("length").await?;
    let input = length.work_order_input(job, 7, motor, 5, 0, 100).await?;
    f.lock(
        f.allocation("reserved").await?,
        1,
        motor,
        Supply::Inventory(&stock),
        Demand::WorkInput(input),
        5,
    )
    .await?;

    let error = match extract(&pool, &opts).await {
        Ok(data) => {
            assert_eq!(data.snapshot.calc_horizon_date, day(10));
            return Err(format!(
                "accepted a reserved future input with a length unit: {:?}",
                data.warnings
            )
            .into());
        }
        Err(error) => error,
    };
    assert!(error.is_wrong_uom(), "{error}");
    let message = error.to_string();
    assert!(
        message.contains("test-WO")
            && message.contains("operation 10")
            && message.contains("line 7"),
        "{message}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn incompatible_output_unit_identifies_the_work_order(pool: PgPool) -> TestResult {
    let (mut f, assembly, _) = setup(&pool).await?;
    (f.uom, _) = f.units("length").await?;
    f.work_order("WO", assembly, 1, 0, 2, 6).await?;

    let Err(error) = extract(&pool, &options()).await else {
        return Err("extraction accepted an incompatible work order output unit".into());
    };
    assert!(error.is_wrong_uom());
    let message = error.to_string();
    assert!(
        message.contains("test-WO") && message.contains(&f.uom.to_string()),
        "{message}"
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn frozen_input_uses_its_own_units_and_scrap_once(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let bom = f.bom("template", assembly).await?;
    let original = f
        .component(bom, 1, motor, 99, Decimal::new(66_666_667, 6))
        .await?;
    let job = f.work_order("WO", assembly, 5, 1, 2, 6).await?;
    sqlx::query("UPDATE work_order SET bom_id = $2, bom_revision_id = $3 WHERE id = $1")
        .bind(job.id)
        .bind(bom.id)
        .bind(bom.revision)
        .execute(&pool)
        .await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let line = cases
        .work_order_input(job, 1, motor, 3, 1, Decimal::new(90_909_091, 6))
        .await?;
    sqlx::query("UPDATE work_order_operation_line SET bom_operation_line_id = $2 WHERE id = $1")
        .bind(line)
        .bind(original)
        .execute(&pool)
        .await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert!(s.boms.is_empty());
    assert_eq!(s.demands.len(), 1);
    assert_eq!(s.demands[0].bom_operation_line_id, Some(key(original)));
    // Three cases with allowance require 3.3 cases. Issuing one leaves 2.3.
    assert_eq!(s.demands[0].quantity, Decimal::new(276, 1));
    assert_eq!(s.supplies[0].remaining_run_days, Some(4));
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn scrap_remains_until_physical_issues_reach_the_gross_quantity(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 10, 5, 2, 6).await?;
    let rate = Decimal::new(90_909_091, 6);
    let open = f.work_order_input(job, 1, motor, 100, 105, rate).await?;
    f.work_order_input(job, 2, motor, 100, 110, rate).await?;
    f.work_order_input(job, 3, motor, 100, 111, rate).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.demands.len(), 1);
    assert_eq!(
        s.demands[0].demand,
        DemandRef::WorkOrderOperationLine(key(open))
    );
    assert_eq!(s.demands[0].quantity, 5.into());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fractional_scrap_survives_until_final_base_unit_rounding(pool: PgPool) -> TestResult {
    let (mut f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 1, 0, 2, 6).await?;
    f.uom = f.case;
    let net = Decimal::new(3, 6);
    f.work_order_input(job, 1, motor, net, net, Decimal::new(90_909_091, 6))
        .await?;
    let s = extract(&pool, &options()).await?.snapshot;
    // 0.0000003 cases of twelve leave 0.0000036 base units before rounding.
    assert_eq!(s.demands.len(), 1);
    assert_eq!(s.demands[0].quantity, Decimal::new(4, 6));
    Ok(())
}

async fn set_whole_units(pool: &PgPool, whole: bool) -> sqlx::Result<()> {
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = $1")
        .bind(whole)
        .execute(pool)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_open_need_of_a_whole_item_rounds_up_once(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 4, 0, 2, 6).await?;
    let rate = Decimal::new(98_039_216, 6);
    // Each line needs 4.08 units. The last job took more.
    for (line, consumed) in [(1, 0), (2, 2), (3, 4), (4, 5)] {
        f.work_order_input(job, line, motor, 4, consumed, rate)
            .await?;
    }
    for (whole, expected) in [
        (
            false,
            [
                Decimal::new(408, 2),
                Decimal::new(208, 2),
                Decimal::new(8, 2),
            ],
        ),
        (true, [5.into(), 3.into(), Decimal::ONE]),
    ] {
        set_whole_units(&pool, whole).await?;
        let s = extract(&pool, &options()).await?.snapshot;
        let open: Vec<_> = s.demands.iter().map(|row| row.quantity).collect();
        assert_eq!(open, expected);
        assert!(s.policies.iter().all(|policy| policy.whole_units == whole));
        assert!(s.sources.iter().all(|source| source.whole_units == whole));
        assert_eq!((s.policies.len(), s.sources.len()), (2, 2));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_reservation_can_cover_the_whole_open_need(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 4, 0, 0, 4).await?;
    let input = f
        .work_order_input(job, 1, motor, 4, 0, Decimal::new(98_039_216, 6))
        .await?;
    let reserved = f.stock("reserved", motor, 4).await?;
    let free = f.stock("free", motor, 1).await?;
    let allocation = f.allocation("motors").await?;
    let supply = Supply::Inventory(&reserved);
    f.lock(allocation, 1, motor, supply, Demand::WorkInput(input), 4)
        .await?;
    let build = PostBuild {
        work_order_id: job.id,
        completed_quantity: Decimal::ONE,
        uom_id: f.uom,
        location_id: f.site.bin,
        completed_at: snapshot_at(),
        consumptions: vec![Consumption {
            input_line_id: input,
            inventory_id: free,
            quantity: Decimal::ONE,
            uom_id: f.uom,
        }],
    };
    // 3.08 units are open after this build. A whole item needs 4 of them.
    let refused = post_build(&pool, build.clone()).await;
    assert!(refused.is_err_and(|error| error.is_overallocated_input()));
    set_whole_units(&pool, true).await?;
    post_build(&pool, build).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.demands[0].quantity, 4.into());
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn six_operations_at_three_units_per_hour_take_one_day_for_four_units(
    pool: PgPool,
) -> TestResult {
    let (f, assembly, _) = setup(&pool).await?;
    f.work_order("WO", assembly, 4, 0, 1, 5).await?;
    sqlx::raw_sql(
        "UPDATE work_order SET planned_end_at = NULL;
         INSERT INTO shift_calendar (id, code, name) VALUES (uuidv7(), 'day', 'Day');
         INSERT INTO work_center_shift_calendar
         SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window
         SELECT uuidv7(), id, d, '08:00', '16:00', NULL
         FROM shift_calendar CROSS JOIN generate_series(0, 6) d;
         INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, type_id, status_id)
         SELECT work_order_id, n, 'op-' || n, work_center_id, type_id, status_id
         FROM work_order_operation CROSS JOIN generate_series(20, 60, 10) n;
         UPDATE work_order_operation SET run_rate = 3, setup_time = 0;",
    )
    .execute(&pool)
    .await?;
    let snapshot = extract(&pool, &options()).await?.snapshot;
    assert_eq!(snapshot.supplies[0].remaining_run_days, Some(1));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_order_duration_uses_open_operations_only_when_dates_are_missing(
    pool: PgPool,
) -> TestResult {
    let (mut f, assembly, _) = setup(&pool).await?;
    let base_unit = f.uom;
    f.uom = f.case;
    f.work_order("WO", assembly, 5, 2, 1, 5).await?;
    sqlx::raw_sql(
        "UPDATE calendar SET workday_mask = 31;
         INSERT INTO shift_calendar (id, code, name) VALUES (uuidv7(), 'day', 'Day');
         INSERT INTO work_center_shift_calendar
         SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window
         SELECT uuidv7(), id, 0, '08:00', '18:00', NULL FROM shift_calendar;
         INSERT INTO work_order_operation_status (code, name, open)
         VALUES ('started', 'Started', true);
         UPDATE work_order_operation SET run_rate = 2, setup_time = 3600,
                status_id = (SELECT id FROM work_order_operation_status WHERE code = 'started');
         INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, type_id, status_id, run_rate)
         SELECT work_order_id, 20, 'finish', work_center_id, type_id, status_id, 16
         FROM work_order_operation;
         INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, type_id, status_id)
         SELECT work_order_id, 30, 'closed', work_center_id, type_id,
                (SELECT id FROM work_order_operation_status WHERE code = 'closed')
         FROM work_order_operation WHERE line_number = 10;",
    )
    .execute(&pool)
    .await?;

    // Three cases (36 base units) remain. Ten weekly hours / five site days = 2 h/day.
    // With no unit on line 20, its rate is in cases per hour like the order.
    // ceil((1 + 3/2) / 2 + (3/16) / 2) = ceil(1.34375) = 2 days.
    for (start, end, days) in [
        (None, None, 2),
        (Some(1), None, 2),
        (None, Some(4), 2),
        (Some(1), Some(7), 4), // Tuesday to the following Monday.
    ] {
        sqlx::query("UPDATE work_order SET planned_start_at = $1, planned_end_at = $2")
            .bind(start.map(at))
            .bind(end.map(at))
            .execute(&pool)
            .await?;
        let snapshot = extract(&pool, &options()).await?.snapshot;
        let supply = &snapshot.supplies[0];
        assert_eq!(supply.remaining_run_days, Some(days));
        assert_eq!(supply.start_date, start.map(day));
        assert_eq!(supply.fixed_receipt_date, Some(day(end.unwrap_or(5))));
    }
    // An explicit base unit on line 20 gives ceil((1 + 3/2) / 2 + (36/16) / 2) = 3 days.
    sqlx::query("UPDATE work_order SET planned_end_at = NULL")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order_operation SET uom_id = $1 WHERE line_number = 20")
        .bind(base_unit)
        .execute(&pool)
        .await?;
    assert_eq!(
        extract(&pool, &options()).await?.snapshot.supplies[0].remaining_run_days,
        Some(3)
    );
    sqlx::query("UPDATE work_order_operation SET run_rate = NULL WHERE line_number = 20")
        .execute(&pool)
        .await?;
    assert_eq!(
        extract(&pool, &options()).await?.snapshot.supplies[0].remaining_run_days,
        None
    );
    Ok(())
}

async fn assert_work_duration_error(pool: &PgPool, center: Uuid, reason: &str) -> TestResult {
    let opts = RunOptions {
        extract: options(),
        run_type: RunType::Simulation,
        snapshot_uri: None,
    };
    let error = run(pool, &opts)
        .await
        .err()
        .ok_or("accepted invalid duration")?;
    let message = error.to_string();
    assert!(error.is_invalid_duration(), "{message}");
    assert!(message.contains("test-WO-10"), "{message}");
    assert!(message.contains(&center.to_string()), "{message}");
    assert!(message.contains(reason), "{message}");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_work_order_rate_still_requires_valid_operation_values(pool: PgPool) -> TestResult {
    let (f, assembly, _) = setup(&pool).await?;
    f.work_order("WO", assembly, 4, 0, 1, 5).await?;
    sqlx::raw_sql(
        "UPDATE work_order SET planned_start_at = NULL;
         UPDATE work_order_operation SET run_rate = 3;
         INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, type_id, status_id)
         SELECT work_order_id, 20, 'finish', work_center_id, type_id, status_id
         FROM work_order_operation;",
    )
    .execute(&pool)
    .await?;
    // A missing rate needs no shift calendar.
    let snapshot = extract(&pool, &options()).await?.snapshot;
    assert_eq!(snapshot.supplies[0].remaining_run_days, None);
    for (rate, setup, field) in [
        (Some(3), "NaN", "setup_time"),
        (Some(-1), "0", "run_rate"),
        (None, "-1", "setup_time"),
    ] {
        sqlx::query(
            "UPDATE work_order_operation SET run_rate = $1, setup_time = $2::text::numeric
             WHERE line_number = 10",
        )
        .bind(rate)
        .bind(setup)
        .execute(&pool)
        .await?;
        assert_work_duration_error(&pool, f.site.work_center, field).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_order_duration_rejects_invalid_rates_and_setup_times(pool: PgPool) -> TestResult {
    let (f, assembly, _) = setup(&pool).await?;
    f.work_order("WO", assembly, 5, 0, 1, 5).await?;
    sqlx::query("UPDATE work_order SET planned_start_at = NULL")
        .execute(&pool)
        .await?;
    for (rate, setup, field) in [
        ("0", "0", "run_rate"),
        ("-1", "0", "run_rate"),
        ("NaN", "0", "run_rate"),
        ("Infinity", "0", "run_rate"),
        ("1", "-1", "setup_time"),
        ("1", "NaN", "setup_time"),
        ("1", "Infinity", "setup_time"),
    ] {
        sqlx::query(
            "UPDATE work_order_operation SET run_rate = $1::text::numeric, setup_time = $2::text::numeric",
        )
        .bind(rate)
        .bind(setup)
        .execute(&pool)
        .await?;
        assert_work_duration_error(&pool, f.site.work_center, field).await?;
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_order_duration_requires_active_shifts_with_working_time(pool: PgPool) -> TestResult {
    let (f, assembly, _) = setup(&pool).await?;
    f.work_order("WO", assembly, 5, 0, 1, 5).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate = 1")
        .execute(&pool)
        .await?;
    // Both dates are present, so the missing calendar does not matter.
    assert_eq!(
        extract(&pool, &options()).await?.snapshot.supplies[0].remaining_run_days,
        Some(4)
    );
    sqlx::query("UPDATE work_order SET planned_end_at = NULL")
        .execute(&pool)
        .await?;
    assert_work_duration_error(&pool, f.site.work_center, "no shift calendar").await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(), 'off', 'Off', false);
         INSERT INTO work_center_shift_calendar
         SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c;",
    )
    .execute(&pool)
    .await?;
    assert_work_duration_error(&pool, f.site.work_center, "no shift calendar").await?;
    sqlx::query("UPDATE shift_calendar SET active = true")
        .execute(&pool)
        .await?;
    assert_work_duration_error(&pool, f.site.work_center, "zero weekly seconds of work").await
}

#[sqlx::test(migrations = "../../migrations")]
async fn missing_dates_use_local_job_start_then_day_zero(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 4, 0, 3, 7).await?;
    f.work_order_input(job, 1, motor, 8, 0, 100).await?;
    sqlx::query("UPDATE work_order_operation SET planned_start_at = NULL WHERE id = $1")
        .bind(job.operation)
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE work_order SET planned_end_at = NULL WHERE id = $1")
        .bind(job.id)
        .execute(&pool)
        .await?;
    wamn_mrp::set_planning_timezone(&pool, "America/Chicago").await?;
    let opts = options();
    let s = extract(&pool, &opts).await?.snapshot;
    let supply = &s.supplies[0];
    assert_eq!(supply.start_date, Some(day(2)));
    assert_eq!(supply.fixed_receipt_date, Some(day(6)));
    assert_eq!(supply.available_date, Some(day(6)));
    assert_eq!(supply.remaining_run_days, None);
    assert_eq!(s.demands[0].need_date, day(2));

    sqlx::query(
        "UPDATE work_order SET planned_start_at = NULL, required_completion_at = NULL
                 WHERE id = $1",
    )
    .bind(job.id)
    .execute(&pool)
    .await?;
    let undated = extract(&pool, &opts).await?.snapshot;
    let supply = &undated.supplies[0];
    assert_eq!(supply.fixed_receipt_date, None);
    assert_eq!(supply.available_date, None);
    assert_eq!(supply.start_date, None);
    assert_eq!(supply.remaining_run_days, None);
    assert_eq!(undated.demands[0].need_date, day(-1));
    plan(&undated)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn plannable_operation_and_input_statuses_can_have_other_codes(pool: PgPool) -> TestResult {
    let (mut f, assembly, motor) = setup(&pool).await?;
    sqlx::raw_sql(
        "INSERT INTO work_order_operation_status (code, name, open)
         VALUES ('in_progress', 'In progress', true);
         INSERT INTO work_order_operation_line_status (code, name, open)
         VALUES ('in_progress', 'In progress', true);",
    )
    .execute(&pool)
    .await?;
    f.operation_status = "in_progress";
    let job = f.work_order("WO", assembly, 2, 0, 0, 2).await?;
    f.order_status = "in_progress";
    let line = f.work_order_input(job, 1, motor, 2, 0, 100).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.demands.len(), 1);
    assert_eq!(
        s.demands[0].demand,
        DemandRef::WorkOrderOperationLine(key(line))
    );
    assert_eq!(s.demands[0].quantity, 2.into());

    post_build(
        &pool,
        PostBuild {
            work_order_id: job.id,
            completed_quantity: Decimal::ONE,
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: snapshot_at(),
            consumptions: vec![Consumption {
                input_line_id: line,
                inventory_id: f.stock("motors", motor, 2).await?,
                quantity: Decimal::ONE,
                uom_id: f.uom,
            }],
        },
    )
    .await?;
    let after = extract(&pool, &options()).await?.snapshot;
    assert_eq!(after.demands.len(), 1);
    assert_eq!(after.demands[0].demand, s.demands[0].demand);
    assert_eq!(after.demands[0].quantity, Decimal::ONE);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn only_open_jobs_operations_and_input_lines_count(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    for status in ["closed", "draft"] {
        let mut inactive = f.clone();
        inactive.order_status = status;
        let job = inactive.work_order(status, assembly, 5, 0, 1, 3).await?;
        f.work_order_input(job, 1, motor, 10, 0, 100).await?;
    }
    assert!(
        extract(&pool, &options())
            .await?
            .snapshot
            .supplies
            .is_empty()
    );

    let mut bypassed = f.clone();
    bypassed.operation_status = "bypassed";
    let skip = bypassed.work_order("skip", assembly, 5, 0, 1, 3).await?;
    f.work_order_input(skip, 1, motor, 10, 0, 100).await?;
    let job = f.work_order("open", assembly, 5, 0, 1, 3).await?;
    let mut cancelled = f.clone();
    cancelled.order_status = "cancelled";
    cancelled
        .work_order_input(job, 1, motor, 10, 0, 100)
        .await?;
    let output = f.work_order_input(job, 2, motor, 8, 0, 100).await?;
    sqlx::query(
        "UPDATE work_order_operation_line SET requirement_id = NULL,
                 type_id = (SELECT id FROM work_order_operation_line_type WHERE code = 'output')
                 WHERE id = $1",
    )
    .bind(output)
    .execute(&pool)
    .await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 2);
    assert!(s.demands.is_empty());
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn zero_output_is_retained_only_for_an_open_input(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    f.work_order("over", assembly, 10, 11, 0, 2).await?;
    let complete = f.work_order("built", assembly, 10, 10, 0, 2).await?;
    let empty = extract(&pool, &options()).await?.snapshot;
    assert!(empty.supplies.is_empty());
    f.work_order_input(complete, 1, motor, 20, 19, 100).await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.supplies.len(), 1);
    assert_eq!(s.supplies[0].id, key(complete.id));
    assert_eq!(s.supplies[0].remaining_qty, Decimal::ZERO);
    assert_eq!(s.demands.len(), 1);
    assert_eq!(
        s.demands[0].enables_supply,
        Some(EnabledSupply::WorkOrder(key(complete.id)))
    );
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn row_09_posted_build_leaves_seven_assemblies_and_fourteen_motors(
    pool: PgPool,
) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 10, 0, 0, 4).await?;
    let input = f.work_order_input(job, 1, motor, 20, 0, 100).await?;
    let inventory_id = f.stock("motors", motor, 20).await?;
    post_build(
        &pool,
        PostBuild {
            work_order_id: job.id,
            completed_quantity: 3.into(),
            uom_id: f.uom,
            location_id: f.site.bin,
            completed_at: snapshot_at(),
            consumptions: vec![Consumption {
                input_line_id: input,
                inventory_id,
                quantity: 6.into(),
                uom_id: f.uom,
            }],
        },
    )
    .await?;

    let mut s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s, extract(&pool, &options()).await?.snapshot);
    assert_eq!(s.supplies.len(), 1);
    assert_eq!(s.supplies[0].remaining_qty, 7.into());
    assert_eq!(s.demands.len(), 1);
    assert_eq!(s.demands[0].quantity, 14.into());
    assert_eq!(
        s.demands[0].demand,
        DemandRef::WorkOrderOperationLine(key(input))
    );

    // Exercise the downstream peg independently of sales extraction.
    let sale = DemandRef::SalesOrderLine(ExtKey("sale".into()));
    s.demands.push(DemandOccurrence {
        durable_key: String::new(),
        demand: sale.clone(),
        node: node(&f, assembly),
        quantity: 10.into(),
        fulfilled_qty: Decimal::ZERO,
        need_date: day(4),
        priority: 0,
        enables_supply: None,
        parent: None,
        bom_operation_line_id: None,
    });
    let result = plan(&s)?;
    assert!(result.planned_orders.is_empty());
    assert_eq!(result.requirements.len(), 2);
    let motors = result
        .requirements
        .iter()
        .find(|r| r.demand == DemandRef::WorkOrderOperationLine(key(input)))
        .ok_or("missing motor requirement")?;
    let customer = result
        .requirements
        .iter()
        .find(|r| r.demand == sale)
        .ok_or("missing customer requirement")?;
    assert_eq!(customer.covered_on_time_qty, 10.into());
    assert!(result.peggings.iter().any(|p| p.requirement_id == motors.id
        && p.supply == SupplyRef::AggregatedInventory(node(&f, motor))
        && p.pegged_qty == 14.into()));
    let supply = SupplyRef::External {
        supply_type: SupplyType::WorkOrder,
        id: key(job.id),
    };
    assert!(
        result
            .peggings
            .iter()
            .any(|p| p.requirement_id == customer.id
                && p.supply == supply
                && p.pegged_qty == 7.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn horizon_limits_inputs_but_retains_later_receipts(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let opts = ExtractOptions {
        display_horizon_days: 5,
        ..options()
    };
    // Day 5 plus the longest route (10 days) ends on Day 15.
    let at_end = cases.work_order("at-end", assembly, 3, 1, 15, 19).await?;
    let later = f.work_order("after", assembly, 4, 0, 16, 20).await?;
    let on_time = f.work_order_input(at_end, 1, motor, 7, 0, 100).await?;
    f.work_order_input(later, 1, motor, 8, 0, 100).await?;
    let s = extract(&pool, &opts).await?.snapshot;
    assert_eq!(s.calc_horizon_date, day(15));
    assert_eq!(s.demands.len(), 1);
    assert_eq!(
        s.demands[0].demand,
        DemandRef::WorkOrderOperationLine(key(on_time))
    );
    assert_eq!(s.supplies.len(), 2);
    assert!(s.supplies.iter().any(|r| r.id == key(at_end.id)
        && r.remaining_qty == 24.into()
        && r.fixed_receipt_date == Some(day(19))));
    assert!(s.supplies.iter().any(|r| r.id == key(later.id)));
    plan(&s)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn reordered_jobs_and_lines_give_the_same_snapshot(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    for (label, count) in [("first", 3), ("second", 5)] {
        let job = f.work_order(label, assembly, count, 1, 0, 2).await?;
        f.work_order_input(job, 2, motor, 9, 1, 100).await?;
        f.work_order_input(job, 1, motor, 4, 2, 100).await?;
    }
    let before = extract(&pool, &options()).await?.snapshot;
    assert_eq!(before.supplies.len(), 2);
    assert_eq!(before.demands.len(), 4);
    // Reinsert the same durable keys in descending order. The generated
    // requirement_role column is derived again by PostgreSQL.
    sqlx::raw_sql(
        "CREATE TEMP TABLE jobs ON COMMIT DROP AS SELECT * FROM work_order;
         CREATE TEMP TABLE operations ON COMMIT DROP AS SELECT * FROM work_order_operation;
         CREATE TEMP TABLE lines ON COMMIT DROP AS SELECT * FROM work_order_operation_line;
         DELETE FROM work_order_operation_line;
         DELETE FROM work_order_operation;
         DELETE FROM work_order;
         INSERT INTO work_order SELECT * FROM jobs ORDER BY id DESC;
         INSERT INTO work_order_operation SELECT * FROM operations ORDER BY id DESC;
         INSERT INTO work_order_operation_line
             (id, work_order_operation_id, line_number, number, type_id, status_id, requirement_id,
              item_id, demand_pool_id, expected_quantity, consumed_quantity, component_yield_pct, uom_id)
         SELECT id, work_order_operation_id, line_number, number, type_id, status_id, requirement_id,
                item_id, demand_pool_id, expected_quantity, consumed_quantity, component_yield_pct, uom_id
         FROM lines ORDER BY id DESC",
    ).execute(&pool).await?;
    assert_eq!(before, extract(&pool, &options()).await?.snapshot);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn input_rounds_half_up_once_and_rejects_a_vanishing_requirement(pool: PgPool) -> TestResult {
    let (f, assembly, motor) = setup(&pool).await?;
    let job = f.work_order("WO", assembly, 1, 0, 0, 2).await?;
    let mut fractional = f.clone();
    fractional.uom = sqlx::query_scalar(
        "INSERT INTO unit_of_measure (uom_type_id, code, name, conversion_rate)
         SELECT uom_type_id, 'quarter', 'Quarter', 0.25 FROM item WHERE id = $1 RETURNING id",
    )
    .bind(motor)
    .fetch_one(&pool)
    .await?;
    // 0.000001 quarter units with 100% allowance give exactly half a
    // millionth of a base unit. Rounding before scrap would lose the line.
    let line = fractional
        .work_order_input(job, 1, motor, Decimal::new(1, 6), 0, 50)
        .await?;
    let s = extract(&pool, &options()).await?.snapshot;
    assert_eq!(s.demands[0].quantity, Decimal::new(1, 6));
    sqlx::query("UPDATE work_order_operation_line SET component_yield_pct = 100 WHERE id = $1")
        .bind(line)
        .execute(&pool)
        .await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_invalid_quantity())
    );
    // An issue cannot hide a gross requirement that was already too small.
    sqlx::query(
        "UPDATE work_order_operation_line
         SET component_yield_pct = 90.909091, consumed_quantity = 0.000001 WHERE id = $1",
    )
    .bind(line)
    .execute(&pool)
    .await?;
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_invalid_quantity())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn cancelled_input_lock_cannot_hide_a_vanishing_future_requirement(
    pool: PgPool,
) -> TestResult {
    let mut f = Fixture::new(pool.clone()).await?;
    let assembly = f.item("assembly").await?;
    let motor = f.item("motor").await?;
    f.buy(assembly, 0).await?;
    f.buy(motor, 0).await?;
    let sale = f
        .sales_line(f.sales_order("SO").await?, 1, assembly, 1, 0, 1)
        .await?;
    let job = f.work_order("WO", assembly, 1, 0, 2, 3).await?;
    let header = f.allocation("locks").await?;
    f.lock(
        header,
        1,
        assembly,
        Supply::Work(job.id),
        Demand::Sales(sale, None),
        1,
    )
    .await?;
    let stock = f.stock("stock", motor, 1).await?;
    f.uom = sqlx::query_scalar(
        "INSERT INTO unit_of_measure (uom_type_id, code, name, conversion_rate)
         SELECT uom_type_id, 'quarter', 'Quarter', 0.25 FROM item WHERE id = $1 RETURNING id",
    )
    .bind(motor)
    .fetch_one(&pool)
    .await?;
    let qty = Decimal::new(1, 6);
    let input = f.work_order_input(job, 1, motor, qty, 0, 100).await?;
    let mut opts = options();
    opts.display_horizon_days = 1;
    assert!(
        extract(&pool, &opts)
            .await
            .is_err_and(|e| e.is_invalid_quantity())
    );

    // The cancelled reference must not change how the job's 0.00000025 base units are validated.
    let lock = f
        .lock(
            header,
            2,
            motor,
            Supply::Inventory(&stock),
            Demand::WorkInput(input),
            qty,
        )
        .await?;
    sqlx::query(
        "UPDATE allocation_line SET status_id = (SELECT id FROM allocation_line_status WHERE code = 'cancelled')
         WHERE id = $1",
    )
    .bind(lock)
    .execute(&pool)
    .await?;
    assert!(
        extract(&pool, &opts)
            .await
            .is_err_and(|e| e.is_invalid_quantity()),
        "a cancelled allocation hid the job's positive input that rounded to zero"
    );

    // When the sale moves past the cutoff, this job no longer supplies current demand.
    sqlx::query("UPDATE sales_order_line SET requested_at = $1, promised_at = $1 WHERE id = $2")
        .bind(at(3))
        .bind(sale)
        .execute(&pool)
        .await?;
    let snapshot = extract(&pool, &opts).await?.snapshot;
    assert_eq!(snapshot.calc_horizon_date, day(1));
    assert!(snapshot.demands.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn receipt_during_long_shutdown_reports_a_calendar_error(pool: PgPool) -> TestResult {
    let (f, assembly, _) = setup(&pool).await?;
    f.work_order("WO", assembly, 1, 0, 0, 2).await?;
    sqlx::query(
        "INSERT INTO calendar_exception (calendar_id, exception_date, working_day)
         SELECT $1, $2::date + n, false FROM generate_series(0, 365) AS n",
    )
    .bind(f.site.calendar)
    .bind(day(2))
    .execute(&pool)
    .await?;
    // The display horizon is inside the shutdown, but fewer than 366 closed
    // days remain there. The receipt itself hits the full search limit.
    assert!(
        extract(&pool, &options())
            .await
            .is_err_and(|e| e.is_receipt_schedule_error())
    );
    Ok(())
}
