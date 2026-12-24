//! A small catalog with numbers equal to the keys.

use cost_core::{Cost, CostErrors, CostInput, Rate, RawOperation, StandardCosts, standard_costs};
use mrp_core::{
    ExtKey, ItemSource, NodeKey, PlanningSnapshot, PoolNodeKey,
    fixture::{SnapshotBuilder, day},
};
use rust_decimal::Decimal;

/// Parses a decimal literal of a test.
pub fn dec(text: &str) -> Decimal {
    let value = Decimal::from_str_exact(text);
    assert!(value.is_ok(), "invalid test number {text}");
    value.unwrap_or_default()
}

/// Returns a key from its text.
pub fn key(text: &str) -> ExtKey {
    ExtKey(text.into())
}

/// Drops the pool of a fixture node.
pub fn node(item: &PoolNodeKey) -> NodeKey {
    NodeKey {
        item_id: item.item_id.clone(),
        site_location_id: item.site_location_id.clone(),
    }
}

type Change = Box<dyn Fn(&mut ItemSource)>;

/// Snapshot builder with the cost inputs beside it.
#[derive(Default)]
pub struct Catalog {
    pub plan: SnapshotBuilder,
    pub input: CostInput,
    changes: Vec<(ExtKey, Change)>,
}

impl Catalog {
    /// Adds a purchased item with a unit cost at the default site.
    pub fn part(&mut self, name: &str, unit_cost: &str) -> PoolNodeKey {
        let item = self.plan.item(name);
        self.plan.buy(&item, 1);
        self.price(&item, unit_cost);
        item
    }

    /// Sets the unit cost of an item.
    pub fn price(&mut self, item: &PoolNodeKey, unit_cost: &str) {
        self.input
            .unit_costs
            .insert(item.item_id.clone(), dec(unit_cost));
    }

    /// Sets both rates of a work center.
    pub fn rate(&mut self, center: &str, labor: &str, overhead: &str) {
        self.input.rates.insert(
            key(center),
            Rate {
                labor: Some(dec(labor)),
                overhead: Some(dec(overhead)),
            },
        );
    }

    /// Adds a revision with parts in base units.
    pub fn bom(&mut self, item: &PoolNodeKey, parts: &[(&PoolNodeKey, &str)]) -> ExtKey {
        let revision = self.plan.bom(item);
        for (part, quantity) in parts {
            self.plan.component(&revision, part, dec(quantity));
        }
        revision
    }

    /// Adds an operation with a setup in hours.
    pub fn operation(&mut self, revision: &ExtKey, center: &str, setup_h: &str, run_rate: &str) {
        let list = self.input.operations.entry(revision.clone()).or_default();
        let number = format!("{}-OP{}", revision.0, list.len() + 1);
        list.push(RawOperation {
            id: key(&number),
            number,
            work_center_id: key(center),
            setup_s: Some(dec(setup_h) * dec("3600")),
            run_rate: Some(dec(run_rate)),
        });
    }

    /// Adds a make source with a standard lot.
    pub fn make(&mut self, item: &PoolNodeKey, revision: &ExtKey, lot: &str) -> ExtKey {
        let source = self.plan.make(item, revision, 1);
        self.input.standard_lots.insert(source.clone(), dec(lot));
        source
    }

    /// Changes a source after the builder has finished.
    pub fn change(&mut self, source: &ExtKey, change: impl Fn(&mut ItemSource) + 'static) {
        self.changes.push((source.clone(), Box::new(change)));
    }

    /// Returns the snapshot for the cost on Day 0 and the cost inputs.
    pub fn finish(self) -> (PlanningSnapshot, CostInput) {
        let mut snapshot = self.plan.build();
        snapshot.calc_horizon_date = day(0);
        for (id, change) in &self.changes {
            for source in snapshot.sources.iter_mut().filter(|s| s.id == *id) {
                change(source);
            }
        }
        (snapshot, self.input)
    }

    /// Calculates the cost on Day 0.
    pub fn costs(self) -> Result<StandardCosts, CostErrors> {
        let (snapshot, input) = self.finish();
        standard_costs(&snapshot, &input)
    }
}

/// Compares the three values at six decimal places.
pub fn assert_cost(costs: &StandardCosts, item: &PoolNodeKey, expected: [&str; 3]) {
    let actual = costs.standard(&node(item)).map(Cost::rounded);
    let [material, labor, overhead] = expected.map(dec);
    assert_eq!(
        actual,
        Some(Cost {
            material,
            labor,
            overhead
        }),
        "{item:?}"
    );
}
