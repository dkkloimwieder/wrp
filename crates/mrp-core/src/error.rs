//! Planning failures and the context needed to diagnose them.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

use chrono::NaiveDate;
use rust_decimal::Decimal;

use crate::{ExtKey, ItemSource, NodeKey};

/// A planning failure with structured context and a capture-site backtrace.
#[derive(Debug)]
pub struct PlanError {
    error_type: ErrorType,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum ErrorType {
    #[error("{0}")]
    InternalInvariant(String),
    #[error("sourcing cycle through {0:?}")]
    Cycle(Vec<NodeKey>),
    #[error("no positive lot satisfies the constraints of source {0:?}")]
    InfeasibleLot(ExtKey),
    #[error("{reason} for source {}", source_id.0)]
    NoGoodUnit { source_id: ExtKey, reason: Box<str> },
    #[error(
        "plan exceeds max_plan_rows = {0} planned orders plus requirements. Use a shorter horizon, less demand or a larger maximum order quantity to make the run smaller."
    )]
    PlanRowLimitExceeded(i64),
    #[error("the daily limit of {limit} lots per item and site would be exceeded")]
    LotLimitExceeded {
        limit: usize,
        count: usize,
        node: Option<NodeKey>,
    },
    #[error("insufficient working days in the scheduling window for calendar {0:?}")]
    CalendarExhausted(ExtKey),
    #[error("missing {field} for scheduling {id:?}")]
    MissingCalendar { field: &'static str, id: ExtKey },
    #[error("duplicate {entity} key {id:?}")]
    DuplicateKey { entity: &'static str, id: ExtKey },
    #[error("transfer date outside the supported range")]
    TransitOutOfRange,
    #[error("no common working day for calendars {source_calendar:?} and {destination_calendar:?}")]
    SchedulingConflict {
        source_calendar: ExtKey,
        destination_calendar: ExtKey,
    },
    #[error("missing effective route for {0:?} on {1} with sources {2:?}")]
    MissingRoute(NodeKey, NaiveDate, Box<[ExtKey]>),
    #[error(
        "phantom item {} has a yield below 100 at source {source_id:?}, but MRP makes no order for it",
        node.item_id.0
    )]
    PhantomYield {
        node: Box<NodeKey>,
        source_id: ExtKey,
    },
    #[error("missing planning policy for {0:?}")]
    MissingPolicy(NodeKey),
    #[error("invalid {field} for {key}")]
    InvalidSnapshot { field: &'static str, key: String },
    #[error("decimal overflow during {0}")]
    ArithmeticOverflow(&'static str),
    #[error("division by zero in {0}")]
    DivisionByZero(&'static str),
    #[error("invalid {field} value {value}")]
    InvalidQuantity { field: &'static str, value: Decimal },
    #[error("{field} is {value} for {record}, but item {} has whole units", item.0)]
    Fraction {
        field: &'static str,
        value: Decimal,
        item: Box<ExtKey>,
        record: Box<str>,
    },
    #[error("positive component requirement rounds to zero at six decimal places")]
    RequirementRoundsToZero,
    #[error("planning horizon is out of range")]
    HorizonOutOfRange,
}

fn capture(error_type: ErrorType) -> PlanError {
    PlanError {
        error_type,
        backtrace: Backtrace::capture(),
    }
}

pub(crate) fn internal_invariant(message: impl Into<String>) -> PlanError {
    capture(ErrorType::InternalInvariant(message.into()))
}

/// Report a cycle in the sourcing graph with its ordered path.
pub(crate) fn cycle(path: Vec<NodeKey>) -> PlanError {
    capture(ErrorType::Cycle(path))
}

/// Report a source whose constraints admit no positive order quantity.
pub(crate) fn infeasible_lot(item_source_id: ExtKey) -> PlanError {
    capture(ErrorType::InfeasibleLot(item_source_id))
}

/// Report a source of a whole item with an order that gives no whole good unit.
///
/// The order can be a part of a fixed order quantity.
pub(crate) fn no_good_unit(
    source: &ItemSource,
    start: Decimal,
    fixed: Option<Decimal>,
) -> PlanError {
    let batch = fixed.map(|fixed| format!("fixed_order_qty {}: ", fixed.normalize()));
    let reason = format!(
        "{}an order that starts {} gives no whole good unit at a yield of {} percent",
        batch.unwrap_or_default(),
        start.normalize(),
        source.item_yield().normalize()
    );
    capture(ErrorType::NoGoodUnit {
        source_id: source.id.clone(),
        reason: reason.into(),
    })
}

pub(crate) fn plan_row_limit_exceeded(limit: i64) -> PlanError {
    capture(ErrorType::PlanRowLimitExceeded(limit))
}

pub(crate) fn lot_limit_exceeded(limit: usize, count: usize) -> PlanError {
    capture(ErrorType::LotLimitExceeded {
        limit,
        count,
        node: None,
    })
}

/// Report a calendar with too few working days in the scheduling window.
pub(crate) fn calendar_exhausted(calendar: ExtKey) -> PlanError {
    capture(ErrorType::CalendarExhausted(calendar))
}

pub(crate) fn missing_calendar(field: &'static str, id: &ExtKey) -> PlanError {
    capture(ErrorType::MissingCalendar {
        field,
        id: id.clone(),
    })
}

pub(crate) fn duplicate_key(entity: &'static str, id: &ExtKey) -> PlanError {
    capture(ErrorType::DuplicateKey {
        entity,
        id: id.clone(),
    })
}

pub(crate) fn transit_out_of_range() -> PlanError {
    capture(ErrorType::TransitOutOfRange)
}

/// Report calendars with no common working day in the scheduling window.
pub(crate) fn scheduling_conflict(
    source_calendar: ExtKey,
    destination_calendar: ExtKey,
) -> PlanError {
    capture(ErrorType::SchedulingConflict {
        source_calendar,
        destination_calendar,
    })
}

/// Report an auto-planned item and site with no effective route.
pub(crate) fn missing_route(node: NodeKey, day: NaiveDate, sources: Box<[ExtKey]>) -> PlanError {
    capture(ErrorType::MissingRoute(node, day, sources))
}

pub(crate) fn missing_policy(node: NodeKey) -> PlanError {
    capture(ErrorType::MissingPolicy(node))
}

pub(crate) fn phantom_yield(node: NodeKey, source_id: ExtKey) -> PlanError {
    capture(ErrorType::PhantomYield {
        node: Box::new(node),
        source_id,
    })
}

pub(crate) fn invalid_snapshot(field: &'static str, key: impl fmt::Debug) -> PlanError {
    capture(ErrorType::InvalidSnapshot {
        field,
        key: format!("{key:?}"),
    })
}

pub(crate) fn arithmetic_overflow(operation: &'static str) -> PlanError {
    capture(ErrorType::ArithmeticOverflow(operation))
}

pub(crate) fn division_by_zero(field: &'static str) -> PlanError {
    capture(ErrorType::DivisionByZero(field))
}

pub(crate) fn invalid_quantity(field: &'static str, value: Decimal) -> PlanError {
    capture(ErrorType::InvalidQuantity { field, value })
}

/// Report a stored quantity with a fraction for an item with whole units.
pub(crate) fn fraction(
    field: &'static str,
    value: Decimal,
    item: &ExtKey,
    record: impl fmt::Display,
) -> PlanError {
    capture(ErrorType::Fraction {
        field,
        value: value.normalize(),
        item: Box::new(item.clone()),
        record: record.to_string().into(),
    })
}

pub(crate) fn requirement_rounds_to_zero() -> PlanError {
    capture(ErrorType::RequirementRoundsToZero)
}

/// Report a display or grouping date after the last supported date.
pub(crate) fn horizon_out_of_range() -> PlanError {
    capture(ErrorType::HorizonOutOfRange)
}

impl PlanError {
    pub(crate) fn at_lot_limit(
        mut self,
        owner: &NodeKey,
        limit: Option<i64>,
        remaining: usize,
    ) -> Self {
        if let ErrorType::LotLimitExceeded { count, node, .. } = &mut self.error_type {
            // A failed trial spends no rows. Prefer the configured limit when
            // the split that stopped planning also exceeds the remaining rows.
            if let Some(limit) = limit
                && *count > remaining
            {
                return plan_row_limit_exceeded(limit);
            }
            *node = Some(owner.clone());
        }
        self
    }

    /// Whether an internal planner invariant failed.
    pub fn is_internal_invariant(&self) -> bool {
        matches!(self.error_type, ErrorType::InternalInvariant(_))
    }

    /// Whether a quantity calculation exceeded decimal capacity.
    pub fn is_arithmetic_overflow(&self) -> bool {
        matches!(self.error_type, ErrorType::ArithmeticOverflow(_))
    }

    /// Whether a conversion rate or lot divisor was zero.
    pub fn is_division_by_zero(&self) -> bool {
        matches!(self.error_type, ErrorType::DivisionByZero(_))
    }

    /// Whether a quantity or rate violated its sign constraint.
    pub fn is_invalid_quantity(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidQuantity { .. })
    }

    /// Whether a positive requirement vanished at six decimal places.
    pub fn is_requirement_rounded_to_zero(&self) -> bool {
        matches!(self.error_type, ErrorType::RequirementRoundsToZero)
    }

    /// Whether the calculation horizon exceeded the supported date range.
    pub fn is_horizon_out_of_range(&self) -> bool {
        matches!(self.error_type, ErrorType::HorizonOutOfRange)
    }

    /// Whether the sourcing graph contains a cycle.
    pub fn is_cycle(&self) -> bool {
        matches!(self.error_type, ErrorType::Cycle(_))
    }

    /// Ordered nodes in the sourcing cycle, when present.
    pub fn cycle_path(&self) -> Option<&[NodeKey]> {
        match &self.error_type {
            ErrorType::Cycle(path) => Some(path),
            _ => None,
        }
    }

    /// Whether a source has no feasible positive lot.
    pub fn is_infeasible_lot(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::InfeasibleLot(_) | ErrorType::NoGoodUnit { .. }
        )
    }

    /// Whether planned orders and requirements exceeded the configured run limit.
    pub fn is_plan_row_limit_exceeded(&self) -> bool {
        matches!(self.error_type, ErrorType::PlanRowLimitExceeded(_))
    }

    /// Whether the lot count exceeds the daily limit for one item at one site.
    pub fn is_lot_limit_exceeded(&self) -> bool {
        matches!(self.error_type, ErrorType::LotLimitExceeded { .. })
    }

    /// Whether a phantom item has a make source with a yield below 100.
    pub fn is_phantom_yield(&self) -> bool {
        matches!(self.error_type, ErrorType::PhantomYield { .. })
    }

    /// Source whose lot constraints or yield failed, when applicable.
    pub fn item_source_id(&self) -> Option<&ExtKey> {
        match &self.error_type {
            ErrorType::InfeasibleLot(id)
            | ErrorType::NoGoodUnit { source_id: id, .. }
            | ErrorType::PhantomYield { source_id: id, .. } => Some(id),
            _ => None,
        }
    }

    /// Whether a calendar or the site needed to resolve it was missing.
    pub fn is_missing_calendar(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingCalendar { .. })
    }

    /// Whether a snapshot key appeared more than once in the same index.
    pub fn is_duplicate_key(&self) -> bool {
        matches!(self.error_type, ErrorType::DuplicateKey { .. })
    }

    /// Entity name and key of the duplicate snapshot row, when applicable.
    pub fn duplicate_key(&self) -> Option<(&'static str, &ExtKey)> {
        match &self.error_type {
            ErrorType::DuplicateKey { entity, id } => Some((entity, id)),
            _ => None,
        }
    }

    /// Whether a schedule ran out of dates or common working days.
    pub fn is_scheduling_conflict(&self) -> bool {
        matches!(
            self.error_type,
            ErrorType::CalendarExhausted(_)
                | ErrorType::SchedulingConflict { .. }
                | ErrorType::TransitOutOfRange
        )
    }

    /// Calendar key for a failed single-calendar search, when applicable.
    pub fn exhausted_calendar(&self) -> Option<&ExtKey> {
        match &self.error_type {
            ErrorType::CalendarExhausted(id) => Some(id),
            _ => None,
        }
    }

    /// Conflicting source and destination calendar keys, in that order.
    pub fn conflicting_calendars(&self) -> Option<(&ExtKey, &ExtKey)> {
        match &self.error_type {
            ErrorType::SchedulingConflict {
                source_calendar,
                destination_calendar,
            } => Some((source_calendar, destination_calendar)),
            _ => None,
        }
    }

    /// Whether an effective route is missing.
    pub fn is_missing_route(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingRoute(..))
    }

    /// Whether a required item and site have no planning policy.
    pub fn is_missing_policy(&self) -> bool {
        matches!(self.error_type, ErrorType::MissingPolicy(_))
    }

    /// Whether a snapshot field or relationship failed a consistency check.
    pub fn is_invalid_snapshot(&self) -> bool {
        matches!(self.error_type, ErrorType::InvalidSnapshot { .. })
    }

    /// Failed consistency check and the diagnostic key of the offending row.
    pub fn invalid_snapshot(&self) -> Option<(&'static str, &str)> {
        match &self.error_type {
            ErrorType::InvalidSnapshot { field, key } => Some((field, key)),
            _ => None,
        }
    }

    /// Quantity field and value that violated a sign constraint.
    pub fn invalid_quantity(&self) -> Option<(&'static str, Decimal)> {
        match self.error_type {
            ErrorType::InvalidQuantity { field, value } => Some((field, value)),
            _ => None,
        }
    }

    /// Whether an item with whole units has a quantity with a fraction.
    pub fn is_fraction(&self) -> bool {
        matches!(self.error_type, ErrorType::Fraction { .. })
    }

    /// Field, value, item and record of a fraction for an item with whole units.
    pub fn fraction(&self) -> Option<(&'static str, Decimal, &ExtKey, &str)> {
        match &self.error_type {
            ErrorType::Fraction {
                field,
                value,
                item,
                record,
            } => Some((field, *value, item, record)),
            _ => None,
        }
    }

    /// Item and site with a policy, route selection, lot sizing or phantom yield error.
    pub fn node(&self) -> Option<&NodeKey> {
        match &self.error_type {
            ErrorType::MissingRoute(node, ..) | ErrorType::MissingPolicy(node) => Some(node),
            ErrorType::PhantomYield { node, .. } => Some(node),
            ErrorType::LotLimitExceeded { node, .. } => node.as_ref(),
            _ => None,
        }
    }

    /// Backtrace captured when the error was created, if enabled.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error_type.fmt(f)?;
        if let ErrorType::LotLimitExceeded {
            node: Some(node), ..
        } = &self.error_type
        {
            write!(f, " for item {}", node.item_id.0)?;
        }
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for PlanError {}

