//! Scrapped units of work orders (part 2 of short production).

mod common;

use std::sync::Arc;
use std::time::Duration;

use common::allocation::{Demand, Supply};
use common::manufacturing::{Bom, WorkOrder};
use common::planning::Policy;
use common::{Fixture, at, snapshot_at};
use mrp_core::{CapacityInput, DemandRef, ExtKey, PlanningSnapshot};
use rust_decimal::Decimal;
use sqlx::PgPool;
use tokio::sync::Barrier;
use uuid::Uuid;
use wamn_mrp::ops::{
    Consumption, PostBuild, PostScrap, ReceivePoLine, ScrapOutcome, post_build, post_scrap,
    receive_po_line,
};
use wamn_mrp::{
    Error, ExtractOptions, RunOptions, RunType, convert_firm_planned_order, extract,
    firm_planned_order, run,
};

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn dec(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap_or_default()
}

fn violated<T: std::fmt::Debug>(result: Result<T, sqlx::Error>, constraint: &str) {
    let name = result.as_ref().err().and_then(|e| {
        let error = e.as_database_error()?;
        error.constraint().map(str::to_owned)
    });
    assert_eq!(name.as_deref(), Some(constraint), "{result:?}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_order_quantity_never_exceeds_the_units_left(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let job = f.work_order("WO", pump, 95, 0, 0, 4).await?;
    let stored: (Decimal, Decimal) = sqlx::query_as(
        "SELECT w.scrapped_quantity, o.scrapped_quantity
         FROM work_order w JOIN work_order_operation o ON o.work_order_id = w.id",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (Decimal::ZERO, Decimal::ZERO));
    let set = |start: i32, quantity: i32, scrapped: i32| {
        sqlx::query(
            "UPDATE work_order SET start_qty = $2, quantity = $3, scrapped_quantity = $4
             WHERE id = $1",
        )
        .bind(job.id)
        .bind(start)
        .bind(quantity)
        .bind(scrapped)
        .execute(&pool)
    };
    set(100, 95, 5).await?;
    violated(set(100, 95, 6).await, "work_order_units_left_check");
    set(100, 92, 8).await?;
    set(100, 0, 100).await?;
    violated(set(100, 0, -1).await, "work_order_scrapped_quantity_check");
    let operation = sqlx::query("UPDATE work_order_operation SET scrapped_quantity = -1")
        .execute(&pool)
        .await;
    violated(operation, "work_order_operation_scrapped_quantity_check");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_simulation_result_can_have_the_scrapped_value_and_the_reduced_orders(
    pool: PgPool,
) -> TestResult {
    let columns: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name::text, data_type::text, is_nullable::text
         FROM information_schema.columns WHERE table_name = 'sim_result'
           AND column_name IN ('scrapped_value', 'reduced_orders') ORDER BY column_name",
    )
    .fetch_all(&pool)
    .await?;
    let expected = [
        ("reduced_orders", "integer", "YES"),
        ("scrapped_value", "numeric", "YES"),
    ];
    let columns: Vec<_> = columns
        .iter()
        .map(|(name, kind, null)| (name.as_str(), kind.as_str(), null.as_str()))
        .collect();
    assert_eq!(columns, expected);
    Ok(())
}

/// One input line of a work order and the need that is left after a loss.
struct Need {
    expected: &'static str,
    per_unit: Option<&'static str>,
    component_yield_pct: &'static str,
    consumed: &'static str,
    rate: &'static str,
    whole: bool,
    start: i32,
    scrapped: i32,
    left: &'static str,
}

const NEED: Need = Need {
    expected: "204",
    per_unit: None,
    component_yield_pct: "100",
    consumed: "0",
    rate: "1",
    whole: true,
    start: 100,
    scrapped: 0,
    left: "204",
};

#[sqlx::test(migrations = "../../migrations")]
async fn the_need_of_fewer_units_rounds_up_once(pool: PgPool) -> TestResult {
    let adjusted = Need {
        expected: "163.2",
        component_yield_pct: "80",
        scrapped: 8,
        ..NEED
    };
    // 0.5 for each unit. The frozen need of 3 units is 2.
    let half = Need {
        expected: "2",
        per_unit: Some("0.5"),
        start: 3,
        scrapped: 1,
        ..NEED
    };
    let dozen = Need {
        expected: "1",
        rate: "12",
        start: 3,
        scrapped: 1,
        ..NEED
    };
    let sixty = Need {
        expected: "62",
        per_unit: Some("1.02"),
        start: 60,
        scrapped: 10,
        ..NEED
    };
    let cases = [
        Need {
            left: "188",
            ..adjusted
        },
        Need {
            left: "187.68",
            whole: false,
            ..adjusted
        },
        Need {
            left: "88",
            consumed: "100",
            ..adjusted
        },
        Need {
            left: "0",
            consumed: "190",
            ..adjusted
        },
        Need { left: "1", ..half },
        // Without the ratio of the BOM, the rounded need gives one part more.
        Need {
            left: "2",
            per_unit: None,
            ..half
        },
        // Somebody changed the expected quantity. The ratio does not fit any more.
        Need {
            left: "3",
            expected: "4",
            ..half
        },
        Need { left: "8", ..dozen },
        Need {
            left: "51",
            ..sixty
        },
        Need {
            left: "52",
            per_unit: None,
            ..sixty
        },
        Need {
            left: "0",
            scrapped: 60,
            ..sixty
        },
        // A third of a unit for each unit, in kg.
        Need {
            expected: "1",
            start: 3,
            scrapped: 1,
            whole: false,
            left: "0.666667",
            ..NEED
        },
        // The manual total still needs five parts before the two issues.
        Need {
            expected: "4",
            start: 0,
            component_yield_pct: "80",
            consumed: "2",
            left: "3",
            ..NEED
        },
        // Without a loss, the need is the one of today, also if nothing is left.
        Need {
            expected: "4",
            component_yield_pct: "98.039216",
            consumed: "2",
            left: "3",
            ..NEED
        },
        Need {
            expected: "4",
            consumed: "4.5",
            whole: false,
            left: "-0.5",
            ..NEED
        },
    ];
    let p = plant(&pool, 100, 100).await?;
    let item = p.f.item("motor").await?;
    p.f.work_order_input(p.paint, 1, item, 1, 0, 100).await?;
    let mut db = pool.acquire().await?;
    for (i, n) in cases.iter().enumerate() {
        sqlx::query("UPDATE unit_of_measure_type SET whole_units=$1")
            .bind(n.whole)
            .execute(&mut *db)
            .await?;
        sqlx::query("UPDATE work_order SET start_qty=$1,quantity=$1-$2,scrapped_quantity=$2")
            .bind(Decimal::from(n.start))
            .bind(Decimal::from(n.scrapped))
            .execute(&mut *db)
            .await?;
        sqlx::query("UPDATE work_order_operation SET scrapped_quantity=$1 WHERE id=$2")
            .bind(Decimal::from(n.scrapped))
            .bind(p.job.operation)
            .execute(&mut *db)
            .await?;
        sqlx::query(
            "UPDATE work_order_operation_line SET expected_quantity=$1,quantity_per_unit=$2,
            component_yield_pct=$3,consumed_quantity=$4,uom_id=$5",
        )
        .bind(dec(n.expected))
        .bind(n.per_unit.map(dec))
        .bind(dec(n.component_yield_pct))
        .bind(dec(n.consumed))
        .bind(if n.rate == "12" { p.f.case } else { p.f.uom })
        .execute(&mut *db)
        .await?;
        let progress = wamn_mrp::progress::Progress::read(&mut db).await?;
        let rows = progress.parts(&mut db, "UTC", at(0).date_naive()).await?;
        let part = rows[0].part.ok_or("missing component")?;
        assert_eq!(part.line_rate, dec(n.rate));
        assert_eq!(
            rows[0].quantity,
            Some(dec(n.left).max(Decimal::ZERO)),
            "case {i}"
        );
        if dec(n.left) < Decimal::ZERO {
            assert_eq!(part.expected - part.used, dec(n.left));
            assert!(!rows[0].open);
        }
    }
    // An unknown unit or quantity stays unknown. Zero would hide the error of the line.
    for (expected, rate, scrapped) in [
        (Some(4), None, 0),
        (Some(4), None, 1),
        (Some(4), None, 5),
        (None, Some(1), 1),
        (None, Some(1), 5),
    ] {
        sqlx::query("UPDATE work_order_operation SET scrapped_quantity=$1 WHERE id=$2")
            .bind(Decimal::from(scrapped))
            .bind(p.job.operation)
            .execute(&mut *db)
            .await?;
        sqlx::query("UPDATE work_order SET start_qty=5,quantity=5-$1,scrapped_quantity=$1")
            .bind(Decimal::from(scrapped))
            .execute(&mut *db)
            .await?;
        sqlx::query("UPDATE work_order_operation_line SET expected_quantity=$1,uom_id=$2,quantity_per_unit=1,consumed_quantity=0")
            .bind(expected.map(Decimal::from)).bind(rate.map(|_|p.f.uom)).execute(&mut *db).await?;
        let progress = wamn_mrp::progress::Progress::read(&mut db).await?;
        let left = progress.parts(&mut db, "UTC", at(0).date_naive()).await?[0].quantity;
        assert_eq!(left, None);
    }
    Ok(())
}

/// A job for pumps with two operations. Its numbers are test-WO-10 and test-WO-20.
struct Plant {
    f: Fixture,
    pump: Uuid,
    job: WorkOrder,
    /// The second operation of the job.
    paint: WorkOrder,
}

async fn plant(pool: &PgPool, start: i32, quantity: i32) -> sqlx::Result<Plant> {
    let f = Fixture::new(pool.clone()).await?;
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = true")
        .execute(pool)
        .await?;
    let pump = f.item("pump").await?;
    let job = f.work_order("WO", pump, quantity, 0, 0, 4).await?;
    sqlx::query("UPDATE work_order SET start_qty = $1")
        .bind(Decimal::from(start))
        .execute(pool)
        .await?;
    sqlx::query("UPDATE work_order_operation SET quantity = $1")
        .bind(Decimal::from(start))
        .execute(pool)
        .await?;
    let paint = second_operation(&f, job).await?;
    Ok(Plant {
        f,
        pump,
        job,
        paint,
    })
}

async fn second_operation(f: &Fixture, job: WorkOrder) -> sqlx::Result<WorkOrder> {
    let operation = sqlx::query_scalar(
        "INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, quantity, uom_id,
              planned_start_at, planned_end_at, type_id, status_id)
         SELECT o.work_order_id, 20, w.number || '-20', o.work_center_id, o.quantity, o.uom_id,
                o.planned_start_at, o.planned_end_at, o.type_id, o.status_id
         FROM work_order_operation o JOIN work_order w ON w.id = o.work_order_id
         WHERE o.id = $1 RETURNING id",
    )
    .bind(job.operation)
    .fetch_one(&f.pool)
    .await?;
    Ok(WorkOrder { operation, ..job })
}

impl Plant {
    fn scrap(&self, at_operation: WorkOrder, quantity: impl Into<Decimal>) -> PostScrap {
        PostScrap {
            work_order_id: at_operation.id,
            operation_id: at_operation.operation,
            quantity: quantity.into(),
            uom_id: self.f.uom,
            scrapped_at: at(2),
            consumptions: vec![],
        }
    }

    fn build(&self, quantity: i32, consumptions: Vec<Consumption>) -> PostBuild {
        PostBuild {
            work_order_id: self.job.id,
            completed_quantity: quantity.into(),
            uom_id: self.f.uom,
            location_id: self.f.site.bin,
            completed_at: at(2),
            consumptions,
        }
    }

    fn uses(&self, input: Uuid, stock: &str, quantity: impl Into<Decimal>) -> Consumption {
        Consumption {
            input_line_id: input,
            inventory_id: stock.into(),
            quantity: quantity.into(),
            uom_id: self.f.uom,
        }
    }

    /// Adds two motors for each unit to an operation, with an allowance of two percent.
    async fn motors(&self, operation: WorkOrder) -> sqlx::Result<(Uuid, Uuid)> {
        let motor = self.f.item("motor").await?;
        let line = self
            .f
            .work_order_input(operation, 1, motor, 200, 0, Decimal::new(98_039_216, 6))
            .await?;
        Ok((motor, line))
    }
}

/// Order quantity, scrap of the order and of its two operations, and the status.
async fn state(pool: &PgPool) -> sqlx::Result<(i32, i32, i32, i32, String)> {
    sqlx::query_as(
        "SELECT w.quantity::int, w.scrapped_quantity::int,
                sum(o.scrapped_quantity) FILTER (WHERE o.line_number = 10)::int,
                sum(o.scrapped_quantity) FILTER (WHERE o.line_number = 20)::int, s.code
         FROM work_order w JOIN work_order_status s ON s.id = w.status_id
         JOIN work_order_operation o ON o.work_order_id = w.id
         WHERE w.number = 'test-WO' GROUP BY w.id, s.code",
    )
    .fetch_one(pool)
    .await
}

async fn rows(pool: &PgPool) -> sqlx::Result<String> {
    sqlx::query_scalar(
        "SELECT jsonb_build_array(
            (SELECT jsonb_agg(w ORDER BY id) FROM work_order w),
            (SELECT jsonb_agg(o ORDER BY id) FROM work_order_operation o),
            (SELECT jsonb_agg(l ORDER BY id) FROM work_order_operation_line l),
            (SELECT jsonb_agg(i ORDER BY id) FROM inventory i),
            (SELECT jsonb_agg(a ORDER BY id) FROM allocation a),
            (SELECT jsonb_agg(l ORDER BY id) FROM allocation_line l)
         )::text",
    )
    .fetch_one(pool)
    .await
}

