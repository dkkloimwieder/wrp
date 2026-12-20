//! Whole seconds, external keys and text codes at the database boundary.

use chrono::{DateTime, SubsecRound, Utc};
use sched_core::{
    BookingPhase, CapacityMode, Direction, DispatchPolicy, ExceptionType, ExtKey,
    MaterialConstraintMode, OperationScheduleStatus, OrderRef, SchedTime, TimeInterval,
};
use uuid::Uuid;

use crate::{Error, RunStatus, error};

/// The whole UTC second that represents scheduling time zero (S1).
#[derive(Debug, Clone, Copy)]
pub(crate) struct Clock {
    pub(crate) as_of_at: DateTime<Utc>,
}

impl Clock {
    pub(crate) fn new(as_of_at: DateTime<Utc>) -> Self {
        Self {
            as_of_at: as_of_at.trunc_subsecs(0),
        }
    }

    pub(crate) fn to_sched(self, at: DateTime<Utc>) -> Result<SchedTime, Error> {
        // Floor each timestamp before subtraction, including before second zero.
        at.timestamp()
            .checked_sub(self.as_of_at.timestamp())
            .map(SchedTime)
            .ok_or_else(error::horizon)
    }

    pub(crate) fn to_utc(self, time: SchedTime) -> Result<DateTime<Utc>, Error> {
        self.as_of_at
            .timestamp()
            .checked_add(time.0)
            .and_then(DateTime::from_timestamp_secs)
            .ok_or_else(error::horizon)
    }

    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "Used by the calendar and site loaders.")
    )]
    pub(crate) fn interval(
        self,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Option<TimeInterval>, Error> {
        let start_s = self.to_sched(start)?;
        let end_s = self.to_sched(end)?;
        Ok((start_s < end_s).then_some(TimeInterval { start_s, end_s }))
    }
}

#[cfg_attr(not(test), expect(dead_code, reason = "Used by the catalog loaders."))]
pub(crate) fn key(id: Uuid) -> ExtKey {
    ExtKey(id.to_string())
}

#[cfg_attr(not(test), expect(dead_code, reason = "Used by result persistence."))]
pub(crate) fn uuid(key: &ExtKey) -> Result<Uuid, Error> {
    Uuid::parse_str(&key.0)
        .map_err(|_| error::invalid_result(format!("expected a UUID for external key {:?}", key.0)))
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "Used by admission and result persistence.")
)]
pub(crate) trait Code {
    fn code(&self) -> &'static str;
}

macro_rules! codes {
    ($ty:ident { $($variant:pat => $code:literal),+ $(,)? }) => {
        impl Code for $ty {
            fn code(&self) -> &'static str {
                match self { $($variant => $code),+ }
            }
        }
    };
}

codes!(RunStatus { Self::Published => "published", Self::Completed => "completed" });
codes!(CapacityMode { Self::Infinite => "infinite", Self::Finite => "finite" });
codes!(Direction { Self::Forward => "forward", Self::Backward => "backward" });
codes!(MaterialConstraintMode { Self::Off => "off", Self::On => "on" });
codes!(DispatchPolicy {
    Self::Edd => "edd",
    Self::PriorityEdd => "priority_edd",
    Self::CriticalRatio => "critical_ratio",
    Self::SetupAwareEdd { .. } => "setup_aware_edd",
});
codes!(ExceptionType {
    Self::OverdueStart => "overdue_start",
    Self::InsufficientLeadTime => "insufficient_lead_time",
    Self::MaterialDelayed => "material_delayed",
    Self::MaterialUnavailable => "material_unavailable",
    Self::PredecessorDelayed => "predecessor_delayed",
    Self::PredecessorUnscheduled => "predecessor_unscheduled",
    Self::CapacityConstrained => "capacity_constrained",
    Self::PinnedOverlap => "pinned_overlap",
    Self::PinnedPrecedenceViolation => "pinned_precedence_violation",
    Self::PinnedMaterialViolation => "pinned_material_violation",
    Self::PinnedCapabilityViolation => "pinned_capability_violation",
    Self::PinnedLate => "pinned_late",
    Self::NoQualifiedResource => "no_qualified_resource",
    Self::UnschedulableWindow => "unschedulable_window",
    Self::CapacityOverload => "capacity_overload",
    Self::LateFinish => "late_finish",
});
codes!(OperationScheduleStatus {
    Self::Scheduled => "scheduled",
    Self::Pinned => "pinned",
    Self::Unscheduled => "unscheduled",
});
codes!(BookingPhase { Self::Setup => "setup", Self::Run => "run" });
codes!(OrderRef {
    Self::WorkOrder(_) => "work_order",
    Self::Commitment(_) => "commitment",
    Self::PlannedOrder(_) => "planned_order",
    Self::WhatIf(_) => "what_if",
});

