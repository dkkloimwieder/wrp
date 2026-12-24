//! Failures of a simulation run.

use std::backtrace::{Backtrace, BacktraceStatus};
use std::fmt;

use mrp_core::PlanError;
use sched_core::SchedError;

use crate::settings::SettingFault;

/// A simulation failure with a message for the planner and a backtrace.
#[derive(Debug)]
pub struct SimError {
    error_type: ErrorType,
    backtrace: Backtrace,
}

#[derive(Debug, thiserror::Error)]
enum ErrorType {
    #[error("invalid settings: {}", sentence(.0))]
    InvalidSettings(Vec<SettingFault>),
    #[error("invalid clock: {0}")]
    InvalidClock(String),
    #[error("{0} is outside the days of the simulation")]
    OutsideClock(String),
    #[error("invalid start data: {0}")]
    InvalidStart(String),
    #[error("the plan does not fit the factory: {0}")]
    InvalidPlan(String),
    #[error("decimal overflow of a {0}")]
    ArithmeticOverflow(&'static str),
    #[error("the run was stopped")]
    Stopped,
    #[error("{0}: {1}")]
    Trial(String, Box<SimError>),
    #[error("MRP failed: {0}")]
    Planning(Box<PlanError>),
    #[error("scheduling failed: {0}")]
    Scheduling(Box<SchedError>),
}

fn sentence(faults: &[SettingFault]) -> String {
    let texts: Vec<_> = faults.iter().map(SettingFault::to_string).collect();
    texts.join("; ")
}

fn capture(error_type: ErrorType) -> SimError {
    SimError {
        error_type,
        backtrace: Backtrace::capture(),
    }
}

/// Reports every fault of the settings in one error.
pub(crate) fn invalid_settings(faults: Vec<SettingFault>) -> SimError {
    capture(ErrorType::InvalidSettings(faults))
}

/// Reports a day table without a usable order.
pub(crate) fn invalid_clock(message: impl Into<String>) -> SimError {
    capture(ErrorType::InvalidClock(message.into()))
}

/// Reports a date or an instant that the clock does not cover.
pub(crate) fn outside_clock(value: impl Into<String>) -> SimError {
    capture(ErrorType::OutsideClock(value.into()))
}

/// Reports start data that the factory cannot hold.
pub(crate) fn invalid_start(message: impl Into<String>) -> SimError {
    capture(ErrorType::InvalidStart(message.into()))
}

/// Reports a plan with references or quantities that the factory does not have.
pub(crate) fn invalid_plan(message: impl Into<String>) -> SimError {
    capture(ErrorType::InvalidPlan(message.into()))
}

/// Reports a sum that Decimal cannot hold without loss.
pub(crate) fn arithmetic_overflow(name: &'static str) -> SimError {
    capture(ErrorType::ArithmeticOverflow(name))
}

/// Reports a trial that ended early because nobody needs its result.
pub(crate) fn stopped() -> SimError {
    capture(ErrorType::Stopped)
}

/// Names the policy, the trial and the date of a failure.
pub(crate) fn in_trial(place: String, source: SimError) -> SimError {
    capture(ErrorType::Trial(place, Box::new(source)))
}

impl From<PlanError> for SimError {
    fn from(error: PlanError) -> Self {
        capture(ErrorType::Planning(Box::new(error)))
    }
}

impl From<SchedError> for SimError {
    fn from(error: SchedError) -> Self {
        capture(ErrorType::Scheduling(Box::new(error)))
    }
}

impl SimError {
    // The failure behind the name of its trial.
    fn first(&self) -> &ErrorType {
        match &self.error_type {
            ErrorType::Trial(_, source) => source.first(),
            other => other,
        }
    }

    /// Whether the settings of the run are invalid.
    pub fn is_invalid_settings(&self) -> bool {
        matches!(self.first(), ErrorType::InvalidSettings(_))
    }

    /// Whether the day table of the clock is invalid.
    pub fn is_invalid_clock(&self) -> bool {
        matches!(self.first(), ErrorType::InvalidClock(_))
    }

    /// Whether a date or an instant lies outside the clock.
    pub fn is_outside_clock(&self) -> bool {
        matches!(self.first(), ErrorType::OutsideClock(_))
    }

    /// Whether the start data is invalid.
    pub fn is_invalid_start(&self) -> bool {
        matches!(self.first(), ErrorType::InvalidStart(_))
    }

    /// Whether a plan does not fit the state of the factory.
    pub fn is_invalid_plan(&self) -> bool {
        matches!(self.first(), ErrorType::InvalidPlan(_))
    }

    /// Whether a quantity or value exceeds the range of Decimal.
    pub fn is_arithmetic_overflow(&self) -> bool {
        matches!(self.first(), ErrorType::ArithmeticOverflow(_))
    }

    /// Whether the run was stopped from outside.
    pub fn is_stopped(&self) -> bool {
        matches!(self.first(), ErrorType::Stopped)
    }

    /// Whether MRP rejected its input or failed.
    pub fn is_planning(&self) -> bool {
        matches!(self.first(), ErrorType::Planning(_))
    }

    /// Whether the scheduler rejected its input or failed.
    pub fn is_scheduling(&self) -> bool {
        matches!(self.first(), ErrorType::Scheduling(_))
    }

    /// Returns each fault of invalid settings, otherwise nothing.
    pub fn setting_faults(&self) -> &[SettingFault] {
        match self.first() {
            ErrorType::InvalidSettings(faults) => faults,
            _ => &[],
        }
    }

    /// Returns the backtrace of the place where the failure was found, if enabled.
    pub fn backtrace(&self) -> &Backtrace {
        &self.backtrace
    }
}

impl fmt::Display for SimError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error_type.fmt(f)?;
        if self.backtrace.status() == BacktraceStatus::Captured {
            write!(f, "\n{}", self.backtrace)?;
        }
        Ok(())
    }
}

impl std::error::Error for SimError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.error_type {
            ErrorType::Planning(error) => Some(&**error),
            ErrorType::Scheduling(error) => Some(&**error),
            ErrorType::Trial(_, error) => Some(&**error),
            _ => None,
        }
    }
}
