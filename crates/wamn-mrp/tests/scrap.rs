//! Scrapped units of work orders (part 2 of short production).

mod common;

use common::Fixture;
use rust_decimal::Decimal;
use sqlx::PgPool;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn dec(text: &str) -> Decimal {
    Decimal::from_str_exact(text).unwrap_or_default()
}

fn violated<T: std::fmt::Debug>(result: Result<T, sqlx::Error>, constraint: &str) {
    let name = result.as_ref().err().and_then(|e| {
        let error = e.as_database_error()?;
        error.constraint().map(str::to_owned)
    });
    assert_eq!(name.as_deref(), Some(constraint), "{result:?}");
}

#[sqlx::test(migrations = "../../migrations")]
async fn the_order_quantity_never_exceeds_the_units_left(pool: PgPool) -> TestResult {
    let f = Fixture::new(pool.clone()).await?;
    let pump = f.item("pump").await?;
    let job = f.work_order("WO", pump, 95, 0, 0, 4).await?;
    let stored: (Decimal, Decimal) = sqlx::query_as(
        "SELECT w.scrapped_quantity, o.scrapped_quantity
         FROM work_order w JOIN work_order_operation o ON o.work_order_id = w.id",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(stored, (Decimal::ZERO, Decimal::ZERO));
    let set = |start: i32, quantity: i32, scrapped: i32| {
        sqlx::query(
            "UPDATE work_order SET start_qty = $2, quantity = $3, scrapped_quantity = $4
             WHERE id = $1",
        )
        .bind(job.id)
        .bind(start)
        .bind(quantity)
        .bind(scrapped)
        .execute(&pool)
    };
    set(100, 95, 5).await?;
    violated(set(100, 95, 6).await, "work_order_units_left_check");
    set(100, 92, 8).await?;
    set(100, 0, 100).await?;
    violated(set(100, 0, -1).await, "work_order_scrapped_quantity_check");
    let operation = sqlx::query("UPDATE work_order_operation SET scrapped_quantity = -1")
        .execute(&pool)
        .await;
    violated(operation, "work_order_operation_scrapped_quantity_check");
    Ok(())
}

#[sqlx::test(migrations = "../../migrations")]
async fn a_simulation_result_can_have_the_scrapped_value_and_the_reduced_orders(
    pool: PgPool,
) -> TestResult {
    let columns: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT column_name::text, data_type::text, is_nullable::text
         FROM information_schema.columns WHERE table_name = 'sim_result'
           AND column_name IN ('scrapped_value', 'reduced_orders') ORDER BY column_name",
    )
    .fetch_all(&pool)
    .await?;
    let expected = [
        ("reduced_orders", "integer", "YES"),
        ("scrapped_value", "numeric", "YES"),
    ];
    let columns: Vec<_> = columns
        .iter()
        .map(|(name, kind, null)| (name.as_str(), kind.as_str(), null.as_str()))
        .collect();
    assert_eq!(columns, expected);
    Ok(())
}

/// One input line of a work order and the need that is left after a loss.
struct Need {
    expected: &'static str,
    per_unit: Option<&'static str>,
    allowance: &'static str,
    consumed: &'static str,
    rate: &'static str,
    whole: bool,
    start: i32,
    scrapped: i32,
    left: &'static str,
}

const NEED: Need = Need {
    expected: "204",
    per_unit: None,
    allowance: "0",
    consumed: "0",
    rate: "1",
    whole: true,
    start: 100,
    scrapped: 0,
    left: "204",
};

#[sqlx::test(migrations = "../../migrations")]
async fn the_need_of_fewer_units_rounds_up_once(pool: PgPool) -> TestResult {
    let two_percent = Need {
        expected: "200",
        allowance: "0.02",
        scrapped: 8,
        ..NEED
    };
    // 0.5 for each unit. The frozen need of 3 units is 2.
    let half = Need {
        expected: "2",
        per_unit: Some("0.5"),
        start: 3,
        scrapped: 1,
        ..NEED
    };
    let dozen = Need {
        expected: "1",
        rate: "12",
        start: 3,
        scrapped: 1,
        ..NEED
    };
    let sixty = Need {
        expected: "62",
        per_unit: Some("1.02"),
        start: 60,
        scrapped: 10,
        ..NEED
    };
    let cases = [
        Need {
            left: "188",
            ..two_percent
        },
        Need {
            left: "187.68",
            whole: false,
            ..two_percent
        },
        Need {
            left: "88",
            consumed: "100",
            ..two_percent
        },
        Need {
            left: "0",
            consumed: "190",
            ..two_percent
        },
        Need { left: "1", ..half },
        // Without the ratio of the BOM, the rounded need gives one part more.
        Need {
            left: "2",
            per_unit: None,
            ..half
        },
        // Somebody changed the expected quantity. The ratio does not fit any more.
        Need {
            left: "3",
            expected: "4",
            ..half
        },
        Need { left: "8", ..dozen },
        Need {
            left: "51",
            ..sixty
        },
        Need {
            left: "52",
            per_unit: None,
            ..sixty
        },
        Need {
            left: "0",
            scrapped: 60,
            ..sixty
        },
        // A third of a unit for each unit, in kg.
        Need {
            expected: "1",
            start: 3,
            scrapped: 1,
            whole: false,
            left: "0.666667",
            ..NEED
        },
        // Without a loss, the need is the one of today, also if nothing is left.
        Need {
            expected: "4",
            allowance: "0.02",
            consumed: "2",
            left: "3",
            ..NEED
        },
        Need {
            expected: "4",
            consumed: "4.5",
            whole: false,
            left: "-0.5",
            ..NEED
        },
    ];
    for (i, n) in cases.iter().enumerate() {
        let left: Decimal =
            sqlx::query_scalar("SELECT open_part_need($1, $2, $3, $4, $5, $6, $7, $8)")
                .bind(dec(n.expected))
                .bind(n.per_unit.map(dec))
                .bind(dec(n.allowance))
                .bind(dec(n.consumed))
                .bind(dec(n.rate))
                .bind(n.whole)
                .bind(Decimal::from(n.start))
                .bind(Decimal::from(n.scrapped))
                .fetch_one(&pool)
                .await?;
        assert_eq!(left, dec(n.left), "case {i}");
    }
    // An unknown unit or quantity stays unknown. Zero would hide the error of the line.
    for (expected, rate, scrapped) in [
        (Some(4), None, 0),
        (Some(4), None, 1),
        (Some(4), None, 5),
        (None, Some(1), 1),
        (None, Some(1), 5),
    ] {
        let left: Option<Decimal> = sqlx::query_scalar(
            "SELECT open_part_need($1::int, 1, 0, 0, $2::int, true, 5, $3::int)",
        )
        .bind(expected)
        .bind(rate)
        .bind(scrapped)
        .fetch_one(&pool)
        .await?;
        assert_eq!(left, None);
    }
    Ok(())
}
