//! Shared historical data and compatibility of quantity populations.
use super::*;
use crate::metric::{Faults, MetricFaultCode, units};

/// Base unit at the start of the simulation.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct BaseUnit {
    /// Unit identifier.
    #[serde(serialize_with = "id_text")]
    pub id: Uuid,
    /// Saved business code.
    pub code: String,
    /// Saved display symbol.
    pub symbol: Option<String>,
}

pub(super) fn item_type(n: u32) -> &'static str {
    match n {
        0 => "finished",
        1 => "assembly",
        _ => "purchased",
    }
}
pub(super) fn item_member(key: &'static str) -> Member {
    Member {
        partial: None,
        value: KeyValue::Class(key),
        label: match key {
            "finished" => "Finished",
            "assembly" => "Assembly",
            _ => "Purchased",
        }
        .into(),
        name: None,
        details: None,
    }
}

#[derive(Default, Debug)]
pub(super) struct History {
    pub items: BTreeMap<(Uuid, Uuid), (Option<u32>, Uuid)>,
    pub units: BTreeMap<Uuid, BaseUnit>,
    pub rates: BTreeMap<Uuid, Decimal>,
    pub days: Decimal,
    pub valued_coverage: BTreeMap<&'static str, BTreeSet<Group>>,
    pub quantity_coverage: BTreeSet<&'static str>,
    // The first item and its base unit. Old runs can still show one item.
    groups: BTreeMap<(&'static str, Group), (Uuid, Option<Uuid>)>,
}

impl Plan {
    pub(in crate::metric) fn axis_unit(&self) -> Option<BaseUnit> {
        let id = self.history.groups.values().next()?.1?;
        self.history.units.get(&id).cloned()
    }
}

fn key(q: &Query, m: &Metric, mut group: Group) -> Group {
    if q.count_by.is_some() {
        return Group::default();
    }
    // Dense stock and plan rows cover the same items in every trial and day.
    let dense = m.stock() || m.key == "plan_changes";
    for (d, v) in q.by.iter().zip(&mut group) {
        let ignore = match d {
            Dimension::Policy => {
                q.base.is_some_and(|b| b.policy.is_some())
                    || q.statistics.as_ref().is_some_and(|stats| {
                        stats.contains(&crate::metric::MetricStatistic::DistanceToBest)
                    })
            }
            Dimension::Condition => q.base.is_some_and(|b| b.condition.is_some()),
            Dimension::Trial | Dimension::LateClass => {
                dense || m.choice == Some("quantity_pct") && !m.release_metric()
            }
            Dimension::Day | Dimension::Week | Dimension::Month => dense,
            _ => false,
        };
        if ignore {
            *v = 0;
        }
    }
    group
}

impl History {
    // Every selected day and trial uses the same item and site population.
    pub(super) fn at_cost(&self, query: &Query, metric: &Metric, mut group: Group) -> bool {
        for (dimension, number) in query.by.iter().zip(&mut group) {
            if matches!(
                dimension,
                Dimension::Day | Dimension::Week | Dimension::Month | Dimension::Trial
            ) {
                *number = 0;
            }
        }
        self.valued_coverage
            .get(metric.key)
            .is_some_and(|groups| groups.contains(&group))
    }

