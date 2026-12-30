//! Trial bookings and real orders. Both use the calendar of the recorded run.
use super::*;
use crate::metric::{Faults, MetricFaultCode};

pub(super) const BOOKINGS:&str="(SELECT l.sim_run_id,l.policy_number,l.condition_number,l.item_id,l.site_location_id,
    l.customer_id,l.sales_order_id,l.sales_order_line_id,l.need_date,r.trial,r.reason,r.late_days_millionths
    FROM sim_line_result l LEFT JOIN sim_line_reason r
    USING(sim_run_id,policy_number,condition_number,sales_order_line_id)) bookings";

pub(super) fn class(d: Dimension, n: u32) -> &'static str {
    d.activity_classes()[usize::try_from(n).unwrap_or_default()]
}
fn number(d: Dimension, key: &str) -> u32 {
    let n = d.activity_classes().iter().position(|k| *k == key);
    n.and_then(|i| u32::try_from(i).ok())
        .unwrap_or_else(|| unreachable!("the stored class has a check constraint"))
}
pub(super) fn member(key: &'static str) -> Member {
    let mut label = key.replace('_', " ");
    label[..1].make_ascii_uppercase();
    Member {
        partial: None,
        value: KeyValue::Class(key),
        label,
        name: None,
        details: None,
    }
}

pub(super) async fn check(
    db: &mut PgConnection,
    run: Uuid,
    plan: &Plan,
    cases: &[Case],
    places: &BTreeMap<Place, Vec<&'static Metric>>,
) -> Result<(), Error> {
    for (place, key, message, source, date, count, limit) in [
        (
            Place::Plans,
            "plan_changes",
            crate::facts::PLANS,
            "sim_plan_change",
            None,
            "coalesce(sum(cardinality(changed_qty)),0)",
            40_000_000,
        ),
        (
            Place::Supplies,
            "item_supplies",
            crate::facts::SUPPLIES,
            "sim_item_supply_day",
            Some("day"),
            "count(*)",
            8_000_000,
        ),
        (
            Place::Reasons,
            "line_reasons",
            crate::facts::REASONS,
            BOOKINGS,
            Some("need_date"),
            "count(*)",
            4_000_000,
        ),
        (
            Place::Orders,
            "item_orders",
            crate::facts::ORDERS,
            "sim_item_order_day",
            Some("day"),
            "coalesce(sum(cardinality(orders)),0)",
            8_000_000,
        ),
        (
            Place::Orders,
            "order_periods",
            crate::facts::PERIODS,
            "sim_order_period",
            None,
            "count(*)",
            8_000_000,
        ),
    ] {
        let Some(metric) = places
            .get(&place)
            .into_iter()
            .flatten()
            .find(|m| key != "order_periods" || m.choice == Some("orders_pct"))
        else {
            continue;
        };
        let missing = history::missing_cases(db, run, key).await?;
        if cases.iter().any(|c| missing.contains(c)) {
            let mut faults = Faults(Vec::new());
            faults.add(
                MetricFaultCode::NotRecorded,
                "unit",
                Some(metric),
                message.into(),
                None,
            );
            return Err(error::invalid_metric_request(faults.0));
        }
        let mut sql = select(count, source, date, run, None, &plan.query.filters);
        releases::restrict(&mut sql, cases);
        let n: i64 = sql.build_query_scalar().fetch_one(&mut *db).await?;
        check_count(usize::try_from(n).unwrap_or(usize::MAX), 1, limit)?;
    }
    Ok(())
}

#[derive(sqlx::FromRow)]
struct Booking {
    item_id: Uuid,
    site_location_id: Uuid,
    customer_id: Uuid,
    sales_order_id: Uuid,
    sales_order_line_id: Uuid,
    need_date: NaiveDate,
    trial: Option<i16>,
    reason: Option<String>,
    late_days_millionths: Option<i64>,
}

#[derive(sqlx::FromRow)]
pub(super) struct Key {
    pub item_id: Uuid,
    pub site_location_id: Uuid,
    order_type: String,
}
impl Key {
    pub(super) fn group(&self, plan: &Plan, h: &History, case: Case, day: NaiveDate) -> Group {
        plan.group(|d| match d {
            Dimension::Item => plan.record(d, self.item_id),
            Dimension::Site => plan.record(d, self.site_location_id),
            Dimension::OrderType => number(d, &self.order_type),
            Dimension::ItemType => h.items[&(self.item_id, self.site_location_id)]
                .0
                .unwrap_or_default(),
            _ => common(d, case, day),
        })
    }
}

