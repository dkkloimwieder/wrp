mod common;

use std::error::Error as _;
use std::io::{self, Read, Seek};

use chrono::NaiveDate;
use common::allocation::{Demand, Supply};
use common::planning::Policy;
use common::{Fixture, snapshot_at};
use mrp_core::fixture::{SnapshotBuilder, normalize};
use mrp_core::{PlanError, SupplyType, plan};
use rust_decimal::Decimal;
use sqlx::PgPool;
use wamn_mrp::{ExtractOptions, Extracted, extract, snapshot_file};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

#[sqlx::test(migrations = "../../migrations")]
async fn extracted_snapshot_replays_the_same_plan_and_writes_identical_bytes(
    pool: PgPool,
) -> TestResult {
    let origin = Fixture::new(pool.clone()).await?;
    let part = origin.item("motor").await?;
    let assembly = origin.item("pump").await?;
    origin.buy(part, 2).await?;
    let bom = origin.bom("pump-bom", assembly).await?;
    origin.component(bom, 1, part, 2, 100).await?;
    origin.make(assembly, bom, 2).await?;

    let stock = origin.stock("motors", part, 4).await?;
    let po = origin.purchase_order("po").await?;
    let line = origin.purchase_line(po, 1, part, 6, 0, 2).await?;
    origin.purchase_release(line, 1, 6, 2).await?;
    let work = origin.work_order("wo", assembly, 5, 0, 2, 4).await?;
    let input = origin.work_order_input(work, 1, part, 10, 0, 100).await?;
    let header = origin.allocation("reservation").await?;
    origin
        .lock(
            header,
            1,
            part,
            Supply::Inventory(&stock),
            Demand::WorkInput(input),
            2,
        )
        .await?;

    let mut dest = origin.clone();
    dest.site = origin
        .site("destination", origin.site.subsidiary, 127)
        .await?;
    dest.policy(assembly, Policy::default()).await?;
    dest.transfer(assembly, origin.site.id, 2).await?;
    let transfer = dest
        .transfer_order("transfer", origin.site.id, 4, 6)
        .await?;
    dest.transfer_line(transfer, 1, assembly, 6, 1, 0).await?;
    let so = dest.sales_order("so").await?;
    dest.sales_line(so, 1, assembly, 8, 0, 8).await?;
    sqlx::query("UPDATE mrp_planning_control SET last_firming_seq = 4294967301")
        .execute(&pool)
        .await?;

    let options = ExtractOptions::new(snapshot_at());
    let first = extract(&pool, &options).await?;
    assert_eq!(first.snapshot.hard_allocations.len(), 1);
    for supply_type in [
        SupplyType::PurchaseOrderLineRelease,
        SupplyType::WorkOrder,
        SupplyType::TransferInTransit,
        SupplyType::TransferAwaitingDispatch,
    ] {
        assert!(
            first
                .snapshot
                .supplies
                .iter()
                .any(|s| s.supply_type == supply_type)
        );
    }

    let mut file = tempfile::tempfile()?;
    snapshot_file::write(io::BufWriter::new(&mut file), &first)?;
    file.rewind()?;
    let (replay, restored) = snapshot_file::replay(&mut file)?;
    assert_eq!(replay.snapshot, first.snapshot);
    assert_eq!(replay.base_firming_seq, 4_294_967_301);
    assert_eq!(replay.base_firming_seq, first.base_firming_seq);
    let original = plan(&first.snapshot)?;
    assert!(!original.planned_orders.is_empty());
    assert!(!original.peggings.is_empty());
    assert_eq!(normalize(&restored), normalize(&original));
    assert_eq!(restored, original);

    let second = extract(&pool, &options).await?;
    let mut repeated = Vec::new();
    snapshot_file::write(&mut repeated, &second)?;
    file.rewind()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    assert_eq!(repeated, bytes);
    Ok(())
}

#[test]
fn snapshot_file_preserves_expiring_stock() -> TestResult {
    let mut builder = SnapshotBuilder::default();
    let part = builder.item("part");
    builder.buy(&part, 1);
    builder.free_stock(&part, 2);
    let mut document = serde_json::json!({
        "format_version": 2,
        "base_firming_seq": 17,
        "snapshot": builder.build(),
    });
    document["snapshot"]["opening_stock"][0]["expiring"] = serde_json::json!({
        "LOT1": {"last_usable_date": "2026-01-08", "free_qty": "3.000001"},
        "LOT2": {"last_usable_date": "2026-01-09", "free_qty": "4"},
    });
    let input = snapshot_file::read(serde_json::to_vec(&document)?.as_slice())?;
    let mut bytes = Vec::new();
    snapshot_file::write(&mut bytes, &input)?;
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&bytes)?,
        document
    );
    Ok(())
}

#[test]
fn replay_preserves_the_missing_route_error() -> TestResult {
    let mut builder = SnapshotBuilder::default();
    let part = builder.item("part");
    builder.sale(&part, 1, 1);
    let input = Extracted {
        firm_sales: Default::default(),
        snapshot: builder.build(),
        base_firming_seq: 0,
        combine_days: None,
        warnings: Vec::new(),
    };
    let mut bytes = Vec::new();
    snapshot_file::write(&mut bytes, &input)?;
    assert_eq!(snapshot_file::read(bytes.as_slice())?, input);
    let Err(error) = snapshot_file::replay(bytes.as_slice()) else {
        return Err("replay succeeded without a sourcing route".into());
    };
    assert!(error.is_planning_error());
    assert!(
        error
            .source()
            .and_then(|source| source.downcast_ref::<PlanError>())
            .is_some_and(PlanError::is_missing_route)
    );
    Ok(())
}

