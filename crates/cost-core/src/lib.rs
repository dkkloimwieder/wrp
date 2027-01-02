//! Pure calculation of standard costs, without a database.
//!
//! [standard_costs] costs every source of a planning snapshot from the
//! purchase prices, rates and normal lots in a [CostInput]. All values are
//! for one base unit in one currency. The calculation never uses zero for a
//! missing value. It reports all problems together in [CostErrors].

#![warn(missing_docs)]

mod calculate;
mod error;
mod routes;

use std::collections::BTreeMap;

use mrp_core::{ExtKey, ItemSource, NodeKey};
use rust_decimal::{Decimal, RoundingStrategy};
use serde::{Deserialize, Serialize};

#[doc(inline)]
pub use calculate::standard_costs;
#[doc(inline)]
pub use error::{
    ComponentRef, CostErrors, CostFault, CostFaultCode, ItemAtSite, ItemRef, OperationRef, SiteRef,
    USED_BY_LIMIT, WorkCenterRef,
};
#[doc(inline)]
pub use routes::preferred_sources;

/// Cost inputs that the planning snapshot does not contain.
///
/// A missing map entry means that nobody entered the value.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CostInput {
    /// Purchase cost of one base unit by item.
    pub unit_costs: BTreeMap<ExtKey, Decimal>,
    /// Purchase cost of one base unit by purchase source. It wins over the one of the item.
    #[serde(default)]
    pub source_costs: BTreeMap<ExtKey, Decimal>,
    /// Cost of one hour of station time by work center.
    pub rates: BTreeMap<ExtKey, Rate>,
    /// Units started in a normal lot by source.
    pub standard_lots: BTreeMap<ExtKey, Decimal>,
    /// Active operations by BOM revision, in route order.
    pub operations: BTreeMap<ExtKey, Vec<RawOperation>>,
    /// Numbers and names for error messages.
    pub names: Names,
}

impl CostInput {
    /// Returns the purchase cost of one base unit from a source.
    #[must_use]
    pub fn price(&self, source: &ItemSource) -> Option<Decimal> {
        let own = self.source_costs.get(&source.id);
        own.or_else(|| self.unit_costs.get(&source.item_id))
            .copied()
    }
}

/// Hourly rates of a work center, each absent until somebody enters it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rate {
    /// Labor cost of one hour.
    pub labor: Option<Decimal>,
    /// Overhead cost of one hour.
    pub overhead: Option<Decimal>,
}

/// One operation of a BOM revision as stored, before any check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RawOperation {
    /// BOM operation key.
    pub id: ExtKey,
    /// Business number for messages.
    pub number: String,
    /// Work center whose rates apply.
    pub work_center_id: ExtKey,
    /// Setup seconds for each lot, or None for an invalid stored value.
    pub setup_s: Option<Decimal>,
    /// Base units for each hour, or None for a missing or invalid value.
    pub run_rate: Option<Decimal>,
}

/// Business number and name of a record.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Name {
    /// Number that people use for the record.
    pub number: String,
    /// Descriptive name, if any.
    pub name: Option<String>,
}

/// Numbers and names by key. A message shows the key if its entry is absent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Names {
    /// Items.
    pub items: BTreeMap<ExtKey, Name>,
    /// Sites.
    pub sites: BTreeMap<ExtKey, Name>,
    /// Work centers.
    pub work_centers: BTreeMap<ExtKey, Name>,
}

/// Material, labor and overhead of one base unit.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cost {
    /// Purchased parts at all levels.
    pub material: Decimal,
    /// Labor at all levels.
    pub labor: Decimal,
    /// Overhead at all levels.
    pub overhead: Decimal,
}

impl Cost {
    /// Adds the three values, or returns None if the sum is out of range.
    pub fn total(self) -> Option<Decimal> {
        self.material
            .checked_add(self.labor)?
            .checked_add(self.overhead)
    }

    /// Rounds each value half-up to six decimal places for storage.
    pub fn rounded(self) -> Self {
        let round =
            |n: Decimal| n.round_dp_with_strategy(6, RoundingStrategy::MidpointAwayFromZero);
        Self {
            material: round(self.material),
            labor: round(self.labor),
            overhead: round(self.overhead),
        }
    }
}

/// One part that a make source consumes, after the expansion of phantoms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PartUse {
    /// Business keys of the BOM lines from the source down to this part.
    pub path: Vec<String>,
    /// BOM line of the part itself.
    pub bom_operation_line_id: ExtKey,
    /// Part consumed.
    pub component_item_id: ExtKey,
    /// Base units for one started unit, with the component loss of every line on the path.
    pub quantity: Decimal,
    /// Base units for one started unit without component loss.
    pub net_quantity: Decimal,
    /// Standard cost of one base unit of the part at the producing site.
    pub cost: Cost,
}

/// Time and rates of one operation that a make source pays for.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OperationCost {
    /// Share of starts reaching this operation.
    pub input_rate: Decimal,
    /// BOM operation key.
    pub bom_operation_id: ExtKey,
    /// Work center of the operation.
    pub work_center_id: ExtKey,
    /// Setup seconds for each lot.
    pub setup_s: Decimal,
    /// Started base units for each hour.
    pub run_rate: Decimal,
    /// Started units that share one setup. None occurs only without a setup.
    pub standard_lot_qty: Option<Decimal>,
    /// Labor cost of one hour.
    pub labor_rate: Decimal,
    /// Overhead cost of one hour.
    pub overhead_rate: Decimal,
}

/// Unrounded cost of one source and the values behind it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceCost {
    /// Cost of one good base unit.
    pub cost: Cost,
    /// Parts for one started unit in BOM order. Empty for purchases and transfers.
    pub parts: Vec<PartUse>,
    /// Operations in route order. Empty for purchases, transfers and phantoms.
    pub operations: Vec<OperationCost>,
}

/// Costs of all sources and the source that sets each standard cost.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StandardCosts {
    /// Cost by source key.
    pub by_source: BTreeMap<ExtKey, SourceCost>,
    /// Source with the lowest priority number, then the smallest key, by item and site.
    pub preferred: BTreeMap<NodeKey, ExtKey>,
}

impl StandardCosts {
    /// Returns the unrounded standard cost of an item at a site.
    pub fn standard(&self, node: &NodeKey) -> Option<Cost> {
        let source = self.preferred.get(node)?;
        Some(self.by_source.get(source)?.cost)
    }
}
