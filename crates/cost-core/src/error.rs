//! Problems in the cost data, collected for one answer.

use std::{
    backtrace::{Backtrace, BacktraceStatus},
    fmt,
};

use mrp_core::ExtKey;
use serde::Serialize;

/// Largest number of assemblies that one problem lists.
pub const USED_BY_LIMIT: usize = 100;

// Keep one message readable.
const NAMES_IN_MESSAGE: usize = 20;

/// The reason why a cost cannot be calculated.
///
/// The order puts problems of many items first and those of single items last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CostFaultCode {
    /// Items need each other, directly or through other items.
    Cycle,
    /// A work center has no labor rate or no overhead rate.
    MissingRate,
    /// A component or a transferred item has no source in the cost interval.
    MissingSource,
    /// A make source has no BOM revision, or more than one, for the cost interval.
    MissingRevision,
    /// A source has a value that no calculation can use.
    InvalidSource,
    /// A BOM line has no positive quantity or a unit of another family.
    InvalidComponent,
    /// A purchased item has no unit cost.
    MissingUnitCost,
    /// A make source has setup time but no standard lot.
    MissingStandardLot,
    /// A BOM revision has no active operation.
    MissingOperation,
    /// An operation has no usable positive run rate.
    MissingRunRate,
    /// An operation has a negative, nonfinite or too large setup time.
    InvalidSetupTime,
    /// A cost is too large to store.
    CostOutOfRange,
}

/// Identity of an item in a message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ItemRef {
    /// Item number.
    pub item: String,
    /// Item name, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_name: Option<String>,
    /// Item key.
    pub item_id: ExtKey,
}

/// Identity of a component item in a message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ComponentRef {
    /// Item number of the component.
    pub component: String,
    /// Item name of the component, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub component_name: Option<String>,
    /// Item key of the component.
    pub component_item_id: ExtKey,
    /// BOM line that names the component.
    pub bom_operation_line_id: ExtKey,
}

/// Identity of a site in a message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct SiteRef {
    /// Site number.
    pub site: String,
    /// Site name, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub site_name: Option<String>,
    /// Site location key.
    pub site_location_id: ExtKey,
}

/// Identity of a work center in a message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct WorkCenterRef {
    /// Work center number.
    pub work_center: String,
    /// Work center name, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub work_center_name: Option<String>,
    /// Work center key.
    pub work_center_id: ExtKey,
}

/// Identity of a BOM operation in a message.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct OperationRef {
    /// Operation number.
    pub operation: String,
    /// BOM operation key.
    pub bom_operation_id: ExtKey,
}

/// An item at one site.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct ItemAtSite {
    /// The item.
    #[serde(flatten)]
    pub item: ItemRef,
    /// The site.
    #[serde(flatten)]
    pub site: SiteRef,
}

/// One problem with the records involved.
///
/// Serialization gives one flat object and omits the fields that do not apply.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub struct CostFault {
    /// Stable code of the problem.
    pub code: CostFaultCode,
    /// The item with the problem.
    #[serde(flatten)]
    pub item: Option<ItemRef>,
    /// The site of the item or work center.
    #[serde(flatten)]
    pub site: Option<SiteRef>,
    /// Source key. A source has no business number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub item_source_id: Option<ExtKey>,
    /// The component of the item.
    #[serde(flatten)]
    pub component: Option<ComponentRef>,
    /// The work center with the problem.
    #[serde(flatten)]
    pub work_center: Option<WorkCenterRef>,
    /// The operation with the problem, or one example for a work center.
    #[serde(flatten)]
    pub operation: Option<OperationRef>,
    /// The first [USED_BY_LIMIT] assemblies that use the item, by item number.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub used_by: Vec<ItemAtSite>,
    /// Number of all assemblies that use the item.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub used_by_total: Option<usize>,
    /// Items of a cycle. Each one needs the next, and the last one needs the first.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub cycle: Vec<ItemAtSite>,
    /// Complete sentence for a person.
    pub message: String,
}

impl CostFault {
    pub(crate) fn new(code: CostFaultCode, message: impl Into<String>) -> Self {
        Self {
            code,
            item: None,
            site: None,
            item_source_id: None,
            component: None,
            work_center: None,
            operation: None,
            used_by: Vec::new(),
            used_by_total: None,
            cycle: Vec::new(),
            message: message.into(),
        }
    }
}

pub(crate) fn name_list(names: &[&str]) -> String {
    let total = names.len();
    let shown = names.len().min(NAMES_IN_MESSAGE);
    let mut text = names[..shown].join(", ");
    if total > shown {
        text += &format!(" and {} more", total - shown);
    }
    text
}

/// All problems that prevent a standard cost calculation.
#[derive(Debug)]
pub struct CostErrors {
    faults: Vec<CostFault>,
    backtrace: Backtrace,
}

impl CostErrors {
    pub(crate) fn new(faults: Vec<CostFault>) -> Self {
        Self {
            faults,
            backtrace: Backtrace::capture(),
        }
    }

    /// Returns the problems in a stable order, by code and then by number.
    pub fn faults(&self) -> &[CostFault] {
        &self.faults
    }

    /// Returns whether at least one problem has this code.
    pub fn contains(&self, code: CostFaultCode) -> bool {
        self.faults.iter().any(|fault| fault.code == code)
    }
}

impl fmt::Display for CostErrors {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.faults.len();
        let noun = if count == 1 { "error" } else { "errors" };
        write!(f, "The estimated cost has {count} {noun}.")?;
        for fault in &self.faults {
            write!(f, "\n{}", fault.message)?;
        }
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for CostErrors {}
