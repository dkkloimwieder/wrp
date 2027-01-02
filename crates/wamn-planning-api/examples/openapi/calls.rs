use serde_json::{Value, json};

use super::{
    TableColumns, array, complete, nullable, object,
    readable::{FIRM_FIELDS, FIRM_STATUSES},
    records::{COST_FIELDS, Insert, RECORDS, VENDOR_PERFORMANCE},
    reference, tables,
};

use wamn_mrp::CostFaultCode;

pub(super) const JSON: &str = "application/json";
const CSV: &str = "text/csv";

pub(super) fn response(description: &str, media: &str, schema: Value) -> Value {
    json!({"description":description,"content":{(media):{"schema":schema}}})
}

pub(super) fn error_schema(status: u16, detail: &str) -> Value {
    let (code, description) = match status {
        400 => ("bad_request", "Invalid body, query or identifier."),
        404 => ("not_found", "Unknown identifier or site."),
        405 => ("method_not_allowed", "This method is not allowed."),
        409 => (
            "conflict",
            "An active run, a stale order, a cancelled order, an unavailable plan, a required catalog row or a transaction conflict prevents this action.",
        ),
        413 => ("payload_too_large", "The request body is too large."),
        415 => (
            "unsupported_media_type",
            "Use the documented request media type.",
        ),
        422 => ("invalid_data", "The options or data failed validation."),
        500 => (
            "internal_error",
            "The service could not complete the request.",
        ),
        _ => unreachable!("Missing error code for {status}"),
    };
    let mut fields = json!({"code":{"type":"string","enum":[code]},"message":{"type":"string"}});
    if status == 422 && !detail.is_empty() {
        fields["errors"] = array(reference(detail));
    }
    let mut schema = complete(fields);
    schema["description"] = json!(description);
    schema
}

pub(super) fn error(status: u16) -> Value {
    response(
        "Request failed.",
        JSON,
        reference(&format!("Error{status}")),
    )
}

pub(super) fn operation(summary: &str, result: Value, errors: &[u16]) -> Value {
    let mut op = json!({"summary":summary,"responses":{"200":response("Success",JSON,result)}});
    for &status in errors {
        op["responses"][status.to_string()] = error(status);
    }
    op
}

pub(super) fn write(summary: &str, request: Value, result: Value) -> Value {
    let mut op = operation(summary, result, &[400, 409, 413, 415, 422, 500]);
    op["requestBody"] = json!({"required":true,"content":{(JSON):{"schema":request}}});
    op
}

fn run_fields(status: &[&str], names: &[&str]) -> Value {
    let mut counts = json!({});
    for name in names {
        counts[*name] = json!({"type":"integer"});
    }
    json!({
        "run_id":{"type":"string","format":"uuid"}, "status":{"type":"string","enum":status},
        "admission_seq":{"type":"integer","description":"Zero for a simulation."},
        "warnings":array(json!({"type":"string"})), "counts":complete(counts)
    })
}

fn runs(paths: &mut Value) {
    let mut options = json!({
        "snapshot_at":{"type":["string","null"],"format":"date-time","description":"Defaults to the current time."},
        "horizon_days":{"type":["integer","null"],"minimum":1,"default":180},
        "simulation":{"type":"boolean","default":false,"description":"Save results without publishing them."}
    });
    let mut mrp = options.clone();
    mrp["plan_capacity"] = json!({"type":["boolean","null"], "description":"Override the system setting for this run."});
    mrp["combine_days"] = json!({"type":["integer","string","null"],"minimum":0,"maximum":i32::MAX,"pattern":"^item$","description":"Calendar days of needs to combine into one lot for this run, or \"item\" for the policy of each item. Applies to MRP items with the rule l4l or poq and only make sources. Omit or send null to use the system setting.","examples":[7,"item"]});
    mrp["forecast_scenario"] = json!({"type":["string","null"],"default":"baseline"});
    let mut result = run_fields(
        &["published", "completed", "stale"],
        &[
            "planned_orders",
            "planned_order_loads",
            "capacity_loads",
            "supplies",
            "requirements",
            "peggings",
            "actions",
        ],
    );
    result["plan_capacity"] =
        json!({"type":"boolean","description":"The effective setting for this run."});
    result["capacity_limit_pct"] = json!({"type":["string","null"],"description":"System percentage at extraction before work center overrides. Null when capacity is off. Historical run rows retain only plan_capacity."});
    result["capacity_buffer_days"] = json!({"type":["integer","null"],"minimum":0,"description":"Preferred buffer in site working days at extraction. Null when capacity is off."});
    result["combine_days"] = json!({"type":["integer","string"],"minimum":0,"maximum":i32::MAX,"pattern":"^item$","description":"Calendar days of needs that this run combined for made items, or \"item\" when each item used its own policy. Never null, so you can send the value back in a request. The column mrp_run.combine_days is null for \"item\".","examples":[7,"item"]});
    paths["/api/mrp/run"]["post"] = write(
        "Run MRP. A stale plan still returns success.",
        object(mrp, &[]),
        complete(result),
    );

    options["mrp_run_id"] = json!({"type":["string","null"],"format":"uuid","description":"Defaults to the published MRP run. Without one the service returns 409."});
    options["capacity_mode"] = json!({"type":["string","null"],"enum":["finite","infinite",null],"default":"finite","description":"Infinite capacity requires a simulation."});
    options["direction"] = json!({"type":["string","null"],"enum":["forward","backward",null],"default":"forward","description":"Backward scheduling requires infinite capacity."});
    options["material_mode"] =
        json!({"type":["string","null"],"enum":["on","off",null],"default":"on"});
    options["material_scope"] = json!({"type":["string","null"],"enum":["operation","order",null],"default":"operation","description":"Each operation waits for its own parts. With order, an unstarted job waits for all parts before it starts. Order requires material_mode on."});
    options["supply_links"] = json!({"type":"string","enum":["shared","fixed"],"description":"Defaults to the system setting."});
    options["max_days_early"] = json!({"type":["integer","null"],"minimum":-1,"maximum":2147483647,"default":0,"description":"Allow planned and firm planned orders to start this many calendar days before the MRP release date. Use -1 to remove the limit. Any value other than zero requires material_mode on.","examples":[0,2,-1]});
    options["priority_policy"] = json!({"type":["string","null"],"enum":["due_date","critical_ratio","latest_start","setup_aware_due_date",null],"default":"due_date","description":"Which work gets its place first. latest_start: due date minus the remaining work, counted in the normal opening hours. Days that pass do not change its order. Finite capacity does not support setup_aware_due_date."});
    options["lookahead_s"] = json!({"type":["integer","null"],"minimum":0,"maximum":2147483647,"description":"Supply seconds only for setup_aware_due_date. That policy requires this value."});
    options["fail_fast"] = json!({"type":"boolean","default":false,"description":"Stop at the first error in an order or a transfer."});
    let mut schedule = write(
        "Run the schedule.",
        object(options, &[]),
        complete(run_fields(
            &["published", "completed"],
            &[
                "operations",
                "bookings",
                "load_rows",
                "exceptions",
                "orders",
                "transfers",
                "firmed_orders",
                "late_transfers",
            ],
        )),
    );
    schedule["responses"]["404"] = error(404);
    paths["/api/scheduling/run"]["post"] = schedule;
}

