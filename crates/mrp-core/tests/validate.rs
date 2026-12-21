//! Snapshot consistency at the public validation boundary.

use mrp_core::{
    DemandRef, EnabledSupply, ExpiringStock, ExtKey, LotSizingRule, NodeKey, OrderType, PlanError,
    PlannedOrderId, PlanningMethod, PlanningSnapshot, SupplyRef, SupplyType,
    fixture::{SnapshotBuilder, day},
    validate,
};
use rust_decimal::Decimal;

fn key(id: &str) -> ExtKey {
    ExtKey(id.into())
}

fn purchase() -> PlanningSnapshot {
    let mut f = SnapshotBuilder::default();
    let item = f.item("bolt");
    f.buy(&item, 2);
    f.build()
}

fn assembly() -> PlanningSnapshot {
    let mut f = SnapshotBuilder::default();
    let parent = f.item("motor");
    let component = f.item("coil");
    let revision = f.bom(&parent);
    f.component(&revision, &component, 2);
    f.make(&parent, &revision, 3);
    f.buy(&component, 1);
    f.build()
}

fn transfer() -> PlanningSnapshot {
    let mut f = SnapshotBuilder::default();
    let calendar = f.calendar(31);
    let site = f.site(&calendar);
    let destination = f.item("bolt");
    let origin = f.item_at("bolt", &site);
    f.transfer(&destination, &site, 1);
    f.buy(&origin, 2);
    f.transfer_in_transit("line", &destination, &site, 1, 2);
    f.transfer_awaiting_dispatch("line", &destination, &site, 2, 3, 4);
    f.build()
}

fn reservations() -> PlanningSnapshot {
    let mut f = SnapshotBuilder::default();
    let item = f.item("bolt");
    f.buy(&item, 2);
    f.free_stock(&item, 1);
    let stock = f.hard_inventory(&item, 2);
    let blocked = f.blocked_inventory(&item, 1);
    let po = f.po(&item, 4, 1);
    let first = f.sale(&item, 5, 2);
    let second = f.sale(&item, 2, 3);
    f.hard_allocation(&stock, &first, 2);
    f.hard_allocation(&blocked, &first, 1);
    let line = f.hard_allocation(&po, &first, 2);
    f.hard_allocation_portion(&line, &po, &second, 2);
    f.build()
}

fn failure(snapshot: &PlanningSnapshot) -> PlanError {
    let Err(error) = validate(snapshot) else {
        unreachable!("expected validation to reject the broken fixture");
    };
    error
}

fn invalid(snapshot: &PlanningSnapshot, field: &str) {
    let e = failure(snapshot);
    assert!(e.is_invalid_snapshot(), "{e}");
    assert_eq!(e.invalid_snapshot().map(|(f, _)| f), Some(field), "{e}");
}

fn invalid_qty(snapshot: &PlanningSnapshot, field: &str, value: Decimal) {
    let e = failure(snapshot);
    assert_eq!(e.invalid_quantity(), Some((field, value)), "{e}");
}

#[test]
fn valid_snapshots_include_split_transfers_and_fully_reserved_balances() -> Result<(), PlanError> {
    for snapshot in [purchase(), assembly(), transfer(), reservations()] {
        validate(&snapshot)?;
    }
    Ok(())
}

#[test]
fn display_cannot_precede_day_zero() {
    let mut s = purchase();
    s.display_horizon_date = day(-1);
    invalid(&s, "planning horizon");
}

#[test]
fn calculation_cannot_end_before_display() {
    let mut s = purchase();
    s.calc_horizon_date = day(89);
    invalid(&s, "planning horizon");
}

#[test]
fn one_day_horizon_and_inclusive_source_dates() -> Result<(), PlanError> {
    let mut s = purchase();
    s.display_horizon_date = day(0);
    s.calc_horizon_date = day(0);
    s.sources[0].effective_date = Some(day(0));
    s.sources[0].expiration_date = Some(day(0));
    validate(&s)
}

macro_rules! duplicate_test {
    ($name:ident, $base:ident, $rows:ident, $entity:literal) => {
        #[test]
        fn $name() {
            let mut s = $base();
            s.$rows.push(s.$rows[0].clone());
            let e = failure(&s);
            assert_eq!(
                e.duplicate_key().map(|(key_type, _)| key_type),
                Some($entity),
                "{e}"
            );
        }
    };
}

duplicate_test!(duplicate_site, purchase, sites, "site");
duplicate_test!(duplicate_calendar, purchase, calendars, "calendar");
duplicate_test!(duplicate_policy, purchase, policies, "policy");
duplicate_test!(duplicate_source, purchase, sources, "source");
duplicate_test!(duplicate_revision, assembly, boms, "BOM revision");
duplicate_test!(duplicate_supply, reservations, supplies, "supply");
duplicate_test!(duplicate_demand, reservations, demands, "demand");
duplicate_test!(
    duplicate_hard_stock,
    reservations,
    opening_stock,
    "inventory"
);
duplicate_test!(
    duplicate_blocked_stock,
    reservations,
    blocked_inventory,
    "inventory"
);

#[test]
fn duplicate_bom_line_ids_report_the_smallest_across_all_revisions() {
    let mut s = assembly();
    let mut other = s.boms[0].components[0].clone();
    other.bom_operation_line_id = key("a");
    s.boms[0].components.push(other);
    let mut unused = s.boms[0].clone();
    unused.id = key("unused");
    s.boms.push(unused);
    for _ in 0..2 {
        assert_eq!(
            failure(&s).duplicate_key(),
            Some(("BOM operation line", &key("a")))
        );
        s.boms.reverse();
        for revision in &mut s.boms {
            revision.components.reverse();
        }
    }
}

