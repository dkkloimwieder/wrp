//! One row per split lot, with the route keys borrowed from the selected source.

use std::sync::Arc;

use chrono::NaiveDate;
use rust_decimal::Decimal;
use serde::Serialize;

use crate::{
    ExtKey, ItemSource, OrderType, PlannedOrder, PlannedOrderId, PoolNodeKey, TriggerType,
    schedule::Schedule,
};

#[derive(Debug)]
pub(crate) struct Order<'a> {
    pub(crate) node: Arc<PoolNodeKey>,
    pub(crate) source: &'a ItemSource,
    order_type: OrderType,
    intercompany: bool,
    split_index: u32,
    pub(crate) start_qty: Decimal,
    mrp_start_date: Option<NaiveDate>,
    mrp_due_date: Option<NaiveDate>,
    required_release_date: NaiveDate,
    pub(crate) release_date: NaiveDate,
    receipt_date: NaiveDate,
    pub(crate) available_date: NaiveDate,
    pub(crate) projected_available_date: Option<NaiveDate>,
    past_due: bool,
    trigger_type: TriggerType,
}

const _: () = assert!(size_of::<Order>() <= 72);

impl<'a> Order<'a> {
    pub(crate) fn new(
        r: PlannedOrder,
        position: usize,
        node: Arc<PoolNodeKey>,
        source: &'a ItemSource,
    ) -> Self {
        assert_eq!(r.id.slot(), position, "orders must be appended in ID order");
        Self {
            node,
            source,
            order_type: r.order_type,
            intercompany: r.intercompany,
            split_index: r.split_index,
            start_qty: r.start_qty,
            mrp_start_date: r.mrp_start_date,
            mrp_due_date: r.mrp_due_date,
            required_release_date: r.required_release_date,
            release_date: r.release_date,
            receipt_date: r.receipt_date,
            available_date: r.available_date,
            projected_available_date: r.projected_available_date,
            past_due: r.past_due,
            trigger_type: r.trigger_type,
        }
    }

    /// Returns the good units, which the row omits to stay within its size limit.
    #[expect(
        clippy::expect_used,
        reason = "lot sizing already converted this quantity"
    )]
    pub(crate) fn quantity(&self) -> Decimal {
        self.source
            .good_units(self.start_qty)
            .expect("the good units of a planned lot must stay in range")
    }

    pub(crate) fn trigger_type(&self) -> TriggerType {
        self.trigger_type
    }

    pub(crate) fn set_schedule(&mut self, dates: Schedule) {
        self.required_release_date = dates.required_release_date;
        self.release_date = dates.release_date;
        self.receipt_date = dates.receipt_date;
        self.available_date = dates.available_date;
        self.past_due = dates.past_due;
    }

    pub(crate) fn set_finish(&mut self, receipt_date: NaiveDate, available_date: NaiveDate) {
        self.receipt_date = receipt_date;
        self.available_date = available_date;
    }

    pub(crate) fn view(&self, position: usize) -> PlannedOrderView<'_> {
        PlannedOrderView {
            id: PlannedOrderId::from_slot(position),
            node: &self.node,
            item_source_id: &self.source.id,
            order_type: self.order_type,
            intercompany: self.intercompany,
            vendor_id: self.source.vendor_id.as_ref(),
            src_site_location_id: self.source.src_site_location_id.as_ref(),
            bom_id: self.source.bom_id.as_ref(),
            bom_revision_id: self.source.bom_revision_id.as_ref(),
            split_index: self.split_index,
            quantity: self.quantity(),
            start_qty: self.start_qty,
            mrp_start_date: self.mrp_start_date,
            mrp_due_date: self.mrp_due_date,
            required_release_date: self.required_release_date,
            release_date: self.release_date,
            receipt_date: self.receipt_date,
            available_date: self.available_date,
            projected_available_date: self.projected_available_date,
            past_due: self.past_due,
            trigger_type: self.trigger_type,
        }
    }
}