#[test]
fn replay_preserves_fulfilled_sales_and_residual_forecast() -> TestResult {
    let mut builder = SnapshotBuilder::default();
    let part = builder.item("part");
    builder.buy(&part, 0);
    builder.sales_release(&part, 0, -1);
    let forecast = builder.forecast(&part, 5, 1);
    let mut snapshot = builder.build();
    snapshot.demands[0].durable_key = "sale:SO1/1/1".into();
    snapshot.demands[0].fulfilled_qty = Decimal::new(125, 2);
    snapshot.demands[1].durable_key = "forecast:baseline/2026-01-06".into();
    let input = Extracted {
        firm_sales: Default::default(),
        snapshot,
        base_firming_seq: 0,
        combine_days: None,
        warnings: Vec::new(),
    };
    let mut bytes = Vec::new();
    snapshot_file::write(&mut bytes, &input)?;
    let (restored, result) = snapshot_file::replay(bytes.as_slice())?;
    assert_eq!(restored, input);
    assert_eq!(result.requirements.len(), 1);
    assert_eq!(result.requirements[0].demand, forecast);
    assert_eq!(result.requirements[0].required_qty, Decimal::new(375, 2));
    Ok(())
}

#[test]
fn version_two_preserves_exact_quantities_and_dates_and_omits_warnings() -> TestResult {
    let mut builder = SnapshotBuilder::default();
    let part = builder.item("part");
    builder.buy(&part, 1);
    let small = Decimal::new(1, 6);
    let large = Decimal::new(999_999_999_999_999_999, 6);
    builder.free_stock(&part, small);
    builder.sale(&part, large, 1);
    let mut snapshot = builder.build();
    let date = NaiveDate::from_ymd_opt(1996, 2, 29).ok_or("invalid fixture date")?;
    snapshot.demands[0].need_date = date;
    let input = Extracted {
        firm_sales: Default::default(),
        snapshot,
        base_firming_seq: 17,
        combine_days: None,
        warnings: vec!["extraction diagnostic".into()],
    };
    let mut bytes = Vec::new();
    snapshot_file::write(&mut bytes, &input)?;
    let document: serde_json::Value = serde_json::from_slice(&bytes)?;
    assert_eq!(
        document,
        serde_json::json!({
            "format_version": 2,
            "base_firming_seq": 17,
            "snapshot": input.snapshot,
        })
    );

    let replay = snapshot_file::read(bytes.as_slice())?;
    assert!(replay.warnings.is_empty());
    assert_eq!(replay.snapshot.opening_stock[0].free_qty, small);
    assert_eq!(replay.snapshot.demands[0].quantity, large);
    assert_eq!(replay.snapshot.demands[0].need_date, date);
    Ok(())
}

#[test]
fn rejects_json_numbers_for_decimal_quantities() -> TestResult {
    let mut builder = SnapshotBuilder::default();
    let part = builder.item("part");
    builder.buy(&part, 1);
    builder.sale(&part, Decimal::new(999_999_999_999_999_999, 6), 1);
    let input = Extracted {
        firm_sales: Default::default(),
        snapshot: builder.build(),
        base_firming_seq: 0,
        combine_days: None,
        warnings: Vec::new(),
    };
    let mut bytes = Vec::new();
    snapshot_file::write(&mut bytes, &input)?;
    let document = String::from_utf8(bytes)?;
    // Keep the literal intact until the reader sees it. Parsing it as a
    // JSON number in the test itself could already round it to a trillion.
    for number in ["999999999999.999999", "1"] {
        let numeric = document.replace(r#""999999999999.999999""#, number);
        assert_ne!(numeric, document);
        assert!(
            snapshot_file::read(numeric.as_bytes())
                .is_err_and(|e| e.is_invalid_snapshot_document())
        );
    }
    Ok(())
}

#[test]
fn unsupported_versions_are_rejected_before_decoding_the_payload() {
    for input in [
        r#"{"format_version":1,"snapshot":{}}"#,
        r#"{"snapshot":{"new_shape":true},"format_version":3}"#,
    ] {
        assert!(
            snapshot_file::read(input.as_bytes())
                .is_err_and(|e| e.is_unsupported_snapshot_version())
        );
    }
}

#[test]
fn malformed_json_and_incomplete_documents_are_rejected() {
    for input in [
        "{",
        "{}",
        r#"{"format_version":2,"base_firming_seq":0}"#,
        r#"{"format_version":2,"base_firming_seq":0,"snapshot":{}}"#,
        r#"{"format_version":2,"format_version":3}"#,
    ] {
        assert!(
            snapshot_file::read(input.as_bytes()).is_err_and(|e| e.is_invalid_snapshot_document()),
            "expected a malformed document error for {input}"
        );
    }
}

#[test]
fn reader_and_writer_failures_are_reported_as_io_errors() {
    struct BrokenReader;
    impl io::Read for BrokenReader {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::other("read failed"))
        }
    }
    assert!(snapshot_file::read(BrokenReader).is_err_and(|e| e.is_snapshot_io()));
    let input = Extracted {
        firm_sales: Default::default(),
        snapshot: SnapshotBuilder::default().build(),
        base_firming_seq: 0,
        combine_days: None,
        warnings: Vec::new(),
    };
    let mut full = [0_u8; 0];
    assert!(snapshot_file::write(&mut full[..], &input).is_err_and(|e| e.is_snapshot_io()));
}
