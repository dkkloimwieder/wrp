use anyhow::Context;
use sqlx::PgPool;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
};

/// The HTTP status, media type and response text.
pub struct Response {
    /// HTTP status code.
    pub status: u16,
    /// Value of the Content-Type header.
    pub content_type: String,
    /// Complete response body.
    pub body: String,
}

/// Sends one request to a local server and reads the complete response.
pub async fn request(
    pool: &PgPool,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
) -> anyhow::Result<Response> {
    request_with_router(
        wamn_planning_api::router(pool.clone()),
        method,
        path,
        content_type,
        body,
    )
    .await
}

/// Sends a request to the supplied router.
pub async fn request_with_router(
    router: axum::Router,
    method: &str,
    path: &str,
    content_type: &str,
    body: &[u8],
) -> anyhow::Result<Response> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let router = router.layer(axum::middleware::map_response(
        async |response: axum::response::Response| {
            if response.status() == 500 {
                let reason = response
                    .extensions()
                    .get::<std::sync::Arc<dyn std::error::Error + Send + Sync>>();
                assert!(reason.is_some(), "Missing reason for the server log");
            }
            response
        },
    ));
    let server = tokio::spawn(async move { axum::serve(listener, router).await });
    let mut stream = TcpStream::connect(address).await?;
    let media = if content_type.is_empty() {
        String::new()
    } else {
        format!("Content-Type: {content_type}\r\n")
    };
    let headers = format!(
        "{method} {path} HTTP/1.0\r\nHost: localhost\r\n{media}Content-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(headers.as_bytes()).await?;
    stream.write_all(body).await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    server.abort();
    let (headers, body) = response
        .split_once("\r\n\r\n")
        .context("Missing HTTP body")?;
    let status = headers
        .split_whitespace()
        .nth(1)
        .context("Missing HTTP status")?
        .parse()?;
    let content_type = headers
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(key, _)| key.eq_ignore_ascii_case("content-type"))
        .map_or("", |(_, value)| value.trim());
    Ok(Response {
        status,
        content_type: content_type.into(),
        body: body.into(),
    })
}
