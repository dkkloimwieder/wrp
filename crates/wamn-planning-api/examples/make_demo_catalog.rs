//! Rebuild the fixed demo files with cargo run -p wamn-planning-api --example make_demo_catalog.
//! The CSV files describe items and operations. `src/demo_catalog.rs` adds the resources for each work center.
use anyhow::{Context, Result};
use rust_decimal::Decimal;
use std::fmt::Write;

struct SplitMix64(u64);

impl SplitMix64 {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        (z ^ (z >> 31)) % limit
    }
}

const DAY_SECONDS: u64 = 16 * 3600;
const SETUP_SECONDS: u64 = 1800;

fn build_limit(ops: u64, rate: Decimal) -> Result<u64> {
    // All operations on a route have the same setup and rate.
    let run_seconds = DAY_SECONDS - ops * SETUP_SECONDS;
    let units = Decimal::from(run_seconds)
        .checked_mul(rate)
        .and_then(|n| n.checked_div(Decimal::from(ops * 3600)))
        .context("Invalid demo capacity")?;
    let whole = u64::try_from(units.floor())?;
    Ok(match whole {
        0..=9 => whole.max(1),
        10..=99 => whole / 5 * 5,
        _ => whole / 50 * 50,
    })
}

// An own sequence, so that new columns change no earlier value.
const COST_SEED: u64 = 1303;

/// Builds item and component CSV text in a stable order.
pub fn generate() -> Result<(String, String)> {
    let mut rng = SplitMix64(702);
    // Draw purchase lead times first. Write those rows once we know all parent lots.
    let mut purchases: Vec<_> = (0..5000).map(|_| (10 + rng.below(51), 0_u64)).collect();
    let mut builds = String::new();
    let mut bom =
        String::from("parent,operation,work_center,setup_time,run_rate,component,quantity\n");
    let mut part = 0;
    let mut next_shared = [0; 3];
    let mut chain_count = 0;
    // The first 800 routes are shared. The rest start at the bottom of each private chain.
    for route in 0..1200 {
        let shared = route < 800;
        let depth = match route {
            0..500 => 1,
            500..700 => 2,
            700..800 => 3,
            _ => 1 + (route - 800) / 20,
        };
        let mut previous = None;
        for level in (if shared { depth } else { 1 })..=depth {
            let (number, name, category, stock) = if shared {
                (
                    format!("D10-S{route:03}"),
                    format!("Shared assembly {route}"),
                    "shared",
                    if route % 5 == 0 { 100 } else { 0 },
                )
            } else if level == depth {
                (
                    format!("D10-F{depth:02}-{:02}", route % 20),
                    format!("Product {route}"),
                    "finished",
                    0,
                )
            } else {
                // 3420 eligible links. Two of every nine give 760 stocked links.
                let stock = if depth < 20 && chain_count % 9 < 2 {
                    5
                } else {
                    0
                };
                chain_count += 1;
                (
                    format!("D10-A{chain_count:04}"),
                    format!("Assembly {chain_count}"),
                    "subassembly",
                    stock,
                )
            };
            let mut lines = Vec::new();
            if let Some(child) = previous {
                lines.push((child, 1));
            }
            if level > 1 {
                let index = if shared {
                    if level == 2 {
                        route - 500
                    } else {
                        500 + route - 700
                    }
                } else {
                    let eligible = match level {
                        2 => 500,
                        3 => 700,
                        _ => 800,
                    };
                    let cursor = &mut next_shared[level.min(4) - 2];
                    let index = *cursor % eligible;
                    *cursor += 1;
                    index
                };
                // Keep upper links light so deep products stay below 1000 units.
                let qty = if level <= 2 { 1 + rng.below(2) } else { 1 };
                lines.push((format!("D10-S{index:03}"), qty));
            }
            let parts = if shared { 3 } else { 2 + rng.below(3) };
            let quantities: Vec<_> = (0..parts).map(|_| 1 + rng.below(4)).collect();
            let ops = 1 + rng.below(2);
            // At 0.333334 units per hour, one unit rounds up to 10,800 seconds.
            let rates: &[&str] = match category {
                "shared" => &["12", "15", "20", "30", "60"],
                "finished" => &["0.333334", "0.4", "0.5", "0.75", "1", "2"],
                _ => &["1", "1.2", "1.5", "2", "3", "4"],
            };
            let rate = rates[(level + route) % rates.len()].parse::<Decimal>()?;
            let max = build_limit(ops, rate)?;
            for qty in quantities {
                lines.push((format!("D10-P{part:04}"), qty));
                let used = max.checked_mul(qty).context("Component usage overflow")?;
                let largest = &mut purchases[part].1;
                *largest = (*largest).max(used);
                part = (part + 7919) % purchases.len();
            }
            let lot = max.min(if shared { 100 } else { 10 });
            let days = Decimal::from(ops * lot * 3600)
                .checked_div(rate)
                .and_then(|run| run.checked_add(Decimal::from(ops * SETUP_SECONDS)))
                .and_then(|total| total.checked_div(Decimal::from(DAY_SECONDS)))
                .context("Invalid demo lead time")?
                .ceil();
            let period = if category == "finished" { "" } else { "7" };
            writeln!(
                builds,
                "{number},{name},{category},{level},{days},,{period},{stock},{max},"
            )?;
            let center = rng.below(10);
            for (i, (component, qty)) in lines.iter().enumerate() {
                let op = if ops == 2 && i >= lines.len() / 2 {
                    2
                } else {
                    1
                };
                let wc = (center + op - 1) % 10;
                writeln!(
                    bom,
                    "{number},{op}0,D10-W{wc},{SETUP_SECONDS},{rate},{component},{qty}"
                )?;
            }
            previous = Some(number);
        }
    }
    let mut items = String::from(
        "number,name,kind,levels,lead_time_days,vendor,period_order_days,stock_qty,max_order_qty,unit_cost\n",
    );
    let mut costs = SplitMix64(COST_SEED);
    for (i, (days, largest)) in purchases.into_iter().enumerate() {
        let stock = if i % 4 == 0 { 200 } else { 0 };
        let max = largest
            .checked_mul(10)
            .and_then(|n| n.checked_next_multiple_of(100))
            .context("Purchase quantity overflow")?
            .clamp(500, 5000);
        let cents = 50 + costs.below(4951);
        writeln!(
            items,
            "D10-P{i:04},Part {i},purchased,0,{days},D10-V{:02},7,{stock},{max},{}.{:02}",
            i % 20,
            cents / 100,
            cents % 100
        )?;
    }
    items.push_str(&builds);
    Ok((items, bom))
}

#[cfg(not(test))]
fn main() -> Result<()> {
    let (items, bom) = generate()?;
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("demo");
    std::fs::write(dir.join("item.csv"), items)?;
    std::fs::write(dir.join("bom.csv"), bom)?;
    Ok(())
}
