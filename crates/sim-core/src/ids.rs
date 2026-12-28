//! Numbers of the simulated orders and their keys in both planners.
//!
//! Jobs, purchases and transfers share one sequence of numbers, so their
//! keys sort by creation. The database has the same property, because its
//! keys contain a UUIDv7.

use std::fmt;

use mrp_core::{DemandRef, ExtKey, PlannedOrderId, ReqId, SupplyRef, SupplyType};
use sched_core::{OrderRef, TransferRef};

macro_rules! numbers {
    ($($(#[$doc:meta])* $name:ident;)+) => {$(
        $(#[$doc])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(
            /// Number in the common sequence of the trial.
            pub u64,
        );

        impl $name {
            /// Returns the identifier that both planners use for this order.
            pub fn key(self) -> ExtKey {
                ExtKey(self.to_string())
            }

            /// Reads the number back from an identifier made by [Self::key].
            pub fn from_key(key: &ExtKey) -> Option<Self> {
                number(&key.0).map(Self)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{:012}", self.0)
            }
        }
    )+};
}

numbers! {
    /// A work order that is released, or that tried to start without a release ahead.
    JobId;
    /// A purchase that is placed or was open at the start.
    PurchaseId;
    /// A transfer that is ordered, or that has left its origin.
    TransferId;
}

// Reject other spellings, so each number has exactly one key.
fn number(text: &str) -> Option<u64> {
    let number = text.parse().ok()?;
    (format!("{number:012}") == text).then_some(number)
}

impl JobId {
    /// Returns the sort key of this job in MRP.
    pub fn durable_key(self) -> String {
        format!("order:{self}")
    }

    /// Returns the sort key of this job in the scheduler.
    pub fn work_key(self) -> String {
        format!("work:WO-{self}")
    }

    /// Returns the MRP sort key of one part of this job.
    ///
    /// The operation number comes from the route. The line is its position in
    /// [crate::world::Job::lines].
    pub fn line_durable_key(self, operation_number: u32, line: usize) -> String {
        format!("order:{self}/{operation_number:010}/{:010}", line + 1)
    }

    /// Returns the MRP identifier of one part of this job.
    pub fn line_key(self, line: usize) -> ExtKey {
        ExtKey(format!("{self}/{line}"))
    }

    /// Reads the job and the position back from [Self::line_key].
    pub fn from_line_key(key: &ExtKey) -> Option<(Self, usize)> {
        let (job, line) = key.0.split_once('/')?;
        let line = line.parse().ok()?;
        let job = Self(number(job)?);
        (job.line_key(line) == *key).then_some((job, line))
    }
}

impl PurchaseId {
    /// Returns the sort key of this purchase in MRP.
    pub fn durable_key(self) -> String {
        format!("order:{self}/{:010}", 1)
    }
}

impl TransferId {
    /// Returns the reference of this transfer in the scheduler.
    pub fn transfer_ref(self) -> TransferRef {
        TransferRef::TransferOrderLine(sched_core::ExtKey(self.to_string()))
    }

    /// Returns the sort key of this transfer in the scheduler.
    pub fn work_key(self) -> String {
        format!("transfer:TO-{self}")
    }

    /// Reads the transfer back from [Self::transfer_ref].
    pub fn from_transfer_ref(transfer: &TransferRef) -> Option<Self> {
        match transfer {
            TransferRef::TransferOrderLine(key) => number(&key.0).map(Self),
            _ => None,
        }
    }

    /// Returns the sort key of this transfer in MRP.
    pub fn durable_key(self) -> String {
        format!("order:{self}/{:010}", 1)
    }
}

/// Position of a sale in [crate::world::World::sales], by durable key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SaleId(
    /// Zero-based position.
    pub usize,
);

/// Something that needs units from stock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NeedKey {
    /// One part of a planned lot.
    PlannedLine(
        /// Lot in the current plan.
        PlannedOrderId,
        /// Leaf requirement in the current plan.
        ReqId,
    ),
    /// One part of a job.
    JobLine(
        /// Job that uses the part.
        JobId,
        /// Position in the lines of the job.
        usize,
    ),
    /// One item that a planned transfer takes from its origin.
    PlannedTransfer(
        /// Transfer in the current plan.
        PlannedOrderId,
        /// Position of the item. Only an item that is a phantom at the origin has more than one.
        usize,
    ),
    /// One item that an ordered transfer takes from its origin.
    Transfer(
        /// Transfer that has not left.
        TransferId,
        /// Position of the item, as for a planned transfer.
        usize,
    ),
    /// One item of a sale.
    Sale(
        /// Sale that ships the item.
        SaleId,
        /// Position of the item. Only the sale of a phantom has more than one.
        usize,
    ),
    /// A need that never takes units, such as a forecast. Its units are not free.
    Other(
        /// Requirement in the current plan.
        ReqId,
    ),
}