fn common(d: Dimension, case: Case, day: NaiveDate) -> u32 {
    match d {
        Dimension::Policy => case.policy,
        Dimension::Condition => case.condition,
        Dimension::Day => date_number(day),
        Dimension::Week => date_number(week(day)),
        Dimension::Month => date_number(month(day)),
        _ => 0,
    }
}

#[derive(sqlx::FromRow)]
pub(super) struct Orders {
    #[sqlx(flatten)]
    pub key: Key,
    pub day: NaiveDate,
    pub orders: Vec<i32>,
    order_qty: Vec<Decimal>,
    setup_s: Vec<i64>,
    setup_cost: Vec<Decimal>,
    reduced_orders: Vec<i32>,
}
#[derive(sqlx::FromRow)]
struct Period {
    #[sqlx(flatten)]
    key: Key,
    trial: i16,
    first_date: NaiveDate,
    last_date: NaiveDate,
}

pub(super) async fn orders(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    f: &MetricFilters,
) -> sqlx::Result<Vec<Orders>> {
    select("*", "sim_item_order_day", Some("day"), run, Some(case), f)
        .build_query_as()
        .fetch_all(db)
        .await
}

pub(super) async fn load(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    mut table: Table,
    place: Place,
) -> Result<Table, Error> {
    let f = &table.plan.query.filters;
    if matches!(place, Place::Plans | Place::Supplies) {
        let rows = items(db, run, case, f, place).await?;
        return blocking(move || {
            item_totals(&mut table, case, rows)?;
            Ok(table)
        })
        .await?;
    }
    if place == Place::Reasons {
        let rows = select("*", BOOKINGS, Some("need_date"), run, Some(case), f)
            .push(" ORDER BY sales_order_line_id")
            .build_query_as()
            .fetch_all(db)
            .await?;
        return blocking(move || {
            bookings(&mut table, case, rows)?;
            Ok(table)
        })
        .await?;
    }
    let rows = orders(db, run, case, f).await?;
    let periods = if table.metrics.iter().any(|m| m.choice == Some("orders_pct")) {
        select("*", "sim_order_period", None, run, Some(case), f)
            .build_query_as()
            .fetch_all(db)
            .await?
    } else {
        Vec::new()
    };
    blocking(move || {
        activity(&mut table, case, rows, periods)?;
        Ok(table)
    })
    .await?
}

// The selected dates of a week and month intersection always form a contiguous
// slice of the filtered calendar, even when the filter itself has gaps.
struct Calendar {
    days: Vec<NaiveDate>,
    periods: Vec<Group>,
    index: Vec<usize>,
}
impl Calendar {
    fn new(plan: &Plan, case: Case) -> Self {
        let days: Vec<_> = plan.calendar.days.keys().copied().map(date_of).collect();
        let mut periods = Vec::new();
        let mut index = Vec::new();
        for &day in &days {
            let group = plan.group(|d| common(d, case, day));
            if periods.last() != Some(&group) {
                periods.push(group);
            }
            index.push(periods.len() - 1);
        }
        Self {
            days,
            periods,
            index,
        }
    }
    fn span(&self, row: &Period) -> Option<(usize, usize)> {
        let first = self.days.partition_point(|d| *d < row.first_date);
        let end = self.days.partition_point(|d| *d <= row.last_date);
        (first < end).then(|| (self.index[first], self.index[end - 1] + 1))
    }
}

fn dated(plan: &Plan, mut key: Group, date: Group) -> Group {
    for (i, d) in plan.query.by.iter().enumerate() {
        if d.value_type() == DimensionType::Date {
            key[i] = date[i];
        }
    }
    key
}
fn expand(plan: &Plan, keys: &BTreeSet<Group>, calendar: &Calendar) -> Result<(), Error> {
    check_expansion(
        &plan.query,
        keys.len().saturating_mul(calendar.periods.len()),
        plan.trials.len(),
    )
}

