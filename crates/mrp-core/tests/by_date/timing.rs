//! Time and peak memory of one large plan. It also runs on older versions of the planner.

use std::time::Instant;

use chrono::Days;
use mrp_core::{
    DemandRef, ExtKey, PlanningSnapshot, PoolNodeKey, fixture::plan_compact_with_stages,
};

use super::plant::{Features, key, plant};

/// Copies one plant with its stations and gives each sale five dates.
fn large(copies: usize) -> PlanningSnapshot {
    let base = plant(3, Features("pslt"));
    let mut s = base.clone();
    let hours = base.capacity.as_ref().unwrap();
    for n in 1..copies {
        let copy = |id: &ExtKey| key(&format!("{}~{n}", id.0));
        for row in &base.policies {
            let mut row = row.clone();
            row.item_id = copy(&row.item_id);
            row.durable_key = format!("{}\0{}", row.item_id.0, row.site_location_id.0);
            s.policies.push(row);
        }
        for row in &base.sources {
            let mut row = row.clone();
            row.id = copy(&row.id);
            row.item_id = copy(&row.item_id);
            row.bom_id = row.bom_id.as_ref().map(copy);
            row.bom_revision_id = row.bom_revision_id.as_ref().map(copy);
            s.sources.push(row);
        }
        for row in &base.boms {
            let mut row = row.clone();
            row.id = copy(&row.id);
            row.bom_id = copy(&row.bom_id);
            for line in &mut row.components {
                line.bom_operation_line_id = copy(&line.bom_operation_line_id);
                line.component_item_id = copy(&line.component_item_id);
            }
            s.boms.push(row);
        }
        for row in &base.opening_stock {
            let mut row = row.clone();
            row.node.item_id = copy(&row.node.item_id);
            s.opening_stock.push(row);
        }
        let capacity = s.capacity.as_mut().unwrap();
        for (id, center) in &hours.work_centers {
            capacity.work_centers.insert(copy(id), center.clone());
        }
        for (id, route) in &hours.routes {
            let mut route = route.clone();
            for operation in &mut route {
                operation.bom_operation_id = copy(&operation.bom_operation_id);
                operation.work_center_id = copy(&operation.work_center_id);
            }
            capacity.routes.insert(copy(id), route);
        }
    }
    s.demands.clear();
    for n in 0..copies {
        for (i, sale) in base.demands.iter().enumerate() {
            for week in 0..5_u64 {
                let mut row = sale.clone();
                if n > 0 {
                    let item_id = key(&format!("{}~{n}", row.node.item_id.0));
                    row.node = PoolNodeKey {
                        item_id,
                        ..row.node
                    };
                }
                row.demand = DemandRef::SalesOrderLine(key(&format!("s{n}-{i}-{week}")));
                row.durable_key = format!("sale:{n}-{i}-{week}");
                row.need_date = row.need_date + Days::new(week * 14 + 7);
                s.demands.push(row);
            }
        }
    }
    s
}

fn peak_memory() -> String {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let line = status.lines().find(|line| line.starts_with("VmHWM"));
    line.unwrap_or("no peak memory").to_owned()
}

/// BY_DATE_COPIES=400 cargo test -p mrp-core --release --test by_date timing -- --ignored --nocapture
#[test]
#[ignore = "measures time and memory"]
fn timing() {
    let copies = std::env::var("BY_DATE_COPIES").map_or(40, |n| n.parse().unwrap());
    let mut s = large(copies);
    if std::env::var("BY_DATE_CAPACITY_OFF").is_ok() {
        s.capacity = None;
    }
    let before = peak_memory();
    for _ in 0..3 {
        let mut last = Instant::now();
        let start = last;
        let mut stages = Vec::new();
        let result = plan_compact_with_stages(&s, |stage| {
            stages.push(format!("{stage} {:.2}", last.elapsed().as_secs_f64()));
            last = Instant::now();
        });
        let count = result.unwrap().planned_orders().len();
        let seconds = start.elapsed().as_secs_f64();
        eprintln!(
            "{count} lots, {seconds:.2} s ({}), {before} -> {}",
            stages.join(", "),
            peak_memory()
        );
    }
}
