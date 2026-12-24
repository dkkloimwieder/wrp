//! The wamn-sim command and its settings files.

use anyhow::{Context, Result};
use sqlx::{ConnectOptions, PgPool};
use uuid::Uuid;

pub fn url(pool: &PgPool) -> String {
    pool.connect_options().to_url_lossy().to_string()
}

/// A file with settings that disappears at the end of the test.
pub struct File(std::path::PathBuf);

impl File {
    pub fn new(text: &str) -> Result<Self> {
        let path = std::env::temp_dir().join(format!("wamn-sim-{}.json", Uuid::now_v7()));
        std::fs::write(&path, text)?;
        Ok(Self(path))
    }

    pub fn path(&self) -> Result<&str> {
        self.0.to_str().context("path")
    }
}

impl Drop for File {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
