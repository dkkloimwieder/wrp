//! Five-item plants with one shift and no random events.
use super::*;
use mrp_core::{
    ExpiringStock, ExtKey, OpeningStock, PlanningResult, PlanningSnapshot, PoolNodeKey, SourceType,
    SupplyRef,
};
use sim_core::{
    fixture::{date, midnight, plant::PlantInputs},
    random::Generator,
};
use std::collections::{BTreeMap, BTreeSet};
type Test<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn plant(seed: u64) -> Test<(PlantSpec, PlantInputs, [usize; 6])> {
    let mut genr = Generator::new(seed);
    let mut draw = |max: u32| u32::try_from(genr.next_u64() % u64::from(max)).unwrap_or_default();
    let mut p = PlantSpec::new(&format!("seed {seed}"), 20);
    let east = draw(2) == 1;
    let expiry = draw(3) == 0;
    p.combine_days = 1 + draw(7);
    p.station("bench", "main");
    p.buy("wire", "main", 1 + draw(3));
    if expiry {
        p.goods[0].stock = 1;
        p.sale("wire", 1, 3);
    }
    let site = if east {
        p.sites.push("east".into());
        "east"
    } else {
        "main"
    };
    p.station("mill", site);
    p.buy("steel", site, 1 + draw(3));
    p.make(
        "shaft",
        site,
        1 + draw(3),
        &[("mill", 1 << draw(3))],
        &[("steel", 1 + draw(2), 0)],
    );
    if east {
        p.transfer("shaft", "main", "east", 1 + draw(2));
    }
    for name in ["pump", "gate"] {
        p.make(
            name,
            "main",
            1 + draw(3),
            &[("bench", 1 << draw(3))],
            &[("shaft", 1, 0), ("wire", 1 + draw(2), 0)],
        );
        for _ in 0..2 + draw(3) {
            p.sale(name, 1 + draw(3), 10 + draw(9));
        }
    }
    let mut inputs = p.inputs()?;
    let policy = &mut inputs.settings.policies[0];
    policy.release_days = Some(7);
    policy.replan_days = 1;
    policy.schedule_days = Some(1);
    let s = &mut inputs.inputs.snapshot;
    if expiry {
        let (node, q) = inputs.inputs.opening.stock[0].clone();
        s.opening_stock.push(OpeningStock {
            node,
            free_qty: Decimal::ZERO,
            hard_inventory: BTreeMap::new(),
            expiring: BTreeMap::from([(
                ExtKey("wire-lot".into()),
                ExpiringStock {
                    last_usable_date: date(4),
                    free_qty: q,
                },
            )]),
        });
    }
    let safety = draw(2) == 1;
    if safety {
        // Avoid a day-zero production order before its inputs can arrive.
        let i = usize::try_from(draw(2))?;
        s.policies[i].safety_stock_qty = (1 + draw(3)).into();
    }
    let minimum = draw(2) == 1;
    for src in s
        .sources
        .iter_mut()
        .filter(|s| s.source_type == SourceType::Buy)
    {
        if minimum {
            src.min_order_qty = (2 + draw(4)).into();
        }
        if draw(2) == 1 {
            src.order_multiple = Some((2 + draw(3)).into());
        }
    }
    let multiple = s
        .sources
        .iter()
        .any(|s| s.order_multiple.is_some_and(|q| q > Decimal::ONE));
    Ok((
        p,
        inputs,
        [safety, minimum, multiple, expiry, east, true].map(usize::from),
    ))
}

// These plants have whole quantities and 100 percent yield. A rounded lot
// can add at most min - 1 or multiple - 1 after rounding the minimum up.
fn excess(s: &PlanningSnapshot, r: &PlanningResult) -> Option<PoolNodeKey> {
    let nodes: BTreeSet<_> = r.planned_orders.iter().map(|o| &o.node).collect();
    for node in nodes {
        let needs: Decimal = r
            .requirements
            .iter()
            .filter(|n| &n.node == node)
            .map(|n| n.required_qty)
            .sum();
        let floor: Decimal = s
            .policies
            .iter()
            .filter(|p| p.item_id == node.item_id && p.site_location_id == node.site_location_id)
            .map(|p| p.safety_stock_qty)
            .sum();
        let stock: Decimal = s
            .opening_stock
            .iter()
            .filter(|b| &b.node == node)
            .map(|b| b.free_qty)
            .sum();
        let expiring: Decimal = r
            .peggings
            .iter()
            .filter(|p| matches!(&p.supply,SupplyRef::LotInventory{node:n,..} if n==node))
            .map(|p| p.pegged_qty)
            .sum();
        let open: Decimal = s
            .supplies
            .iter()
            .filter(|o| &o.node == node)
            .map(|o| o.remaining_qty)
            .sum();
        let mut remaining = (needs + floor - stock - expiring - open).max(Decimal::ZERO);
        for o in r.planned_orders.iter().filter(|o| &o.node == node) {
            let Some(source) = s.sources.iter().find(|src| src.id == o.item_source_id) else {
                return Some(node.clone());
            };
            let step = source.order_multiple.unwrap_or(Decimal::ONE);
            let min = (source.min_order_qty / step).ceil() * step;
            let linked: Decimal = r
                .peggings
                .iter()
                .filter(|p| p.supply == SupplyRef::Planned(o.id))
                .map(|p| p.pegged_qty)
                .sum();
            let smallest = if o.quantity <= min {
                Decimal::ONE
            } else {
                o.quantity - step + Decimal::ONE
            };
            remaining -= linked.max(smallest);
        }
        if remaining < Decimal::ZERO {
            return Some(node.clone());
        }
    }
    None
}