#[derive(Default)]
struct Delay {
    micros: i64,
    lines: u32,
    last: Option<Uuid>,
}
fn bookings(table: &mut Table, case: Case, rows: Vec<Booking>) -> Result<(), Error> {
    let plan = Arc::clone(&table.plan);
    let q = &plan.query;
    let mut calendar = Calendar::new(&plan, case);
    // A line belongs only to its first need date. Counting calendar periods
    // explicitly still needs the periods without events.
    let line_dates = q.by.contains(&Dimension::Line)
        && !q
            .count_by
            .is_some_and(|dims| dims.iter().any(|d| d.value_type() == DimensionType::Date));
    if line_dates {
        calendar.periods = vec![Group::default()];
    }
    let reason = q.by.iter().position(|d| *d == Dimension::Reason);
    let selected = |k: &str| q.filters.reason.as_ref().is_none_or(|s| s.contains(k));
    let mut keys = BTreeSet::new();
    let mut totals = BTreeMap::<_, i64>::new();
    let mut sums = BTreeMap::<_, Delay>::new();
    if q.by.iter().all(|d| d.value_type() != DimensionType::Id) {
        keys.insert(plan.group(|d| match d {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            _ => 0,
        }));
    }
    for row in rows {
        let group = plan.group(|d| match d {
            Dimension::Item => plan.record(d, row.item_id),
            Dimension::Site => plan.record(d, row.site_location_id),
            Dimension::Order => plan.record(d, row.sales_order_id),
            Dimension::Line => plan.record(d, row.sales_order_line_id),
            Dimension::Customer => plan.record(d, row.customer_id),
            _ => common(d, case, row.need_date),
        });
        let key = if line_dates {
            group
        } else {
            dated(&plan, group, Group::default())
        };
        if keys.insert(key) {
            expand(&plan, &keys, &calendar)?;
        }
        let (Some(t), Some(name), Some(amount)) = (row.trial, row.reason, row.late_days_millionths)
        else {
            continue;
        };
        let Ok(trial) = usize::try_from(t - 1) else {
            continue;
        };
        if plan.trials.binary_search(&trial).is_err() {
            continue;
        }
        // The source guard bounds the sum to four million lines of at most
        // the simulation length in millionths, well within i64.
        *totals.entry((group, trial)).or_default() += amount;
        if !selected(&name) {
            continue;
        }
        let mut key = group;
        if let Some(i) = reason {
            key[i] = number(Dimension::Reason, &name);
        }
        let sum = sums.entry((key, trial)).or_default();
        sum.micros += amount;
        if sum.last != Some(row.sales_order_line_id) {
            sum.last = Some(row.sales_order_line_id);
            sum.lines += 1;
        }
    }
    let classes: Vec<_> = if reason.is_some() {
        Dimension::Reason
            .activity_classes()
            .iter()
            .filter(|k| selected(k))
            .map(|k| number(Dimension::Reason, k))
            .collect()
    } else {
        vec![0]
    };
    check_expansion(
        q,
        keys.len()
            .saturating_mul(calendar.periods.len())
            .saturating_mul(classes.len()),
        plan.trials.len(),
    )?;
    for key in keys {
        for &period in &calendar.periods {
            let base = if line_dates {
                key
            } else {
                dated(&plan, key, period)
            };
            for &class in &classes {
                let mut group = base;
                if let Some(i) = reason {
                    group[i] = class;
                }
                table.add(
                    group,
                    |_| true,
                    |m, t| {
                        let sum = sums.get(&(group, t));
                        let days = Decimal::new(sum.map_or(0, |s| s.micros), 6);
                        match m.choice {
                            Some("lines") => Found::Value(sum.map_or(0, |s| s.lines).into()),
                            Some("days_pct") => percent(
                                days,
                                Decimal::new(
                                    totals.get(&(base, t)).copied().unwrap_or_default(),
                                    6,
                                ),
                            )
                            .map(round_stored)
                            .into(),
                            _ => Found::Value(days),
                        }
                    },
                );
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct Sum {
    orders: i64,
    reduced: i64,
    qty: Decimal,
    setup: Decimal,
    cost: Decimal,
}
impl Sum {
    fn add(&mut self, row: &Orders, t: usize) -> Option<()> {
        self.orders += i64::from(row.orders[t]);
        self.reduced += i64::from(row.reduced_orders[t]);
        self.qty = self.qty.checked_add(row.order_qty[t])?;
        self.setup = self.setup.checked_add(row.setup_s[t].into())?;
        self.cost = self.cost.checked_add(row.setup_cost[t])?;
        Some(())
    }
    fn value(&self, m: &Metric, eligible: i64) -> Option<Decimal> {
        match (m.key, m.choice) {
            ("reduced_orders", Some("orders_pct")) => percent(self.reduced.into(), eligible.into()),
            ("reduced_orders", _) => Some(self.reduced.into()),
            (_, Some("quantity")) => Some(self.qty),
            (_, Some("average_size")) => self.qty.checked_div(self.orders.into()),
            (_, Some("setup_hours")) => self.setup.checked_div(SECONDS_PER_HOUR),
            (_, Some("setup_cost")) => Some(self.cost),
            _ => Some(self.orders.into()),
        }
    }
}

#[derive(sqlx::FromRow)]
struct OrderGroup {
    member: i32,
    #[sqlx(flatten)]
    key: Key,
}

impl Plan {
    /// Share the groups of a sum across the counted policies or conditions.
    /// Hidden cases may add groups only when choosing automatic limits.
    pub(in crate::metric) async fn order_groups(
        &mut self,
        db: &mut PgConnection,
        run: Uuid,
    ) -> Result<(), Error> {
        self.order_groups.clear();
        let metric = self.query.metrics[0];
        if !(metric.order_activity() || metric.trial_supply() || metric.received())
            || !metric.is_sum()
            || self
                .query
                .by
                .iter()
                .all(|d| TRIALS.contains(d) || d.value_type() == DimensionType::Date)
        {
            return Ok(());
        }
        let column = match self.query.count_by {
            Some([Dimension::Policy]) => "condition_number",
            Some([Dimension::Condition]) => "policy_number",
            _ => return Ok(()),
        };
        let mut sql = select(
            &format!("DISTINCT {column} AS member,item_id,site_location_id,order_type"),
            if metric.order_activity() {
                "sim_item_order_day"
            } else {
                "sim_item_supply_day"
            },
            Some("day"),
            run,
            None,
            &self.query.filters,
        );
        let mut cases = self.cases.clone();
        cases.extend(self.cases.iter().filter_map(|c| self.base_of(*c)));
        releases::restrict(&mut sql, &cases);
        if metric.key == "reduced_orders" {
            sql.push(" AND order_type <> 'buy'");
        }
        // The plan for automatic limits includes all trials. The answer only uses selected trials.
        if self.trials.len() < self.all_trials {
            let trials: Vec<_> = self
                .trials
                .iter()
                .map(|t| i64::try_from(t + 1).unwrap_or_default())
                .collect();
            if metric.order_activity() {
                sql.push(" AND EXISTS (SELECT FROM unnest(")
                    .push_bind(trials)
                    .push(") t WHERE orders[t] > 0 OR setup_s[t] > 0 OR reduced_orders[t] > 0)");
            } else {
                sql.push(" AND trial=ANY(").push_bind(trials).push(")");
            }
        }
        if metric.received() {
            sql.push(" AND order_type <> 'make'");
        }
        let empty = Case {
            policy: 0,
            condition: 0,
        };
        for row in sql.build_query_as::<OrderGroup>().fetch_all(db).await? {
            let key = row
                .key
                .group(self, &self.history, empty, NaiveDate::default());
            let key = dated(self, key, Group::default());
            self.order_groups
                .entry(row.member.try_into().unwrap_or_default())
                .or_default()
                .insert(key);
        }
        Ok(())
    }
}

fn activity(
    table: &mut Table,
    case: Case,
    rows: Vec<Orders>,
    periods: Vec<Period>,
) -> Result<(), Error> {
    let plan = Arc::clone(&table.plan);
    let calendar = Calendar::new(&plan, case);
    let mut sums = BTreeMap::<_, Sum>::new();
    let reductions_only = table.metrics.iter().all(|m| m.key == "reduced_orders");
    let mut changes = BTreeMap::<_, i64>::new();
    let mut keys = initial_groups(&plan, case, &calendar)?;
    for row in rows {
        if plan.query.count_by.is_some()
            && !plan
                .trials
                .iter()
                .any(|&t| row.orders[t] > 0 || row.setup_s[t] > 0 || row.reduced_orders[t] > 0)
        {
            continue;
        }
        if reductions_only && row.key.order_type == "buy" {
            continue;
        }
        let group = row.key.group(&plan, &plan.history, case, row.day);
        if keys.insert(dated(&plan, group, Group::default())) {
            expand(&plan, &keys, &calendar)?;
        }
        for &t in &plan.trials {
            sums.entry((group, t))
                .or_default()
                .add(&row, t)
                .ok_or_else(|| too_many_rows("The order sum is too large.".into()))?;
        }
    }
    // One pair of changes per interval, independent of its length.
    for row in periods {
        let Some((start, end)) = calendar.span(&row) else {
            continue;
        };
        let Ok(t) = usize::try_from(row.trial - 1) else {
            continue;
        };
        if plan.trials.binary_search(&t).is_err() {
            continue;
        }
        let key = dated(
            &plan,
            row.key.group(&plan, &plan.history, case, row.first_date),
            Group::default(),
        );
        if keys.insert(key) {
            expand(&plan, &keys, &calendar)?;
        }
        *changes.entry((key, start, t)).or_default() += 1;
        *changes.entry((key, end, t)).or_default() -= 1;
    }
    let zero = Sum::default();
    for key in keys {
        let mut eligible = vec![0i64; plan.all_trials];
        for (i, &period) in calendar.periods.iter().enumerate() {
            let group = dated(&plan, key, period);
            for &t in &plan.trials {
                eligible[t] += changes.get(&(key, i, t)).copied().unwrap_or_default();
            }
            table.add(
                group,
                |_| true,
                |m, t| {
                    sums.get(&(group, t))
                        .unwrap_or(&zero)
                        .value(m, eligible[t])
                        .map(round_stored)
                        .into()
                },
            );
        }
    }
    Ok(())
}

fn initial_groups(plan: &Plan, case: Case, calendar: &Calendar) -> Result<BTreeSet<Group>, Error> {
    let mut keys = BTreeSet::new();
    let member = if matches!(plan.query.count_by, Some([Dimension::Policy])) {
        case.condition
    } else {
        case.policy
    };
    if let Some(groups) = plan.order_groups.get(&member) {
        for mut key in groups.iter().copied() {
            for (place, d) in key.iter_mut().zip(&plan.query.by) {
                match d {
                    Dimension::Policy => *place = case.policy,
                    Dimension::Condition => *place = case.condition,
                    _ => {}
                }
            }
            keys.insert(key);
        }
        expand(plan, &keys, calendar)?;
    }
    if plan
        .query
        .by
        .iter()
        .all(|d| TRIALS.contains(d) || d.value_type() == DimensionType::Date)
    {
        keys.insert(plan.group(|d| match d {
            Dimension::Policy => case.policy,
            Dimension::Condition => case.condition,
            _ => 0,
        }));
    }
    Ok(keys)
}

#[derive(sqlx::FromRow)]
pub(super) struct Changes {
    #[sqlx(flatten)]
    key: Key,
    first_day: NaiveDate,
    changed_qty: Vec<Decimal>,
    planned_qty: Vec<Decimal>,
}
#[derive(sqlx::FromRow)]
pub(super) struct Supply {
    #[sqlx(flatten)]
    key: Key,
    day: NaiveDate,
    trial: i16,
    quantity: Decimal,
    standard_cost: Decimal,
    cost_difference: Decimal,
    actual_value: Decimal,
}
pub(super) enum Items {
    Plans(Vec<Changes>),
    Supplies(Vec<Supply>),
}
pub(super) async fn items(
    db: &mut PgConnection,
    run: Uuid,
    case: Case,
    f: &MetricFilters,
    place: Place,
) -> sqlx::Result<Items> {
    if place == Place::Plans {
        return select(
            "*,'' AS order_type",
            "sim_plan_change",
            None,
            run,
            Some(case),
            f,
        )
        .build_query_as()
        .fetch_all(db)
        .await
        .map(Items::Plans);
    }
    select("*", "sim_item_supply_day", Some("day"), run, Some(case), f)
        .push(" ORDER BY item_id,site_location_id,day,order_type,trial")
        .build_query_as()
        .fetch_all(db)
        .await
        .map(Items::Supplies)
}

#[derive(Default)]
pub(super) struct Amounts {
    quantity: Decimal,
    planned: Decimal,
    estimate: Decimal,
    difference: Decimal,
    actual: Decimal,
    receipts: Decimal,
    source: Decimal,
}
impl Amounts {
    fn add(&mut self, row: Self) -> Option<()> {
        self.quantity = self.quantity.checked_add(row.quantity)?;
        self.planned = self.planned.checked_add(row.planned)?;
        self.estimate = self.estimate.checked_add(row.estimate)?;
        self.difference = self.difference.checked_add(row.difference)?;
        self.actual = self.actual.checked_add(row.actual)?;
        self.receipts = self.receipts.checked_add(row.receipts)?;
        self.source = self.source.checked_add(row.source)?;
        Some(())
    }
    fn value(&self, m: &Metric) -> Option<Decimal> {
        let amount = match m.key {
            "item_supply_standard_cost" => self.estimate,
            "item_supply_cost" => self.estimate.checked_add(self.difference)?,
            "cause_source_received" => self.source,
            _ => self.difference,
        };
        match m.choice {
            Some("quantity") => Some(self.quantity),
            Some("planned_pct") => percent(self.quantity, self.planned),
            Some("actual_value") => Some(self.actual),
            Some("actual_per_unit") => self.actual.checked_div(self.quantity),
            Some("per_unit") => amount.checked_div(self.quantity),
            Some("estimate_pct") => percent(
                amount,
                if m.received() {
                    self.receipts
                } else {
                    self.estimate
                },
            ),
            _ => Some(amount),
        }
    }
}
impl Items {
    // Sparse supply unit checks follow these events. Dense plan units cover zero days too.
    pub(super) fn visit(
        self,
        plan: &Plan,
        trials: &[usize],
        mut visit: impl FnMut(&Key, NaiveDate, usize, Amounts) -> Result<(), Error>,
    ) -> Result<(), Error> {
        match self {
            Self::Plans(rows) => {
                for row in rows {
                    for &d in plan.calendar.days.keys() {
                        let day = date_of(d);
                        let offset = usize::try_from((day - row.first_day).num_days())
                            .map_err(|_| overflow())?
                            * plan.all_trials;
                        for &t in trials {
                            let quantity = *row.changed_qty.get(offset + t).ok_or_else(overflow)?;
                            let planned = *row.planned_qty.get(offset + t).ok_or_else(overflow)?;
                            if !quantity.is_zero() || !planned.is_zero() {
                                visit(
                                    &row.key,
                                    day,
                                    t,
                                    Amounts {
                                        quantity,
                                        planned,
                                        ..Default::default()
                                    },
                                )?;
                            }
                        }
                    }
                }
            }
            Self::Supplies(rows) => {
                for row in rows {
                    let t = usize::try_from(row.trial - 1).map_err(|_| overflow())?;
                    let received = row.key.order_type != "make";
                    if trials.binary_search(&t).is_err()
                        || !received && plan.query.metrics.iter().all(|m| m.received())
                    {
                        continue;
                    }
                    let estimate = row
                        .quantity
                        .checked_mul(row.standard_cost)
                        .ok_or_else(overflow)?;
                    visit(
                        &row.key,
                        row.day,
                        t,
                        Amounts {
                            quantity: row.quantity,
                            estimate,
                            difference: row.cost_difference,
                            actual: row.actual_value,
                            receipts: if received { estimate } else { Decimal::ZERO },
                            source: if received {
                                row.cost_difference
                            } else {
                                Decimal::ZERO
                            },
                            ..Default::default()
                        },
                    )?;
                }
            }
        }
        Ok(())
    }
}
fn overflow() -> Error {
    too_many_rows("The item total is too large.".into())
}

fn item_totals(table: &mut Table, case: Case, rows: Items) -> Result<(), Error> {
    let plan = Arc::clone(&table.plan);
    let calendar = Calendar::new(&plan, case);
    let mut keys = initial_groups(&plan, case, &calendar)?;
    let mut sums = BTreeMap::<_, Amounts>::new();
    if let Items::Plans(changes) = &rows {
        for row in changes {
            let group = row.key.group(&plan, &plan.history, case, row.first_day);
            keys.insert(dated(&plan, group, Group::default()));
        }
        expand(&plan, &keys, &calendar)?;
    }
    rows.visit(&plan, &plan.trials, |key, day, t, row| {
        let group = key.group(&plan, &plan.history, case, day);
        if keys.insert(dated(&plan, group, Group::default())) {
            expand(&plan, &keys, &calendar)?;
        }
        sums.entry((group, t))
            .or_default()
            .add(row)
            .ok_or_else(overflow)
    })?;
    let zero = Amounts::default();
    for key in keys {
        for &date in &calendar.periods {
            let group = dated(&plan, key, date);
            table.add(
                group,
                |_| true,
                |m, t| {
                    sums.get(&(group, t))
                        .unwrap_or(&zero)
                        .value(m)
                        .map(round_stored)
                        .into()
                },
            );
        }
    }
    Ok(())
}