fn scheduling_summary() -> Value {
    let orders = complete(json!({
        "total":{"type":"integer","description":"All orders in the scheduling run."},
        "unscheduled":{"type":"integer","description":"Orders with no operations or at least one operation without a scheduled finish."},
        "late":{"type":"integer","description":"Fully scheduled orders whose last operation ends after the order's due time."},
        "average_days_late":{"type":["number","null"],"description":"Mean of the rounded delays of late orders only. Null if none are late."},
        "max_days_late":{"type":["integer","null"],"description":"Largest rounded delay of a late order. Null if none are late."}
    }));
    let transfers = complete(json!({
        "total":{"type":"integer","description":"All transfers in the scheduling run. Zero without a linked MRP run."},
        "unscheduled":{"type":"integer","description":"Transfers without a dispatch and an arrival, including those with invalid data."},
        "late":{"type":"integer","description":"Transfers that arrive after their due time. Goods processing does not count."},
        "average_days_late":{"type":["number","null"],"description":"Mean of the rounded delays of late transfers only. Null if none are late."},
        "max_days_late":{"type":["integer","null"],"description":"Largest rounded delay of a late transfer. Null if none are late."}
    }));
    let lines = nullable(complete(json!({
        "total":{"type":"integer","description":"Distinct sales lines with requirements in the linked MRP run, including purchases and uncovered lines."},
        "made":{"type":"integer","description":"Lines pegged directly to at least one work order or firm or planned make order."},
        "transferred":{"type":"integer","description":"Lines pegged directly to at least one transfer in the schedule. This covers transfer order lines and firm and planned transfers. A transfer that was fully dispatched or closed before the scheduling run is not in the schedule and does not count. A line with production and transfers counts in both made and transferred."},
        "evaluated":{"type":"integer","description":"Made or transferred lines for which every directly pegged production order and every directly pegged transfer in the schedule is fully scheduled."},
        "unscheduled":{"type":"integer","description":"Made or transferred lines with at least one directly pegged production order that is missing from the schedule or not fully scheduled, or at least one directly pegged transfer that the schedule contains but cannot place. This includes a transfer without a known end of goods processing."},
        "late":{"type":"integer","description":"Count an evaluated line if direct production ends or transferred goods become usable after local midnight on the day after the line or release need date."},
        "average_days_late":{"type":["number","null"],"description":"Mean of the rounded delays of late evaluated lines only. Null if none are late."},
        "max_days_late":{"type":["integer","null"],"description":"Largest rounded delay of a late evaluated line. Null if none are late."}
    })));
    let result = complete(json!({
        "run_id":{"type":"string","format":"uuid","description":"Selected scheduling run."},
        "mrp_run_id":{"type":["string","null"],"format":"uuid","description":"MRP run linked to the schedule, or null if there is none."},
        "plan_capacity":{"type":["boolean","null"],"description":"Whether the linked MRP run planned by capacity, or null if there is no linked run."},
        "material_scope":{"type":"string","enum":["operation","order"],"description":"The material scope of the selected schedule."},
        "max_days_early":{"type":"integer","minimum":-1,"maximum":2147483647,"description":"The number of calendar days the selected schedule allows before the MRP release date. A value of -1 removes the release date limit."},
        "orders":orders, "transfers":transfers, "sales_lines":lines
    }));
    let mut get = operation(
        "Summarize schedule orders, transfers and the lateness of sales lines.",
        result,
        &[400, 404, 409, 500],
    );
    get["parameters"] = json!([{"in":"query","name":"run","schema":{"type":"string","format":"uuid"},
        "description":"Scheduling run ID. Defaults to the published schedule. Without a published schedule, omitting run returns 409. A running or failed run returns 409 with the status in the message."}]);
    get["description"] = json!(
        "Without a linked MRP run, sales_lines is null. \
         For sales lines, count only production and transfers that MRP assigns directly to the line or release. \
         Exclude purchases, goods in transit and indirect component demand. \
         Also exclude a transfer that the schedule does not contain, \
         for example after a full dispatch between the MRP run and the scheduling run. \
         If the MRP run covers one subsidiary, also exclude goods from a site of another subsidiary. \
         Production is ready at its last finish, without goods processing. \
         A transfer is ready after its arrival and the goods processing at the destination. \
         Each line or release has a need date. It ends at midnight on the next calendar day \
         in the schedule's planning time zone. If midnight occurs twice, use the first one. \
         Goods that are ready exactly at that midnight count as on time. \
         If the last goods are ready later, count the seconds from that midnight. \
         Count each line once and use its largest delay. \
         For orders, transfers and lines, round each positive delay up to whole 24-hour days before averaging."
    );
    get
}

fn scheduling_path() -> Value {
    let time = json!({"type":["string","null"],"format":"date-time"});
    let note = |mut schema: Value, text: &str| {
        schema["description"] = json!(text);
        schema
    };
    let step = complete(json!({
        "position":{"type":"integer","minimum":1,"description":"1 is the last supply of the sale."},
        "type":{"type":"string","enum":["operation","transfer","part","order"],"description":"An order appears only if it has invalid data."},
        "id":{"type":"string","format":"uuid","description":"ID of the operation schedule, the scheduled transfer, the item or the scheduled order."},
        "reason":{"type":["string","null"],"description":"Reason of the start, or why the work has no place, as in sched_start_reason. The next step is its holder. Null for a part, and for an order or a transfer with invalid data."},
        "own":{"type":"boolean","description":"True up to the first wait for a station. The steps after it belong to other work."},
        "start_at":note(time.clone(), "Start of the operation or dispatch of the transfer. Null for a part and for work without a place."),
        "end_at":note(time, "End of the operation, arrival of the transfer or latest date of the part. Null without a date."),
        "wait_s":{"type":["integer","null"],"description":"Open seconds of waiting for the station. Null for a transfer, a part and work without a place."},
        "holder_due_later":{"type":["boolean","null"],"description":"Whether the next step belongs to an order with a later due time and the station did it first. An order without a due time counts as later than each dated one. With the rules critical_ratio and latest_start this is normal, because a job with more work left can go first. The rule is in sched_run.priority_policy. Null for a transfer, a part and work without a place."}
    }));
    let mut get = operation(
        "Follow a sale back to what decided its end.",
        complete(json!({
            "sale":{"type":"string","format":"uuid"},
            "complete":{"type":"boolean","description":"False if the path has more than 1,000 steps. The answer then has the first 1,000."},
            "steps":array(step)
        })),
        &[400, 404, 409, 500],
    );
    get["parameters"] = json!([
        {"in":"query","name":"sale","required":true,"schema":{"type":"string","format":"uuid"},
         "description":"ID of the row in sched_sale."},
        {"in":"query","name":"run","schema":{"type":"string","format":"uuid"},
         "description":"Scheduling run ID. Defaults to the published schedule. Without one, the answer is 409."}
    ]);
    get["description"] = json!(
        "Each step names the last condition of its start, and the next step is what held it. \
         The path of a late sale starts at the supply with the largest delay. \
         The path of a sale without a date starts at its first supply without a usable time. \
         If the schedule does not contain this supply at all, the list of steps is empty. \
         A run that is running, has failed or has no explanation returns 409."
    );
    get
}

fn order_filters(columns: &TableColumns, table: &str) -> Value {
    let mut props = json!({
        "search":{"type":"string","minLength":1,"description":"Case-insensitive literal substring. Specify search_in for these order tables."},
        "search_in":{"oneOf":[{"type":"string"},{"type":"array","minItems":1,"items":{"type":"string"}}],
            "description":"Use a comma-separated string or a list of text columns from x-search-columns on the table route."}
    });
    for (name, ty) in &columns[table] {
        let (equality, bounds) = match ty.as_str() {
            "numeric" => ("OrderNumberFilter", Some(json!(["string", "number"]))),
            "smallint" | "integer" | "bigint" => {
                ("OrderIntegerFilter", Some(json!(["string", "integer"])))
            }
            "date" | "timestamp with time zone" | "time without time zone" => {
                ("OrderStringFilter", Some(json!("string")))
            }
            "boolean" => ("OrderBooleanFilter", None),
            _ => ("OrderStringFilter", None),
        };
        props[name] = reference(equality);
        if let Some(types) = bounds {
            for suffix in ["from", "to"] {
                props[format!("{name}_{suffix}")] = json!({"type":types});
            }
        }
    }
    if table == "mrp_planned_order" {
        let values = FIRM_STATUSES.join("|");
        props["firm_status"] = json!({"oneOf":[
            reference("FirmStatus"),array(reference("FirmStatus")),
            {"type":"string","pattern":format!("^({values})(,({values}))+$")}
        ]});
    }
    let mut filters = object(props, &[]);
    filters["description"] = json!(format!(
        "Use the filters of GET /api/mrp/table/{table}. An empty object matches all rows in scope. Use a comma-separated string or a JSON list for equality, null for missing values and _from or _to for inclusive bounds."
    ));
    filters
}

/// A call for many orders.
enum BulkAction<'a> {
    Firm,
    /// Has the answer of the call for one order.
    Convert(&'a Value),
    Unfirm,
}

