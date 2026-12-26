//! The import without the service.

use std::error::Error;

use serde_json::{Map, Value};
use sqlx::PgPool;
use wamn_import::apply;

// Without the feature arbitrary_precision, the reader of JSON rounds this number.
#[sqlx::test(migrations = "../../migrations")]
async fn a_number_keeps_all_its_digits(pool: PgPool) -> Result<(), Box<dyn Error>> {
    let document: Map<String, Value> = serde_json::from_str(
        r#"{
            "unit_of_measure_type": [{"code": "count", "name": "Count"}],
            "unit_of_measure": [{"code": "LOT", "name": "Lot", "uom_type": "count",
                                 "conversion_rate": 123456789012.345678}]
        }"#,
    )?;
    let counts = apply(&pool, document).await?;
    assert_eq!(counts.map_err(|errors| format!("{errors:?}"))?.len(), 2);
    let rate: String =
        sqlx::query_scalar("SELECT conversion_rate::text FROM unit_of_measure WHERE code = 'LOT'")
            .fetch_one(&pool)
            .await?;
    assert_eq!(rate, "123456789012.345678");
    Ok(())
}