/// One planned lot borrowing its pool and route keys.
#[derive(Debug, Serialize)]
pub struct PlannedOrderView<'a> {
    /// Run-local key referenced by pegs, derived requirements and actions.
    pub id: PlannedOrderId,
    /// Item, receiving site and ownership pool.
    pub node: &'a PoolNodeKey,
    /// Route selected for this planned order.
    pub item_source_id: &'a ExtKey,
    /// Operational order type.
    pub order_type: OrderType,
    /// Whether the transfer crosses subsidiary boundaries.
    pub intercompany: bool,
    /// Vendor for a purchase.
    pub vendor_id: Option<&'a ExtKey>,
    /// Dispatch site for a transfer.
    pub src_site_location_id: Option<&'a ExtKey>,
    /// BOM selected for production.
    pub bom_id: Option<&'a ExtKey>,
    /// Specific production revision used to derive components.
    pub bom_revision_id: Option<&'a ExtKey>,
    /// One-based position within a split replenishment.
    pub split_index: u32,
    /// Expected good units of this lot in family base units.
    pub quantity: Decimal,
    /// Units started, at least the good units and equal to them without a yield loss.
    pub start_qty: Decimal,
    /// Empty shop start before scheduling.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mrp_start_date: Option<NaiveDate>,
    /// First MRP need of this lot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mrp_due_date: Option<NaiveDate>,
    /// Ideal release computed backward from need.
    pub required_release_date: NaiveDate,
    /// Attainable release on or after day zero.
    pub release_date: NaiveDate,
    /// Nominal physical receipt or completion.
    pub receipt_date: NaiveDate,
    /// Nominal availability after goods processing.
    pub available_date: NaiveDate,
    /// Settled availability after input delays, if known.
    pub projected_available_date: Option<NaiveDate>,
    /// Whether the ideal release precedes day zero.
    pub past_due: bool,
    /// Replenishment trigger.
    pub trigger_type: TriggerType,
}

impl<'a> From<&'a PlannedOrder> for PlannedOrderView<'a> {
    fn from(r: &'a PlannedOrder) -> Self {
        Self {
            id: r.id,
            node: &r.node,
            item_source_id: &r.item_source_id,
            order_type: r.order_type,
            intercompany: r.intercompany,
            vendor_id: r.vendor_id.as_ref(),
            src_site_location_id: r.src_site_location_id.as_ref(),
            bom_id: r.bom_id.as_ref(),
            bom_revision_id: r.bom_revision_id.as_ref(),
            split_index: r.split_index,
            quantity: r.quantity,
            start_qty: r.start_qty,
            mrp_start_date: r.mrp_start_date,
            mrp_due_date: r.mrp_due_date,
            required_release_date: r.required_release_date,
            release_date: r.release_date,
            receipt_date: r.receipt_date,
            available_date: r.available_date,
            projected_available_date: r.projected_available_date,
            past_due: r.past_due,
            trigger_type: r.trigger_type,
        }
    }
}

impl From<PlannedOrderView<'_>> for PlannedOrder {
    fn from(r: PlannedOrderView<'_>) -> Self {
        Self {
            id: r.id,
            node: r.node.clone(),
            item_source_id: r.item_source_id.clone(),
            order_type: r.order_type,
            intercompany: r.intercompany,
            vendor_id: r.vendor_id.cloned(),
            src_site_location_id: r.src_site_location_id.cloned(),
            bom_id: r.bom_id.cloned(),
            bom_revision_id: r.bom_revision_id.cloned(),
            split_index: r.split_index,
            quantity: r.quantity,
            start_qty: r.start_qty,
            mrp_start_date: r.mrp_start_date,
            mrp_due_date: r.mrp_due_date,
            required_release_date: r.required_release_date,
            release_date: r.release_date,
            receipt_date: r.receipt_date,
            available_date: r.available_date,
            projected_available_date: r.projected_available_date,
            past_due: r.past_due,
            trigger_type: r.trigger_type,
        }
    }
}
