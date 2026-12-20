mod common;

use std::collections::BTreeSet;

use common::allocation::{Demand, Supply};
use common::planning::{LotLimits, Policy};
use common::{Fixture, snapshot_at};
use mrp_core::fixture::day;
use mrp_core::{
    ActionType, DemandRef, EnabledSupply, ExtKey, OrderType, PlanningResult, SupplyRef, SupplyType,
    plan,
};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_mrp::persist::load_run;
use wamn_mrp::test_util::{RunHandle, admit, extract_for_run, fail, persist, update_after_extract};
use wamn_mrp::{ExtractOptions, PersistSummary, RunOptions, RunType, extract};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

async fn simulate(pool: &PgPool) -> TestResult<(RunHandle, PlanningResult)> {
    let run = admit(
        pool,
        &RunOptions {
            extract: ExtractOptions::new(snapshot_at()),
            run_type: RunType::Simulation,
            snapshot_uri: None,
        },
    )
    .await?;
    let extracted = extract_for_run(pool, &run).await?;
    let result = plan(&extracted.snapshot)?;
    Ok((run, result))
}

async fn round_trip(pool: &PgPool) -> TestResult<(Uuid, PlanningResult)> {
    let (run, result) = simulate(pool).await?;
    let summary = persist(pool, &run, &result).await?;
    assert_eq!(
        summary,
        PersistSummary {
            planned_orders: result.planned_orders.len().try_into()?,
            requirements: result.requirements.len().try_into()?,
            peggings: result.peggings.len().try_into()?,
            actions: result.actions.len().try_into()?,
        }
    );
    let loaded = load_run(pool, run.run_id()).await?;
    assert_eq!(loaded, result);
    Ok((run.run_id(), loaded))
}

async fn output_ids(pool: &PgPool, run_id: Uuid) -> sqlx::Result<Vec<Uuid>> {
    sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1
         UNION ALL SELECT id FROM mrp_requirement WHERE mrp_run_id = $1
         UNION ALL SELECT id FROM mrp_pegging WHERE mrp_run_id = $1
         UNION ALL SELECT id FROM mrp_action_message WHERE mrp_run_id = $1",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await
}

