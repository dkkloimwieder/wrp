//! Snapshot fixtures and result assertions for planning tests.
//!
//! Dates are signed offsets from Monday, January 5, 2026. Quantities are
//! already in base units. Adjust individual fields on the built snapshot
//! for cases such as lot constraints, calendar exceptions or revised ETAs.
//! The display and calculation horizons default to Day 90 and Day 180.
//! Receipt helpers assume zero goods processing and no revised ETA.
//!
//! ```
//! use mrp_core::fixture::{SnapshotBuilder, day};
//!
//! let mut fixture = SnapshotBuilder::default();
//! let motor = fixture.item("motor");
//! fixture.buy(&motor, 5);
//! fixture.sale(&motor, 10, 2);
//! fixture.po(&motor, 10, 4);
//! let snapshot = fixture.build();
//! assert_eq!(snapshot.demands[0].need_date, day(2));
//! ```

use std::collections::BTreeSet;

use chrono::{NaiveDate, TimeDelta};
use rust_decimal::Decimal;

use crate::{
    ActionMessage, ActionType, BlockedInventory, BomComponentLine, BomRevisionDef, CalendarDef,
    DemandOccurrence, DemandRef, EnabledSupply, ExtKey, HardAllocation, ItemPlanningPolicy,
    ItemSource, LotSizingRule, OpeningStock, OrderType, Pegging, PlannedOrder, PlanningMethod,
    PlanningResult, PlanningSnapshot, PoolNodeKey, ReqId, Requirement, SafetyStockPolicy, SiteDef,
    SourceType, SupplyOccurrence, SupplyRef, SupplyType,
};

mod normalize;
#[doc(inline)]
pub use crate::net::day_table;
#[doc(inline)]
pub use normalize::{NormalizedResult, normalize};

/// Plans a snapshot and reports each completed stage to a benchmark.
///
/// # Errors
/// Returns the same errors as [crate::plan].
pub fn plan_with_stages(
    snapshot: &PlanningSnapshot,
    finished: impl FnMut(&str),
) -> Result<PlanningResult, crate::PlanError> {
    Ok(crate::plan_stages(snapshot, finished)?.into_owned())
}

/// Runs the compact planner with the same timing hooks as [plan_with_stages].
///
/// # Errors
/// Returns the same errors as [crate::plan].
pub fn plan_compact_with_stages(
    snapshot: &PlanningSnapshot,
    finished: impl FnMut(&str),
) -> Result<crate::CompactPlanningResult<'_>, crate::PlanError> {
    crate::plan_stages(snapshot, finished)
}

/// Returns the inline requirement size and total reserved page bytes.
pub fn requirement_storage(result: &crate::CompactPlanningResult<'_>) -> (usize, usize) {
    (
        size_of::<crate::compact::Row>(),
        result.requirements.allocated_bytes(),
    )
}

/// Returns the inline size and allocated page bytes for orders and pegs.
pub fn order_and_peg_storage(result: &crate::CompactPlanningResult<'_>) -> [(usize, usize); 2] {
    [
        (
            size_of::<crate::compact::Order>(),
            result.planned_orders.allocated_bytes(),
        ),
        (
            size_of::<crate::compact::Peg>(),
            result.peggings.allocated_bytes(),
        ),
    ]
}

/// Returns Day 0 plus the signed number of calendar days.
///
/// # Panics
/// Panics if the requested date lies outside the range of `NaiveDate`.
pub fn day(offset: i32) -> NaiveDate {
    const MONDAY: NaiveDate =
        NaiveDate::from_ymd_opt(2026, 1, 5).expect("Day 0 must be a valid date");
    MONDAY + TimeDelta::days(i64::from(offset))
}

fn key(name: &str) -> ExtKey {
    ExtKey(name.to_owned())
}

fn elapsed_days(start: i32, end: i32) -> Option<u32> {
    u32::try_from(end.checked_sub(start)?).ok()
}

/// Builds a single-subsidiary snapshot with one all-days site and the common pool.
#[derive(Debug)]
pub struct SnapshotBuilder {
    snapshot: PlanningSnapshot,
    whole: BTreeSet<ExtKey>,
    sequence: u64,
}

