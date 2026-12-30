//! Unit choices share the same registry for discovery, validation and calculation.
use super::*;
use std::sync::LazyLock;

pub(super) const WEEKLY: &[Dimension] = &[
    Dimension::Policy,
    Dimension::Condition,
    Dimension::Trial,
    Dimension::Week,
    Dimension::WorkCenter,
];

const EXTRA: &[Metric] = &[
    metric(
        "plan_changes",
        "Plan changes",
        MetricUnit::ItemUnit,
        LOWER,
        Source::Activity,
        "Absolute changes to receipts over the next 28 days visible to the previous plan. Each comparison includes real orders.",
    ),
    metric(
        "late_reasons",
        "Late days by reason",
        MetricUnit::Days,
        LOWER,
        Source::Activity,
        "Booked days of late and open lines by first need date.",
    ),
    metric(
        "item_orders",
        "Item orders",
        MetricUnit::Count,
        None,
        Source::Activity,
        "Real orders placed in the selected period, including purchases.",
    ),
    metric(
        "shipped_goods",
        "Shipped goods",
        MetricUnit::Money,
        None,
        Source::Shipments,
        "Goods shipped in the selected days at estimated cost.",
    ),
    metric(
        "items_without_stock",
        "Items without stock",
        MetricUnit::Percent,
        LOWER,
        Source::Items { value: false },
        "The percent of selected item-site seconds during which no usable unit was available.",
    ),
    metric(
        "open_hours",
        "Open hours",
        MetricUnit::Hours,
        None,
        Source::RunTimes(|t| t.open.checked_div(SECONDS_PER_HOUR)),
        "Open station hours of the selected work centers.",
    ),
    metric(
        "free_hours",
        "Free hours",
        MetricUnit::Hours,
        None,
        Source::Weekly,
        "Open station hours during which the station had neither work nor a stop.",
    ),
    metric(
        "waiting_hours",
        "Waiting hours",
        MetricUnit::Hours,
        LOWER,
        Source::Weekly,
        "Open hours that ready operations spent waiting for a station occupied by work or a stop, added over the waiting operations.",
    ),
    purchases(
        "vendor_deliveries",
        "Deliveries due",
        MetricUnit::Count,
        None,
        |p| Some(p.deliveries),
        "Purchases due in the counted days, including missing deliveries.",
    ),
    purchases(
        "vendor_late",
        "Late deliveries",
        MetricUnit::Count,
        LOWER,
        |p| p.deliveries.checked_sub(p.on_time),
        "Purchases that were late or did not arrive.",
    ),
];

/// Lists the simulation measures with all implemented units, default first.
pub fn measures() -> impl Iterator<Item = &'static Metric> {
    METRICS.iter().chain(EXTRA)
}

fn choices(m: &Metric) -> &'static [&'static str] {
    match m.key {
        OPEN_LATE_LINES | LINES_DUE | "lines_on_time" | "lines_late" | NOT_SHIPPED
        | "missed_lines" => &[
            "lines",
            "lines_pct",
            "quantity",
            "quantity_pct",
            "value",
            "value_pct",
            "orders",
            "orders_pct",
        ],
        "shipped_goods" => &["value", "quantity", "lines"],
        "average_days_late" | "average_days_late_all" | DAYS_PAST_NEED => {
            &["average_days", "highest_days", "total_days"]
        }
        "max_days_late" => &["highest_days"],
        LATE_VALUE_DAYS => &["value_days"],
        VALUE_ON_TIME => &["value_pct"],
        STOCK_VALUE | "item_stock_value" => &["value", "quantity", "stock_pct", "days_of_supply"],
        "item_stock_quantity" => &["quantity", "value", "stock_pct", "days_of_supply"],
        "finished_value" | "assembly_value" | "purchased_value" => {
            &["value", "quantity", "stock_pct", "days_of_supply"]
        }
        "items_without_stock" => &["empty_pct", "items"],
        "wip_value" | "processing_value" | "transit_value" => &["value", "inventory_pct"],
        "open_hours" => &["hours", "cost"],
        "setup_hours" | "run_hours" | "standard_hours" | STOP_HOURS | STOP_OPEN_HOURS
        | "free_hours" => &["hours", "open_pct", "cost"],
        "waiting_hours" => &["hours", "average_queue", "cost", "open_pct"],
        "load_pct" => &["open_pct", "hours", "cost"],
        "efficiency_pct" => &["efficiency_pct", "lost_hours", "lost_cost"],
        "late_reasons" => &["days", "days_pct", "lines"],
        "item_orders" => &[
            "orders",
            "quantity",
            "average_size",
            "setup_hours",
            "setup_cost",
        ],
        "plan_changes" => &["quantity", "planned_pct"],
        "item_supply_standard_cost" => &["value", "estimate_pct", "per_unit", "quantity"],
        "item_supply_cost" => &[
            "value",
            "estimate_pct",
            "per_unit",
            "actual_value",
            "actual_per_unit",
        ],
        "item_supply_cost_difference" => &["value", "estimate_pct", "per_unit"],
        "cause_source_received" => &["value", "estimate_pct"],
        "reduced_orders" => &["orders", "orders_pct"],
        "vendor_orders" => &["orders"],
        "vendor_deliveries" => &["deliveries"],
        "vendor_on_time_pct" => &["deliveries_pct", "deliveries"],
        "vendor_late" => &["deliveries", "deliveries_pct"],
        "vendor_price_difference" => &["value", "cheapest_pct"],
        "vendor_average_days_late" => &["average_days", "highest_days", "total_days"],
        VENDOR_SOLD_ITEMS => &["items"],
        "cause_lot_size" | "cause_run_time" | "cause_material" | "cause_source" | "loss_value"
        | "scrapped_value" => &["value", "estimate_pct"],
        _ if m.is_job_cost() => &["value", "estimate_pct"],
        _ => &["value"],
    }
}

