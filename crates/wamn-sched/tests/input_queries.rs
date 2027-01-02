//! Count SQL statements for the same extraction with two different batch sizes.
mod common;
use common::{Fixture, SchedFixture, snapshot_at};
use sqlx::PgPool;
use std::{
    sync::atomic::{AtomicUsize, Ordering},
    time::Instant,
};

static COUNT: AtomicUsize = AtomicUsize::new(0);
struct Queries;
impl log::Log for Queries {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target() == "sqlx::query"
    }
    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            COUNT.fetch_add(1, Ordering::Relaxed);
        }
    }
    fn flush(&self) {}
}

#[sqlx::test(migrations = "../../migrations")]
async fn statements_do_not_grow_with_orders(pool: PgPool) -> anyhow::Result<()> {
    log::set_logger(&Queries).map_err(|_| anyhow::anyhow!("query logger"))?;
    log::set_max_level(log::LevelFilter::Trace);
    let f = Fixture::new(pool.clone()).await?;
    let item = f.item("pump").await?;
    let bolt = f.item("bolt").await?;
    f.buy(bolt, 1).await?;
    f.make(item, f.bom("route", item).await?, 1).await?;
    let job = f.work_order("job", item, 100, 0, 1, 4).await?;
    f.work_order_input(job, 1, bolt, 200, 0, 98).await?;
    f.stock("bolts", bolt, 500000).await?;
    let s = SchedFixture { base: &f };
    s.resource(
        "center",
        s.calendar("shift").await?,
        "work_center",
        Some(f.site.work_center),
    )
    .await?;
    sqlx::query("UPDATE work_order_operation SET run_rate=100,setup_time=0,operation_yield_pct=95")
        .execute(&pool)
        .await?;
    let mut first = None;
    let large = std::env::var_os("MEASURE_INPUTS").is_some();
    for size in [1, if large { 2000 } else { 12 }] {
        if size > 1 {
            sqlx::query("INSERT INTO work_order SELECT (jsonb_populate_record(w,jsonb_build_object('id',uuidv7(),'number','copy'||n))).*
                FROM work_order w CROSS JOIN generate_series(2,$1) n").bind(size).execute(&pool).await?;
            sqlx::raw_sql("INSERT INTO work_order_operation(work_order_id,line_number,number,type_id,status_id,work_center_id,quantity,uom_id,run_rate,setup_time,operation_yield_pct)
                SELECT w.id,10,w.number,o.type_id,o.status_id,o.work_center_id,o.quantity,o.uom_id,100,0,95 FROM work_order w CROSS JOIN work_order_operation o WHERE w.number LIKE 'copy%';
                INSERT INTO work_order_operation_line(work_order_operation_id,line_number,number,type_id,status_id,item_id,demand_pool_id,expected_quantity,uom_id,component_yield_pct)
                SELECT o.id,1,o.number,l.type_id,l.status_id,l.item_id,l.demand_pool_id,200,l.uom_id,98 FROM work_order_operation o CROSS JOIN work_order_operation_line l WHERE o.number LIKE 'copy%';
                ANALYZE work_order; ANALYZE work_order_operation; ANALYZE work_order_operation_line;").execute(&pool).await?;
        }
        let opts = wamn_mrp::ExtractOptions::new(snapshot_at());
        let run = wamn_mrp::run(
            &pool,
            &wamn_mrp::RunOptions {
                extract: opts.clone(),
                run_type: wamn_mrp::RunType::Authoritative,
                snapshot_uri: None,
            },
        )
        .await?;
        let mut sched = s.options();
        sched.mrp_run_id = Some(run.run_id);
        sched.material_mode = sched_core::MaterialConstraintMode::On;
        sched.supply_links = Some(sched_core::shared::SupplyLinks::Fixed);
        for i in 0..if large { 4 } else { 2 } {
            COUNT.store(0, Ordering::Relaxed);
            let now = Instant::now();
            let plan = wamn_mrp::extract(&pool, &opts).await?;
            let mrp = now.elapsed();
            let a = COUNT.swap(0, Ordering::Relaxed);
            let now = Instant::now();
            let schedule = wamn_sched::extract(&pool, &sched).await?;
            let b = COUNT.swap(0, Ordering::Relaxed);
            println!(
                "{size} orders MRP {mrp:?} schedule {:?} queries {a} {b}",
                now.elapsed()
            );
            assert_eq!(plan.snapshot.demands.len(), usize::try_from(size)?);
            assert_eq!(schedule.snapshot.orders.len(), usize::try_from(size)?);
            if i > 0 {
                assert!(a > 0 && b > 0);
                assert_eq!(*first.get_or_insert((a, b)), (a, b));
            }
        }
    }
    Ok(())
}