fn bulk_order(summary: &str, filters: Value, action: &BulkAction<'_>) -> Value {
    let uuid = json!({"type":"string","format":"uuid"});
    let ids = complete(json!({"ids":{"type":"array","minItems":1,"items":uuid,
        "description":"Send at most 1,000 distinct IDs. Repeated IDs count once. The service rejects larger selections before writing any orders."}}));
    let (required, run): (&[&str], _) = match action {
        BulkAction::Firm => (
            &["run", "filters"],
            "ID of the MRP run whose planned orders to firm.",
        ),
        BulkAction::Convert(_) | BulkAction::Unfirm => (
            &["filters"],
            "Filter by origin_run_id even if the original run no longer exists. Omit to include all runs.",
        ),
    };
    let filtered = object(
        json!({
            "run":{"type":"string","format":"uuid","description":run},
            "filters":filters,
            "limit":{"type":"integer","minimum":1,"maximum":1000,"default":1000},
            "after":{"type":"string","format":"uuid","description":"Select IDs strictly greater than this ID. Use next_after from the previous part."}
        }),
        required,
    );
    let count = json!({"type":"integer","minimum":0});
    let mut failure = json!({"id":uuid,"code":{"type":"string"},"message":{"type":"string"}});
    if matches!(action, BulkAction::Unfirm) {
        failure["reason"] = json!({"type":"string","enum":["unknown","converted"],"description":"unknown: no firm planned order has this ID. The code is not_found. converted: the firm planned order already has a purchase, work or transfer order. The code is conflict."});
    }
    let mut fields = json!({
        "selected":count,"done":count,"already_done":count,"failed":count,
        "next_after":{"type":["string","null"],"format":"uuid","description":"Last selected ID if more matches remain. Null for explicit IDs and the last part."},
        "failures":array(complete(failure))
    });
    if let BulkAction::Convert(convert) = action {
        let mut warning = convert["properties"].clone();
        warning["id"] = uuid.clone();
        fields["warnings"] = array(complete(warning));
        fields["warnings"]["description"] = json!(
            "Only new conversions with a change in availability or a fallback assignment. Retries do not repeat warnings."
        );
        fields["orders"] = array(complete(json!({
            "id":uuid,"order_type":convert["properties"]["order_type"],"order_id":uuid,"created":{"type":"boolean"}
        })));
        fields["orders"]["description"] = json!(
            "Each successful conversion pairs the firm planned order id with its operational order_id, also on retries."
        );
    }
    let mut result = complete(fields);
    result["properties"]["remaining"] = json!({"type":"integer","minimum":0,"description":"Only for filters. Number of matches after this part at selection time."});
    let mut op = write(summary, json!({"oneOf":[ids,filtered]}), result);
    op["description"] = json!(match action {
        BulkAction::Firm => {
            "The service selects one part in ascending ID order and commits each order separately. HTTP 200 includes individual failures. A client disconnect does not stop the part. A lost database connection stops it and returns a service error. Earlier commits stand. A cancelled firm order becomes firm again if its run is the published one. It keeps its ID and counts in done."
        }
        BulkAction::Convert(_) => {
            "The service selects one part in ascending ID order and commits each order separately. HTTP 200 includes individual failures. A client disconnect does not stop the part. A lost database connection stops it and returns a service error. Earlier commits stand."
        }
        BulkAction::Unfirm => {
            "Sets firm planned orders to cancelled. The next MRP run plans their needs again. The service selects one part in ascending ID order and changes it in one transaction. HTTP 200 includes refused orders. They do not stop the others. A database error changes no order of the part. A client disconnect does not stop the part. The rows stay, and you can firm the same planned order again while its run is the published one. An authoritative MRP run in progress ends as stale."
        }
    });
    if matches!(action, BulkAction::Firm) {
        op["responses"]["404"] = error(404);
    }
    op
}

fn orders(paths: &mut Value, schemas: &mut Value, columns: &TableColumns) {
    let mut firm = schemas["mrp_firm_planned_order"]["properties"].clone();
    if let Some(fields) = firm.as_object_mut() {
        // Ranking fields and first dates belong to the table.
        fields.remove("origin_split_index");
        fields.remove("origin_admission_seq");
        fields.remove("first_need_date");
        fields.remove("refill_date");
    }
    firm["origin_snapshot_at"] = json!({"type":["string","null"],"format":"date-time"});
    firm["created"] = json!({"type":"boolean","description":"True if this call firmed the planned order. This includes an order that was cancelled before."});
    let date = json!({"type":"string","format":"date"});
    let convert = complete(json!({
        "order_type":firm["order_type"],"order_id":{"type":"string","format":"uuid"},"created":{"type":"boolean"},
        "availability_change":nullable(complete(json!({"frozen_date":date,"operational_date":date}))),
        "fallback_assignments":array(complete(json!({
            "firm_planned_order_line_id":{"type":"string","format":"uuid"},
            "line_number":{"type":"integer"},"operation_number":{"type":"integer"}
        })))
    }));
    for (name, types) in [
        ("OrderStringFilter", json!(["string", "null"])),
        ("OrderIntegerFilter", json!(["string", "integer", "null"])),
        ("OrderNumberFilter", json!(["string", "number", "null"])),
        ("OrderBooleanFilter", json!(["string", "boolean", "null"])),
    ] {
        let scalar = json!({"type":types});
        schemas[name] = json!({"oneOf":[scalar,array(scalar.clone())]});
    }
    paths["/api/mrp/planned-order/firm"]["post"] = bulk_order(
        "Firm a part of a plan.",
        order_filters(columns, "mrp_planned_order"),
        &BulkAction::Firm,
    );
    paths["/api/mrp/firm-planned-order/convert"]["post"] = bulk_order(
        "Convert a set of firm planned orders.",
        order_filters(columns, "mrp_firm_planned_order"),
        &BulkAction::Convert(&convert),
    );
    paths["/api/mrp/firm-planned-order/unfirm"]["post"] = bulk_order(
        "Unfirm a set of firm planned orders.",
        order_filters(columns, "mrp_firm_planned_order"),
        &BulkAction::Unfirm,
    );
    for (path, summary, id, result) in [
        (
            "/api/mrp/planned-order/{id}/firm",
            "Firm a planned order or return the existing firm order. A cancelled firm order becomes firm again.",
            "Planned order ID.",
            complete(firm),
        ),
        (
            "/api/mrp/firm-planned-order/{id}/convert",
            "Convert a firm order or return the existing operational order.",
            "Firm planned order ID.",
            convert,
        ),
    ] {
        let mut op = write(summary, complete(json!({})), result);
        op["parameters"] = json!([{"in":"path","name":"id","description":id,"required":true,"schema":{"type":"string","format":"uuid"}}]);
        op["responses"]["404"] = error(404);
        paths[path]["post"] = op;
    }
}

fn demo_tables(names: &str) -> Value {
    let mut tables = json!({});
    for name in names.split_whitespace() {
        tables[name] = array(reference(&format!("import_{name}")));
    }
    tables
}

fn demand() -> Value {
    let mut fields = json!({
        "site":{"type":"string","description":"Site number."},
        "start_date":{"type":["string","null"],"format":"date","description":"Defaults to today in the planning time zone."},
        "scenario":{"type":["string","null"],"default":"baseline"},
        "prefix":{"type":["string","null"],"default":"DEMO"}
    });
    for (name, default, min, description) in [
        (
            "min_days",
            0,
            0,
            "Calendar days to wait after start_date for every item.",
        ),
        (
            "days_per_level",
            0,
            0,
            "Extra calendar days per BOM level, using the depth from min_levels.",
        ),
        (
            "sales_days",
            60,
            1,
            "Calendar days in each item's sales span. The span starts on start_date plus min_days plus days_per_level times the item's BOM depth. Each line falls on a working day.",
        ),
        ("orders", 50, 1, "Sales orders to generate."),
        ("lines_per_order", 1, 1, "Distinct items per order."),
        (
            "items",
            5,
            1,
            "Distinct items across all orders. Each needs at least one line.",
        ),
        (
            "min_levels",
            1,
            1,
            "Minimum depth of the active BOM at the site. An item that arrives only by transfer takes the depth of the BOM at its origin.",
        ),
        (
            "min_qty",
            10,
            1,
            "Minimum units per line. Use at most max_qty.",
        ),
        ("max_qty", 200, 1, "Maximum units per line."),
        (
            "forecast_weeks",
            12,
            0,
            "Weeks from the first Monday on or after the start of each item's sales span. Zero skips forecasts.",
        ),
        (
            "forecast_percent",
            100,
            0,
            "Percentage of average weekly sales. Round up to whole units.",
        ),
        ("seed", 1, 0, "Random seed."),
    ] {
        fields[name] = json!({"type":["integer","null"],"default":default,"minimum":min,"description":description});
    }
    for name in ["min_qty", "max_qty"] {
        fields[name]["maximum"] = json!(999_999_999_999_i64);
    }
    let mut op = write(
        "Generate sales and forecasts without writing them.",
        object(fields, &["site"]),
        object(
            demo_tables("sales_order sales_order_line demand_forecast"),
            &["sales_order", "sales_order_line"],
        ),
    );
    op["description"] = json!(
        "Import the result to apply it. This closes obsolete generated orders and lines with the same prefix. With forecasts, it also zeros other default pool forecasts from start_date for this site and scenario."
    );
    op
}