#[test]
fn distinct_bom_lines_can_consume_the_same_component() -> Result<(), PlanError> {
    let mut s = assembly();
    let mut other = s.boms[0].components[0].clone();
    other.bom_operation_line_id = key("other");
    s.boms[0].components.push(other);
    validate(&s)
}

#[test]
fn blocked_stock_cannot_share_a_hard_inventory_key() {
    let mut s = reservations();
    s.blocked_inventory[0].inventory_id = s.opening_stock[0]
        .hard_inventory
        .keys()
        .next()
        .unwrap()
        .clone();
    assert!(failure(&s).is_duplicate_key());
}

#[test]
fn duration_estimates_require_a_nonnegative_pair_on_a_make_source() -> Result<(), PlanError> {
    let mut s = assembly();
    let zero = Some(Decimal::ZERO);
    let negative = Some(-Decimal::ONE);
    for (fixed, per_unit) in [
        (zero, None),
        (None, zero),
        (negative, zero),
        (zero, negative),
    ] {
        s.sources[0].lead_time_fixed_days = fixed;
        s.sources[0].lead_time_per_unit_days = per_unit;
        invalid(&s, "lead time estimate");
    }
    s.sources[0].lead_time_fixed_days = zero;
    s.sources[0].lead_time_per_unit_days = zero;
    validate(&s)?;

    for mut s in [purchase(), transfer()] {
        s.sources[0].lead_time_fixed_days = zero;
        s.sources[0].lead_time_per_unit_days = zero;
        invalid(&s, "lead time estimate");
    }
    Ok(())
}

#[test]
fn invalid_workday_masks() {
    for mask in [0, 128] {
        let mut s = purchase();
        s.calendars[0].workday_mask = mask;
        invalid(&s, "workday_mask");
    }
}