async fn refused(
    pool: &PgPool,
    request: PostScrap,
    check: impl FnOnce(&Error) -> bool,
) -> TestResult<String> {
    let before = rows(pool).await?;
    let result = post_scrap(pool, request).await;
    let Err(error) = result else {
        return Err(format!("expected a refusal, got {result:?}").into());
    };
    assert!(check(&error), "{error}");
    assert_eq!(rows(pool).await?, before, "{error}");
    let text = error.to_string();
    Ok(text.lines().next().unwrap_or_default().to_owned())
}

/// Status, quantity and consumed quantity of a reservation.
async fn reserved(pool: &PgPool, id: Uuid) -> sqlx::Result<(String, Decimal, Decimal)> {
    sqlx::query_as(
        "SELECT s.code, l.quantity, l.consumed_quantity FROM allocation_line l
         JOIN allocation_line_status s ON s.id = l.status_id WHERE l.id = $1",
    )
    .bind(id)
    .fetch_one(pool)
    .await
}

fn active(quantity: i32) -> (String, Decimal, Decimal) {
    ("active".into(), quantity.into(), Decimal::ZERO)
}

/// Reservations that a posting freed, as allocation line and quantity.
fn freed(outcome: &ScrapOutcome) -> Vec<(Uuid, Decimal)> {
    outcome
        .freed
        .iter()
        .map(|f| (f.allocation_line_id, f.quantity))
        .collect()
}

/// The open need of an input line that MRP reads, or nothing without a need.
async fn need(pool: &PgPool, line: Uuid) -> TestResult<Option<Decimal>> {
    let snapshot = snapshot(pool).await?;
    Ok(snapshot
        .demands
        .iter()
        .find(|d| d.demand == DemandRef::WorkOrderOperationLine(ExtKey(line.to_string())))
        .map(|d| d.quantity))
}

