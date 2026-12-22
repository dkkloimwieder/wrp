// Each entry gives the readable name, SQL expression and required joins in dependency order.
pub(super) type Field = (&'static str, &'static str, &'static [&'static str]);

const ITEM: &str = "LEFT JOIN item i ON i.id=t.item_id";
const ITEM_NUMBER: Field = ("item.number", "i.number", &[ITEM]);
const ITEM_UNIT: Field = (
    "item.base_uom.code",
    "u.code",
    &[
        ITEM,
        "LEFT JOIN unit_of_measure u ON u.uom_type_id=i.uom_type_id AND u.base",
    ],
);
const OP: &str = "LEFT JOIN sched_operation_schedule op ON (op.sched_run_id,op.id)=(t.sched_run_id,t.operation_schedule_id)";
const ORDER: &str =
    "LEFT JOIN sched_order o ON (o.sched_run_id,o.id)=(op.sched_run_id,op.sched_order_id)";
const WORK: &str = "LEFT JOIN work_order w ON w.id=o.work_order_id";
const FIRM: &str = "LEFT JOIN mrp_firm_planned_order f ON f.id=o.firm_planned_order_id";
const PLAN: &str = "LEFT JOIN mrp_planned_order p ON p.id=o.planned_order_id";
const ORDER_ITEM: &str = "LEFT JOIN item i ON i.id=o.item_id";
const DEMAND_LINE: &str =
    "LEFT JOIN work_order_operation_line l ON l.id=t.demand_work_order_operation_line_id";
const REQUIREMENT: &str =
    "LEFT JOIN mrp_requirement r ON (r.mrp_run_id,r.id)=(t.mrp_run_id,t.requirement_id)";
const GROUP: &str = "LEFT JOIN sched_resource_group g ON g.id=t.group_id";
const RESOURCE: Field = (
    "resource.code",
    "res.code",
    &["LEFT JOIN sched_resource res ON res.id=t.resource_id"],
);
const GROUP_CODE: Field = ("group.code", "g.code", &[GROUP]);
const SITE: Field = (
    "site_location.number",
    "site.number",
    &["LEFT JOIN location site ON site.id=t.site_location_id"],
);
const WORK_CENTER: Field = (
    "work_center.number",
    "wc.number",
    &["LEFT JOIN work_center wc ON wc.id=t.work_center_id"],
);
const WORK_OP: &str = "LEFT JOIN work_order_operation wo ON wo.id=t.work_order_operation_id";
const BOM_OP: &str = "LEFT JOIN bom_operation bo ON bo.id=t.bom_operation_id";
const WORK_NUMBER: Field = ("work_order_operation.number", "wo.number", &[WORK_OP]);
const BOM_NUMBER: Field = ("bom_operation.number", "bo.number", &[BOM_OP]);

macro_rules! number {
    ($name:literal) => {
        number!($name, $name)
    };
    ($name:literal, $table:literal) => {
        related!($name, $table, "number")
    };
}

macro_rules! related {
    ($name:literal, $table:expr, $field:literal) => {
        (
            concat!($name, ".", $field),
            concat!($name, ".", $field),
            &[concat!(
                "LEFT JOIN ",
                $table,
                " ",
                $name,
                " ON ",
                $name,
                ".id=t.",
                $name,
                "_id"
            )],
        )
    };
}

fn lookup(table: &str, column: &str) -> Option<Field> {
    macro_rules! lookups {
        ($($table:literal),*) => {
            match (table, column) {
                $(
                    ($table, "type_id") => Some(related!("type", concat!($table, "_type"), "code")),
                    ($table, "status_id") => Some(related!("status", concat!($table, "_status"), "code")),
                )*
                _ => None,
            }
        };
    }
    lookups!(
        "subsidiary",
        "location",
        "item",
        "work_center",
        "vendor",
        "customer",
        "bom",
        "bom_revision",
        "bom_operation",
        "bom_operation_line",
        "demand_pool",
        "allocation",
        "allocation_line",
        "purchase_order",
        "purchase_order_line",
        "purchase_order_line_release",
        "sales_order",
        "sales_order_line",
        "sales_order_line_release",
        "transfer_order",
        "transfer_order_line",
        "work_order",
        "work_order_operation",
        "work_order_operation_line",
        "receipt",
        "receipt_line",
        "lot",
        "inventory"
    )
}

