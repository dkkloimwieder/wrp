use std::{backtrace::Backtrace, sync::Arc};

use axum::{
    Json,
    body::Bytes,
    extract::{FromRequest, Request},
    http::{StatusCode, header},
    response::{IntoResponse, Response},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::json;

#[derive(Debug)]
pub(crate) struct JsonBody<T>(pub(crate) T);

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for JsonBody<T> {
    type Rejection = Error;

    async fn from_request(request: Request, state: &S) -> Result<Self, Error> {
        let bytes = body(request, state, "application/json").await?;
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return Err(Error::bad_request());
        }
        // Skip escaped backslashes so a literal \\u0000 stays valid.
        let mut input = bytes.iter();
        while let Some(&byte) = input.next() {
            if byte == b'\\' && input.next() == Some(&b'u') && input.as_slice().starts_with(b"0000")
            {
                return Err(Error::bad_request());
            }
        }
        serde_json::from_slice(&bytes)
            .map(Self)
            .map_err(|_| Error::bad_request())
    }
}

pub(crate) async fn body<S: Send + Sync>(
    request: Request,
    state: &S,
    expected: &str,
) -> Result<Bytes, Error> {
    let media = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|h| h.to_str().ok())
        .and_then(|s| s.split(';').next());
    if !media.is_some_and(|s| s.trim().eq_ignore_ascii_case(expected)) {
        return Err(Error::new(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            format!("Use {expected}."),
        ));
    }
    Bytes::from_request(request, state).await.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Error::new(error.status(), "The request body is too large.")
        } else {
            Error::bad_request()
        }
    })
}

#[derive(Debug, Serialize)]
pub(crate) struct RowError {
    pub(crate) table: String,
    pub(crate) row: usize,
    pub(crate) field: String,
    pub(crate) message: String,
}

// A catalog without any cost data can have one error for each item.
const COST_ERRORS: usize = 500;

#[derive(Debug)]
enum ErrorType {
    Request,
    // More members of the answer.
    Details(serde_json::Value),
    Costs(Vec<wamn_mrp::CostFault>),
    Rows(Vec<RowError>),
    Internal(Arc<dyn std::error::Error + Send + Sync>),
}

#[derive(Debug)]
pub(crate) struct Error {
    status: StatusCode,
    message: String,
    reason: ErrorType,
    _backtrace: Backtrace,
}

impl Error {
    pub(crate) fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
            reason: ErrorType::Request,
            _backtrace: Backtrace::capture(),
        }
    }
    pub(crate) fn bad_request() -> Self {
        Self::new(StatusCode::BAD_REQUEST, "Invalid request body.")
    }
    pub(crate) fn from_source(reason: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Self {
        let reason = reason.into();
        let mut source: Option<&(dyn std::error::Error + 'static)> = Some(reason.as_ref());
        while let Some(error) = source {
            // A deadlock, a serialization failure or the end of the wait for a lock.
            if matches!(
                error
                    .downcast_ref::<sqlx::Error>()
                    .and_then(sqlx::Error::as_database_error)
                    .and_then(|e| e.code())
                    .as_deref(),
                Some("40P01" | "40001" | "55P03")
            ) {
                return Self::new(
                    StatusCode::CONFLICT,
                    "Another transaction conflicted with this one. Send the request again.",
                );
            }
            source = error.source();
        }
        Self {
            reason: ErrorType::Internal(Arc::from(reason)),
            ..Self::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "The request failed inside the service.",
            )
        }
    }
    pub(crate) fn body(&self) -> serde_json::Value {
        json!({"code":code(self.status),"message":self.message})
    }

    /// Adds the members of a JSON object to the answer.
    pub(crate) fn with_details(
        status: StatusCode,
        message: impl Into<String>,
        details: serde_json::Value,
    ) -> Self {
        Self {
            reason: ErrorType::Details(details),
            ..Self::new(status, message)
        }
    }

    /// Reports the invalid fields of one record. The message repeats the first one.
    pub(crate) fn record(errors: Vec<RowError>) -> Self {
        let message = errors.first().map_or_else(String::new, |e| {
            if e.message.starts_with(char::is_lowercase) {
                format!("{} {}", e.field, e.message)
            } else {
                format!("{}: {}", e.field, e.message)
            }
        });
        Self {
            reason: ErrorType::Rows(errors),
            ..Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
        }
    }

    /// Reports all problems of the cost data. The answer lists the first ones.
    pub(crate) fn costs(faults: Vec<wamn_mrp::CostFault>) -> Self {
        let count = faults.len();
        let noun = if count == 1 { "error" } else { "errors" };
        let message = format!("The estimated cost has {count} {noun}.");
        Self {
            reason: ErrorType::Costs(faults),
            ..Self::new(StatusCode::UNPROCESSABLE_ENTITY, message)
        }
    }

    pub(crate) fn rows(errors: Vec<RowError>) -> Self {
        Self {
            reason: ErrorType::Rows(errors),
            ..Self::new(StatusCode::UNPROCESSABLE_ENTITY, "Check the import rows.")
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::from_source(error)
    }
}

pub(crate) fn code(status: StatusCode) -> &'static str {
    match status {
        StatusCode::BAD_REQUEST => "bad_request",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::METHOD_NOT_ALLOWED => "method_not_allowed",
        StatusCode::CONFLICT => "conflict",
        StatusCode::PAYLOAD_TOO_LARGE => "payload_too_large",
        StatusCode::UNSUPPORTED_MEDIA_TYPE => "unsupported_media_type",
        StatusCode::UNPROCESSABLE_ENTITY => "invalid_data",
        StatusCode::INTERNAL_SERVER_ERROR => "internal_error",
        status => unreachable!("No error code for {status}"),
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut body = self.body();
        match &self.reason {
            ErrorType::Details(details) => {
                for (name, value) in details.as_object().into_iter().flatten() {
                    body[name] = value.clone();
                }
            }
            ErrorType::Rows(errors) => body["errors"] = json!(errors),
            ErrorType::Costs(faults) => {
                body["errors"] = json!(faults[..faults.len().min(COST_ERRORS)]);
                body["errors_total"] = json!(faults.len());
            }
            ErrorType::Request | ErrorType::Internal(_) => {}
        }
        let mut response = (self.status, Json(body)).into_response();
        if let ErrorType::Internal(error) = self.reason {
            response.extensions_mut().insert(error);
        }
        response
    }
}