impl Default for SnapshotBuilder {
    fn default() -> Self {
        let subsidiary = key("subsidiary");
        let calendar = key("daily");
        Self {
            sequence: 0,
            whole: BTreeSet::new(),
            snapshot: PlanningSnapshot {
                open_order_tolerance_days: None,
                combine_start: Default::default(),
                round_up_small_needs: false,
                max_plan_rows: None,
                capacity: None,
                snapshot_date: day(0),
                display_horizon_date: day(90),
                calc_horizon_date: day(180),
                common_pool_id: key("common"),
                scope_subsidiary_id: Some(subsidiary.clone()),
                sites: vec![SiteDef {
                    site_location_id: key("site"),
                    subsidiary_id: subsidiary,
                    calendar_id: calendar.clone(),
                }],
                calendars: vec![CalendarDef {
                    id: calendar,
                    workday_mask: 0b111_1111,
                    exceptions: Default::default(),
                }],
                policies: vec![],
                sources: vec![],
                boms: vec![],
                opening_stock: vec![],
                blocked_inventory: vec![],
                supplies: vec![],
                demands: vec![],
                hard_allocations: vec![],
                retained_orders: Default::default(),
            },
        }
    }
}

impl SnapshotBuilder {
    /// Returns the snapshot as assembled, including deliberately invalid test cases.
    pub fn build(mut self) -> PlanningSnapshot {
        for policy in &mut self.snapshot.policies {
            policy.whole_units = self.whole.contains(&policy.item_id);
        }
        for source in &mut self.snapshot.sources {
            source.whole_units = self.whole.contains(&source.item_id);
        }
        self.snapshot
    }

    /// Gives the item whole units at each site, also in rows that follow.
    pub fn whole(&mut self, node: &PoolNodeKey) {
        self.whole.insert(node.item_id.clone());
    }

    fn id(&mut self, prefix: &str) -> ExtKey {
        self.sequence += 1;
        ExtKey(format!("{prefix}-{}", self.sequence))
    }

    /// Adds a weekly calendar with Monday in bit zero.
    pub fn calendar(&mut self, workday_mask: u8) -> ExtKey {
        let id = self.id("calendar");
        self.snapshot.calendars.push(CalendarDef {
            id: id.clone(),
            workday_mask,
            exceptions: Default::default(),
        });
        id
    }

    /// Adds a site to the default subsidiary using the given calendar.
    pub fn site(&mut self, calendar: &ExtKey) -> ExtKey {
        let id = self.id("site");
        self.snapshot.sites.push(SiteDef {
            site_location_id: id.clone(),
            subsidiary_id: self.snapshot.sites[0].subsidiary_id.clone(),
            calendar_id: calendar.clone(),
        });
        id
    }

    /// Adds an MRP policy at the default site and returns its common-pool node.
    pub fn item(&mut self, name: &str) -> PoolNodeKey {
        self.item_at(name, &self.snapshot.sites[0].site_location_id.clone())
    }

    /// Adds a lot-for-lot MRP policy at the given site.
    pub fn item_at(&mut self, name: &str, site: &ExtKey) -> PoolNodeKey {
        let item_id = key(name);
        self.snapshot.policies.push(ItemPlanningPolicy {
            durable_key: format!("{name}\0{}", site.0),
            item_id: item_id.clone(),
            whole_units: false,
            site_location_id: site.clone(),
            planning_method: PlanningMethod::Mrp,
            phantom: false,
            pool_isolated: false,
            requires_engineering_def: false,
            gr_processing_days: 0,
            lot_sizing_rule: LotSizingRule::L4l,
            fixed_order_qty: None,
            period_order_days: None,
            combine_days: 1,
            order_early_days: 0,
            safety_stock_qty: Decimal::ZERO,
            safety_stock_policy: SafetyStockPolicy::Soft,
            reorder_point_qty: None,
            max_stock_qty: None,
            planning_time_fence_days: 0,
            reschedule_in_dampener_days: 0,
            reschedule_out_dampener_days: 0,
            forecast_consume_back_days: 7,
            forecast_consume_fwd_days: 7,
        });
        PoolNodeKey {
            item_id,
            site_location_id: site.clone(),
            demand_pool_id: self.snapshot.common_pool_id.clone(),
        }
    }