    pub(super) fn labels(
        &self,
        q: &Query,
        group: Group,
    ) -> (Option<BaseUnit>, BTreeMap<&'static str, BaseUnit>) {
        let mut labels = BTreeMap::new();
        for m in q.metrics.iter().filter(|m| m.quantity()) {
            if let Some((_, Some(id))) = self.groups.get(&(m.key, key(q, m, group))) {
                labels.insert(m.key, self.units[id].clone());
            }
        }
        if let Some(unit) = labels.values().next()
            && labels.values().all(|u| u.id == unit.id)
        {
            return (Some(unit.clone()), BTreeMap::new());
        }
        (None, labels)
    }
    fn include(
        &mut self,
        q: &Query,
        m: &Metric,
        group: Group,
        item: Uuid,
        site: Uuid,
    ) -> Result<(), MetricFaultCode> {
        let unit = self.items.get(&(item, site)).map(|v| v.1);
        let (first, known) = *self
            .groups
            .entry((m.key, key(q, m, group)))
            .or_insert((item, unit));
        if known == unit && (unit.is_some() || first == item) {
            Ok(())
        } else if known.is_none() || unit.is_none() {
            Err(MetricFaultCode::UnknownBaseUnit)
        } else {
            Err(MetricFaultCode::MixedUnits)
        }
    }
}

fn needs_items(q: &Query) -> bool {
    q.metrics.iter().any(|m| {
        m.quantity()
            || m.choice == Some("days_of_supply")
            || m.stock_type().is_some() && m.choice.is_some()
    }) || q.by.contains(&Dimension::ItemType)
        || q.filters.item_type.is_some()
        || q.filters.ids.contains_key(&Dimension::BaseUnit)
}

pub(super) async fn check_sources(
    db: &mut PgConnection,
    run: Uuid,
    plan: &Plan,
    cases: &[Case],
) -> Result<(), Error> {
    let q = &plan.query;
    for (needed, table) in [
        (needs_items(q), "sim_item_fact"),
        (q.metrics.iter().any(|m| m.cost()), "sim_center_fact"),
        (
            q.metrics.iter().any(|m| m.choice == Some("days_of_supply")),
            "sim_item_demand",
        ),
    ] {
        if !needed {
            continue;
        }
        let mut sql = QueryBuilder::new(format!("SELECT count(*) FROM {table} WHERE sim_run_id="));
        sql.push_bind(run);
        if table == "sim_item_demand" {
            sql.push(" AND condition_number=ANY(")
                .push_bind(numbers(cases, |c| c.condition))
                .push(")");
        }
        let n: i64 = sql.build_query_scalar().fetch_one(&mut *db).await?;
        check_count(
            usize::try_from(n).unwrap_or(usize::MAX),
            1,
            crate::facts::LIMIT,
        )?;
    }
    if q.metrics
        .iter()
        .any(|m| m.key == crate::metric::STOP_OPEN_HOURS && m.cost())
        && (!plan.center_days || cases.iter().any(|c| plan.weekly_cases.contains(c)))
        && !q.by.contains(&Dimension::WorkCenter)
        && !q.filters.ids.contains_key(&Dimension::WorkCenter)
    {
        let total: i64 = sqlx::query_scalar(
            "SELECT coalesce(sum(cardinality(open_once_seconds)),0)
             FROM sim_shared_stop WHERE sim_run_id=$1
             AND (policy_number,condition_number) IN (SELECT * FROM unnest($2::bigint[],$3::bigint[]))",
        )
        .bind(run)
        .bind(cases.iter().map(|c| i64::from(c.policy)).collect::<Vec<_>>())
        .bind(cases.iter().map(|c| i64::from(c.condition)).collect::<Vec<_>>())
        .fetch_one(&mut *db)
        .await?;
        check_count(
            usize::try_from(total).unwrap_or(usize::MAX),
            1,
            MAX_DAILY_VALUES,
        )?;
        let missing = missing_cases(db, run, "shared_stops").await?;
        if cases
            .iter()
            .any(|c| (!plan.center_days || plan.weekly_cases.contains(c)) && missing.contains(c))
        {
            let mut faults = Faults(Vec::new());
            faults.add(
                MetricFaultCode::NotRecorded,
                "unit",
                q.metrics
                    .iter()
                    .copied()
                    .find(|m| m.key == crate::metric::STOP_OPEN_HOURS),
                crate::facts::SHARED.into(),
                None,
            );
            return Err(error::invalid_metric_request(faults.0));
        }
    }
    Ok(())
}

pub(in crate::metric) async fn missing_cases(
    db: &mut PgConnection,
    run: Uuid,
    key: &str,
) -> sqlx::Result<Vec<Case>> {
    let rows: Vec<(i32, i32)> = sqlx::query_as(
        "SELECT policy_number,condition_number FROM sim_case
         LEFT JOIN sim_case_recording USING(sim_run_id,policy_number,condition_number)
         WHERE sim_run_id=$1 AND status='completed' AND NOT coalesce($2=ANY(recorded_metrics),false)
         ORDER BY 1,2",
    )
    .bind(run)
    .bind(key)
    .fetch_all(db)
    .await?;
    Ok(rows
        .into_iter()
        .map(|(p, c)| Case {
            policy: p.try_into().unwrap_or_default(),
            condition: c.try_into().unwrap_or_default(),
        })
        .collect())
}

pub(super) async fn read(
    db: &mut PgConnection,
    run: &RunRecord,
    tables: Recorded,
    plan: &Plan,
    places: &BTreeMap<Place, Vec<&Metric>>,
    cases: &[Case],
    retained: Retained,
) -> Result<History, Error> {
    let q = &plan.query;
    let mut h = History::default();
    if q.metrics.iter().any(|m| m.cost()) {
        h.rates = sqlx::query_as(
            "SELECT work_center_id,hourly_rate FROM sim_center_fact WHERE sim_run_id=$1",
        )
        .bind(run.id)
        .fetch_all(&mut *db)
        .await?
        .into_iter()
        .collect();
    }
    if !needs_items(q) {
        return Ok(h);
    }
    h.days = Decimal::from(run.settings["days"].as_u64().unwrap_or_default())
        + Decimal::from(run.settings["warm_up_days"].as_u64().unwrap_or_default());
    if tables.facts {
        type Row = (Uuid, Uuid, Option<String>, Uuid, String, Option<String>);
        let rows: Vec<Row> = sqlx::query_as(
            "SELECT item_id,site_location_id,item_type,base_unit_id,base_unit_code,base_unit_symbol
             FROM sim_item_fact WHERE sim_run_id=$1",
        )
        .bind(run.id)
        .fetch_all(&mut *db)
        .await?;
        for (item, site, t, id, code, symbol) in rows {
            let class = t.and_then(|s| (0..3).find(|n| item_type(*n) == s));
            h.items.insert((item, site), (class, id));
            h.units.entry(id).or_insert(BaseUnit { id, code, symbol });
        }
    }
    let trials: Vec<_> = if matches!(retained, Retained::AutomaticLimits) {
        (0..plan.all_trials).collect()
    } else {
        plan.trials.clone()
    };
    let mut faults = Faults(Vec::new());
    for (place, metrics) in places {
        let quantities: Vec<_> = metrics.iter().copied().filter(|m| m.quantity()).collect();
        let coverage: Vec<_> = metrics
            .iter()
            .filter(|m| m.choice == Some("days_of_supply"))
            .collect();
        if quantities.is_empty() && coverage.is_empty() {
            continue;
        }
        if *place == Place::Items
            && Cut::read(db, run.id, ITEM_DAYS, &q.filters)
                .await?
                .is_none()
        {
            continue;
        }
        let mut invalid = BTreeMap::new();
        for &case in cases {
            if *place == Place::Supplies {
                let rows = activity::items(db, run.id, case, &q.filters, *place).await?;
                rows.visit(plan, &trials, |key, day, trial, _| {
                    let mut g = key.group(plan, &h, case, day);
                    if let Some(i) = q.by.iter().position(|d| *d == Dimension::Trial) {
                        g[i] = u32::try_from(trial + 1).unwrap_or_default();
                    }
                    for &m in &quantities {
                        if let Err(e) = h.include(q, m, g, key.item_id, key.site_location_id) {
                            invalid.insert(m.key, e);
                        }
                    }
                    Ok(())
                })?;
            } else if *place == Place::Orders {
                let rows = activity::orders(db, run.id, case, &q.filters).await?;
                for row in rows {
                    let mut g = row.key.group(plan, &h, case, row.day);
                    for &trial in &trials {
                        if row.orders[trial] == 0 {
                            continue;
                        }
                        for (d, v) in q.by.iter().zip(&mut g) {
                            if *d == Dimension::Trial {
                                *v = u32::try_from(trial + 1).unwrap_or_default();
                            }
                        }
                        for &m in &quantities {
                            if let Err(e) =
                                h.include(q, m, g, row.key.item_id, row.key.site_location_id)
                            {
                                invalid.insert(m.key, e);
                            }
                        }
                    }
                }
            } else if *place == Place::Releases {
                let rows = releases::rows(db, run.id, case, &q.filters).await?;
                for &m in &quantities {
                    releases::population(plan, case, &rows, &trials, m, |group, row| {
                        if let Err(e) = h.include(q, m, group, row.item_id, row.site_location_id) {
                            invalid.insert(m.key, e);
                        }
                    })?;
                }
            } else if *place == Place::Lines {
                let rows = line_rows(db, run.id, case, &q.filters).await?;
                for row in rows {
                    let group = row.group(plan, case);
                    for &m in &quantities {
                        if m.choice == Some("quantity_pct") {
                            if let Err(e) =
                                h.include(q, m, group, row.item_id, row.site_location_id)
                            {
                                invalid.insert(m.key, e);
                            }
                            continue;
                        }
                        for &trial in &trials {
                            let Some((days, shipped)) = row.result(trial) else {
                                continue;
                            };
                            let class = if shipped {
                                LateClass::of_days(days)
                            } else {
                                LateClass::NotShipped
                            };
                            if !matches_sale(m, days, shipped)
                                || q.filters
                                    .late_class
                                    .as_ref()
                                    .is_some_and(|c| !c.contains(&class))
                            {
                                continue;
                            }
                            let mut g = group;
                            for (d, v) in q.by.iter().zip(&mut g) {
                                match d {
                                    Dimension::Trial => {
                                        *v = u32::try_from(trial + 1).unwrap_or_default()
                                    }
                                    Dimension::LateClass => *v = class_number(class),
                                    _ => {}
                                }
                            }
                            if let Err(e) = h.include(q, m, g, row.item_id, row.site_location_id) {
                                invalid.insert(m.key, e);
                            }
                        }
                    }
                }
            } else {
                let (table, date) = if *place == Place::Plans {
                    ("sim_plan_change", None)
                } else if *place == Place::ItemWeeks {
                    ("sim_item_stock", Some("week"))
                } else {
                    ("sim_item_daily", None)
                };
                let rows: Vec<(Uuid, Uuid)> = select(
                    "DISTINCT item_id,site_location_id",
                    table,
                    date,
                    run.id,
                    Some(case),
                    &q.filters,
                )
                .build_query_as()
                .fetch_all(&mut *db)
                .await?;
                let mut first_unit = BTreeMap::new();
                for (item, site) in rows {
                    let class = h.items.get(&(item, site)).and_then(|v| v.0);
                    let group = plan.group(|d| match d {
                        Dimension::Policy => case.policy,
                        Dimension::Condition => case.condition,
                        Dimension::Item => plan.record(d, item),
                        Dimension::Site => plan.record(d, site),
                        Dimension::ItemType => class.unwrap_or_default(),
                        _ => 0,
                    });
                    for m in &coverage {
                        if m.stock_type()
                            .is_some_and(|t| Some(t) != class.map(item_type))
                        {
                            continue;
                        }
                        let unit = h.items[&(item, site)].1;
                        if first_unit
                            .insert((m.key, group), unit)
                            .is_some_and(|u| u != unit)
                        {
                            h.valued_coverage.entry(m.key).or_default().insert(group);
                        }
                    }
                    for &m in &quantities {
                        if m.stock_type()
                            .is_some_and(|t| Some(t) != class.map(item_type))
                        {
                            continue;
                        }
                        if let Err(e) = h.include(q, m, group, item, site) {
                            invalid.insert(m.key, e);
                        }
                    }
                }
                for (metric, group) in first_unit.into_keys() {
                    if !h
                        .valued_coverage
                        .get(metric)
                        .is_some_and(|groups| groups.contains(&group))
                    {
                        h.quantity_coverage.insert(metric);
                    }
                }
            }
            if h.groups.len() > MAX_ROWS.saturating_mul(q.metrics.len()) {
                return Err(too_many_rows("Too many quantity groups.".into()));
            }
        }
        for m in quantities {
            if let Some(code) = invalid.remove(m.key) {
                let text = if code == MetricFaultCode::MixedUnits {
                    "These items use different base units. Select one base unit or group by item."
                } else {
                    "This run did not save the base unit of every selected item."
                };
                faults.add(
                    code,
                    "unit",
                    Some(m),
                    text.into(),
                    Some(
                        units::options(m)
                            .filter(|m| !m.quantity() && !m.recorded(tables).is_empty())
                            .filter_map(|m| m.choice)
                            .collect(),
                    ),
                );
            }
        }
    }
    if faults.0.is_empty() {
        Ok(h)
    } else {
        Err(error::invalid_metric_request(faults.0))
    }
}