pub(super) fn percent(part: Decimal, base: Decimal) -> Option<Decimal> {
    part.checked_mul(Decimal::ONE_HUNDRED)?.checked_div(base)
}

fn selection(mut m: Metric, key: &'static str) -> Metric {
    let default = choices(&m)[0];
    m.choice = Some(key);
    if matches!(m.source, Source::Supply(_)) {
        m.source = Source::Activity;
    }
    if key == default {
        return m;
    }
    use MetricUnit::*;
    m.unit = match key {
        "value" | "cost" | "lost_cost" => Money,
        "days_of_supply" => Days,
        "quantity" | "average_size" => ItemUnit,
        "per_unit" | "actual_per_unit" => MoneyPerUnit,
        "actual_value" | "setup_cost" => Money,
        "setup_hours" => Hours,
        "lines" | "orders" | "items" | "deliveries" => Count,
        "highest_days" | "total_days" => Days,
        "hours" | "lost_hours" => Hours,
        "average_queue" => Jobs,
        _ => Percent,
    };
    m.source = match (m.key, key, m.source) {
        ("efficiency_pct", "lost_cost", _) => {
            m.better = LOWER;
            Source::RunTimes(|_| None)
        }
        (STOP_OPEN_HOURS, "cost", _) => Source::Weekly,
        (_, "cost", Source::Weekly) => Source::Weekly,
        (_, "cost", _) => Source::RunTimes(|_| None),
        (_, "quantity" | "days_of_supply", _) if m.stock_type().is_some() => {
            Source::Items { value: false }
        }
        (OPEN_LATE_LINES, _, _) => Source::Days(None, &[DayColumn::OpenLateLines]),
        (_, "highest_days" | "total_days", Source::Lines(..)) => Source::Lines(
            None,
            match (m.key, key) {
                ("average_days_late", "highest_days") => {
                    |t| (t.late > 0).then(|| t.most_late.into())
                }
                ("average_days_late", _) => |t| Some(t.late_days.into()),
                (DAYS_PAST_NEED, "highest_days") => |t| Some(t.most_past.into()),
                (_, "highest_days") => |t| (t.due > t.on_time).then(|| t.most_past.into()),
                _ => |t| Some(t.past_days.into()),
            },
        ),
        (_, _, Source::Lines(..)) => Source::Sales,
        (STOCK_VALUE, _, _) | (_, _, Source::Items { .. }) => Source::Items {
            value: key != "quantity",
        },
        (_, _, Source::Days(_, cols)) => Source::Days(None, cols),
        ("vendor_on_time_pct", _, _) => Source::Vendors(|p| Some(p.on_time)),
        ("vendor_late", _, _) => {
            Source::Vendors(|p| percent(p.deliveries.checked_sub(p.on_time)?, p.deliveries))
        }
        ("vendor_price_difference", _, _) => Source::Vendors(|p| {
            percent(p.price_difference, p.value.checked_sub(p.price_difference)?)
        }),
        ("vendor_average_days_late", "highest_days", _) => Source::Vendors(|p| p.highest),
        ("vendor_average_days_late", _, _) => Source::Vendors(|p| Some(p.late_days)),
        ("setup_hours", _, _) => Source::RunTimes(|t| percent(t.setup, t.open)),
        ("run_hours", _, _) => Source::RunTimes(|t| percent(t.real, t.open)),
        ("standard_hours", _, _) => Source::RunTimes(|t| percent(t.standard, t.open)),
        // The factory total has no open hours. Read the centers for the divisor.
        (STOP_OPEN_HOURS, _, Source::Centers(_, read)) => Source::Centers(None, read),
        (STOP_HOURS, _, _) => Source::RunTimes(|t| percent(t.stop, t.open)),
        ("load_pct", _, _) => {
            Source::RunTimes(|t| t.setup.checked_add(t.real)?.checked_div(SECONDS_PER_HOUR))
        }
        ("efficiency_pct", _, _) => {
            m.better = LOWER;
            Source::RunTimes(|t| {
                t.real
                    .checked_sub(t.standard)?
                    .checked_div(SECONDS_PER_HOUR)
            })
        }
        _ => m.source,
    };
    m
}