    fn source(
        &mut self,
        node: &PoolNodeKey,
        source_type: SourceType,
        lead_time_days: u32,
    ) -> &mut ItemSource {
        let id = self.id("source");
        self.snapshot.sources.push_mut(ItemSource {
            id,
            item_id: node.item_id.clone(),
            whole_units: false,
            site_location_id: node.site_location_id.clone(),
            source_type,
            priority: 1,
            vendor_id: None,
            vendor_calendar_id: None,
            bom_id: None,
            bom_revision_id: None,
            parent_stock_rate: None,
            src_site_location_id: None,
            effective_date: None,
            expiration_date: None,
            lead_time_days,
            lead_time_fixed_days: None,
            lead_time_per_unit_days: None,
            operation_ids: Vec::new(),
            operation_yields: Vec::new(),
            min_order_qty: Decimal::ZERO,
            max_order_qty: None,
            order_multiple: None,
            active: true,
        })
    }

    /// Adds a purchase route using the site's calendar.
    pub fn buy(&mut self, node: &PoolNodeKey, lead_days: u32) -> ExtKey {
        let source = self.source(node, SourceType::Buy, lead_days);
        source.vendor_id = Some(key("vendor"));
        source.id.clone()
    }

    /// Adds a transfer route from the dispatch site to the given node.
    pub fn transfer(&mut self, node: &PoolNodeKey, origin: &ExtKey, transit_days: u32) -> ExtKey {
        let source = self.source(node, SourceType::Transfer, transit_days);
        source.src_site_location_id = Some(origin.clone());
        source.id.clone()
    }

    /// Adds an empty BOM revision at the parent's site.
    pub fn bom(&mut self, parent: &PoolNodeKey) -> ExtKey {
        let id = self.id("revision");
        let bom_id = self.id("bom");
        self.snapshot.boms.push(BomRevisionDef {
            id: id.clone(),
            bom_id,
            site_location_id: parent.site_location_id.clone(),
            components: vec![],
        });
        id
    }

    fn revision(&mut self, id: &ExtKey) -> &mut BomRevisionDef {
        let Some(bom) = self.snapshot.boms.iter_mut().find(|bom| bom.id == *id) else {
            unreachable!("fixture must add BOM revision {id:?} before using it")
        };
        bom
    }

    /// Adds a component to an existing revision with unit conversion one and no scrap.
    pub fn component(
        &mut self,
        revision: &ExtKey,
        child: &PoolNodeKey,
        per_unit: impl Into<Decimal>,
    ) -> ExtKey {
        let id = self.id("component");
        self.revision(revision).components.push(BomComponentLine {
            durable_key: String::new(),
            bom_operation_line_id: id.clone(),
            component_item_id: child.item_id.clone(),
            quantity_per_unit: per_unit.into(),
            comp_rate: Decimal::ONE,
            operation_index: 0,
            variable_consumption: false,
            component_yield_pct: Decimal::ONE_HUNDRED,
        });
        id
    }

    /// Adds a production route selecting an existing revision and a unit stock rate.
    pub fn make(&mut self, node: &PoolNodeKey, revision: &ExtKey, lead_days: u32) -> ExtKey {
        let bom_id = self.revision(revision).bom_id.clone();
        let source = self.source(node, SourceType::Make, lead_days);
        source.bom_id = Some(bom_id);
        source.bom_revision_id = Some(revision.clone());
        source.parent_stock_rate = Some(Decimal::ONE);
        source.id.clone()
    }

    fn stock(&mut self, node: &PoolNodeKey) -> &mut OpeningStock {
        let rows = &mut self.snapshot.opening_stock;
        if let Some(index) = rows.iter().position(|row| row.node == *node) {
            return &mut rows[index];
        }
        rows.push_mut(OpeningStock {
            node: node.clone(),
            free_qty: Decimal::ZERO,
            expiring: Default::default(),
            hard_inventory: Default::default(),
        })
    }

