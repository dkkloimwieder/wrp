//! Operation times and weekly capacity shared by routings and existing work orders.

use std::collections::{BTreeMap, BTreeSet};

use rust_decimal::Decimal;
use sqlx::PgConnection;
use uuid::Uuid;

use crate::{Error, error};

// Count wall-clock seconds on a repeating week. Intersect the current and
// preceding week's shifts with [0, 604800) before merging all calendars.
pub(super) async fn weekly_seconds<'a>(
    db: &mut PgConnection,
    operations: impl Iterator<Item = &'a Operation>,
) -> Result<BTreeMap<Uuid, Decimal>, Error> {
    let centers: BTreeSet<_> = operations.map(|o| o.work_center_id).collect();
    if centers.is_empty() {
        return Ok(BTreeMap::new());
    }
    let rows = sqlx::query_as::<_, (Uuid, Decimal)>(
        "WITH shifts AS (
             SELECT a.work_center_id,
                    w.weekday * 86400 + extract(epoch FROM w.start_time) AS start_s,
                    coalesce(w.duration_s, extract(epoch FROM w.end_time - w.start_time)
                             + (w.end_time <= w.start_time)::int * 86400) AS length_s
             FROM work_center_shift_calendar a
             JOIN shift_calendar c ON c.id = a.shift_calendar_id AND c.active
             LEFT JOIN shift_calendar_window w ON w.shift_calendar_id = c.id
             WHERE a.work_center_id = ANY($1)
         ), hours AS (
             SELECT work_center_id,
                    range_agg(numrange(start_s - delta, start_s + length_s - delta)
                              * numrange(0, 604800)) FILTER (WHERE start_s IS NOT NULL) AS spans
             FROM shifts CROSS JOIN (VALUES (0), (604800)) weeks(delta)
             GROUP BY work_center_id
         )
         SELECT work_center_id, coalesce(sum(upper(span) - lower(span)), 0)
         FROM hours LEFT JOIN LATERAL unnest(spans) span ON true
         GROUP BY work_center_id",
    )
    .bind(centers.into_iter().collect::<Vec<_>>())
    .fetch_all(db)
    .await?;
    Ok(rows.into_iter().collect())
}

#[derive(sqlx::FromRow)]
pub(super) struct Operation {
    pub(super) number: String,
    pub(super) work_center_id: Uuid,
    workday_mask: i16,
    rate: Option<Decimal>,
    setup: Option<Decimal>,
}

pub(super) struct Timing {
    pub(super) rate: Decimal,
    pub(super) setup: Decimal,
    pub(super) workdays: Decimal,
    pub(super) weekly_seconds: Decimal,
}

impl Operation {
    pub(super) fn invalid(&self, reason: &'static str) -> Error {
        error::invalid_duration(&self.number, self.work_center_id, reason)
    }

    pub(super) fn setup_and_rate(&self) -> Result<(Decimal, Decimal), Error> {
        // An invalid setup can be the only reason a row with a missing rate was selected.
        let setup = self
            .setup
            .ok_or_else(|| self.invalid("invalid setup_time"))?;
        let rate = self.rate.ok_or_else(|| self.invalid("invalid run_rate"))?;
        Ok((setup, rate))
    }

    pub(super) fn has_shifts(&self, seconds: &BTreeMap<Uuid, Decimal>) -> bool {
        seconds
            .get(&self.work_center_id)
            .is_some_and(|week| !week.is_zero())
    }

    fn week(&self, seconds: &BTreeMap<Uuid, Decimal>) -> Result<Decimal, Error> {
        let &week = seconds
            .get(&self.work_center_id)
            .ok_or_else(|| self.invalid("no shift calendar"))?;
        if week.is_zero() {
            return Err(self.invalid("zero weekly seconds of work"));
        }
        Ok(week)
    }

    /// Reports timing and shifts separately, so that one error cannot hide the other.
    pub(super) fn faults(
        &self,
        seconds: &BTreeMap<Uuid, Decimal>,
        needs_shifts: bool,
    ) -> impl Iterator<Item = (&'static str, Error)> {
        let hours = if needs_shifts {
            self.week(seconds).err()
        } else {
            None
        };
        let timing = self.setup_and_rate().err();
        [("timing", timing), ("hours", hours)]
            .into_iter()
            .filter_map(|(rule, error)| Some((rule, error?)))
    }

    pub(super) fn timing(&self, seconds: &BTreeMap<Uuid, Decimal>) -> Result<Timing, Error> {
        let (setup, rate) = self.setup_and_rate()?;
        let week = self.week(seconds)?;
        Ok(Timing {
            rate,
            setup,
            workdays: Decimal::from(self.workday_mask.count_ones()),
            weekly_seconds: week,
        })
    }
}
