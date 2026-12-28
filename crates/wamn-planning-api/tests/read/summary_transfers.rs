//! Sales lines that a transfer supplies directly, and the transfers of a schedule.

use std::collections::BTreeMap;

use super::summary::{PATH, finish_and_summarize, schedule};
use super::{
    Fixture, PgPool, Policy, Result, SchedFixture, Uuid, Value, at, get, json, snapshot_at,
};

const TRANSIT: i32 = 2;

/// Creates a second site that gets its goods from the site of the fixture.
async fn destination(origin: &Fixture, subsidiary: Uuid) -> Result<Fixture> {
    let mut dest = origin.clone();
    dest.site = origin.site("dest", subsidiary, 127).await?;
    Ok(dest)
}

/// Adds an item that the origin makes and the destination gets by transfer.
async fn moved(origin: &Fixture, dest: &Fixture, label: &str, processing: i32) -> Result<Uuid> {
    let item = origin.item(label).await?;
    origin.make(item, origin.bom(label, item).await?, 1).await?;
    let policy = Policy {
        gr_processing_days: processing,
        ..Policy::default()
    };
    dest.policy(item, policy).await?;
    dest.transfer(item, origin.site.id, TRANSIT).await?;
    Ok(item)
}

async fn plan(pool: &PgPool, scope: Option<Uuid>) -> Result<Uuid> {
    let mut extract = wamn_mrp::ExtractOptions::new(snapshot_at());
    extract.scope_subsidiary_id = scope;
    let options = wamn_mrp::RunOptions {
        extract,
        run_type: if scope.is_some() {
            wamn_mrp::RunType::Simulation
        } else {
            wamn_mrp::RunType::Authoritative
        },
        snapshot_uri: None,
    };
    Ok(wamn_mrp::run(pool, &options).await?.run_id)
}

/// Schedules the MRP run without a limit on stations and reads the summary.
async fn summarize(s: &SchedFixture<'_>, mrp: Uuid) -> Result<Value> {
    let options = wamn_sched::RunOptions {
        run_type: wamn_sched::RunType::Simulation,
        extract: wamn_sched::ExtractOptions {
            horizon_end_at: at(20),
            capacity_mode: sched_core::CapacityMode::Infinite,
            material_mode: sched_core::MaterialConstraintMode::On,
            mrp_run_id: Some(mrp),
            ..s.options()
        },
    };
    let run = wamn_sched::run(&s.base.pool, &options).await?.run_id;
    get(&s.base.pool, &format!("{PATH}?run={run}")).await
}

