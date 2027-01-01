//! Problems that stop a standard cost calculation.

mod common;

use common::{Catalog, dec, key};
use cost_core::{
    CostErrors, CostFault, CostFaultCode, CostInput, Name, Rate, USED_BY_LIMIT, standard_costs,
};
use mrp_core::{PlanningSnapshot, PoolNodeKey, fixture::day};

fn faults(c: Catalog) -> Vec<CostFault> {
    let (snapshot, input) = c.finish();
    faults_of(&snapshot, &input)
}

fn faults_of(snapshot: &PlanningSnapshot, input: &CostInput) -> Vec<CostFault> {
    match standard_costs(snapshot, input) {
        Ok(costs) => {
            assert_eq!(
                costs.by_source.len(),
                0,
                "a faulty catalog must have no cost"
            );
            Vec::new()
        }
        Err(errors) => errors.faults().to_vec(),
    }
}

fn item_of(fault: &CostFault) -> Option<&str> {
    fault.item.as_ref().map(|i| i.item.as_str())
}

fn site_of(fault: &CostFault) -> Option<&str> {
    fault.site.as_ref().map(|s| s.site.as_str())
}

fn users_of(fault: &CostFault) -> Vec<&str> {
    fault.used_by.iter().map(|u| u.item.item.as_str()).collect()
}

fn only(found: Vec<CostFault>, code: CostFaultCode) -> CostFault {
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].code, code);
    found[0].clone()
}

/// A complete catalog of one part and one assembly.
fn valid() -> (Catalog, PoolNodeKey, PoolNodeKey) {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let part = c.part("part", "20");
    let item = c.plan.item("item");
    let bom = c.bom(&item, &[(&part, "2")]);
    c.operation(&bom, "W", "1", "10");
    c.make(&item, &bom, "10");
    (c, part, item)
}

#[test]
fn row_21_missing_unit_cost_names_the_item_and_its_assemblies() {
    let (mut c, part, _) = valid();
    let other = c.plan.item("other");
    let bom = c.bom(&other, &[(&part, "1")]);
    c.operation(&bom, "W", "1", "10");
    c.make(&other, &bom, "10");
    c.input.unit_costs.clear();
    let fault = only(faults(c), CostFaultCode::MissingUnitCost);
    assert_eq!(item_of(&fault), Some("part"));
    assert_eq!(site_of(&fault), Some("site"));
    assert_eq!(users_of(&fault), ["item", "other"]);
    assert!(fault.message.contains("item, other"), "{}", fault.message);
}

#[test]
fn a_common_part_lists_a_limited_number_of_assemblies() {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let part = c.plan.item("part");
    c.plan.buy(&part, 1);
    for n in 0..USED_BY_LIMIT + 5 {
        let item = c.plan.item(&format!("item-{n:03}"));
        let bom = c.bom(&item, &[(&part, "1")]);
        c.operation(&bom, "W", "1", "10");
        c.make(&item, &bom, "10");
    }
    let fault = only(faults(c), CostFaultCode::MissingUnitCost);
    assert_eq!(fault.used_by.len(), USED_BY_LIMIT);
    assert_eq!(fault.used_by_total, Some(USED_BY_LIMIT + 5));
    assert!(
        fault.message.ends_with("item-019 and 85 more."),
        "{}",
        fault.message
    );
}

#[test]
fn an_unused_part_and_a_part_used_after_a_transfer_are_reported() {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let calendar = c.plan.calendar(127);
    let second = c.plan.site(&calendar);
    let unused = c.plan.item("unused");
    c.plan.buy(&unused, 1);
    let here = c.plan.item("moved");
    c.plan.buy(&here, 1);
    let there = c.plan.item_at("moved", &second);
    c.plan.transfer(&there, &here.site_location_id, 1);
    let item = c.plan.item_at("item", &second);
    let bom = c.bom(&item, &[(&there, "1")]);
    c.operation(&bom, "W", "1", "10");
    c.make(&item, &bom, "10");
    let found = faults(c);
    let names: Vec<_> = found
        .iter()
        .map(|f| (item_of(f).unwrap_or_default(), users_of(f).join(",")))
        .collect();
    assert_eq!(names, [("moved", "item".into()), ("unused", String::new())]);
}