fn forecast() -> Value {
    let mut get = operation(
        "Export default pool forecasts.",
        json!({}),
        &[400, 404, 409, 500],
    );
    get["parameters"] = json!([
        {"in":"query","name":"site","description":"Site number.","schema":{"type":"string"}},
        {"in":"query","name":"scenario","schema":{"type":"string"}}
    ]);
    get["responses"]["200"] = response(
        "UTF-8 with header item,site_location,bucket_date,quantity,uom,scenario. Rows include zeros and follow item, site, scenario and date order.",
        CSV,
        json!({"type":"string"}),
    );
    let mut post = write(
        "Insert or update default pool forecasts in one transaction.",
        json!({}),
        complete(json!({"demand_forecast":reference("Count")})),
    );
    post["requestBody"] = json!({"required":true,"content":{(CSV):{"schema":{"type":"string"}}},
        "description":"UTF-8 CSV up to 64 MiB. An initial byte order mark is optional. Include a header in any order with item, site_location, bucket_date (YYYY-MM-DD) and quantity. Empty or missing uom and scenario use the stock unit and baseline. Use one row per item, site, date and scenario. Zero removes demand from planning."});
    post["responses"]["422"] = response(
        "Invalid forecast rows.",
        JSON,
        error_schema(422, "ForecastError"),
    );
    json!({"get":get,"post":post})
}

fn firm_status_parameter() -> Value {
    json!({"name":"firm_status","in":"query","style":"form","explode":false,
        "description":"Only for mrp_planned_order. Match any status in a comma-separated list.",
        "schema":{"type":"array","minItems":1,"items":reference("FirmStatus")}})
}

pub(super) fn table_read(path: &str, whole: &[&str], results: &[&str]) -> Value {
    let names: Vec<_> = whole.iter().chain(results).copied().collect();
    let mut rows: Vec<_> = names
        .iter()
        .map(|&name| match name {
            "mrp_planned_order" => reference("PlannedOrderRow"),
            _ => reference(name),
        })
        .collect();
    rows.push(json!({
        "type":"object","required":["count"],"properties":{"count":{"type":"integer","minimum":0}},
        "additionalProperties":true,
        "description":"Each group includes its keys and count. Other numeric and integer columns give sum_COLUMN as a decimal string without trailing fractional zeros. Other dates and timestamps give min_COLUMN and max_COLUMN in the original format. An aggregate is null when no values are present."
    }));
    let result = complete(json!({
        "rows":array(json!({"anyOf":rows})),
        "total":{"type":"integer","minimum":0,"description":"Matching rows or groups before paging."}
    }));
    let mut get = operation(
        "Read one table in one snapshot.",
        result,
        &[400, 404, 409, 422, 500],
    );
    let mut group = String::from(
        "Comma-separated group columns. An empty value gives one group even when no rows match.",
    );
    if path == "/api/mrp" {
        group.push_str(" On mrp_planned_order, group_by=firm_status counts orders in each state.");
    }
    if path == "/api/scheduling" {
        group.push_str(" On result tables, append :day to a timestamp column to group by date in the run's planning time zone.");
    }
    let mut params = vec![
        json!({"in":"path","name":"table","required":true,"schema":{"type":"string","enum":names}}),
    ];
    if !results.is_empty() {
        params.push(json!({"in":"query","name":"run","schema":{"type":"string","format":"uuid"},
         "description":format!("Only for {}. Defaults to the authoritative run. Without one, no rows match.", results.join(", "))}));
    }
    params.extend([
        json!({"in":"query","name":"search","schema":{"type":"string","minLength":1},
         "description":"Match a literal substring in any search column, ignoring case. Surrounding whitespace is trimmed. Blank terms are invalid. Commas, %, _ and backslashes are literal. All other filters must also match."}),
        json!({"in":"query","name":"search_in","schema":{"type":"string"},
         "description":"With search, choose comma-separated text columns from x-search-columns. Defaults to the table's own number, code and name when present. Required if none exist."}),
        json!({"in":"query","name":"filters","style":"form","explode":true,"schema":{"type":"object","additionalProperties":{"type":"string"}},
         "description":"Use column names as query keys. COLUMN=value matches a typed value. A comma always separates values. Timestamps cannot contain commas. Use null to match empty values. COLUMN_from and COLUMN_to give inclusive bounds for dates, times, timestamps, numbers and integers. Exact column names take precedence. Filters apply before grouping."}),
        json!({"in":"query","name":"group_by","allowEmptyValue":true,"schema":{"type":"string"},"description":group}),
        json!({"in":"query","name":"sort","schema":{"type":"string"},
         "description":"Use a comma-separated list of raw table columns or joined keys listed in x-readable-columns. For grouped rows, use group columns, aggregates or listed keys reached through retained IDs. Prefix with - for descending order. Use -status.open for open rows first. Text uses C collation. Nulls come last. The primary key or group columns break ties and give the default order."}),
        json!({"in":"query","name":"limit","schema":{"type":"integer","minimum":1,"maximum":10000},
         "description":"Rows default to 100 with a maximum of 1000. Groups default to 1000 with a maximum of 10000."}),
        json!({"in":"query","name":"offset","schema":{"type":"integer","minimum":0,"default":0}})
    ]);
    if path == "/api/mrp" {
        params.push(firm_status_parameter());
    }
    get["parameters"] = Value::Array(params);
    get["responses"]["400"]["description"] = json!(
        "Unknown or repeated parameter, invalid column or invalid value. The message names the parameter."
    );
    get["responses"]["422"]["description"] =
        json!("Search needs search_in because this table has no default search columns.");
    get["responses"]["404"]["description"] = if results.is_empty() {
        json!("Unknown table.")
    } else {
        json!("Unknown table or run.")
    };
    get
}