#[test]
fn missing_site_calendar() {
    let mut s = purchase();
    s.sites[0].calendar_id = key("lost");
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn missing_vendor_calendar() {
    let mut s = purchase();
    s.sources[0].vendor_calendar_id = Some(key("lost"));
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn missing_purchase_receipt_vendor_calendar() {
    let mut s = reservations();
    s.supplies[0].vendor_calendar_id = Some(key("lost"));
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn even_an_unplanned_policy_needs_a_known_site() {
    let mut s = purchase();
    s.policies[0].planning_method = PlanningMethod::None;
    s.policies[0].site_location_id = key("lost");
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn opening_stock_needs_a_known_site() {
    let mut s = reservations();
    s.opening_stock[0].node.site_location_id = key("lost");
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn blocked_inventory_needs_a_known_site() {
    let mut s = reservations();
    s.blocked_inventory[0].node.site_location_id = key("lost");
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn receipt_needs_a_known_site() {
    let mut s = reservations();
    s.supplies[0].node.site_location_id = key("lost");
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn demand_needs_a_known_site() {
    let mut s = reservations();
    s.demands[0].node.site_location_id = key("lost");
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn both_transfer_legs_need_a_known_dispatch_site() {
    for leg in [0, 1] {
        for site in [None, Some(key("lost"))] {
            let mut s = transfer();
            s.supplies[leg].src_site_location_id = site;
            assert!(failure(&s).is_missing_calendar());
        }
    }
}

#[test]
fn firmed_transfer_needs_a_known_dispatch_site() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let item = f.item("bolt");
    f.buy(&item, 1);
    let calendar = f.calendar(31);
    let origin = f.site(&calendar);
    f.firm_planned_order(&item, 2, 3, OrderType::Transfer);
    let mut s = f.build();
    s.supplies[0].src_site_location_id = Some(origin);
    validate(&s)?;
    s.supplies[0].src_site_location_id = None;
    assert!(failure(&s).is_missing_calendar());
    Ok(())
}

#[test]
fn x4_retained_firm_planned_transfer_order_needs_origin_demand() -> Result<(), PlanError> {
    check_retained_dispatch(SupplyType::FirmPlannedOrder)
}

#[test]
fn x4_retained_transfer_awaiting_dispatch_needs_origin_demand() -> Result<(), PlanError> {
    check_retained_dispatch(SupplyType::TransferAwaitingDispatch)
}

fn check_retained_dispatch(supply_type: SupplyType) -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let pump = f.item("pump");
    let motor = f.item("motor");
    let calendar = f.calendar(127);
    let site = f.site(&calendar);
    let origin = f.item_at("motor", &site);
    f.buy(&pump, 1);
    f.buy(&origin, 1);
    f.transfer(&motor, &site, 1);
    let sale = f.sale(&pump, 1, 1);
    let job = f.work_order(&pump, 1, 2, 3, Some(1));
    f.hard_allocation(&job, &sale, 1);
    f.work_order_input(&job, &motor, 1, 2);
    if supply_type == SupplyType::FirmPlannedOrder {
        let transfer = f.firm_planned_order(&motor, 1, 2, OrderType::Transfer);
        f.firm_planned_order_line(&transfer, &origin, 1, 1);
    } else {
        f.transfer_awaiting_dispatch("line", &motor, &site, 1, 1, 2);
    }
    let mut s = f.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.supplies[1].src_site_location_id = Some(site);
    let Some(order) = s.supplies[1].dependent_order() else {
        unreachable!("the transfer must depend on dispatch");
    };
    s.retained_orders.insert(order);
    validate(&s)?;
    let Some(mut dispatch) = s.demands.pop() else {
        unreachable!("the fixture must include an origin requirement");
    };
    invalid(&s, "retained transfer dispatch");
    dispatch.node = motor;
    s.demands.push(dispatch);
    invalid(&s, "retained transfer dispatch");
    Ok(())
}

#[test]
fn fixed_lot_must_be_positive_if_present() {
    let mut s = purchase();
    s.policies[0].fixed_order_qty = Some(Decimal::ZERO);
    invalid(&s, "fixed_order_qty");
}

#[test]
fn foq_requires_a_fixed_quantity() {
    let mut s = purchase();
    s.policies[0].lot_sizing_rule = LotSizingRule::Foq;
    invalid(&s, "fixed_order_qty");
}

#[test]
fn period_days_must_be_positive_if_present() {
    let mut s = purchase();
    s.policies[0].period_order_days = Some(0);
    invalid(&s, "period_order_days");
}

#[test]
fn poq_requires_period_days() {
    let mut s = purchase();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    invalid(&s, "period_order_days");
}

#[test]
fn safety_stock_cannot_be_negative() {
    let mut s = purchase();
    s.policies[0].safety_stock_qty = Decimal::NEGATIVE_ONE;
    invalid(&s, "safety_stock_qty");
}

#[test]
fn reorder_point_cannot_be_negative() {
    let mut s = purchase();
    s.policies[0].reorder_point_qty = Some(Decimal::NEGATIVE_ONE);
    invalid(&s, "reorder_point_qty");
}

fn reorder() -> PlanningSnapshot {
    let mut s = purchase();
    let p = &mut s.policies[0];
    p.planning_method = PlanningMethod::Rop;
    p.lot_sizing_rule = LotSizingRule::MinMax;
    p.reorder_point_qty = Some(Decimal::ONE);
    p.max_stock_qty = Some(Decimal::TWO);
    s
}

#[test]
fn rop_requires_a_reorder_point() {
    let mut s = reorder();
    s.policies[0].reorder_point_qty = None;
    invalid(&s, "reorder_point_qty");
}

#[test]
fn min_max_requires_maximum_stock() {
    let mut s = reorder();
    s.policies[0].max_stock_qty = None;
    invalid(&s, "max_stock_qty");
}

#[test]
fn maximum_stock_must_exceed_the_reorder_point() {
    let mut s = reorder();
    s.policies[0].max_stock_qty = Some(Decimal::ONE);
    invalid(&s, "max_stock_qty");
}

#[test]
fn mrp_excludes_min_max() {
    let mut s = reorder();
    s.policies[0].planning_method = PlanningMethod::Mrp;
    invalid(&s, "lot_sizing_rule");
}

#[test]
fn rop_excludes_lot_for_lot() {
    let mut s = reorder();
    s.policies[0].lot_sizing_rule = LotSizingRule::L4l;
    invalid(&s, "lot_sizing_rule");
}

#[test]
fn rop_excludes_poq_even_with_period_days() {
    let mut s = reorder();
    s.policies[0].lot_sizing_rule = LotSizingRule::Poq;
    s.policies[0].period_order_days = Some(7);
    invalid(&s, "lot_sizing_rule");
}

#[test]
fn rop_excludes_isolated_pools() {
    let mut s = reorder();
    s.policies[0].pool_isolated = true;
    invalid(&s, "pool_isolated");
}

#[test]
fn source_expiration_cannot_precede_start() {
    let mut s = purchase();
    s.sources[0].effective_date = Some(day(0));
    s.sources[0].expiration_date = Some(day(-1));
    invalid(&s, "expiration_date");
}

#[test]
fn buy_requires_a_vendor() {
    let mut s = purchase();
    s.sources[0].vendor_id = None;
    invalid(&s, "source fields");
}

#[test]
fn buy_excludes_bom_fields() {
    let mut s = purchase();
    s.sources[0].bom_revision_id = Some(key("revision"));
    invalid(&s, "source fields");
}

#[test]
fn transfer_requires_an_origin() {
    let mut s = transfer();
    s.sources[0].src_site_location_id = None;
    invalid(&s, "source fields");
}

#[test]
fn transfer_cannot_return_to_origin() {
    let mut s = transfer();
    s.sources[0].src_site_location_id = Some(s.sites[0].site_location_id.clone());
    invalid(&s, "source fields");
}

#[test]
fn transfer_excludes_vendor() {
    let mut s = transfer();
    s.sources[0].vendor_id = Some(key("vendor"));
    invalid(&s, "source fields");
}

#[test]
fn make_requires_a_bom() {
    let mut s = assembly();
    s.sources[0].bom_id = None;
    invalid(&s, "source fields");
}

#[test]
fn make_excludes_dispatch_site() {
    let mut s = assembly();
    s.sources[0].src_site_location_id = Some(key("site"));
    invalid(&s, "source fields");
}

#[test]
fn source_requires_known_destination() {
    let mut s = purchase();
    s.sources[0].site_location_id = key("lost");
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn transfer_requires_known_origin() {
    let mut s = transfer();
    s.sources[0].src_site_location_id = Some(key("lost"));
    assert!(failure(&s).is_missing_calendar());
}

#[test]
fn negative_minimum_is_invalid() {
    let mut s = purchase();
    s.sources[0].min_order_qty = Decimal::NEGATIVE_ONE;
    assert!(failure(&s).is_infeasible_lot());
}

#[test]
fn maximum_must_be_positive() {
    let mut s = purchase();
    s.sources[0].max_order_qty = Some(Decimal::ZERO);
    assert!(failure(&s).is_infeasible_lot());
}

#[test]
fn multiple_must_be_positive() {
    let mut s = purchase();
    s.sources[0].order_multiple = Some(Decimal::ZERO);
    assert!(failure(&s).is_infeasible_lot());
}

#[test]
fn inactive_sources_still_obey_order_bounds() {
    let mut s = purchase();
    let mut inactive = s.sources[0].clone();
    inactive.id = key("inactive");
    inactive.active = false;
    inactive.min_order_qty = Decimal::TWO;
    inactive.max_order_qty = Some(Decimal::ONE);
    s.sources.push(inactive);
    assert_eq!(failure(&s).item_source_id(), Some(&key("inactive")));
}

#[test]
fn lot_feasibility_only_applies_to_active_sources() -> Result<(), PlanError> {
    let mut s = purchase();
    let mut extra = s.sources[0].clone();
    extra.id = key("future");
    extra.effective_date = Some(day(200));
    extra.order_multiple = Some(Decimal::TWO);
    extra.max_order_qty = Some(Decimal::ONE);
    s.sources.push(extra);
    let e = failure(&s);
    assert!(e.is_infeasible_lot());
    assert_eq!(e.item_source_id(), Some(&key("future")));
    s.sources[1].active = false;
    validate(&s)
}

#[test]
fn make_requires_a_selected_revision() {
    let mut s = assembly();
    s.sources[0].bom_revision_id = None;
    let e = failure(&s);
    assert!(e.is_missing_route());
    assert_eq!(
        e.node(),
        Some(&NodeKey {
            item_id: key("motor"),
            site_location_id: key("site")
        })
    );
}

#[test]
fn revision_must_exist() {
    let mut s = assembly();
    s.boms.clear();
    let e = failure(&s);
    assert!(e.is_missing_route());
    assert_eq!(
        e.node(),
        Some(&NodeKey {
            item_id: key("motor"),
            site_location_id: key("site")
        })
    );
}

#[test]
fn inactive_make_alternative_needs_no_revision() -> Result<(), PlanError> {
    let mut s = assembly();
    let mut alternative = s.sources[0].clone();
    alternative.id = key("inactive");
    alternative.active = false;
    alternative.bom_revision_id = None;
    s.sources.push(alternative);
    validate(&s)
}

#[test]
fn expired_make_alternative_needs_no_stock_rate_but_still_needs_feasible_lots()
-> Result<(), PlanError> {
    let mut s = assembly();
    let mut alternative = s.sources[0].clone();
    alternative.id = key("expired");
    alternative.expiration_date = Some(day(-1));
    alternative.parent_stock_rate = None;
    s.sources.push(alternative);
    validate(&s)?;
    s.sources[2].order_multiple = Some(Decimal::TWO);
    s.sources[2].max_order_qty = Some(Decimal::ONE);
    assert!(failure(&s).is_infeasible_lot());
    Ok(())
}

#[test]
fn unplanned_make_needs_no_revision_even_when_building_the_graph() -> Result<(), PlanError> {
    let mut s = assembly();
    s.policies[0].planning_method = PlanningMethod::None;
    s.sources[0].bom_revision_id = None;
    validate(&s)
}

#[test]
fn only_selected_make_routes_validate_component_values() -> Result<(), PlanError> {
    let mut s = assembly();
    s.policies[0].planning_method = PlanningMethod::None;
    s.boms[0].components[0].comp_rate = Decimal::ZERO;
    validate(&s)?;
    s.policies[0].phantom = true;
    invalid_qty(&s, "comp_rate", Decimal::ZERO);
    Ok(())
}

#[test]
fn out_of_scope_make_needs_no_revision() -> Result<(), PlanError> {
    let mut s = assembly();
    s.sites[0].subsidiary_id = key("other");
    s.boms.clear();
    validate(&s)
}

#[test]
fn revision_must_match_the_source_bom() {
    let mut s = assembly();
    s.boms[0].bom_id = key("other");
    invalid(&s, "bom_revision_id");
}

#[test]
fn revision_must_match_the_production_site() {
    let mut s = assembly();
    s.boms[0].site_location_id = key("other");
    invalid(&s, "bom_revision_id");
}

#[test]
fn make_requires_parent_stock_rate() {
    let mut s = assembly();
    s.sources[0].parent_stock_rate = None;
    invalid(&s, "parent_stock_rate");
}

#[test]
fn shared_revision_still_requires_each_parents_stock_rate() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let first = f.item("motor");
    let second = f.item("spare");
    let revision = f.bom(&first);
    f.make(&first, &revision, 1);
    f.make(&second, &revision, 1);
    let mut s = f.build();
    validate(&s)?;
    s.sources[1].parent_stock_rate = None;
    invalid(&s, "parent_stock_rate");
    Ok(())
}

#[test]
fn parent_stock_rate_must_be_positive() {
    let mut s = assembly();
    s.sources[0].parent_stock_rate = Some(Decimal::ZERO);
    invalid_qty(&s, "parent_stock_rate", Decimal::ZERO);
}

#[test]
fn component_quantity_must_be_positive() {
    let mut s = assembly();
    s.boms[0].components[0].quantity_per_unit = Decimal::ZERO;
    invalid_qty(&s, "quantity_per_unit", Decimal::ZERO);
}

#[test]
fn component_rate_must_be_positive() {
    let mut s = assembly();
    s.boms[0].components[0].comp_rate = Decimal::ZERO;
    invalid_qty(&s, "comp_rate", Decimal::ZERO);
}

#[test]
fn scrap_allowance_cannot_be_negative() {
    let mut s = assembly();
    s.boms[0].components[0].scrap_allowance_rate = Decimal::NEGATIVE_ONE;
    invalid_qty(&s, "scrap_allowance_rate", Decimal::NEGATIVE_ONE);
}

#[test]
fn source_priority_defaults_to_one_in_older_snapshots() -> serde_json::Result<()> {
    let snapshot = serde_json::to_value(purchase())?;
    assert!(snapshot["sources"][0].get("priority").is_none());
    let restored: PlanningSnapshot = serde_json::from_value(snapshot)?;
    assert_eq!(restored.sources[0].priority, 1);
    Ok(())
}

#[test]
fn source_priority_must_be_positive() {
    let mut s = purchase();
    s.sources[0].priority = 0;
    invalid(&s, "priority");
}

#[test]
fn required_route_needs_an_active_source_touching_the_interval() -> Result<(), PlanError> {
    let mut s = purchase();
    let mut future = s.sources[0].clone();
    future.id = key("future");
    future.effective_date = Some(day(181));
    let mut last = s.sources[0].clone();
    last.id = key("last");
    last.effective_date = Some(day(180));
    last.active = false;
    s.sources[0].expiration_date = Some(day(-1));
    s.sources.extend([future, last]);
    let error = failure(&s);
    assert!(error.is_missing_route(), "{error}");
    assert_eq!(error.node().map(|node| &node.item_id), Some(&key("bolt")));
    s.sources[2].active = true;
    validate(&s)
}

#[test]
fn inactive_route_does_not_cover_mrp() {
    let mut s = purchase();
    s.sources[0].active = false;
    let e = failure(&s);
    assert!(e.is_missing_route());
    assert_eq!(e.node().unwrap().item_id, key("bolt"));
}

#[test]
fn rop_requires_a_route_even_without_demand() -> Result<(), PlanError> {
    let mut s = reorder();
    validate(&s)?;
    s.sources.clear();
    assert!(failure(&s).is_missing_route());
    Ok(())
}

#[test]
fn route_can_start_after_day_zero() -> Result<(), PlanError> {
    let mut s = purchase();
    s.sources[0].effective_date = Some(day(1));
    validate(&s)
}

#[test]
fn route_can_expire_before_the_calculation_end() -> Result<(), PlanError> {
    let mut s = purchase();
    s.sources[0].expiration_date = Some(day(179));
    validate(&s)
}

#[test]
fn two_effective_routes_are_valid() -> Result<(), PlanError> {
    let mut s = purchase();
    let mut second = s.sources[0].clone();
    second.id = key("alternate");
    s.sources.push(second);
    validate(&s)
}

#[test]
fn partial_alternative_can_overlap_either_boundary_or_the_interior() -> Result<(), PlanError> {
    for (start, end) in [(-1, 0), (180, 181), (30, 45)] {
        let mut s = purchase();
        let mut alternative = s.sources[0].clone();
        alternative.id = key("partial");
        alternative.effective_date = Some(day(start));
        alternative.expiration_date = Some(day(end));
        s.sources.push(alternative);
        for _ in 0..2 {
            validate(&s)?;
            s.sources.reverse();
        }
    }
    Ok(())
}

#[test]
fn adjacent_dated_routes_are_accepted() -> Result<(), PlanError> {
    let mut s = purchase();
    let mut second = s.sources[0].clone();
    second.id = key("successor");
    s.sources[0].expiration_date = Some(day(90));
    second.effective_date = Some(day(91));
    s.sources.push(second);
    validate(&s)
}

#[test]
fn competing_make_route_still_requires_a_revision() {
    let mut s = assembly();
    let mut alternative = s.sources[0].clone();
    alternative.id = key("partial");
    alternative.expiration_date = Some(day(0));
    alternative.bom_revision_id = None;
    s.sources.push(alternative);
    assert!(failure(&s).is_missing_route());
}

#[test]
fn phantom_requires_a_make_route() -> Result<(), PlanError> {
    let mut s = assembly();
    s.policies[0].phantom = true;
    validate(&s)?;
    s.policies[1].phantom = true;
    let e = failure(&s);
    assert!(e.is_missing_route());
    assert_eq!(e.node().unwrap().item_id, key("coil"));
    Ok(())
}

#[test]
fn unplanned_node_does_not_require_a_route() -> Result<(), PlanError> {
    let mut s = reservations();
    s.policies[0].planning_method = PlanningMethod::None;
    s.sources.clear();
    validate(&s)
}

#[test]
fn engineering_hold_needs_neither_revision_nor_route() -> Result<(), PlanError> {
    let mut s = assembly();
    s.policies[0].requires_engineering_def = true;
    s.sources[0].bom_revision_id = None;
    s.boms.clear();
    validate(&s)?;
    s.sources.remove(0);
    validate(&s)
}

#[test]
fn planned_parent_requires_component_policy() {
    let mut s = assembly();
    s.policies.pop();
    let e = failure(&s);
    assert!(e.is_missing_policy());
    assert!(!e.is_missing_route());
    assert_eq!(e.node().unwrap().item_id, key("coil"));
}

// No open transfers or stock at the origin. Only the route needs this policy.
fn transfer_route() -> PlanningSnapshot {
    let mut f = SnapshotBuilder::default();
    let destination = f.item("bolt");
    let calendar = f.calendar(31);
    let site = f.site(&calendar);
    let origin = f.item_at("bolt", &site);
    f.transfer(&destination, &site, 1);
    f.buy(&origin, 2);
    f.build()
}

#[test]
fn consolidated_transfer_needs_origin_policy_even_across_subsidiaries() {
    let mut s = transfer_route();
    s.scope_subsidiary_id = None;
    s.sites[1].subsidiary_id = key("other");
    s.policies.pop();
    let e = failure(&s);
    assert!(e.is_missing_policy());
    assert_eq!(
        e.node(),
        Some(&NodeKey {
            item_id: key("bolt"),
            site_location_id: s.sites[1].site_location_id.clone(),
        })
    );
}

#[test]
fn scoped_transfer_only_needs_an_in_scope_origin_policy() -> Result<(), PlanError> {
    let mut s = transfer_route();
    s.policies.pop();
    assert!(failure(&s).is_missing_policy());
    s.sites[1].subsidiary_id = key("other");
    validate(&s)
}

#[test]
fn unplanned_parent_does_not_require_component_policy() -> Result<(), PlanError> {
    let mut s = assembly();
    s.policies[0].planning_method = PlanningMethod::None;
    s.policies.pop();
    validate(&s)
}

#[test]
fn demand_requires_policy() {
    let mut s = reservations();
    s.demands[0].node.item_id = key("unknown");
    assert!(failure(&s).is_missing_policy());
}

#[test]
fn receipt_requires_policy() {
    let mut s = reservations();
    s.supplies[0].node.item_id = key("unknown");
    assert!(failure(&s).is_missing_policy());
}

#[test]
fn opening_stock_requires_policy() {
    let mut s = reservations();
    s.opening_stock[0].node.item_id = key("unknown");
    assert!(failure(&s).is_missing_policy());
}

#[test]
fn blocked_stock_requires_policy() {
    let mut s = reservations();
    s.blocked_inventory[0].node.item_id = key("unknown");
    assert!(failure(&s).is_missing_policy());
}

#[test]
fn free_stock_cannot_be_negative() {
    let mut s = reservations();
    s.opening_stock[0].free_qty = Decimal::NEGATIVE_ONE;
    invalid_qty(&s, "free_qty", Decimal::NEGATIVE_ONE);
}

fn expiring_stock(last_day: i32, free_qty: Decimal) -> PlanningSnapshot {
    let mut s = reservations();
    s.opening_stock[0].expiring.insert(
        key("lot"),
        ExpiringStock {
            last_usable_date: day(last_day),
            free_qty,
        },
    );
    s
}

#[test]
fn expiring_stock_requires_positive_free_qty() {
    for qty in [Decimal::ZERO, Decimal::NEGATIVE_ONE] {
        invalid_qty(&expiring_stock(0, qty), "expiring.free_qty", qty);
    }
}

#[test]
fn expiring_stock_must_be_usable_on_the_snapshot_date() {
    invalid(&expiring_stock(-1, Decimal::ONE), "last_usable_date");
}

#[test]
fn expiring_stock_requires_one_last_usable_date_across_pools() -> Result<(), PlanError> {
    let mut s = expiring_stock(0, Decimal::ONE);
    let mut other = s.opening_stock[0].clone();
    other.node.demand_pool_id = key("project");
    other.hard_inventory.clear();
    s.opening_stock.push(other);
    validate(&s)?;

    s.opening_stock[1]
        .expiring
        .get_mut(&key("lot"))
        .expect("the cloned stock contains the same lot")
        .last_usable_date = day(1);
    invalid(&s, "last_usable_date");
    s.opening_stock.reverse();
    invalid(&s, "last_usable_date");
    Ok(())
}

#[test]
fn hard_stock_cannot_be_negative() {
    let mut s = reservations();
    *s.opening_stock[0]
        .hard_inventory
        .values_mut()
        .next()
        .unwrap() = Decimal::NEGATIVE_ONE;
    invalid_qty(&s, "inventory quantity", Decimal::NEGATIVE_ONE);
}

#[test]
fn blocked_stock_cannot_be_negative() {
    let mut s = reservations();
    s.blocked_inventory[0].quantity = Decimal::NEGATIVE_ONE;
    invalid_qty(&s, "inventory quantity", Decimal::NEGATIVE_ONE);
}

#[test]
fn receipt_cannot_be_negative() {
    let mut s = reservations();
    s.supplies[0].remaining_qty = Decimal::NEGATIVE_ONE;
    invalid_qty(&s, "remaining_qty", Decimal::NEGATIVE_ONE);
}

#[test]
fn received_quantity_cannot_be_negative() {
    let mut s = reservations();
    s.supplies[0].received_qty = Decimal::NEGATIVE_ONE;
    invalid_qty(&s, "received_qty", Decimal::NEGATIVE_ONE);
}

#[test]
fn row_55_withheld_quantity_cannot_be_negative() {
    let mut s = reservations();
    s.supplies[0].withheld_qty = Decimal::NEGATIVE_ONE;
    invalid_qty(&s, "withheld_qty", Decimal::NEGATIVE_ONE);
}

#[test]
fn purchase_cannot_be_started() {
    let mut s = reservations();
    s.supplies[0].started = true;
    invalid(&s, "started");
}

#[test]
fn demand_must_be_positive() {
    let mut s = reservations();
    s.demands[0].quantity = Decimal::ZERO;
    invalid_qty(&s, "demand quantity", Decimal::ZERO);
}

#[test]
fn only_sales_can_retain_nonnegative_fulfilled_quantities() {
    let mut s = reservations();
    s.demands[0].fulfilled_qty = Decimal::NEGATIVE_ONE;
    invalid_qty(&s, "fulfilled_qty", Decimal::NEGATIVE_ONE);

    let mut s = transfer();
    s.demands[0].fulfilled_qty = Decimal::ONE;
    invalid(&s, "fulfilled_qty");
}

#[test]
fn forecast_buckets_are_unique_and_cannot_carry_reservations() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("gear");
    b.buy(&item, 0);
    let forecast = b.forecast(&item, 4, 1);
    let stock = b.hard_inventory(&item, 1);
    b.hard_allocation(&stock, &forecast, 1);
    b.forecast(&item, 2, 1);
    let mut s = b.build();
    invalid(&s, "duplicate forecast bucket");
    s.demands.pop();
    invalid(&s, "allocation demand");
}

#[test]
fn allocation_must_be_positive() {
    let mut s = reservations();
    s.hard_allocations[0].open_qty = Decimal::ZERO;
    invalid_qty(&s, "open_qty", Decimal::ZERO);
}

#[test]
fn u2_future_sale_cannot_enable_a_reserved_job() {
    let mut b = SnapshotBuilder::default();
    let a = b.item("A");
    let motor = b.item("motor");
    b.buy(&a, 0);
    let sale = b.sale(&a, 1, 1);
    let job = b.work_order(&a, 1, 2, 3, Some(1));
    b.hard_allocation(&job, &sale, 1);
    let ordinary = b.sale(&motor, 2, 2);
    let stock = b.hard_inventory(&motor, 1);
    b.hard_allocation(&stock, &ordinary, 1);
    b.po(&motor, 1, 2);
    let mut s = b.build();
    s.display_horizon_date = day(1);
    s.calc_horizon_date = day(1);
    s.policies[1].planning_method = PlanningMethod::None;
    s.demands[1].enables_supply = Some(EnabledSupply::WorkOrder(s.supplies[0].id.clone()));

    invalid(&s, "enables_supply");
}

#[test]
fn u2_sales_releases_and_forecasts_cannot_enable_a_job() {
    let mut b = SnapshotBuilder::default();
    let item = b.item("motor");
    b.buy(&item, 0);
    b.work_order(&item, 1, 2, 3, Some(1));
    b.sales_release(&item, 1, 2);
    b.forecast(&item, 1, 2);
    let mut s = b.build();
    for i in 0..2 {
        s.demands[i].enables_supply = Some(EnabledSupply::WorkOrder(s.supplies[0].id.clone()));
        invalid(&s, "enables_supply");
        s.demands[i].enables_supply = None;
    }
}

#[test]
fn enabled_supply_requires_matching_type_and_id() {
    let mut s = transfer();
    s.demands[0].enables_supply = Some(EnabledSupply::TransferAwaitingDispatch(key("missing")));
    invalid(&s, "enables_supply");
}

fn linked_demands() -> PlanningSnapshot {
    let mut f = SnapshotBuilder::default();
    let output = f.item("motor");
    let input = f.item("coil");
    f.buy(&output, 1);
    f.buy(&input, 1);
    let job = f.work_order(&output, 1, 1, 2, Some(1));
    f.work_order_input(&job, &input, 2, 1);
    let firm_planned_order = f.firm_planned_order(&output, 1, 2, OrderType::Work);
    f.firm_planned_order_line(&firm_planned_order, &input, 2, 1);
    let calendar = f.calendar(31);
    let site = f.site(&calendar);
    let destination = f.item_at("coil", &site);
    f.buy(&destination, 1);
    f.transfer_awaiting_dispatch("line", &destination, &input.site_location_id, 1, 2, 3);
    f.build()
}

fn check_required_link(index: usize, wrong: usize) -> Result<(), PlanError> {
    let mut s = linked_demands();
    validate(&s)?;
    s.demands[index].enables_supply = None;
    invalid(&s, "enables_supply");
    // The target exists, but its type cannot be enabled by this input.
    s.demands[index].enables_supply = s.demands[wrong].enables_supply.clone();
    invalid(&s, "enables_supply");
    Ok(())
}

#[test]
fn work_order_input_must_enable_work_order() -> Result<(), PlanError> {
    check_required_link(0, 1)
}

#[test]
fn firm_planned_order_line_must_enable_firm_planned_order() -> Result<(), PlanError> {
    check_required_link(1, 2)
}

#[test]
fn transfer_dispatch_must_enable_awaiting_leg() -> Result<(), PlanError> {
    check_required_link(2, 0)
}

#[test]
fn planned_order_is_not_a_receipt() {
    let mut s = transfer();
    s.supplies[0].supply_type = SupplyType::PlannedOrder;
    invalid(&s, "supply type");
}

#[test]
fn inventory_must_use_stock_rows() {
    let mut s = transfer();
    s.supplies[0].supply_type = SupplyType::Inventory;
    invalid(&s, "supply type");
}

#[test]
fn snapshot_excludes_planned_work_order_inputs() {
    let mut s = transfer();
    s.demands[0].demand = DemandRef::PlannedWorkOrder(PlannedOrderId(1));
    invalid(&s, "demand type");
}

#[test]
fn snapshot_excludes_planned_transfer_dispatches() {
    let mut s = transfer();
    s.demands[0].demand = DemandRef::PlannedTransferOrder(PlannedOrderId(1));
    invalid(&s, "demand type");
}

#[test]
fn demand_cannot_enable_a_planned_order() {
    let mut s = reservations();
    s.demands[0].enables_supply = Some(EnabledSupply::PlannedOrder(PlannedOrderId(1)));
    invalid(&s, "enables_supply");
}

#[test]
fn allocation_cannot_reserve_a_planned_order() {
    let mut s = reservations();
    s.hard_allocations[0].supply = SupplyRef::Planned(PlannedOrderId(1));
    invalid(&s, "allocation supply");
}

#[test]
fn parent_must_be_an_existing_demand() -> Result<(), PlanError> {
    let mut s = reservations();
    s.demands[1].parent = Some(s.demands[0].demand.clone());
    validate(&s)?;
    s.demands[1].parent = Some(DemandRef::Forecast(key("lost")));
    invalid(&s, "parent");
    Ok(())
}

#[test]
fn allocation_requires_existing_supply() {
    let mut s = reservations();
    s.hard_allocations[0].supply = SupplyRef::External {
        supply_type: SupplyType::WorkOrder,
        id: s.supplies[0].id.clone(),
    };
    invalid(&s, "allocation supply");
}

#[test]
fn allocation_cannot_lock_free_stock() {
    let mut s = reservations();
    s.hard_allocations[0].supply = SupplyRef::AggregatedInventory(s.opening_stock[0].node.clone());
    invalid(&s, "allocation supply");
}

#[test]
fn allocation_requires_existing_demand() {
    let mut s = reservations();
    s.hard_allocations[0].demand = DemandRef::SalesOrderLine(key("lost"));
    invalid(&s, "allocation demand");
}

#[test]
fn allocation_cannot_cross_pools() {
    let mut s = reservations();
    s.blocked_inventory[0].node.demand_pool_id = key("project");
    invalid(&s, "allocation item, site or pool");
}

#[test]
fn allocation_cannot_cross_items() {
    let mut f = SnapshotBuilder::default();
    let a = f.item("bolt");
    let b = f.item("nut");
    f.buy(&a, 1);
    f.buy(&b, 1);
    let po = f.po(&a, 2, 1);
    let sale = f.sale(&a, 2, 1);
    f.hard_allocation(&po, &sale, 2);
    let mut s = f.build();
    s.demands[0].node = b;
    invalid(&s, "allocation item, site or pool");
}

#[test]
fn allocation_cannot_cross_sites() {
    let mut f = SnapshotBuilder::default();
    let calendar = f.calendar(31);
    let site = f.site(&calendar);
    let a = f.item("bolt");
    let b = f.item_at("bolt", &site);
    f.buy(&a, 1);
    f.buy(&b, 1);
    let po = f.po(&a, 2, 1);
    let sale = f.sale(&a, 2, 1);
    f.hard_allocation(&po, &sale, 2);
    let mut s = f.build();
    s.demands[0].node = b;
    invalid(&s, "allocation item, site or pool");
}

#[test]
fn split_portions_cannot_exceed_one_receipt() {
    let mut s = reservations();
    s.supplies[0].remaining_qty = Decimal::from(3);
    invalid(&s, "supply allocation total");
}

#[test]
fn reservations_across_supply_types_cannot_exceed_demand() {
    let mut s = reservations();
    s.demands[0].quantity = Decimal::from(4);
    invalid(&s, "demand allocation total");
}

#[test]
fn blocked_stock_is_limited_by_its_own_balance() {
    let mut s = reservations();
    s.blocked_inventory[0].quantity = Decimal::ZERO;
    invalid(&s, "supply allocation total");
}

#[test]
fn scope_exempts_foreign_routes_only_in_scoped_runs() -> Result<(), PlanError> {
    let mut s = transfer();
    s.sites[1].subsidiary_id = key("other");
    s.sources.pop();
    validate(&s)?;
    s.scope_subsidiary_id = None;
    assert!(failure(&s).is_missing_route());
    Ok(())
}

#[test]
fn scope_exempts_foreign_policies_but_checks_foreign_quantities() -> Result<(), PlanError> {
    let mut s = transfer();
    s.sites[1].subsidiary_id = key("other");
    s.policies.pop();
    validate(&s)?;
    let mut consolidated = s.clone();
    consolidated.scope_subsidiary_id = None;
    assert!(failure(&consolidated).is_missing_policy());
    s.demands[0].quantity = Decimal::ZERO;
    invalid_qty(&s, "demand quantity", Decimal::ZERO);
    Ok(())
}

#[test]
fn cycle_is_a_validation_error() {
    let mut s = assembly();
    s.boms[0].components[0].component_item_id = key("motor");
    let e = failure(&s);
    assert!(e.is_cycle());
    assert_eq!(e.cycle_path().unwrap()[0].item_id, key("motor"));
}

#[test]
fn multiple_duplicate_keys_report_the_smallest_in_either_order() {
    let mut s = assembly();
    s.sources.extend_from_within(..);
    let smallest = s.sources[0].id.clone();
    for _ in 0..2 {
        let e = failure(&s);
        assert_eq!(e.duplicate_key(), Some(("source", &smallest)));
        s.sources.reverse();
    }
}

#[test]
fn first_error_is_stable_for_shuffled_master_data() {
    let mut s = assembly();
    s.policies[0].safety_stock_qty = Decimal::NEGATIVE_ONE;
    s.policies[1].period_order_days = Some(0);
    for _ in 0..2 {
        invalid(&s, "period_order_days");
        s.policies.reverse();
        s.sources.reverse();
    }
}

#[test]
fn component_order_does_not_change_the_first_invalid_quantity() {
    let mut s = assembly();
    let mut other = s.boms[0].components[0].clone();
    other.bom_operation_line_id = key("other");
    s.boms[0].components.push(other);
    s.boms[0].components[0].comp_rate = Decimal::ZERO;
    s.boms[0].components[1].quantity_per_unit = Decimal::NEGATIVE_ONE;
    for _ in 0..2 {
        invalid_qty(&s, "comp_rate", Decimal::ZERO);
        s.boms[0].components.reverse();
    }
}

#[test]
fn split_allocation_errors_are_stable_when_portions_are_reversed() {
    let mut s = reservations();
    s.hard_allocations[2].open_qty = Decimal::from(3);
    s.hard_allocations[3].open_qty = Decimal::ZERO;
    for _ in 0..2 {
        invalid(&s, "demand allocation total");
        s.hard_allocations.reverse();
        s.demands.reverse();
    }
}

#[test]
fn stored_receipt_source_must_exist_at_the_same_item_and_site() -> Result<(), PlanError> {
    let mut f = SnapshotBuilder::default();
    let item = f.item("bolt");
    let other = f.item("gear");
    let calendar = f.calendar(127);
    let site = f.site(&calendar);
    let remote = f.item_at("bolt", &site);
    let old = f.buy(&item, 1);
    f.buy(&item, 2);
    let wrong_item = f.buy(&other, 1);
    let wrong_site = f.buy(&remote, 1);
    f.firm_planned_order(&item, 1, 2, OrderType::Purchase);
    let mut s = f.build();
    s.sources[0].active = false;
    s.sources[0].expiration_date = Some(day(-1));
    s.supplies[0].item_source_id = Some(old);
    validate(&s)?;
    for id in [key("missing"), wrong_item, wrong_site] {
        s.supplies[0].item_source_id = Some(id);
        invalid(&s, "item_source_id");
    }
    Ok(())
}