#[test]
fn row_21_missing_rate_names_the_center_and_one_operation() {
    for rate in [
        None,
        Some(Rate::default()),
        Some(Rate {
            labor: Some(dec("30")),
            overhead: None,
        }),
        Some(Rate {
            labor: None,
            overhead: Some(dec("0")),
        }),
    ] {
        let (mut c, part, _) = valid();
        let other = c.plan.item("other");
        let bom = c.bom(&other, &[(&part, "1")]);
        c.operation(&bom, "W", "1", "10");
        c.make(&other, &bom, "10");
        c.input.rates = rate.into_iter().map(|r| (key("W"), r)).collect();
        c.input.names.work_centers.insert(
            key("W"),
            Name {
                number: "WELD".into(),
                name: Some("Welding".into()),
            },
        );
        let fault = only(faults(c), CostFaultCode::MissingRate);
        assert_eq!(
            fault.work_center.as_ref().map(|w| w.work_center.as_str()),
            Some("WELD")
        );
        let operation = fault.operation.as_ref().map(|o| &o.operation);
        assert!(operation.is_some_and(|o| o.ends_with("-OP1")), "{fault:?}");
    }
}

#[test]
fn row_21_setup_without_a_standard_lot_names_the_item_and_source() {
    let (mut c, ..) = valid();
    let lots = std::mem::take(&mut c.input.standard_lots);
    let source = lots.into_keys().next();
    let fault = only(faults(c), CostFaultCode::MissingStandardLot);
    assert_eq!(item_of(&fault), Some("item"));
    assert_eq!(fault.item_source_id, source);
}

#[test]
fn an_operation_without_setup_needs_no_standard_lot() -> Result<(), CostErrors> {
    let (mut c, _, item) = valid();
    c.input.standard_lots.clear();
    for operation in c.input.operations.values_mut().flatten() {
        operation.setup_s = Some(dec("0"));
    }
    common::assert_cost(&c.costs()?, &item, ["40", "3", "5"]);
    Ok(())
}

#[test]
fn row_21_missing_run_rate_names_the_operation() {
    for rate in [None, Some(dec("0")), Some(dec("-1"))] {
        let (mut c, ..) = valid();
        for operation in c.input.operations.values_mut().flatten() {
            operation.run_rate = rate;
        }
        let fault = only(faults(c), CostFaultCode::MissingRunRate);
        assert_eq!(
            fault.work_center.as_ref().map(|w| w.work_center.as_str()),
            Some("W")
        );
        assert!(fault.operation.is_some());
    }
}

#[test]
fn row_21_components_and_sending_sites_need_a_source() {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let calendar = c.plan.calendar(127);
    let second = c.plan.site(&calendar);
    let item = c.plan.item("item");
    let loose = c.plan.item("loose");
    let bom = c.bom(&item, &[(&loose, "1")]);
    c.operation(&bom, "W", "1", "10");
    c.make(&item, &bom, "10");
    let moved = c.plan.item("moved");
    c.plan.transfer(&moved, &second, 1);
    let found = faults(c);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|f| f.code == CostFaultCode::MissingSource));
    assert_eq!(item_of(&found[0]), Some("loose"));
    assert_eq!(users_of(&found[0]), ["item"]);
    assert_eq!(item_of(&found[1]), Some("moved"));
    assert_eq!(site_of(&found[1]), Some(second.0.as_str()));
    assert!(
        found[1].message.contains("Transferred to: site."),
        "{}",
        found[1].message
    );
}

