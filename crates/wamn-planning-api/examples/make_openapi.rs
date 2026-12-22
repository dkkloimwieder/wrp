//! Write the Planning API document from a migrated database.

mod openapi;

use anyhow::Result;
use sqlx::{Connection, PgConnection};

#[tokio::main]
async fn main() -> Result<()> {
    let mut db = PgConnection::connect(&std::env::var("DATABASE_URL")?).await?;
    let text = openapi::build(&mut db).await?;
    let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docs/openapi.json");
    std::fs::write(path, text)?;
    Ok(())
}
