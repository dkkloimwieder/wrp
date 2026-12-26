//! The import without the service.

use std::error::Error;

use serde_json::{Map, Value, json};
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

// One batch for each gap between two wrong rows took minutes for a large file.
#[sqlx::test(migrations = "../../migrations")]
async fn alternating_wrong_rows_need_one_batch(pool: PgPool) -> Result<(), Box<dyn Error>> {
    // A sequence also counts the statements that the import rolls back.
    sqlx::raw_sql(
        "CREATE SEQUENCE batches;
         CREATE FUNCTION count_batch() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN PERFORM nextval('batches'); RETURN NULL; END $$;
         CREATE TRIGGER count_batch BEFORE INSERT ON unit_of_measure
             FOR EACH STATEMENT EXECUTE FUNCTION count_batch();",
    )
    .execute(&pool)
    .await?;
    let document = |bad_rate: Option<usize>| {
        let rows = (0..40).map(|row| {
            let uom_type = if row % 2 == 0 { "count" } else { "unknown" };
            let rate = i32::from(bad_rate != Some(row));
            json!({"code": format!("U{row}"), "name": "Unit", "uom_type": uom_type,
                   "conversion_rate": rate})
        });
        let types = json!([{"code": "count", "name": "Count"}]);
        let rows: Vec<_> = rows.collect();
        Map::from_iter([
            ("unit_of_measure_type".to_owned(), types),
            ("unit_of_measure".to_owned(), rows.into()),
        ])
    };
    let errors = apply(&pool, document(None))
        .await?
        .err()
        .unwrap_or_default();
    let rows: Vec<_> = errors.iter().map(|error| error.row).collect();
    assert_eq!(rows, (1..40).step_by(2).collect::<Vec<_>>());
    let batches: i64 = sqlx::query_scalar("SELECT last_value FROM batches WHERE is_called")
        .fetch_one(&pool)
        .await?;
    assert_eq!(batches, 1);

    // A failed batch still names the row in the document.
    let errors = apply(&pool, document(Some(26)))
        .await?
        .err()
        .unwrap_or_default();
    let found = errors.iter().filter(|error| error.row % 2 == 0);
    let found: Vec<_> = found.map(|error| (error.row, &*error.field)).collect();
    assert_eq!(found, [(26, "conversion_rate")]);
    Ok(())
}
