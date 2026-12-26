use std::{collections::BTreeMap, fmt};

use axum::{
    extract::{FromRequest, Query, Request},
    http::Method,
};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, Visitor},
};
use serde_json::Value;

use super::{Error, invalid};
use crate::error::JsonBody;

// Keep repeated keys until we can report the offending parameter.
#[derive(Debug)]
pub(crate) struct Members(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for Members {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Object;
        impl<'de> Visitor<'de> for Object {
            type Value = Members;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Members, A::Error> {
                let mut pairs = Vec::new();
                while let Some(pair) = map.next_entry()? {
                    pairs.push(pair);
                }
                Ok(Members(pairs))
            }
        }
        deserializer.deserialize_map(Object)
    }
}

pub(super) async fn parameters(request: Request) -> Result<BTreeMap<String, Value>, Error> {
    if request.method() == Method::POST {
        if request.uri().query().is_some_and(|q| !q.is_empty()) {
            return Err(invalid("query"));
        }
        let JsonBody(Members(pairs)) = JsonBody::from_request(request, &()).await?;
        return unique(pairs);
    }
    let Query(pairs) = Query::<Vec<(String, String)>>::try_from_uri(request.uri())
        .map_err(|_| invalid("query"))?;
    unique(
        pairs
            .into_iter()
            .map(|(name, value)| query_pair(name, Value::String(value))),
    )
}

impl Members {
    pub(crate) fn filters(self) -> Result<BTreeMap<String, Value>, Error> {
        unique(
            self.0
                .into_iter()
                .map(|(name, value)| query_pair(name, value)),
        )
    }
}

// String filters use the GET spelling. JSON also allows typed scalars and lists.
fn query_pair(name: String, value: Value) -> (String, Value) {
    let value = match (name.as_str(), value) {
        (
            "run" | "sort" | "search" | "search_in" | "columns" | "limit" | "offset" | "group_by",
            value,
        ) => value,
        (_, Value::String(s)) if s.contains(',') => {
            Value::Array(s.split(',').map(query_value).collect())
        }
        (_, Value::String(s)) if s == "null" => Value::Null,
        (_, value) => value,
    };
    (name, value)
}

fn unique(
    pairs: impl IntoIterator<Item = (String, Value)>,
) -> Result<BTreeMap<String, Value>, Error> {
    let mut params = BTreeMap::new();
    for (name, value) in pairs {
        if params.insert(name.clone(), value).is_some() {
            return Err(invalid(&name));
        }
    }
    Ok(params)
}

fn query_value(s: &str) -> Value {
    if s == "null" {
        Value::Null
    } else {
        Value::String(s.into())
    }
}

pub(super) fn names(value: Option<Value>, name: &str) -> Result<Option<String>, Error> {
    match value {
        None => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(Value::Array(list)) if !list.is_empty() => {
            let parts = list
                .iter()
                .map(|v| {
                    v.as_str()
                        .filter(|s| !s.contains(','))
                        .ok_or_else(|| invalid(name))
                })
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Some(parts.join(",")))
        }
        _ => Err(invalid(name)),
    }
}
