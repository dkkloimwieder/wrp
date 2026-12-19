//! Planning failures and the context needed to diagnose them.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

use rust_decimal::Decimal;

use crate::{ExtKey, LotSizingRule, NodeKey};

/// A planning failure with structured context and a capture-site backtrace.
#[derive(Debug)]
pub struct PlanError {
    kind: Kind,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum Kind {
    #[error("sourcing cycle through {0:?}")]
    Cycle(Vec<NodeKey>),
    #[error("no positive lot satisfies the constraints of source {0:?}")]
    InfeasibleLot(ExtKey),
    #[error("Phase 1 does not support lot sizing rule {rule:?} for {node:?}")]
    UnsupportedLotSizing { node: NodeKey, rule: LotSizingRule },
    #[error("unsupported planning policy {policy} for {node:?}")]
    UnsupportedPolicy { node: NodeKey, policy: &'static str },
    #[error("a single split would exceed the limit of {limit} lots")]
    LotLimitExceeded { limit: usize },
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
    #[error("missing effective route for {0:?}")]
    MissingRoute(NodeKey),
    #[error("ambiguous effective route for {0:?}")]
    AmbiguousRoute(NodeKey),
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
    #[error("positive component requirement rounds to zero at six decimal places")]
    RequirementRoundsToZero,
}

fn capture(kind: Kind) -> PlanError {
    PlanError {
        kind,
        backtrace: Backtrace::capture(),
    }
}

/// Report a cycle in the sourcing graph with its ordered path.
pub(crate) fn cycle(path: Vec<NodeKey>) -> PlanError {
    capture(Kind::Cycle(path))
}

/// Report a source whose constraints admit no positive order quantity.
pub(crate) fn infeasible_lot(item_source_id: ExtKey) -> PlanError {
    capture(Kind::InfeasibleLot(item_source_id))
}

pub(crate) fn unsupported_lot_sizing(node: NodeKey, rule: LotSizingRule) -> PlanError {
    capture(Kind::UnsupportedLotSizing { node, rule })
}

pub(crate) fn unsupported_policy(node: &NodeKey, policy: &'static str) -> PlanError {
    capture(Kind::UnsupportedPolicy {
        node: node.clone(),
        policy,
    })
}

pub(crate) fn lot_limit_exceeded(limit: usize) -> PlanError {
    capture(Kind::LotLimitExceeded { limit })
}

/// Report a calendar with too few working days in the scheduling window.
pub(crate) fn calendar_exhausted(calendar: ExtKey) -> PlanError {
    capture(Kind::CalendarExhausted(calendar))
}

pub(crate) fn missing_calendar(field: &'static str, id: &ExtKey) -> PlanError {
    capture(Kind::MissingCalendar {
        field,
        id: id.clone(),
    })
}

pub(crate) fn duplicate_key(entity: &'static str, id: &ExtKey) -> PlanError {
    capture(Kind::DuplicateKey {
        entity,
        id: id.clone(),
    })
}

pub(crate) fn transit_out_of_range() -> PlanError {
    capture(Kind::TransitOutOfRange)
}

/// Report calendars with no common working day in the scheduling window.
pub(crate) fn scheduling_conflict(
    source_calendar: ExtKey,
    destination_calendar: ExtKey,
) -> PlanError {
    capture(Kind::SchedulingConflict {
        source_calendar,
        destination_calendar,
    })
}

/// Report an auto-planned item and site with no effective route.
pub(crate) fn missing_route(node: NodeKey) -> PlanError {
    capture(Kind::MissingRoute(node))
}

pub(crate) fn ambiguous_route(node: NodeKey) -> PlanError {
    capture(Kind::AmbiguousRoute(node))
}

pub(crate) fn missing_policy(node: NodeKey) -> PlanError {
    capture(Kind::MissingPolicy(node))
}

pub(crate) fn invalid_snapshot(field: &'static str, key: impl fmt::Debug) -> PlanError {
    capture(Kind::InvalidSnapshot {
        field,
        key: format!("{key:?}"),
    })
}

pub(crate) fn arithmetic_overflow(operation: &'static str) -> PlanError {
    capture(Kind::ArithmeticOverflow(operation))
}

pub(crate) fn division_by_zero(field: &'static str) -> PlanError {
    capture(Kind::DivisionByZero(field))
}

pub(crate) fn invalid_quantity(field: &'static str, value: Decimal) -> PlanError {
    capture(Kind::InvalidQuantity { field, value })
}

pub(crate) fn requirement_rounds_to_zero() -> PlanError {
    capture(Kind::RequirementRoundsToZero)
}

impl PlanError {
    /// Whether a quantity calculation exceeded decimal capacity.
    pub fn is_arithmetic_overflow(&self) -> bool {
        matches!(self.kind, Kind::ArithmeticOverflow(_))
    }

    /// Whether a conversion rate or lot divisor was zero.
    pub fn is_division_by_zero(&self) -> bool {
        matches!(self.kind, Kind::DivisionByZero(_))
    }

    /// Whether a quantity or rate violated its sign constraint.
    pub fn is_invalid_quantity(&self) -> bool {
        matches!(self.kind, Kind::InvalidQuantity { .. })
    }

    /// Whether a positive requirement vanished at six decimal places.
    pub fn is_requirement_rounded_to_zero(&self) -> bool {
        matches!(self.kind, Kind::RequirementRoundsToZero)
    }

    /// Whether the sourcing graph contains a cycle.
    pub fn is_cycle(&self) -> bool {
        matches!(self.kind, Kind::Cycle(_))
    }

    /// Ordered nodes in the sourcing cycle, when present.
    pub fn cycle_path(&self) -> Option<&[NodeKey]> {
        match &self.kind {
            Kind::Cycle(path) => Some(path),
            _ => None,
        }
    }

    /// Whether a source has no feasible positive lot.
    pub fn is_infeasible_lot(&self) -> bool {
        matches!(self.kind, Kind::InfeasibleLot(_))
    }

    /// Whether an MRP node requests a lot sizing rule unsupported in Phase 1.
    pub fn is_unsupported_lot_sizing(&self) -> bool {
        matches!(self.kind, Kind::UnsupportedLotSizing { .. })
    }

    /// Whether an active policy requires an unimplemented planning feature.
    pub fn is_unsupported_policy(&self) -> bool {
        matches!(
            self.kind,
            Kind::UnsupportedPolicy { .. } | Kind::UnsupportedLotSizing { .. }
        )
    }

    /// Whether a single shortage requires more lots than the splitter allows.
    pub fn is_lot_limit_exceeded(&self) -> bool {
        matches!(self.kind, Kind::LotLimitExceeded { .. })
    }

    /// Source whose lot constraints failed, when applicable.
    pub fn item_source_id(&self) -> Option<&ExtKey> {
        match &self.kind {
            Kind::InfeasibleLot(id) => Some(id),
            _ => None,
        }
    }

    /// Whether a calendar or the site needed to resolve it was missing.
    pub fn is_missing_calendar(&self) -> bool {
        matches!(self.kind, Kind::MissingCalendar { .. })
    }

    /// Whether a snapshot key appeared more than once in the same index.
    pub fn is_duplicate_key(&self) -> bool {
        matches!(self.kind, Kind::DuplicateKey { .. })
    }

    /// Entity name and key of the duplicate snapshot row, when applicable.
    pub fn duplicate_key(&self) -> Option<(&'static str, &ExtKey)> {
        match &self.kind {
            Kind::DuplicateKey { entity, id } => Some((entity, id)),
            _ => None,
        }
    }

    /// Whether a schedule ran out of dates or common working days.
    pub fn is_scheduling_conflict(&self) -> bool {
        matches!(
            self.kind,
            Kind::CalendarExhausted(_) | Kind::SchedulingConflict { .. } | Kind::TransitOutOfRange
        )
    }

    /// Calendar key for a failed single-calendar search, when applicable.
    pub fn exhausted_calendar(&self) -> Option<&ExtKey> {
        match &self.kind {
            Kind::CalendarExhausted(id) => Some(id),
            _ => None,
        }
    }

    /// Conflicting source and destination calendar keys, in that order.
    pub fn conflicting_calendars(&self) -> Option<(&ExtKey, &ExtKey)> {
        match &self.kind {
            Kind::SchedulingConflict {
                source_calendar,
                destination_calendar,
            } => Some((source_calendar, destination_calendar)),
            _ => None,
        }
    }

    /// Whether an effective route is missing.
    pub fn is_missing_route(&self) -> bool {
        matches!(self.kind, Kind::MissingRoute(_))
    }

    /// Whether more than one route covers the calculation interval.
    pub fn is_ambiguous_route(&self) -> bool {
        matches!(self.kind, Kind::AmbiguousRoute(_))
    }

    /// Whether a required item and site have no planning policy.
    pub fn is_missing_policy(&self) -> bool {
        matches!(self.kind, Kind::MissingPolicy(_))
    }

    /// Whether a snapshot field or relationship failed a consistency check.
    pub fn is_invalid_snapshot(&self) -> bool {
        matches!(self.kind, Kind::InvalidSnapshot { .. })
    }

    /// Failed consistency check and the diagnostic key of the offending row.
    pub fn invalid_snapshot(&self) -> Option<(&'static str, &str)> {
        match &self.kind {
            Kind::InvalidSnapshot { field, key } => Some((field, key)),
            _ => None,
        }
    }

    /// Quantity field and value that violated a sign constraint.
    pub fn invalid_quantity(&self) -> Option<(&'static str, Decimal)> {
        match self.kind {
            Kind::InvalidQuantity { field, value } => Some((field, value)),
            _ => None,
        }
    }

    /// Item and site with a policy, route selection or lot sizing error.
    pub fn node(&self) -> Option<&NodeKey> {
        match &self.kind {
            Kind::MissingRoute(node)
            | Kind::AmbiguousRoute(node)
            | Kind::MissingPolicy(node)
            | Kind::UnsupportedPolicy { node, .. }
            | Kind::UnsupportedLotSizing { node, .. } => Some(node),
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
        self.kind.fmt(f)?;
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

        let missing = super::missing_route(node.clone());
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