#[test]
fn a_used_item_in_a_gap_between_sources_is_missing() {
    let (mut c, part, _) = valid();
    c.change(&key("source-1"), |s| s.expiration_date = Some(day(-5)));
    let later = c.plan.buy(&part, 1);
    c.change(&later, |s| s.effective_date = Some(day(5)));
    let (mut snapshot, input) = c.finish();
    let fault = only(faults_of(&snapshot, &input), CostFaultCode::MissingSource);
    assert_eq!(item_of(&fault), Some("part"));
    assert!(fault.message.contains("2026-01-05"), "{}", fault.message);
    // A longer interval contains the later source.
    snapshot.calc_horizon_date = day(10);
    assert!(standard_costs(&snapshot, &input).is_ok());
}

#[test]
fn an_unused_item_in_a_gap_has_no_cost_and_no_error() -> Result<(), CostErrors> {
    let (mut c, _, item) = valid();
    let idle = c.part("idle", "1");
    let (mut snapshot, input) = c.finish();
    for source in &mut snapshot.sources {
        if source.item_id == idle.item_id {
            source.expiration_date = Some(day(-1));
        }
    }
    let costs = standard_costs(&snapshot, &input)?;
    assert_eq!(costs.standard(&common::node(&idle)), None);
    assert!(costs.standard(&common::node(&item)).is_some());
    Ok(())
}

#[test]
fn a_phantom_without_a_make_source_is_missing() {
    let (c, part, _) = valid();
    let (mut snapshot, input) = c.finish();
    for policy in &mut snapshot.policies {
        policy.phantom = policy.item_id == part.item_id;
    }
    let fault = only(faults_of(&snapshot, &input), CostFaultCode::MissingSource);
    assert!(fault.message.contains("make source"), "{}", fault.message);
}

#[test]
fn revision_and_component_problems_name_their_records() {
    let (c, ..) = valid();
    let source = c.input.standard_lots.keys().next().cloned();
    let (mut snapshot, input) = c.finish();
    snapshot.boms[0].components[0].durable_key = "I-10".into();
    let line = snapshot.boms[0].components[0].clone();
    for (quantity, rate) in [("0", "1"), ("2", "0")] {
        let part = &mut snapshot.boms[0].components[0];
        part.quantity_per_unit = dec(quantity);
        part.comp_rate = dec(rate);
        let fault = only(
            faults_of(&snapshot, &input),
            CostFaultCode::InvalidComponent,
        );
        assert_eq!(item_of(&fault), Some("item"));
        assert_eq!(
            fault.component.as_ref().map(|c| c.component.as_str()),
            Some("part")
        );
        assert!(fault.message.contains("I-10"));
    }
    snapshot.boms[0].components[0] = line;
    for def in &mut snapshot.sources {
        def.bom_revision_id = None;
    }
    let fault = only(faults_of(&snapshot, &input), CostFaultCode::MissingRevision);
    assert_eq!(fault.item_source_id, source);
}

#[test]
fn invalid_sources_and_operations_are_reported() {
    for (code, yield_pct, origin) in [
        (CostFaultCode::InvalidSource, "0", true),
        (CostFaultCode::InvalidSource, "100.1", true),
        (CostFaultCode::InvalidSource, "100", false),
    ] {
        let (c, ..) = valid();
        let (mut snapshot, input) = c.finish();
        for source in &mut snapshot.sources {
            if source.bom_id.is_some() {
                source.operation_yields = vec![dec(yield_pct)];
                source.parent_stock_rate = origin.then(|| dec("1"));
            }
        }
        only(faults_of(&snapshot, &input), code);
    }
    let (mut c, ..) = valid();
    for operation in c.input.operations.values_mut().flatten() {
        operation.setup_s = None;
    }
    only(faults(c), CostFaultCode::InvalidSetupTime);
    let (mut c, ..) = valid();
    c.input.operations.clear();
    only(faults(c), CostFaultCode::MissingOperation);
}

