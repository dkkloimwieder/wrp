//! Compare identical daily runs. A unit costs one unless a catalog supplies costs.
use rust_decimal::Decimal;
use sim_core::fixture::{changes::all_changes, follow::Followed, plant::PlantInputs};
use std::collections::{BTreeMap, BTreeSet};

pub(super) fn measure(
    name: &str,
    i: &PlantInputs,
    r: &Followed,
    initial: usize,
    basis: Option<&sim_core::basis::CostBasis>,
) -> Result<usize, Box<dyn std::error::Error>> {
    let start = i.settings.counted_from().ok_or("start")?;
    let clock = &i.factory.clock;
    let mut late = 0;
    let mut days = 0;
    for s in r.world.sales() {
        let due = clock.day(s.order.need_date)?.first_midnight_at;
        let end = s.shipped_at.unwrap_or(
            clock
                .day(i.settings.end_date().ok_or("end")?)?
                .first_midnight_at,
        );
        if end > due || s.shipped_at.is_none() {
            late += 1;
            days += (end.0 - due.0 + 86399) / 86400;
            println!(
                "LATE {name} {:?} {} {} {} {:?}",
                i.inputs.snapshot.netting, s.order.line.0, s.order.need_date, due.0, s.shipped_at
            );
        }
    }
    let mut stock = Decimal::ZERO;
    for s in r.inputs.iter().filter(|s| s.snapshot_date >= start) {
        let rows: Vec<_> = s
            .opening_stock
            .iter()
            .map(|o| {
                (
                    o.node.clone(),
                    o.free_qty + o.expiring.values().map(|e| e.free_qty).sum::<Decimal>(),
                )
            })
            .collect();
        stock += match basis {
            Some(b) => b.stock_value(&rows)?,
            None => rows.iter().map(|(_, q)| q).sum(),
        };
    }
    let mut balance = BTreeMap::new();
    for o in &r.days[initial].view.planned {
        *balance.entry(&o.place).or_insert(Decimal::ZERO) -= o.quantity;
    }
    let mut jobs = 0;
    for (day, progress) in r.days.iter().zip(
        r.days
            .iter()
            .skip(1)
            .map(|d| &d.progress)
            .chain([&r.last_progress]),
    ) {
        for o in &day.view.planned {
            if progress.released.contains_key(&o.id) {
                *balance.entry(&o.place).or_default() += o.quantity;
                jobs += usize::from(o.order_type == mrp_core::OrderType::Work);
            }
        }
    }
    // Opening plans already include lot rounding. Count additional real units
    // above those plans per item and site, including replacements after losses.
    let extra: Decimal = balance
        .values()
        .filter(|q| **q > Decimal::ZERO)
        .copied()
        .sum();
    let changes = all_changes(&r.days);
    let distinct: BTreeSet<_> = changes
        .iter()
        .map(|c| (c.date, &c.place, &c.order))
        .collect();
    println!(
        "METRIC {name} | {:?} | {late} {days} {} {jobs} {} {extra} {}",
        i.inputs.snapshot.netting,
        stock / Decimal::from(i.settings.days),
        distinct.len(),
        changes.len()
    );
    Ok(late)
}