async fn snapshot(pool: &PgPool) -> TestResult<PlanningSnapshot> {
    let options = ExtractOptions::new(snapshot_at());
    Ok(extract(pool, &options).await?.snapshot)
}

// Test 3 of the order.
#[sqlx::test(migrations = "../../migrations")]
async fn only_more_scrap_than_planned_reduces_the_order(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 95).await?;
    let outcome = post_scrap(&pool, p.scrap(p.job, 3)).await?;
    assert_eq!(
        (outcome.quantity, outcome.scrapped_quantity, outcome.closed),
        (95.into(), 3.into(), false)
    );
    assert_eq!(state(&pool).await?, (95, 3, 3, 0, "open".into()));
    let outcome = post_scrap(&pool, p.scrap(p.paint, 5)).await?;
    assert_eq!(
        (outcome.quantity, outcome.scrapped_quantity, outcome.closed),
        (92.into(), 8.into(), false)
    );
    assert_eq!(state(&pool).await?, (92, 8, 3, 5, "open".into()));
    let start: Decimal = sqlx::query_scalar("SELECT start_qty FROM work_order")
        .fetch_one(&pool)
        .await?;
    assert_eq!(start, Decimal::from(100));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn one_posting_gives_the_same_quantity_as_two(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 95).await?;
    // Eight pieces are no exact number of cases, but the unit of the order counts.
    let outcome = post_scrap(&pool, p.scrap(p.job, 8)).await?;
    assert_eq!(outcome.quantity, Decimal::from(92));
    let mut dozen = p.scrap(p.job, 1);
    dozen.uom_id = p.f.case;
    let outcome = post_scrap(&pool, dozen).await?;
    assert_eq!(
        (outcome.quantity, outcome.scrapped_quantity),
        (80.into(), 20.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn refused_scrap_changes_no_row(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 95).await?;
    let other = p.f.work_order("other", p.pump, 10, 0, 0, 4).await?;
    post_scrap(&pool, p.scrap(p.job, 3)).await?;
    let text = refused(&pool, p.scrap(p.job, 98), Error::is_scrap_above_process).await?;
    assert_eq!(
        text,
        "cannot scrap 98 units of work order test-WO, because only 97 units are in process"
    );
    let text = refused(&pool, p.scrap(p.job, dec("0.5")), Error::is_fraction).await?;
    assert_eq!(
        text,
        "quantity: test-WO has 0.5 test-units-each, but item test-pump has whole units."
    );
    refused(&pool, p.scrap(p.job, 0), Error::is_invalid_quantity).await?;
    refused(&pool, p.scrap(p.job, -1), Error::is_invalid_quantity).await?;
    let mut request = p.scrap(p.job, 1);
    request.uom_id = p.f.units("weight").await?.0;
    refused(&pool, request, Error::is_wrong_uom).await?;
    for operation in [Uuid::nil(), other.operation] {
        let wrong = WorkOrder { operation, ..p.job };
        refused(&pool, p.scrap(wrong, 1), Error::is_unknown_id).await?;
    }
    let missing = WorkOrder {
        id: Uuid::nil(),
        ..p.job
    };
    refused(&pool, p.scrap(missing, 1), Error::is_unknown_id).await?;
    // All units that are left are good units.
    post_build(&pool, p.build(97, vec![])).await?;
    refused(&pool, p.scrap(p.paint, 1), Error::is_scrap_above_process).await?;
    sqlx::query(
        "UPDATE work_order SET status_id = (SELECT id FROM work_order_status WHERE code = 'closed')",
    )
    .execute(&pool)
    .await?;
    refused(&pool, p.scrap(p.job, 1), Error::is_closed).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_closed_operation_can_still_report_scrap(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    sqlx::query(
        "UPDATE work_order_operation SET status_id =
             (SELECT id FROM work_order_operation_status WHERE code = 'closed') WHERE id = $1",
    )
    .bind(p.job.operation)
    .execute(&pool)
    .await?;
    let outcome = post_scrap(&pool, p.scrap(p.job, 8)).await?;
    assert_eq!(outcome.quantity, Decimal::from(92));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn later_operations_need_parts_for_the_units_left(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let (_, motors) = p.motors(p.paint).await?;
    let mut kilograms = p.f.clone();
    (kilograms.uom, _) = p.f.units("weight").await?;
    sqlx::query(
        "UPDATE unit_of_measure_type SET whole_units = false WHERE id =
             (SELECT uom_type_id FROM unit_of_measure WHERE id = $1)",
    )
    .bind(kilograms.uom)
    .execute(&pool)
    .await?;
    let grease = kilograms.item("grease").await?;
    let greases = kilograms
        .work_order_input(p.paint, 2, grease, dec("163.2"), 0, 80)
        .await?;
    assert_eq!(need(&pool, motors).await?, Some(204.into()));
    // The lost units of the last operation used their parts.
    post_scrap(&pool, p.scrap(p.paint, 8)).await?;
    assert_eq!(need(&pool, motors).await?, Some(204.into()));
    assert_eq!(need(&pool, greases).await?, Some(204.into()));
    post_scrap(&pool, p.scrap(p.job, 5)).await?;
    post_scrap(&pool, p.scrap(p.job, 3)).await?;
    assert_eq!(need(&pool, motors).await?, Some(188.into()));
    assert_eq!(need(&pool, greases).await?, Some(dec("187.68")));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn used_parts_count_against_the_smaller_need(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let motor = p.f.item("motor").await?;
    let line = p.f.work_order_input(p.paint, 1, motor, 200, 0, 100).await?;
    let stock = p.f.stock("motors", motor, 200).await?;
    post_build(&pool, p.build(50, vec![p.uses(line, &stock, 100)])).await?;
    post_scrap(&pool, p.scrap(p.job, 8)).await?;
    // 92 units need 184 motors.
    assert_eq!(need(&pool, line).await?, Some(84.into()));
    // More motors than the units left need. The rest of the order needs none.
    post_build(&pool, p.build(1, vec![p.uses(line, &stock, 90)])).await?;
    assert_eq!(need(&pool, line).await?, None);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn reservations_above_the_smaller_need_become_free(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let motor = p.f.item("motor").await?;
    let line = p.f.work_order_input(p.paint, 1, motor, 200, 0, 100).await?;
    let cutting = p.f.work_order_input(p.job, 1, motor, 100, 0, 100).await?;
    let stock = p.f.stock("motors", motor, 250).await?;
    let po = p.f.purchase_order("PO").await?;
    let purchase = p.f.purchase_line(po, 1, motor, 50, 0, 2).await?;
    let allocation = p.f.allocation("parts").await?;
    let lock = async |number, supply, demand, quantity: i32| {
        let demand = Demand::WorkInput(demand);
        p.f.lock(allocation, number, motor, supply, demand, quantity)
            .await
    };
    let on_hand = lock(1, Supply::Inventory(&stock), line, 150).await?;
    let old = lock(2, Supply::Purchase(purchase, None), line, 40).await?;
    let new = lock(3, Supply::Purchase(purchase, None), line, 10).await?;
    let used = lock(4, Supply::Inventory(&stock), cutting, 100).await?;
    sqlx::query("UPDATE allocation_line SET created_at = $2 WHERE id = $1")
        .bind(new)
        .bind(at(1))
        .execute(&pool)
        .await?;
    // 92 units need 184. The newest reservation of a coming order goes first.
    let outcome = post_scrap(&pool, p.scrap(p.job, 8)).await?;
    assert_eq!(freed(&outcome), [(new, 10.into()), (old, 6.into())]);
    assert!(outcome.freed.iter().all(|f| f.uom_id == p.f.uom));
    assert_eq!(reserved(&pool, new).await?.0, "cancelled");
    assert_eq!(reserved(&pool, old).await?, active(34));
    assert_eq!(reserved(&pool, on_hand).await?, active(150));
    // The operation of the loss used the parts for all its units.
    assert_eq!(reserved(&pool, used).await?, active(100));
    // Then the stock.
    let outcome = post_scrap(&pool, p.scrap(p.job, 20)).await?;
    assert_eq!(freed(&outcome), [(old, 34.into()), (on_hand, 6.into())]);
    assert_eq!(reserved(&pool, on_hand).await?, active(144));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_partly_used_reservation_keeps_what_it_used(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let motor = p.f.item("motor").await?;
    let line = p.f.work_order_input(p.paint, 1, motor, 100, 0, 100).await?;
    let stock = p.f.stock("motors", motor, 100).await?;
    let allocation = p.f.allocation("parts").await?;
    let lock =
        p.f.lock(
            allocation,
            1,
            motor,
            Supply::Inventory(&stock),
            Demand::WorkInput(line),
            100,
        )
        .await?;
    post_build(&pool, p.build(40, vec![p.uses(line, &stock, 40)])).await?;
    let outcome = post_scrap(&pool, p.scrap(p.job, 10)).await?;
    assert_eq!(freed(&outcome), [(lock, 10.into())]);
    assert_eq!(
        reserved(&pool, lock).await?,
        ("active".into(), 90.into(), 40.into())
    );
    let outcome = post_scrap(&pool, p.scrap(p.job, 50)).await?;
    assert!(outcome.closed);
    assert_eq!(freed(&outcome), [(lock, 50.into())]);
    assert_eq!(
        reserved(&pool, lock).await?,
        ("closed".into(), 40.into(), 40.into())
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_reservation_in_cartons_keeps_whole_cartons(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let motor = p.f.item("motor").await?;
    let line = p.f.work_order_input(p.paint, 1, motor, 192, 0, 100).await?;
    let stock = p.f.stock("motors", motor, 200).await?;
    let mut cartons = p.f.clone();
    cartons.uom = p.f.case;
    let allocation = p.f.allocation("parts").await?;
    let (supply, demand) = (Supply::Inventory(&stock), Demand::WorkInput(line));
    let lock = cartons
        .lock(allocation, 1, motor, supply, demand, 16)
        .await?;
    // 95 units need 183 motors, which are 15.25 cartons.
    let outcome = post_scrap(&pool, p.scrap(p.job, 5)).await?;
    assert_eq!(freed(&outcome), [(lock, dec("0.75"))]);
    assert_eq!(outcome.freed[0].uom_id, p.f.case);
    // 94 units need 181 motors. No exact number of cartons has them, and 15 cartons are 180.
    post_scrap(&pool, p.scrap(p.job, 1)).await?;
    assert_eq!(reserved(&pool, lock).await?, active(15));
    // 6 units need 12 motors, which is one carton. 5 units need less than one.
    post_scrap(&pool, p.scrap(p.job, 88)).await?;
    assert_eq!(reserved(&pool, lock).await?, active(1));
    post_scrap(&pool, p.scrap(p.job, 1)).await?;
    assert_eq!(reserved(&pool, lock).await?.0, "cancelled");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_reservation_on_both_sides_is_freed_only_once(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let line =
        p.f.work_order_input(p.paint, 1, p.pump, 100, 0, 100)
            .await?;
    let allocation = p.f.allocation("pumps").await?;
    let lock =
        p.f.lock(
            allocation,
            1,
            p.pump,
            Supply::Work(p.job.id),
            Demand::WorkInput(line),
            100,
        )
        .await?;
    let outcome = post_scrap(&pool, p.scrap(p.job, 8)).await?;
    assert_eq!(freed(&outcome), [(lock, 8.into())]);
    assert_eq!(reserved(&pool, lock).await?, active(92));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_last_needs_lose_the_output_first(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let sales = p.f.sales_order("SO").await?;
    let allocation = p.f.allocation("pumps").await?;
    let mut locks = Vec::new();
    for (number, need, quantity) in [(1, 9, 40), (2, 5, 60)] {
        let sale =
            p.f.sales_line(sales, number, p.pump, quantity, 0, need)
                .await?;
        let demand = Demand::Sales(sale, None);
        let supply = Supply::Work(p.job.id);
        locks.push(
            p.f.lock(allocation, number, p.pump, supply, demand, quantity)
                .await?,
        );
    }
    let outcome = post_scrap(&pool, p.scrap(p.paint, 8)).await?;
    assert_eq!(freed(&outcome), [(locks[0], 8.into())]);
    assert_eq!(reserved(&pool, locks[0]).await?, active(32));
    assert_eq!(reserved(&pool, locks[1]).await?, active(60));
    // The sale of day 5 already has 50 of its pumps from the stock.
    post_build(&pool, p.build(50, vec![])).await?;
    let outcome = post_scrap(&pool, p.scrap(p.paint, 35)).await?;
    assert_eq!(
        freed(&outcome),
        [(locks[0], 32.into()), (locks[1], 3.into())]
    );
    assert_eq!(reserved(&pool, locks[1]).await?, active(7));
    Ok(())
}

async fn balance(pool: &PgPool, stock: &str) -> sqlx::Result<Decimal> {
    sqlx::query_scalar("SELECT quantity FROM inventory WHERE id = $1")
        .bind(stock)
        .fetch_one(pool)
        .await
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_order_without_units_closes_and_frees_everything(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 95).await?;
    let motor = p.f.item("motor").await?;
    let line = p.f.work_order_input(p.paint, 1, motor, 100, 0, 100).await?;
    let stock = p.f.stock("motors", motor, 100).await?;
    let sale = p.f.sales_order("SO").await?;
    let sale = p.f.sales_line(sale, 1, p.pump, 95, 0, 5).await?;
    let allocation = p.f.allocation("all").await?;
    let (supply, demand) = (Supply::Inventory(&stock), Demand::WorkInput(line));
    p.f.lock(allocation, 1, motor, supply, demand, 100).await?;
    let (supply, demand) = (Supply::Work(p.job.id), Demand::Sales(sale, None));
    p.f.lock(allocation, 2, p.pump, supply, demand, 95).await?;
    let outcome = post_scrap(&pool, p.scrap(p.job, 100)).await?;
    assert_eq!(
        (outcome.quantity, outcome.scrapped_quantity, outcome.closed),
        (0.into(), 100.into(), true)
    );
    assert_eq!(state(&pool).await?, (0, 100, 100, 0, "closed".into()));
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM allocation_line l
         JOIN allocation_line_status s ON s.id = l.status_id WHERE s.active",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(active, 0);
    // The motors did not reach an operation, so they are free stock.
    assert_eq!(balance(&pool, &stock).await?, Decimal::from(100));
    let next = snapshot(&pool).await?;
    assert!(next.supplies.is_empty());
    assert_eq!(next.demands.len(), 1, "only the sale is left");
    Ok(())
}

/// A sale of 100 motors on day 20. A motor needs one bought wire.
async fn motors(pool: &PgPool) -> TestResult<(Plant, Uuid, Uuid, String)> {
    let p = plant(pool, 100, 100).await?;
    let wire = p.f.item("wire").await?;
    p.f.buy(wire, 1).await?;
    let bom = p.f.bom("motor", p.pump).await?;
    p.f.component(bom, 1, wire, 1, 100).await?;
    p.f.make(p.pump, bom, 2).await?;
    let line = p.f.work_order_input(p.job, 1, wire, 100, 0, 100).await?;
    let stock = p.f.stock("wires", wire, 100).await?;
    let sale = p.f.sales_order("SO").await?;
    p.f.sales_line(sale, 1, p.pump, 100, 0, 20).await?;
    Ok((p, wire, line, stock))
}

/// Publishes a plan and returns the planned quantity of each item.
async fn planned(pool: &PgPool) -> TestResult<Vec<(String, i32)>> {
    let options = RunOptions {
        extract: ExtractOptions::new(snapshot_at()),
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    };
    let run_id = run(pool, &options).await?.run_id;
    Ok(sqlx::query_as(
        "SELECT i.number, o.quantity::int FROM mrp_planned_order o
         JOIN item i ON i.id = o.item_id WHERE o.mrp_run_id = $1 ORDER BY i.number, o.id",
    )
    .bind(run_id)
    .fetch_all(pool)
    .await?)
}

fn plan_of(rows: &[(&str, i32)]) -> Vec<(String, i32)> {
    rows.iter()
        .map(|&(n, q)| (format!("test-{n}"), q))
        .collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn used_parts_of_a_lost_order_are_planned_again(pool: PgPool) -> TestResult {
    let (p, _, line, stock) = motors(&pool).await?;
    assert_eq!(planned(&pool).await?, []);
    let mut request = p.scrap(p.job, 100);
    request.consumptions = vec![p.uses(line, &stock, 60), p.uses(line, &stock, 40)];
    assert!(post_scrap(&pool, request).await?.closed);
    assert_eq!(balance(&pool, &stock).await?, Decimal::ZERO);
    let used: Decimal =
        sqlx::query_scalar("SELECT consumed_quantity FROM work_order_operation_line")
            .fetch_one(&pool)
            .await?;
    assert_eq!(used, Decimal::from(100));
    assert_eq!(
        planned(&pool).await?,
        plan_of(&[("pump", 100), ("wire", 100)])
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn parts_that_nobody_posts_stay_in_stock(pool: PgPool) -> TestResult {
    let (p, _, _, _) = motors(&pool).await?;
    assert!(post_scrap(&pool, p.scrap(p.job, 100)).await?.closed);
    assert_eq!(planned(&pool).await?, plan_of(&[("pump", 100)]));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn an_order_with_good_units_closes_with_its_last_loss(pool: PgPool) -> TestResult {
    let (p, _, line, stock) = motors(&pool).await?;
    post_build(&pool, p.build(92, vec![p.uses(line, &stock, 92)])).await?;
    let mut request = p.scrap(p.paint, 8);
    request.consumptions = vec![p.uses(line, &stock, 8)];
    let outcome = post_scrap(&pool, request).await?;
    assert_eq!((outcome.quantity, outcome.closed), (92.into(), true));
    assert_eq!(balance(&pool, &stock).await?, Decimal::ZERO);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_wrong_consumption_refuses_the_scrap(pool: PgPool) -> TestResult {
    let (p, wire, line, stock) = motors(&pool).await?;
    let mut away = p.f.clone();
    away.site = p.f.site("away", p.f.site.subsidiary, 127).await?;
    let remote = away.stock("remote", wire, 100).await?;
    let mut request = p.scrap(p.job, 100);
    request.consumptions = vec![p.uses(line, &stock, dec("0.5"))];
    refused(&pool, request.clone(), Error::is_fraction).await?;
    request.consumptions = vec![p.uses(line, &stock, 50), p.uses(line, &remote, 50)];
    refused(&pool, request.clone(), Error::is_invalid_location).await?;
    request.consumptions = vec![p.uses(line, &stock, 101)];
    refused(&pool, request.clone(), Error::is_insufficient_stock).await?;
    request.consumptions = vec![p.uses(Uuid::nil(), &stock, 1)];
    refused(&pool, request, Error::is_unknown_id).await?;
    Ok(())
}

// The replacement of the lost units is planned once, also after the planner firmed it.
#[sqlx::test(migrations = "../../migrations")]
async fn the_next_run_plans_only_the_missing_units(pool: PgPool) -> TestResult {
    let (p, _, line, _) = motors(&pool).await?;
    // The wires go in at the second operation, so the lost units used none.
    sqlx::query("UPDATE work_order_operation_line SET work_order_operation_id = $2 WHERE id = $1")
        .bind(line)
        .bind(p.paint.operation)
        .execute(&pool)
        .await?;
    post_scrap(&pool, p.scrap(p.job, 8)).await?;
    assert_eq!(planned(&pool).await?, plan_of(&[("pump", 8)]));
    let order: Uuid = sqlx::query_scalar(
        "SELECT o.id FROM mrp_planned_order o
         JOIN mrp_planning_control c ON c.authoritative_run_id = o.mrp_run_id",
    )
    .fetch_one(&pool)
    .await?;
    let firm = firm_planned_order(&pool, order).await?.id;
    assert_eq!(planned(&pool).await?, []);
    convert_firm_planned_order(&pool, firm).await?;
    assert_eq!(planned(&pool).await?, []);
    let supply = snapshot(&pool).await?.supplies;
    let job = supply.iter().find(|s| s.id.0 == p.job.id.to_string());
    let job = job.ok_or("the job is no supply")?;
    assert_eq!((job.remaining_qty, job.start_qty), (92.into(), None));
    assert!(job.started, "somebody worked on the lost units");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_supply_starts_the_units_that_are_left(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 90).await?;
    post_scrap(&pool, p.scrap(p.job, 3)).await?;
    let supplies = snapshot(&pool).await?.supplies;
    assert_eq!(supplies[0].remaining_qty, Decimal::from(90));
    assert_eq!(supplies[0].start_qty, Some(97.into()));
    // One unit takes one hour. A day has eight hours, so 97 units need 13 days.
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(), 'day', 'Day');
         INSERT INTO work_center_shift_calendar
             SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window SELECT uuidv7(), id, d, '06:00', '14:00', NULL
             FROM shift_calendar CROSS JOIN generate_series(0, 6) d;
         UPDATE work_order SET planned_start_at = NULL, planned_end_at = NULL;
         UPDATE work_order_operation SET run_rate = 1;
         UPDATE work_order_operation SET run_rate = 1000000 WHERE line_number = 20",
    )
    .execute(&pool)
    .await?;
    let supplies = snapshot(&pool).await?.supplies;
    assert_eq!(supplies[0].remaining_run_days, Some(13));
    post_scrap(&pool, p.scrap(p.job, 17)).await?;
    let supplies = snapshot(&pool).await?.supplies;
    assert_eq!(supplies[0].remaining_run_days, Some(11));
    Ok(())
}

/// Plans, firms and converts one job with two operations of one hour for each unit.
async fn converted(pool: &PgPool, start: i32) -> TestResult<(Plant, Bom, CapacityInput)> {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let bom = f.bom("pump", pump).await?;
    f.make(pump, bom, 2).await?;
    sqlx::raw_sql(
        "INSERT INTO shift_calendar VALUES (uuidv7(), 'day', 'Day');
         INSERT INTO work_center_shift_calendar
             SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c;
         INSERT INTO shift_calendar_window SELECT uuidv7(), id, d, '06:00', '22:00', NULL
             FROM shift_calendar CROSS JOIN generate_series(0, 6) d;
         INSERT INTO bom_operation
             (bom_revision_id, line_number, number, work_center_id, type_id, status_id)
             SELECT bom_revision_id, 20, 'paint', work_center_id, type_id, status_id
             FROM bom_operation;
         UPDATE bom_operation SET run_rate = 1, setup_time = 0;
         UPDATE system_setting SET capacity_limit_pct = 100",
    )
    .execute(pool)
    .await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, pump, start, 0, 10).await?;
    let options = RunOptions {
        extract: ExtractOptions {
            plan_capacity: Some(true),
            ..ExtractOptions::new(snapshot_at())
        },
        run_type: RunType::Authoritative,
        snapshot_uri: None,
    };
    let run_id = run(pool, &options).await?.run_id;
    let order = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE mrp_run_id = $1")
        .bind(run_id)
        .fetch_one(pool)
        .await?;
    let firm = firm_planned_order(pool, order).await?.id;
    convert_firm_planned_order(pool, firm).await?;
    let steps: Vec<(Uuid, Uuid)> =
        sqlx::query_as("SELECT work_order_id, id FROM work_order_operation ORDER BY line_number")
            .fetch_all(pool)
            .await?;
    let step = |i: usize| WorkOrder {
        id: steps[i].0,
        operation: steps[i].1,
    };
    let p = Plant {
        f,
        pump,
        job: step(0),
        paint: step(1),
    };
    let input = hours(pool).await?;
    Ok((p, bom, input))
}

async fn hours(pool: &PgPool) -> TestResult<CapacityInput> {
    let options = ExtractOptions {
        plan_capacity: Some(true),
        ..ExtractOptions::new(snapshot_at())
    };
    let input = extract(pool, &options).await?.snapshot.capacity;
    Ok(input.ok_or("missing capacity")?)
}

fn booked(input: &CapacityInput) -> Vec<i64> {
    let steps = input.stored_operations.iter();
    steps.map(|step| step.days.values().sum()).collect()
}

#[sqlx::test(migrations = "../../migrations")]
async fn booked_days_of_a_converted_order_stay_valid_after_a_loss(pool: PgPool) -> TestResult {
    let (p, _, before) = converted(&pool, 16).await?;
    assert!(before.existing_orders.is_empty());
    assert_eq!(booked(&before), [16 * 3600, 16 * 3600]);
    post_scrap(&pool, p.scrap(p.job, 2)).await?;
    let after = hours(&pool).await?;
    assert!(
        after.existing_orders.is_empty(),
        "the days are placed again"
    );
    assert_eq!(booked(&after), [14 * 3600, 14 * 3600]);
    // Somebody changed the quantity by hand. Then the days do not count any more.
    sqlx::query("UPDATE work_order SET quantity = 12")
        .execute(&pool)
        .await?;
    let edited = hours(&pool).await?;
    assert!(edited.stored_operations.is_empty());
    assert_eq!(edited.existing_orders.len(), 1);
    Ok(())
}

// The example of 100 units with 8 lost at the first operation and 46 of 92 built.
#[sqlx::test(migrations = "../../migrations")]
async fn both_operations_have_the_same_units_left(pool: PgPool) -> TestResult {
    let (p, _, _) = converted(&pool, 100).await?;
    // Other dates, so that the hours come from the operations.
    sqlx::raw_sql(
        "UPDATE work_order SET planned_end_at = planned_end_at + interval '30 days';
         UPDATE work_order_operation SET setup_time = 60",
    )
    .execute(&pool)
    .await?;
    let seconds = |input: &CapacityInput| -> Vec<i64> {
        let steps = input.existing_orders[0].operations.iter();
        steps.map(|step| step.remaining_s).collect()
    };
    let hour = 3600;
    assert_eq!(
        seconds(&hours(&pool).await?),
        [60 + 100 * hour, 60 + 100 * hour]
    );
    // The first operation ran, so it needs no setup. The second one did not begin.
    post_scrap(&pool, p.scrap(p.job, 8)).await?;
    assert_eq!(seconds(&hours(&pool).await?), [92 * hour, 60 + 92 * hour]);
    post_build(&pool, p.build(46, vec![])).await?;
    assert_eq!(seconds(&hours(&pool).await?), [46 * hour, 46 * hour]);
    // Two units lost at the second operation passed the first one.
    post_scrap(&pool, p.scrap(p.paint, 2)).await?;
    assert_eq!(seconds(&hours(&pool).await?), [44 * hour, 44 * hour]);
    Ok(())
}

/// A pump whose BOM is for one case of twelve pumps, and its open firm order for 60 pumps.
async fn case_bom(pool: &PgPool) -> TestResult<(Fixture, Bom, Uuid)> {
    let f = Fixture::new(pool.clone()).await?;
    sqlx::query("UPDATE unit_of_measure_type SET whole_units = true")
        .execute(pool)
        .await?;
    let pump = f.item("pump").await?;
    sqlx::query("UPDATE item SET stock_uom_id = $2 WHERE id = $1")
        .bind(pump)
        .bind(f.case)
        .execute(pool)
        .await?;
    let bom = f.bom("pump", pump).await?;
    f.make(pump, bom, 2).await?;
    let part = async |label: &str, line, quantity: i32, pct| {
        let item = f.item(label).await?;
        f.buy(item, 1).await?;
        f.component(bom, line, item, quantity, pct).await?;
        Ok::<_, sqlx::Error>(item)
    };
    part("motor", 1, 12, dec("98.039216")).await?;
    part("bracket", 2, 6, Decimal::ONE_HUNDRED).await?;
    part("bolt", 3, 4, Decimal::ONE_HUNDRED).await?;
    let mut cases = f.clone();
    cases.uom = f.case;
    let screw = f.item("screw").await?;
    f.buy(screw, 1).await?;
    cases.component(bom, 4, screw, 1, 100).await?;
    let kit = f.item("kit").await?;
    let phantom = Policy {
        phantom: true,
        ..Policy::default()
    };
    f.policy(kit, phantom).await?;
    let kit_bom = f.bom("kit", kit).await?;
    f.make(kit, kit_bom, 1).await?;
    f.component(bom, 5, kit, 12, 100).await?;
    let seal = f.item("seal").await?;
    f.buy(seal, 1).await?;
    f.component(kit_bom, 1, seal, 2, 100).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, pump, 60, 0, 10).await?;
    planned(pool).await?;
    let order: Uuid = sqlx::query_scalar("SELECT id FROM mrp_planned_order WHERE item_id = $1")
        .bind(pump)
        .fetch_one(pool)
        .await?;
    let firm = firm_planned_order(pool, order).await?.id;
    Ok((f, bom, firm))
}

/// Expected quantity and ratio of each input line, by item.
async fn ratios(pool: &PgPool) -> sqlx::Result<Vec<(String, String, Option<String>)>> {
    sqlx::query_as(
        "SELECT i.number, trim_scale(l.expected_quantity)::text,
                trim_scale(l.quantity_per_unit)::text
         FROM work_order_operation_line l JOIN item i ON i.id = l.item_id ORDER BY i.number",
    )
    .fetch_all(pool)
    .await
}

fn ratio(item: &str, expected: &str, ratio: Option<&str>) -> (String, String, Option<String>) {
    let number = format!("test-{item}");
    (number, expected.into(), ratio.map(str::to_owned))
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_keeps_the_exact_ratio_of_each_part(pool: PgPool) -> TestResult {
    let (f, bom, firm) = case_bom(&pool).await?;
    let job = convert_firm_planned_order(&pool, firm).await?.order_id;
    assert_eq!(
        ratios(&pool).await?,
        [
            // A third has no exact decimal number.
            ratio("bolt", "20", None),
            ratio("bracket", "30", Some("0.5")),
            ratio("motor", "60", Some("1")),
            ratio("screw", "60", Some("1")),
            // The line below a phantom belongs to another BOM.
            ratio("seal", "120", None),
        ]
    );
    // 10 of 60 pumps are lost before the parts go in.
    sqlx::query("UPDATE work_order_operation SET line_number = 20 WHERE bom_operation_id = $1")
        .bind(bom.operation)
        .execute(&pool)
        .await?;
    let cutting: Uuid = sqlx::query_scalar(
        "INSERT INTO work_order_operation
             (work_order_id, line_number, number, work_center_id, type_id, status_id)
         SELECT work_order_id, 10, 'cutting', work_center_id, type_id, status_id
         FROM work_order_operation RETURNING id",
    )
    .fetch_one(&pool)
    .await?;
    let scrap = PostScrap {
        work_order_id: job,
        operation_id: cutting,
        quantity: 10.into(),
        uom_id: f.uom,
        scrapped_at: at(2),
        consumptions: vec![],
    };
    post_scrap(&pool, scrap).await?;
    let mut needs = Vec::new();
    let lines: Vec<(String, Uuid)> = sqlx::query_as(
        "SELECT i.number, l.id FROM work_order_operation_line l
         JOIN item i ON i.id = l.item_id ORDER BY i.number",
    )
    .fetch_all(&pool)
    .await?;
    for (item, line) in lines {
        needs.push((item, need(&pool, line).await?));
    }
    let expected = [
        ("bolt", 17),
        ("bracket", 25),
        ("motor", 51),
        ("screw", 50),
        ("seal", 100),
    ];
    assert_eq!(
        needs,
        expected.map(|(item, need)| (format!("test-{item}"), Some(need.into())))
    );
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn conversion_keeps_the_frozen_ratio_after_a_bom_change(pool: PgPool) -> TestResult {
    let (_, bom, firm) = case_bom(&pool).await?;
    sqlx::query(
        "UPDATE bom_operation_line SET quantity_per_unit = 24
         WHERE bom_operation_id = $1 AND line_number = 1",
    )
    .bind(bom.operation)
    .execute(&pool)
    .await?;
    convert_firm_planned_order(&pool, firm).await?;
    let stored = ratios(&pool).await?;
    assert_eq!(stored[1], ratio("bracket", "30", Some("0.5")));
    assert_eq!(stored[2], ratio("motor", "60", Some("1")));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn two_losses_at_the_same_time_share_the_units_in_process(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 95).await?;
    for (quantity, accepted) in [(3, 2), (60, 1)] {
        let barrier = Arc::new(Barrier::new(2));
        let mut calls = tokio::task::JoinSet::new();
        for operation in [p.job, p.paint] {
            let request = p.scrap(operation, quantity);
            let (pool, barrier) = (pool.clone(), barrier.clone());
            calls.spawn(async move {
                barrier.wait().await;
                post_scrap(&pool, request).await
            });
        }
        let mut posted = 0;
        while let Some(call) =
            tokio::time::timeout(Duration::from_secs(20), calls.join_next()).await?
        {
            match call? {
                Ok(_) => posted += 1,
                Err(error) => assert!(error.is_scrap_above_process(), "{error}"),
            }
        }
        assert_eq!(posted, accepted);
    }
    let (quantity, scrapped, first, second, _) = state(&pool).await?;
    assert_eq!((quantity, scrapped, first + second), (34, 66, 66));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_posting_that_waited_sees_that_the_order_closed(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 95).await?;
    let mut blocker = pool.begin().await?;
    sqlx::query("SELECT id FROM work_order FOR NO KEY UPDATE")
        .execute(&mut *blocker)
        .await?;
    let (db, request) = (pool.clone(), p.scrap(p.job, 100));
    let first = tokio::spawn(async move { post_scrap(&db, request).await });
    wait_for_locks(&pool, 1).await?;
    let (db, request) = (pool.clone(), p.scrap(p.paint, 1));
    let second = tokio::spawn(async move { post_scrap(&db, request).await });
    wait_for_locks(&pool, 2).await?;
    let (db, request) = (pool.clone(), p.build(1, vec![]));
    let build = tokio::spawn(async move { post_build(&db, request).await });
    wait_for_locks(&pool, 3).await?;
    blocker.rollback().await?;
    assert!(first.await??.closed);
    assert!(second.await?.is_err_and(|error| error.is_closed()));
    assert!(build.await?.is_err_and(|error| error.is_closed()));
    Ok(())
}

// A receipt locks the reservations and then the input lines. A loss locks them in the other
// order, and both can change the same reservation.
#[sqlx::test(migrations = "../../migrations")]
async fn losses_and_receipts_of_the_same_part_do_not_stop(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let motor = p.f.item("motor").await?;
    let line = p.f.work_order_input(p.paint, 1, motor, 100, 0, 100).await?;
    let po = p.f.purchase_order("PO").await?;
    let purchase = p.f.purchase_line(po, 1, motor, 100, 0, 2).await?;
    let allocation = p.f.allocation("parts").await?;
    let (supply, demand) = (Supply::Purchase(purchase, None), Demand::WorkInput(line));
    p.f.lock(allocation, 1, motor, supply, demand, 100).await?;
    for round in 1..=20 {
        let barrier = Arc::new(Barrier::new(2));
        let receipt = ReceivePoLine {
            line_id: purchase,
            release_id: None,
            quantity: 3.into(),
            uom_id: p.f.uom,
            location_id: p.f.site.bin,
            inspection: false,
            receipt_at: at(2),
        };
        let (db, wait) = (pool.clone(), barrier.clone());
        let receipt = tokio::spawn(async move {
            wait.wait().await;
            receive_po_line(&db, receipt).await
        });
        let (db, request) = (pool.clone(), p.scrap(p.job, 1));
        let loss = tokio::spawn(async move {
            barrier.wait().await;
            post_scrap(&db, request).await
        });
        receipt
            .await?
            .map_err(|e| format!("receipt {round}: {e}"))?;
        loss.await?.map_err(|e| format!("loss {round}: {e}"))?;
        // All motors that the units left need are reserved, on the stock or on the order.
        let reserved: Decimal = sqlx::query_scalar(
            "SELECT sum(l.quantity) FROM allocation_line l
             JOIN allocation_line_status s ON s.id = l.status_id WHERE s.active",
        )
        .fetch_one(&pool)
        .await?;
        assert_eq!(reserved, Decimal::from(100 - round));
    }
    Ok(())
}

// Each job makes the part of the other one, so each posting locks rows of both jobs.
#[sqlx::test(migrations = "../../migrations")]
async fn losses_and_builds_of_jobs_that_supply_each_other_do_not_stop(pool: PgPool) -> TestResult {
    let p = plant(&pool, 100, 100).await?;
    let f = &p.f;
    let motor = f.item("motor").await?;
    let other = f.work_order("other", motor, 100, 0, 0, 4).await?;
    let motors = f.work_order_input(p.paint, 1, motor, 100, 0, 100).await?;
    let pumps = f.work_order_input(other, 1, p.pump, 100, 0, 100).await?;
    let motor_stock = f.stock("motors", motor, 1000).await?;
    let pump_stock = f.stock("pumps", p.pump, 1000).await?;
    let allocation = f.allocation("both").await?;
    let mut number = 0;
    for (item, order, line, stock) in [
        (motor, other.id, motors, &motor_stock),
        (p.pump, p.job.id, pumps, &pump_stock),
    ] {
        for supply in [Supply::Work(order), Supply::Inventory(stock)] {
            number += 1;
            let demand = Demand::WorkInput(line);
            f.lock(allocation, number, item, supply, demand, 50).await?;
        }
    }
    for round in 0..15 {
        let barrier = Arc::new(Barrier::new(4));
        let mut calls = tokio::task::JoinSet::new();
        for (job, line, stock) in [(p.job, motors, &motor_stock), (other, pumps, &pump_stock)] {
            let consumptions = vec![p.uses(line, stock, 1)];
            let mut build = p.build(1, consumptions.clone());
            build.work_order_id = job.id;
            let mut scrap = p.scrap(job, 1);
            scrap.consumptions = consumptions;
            let (db, wait) = (pool.clone(), barrier.clone());
            calls.spawn(async move {
                wait.wait().await;
                post_build(&db, build).await.map(|_| ())
            });
            let (db, wait) = (pool.clone(), barrier.clone());
            calls.spawn(async move {
                wait.wait().await;
                post_scrap(&db, scrap).await.map(|_| ())
            });
        }
        while let Some(call) =
            tokio::time::timeout(Duration::from_secs(20), calls.join_next()).await?
        {
            call?.map_err(|error| format!("round {round}: {error}"))?;
        }
    }
    let totals: Vec<(Decimal, Decimal, Decimal)> = sqlx::query_as(
        "SELECT w.built_quantity, w.scrapped_quantity, l.consumed_quantity FROM work_order w
         JOIN work_order_operation o ON o.work_order_id = w.id
         JOIN work_order_operation_line l ON l.work_order_operation_id = o.id",
    )
    .fetch_all(&pool)
    .await?;
    assert_eq!(totals, [(15.into(), 15.into(), 30.into()); 2]);
    Ok(())
}

async fn wait_for_locks(pool: &PgPool, expected: i64) -> TestResult {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity
                 WHERE datname = current_database() AND wait_event_type = 'Lock'",
            )
            .fetch_one(pool)
            .await?;
            if waiting == expected {
                return Ok::<_, sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_run_does_not_wait_for_a_loss_and_a_unit_type_does(pool: PgPool) -> TestResult {
    let (p, _, line, stock) = motors(&pool).await?;
    // The scrap waits at the stock. It has written nothing that others can see.
    let mut blocker = pool.begin().await?;
    sqlx::query("SELECT id FROM inventory WHERE id = $1 FOR NO KEY UPDATE")
        .bind(&stock)
        .execute(&mut *blocker)
        .await?;
    let mut request = p.scrap(p.job, 8);
    request.consumptions = vec![p.uses(line, &stock, 8)];
    let db = pool.clone();
    let posting = tokio::spawn(async move { post_scrap(&db, request).await });
    wait_for_locks(&pool, 1).await?;
    let plan = tokio::time::timeout(Duration::from_secs(20), planned(&pool)).await??;
    assert_eq!(plan, []);
    let db = pool.clone();
    let change = tokio::spawn(async move {
        sqlx::query("UPDATE unit_of_measure_type SET whole_units = false")
            .execute(&db)
            .await
    });
    wait_for_locks(&pool, 2).await?;
    blocker.rollback().await?;
    posting.await??;
    change.await??;
    assert_eq!(planned(&pool).await?, plan_of(&[("pump", 8), ("wire", 8)]));
    Ok(())
}

// The user entered this allowance, so MRP of the app uses it also for a made part.
#[sqlx::test(migrations = "../../migrations")]
async fn a_stored_allowance_counts_for_a_made_part(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let motor = f.item("motor").await?;
    let bom = f.bom("pump", pump).await?;
    f.component(bom, 1, motor, 1, Decimal::new(90_909_091, 6))
        .await?;
    f.make(pump, bom, 1).await?;
    f.make(motor, f.bom("motor", motor).await?, 1).await?;
    let sale = f.sales_order("sale").await?;
    f.sales_line(sale, 1, pump, 100, 0, 20).await?;
    assert_eq!(
        planned(&pool).await?,
        plan_of(&[("motor", 110), ("pump", 100)])
    );
    Ok(())
}

/// 100 pumps with one motor each at both operations. The one lot of motors is reserved for
/// the second operation.
async fn reserved_for_the_next_operation(pool: &PgPool) -> TestResult<(Plant, Uuid, String, Uuid)> {
    let p = plant(pool, 100, 100).await?;
    let motor = p.f.item("motor").await?;
    let first = p.f.work_order_input(p.job, 1, motor, 100, 0, 100).await?;
    let second = p.f.work_order_input(p.paint, 1, motor, 100, 0, 100).await?;
    let stock = p.f.stock("motors", motor, 100).await?;
    let allocation = p.f.allocation("parts").await?;
    let (supply, demand) = (Supply::Inventory(&stock), Demand::WorkInput(second));
    let lock = p.f.lock(allocation, 1, motor, supply, demand, 100).await?;
    Ok((p, first, stock, lock))
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_lost_order_can_use_the_parts_that_it_had_reserved(pool: PgPool) -> TestResult {
    let (p, line, stock, lock) = reserved_for_the_next_operation(&pool).await?;
    let mut request = p.scrap(p.job, 100);
    request.consumptions = vec![p.uses(line, &stock, 100)];
    assert!(post_scrap(&pool, request).await?.closed);
    assert_eq!(balance(&pool, &stock).await?, Decimal::ZERO);
    assert_eq!(reserved(&pool, lock).await?.0, "cancelled");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_loss_uses_only_the_parts_that_it_makes_free(pool: PgPool) -> TestResult {
    let (p, line, stock, lock) = reserved_for_the_next_operation(&pool).await?;
    let mut request = p.scrap(p.job, 8);
    // The 92 pumps that are left need 92 of the 100 motors.
    request.consumptions = vec![p.uses(line, &stock, 9)];
    refused(&pool, request.clone(), Error::is_insufficient_stock).await?;
    request.consumptions = vec![p.uses(line, &stock, 8)];
    let outcome = post_scrap(&pool, request).await?;
    assert_eq!(freed(&outcome), [(lock, 8.into())]);
    assert_eq!(balance(&pool, &stock).await?, Decimal::from(92));
    assert_eq!(reserved(&pool, lock).await?, active(92));
    // A build frees nothing.
    let build = p.build(1, vec![p.uses(line, &stock, 1)]);
    let before = rows(&pool).await?;
    let result = post_build(&pool, build).await;
    assert!(result.is_err_and(|error| error.is_insufficient_stock()));
    assert_eq!(rows(&pool).await?, before);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn pieces_keep_what_whole_cartons_cannot_hold(pool: PgPool) -> TestResult {
    let p = plant(&pool, 96, 96).await?;
    let motor = p.f.item("motor").await?;
    let line = p.f.work_order_input(p.paint, 1, motor, 192, 0, 100).await?;
    let stock = p.f.stock("motors", motor, 200).await?;
    let allocation = p.f.allocation("parts").await?;
    let (supply, demand) = (Supply::Inventory(&stock), Demand::WorkInput(line));
    let mut cartons = p.f.clone();
    cartons.uom = p.f.case;
    let ten = cartons
        .lock(allocation, 1, motor, supply, demand, 10)
        .await?;
    let pieces = p.f.lock(allocation, 2, motor, supply, demand, 72).await?;
    // 58 pumps need 116 motors. 9 cartons have 108, and the pieces keep the other 8.
    let outcome = post_scrap(&pool, p.scrap(p.job, 38)).await?;
    assert_eq!(freed(&outcome), [(pieces, 64.into()), (ten, 1.into())]);
    assert_eq!(reserved(&pool, ten).await?, active(9));
    assert_eq!(reserved(&pool, pieces).await?, active(8));
    Ok(())
}

// PostgreSQL calls a function for each line if it cannot put its text into the statement.
// Then MRP reads the needs of all jobs five times slower, also without any scrap.
#[sqlx::test(migrations = "../../migrations")]
async fn the_statement_reads_input_facts_without_per_line_functions(pool: PgPool) -> TestResult {
    let plan: Vec<String> = sqlx::query_scalar(concat!(
        "EXPLAIN (VERBOSE) ",
        include_str!("../src/extract/open_inputs.sql")
    ))
    .bind("UTC")
    .bind(at(0).date_naive())
    .bind(None::<Uuid>)
    .fetch_all(&pool)
    .await?;
    let calls = |name: &str| plan.iter().filter(|line| line.contains(name)).count();
    assert!(calls("component_yield_pct") > 0);
    assert_eq!(calls("route_loss("), 0);
    assert_eq!((calls("open_part_need("), calls("open_need(")), (0, 0));
    Ok(())
}