// Each shift ends before midnight. An unfinished job at midnight on
// its receipt date missed its last shift. These plants have no processing.
pub(super) fn late_work(run: &sim_core::fixture::follow::Followed) -> bool {
    run.inputs.iter().any(|s| {
        s.supplies.iter().any(|o| {
            o.supply_type == mrp_core::SupplyType::WorkOrder
                && o.fixed_receipt_date
                    .is_some_and(|end| end <= s.snapshot_date)
        })
    })
}

#[test]
fn two_hundred_plants() -> Test {
    let mut totals = [0; 6];
    let mut failures = 0;
    let mut first = None;
    for anchor in [CombineStart::FirstNeed, CombineStart::Fixed] {
        let (mut skipped, mut changed, mut plans, mut excesses) = (0, 0, 0, 0);
        for seed in 0..200 {
            let (p, mut inputs, features) = plant(seed)?;
            if anchor == CombineStart::FirstNeed {
                for (sum, n) in totals.iter_mut().zip(features) {
                    *sum += n;
                }
            }
            inputs.inputs.snapshot.netting = Netting::MrpDates {
                combine_start: anchor,
            };
            let run = follow(&inputs, &p.sale_names()).map_err(|e| format!("seed {seed}: {e}"))?;
            if features[3] > 0 {
                assert!(!run.inputs[0].opening_stock[0].expiring.is_empty());
            }
            let late = late_work(&run)
                || run
                    .world
                    .sales()
                    .iter()
                    .zip(&p.sales)
                    .any(|(s, n)| s.shipped_at.is_none_or(|time| time > midnight(n.day)));
            skipped += usize::from(late);
            let mut previous = None;
            let mut differences = 0;
            let mut material = 0;
            let mut detail = String::new();
            for (s, d) in run.inputs.iter().zip(&run.days) {
                let r = plan(s)?;
                let bad = excess(s, &r);
                excesses += usize::from(bad.is_some());
                let current = (s, &r);
                let diff = compare(
                    previous.as_ref().map(|(s, r)| (*s, r)).unwrap_or(current),
                    current,
                    &d.progress,
                    bad.as_ref(),
                )?;
                material += diff.mrp;
                if bad.is_some() {
                    println!("limit {anchor:?} seed {seed}\n{}", diff.table);
                }
                differences += diff.mrp + diff.scheduled;
                if detail.is_empty() && !diff.table.is_empty() {
                    detail = diff.table;
                }
                previous = Some((s, r));
                plans += 1;
            }
            if late {
                let changes = all_changes(&run.days);
                if differences > 0 || !changes.is_empty() {
                    println!(
                        "LATE {anchor:?} {seed} mrp={material} scheduled={} changes={} {detail}",
                        differences - material,
                        changes.len()
                    );
                    for c in changes {
                        println!("{c}");
                    }
                }
            } else {
                let changes = all_changes(&run.days);
                if differences > 0 || !changes.is_empty() {
                    changed += 1;
                    println!(
                        "{anchor:?} seed {seed} material={material} scheduled={} fields={}",
                        differences - material,
                        changes.len()
                    );
                    println!("TABLE {anchor:?} {seed}\n{detail}END");
                    if first.is_none() {
                        first = Some(format!(
                            "{anchor:?} seed {seed} changes={} dates/units={differences} {:?}\n{detail}",
                            changes.len(),
                            changes.first()
                        ));
                    }
                }
            }
        }
        println!(
            "{anchor:?} features {totals:?} plans {plans} late {skipped} changed {changed} excess {excesses}"
        );
        failures += changed + excesses;
    }
    assert_eq!(failures, 0, "{}", first.unwrap_or_default());
    Ok(())
}