fn export(page: &Value, whole: &[&str], results: &[&str]) -> Value {
    let mut readable = json!({});
    for &table in whole.iter().chain(results) {
        if tables::mrp_load(table) {
            readable[table] = json!(["work_center.number", "work_center.name"]);
            continue;
        }
        let names: Vec<_> = super::readable::fields(table)
            .into_iter()
            .map(|c| c.0)
            .collect();
        readable[table] = json!(names);
    }
    let mut get = page.clone();
    get["summary"] = json!("Download all matching rows as CSV.");
    get["responses"]["200"] = response(
        "UTF-8 CSV with a header. Dates use YYYY/MM/DD. Timestamps use YYYY/MM/DD HH24:MI TZ in the scheduling run zone or the system zone. A failed stream ends the connection.",
        CSV,
        json!({"type":"string"}),
    );
    get["responses"]["200"]["headers"]["Content-Disposition"] = json!({
        "description":"Attachment named TABLE-RUNID.csv for a selected run or TABLE.csv otherwise.",
        "schema":{"type":"string"}
    });
    let mut params = json!({});
    for param in page["parameters"].as_array().into_iter().flatten() {
        if let Some(name) = param["name"].as_str() {
            params[name] = param.clone();
        }
    }
    let mut sort = params["sort"].clone();
    sort["description"] = json!(
        "Comma-separated table columns. Prefix with - for descending order. Joined keys are listed in x-sort-columns. Text uses C collation. Nulls come last. The primary key breaks ties."
    );
    let mut columns = String::from(
        "Choose distinct columns in file order. Default to all table columns followed by the readable columns in x-readable-columns.",
    );
    if params.get("firm_status").is_some() {
        columns.push_str(
            " For mrp_planned_order, select any fields in x-optional-columns explicitly.",
        );
    }
    params["filters"]["description"] = json!(
        "Use column names as query keys. A comma separates equality values. Use null for missing values. COLUMN_from and COLUMN_to give inclusive bounds for dates, times, timestamps, numbers and integers. Omit limit, offset and group_by."
    );
    let mut post = json!({"responses":get["responses"]});
    get["parameters"] = json!([params["run"],params["filters"],params["search"],params["search_in"],sort,
        {"name":"columns","in":"query","schema":{"type":"string"},"description":format!("Comma-separated names. {columns}")}
    ]);
    post["summary"] = json!("Download CSV using JSON filters.");
    post["responses"]["413"] = error(413);
    post["responses"]["415"] = error(415);
    let names = json!({"oneOf":[{"type":"string"},{"type":"array","minItems":1,"items":{"type":"string"}}]});
    let scalar = json!({"type":["string","number","boolean","null"]});
    post["requestBody"] = json!({
        "required":true,
        "description":"Send the GET parameters as unique object members. Use COLUMN for equality or COLUMN_from and COLUMN_to for inclusive bounds. Only equality accepts lists of values. An empty list matches nothing. Commas in filter strings are literal. JSON null matches missing values. The string null is text. Use comma-separated names or string lists for columns, search_in and sort. Omit limit, offset and group_by.",
        "content":{(JSON):{"schema":{
            "type":"object",
            "properties":{
                "run":{"type":"string","format":"uuid","description":params["run"]["description"]},
                "limit":false,"offset":false,"group_by":false,
                "search":{"description":params["search"]["description"],"type":"string","minLength":1},
                "search_in":{"description":params["search_in"]["description"],"oneOf":names["oneOf"]},
                "columns":{"description":columns,"oneOf":names["oneOf"]},
                "sort":{"description":sort["description"],"oneOf":names["oneOf"]}
            },
            "additionalProperties":{"oneOf":[scalar,array(scalar.clone())]}
        }}}
    });
    let mut csv =
        json!({"parameters":[params["table"]],"x-readable-columns":readable,"get":get,"post":post});
    if let Some(status) = params.get("firm_status") {
        csv["x-optional-columns"]["mrp_planned_order"] =
            json!(FIRM_FIELDS.iter().map(|f| f.0).collect::<Vec<_>>());
        if let Some(query) = csv["get"]["parameters"].as_array_mut() {
            query.push(status.clone());
        }
        csv["post"]["requestBody"]["content"][JSON]["schema"]["properties"]["firm_status"] = json!({
            "description":"Only for mrp_planned_order. Use a JSON list for multiple statuses.",
            "oneOf":[reference("FirmStatus"),array(reference("FirmStatus"))]
        });
    }
    csv
}

fn catalog_edits(paths: &mut Value, schemas: &Value, types: &TableColumns) {
    let write_row = |table: &str| {
        let mut row = schemas[table].clone();
        for (field, ty) in &types[table] {
            if ty == "numeric" {
                row["properties"][field]["description"] = json!(
                    "Decimal string in the item family base unit. Up to six fractional places, including trailing zeros (for example 12.250000)."
                );
            }
        }
        if table == "bom_operation" {
            row["properties"]["operation_yield_pct"]["description"] = json!(super::YIELD);
        }
        row
    };
    let write_source = || {
        let mut row = write_row("item_source");
        row["properties"]["standard_lot_qty"]["description"] = json!(STANDARD_LOT);
        row["properties"]["unit_cost"]["description"] = json!(SOURCE_COST);
        for (field, text) in RELIABILITY {
            let text = format!("{text} {RELIABILITY_RULE}");
            row["properties"][field]["description"] = json!(text);
        }
        row
    };
    let policy = "/api/catalog/item-planning-policy/{item_id}/{site_location_id}";
    let source = "/api/catalog/item-source/{id}";
    let create = "/api/catalog/item-source";
    let mut new_source = write_source()["properties"].take();
    if let Some(fields) = new_source.as_object_mut() {
        fields.remove("id");
    }
    let mut post = write(
        "Create a source and assign its UUID.",
        complete(new_source),
        reference("item_source"),
    );
    let source_rules = "Use vendor_id for buy, bom_id and optionally bom_revision_id for make, or a different src_site_location_id for transfer. Set other references to null. Only a make source can have standard_lot_qty. Only a purchase source can have unit_cost, on_time_pct, days_late_low, days_late_likely and days_late_high. Active lots must satisfy the minimum, maximum and multiple together. These limits count units started. Priority ties and overlapping dates are allowed. The import key must stay unique.";
    let checks = "Send all editable fields, including nulls. Use base-unit decimal strings with up to six fractional places. Validation uses the current planning date and default MRP horizon without expanding daily capacity. For active sources in that horizon, fixed batches and the smallest reorder under min_max must fit the daily limit of 100,000 lots per item and site and individual lots must fit storage. Affected make operations must have valid timing. Changes take effect on the next extraction.";
    post["description"] = json!(format!("{checks} {source_rules}"));
    paths[create]["post"] = post;
    for (path, table, keys, summary, rules) in [
        (
            policy,
            "item_planning_policy",
            &["item_id", "site_location_id"][..],
            "Create or replace an item planning policy.",
            "MRP allows l4l, foq or poq. ROP requires reorder_point_qty and foq or min_max. Supply fixed_order_qty for foq, period_order_days for poq or max_stock_qty for min_max. Create a usable source before enabling planning.",
        ),
        (
            source,
            "item_source",
            &["id"][..],
            "Replace an existing source.",
            source_rules,
        ),
    ] {
        let mut input = if path == source {
            write_source()
        } else {
            write_row(table)
        };
        if let Some(fields) = input["required"].as_array_mut() {
            fields.retain(|f| f != "item_id" && f != "site_location_id" && f != "id");
        }
        let mut put = write(summary, input, reference(table));
        put["description"] = json!(format!(
            "{checks} Omit keys or send their existing values. There is no version check. The last write wins, so a stale row can overwrite another edit. {rules}"
        ));
        put["responses"]["404"] = error(404);
        let mut delete = operation(
            "Delete an unused row and return its previous values.",
            reference(table),
            &[400, 404, 409, 422, 500],
        );
        delete["description"] = json!(if path == source {
            "A referenced or required source returns 409. Provide replacement coverage if necessary and set active=false to retain its ID."
        } else {
            "Checks this item and site across all dates. HTTP 409 names a dependency or a new planning error caused by shortening the horizon."
        });
        let parameters: Vec<_> = keys.iter().map(|key| {
            json!({"in":"path","name":key,"required":true,"schema":{"type":"string","format":"uuid"}})
        }).collect();
        paths[path] = json!({"parameters":parameters,"put":put,"delete":delete});
    }
}

const UNIT_COST: &str = "Purchase cost of one base unit as a decimal string of 0 or more and below 1000000000000, or null. The estimated cost needs it for every item with an active buy source on the cost date, at any site, even if another source of the item has a better priority. Made and transferred items need none.";
const HOURLY_RATE: &str = "Cost of one hour of station time as a decimal string of 0 or more and below 1000000000000, or null. Setup hours and run hours both use it. The estimated cost needs both rates of every work center that an active make source uses.";
const STANDARD_LOT: &str = "Units started in a normal lot, as a positive decimal string in base units with up to six fractional places, or null. Only a make source can have a value. Another source_type with a value returns 422. The estimated cost divides each setup by it and needs it for a source with setup time. Planning does not read it.";

const SOURCE_COST: &str = "Price of this vendor for one base unit as a decimal string of 0 or more and below 1000000000000, or null for the unit_cost of the item. Only a purchase source can have a value.";
/// The values of a source and of a vendor.
const RELIABILITY: [(&str, &str); 4] = [
    (
        "on_time_pct",
        "Percent of the orders that arrive on the promised date, from 0 to 100.",
    ),
    (
        "days_late_low",
        "Fewest calendar days late of a late order, from 0 to 3650.",
    ),
    (
        "days_late_likely",
        "Most common calendar days late, at least days_late_low.",
    ),
    (
        "days_late_high",
        "Most calendar days late, at least days_late_likely and at most 3650.",
    ),
];
const RELIABILITY_RULE: &str = "Decimal string with up to six fractional places. Only a simulation reads it. A purchase source has all four values or none, and no other source type can have them. The values of a source win over those of its vendor.";

