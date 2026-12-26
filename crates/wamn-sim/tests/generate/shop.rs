//! A small factory for the tests of the generators.

use std::collections::BTreeMap;

use chrono::NaiveDate;
use cost_core::{CostInput, Rate, RawOperation, standard_costs};
use mrp_core::SourceType;
use mrp_core::fixture::{SnapshotBuilder, day};
use mrp_core::{ExtKey, ItemPlanningPolicy, ItemSource, NodeKey, PlanningSnapshot, PoolNodeKey};
use rust_decimal::Decimal;
use wamn_sim::generate::catalog::{Catalog, Customer, SaleItem, SiteItems};
use wamn_sim::generate::factory::{Factory, WorkCenter};
use wamn_sim::generate::{LoadSettings, OrderSettings, Quantity, StockSettings};

pub fn dec(text: &str) -> Decimal {
    text.parse().unwrap()
}

pub fn at(node: &PoolNodeKey) -> NodeKey {
    NodeKey {
        item_id: node.item_id.clone(),
        site_location_id: node.site_location_id.clone(),
    }
}

/// Builds a factory. The first site has the name `site` and works on every day.
#[derive(Default)]
pub struct ShopBuilder {
    pub rows: SnapshotBuilder,
    operations: BTreeMap<ExtKey, Vec<RawOperation>>,
    centers: Vec<WorkCenter>,
}

impl ShopBuilder {
    /// Adds a work center with these open hours in each week.
    pub fn center(&mut self, name: &str, site: &ExtKey, week_hours: u64) {
        self.centers.push(WorkCenter {
            id: ExtKey(name.into()),
            number: name.into(),
            name: format!("Name of {name}"),
            site: site.0.clone(),
            week_s: week_hours * 3_600,
        });
    }

    /// Adds a route. Each step has a work center, its setup seconds and its units for each hour.
    pub fn make(
        &mut self,
        node: &PoolNodeKey,
        steps: &[(&str, u32, u32)],
        parts: &[(&PoolNodeKey, u32)],
    ) {
        let revision = self.rows.bom(node);
        for (part, quantity) in parts {
            self.rows.component(&revision, part, *quantity);
        }
        self.rows.make(node, &revision, 1);
        let steps = steps
            .iter()
            .zip(1..)
            .map(|((center, setup, rate), line)| RawOperation {
                id: ExtKey(format!("{} {line}", revision.0)),
                number: line.to_string(),
                work_center_id: ExtKey((*center).into()),
                setup_s: Some((*setup).into()),
                run_rate: Some((*rate).into()),
            });
        self.operations.insert(revision.clone(), steps.collect());
    }

    pub fn build(self) -> Shop {
        Shop {
            snapshot: self.rows.build(),
            operations: self.operations,
            centers: self.centers,
        }
    }
}

#[derive(Clone)]
pub struct Shop {
    pub snapshot: PlanningSnapshot,
    pub operations: BTreeMap<ExtKey, Vec<RawOperation>>,
    pub centers: Vec<WorkCenter>,
}

impl Shop {
    pub fn policy(&mut self, node: &PoolNodeKey) -> &mut ItemPlanningPolicy {
        let rows = self.snapshot.policies.iter_mut();
        let mut rows = rows.filter(|row| {
            row.item_id == node.item_id && row.site_location_id == node.site_location_id
        });
        rows.next().unwrap()
    }

    pub fn source(&mut self, node: &PoolNodeKey) -> &mut ItemSource {
        let rows = self.snapshot.sources.iter_mut();
        let mut rows = rows.filter(|row| {
            row.item_id == node.item_id && row.site_location_id == node.site_location_id
        });
        rows.next().unwrap()
    }

    pub fn factory(&self) -> Factory {
        let mut input = CostInput {
            operations: self.operations.clone(),
            ..CostInput::default()
        };
        for policy in &self.snapshot.policies {
            input
                .unit_costs
                .insert(policy.item_id.clone(), Decimal::ONE);
        }
        let rate = Rate {
            labor: Some(Decimal::ONE),
            overhead: Some(Decimal::ONE),
        };
        for center in &self.centers {
            input.rates.insert(center.id.clone(), rate);
        }
        let sources = self.snapshot.sources.iter();
        for source in sources.filter(|row| row.source_type == SourceType::Make) {
            input.standard_lots.insert(source.id.clone(), Decimal::TEN);
        }
        let costs = standard_costs(&self.snapshot, &input).unwrap();
        Factory::new(&self.snapshot, &costs, &input.names, self.centers.clone()).unwrap()
    }

    /// Puts all rows in the opposite order.
    pub fn reverse(&mut self) {
        let rows = &mut self.snapshot;
        rows.policies.reverse();
        rows.sources.reverse();
        rows.sites.reverse();
        rows.calendars.reverse();
        rows.boms.reverse();
        for bom in &mut rows.boms {
            bom.components.reverse();
        }
        self.centers.reverse();
    }
}

/// A catalog in which these items can be sold. Every day is a working day.
pub fn catalog(sold: &[&PoolNodeKey]) -> Catalog {
    let mut sites = BTreeMap::<_, Vec<_>>::new();
    for node in sold {
        let items = sites.entry(node.site_location_id.clone()).or_default();
        items.push(sale_item(&node.item_id.0));
    }
    let sites = sites.into_iter().map(|(id, mut items)| {
        items.sort_by(|a, b| a.number.cmp(&b.number));
        SiteItems {
            number: id.0.clone(),
            id,
            items,
            working_days: days(-1_000, 3_000),
        }
    });
    Catalog {
        customers: ["C1", "C2", "C3"]
            .map(|number| Customer {
                id: ExtKey(format!("id of {number}")),
                number: number.into(),
            })
            .into(),
        sites: sites.collect(),
    }
}

pub fn sale_item(number: &str) -> SaleItem {
    SaleItem {
        id: ExtKey(number.into()),
        number: number.into(),
        unit: "EA".into(),
        rate: Some(Decimal::ONE),
        levels: 1,
        is_part: false,
    }
}

pub fn days(first: i32, last: i32) -> Vec<NaiveDate> {
    (first..=last).map(day).collect()
}

/// Settings with a load and a level demand, without a variation and without top items.
pub fn load_settings(percent: u32) -> LoadSettings {
    LoadSettings {
        load_percent: percent,
        peak: None,
        variation_percent: 0,
        top_items_percent: 20,
    }
}

pub fn order_settings(orders: u32, items: u32, load: LoadSettings) -> OrderSettings {
    OrderSettings {
        orders,
        lines_per_order: 1,
        items,
        min_levels: 1,
        sales_days: 90,
        quantity: Quantity::Load(load),
        seed: 1,
    }
}

/// Settings that give each item exactly these days of demand after its lead time.
pub fn stock_settings(cover_days: u32) -> StockSettings {
    StockSettings {
        cover_lead_time: true,
        min_cover_days: cover_days,
        max_cover_days: cover_days,
        min_stock_percent: 100,
        max_stock_percent: 100,
        empty_items_percent: 0,
        seed: 1,
    }
}

/// The 64-bit FNV-1a hash of some rows.
pub fn digest(rows: impl IntoIterator<Item = String>) -> u64 {
    rows.into_iter().fold(0xcbf2_9ce4_8422_2325, |hash, row| {
        let bytes = row.bytes().chain([0]);
        bytes.fold(hash, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3)
        })
    })
}
