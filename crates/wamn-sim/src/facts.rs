//! Historical facts from the same snapshot as the simulation.
use crate::Error;
use rust_decimal::Decimal;
use sim_core::{
    input::StartData,
    recording::{Budget, Recordings},
    result::SimulationResult,
};
use sqlx::{PgConnection, QueryBuilder};
use std::collections::BTreeMap;
use uuid::Uuid;

pub(crate) const PLANS: &str = "This run has no plan changes. Changed quantity and percent of planned quantity are unavailable.";
pub(crate) const SUPPLIES: &str = "This run has no item supplies by trial. Supplied quantity, estimated cost, supply cost, cost difference, actual cost, unit prices, percentages of the estimate and dated source differences on receipts are unavailable.";
pub(crate) const ORDERS: &str = "This run did not save daily orders. Order counts, quantity, average size, setup hours, setup cost and reduced orders by date or item and their percentage are unavailable.";
pub(crate) const PERIODS: &str =
    "This run did not save eligible order periods. The percent of reduced orders is unavailable.";
pub(crate) const REASONS: &str = "This run did not save late reasons by trial. Late days, percent of late days and affected lines by reason are unavailable.";
pub(crate) const CENTERS: &str = "This run did not save daily station details. Daily and monthly free hours, waiting hours, stops in open hours, open percentages, costs and average queue are unavailable.";
pub(crate) const PURCHASES: &str = "This run did not save daily purchases. Dated orders, deliveries, on time and late counts and percentages, purchase value, price difference and percent, average and total days late and the highest days late are unavailable.";
pub(crate) const SCRAP: &str = "This run did not save daily scrap. Scrapped value by date or site and its percentage of the estimate are unavailable.";
pub(crate) const COSTS: &str = "This run did not save daily job details. Lot size, run time, material, source and loss value by date or site and their percentages of the estimate are unavailable.";
pub(crate) const RELEASES: &str = "This run did not save sales releases. Overdue quantity, value, orders and their percentages, shipped quantity and lines, and sales breakdowns of overdue lines and shipped value are unavailable.";
pub(crate) const ITEMS: &str = "This run did not save item types and base units. Stock by item type, days of supply and quantities across items are unavailable.";
pub(crate) const RATES: &str = "This run did not save hourly rates. Costs of open, setup, run, standard, stop, free, waiting and loaded hours and lost cost are unavailable.";
pub(crate) const DEMAND: &str =
    "This run did not save demand from all pools. Days of supply are unavailable.";
pub(crate) const SHARED: &str =
    "This run did not save shared stops. Factory cost of stops during open hours is unavailable.";
pub(crate) const LIMIT: usize = 1_000_000;

pub(crate) fn warning(text: &str, cases: usize) -> String {
    format!("{text} The recording was incomplete for {cases} cases.")
}

type Item = (
    Uuid,
    Uuid,
    Option<&'static str>,
    Uuid,
    String,
    Option<String>,
);
type Demand = (i32, Uuid, Uuid, Decimal);
pub(crate) struct Facts {
    items: Option<Vec<Item>>,
    rates: Option<Vec<(Uuid, Decimal)>>,
    demand: Option<Vec<Demand>>,
}

fn places(
    data: &StartData,
    mut budget: Budget,
) -> Option<BTreeMap<(Uuid, Uuid), Option<&'static str>>> {
    let mut places = BTreeMap::new();
    let mut add = |item: &str, site: &str, group| {
        let key = (Uuid::parse_str(item).ok()?, Uuid::parse_str(site).ok()?);
        if let std::collections::btree_map::Entry::Vacant(slot) = places.entry(key) {
            budget.reserve(1, 512)?;
            slot.insert(group);
        }
        Some(())
    };
    for (node, group) in data.basis.item_types() {
        add(&node.item_id.0, &node.site_location_id.0, Some(group.key()))?;
    }
    for sale in &data.bases.first()?.opening.sales {
        add(&sale.node.item_id.0, &sale.node.site_location_id.0, None)?;
    }
    Some(places)
}