fn record_rule(table: &str, field: &str) -> Value {
    match (table, field) {
        ("vendor_performance", _) => {
            let known = RELIABILITY.iter().find(|row| row.0 == field);
            let text = known.map_or("", |row| row.1);
            json!({"description":format!("{text} Decimal string with up to six fractional places.")})
        }
        ("item", "unit_cost") => json!({"description":UNIT_COST}),
        ("unit_of_measure_type", "whole_units") => {
            json!({"description":"With true, each quantity of an item of this type is a whole number in the base unit. Half a dozen is 6 each and valid. The import, the edits and the postings then refuse fractions."})
        }
        ("work_center", "labor_rate" | "overhead_rate") => json!({"description":HOURLY_RATE}),
        ("work_center", "capacity_limit_pct") => {
            json!({"description":"Decimal string from 1 to 100. Null uses the system setting."})
        }
        ("work_center", "plan_capacity") => {
            json!({"description":"With false, MRP places work here without a limit on the total load."})
        }
        ("bom_operation", "operation_yield_pct") => json!({"description":super::YIELD}),
        ("bom_operation_line", "variable_consumption") => {
            json!({"description":"The simulation can vary consumption of this line. The default is false."})
        }
        ("bom_operation", "setup_time") => {
            json!({"description":"Seconds as a decimal string from 0 to 2147483647. Null means no setup. With capacity planning on, the setups of a route must also fit between today and 1830 days after the MRP calculation horizon at the regular hours of the work centers."})
        }
        ("bom_operation", "run_rate") => {
            json!({"description":"Base units per hour as a positive decimal string. With null, MRP uses the lead time of the source, and the scheduler needs a fixed run time."})
        }
        ("bom_operation", "optional") => {
            json!({"description":"Planning and scheduling do not read this field."})
        }
        ("bom_operation_line", "quantity_per_unit") => {
            json!({"description":"Quantity in the unit of the line for one stock unit of the parent. Decimal string below 1000000000000 with up to six fractional places. An input that planning uses needs a positive value."})
        }
        ("bom_operation_line", "component_yield_pct") => {
            json!({"description":"Percentage of parts usable, above 0 and at most 100, with up to six decimal places."})
        }
        ("sched_resource", "efficiency_factor") => {
            json!({"description":"Positive decimal string up to 999.9999 with up to four fractional places. At 0.5 a run takes twice as long."})
        }
        ("sched_resource", "active") => {
            json!({"description":"The scheduler assigns no new work to an inactive resource."})
        }
        ("shift_calendar_window", "weekday") => {
            json!({"minimum":0,"maximum":6,"description":"0 is Monday and 6 is Sunday."})
        }
        ("shift_calendar_window", "end_time") => {
            json!({"description":"Local time without an offset. A time at or before start_time ends the next day. Set exactly one of end_time and duration_s."})
        }
        ("shift_calendar_window", "duration_s") => {
            json!({"minimum":1,"maximum":86400,"description":"Seconds. Set exactly one of end_time and duration_s."})
        }
        ("shift_calendar_exception", "end_at") => json!({"description":"Must be after start_at."}),
        ("shift_calendar_exception", "available") => {
            json!({"description":"True adds hours and false removes them. A removal overrides an addition."})
        }
        ("calendar", "workday_mask") => {
            json!({"minimum":1,"maximum":127,"description":"Sum of the working days: Monday 1, Tuesday 2, Wednesday 4, Thursday 8, Friday 16, Saturday 32 and Sunday 64."})
        }
        ("calendar_exception", "working_day") => {
            json!({"description":"True opens and false closes the day, whatever the weekday mask says."})
        }
        _ => json!({}),
    }
}

fn record_edits(paths: &mut Value, schemas: &mut Value) {
    const CHECK: &str = "The service checks the whole catalog for the current planning date, the default MRP horizon and the stored capacity setting. It returns 422 if the edit adds an error that would stop the next MRP run. Earlier errors do not block the edit. The check does not simulate demand or expand daily capacity.";
    const SCHEDULER: &str = "It also returns 422 if the next scheduling run would stop or would lose an active resource without a message. An active resource needs an active shift calendar with working time in the next 180 days.";
    schemas["RecordError"] = error_schema(422, "ImportError");
    let invalid = response(
        "Invalid field or new planning error. Each entry names the table and the field. For a planning error, field lists the changed fields, or the key of a deleted row.",
        JSON,
        reference("RecordError"),
    );
    for record in RECORDS {
        let table = record.table;
        let stored = &schemas[table]["properties"];
        let property = |field: &str| {
            let mut schema = stored[field].clone();
            if let (Some(schema), Value::Object(rule)) =
                (schema.as_object_mut(), record_rule(table, field))
            {
                schema.extend(rule);
            }
            schema
        };
        let mut checks = if table == VENDOR_PERFORMANCE {
            "Only a simulation reads these values, so the service runs no planning check."
                .to_owned()
        } else if record.fields.iter().all(|f| COST_FIELDS.contains(f)) && !record.fields.is_empty()
        {
            "A cost changes no plan, so the service runs no planning check.".to_owned()
        } else {
            CHECK.to_owned()
        };
        if table == "unit_of_measure_type" {
            checks = format!(
                "The value true returns 422 while stored quantities of this type have fractions. The message names the first ten and gives their number. Only records that a plan or an action still reads count, so closed and canceled orders do not. Shipped units of closed sales lines do. The value false is always possible. {checks}"
            );
        }
        if table == "work_center" {
            checks += " An edit of the two rates alone runs no planning check.";
        }
        if matches!(table, "bom_operation" | "sched_resource")
            || table.starts_with("shift_calendar")
        {
            checks = format!("{checks} {SCHEDULER}");
        }
        if table == "calendar" {
            checks = format!(
                "{checks} The timezone column has no effect on planning and is not editable. All sites share system_setting.timezone. Change it with PUT /api/setting/timezone."
            );
        }
        if record.insert == Insert::Post {
            let mut fields = json!({});
            for field in record.fixed.iter().chain(record.fields) {
                fields[*field] = property(field);
            }
            let mut create = write(
                &format!("Create a {table} row and assign its UUID."),
                complete(fields),
                reference(table),
            );
            create["description"] = json!(format!(
                "Send every field, including null for empty optional values. {checks}"
            ));
            create["responses"]["422"] = invalid.clone();
            paths[record.path()]["post"] = create;
        }

        // A complete stored row is valid input. Only these fields can differ.
        let mut fields = json!({});
        for field in stored
            .as_object()
            .into_iter()
            .flatten()
            .map(|(name, _)| name)
        {
            fields[field] = property(field);
            if !record.fields.contains(&field.as_str()) {
                let note = if table == "calendar" && field == "timezone" {
                    "Read only. It has no effect on planning. Omit it or send the stored value."
                } else {
                    "Read only. Omit it or send the stored value."
                };
                fields[field]["description"] = json!(note);
            }
        }
        let summary = match (record.insert, record.fields.is_empty()) {
            (Insert::Put, true) => format!("Add a {table} row."),
            (Insert::Put, false) => format!("Create or replace a {table} row."),
            _ if table.starts_with('i') => format!("Change an {table} row."),
            _ => format!("Change a {table} row."),
        };
        let mut put = write(&summary, object(fields, record.fields), reference(table));
        let body = if record.fields.is_empty() {
            "Send an empty object.".into()
        } else {
            format!(
                "Send {}, including null for empty optional values.",
                record.fields.join(", ")
            )
        };
        put["description"] = json!(format!(
            "{body} Other rows of the same set stay unchanged. There is no version check. The last write wins. {checks}"
        ));
        put["responses"]["404"] = error(404);
        put["responses"]["422"] = invalid.clone();
        let parameters: Vec<_> = record
            .key
            .iter()
            .map(|key| {
                let format = if *key == "exception_date" { "date" } else { "uuid" };
                json!({"in":"path","name":key,"required":true,"schema":{"type":"string","format":format}})
            })
            .collect();
        let mut path = json!({"parameters":parameters,"put":put});
        if record.insert != Insert::Never {
            let mut delete = operation(
                &format!("Delete a {table} row and return its previous values."),
                reference(table),
                &[400, 404, 409, 500],
            );
            delete["description"] = json!(format!(
                "HTTP 409 names each table with rows that refer to this row. {checks}"
            ));
            delete["responses"]["422"] = invalid.clone();
            path["delete"] = delete;
        }
        paths[record.key_path()] = path;
    }
}

