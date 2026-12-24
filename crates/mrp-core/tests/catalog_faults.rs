//! Collected catalog errors follow the same rules as validation.

use mrp_core::{ExtKey, PlanError, catalog_faults, fixture::SnapshotBuilder, validate};

#[test]
fn each_invalid_record_is_reported_once_with_the_error_of_a_run() -> Result<(), PlanError> {
    let mut b = SnapshotBuilder::default();
    let pump = b.item("pump");
    let motor = b.item("motor");
    let bolt = b.item("bolt");
    let gone = b.item("gone");
    b.buy(&bolt, 1);
    let shared = b.bom(&pump);
    b.component(&shared, &bolt, 1);
    b.component(&shared, &bolt, 1);
    b.make(&pump, &shared, 1);
    b.buy(&motor, 1);
    b.buy(&gone, 1);
    let mut snapshot = b.build();
    assert!(catalog_faults(&snapshot)?.is_empty());

    let first = snapshot.boms[0].components[0].bom_operation_line_id.clone();
    let second = snapshot.boms[0].components[1].bom_operation_line_id.clone();
    snapshot.boms[0].components[0].quantity_per_unit = 0.into();
    snapshot.boms[0].components[0].comp_rate = 0.into();
    snapshot.boms[0].components[1].quantity_per_unit = 0.into();
    snapshot.sources.retain(|s| s.item_id != gone.item_id);
    let run = validate(&snapshot).err().map(|e| e.to_string());
    let faults = catalog_faults(&snapshot)?;
    let found: Vec<_> = faults
        .iter()
        .map(|f| (&f.node.item_id, f.record.as_ref()))
        .collect();
    let line = |id: &ExtKey| {
        faults
            .iter()
            .filter(|f| f.record.as_ref() == Some(id))
            .count()
    };
    assert_eq!(found.len(), 4, "{found:?}");
    assert_eq!((line(&first), line(&second)), (2, 1));
    assert!(faults.iter().any(|f| f.record.is_none()
        && f.node.item_id == gone.item_id
        && f.error.is_missing_route()));
    // A run stops at the first collected error.
    assert_eq!(run, Some(faults[0].error.to_string()));
    Ok(())
}