/// An order that will bring units into stock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SupplyKey {
    /// A lot that exists only in the current plan.
    Planned(
        /// Lot in the current plan.
        PlannedOrderId,
    ),
    /// A placed purchase, also while its goods are in processing.
    Purchase(
        /// Purchase number.
        PurchaseId,
    ),
    /// A job, also while its goods are in processing.
    Job(
        /// Job number.
        JobId,
    ),
    /// An ordered transfer, also on its way and while its goods are in processing.
    Transfer(
        /// Transfer number.
        TransferId,
    ),
}

impl From<SupplyKey> for SupplyRef {
    fn from(key: SupplyKey) -> Self {
        let (supply_type, id) = match key {
            SupplyKey::Planned(id) => return Self::Planned(id),
            SupplyKey::Purchase(id) => (SupplyType::PurchaseOrderLine, id.key()),
            SupplyKey::Job(id) => (SupplyType::WorkOrder, id.key()),
            // An ordered transfer has another type until it leaves. Only the factory knows it.
            SupplyKey::Transfer(id) => (SupplyType::TransferInTransit, id.key()),
        };
        Self::External { supply_type, id }
    }
}

/// The supply of a peg.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PegSupply {
    /// Usable stock.
    Stock,
    /// An order that has not arrived in usable stock.
    Order(
        /// Order that brings the units.
        SupplyKey,
    ),
}

impl PegSupply {
    /// Reads the supply of a peg, or returns `None` for a type that the simulation never makes.
    pub fn from_ref(supply: &SupplyRef) -> Option<Self> {
        Some(Self::Order(match supply {
            SupplyRef::HardInventory { .. }
            | SupplyRef::AggregatedInventory(_)
            | SupplyRef::LotInventory { .. } => {
                return Some(Self::Stock);
            }
            SupplyRef::Planned(id) => SupplyKey::Planned(*id),
            SupplyRef::External { supply_type, id } => match supply_type {
                SupplyType::PurchaseOrderLine => SupplyKey::Purchase(PurchaseId::from_key(id)?),
                SupplyType::WorkOrder => SupplyKey::Job(JobId::from_key(id)?),
                SupplyType::TransferInTransit | SupplyType::TransferAwaitingDispatch => {
                    SupplyKey::Transfer(TransferId::from_key(id)?)
                }
                _ => return None,
            },
        }))
    }
}

/// Production work, before or after it becomes a job.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WorkRef {
    /// A real job.
    Job(
        /// Job number.
        JobId,
    ),
    /// A planned lot that has not started.
    Planned(
        /// Lot in the current plan.
        PlannedOrderId,
    ),
}

impl WorkRef {
    /// Returns the order reference of this work in the scheduler.
    pub fn order_ref(self) -> OrderRef {
        match self {
            Self::Job(id) => OrderRef::WorkOrder(sched_core::ExtKey(id.to_string())),
            Self::Planned(id) => {
                OrderRef::PlannedOrder(sched_core::ExtKey(format!("{:012}", id.0)))
            }
        }
    }

    /// Reads the work back from [Self::order_ref].
    pub fn from_order_ref(order: &OrderRef) -> Option<Self> {
        match order {
            OrderRef::WorkOrder(key) => number(&key.0).map(|n| Self::Job(JobId(n))),
            OrderRef::PlannedOrder(key) => number(&key.0).map(|n| Self::Planned(PlannedOrderId(n))),
            OrderRef::FirmPlannedOrder(_) => None,
        }
    }
}

/// Returns the job line behind an MRP demand, if the demand is one.
pub(crate) fn job_line(demand: &DemandRef) -> Option<(JobId, usize)> {
    match demand {
        DemandRef::WorkOrderOperationLine(key) => JobId::from_line_key(key),
        _ => None,
    }
}