fn costs(paths: &mut Value, schemas: &mut Value) {
    use CostFaultCode::*;
    let text = json!({"type":"string"});
    let id = json!({"type":"string","format":"uuid"});
    let place = json!({"item":text,"item_name":text,"item_id":id,
        "site":text,"site_name":text,"site_location_id":id});
    schemas["CostErrorItem"] = object(
        place.clone(),
        &["item", "item_id", "site", "site_location_id"],
    );
    schemas["CostErrorItem"]["description"] =
        json!("Numbers, names and IDs of an item and a site.");
    let mut fields = place;
    for name in [
        "component",
        "component_name",
        "work_center",
        "work_center_name",
        "operation",
    ] {
        fields[name] = text.clone();
    }
    for name in [
        "component_item_id",
        "bom_operation_line_id",
        "work_center_id",
        "bom_operation_id",
        "item_source_id",
    ] {
        fields[name] = id.clone();
    }
    fields["code"] = json!({"type":"string","enum":[
        Cycle, MissingSource, MissingRevision, InvalidSource, InvalidComponent, MissingUnitCost,
        MissingRate, MissingStandardLot, MissingOperation, MissingRunRate, InvalidSetupTime,
        CostOutOfRange
    ]});
    fields["message"] =
        json!({"type":"string","description":"Complete sentence with the numbers."});
    fields["used_by"] = array(reference("CostErrorItem"));
    fields["used_by"]["description"] = json!(
        "The first 100 assemblies that use the item here or after a transfer. For missing_unit_cost and missing_source."
    );
    fields["used_by_total"] =
        json!({"type":"integer","minimum":0,"description":"Number of all these assemblies."});
    fields["cycle"] = array(reference("CostErrorItem"));
    fields["cycle"]["description"] =
        json!("Each item needs the next, and the last one needs the first. Only for cycle.");
    schemas["CostError"] = object(fields, &["code", "message"]);
    schemas["CostError"]["description"] = json!(
        "The service omits the fields that do not apply. missing_unit_cost: a purchased item has no unit_cost. missing_rate: a work center lacks labor_rate or overhead_rate, and operation is one example that uses it. missing_standard_lot: a make source has setup time but no standard_lot_qty. missing_run_rate: an operation has no run_rate above 0 and below 1000000000000. missing_source: a component or a transferred item has no active source on the date. missing_revision: a make source has no active BOM revision or more than one on the date. missing_operation: the BOM revision has no active operation. invalid_component: a BOM line has no positive quantity or a unit of another family. invalid_setup_time: a setup time is negative or not below 1000000000000. invalid_source: a source has an unusable value, which the message names. cost_out_of_range: a cost is too large to store. cycle: items need each other."
    );
    let mut failed = error_schema(422, "CostError");
    failed["properties"]["errors_total"] =
        json!({"type":"integer","minimum":1,"description":"Number of all errors."});
    failed["properties"]["errors"]["description"] =
        json!("The first 500 errors. Cycles and missing rates come first.");
    if let Some(required) = failed["required"].as_array_mut() {
        required.push(json!("errors_total"));
    }
    let date = json!({"type":["string","null"],"format":"date","description":"Selects the active sources and BOM revisions. Defaults to today in the planning time zone."});
    let mut run = write(
        "Calculate and store the estimated cost of every item and site.",
        object(json!({"date":date}), &[]),
        complete(json!({
            "date":{"type":"string","format":"date"},
            "items":{"type":"integer","minimum":0,"description":"Number of rows in item_standard_cost."},
            "calculated_at":{"type":"string","format":"date-time"}
        })),
    );
    run["description"] = json!(
        "Replaces all rows of item_standard_cost. Read them with GET /api/catalog/table/item_standard_cost. The key is item_id and site_location_id. The stored costs change only through this call. An item without an active source on the date gets no row. The cost comes from the source with the lowest priority number and then the smallest ID. With an error, the service stores nothing and keeps the earlier costs."
    );
    run["responses"]["422"] = response("Missing or invalid cost data.", JSON, failed);
    paths["/api/cost/standard/run"]["post"] = run;

    let site = json!({"type":["string","null"],"format":"uuid","description":"Site location ID. Null selects every site."});
    let rate = json!({"type":["string","null"],"description":HOURLY_RATE});
    let rates = json!({"site_location_id":site,"labor_rate":rate,"overhead_rate":rate});
    let mut saved = rates.clone();
    saved["work_centers"] = json!({"type":"integer","minimum":0,"description":"Number of work centers with these rates."});
    let mut put = write(
        "Set the hourly rates of all work centers at one site or at every site.",
        complete(rates),
        complete(saved),
    );
    put["description"] = json!(
        "Overwrites the rates of every selected work center, also of inactive ones. Null clears a rate. Send all three fields. Use PUT /api/catalog/work-center/{id} for one work center."
    );
    put["responses"]["404"] = error(404);
    paths["/api/setting/work-center-rate"]["put"] = put;
}

/// Lists the search and join columns of the tables of one page.
pub(super) fn list_columns(
    page: &mut Value,
    tables: &[&str],
    schemas: &Value,
    types: &TableColumns,
) {
    for &table in tables {
        if let Some(columns) = schemas[table]["properties"].as_object() {
            let keys: Vec<_> =
                super::readable::sort_fields(table, columns.keys().map(String::as_str))
                    .into_iter()
                    .map(|field| field.0)
                    .collect();
            let mut search: Vec<_> = types[table]
                .iter()
                .filter(|(_, ty)| ty.as_str() == "text")
                .map(|(name, _)| name.clone())
                .collect();
            search.extend(
                keys.iter()
                    .filter(|key| super::readable::is_text(key))
                    .map(|key| key.to_string()),
            );
            page["x-search-columns"][table] = json!(search);
            if !keys.is_empty() {
                page["x-readable-columns"][table] = json!(keys);
            }
        }
    }
}

