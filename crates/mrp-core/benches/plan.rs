//! Run with `cargo bench -p mrp-core --bench plan --features test-util`.
//! For a tenth of the workload set MRP_BENCH_ITEMS=500 and MRP_BENCH_DEMANDS=5000.

use std::env;
use std::error::Error;
use std::num::NonZeroUsize;
use std::time::{Duration, Instant};

use mrp_core::{
    DemandRef, ExtKey, LotSizingRule, PlanningMethod, PlanningSnapshot, SafetyStockPolicy,
    SourceType, SupplyType,
    fixture::{SnapshotBuilder, day},
    plan,
};

fn size(name: &str, default: usize) -> Result<usize, String> {
    match env::var(name) {
        Ok(value) => value
            .parse::<NonZeroUsize>()
            .map(NonZeroUsize::get)
            .map_err(|_| format!("{name} must be a positive integer, got {value:?}")),
        Err(env::VarError::NotPresent) => Ok(default),
        Err(e) => Err(format!("{name} {e}")),
    }
}

fn snapshot(
    items: usize,
    demands: usize,
    levels: usize,
    sites: usize,
    days: usize,
) -> Result<PlanningSnapshot, Box<dyn Error>> {
    let horizon = i32::try_from(days)?;
    if i64::from(horizon) > (chrono::NaiveDate::MAX - day(0)).num_days() {
        return Err("MRP_BENCH_DAYS exceeds the date range".into());
    }
    let mut b = SnapshotBuilder::default();
    let mut locations = vec![ExtKey("site".into())];
    for _ in 1..sites {
        locations.push(b.site(&ExtKey("daily".into())));
    }

    // Build each product family bottom up. Some plants receive their raw
    // material by transfer. Higher assemblies also reuse it directly.
    let mut nodes = Vec::with_capacity(items);
    let mut remaining = demands;
    for i in 0..items {
        let family = i / levels;
        let level = i % levels;
        let site = &locations[family % sites];
        let name = format!("item-{i:06}");
        let node = b.item_at(&name, site);
        if level == 0 {
            let origin = if sites > 1 && family.is_multiple_of(3) {
                let other = &locations[(family + 1) % sites];
                b.transfer(&node, other, 2);
                b.item_at(&name, other)
            } else {
                node.clone()
            };
            b.buy(&origin, 5);
            if family.is_multiple_of(2) {
                b.po(&origin, 12, horizon.min(4));
            }
        } else {
            let bom = b.bom(&node);
            b.component(&bom, &nodes[i - 1], 1);
            if level > 1 && level.is_multiple_of(2) {
                b.component(&bom, &nodes[i - level], 2);
            }
            b.make(&node, &bom, 2);
            if level == 1 && family.is_multiple_of(2) && remaining > 0 {
                let run = horizon.min(2);
                let job = b.work_order(&node, 6, 0, run, Some(u32::try_from(run)?));
                b.work_order_input(&job, &nodes[i - 1], 6, 0);
                remaining -= 1;
            }
        }
        if i.is_multiple_of(4) {
            b.free_stock(&node, 8);
        }
        nodes.push(node);
    }

    // Cycle through all levels for finished goods and spare parts. Pair
    // forecasts with sales on the first round so each bucket is unique.
    for (i, node) in nodes.iter().cycle().enumerate() {
        if remaining == 0 {
            break;
        }
        let need = i32::try_from(i % days)?;
        if i < items && i.is_multiple_of(3) && remaining >= 2 {
            b.forecast(node, 10, (need - 1).max(0));
            remaining -= 1;
        }
        b.sale(node, 1 + i % 7, need);
        remaining -= 1;
    }

    let mut s = b.build();
    s.display_horizon_date = day(horizon);
    s.calc_horizon_date = day(horizon);
    for (i, p) in s.policies.iter_mut().enumerate() {
        match i % 8 {
            0 => {
                p.planning_method = PlanningMethod::Rop;
                p.lot_sizing_rule = LotSizingRule::MinMax;
                p.reorder_point_qty = Some(10.into());
                p.max_stock_qty = Some(40.into());
            }
            1 | 2 => {
                p.lot_sizing_rule = LotSizingRule::Foq;
                p.fixed_order_qty = Some(12.into());
            }
            3 | 4 => {
                p.lot_sizing_rule = LotSizingRule::Poq;
                p.period_order_days = Some(14);
            }
            5 | 6 => {
                p.safety_stock_qty = 5.into();
                if i % 8 == 6 {
                    p.safety_stock_policy = SafetyStockPolicy::Hard;
                }
            }
            _ => {}
        }
        if i.is_multiple_of(7) {
            p.planning_time_fence_days = 5;
        }
    }
    for (i, row) in s.demands.iter_mut().enumerate() {
        row.durable_key = format!("demand-{i:08}");
    }
    for row in &mut s.supplies {
        row.durable_key.clone_from(&row.id.0);
    }
    for line in s.boms.iter_mut().flat_map(|bom| &mut bom.components) {
        line.durable_key.clone_from(&line.bom_operation_line_id.0);
    }
    Ok(s)
}

#[cfg(target_os = "linux")]
fn peak_rss() -> Option<String> {
    let status = std::fs::read_to_string("/proc/self/status").ok()?;
    let value = status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))?;
    Some(value.trim().to_owned())
}

#[cfg(not(target_os = "linux"))]
fn peak_rss() -> Option<String> {
    None
}

fn main() -> Result<(), Box<dyn Error>> {
    let items = size("MRP_BENCH_ITEMS", 5_000)?;
    let demands = size("MRP_BENCH_DEMANDS", 50_000)?;
    let levels = size("MRP_BENCH_LEVELS", 5)?.min(items);
    let sites = size("MRP_BENCH_SITES", 2)?;
    let days = size("MRP_BENCH_DAYS", 180)?;
    let start = Instant::now();
    let s = snapshot(items, demands, levels, sites, days)?;
    let build = start.elapsed();
    println!("items={items} levels={levels} sites={sites} days={days}");
    let transfers = s
        .sources
        .iter()
        .filter(|r| r.source_type == SourceType::Transfer)
        .count();
    let forecasts = s
        .demands
        .iter()
        .filter(|r| matches!(r.demand, DemandRef::Forecast(_)))
        .count();
    let jobs = s
        .supplies
        .iter()
        .filter(|r| r.supply_type == SupplyType::WorkOrder)
        .count();
    println!(
        "policies={} BOMs={} transfer_routes={transfers}",
        s.policies.len(),
        s.boms.len()
    );
    println!(
        "demands={} forecasts={forecasts} purchase_orders={} work_orders={jobs}",
        s.demands.len(),
        s.supplies.len() - jobs
    );
    println!("snapshot_build={build:.3?}");

    // plan() includes validation. Drop each result before timing the next call.
    let mut times = [Duration::ZERO; 3];
    for (i, elapsed) in times.iter_mut().enumerate() {
        let start = Instant::now();
        let result = plan(&s)?;
        *elapsed = start.elapsed();
        println!("plan[{}]={elapsed:.3?}", i + 1);
        if i == 0 {
            println!(
                "planned_orders={} requirements={} pegs={} actions={}",
                result.planned_orders.len(),
                result.requirements.len(),
                result.peggings.len(),
                result.actions.len()
            );
        }
    }
    times.sort_unstable();
    println!("median={:.3?}", times[1]);
    println!(
        "peak_rss={}",
        peak_rss().as_deref().unwrap_or("not available")
    );
    Ok(())
}
