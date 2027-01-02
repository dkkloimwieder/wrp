//! Random plants with three levels, three stations and an optional second site.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{Datelike, Days};
use mrp_core::fixture::SnapshotBuilder;
use mrp_core::{
    CapacityDay, CapacityInput, CapacityOperation, DemandRef, ExtKey, LotSizingRule,
    PlanningMethod, PlanningSnapshot, SourceType, WorkCenterCapacity,
};
use rust_decimal::Decimal;

const HOUR: i64 = 3600;

pub struct Random(pub u64);

impl Random {
    /// Returns a number from zero up to and without the limit.
    pub fn take(&mut self, limit: u32) -> i32 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        i32::try_from((self.0 >> 33) % u64::from(limit)).unwrap()
    }

    fn days(&mut self, limit: u32) -> u32 {
        u32::try_from(self.take(limit)).unwrap()
    }
}

pub fn key(text: &str) -> ExtKey {
    ExtKey(text.to_owned())
}

/// Properties of a plant, one letter for each.
///
/// p: period order quantity, s: safety stock, l: limits on lots, t: two sites,
/// v: hours on Saturday and a second vendor, L: long lead times, z: no combined
/// needs, b: buffer, f: time fence, y: yield, r: reorder points, k: a phantom,
/// w: whole units.
#[derive(Clone, Copy)]
pub struct Features<'a>(pub &'a str);

impl Features<'_> {
    pub fn has(self, letter: char) -> bool {
        self.0.contains(letter)
    }
}

/// Gives each item whole units.
pub fn with_whole_units(s: &mut PlanningSnapshot) {
    for policy in &mut s.policies {
        policy.whole_units = true;
    }
    for source in &mut s.sources {
        source.whole_units = true;
    }
}

