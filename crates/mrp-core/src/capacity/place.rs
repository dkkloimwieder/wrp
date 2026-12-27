//! One chronological walk (or its reverse) for new lots and existing jobs.

use super::{Bookings, CapacityInput, RemainingOperation};
use crate::{PlanError, error};
use chrono::{Days, NaiveDate};

#[derive(Debug)]
pub(super) struct Slice {
    pub index: usize,
    pub date: NaiveDate,
    pub seconds: i64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Direction {
    Backward,
    Forward,
}

/// A fraction of a station day still available to this lot. Reduce after
/// each subtraction. If many different station lengths would overflow the
/// next product, shrink the fraction conservatively to fit two 64-bit terms.
struct Fraction {
    n: i128,
    d: i128,
}
impl Fraction {
    const WHOLE: Self = Self { n: 1, d: 1 };
    fn seconds(&self, station: i64) -> Result<i64, PlanError> {
        i64::try_from(self.n * i128::from(station) / self.d)
            .map_err(|_| error::arithmetic_overflow("station day fraction"))
    }
    fn use_time(&mut self, seconds: i64, station: i64) {
        self.n = self.n * i128::from(station) - self.d * i128::from(seconds);
        self.d *= i128::from(station);
        let (mut a, mut b) = (self.n, self.d);
        while b != 0 {
            (a, b) = (b, a % b);
        }
        self.n /= a;
        self.d /= a;
        while self.d > i128::from(u64::MAX) {
            self.n /= 2;
            self.d = (self.d + 1) / 2;
        }
    }
}

pub(super) struct Shop<'a> {
    pub unloaded: bool,
    pub input: &'a CapacityInput,
    pub booked: &'a Bookings,
    pub trial: &'a Bookings,
    pub today: NaiveDate,
    pub first: NaiveDate,
    pub horizon: NaiveDate,
}

impl Shop<'_> {
    // A backward miss leaves no bookings. The caller decides whether to
    // retry forward or preserve a fixed job's receipt by overbooking.
    pub fn walk(
        &self,
        steps: &[RemainingOperation],
        direction: Direction,
        deadline: NaiveDate,
        constrained: &mut [bool],
        overbook: bool,
    ) -> Result<Option<Vec<Slice>>, PlanError> {
        let forward = direction == Direction::Forward;
        let end = self
            .horizon
            .checked_add_days(Days::new(1830))
            .unwrap_or(NaiveDate::MAX);
        let mut cursor = if forward {
            Some(self.first)
        } else {
            deadline.pred_opt()
        };
        let mut slices = Vec::<Slice>::new();
        let mut fraction = Fraction::WHOLE;
        for ordinal in 0..steps.len() {
            let index = if forward {
                ordinal
            } else {
                steps.len() - 1 - ordinal
            };
            let step = &steps[index];
            let id = &step.work_center_id;
            let mut left = step.remaining_s;
            if left == 0 {
                continue;
            }
            let wc = self.input.center(id)?;
            let operation_start = slices.len();
            while left > 0 {
                let Some(date) = cursor.filter(|d| *d >= self.first && (!forward || *d <= end))
                else {
                    if forward {
                        return Err(error::invalid_snapshot(
                            "capacity search exhausted at work center",
                            (&wc.number, id),
                        ));
                    }
                    if !overbook {
                        return Ok(None);
                    }
                    // All earlier days of this job are carried onto today.
                    slices.push(Slice {
                        index,
                        date: self.first,
                        seconds: left,
                    });
                    break;
                };
                let hours = wc.on(date);
                let station_only = wc.unlimited || overbook;
                if hours.station_s == 0 || (!station_only && hours.bucket_s == 0) {
                    let (first, last) = self
                        .booked
                        .closure(id, date, station_only)
                        .unwrap_or((date, date));
                    cursor = if forward {
                        last.succ_opt()
                    } else {
                        first.pred_opt()
                    };
                    fraction = Fraction::WHOLE;
                    continue;
                }
                let wanted = fraction.seconds(hours.station_s)?.min(left);
                let mut take = wanted;
                let mut skip = date;
                if wanted > 0 && !station_only {
                    let short = if !self.unloaded
                        && let Some((start, last)) = self
                            .trial
                            .span(id, date)
                            .or_else(|| self.booked.span(id, date))
                    {
                        skip = if forward { last } else { start };
                        take = 0;
                        true
                    } else {
                        let period = self.input.period(date);
                        let other = if self.unloaded {
                            0
                        } else {
                            self.booked
                                .load(id, period)
                                .saturating_add(self.trial.load(id, period))
                        };
                        // A route may revisit a center after another operation.
                        let own: i64 = slices
                            .iter()
                            .rev()
                            .take_while(|s| self.input.period(s.date) == period)
                            .filter(|s| steps[s.index].work_center_id == *id)
                            .map(|s| s.seconds)
                            .sum();
                        let room = self
                            .input
                            .limit(wc, period, self.today.min(self.first))?
                            .saturating_sub(own)
                            .max(0);
                        take = wanted.min((room - other).max(0));
                        take < wanted.min(room)
                    };
                    if short {
                        constrained[index] = true;
                        if self.input.period_days == 1 && slices.len() > operation_start {
                            // Restart on this day. Its free seconds are already
                            // less than the old remainder, so keep `take`.
                            slices.truncate(operation_start);
                            left = step.remaining_s;
                        }
                    }
                }
                if take > 0 {
                    slices.push(Slice {
                        index,
                        date,
                        seconds: take,
                    });
                    fraction.use_time(take, hours.station_s);
                    left -= take;
                    if left == 0 {
                        break;
                    }
                }
                cursor = if forward {
                    skip.succ_opt()
                } else {
                    skip.pred_opt()
                };
                fraction = Fraction::WHOLE;
            }
        }
        if !forward {
            slices.reverse();
        }
        Ok(Some(slices))
    }
}
