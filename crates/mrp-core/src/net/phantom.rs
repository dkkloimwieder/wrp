//! Expand nonstock needs before matching supply (section 4.3, item 1).

use std::ops::Range;

use super::{
    Catalog, PlanState,
    explode::{self, ComponentParent},
    state::PoolState,
};
use crate::{ItemSource, PlanError};

/// Expand one level now. Nested phantoms expand in their own graph turn.
pub(super) fn expand<'a, 's>(
    plan: &mut PlanState<'s>,
    pool: &PoolState<'_>,
    requirements: Range<usize>,
    catalog: &Catalog<'s>,
    source: impl Fn(chrono::NaiveDate) -> Result<&'a ItemSource, PlanError>,
) -> Result<(), PlanError> {
    for row in &plan.result.requirements[requirements] {
        explode::components(
            &mut plan.pending,
            &mut plan.rows,
            catalog,
            source(row.need_date)?,
            ComponentParent {
                origin: explode::Parent::Phantom(
                    row,
                    &plan.keys[row.id.slot() - plan.completed.len()].path(),
                ),
                node: &row.node,
                basis: pool.phantom_basis[&row.id],
                need_date: row.need_date,
                priority: pool.requirement_priority[&row.id],
            },
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use rust_decimal::Decimal;

    use crate::{
        ActionTarget, ActionType, DemandRef, EnabledSupply, ExtKey, PeggingType, PlanError,
        PlanningSnapshot, PoolNodeKey, SupplyRef,
        fixture::{SnapshotBuilder, day},
        net::tests::net,
    };

    struct Kit {
        b: SnapshotBuilder,
        kit: PoolNodeKey,
        bolt: PoolNodeKey,
        plate: PoolNodeKey,
        bolt_line: ExtKey,
        plate_line: ExtKey,
    }

    fn kit() -> Kit {
        let mut b = SnapshotBuilder::default();
        let kit = b.item("kit");
        let bolt = b.item("bolt");
        let plate = b.item("plate");
        let bom = b.bom(&kit);
        let bolt_line = b.component(&bom, &bolt, 2);
        let plate_line = b.component(&bom, &plate, 1);
        b.make(&kit, &bom, 9);
        b.buy(&bolt, 1);
        b.buy(&plate, 2);
        Kit {
            b,
            kit,
            bolt,
            plate,
            bolt_line,
            plate_line,
        }
    }

    fn with_phantoms(b: SnapshotBuilder, items: &[&PoolNodeKey]) -> PlanningSnapshot {
        let mut snapshot = b.build();
        for policy in &mut snapshot.policies {
            policy.phantom = items.iter().any(|node| {
                node.item_id == policy.item_id && node.site_location_id == policy.site_location_id
            });
        }
        snapshot
    }

    #[test]
    fn kit_sale_expands_on_the_sale_date_and_only_leaves_net() -> Result<(), PlanError> {
        let mut f = kit();
        let sale = f.b.sale(&f.kit, 10, 5);
        f.b.free_stock(&f.kit, 10);
        let stock = f.b.free_stock(&f.bolt, 5);
        let result = net(&with_phantoms(f.b, &[&f.kit]))?;

        assert_eq!(result.requirements.len(), 3);
        let parent = &result.requirements[0];
        assert_eq!(parent.node, f.kit);
        assert_eq!(parent.demand, sale);
        assert_eq!(parent.required_qty, Decimal::TEN);
        assert_eq!(parent.uncovered_qty, Decimal::TEN);
        assert_eq!(parent.covered_on_time_qty, Decimal::ZERO);
        assert_eq!(parent.covered_late_qty, Decimal::ZERO);
        assert_eq!(parent.projected_coverage_date, None);
        assert!(!parent.at_risk);
        assert_eq!(result.pegs(parent.id).count(), 0);
        assert_eq!(result.planned_orders_for_node(&f.kit).count(), 0);

        for (leaf, node, line, quantity) in [
            (&result.requirements[1], &f.bolt, f.bolt_line, 20),
            (&result.requirements[2], &f.plate, f.plate_line, 10),
        ] {
            assert_eq!(&leaf.node, node);
            assert_eq!(leaf.required_qty, Decimal::from(quantity));
            assert_eq!(leaf.need_date, day(5));
            assert_eq!(leaf.demand, sale);
            assert_eq!(leaf.bom_operation_line_id, Some(line));
            assert_eq!(leaf.enables_supply, None);
            assert_eq!(leaf.parent_requirement_id, Some(parent.id));
        }
        assert_eq!(result.peggings[0].supply, stock);
        assert_eq!(result.planned_orders.len(), 2);
        assert_eq!(result.planned_orders[0].node, f.bolt);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(15));
        assert_eq!(result.planned_orders[1].node, f.plate);
        assert_eq!(result.planned_orders[1].quantity, Decimal::TEN);
        Ok(())
    }

    #[test]
    fn phantom_below_make_retains_the_planned_work_order_and_release_date() -> Result<(), PlanError>
    {
        let mut f = kit();
        let parent = f.b.item("machine");
        let bom = f.b.bom(&parent);
        let line = f.b.component(&bom, &f.kit, 3);
        f.b.make(&parent, &bom, 4);
        f.b.sale(&parent, 2, 10);
        let result = net(&with_phantoms(f.b, &[&f.kit]))?;
        let work = &result.planned_orders[0];
        assert_eq!(work.node, parent);
        assert_eq!(work.release_date, day(6));
        assert_eq!(result.requirements.len(), 4);
        let kit = &result.requirements[1];
        assert_eq!(kit.node, f.kit);
        assert_eq!(kit.required_qty, Decimal::from(6));
        assert_eq!(kit.bom_operation_line_id, Some(line));
        assert_eq!(kit.parent_requirement_id, None);
        assert_eq!(result.pegs(kit.id).count(), 0);
        for row in &result.requirements[1..] {
            assert_eq!(row.demand, DemandRef::PlannedWorkOrder(work.id));
            assert_eq!(
                row.enables_supply,
                Some(EnabledSupply::PlannedOrder(work.id))
            );
            assert_eq!(row.need_date, day(6));
        }
        for leaf in &result.requirements[2..] {
            assert_eq!(leaf.parent_requirement_id, Some(kit.id));
        }
        Ok(())
    }

    #[test]
    fn existing_job_dependency_survives_phantom_expansion() -> Result<(), PlanError> {
        let mut f = kit();
        let parent = f.b.item("machine");
        f.b.buy(&parent, 1);
        let job = f.b.work_order(&parent, 1, 1, 8, Some(7));
        let input = f.b.work_order_input(&job, &f.kit, 2, 3);
        let SupplyRef::External { id, .. } = job else {
            unreachable!("the fixture must return an external work order");
        };
        let result = net(&with_phantoms(f.b, &[&f.kit]))?;
        assert_eq!(result.requirements.len(), 3);
        for leaf in &result.requirements[1..] {
            assert_eq!(leaf.demand, input);
            assert_eq!(
                leaf.enables_supply,
                Some(EnabledSupply::WorkOrder(id.clone()))
            );
            assert_eq!(leaf.parent_requirement_id, Some(result.requirements[0].id));
            assert_eq!(leaf.need_date, day(3));
        }
        Ok(())
    }

    #[test]
    fn future_retained_job_plans_its_phantom_leaves_beyond_the_horizon() -> Result<(), PlanError> {
        let mut f = kit();
        let parent = f.b.item("machine");
        f.b.buy(&parent, 1);
        let sale = f.b.sale(&parent, 1, 1);
        let job = f.b.work_order(&parent, 1, 3, 4, Some(1));
        f.b.hard_allocation(&job, &sale, 1);
        let input = f.b.work_order_input(&job, &f.kit, 2, 3);
        let purchase = f.b.po(&f.bolt, 4, 2);
        let mut snapshot = with_phantoms(f.b, &[&f.kit]);
        snapshot.policies[1].combine_days = 0; // Bolt needs are netted separately.
        snapshot.display_horizon_date = day(1);
        snapshot.calc_horizon_date = day(1);
        let result = crate::plan(&snapshot)?;
        let bolt = result
            .requirements_for_demand(&input)
            .find(|row| row.node == f.bolt)
            .expect("bolt leaf");
        let peg = result.pegs(bolt.id).next().expect("bolt peg");
        assert_eq!(peg.supply, purchase);
        assert_eq!(peg.pegged_qty, Decimal::from(4));
        let lot = result
            .planned_orders_for_node(&f.plate)
            .next()
            .expect("plate lot");
        assert_eq!(lot.quantity, Decimal::TWO);
        assert_eq!(lot.available_date, day(3));
        Ok(())
    }

    #[test]
    fn nested_phantoms_link_each_level_and_multiply_quantities() -> Result<(), PlanError> {
        let mut f = kit();
        let outer = f.b.item("bundle");
        let bom = f.b.bom(&outer);
        f.b.component(&bom, &f.kit, 3);
        f.b.make(&outer, &bom, 2);
        let sale = f.b.sale(&outer, 4, 7);
        let result = net(&with_phantoms(f.b, &[&outer, &f.kit]))?;
        assert_eq!(result.requirements.len(), 4);
        let bundle = &result.requirements[0];
        let inner = &result.requirements[1];
        assert_eq!(bundle.node, outer);
        assert_eq!(bundle.parent_requirement_id, None);
        assert_eq!(inner.node, f.kit);
        assert_eq!(inner.parent_requirement_id, Some(bundle.id));
        assert_eq!(inner.required_qty, Decimal::from(12));
        assert_eq!(result.pegs(bundle.id).count(), 0);
        assert_eq!(result.pegs(inner.id).count(), 0);
        assert_eq!(result.requirements[2].required_qty, Decimal::from(24));
        assert_eq!(result.requirements[3].required_qty, Decimal::from(12));
        for leaf in &result.requirements[2..] {
            assert_eq!(leaf.parent_requirement_id, Some(inner.id));
        }
        for row in &result.requirements {
            assert_eq!(row.need_date, day(7));
            assert_eq!(row.demand, sale);
        }
        Ok(())
    }

    #[test]
    fn nested_phantoms_round_only_the_display_quantity_of_the_inner_kit() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let outer = b.item("outer");
        let inner = b.item("inner");
        let bolt = b.item("bolt");
        let outer_bom = b.bom(&outer);
        b.component(&outer_bom, &inner, 1);
        b.make(&outer, &outer_bom, 1);
        let inner_bom = b.bom(&inner);
        b.component(&inner_bom, &bolt, 3);
        b.make(&inner, &inner_bom, 1);
        b.buy(&bolt, 1);
        b.sale(&outer, 2, 5);
        let stock = b.free_stock(&bolt, 2);
        let mut snapshot = with_phantoms(b, &[&outer, &inner]);
        snapshot.sources[0].parent_stock_rate = Some(Decimal::from(3));

        let result = net(&snapshot)?;
        let inner_row = &result.requirements[1];
        assert_eq!(inner_row.node, inner);
        assert_eq!(inner_row.required_qty, Decimal::new(666_667, 6));
        // Two thirds of an inner kit at three bolts each consumes exactly two bolts.
        let leaf = &result.requirements[2];
        assert_eq!(leaf.node, bolt);
        assert_eq!(leaf.required_qty, Decimal::from(2));
        assert_eq!(result.peggings[0].supply, stock);
        assert!(result.planned_orders.is_empty());
        Ok(())
    }

    #[test]
    fn repeated_kit_lines_order_identical_leaf_keys_by_parent_id() -> Result<(), PlanError> {
        let mut f = kit();
        let machine = f.b.item("machine");
        let bom = f.b.bom(&machine);
        let first = f.b.component(&bom, &f.kit, 3);
        let second = f.b.component(&bom, &f.kit, 1);
        f.b.make(&machine, &bom, 2);
        f.b.sale(&machine, 2, 8);
        f.b.po(&f.bolt, 5, 6);
        f.b.po(&f.bolt, 4, 6);
        let mut snapshot = with_phantoms(f.b, &[&f.kit]);
        let result = net(&snapshot)?;
        let rows = &result.requirements;
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[1].bom_operation_line_id, Some(first));
        assert_eq!(rows[2].bom_operation_line_id, Some(second));
        let work = result.planned_orders[0].id;
        for (leaf, line, parent, qty) in [
            (&rows[3], &f.bolt_line, rows[1].id, 12),
            (&rows[4], &f.bolt_line, rows[2].id, 4),
            (&rows[5], &f.plate_line, rows[1].id, 6),
            (&rows[6], &f.plate_line, rows[2].id, 2),
        ] {
            assert_eq!(leaf.demand, DemandRef::PlannedWorkOrder(work));
            assert_eq!(leaf.bom_operation_line_id.as_ref(), Some(line));
            assert_eq!(leaf.parent_requirement_id, Some(parent));
            assert_eq!(leaf.required_qty, Decimal::from(qty));
        }
        snapshot.policies.reverse();
        snapshot.sources.reverse();
        snapshot.supplies.reverse();
        snapshot.boms.reverse();
        for bom in &mut snapshot.boms {
            bom.components.reverse();
        }
        assert_eq!(net(&snapshot)?, result);
        Ok(())
    }

    #[test]
    fn snapshot_links_and_hard_pegs_exclude_repeated_phantom_leaves() -> Result<(), PlanError> {
        let mut b = SnapshotBuilder::default();
        let kit = b.item("kit");
        let bolt = b.item("bolt");
        let bom = b.bom(&kit);
        let first = b.component(&bom, &bolt, 2);
        let second = b.component(&bom, &bolt, 3);
        b.make(&kit, &bom, 1);
        b.buy(&bolt, 1);
        let parent = b.sale(&bolt, 1, 9);
        let sale = b.sale(&kit, 2, 4);
        let direct = b.sale(&bolt, 1, 4);
        let hard = b.hard_inventory(&bolt, 1);
        b.hard_allocation(&hard, &direct, 1);
        let mut snapshot = with_phantoms(b, &[&kit]);
        snapshot.demands[1].parent = Some(parent.clone());
        snapshot.demands[2].parent = Some(sale.clone());

        let result = net(&snapshot)?;
        let rows = &result.requirements;
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].node, kit);
        assert_eq!(rows[4].demand, parent);
        assert_eq!(rows[0].parent_requirement_id, Some(rows[4].id));
        for (leaf, line, qty) in [(&rows[1], first, 4), (&rows[2], second, 6)] {
            assert_eq!(leaf.demand, sale);
            assert_eq!(leaf.bom_operation_line_id, Some(line));
            assert_eq!(leaf.parent_requirement_id, Some(rows[0].id));
            assert_eq!(leaf.required_qty, Decimal::from(qty));
        }
        assert_eq!(rows[3].demand, direct);
        assert_eq!(rows[3].parent_requirement_id, Some(rows[0].id));
        let peg = &result.peggings[0];
        assert_eq!(peg.pegging_type, PeggingType::Hard);
        assert_eq!(peg.requirement_id, rows[3].id);
        assert_eq!(peg.supply, hard);
        snapshot.demands.reverse();
        snapshot.boms[0].components.reverse();
        assert_eq!(net(&snapshot)?, result);
        Ok(())
    }

    #[test]
    fn same_day_leaf_and_direct_sale_use_key_order() -> Result<(), PlanError> {
        let mut f = kit();
        let direct = f.b.sale(&f.bolt, 2, 4);
        let sale = f.b.sale(&f.kit, 1, 4);
        let free = f.b.free_stock(&f.bolt, 2);
        let mut snapshot = with_phantoms(f.b, &[&f.kit]);
        snapshot.demands[1].priority = -1;
        snapshot.demands[0].durable_key = "sale:01".into();
        snapshot.demands[1].durable_key = "sale:02".into();
        let result = net(&snapshot)?;
        assert_eq!(result.requirements[1].demand, direct);
        assert_eq!(result.requirements[2].demand, sale);
        assert_eq!(result.peggings[0].requirement_id, result.requirements[1].id);
        assert_eq!(result.peggings[0].supply, free);
        snapshot.demands[1].durable_key = "sale:00".into();
        let reversed = net(&snapshot)?;
        assert_eq!(reversed.requirements[1].demand, sale);
        assert_eq!(
            reversed.peggings[0].requirement_id,
            reversed.requirements[1].id
        );
        assert_eq!(reversed.peggings[0].supply, free);
        Ok(())
    }

    #[test]
    fn only_isolated_components_keep_the_project_pool() -> Result<(), PlanError> {
        let mut f = kit();
        f.kit.demand_pool_id = ExtKey("project".into());
        f.b.sale(&f.kit, 3, 4);
        f.b.free_stock(&f.bolt, 6);
        let common_plates = f.b.free_stock(&f.plate, 3);
        let mut snapshot = with_phantoms(f.b, &[&f.kit]);
        snapshot.policies[1].pool_isolated = true;
        let result = net(&snapshot)?;
        let project_bolt = PoolNodeKey {
            demand_pool_id: f.kit.demand_pool_id,
            ..f.bolt
        };
        assert_eq!(result.requirements[1].node, project_bolt);
        assert_eq!(result.requirements[2].node, f.plate);
        assert_eq!(result.planned_orders.len(), 1);
        assert_eq!(result.planned_orders[0].node, project_bolt);
        assert_eq!(result.planned_orders[0].quantity, Decimal::from(6));
        assert_eq!(result.peggings[1].supply, common_plates);
        Ok(())
    }

    #[test]
    fn phantom_quantity_uses_both_unit_rates_and_scrap() -> Result<(), PlanError> {
        let mut f = kit();
        f.b.sale(&f.kit, 5, 8);
        let mut snapshot = with_phantoms(f.b, &[&f.kit]);
        snapshot.sources[0].parent_stock_rate = Some(Decimal::from(3));
        snapshot.sources[0].min_order_qty = Decimal::TEN;
        let line = &mut snapshot.boms[0].components[0];
        line.comp_rate = Decimal::new(25, 1);
        line.component_yield_pct = Decimal::new(90_909_091, 6);
        let result = net(&snapshot)?;
        // 5 kits * 2 bolts * 2.5 / 3 * 1.1 rounds to 9.166667.
        assert_eq!(
            result.requirements[1].required_qty,
            Decimal::new(9_166_667, 6)
        );
        Ok(())
    }

    #[test]
    fn engineering_hold_leaves_the_phantom_unexpanded() -> Result<(), PlanError> {
        let mut f = kit();
        let sale = f.b.sale(&f.kit, 2, 5);
        f.b.free_stock(&f.kit, 2);
        let mut snapshot = with_phantoms(f.b, &[&f.kit]);
        snapshot.policies[0].requires_engineering_def = true;
        // An available generic BOM must not be expanded on hold.
        let result = net(&snapshot)?;
        assert_eq!(result.requirements.len(), 1);
        let kit = &result.requirements[0];
        assert_eq!(kit.demand, sale);
        assert!(kit.at_risk);
        assert_eq!(kit.projected_coverage_date, None);
        assert_eq!(result.actions.len(), 1);
        let message = &result.actions[0];
        assert_eq!(message.action_type, ActionType::EngineeringHold);
        assert_eq!(message.target, ActionTarget::Requirement(kit.id));
        assert_eq!(message.scheduled_qty, Some(Decimal::from(2)));
        assert_eq!(message.scheduled_date, Some(day(5)));
        assert!(result.peggings.is_empty());
        assert!(result.planned_orders.is_empty());
        Ok(())
    }
}