pub fn plant(seed: u64, features: Features<'_>) -> PlanningSnapshot {
    let has = |letter| features.has(letter);
    let mut g = Random(seed * 7919 + 17);
    let mut b = SnapshotBuilder::default();
    let mut c = CapacityInput::default();
    let stations = [1 + g.take(2), 1 + g.take(2), 1];
    for (i, n) in stations.iter().enumerate() {
        let mut weekly = [CapacityDay::default(); 7];
        weekly[..5].fill(CapacityDay {
            station_s: 16 * HOUR,
            bucket_s: 16 * HOUR * i64::from(*n) * 9 / 10,
        });
        let name = format!("W{i}");
        c.work_centers.insert(
            key(&name),
            WorkCenterCapacity {
                number: name,
                unlimited: false,
                weekly,
                dates: BTreeMap::new(),
            },
        );
    }
    let week = b.calendar(31);
    let second = b.site(&week);
    let items = |b: &mut SnapshotBuilder, name: &str, count: usize| -> Vec<_> {
        (0..count).map(|i| b.item(&format!("{name}{i}"))).collect()
    };
    let raws = items(&mut b, "raw", 3);
    let subs = items(&mut b, "sub", 4);
    let mids = items(&mut b, "mid", 3);
    let goods = items(&mut b, "fg", 4);
    for raw in &raws {
        b.buy(raw, 1 + g.days(8));
    }
    let mut leads = BTreeMap::new();
    let mut revisions = Vec::new();
    for (parents, children) in [(&subs, &raws), (&mids, &subs), (&goods, &mids)] {
        for parent in parents {
            let revision = b.bom(parent);
            let mut used = BTreeSet::new();
            for _ in 0..1 + g.take(2) {
                let child = g.take(u32::try_from(children.len()).unwrap());
                if used.insert(child) {
                    let child = &children[usize::try_from(child).unwrap()];
                    b.component(&revision, child, 1 + g.take(2));
                }
            }
            if g.take(3) == 0 {
                b.component(&revision, &raws[usize::try_from(g.take(3)).unwrap()], 1);
            }
            b.make(parent, &revision, 1);
            let mut steps = Vec::new();
            let (mut fixed, mut unit) = (Decimal::ZERO, Decimal::ZERO);
            for i in 0..1 + g.take(2) {
                let center = key(&format!("W{}", g.take(3)));
                let setup = i64::from(1 + g.take(3)) * HOUR;
                let rate = Decimal::from(1 + g.take(4));
                fixed += Decimal::from(setup) / Decimal::from(16 * HOUR);
                unit += Decimal::from(HOUR) / rate / Decimal::from(16 * HOUR);
                steps.push(CapacityOperation {
                    bom_operation_id: key(&format!("{}-{i}", parent.item_id.0)),
                    work_center_id: center,
                    setup_s: setup.into(),
                    run_rate: rate,
                });
            }
            leads.insert(revision.clone(), (fixed, unit));
            c.routes.insert(revision.clone(), steps);
            revisions.push(revision);
        }
    }
    let mut sold = goods.clone();
    if has('t') {
        for good in goods.iter().take(2) {
            let far = b.item_at(&good.item_id.0, &second);
            b.transfer(&far, &good.site_location_id, 1 + g.days(3));
            sold.push(far);
        }
    }
    for _ in 0..14 + g.take(14) {
        let node = &sold[usize::try_from(g.take(u32::try_from(sold.len()).unwrap())).unwrap()];
        b.sale(node, 1 + g.take(14), 6 + g.take(60));
    }
    for node in subs.iter().chain(&mids).chain(&raws) {
        if g.take(3) == 0 {
            b.free_stock(node, 1 + g.take(10));
        }
    }
    if has('k') {
        // The kit adds a second line for a part that its parent also needs directly.
        let kit = b.item("kit");
        let parts = b.bom(&kit);
        for sub in subs.iter().take(2) {
            b.component(&parts, sub, 1);
        }
        b.make(&kit, &parts, 0);
        for revision in &revisions[subs.len()..subs.len() + mids.len()] {
            b.component(revision, &kit, 1);
        }
    }
    let mut s = b.build();
    s.calendars[0].workday_mask = 31;
    for row in &mut s.demands {
        // Sales are due on working days.
        while row.need_date.weekday().num_days_from_monday() > 4 {
            row.need_date = row.need_date + Days::new(1);
        }
        if let DemandRef::SalesOrderLine(id) = &row.demand {
            row.durable_key = format!("sale:{}", id.0);
        }
    }
    for line in s.boms.iter_mut().flat_map(|bom| &mut bom.components) {
        line.durable_key = format!("line:{}", line.bom_operation_line_id.0);
    }
    for source in &mut s.sources {
        let lead = source.bom_revision_id.as_ref().and_then(|r| leads.get(r));
        if let Some((fixed, unit)) = lead {
            source.lead_time_fixed_days = Some(*fixed);
            source.lead_time_per_unit_days = Some(*unit);
            if has('l') {
                match g.take(4) {
                    0 => source.max_order_qty = Some((6 + g.take(12)).into()),
                    1 => {
                        source.min_order_qty = 4.into();
                        source.max_order_qty = Some((10 + g.take(12)).into());
                    }
                    2 => source.order_multiple = Some(5.into()),
                    _ => {}
                }
            }
        } else if has('l') && source.source_type != SourceType::Make && g.take(3) == 0 {
            source.min_order_qty = 10.into();
        }
    }
    for policy in &mut s.policies {
        policy.combine_days = [1, 7, 7, 14][usize::try_from(g.take(4)).unwrap()];
        if policy.item_id.0 == "kit" {
            policy.phantom = true;
            continue;
        }
        if has('p') && g.take(5) == 0 {
            policy.lot_sizing_rule = LotSizingRule::Poq;
            policy.period_order_days = Some(10);
        }
        if has('s') && g.take(4) == 0 {
            policy.safety_stock_qty = (1 + g.take(5)).into();
        }
        policy.gr_processing_days = u32::from(g.take(4) == 0);
    }
    let mut g = Random(seed * 104_729 + 5);
    if has('v') {
        for center in c.work_centers.values_mut() {
            center.weekly[5] = center.weekly[0];
        }
        let purchases = s
            .sources
            .iter()
            .filter(|x| x.source_type == SourceType::Buy);
        let second: Vec<_> = purchases
            .map(|source| {
                let mut other = source.clone();
                other.id = key(&format!("{}-second", source.id.0));
                other.priority += 1;
                other.lead_time_days = 1;
                other
            })
            .collect();
        for source in &mut s.sources {
            if source.source_type == SourceType::Buy {
                source.lead_time_days = 4 + g.days(6);
            }
        }
        s.sources.extend(second);
    }
    for source in &mut s.sources {
        if has('L')
            && let Some(days) = &mut source.lead_time_fixed_days
        {
            *days += Decimal::from(8);
        }
    }
    for source in &mut s.sources {
        if has('y') && source.lead_time_fixed_days.is_some() && g.take(2) == 0 {
            // The old fixture loses units only after all the work.
            let count = source
                .bom_revision_id
                .as_ref()
                .and_then(|id| c.routes.get(id))
                .map_or(1, Vec::len);
            source.operation_yields = vec![Decimal::ONE_HUNDRED; count.saturating_sub(1)];
            source
                .operation_yields
                .push([80, 90, 95][usize::try_from(g.take(3)).unwrap()].into());
        }
    }
    for policy in &mut s.policies {
        if has('r')
            && policy.safety_stock_qty.is_zero()
            && !policy.phantom
            && g.take(5) == 0
            && !policy.item_id.0.starts_with("fg")
        {
            policy.planning_method = PlanningMethod::Rop;
            policy.reorder_point_qty = Some((3 + g.take(8)).into());
            policy.lot_sizing_rule = LotSizingRule::MinMax;
            policy.max_stock_qty = Some((20 + g.take(20)).into());
            policy.period_order_days = None;
        }
        if has('z') {
            policy.combine_days = 0;
        }
        if has('f') {
            policy.planning_time_fence_days = 2;
        }
    }
    if has('w') {
        with_whole_units(&mut s);
    }
    if has('b') {
        c.capacity_buffer_days = 2;
    }
    s.capacity = Some(c);
    s
}
