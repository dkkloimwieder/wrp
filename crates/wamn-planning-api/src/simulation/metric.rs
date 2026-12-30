//! List and read of the metrics of a simulation.
//!
//! This module only reads the text of a request. The registry of `wamn-sim`
//! has the metrics, their rules and their values.

use std::{
    collections::{BTreeMap, BTreeSet},
    str::FromStr,
};

use axum::{
    Json,
    extract::{Path, Query, State, rejection::PathRejection},
    http::Uri,
};
use chrono::{Datelike, NaiveDate};
use rust_decimal::Decimal;
use sqlx::PgPool;
use uuid::Uuid;
use wamn_sim::metric::{
    ClassLimits, DEFAULT_METRIC_LIMIT, DifferenceType, Dimension, DistributionAnswer,
    DistributionForm, DistributionRequest, LateClass, MAX_CLASSES, MAX_METRIC_LIMIT, MIN_CLASSES,
    MetricAnswer, MetricFilters, MetricList, MetricRequest,
};

use super::{invalid, run_id};
use crate::error::Error;

/// Reads the parameters of a request. Each one can occur once.
fn parameters(uri: &Uri) -> Result<BTreeMap<String, String>, Error> {
    let Query(pairs) =
        Query::<Vec<(String, String)>>::try_from_uri(uri).map_err(|_| invalid("query"))?;
    let mut found = BTreeMap::new();
    for (name, value) in pairs {
        if found.contains_key(&name) {
            return Err(invalid(&name));
        }
        found.insert(name, value);
    }
    Ok(found)
}

// Reads a list with commas. An empty entry is an error.
fn words(name: &str, text: &str) -> Result<Vec<String>, Error> {
    let words = text.split(',').map(|word| match word {
        "" => Err(invalid(name)),
        word => Ok(word.to_owned()),
    });
    words.collect()
}

fn values<T: Ord>(
    name: &str,
    text: &str,
    read: impl Fn(&str) -> Option<T>,
) -> Result<BTreeSet<T>, Error> {
    let values = text.split(',').map(|word| read(word).ok_or(()));
    values.collect::<Result<_, _>>().map_err(|()| invalid(name))
}

// Digits only, because the parser of Rust also accepts a plus sign.
fn number(text: &str) -> Option<u32> {
    let digits = text.bytes().all(|byte| byte.is_ascii_digit());
    text.parse().ok().filter(|_| digits)
}

// The parser also accepts 2026-1-5 and years that PostgreSQL cannot store. The dates
// of the settings have the same limits.
fn date(text: &str) -> Option<NaiveDate> {
    let date = NaiveDate::from_str(text).ok()?;
    ((1..=9999).contains(&date.year()) && date.to_string() == text).then_some(date)
}

// Digits with a minus sign and one point, because the parser also accepts 1_000 and +5.
fn decimal(text: &str) -> Option<Decimal> {
    let plain = |byte: u8| byte.is_ascii_digit() || matches!(byte, b'-' | b'.');
    text.parse().ok().filter(|_| text.bytes().all(plain))
}

// Numbers with commas. The word open at an end adds a class without a limit there.
fn limits(text: &str) -> Option<ClassLimits> {
    let mut words: Vec<_> = text.split(',').collect();
    let open_start = words.first() == Some(&"open");
    if open_start {
        words.remove(0);
    }
    let open_end = words.last() == Some(&"open");
    if open_end {
        words.pop();
    }
    let numbers = words.into_iter().map(decimal).collect::<Option<_>>()?;
    ClassLimits::new(numbers, open_start, open_end)
}

// The number of the policy or the condition that is the base.
fn base(name: &str, text: &str) -> Result<Option<u32>, Error> {
    let number = number(text).filter(|number| *number > 0);
    number.map(Some).ok_or_else(|| invalid(name))
}