static UNITS: LazyLock<Vec<Metric>> = LazyLock::new(|| {
    measures()
        .flat_map(|m| choices(m).iter().map(move |key| selection(*m, key)))
        .collect()
});

pub(super) fn options(m: &Metric) -> impl Iterator<Item = &'static Metric> + use<> {
    let name = m.key;
    UNITS.iter().filter(move |row| row.key == name)
}

pub(super) fn default_unit(m: &Metric) -> &'static Metric {
    options(m)
        .next()
        .unwrap_or_else(|| unreachable!("Every metric has a default unit"))
}

pub(super) fn select(m: &'static Metric, key: &str, faults: &mut Faults) -> &'static Metric {
    if let Some(found) = options(m).find(|row| key == "default" || row.choice == Some(key)) {
        return found;
    }
    let (code, message) = if UNITS.iter().any(|row| row.choice == Some(key)) {
        (
            MetricFaultCode::UnsupportedUnit,
            format!("{} cannot be shown in {key}.", m.key),
        )
    } else {
        (MetricFaultCode::UnknownUnit, format!("Unknown unit {key}."))
    };
    faults.add(code, "unit", Some(m), message, Some(choices(m).to_vec()));
    m
}

impl Metric {
    pub(super) fn trial_supply(&self) -> bool {
        matches!(self.source, Source::Activity) && self.key.starts_with("item_supply_")
    }
    pub(super) fn received(&self) -> bool {
        self.key == "cause_source_received" && self.choice.is_some()
    }
    pub(super) fn order_activity(&self) -> bool {
        self.key == "item_orders" || self.key == "reduced_orders" && self.choice.is_some()
    }
    pub(super) fn release_metric(&self) -> bool {
        self.choice.is_some() && matches!(self.key, OPEN_LATE_LINES | "shipped_goods")
    }
    pub(super) fn stock_type(&self) -> Option<&'static str> {
        match self.key {
            "assembly_value" => Some("assembly"),
            "finished_value" => Some("finished"),
            "purchased_value" => Some("purchased"),
            _ => None,
        }
    }
    pub(super) fn stock(&self) -> bool {
        self.choice.is_some()
            && (self.stock_type().is_some()
                || self.key == STOCK_VALUE
                || matches!(self.source, Source::Items { .. }))
    }
    pub(super) fn cost(&self) -> bool {
        matches!(self.choice, Some("cost" | "lost_cost"))
    }
    pub(super) fn station_detail(&self) -> bool {
        self.choice.is_some() && (self.weekly() || self.key == STOP_OPEN_HOURS)
    }
    pub(super) fn purchase_detail(&self) -> bool {
        self.choice.is_some()
            && matches!(self.source, Source::Vendors(_))
            && !matches!(self.key, VENDOR_SOLD_ITEMS | "vendor_stock_value")
    }
    pub(super) fn cost_detail(&self) -> bool {
        self.choice.is_some()
            && matches!(
                self.key,
                "cause_lot_size"
                    | "cause_run_time"
                    | "cause_material"
                    | "cause_source"
                    | "loss_value"
                    | "scrapped_value"
            )
    }
    pub(super) fn detail(&self) -> Option<(&'static str, &'static str)> {
        if self.key == "plan_changes" {
            Some(("plan_changes", crate::facts::PLANS))
        } else if self.trial_supply() || self.received() {
            Some(("item_supplies", crate::facts::SUPPLIES))
        } else if self.order_activity() {
            Some(("item_orders", crate::facts::ORDERS))
        } else if self.key == "late_reasons" {
            Some(("line_reasons", crate::facts::REASONS))
        } else if self.station_detail() {
            Some(("center_details", crate::facts::CENTERS))
        } else if self.purchase_detail() {
            Some(("purchase_days", crate::facts::PURCHASES))
        } else if self.choice.is_some() && self.key == "scrapped_value" {
            Some(("scrap_days", crate::facts::SCRAP))
        } else if self.cost_detail() {
            Some(("job_reasons", crate::facts::COSTS))
        } else {
            None
        }
    }
    pub(super) fn weekly(&self) -> bool {
        matches!(self.source, Source::Weekly)
    }

    pub(super) fn quantity(&self) -> bool {
        matches!(
            self.choice,
            Some(
                "quantity"
                    | "quantity_pct"
                    | "average_size"
                    | "per_unit"
                    | "actual_per_unit"
                    | "planned_pct"
            )
        )
    }
    pub(super) fn aggregation(&self) -> &'static str {
        match self.choice {
            Some("average_size" | "per_unit" | "actual_per_unit") => "ratio",
            Some("lines") if matches!(self.key, "shipped_goods" | "late_reasons") => "distinct",
            Some("highest_days") => "maximum",
            Some("average_days" | "average_queue" | "days_of_supply") => "ratio",
            _ if self.unit == MetricUnit::Percent => "ratio",
            _ if self.key.ends_with("_peak") => "maximum",
            _ if self.is_average_over_time() || self.key == "vendor_stock_value" => "time_average",
            Some("orders" | "items")
                if matches!(self.source, Source::Sales | Source::Items { .. }) =>
            {
                "distinct"
            }
            _ if self.key == VENDOR_SOLD_ITEMS => "constant",
            _ => "sum",
        }
    }
}

