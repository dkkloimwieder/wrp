//! Requests to the simulation, in this process or to the program of the service.

use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use serde_json::Value;
use sqlx::{ConnectOptions, PgPool};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::{sleep, timeout},
};
use uuid::Uuid;
use wamn_sim::{RunStatus, read_record};

use super::common;

pub const RUN: &str = "/api/simulation/run";

pub async fn call(
    pool: &PgPool,
    method: &str,
    path: &str,
    body: &Value,
    status: u16,
) -> Result<Value> {
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let media = "application/json";
    let reply = common::request(pool, method, path, media, body.as_bytes()).await?;
    assert_eq!(reply.status, status, "{method} {path} {}", reply.body);
    assert_eq!(reply.content_type, media);
    Ok(serde_json::from_str(&reply.body)?)
}

pub async fn get(pool: &PgPool, path: &str) -> Result<Value> {
    call(pool, "GET", path, &Value::Null, 200).await
}

pub async fn wait_for_end(pool: &PgPool, id: Uuid) -> Result<RunStatus> {
    timeout(Duration::from_secs(60), async {
        loop {
            let status = read_record(pool, id).await?.status;
            if status != RunStatus::Running {
                return Ok(status);
            }
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await?
}

/// Starts the program on a free port and returns its address.
pub fn service(pool: &PgPool) -> Result<(Child, String)> {
    let mut service = Command::new(env!("CARGO_BIN_EXE_wamn-planning-api"))
        .args(["--listen", "127.0.0.1:0"])
        .env(
            "DATABASE_URL",
            pool.connect_options().to_url_lossy().as_str(),
        )
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // The service prints its address after the check for lost runs.
    let mut line = String::new();
    let stdout = service.stdout.take().context("stdout")?;
    BufReader::new(stdout).read_line(&mut line)?;
    let Some(address) = line.trim().strip_prefix("Listening on http://") else {
        bail!("{line} {}", stop(service)?);
    };
    Ok((service, address.to_owned()))
}

/// Stops the program and returns its log.
pub fn stop(mut service: Child) -> Result<String> {
    service.kill()?;
    Ok(String::from_utf8(service.wait_with_output()?.stderr)?)
}

/// Starts a run in a program at this address and returns its ID.
pub async fn post(address: &str, settings: &Value) -> Result<Uuid> {
    let body = settings.to_string();
    let mut stream = TcpStream::connect(address).await?;
    let request = format!(
        "POST {RUN} HTTP/1.1\r\nhost: {address}\r\ncontent-type: application/json\r\n\
         content-length: {}\r\nconnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await?;
    let mut reply = String::new();
    stream.read_to_string(&mut reply).await?;
    ensure!(reply.starts_with("HTTP/1.1 202"), "{reply}");
    let (_, body) = reply.split_once("\r\n\r\n").context("body")?;
    let started: Value = serde_json::from_str(body)?;
    Ok(started["run_id"].as_str().context("run_id")?.parse()?)
}