#[cfg(test)]
mod tests {
    use crate::{ExtKey, NodeKey};

    #[test]
    fn planning_failures_expose_typed_context() {
        let node = NodeKey {
            item_id: ExtKey("pump".into()),
            site_location_id: ExtKey("mill".into()),
        };
        let path = vec![node.clone(), node.clone()];
        let cycle = super::cycle(path.clone());
        assert!(cycle.is_cycle());
        assert_eq!(cycle.cycle_path(), Some(path.as_slice()));
        assert!(!cycle.is_missing_route());

        let missing = super::missing_route(node.clone(), crate::fixture::day(0), Box::new([]));
        assert!(missing.is_missing_route());
        assert_eq!(missing.node(), Some(&node));
        assert_eq!(missing.cycle_path(), None);
        assert!(missing.to_string().contains("pump"));

        let route = ExtKey("route".into());
        let lot = super::infeasible_lot(route.clone());
        assert!(lot.is_infeasible_lot());
        assert_eq!(lot.item_source_id(), Some(&route));

        let origin = ExtKey("weekdays".into());
        let destination = ExtKey("weekend".into());
        let conflict = super::scheduling_conflict(origin.clone(), destination.clone());
        assert!(conflict.is_scheduling_conflict());
        assert_eq!(
            conflict.conflicting_calendars(),
            Some((&origin, &destination))
        );
    }
}