pub(super) fn sales_dimensions(by: &[String], filters: &MetricFilters) -> bool {
    LINES.iter().any(|d| {
        !DAYS.contains(d) && (by.iter().any(|k| k == d.key()) || filters.ids.contains_key(d))
    })
}

impl MetricRequest {
    pub(super) fn new_combination(&self) -> bool {
        if self.metrics.iter().any(|k| k == OPEN_LATE_LINES)
            && sales_dimensions(&self.by, &self.filters)
            || self.filters.order_type.is_some()
            || self.filters.reason.is_some()
            || self
                .by
                .iter()
                .any(|d| matches!(d.as_str(), "order_type" | "reason"))
            || self.filters.item_type.is_some()
            || self.filters.ids.contains_key(&Dimension::BaseUnit)
            || self.by.iter().any(|d| d == "item_type")
            || self.metrics.iter().any(|m| {
                matches!(
                    m.as_str(),
                    "finished_value" | "purchased_value" | "assembly_value"
                )
            }) && (self
                .by
                .iter()
                .any(|d| matches!(d.as_str(), "site" | "item"))
                || self
                    .filters
                    .ids
                    .keys()
                    .any(|d| matches!(d, Dimension::Site | Dimension::Item)))
            || self.by.len() > LEGACY_DIMENSIONS
            || self.by.iter().any(|d| d == "month")
            || self.filters.month != DateFilter::default()
        {
            return true;
        }
        if self
            .metrics
            .iter()
            .any(|key| measures().any(|m| m.key == key && new_period(m, &self.by, &self.filters)))
        {
            return true;
        }
        // Keep the original faults for requests that cannot identify a policy.
        (self.by.iter().any(|d| d == "policy")
            || self.filters.policy.as_ref().is_some_and(|p| p.len() == 1))
            && self.metrics.iter().any(|m| m == STOCK_VALUE)
            && (self.by.iter().any(|d| d == "item")
                || self.filters.ids.contains_key(&Dimension::Item))
    }
}

/// Display properties of a selected measurement.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnitHeader {
    /// The requested unit after resolving defaults.
    pub unit_key: &'static str,
    /// Display text. A quantity takes its symbol from the result row.
    pub unit_text: Option<&'static str>,
    /// Suggested decimal places.
    pub digits: u8,
    /// Whether the value is a percentage.
    pub percent: bool,
    /// How a trial combines the source values.
    pub aggregation: &'static str,
}

