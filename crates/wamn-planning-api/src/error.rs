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
            "unsupported_media_type",
            format!("Use {expected}."),
        ));
    }
    Bytes::from_request(request, state).await.map_err(|error| {
        if error.status() == StatusCode::PAYLOAD_TOO_LARGE {
            Error::new(
                error.status(),
                "payload_too_large",
                "The request body is too large.",
            )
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

#[derive(Debug)]
enum ErrorType {
    Request,
    Rows(Vec<RowError>),
    Database(Arc<sqlx::Error>),
}

#[derive(Debug)]
pub(crate) struct Error {
    status: StatusCode,
    code: &'static str,
    message: String,
    reason: ErrorType,
    _backtrace: Backtrace,
}

impl Error {
    pub(crate) fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            reason: ErrorType::Request,
            _backtrace: Backtrace::capture(),
        }
    }
    pub(crate) fn bad_request() -> Self {
        Self::new(
            StatusCode::BAD_REQUEST,
            "bad_request",
            "Invalid request body.",
        )
    }
    pub(crate) fn internal() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "internal_error",
            "The request failed inside the service.",
        )
    }
    pub(crate) fn rows(errors: Vec<RowError>) -> Self {
        Self {
            reason: ErrorType::Rows(errors),
            ..Self::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "invalid_data",
                "Check the import rows.",
            )
        }
    }
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        if matches!(
            error.as_database_error().and_then(|e| e.code()).as_deref(),
            Some("40P01" | "40001")
        ) {
            return Self::new(
                StatusCode::CONFLICT,
                "transaction_conflict",
                "Another transaction conflicted with this one. Send the request again.",
            );
        }
        Self {
            reason: ErrorType::Database(Arc::new(error)),
            ..Self::internal()
        }
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        let mut body = json!({"code":self.code,"message":self.message});
        if let ErrorType::Rows(errors) = &self.reason {
            body["errors"] = json!(errors);
        }
        let mut response = (self.status, Json(body)).into_response();
        if let ErrorType::Database(error) = self.reason {
            response.extensions_mut().insert(error);
        }
        response
    }
}
