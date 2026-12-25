//! Plans of random plants from day to day.
#![expect(clippy::unwrap_used, reason = "the random plants are valid")]

use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{PlanningSnapshot, SupplyType, plan};

#[path = "by_date/plant.rs"]
mod plant;
use plant::{Features, Random, plant};

/// Adds purchases and jobs with their parts. No order is late.
fn with_orders(seed: u64, mut s: PlanningSnapshot) -> PlanningSnapshot {
    let mut g = Random(seed * 31 + 3);
    let mut b = SnapshotBuilder::default();
    for policy in s.policies.iter().filter(|p| !p.phantom) {
        let node = mrp_core::PoolNodeKey {
            item_id: policy.item_id.clone(),
            site_location_id: policy.site_location_id.clone(),
            demand_pool_id: s.common_pool_id.clone(),
        };
        if g.take(3) == 0 {
            b.po(&node, 1 + g.take(9), g.take(40));
        }
        let source = s
            .sources
            .iter()
            .find(|x| x.item_id == policy.item_id)
            .unwrap();
        let bom = s
            .boms
            .iter()
            .find(|bom| Some(&bom.id) == source.bom_revision_id.as_ref());
        if let Some(bom) = bom
            && node.site_location_id.0 == "site"
            && g.take(3) == 0
        {
            let start = g.take(20);
            let units = 1 + g.take(9);
            let job = b.work_order(&node, units, start, start + 3, Some(2));
            for line in &bom.components {
                let part = mrp_core::PoolNodeKey {
                    item_id: line.component_item_id.clone(),
                    ..node.clone()
                };
                b.work_order_input(&job, &part, units, start);
            }
        }
    }
    let extra = b.build();
    s.supplies = extra.supplies;
    for row in &mut s.supplies {
        row.durable_key = format!("order:{}", row.id.0);
        if row.supply_type == SupplyType::PurchaseOrderLine {
            row.id.0.insert_str(0, "open-");
        }
    }
    s.demands.extend(extra.demands);
    s
}

// Recorded on 994af79, before the rule for overdue orders and before the hours by
// date. Without capacity and without a late order, no plan may change. A debug build
// reads the first tenth of the plants.
#[test]
fn plans_without_capacity_and_late_orders_keep_their_digest() {
    let mut digest = 0xcbf2_9ce4_8422_2325_u64;
    let mut lots = 0;
    let (plants, expected) = if cfg!(debug_assertions) {
        (100, (12_132, 15_072_679_099_261_422_327))
    } else {
        (1000, (115_886, 12_710_270_450_790_062_020))
    };
    for seed in 0..plants {
        let sets = [
            "pslt", "psltv", "slty", "lz", "psltf", "sltrk", "pltvLk", "",
        ];
        let features = sets[usize::try_from(seed % 8).unwrap()];
        let mut s = with_orders(seed, plant(seed, Features(features)));
        s.capacity = None;
        let rows = s.supplies.iter();
        assert!(
            rows.clone()
                .all(|row| row.fixed_receipt_date >= Some(day(0)))
        );
        let result = plan(&s).unwrap();
        lots += result.planned_orders.len();
        for byte in serde_json::to_string(&result).unwrap().bytes() {
            digest = (digest ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
    assert_eq!((lots, digest), expected);
}