// Only join through IDs that survive grouping. The same ID names have the
// same targets across catalog and operations, except for status and type.
pub(crate) fn sort_fields<'a>(table: &str, columns: impl Iterator<Item = &'a str>) -> Vec<Field> {
    let inputs =
        super::tables::CATALOG.contains(&table) || super::tables::OPERATIONS.contains(&table);
    let mut result = Vec::new();
    for column in columns {
        let field: Field = match column {
            "item_id" if !inputs => ITEM_NUMBER,
            _ if !inputs => continue,
            "item_id" => {
                result.extend([ITEM_NUMBER, ITEM_UNIT]);
                continue;
            }
            "status_id" | "type_id" => {
                result.extend(lookup(table, column));
                continue;
            }
            "subsidiary_id" => number!("subsidiary"),
            "location_id" => number!("location"),
            "vendor_id" => number!("vendor"),
            "customer_id" => number!("customer"),
            "demand_pool_id" => number!("demand_pool"),
            "bom_id" => number!("bom"),
            "bom_revision_id" => number!("bom_revision"),
            "bom_operation_line_id" => number!("bom_operation_line"),
            "purchase_order_id" => number!("purchase_order"),
            "purchase_order_line_id" => number!("purchase_order_line"),
            "purchase_order_line_release_id" => number!("purchase_order_line_release"),
            "sales_order_id" => number!("sales_order"),
            "sales_order_line_id" => number!("sales_order_line"),
            "transfer_order_id" => number!("transfer_order"),
            "transfer_order_line_id" => number!("transfer_order_line"),
            "receipt_id" => number!("receipt"),
            "work_order_id" => number!("work_order"),
            "allocation_id" => number!("allocation"),
            "production_execution_id" => number!("production_execution"),
            "uom_id" => related!("uom", "unit_of_measure", "code"),
            "stock_uom_id" => related!("stock_uom", "unit_of_measure", "code"),
            "weight_uom_id" => related!("weight_uom", "unit_of_measure", "code"),
            "purchase_uom_id" => related!("purchase_uom", "unit_of_measure", "code"),
            "sales_uom_id" => related!("sales_uom", "unit_of_measure", "code"),
            "consumption_uom_id" => related!("consumption_uom", "unit_of_measure", "code"),
            "site_location_id" => SITE,
            "work_center_id" => WORK_CENTER,
            "work_order_operation_id" => WORK_NUMBER,
            "bom_operation_id" => BOM_NUMBER,
            "parent_location_id" => number!("parent_location", "location"),
            "src_site_location_id" => number!("src_site_location", "location"),
            "dst_site_location_id" => number!("dst_site_location", "location"),
            "parent_subsidiary_id" => number!("parent_subsidiary", "subsidiary"),
            "origin_receipt_line_id" => number!("origin_receipt_line", "receipt_line"),
            "supply_purchase_order_line_id" => {
                number!("supply_purchase_order_line", "purchase_order_line")
            }
            "supply_purchase_order_line_release_id" => number!(
                "supply_purchase_order_line_release",
                "purchase_order_line_release"
            ),
            "supply_work_order_id" => number!("supply_work_order", "work_order"),
            "supply_transfer_order_line_id" => {
                number!("supply_transfer_order_line", "transfer_order_line")
            }
            "demand_sales_order_line_id" => number!("demand_sales_order_line", "sales_order_line"),
            "demand_sales_order_line_release_id" => number!(
                "demand_sales_order_line_release",
                "sales_order_line_release"
            ),
            "demand_work_order_operation_line_id" => number!(
                "demand_work_order_operation_line",
                "work_order_operation_line"
            ),
            "demand_transfer_order_line_id" => {
                number!("demand_transfer_order_line", "transfer_order_line")
            }
            "uom_type_id" => related!("uom_type", "unit_of_measure_type", "code"),
            "requirement_id" => related!("requirement", "operation_requirement", "code"),
            "inventory_type_id" => related!("inventory_type", "inventory_type", "code"),
            "calendar_id" => related!("calendar", "calendar", "code"),
            "shift_calendar_id" => related!("shift_calendar", "shift_calendar", "code"),
            _ => continue,
        };
        result.push(field);
    }
    result
}