fn read_filter(filters: &mut MetricFilters, name: &str, text: &str) -> Result<(), Error> {
    let mut dimensions = Dimension::ALL.into_iter();
    let dimension = dimensions.find(|row| row.filters().contains(&name));
    let dimension = dimension.ok_or_else(|| invalid(name))?;
    let numbers = || values(name, text, |word| number(word).filter(|n| *n > 0));
    match dimension {
        Dimension::Policy => filters.policy = Some(numbers()?),
        Dimension::Condition => filters.condition = Some(numbers()?),
        Dimension::Trial => filters.trial = Some(numbers()?),
        Dimension::Reason | Dimension::OrderType => {
            let set = Some(values(name, text, |word| {
                dimension
                    .activity_classes()
                    .contains(&word)
                    .then(|| word.to_owned())
            })?);
            if dimension == Dimension::Reason {
                filters.reason = set;
            } else {
                filters.order_type = set;
            }
        }
        Dimension::ItemType => {
            filters.item_type = Some(values(name, text, |word| {
                matches!(word, "finished" | "assembly" | "purchased").then(|| word.to_owned())
            })?)
        }
        Dimension::LateClass => {
            filters.late_class = Some(values(name, text, LateClass::from_key)?);
        }
        Dimension::Day | Dimension::Week | Dimension::Month => {
            let dates = if dimension == Dimension::Day {
                &mut filters.day
            } else if dimension == Dimension::Month {
                &mut filters.month
            } else {
                &mut filters.week
            };
            let limit = || date(text).ok_or_else(|| invalid(name));
            let names = dimension.filters();
            if name == names[1] {
                dates.from = Some(limit()?);
            } else if name == names[2] {
                dates.to = Some(limit()?);
            } else {
                dates.list = Some(values(name, text, date)?);
            }
        }
        _ => {
            let ids = values(name, text, |word| Uuid::try_parse(word).ok())?;
            filters.ids.insert(dimension, ids);
        }
    }
    Ok(())
}

fn request(uri: &Uri) -> Result<MetricRequest, Error> {
    let mut request = MetricRequest {
        limit: DEFAULT_METRIC_LIMIT,
        ..MetricRequest::default()
    };
    for (name, text) in parameters(uri)? {
        match name.as_str() {
            "unit" => request.units = words(&name, &text)?,
            "metric" => request.metrics = words(&name, &text)?,
            "by" => request.by = words(&name, &text)?,
            "stat" => request.statistics = Some(words(&name, &text)?),
            "sort" => request.sort = words(&name, &text)?,
            "limit" => {
                let limit = number(&text).filter(|limit| (1..=MAX_METRIC_LIMIT).contains(limit));
                request.limit = limit.ok_or_else(|| invalid(&name))?;
            }
            "base_policy" => request.base_policy = base(&name, &text)?,
            "base_condition" => request.base_condition = base(&name, &text)?,
            "difference" => {
                let difference = DifferenceType::from_key(&text);
                request.difference = Some(difference.ok_or_else(|| invalid(&name))?);
            }
            "offset" => request.offset = number(&text).ok_or_else(|| invalid(&name))?,
            _ => read_filter(&mut request.filters, &name, &text)?,
        }
    }
    Ok(request)
}

fn distribution_request(uri: &Uri) -> Result<DistributionRequest, Error> {
    let mut request = DistributionRequest::default();
    for (name, text) in parameters(uri)? {
        let wrong = || invalid(&name);
        match name.as_str() {
            "unit" if !text.is_empty() && !text.contains(',') => request.unit = Some(text),
            "metric" => request.metric.clone_from(&text),
            "count_by" => request.count_by = words(&name, &text)?,
            "by" => request.by = words(&name, &text)?,
            "base_policy" => request.base_policy = base(&name, &text)?,
            "base_condition" => request.base_condition = base(&name, &text)?,
            "form" => {
                request.form = Some(DistributionForm::from_key(&text).ok_or_else(wrong)?);
            }
            "classes" => {
                let classes = number(&text).filter(|n| (MIN_CLASSES..=MAX_CLASSES).contains(n));
                request.classes = Some(classes.ok_or_else(wrong)?);
            }
            "limits" => request.limits = Some(limits(&text).ok_or_else(wrong)?),
            "target" => request.target = Some(decimal(&text).ok_or_else(wrong)?),
            _ => read_filter(&mut request.filters, &name, &text)?,
        }
    }
    Ok(request)
}

pub(crate) async fn list(State(pool): State<PgPool>, uri: Uri) -> Result<Json<MetricList>, Error> {
    let mut run = None;
    let mut units = false;
    for (name, text) in parameters(&uri)? {
        if name == "units" {
            units = text.parse().map_err(|_| invalid(&name))?;
            continue;
        }
        if name != "run" {
            return Err(invalid(&name));
        }
        run = Some(Uuid::try_parse(&text).map_err(|_| invalid(&name))?);
    }
    if units {
        return Ok(Json(wamn_sim::metric::list_units(&pool, run).await?));
    }
    Ok(Json(wamn_sim::metric::list_metrics(&pool, run).await?))
}

pub(crate) async fn read(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Json<MetricAnswer>, Error> {
    let id = run_id(path)?;
    let request = request(&uri)?;
    Ok(Json(
        wamn_sim::metric::read_metrics(&pool, id, &request).await?,
    ))
}

pub(crate) async fn distribution(
    State(pool): State<PgPool>,
    path: Result<Path<String>, PathRejection>,
    uri: Uri,
) -> Result<Json<DistributionAnswer>, Error> {
    let id = run_id(path)?;
    let request = distribution_request(&uri)?;
    Ok(Json(
        wamn_sim::metric::read_distribution(&pool, id, &request).await?,
    ))
}