#[cfg(test)]
mod tests {
    use super::{Clock, Code, key, uuid};
    use chrono::{DateTime, Utc};
    use sched_core::{
        BookingPhase, CapacityMode, Direction, DispatchPolicy, ExceptionType, ExtKey,
        MaterialConstraintMode, OperationScheduleStatus, OrderRef, SchedTime, TimeInterval,
    };
    use uuid::Uuid;

    #[test]
    fn fractions_floor_on_both_sides_of_zero() -> anyhow::Result<()> {
        let clock = Clock::new("2026-01-01T00:00:00.900Z".parse()?);
        assert_eq!(
            clock.as_of_at,
            "2026-01-01T00:00:00Z".parse::<DateTime<Utc>>()?
        );
        for (at, seconds) in [
            ("2025-12-31T23:59:58Z", -2),
            ("2025-12-31T23:59:59.999999Z", -1),
            ("2026-01-01T00:00:00Z", 0),
            ("2026-01-01T00:00:00.001Z", 0),
            ("2026-01-01T00:00:01.999Z", 1),
        ] {
            assert_eq!(clock.to_sched(at.parse()?)?, SchedTime(seconds));
        }
        assert_eq!(
            clock.to_utc(SchedTime(-2))?,
            "2025-12-31T23:59:58Z".parse::<DateTime<Utc>>()?
        );
        Ok(())
    }

    #[test]
    fn touching_intervals_share_a_boundary_and_empty_ones_disappear() -> anyhow::Result<()> {
        let clock = Clock::new(DateTime::UNIX_EPOCH);
        let start = "1969-12-31T23:59:59.100Z".parse()?;
        let middle = "1970-01-01T00:00:00.750Z".parse()?;
        let end = "1970-01-01T00:00:02.900Z".parse()?;
        assert_eq!(
            clock.interval(start, middle)?,
            Some(TimeInterval {
                start_s: SchedTime(-1),
                end_s: SchedTime(0)
            })
        );
        assert_eq!(
            clock.interval(middle, end)?,
            Some(TimeInterval {
                start_s: SchedTime(0),
                end_s: SchedTime(2)
            })
        );
        assert_eq!(clock.interval(DateTime::UNIX_EPOCH, middle)?, None);
        assert_eq!(clock.interval(end, end)?, None);
        assert_eq!(clock.interval(end, start)?, None);
        Ok(())
    }

    #[test]
    fn chrono_boundaries_are_checked() -> anyhow::Result<()> {
        let min = Clock::new(DateTime::<Utc>::MIN_UTC);
        let max = Clock::new(DateTime::<Utc>::MAX_UTC);
        assert_eq!(min.to_utc(SchedTime(0))?, DateTime::<Utc>::MIN_UTC);
        assert_eq!(
            max.to_utc(SchedTime(0))?,
            "+262142-12-31T23:59:59Z".parse::<DateTime<Utc>>()?
        );
        assert_eq!(min.to_utc(min.to_sched(max.as_of_at)?)?, max.as_of_at);
        assert_eq!(max.to_utc(max.to_sched(min.as_of_at)?)?, min.as_of_at);
        for (clock, offset) in [(min, -1), (max, 1), (min, i64::MIN), (max, i64::MAX)] {
            assert!(
                clock
                    .to_utc(SchedTime(offset))
                    .is_err_and(|e| e.is_invalid_horizon())
            );
        }
        Ok(())
    }