pub(super) fn paths(schemas: &mut Value, types: &TableColumns) -> Value {
    schemas["FirmStatus"] = json!({"type":"string","enum":FIRM_STATUSES,
        "description":"The current status of the firm order, or not_firmed if there is no firm order."});
    let mut planned = schemas["mrp_planned_order"]["properties"].clone();
    for &(name, _, _) in FIRM_FIELDS {
        planned[name] = match name {
            "firm_status" => reference("FirmStatus"),
            _ if name.ends_with(".id") => nullable(json!({"type":"string","format":"uuid"})),
            _ => nullable(json!({"type":"string"})),
        };
    }
    schemas["PlannedOrderRow"] = complete(planned);
    let mut paths = json!({});
    paths["/api/scheduling/summary"]["get"] = scheduling_summary();
    paths["/api/scheduling/path"]["get"] = scheduling_path();
    // Only the reads of one table return the explanation of a schedule.
    let scheduled = [tables::SCHEDULING_RESULTS, tables::SCHEDULING_DETAILS].concat();
    for (path, group, whole, results) in [
        ("/api/catalog", "Catalog", tables::CATALOG, &[][..]),
        ("/api/operations", "Operations", tables::OPERATIONS, &[][..]),
        ("/api/mrp", "Mrp", tables::MRP, tables::MRP_RESULTS),
        (
            "/api/scheduling",
            "Scheduling",
            tables::SCHEDULING_INPUTS,
            scheduled.as_slice(),
        ),
    ] {
        let mut get = operation(
            &format!("Read {} tables in one snapshot.", &path[5..]),
            reference(group),
            &[400, 409, 500],
        );
        let page = format!("{path}/table/{{table}}");
        let read = table_read(path, whole, results);
        let tables: Vec<_> = whole.iter().chain(results).copied().collect();
        list_columns(&mut paths[&page], &tables, schemas, types);
        if !results.is_empty() {
            get["parameters"] = json!([{"in":"query","name":"run","schema":{"type":"string","format":"uuid"},
                "description":"Select result rows by run ID. Defaults to the authoritative run. Without one, result lists are empty. Other tables include all rows."}]);
            get["responses"]["404"] = error(404);
            get["responses"]["422"] = response(
                &format!("The run has more than 500000 result rows. Use {page}."),
                JSON,
                reference("Error422"),
            );
            let mut csv = export(&read, whole, results);
            csv["x-search-columns"] = paths[&page]["x-search-columns"].clone();
            csv["x-sort-columns"] = paths[&page]["x-readable-columns"].clone();
            paths[format!("{path}/export/{{table}}")] = csv;
        }
        paths[page]["get"] = read;
        paths[path]["get"] = get;
    }
    let mut counts = json!({"inserted":{"type":"integer"},"updated":{"type":"integer","description":"Only rows that changed."}});
    schemas["Count"] = complete(counts.clone());
    counts["deleted"] = json!({"type":"integer"});
    schemas["SetCount"] = complete(counts);
    schemas["ImportError"] = complete(
        json!({"table":{"type":"string"},"row":{"type":"integer","minimum":0,"description":"Zero-based row index."},"field":{"type":"string"},"message":{"type":"string"}}),
    );
    schemas["ForecastError"] = complete(
        json!({"line":{"type":"integer","minimum":1,"description":"File line starting at 1."},"field":{"type":"string"},"message":{"type":"string"}}),
    );
    let mut import = write(
        "Insert or update rows in one transaction.",
        reference("Import"),
        reference("ImportCounts"),
    );
    import["description"] = json!(
        "Send up to 64 MiB. Refer to rows by business number or code. Supply IDs only for lot and inventory. Omitted fields keep existing values or take insert defaults. Null clears a nullable field. Nested sets replace all members for that parent."
    );
    import["responses"]["422"] = response(
        "Invalid import rows.",
        JSON,
        error_schema(422, "ImportError"),
    );
    paths["/api/import"]["post"] = import;
    catalog_edits(&mut paths, schemas, types);
    record_edits(&mut paths, schemas);
    let capacity = json!({
        "plan_capacity":{"type":"boolean"},
        "capacity_limit_pct":{"type":["number","string"],"minimum":1,"maximum":100,"description":"Percentage from 1 to 100 inclusive, as a number or decimal string."}
    });
    let mut capacity = capacity;
    capacity["firm_window_days"] = json!({"type":["integer","null"],"minimum":0,"maximum":i32::MAX,"description":"Firm work starting in this many calendar days. Zero means today. Null means all scheduled work."});
    capacity["open_order_tolerance_days"] = json!({"type":["integer","null"],"minimum":0,"maximum":i32::MAX,"description":"Count open orders up to this many days late. Zero means on time. Null counts every order from the first day."});
    capacity["capacity_period_days"] = json!({"type":"integer","enum":[1,7]});
    capacity["combine_start"] = json!({"type":"string","enum":["first_need","fixed"]});
    capacity["sales_date"] = json!({"type":"string","enum":["promised","requested"],"description":"Preferred sales line date. Firm lines always use the promise. Omit to keep the current setting."});
    capacity["supply_links"] = json!({"type":"string","enum":["shared","fixed"]});
    let mut saved = capacity.clone();
    saved["capacity_buffer_days"] = json!({"type":"integer","minimum":0,"maximum":i32::MAX});
    saved["capacity_limit_pct"] = json!({"type":"string","description":"Decimal percentage without trailing fractional zeros."});
    let mut capacity = object(capacity, &["plan_capacity", "capacity_limit_pct"]);
    capacity["properties"]["capacity_buffer_days"] = json!({"type":["integer","null"],"minimum":0,"maximum":i32::MAX,"description":"Preferred site working days of buffer for make lots covering sales or forecasts. Omit or send null to keep the current value."});
    capacity["properties"]["max_plan_rows"] = json!({"type":["integer","null"],"format":"int64","minimum":1,"description":"Limit on planned orders plus requirements, with or without capacity planning. Null clears the limit. Omit to keep the current setting."});
    saved["max_plan_rows"] = json!({"type":["integer","null"],"format":"int64","minimum":1});
    capacity["properties"]["combine_days"] = json!({"type":["integer","null"],"minimum":0,"maximum":i32::MAX,"description":"Calendar days of needs that MRP combines into one lot for items with only make sources and the rule l4l or poq. Zero keeps every need separate. Null uses the policy of each item. Omit to keep the current setting."});
    saved["combine_days"] = json!({"type":["integer","null"],"minimum":0,"maximum":i32::MAX});
    paths["/api/setting/capacity"]["put"] = write(
        "Set the MRP defaults for capacity, the plan row limit and combined days.",
        capacity,
        complete(saved),
    );
    let timezone =
        complete(json!({"timezone":{"type":"string","description":"PostgreSQL time zone name."}}));
    paths["/api/setting/timezone"]["put"] =
        write("Set the planning time zone.", timezone.clone(), timezone);
    let mut tables = complete(demo_tables(
            "subsidiary location unit_of_measure_type unit_of_measure calendar location_calendar
             vendor vendor_calendar customer shift_calendar shift_calendar_window work_center
             work_center_shift_calendar sched_resource_group sched_resource sched_resource_group_member
             item item_planning_policy inventory bom bom_item bom_site bom_revision item_source
             bom_operation bom_operation_line"
    ));
    let mut reliability = array(reference("import_vendor_performance"));
    reliability["description"] = json!("Only with vendors=varied.");
    tables["properties"]["vendor_performance"] = reliability;
    let mut catalog = operation(
        "Generate an import document with 50 to 10,000 items, one or two sites and no demand. This writes nothing.",
        tables,
        &[422, 500],
    );
    catalog["parameters"] = json!([{
        "in":"query","name":"items",
        "schema":{"type":"integer","minimum":50,"maximum":10000,"default":10000},
        "description":"Most items of the catalog. The answer has whole products with all their parts, so it can have a few items less. Work centers, stations and vendors that nothing uses are left out. A small catalog makes every run faster. Supply the parameter at most once."
    }, {
        "in":"query","name":"max_order_factor",
        "schema":{"type":"integer","minimum":1,"maximum":1000,"default":1},
        "description":"Multiply every make and purchase maximum order quantity by this factor. Lead times stay unchanged. Supply the parameter at most once."
    }, {
        "in":"query","name":"sites",
        "schema":{"type":"integer","enum":[1,2],"default":1},
        "description":"Number of sites. With 2, D10-SITE-2 makes 100 shared assemblies for D10-SITE and receives all finished products from it by transfer. Supply the parameter at most once."
    }, {
        "in":"query","name":"operation_yield_pct",
        "schema":{"type":"string","default":"100"},
        "description":"Planned yield of every operation, as a decimal number above 0 and at most 100 with up to six decimal places. The unit type of the demo has whole units, so MRP rounds the units started up and the good units down. The value must leave one good unit in the largest order of each item. It must be at least 70.710678 with max_order_factor 1 and at least 31.622776 with max_order_factor 5. A lower value returns 422."
    }, {
        "in":"query","name":"component_yield_pct",
        "schema":{"type":"string","default":"100"},
        "description":"Usable share of each BOM line in percent, as a decimal number above 0 and at most 100 with up to six decimal places."
    }, {
        "in":"query","name":"vendors",
        "schema":{"type":"string","enum":["equal","varied"],"default":"equal"},
        "description":"With varied, the 20 vendors take four invented profiles in turn: normal, cheap, reliable and fast. The profile decides the price, the lead time and the late orders. Every third purchased part gets a second source with priority 2 from the next vendor. Each part has the same sources with every value of items. Supply the parameter at most once."
    }]);
    costs(&mut paths, schemas);
    super::simulation::add(&mut paths, schemas, types);
    paths["/api/clear"]["post"] = super::clear::clear();
    paths["/api/demo/catalog"]["get"] = catalog;
    paths["/api/demo/demand"]["post"] = demand();
    paths["/api/demand-forecast.csv"] = forecast();
    runs(&mut paths);
    orders(&mut paths, schemas, types);
    paths["/api/openapi.json"]["get"] = operation(
        "Read this OpenAPI document.",
        object(
            json!({
                "openapi":{"type":"string","enum":["3.1.0"]},
                "info":{"type":"object","additionalProperties":true},
                "paths":{"type":"object","additionalProperties":true},
                "components":{"type":"object","additionalProperties":true}
            }),
            &["openapi", "info", "paths", "components"],
        ),
        &[],
    );
    // Unknown paths and unsupported methods use the same envelope on every route.
    for status in [400, 404, 405, 409, 413, 415, 422, 500] {
        schemas[format!("Error{status}")] = error_schema(status, "");
    }
    paths
}
