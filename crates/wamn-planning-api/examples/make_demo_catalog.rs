//! Rebuild the fixed demo files with cargo run -p wamn-planning-api --example make_demo_catalog.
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

/// Builds item and component CSV text in a stable order.
pub fn generate() -> Result<(String, String)> {
    let mut rng = SplitMix64(702);
    let mut items =
        String::from("number,name,kind,levels,lead_time_days,vendor,period_order_days,stock_qty\n");
    let mut bom =
        String::from("parent,operation,work_center,setup_time,run_rate,component,quantity\n");
    for i in 0..5000 {
        let days = 10 + rng.below(51);
        let stock = if i % 4 == 0 { 200 } else { 0 };
        writeln!(
            items,
            "D10-P{i:04},Part {i},purchased,0,{days},D10-V{:02},7,{stock}",
            i % 20
        )?;
    }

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
            for _ in 0..parts {
                lines.push((format!("D10-P{part:04}"), 1 + rng.below(4)));
                part = (part + 7919) % 5000;
            }
            let ops = 1 + rng.below(2);
            // At 0.333334 units per hour, one unit rounds up to 10,800 seconds.
            let rates: &[&str] = match category {
                "shared" => &["12", "15", "20", "30", "60"],
                "finished" => &["0.333334", "0.4", "0.5", "0.75", "1", "2"],
                _ => &["1", "1.2", "1.5", "2", "3", "4"],
            };
            let rate = rates[(level + route) % rates.len()].parse::<Decimal>()?;
            let lot = if shared { 100 } else { 10 };
            // Each working day has two eight-hour shifts.
            let setup_s = 1800;
            let days = Decimal::from(ops * lot * 3600)
                .checked_div(rate)
                .and_then(|run| run.checked_add(Decimal::from(ops * setup_s)))
                .and_then(|total| total.checked_div(Decimal::from(16 * 3600)))
                .context("Invalid demo lead time")?
                .ceil();
            let period = if category == "finished" { "" } else { "7" };
            writeln!(
                items,
                "{number},{name},{category},{level},{days},,{period},{stock}"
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
                    "{number},{op}0,D10-W{wc},{setup_s},{rate},{component},{qty}"
                )?;
            }
            previous = Some(number);
        }
    }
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
