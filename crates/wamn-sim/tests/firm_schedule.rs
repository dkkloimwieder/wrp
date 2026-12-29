//! Case C through the published plans and the shop floor.
#[path = "common/plant.rs"]
#[expect(dead_code, reason = "the shop also supports replay tests")]
mod plant;
#[path = "common/record.rs"]
#[expect(dead_code, reason = "the shop shares types with replay tests")]
mod record;
use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use plant::{Shop, TestResult, at, key};
use rust_decimal::Decimal;
use sim_core::fixture::{
    date,
    plant::{PlantSpec, Row, case_a, case_b, case_c, case_c_with_safety_stock},
};
use sqlx::PgPool;
use std::collections::BTreeMap;
use uuid::Uuid;
use wamn_mrp::ops::{PostBuild, PostScrap, post_build, post_scrap};

#[derive(Debug, Clone, Copy, PartialEq)]
enum Event {
    A,
    B(i64),
    C,
    D,
    E,
    F(u32),
    G(usize, u32),
    H,
}
use Event::{A, B, C, D, E, F, G, H};

type Time = DateTime<Utc>;
type Slot = (Uuid, Uuid, Time, Time, i32, Decimal);
async fn work(
    shop: &Shop<'_>,
    schedule: Uuid,
    day: u32,
    event: Event,
    changed: &mut bool,
) -> TestResult<Option<(Uuid, Time, Decimal)>> {
    let pool = shop.pool;
    let mut rows:Vec<Slot>=sqlx::query_as("SELECT f.id, f.item_id, s.scheduled_start_at, s.scheduled_end_at, s.line_number, f.quantity
         FROM sched_operation_schedule s JOIN sched_order o ON o.id=s.sched_order_id AND
         o.sched_run_id=s.sched_run_id
         JOIN mrp_firm_planned_order f ON f.id=o.firm_planned_order_id OR
         f.origin_planned_order_id=o.planned_order_id
         WHERE s.sched_run_id=$1 AND s.scheduled_start_at<$2 ORDER BY s.scheduled_start_at, f.id").bind(schedule).bind(at(date(day+1))).fetch_all(pool).await?;
    let mut early = None;
    if event == C && !*changed {
        // Finish a future shaft lot today. Leave enough steel for today's work.
        let shaft = key(Row::Item, shop.plant.item("shaft"));
        let steel = key(Row::Item, shop.plant.item("steel"));
        let slot:Option<Slot> = sqlx::query_as(
            "SELECT f.id,f.item_id,s.scheduled_start_at,s.scheduled_end_at,s.line_number,f.quantity
             FROM sched_operation_schedule s JOIN sched_order o ON o.id=s.sched_order_id AND o.sched_run_id=s.sched_run_id
             JOIN mrp_firm_planned_order f ON f.id=o.firm_planned_order_id OR f.origin_planned_order_id=o.planned_order_id
             WHERE s.sched_run_id=$1 AND f.item_id=$2 AND s.scheduled_start_at >= $3
             AND f.quantity + 4 <= (SELECT sum(quantity) FROM inventory WHERE item_id=$4)
             ORDER BY s.scheduled_start_at,f.id LIMIT 1")
            .bind(schedule).bind(shaft).bind(at(date(day+2))).bind(steel).fetch_optional(pool).await?;
        if let Some((firm, item, start, end, line, q)) = slot
            && rows.is_empty()
        {
            early = Some((item, end, q));
            let shift = end.date_naive() - date(day);
            rows.push((firm, item, start - shift, end - shift, line, q));
            *changed = true;
        }
    }
    let mut events = vec![];
    for (firm, item, start, end, line, q) in rows {
        assert_eq!(start.date_naive(), date(day));
        assert_eq!(end.date_naive(), date(day));
        let job = wamn_mrp::convert_firm_planned_order(pool, firm)
            .await?
            .order_id;
        let scrap = !*changed && event == E && item == key(Row::Item, shop.plant.item("shaft"));
        *changed |= scrap;
        events.extend([
            (start, true, job, line, q, false),
            (end, false, job, line, q, scrap),
        ]);
    }
    events.sort();
    for (now, starts, job, line, mut q, scrap) in events {
        if starts {
            shop.start(job, line, now).await?;
            continue;
        }
        if scrap {
            let op = sqlx::query_scalar(
                "SELECT id FROM work_order_operation WHERE work_order_id=$1 AND line_number=$2",
            )
            .bind(job)
            .bind(line)
            .fetch_one(pool)
            .await?;
            post_scrap(
                pool,
                PostScrap {
                    work_order_id: job,
                    operation_id: op,
                    quantity: Decimal::ONE,
                    uom_id: shop.uom,
                    scrapped_at: now,
                    consumptions: vec![],
                },
            )
            .await?;
            q -= Decimal::ONE;
        }
        shop.finish_operation(job, line, now).await?;
        post_build(
            pool,
            PostBuild {
                work_order_id: job,
                completed_quantity: q,
                uom_id: shop.uom,
                location_id: shop.bins[0],
                completed_at: now,
                consumptions: vec![],
            },
        )
        .await?;
        sqlx::query("UPDATE work_order SET status_id=(SELECT id FROM work_order_status WHERE code='closed') WHERE
             id=$1").bind(job).execute(pool).await?;
    }
    Ok(early)
}

async fn purchases(
    shop: &mut Shop<'_>,
    run: Uuid,
    day: u32,
    event: Event,
    changed: &mut bool,
) -> TestResult {
    let pool = shop.pool;
    let lots: Vec<(Uuid, String)> = sqlx::query_as(
        "SELECT p.id, i.number FROM mrp_planned_order p JOIN item i ON i.id=p.item_id WHERE
         mrp_run_id=$1 AND order_type='purchase' AND release_date=$2 ORDER BY p.id",
    )
    .bind(run)
    .bind(date(day))
    .fetch_all(pool)
    .await?;
    for (lot, item) in lots {
        let po = shop.convert(lot, "PO").await?;
        if event == D && !*changed && item == "steel" {
            *changed = true;
            let line: Uuid = sqlx::query_scalar(
                "UPDATE purchase_order_line SET promised_at=promised_at+interval '5 days' WHERE
                 purchase_order_id=$1 RETURNING id",
            )
            .bind(po)
            .fetch_one(pool)
            .await?;
            println!("D day {day} {line}");
        }
    }
    let due:Vec<(Uuid,Uuid)>=sqlx::query_as("SELECT purchase_order_id, id FROM purchase_order_line WHERE received_quantity<ordered_quantity
         AND promised_at<$1 ORDER BY id").bind(at(date(day+1))).fetch_all(pool).await?;
    for (po, line) in due {
        shop.receive(po, line).await?
    }
    Ok(())
}

async fn run(pool: PgPool, event: Event) -> TestResult {
    let mut spec = case_c_with_safety_stock();
    spec.days = 70;
    if let F(d) = event {
        spec.sale("pump", 4, d)
    }
    let mut shop = Shop::with_sales(&pool, &spec, 10).await?;
    let mut shipped = BTreeMap::new();
    let mut changed = false;
    let mut early = None;
    let mut stop: Option<(Uuid, Time, Uuid)> = None;
    let mut g2 = None;
    let mut first = None;
    let mut counts = BTreeMap::new();
    let mut initial = None;
    let mut previous = None;
    let mut changes = 0;
    let started = std::time::Instant::now();
    for day in 0..70 {
        if day == 7 && matches!(event, F(_)) {
            shop.sales_orders(10..11).await?
        }
        if let G(n, d) = event
            && d == day
        {
            sqlx::query("UPDATE sales_order_line SET status_id=(SELECT id FROM sales_order_line_status WHERE
                 code='cancelled') WHERE id=$1").bind(key(Row::SalesLine,n)).execute(&pool).await?;
        }
        let options = shop.mrp_options(date(day), wamn_mrp::RunType::Authoritative);
        let mut run = wamn_mrp::run(&pool, &options).await?.run_id;
        if let Some((item, end, q)) = early.take() {
            assert!(at(date(day)) < end);
            let used: Decimal = sqlx::query_scalar(
                "SELECT coalesce(sum(p.pegged_qty),0) FROM mrp_supply s
                 JOIN mrp_pegging p ON p.mrp_run_id=s.mrp_run_id AND p.supply_id=s.id
                 WHERE s.mrp_run_id=$1 AND s.item_id=$2 AND s.supply_type='inventory'",
            )
            .bind(run)
            .bind(item)
            .fetch_one(&pool)
            .await?;
            assert!(used >= q, "only {used} of {q} early units available");
        }
        if event == H && day == 7 {
            let old = output(&pool, run).await?;
            run = wamn_mrp::run(&pool, &options).await?.run_id;
            assert_eq!(old, output(&pool, run).await?);
        }
        if event == A && day >= 7 && g2.is_none() {
            let sales = chains(&pool, run).await?;
            if day == 7 {
                assert_eq!(sales[0].0, key(Row::SalesLine, 9));
                assert!(!sales[0].3)
            }
            g2 = sales.into_iter().find(|s| s.3);
            if let Some((sale, _, items, _)) = &g2 {
                assert_eq!((day, *sale), (19, key(Row::SalesLine, 0)));
                assert_eq!(items, &CHAIN);
            }
        }
        if day == 19 && matches!(event, A | G(0, 19)) {
            cancellation(&pool, run, event).await?
        }
        if event == D && day == 13 {
            let (line, promised): (Uuid, NaiveDate) =
                sqlx::query_as("SELECT id,promised_at::date FROM purchase_order_line")
                    .fetch_one(&pool)
                    .await?;
            assert!(changed);
            assert_eq!(promised, date(30));
            arrival(&pool, run, line, promised).await?;
        }
        if let Some((job, end, center)) = stop
            && let B(days) = event
            && day == if days == 1 { 20 } else { 21 }
        {
            let new = end + TimeDelta::days(days);
            arrival(&pool, run, job, new.date_naive()).await?;
            let hours:i64=sqlx::query_scalar("SELECT existing_s FROM mrp_capacity_load WHERE mrp_run_id=$1 AND work_center_id=$2 AND
                 load_date=$3").bind(run).bind(center).bind(new.date_naive()).fetch_one(&pool).await?;
            assert_eq!(hours, if days == 1 { 28800 } else { 14400 });
            let old:bool=sqlx::query_scalar("SELECT EXISTS(SELECT FROM mrp_capacity_load WHERE mrp_run_id=$1 AND work_center_id=$2 AND
                 load_date=$3 AND existing_s>0)").bind(run).bind(center).bind(end.date_naive()).fetch_one(&pool).await?;
            assert!(!old);
            changed = true;
        }

        if first.is_none() {
            first=sqlx::query_scalar::<_,String>("SELECT action_type||' '||reason FROM mrp_action_message WHERE mrp_run_id=$1 ORDER BY id LIMIT
                 1").bind(run).fetch_optional(&pool).await?;
        }
        let rows:Vec<(String,i64,Decimal)>=sqlx::query_as("SELECT i.number, count(*), sum(q) FROM (SELECT item_id, quantity q FROM mrp_planned_order
             WHERE mrp_run_id=$1 UNION ALL SELECT item_id, quantity FROM mrp_firm_planned_order) o JOIN
             item i ON i.id=o.item_id GROUP BY 1").bind(run).fetch_all(&pool).await?;
        let now: BTreeMap<_, _> = rows
            .into_iter()
            .map(|(name, n, q)| (name, (n, q.normalize())))
            .collect();
        if let Some(old) = previous.replace(run) {
            changes += moved(&pool, run, old, event == H).await?;
        }
        check_units(
            event,
            day,
            initial.get_or_insert_with(|| now.clone()),
            &now,
            changed,
        );
        if counts != now {
            println!("{event:?} day {day} {now:?}");
            counts = now
        }
        let schedule = wamn_sched::run(
            &pool,
            &wamn_sched::RunOptions {
                extract: shop.schedule_options(date(day), run),
                run_type: wamn_sched::RunType::Authoritative,
            },
        )
        .await?
        .run_id;
        if let B(days) = event {
            let start = if days == 1 { 18 } else { 19 };
            if day == start {
                stop = Some(close_station(&pool, schedule, days).await?);
            }
            if day == start + 1 {
                let (job, end, _) = stop.ok_or("waiting job")?;
                let new:Time=sqlx::query_scalar("SELECT s.scheduled_end_at FROM sched_operation_schedule s JOIN sched_order o ON
                     o.id=s.sched_order_id AND o.sched_run_id=s.sched_run_id WHERE s.sched_run_id=$1 AND
                     o.firm_planned_order_id=$2").bind(schedule).bind(job).fetch_one(&pool).await?;
                println!("{event:?} moved {end} to {new}");
                assert_eq!(new.date_naive(), end.date_naive() + TimeDelta::days(days));
            }
        }
        purchases(&mut shop, run, day, event, &mut changed).await?;
        early = work(&shop, schedule, day, event, &mut changed).await?;
        for (n, s) in spec.sales.iter().enumerate() {
            if s.day <= day
                && !matches!(event,G(k,_) if k==n)
                && !shipped.contains_key(&n)
                && shop.ship(key(Row::SalesLine, n)).await?
            {
                if event == A || (matches!(event, F(_)) && n < 10) {
                    assert_eq!(day, s.day)
                }
                if day > s.day {
                    println!("{event:?} sale {n} due {} shipped {day}", s.day)
                }
                shipped.insert(n, at(date(day)));
            }
        }
    }
    let extra = match event {
        F(_) => 4,
        G(9, _) => -20,
        G(..) => -16,
        _ => 0,
    };
    sim_core::fixture::plant::check_final_units(
        counts.values().map(|v| v.1),
        extra,
        i32::from(event == E),
    );
    if matches!(event, B(_) | C | D | E) {
        assert!(changed)
    }
    if event == A {
        assert!(g2.is_some())
    }
    if matches!(event, A | H) {
        let mismatch: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT FROM mrp_firm_planned_order f
                 LEFT JOIN mrp_planned_order p ON p.mrp_run_id=f.origin_run_id AND
                 p.id=f.origin_planned_order_id
                 WHERE p.id IS NULL OR (f.mrp_start_date, f.mrp_due_date, f.quantity, f.item_source_id)
                 IS DISTINCT FROM (p.mrp_start_date, p.mrp_due_date, p.quantity, p.item_source_id))",
        )
        .fetch_one(&pool)
        .await?;
        assert!(!mismatch);
    }
    println!(
        "{event:?} orders {} moved {changes} elapsed {:?}",
        counts.values().map(|v| v.0).sum::<i64>(),
        started.elapsed()
    );
    println!("{event:?} first {first:?} shipped {}", shipped.len());
    assert_eq!(
        shipped.len() + usize::from(matches!(event, G(..))),
        spec.sales.len()
    );
    Ok(())
}
macro_rules! case {
    ($name:ident,$event:expr) => {
        #[sqlx::test(migrations = "../../migrations")]
        async fn $name(
            options: sqlx::postgres::PgPoolOptions,
            connection: sqlx::postgres::PgConnectOptions,
        ) -> TestResult {
            let pool = options
                .max_connections(1)
                .idle_timeout(None)
                .test_before_acquire(false)
                .connect_with(connection.statement_cache_capacity(512))
                .await?;
            run(pool, $event).await
        }
    };
}
case!(a, A);
case!(b1, B(1));
case!(b3, B(3));
case!(c, C);
case!(d, D);
case!(e, E);
case!(f1, F(65));
case!(f2, F(39));
case!(g1, G(9, 7));
case!(g2, G(0, 19));
case!(h, H);
async fn chains(pool: &PgPool, run: Uuid) -> TestResult<Vec<(Uuid, NaiveDate, Vec<String>, bool)>> {
    Ok(sqlx::query_as("WITH RECURSIVE chain(sale, due, req) AS (
         SELECT demand_sales_order_line_id, need_date, id FROM mrp_requirement WHERE mrp_run_id=$1 AND
         demand_sales_order_line_id IS NOT NULL
         UNION SELECT c.sale, c.due, r.id FROM chain c JOIN mrp_pegging p ON p.requirement_id=c.req AND
         p.mrp_run_id=$1
         JOIN mrp_requirement r ON r.enables_supply_id=p.supply_id AND r.mrp_run_id=p.mrp_run_id)
         SELECT sale, due, array_agg(DISTINCT i.number::text), bool_or(s.work_order_id IS NOT NULL OR
         f.order_type='work' IS TRUE)
         FROM chain c JOIN mrp_requirement r ON r.id=c.req AND r.mrp_run_id=$1 JOIN item i ON
         i.id=r.item_id
         JOIN mrp_pegging p ON p.requirement_id=c.req AND p.mrp_run_id=r.mrp_run_id
         JOIN mrp_supply s ON s.id=p.supply_id AND s.mrp_run_id=p.mrp_run_id
         LEFT JOIN mrp_firm_planned_order f ON f.id=s.firm_planned_order_id GROUP BY sale, due ORDER BY
         due DESC").bind(run).fetch_all(pool).await?)
}

async fn close_station(pool: &PgPool, schedule: Uuid, days: i64) -> TestResult<(Uuid, Time, Uuid)> {
    let (job, start, end, center): (Uuid, Time, Time, Uuid) = sqlx::query_as(
        "SELECT f.id, s.scheduled_start_at, s.scheduled_end_at, b.work_center_id
         FROM sched_operation_schedule s JOIN sched_order o ON o.id=s.sched_order_id AND
         o.sched_run_id=s.sched_run_id
         JOIN mrp_firm_planned_order f ON f.origin_planned_order_id=o.planned_order_id
         JOIN bom_operation b ON b.id=s.bom_operation_id
         WHERE s.sched_run_id=$1 ORDER BY s.scheduled_start_at, b.work_center_id, s.id LIMIT 1",
    )
    .bind(schedule)
    .fetch_one(pool)
    .await?;
    let shift: Uuid = sqlx::query_scalar(
        "INSERT INTO shift_calendar(id, code, name) VALUES(uuidv7(), 'stop', 'Stop') RETURNING id",
    )
    .fetch_one(pool)
    .await?;
    sqlx::query(
        "INSERT INTO shift_calendar_window SELECT uuidv7(), $1, weekday, start_time, end_time, NULL
         FROM shift_calendar_window",
    )
    .bind(shift)
    .execute(pool)
    .await?;
    sqlx::query("UPDATE sched_resource SET shift_calendar_id=$1 WHERE work_center_id=$2")
        .bind(shift)
        .bind(center)
        .execute(pool)
        .await?;
    sqlx::query(
        "UPDATE work_center_shift_calendar SET shift_calendar_id=$1 WHERE work_center_id=$2",
    )
    .bind(shift)
    .bind(center)
    .execute(pool)
    .await?;
    sqlx::query("INSERT INTO shift_calendar_exception VALUES(uuidv7(), $1, $2, $3, false, 'Stop')")
        .bind(shift)
        .bind(start)
        .bind(start + TimeDelta::days(days))
        .execute(pool)
        .await?;
    Ok((job, end, center))
}

async fn output(pool: &PgPool, run: Uuid) -> TestResult<Vec<String>> {
    let mut ids = std::collections::HashMap::new();
    let mut rows = vec![];
    for table in [
        "mrp_planned_order",
        "mrp_supply",
        "mrp_requirement",
        "mrp_pegging",
        "mrp_action_message",
        "mrp_capacity_load",
        "mrp_planned_order_load",
    ] {
        let sql = sqlx::AssertSqlSafe(format!(
            "SELECT to_jsonb(t)-'mrp_run_id' FROM {table} t WHERE mrp_run_id=$1 ORDER BY to_jsonb(t)->>'id'"
        ));
        let mut values: Vec<serde_json::Value> =
            sqlx::query_scalar(sql).bind(run).fetch_all(pool).await?;
        for (i, row) in values.iter_mut().enumerate() {
            if let Some(id) = row.as_object_mut().and_then(|o| o.remove("id")) {
                ids.insert(id, serde_json::Value::String(format!("{table}-{i}")));
            }
        }
        for mut row in values {
            for value in row.as_object_mut().ok_or("output row")?.values_mut() {
                if let Some(id) = ids.get(value) {
                    *value = id.clone()
                }
            }
            rows.push(format!("{table} {row}"));
        }
    }
    rows.sort();
    Ok(rows)
}

const CHAIN: [&str; 6] = ["bolt", "motor", "pump", "shaft", "steel", "wire"];

async fn cancellation(pool: &PgPool, run: Uuid, event: Event) -> TestResult {
    let messages: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT i.number, a.action_type, a.reason FROM mrp_action_message a
      JOIN item i ON i.id=a.item_id
      JOIN mrp_supply s ON s.mrp_run_id=a.mrp_run_id AND s.id=a.supply_id
      WHERE a.mrp_run_id=$1 AND a.action_type IN ('reschedule_out', 'excess_within_horizon',
      'cancel', 'decrease_qty')
      AND (s.firm_planned_order_id IS NOT NULL OR s.purchase_order_line_id IS NOT NULL OR
      s.work_order_id IS NOT NULL)
      ORDER BY a.id",
    )
    .bind(run)
    .fetch_all(pool)
    .await?;
    let message = messages.iter().find(|m| m.0 == "steel");
    println!("{event:?} cancellation day {message:?}");
    assert_eq!(message.is_some(), event != A);
    Ok(())
}

async fn arrival(pool: &PgPool, run: Uuid, job: Uuid, expected: NaiveDate) -> TestResult {
    let (need, arrival, message): (NaiveDate, NaiveDate, Option<String>) = sqlx::query_as(
        "SELECT r.need_date, p.effective_avail_date,
             (SELECT string_agg(a.reason, ' ') FROM mrp_action_message a WHERE a.mrp_run_id=s.mrp_run_id
             AND (a.supply_id=s.id OR a.requirement_id=r.id OR a.supply_id=r.enables_supply_id))
             FROM mrp_supply s JOIN mrp_pegging p ON p.supply_id=s.id AND p.mrp_run_id=s.mrp_run_id
             JOIN mrp_requirement r ON r.id=p.requirement_id AND r.mrp_run_id=p.mrp_run_id
             WHERE s.mrp_run_id=$1 AND (s.firm_planned_order_id=$2 OR s.purchase_order_line_id=$2)
             ORDER BY r.need_date, r.id LIMIT 1",
    )
    .bind(run)
    .bind(job)
    .fetch_one(pool)
    .await?;
    assert_eq!(arrival, expected);
    let days = (arrival - need).num_days();
    if days > 0 {
        println!("need {need} arrival {arrival} {message:?}");
        assert!(message.is_some_and(|m| m.contains(&format!("{days} days"))));
    } else {
        assert!(arrival <= need);
        println!("need {need} arrival {arrival} slack {}", -days)
    }
    Ok(())
}

type Totals = BTreeMap<String, (i64, Decimal)>;
fn check_units(event: Event, day: u32, initial: &Totals, now: &Totals, scrapped: bool) {
    assert_eq!(now.len(), initial.len());
    for (item, &(count, units)) in initial {
        let (lots, q) = now[item];
        let extra = match (event, item.as_str()) {
            (F(_), name) if day >= 7 && CHAIN.contains(&name) => match name {
                "wire" => 12,
                "bolt" => 16,
                _ => 4,
            },
            (E, "shaft" | "steel") if scrapped => 4,
            (G(n, d), _) if day >= d => {
                assert!(q <= units, "day {day} {item} {now:?}");
                if n == 9 && item == "pump" {
                    assert_eq!(count - lots, 5);
                    assert_eq!(units - q, Decimal::from(20))
                }
                continue;
            }
            _ => 0,
        };
        if event == H {
            assert!(lots == count, "day {day} {item} {now:?}")
        }
        assert_eq!(q, units + Decimal::from(extra), "day {day} {item} {now:?}");
    }
}

// Compare the current preview with the lots that were still open last night.
async fn moved(pool: &PgPool, run: Uuid, old: Uuid, quiet: bool) -> TestResult<i64> {
    let (changes, new): (i64, i64) = sqlx::query_as(
        "WITH old AS (
      SELECT item_id, item_source_id, quantity, mrp_start_date, mrp_due_date, release_date,
      receipt_date
      FROM mrp_planned_order p WHERE mrp_run_id=$2 AND NOT EXISTS (
      SELECT FROM mrp_firm_planned_order f WHERE f.origin_run_id=p.mrp_run_id AND
      f.origin_planned_order_id=p.id)),
      today AS (
      SELECT item_id, item_source_id, quantity, mrp_start_date, mrp_due_date, release_date,
      receipt_date
      FROM mrp_planned_order WHERE mrp_run_id=$1)
      SELECT (SELECT count(*) FROM (TABLE today EXCEPT ALL TABLE old) x),
      (SELECT count(*) FROM (SELECT item_id, item_source_id, quantity FROM today
      EXCEPT ALL SELECT item_id, item_source_id, quantity FROM old) x)",
    )
    .bind(run)
    .bind(old)
    .fetch_one(pool)
    .await?;
    if quiet {
        assert_eq!(new, 0, "new lot or change of quantity or source")
    }
    Ok(changes - new)
}

#[sqlx::test(migrations = "../../migrations")]
async fn yesterday_scheduled_four_hours_of_open_work(pool: PgPool) -> TestResult {
    let spec = sim_core::fixture::plant::short_job();
    let mut shop = Shop::new(&pool, &spec).await?;
    publish_job(&mut shop, &pool).await?;
    let mut partial = shop
        .mrp_options(date(3), wamn_mrp::RunType::Authoritative)
        .extract;
    partial.snapshot_at += TimeDelta::hours(8);
    let midway = wamn_mrp::extract(&pool, &partial).await?.snapshot;
    sim_core::fixture::plant::check_open_job(&midway)?;
    let options = shop.mrp_options(date(4), wamn_mrp::RunType::Authoritative);
    let s = wamn_mrp::extract(&pool, &options.extract).await?.snapshot;
    assert_eq!(s.supplies[0].start_date, Some(date(3)));
    sim_core::fixture::plant::check_open_job(&s)?;
    let mut settings = spec.settings();
    settings.start_date = date(4);
    settings.policies[0].released_work_dates =
        Some(sim_core::settings::ReleasedWorkDates::Schedule);
    wamn_sim::start_run(&pool, settings.into())
        .await?
        .complete(|_| {})
        .await?;
    Ok(())
}

async fn publish_job(shop: &mut Shop<'_>, pool: &PgPool) -> TestResult {
    shop.plan(date(0)).await?;
    shop.schedule(date(0)).await?;
    let firm: Uuid = sqlx::query_scalar("SELECT id FROM mrp_firm_planned_order")
        .fetch_one(pool)
        .await?;
    wamn_mrp::convert_firm_planned_order(pool, firm).await?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn running_slot_counts_elapsed_time_from_the_real_start(pool: PgPool) -> TestResult {
    let mut spec = sim_core::fixture::plant::short_job();
    spec.shift = (8, 16);
    let mut shop = Shop::new(&pool, &spec).await?;
    publish_job(&mut shop, &pool).await?;
    let (job, line, start): (Uuid, i32, Time) = sqlx::query_as(
        "SELECT w.work_order_id, w.line_number, s.scheduled_start_at
         FROM work_order_operation w CROSS JOIN sched_operation_schedule s",
    )
    .fetch_one(&pool)
    .await?;
    shop.start(job, line, start).await?;
    let mut options = shop
        .mrp_options(date(3), wamn_mrp::RunType::Authoritative)
        .extract;
    options.snapshot_at = start + TimeDelta::hours(2);
    let s = wamn_mrp::extract(&pool, &options).await?.snapshot;
    assert_eq!(mrp_core::plan(&s)?.capacity_loads[0].existing_s, 7200);
    options.snapshot_at = at(date(4));
    let s = wamn_mrp::extract(&pool, &options).await?.snapshot;
    let result = mrp_core::plan(&s)?;
    assert!(result.capacity_loads.is_empty());
    assert!(result.planned_orders.is_empty());
    assert_eq!(s.supplies.len(), 1);
    assert_eq!(s.supplies[0].revised_eta_date, Some(date(4)));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn published_slot_already_excludes_prior_progress(pool: PgPool) -> TestResult {
    let mut spec = sim_core::fixture::plant::PlantSpec::new("progress", 8);
    spec.station("machine", "main");
    spec.make("pump", "main", 8, &[("machine", 8)], &[]);
    spec.sale("pump", 8, 4);
    let mut shop = Shop::new(&pool, &spec).await?;
    publish_job(&mut shop, &pool).await?;
    sqlx::query("UPDATE work_order SET built_quantity=4")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE sales_order_line SET ordered_quantity=4")
        .execute(&pool)
        .await?;
    shop.run_commands(date(1)).await?;
    let options = shop
        .mrp_options(date(4), wamn_mrp::RunType::Authoritative)
        .extract;
    let s = wamn_mrp::extract(&pool, &options).await?.snapshot;
    assert_eq!(mrp_core::plan(&s)?.capacity_loads[0].existing_s, 14400);
    sqlx::query("UPDATE work_order SET built_quantity=6")
        .execute(&pool)
        .await?;
    let s = wamn_mrp::extract(&pool, &options).await?.snapshot;
    assert_eq!(mrp_core::plan(&s)?.capacity_loads[0].existing_s, 7200);
    Ok(())
}

// With the default seven-day window each sale must ship at midnight,
// before the work of its due day can contribute any finished goods.
async fn ship_on_time(pool: PgPool, plant: PlantSpec) -> TestResult {
    let mut shop = Shop::new(&pool, &plant).await?;
    let mut changed = false;
    let mut shipped = 0;
    for day in 0..plant.days {
        let (run, schedule) = shop.run_commands(date(day)).await?;
        purchases(&mut shop, run, day, A, &mut changed).await?;
        for (index, sale) in plant.sales.iter().enumerate() {
            if sale.day == day {
                assert!(
                    shop.ship(key(Row::SalesLine, index)).await?,
                    "sale {} on day {day}",
                    index + 1
                );
                shipped += 1;
            }
        }
        work(&shop, schedule, day, A, &mut changed).await?;
    }
    assert_eq!(shipped, plant.sales.len());
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn case_a_ships_on_time_with_plain_commands(pool: PgPool) -> TestResult {
    ship_on_time(pool, case_a()).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn case_b_ships_on_time_with_plain_commands(pool: PgPool) -> TestResult {
    ship_on_time(pool, case_b()).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn case_c_ships_on_time_with_plain_commands(pool: PgPool) -> TestResult {
    ship_on_time(pool, case_c()).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_late_start_keeps_the_hours_outside_the_slot_today(pool: PgPool) -> TestResult {
    let mut spec = PlantSpec::new("late start", 8);
    spec.shift = (8, 16);
    spec.station("machine", "main");
    spec.make("pump", "main", 4, &[("machine", 4)], &[]);
    spec.sale("pump", 4, 4);
    let mut shop = Shop::new(&pool, &spec).await?;
    publish_job(&mut shop, &pool).await?;
    let (job, line, start): (Uuid, i32, Time) = sqlx::query_as(
        "SELECT w.work_order_id, w.line_number, s.scheduled_start_at
         FROM work_order_operation w CROSS JOIN sched_operation_schedule s",
    )
    .fetch_one(&pool)
    .await?;
    shop.start(job, line, start + TimeDelta::hours(2)).await?;
    let mut options = shop
        .mrp_options(date(3), wamn_mrp::RunType::Authoritative)
        .extract;
    // Three hours remain with only one hour of slot left. After the slot
    // ends the late start still leaves one hour of work for today.
    for (since_slot, done, hours) in [(3, 1, 3), (3, 2, 2), (5, 2, 1)] {
        options.snapshot_at = start + TimeDelta::hours(since_slot);
        sqlx::query("UPDATE production_execution_operation SET completed_quantity=$1")
            .bind(done)
            .execute(&pool)
            .await?;
        let s = wamn_mrp::extract(&pool, &options).await?.snapshot;
        let loads = mrp_core::plan(&s)?.capacity_loads;
        assert_eq!(loads.len(), 1);
        assert_eq!(loads[0].existing_s, hours * 3600);
        assert_eq!(loads[0].load_date, date(3));
    }
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_19_closed_hours_do_not_finish_wheels(pool: PgPool) -> TestResult {
    check_wheel_start(&pool, 8).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_19_a_start_on_the_second_day_leaves_four_hours(pool: PgPool) -> TestResult {
    check_wheel_start(&pool, 9).await
}

async fn check_wheel_start(pool: &PgPool, day: u32) -> TestResult {
    let spec = sim_core::fixture::plant::twelve_wheels();
    let shop = Shop::new(pool, &spec).await?;
    shop.run_commands(date(8)).await?;
    let firm: Uuid = sqlx::query_scalar("SELECT id FROM mrp_firm_planned_order")
        .fetch_one(pool)
        .await?;
    wamn_mrp::convert_firm_planned_order(pool, firm).await?;
    let (job, line, start, end): (Uuid, i32, Time, Time) = sqlx::query_as(
        "SELECT w.work_order_id, w.line_number, s.scheduled_start_at, s.scheduled_end_at
         FROM work_order_operation w CROSS JOIN sched_operation_schedule s",
    )
    .fetch_one(pool)
    .await?;
    assert_eq!(start, at(date(8)) + TimeDelta::hours(8));
    assert_eq!(end, at(date(9)) + TimeDelta::hours(12));
    shop.start(job, line, at(date(day)) + TimeDelta::hours(8))
        .await?;
    let options = shop.mrp_options(date(day + 1), wamn_mrp::RunType::Authoritative);
    let input = wamn_mrp::extract(pool, &options.extract).await?.snapshot;
    sim_core::fixture::plant::check_open_job(&input)?;
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn step_19_an_early_start_uses_the_open_shift_before_the_slot(pool: PgPool) -> TestResult {
    let mut spec = sim_core::fixture::plant::short_job();
    spec.shift = (8, 16);
    let mut shop = Shop::new(&pool, &spec).await?;
    publish_job(&mut shop, &pool).await?;
    let (job, line, start, end): (Uuid, i32, Time, Time) = sqlx::query_as(
        "SELECT w.work_order_id, w.line_number, s.scheduled_start_at, s.scheduled_end_at
         FROM work_order_operation w CROSS JOIN sched_operation_schedule s",
    )
    .fetch_one(&pool)
    .await?;
    let midnight = at(date(3));
    assert_eq!(start, midnight + TimeDelta::hours(8));
    assert_eq!(end, midnight + TimeDelta::hours(12));
    sqlx::query("UPDATE shift_calendar_window SET start_time='06:00'")
        .execute(&pool)
        .await?;
    shop.start(job, line, midnight + TimeDelta::hours(7))
        .await?;
    let mut options = shop
        .mrp_options(date(3), wamn_mrp::RunType::Authoritative)
        .extract;
    options.snapshot_at = midnight + TimeDelta::hours(9);
    let input = wamn_mrp::extract(&pool, &options).await?.snapshot;
    let loads = mrp_core::plan(&input)?.capacity_loads;
    assert_eq!(loads.len(), 1);
    assert_eq!((loads[0].load_date, loads[0].existing_s), (date(3), 7200));
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn booked_station_hours(pool: PgPool) -> TestResult {
    check_station_hours(pool, false).await
}

#[sqlx::test(migrations = "../../migrations")]
async fn inactive_booked_station_hours(pool: PgPool) -> TestResult {
    check_station_hours(pool, true).await
}

async fn check_station_hours(pool: PgPool, deactivate: bool) -> TestResult {
    let mut spec = PlantSpec::new("split shifts", 8);
    spec.shift = (8, 12);
    spec.station("A", "main");
    spec.make("pump", "main", 1, &[("A", 8)], &[]);
    spec.sale("pump", 1, 4);
    let mut shop = Shop::new(&pool, &spec).await?;
    publish_job(&mut shop, &pool).await?;
    // Add B after publication so the two mornings are booked on A.
    sqlx::raw_sql("INSERT INTO shift_calendar (id,code,name) VALUES (gen_random_uuid(),'B','B');
        INSERT INTO shift_calendar_window (id,shift_calendar_id,weekday,start_time,end_time)
        SELECT gen_random_uuid(),id,d,'12:00','16:00' FROM shift_calendar,generate_series(0,6) d WHERE code='B';
        INSERT INTO sched_resource_group (id,site_location_id,work_center_id,code,name)
        SELECT gen_random_uuid(),site_location_id,work_center_id,'pair','pair' FROM sched_resource;
        INSERT INTO sched_resource (id,site_location_id,code,name,shift_calendar_id,resource_type)
        SELECT gen_random_uuid(),g.site_location_id,'B','B',c.id,'other'
        FROM sched_resource_group g CROSS JOIN shift_calendar c WHERE c.code='B';
        INSERT INTO sched_resource_group_member
        SELECT g.id,r.id,g.site_location_id FROM sched_resource_group g CROSS JOIN sched_resource r")
        .execute(&pool).await?;
    let (job,line,start):(Uuid,i32,Time)=sqlx::query_as(
        "SELECT w.work_order_id,w.line_number,s.scheduled_start_at FROM work_order_operation w CROSS JOIN sched_operation_schedule s")
        .fetch_one(&pool).await?;
    assert_eq!(start, at(start.date_naive()) + TimeDelta::hours(8));
    shop.start(job, line, start).await?;
    if deactivate {
        sqlx::raw_sql(
            "UPDATE sched_resource SET active=false WHERE code='A';
            UPDATE shift_calendar_window SET start_time='08:00' WHERE shift_calendar_id IN
            (SELECT id FROM shift_calendar WHERE code='B')",
        )
        .execute(&pool)
        .await?;
    }
    let mut options = shop
        .mrp_options(start.date_naive(), wamn_mrp::RunType::Authoritative)
        .extract;
    options.snapshot_at = start + TimeDelta::hours(8);
    let input = wamn_mrp::extract(&pool, &options).await?.snapshot;
    // A and B together offer eight hours. After deactivation only B offers eight.
    let capacity = input.capacity.as_ref().ok_or("missing capacity")?;
    let center = capacity
        .work_centers
        .values()
        .next()
        .ok_or("missing center")?;
    assert_eq!(
        center.on(start.date_naive() + TimeDelta::days(1)).bucket_s,
        8 * 3600
    );
    let loads = mrp_core::plan(&input)?.capacity_loads;
    assert_eq!(loads.iter().map(|row| row.existing_s).sum::<i64>(), 14400);
    Ok(())
}