    /// Adds to the unreserved balance at this node.
    pub fn free_stock(&mut self, node: &PoolNodeKey, qty: impl Into<Decimal>) -> SupplyRef {
        let stock = self.stock(node);
        let Some(total) = stock.free_qty.checked_add(qty.into()) else {
            unreachable!("fixture free stock at {node:?} exceeds decimal range")
        };
        stock.free_qty = total;
        SupplyRef::AggregatedInventory(node.clone())
    }

    /// Adds individually reserved nettable inventory.
    pub fn hard_inventory(&mut self, node: &PoolNodeKey, qty: impl Into<Decimal>) -> SupplyRef {
        let inventory_id = self.id("inventory");
        self.stock(node)
            .hard_inventory
            .insert(inventory_id.clone(), qty.into());
        SupplyRef::HardInventory { inventory_id }
    }

    /// Adds individually reserved inspection stock without dated availability.
    pub fn blocked_inventory(&mut self, node: &PoolNodeKey, qty: impl Into<Decimal>) -> SupplyRef {
        let inventory_id = self.id("inventory");
        self.snapshot.blocked_inventory.push(BlockedInventory {
            inventory_id: inventory_id.clone(),
            node: node.clone(),
            quantity: qty.into(),
        });
        SupplyRef::HardInventory { inventory_id }
    }

    fn receipt(
        &mut self,
        supply_type: SupplyType,
        id: ExtKey,
        node: &PoolNodeKey,
        qty: Decimal,
        receipt: i32,
    ) -> &mut SupplyOccurrence {
        self.snapshot.supplies.push_mut(SupplyOccurrence {
            mrp_dates: None,
            durable_key: String::new(),
            supply_type,
            id,
            node: node.clone(),
            remaining_qty: qty,
            received_qty: Decimal::ZERO,
            withheld_qty: Decimal::ZERO,
            start_qty: None,
            started: false,
            fixed_receipt_date: Some(day(receipt)),
            wanted_date: None,
            revised_eta_date: None,
            available_date: (receipt >= 0).then(|| day(receipt)),
            start_date: None,
            remaining_run_days: None,
            gr_processing_days: 0,
            firm_planned_order_type: None,
            src_site_location_id: None,
            item_source_id: None,
            vendor_id: matches!(
                supply_type,
                SupplyType::PurchaseOrderLine | SupplyType::PurchaseOrderLineRelease
            )
            .then(|| key("vendor")),
            bom_id: None,
            vendor_calendar_id: None,
        })
    }

    /// Adds an open purchase line balance with no revised ETA.
    pub fn po(&mut self, node: &PoolNodeKey, qty: impl Into<Decimal>, receipt: i32) -> SupplyRef {
        let id = self.id("po");
        self.receipt(SupplyType::PurchaseOrderLine, id, node, qty.into(), receipt)
            .reference()
    }

    /// Adds an open purchase line without any date, so its receipt is uncertain.
    pub fn undated_po(&mut self, node: &PoolNodeKey, qty: impl Into<Decimal>) -> SupplyRef {
        let id = self.id("po");
        let row = self.receipt(SupplyType::PurchaseOrderLine, id, node, qty.into(), 0);
        row.fixed_receipt_date = None;
        row.available_date = None;
        row.reference()
    }

    /// Adds a scheduled purchase release.
    pub fn po_release(
        &mut self,
        node: &PoolNodeKey,
        qty: impl Into<Decimal>,
        receipt: i32,
    ) -> SupplyRef {
        let id = self.id("po-release");
        self.receipt(
            SupplyType::PurchaseOrderLineRelease,
            id,
            node,
            qty.into(),
            receipt,
        )
        .reference()
    }

    /// Adds an existing job with its remaining working days, or `None` for unknown duration.
    pub fn work_order(
        &mut self,
        node: &PoolNodeKey,
        qty: impl Into<Decimal>,
        start: i32,
        receipt: i32,
        remaining_work_days: Option<u32>,
    ) -> SupplyRef {
        let id = self.id("job");
        let job = self.receipt(SupplyType::WorkOrder, id, node, qty.into(), receipt);
        job.start_date = Some(day(start));
        job.remaining_run_days = remaining_work_days;
        job.reference()
    }