fn demand(data: &StartData, mut budget: Budget) -> Option<Vec<Demand>> {
    let mut rows = Vec::new();
    for (number, condition) in (1..).zip(&data.conditions) {
        for (node, qty) in condition.demand.totals() {
            budget.reserve(1, 128)?;
            rows.push((
                number,
                Uuid::parse_str(&node.item_id.0).ok()?,
                Uuid::parse_str(&node.site_location_id.0).ok()?,
                qty?,
            ));
        }
    }
    Some(rows)
}

#[cfg(feature = "test-util")]
tokio::task_local! {static DEMAND_LIMIT:usize;}

/// Runs a simulation with a smaller demand recording budget in this task.
#[cfg(feature = "test-util")]
pub async fn with_demand_limit<F: std::future::Future>(limit: usize, work: F) -> F::Output {
    DEMAND_LIMIT.scope(limit, work).await
}

pub(crate) async fn read(
    db: &mut PgConnection,
    data: &StartData,
    rates: &BTreeMap<mrp_core::ExtKey, cost_core::Rate>,
) -> Result<Facts, Error> {
    let mut items = None;
    if let Some(places) = places(data, Budget::new(LIMIT, 128 << 20, 1)) {
        let mut rows = Vec::with_capacity(places.len());
        let mut iter = places.into_iter();
        loop {
            let batch: Vec<_> = iter.by_ref().take(1000).collect();
            if batch.is_empty() {
                items = Some(rows);
                break;
            }
            let ids: Vec<_> = batch.iter().map(|((id, _), _)| *id).collect();
            let units: Vec<(Uuid,String,Option<String>)> = sqlx::query_as(
                "SELECT u.id,u.code,u.symbol FROM unnest($1::uuid[]) WITH ORDINALITY x(id,n)
                 JOIN item i ON i.id=x.id JOIN unit_of_measure u ON u.uom_type_id=i.uom_type_id AND u.base
                 WHERE octet_length(u.code)+coalesce(octet_length(u.symbol),0)<=192 ORDER BY x.n")
                .bind(ids)
                .fetch_all(&mut *db)
                .await?;
            if units.len() != batch.len() {
                break;
            }
            for (((item, site), group), (unit, code, symbol)) in batch.into_iter().zip(units) {
                rows.push((item, site, group, unit, code, symbol));
            }
        }
    }
    // Longer shifts change only calendars. All cases use the rates from CostInput.
    let mut budget = Budget::new(100_000, 16 << 20, 1);
    let rates = data
        .basis
        .center_ids()
        .map(|id| {
            budget.reserve(1, 128)?;
            let rate = rates.get(id)?;
            Some((
                Uuid::parse_str(&id.0).ok()?,
                rate.labor?.checked_add(rate.overhead?)?,
            ))
        })
        .collect();
    let limit = LIMIT;
    #[cfg(feature = "test-util")]
    let limit = DEMAND_LIMIT.try_with(|l| *l).unwrap_or(limit);
    Ok(Facts {
        items,
        rates,
        demand: demand(data, Budget::new(limit, 128 << 20, 1)),
    })
}

impl Facts {
    fn sources(&self) -> [(&'static str, bool, &'static str); 3] {
        [
            ("item_facts", self.items.is_some(), ITEMS),
            ("center_rates", self.rates.is_some(), RATES),
            ("demand", self.demand.is_some(), DEMAND),
        ]
    }
    pub(crate) fn warn(&self, warnings: &mut Vec<String>, cases: usize) {
        for (_, saved, text) in self.sources() {
            if !saved {
                warnings.push(warning(text, cases));
            }
        }
    }
    async fn shared(&self, db: &mut PgConnection, id: Uuid) -> Result<(), Error> {
        // Bounded binary batches. A label pair has at most 192 bytes.
        for batch in self.items.as_deref().unwrap_or_default().chunks(1000) {
            QueryBuilder::new(
                "INSERT INTO sim_item_fact(sim_run_id,item_id,site_location_id,item_type,
                    base_unit_id,base_unit_code,base_unit_symbol) ",
            )
            .push_values(batch, |mut b, (i, s, t, u, c, l)| {
                b.push_bind(id)
                    .push_bind(i)
                    .push_bind(s)
                    .push_bind(t)
                    .push_bind(u)
                    .push_bind(c)
                    .push_bind(l);
            })
            .build()
            .execute(&mut *db)
            .await?;
        }
        for batch in self.rates.as_deref().unwrap_or_default().chunks(1000) {
            QueryBuilder::new(
                "INSERT INTO sim_center_fact(sim_run_id,work_center_id,hourly_rate) ",
            )
            .push_values(batch, |mut b, (c, r)| {
                b.push_bind(id).push_bind(c).push_bind(r);
            })
            .build()
            .execute(&mut *db)
            .await?;
        }
        for batch in self.demand.as_deref().unwrap_or_default().chunks(1000) {
            QueryBuilder::new(
                "INSERT INTO sim_item_demand(sim_run_id,condition_number,item_id,site_location_id,demand_qty) ",
            )
            .push_values(batch, |mut b, (n, i, s, q)| {
                b.push_bind(id).push_bind(n).push_bind(i).push_bind(s).push_bind(q);
            })
            .build()
            .execute(&mut *db)
            .await?;
        }
        Ok(())
    }
    // Update the run only at commit. Progress and cancellation can pass the case writes.
    pub(crate) async fn mark_shared(&self, db: &mut PgConnection, id: Uuid) -> Result<(), Error> {
        let keys: Vec<_> = self
            .sources()
            .into_iter()
            .filter_map(|(k, s, _)| s.then_some(k))
            .collect();
        sqlx::query("UPDATE sim_run SET recorded_metric_facts=$2 WHERE id=$1 AND status='running'")
            .bind(id)
            .bind(keys)
            .execute(&mut *db)
            .await?;
        Ok(())
    }
    pub(crate) async fn write(
        &self,
        db: &mut PgConnection,
        id: Uuid,
        result: &SimulationResult,
        recorded: Recordings,
    ) -> Result<(), Error> {
        let (p, c) = result.cases[0].case.numbers();
        if (p, c) == (1, 1) {
            self.shared(db, id).await?;
        }
        if result.cases[0].outcome.is_err() {
            return Ok(());
        }
        let (p, c) = (i64::from(p), i64::from(c));
        let mut keys = Vec::new();
        let charts = &result.charts;
        if let Some(trials) = recorded.plans {
            let days = charts.item_stock.first().map_or(1, |row| row.seconds.len());
            let size = (50_000 / (days * trials.len())).clamp(1, 500);
            for (batch, rows) in charts.item_stock.chunks(size).enumerate() {
                QueryBuilder::new("INSERT INTO sim_plan_change ")
                    .push_values(rows.iter().enumerate(), |mut b, (i, row)| {
                        let start = (batch * size + i) * days;
                        let series = |field: usize| {
                            (start..start + days)
                                .flat_map(|d| trials.iter().map(move |t| t[d][field]))
                                .collect::<Vec<_>>()
                        };
                        b.push_bind(id)
                            .push_bind(p)
                            .push_bind(c)
                            .push_bind(&row.item_id.0)
                            .push_unseparated("::text::uuid")
                            .push_bind(&row.site_location_id.0)
                            .push_unseparated("::text::uuid")
                            .push_bind(row.first_day)
                            .push_bind(series(0))
                            .push_bind(series(1));
                    })
                    .build()
                    .execute(&mut *db)
                    .await?;
            }
            keys.push("plan_changes");
        }
        if let Some(trials) = recorded.supplies {
            for (trial, rows) in (1i32..).zip(trials) {
                let mut iter = rows.rows.into_iter().peekable();
                while iter.peek().is_some() {
                    QueryBuilder::new("INSERT INTO sim_item_supply_day ")
                        .push_values(iter.by_ref().take(500), |mut b, ((i, date, ty), v)| {
                            let row = &charts.item_stock[i];
                            b.push_bind(id)
                                .push_bind(p)
                                .push_bind(c)
                                .push_bind(&row.item_id.0)
                                .push_unseparated("::text::uuid")
                                .push_bind(&row.site_location_id.0)
                                .push_unseparated("::text::uuid")
                                .push_bind(date)
                                .push_bind(ty)
                                .push_bind(trial)
                                .push_bind(v.quantity)
                                .push_bind(row.standard_cost)
                                .push_bind(v.difference)
                                .push_bind(v.actual);
                        })
                        .build()
                        .execute(&mut *db)
                        .await?;
                }
            }
            keys.push("item_supplies");
        }
        if let Some(rows) = recorded.orders {
            let mut iter = rows.rows.into_iter().peekable();
            while let Some((_, values)) = iter.peek() {
                let size = (50_000 / values.len()).clamp(1, 500);
                QueryBuilder::new("INSERT INTO sim_item_order_day ")
                    .push_values(
                        iter.by_ref().take(size),
                        |mut b, ((i, date, ty), values)| {
                            let row = &charts.item_stock[i];
                            b.push_bind(id)
                                .push_bind(p)
                                .push_bind(c)
                                .push_bind(&row.item_id.0)
                                .push_unseparated("::text::uuid")
                                .push_bind(&row.site_location_id.0)
                                .push_unseparated("::text::uuid")
                                .push_bind(date)
                                .push_bind(ty)
                                .push_bind(values.iter().map(|v| v.orders).collect::<Vec<_>>())
                                .push_bind(values.iter().map(|v| v.quantity).collect::<Vec<_>>())
                                .push_bind(values.iter().map(|v| v.setup_s).collect::<Vec<_>>())
                                .push_bind(values.iter().map(|v| v.setup_cost).collect::<Vec<_>>())
                                .push_bind(values.iter().map(|v| v.reduced).collect::<Vec<_>>());
                        },
                    )
                    .build()
                    .execute(&mut *db)
                    .await?;
            }
            keys.push("item_orders");
        }
        if let Some(rows) = recorded.periods {
            for (trial, orders) in (1i32..).zip(rows.rows) {
                let mut iter = (1i32..).zip(orders).peekable();
                while iter.peek().is_some() {
                    QueryBuilder::new("INSERT INTO sim_order_period ")
                        .push_values(
                            iter.by_ref().take(1000),
                            |mut b, (number, (i, ty, first, last))| {
                                let row = &charts.item_stock[i];
                                b.push_bind(id)
                                    .push_bind(p)
                                    .push_bind(c)
                                    .push_bind(trial)
                                    .push_bind(number)
                                    .push_bind(&row.item_id.0)
                                    .push_unseparated("::text::uuid")
                                    .push_bind(&row.site_location_id.0)
                                    .push_unseparated("::text::uuid")
                                    .push_bind(ty)
                                    .push_bind(first)
                                    .push_bind(last);
                            },
                        )
                        .build()
                        .execute(&mut *db)
                        .await?;
                }
            }
            keys.push("order_periods");
        }
        if let Some(rows) = recorded.line_reasons {
            for batch in rows.rows.chunks(1000) {
                QueryBuilder::new("INSERT INTO sim_line_reason ")
                    .push_values(batch, |mut b, &(i, reason, trial, days)| {
                        b.push_bind(id)
                            .push_bind(p)
                            .push_bind(c)
                            .push_bind(&charts.lines[i].sales_order_line_id.0)
                            .push_unseparated("::text::uuid")
                            .push_bind(sqlx::types::Json(reason))
                            .push_unseparated("::jsonb #>> '{}'")
                            .push_bind(i64::from(trial))
                            .push_bind(i64::try_from(days).unwrap_or_else(|_| {
                                unreachable!("the counted days fit in bigint")
                            }));
                    })
                    .build()
                    .execute(&mut *db)
                    .await?;
            }
            keys.push("line_reasons");
        }
        if let Some(rows) = recorded.center_days {
            let mut centers = charts.centers.iter().enumerate().peekable();
            while let Some((_, first)) = centers.peek() {
                let size = (100_000 / first.run_seconds.len().max(1)).clamp(1, 128);
                let batch = centers.by_ref().take(size);
                QueryBuilder::new("INSERT INTO sim_center_detail ")
                    .push_values(batch, |mut b, (i, row)| {
                        let days = row.open_seconds.len();
                        let values = |get: fn(&sim_core::recording::CenterDay) -> u64| {
                            (i * days..(i + 1) * days)
                                .flat_map(|j| {
                                    rows.iter().map(move |trial| {
                                        i64::try_from(get(&trial[j])).unwrap_or_else(|_| {
                                            unreachable!("center seconds fit in bigint")
                                        })
                                    })
                                })
                                .collect::<Vec<_>>()
                        };
                        b.push_bind(id)
                            .push_bind(p)
                            .push_bind(c)
                            .push_bind(&row.work_center_id.0)
                            .push_unseparated("::text::uuid")
                            .push_bind(values(|d| d.gap))
                            .push_bind(values(|d| d.waiting))
                            .push_bind(values(|d| d.stopped))
                            .push_bind(values(|d| d.stopped_once));
                    })
                    .build()
                    .execute(&mut *db)
                    .await?;
            }
            keys.push("center_details");
        }
        if recorded.cost_days.is_some() || recorded.scrap_days.is_some() {
            let mut iter = charts.site_days.iter().enumerate().peekable();
            while let Some((_, first)) = iter.peek() {
                let trials = first.cause_scrap.len();
                QueryBuilder::new("INSERT INTO sim_site_cost_day ")
                    .push_values(
                        iter.by_ref().take((50_000 / trials).clamp(1, 500)),
                        |mut b, (i, row)| {
                            b.push_bind(id)
                                .push_bind(p)
                                .push_bind(c)
                                .push_bind(&row.site_location_id.0)
                                .push_unseparated("::text::uuid")
                                .push_bind(row.day);
                            let amounts = |k: usize| {
                                (0..trials)
                                    .map(|t| {
                                        let value = if k == 4 {
                                            recorded.scrap_days.as_ref().map(|rows| rows[t][i][0])
                                        } else {
                                            recorded
                                                .cost_days
                                                .as_ref()
                                                .map(|rows| rows[t][i][k.min(4)])
                                        };
                                        value.map(sim_core::result::round_stored)
                                    })
                                    .collect::<Vec<_>>()
                            };
                            for k in 0..6 {
                                b.push_bind(amounts(k));
                            }
                        },
                    )
                    .build()
                    .execute(&mut *db)
                    .await?;
            }
            if recorded.cost_days.is_some() {
                keys.push("job_reasons");
            }
            if recorded.scrap_days.is_some() {
                keys.push("scrap_days");
            }
        }
        if let Some(rows) = recorded.purchases {
            let mut iter = rows.rows.into_iter().peekable();
            while let Some((_, values)) = iter.peek() {
                let size = (50_000 / values.len()).clamp(1, 500);
                QueryBuilder::new("INSERT INTO sim_purchase_day ")
                    .push_values(
                        iter.by_ref().take(size),
                        |mut b, ((vendor, date), values)| {
                            let counts = |get: fn(&sim_core::charts::VendorValues) -> u32| {
                                values
                                    .iter()
                                    .map(|v| i64::from(get(&v.values)))
                                    .collect::<Vec<_>>()
                            };
                            b.push_bind(id)
                                .push_bind(p)
                                .push_bind(c)
                                .push_bind(&charts.vendors[vendor].vendor_id.0)
                                .push_unseparated("::text::uuid")
                                .push_bind(date)
                                .push_bind(counts(|v| v.orders))
                                .push_bind(counts(|v| v.deliveries))
                                .push_bind(counts(|v| v.on_time))
                                .push_bind(counts(|v| v.late_days))
                                .push_bind(values.iter().map(|v| v.highest).collect::<Vec<_>>())
                                .push_bind(
                                    values
                                        .iter()
                                        .map(|v| v.values.purchase_value)
                                        .collect::<Vec<_>>(),
                                )
                                .push_bind(
                                    values
                                        .iter()
                                        .map(|v| v.values.price_difference)
                                        .collect::<Vec<_>>(),
                                );
                        },
                    )
                    .build()
                    .execute(&mut *db)
                    .await?;
            }
            keys.push("purchase_days");
        }
        if let Some(rows) = recorded.sales_releases {
            write_releases(db, id, p, c, rows).await?;
            keys.push("sales_releases");
        }
        if let Some(rows) = recorded.shared_stops {
            let trials = rows.first().map_or(1, |r| r.2.len().max(1));
            for batch in rows.chunks((100_000 / trials).clamp(1, 1000)) {
                QueryBuilder::new("INSERT INTO sim_shared_stop ")
                    .push_values(batch, |mut b, (center, week, seconds)| {
                        let key = &result.charts.centers[*center].work_center_id.0;
                        b.push_bind(id)
                            .push_bind(p)
                            .push_bind(c)
                            .push_bind(key)
                            .push_unseparated("::text::uuid")
                            .push_bind(week)
                            .push_bind(seconds);
                    })
                    .build()
                    .execute(&mut *db)
                    .await?;
            }
            keys.push("shared_stops");
        }
        sqlx::query("INSERT INTO sim_case_recording VALUES($1,$2,$3,$4)")
            .bind(id)
            .bind(p)
            .bind(c)
            .bind(keys)
            .execute(db)
            .await?;
        Ok(())
    }
}