pub(crate) fn fields(table: &str) -> Vec<Field> {
    let mut result: Vec<Field> = Vec::new();
    if matches!(
        table,
        "mrp_requirement"
            | "mrp_supply"
            | "mrp_action_message"
            | "mrp_planned_order"
            | "mrp_firm_planned_order"
            | "mrp_firm_planned_order_line"
            | "sched_order"
    ) {
        result.extend([ITEM_NUMBER, ITEM_UNIT]);
        result.push(SITE);
        if table != "sched_order" {
            result.push(number!("demand_pool"));
        }
    }
    match table {
        "mrp_run" => result.push(number!("subsidiary")),
        "mrp_planned_order" | "mrp_firm_planned_order" => {
            result.push(number!("vendor"));
            result.push(number!("src_site_location", "location"));
            result.push(number!("bom"));
            result.push(number!("bom_revision"));
            if table == "mrp_firm_planned_order" {
                result.push(number!("converted_purchase_order", "purchase_order"));
                result.push(number!("converted_work_order", "work_order"));
                result.push(number!("converted_transfer_order", "transfer_order"));
            }
        }
        "mrp_requirement" => {
            result.push(number!("demand_sales_order_line", "sales_order_line"));
            result.push(number!(
                "demand_sales_order_line_release",
                "sales_order_line_release"
            ));
            result.push(number!("demand_transfer_order_line", "transfer_order_line"));
            result.push((
                "demand_work_order_operation_line.number",
                "l.number",
                &[DEMAND_LINE],
            ));
            result.push((
                "demand_work_order.number",
                "w.number",
                &[
                    DEMAND_LINE,
                    "LEFT JOIN work_order_operation wo ON wo.id=l.work_order_operation_id",
                    "LEFT JOIN work_order w ON w.id=wo.work_order_id",
                ],
            ));
        }
        "mrp_supply" => {
            result.push(number!("purchase_order_line"));
            result.push(number!("purchase_order_line_release"));
            result.push(number!("work_order"));
            result.push(number!("transfer_order_line"));
        }
        "mrp_pegging" => {
            result.push(number!("allocation_line"));
            result.push((
                "requirement.item.number",
                "i.number",
                &[REQUIREMENT, "LEFT JOIN item i ON i.id=r.item_id"],
            ));
            result.push(("requirement.need_date", "r.need_date", &[REQUIREMENT]));
            result.push((
                "supply.supply_type",
                "s.supply_type",
                &["LEFT JOIN mrp_supply s ON (s.mrp_run_id,s.id)=(t.mrp_run_id,t.supply_id)"],
            ));
        }
        "equipment" | "sched_resource_group" | "sched_resource" => {
            result.extend([SITE, WORK_CENTER]);
            if table == "sched_resource" {
                result.push(number!("equipment"));
                result.push(number!("employee"));
                result.push((
                    "shift_calendar.code",
                    "cal.code",
                    &["LEFT JOIN shift_calendar cal ON cal.id=t.shift_calendar_id"],
                ));
            }
        }
        "sched_site_policy" => result.push(SITE),
        "sched_resource_group_member" => {
            result.extend([GROUP_CODE, RESOURCE]);
            result.push((
                "site_location.number",
                "site.number",
                &[
                    GROUP,
                    "LEFT JOIN location site ON site.id=g.site_location_id",
                ],
            ));
        }
        "sched_resource_capability"
        | "sched_bom_operation_req_capability"
        | "sched_work_order_operation_req_capability"
        | "sched_capacity_load_capability" => {
            if table == "sched_resource_capability" {
                result.push(RESOURCE);
            }
            result.push((
                "capability.code",
                "cap.code",
                &["LEFT JOIN sched_capability cap ON cap.id=t.capability_id"],
            ));
        }
        "sched_setup_matrix" => {
            result.extend([RESOURCE, GROUP_CODE]);
            result.push((
                "from_setup_family.code",
                "a.code",
                &["LEFT JOIN sched_setup_family a ON a.id=t.from_setup_family_id"],
            ));
            result.push((
                "to_setup_family.code",
                "b.code",
                &["LEFT JOIN sched_setup_family b ON b.id=t.to_setup_family_id"],
            ));
        }
        "sched_bom_operation_policy"
        | "sched_work_order_operation_policy"
        | "sched_bom_operation_resource_req"
        | "sched_work_order_operation_resource_req" => {
            result.push(if table.starts_with("sched_bom") {
                BOM_NUMBER
            } else {
                WORK_NUMBER
            });
            if table.ends_with("_policy") {
                result.push((
                    "setup_family.code",
                    "sf.code",
                    &["LEFT JOIN sched_setup_family sf ON sf.id=t.setup_family_id"],
                ));
            } else {
                result.extend([RESOURCE, GROUP_CODE]);
            }
        }
        "sched_order" => result.push(number!("work_order")),
        "sched_operation_schedule" => {
            const OWNER: &str = "LEFT JOIN sched_order o ON (o.sched_run_id,o.id)=(t.sched_run_id,t.sched_order_id)";
            result.extend([WORK_NUMBER, BOM_NUMBER]);
            result.push((
                "order.number_or_type",
                "coalesce(w.number,f.order_type,p.order_type)",
                &[OWNER, WORK, FIRM, PLAN],
            ));
            result.push(("item.number", "i.number", &[OWNER, ORDER_ITEM]));
            const CENTER: &str =
                "LEFT JOIN work_center wc ON wc.id=coalesce(wo.work_center_id,bo.work_center_id)";
            result.push((
                "work_center.number",
                "wc.number",
                &[WORK_OP, BOM_OP, CENTER],
            ));
        }
        "sched_resource_booking" => {
            result.extend([RESOURCE, GROUP_CODE]);
            result.push((
                "order.number_or_type",
                "coalesce(w.number,f.order_type,p.order_type)",
                &[OP, ORDER, WORK, FIRM, PLAN],
            ));
            result.push(("item.number", "i.number", &[OP, ORDER, ORDER_ITEM]));
            result.push(("operation_schedule.line_number", "op.line_number", &[OP]));
        }
        "sched_capacity_load" | "sched_exception_message" => result.extend([RESOURCE, GROUP_CODE]),
        _ => {}
    }
    result
}