    /// Adds the dispatched quantity of a transfer line without creating origin demand.
    pub fn transfer_in_transit(
        &mut self,
        line: &str,
        node: &PoolNodeKey,
        origin: &ExtKey,
        qty: impl Into<Decimal>,
        receipt: i32,
    ) -> SupplyRef {
        let leg = self.receipt(
            SupplyType::TransferInTransit,
            key(line),
            node,
            qty.into(),
            receipt,
        );
        leg.src_site_location_id = Some(origin.clone());
        leg.reference()
    }

    /// Adds the undispatched quantity and its matching origin demand under the same line key.
    pub fn transfer_awaiting_dispatch(
        &mut self,
        line: &str,
        node: &PoolNodeKey,
        origin: &ExtKey,
        qty: impl Into<Decimal>,
        dispatch: i32,
        receipt: i32,
    ) -> (SupplyRef, DemandRef) {
        let qty = qty.into();
        let leg = self.receipt(
            SupplyType::TransferAwaitingDispatch,
            key(line),
            node,
            qty,
            receipt,
        );
        leg.src_site_location_id = Some(origin.clone());
        leg.start_date = Some(day(dispatch));
        leg.remaining_run_days = elapsed_days(dispatch, receipt);
        let supply = leg.reference();
        let origin_node = PoolNodeKey {
            site_location_id: origin.clone(),
            ..node.clone()
        };
        let demand = self.demand(
            DemandRef::TransferOrderLine(key(line)),
            &origin_node,
            qty,
            dispatch,
            Some(EnabledSupply::TransferAwaitingDispatch(key(line))),
        );
        (supply, demand)
    }

    /// Adds a firmed receipt with a frozen availability date and unknown remaining duration.
    ///
    /// Set the source site on the built receipt for a firm planned transfer order.
    pub fn firm_planned_order(
        &mut self,
        node: &PoolNodeKey,
        qty: impl Into<Decimal>,
        receipt: i32,
        order_type: OrderType,
    ) -> SupplyRef {
        let id = self.id("firm_planned_order");
        let row = self.receipt(SupplyType::FirmPlannedOrder, id, node, qty.into(), receipt);
        row.firm_planned_order_type = Some(order_type);
        row.reference()
    }

    fn demand(
        &mut self,
        demand: DemandRef,
        node: &PoolNodeKey,
        quantity: Decimal,
        need: i32,
        enables_supply: Option<EnabledSupply>,
    ) -> DemandRef {
        self.snapshot.demands.push(DemandOccurrence {
            durable_key: String::new(),
            demand: demand.clone(),
            node: node.clone(),
            need_date: day(need),
            quantity,
            fulfilled_qty: Decimal::ZERO,
            priority: 0,
            enables_supply,
            parent: None,
            bom_operation_line_id: None,
        });
        demand
    }

    /// Adds the outstanding balance of a sales line.
    pub fn sale(&mut self, node: &PoolNodeKey, qty: impl Into<Decimal>, need: i32) -> DemandRef {
        let id = self.id("sale");
        self.demand(DemandRef::SalesOrderLine(id), node, qty.into(), need, None)
    }

    /// Adds a sales release with its own need date.
    pub fn sales_release(
        &mut self,
        node: &PoolNodeKey,
        qty: impl Into<Decimal>,
        need: i32,
    ) -> DemandRef {
        let id = self.id("sales-release");
        self.demand(
            DemandRef::SalesOrderLineRelease(id),
            node,
            qty.into(),
            need,
            None,
        )
    }

    /// Adds one forecast bucket.
    pub fn forecast(
        &mut self,
        node: &PoolNodeKey,
        qty: impl Into<Decimal>,
        need: i32,
    ) -> DemandRef {
        let id = self.id("forecast");
        self.demand(DemandRef::Forecast(id), node, qty.into(), need, None)
    }