async fn two_sites(pool: &PgPool) -> TestResult {
    let factory = Fixture::new(pool.clone()).await?;
    let part = factory.item("motor").await?;
    let product = factory.item("pump").await?;
    factory.buy(part, 4).await?;
    let bom = factory.bom("pump-bom", product).await?;
    factory.component(bom, 1, part, 2, 0).await?;
    factory.make(product, bom, 3).await?;
    let mut dest = factory.clone();
    dest.site = factory.site("dest", factory.site.subsidiary, 127).await?;
    dest.policy(product, Policy::default()).await?;
    dest.transfer(product, factory.site.id, 2).await?;
    dest.stock("on-hand", product, 2).await?;
    let sale = dest.sales_order("sale").await?;
    dest.sales_line(sale, 1, product, Decimal::new(6_123_456, 6), 0, 1)
        .await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn residual_forecast_and_its_peg_round_trip(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("gear").await?;
    f.buy(item, 0).await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 3, 0, 2)
        .await?;
    let id = f.forecast(item, "baseline", 8, 3).await?;
    let forecast = DemandRef::Forecast(ExtKey(id.to_string()));
    let (_, loaded) = round_trip(&pool).await?;
    let row = loaded.requirement(&forecast).ok_or("missing forecast")?;
    assert_eq!(row.required_qty, Decimal::from(5));
    let peg = loaded.pegs(row.id).next().ok_or("missing forecast peg")?;
    assert_eq!(peg.pegged_qty, Decimal::from(5));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_sites_preserve_coverage_planned_orders_and_every_link(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (id, result) = round_trip(&pool).await?;
    for order_type in [OrderType::Purchase, OrderType::Work, OrderType::Transfer] {
        assert!(
            result
                .planned_orders
                .iter()
                .any(|o| o.order_type == order_type)
        );
    }
    assert!(
        result
            .actions
            .iter()
            .any(|a| a.action_type == ActionType::PastDueRelease)
    );
    assert!(result.peggings.iter().any(|p| p.late));
    assert!(result.peggings.iter().any(|p| !p.late));
    let sale = result
        .requirements
        .iter()
        .find(|r| matches!(r.demand, DemandRef::SalesOrderLine(_)))
        .ok_or("missing sale")?;
    assert_eq!(sale.need_date, day(1));
    assert_eq!(sale.covered_on_time_qty, 2.into());
    assert_eq!(sale.covered_late_qty, Decimal::new(4_123_456, 6));
    assert_eq!(sale.uncovered_qty, 0.into());
    assert_eq!(sale.projected_coverage_date, Some(day(9)));

    // Independently check the database discriminators and referenced UUIDs.
    let links: Vec<(String, String)> = sqlx::query_as(
        "SELECT r.demand_type, o.order_type
         FROM mrp_requirement r JOIN mrp_planned_order o
           ON o.mrp_run_id = r.mrp_run_id AND o.id = r.demand_id
         WHERE r.mrp_run_id = $1 AND r.enables_supply_type = 'planned_order'
           AND r.enables_supply_id = o.id ORDER BY o.order_type",
    )
    .bind(id)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        links,
        [
            ("planned_transfer_order".into(), "transfer".into()),
            ("planned_work_order".into(), "work".into()),
        ]
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn simulations_reproduce_the_same_plan_with_disjoint_v7_ids(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (a, first) = round_trip(&pool).await?;
    let (b, second) = round_trip(&pool).await?;
    assert_eq!(first, second);
    let mut ids = BTreeSet::new();
    for run in [a, b] {
        let rows = output_ids(&pool, run).await?;
        assert_eq!(
            rows.len(),
            first.planned_orders.len()
                + first.requirements.len()
                + first.peggings.len()
                + first.actions.len()
        );
        for id in rows {
            assert_eq!(id.get_version_num(), 7);
            assert!(ids.insert(id), "reused output ID {id}");
        }
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn phantom_leaves_retain_parent_while_hold_and_shortage_stay_distinct(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let kit = f.item("kit").await?;
    let hold = f.item("held").await?;
    let missing = f.item("no-source").await?;
    f.policy(
        kit,
        Policy {
            phantom: true,
            ..Policy::default()
        },
    )
    .await?;
    f.policy(
        hold,
        Policy {
            requires_engineering_def: true,
            ..Policy::default()
        },
    )
    .await?;
    sqlx::query("UPDATE item_planning_policy SET planning_method = 'none' WHERE item_id = $1")
        .bind(missing)
        .execute(&pool)
        .await?;
    let bom = f.bom("kit-bom", kit).await?;
    f.component(bom, 1, hold, 2, 0).await?;
    f.component(bom, 2, missing, 1, 0).await?;
    f.make(kit, bom, 1).await?;
    f.sales_line(f.sales_order("sale").await?, 1, kit, 5, 0, 7)
        .await?;
    let (_, result) = round_trip(&pool).await?;
    let parent = result
        .requirements
        .iter()
        .find(|r| r.node.item_id.0 == kit.to_string())
        .ok_or("missing phantom")?;
    assert_eq!(
        result
            .requirements
            .iter()
            .filter(|r| r.parent_requirement_id == Some(parent.id))
            .count(),
        2
    );
    for (item, action_type) in [
        (hold, ActionType::EngineeringHold),
        (missing, ActionType::Shortage),
    ] {
        assert!(
            result
                .actions
                .iter()
                .any(|a| a.node.item_id.0 == item.to_string() && a.action_type == action_type)
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn hard_inventory_blocked_stock_and_overdue_receipts_remain_distinct(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    f.buy(item, 3).await?;
    let bin = f.stock("bin", item, 2).await?;
    let hold = f.inspection_stock("hold", item, 3).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, item, 5, 0, -2).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, item, 10, 0, 4)
        .await?;
    let header = f.allocation("locks").await?;
    for (n, supply, qty) in [
        (1, Supply::Inventory(&bin), 2),
        (2, Supply::Inventory(&hold), 3),
        (3, Supply::Purchase(line, None), 5),
    ] {
        f.lock(header, n, item, supply, Demand::Sales(sale, None), qty)
            .await?;
    }
    let (_, result) = round_trip(&pool).await?;
    assert!(
        result
            .actions
            .iter()
            .any(|a| a.action_type == ActionType::BlockedAllocation)
    );
    for (id, uncertain) in [(bin, false), (hold, true)] {
        let expected = SupplyRef::HardInventory {
            inventory_id: ExtKey(id),
        };
        assert!(
            result
                .peggings
                .iter()
                .any(|p| p.supply == expected && p.supply_uncertain == uncertain)
        );
    }
    assert!(result.peggings.iter().any(|p| p.supply_uncertain
        && p.supply
            == SupplyRef::External {
                supply_type: SupplyType::PurchaseOrderLine,
                id: ExtKey(line.to_string()),
            }));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn work_orders_and_firm_planned_orders_keep_their_inputs_and_external_pegs(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let assembly = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let bom = f.bom("pump-bom", assembly).await?;
    let component = f.component(bom, 1, motor, 2, 0).await?;
    let source = f.make(assembly, bom, 3).await?;
    f.buy(motor, 1).await?;
    let job = f.work_order("job", assembly, 4, 0, 2, 5).await?;
    let input = f.work_order_input(job, 1, motor, 8, 0, 0).await?;
    let firm_planned_order: Uuid = sqlx::query_scalar(
        "INSERT INTO mrp_firm_planned_order
            (id, origin_run_id, origin_planned_order_id, item_id, site_location_id, demand_pool_id,
             item_source_id, order_type, bom_id, bom_revision_id, quantity, release_date,
             receipt_date, available_date)
         SELECT uuidv7(), uuidv7(), uuidv7(), item_id, site_location_id, $2,
                id, 'work', bom_id, bom_revision_id, 6, $3, $4, $4
         FROM item_source WHERE id = $1 RETURNING id",
    )
    .bind(source)
    .bind(f.demand_pool)
    .bind(day(3))
    .bind(day(6))
    .fetch_one(&pool)
    .await?;
    let frozen: Uuid = sqlx::query_scalar(
        "INSERT INTO mrp_firm_planned_order_line
            (id, firm_planned_order_id, line_number, line_type, item_id,
             site_location_id, demand_pool_id,
             bom_operation_line_id, quantity, need_date)
         VALUES (uuidv7(), $1, 1, 'component', $2, $3, $4, $5, 12, $6) RETURNING id",
    )
    .bind(firm_planned_order)
    .bind(motor)
    .bind(f.site.id)
    .bind(f.demand_pool)
    .bind(component)
    .bind(day(3))
    .fetch_one(&pool)
    .await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, motor, 20, 0, 1).await?;
    let release = f.purchase_release(line, 1, 20, 1).await?;
    let sale = f
        .sales_line(f.sales_order("sale").await?, 1, assembly, 10, 0, 9)
        .await?;
    f.sales_release(sale, 1, 10, 9).await?;
    let (_, result) = round_trip(&pool).await?;
    let key = |id: Uuid| ExtKey(id.to_string());
    for (demand, enabled) in [
        (
            DemandRef::WorkOrderOperationLine(key(input)),
            EnabledSupply::WorkOrder(key(job.id)),
        ),
        (
            DemandRef::FirmPlannedOrderLine(key(frozen)),
            EnabledSupply::FirmPlannedOrder(key(firm_planned_order)),
        ),
    ] {
        assert!(
            result
                .requirements
                .iter()
                .any(|r| r.demand == demand && r.enables_supply.as_ref() == Some(&enabled))
        );
    }
    for (supply_type, id) in [
        (SupplyType::WorkOrder, job.id),
        (SupplyType::FirmPlannedOrder, firm_planned_order),
        (SupplyType::PurchaseOrderLineRelease, release),
    ] {
        let supply = SupplyRef::External {
            supply_type,
            id: key(id),
        };
        assert!(result.peggings.iter().any(|p| p.supply == supply));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn transfer_legs_keep_distinct_types_for_the_same_line(pool: PgPool) -> TestResult {
    let dest = Fixture::new(pool.clone()).await?;
    let item = dest.item("part").await?;
    let mut origin = dest.clone();
    origin.site = dest.site("origin", dest.site.subsidiary, 127).await?;
    origin.policy(item, Policy::default()).await?;
    origin.buy(item, 1).await?;
    dest.transfer(item, origin.site.id, 2).await?;
    let transfer = dest
        .transfer_order("transfer", origin.site.id, 2, 4)
        .await?;
    let line = dest.transfer_line(transfer, 1, item, 10, 3, 0).await?;
    dest.sales_line(dest.sales_order("sale").await?, 1, item, 10, 0, 6)
        .await?;
    let (_, result) = round_trip(&pool).await?;
    for supply_type in [
        SupplyType::TransferInTransit,
        SupplyType::TransferAwaitingDispatch,
    ] {
        let supply = SupplyRef::External {
            supply_type,
            id: ExtKey(line.to_string()),
        };
        assert!(result.peggings.iter().any(|p| p.supply == supply));
    }
    assert!(result.requirements.iter().any(|r| r.enables_supply
        == Some(EnabledSupply::TransferAwaitingDispatch(ExtKey(
            line.to_string()
        )))));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn fractional_stock_conversion_cannot_round_two_pegs_up(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("part").await?;
    // A minimum lot of one makes the order and coverage totals exact. Only
    // the split between inventory and the planned order needs seven places.
    f.buy_with_limits(
        item,
        1,
        LotLimits {
            min: Decimal::ONE,
            ..LotLimits::default()
        },
    )
    .await?;
    f.sales_line(f.sales_order("sale").await?, 1, item, 1, 0, 2)
        .await?;
    sqlx::query("UPDATE unit_of_measure SET conversion_rate = 0.5 WHERE id = $1")
        .bind(f.case)
        .execute(&pool)
        .await?;
    let mut halves = f.clone();
    halves.uom = f.case;
    halves
        .stock("halves", item, Decimal::new(1_000_001, 6))
        .await?;

    let (run, result) = simulate(&pool).await?;
    assert_eq!(result.peggings.len(), 2);
    assert_eq!(result.peggings[0].pegged_qty, Decimal::new(5_000_005, 7));
    assert_eq!(result.peggings[1].pegged_qty, Decimal::new(4_999_995, 7));
    let err = persist(&pool, &run, &result)
        .await
        .err()
        .ok_or("inexact pegs accepted")?;
    assert!(err.is_invalid_result(), "{err}");
    assert!(err.to_string().contains("mrp_pegging.pegged_qty"), "{err}");
    assert!(err.to_string().contains("0.5000005"), "{err}");
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn quantity_limits_apply_to_optional_action_fields_without_rounding(
    pool: PgPool,
) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    let limit = Decimal::from(1_000_000_000_000_i64);
    for qty in [limit, -limit, Decimal::new(1, 7)] {
        result.actions[0].suggested_qty = Some(qty);
        let err = persist(&pool, &run, &result)
            .await
            .err()
            .ok_or("invalid quantity accepted")?;
        assert!(err.is_invalid_result(), "{err}");
        assert!(
            err.to_string().contains("mrp_action_message.suggested_qty"),
            "{err}"
        );
        assert!(err.to_string().contains(&qty.to_string()), "{err}");
        assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    }
    result.actions[0].scheduled_qty = Some(Decimal::new(12_345_670, 7));
    result.actions[0].suggested_qty = Some(Decimal::new(999_999_999_999_999_999, 6));
    persist(&pool, &run, &result).await?;
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn persistence_requires_recorded_snapshot_metadata(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let options = RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type: RunType::Simulation,
        snapshot_uri: None,
    };
    let run = admit(&pool, &options).await?;
    let extracted = extract(&pool, &options.extract).await?;
    let result = plan(&extracted.snapshot)?;
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    update_after_extract(&pool, &run, &extracted).await?;
    persist(&pool, &run, &result).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_commit_rejects_both_empty_and_nonempty_retries(pool: PgPool) -> TestResult {
    let (run, empty) = simulate(&pool).await?;
    assert_eq!(
        persist(&pool, &run, &empty).await?,
        PersistSummary::default()
    );
    assert!(
        persist(&pool, &run, &empty)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );

    two_sites(&pool).await?;
    let (_, nonempty) = simulate(&pool).await?;
    assert!(!nonempty.requirements.is_empty());
    assert!(
        persist(&pool, &run, &nonempty)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn aggregated_inventory_must_match_the_requirement_node(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    let node = result
        .peggings
        .iter_mut()
        .find_map(|peg| match &mut peg.supply {
            SupplyRef::AggregatedInventory(node) => Some(node),
            _ => None,
        })
        .ok_or("missing aggregated inventory peg")?;
    node.demand_pool_id = ExtKey(Uuid::nil().to_string());
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn failed_run_rejects_persistence_before_inserting(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (mut run, result) = simulate(&pool).await?;
    fail(&pool, &mut run, "cancelled").await?;
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_wrong_run_status())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn retry_cannot_duplicate_committed_output(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, result) = simulate(&pool).await?;
    persist(&pool, &run, &result).await?;
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn last_insert_failure_rolls_back_every_ledger(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, result) = simulate(&pool).await?;
    assert!(!result.actions.is_empty());
    sqlx::raw_sql(
        "CREATE FUNCTION reject_action() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
           IF current_setting('transaction_isolation') = 'read committed'
              AND EXISTS (SELECT FROM mrp_planned_order WHERE mrp_run_id = NEW.mrp_run_id)
              AND EXISTS (SELECT FROM mrp_requirement WHERE mrp_run_id = NEW.mrp_run_id)
              AND EXISTS (SELECT FROM mrp_pegging WHERE mrp_run_id = NEW.mrp_run_id) THEN
             RAISE EXCEPTION 'forced failure in final batch';
           END IF;
           RETURN NEW;
         END;
         $$;
         CREATE TRIGGER reject_action BEFORE INSERT ON mrp_action_message
         FOR EACH ROW EXECUTE FUNCTION reject_action();",
    )
    .execute(&pool)
    .await?;
    let error = persist(&pool, &run, &result)
        .await
        .err()
        .ok_or("trigger must reject actions")?;
    assert!(
        error.is_database() && error.to_string().contains("forced failure in final batch"),
        "{error}"
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn malformed_external_key_or_dangling_link_is_a_structured_error(pool: PgPool) -> TestResult {
    two_sites(&pool).await?;
    let (run, mut result) = simulate(&pool).await?;
    let reference = &mut result.peggings[0].requirement_id;
    let original = *reference;
    *reference = mrp_core::ReqId(u64::MAX);
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    result.peggings[0].requirement_id = original;
    result.actions[0].node.item_id = ExtKey("not-a-uuid".into());
    assert!(
        persist(&pool, &run, &result)
            .await
            .is_err_and(|e| e.is_invalid_result())
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn empty_result_has_zero_counts_and_an_empty_view(pool: PgPool) -> TestResult {
    let (run, result) = simulate(&pool).await?;
    assert_eq!(
        persist(&pool, &run, &result).await?,
        PersistSummary::default()
    );
    assert!(output_ids(&pool, run.run_id()).await?.is_empty());
    assert_eq!(load_run(&pool, run.run_id()).await?, result);
    assert!(
        load_run(&pool, Uuid::nil())
            .await
            .is_err_and(|e| e.is_unknown_run())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn rescheduling_advice_round_trips_physical_dates_for_lines_and_releases(
    pool: PgPool,
) -> TestResult {
    use mrp_core::ActionTarget;

    let f = Fixture::new(pool.clone()).await?;
    let late = f.item("late").await?;
    let early = f.item("early").await?;
    f.buy(late, 8).await?;
    f.buy(early, 8).await?;
    f.policy(
        early,
        Policy {
            gr_processing_days: 1,
            ..Policy::default()
        },
    )
    .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, late, 5, 0, 3).await?;
    f.sales_line(sale, 2, early, 10, 0, 6).await?;
    let po = f.purchase_order("po").await?;
    let line = f.purchase_line(po, 1, late, 5, 0, 6).await?;
    let parent = f.purchase_line(po, 2, early, 10, 0, 2).await?;
    let release = f.purchase_release(parent, 1, 10, 2).await?;

    let (_, result) = round_trip(&pool).await?;
    assert_eq!(result.actions.len(), 2);
    for (action_type, target, qty, from, to) in [
        (
            ActionType::RescheduleIn,
            ActionTarget::PurchaseOrderLine(ExtKey(line.to_string())),
            5,
            6,
            3,
        ),
        (
            ActionType::RescheduleOut,
            ActionTarget::PurchaseOrderLineRelease(ExtKey(release.to_string())),
            10,
            2,
            5,
        ),
    ] {
        let message = result
            .actions_by_type(action_type)
            .next()
            .ok_or("missing recommendation")?;
        assert_eq!(message.target, target);
        assert_eq!(message.scheduled_date, Some(day(from)));
        assert_eq!(message.suggested_date, Some(day(to)));
        assert_eq!(message.scheduled_qty, Some(qty.into()));
        assert_eq!(message.suggested_qty, None);
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn displaced_purchase_persists_only_the_quantity_affected_by_the_delay(
    pool: PgPool,
) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let gear = f.item("gear").await?;
    let bom = f.bom("pump-bom", pump).await?;
    f.component(bom, 1, gear, 1, 0).await?;
    f.make(pump, bom, 2).await?;
    f.buy(gear, 8).await?;
    f.sales_line(f.sales_order("sale").await?, 1, pump, 6, 0, 2)
        .await?;
    let po = f
        .purchase_line(f.purchase_order("po").await?, 1, pump, 10, 0, 4)
        .await?;

    let (run, result) = round_trip(&pool).await?;
    let make = &result.planned_orders[0];
    assert_eq!(make.available_date, day(2));
    assert_eq!(make.projected_available_date, Some(day(10)));
    let messages: Vec<(String, chrono::NaiveDate, Decimal)> = sqlx::query_as(
        "SELECT action_type, scheduled_date, scheduled_qty FROM mrp_action_message
         WHERE mrp_run_id = $1 AND target_type = 'purchase_order_line' AND target_id = $2",
    )
    .bind(run)
    .bind(po)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        messages,
        [("review_displaced_receipt".into(), day(4), 6.into())]
    );
    Ok(())
}