async fn write_releases(
    db: &mut PgConnection,
    id: Uuid,
    p: i64,
    c: i64,
    rows: sim_core::recording::Releases,
) -> Result<(), Error> {
    let mut owners = rows.owners.into_iter().peekable();
    while owners.peek().is_some() {
        QueryBuilder::new("INSERT INTO sim_sales_release_owner ")
            .push_values(owners.by_ref().take(1000), |mut b, (line, o)| {
                b.push_bind(id).push_bind(p).push_bind(c);
                for key in [line, o.order, o.customer, o.item, o.site] {
                    b.push_bind(key.0).push_unseparated("::text::uuid");
                }
                b.push_bind(o.cost);
            })
            .build()
            .execute(&mut *db)
            .await?;
    }
    let trials = rows
        .rows
        .values()
        .next()
        .map_or(1, |r| r.shipment_days.len());
    let mut releases = rows.rows.into_iter().peekable();
    let mut previous = None;
    let mut number = 0;
    while releases.peek().is_some() {
        QueryBuilder::new("INSERT INTO sim_sales_release ")
            .push_values(
                releases.by_ref().take((100_000 / trials).clamp(1, 1000)),
                |mut b, ((line, _), r)| {
                    if previous.as_ref() != Some(&line) {
                        number = 0;
                    }
                    number += 1;
                    b.push_bind(id)
                        .push_bind(p)
                        .push_bind(c)
                        .push_bind(line.0.clone())
                        .push_unseparated("::text::uuid")
                        .push_bind(number)
                        .push_bind(r.need_date)
                        .push_bind(r.quantity)
                        .push_bind(r.shipment_days)
                        .push_bind(r.overdue_until_days);
                    previous = Some(line);
                },
            )
            .build()
            .execute(&mut *db)
            .await?;
    }
    Ok(())
}