    /// Adds an outstanding input on its operation date for an existing work order.
    pub fn work_order_input(
        &mut self,
        job: &SupplyRef,
        node: &PoolNodeKey,
        qty: impl Into<Decimal>,
        need: i32,
    ) -> DemandRef {
        let SupplyRef::External {
            supply_type: SupplyType::WorkOrder,
            id,
        } = job
        else {
            unreachable!("fixture work order input requires a work order, got {job:?}")
        };
        let line = self.id("input");
        self.demand(
            DemandRef::WorkOrderOperationLine(line),
            node,
            qty.into(),
            need,
            Some(EnabledSupply::WorkOrder(id.clone())),
        )
    }

    /// Adds a frozen component or dispatch requirement for an existing firm planned order.
    pub fn firm_planned_order_line(
        &mut self,
        firm_planned_order: &SupplyRef,
        node: &PoolNodeKey,
        qty: impl Into<Decimal>,
        need: i32,
    ) -> DemandRef {
        let SupplyRef::External {
            supply_type: SupplyType::FirmPlannedOrder,
            id,
        } = firm_planned_order
        else {
            unreachable!(
                "expected a firm planned order for the frozen line, got {firm_planned_order:?}"
            )
        };
        let line = self.id("frozen");
        self.demand(
            DemandRef::FirmPlannedOrderLine(line),
            node,
            qty.into(),
            need,
            Some(EnabledSupply::FirmPlannedOrder(id.clone())),
        )
    }

    /// Reserves an inventory or receipt quantity for a specific demand.
    pub fn hard_allocation(
        &mut self,
        supply: &SupplyRef,
        demand: &DemandRef,
        qty: impl Into<Decimal>,
    ) -> ExtKey {
        let id = self.id("allocation");
        self.hard_allocation_portion(&id, supply, demand, qty)
    }

    /// Adds another portion of an allocation split across supply or demand occurrences.
    pub fn hard_allocation_portion(
        &mut self,
        allocation_line_id: &ExtKey,
        supply: &SupplyRef,
        demand: &DemandRef,
        qty: impl Into<Decimal>,
    ) -> ExtKey {
        self.snapshot.hard_allocations.push(HardAllocation {
            allocation_line_id: allocation_line_id.clone(),
            supply: supply.clone(),
            demand: demand.clone(),
            open_qty: qty.into(),
        });
        allocation_line_id.clone()
    }
}

impl SupplyOccurrence {
    fn reference(&self) -> SupplyRef {
        SupplyRef::External {
            supply_type: self.supply_type,
            id: self.id.clone(),
        }
    }
}

impl PlanningResult {
    /// Returns the unique match, or `None` for missing or ambiguous demand references.
    ///
    /// Use [Self::requirements_for_demand] for multi-component work orders.
    pub fn requirement(&self, demand: &DemandRef) -> Option<&Requirement> {
        let mut matches = self.requirements_for_demand(demand);
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }

    /// Iterates over every matching requirement, including sibling BOM components.
    pub fn requirements_for_demand<'a>(
        &'a self,
        demand: &DemandRef,
    ) -> impl Iterator<Item = &'a Requirement> {
        self.requirements
            .iter()
            .filter(move |row| row.demand == *demand)
    }

    /// Iterates over assignments to one requirement.
    pub fn pegs(&self, requirement: ReqId) -> impl Iterator<Item = &Pegging> {
        self.peggings
            .iter()
            .filter(move |row| row.requirement_id == requirement)
    }

    /// Iterates over lots planned for this item, site and pool.
    pub fn planned_orders_for_node<'a>(
        &'a self,
        node: &'a PoolNodeKey,
    ) -> impl Iterator<Item = &'a PlannedOrder> {
        self.planned_orders
            .iter()
            .filter(move |row| row.node == *node)
    }

    /// Iterates over lots planned for one item across all sites and pools.
    pub fn planned_orders_for_item<'a>(
        &'a self,
        item: &'a ExtKey,
    ) -> impl Iterator<Item = &'a PlannedOrder> {
        self.planned_orders
            .iter()
            .filter(move |row| row.node.item_id == *item)
    }

    /// Iterates over messages with the requested action code.
    pub fn actions_by_type(&self, action_type: ActionType) -> impl Iterator<Item = &ActionMessage> {
        self.actions
            .iter()
            .filter(move |row| row.action_type == action_type)
    }
}