#[test]
fn a_phantom_with_a_yield_is_an_error() {
    let (mut c, ..) = valid();
    let source = c.input.standard_lots.keys().next().cloned();
    assert!(source.is_some());
    if let Some(id) = source {
        c.change(&id, |s| s.operation_yields = vec![dec("90")]);
    }
    let (mut snapshot, input) = c.finish();
    for policy in &mut snapshot.policies {
        policy.phantom = policy.item_id == key("item");
    }
    let fault = only(faults_of(&snapshot, &input), CostFaultCode::InvalidSource);
    assert!(fault.message.contains("phantom"), "{}", fault.message);
}

#[test]
fn row_21_every_cycle_is_named_with_its_items_only() {
    let mut c = Catalog::default();
    c.rate("W", "30", "50");
    let items = ["a", "b", "c", "d", "e", "top"].map(|n| c.plan.item(n));
    let part = c.plan.item("part");
    c.plan.buy(&part, 1);
    // a needs b, b needs c and c needs a. d and e need each other.
    // top only depends on a cycle.
    for (parent, child) in [(0, 1), (1, 2), (2, 0), (3, 4), (4, 3), (5, 0)] {
        let bom = c.bom(&items[parent], &[(&items[child], "1"), (&part, "1")]);
        c.operation(&bom, "W", "1", "10");
        c.make(&items[parent], &bom, "10");
    }
    let found = faults(c);
    let cycles: Vec<Vec<_>> = found
        .iter()
        .filter(|f| f.code == CostFaultCode::Cycle)
        .map(|f| f.cycle.iter().map(|n| n.item.item.as_str()).collect())
        .collect();
    assert_eq!(cycles, [vec!["a", "b", "c"], vec!["d", "e"]]);
    // The same answer names the missing unit cost and all assemblies on the cycles.
    assert_eq!(found.len(), 3, "{found:?}");
    assert_eq!(found[2].code, CostFaultCode::MissingUnitCost);
    assert_eq!(users_of(&found[2]), ["a", "b", "c", "d", "e", "top"]);
}

#[test]
fn transfers_in_both_directions_are_a_cycle() {
    let mut c = Catalog::default();
    let calendar = c.plan.calendar(127);
    let second = c.plan.site(&calendar);
    let here = c.plan.item("item");
    let there = c.plan.item_at("item", &second);
    c.plan.transfer(&here, &second, 1);
    c.plan.transfer(&there, &here.site_location_id, 1);
    let fault = only(faults(c), CostFaultCode::Cycle);
    let sites: Vec<_> = fault.cycle.iter().map(|n| n.site.site.as_str()).collect();
    assert_eq!(sites, ["site", second.0.as_str()]);
}

#[test]
fn a_cost_beyond_the_stored_range_is_an_error() {
    // The first case passes 18 digits. The second one also leaves the range of Decimal.
    for (unit_cost, quantity) in [
        ("999999999999", "1000001"),
        ("99999999999999999", "999999999999"),
    ] {
        let mut c = Catalog::default();
        c.rate("W", "30", "50");
        let part = c.part("part", unit_cost);
        let item = c.plan.item("item");
        let bom = c.bom(&item, &[(&part, quantity)]);
        c.operation(&bom, "W", "1", "10");
        c.make(&item, &bom, "10");
        let fault = only(faults(c), CostFaultCode::CostOutOfRange);
        assert_eq!(item_of(&fault), Some("item"));
    }
}

#[test]
fn the_text_starts_with_the_number_of_errors() {
    let (mut c, ..) = valid();
    c.input.unit_costs.clear();
    c.input.rates.clear();
    let (snapshot, input) = c.finish();
    let text = standard_costs(&snapshot, &input).map_or_else(|e| e.to_string(), |_| String::new());
    let mut lines = text.lines();
    assert_eq!(lines.next(), Some("The estimated cost has 2 errors."));
    assert!(lines.next().is_some_and(|l| l.contains("labor_rate")));
    assert!(lines.next().is_some_and(|l| l.contains("unit_cost")));
}