    #[test]
    fn external_keys_use_uuid_text() -> anyhow::Result<()> {
        let id = Uuid::from_u128(0x0123456789abcdef0123456789abcdef);
        let external = ExtKey("01234567-89ab-cdef-0123-456789abcdef".into());
        assert_eq!(key(id), external);
        assert_eq!(uuid(&external)?, id);
        assert!(
            uuid(&ExtKey("inactive".into()))
                .is_err_and(|e| e.is_invalid_result() && e.to_string().contains("inactive"))
        );
        Ok(())
    }

    #[test]
    fn run_codes() {
        assert_eq!(crate::RunStatus::Published.code(), "published");
        assert_eq!(crate::RunStatus::Completed.code(), "completed");
        assert_eq!(CapacityMode::Infinite.code(), "infinite");
        assert_eq!(CapacityMode::Finite.code(), "finite");
        assert_eq!(Direction::Forward.code(), "forward");
        assert_eq!(Direction::Backward.code(), "backward");
        assert_eq!(MaterialConstraintMode::Off.code(), "off");
        assert_eq!(MaterialConstraintMode::On.code(), "on");
        assert_eq!(DispatchPolicy::Edd.code(), "edd");
        assert_eq!(DispatchPolicy::PriorityEdd.code(), "priority_edd");
        assert_eq!(DispatchPolicy::CriticalRatio.code(), "critical_ratio");
        assert_eq!(
            DispatchPolicy::SetupAwareEdd {
                lookahead_seconds: 120
            }
            .code(),
            "setup_aware_edd"
        );
    }

    #[test]
    fn operation_and_booking_codes() {
        assert_eq!(OperationScheduleStatus::Scheduled.code(), "scheduled");
        assert_eq!(OperationScheduleStatus::Pinned.code(), "pinned");
        assert_eq!(OperationScheduleStatus::Unscheduled.code(), "unscheduled");
        assert_eq!(BookingPhase::Setup.code(), "setup");
        assert_eq!(BookingPhase::Run.code(), "run");
        let id = key(Uuid::nil());
        assert_eq!(OrderRef::WorkOrder(id.clone()).code(), "work_order");
        assert_eq!(OrderRef::Commitment(id.clone()).code(), "commitment");
        assert_eq!(OrderRef::PlannedOrder(id.clone()).code(), "planned_order");
        assert_eq!(OrderRef::WhatIf(id).code(), "what_if");
    }

    #[test]
    fn exception_codes() {
        use ExceptionType as E;
        for (kind, code) in [
            (E::OverdueStart, "overdue_start"),
            (E::InsufficientLeadTime, "insufficient_lead_time"),
            (E::MaterialDelayed, "material_delayed"),
            (E::MaterialUnavailable, "material_unavailable"),
            (E::PredecessorDelayed, "predecessor_delayed"),
            (E::PredecessorUnscheduled, "predecessor_unscheduled"),
            (E::CapacityConstrained, "capacity_constrained"),
            (E::PinnedOverlap, "pinned_overlap"),
            (E::PinnedPrecedenceViolation, "pinned_precedence_violation"),
            (E::PinnedMaterialViolation, "pinned_material_violation"),
            (E::PinnedCapabilityViolation, "pinned_capability_violation"),
            (E::PinnedLate, "pinned_late"),
            (E::NoQualifiedResource, "no_qualified_resource"),
            (E::UnschedulableWindow, "unschedulable_window"),
            (E::CapacityOverload, "capacity_overload"),
            (E::LateFinish, "late_finish"),
        ] {
            assert_eq!(kind.code(), code);
        }
    }
}