/// One successful case missing an optional recording.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct UnavailableCase {
    /// Policy number from one.
    pub policy: u32,
    /// Condition number from one.
    pub condition: u32,
    /// Affected measurements.
    pub reason: &'static str,
}

/// The filters, limits and definition of a unit in the registry.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ListedUnit {
    /// Unit key, label and supported metric options.
    #[serde(flatten)]
    pub options: ListedMetric,
    /// Display text when known.
    pub unit_text: Option<&'static str>,
    /// Suggested decimal places.
    pub digits: u8,
    /// Whether the value is a percentage.
    pub percent: bool,
    /// How each trial combines the facts.
    pub aggregation: &'static str,
    /// The amount measured.
    pub numerator: &'static str,
    /// The divisor of a ratio.
    pub base: Option<&'static str>,
    /// Whether the items must share a base unit.
    pub requires_same_unit: bool,
    /// Cases with missing optional measurements.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unavailable_cases: Vec<UnavailableCase>,
    /// Reasons for restrictions of an older run.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub unavailable_dimensions: BTreeMap<&'static str, String>,
}

impl Metric {
    pub(super) fn has_facts(&self, t: Recorded) -> bool {
        if self.cost() && !t.rates {
            return false;
        }
        if self.choice == Some("days_of_supply") && !(t.facts && t.demand && t.items) {
            return false;
        }
        if self.stock_type().is_some() && self.quantity() && !t.facts {
            return false;
        }
        match self.key {
            "items_without_stock" => t.items,
            "free_hours" => t.gaps || t.center_days,
            "waiting_hours" => t.waits || t.center_days,
            STOP_OPEN_HOURS => t.stops,
            "scrapped_value" => t.scrap,
            "late_reasons" => t.reasons,
            "plan_changes" => t.plans,
            _ if self.trial_supply() || self.received() && self.choice == Some("estimate_pct") => {
                t.supplies
            }
            "item_orders" => t.orders,
            "reduced_orders" if self.choice == Some("orders_pct") => t.reduction_share,
            "reduced_orders" => t.reduced,
            _ => true,
        }
    }
    pub(super) fn header(&self) -> Option<UnitHeader> {
        let unit_key = self.choice?;
        let aggregation = self.aggregation();
        let (unit_text, digits) = match self.unit {
            MetricUnit::MoneyPerUnit => (Some("Catalog currency per base unit"), 2),
            MetricUnit::Money => (Some("Catalog currency"), 2),
            MetricUnit::MoneyDays => (Some("Catalog currency × days"), 2),
            MetricUnit::Days => (Some("days"), 1),
            MetricUnit::Hours => (Some("h"), 1),
            MetricUnit::Percent => (
                Some("%"),
                if matches!(unit_key, "estimate_pct" | "cheapest_pct") {
                    2
                } else {
                    1
                },
            ),
            MetricUnit::PercentPoints => (Some("percentage points"), 1),
            MetricUnit::Jobs => (Some("jobs"), 2),
            MetricUnit::Count => (Some(unit_key), u8::from(aggregation == "time_average")),
            MetricUnit::ItemUnit => (None, 2),
        };
        Some(UnitHeader {
            unit_key,
            unit_text,
            digits,
            percent: self.unit == MetricUnit::Percent,
            aggregation,
        })
    }
    pub(super) fn listed(&self, mut options: ListedMetric) -> ListedUnit {
        let Some(h) = self.header() else {
            unreachable!("A listed unit has a display header")
        };
        let mut unavailable_dimensions: BTreeMap<_, _> = self
            .dimensions()
            .iter()
            .filter_map(|d| {
                let reason = options.reason.as_ref()?;
                (!options.dimensions.contains(&d.key())).then(|| (d.key(), reason.clone()))
            })
            .collect();
        if options.available.is_some()
            && options.dimensions.contains(&"week")
            && !options.dimensions.contains(&"day")
        {
            unavailable_dimensions.insert("month", WEEKS_ONLY.to_owned());
        }
        let key = h.unit_key;
        let (label, base) = match key {
            "planned_pct" => (
                "Percent of planned quantity",
                Some("Previous quantity on visible receipt dates"),
            ),
            "per_unit" => ("Cost per unit", Some("Supplied quantity")),
            "actual_per_unit" => ("Actual cost per unit", Some("Supplied quantity")),
            "actual_value" => ("Actual value", None),
            "estimate_pct" if self.trial_supply() => (
                "Percent of estimate",
                Some("Estimated value of supplied units"),
            ),
            "estimate_pct" if self.received() => (
                "Percent of estimate",
                Some("Estimated value of purchases and transfers received"),
            ),
            "days_pct" => (
                "Percent of late days",
                Some("All booked late days before the reason filter"),
            ),
            "lines" if self.key == "late_reasons" => ("Affected lines", None),
            "orders_pct" if self.key == "reduced_orders" => (
                "Percent of reduced orders",
                Some("Distinct work orders and transfers eligible in the period"),
            ),
            "average_size" => ("Average order size", Some("Orders placed")),
            "setup_hours" => ("Setup hours", None),
            "setup_cost" => ("Setup cost", None),
            "quantity_pct" if self.key == OPEN_LATE_LINES => (
                "Percent of overdue quantity",
                Some("Quantity due through each day"),
            ),
            "orders_pct" if self.key == OPEN_LATE_LINES => (
                "Percent of overdue orders",
                Some("Distinct orders due through each day"),
            ),
            "value_pct" if self.key == OPEN_LATE_LINES => (
                "Percent of overdue value",
                Some("Estimated value due through each day with a cost"),
            ),
            "lines_pct" if self.key == OPEN_LATE_LINES => (
                "Percent of overdue lines",
                Some("All lines due through each day"),
            ),
            "lines_pct" => ("Percent of lines", Some("All lines due")),
            "quantity_pct" => ("Percent of quantity due", Some("Quantity of all lines due")),
            "value_pct" => (
                "Percent of value due",
                Some("Estimated value of all lines due with a cost"),
            ),
            "orders_pct" => ("Percent of orders", Some("Distinct orders due")),
            "quantity" => ("Quantity", None),
            "days_of_supply" => (
                "Days of supply",
                Some("Average daily demand from all pools"),
            ),
            "cost" => ("Cost", None),
            "lost_cost" => ("Lost cost", None),
            "lines" if self.key == "shipped_goods" => ("Lines", None),
            "orders" => ("Orders", None),
            "value" => ("Value", None),
            "items" => ("Items", None),
            "deliveries" => ("Deliveries", None),
            "average_days" => ("Average days", Some("Number of eligible delays")),
            "total_days" => ("Total days", None),
            "highest_days" => ("Highest days", None),
            "empty_pct" => ("Time without stock", Some("All selected item-site seconds")),
            "inventory_pct" => (
                "Percent of inventory",
                Some("Total inventory value over the same time"),
            ),
            "stock_pct" => (
                "Percent of stock",
                Some("All selected stock value over the same time"),
            ),
            "open_pct" => ("Percent of open hours", Some("Open station hours")),
            "efficiency_pct" => ("Efficiency", Some("Actual run hours")),
            "average_queue" => ("Average queue", Some("Open station hours")),
            "lost_hours" => ("Lost hours", None),
            "hours" => ("Hours", None),
            "estimate_pct" => (
                "Percent of estimate",
                Some("Estimated good output of completed jobs"),
            ),
            "cheapest_pct" => (
                "Percent above the cheapest price",
                Some("Purchase value at the cheapest price"),
            ),
            "deliveries_pct" => ("Percent of deliveries", Some("Deliveries due")),
            _ => (self.label, None),
        };
        options.key = key;
        options.label = label;
        options.description = match (self.key, key) {
            ("plan_changes", "planned_pct") => {
                "Absolute changes as a percent of the previous quantities. This can exceed 100 percent."
            }
            (_, "per_unit") => {
                "Total value of this measure divided by total supplied quantity. Include costs of jobs with zero output."
            }
            (_, "actual_per_unit") => {
                "Actual carried value including parts at actual cost divided by supplied quantity."
            }
            (_, "actual_value") => "Total carried cost including parts at actual cost.",
            (_, "quantity") if self.trial_supply() => {
                "Good output and received quantity in one base unit."
            }
            (_, "estimate_pct") if self.trial_supply() => {
                "Value of this measure as a percent of the estimated supplied value."
            }
            (_, "estimate_pct") if self.received() => {
                "Source difference on purchases and transfers as a percent of their estimated value."
            }
            (_, "days_of_supply") => {
                "Average usable stock divided by average daily demand over all demand pools, using estimated value when the items have different base units."
            }
            (_, "cost") => {
                "Hours at the saved labor and overhead rates. Each center uses its own hourly rate, and a shared stop in the factory total uses the rate of the first center that counts it."
            }
            (_, "lost_cost") => {
                "Actual production cost minus planned production cost at the saved hourly rates."
            }
            ("shipped_goods", "lines") => {
                "Distinct lines with a shipment in the selected period, including sales due before it."
            }
            ("shipped_goods", "quantity") => {
                "Units shipped on the selected days, including sales due before them."
            }
            (OPEN_LATE_LINES, "orders_pct") => {
                "Orders with an open due release as a percent of all orders due through each day."
            }
            (OPEN_LATE_LINES, "quantity_pct") => {
                "Open due units as a percent of all units due through each day."
            }
            (OPEN_LATE_LINES, "value_pct") => {
                "Estimated open value as a percent of all value due through each day. Both amounts exclude releases without a cost."
            }
            (OPEN_LATE_LINES, "quantity") => {
                "Units of due releases still open at day end, averaged by elapsed time."
            }
            (OPEN_LATE_LINES, "orders") => {
                "Distinct orders with an open due release at day end, averaged by elapsed time."
            }
            (OPEN_LATE_LINES, "value") => {
                "Estimated value of due releases still open at day end, averaged by elapsed time."
            }
            (_, "orders_pct") if self.key != "reduced_orders" => {
                "Sales orders with at least one matching line as a percent of the orders due in the same group, with an order counted once in each group where it has a line."
            }
            (_, "average_queue") => {
                "Waiting operation hours divided by open station hours, giving the average number waiting per open station."
            }
            (_, "lost_hours") => {
                "Actual production hours minus planned production hours for the same work, with a negative value showing time saved."
            }
            (OPEN_LATE_LINES, "lines_pct") => {
                "Lines with a due release still open at the end of the day as a percent of all lines due through that day."
            }
            ("items_without_stock", "items") => {
                "Distinct items that had no usable stock at one or more selected sites during some part of the selected time."
            }
            ("scrapped_value", "estimate_pct") => {
                "The value of lost parts and work, including losses on open jobs, as a percent of the estimated good output of completed jobs in the period."
            }
            ("late_reasons", "days_pct") => {
                "Booked days divided by all booked days in the group before selecting reasons."
            }
            ("late_reasons", "lines") => {
                "Distinct affected sales lines. A line may have several reasons."
            }
            ("item_orders", "quantity") => "Original quantities of orders placed in the period.",
            ("item_orders", "average_size") => {
                "Original quantity divided by the number of orders placed."
            }
            ("item_orders", "setup_hours") => {
                "Setup seconds of operations started in the period divided by 3600."
            }
            ("item_orders", "setup_cost") => {
                "Setup valued at each operation rate on the start date."
            }
            ("reduced_orders", "orders_pct") => {
                "First reductions as a percent of distinct jobs and transfers eligible on any selected day."
            }
            (_, "lines_pct") => "Matching lines as a percent of all lines due in the group.",
            (_, "quantity_pct") => {
                "Quantity of matching lines as a percent of all units due in the group."
            }
            (_, "value_pct") => {
                "Estimated value of matching lines as a percent of the value due. Both amounts exclude lines without a cost."
            }
            (_, "quantity") if matches!(self.source, Source::Sales) => {
                "Total quantity of matching sales lines in one base unit."
            }
            (_, "orders") if matches!(self.source, Source::Sales) => {
                "Distinct sales orders with at least one matching line in this group."
            }
            (_, "value") if matches!(self.source, Source::Sales) => {
                "Total quantity times the estimate of each line. Lines without an estimate are left out."
            }
            (_, "quantity") if matches!(self.source, Source::Items { .. }) => {
                "Average usable quantity in one base unit over the selected time."
            }
            (_, "value") if matches!(self.source, Source::Items { .. }) => {
                "Average usable stock at estimated cost over the selected time."
            }
            (_, "stock_pct") => {
                "Selected stock as a percent of all stock value over the same time. The total keeps the site and all explicit filters."
            }
            (_, "inventory_pct") => {
                "Share of inventory value over the selected time. Inventory includes stock, work in progress, transit and processing."
            }
            (_, "estimate_pct") => {
                "Amount as a percent of the estimated good output of completed jobs."
            }
            (_, "cheapest_pct") => {
                "Extra purchase cost as a percent of the cost at the cheapest valid price."
            }
            ("load_pct", "hours") => "Total setup and production hours.",
            (_, "open_pct") => "Hours as a percent of the open station hours in the same group.",
            ("vendor_on_time_pct", "deliveries") => "Deliveries that arrived on time.",
            ("vendor_late", "deliveries_pct") => {
                "Late and missing deliveries as a percent of deliveries due."
            }
            ("vendor_average_days_late", "highest_days") => {
                "Longest delay of a late or missing delivery. A missing delivery counts through the first day after close."
            }
            ("vendor_average_days_late", "total_days") => {
                "Total days late of late and missing purchases."
            }
            ("average_days_late", "total_days") => "Total days late of lines shipped late.",
            ("average_days_late" | "max_days_late", "highest_days") => {
                "Longest delay of a line shipped late."
            }
            (_, "highest_days") => "Longest delay including the age of lines still open.",
            (_, "total_days") => "Total days late including the age of lines still open.",
            _ => self.description,
        };
        ListedUnit {
            options,
            unit_text: h.unit_text,
            digits: h.digits,
            percent: h.percent,
            aggregation: h.aggregation,
            numerator: match key {
                "actual_value" | "actual_per_unit" => "Actual carried cost",
                "quantity" if self.trial_supply() => "Supplied quantity",
                "average_size" | "quantity" if self.key == "item_orders" => {
                    "Original order quantity"
                }
                "orders_pct" if self.key == "reduced_orders" => "First reductions",
                "setup_cost" => "Setup cost",
                "setup_hours" => "Setup hours",
                "lines" if self.key == "late_reasons" => "Distinct affected lines",
                "quantity_pct" if self.key == OPEN_LATE_LINES => "Open due quantity at day end",
                "orders_pct" if self.key == OPEN_LATE_LINES => {
                    "Orders with an open due release at day end"
                }
                "value_pct" if self.key == OPEN_LATE_LINES => {
                    "Estimated value of open due releases at day end"
                }
                "quantity_pct" => "Quantity of matching lines",
                "orders_pct" => "Distinct orders with matching lines",
                "value_pct" => "Estimated value of matching lines",
                "empty_pct" => "Item-site seconds without stock",
                "average_days" => "Sum of eligible delays",
                "efficiency_pct" => "Planned run hours",
                "open_pct" if self.key == "load_pct" => "Setup and run hours",
                "deliveries_pct" if self.key == "vendor_on_time_pct" => "Deliveries on time",
                _ => self.label,
            },
            base,
            requires_same_unit: self.quantity(),
            unavailable_cases: Vec::new(),
            unavailable_dimensions,
        }
    }
}

