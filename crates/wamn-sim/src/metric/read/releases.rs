//! Shipment flows and balances of due releases at local day end.
//! Round estimated shipment values per site and day before adding them across a period.
use super::*;
use crate::metric::{Faults, MetricFaultCode, OPEN_LATE_LINES};

pub(super) const SOURCE: &str = "(SELECT r.*,coalesce(l.sales_order_id,o.sales_order_id) sales_order_id,
    coalesce(l.customer_id,o.customer_id) customer_id,coalesce(l.item_id,o.item_id) item_id,
    coalesce(l.site_location_id,o.site_location_id) site_location_id,
    coalesce(l.standard_cost,o.standard_cost) standard_cost
    FROM sim_sales_release r
    LEFT JOIN sim_line_result l USING(sim_run_id,policy_number,condition_number,sales_order_line_id)
    LEFT JOIN sim_sales_release_owner o USING(sim_run_id,policy_number,condition_number,sales_order_line_id)) release_rows";

pub(super) fn restrict(sql: &mut QueryBuilder<Postgres>, cases: &[Case]) {
    sql.push(" AND (policy_number,condition_number) IN (SELECT * FROM unnest(")
        .push_bind(
            cases
                .iter()
                .map(|c| i64::from(c.policy))
                .collect::<Vec<_>>(),
        )
        .push("::bigint[],")
        .push_bind(
            cases
                .iter()
                .map(|c| i64::from(c.condition))
                .collect::<Vec<_>>(),
        )
        .push("::bigint[]))");
}

