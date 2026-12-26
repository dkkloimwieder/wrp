use std::{collections::BTreeSet, error::Error as _};

use axum::{Json, extract::State, http::StatusCode};
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use sqlx::{
    PgPool,
    postgres::{PgDatabaseError, PgSeverity},
};
use uuid::Uuid;
use wamn_mrp::{RefusalReason, UndoResult, Undone};

use super::{Error, JsonBody, Response, action, conversion, invalid};
use crate::read::{Members, OrderTable, order_ids};

const MAX_ORDERS: usize = 1000;

#[derive(Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub(crate) enum Selection {
    Ids {
        ids: Vec<String>,
    },
    Filter {
        #[serde(default, deserialize_with = "optional_id")]
        run: Option<Uuid>,
        filters: Members,
        #[serde(default = "default_limit")]
        limit: usize,
        #[serde(default, deserialize_with = "optional_id")]
        after: Option<Uuid>,
    },
}

fn default_limit() -> usize {
    MAX_ORDERS
}

// An omitted key is optional. An explicit null must not widen the selection.
fn optional_id<'de, D: Deserializer<'de>>(input: D) -> Result<Option<Uuid>, D::Error> {
    Uuid::parse_str(&String::deserialize(input)?)
        .map(Some)
        .map_err(serde::de::Error::custom)
}

impl Selection {
    async fn resolve(
        self,
        pool: &PgPool,
        table: OrderTable,
    ) -> Result<(Vec<Uuid>, Option<usize>), Error> {
        match self {
            Self::Ids { ids } => {
                if ids.is_empty() {
                    return Err(Error::bad_request());
                }
                let mut unique = BTreeSet::new();
                for id in ids {
                    unique.insert(Uuid::parse_str(&id).map_err(|_| Error::bad_request())?);
                    if unique.len() > MAX_ORDERS {
                        return Err(invalid("Send at most 1,000 distinct order IDs."));
                    }
                }
                Ok((unique.into_iter().collect(), None))
            }
            Self::Filter {
                run,
                filters,
                limit,
                after,
            } => {
                if !(1..=MAX_ORDERS).contains(&limit) {
                    return Err(Error::bad_request());
                }
                let (ids, remaining) = order_ids(pool, table, run, filters, after, limit).await?;
                Ok((ids, Some(remaining)))
            }
        }
    }
}

pub(crate) async fn firm(
    State(pool): State<PgPool>,
    JsonBody(input): JsonBody<Selection>,
) -> Response {
    action(process(pool, input, OrderTable::Planned)).await
}

pub(crate) async fn convert(
    State(pool): State<PgPool>,
    JsonBody(input): JsonBody<Selection>,
) -> Response {
    action(process(pool, input, OrderTable::Firm)).await
}

pub(crate) async fn unfirm(
    State(pool): State<PgPool>,
    JsonBody(input): JsonBody<Selection>,
) -> Response {
    action(async move {
        let (ids, remaining) = input.resolve(&pool, OrderTable::Firm).await?;
        let results = wamn_mrp::unfirm_planned_orders(&pool, &ids).await?;
        Ok::<_, Error>(Json(undone(&ids, remaining, &results)))
    })
    .await
}

/// Reports a part that one transaction changed. Each refusal has a reason for programs.
fn undone(ids: &[Uuid], remaining: Option<usize>, results: &[Undone]) -> Value {
    let mut done = 0;
    let mut already_done = 0;
    let mut failures = Vec::new();
    for Undone {
        firm_planned_order_id: id,
        result,
    } in results
    {
        match result {
            UndoResult::Done => done += 1,
            UndoResult::AlreadyDone => already_done += 1,
            UndoResult::Refused(refusal) => {
                let status = match refusal.reason {
                    RefusalReason::Unknown => StatusCode::NOT_FOUND,
                    RefusalReason::Converted => StatusCode::CONFLICT,
                };
                let mut failure = Error::new(status, refusal.message.as_str()).body();
                failure["id"] = json!(id.to_string());
                failure["reason"] = json!(refusal.reason.name());
                failures.push(failure);
            }
        }
    }
    part(ids, remaining, done, already_done, &failures)
}

/// The fields that each answer about a part of a selection has.
fn part(
    ids: &[Uuid],
    remaining: Option<usize>,
    done: usize,
    already_done: usize,
    failures: &[Value],
) -> Value {
    let next = if remaining.is_some_and(|n| n > 0) {
        ids.last().map(Uuid::to_string)
    } else {
        None
    };
    let mut body = json!({
        "selected":ids.len(), "done":done, "already_done":already_done,
        "failed":failures.len(), "failures":failures, "next_after":next
    });
    if let Some(remaining) = remaining {
        body["remaining"] = json!(remaining);
    }
    body
}

async fn process(pool: PgPool, input: Selection, table: OrderTable) -> Response {
    let (ids, remaining) = input.resolve(&pool, table).await?;
    let mut done = 0;
    let mut already_done = 0;
    let mut failures = Vec::new();
    let mut orders = Vec::new();
    let mut warnings = Vec::new();
    for &id in &ids {
        let result = match table {
            OrderTable::Planned => wamn_mrp::firm_planned_order(&pool, id)
                .await
                .map(|order| order.created),
            OrderTable::Firm => {
                wamn_mrp::convert_firm_planned_order(&pool, id)
                    .await
                    .map(|order| {
                        orders.push(json!({
                            "id":id.to_string(), "order_type":order.order_type,
                            "order_id":order.order_id.to_string(), "created":order.created
                        }));
                        if order.availability_change.is_some()
                            || !order.fallback_assignments.is_empty()
                        {
                            let mut warning = conversion(&order);
                            warning["id"] = json!(id.to_string());
                            warnings.push(warning);
                        }
                        order.created
                    })
            }
        };
        match result {
            Ok(true) => done += 1,
            Ok(false) => already_done += 1,
            Err(error) if connection_failed(&error) => return Err(error.into()),
            Err(error) => {
                let mut failure = Error::from(error).body();
                failure["id"] = json!(id.to_string());
                failures.push(failure);
            }
        }
    }
    let mut body = part(&ids, remaining, done, already_done, &failures);
    if matches!(table, OrderTable::Firm) {
        body["orders"] = json!(orders);
        body["warnings"] = json!(warnings);
    }
    Ok(Json(body))
}

fn connection_failed(error: &wamn_mrp::Error) -> bool {
    let Some(source) = error.source().and_then(|e| e.downcast_ref::<sqlx::Error>()) else {
        return false;
    };
    match source {
        sqlx::Error::Database(db) => db.try_downcast_ref::<PgDatabaseError>().is_some_and(|pg| {
            pg.code().starts_with("08")
                || matches!(pg.severity(), PgSeverity::Fatal | PgSeverity::Panic)
        }),
        sqlx::Error::Configuration(_)
        | sqlx::Error::Io(_)
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::WorkerCrashed
        | sqlx::Error::BeginFailed => true,
        _ => false,
    }
}