pub(super) fn new_period(m: &Metric, by: &[String], filters: &MetricFilters) -> bool {
    let unit = default_unit(m);
    unit.trial_supply() && (by.iter().any(|d| d == "trial") || filters.trial.is_some())
        || (unit.order_activity() || unit.received())
            && (by
                .iter()
                .any(|d| matches!(d.as_str(), "item" | "site" | "order_type"))
                || filters.order_type.is_some()
                || filters
                    .ids
                    .keys()
                    .any(|d| matches!(d, Dimension::Item | Dimension::Site)))
        || unit.detail().is_some()
            && (by
                .iter()
                .any(|d| matches!(d.as_str(), "day" | "week" | "month"))
                || filters.day != DateFilter::default()
                || filters.week != DateFilter::default()
                || filters.month != DateFilter::default()
                || unit.cost_detail()
                    && (by.iter().any(|d| d == "site")
                        || filters.ids.contains_key(&Dimension::Site)))
}

#[test]
fn overdue_ratios_have_equal_day_weights() {
    let metric = measures()
        .find(|m| m.key == OPEN_LATE_LINES)
        .unwrap_or_else(|| unreachable!("overdue lines"));
    for choice in ["lines_pct", "quantity_pct", "value_pct", "orders_pct"] {
        assert!(
            !selection(*metric, choice).is_average_over_time(),
            "{choice}"
        );
    }
}

#[test]
fn distinct_lines_keep_partial_periods() {
    let metric = measures()
        .find(|m| m.key == "late_reasons")
        .unwrap_or_else(|| unreachable!("late reasons"));
    assert!(!selection(*metric, "lines").is_sum_over_days());
}