pub(super) async fn check(
    db: &mut PgConnection,
    run: Uuid,
    plan: &Plan,
    cases: &[Case],
    metrics: &[&'static Metric],
) -> Result<(), Error> {
    let missing = history::missing_cases(db, run, "sales_releases").await?;
    if cases.iter().any(|c| missing.contains(c)) {
        let mut faults = Faults(Vec::new());
        for &m in metrics {
            faults.add(
                MetricFaultCode::NotRecorded,
                "unit",
                Some(m),
                crate::facts::RELEASES.into(),
                None,
            );
        }
        return Err(error::invalid_metric_request(faults.0));
    }
    let mut sql = select(
        "coalesce(sum(cardinality(shipment_days)),0)",
        SOURCE,
        None,
        run,
        None,
        &plan.query.filters,
    );
    restrict(&mut sql, cases);
    let count: i64 = sql.build_query_scalar().fetch_one(db).await?;
    check_count(usize::try_from(count).unwrap_or(usize::MAX), 1, 4_000_000)
}

#[derive(sqlx::FromRow)]
pub(super) struct Row {
    sales_order_line_id: Uuid,
    sales_order_id: Uuid,
    customer_id: Uuid,
    pub(super) item_id: Uuid,
    pub(super) site_location_id: Uuid,
    need_date: NaiveDate,
    quantity: Decimal,
    standard_cost: Option<Decimal>,
    shipment_days: Vec<Option<i16>>,
    overdue_until_days: Vec<i16>,
}
pub(super) async fn rows(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    filters: &MetricFilters,
) -> sqlx::Result<Vec<Row>> {
    select("*", SOURCE, None, run, Some(case), filters)
        .push(" ORDER BY sales_order_line_id,release_number")
        .build_query_as()
        .fetch_all(db)
        .await
}

fn key(plan: &Plan, case: Case, row: Option<&Row>) -> Group {
    plan.group(|d| match d {
        Dimension::Policy => case.policy,
        Dimension::Condition => case.condition,
        Dimension::Item => row.map_or(0, |r| plan.record(d, r.item_id)),
        Dimension::Site => row.map_or(0, |r| plan.record(d, r.site_location_id)),
        Dimension::Customer => row.map_or(0, |r| plan.record(d, r.customer_id)),
        Dimension::Order => row.map_or(0, |r| plan.record(d, r.sales_order_id)),
        Dimension::Line => row.map_or(0, |r| plan.record(d, r.sales_order_line_id)),
        _ => 0,
    })
}

fn dated(plan: &Plan, mut group: Group, day: NaiveDate) -> Group {
    for (d, n) in plan.query.by.iter().zip(&mut group) {
        *n = match d {
            Dimension::Day => date_number(day),
            Dimension::Week => date_number(week(day)),
            Dimension::Month => date_number(month(day)),
            _ => continue,
        };
    }
    group
}

impl Row {
    fn shipment(&self, trial: usize, first: NaiveDate) -> Option<NaiveDate> {
        first.checked_add_signed(chrono::Duration::days(i64::from(
            (*self.shipment_days.get(trial)?)?,
        )))
    }
    fn end(&self, trial: usize, first: NaiveDate) -> Option<NaiveDate> {
        first.checked_add_signed(chrono::Duration::days(i64::from(
            *self.overdue_until_days.get(trial)?,
        )))
    }
}

// Merge intervals of the same item before checking the selected period keys.
pub(super) fn population(
    plan: &Plan,
    case: Case,
    rows: &[Row],
    trials: &[usize],
    m: &Metric,
    mut include: impl FnMut(Group, &Row),
) -> Result<(), Error> {
    let Some(first) = plan.calendar.first else {
        return Ok(());
    };
    let days = &plan.calendar.days;
    let Some((&last, _)) = days.last_key_value() else {
        return Ok(());
    };
    let mut sorted: Vec<_> = rows.iter().map(|r| (key(plan, case, Some(r)), r)).collect();
    sorted.sort_unstable_by_key(|(g, r)| (*g, r.item_id, r.site_location_id, r.need_date));
    let mut groups = BTreeSet::new();
    for &trial in trials {
        let mut previous = None;
        let mut through = 0;
        for &(mut g, r) in &sorted {
            if let Some(i) = plan.query.by.iter().position(|d| *d == Dimension::Trial) {
                g[i] = u32::try_from(trial + 1).unwrap_or_default();
            }
            let mut visit = |day| {
                let group = dated(plan, g, day);
                include(group, r);
                if plan.query.count_by.is_none() {
                    groups.insert(group);
                }
            };
            if m.key == "shipped_goods" {
                if let Some(day) = r.shipment(trial, first)
                    && days.contains_key(&date_number(day))
                {
                    visit(day);
                }
            } else if r.need_date >= first {
                let id = (g, r.item_id, r.site_location_id);
                if previous != Some(id) {
                    through = 0;
                    previous = Some(id);
                }
                let from = date_number(r.need_date).max(through);
                let end = if m.choice == Some("quantity_pct") {
                    last + 1
                } else {
                    r.end(trial, first).map_or(0, date_number)
                };
                if end > from {
                    for (&n, _) in days.range(from..end) {
                        visit(date_of(n));
                    }
                    through = end;
                }
            }
            check_rows(&plan.query, groups.len())?;
        }
    }
    Ok(())
}

#[derive(Default)]
struct Balance {
    // Active release count per line or order. Only a transition through zero
    // changes a distinct count.
    members: BTreeMap<Uuid, usize>,
    amount: Decimal,
    priced: usize,
    unpriced: usize,
}

impl Balance {
    fn change(&mut self, m: &Metric, row: &Row, add: bool) -> Option<()> {
        let amount = match m.choice {
            Some("quantity" | "quantity_pct") => row.quantity,
            Some("value" | "value_pct") => {
                let count = if row.standard_cost.is_some() {
                    &mut self.priced
                } else {
                    &mut self.unpriced
                };
                *count = if add {
                    count.checked_add(1)?
                } else {
                    count.checked_sub(1)?
                };
                row.quantity
                    .checked_mul(row.standard_cost.unwrap_or_default())?
            }
            _ => {
                let id = if matches!(m.choice, Some("orders" | "orders_pct")) {
                    row.sales_order_id
                } else {
                    row.sales_order_line_id
                };
                let count = self.members.entry(id).or_default();
                *count = if add {
                    count.checked_add(1)?
                } else {
                    count.checked_sub(1)?
                };
                if *count == 0 {
                    self.members.remove(&id);
                }
                self.amount = Decimal::from(self.members.len());
                return Some(());
            }
        };
        self.amount = if add {
            self.amount.checked_add(amount)?
        } else {
            self.amount.checked_sub(amount)?
        };
        Some(())
    }
}

#[derive(Default)]
struct Area {
    part: Decimal,
    base: Decimal,
    valued: bool,
    unpriced: bool,
}
impl Area {
    fn add(&mut self, m: &Metric, open: &Balance, due: &Balance, seconds: Decimal) -> Option<()> {
        self.unpriced |= due.unpriced > 0;
        self.valued |= due.priced > 0;
        self.part = self.part.checked_add(open.amount.checked_mul(seconds)?)?;
        let weight = if m.unit == MetricUnit::Percent {
            due.amount.checked_mul(seconds)?
        } else {
            seconds
        };
        self.base = self.base.checked_add(weight)?;
        Some(())
    }
    fn value(&self, m: &Metric) -> Option<Decimal> {
        if self.unpriced && !self.valued {
            return None;
        }
        if m.unit == MetricUnit::Percent {
            percent(self.part, self.base)
        } else {
            self.part.checked_div(self.base)
        }
    }
}

// A due event stays in the divisor. Only the open balance has end events.
fn calculate(
    plan: &Plan,
    group: Group,
    rows: &[&Row],
    trial: usize,
    metrics: &[&Metric],
    first: NaiveDate,
) -> Option<BTreeMap<Group, Vec<Option<Decimal>>>> {
    let overdue = metrics.iter().find(|m| m.key == OPEN_LATE_LINES);
    let shipments = metrics.iter().find(|m| m.key == "shipped_goods");
    let mut events = BTreeMap::<NaiveDate, Vec<(bool, &Row)>>::new();
    let mut shipped = BTreeMap::<Group, Balance>::new();
    let mut site_days = BTreeMap::<(NaiveDate, Uuid), Balance>::new();
    for &r in rows {
        if overdue.is_some() && r.need_date >= first {
            events.entry(r.need_date).or_default().push((true, r));
            events
                .entry(r.end(trial, first)?)
                .or_default()
                .push((false, r));
        }
        if let Some(m) = shipments
            && let Some(date) = r.shipment(trial, first)
            && plan.calendar.days.contains_key(&date_number(date))
        {
            let subtotal = if m.choice == Some("value") {
                site_days.entry((date, r.site_location_id)).or_default()
            } else {
                shipped.entry(dated(plan, group, date)).or_default()
            };
            subtotal.change(m, r, true)?;
        }
    }
    // Match the precision of sim_site_daily even when a filter selects
    // release rows. Keep full precision until all shipments of a site and day are in.
    for ((date, _), day) in site_days {
        let total = shipped.entry(dated(plan, group, date)).or_default();
        total.amount = total.amount.checked_add(round_stored(day.amount))?;
        total.priced = total.priced.checked_add(day.priced)?;
        total.unpriced = total.unpriced.checked_add(day.unpriced)?;
    }
    let (mut due, mut open) = (Balance::default(), Balance::default());
    let mut events = events.into_iter().peekable();
    let mut result = BTreeMap::new();
    let mut area = Area::default();
    let mut days = plan.calendar.days.iter().peekable();
    while let Some((&n, &seconds)) = days.next() {
        let date = date_of(n);
        while events.peek().is_some_and(|(d, _)| *d <= date) {
            let m = overdue?;
            for (add, r) in events.next()?.1 {
                if add && (m.unit == MetricUnit::Percent || m.choice == Some("value")) {
                    due.change(m, r, true)?;
                }
                open.change(m, r, add)?;
            }
        }
        if let Some(m) = overdue {
            area.add(m, &open, &due, Decimal::from(seconds))?;
        }
        let g = dated(plan, group, date);
        if days
            .peek()
            .is_some_and(|(next, _)| dated(plan, group, date_of(**next)) == g)
        {
            continue;
        }
        let shipment = shipped.remove(&g).unwrap_or_default();
        let values = metrics
            .iter()
            .map(|m| {
                let v = if m.key == OPEN_LATE_LINES {
                    area.value(m)
                } else if shipment.unpriced > 0 && shipment.priced == 0 {
                    None
                } else {
                    Some(shipment.amount)
                };
                v.map(round_stored)
            })
            .collect();
        result.insert(g, values);
        area = Area::default();
    }
    Some(result)
}

pub(super) fn add(table: &mut Table, case: Case, rows: &[Row]) -> Result<(), Error> {
    let plan = Arc::clone(&table.plan);
    let Some(first) = plan.calendar.first else {
        return Ok(());
    };
    if plan.calendar.days.is_empty() {
        return Ok(());
    }
    let mut groups = BTreeMap::<Group, Vec<&Row>>::new();
    if plan.query.by.iter().all(|d| super::super::DAYS.contains(d)) {
        groups.insert(key(&plan, case, None), Vec::new());
    }
    let shipments = table.metrics.iter().any(|m| m.key == "shipped_goods");
    let overdue = table.metrics.iter().any(|m| m.key == OPEN_LATE_LINES);
    for r in rows {
        if shipments || overdue && r.need_date >= first {
            groups.entry(key(&plan, case, Some(r))).or_default().push(r);
        }
    }
    let periods = plan
        .calendar
        .days
        .keys()
        .map(|&n| dated(&plan, Group::default(), date_of(n)))
        .collect::<BTreeSet<_>>();
    check_expansion(
        &plan.query,
        groups.len().saturating_mul(periods.len()),
        table.trials.len(),
    )?;
    let metrics = table.metrics.clone();
    for (g, rows) in groups {
        let mut result = BTreeMap::new();
        for &t in &table.trials {
            let values = calculate(&plan, g, &rows, t, &table.metrics, first)
                .ok_or_else(|| error::out_of_range("sales releases"))?;
            result.insert(t, values);
        }

        if let Some((_, one)) = result.first_key_value() {
            for &group in one.keys() {
                table.add(
                    group,
                    |_| true,
                    |m, t| {
                        let values = &result[&t][&group];
                        metrics
                            .iter()
                            .zip(values)
                            .find(|(v, _)| v.key == m.key)
                            .and_then(|(_, v)| *v)
                            .into()
                    },
                );
            }
        }
    }
    Ok(())
}

// A missing cost belongs to a line once even when several measures use it.
pub(super) async fn without_cost(
    db: &mut PgConnection,
    run: Uuid,
    plan: &Plan,
) -> sqlx::Result<Vec<LinesWithoutCost>> {
    let mut found = Vec::new();
    let Some(first) = plan.calendar.first else {
        return Ok(found);
    };
    let Some((&last, _)) = plan.calendar.days.last_key_value() else {
        return Ok(found);
    };
    let bases: BTreeSet<_> = plan.cases.iter().filter_map(|c| plan.base_of(*c)).collect();
    let filters = &plan.query.filters;
    for side in [CaseSide::Shown, CaseSide::Base] {
        let cases = match side {
            CaseSide::Shown => plan.cases.clone(),
            CaseSide::Base => bases.iter().copied().collect(),
        };
        for case in cases {
            let mut ids = BTreeSet::new();
            if plan.query.metrics.iter().any(|m| m.is_line_value()) {
                let lines: Vec<Uuid> = select(
                    "sales_order_line_id",
                    "sim_line_result",
                    Some("need_date"),
                    run,
                    Some(case),
                    filters,
                )
                .push(" AND standard_cost IS NULL")
                .build_query_scalar()
                .fetch_all(&mut *db)
                .await?;
                ids.extend(lines);
            }
            let rows: Vec<Row> = select("*", SOURCE, None, run, Some(case), filters)
                .push(" AND standard_cost IS NULL")
                .build_query_as()
                .fetch_all(&mut *db)
                .await?;
            for r in rows {
                let due = plan.release_values.contains(&OPEN_LATE_LINES)
                    && (first..=date_of(last)).contains(&r.need_date);
                let shipped = plan.release_values.contains(&"shipped_goods")
                    && plan.trials.iter().any(|&t| {
                        r.shipment(t, first)
                            .is_some_and(|d| plan.calendar.days.contains_key(&date_number(d)))
                    });
                if due || shipped {
                    ids.insert(r.sales_order_line_id);
                }
            }
            if !ids.is_empty() {
                found.push(LinesWithoutCost {
                    side,
                    policy: case.policy,
                    condition: case.condition,
                    lines: i64::try_from(ids.len()).unwrap_or(i64::MAX),
                });
            }
        }
    }
    Ok(found)
}