async fn planned_transfers(pool: &PgPool, mrp: Uuid) -> Result<Vec<Uuid>> {
    Ok(sqlx::query_scalar(
        "SELECT id FROM mrp_planned_order WHERE mrp_run_id=$1 AND order_type='transfer' ORDER BY id",
    )
    .bind(mrp)
    .fetch_all(pool)
    .await?)
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_14_a_transfer_brings_the_goods_on_time_late_or_never(pool: PgPool) -> Result {
    let origin = Fixture::new(pool.clone()).await?;
    let dest = destination(&origin, origin.site.subsidiary).await?;
    let s = SchedFixture { base: &origin };
    let shifts = s.calendar("always").await?;
    s.exception(shifts, at(0), at(90), true).await?;
    s.resource(
        "machine",
        shifts,
        "work_center",
        Some(origin.site.work_center),
    )
    .await?;
    let sale = dest.sales_order("sale").await?;
    // Production starts on Day 1 and dispatch is planned on Day 2.
    for (line, (label, hours, processing)) in (1..).zip([
        // It arrives on Day 4 at midnight.
        ("early", 5, 0),
        // It arrives on Day 4 at 14:00. The transfer is late, but the sale is not.
        ("same-day", 38, 0),
        // It arrives on Day 5 at 14:00.
        ("late", 62, 0),
        // It arrives on Day 6, which is the need date. Goods processing ends on Day 8.
        ("processed", 86, 2),
        // The production does not fit in the horizon.
        ("blocked", 1000, 0),
    ]) {
        let item = moved(&origin, &dest, label, processing).await?;
        sqlx::query(
            "INSERT INTO sched_bom_operation_policy (bom_operation_id,fixed_run_s)
             SELECT o.id,$2 FROM bom_operation o JOIN bom_revision r ON r.id=o.bom_revision_id
             JOIN item_source i ON i.bom_id=r.bom_id WHERE i.item_id=$1",
        )
        .bind(item)
        .bind(hours * 3600)
        .execute(&pool)
        .await?;
        dest.sales_line(sale, line, item, 1, 0, 4 + processing)
            .await?;
    }
    let bought = dest.item("bought").await?;
    dest.buy(bought, 1).await?;
    dest.sales_line(sale, 6, bought, 1, 0, 4).await?;

    let mrp = plan(&pool, None).await?;
    let check = |summary: &Value, step: &str| {
        assert_eq!(
            summary["sales_lines"],
            json!({"total":6,"made":0,"transferred":5,"evaluated":4,"unscheduled":1,
                   "late":2,"average_days_late":1,"max_days_late":1}),
            "{step}"
        );
        // Without goods processing, the delays are 14, 38 and 62 hours.
        assert_eq!(
            summary["transfers"],
            json!({"total":5,"unscheduled":1,"late":3,"average_days_late":2,"max_days_late":3}),
            "{step}"
        );
    };
    check(&summarize(&s, mrp).await?, "planned");
    let mut firm = Vec::new();
    for id in planned_transfers(&pool, mrp).await? {
        firm.push(wamn_mrp::firm_planned_order(&pool, id).await?.id);
    }
    check(&summarize(&s, mrp).await?, "firm after MRP");
    check(
        &summarize(&s, plan(&pool, None).await?).await?,
        "firm before MRP",
    );
    for id in firm {
        wamn_mrp::convert_firm_planned_order(&pool, id).await?;
    }
    check(&summarize(&s, mrp).await?, "converted after MRP");
    check(
        &summarize(&s, plan(&pool, None).await?).await?,
        "converted before MRP",
    );
    Ok(())
}

/// How the stored schedule places one supply of a sales line.
#[derive(Debug, Clone, Copy)]
enum Placed {
    /// The goods are usable at this time.
    At(&'static str),
    /// The transfer has a trip, but nobody knows when the goods are usable.
    Unknown,
    /// The schedule has a row without times.
    Unscheduled,
}

#[sqlx::test(migrations = "../../migrations")]
async fn test_14_latest_direct_supply_and_first_midnight_decide(pool: PgPool) -> Result {
    use Placed::{At, Unknown, Unscheduled};

    let origin = Fixture::new(pool.clone()).await?;
    let dest = destination(&origin, origin.site.subsidiary).await?;
    wamn_mrp::set_planning_timezone(&pool, "Asia/Tokyo").await?;
    let route = dest.item("route").await?;
    dest.buy(route, 1).await?;
    let bom = dest.bom("route", route).await?;
    let sale = dest.sales_order("sale").await?;
    // Each need date is January 9. In Tokyo it ends at 15:00 UTC.
    let cases = [
        ("midnight", None, Some(At("2026-01-09 15:00Z"))),
        ("second", None, Some(At("2026-01-09 15:00:01Z"))),
        (
            "goods-later",
            Some(At("2026-01-08 15:00Z")),
            Some(At("2026-01-12 15:00Z")),
        ),
        (
            "work-later",
            Some(At("2026-01-11 14:00Z")),
            Some(At("2026-01-08 15:00Z")),
        ),
        (
            "both-early",
            Some(At("2026-01-07 15:00Z")),
            Some(At("2026-01-08 15:00Z")),
        ),
        ("no-work", Some(Unscheduled), Some(At("2026-01-12 15:00Z"))),
        ("no-goods", Some(At("2026-01-12 15:00Z")), Some(Unscheduled)),
        ("unknown", None, Some(Unknown)),
        // Without a row, the goods count like a purchase.
        ("absent", None, None),
        ("only-work", Some(At("2026-01-08 15:00Z")), None),
    ];
    let mut items = BTreeMap::new();
    for (line, (label, work, _)) in (1..).zip(cases) {
        let item = moved(&origin, &dest, label, 0).await?;
        items.insert(label, item);
        let qty = if work.is_some() { 2 } else { 1 };
        dest.sales_line(sale, line, item, qty, 0, 4).await?;
        if work.is_some() {
            dest.work_order(label, item, 1, 0, 2, 3).await?;
        }
    }
    // The earlier release misses its date. The later one does not hide that.
    let item = moved(&origin, &dest, "releases", 0).await?;
    let line = dest.sales_line(sale, 11, item, 2, 0, 6).await?;
    dest.sales_release(line, 1, 1, 4).await?;
    dest.sales_release(line, 2, 1, 6).await?;
    // Goods in transit count like a purchase, also with the same line ID.
    let order = dest.transfer_order("partial", origin.site.id, 1, 3).await?;
    for (line, label, qty) in [(1, "in-transit", 1), (2, "partial", 2)] {
        let item = moved(&origin, &dest, label, 0).await?;
        items.insert(label, item);
        dest.transfer_line(order, line, item, qty, 1, 0).await?;
        dest.sales_line(sale, 11 + line, item, qty, 0, 4).await?;
    }

    let mrp = plan(&pool, None).await?;
    let run = schedule(&pool, Some(mrp), "Asia/Tokyo").await?;
    let transfer = async |source: Uuid, item: Uuid, late_s: i64, placed: Placed| -> Result {
        let (status, trip, available) = match placed {
            At(time) => ("scheduled", Some(at(2)), Some(time)),
            Unknown => ("scheduled", Some(at(2)), None),
            Unscheduled => ("unscheduled", None, None),
        };
        let stored = sqlx::query(
            "INSERT INTO sched_transfer
             (id,sched_run_id,planned_order_id,transfer_order_line_id,durable_key,item_id,
              src_site_location_id,dst_site_location_id,qty,due_at,dispatch_at,arrival_at,
              available_at,late_s,status,status_reason)
             SELECT uuidv7(),$1,(SELECT id FROM mrp_planned_order WHERE id=$2),
                    (SELECT id FROM transfer_order_line WHERE id=$2),$2::text,$3,$4,$5,1,now(),$6,$6,
                    $7::text::timestamptz,$8,$9,CASE WHEN $6 IS NULL THEN 'no_fit_in_horizon' END",
        )
        .bind(run)
        .bind(source)
        .bind(item)
        .bind(origin.site.id)
        .bind(dest.site.id)
        .bind(trip)
        .bind(available)
        .bind(late_s)
        .bind(status)
        .execute(&pool)
        .await?;
        assert_eq!(stored.rows_affected(), 1);
        Ok(())
    };
    let planned = async |item: Uuid| -> Result<Vec<Uuid>> {
        Ok(sqlx::query_scalar(
            "SELECT id FROM mrp_planned_order
             WHERE mrp_run_id=$1 AND item_id=$2 AND order_type='transfer' ORDER BY receipt_date",
        )
        .bind(mrp)
        .bind(item)
        .fetch_all(&pool)
        .await?)
    };
    for (label, work, goods) in cases {
        let item = items[label];
        let ids = planned(item).await?;
        assert_eq!(ids.len(), 1, "{label}");
        // One second counts as one day. One day and one second count as two.
        let late_s = match label {
            "second" => 1,
            "goods-later" => 86_401,
            _ => 0,
        };
        if let Some(goods) = goods {
            transfer(ids[0], item, late_s, goods).await?;
        }
        let Some(work) = work else { continue };
        let finish = match work {
            At(time) => Some(time),
            Unknown | Unscheduled => None,
        };
        let stored = sqlx::query(
            "WITH placed AS (
                 INSERT INTO sched_order
                 (id,sched_run_id,work_order_id,durable_key,item_id,site_location_id,qty,priority,due_at)
                 SELECT uuidv7(),$1,id,number,item_id,site_location_id,1,1,'2026-02-01'
                 FROM work_order WHERE item_id=$2 RETURNING id
             )
             INSERT INTO sched_operation_schedule
             (id,sched_run_id,sched_order_id,bom_operation_id,line_number,scheduled_end_at,status)
             SELECT uuidv7(),$1,id,$3,10,$4::text::timestamptz,
                    CASE WHEN $4 IS NULL THEN 'unscheduled' ELSE 'scheduled' END FROM placed",
        )
        .bind(run)
        .bind(item)
        .bind(bom.operation)
        .bind(finish)
        .execute(&pool)
        .await?;
        assert_eq!(stored.rows_affected(), 1, "{label}");
    }
    let ids = planned(item).await?;
    assert_eq!(ids.len(), 2);
    transfer(ids[0], item, 0, At("2026-01-09 16:00Z")).await?;
    transfer(ids[1], item, 0, At("2026-01-10 15:00Z")).await?;
    let rest = sqlx::query_scalar("SELECT id FROM transfer_order_line WHERE item_id=$1")
        .bind(items["partial"])
        .fetch_one(&pool)
        .await?;
    transfer(rest, items["partial"], 0, At("2026-01-09 15:00Z")).await?;

    let supplies: Vec<(String, i64)> = sqlx::query_as(
        "SELECT supply_type, count(*) FROM mrp_supply WHERE mrp_run_id=$1
         AND supply_type LIKE 'transfer%' GROUP BY 1 ORDER BY 1",
    )
    .bind(mrp)
    .fetch_all(&pool)
    .await?;
    assert_eq!(
        supplies,
        [
            ("transfer_awaiting_dispatch".into(), 1),
            ("transfer_in_transit".into(), 2)
        ]
    );
    let expected = json!({"total":13,"made":6,"transferred":10,"evaluated":8,"unscheduled":3,
                          "late":4,"average_days_late":1.75,"max_days_late":3});
    let summary = finish_and_summarize(&pool, run).await?;
    assert_eq!(summary["sales_lines"], expected);
    assert_eq!(
        summary["transfers"],
        json!({"total":11,"unscheduled":1,"late":2,"average_days_late":1.5,"max_days_late":2})
    );

    // Neither later firming nor a new time zone changes a finished schedule.
    for id in planned_transfers(&pool, mrp).await? {
        let firm = wamn_mrp::firm_planned_order(&pool, id).await?;
        wamn_mrp::convert_firm_planned_order(&pool, firm.id).await?;
    }
    wamn_mrp::set_planning_timezone(&pool, "UTC").await?;
    let again = get(&pool, &format!("{PATH}?run={run}")).await?;
    assert_eq!(again, summary);
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn goods_dispatched_after_the_mrp_run_count_like_a_purchase(pool: PgPool) -> Result {
    let origin = Fixture::new(pool.clone()).await?;
    let dest = destination(&origin, origin.site.subsidiary).await?;
    let s = SchedFixture { base: &origin };
    let sale = dest.sales_order("sale").await?;
    // MRP knows the first transfer as a planned order and the second as an order line.
    for (line, label) in [(1, "planned"), (2, "ordered")] {
        let item = origin.item(label).await?;
        origin.buy(item, 0).await?;
        origin.stock(label, item, 10).await?;
        dest.policy(item, Policy::default()).await?;
        dest.transfer(item, origin.site.id, TRANSIT).await?;
        dest.sales_line(sale, line, item, 10, 0, 4).await?;
        if label == "ordered" {
            let order = dest.transfer_order(label, origin.site.id, 1, 3).await?;
            dest.transfer_line(order, 1, item, 10, 0, 0).await?;
        }
    }
    let mrp = plan(&pool, None).await?;
    let ids = planned_transfers(&pool, mrp).await?;
    assert_eq!(ids.len(), 1);
    let firm = wamn_mrp::firm_planned_order(&pool, ids[0]).await?;
    wamn_mrp::convert_firm_planned_order(&pool, firm.id).await?;

    for (dispatched, received, open) in [(0, 0, 2), (4, 0, 2), (10, 0, 0), (10, 10, 0)] {
        let moved = sqlx::query(
            "UPDATE transfer_order_line SET fulfilled_quantity=$1, received_quantity=$2",
        )
        .bind(dispatched)
        .bind(received)
        .execute(&pool)
        .await?;
        assert_eq!(moved.rows_affected(), 2);
        let summary = summarize(&s, mrp).await?;
        let step = format!("dispatched {dispatched}, received {received}");
        assert_eq!(summary["transfers"]["total"], open, "{step}");
        assert_eq!(
            summary["sales_lines"],
            json!({"total":2,"made":0,"transferred":open,"evaluated":open,"unscheduled":0,
                   "late":0,"average_days_late":null,"max_days_late":null}),
            "{step}"
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn goods_from_outside_the_mrp_scope_count_like_a_purchase(pool: PgPool) -> Result {
    let origin = Fixture::new(pool.clone()).await?;
    let own = origin.subsidiary("own").await?;
    let dest = destination(&origin, own).await?;
    let s = SchedFixture { base: &origin };
    let sale = dest.sales_order("sale").await?;
    sqlx::query("UPDATE sales_order SET subsidiary_id=$1")
        .bind(own)
        .execute(&pool)
        .await?;
    let item = origin.item("part").await?;
    origin.buy(item, 0).await?;
    dest.policy(item, Policy::default()).await?;
    dest.transfer(item, origin.site.id, TRANSIT).await?;
    dest.sales_line(sale, 1, item, 1, 0, 4).await?;
    let ordered = origin.item("ordered").await?;
    dest.policy(ordered, Policy::default()).await?;
    for f in [&origin, &dest] {
        f.buy(ordered, 0).await?;
    }
    let order = dest.transfer_order("order", origin.site.id, 1, 3).await?;
    dest.transfer_line(order, 1, ordered, 1, 0, 0).await?;
    dest.sales_line(sale, 2, ordered, 1, 0, 4).await?;

    for (scope, expected) in [
        (
            None,
            json!({"total":2,"made":0,"transferred":2,"evaluated":2,"unscheduled":0,
                   "late":0,"average_days_late":null,"max_days_late":null}),
        ),
        (
            Some(own),
            json!({"total":2,"made":0,"transferred":0,"evaluated":0,"unscheduled":0,
                   "late":0,"average_days_late":null,"max_days_late":null}),
        ),
    ] {
        let summary = summarize(&s, plan(&pool, scope).await?).await?;
        assert_eq!(summary["sales_lines"], expected, "{scope:?}");
        assert_eq!(
            summary["transfers"]["total"],
            if scope.is_some() { 0 } else { 2 }
        );
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn shared_sale_counts_both_sources(pool: PgPool) -> Result {
    let origin = Fixture::new(pool.clone()).await?;
    let dest = destination(&origin, origin.site.subsidiary).await?;
    let s = SchedFixture { base: &origin };
    let shifts = s.calendar("always").await?;
    s.exception(shifts, at(0), at(30), true).await?;
    for (name, f) in [("there", &dest), ("here", &origin)] {
        s.resource(name, shifts, "work_center", Some(f.site.work_center))
            .await?;
    }
    let item = moved(&origin, &dest, "part", 0).await?;
    dest.work_order("local", item, 1, 0, 2, 3).await?;
    dest.sales_line(dest.sales_order("sale").await?, 1, item, 2, 0, 6)
        .await?;
    let mrp = plan(&pool, None).await?;
    sqlx::query("UPDATE work_order_operation SET run_rate=1")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE bom_operation SET run_rate=1")
        .execute(&pool)
        .await?;
    let options = wamn_sched::RunOptions {
        run_type: wamn_sched::RunType::Simulation,
        extract: wamn_sched::ExtractOptions {
            horizon_end_at: at(20),
            material_mode: sched_core::MaterialConstraintMode::On,
            mrp_run_id: Some(mrp),
            ..s.options()
        },
    };
    let run = wamn_sched::run(&pool, &options).await?.run_id;
    let summary = get(&pool, &format!("{PATH}?run={run}")).await?;
    let sales = &summary["sales_lines"];
    assert_eq!(sales["made"], 1, "{sales}");
    assert_eq!(sales["transferred"], 1, "{sales}");
    assert_eq!(sales["evaluated"], 1, "{sales}");
    Ok(())
}
