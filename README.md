# WAMN material requirements planning (MRP)

## What this is

Material requirements planning (MRP) determines what to buy, make or move and on which dates. This engine matches demand with supply at each site. It shows how a late part can delay an assembly and a customer order.

## Status

This proof of concept (POC) implements Phase 1 and Phase 2 of the [MRP document](docs/plan/wamn_mrp_v2_3.md). Phase 3 and WASM fall outside its scope. PostgreSQL tables stand in for the [WAMN base catalog](docs/plan/wamn_schema_v0_101.md).
The [promise document](docs/plan/wamn_promise_v0_1.md) defines available and capable to promise.
The MRP document lists 213 scenarios for the [regression suite](#regression-suite).
Milestone 3 adds [production scheduling](docs/plan/wamn_sched_v0_8.md) with PostgreSQL and the [wamn-sched command](#the-wamn-sched-command).

## Quick start

Use stable Rust with rustfmt and Clippy, Docker Compose, Bash and awk. Run the commands from the repository root in one shell.

You can set two optional environment variables before you start PostgreSQL.
A small machine needs neither variable.

- `POSTGRES_SHARED_BUFFERS` sets `shared_buffers`, the memory PostgreSQL uses to cache data. The default is `128MB`.
- `POSTGRES_MAX_WAL_SIZE` sets `max_wal_size`, a soft limit on the write-ahead log (WAL).
  PostgreSQL records changes in this log. The default is `1GB`. The log can grow beyond this limit.

For large MRP runs, you can add these example values to the local `.env` file in the repository root.
Create the file if it does not exist.

```dotenv
POSTGRES_SHARED_BUFFERS=8GB
POSTGRES_MAX_WAL_SIZE=16GB
```

Each later `docker compose up` needs the same values to keep these settings.
Docker Compose reads `.env` each time. Git ignores this file.

After a large run, PostgreSQL can keep log files in the `pg_wal` directory for reuse.
They can still take up to about `max_wal_size` of disk space (16 GB in this example).

The gate runs rustfmt, Clippy with warnings as errors, and all workspace tests. It starts PostgreSQL 19. If you omit `DATABASE_URL`, the gate uses the URL in [.env.example](.env.example). Each database test creates its own database.

```bash
docker compose up -d --wait
scripts/gate.sh
```

To see the active values, run these `SHOW` commands in the container.

```bash
docker compose exec -T postgres psql -U wamn -d wamn -c 'SHOW shared_buffers' -c 'SHOW max_wal_size'
```

The demo creates a separate database on the same server. The seed command requires an empty item table. For another demo in the same shell, choose a fresh database name.

The demo firms two planned orders and converts them to a work order and a purchase order. The
commands read the generated identifiers from the demo output.

```bash
cargo build -p wamn-mrp
export PATH="$PWD/target/debug:$PATH"
demo="mrp_demo_$$"
docker compose exec -T postgres createdb -U wamn "$demo"
export DATABASE_URL="postgres://wamn:wamn@127.0.0.1:55432/$demo"
wamn-mrp migrate
wamn-mrp set-timezone UTC
wamn-mrp seed-demo --snapshot-date 2026-01-05
wamn-mrp run --snapshot-at 2026-01-05T08:00:00Z
wamn-mrp show
pump=$(wamn-mrp show | awk '$2 == "PUMP" && $5 == "work" {print $1}')
firmed=$(wamn-mrp firm "$pump")
echo "$firmed"
job=$(echo "$firmed" | awk '$1 == "Firm" && $2 == "planned" && $3 == "order" {print $4}')
wamn-mrp convert "$job"
wamn-mrp convert "$job"

bearing=$(wamn-mrp show | awk '$2 == "BEARING" && $5 == "purchase" && $6 == 10 {print $1}')
purchase=$(wamn-mrp firm "$bearing" | awk '$1 == "Firm" && $2 == "planned" && $3 == "order" {print $4}')
wamn-mrp convert "$purchase"
wamn-mrp run --snapshot-at 2026-01-05T10:00:00Z
wamn-mrp show
wamn-mrp simulate --snapshot-at 2026-01-05T11:00:00Z
```

## The wamn-mrp command

The command reads `DATABASE_URL` or accepts `--database-url`. A snapshot captures the planning inputs at one instant. The authoritative run supplies the current published plan.

- `migrate` applies pending database migrations (schema changes).
- `set-timezone NAME` checks the name against `pg_timezone_names` and writes `system_setting.timezone` for MRP and scheduling. The command fails during an authoritative MRP run.
- `set-max-plan-rows LIMIT` sets the [row limit for MRP runs](#limit-the-size-of-an-mrp-run). Use `none` to remove it.
- `set-combine-days DAYS` sets how many days of needs MRP [combines for made items](#combine-the-needs-of-made-items). Use `item` to return to the policy of each item.
- `seed-demo` loads two sites and their orders. Use `--snapshot-date` to choose the first planning
  day.
- `run` plans all sites and attempts to publish the result.
- `simulate` saves a plan without publishing it. Use `--subsidiary` with a subsidiary identifier to limit the scope.
- `show` displays the current plan. Use `--run` for a specific run or `--firm-planned-order ID` to
  see a firm planned order and its origin.
- `firm PLANNED_ORDER_ID` freezes the selected order from the current plan. A retry returns the same
  firm planned order. If that order is cancelled, the command firms it again while its plan is the current one.
- `standard-cost` calculates and stores the [standard cost](#calculate-the-standard-cost) of every item and site. Use `--date` to choose the date.
- `convert FIRM_PLANNED_ORDER_ID` creates or retrieves the purchase, work or transfer order for that
  firm planned order. If the new order changes availability, the command prints the frozen date and
  the new date. For a new work order, it also prints one line for each fallback assignment. Retries
  return the order without repeating these notices.

Both planning commands accept `--snapshot-at` for the planning instant and `--horizon-days` for the display period (default 180 days).
MRP plans an open sale without a date for today and warns with the order, line and item numbers. On each day, other needs use stock before the remaining forecast.

The instant sets the planning date and reservation expiry boundary. Extraction reads current database rows and selects the `baseline` forecast scenario by default.
Use `--snapshot-file` with a new local path to save the inputs.
If the metadata update fails before commit, the command removes the new file.
If the commit outcome remains uncertain, it keeps the file because the run can already reference it.

### Plan with work center capacity

Capacity planning limits the time that new lots can use at each work center each day.
It defaults to off. With capacity off, MRP skips capacity data and checks and produces the same plan as before.
With capacity on, existing orders take their hours first.
MRP first calculates all lots, quantities and sources without the hours of other work. Then it gives each lot its hours, the lot with the latest need first.
MRP moves a lot and its component needs earlier if the work center lacks time near the due date. The quantities, groups and sources stay the same.
Each operation runs on consecutive open days and uses its full share of time on every day between its first and last.
A lot that does not fit before its need is late. It books no hours.
Its release date is the one that it has without other work, but not before today. Its parts are needed on this date.
Its receipt date is the expected finish in the hours that the other lots leave free. The message `capacity_delay` names the full work centers.
MRP books each new lot on or after its release date and strictly before its receipt date.
In a subsidiary simulation, MRP keeps every operation of a fully rated replenishment route, even when another subsidiary owns a work center.
Existing orders from all subsidiaries take hours there first. Their receipts stay at their own sites.

Both `run` and `simulate` accept `--capacity on` or `--capacity off` for one run.
Omit the option to use `system_setting.plan_capacity`.
For the quick-start database, first install the rates and shifts from [Schedule the demo](#schedule-the-demo).

```bash
wamn-mrp run --capacity on --snapshot-at 2026-01-05T08:00:00Z --horizon-days 400
```

The load limit sets the percentage of open hours that MRP can fill each day.
Existing orders can exceed this limit. MRP adds no work to a full day.
`system_setting.capacity_limit_pct` defaults to 90. Each work center uses that limit unless you import its own `capacity_limit_pct`.
Set `work_center.plan_capacity` to `false` for unlimited capacity there. Each lot still uses at most one station at a time.
Follow [Compare two schedules](#compare-two-schedules) to set capacity through the API and generate both summaries from the same demand.

### Combine the needs of made items

`system_setting.combine_days` sets one window for all items that you can only make.
The default is empty, so each item uses its own planning policy.
If all these conditions are true, a number of days applies to an item at a site.

- The planning method is `mrp` and the lot sizing rule is `l4l` or `poq`.
- The item has at least one active source, and every active source is a make source. The dates of the sources do not matter.
- The item is not a phantom and does not wait for engineering.

For the run, MRP plans such an item as `l4l` with this number as `combine_days`. This also replaces the period of a `poq` item.
Other items keep their own settings, including items that you can make or buy. The stored policies do not change.
A purchased item can still get other orders, because other lots of its parent need components on other dates.

A value of 1 combines the needs of one calendar day. A value of 7 combines the needs of seven days. Zero limits netting to each day.

```bash
wamn-mrp set-combine-days 7
wamn-mrp run --combine-days 1
wamn-mrp run --combine-days item
```

The first command changes the setting. The second and third commands override it for one run. `item` uses the policy of each item.
`mrp_run.combine_days` stores the value that the run used. It is empty for the item settings.

- `item_source.max_order_qty` still splits a combined lot. Each lot has its own setup. A longer window then saves less setup time.
- Each safety stock refill has its own lots.
- The setting does not change `reschedule_out_dampener_days`. For values above 1 with a maximum order quantity, set it to the number of days minus one. Otherwise split lots can get `reschedule_out` advice after conversion.
- A longer window extends the calculation horizon at each level of made items. A run with many levels then reads more demand and takes longer.

### Limit the size of an MRP run

`system_setting.max_plan_rows` limits the total number of planned orders plus requirements in one run.
It applies with capacity on or off. Use a positive whole number. The default is empty, so there is no limit.
An unlimited run can use all available memory and stop the service.
Allow 1.2 GB of memory for each million planned orders with capacity off, and 2 GB with capacity on.
A run with 10 million planned orders and capacity off used 11.1 GB.
If two runs overlap, allow enough memory for both.

For example, this command limits each run to 10 million rows.

```bash
wamn-mrp set-max-plan-rows 10000000
```

To remove the limit, use `wamn-mrp set-max-plan-rows none`.
If a plan exceeds the limit, MRP stops during planning and keeps the published plan.
The command reports the limit. The API returns HTTP 422 with the same message.
To reduce the row count, shorten the horizon, reduce demand or increase the maximum order quantity.

### Read the demo

These excerpts use identifiers from a scratch database. Each peg links a quantity of supply to a requirement. Coverage measures how much demand supply meets.

The first `run` publishes six planned orders. In `show`, the plant expects ten bearings on January
15, one day after assembly needs them. The projected pump delivery moves from January 19 to January
20.

```text
Run 01a28d93-d89f-7521-9320-ed7d07aa11b6  status published  admission 1
Planned orders 6  Requirements 7  Pegs 9  Actions 4  Warnings 0

ID                                    Item     Site                    Type      Qty  Release     Receipt     Available   Projected
01a28d93-d8fc-74aa-b1ae-58881dfb59e9  BEARING  PLANT Plant             purchase  10   2026-01-05  2026-01-15  2026-01-15  2026-01-15
01a28d93-d8fc-74aa-b1ae-5886f6512417  PUMP     PLANT Plant             work      10   2026-01-14  2026-01-17  2026-01-17  2026-01-18
01a28d93-d8fc-74aa-b1ae-58852ece1acc  PUMP     DC Distribution Center  transfer  10   2026-01-17  2026-01-19  2026-01-19  2026-01-20
```

The planner firms the planned work order for ten pumps at the plant. The `firm` output identifies
the original snapshot. The first `convert` creates a work order. The retry returns the same order.

```text
Firm planned order 01a28d94-0422-7157-a240-d3c43d0923b9  created true
Origin run 01a28d93-d89f-7521-9320-ed7d07aa11b6  snapshot at 2026-01-05T08:00:00Z
Order 01a28d94-06c7-773e-9ea8-20667d4ec425  type work  created true
Order 01a28d94-06c7-773e-9ea8-20667d4ec425  type work  created false
```

The demo also firms and converts the purchase of ten bearings. The second `run` leaves four planned
orders. In `show`, one work order supplies the transfer without duplicate pump supply.
The work order still requires all 20 bearings and 10 rotors. The planned order for rotors still
requires 10 shafts.

```text
Planned orders 4  Requirements 7  Pegs 9  Actions 5  Warnings 0

Requirement ID                        Demand type                Demand ID                             Item     Site                    Demand pool  Need        Qty  On-time  Late  Uncertain  Uncovered  At risk  Projected coverage  Pegged supply
01a28d94-0955-7658-b45a-4856db0c54a1  planned_work_order         01a28d94-0955-7658-b45a-484dc95b04cd  SHAFT    PLANT Plant             COMMON       2026-01-12  10   10       0     0          0          no       2026-01-12          planned_order
01a28d94-0955-7658-b45a-4854a67f214f  work_order_operation_line  01a28d94-06cb-7326-a190-2f1ab5335102  BEARING  PLANT Plant             COMMON       2026-01-14  20   10       10    0          0          yes      2026-01-15          inventory, purchase_order_line
01a28d94-0955-7658-b45a-48530844e9fb  work_order_operation_line  01a28d94-06ca-7edf-ad0c-9cfc9b546917  ROTOR    PLANT Plant             COMMON       2026-01-14  10   10       0     0          0          no       2026-01-14          planned_order
01a28d94-0955-7658-b45a-4852fd3413a0  planned_transfer_order     01a28d94-0955-7658-b45a-484cf0caa9b6  PUMP     PLANT Plant             COMMON       2026-01-17  10   0        10    0          0          yes      2026-01-18          work_order
```

Finally, `simulate` completes without replacing the published plan.

```text
Run 01a28d94-0a75-76b7-baef-2e76c542d46a  status completed  admission 0
Planned orders 4  Requirements 7  Pegs 9  Actions 5  Warnings 0
```

## The wamn-sched command

`wamn-sched` reads `DATABASE_URL` or accepts `--database-url`.
`run` publishes a finite schedule and prints its run ID. Publication leaves work orders and their operations unchanged.
Publishing a schedule firms planned work that starts within `firm_window_days` (default 7). An empty value firms all scheduled work.
MRP uses the hours, start and finish of firm and open jobs from the last published schedule. Jobs without a slot use their own dates.
MRP, scheduling and simulation use the first local midnight. If the clock skips midnight, the day starts at the first time the clock shows that date. A skipped date has zero seconds.
If a slot has passed, MRP books the open work today. For a partly past slot, only the open hours that no longer fit move to today.
Set `capacity_period_days` to 1 for daily capacity (default) or 7 for weekly capacity. Jobs keep their dates if the period has enough hours.
Use `--simulation` to save a schedule without publishing it.
Use `--mrp-run ID` to include material pegs and advisory orders from MRP.

### Schedule the demo

Continue in the same shell after the [quick start](#quick-start). Use `psql` to update only the scratch database.
The demo needs run rates, two daily shifts and one resource per work center.
Link the shift calendar to each work center so later MRP runs can estimate production time.
The scheduler uses each resource's own shift calendar.

```bash
export DATABASE_URL="postgres://wamn:wamn@127.0.0.1:55432/${demo:?Run the quick start first}"
cargo build -p wamn-sched
psql "$DATABASE_URL" -X -1 -v ON_ERROR_STOP=1 \
  -c "UPDATE work_order_operation SET run_rate = 10 WHERE run_rate IS NULL" \
  -c "UPDATE bom_operation SET run_rate = 10 WHERE run_rate IS NULL" \
  -c "INSERT INTO shift_calendar (id, code, name) VALUES (uuidv7(), 'TWO_SHIFTS', 'Two daily shifts')" \
  -c "INSERT INTO shift_calendar_window (id, shift_calendar_id, weekday, start_time, end_time)
      SELECT uuidv7(), c.id, generate_series(0, 6), s.start_time, s.end_time
      FROM shift_calendar c
      CROSS JOIN (VALUES (time '08:00', time '16:00'), (time '16:00', time '24:00')) s(start_time, end_time)
      WHERE c.code = 'TWO_SHIFTS'" \
  -c "INSERT INTO work_center_shift_calendar (work_center_id, shift_calendar_id)
      SELECT w.id, c.id FROM work_center w CROSS JOIN shift_calendar c WHERE c.code = 'TWO_SHIFTS'" \
  -c "INSERT INTO sched_resource (id, site_location_id, resource_type, work_center_id, code, name, shift_calendar_id)
      SELECT uuidv7(), w.site_location_id, 'work_center', w.id, w.number, w.name, c.id
      FROM work_center w CROSS JOIN shift_calendar c WHERE c.code = 'TWO_SHIFTS'"
mrp_run=$(psql "$DATABASE_URL" -XAtc 'SELECT authoritative_run_id FROM mrp_planning_control')
wamn-sched run --snapshot-at 2026-01-05T11:00:00Z --mrp-run "$mrp_run" --fail-fast
```

The scheduler books both operations, one for the rotor and one for the pump. It reports no exceptions.
The transfer of ten pumps leaves on January 17 and arrives at the distribution center on January 19.

### Run options and ejected orders

Use `--max-days-early N` to let planned and firm planned orders start before the MRP release date.
The default of `0` keeps local midnight on the release date as the earliest start.
For example, `--max-days-early 2` lets a job with a Monday release start at midnight on Saturday.
The scheduler counts calendar days in the planning time zone.
Use `-1` to remove the release date limit.
This option leaves work orders and due dates unchanged.

Each operation waits for the run to start and for its predecessors to finish.
A finite schedule also requires a free station. An infinite simulation ignores competing bookings.
With material checks on, each operation waits for its own parts.
This is the default scope, `--material-scope operation`.
Use `wamn-sched run --mrp-run ID --material-scope order` to wait for all parts before the first operation starts.
For example, a job starts with cutting and ends with assembly.
If the motor for assembly arrives on Thursday, cutting must wait until Thursday too.
If a part names an unknown or inactive operation, the scheduler plans it at the first step and warns in both supply modes. A finished operation needs no warning.

This rule applies before and after the release date. You can use either scope with any valid early start limit.
Once a work order has started, the scheduler uses `operation` for that order.
The scheduler checks lot expiry at the operation that uses the lot.

Without an MRP run, the command skips all material checks under either scope.
It prints a warning if material checks are on.

An external receipt without an availability date blocks the operation.
This rule also applies at the default of `0`, even if the peg marks the receipt as certain.
Only certain, usable stock on hand counts as external supply without a date.
If stock has an availability date, the operation waits for the receiving cutoff on that date.

For `POST /api/scheduling/run`, send `"max_days_early":2` for the same two days.
The scheduler rejects values below `-1`.
For any value other than zero, keep `--material on` or `"material_mode":"on"`.
The API returns HTTP 422 with code `invalid_data` if the value breaks either rule.
Send `"material_scope":"order"` to wait for all parts.

Finite scheduling shares free stock and receipts by item, site and demand pool.
A job can use safety stock. Only hard allocations reserve units.
Ready jobs take parts in priority order while protecting placed work. A job short of parts waits without reserving stock until a maker or transfer gets a place.
A shortage message names the item and the missing units.
Use `wamn-mrp set-supply-links fixed` to keep every MRP assignment.
Use `shared` to restore the default. The same setting is available as `supply_links`
in `PUT /api/setting/capacity`, `POST /api/scheduling/run` and simulation policies.
Override it for one run with `wamn-sched run --supply-links fixed`.
This scope also requires material checks. The API returns HTTP 422 for an invalid scope or combination.
The `sched_run` table records both settings for each run.

By default, `run` ejects an order with invalid order or route data and continues with the other orders.
It records each operation that still needs scheduling as `unscheduled` and reports each fault as `invalid_data`.
An ejected order adds no bookings or load.
If a firm planned order or planned order has no active BOM operation, it gets an order row and one message per fault.
It gets no operation row. The extractor skips a work order with no operations left to schedule.

Execution units must belong to the item's quantity family.
Each set of requirement lines the extractor selects must have exactly one primary line.
The limit is 2,147,483,647 seconds for setup and for run time separately.
The extractor rounds setup time up to whole seconds and checks run time on every candidate resource.
See [§2, point 10 of the scheduling document](docs/plan/wamn_sched_v0_8.md#2-locked-policy-decisions) for all order failures.

An operation message sets both `sched_order_id` and `operation_schedule_id`.
An order message sets only `sched_order_id`, even for a header fault on an order with operations.
A capacity overload names a resource or group and sets neither ID.

With material checks on, a peg to an ejected supply order blocks the waiting operation.
If a direct predecessor is unscheduled, the engine reports `predecessor_unscheduled`.
Otherwise, the `material_unavailable` message names each ejected supply order.

Use `--fail-fast` to stop at the first error in an order or a transfer. Configuration, database and engine errors always fail the run.

`--priority-policy` decides which work gets its place first. The default is `due_date`.

| Rule | First |
| --- | --- |
| `due_date` | The earliest due time |
| `critical_ratio` | The lowest ratio of the time until the due time to the work left |
| `latest_start` | The earliest latest start: the due time minus the remaining work, counted in the normal opening hours |

Old schedules and simulations can still show `priority_due_date`. To copy or repeat a run, choose a current rule or omit the field for `due_date`.

With shared supply, a simulated job that starts early leaves enough stock for operations, transfers and sales scheduled before its slot. It excludes its own needs from that count.

With `latest_start`, a job with much work left can go before a small job with an earlier due time. Days that pass do not change the order of waiting jobs. With `critical_ratio` they can.
A work order without `required_completion_at` comes after all dated work with `latest_start`.
Finite capacity refuses the rule `setup_aware_due_date`. Infinite capacity accepts each rule, but no rule has an effect there.

### Transfers between sites

With an MRP run, the schedule contains each transfer that awaits dispatch.
This covers planned transfers of the run, firm planned transfers and the open balance of each transfer order line.
Goods in transit keep their receipt date and are not part of the schedule.
If units of a line left after the MRP run, they cover the earliest needs with their delivery date. Only the other needs wait for the rest.

A transfer waits for the production, the transfers and the purchases that supply it.
It leaves on the planned dispatch date at the earliest. The option `--max-days-early` has no effect on it.
It arrives at the same local time after its transit days.
If a site is closed on that day, the dispatch or the arrival moves to the start of the next working day.
Without transit days, the goods leave and arrive on the first day that is open at both sites.
The receiving operation waits for the arrival plus goods processing at the destination.

For example, a transfer has a planned dispatch on Wednesday and takes two days.
Production ends on Wednesday at 14:00. The transfer leaves at that time and arrives on Friday at 14:00.
If a transfer arrives after its due time, it is late.
For a planned transfer, the due time is midnight at the start of the receipt date. This is Friday at 00:00 in the example.

The command prints the number of transfers and of late transfers.
The table `sched_transfer` holds the planned dispatch, dispatch, arrival, availability and delay of each one.
A message about a transfer sets only `sched_transfer_id`.
The columns `supplying_operation_schedule_id` and `receiving_operation_schedule_id` are only links for display.

The scheduler ejects a transfer with invalid data in the same way as an order.
If a transfer order lacks a date, the scheduler uses the transit days of the transfer source.
Without exactly one active source for the route, it ejects the transfer. It never assumes zero days.
It also ejects transfers that wait for their own goods, such as two transfer orders that supply each other. The message names the cycle.
See [§2, point 11](docs/plan/wamn_sched_v0_8.md#2-locked-policy-decisions) and [§4.6](docs/plan/wamn_sched_v0_8.md#46-transfers) of the scheduling document for all rules.

## The wamn-sim command

`wamn-sim` runs the factory forward in time under several planning policies and compares them.
It plans, schedules and works in memory. It changes no orders and no stock in the database.
The [simulation document](docs/plan/wamn_sim_v0_1.md) explains the loop, the random events, the formulas and the limits.
Do not mix it with `simulation` in the MRP and scheduling runs. That option saves one plan without publishing it.

The command reads `DATABASE_URL` or accepts `--database-url`.

- `run --input FILE` simulates all policies of a settings file, stores the results and prints them. The command waits for the end.
- `show RUN_ID` prints the state and the results of a stored run.
- `cancel RUN_ID` stops a running simulation, also one of another command or of the API service. It does not wait for the end, which takes a few seconds.
- `check --input FILE` checks the settings and the data without a start. It prints the policies, the number of MRP runs and schedules, and the expected time. If the simulation cannot start, the exit code is 1.
- `delete RUN_ID...` deletes up to 100 completed, failed or canceled runs with all their results. If one of them is running or unknown, it deletes nothing.

There are three example files. All their numbers are invented.

- [no-events.json](crates/wamn-sim/examples/no-events.json) has one trial without random events. Its two policies compare a window of 7 days with one of 30 days for combined needs.
- [events.json](crates/wamn-sim/examples/events.json) has 20 trials with station stops, late orders, scrap and other events. The first two policies use the catalog yields and plan purchases 5 days early.
  The third policy, `no planned loss`, sets both planning yields to 100 and leaves purchase dates unchanged.
  All three factories use the stored yields. Random scrap varies from minus 50 to plus 50 percent of the stored operation loss.
  `variable_consumption_pct` changes only lines with `variable_consumption` turned on. The demo catalog has none.
- [generated.json](crates/wamn-sim/examples/generated.json) makes its own sales orders and its own stock, so the database needs only a catalog with costs and at least one active customer. See [Generated orders and stock](#generated-orders-and-stock).

For `events.json`, create the catalog in an empty demo database before adding demand.

```bash
api=http://127.0.0.1:7820/api
curl -fsS "$api/demo/catalog?items=300&operation_yield_pct=99&component_yield_pct=98" | curl -fsS --json @- "$api/import" | jq '.item'
```

A policy can set `operation_yield_pct` and `component_yield_pct` for its planner without events. The factory keeps the stored yields.
The files name no priority rule, so they use the default of the simulation.

```bash
cargo run --release -p wamn-sim -- run --input crates/wamn-sim/examples/no-events.json
```

A simulation needs a catalog with [costs and rates](#calculate-the-standard-cost).
The run does not start if the database has usable stock with an expiration date or a setup matrix, if it uses these rows. The message gives the number of each.
Open work orders continue with the units, operations and parts that are left. Work orders and firm orders keep their own input lines when the BOM changes. Goods in transit arrive on their delivery date, and late goods arrive on the start date. Firm planned orders start as released orders, and the simulation does not keep reservations.
[Generated orders and stock](#generated-orders-and-stock) leave out all these rows.
The message names each order that cannot start with its reason, for example a work order without a completion date.
Other problems need the complete data, for example a missing price or an open purchase without a receipt date. They end the run as `failed` before its first trial. The message names at most ten records for each type of problem and gives the number of the others.
Each item that MRP plans needs a valid source for every plan of the counted days, even without demand. If its last source ends before the last of these plans, the run fails in the same way.
An open purchase past its receipt date is expected on the start date, and a warning gives its number.
Warnings do not stop the run. For example, the last source of an item can end after the last plan, but within its horizon. `run` prints them at once, and `show` prints them with the results.
Use a new or [reset](#clear-and-start-again) database with the [demo catalog](#plan-and-schedule-10000-items) and sales for the counted days, or let the run generate its orders.
Give the sales enough time after the warm-up, and choose a warm-up that is longer than the longest chain of lead times.

#### Generated orders and stock

A run can make its own sales orders and its own opening stock. It stores nothing in the tables of orders and stock.

```json
{"start_date": "2026-01-05", "start_preset": "steady", "orders_from": "generated",
 "policies": [{"name": "base"}]}
```

| Setting | Values | Meaning |
|---|---|---|
| `orders_from` | `live`, `generated`, `data_set` | `generated` and `data_set` leave out all orders and forecasts of the database. The default is `live`. |
| `stock_from` | `live`, `generated`, `data_set`, `none` | The units on hand at the start. The default is `generated` with generated orders, otherwise `live`. |
| `start_preset` | `steady`, `seasonal`, `demo` | Values for the complete start. A value that you write wins. |

- `steady` gives the busiest work center a load of 80 percent, and each item has stock for its lead time and 2 to 10 days of its average need. Items with a very small need can start without a unit.
- `seasonal` has a load of 70 percent with one peak, and the same stock.
- With generated orders, a policy without own values has `plan_capacity` true and `combine_days` 7. At a high load, this gives a better result.
- `demo` has 50 orders of 1 to 10 units.

`generated_orders` and `generated_stock` change single values, for example `{"load_percent": 95}`. The [simulation document](docs/plan/wamn_sim_v0_1.md#generated-orders-and-stock) lists all of them.
All policies, conditions and trials get the same orders and the same stock. The same settings and the same catalog give them again.
`check` shows the load of the busiest work center, the lines in the counted days and the value of the stock.
Open orders and expiring stock of the database do not prevent a run that leaves them out. A warning gives their number.

Five settings of a policy decide how often the factory plans, when a planned work order becomes a real job and what follows a loss of units.
They exist only in the simulation. The MRP and scheduler commands and the system settings do not have them.

| Setting | Label | Default | Meaning |
|---|---|---|---|
| `replan_days` | Days between MRP runs | 1 | Calendar days from one MRP run to the next. |
| `schedule_days` | Days between schedules | 1 | Calendar days from one schedule to the next, at most `replan_days`. Each MRP run also makes a new schedule. |
| `release_days` | Release window | 7, or `replan_days` if it is more | Calendar days of the release window. A planned work order with a release date in the window becomes a real job. 0 means at its start. Any other value is at least `replan_days`. The released work then lasts until the next MRP run. |
| `released_work_dates` | Dates of released work | `schedule` | Finish dates and hours that MRP uses for released jobs: `planned` for those of the release, `schedule` for those of the last schedule. |
| `allow_short_production` | Short production | `true` | If units are lost, each released order that waits for them runs with fewer units, and MRP plans the missing units as new orders. With `false`, the order waits until the units are made again. |

With `release_days` above 0, released jobs start as early as possible, so `max_days_early` has no effect. The check gives a warning.
If an item has a planning time fence, its window covers at least the fence and `replan_days`. So an order becomes real before the fence can move it.

A policy can also change the item settings that its planner assumes, for example the safety stock, the order period or the planning method of purchased items.
The stored item data, the standard costs and the stock values do not change. Each change sets one value or adds a percent, for all items or for one group.

```json
{"name": "more stock", "item_settings": {
  "safety_stock_days": {"purchased": {"set": 10}, "finished": {"set": 5}},
  "order_early_days": {"set": 3},
  "fixed_order_qty": {"percent": "-20"}
}}
```

With capacity planning on, a later plan can start a job earlier, and `order_early_days` helps protect the job by ordering its bought parts in advance.

`check` shows the number of changed items and the average before and after. The [simulation document](docs/plan/wamn_sim_v0_1.md#item-settings) lists all settings and rules.

Each job draws `random_scrap_pct` separately at each operation and for each BOM line. Multiply the arriving units by the fraction lost at that operation and by (1 + draw / 100). Cap the loss at the units available. Only the end of the operation reveals the loss. Post it before calculating later work and parts.
On a line with `variable_consumption`, first multiply the BOM quantity by (1 + the `variable_consumption_pct` draw / 100). This applies to bought and made parts. Compute the extra need by dividing this base need by the component yield fraction and subtracting the base. Multiply only the extra by (1 + the scrap draw / 100), then add the base. A yield of 100 has no loss.
Without events use the planned loss and parts at stored yields. Round a random quantity once at the end. For whole units the fraction is the probability of one more unit.
The report has a group "Lost units" with the value of the scrapped units and the number of orders with fewer units.
The use of parts and the calculated settings are whole for items with [whole units](#use-whole-units).

The list `conditions` in the settings file compares the policies in several worlds, for example with slower suppliers or with more sales.
Each entry has a name and changes of the stored data. Each policy runs in each of them, and the comparison stays inside one condition.

```json
"conditions": [
  {"name": "today"},
  {"name": "slow suppliers", "supplier_lead_time_days": {"percent": "20"}},
  {"name": "more sales, late orders", "sales_qty": {"percent": "10"}, "sales_known_days": {"set": 30}}
]
```

| Setting | Label | Change | Effect |
|---|---|---|---|
| `supplier_lead_time_days` | Supplier lead time | `set` or `percent` | Real and planned lead time of purchases. Open purchases keep their dates. |
| `transfer_days` | Transfer time | `set` or `percent` | Real and planned days of a transfer. |
| `setup_time` | Setup time | `percent` | Real and planned setup times. |
| `sales_qty` | Sales quantity | `percent` | Open quantity of each sales line. The number of lines stays the same, and a whole quantity stays whole. |
| `sales_known_days` | Notice of sales | `set` | A plan sees a sale only so many days before its need date. Use a forecast with it. Otherwise MRP orders too late for each longer lead time. |

A condition changes nothing in the database. The estimated cost and all stock values use the stored data.

If a line of the counted days is still open after the last one, the factory works on in extra days.
A trial ends as soon as each due line is shipped, or after `max_extra_days`. The default is 180 and the highest value is 366. With 0 each trial stops after the last counted day.
Only the shipment dates of the due lines use the extra days. Stock, hours and cost come from the counted days.
A line that is still open at the maximum counts as not shipped. It shows a real fault or a real overload, and the run has a warning.
Add sales with need dates after the counted days. Without them the factory gets no new work in the extra days, so open lines ship earlier.
If the data does not allow a plan on an extra day, the run has fewer extra days and a warning. For example, the last source of an item can end before that day.
If a trial reaches an extra day on which the factory cannot work on, for example because its stations close for good, only this trial ends there. All values of the counted days stay, and the run has a warning.

Only one simulation runs in a database at a time.
Press Ctrl-C to cancel the run of the command. A canceled run keeps its progress numbers and has no results.
`run` returns the exit code 0 for a completed run and 3 for a canceled run. An error or a failed run gives 1, and wrong arguments give 2.
A second Ctrl-C, or one after the end of the calculation, ends the command at once with the code 130.
If the command stops before the end, the next start or `cancel` removes all results of the unfinished run.

## Planning API

The service has no login. Use it only on your local machine.
When a run has more than 500,000 result rows across all its tables, the whole MRP or scheduling read returns HTTP 422.
Use the [table reads](#read-one-table) for large runs.

### Start the service

Use PostgreSQL 19 from the [quick start](#quick-start), curl 7.82 or later, and jq.
From the repository root, create a fresh database and start the service.

```bash
demo="planning_api_$$"
docker compose exec -T postgres createdb -U wamn "$demo"
export DATABASE_URL="postgres://wamn:wamn@127.0.0.1:55432/$demo"
cargo run -p wamn-mrp -- migrate
cargo run -p wamn-planning-api
```

### Plan and schedule 10,000 items

Open a second terminal at the repository root. Run the remaining demo commands in that terminal.

The two demo calls generate data without saving it. Pipe each response to the import call.
Load the catalog first. Then generate 500 sales orders for 50 items with 1 to 10 units per order and no forecasts.
The 120-day sales window starts on July 4, 180 days after the January 5 snapshot. Use a 400-day horizon.

The catalog gives each of ten work centers three resources. Use a fresh database or [reset everything](#clear-and-start-again), because import keeps resources from earlier catalogs.
The catalog sets a maximum quantity for each work order and purchase order.
MRP splits larger quantities into separate orders. Several orders can start on the same day.
At the default factor of 1, a maximum build lot fills at most two weekday shifts, from 06:00 to 14:00 and from 14:00 to 22:00.
The generator adds setup and run time across all operations.
It rounds capacity down to a whole number below 10, a multiple of 5 from 10 to 99 or a multiple of 50 from 100 up.
The reference lot has 100 units for a shared assembly and 10 for any other build.
The generator caps this lot at the maximum. Each reference lot takes one working day.

At factor 1, the generator finds the largest quantity of each purchased part that one maximum order of a direct parent uses.
It multiplies that quantity by ten and rounds up to a multiple of 100. The minimum is 500 units and the maximum is 5,000.
The six-day dampener suppresses advice to move split purchases later within a seven-day order period.
The catalog also contains invented data for the [standard cost](#calculate-the-standard-cost).
Each purchased part costs from 0.50 to 50.00. Each work center has hourly rates of 30 for labor and 50 for overhead.
Each build source has a normal lot equal to its maximum quantity at factor 1.
For large demand, [choose the maximum order quantities](#choose-maximum-order-quantities-for-large-demand) before the catalog import.

Each item's sales span starts `min_days` calendar days after `start_date` plus `days_per_level` days per BOM level (both default to zero).
Set `horizon_days` on the MRP run to cover the later sales and forecasts.

With 500 sales orders for 50 items, an MRP run took 4 to 11 seconds. A scheduling run took 4 to 8 seconds.

```bash
api=http://127.0.0.1:7820/api
curl -fsS "$api/demo/catalog" | curl -fsS --json @- "$api/import" | jq '.item'
demand='{"site":"D10-SITE","start_date":"2026-07-04","orders":500,"items":50,
  "min_qty":1,"max_qty":10,"sales_days":120,"forecast_weeks":0,"seed":1}'
curl -fsS --json "$demand" "$api/demo/demand" |
  curl -fsS --json @- "$api/import" | jq
run='{"snapshot_at":"2026-01-05T08:00:00Z","horizon_days":400}'
```

To [compare two schedules](#compare-two-schedules), go straight to the comparison now. It runs MRP twice on this demand.

For a single plan, run MRP once.

```bash
curl -fsS --json "$run" "$api/mrp/run" | jq '{run_id,status,counts}'
```

Firm the first planned work order and convert it to a work order.
Run the schedule with the same snapshot time and horizon.

```bash
planned=$(curl -fsS "$api/mrp" |
  jq -er 'first(.mrp_planned_order[] | select(.order_type == "work") | .id)')
firm=$(curl -fsS --json '{}' "$api/mrp/planned-order/$planned/firm" | jq -er '.id')
curl -fsS --json '{}' "$api/mrp/firm-planned-order/$firm/convert" | jq
curl -fsS --json "$run" "$api/scheduling/run" | jq '{run_id,status,counts}'
```

Check the item count, the new work order, a planned order and the operation counts.
The MRP and scheduling calls return results for the published runs by default.
Append `?run=ID` to either URL to select another run.

```bash
curl -fsS "$api/catalog" | jq '.item | length'
curl -fsS "$api/operations" | jq '.work_order[] | {number,quantity}'
curl -fsS "$api/mrp" | jq '.mrp_planned_order[0]'
curl -fsS "$api/scheduling" |
  jq '.sched_operation_schedule | group_by(.status) | map({status: .[0].status, count: length})'
```

### Choose the number of items

`GET /api/demo/catalog` accepts `items` once as a whole number from 50 to 10,000. The default is 10,000. Any other value gives HTTP 422.
A small catalog makes every MRP run, schedule and simulation much faster. Use a fresh database, because an import deletes no items.

```bash
curl -fsS "$api/demo/catalog?items=300" | curl -fsS --json @- "$api/import" | jq '.item'
```

The catalog has whole products with all their parts, and never more items than the number. It can have a few less, because half a product has no use.
The products come from the complete list in a fixed order, first a flat one and then a deep one. So the BOM levels and the lead times stay similar.
With 300 items there are 298 items: 8 products with 1 to 13 BOM levels, 68 assemblies and 222 purchased parts.
Work centers, stations and vendors that nothing uses are left out.
`items` works together with the other parameters of the catalog. With `sites=2`, the second site makes every fifth of the chosen assemblies that have only purchased parts, and at least one.

### Choose maximum order quantities for large demand

`GET /api/demo/catalog` accepts `max_order_factor` once as a whole number from 1 to 1,000.
The default is 1. An invalid or repeated value gives HTTP 422.
To multiply the maximum quantities for all work orders and purchase orders by ten, replace the catalog import in the demo with this command.

```bash
curl -fsS "$api/demo/catalog?max_order_factor=10" | curl -fsS --json @- "$api/import" | jq '.item'
```

If you import the catalog again with another factor, only the maximum order quantities change.
For large demand, start at 1 and choose the smallest factor that keeps the order count manageable.
A larger factor can give fewer orders, but a larger build lot can take more working days.
MRP uses the lead times stored in the catalog to extend the calculation horizon.
The factor does not change those lead times, so the horizon can be too short for a large lot.
It also leaves `standard_lot_qty` unchanged, so the standard cost does not depend on it.

### Add a second site

`GET /api/demo/catalog` accepts `sites` once as 1 or 2. The default is 1. Any other value gives HTTP 422.
To change the number of sites in either direction, first [clear all items](#clear-and-start-again) or use a fresh database.
An import over the other catalog moves the BOM revisions of 100 assemblies to the other site but keeps the old build sources.
Every MRP run then fails with HTTP 422 and the message `missing effective route`.

With `sites=2`, the catalog adds `D10-SITE-2` with the same working days and shifts.
The new site has its own ten work centers with three resources each. Their codes start with `D10-2-`.
Its hourly rates are 27 for labor and 46 for overhead.
The item numbers stay the same at both sites.

- `D10-SITE-2` makes every fifth of the 500 shared assemblies that have only purchased parts. The first is `D10-S004`. The BOM, operations and rates stay the same.
- `D10-SITE-2` buys the parts for these 100 assemblies from the same vendors with the same lead times. It starts without stock.
- `D10-SITE` receives these assemblies by transfer in three days.
- `D10-SITE-2` receives all 400 finished products from `D10-SITE` by transfer in five days. It makes no finished products.

Transfers have no maximum quantity. `max_order_factor` changes only build and purchase orders.

Generate demand for each site with its own `prefix`. If both sites use one prefix, the second import replaces the sales orders of the first site.
You can sell an item at a site that makes the item or receives it by transfer.
If a site has a build source for an item, the generator ignores transfers of that item to the site.
The generator picks items that no BOM at the same site uses before it picks components.
No BOM at `D10-SITE-2` uses the 100 assemblies made there, so that site can also sell them.
For an item that arrives only by transfer, `min_levels` and `days_per_level` use the BOM at the origin.

To plan two sites, replace both imports in the demo with these commands. Then run MRP and the schedule in the same way.

```bash
curl -fsS "$api/demo/catalog?sites=2" | curl -fsS --json @- "$api/import" | jq '.item'
for site in D10-SITE D10-SITE-2
do
  jq --arg site "$site" '. + {site:$site, prefix:$site, orders:250}' <<< "$demand" |
    curl -fsS --json @- "$api/demo/demand" |
    curl -fsS --json @- "$api/import" | jq
done
```

List the planned transfers with their origin.

```bash
curl -fsS "$api/mrp/table/mrp_planned_order?order_type=transfer&limit=5" | jq '.rows'
```

### Add planned yield and scrap

`GET /api/demo/catalog` accepts two percentages for the [simulation](#simulate-the-factory). Supply each one at most once.

* `operation_yield_pct` sets the yield at each operation.
* `component_yield_pct` sets the usable share of each part. Both values are above 0 through 100 with up to six decimal places and default to 100.

The unit type of the demo has [whole units](#use-whole-units). MRP rounds the units started of each order up and its good units down. It rounds the part need of each order line up.
The operation yield must be at least 70.710678 with `max_order_factor` 1 and at least 31.622776 with `max_order_factor` 5. A lower value returns HTTP 422.
With `max_order_factor` 1, a yield of 99 percent starts 2 units for each good unit of the items with a maximum of 2. Use `max_order_factor` 5 or more with a yield.
With both defaults the catalog does not change.

```bash
curl -fsS "$api/demo/catalog?sites=2&max_order_factor=5&operation_yield_pct=95&component_yield_pct=98" |
  curl -fsS --json @- "$api/import" | jq '.item'
```

A later import with the defaults does not reset these fields. To return to them, first [clear all items](#clear-and-start-again).

### Give the vendors different prices and reliability

`GET /api/demo/catalog` accepts `vendors` once as `equal` or `varied`. The default is `equal`. Any other value gives HTTP 422.
With `varied`, the 20 vendors take four profiles in turn, so each profile has five vendors. All numbers are invented.

| Profile | Vendors | Price | Lead time | On time | Days late: low, likely, high |
| --- | --- | --- | --- | ---: | --- |
| Normal | D10-V00, V04, V08, V12, V16 | `unit_cost` of the item | as stored | 90 percent | 1, 3, 10 |
| Cheap | D10-V01, V05, V09, V13, V17 | 8 percent less | as stored | 70 percent | 3, 7, 25 |
| Reliable | D10-V02, V06, V10, V14, V18 | 6 percent more | as stored | 98 percent | 1, 1, 3 |
| Fast | D10-V03, V07, V11, V15, V19 | 12 percent more | half, rounded up | 95 percent | 1, 2, 5 |

Every third purchased part gets a second source with priority 2 from the next vendor, which has the next profile. Each site that buys the part has both sources.
`vendors` works together with the other parameters of the catalog. A part has the same sources with each value of `items`.
Compare the values of `vendor_choice` in a [simulation](#simulate-the-factory) with these vendors, and turn on the event `vendor_performance`.

```bash
curl -fsS "$api/demo/catalog?items=300&vendors=varied" | curl -fsS --json @- "$api/import" | jq '.item'
```

A later import with `equal` does not remove the second sources, the prices and the reliability. To return to equal vendors, first [clear everything](#clear-and-start-again).

### Compare two schedules

Use `PUT /api/setting/capacity` to change the system defaults. The API accepts percentages from 1 through 100 and returns HTTP 422 outside that range.
With capacity on, `capacity_buffer_days` lets MRP finish work early on new make lots that cover sales or forecasts.
Use a whole number of site working days. The default and minimum are zero.
For example, a site works Monday through Friday. For a Monday receipt with a one-day buffer, MRP tries to finish on Thursday.
If the hours do not fit, MRP reduces the buffer before it searches forward.
To enable capacity and request one buffer day, use this optional call.

```bash
curl -fsS -X PUT --json '{"plan_capacity":true,"capacity_limit_pct":90,"capacity_buffer_days":1}' "$api/setting/capacity" | jq
```

The same call accepts `"max_plan_rows":10000000` to set the row limit or `"max_plan_rows":null` to remove it.
If you omit either optional field, MRP keeps its value. If you send `null` for the buffer, MRP keeps the current buffer.
To turn the buffer off, set it to zero.
The call also accepts `"combine_days":7` to [combine the needs of made items](#combine-the-needs-of-made-items) or `"combine_days":null` to use the policy of each item.
If you omit the field, MRP keeps its value. The settings response includes all three values.

For one run, send `"plan_capacity":true` or `"plan_capacity":false` to `POST /api/mrp/run`.
Omit the field to use the system setting. The response includes the effective switch and `capacity_buffer_days`.
With capacity off, the run reports `null` for the buffer.
Send `"combine_days":1` or `"combine_days":"item"` to override the setting for combined needs. Omit the field or send `null` to use the setting.
The response returns the number that the run used, or `"item"` for the item settings. You can send this value back in the next call.
The column `mrp_run.combine_days` is `null` for the item settings. Other values in a request return HTTP 422.

Use `api` and `run` from the [catalog demo](#plan-and-schedule-10000-items) after the two imports.
For the comparison, keep the default 90% limit at all ten work centers. Skip the optional settings call.
Keep the same demand, snapshot and horizon. Do not firm or convert orders between runs.
The loop links each finite schedule to its own MRP run and checks materials in both schedules.
It prints your two schedule summaries as JSON under `off` and `on`.

```bash
(
  set -eo pipefail
  for enabled in false true
  do
    plan=$(jq --argjson enabled "$enabled" '.plan_capacity = $enabled' <<< "$run")
    mrp=$(curl -fsS --json "$plan" "$api/mrp/run" | jq -er '.run_id')
    schedule=$(jq --arg id "$mrp" \
      '. + {mrp_run_id:$id, capacity_mode:"finite", material_mode:"on"}' <<< "$run")
    id=$(curl -fsS --json "$schedule" "$api/scheduling/run" | jq -er '.run_id')
    curl -fsS "$api/scheduling/summary?run=$id" | jq -c .
  done
) | jq -s 'if length == 2 then {off: .[0], on: .[1]} else error("Missing summary") end'
```

`GET /api/scheduling/summary?run=ID` takes the schedule ID. Omit `run` for the published schedule.
If the run has status `running` or `failed`, the API returns HTTP 409 with code `conflict` and names the status in the message.
If you omit `run` and no published schedule exists, the API also returns HTTP 409.
Check `run_id` and `mrp_run_id` first.
The summary reports `plan_capacity` from the linked MRP run.
It reports `max_days_early` and `material_scope` from the selected schedule even when it has no linked MRP run.
Compare `orders.total`, `unscheduled` and `late`. An order runs late when its last operation ends after its due time.
The due time of a planned order is the start of its receipt date. If the order is late for its first need, the due time is the last receipt date that is in time for this need.
Compare the same fields of `transfers`. A transfer is late when it arrives after its due time.
The number of unscheduled transfers includes those with invalid data.

For sales lines, the summary measures only production and transfers that MRP assigns directly to sales.
It excludes purchases, goods in transit and the supply of components.
Compare `sales_lines.total`, `made`, `transferred`, `evaluated` and `unscheduled` before comparing `late`.
A made line has at least one work order, firm production order or planned production order.
A transferred line has at least one transfer in the schedule. This is a transfer order line, a firm planned transfer or a planned transfer that awaits dispatch.
If a transfer is fully dispatched or closed after the MRP run, later schedules do not contain it. Its goods then count like a purchase.
This also applies to a cancelled transfer, so run MRP again after you cancel one.
A line with both counts in `made` and in `transferred`, but only once in all other numbers.
Only lines with a complete schedule for every such order and transfer count as evaluated. A production order that is missing from the schedule makes its line unscheduled. Other made or transferred lines count as unscheduled.
If the MRP run covers one subsidiary, goods from a site of another subsidiary count like a purchase.

Production is ready when its last operation ends. Its goods processing does not count.
A transfer is ready at `sched_transfer.available_at`. This is the arrival plus goods processing at the destination.
If a scheduled transfer has no `available_at`, its line counts as unscheduled.

A sales release sets a delivery date for part or all of a line.
MRP records the day when the customer needs the goods as the need date for the line or release.
If an open line has no date, MRP uses the snapshot date as its need date.
The need date ends at midnight on the next calendar day in the schedule's planning time zone.
If midnight occurs twice, use the first one. Goods that are ready exactly at that midnight count as on time.
If the last goods are ready later, the line is late. Count the seconds from that midnight.
Count each evaluated line once and use its largest delay across releases.

All three summaries round each positive delay up to whole 24-hour days, even when the clocks change.
`average_days_late` and `max_days_late` cover late cases only and return `null` when none run late.
Without a linked MRP run, `mrp_run_id`, `plan_capacity` and `sales_lines` return `null`.

Use the [table reads](#read-one-table) or [CSV exports](#export-a-table-as-csv) for `mrp_planned_order_load` and `mrp_capacity_load` with the MRP run ID.
Both show seconds and the work center number and name.
A late lot has no rows in `mrp_planned_order_load`, because it books no hours. `mrp_capacity_load` does not count it either.
Look for `capacity_delay` in `mrp_action_message` when other work delays a lot past its need or refill day.

### Explain a schedule

Each finite schedule stores why its work starts when it does. The scheduler makes no other decision for this.
Read `sched_run.explained` first. It is false for infinite capacity and for runs before migration 0019. Then the tables below have no rows, and that does not mean zero.

| Table | One row for | Use |
| --- | --- | --- |
| `sched_start_reason` | an operation or a transfer | The last condition of the start and what held it. Hours of waiting for the station. |
| `sched_gap` | open time in which a station has no operation | What the next operation waited for. |
| `sched_center_day` | a work center and a day | Setup, run, held time and seven reasons for gaps. Together they are the open time. |
| `sched_sale` | a sales line with production or a transfer | Its end and its delay, by the rules of the [summary](#compare-two-schedules). |
| `sched_holder` | a part, order, operation, transfer or work center | The late sales, the sales without a date and the gaps behind it. |
| `sched_holder_sale` | a large part or order and one sale behind it | The delay of the sale and the delay that disappears without the holder. |

```bash
curl -fsS "$api/scheduling/table/sched_start_reason?group_by=reason" | jq '.rows[] | {reason, count, sum_wait_s}'
curl -fsS "$api/scheduling/table/sched_holder?holder_type=part&sort=-late_days&limit=10" | jq
curl -fsS "$api/scheduling/table/sched_gap?group_by=reason&before_late_sale=true" | jq
sale=$(curl -fsS "$api/scheduling/table/sched_sale?sort=-late_days&limit=1" | jq -r '.rows[0].id')
curl -fsS "$api/scheduling/path?sale=$sale" | jq
```

`GET /api/scheduling/path?run=ID&sale=ID` returns the steps from a sale back to the root, at most 1,000. Omit `run` for the published schedule.

- Each operation has one holder or none: the part, the transfer or the other operation that decided its start. The path of a sale goes from its last supply along the holders to the first one.
- The reason `station` means that the work was ready, but its station had other work. A closed night or a setup that does not fit before closing is no wait.
- `holder_due_later` is true if the station did the work of an order with a later due time first. An order without a due time counts as later than each dated one. With the rules `critical_ratio` and `latest_start` this is normal, because a job with more work left can go first. The rule is in `sched_run.priority_policy`.
- `gain_s` gives the open seconds by which the work can start earlier without its last condition. The order of the work on the station stays the same. If two conditions have the same time, it is zero.
- A part that is there at the start of the schedule holds nothing.
- For a transfer, the last condition counts also if a closed day alone decides the dispatch. So its reason can differ from `status_reason`.
- Work with invalid data has no row in `sched_start_reason`. Its `status_reason` in `sched_operation_schedule` or `sched_transfer` is `invalid_data`.
- The columns with `_own` count the sales with the holder before the first wait for a station on their path. The columns with `_other` count all other sales behind the holder.
- The columns with `saved_` give the delay that disappears if a part is there at the start, or if an order uses no station. The station and the order of all other work stay. Up to 100 parts and 100 orders have these values. Null means not calculated, and zero means that nothing is saved.
- Half of these places are for the most sales without a date, and half for the most days late. Free places of one half go to the other one.
- `sched_run.saved_stopped` is true if the limit of 2,000,000 new times stopped the calculation. Then some of these parts and orders have null. It is null for a run before migration 0022.
- A work center holds the late sales whose path waits at one of its stations. Its gaps are those at other stations.
- A path shows only the last condition. After you remove it, another one can appear. Only a new schedule proves the effect.
- Never add the values of two holders, of two work centers or of two days. One late sale can count for each of them.
- `sched_holder` keeps the 2,000 largest rows of each type, by the same rule for the places. `sched_run.part_holders` and the other numbers count all of them.
- `GET /api/scheduling` does not return these tables. Use the [table reads](#read-one-table) and [CSV exports](#export-a-table-as-csv).
- The schedule does not contain an operation that runs now. Its station looks free, so the first reasons and gaps of this station can be wrong.

### Firm or convert several orders

Send up to 1,000 distinct IDs in `{"ids":["ID", "..."]}` to `POST /api/mrp/planned-order/firm` or `POST /api/mrp/firm-planned-order/convert`.
To select orders by table filters, send `{"run":"RUN_ID","filters":{}}` to firm or `{"filters":{"status":"firmed"}}` to convert.
While the run is the published one, `{"run":"RUN_ID","filters":{}}` also firms its [cancelled orders](#unfirm-orders) again.
To leave them cancelled, send `{"run":"RUN_ID","filters":{"firm_status":"not_firmed"}}`.
For conversion, you can add `run` to restrict the selection to one original MRP run.
Each part defaults to 1,000 orders. To request a smaller part, set `limit`.
Send `next_after` as `after` in the next request until `next_after` is null.

Each order commits separately. Read `failures` even when the service returns HTTP 200.
If you repeat a part with the same IDs, the service counts earlier successes in `already_done` and omits their conversion warnings.
If you firm a new order while MRP calculates a plan, that run becomes stale.

### Unfirm orders

If you firmed an order by mistake or if MRP must plan its need again, unfirm the order.
Send `{"ids":["ID", "..."]}` or `{"filters":{"status":"firmed"}}` to `POST /api/mrp/firm-planned-order/unfirm`.
The IDs are those of the firm orders. The selection, `run`, `limit` and `after` work as for a conversion.

```bash
curl -fsS --json '{"filters":{"status":"firmed"}}' "$api/mrp/firm-planned-order/unfirm" | jq
```

The service changes one part in one transaction. A refused order does not stop the others. After a database error, all orders of the part stay as they were.
`done` counts the orders that this call cancelled. `already_done` counts those that were cancelled before.
Each entry of `failures` has `id`, `code`, `message` and one of these reasons.

| `reason` | `code` | Meaning |
| --- | --- | --- |
| `unknown` | `not_found` | No firm order has this ID. |
| `converted` | `conflict` | The firm order already has a purchase, work or transfer order. The message names it. |

- The firm order stays in the database with the status `cancelled`.
- Stored MRP runs, schedules and their summaries do not change.
- Run MRP next, then the schedule. The new plan has the need again. An MRP run that is in progress ends as stale.
- Compare `last_firming_seq` of `GET /api/mrp/table/mrp_planning_control` with `base_firming_seq` of `GET /api/mrp/table/mrp_run?status=published`. If the first number is greater, the published plan is out of date.
- While its run is the published one, you can firm the same planned order again. It keeps the ID of its firm order and counts in `done`. After the publication of a new run, firm the planned order of the new run.
- To firm all orders without a firm order, use `{"run":"RUN_ID","filters":{"firm_status":["not_firmed","cancelled"]}}`.
- No action of the service cancels a purchase, work or transfer order that a conversion made.

### Clear and start again

`POST /api/clear` deletes data, so that a user can start again in the same database. Nobody can undo it.
Without `confirm`, the request only returns a preview and changes nothing.

```bash
curl --fail-with-body -sS http://127.0.0.1:7820/api/clear \
  -H 'Content-Type: application/json' --data '{"clear":"everything"}'
curl --fail-with-body -sS http://127.0.0.1:7820/api/clear \
  -H 'Content-Type: application/json' --data '{"clear":"everything","confirm":true}'
```

| `clear` | What goes | What stays |
| --- | --- | --- |
| `orders` | All orders of the named types, no matter who made them, also with receipts, shipments or production. Their receipts, production records, reservations and stock in process. | Items, stock on hand, simulations, all other orders and settings |
| `items` | The items of `ids` or `filters`, all items that are made with them, their BOMs, sources, policies and stock. Each order with one of them. All MRP runs, schedules and simulations. | All other items, orders and stock, sites, work centers and settings |
| `all_items` | All items with their BOMs, sources, policies and costs. All orders, stock, MRP runs, schedules and simulations. | Sites, units, calendars, work centers, stations, customers, vendors and settings |
| `everything` | All data. The planning settings go back to their defaults. | The time zone and the fixed rows of the migrations |

The next request deletes all orders and keeps the items, the stock and the simulations.

```bash
curl --fail-with-body -sS http://127.0.0.1:7820/api/clear -H 'Content-Type: application/json' \
  --data '{"clear":"orders","types":["sales","forecast","purchase","work","transfer","firm"],"confirm":true}'
```

Selected orders go with `type` and `ids`, or with `type` and `filters`. The filters are those of the page of the same table, see [Read one table](#read-one-table).

```bash
curl --fail-with-body -sS http://127.0.0.1:7820/api/clear -H 'Content-Type: application/json' \
  --data '{"clear":"orders","type":"sales","filters":{"search":"DEMO","search_in":"number"}}'
```

- `types` names one or more of these six types. There is no word for all of them, so a forgotten field never makes a clear larger.
- The seventh type `stock` deletes all stock and all lots, and not only the stock from the deleted orders. After it, an import of the same catalog brings the opening stock back.
- `"simulations":true` also deletes all simulations. If they stay, their results and the numbers of their orders do not change.
- A selection has at most 1,000 IDs, but a filter has no limit. If an ID is unknown, the answer is 404 and nothing is deleted. If a filter finds no row, nothing is deleted, also no plan.
- An order goes completely. If you select a sales order, all its lines go. A production record goes with its last operation.
- A converted firm order goes with its purchase, work or transfer order. The type `firm` alone deletes the firm orders and keeps the orders that came from them.
- Stock on hand stays also if it came from a receipt or a build of a deleted order.
- A clear of orders is possible while a simulation calculates. The simulation goes on. A simulation that still reads its data refuses the clear.
- A simulation with the stored orders cannot start after a conversion. Clear the orders that its error names, or let the run generate its orders.

These rules are the same for each clear.

- The answer has the numbers of rows that go and that stay. Send `goes` of the preview as `expected` with the confirmation. If the clear now finds more rows, the answer is 409 and nothing is deleted.
- One transaction deletes. After an error, nothing is deleted.
- Every clear also deletes all stored MRP runs and schedules.
- A run in progress refuses the clear with 409 and is in the list `runs`. With `"stop_runs":true`, the clear stops these runs. The calculation of a stopped MRP run or schedule can still work for a while. It stores nothing, but a new run of the same type gives 409 until it ends.
- `"stop_run_ids":["RUN_ID"]` together with `"stop_runs":true` stops only these runs. If another run is in progress, the answer is 409 with `runs`, and nothing is deleted. The clear looks again after it has its locks, so a run that starts late is found too. The simulations of the list can then already be canceled. An ID of a run that ended is no error.
- If a run stores its result for more than 10 seconds, the answer is 409 also with `stop_runs`. Send the request again.
- A check of a simulation gives way to a clear and ends with 409.
- After a clear, an import and both demo generators work at once. Make each document after the clear. A document from before the clear can name rows that no longer exist.
- For `items`, `items_by_bom` in the answer has the number of the products that go too, and the first 100 of them.
- After `all_items`, the stations of the old catalog stay. Only `everything` removes them.
- The command `wamn-mrp seed-demo` works again only after `everything`, because it makes its own sites and units.

### Read one table

Use `GET /api/catalog/table/{table}` or `GET /api/operations/table/{table}` to read one table from the corresponding full response.
These two routes support filters, sorting and grouping without a `run` parameter.
Each response includes `rows` and the matching `total` before paging.
Result tables default to the published run. Use `run=ID` to keep reading the same run across pages.
Each `mrp_planned_order` page shows `firm_status`, the firm order ID and the ID and number of any converted order.
You can sort or group by `firm_status`, filter pages, CSV exports and batch firm requests by one or more states (`not_firmed`, `firmed`, `converted`, `cancelled`), and select the new fields explicitly with CSV `columns`.
Table reads and CSV exports use `search` for a case-insensitive, literal substring of the table's own `number`, `code` or `name`, or of any text column you select with `search_in=item.number,item.name`.
Use `search_in` when no default exists, and combine sort keys such as `sort=-status.open,transfer_order.delivery_at` to put open lines first and sort by delivery date within each group.
These calls fetch the second page of planned orders, filter requirements by date, and count operations by status.

```bash
curl -fsS "$api/mrp/table/mrp_planned_order?sort=available_date&limit=50&offset=50" | jq
curl -fsS "$api/mrp/table/mrp_requirement?need_date_to=2026-02-01" | jq
curl -fsS "$api/scheduling/table/sched_operation_schedule?group_by=status" | jq
```

### Export a table as CSV

Use the same run, filters and sort as a table read. The service streams all matching rows in one snapshot.
Omit `columns` for all table columns and the readable columns listed in [OpenAPI](docs/openapi.json).
Use POST for long lists. In JSON filters, commas are literal and `null` matches missing values.

```bash
curl -fsS "$api/mrp/export/mrp_requirement?columns=item.number,need_date,required_qty,item.base_uom.code&sort=need_date" -o target/requirements.csv
curl -fsS --json '{"status":["scheduled","unscheduled"],"columns":["order.number_or_type","item.number","line_number","status"]}' "$api/scheduling/export/sched_operation_schedule" -o target/operations.csv
```

### Edit an item policy or source

| Method | Path | Result |
| --- | --- | --- |
| PUT | `/api/catalog/item-planning-policy/{item_id}/{site_location_id}` | Create or replace the policy at this site. |
| DELETE | `/api/catalog/item-planning-policy/{item_id}/{site_location_id}` | Remove an unused policy. |
| POST | `/api/catalog/item-source` | Create a source with a new UUID. Include `item_id` and `site_location_id` and omit `id`. |
| PUT | `/api/catalog/item-source/{id}` | Replace the source for the same item and destination site. |
| DELETE | `/api/catalog/item-source/{id}` | Remove an unused source. |

Start with a row from `GET /api/catalog`. Send every editable field, including `null` for empty optional values.
On PUT you can omit the keys or send their existing UUIDs. There is no version check. The last write wins, so sending a stale row can overwrite another editor's changes.
Set yields on operations and component lines. A make source without operations has a yield of 100.
Send quantities as decimal strings in the item's family base unit. Up to six fractional places are allowed, including trailing zeros such as `"12.250000"`. An item with [whole units](#use-whole-units) needs whole numbers.
Each call returns HTTP 200 and the stored or deleted row. A missing or invalid field gives 422 with the field name and reason.
An unknown path key gives 404. A required row gives 409 on deletion. If orders reference a source, provide another usable source if needed and set `active` to `false`.

Create the source before enabling planning. MRP and reorder-point policies need an active route. Phantoms need a make route.
Engineering hold (`requires_engineering_def`) waives the route requirement.
Equal priorities and overlapping dates are allowed. MRP ranks sources by timing and priority and breaks ties by ID.
Each source must remain distinct under the [import key](docs/openapi.json), including the effective timestamp.

The API checks the edited item and site and any routes affected by the new calculation horizon.
It uses today's planning date and the default 180-day display horizon. You can repair independent routing errors one item at a time.
For active sources in that horizon, the API checks lot precision and the 100,000-lot limit for a fixed batch or the smallest min/max reorder (maximum stock minus reorder point).
It also checks affected operation times, required routes, component and origin policies, and sourcing cycles.
If two cycles share an item, repairing one can expose the other and cause the edit to be rejected. Put the shared item on engineering hold while repairing the routes.
Policy deletion checks the item and site across all dates and rejects new errors caused by a shorter horizon. HTTP 409 names a dependency such as an open order, firm order, forecast, stock, active BOM input or transfer origin.
Edits do not simulate demand or expand daily capacity. A run can still fail on capacity, demand-dependent splits or different run options.
Day fields retain their database ranges. Very large values can make a subsequent run calculate an impractically long horizon.
Writes share the import lock. A run keeps its extracted snapshot. The next extraction sees committed changes.
Deleting a source before a running plan saves its first reference can still make that save fail. Deactivate the source to preserve its ID.

### Edit one catalog record

Use these paths to change one record without an import. Other rows of the same set stay unchanged.

| Methods | Path after `/api/catalog` | Editable fields |
| --- | --- | --- |
| PUT | `/unit-of-measure-type/{id}` | `whole_units` |
| PUT | `/item/{id}` | `unit_cost` |
| PUT | `/work-center/{id}` | `plan_capacity`, `capacity_limit_pct`, `labor_rate`, `overhead_rate` |
| PUT, DELETE | `/work-center-shift-calendar/{work_center_id}/{shift_calendar_id}` | None. PUT with `{}` adds the link. |
| PUT | `/bom-operation/{id}` | `setup_time`, `run_rate`, `work_center_id`, `optional`, `operation_yield_pct` |
| PUT | `/bom-operation-line/{id}` | `quantity_per_unit`, `component_yield_pct`, `variable_consumption` |
| PUT | `/sched-resource/{id}` | `efficiency_factor`, `active`, `shift_calendar_id` |
| POST, PUT, DELETE | `/shift-calendar`, `/shift-calendar/{id}` | `name`, `active`. POST also needs `code`. |
| POST, PUT, DELETE | `/shift-calendar-window`, `/shift-calendar-window/{id}` | `weekday`, `start_time`, `end_time`, `duration_s`. POST also needs `shift_calendar_id`. |
| POST, PUT, DELETE | `/shift-calendar-exception`, `/shift-calendar-exception/{id}` | `start_at`, `end_at`, `available`, `reason`. POST also needs `shift_calendar_id`. |
| POST, PUT, DELETE | `/calendar`, `/calendar/{id}` | `name`, `workday_mask`, `active`. POST also needs `code`. |
| PUT, DELETE | `/calendar-exception/{calendar_id}/{exception_date}` | `working_day`, `reason` |
| PUT, DELETE | `/location-calendar/{site_location_id}` | `calendar_id` |
| PUT, DELETE | `/vendor-calendar/{vendor_id}` | `calendar_id` |
| PUT, DELETE | `/vendor-performance/{vendor_id}` | `on_time_pct`, `days_late_low`, `days_late_likely`, `days_late_high` |

A purchase source has the same four values and its own `unit_cost`. They win over those of the vendor and the item. Give all four or none. `PUT /api/catalog/item-source/{id}` needs these five fields too, and null for another source type. Only the costs and the [simulation](#the-wamn-sim-command) read them.

POST uses the path without `{id}`. Send every editable field, including `null` for empty optional values.
You can also send a complete stored row. The other fields must then keep their stored values.
Each call returns HTTP 200 and the stored or deleted row. The last write wins.
`calendar.timezone` has no effect on planning and is not editable. Change the shared time zone with `PUT /api/setting/timezone`.

HTTP 422 returns `errors` with the table, the field and the message.
The service also refuses an edit that adds an error to the next MRP run, for any item, site or BOM revision.
It compares all errors before and after the edit, so an earlier error does not block a repair.
It uses today's planning date, the default 180-day horizon and the stored capacity setting. It does not simulate demand or expand daily capacity.
`setup_time` can be at most 2,147,483,647 seconds. With capacity planning on, the setups of a route must also fit the regular hours between today and 1,830 days after the calculation horizon.
Edits of shifts, resources and BOM operations also check the scheduler. A step needs a resource or group.
An active resource needs an active shift calendar with working time in the next 180 days. To take a resource out of use, set `active` to `false`.
A cost changes no plan. If an edit changes only `unit_cost`, `labor_rate` or `overhead_rate`, the service skips the planning check.
HTTP 409 refuses a deletion and names the tables whose rows refer to the record.

### Use whole units

Set `unit_of_measure_type.whole_units` to `true` for items that you count, such as pumps or bolts. The default is `false`.
Each quantity of such an item must then be a whole number in the base unit. Half a dozen is 6 each and valid. 0.3 dozen is 3.6 each and is refused.
The import, the edits of policies and sources, receipts and builds refuse a fraction and name the record and the field. This also applies to forecasts. For an average of 2.5 in each week, enter 3 and 2.
`quantity_per_unit` of a BOM line and `expected_quantity` of a job can stay fractions. MRP rounds the need of each order up, for example from 4.08 motors to 5.

```bash
unit_type=$(curl -fsS "$api/catalog/table/unit_of_measure_type" | jq -er '.rows[0].id')
curl -sS -X PUT --json '{"whole_units":true}' "$api/catalog/unit-of-measure-type/$unit_type" | jq
```

If stored quantities of the type have fractions, the service refuses `true` with HTTP 422. The message names the first ten and gives their number.
Closed and cancelled orders do not count, because no plan reads them. Shipped units of closed sales lines count, because they use up the forecast. `false` is always possible.
If a published plan is older than the change, firming a planned order with a fraction returns HTTP 409. Run MRP again and firm the new order.

### Post scrap

The library function `wamn_mrp::ops::post_scrap` posts units that an operation of a work order lost. No HTTP call posts scrap, as for builds and receipts.

- The planned loss is used first. An order starts 100 units for 95 good ones. With 3 lost units it keeps 95. With 8 it has 92.
* Later operations can need more or fewer parts and hours than planned. Release reservations above the new need.
- If no unit is left, the order closes. The next MRP run plans only the missing units.

An import can also set `scrapped_quantity`. The value of the work order must be the sum of its operations. Otherwise the service returns HTTP 422 and names the order.
See the [adaptation notes](docs/wamn-adaptation.md#scrap) for the rules.

### Calculate the standard cost

The standard cost is the expected cost of one base unit of an item at a site.
Messages and the planning UI call it the estimated cost. They call `standard_lot_qty` the normal lot size.
It has three values: material, labor and overhead. All amounts use one currency.
Enter these inputs through the import or the [record edits](#edit-one-catalog-record).

| Field | Meaning | Needed for |
| --- | --- | --- |
| `item.unit_cost` | Purchase cost of one base unit | Every item with an active buy source on the cost date, at any site, even if another source has a better priority |
| `work_center.labor_rate`, `work_center.overhead_rate` | Cost of one hour of station time, for setup and for run time | Every work center in an active route on the cost date |
| `item_source.standard_lot_qty` | Units started in a normal lot | Every make source with setup time. Other source types cannot have a value. |
| `item_source.unit_cost` | Purchase cost of one base unit from this vendor | Optional. It wins over `item.unit_cost`, which an item then needs only for its other buy sources. |

This call sets the rates of all work centers at one site. With `site_location_id` set to null, it changes every site.
Send all three fields. Null clears a rate.

```bash
site=$(curl -fsS "$api/catalog/table/location?number=D10-SITE" | jq -er '.rows[0].id')
curl -fsS -X PUT --json "{\"site_location_id\":\"$site\",\"labor_rate\":\"30\",\"overhead_rate\":\"50\"}" \
  "$api/setting/work-center-rate" | jq
```

Calculate the costs and list the most expensive items.
Omit `date` for today in the planning time zone. The date selects the sources and BOM revisions.

```bash
curl -fsS --json '{"date":"2026-01-05"}' "$api/cost/standard/run" | jq
curl -fsS "$api/catalog/table/item_standard_cost?sort=-total_cost&limit=5" | jq '.rows'
```

The calculation starts at the lowest level.

- Buy: the material cost is `unit_cost` of the source, or that of the item if it is empty. Labor and overhead are zero.
- Transfer: the cost at the sending site. Freight is not included.
* Make costs use the parts and hours at each operation, including component loss. Divide the sum by the combined operation yield fraction. Keep labor and overhead of parts separate.
- Phantom: only its parts, from its make source. Its operations add nothing.

If an item has several sources, the source with the lowest priority number and then the smallest ID sets the cost.
MRP also compares lead times when it chooses a source, so an order can use another source.
The calculation rounds only the stored values, half-up to six places.

If data is missing, the call returns HTTP 422 with all problems and stores nothing.
The answer lists the first 500 problems. `errors_total` counts all of them. Each one has a code, a message and the IDs of the records to correct.
`wamn-mrp standard-cost --date 2026-01-05` runs the same calculation and prints every problem.
The stored costs change only through this calculation. Compare `cost_date` and `calculated_at` with your last change of a price or rate.

### Simulate the factory

`POST /api/simulation/run` starts a [simulation](#the-wamn-sim-command) and answers with HTTP 202 and the run ID before the calculation. With [generated orders](#generated-orders-and-stock) this takes some seconds, because the service draws them first.
The body has the same format as the settings file. The work continues in the background.

```bash
run_id=$(curl -fsS --json @crates/wamn-sim/examples/no-events.json "$api/simulation/run" | jq -er '.run_id')
curl -fsS "$api/simulation/$run_id" | jq '{status,replans_done,replans_total,error_message}'
curl -fsS "$api/simulation?status=completed&limit=10" | jq '.simulations'
```

- `POST /api/simulation/check` takes the same body and starts nothing. It answers with all faults, the problems of the data, the policies, the number of MRP runs (`mrp_runs`), the number of schedules (`replans`) and the expected time.
- `orders`, `forecasts` and `stock` of the check describe the start. `orders.load` has the load of each work center. The numbers are null while an error prevents them.
- `GET /api/simulation/setting` lists every setting with its label, limits and default. `presets` has the values of each [preset](#generated-orders-and-stock).
- The answer of a start, the list and the detail have `orders_from`, `stock_from` and `start_preset`. The list and the detail have `data_sets` with the purpose, the ID and the name of each used [data set](#simulate-your-own-orders-and-stock). `start_from_default` in the detail has the settings of the start that follow another setting. Leave them out of a copy, so that they follow it again.
- `item_changes` in the check (`cases[]`) and in the detail (`policies[].results[]`) has what the item settings of a policy changed.
- Wrong settings give HTTP 422. The answer lists all of them, each with its field, for example `policies[1].capacity_limit_pct`.
- Data that a simulation cannot start with also gives HTTP 422, with a code and the number of rows. The service finds other problems of the data later, because they need the complete data. The run then ends as `failed`, and `error_message` is one line of text. It names at most ten records for each type of problem and gives the number of the others. Some problems appear only after you correct the first ones, for example a station that never opens or an error of MRP or the scheduler.
- `warnings` in the detail lists facts about the data that do not stop the run. For example, the last source of an item can end after the last plan, but within its horizon. The list is null until the run has read its data. The service also writes the warnings to its log.
- If another simulation runs in the database, the answer is HTTP 409 with its `run_id`.
- A run accepts up to 1,000 policies and 1,000 cases in total. Count each policy in every condition, including event combinations. The request can contain up to 16 MiB. Each of the 20 entries of `vary` can have up to 999 values.
- A new run allows up to 200,000 entries in `item_settings.items`. Changes for a group or for all items do not count. For `vary`, count all written entries. Add the first policy’s entry count times the number of new policies. For a test, multiply the selected policy’s entry count by the number of test policies. Include the base, each separate policy and the combined policy if present. Add each requested change once, including updates and work center changes.
- The POST requests to `/api/simulation/run`, `/api/simulation/check`, `/api/simulation/{id}/test` and `/api/simulation/{id}/test/check` accept up to 16 MB (16,777,216 bytes). A larger body gets HTTP 413.
- The service stores each finished case in one transaction. Readers see results only after the run completes. A failure of the first policy ends the run and removes all results. A later policy can fail in one condition while the other cases keep their results.
- The limit of `replans_total` is 200,800,000. It includes the warm-up and all trials of every case. `replans_total` has the schedules of all extra days, with and without an MRP run. If a trial ends earlier, `replans_done` also counts the schedules that it did not need. So the quotient never falls, and it reaches 1 only with the last trial.
- A test needs at least one change. Count the base, each change and the combined policy for two or more changes against the limit of 1,000 cases across all conditions. Each policy allows 20 work centers with extra hours.
- `POST /api/simulation/{id}/test` tests one or more changes of single items or work centers, with the settings of a completed run. `/test/check` accepts up to 16 MiB and gives the estimated time first, and `GET /api/simulation/{id}/test` has the effect of each change.
- `vendor_choice` of a policy prefers the cheapest, the fastest or the most reliable vendor of each item. The events `vendor_performance` and `vendor_outages` give each vendor its own late orders and outages.
- `extra_hours` of a policy lets the stations of a work center work longer after their last shift of each day. The factory, the scheduler, MRP and the open hours of the results use the longer days. The stored shifts never change, and the results have no price of these hours. Send `[{"work_center": "D10-W7", "site": "D10-SITE", "hours": "2"}]`.
- If an event of `event_variants` has several variants, each policy runs with each of them. The detail has one condition for each combination.
- `policies[].from_default` in the detail and in the check has the settings that the user left out and whose default depends on another setting, for example `release_days`. Leave them out of a copy too, so that they follow the other setting again.
- `short_production` in the detail is false for a run from before the setting `allow_short_production`. Such a run made its orders wait for lost units. To start the same run again, set `allow_short_production` to `false` in each policy.
- `release` in the detail is false for a run from before the settings `schedule_days`, `release_days` and `released_work_dates`. Such a run made a schedule only with each MRP run, and a job was real at its start. To start the same run again, set `schedule_days` to the value of `replan_days` and `release_days` to 0.
- `remaining_seconds` estimates the rest of the calculation. It is null until as many trials ended as the run has threads. If the run has fewer trials than threads, all of them must end.
- `heartbeat_at` changes about every two seconds. If it is much older, the service of the run stopped. The next start of the service or of a simulation marks such a run as `failed`. A cancel ends it at once.

When the status is `completed`, `policies[].results` has the report of the policy for each of the `conditions` and the comparison with the first policy.
`results[].extra_days` has the mean and the highest number of extra days and of open lines. It is null for a run from before the extra days.
A result can have the status `failed` with a message. The other results of the run stay valid. If the first policy fails, the complete run fails.
Read single trials and the cost of each item with the [table read](#read-one-table). The parameter `run` is required here.

```bash
curl -fsS "$api/simulation/$run_id" |
  jq '.policies[] | {name, results: [.results[] | {condition_number, missed: .values.missed_lines, stock: .values.stock_value_avg}]}'
curl -fsS "$api/simulation/table/sim_result?run=$run_id&sort=policy_number,trial" | jq '.total'
curl -fsS "$api/simulation/table/sim_item_cost?run=$run_id&sort=-cost_difference&limit=5" | jq '.rows'
curl -fsS "$api/simulation/table/sim_late_reason?run=$run_id&policy_number=1&sort=-late_days&limit=10" | jq '.rows'
curl -fsS "$api/simulation/table/sim_late_line?run=$run_id&policy_number=1&sort=-late_days&limit=1" | jq '.rows'
```

- `sim_late_reason` has the late days of the sales lines by reason, and by item, vendor or work center. The sum of a policy is the sum of all its late days, over all trials.
- `sim_late_line` has the worst trial of each late line with the steps from the first order to the sale.
- Both show only the last thing that blocked. After its correction another one can appear. They are empty for a run from before migration 0031, and this does not mean that no line was late.

Find the items and the work centers that need a check:

```bash
curl -fsS "$api/simulation/$run_id/item-check?policy=1&limit=10" | jq '.rows[] | {item, main_problem, late_days: .values.late_days}'
curl -fsS "$api/simulation/$run_id/center-check?policy=1" | jq '.work_centers'
curl -fsS -X PUT --json '{"holding_cost_pct":"20"}' "$api/setting/holding-cost"
```

Each row has `proposals` with one change for each problem, or the reason why there is none. Send `change` unchanged in `items` of a test. `search` finds item numbers, and `sort=item` or `sort=-item` sorts by them.
The holding cost is a percent of the stock value for one year. The default of 20 is only a placeholder. A run can replace it with `holding_cost_pct` in its settings.

#### Simulate your own orders and stock

A data set has orders and stock that exist only for simulations. It never changes the live tables, and MRP does not see it.
Upload CSV files with the numbers of your items, sites, customers and vendors. The examples in [examples/data-set](examples/data-set/) fit the [small demo](examples/demo.json). Copy them and replace the rows:

`sales.csv` has one row per order line. Optional columns include `requested_at` and `firmed_at`.

```csv
sales_order,line_number,customer,site_location,item,ordered_quantity,fulfilled_quantity,promised_at,status
SO-1001,1,DEMO-C,DC,PUMP,12,4,2026-01-20,open
SO-1002,1,DEMO-C,DC,PUMP,5,0,2026-02-03,open
SO-0990,1,DEMO-C,DC,PUMP,8,3,2025-12-15,cancelled
```

`forecasts.csv`, one line for each date:

```csv
item,site_location,bucket_date,quantity
PUMP,DC,2026-02-02,10
PUMP,DC,2026-02-09,10
```

`purchases.csv`, one line for each order line:

```csv
purchase_order,line_number,vendor,site_location,item,ordered_quantity,received_quantity,promised_at
PO-77,1,DEMO-V,PLANT,BEARING,500,200,2026-01-12
PO-77,2,DEMO-V,PLANT,SHAFT,40,0,2026-01-15
```

`stock.csv`, one line for each item and site:

```csv
item,site_location,quantity,status
PUMP,DC,3,active
SHAFT,PLANT,25,active
SHAFT,PLANT,2,inspection
```

`transfers.csv`, one line for each order line:

```csv
transfer_order,line_number,src_site_location,dst_site_location,item,quantity,fulfilled_quantity,received_quantity,dispatch_at,delivery_at
TO-31,1,PLANT,DC,PUMP,6,6,0,2026-01-02,2026-01-06
TO-32,1,PLANT,DC,PUMP,4,0,0,2026-01-12,2026-01-14
```

`work_orders.csv`, one line for each order:

```csv
work_order,site_location,item,quantity,built_quantity,scrapped_quantity,planned_start_at,required_completion_at
WO-501,PLANT,PUMP,20,8,1,2026-01-02,2026-01-09
WO-502,PLANT,ROTOR,30,0,0,2026-01-07,2026-01-12
```

```bash
cd examples/data-set
jq -n --arg name "ERP export 5 January" --rawfile sales sales.csv --rawfile forecasts forecasts.csv \
  --rawfile purchases purchases.csv --rawfile stock stock.csv \
  --rawfile transfers transfers.csv --rawfile work_orders work_orders.csv \
  '{$name, csv: {$sales, $forecasts, $purchases, $stock, $transfers, $work_orders}}' |
  curl -sS -H 'Content-Type: application/json' -d @- http://127.0.0.1:7820/api/simulation/data-set | jq
```

- You can leave out a file. The order of the columns is free. Use UTF-8, a comma between the columns, a point in decimal numbers and dates such as 2026-02-03.
- Optional columns: `uom` in each file, `fulfilled_quantity` and `status` in sales, `fulfilled_quantity`, `received_quantity` and `status` in transfers, `built_quantity`, `scrapped_quantity`, `planned_start_at` and `status` in work orders, `scenario` in forecasts, `received_quantity`, `requested_at` and `status` in purchases, and `status` in stock. Without `uom`, the quantity is in the stock unit of the item.
- The status of an order line is `draft`, `open`, `closed` or `cancelled`. The status of stock is `active`, `inspection` or `defective`. An empty status means `open` or `active`. Only open lines and active stock change a plan.
- The received units of a purchase or a transfer and the built units of a work order are a part of the stock file.
- In a transfer, `fulfilled_quantity` has all units that left the origin, also those that arrived. The item needs a transfer source between the two sites.
- A work order gets the operations and the parts from the BOM of the make source at the start of each simulation. The built units are finished, and their parts are used. All other units start again at the first operation, so the parts that they took must be in the stock file. To give the progress of each operation, use `rows`.
- `quantity` has the good units. The simulation adds the units for the yield of the item, as MRP does. A loss makes the order smaller only if it is larger than the expected loss.
- In place of `csv`, the field `rows` takes the rows in the form of `POST /api/import`: `sales_order`, `sales_order_line`, `demand_forecast`, `purchase_order`, `purchase_order_line`, the releases of both order types, `transfer_order`, `transfer_order_line`, `work_order`, `work_order_operation`, `work_order_operation_line` and `inventory`. The number of an operation is the one of its work order with its line number, for example `W-7-10`. You can omit the type, the status, the subsidiary, the demand pool, the number of a line and the unit.
- The service stores all rows or none. The answer 422 names the file, the line, the field and the value of each error. Equal errors are one entry with their count.
- Start a simulation with `"orders_from": "data_set", "orders_data_set": {"id": "..."}`. If the set has stock, the run uses it too. Otherwise the stock is generated. `stock_from` and `stock_data_set` choose another stock.
- With the orders and the stock of a set, or with live stock, an omitted `warm_up_days` is 0.
- `GET /api/simulation/data-set` lists the sets. `POST /api/simulation/data-set/delete` with `{"ids": [...]}` deletes them. The simulations keep their results, but a copy of them needs another set.
- A clear of orders or items keeps the sets. A set has only numbers, so it fits again after an import of the same catalog. A clear of everything deletes them.

#### Cancel and delete simulations

```bash
curl -fsS -X POST "$api/simulation/$run_id/cancel" | jq
curl -fsS --json "{\"ids\":[\"$run_id\"]}" "$api/simulation/delete" | jq
```

- The cancel answers with HTTP 202. The run always ends as `canceled` after that. This takes a few seconds, because each thread completes its present plan first.
- A cancel can pass a case write. The run finishes at most that write before removing its results. If the run already ended, the answer is HTTP 409.
- The run can belong to another process, for example the command `wamn-sim`. If this process is dead, the answer already has the status `canceled`.
- A completed, failed or canceled run gives HTTP 409 with its status.
- The delete accepts up to 100 different IDs of completed, failed and canceled runs. It deletes all of them with their results, or none.
- Unknown IDs give HTTP 404 and running simulations give HTTP 409. `run_ids` names them.

#### Read metrics for charts

A metric is one value that a chart can show, for example the stock value or the missed lines.
The first call lists the metrics that the run can answer, with their dimensions and statistics. The other calls read values.

```bash
curl -fsS "$api/simulation/metric?run=$run_id" | jq '.metrics[] | {key,unit,better,date_basis,dimensions}'
curl -fsS "$api/simulation/$run_id/metric?metric=stock_value&by=day,policy&stat=mean,p10,p90" | jq '.rows[:4]'
curl -fsS "$api/simulation/$run_id/metric?metric=stock_value,missed_lines&by=policy,trial" | jq '.rows'
curl -fsS "$api/simulation/$run_id/metric?metric=lines_due&by=item,late_class&policy=1&stat=mean,sum" | jq '.rows[:4]'
curl -fsS "$api/simulation/$run_id/metric?metric=job_cost_difference&by=week,site&policy=1&stat=mean,p25,p75" | jq '.rows[:4]'
curl -fsS "$api/simulation/$run_id/metric?metric=item_stock_quantity,item_stock_value&by=item,day&policy=1&day_to=2026-05-31&limit=4" | jq '.rows'
curl -fsS "$api/simulation/$run_id/metric?metric=load_pct,efficiency_pct&by=week,work_center&policy=1&stat=mean,p10,p90" | jq '.rows[:4]'
curl -fsS "$api/simulation/$run_id/metric?metric=missed_lines&by=item&policy=2&base_policy=1&sort=-difference.missed_lines.mean" | jq '.rows[:4]'
curl -fsS "$api/simulation/$run_id/metric?metric=value_on_time_pct,late_value_days&by=policy&stat=mean,mean_low,mean_high,distance_to_best" | jq '{rows,best}'
curl -fsS "$api/simulation/$run_id/metric/distribution?metric=stock_value&count_by=day&by=policy" | jq '{classes,rows}'
curl -fsS "$api/simulation/$run_id/metric/distribution?metric=days_past_need&count_by=line&policy=2&base_policy=1&form=differences" | jq '{classes,rows}'
```

Add `units=true` to the list to see all measures. Each unit lists its filters, dimensions, statistics and choices for `count_by`.
Add `run` to check which facts the run saved. The first unit is the default.
A read accepts one `unit` for all metrics or one per metric in the same order. Use `default` to keep one default in a list.
In a distribution, `unit` sets the horizontal scale and `count_by` says what to count.

```bash
curl -fsS "$api/simulation/metric?run=$run_id&units=true" | jq '.metrics[] | {key,default_unit,units}'
curl -fsS "$api/simulation/$run_id/metric?metric=lines_due,lines_late&unit=default,orders_pct&by=policy,week"
curl -fsS "$api/simulation/$run_id/metric/distribution?metric=vendor_late&unit=deliveries_pct&count_by=trial&by=policy"
```

Use `by=policy,month` for calendar months. Use the first day of the month for `month`, `month_from` and `month_to`. Both limits are inclusive.
For example, `month=2026-03-01` selects all of March. A week starts on Monday. Grouping by both week and month splits the week at the month boundary using daily facts. Weekly totals cannot give months.
Extended date members have `partial` when the run or the filters leave out days. A read keeps these periods.
Stock and overdue lines use elapsed seconds in the planning timezone. Percentages use the sums of both parts.

For `load_pct`, divide setup and production hours by open hours, also without a date.
A late class filter can give zero percent when lines were due but none matched.
A complete purchase recording gives zero factory deliveries even without vendors.
To compare quantities with `distance_to_best`, select policies with the same saved base unit.
On older runs, `stock_value` and `item_stock_value` can both show the value of a recorded item by week.

For a distribution, choose any dimension of a unit with trial data. For example, use `metric=lines_late&count_by=line&by=policy,customer` to count zeros and ones per customer.
Use `metric=stock_value&count_by=item&policy=1` to count items by their average stock value across sites.
You can pair `work_center` with `day`, `week` or `month` in `count_by`.
Use at most six dimensions in `by` and seven in all. Keep the counted dimensions out of `by`. Count `trial` alone.
Count policies within one condition and conditions within one policy. A counted dimension cannot be a fixed base.

Hidden trials help set automatic class limits. Only selected trials contribute order and supply groups to the answer.
Each day has one vote in a distribution of overdue percentages. Distinct line counts by late reason keep partial periods.

The extended list includes `shipped_goods`, `items_without_stock`, `open_hours`, `free_hours`, `waiting_hours`, `vendor_deliveries` and `vendor_late`.
Use `day`, `week` or `month` for free hours, waiting hours and stops in open hours.
Choose `hours`, `open_pct` or `cost`. For waiting hours, `average_queue` divides the sum of waits by open station hours.
An older run can still show whole recorded weeks.

Use `metric=late_reasons&unit=days_pct&by=policy,reason,month` for the share of late days by reason.
The base keeps all booked days, even with a filter such as `reason=stop`.
Choose `days` for booked days or `lines` for distinct affected lines.
Each sales line belongs to its first counted need date. Open lines count too.

Use `metric=item_orders&unit=average_size&by=policy,item,order_type` for the original quantity per order.
Choose `orders` or `quantity` for totals. Quantities and average sizes need a common base unit per group.
Use `setup_hours` or `setup_cost` for setup on the day each operation starts.
Order types are `make`, `buy` and `transfer`. You can also group or filter by site, item type and calendar period.

Use `metric=plan_changes&unit=planned_pct&by=policy,item,month` for changes as a percent of the previous plan.
A zero quantity keeps the saved base unit of the item.
Each new plan compares receipts over the next 28 days that the previous plan could see.
Use `quantity` for the sum of absolute changes. A change can exceed 100 percent.

Use `metric=item_supply_cost&unit=actual_per_unit&by=policy,item,trial` for the carried cost per good unit.
Choose `value`, `estimate_pct` or `per_unit` with `item_supply_standard_cost`, `item_supply_cost` or `item_supply_cost_difference`.
The estimate also offers `quantity`. Supply cost uses estimated part prices. Use `actual_value` or `actual_per_unit` to include actual part costs.
A job with zero good units still adds its costs. A unit price with no units is null.
Group by item, site, item type, order type or calendar period. Quantities and unit prices require a common base unit.
For `cause_source_received`, use `estimate_pct` to divide the source difference by the estimated value of purchases and transfers received.
A distribution by policy or condition includes supply groups from the selected trials. Hidden trials can still set automatic class limits.
Trial statistics such as `p90` have a limit of 500,000 rows before pagination.
For a whole run, select `unit=value` to get trial statistics. Omit the unit and all new options to keep the original pooled answers.

Use `metric=reduced_orders&unit=orders_pct&by=policy,week` for first reductions as a share of eligible orders.
Each job or transfer open on any selected day counts once, including an opening order.
Purchases are excluded. Without eligible orders the share is null.
A midnight reduction belongs to the previous day unless that would put it before placement.
The share needs both order recordings in the same completed case.
When a distribution counts policies or conditions, a missing order count in a selected group is zero.
The original total of reduced orders stays available on runs that saved it.

For purchases, use the order date for orders and the arrival date for value and price difference.
Use the first promised receipt date for deliveries, on time and late counts, shares and delays.
For example, `metric=vendor_average_days_late&unit=highest_days&by=policy,vendor,month` gives the longest delay.
A missing delivery counts until the first day after the counted days. Without late deliveries the maximum is null.
With a complete purchase recording and no vendors, each factory period has zero orders. Percentages and average delays are null.
Vendor stock and sold items have no dates.

Use `site` and any calendar period for the five job cost differences, `scrapped_value` and `loss_value`.
Choose `value` or `estimate_pct`. Divide by the estimated good output of the same group.
Count lost parts and work when the operation ends, even on an open job. Count a job without good output when it ends.
Undated factory totals keep the stored rounding. A sum of rounded daily values can differ slightly.
An order with two late lines counts once in the same group. A missing class has a zero share if that side has a positive base. A percentage with a zero base is null.
The response gives the selected `unit_key`, `unit_text`, `digits`, `percent` and `aggregation`. Display digits do not round the answer.

Use `metric=open_late_lines&unit=quantity_pct&by=policy,customer,month` for the share of units still overdue.
Choose `lines`, `quantity`, `value` or `orders`. Add `_pct` for a share of all releases due through each day.
A date filter keeps earlier due releases in this calculation.
Count each open line and order once at day end. Only the open releases contribute units and estimated value.
Over a period, weight each day by its elapsed seconds. For a share, weight both amounts before division.
In a distribution of `lines_pct`, each counted period has one vote.
If the run has releases but no factory days, omitting the unit still selects `lines`.

Use `metric=shipped_goods&unit=lines&by=policy,item,week` for distinct lines shipped each week.
The other units are `quantity` and `value`. A shipment at midnight belongs to the new day.
Sum shipment values within each site and day. Round each subtotal to six decimal places before adding them.
A sale due in the warm-up can ship in the counted days. A shipment in extra days leaves all counted results unchanged.
Both measures support customer, item, site, order, line and all calendar periods.
Without saved releases, use the original factory counts and site shipment values where available.

For `stock_value`, combine any of `item`, `site` and `item_type` in `by`, or leave out all three.
Choose `quantity`, `value`, `stock_pct` or `days_of_supply`. For example, use `metric=stock_value&unit=days_of_supply&by=site,item_type&item_type=assembly`.
The other types are `finished` and `purchased`. The filter `base_unit` takes a saved unit ID.
Days of supply divides average stock by daily demand from all pools. Zero demand gives null.
When a group mixes base units, both amounts use estimated costs.
Each row gives `coverage_basis` by measure. It is `quantity` for one base unit and `value` for mixed units.
Only an answer that uses value throughout has the label Days of supply at estimated cost.
For stock totals, add the unit seconds before dividing by elapsed seconds.

For a quantity, all items in a group must have the same saved base unit ID. This includes sales lines and both sides of a quantity share.
A distribution uses one unit across its axis. Different IDs give `mixed_units`. Missing IDs across items give `unknown_base_unit`.
Extended answers give `base_unit` when known or `base_units` by measure when units differ.
An older run can still show a single item with an unknown unit. The service never checks the current catalog for historical units.

Use `cost` for hours and `lost_cost` for the cost of actual run time less standard run time.
Each center uses its saved labor and overhead rate. Extra shifts add open time at the same rate.
Check the unit list for unavailable recordings and the cases they affect.

- `metric` takes up to four metrics and `by` up to seven dimensions. With `trial` in `by`, each row has the single value of its trial.
- Every statistic comes from the values of the trials. The service never calculates a percentile from other percentiles.
- `base_policy` and `base_condition` compare each row with another policy or condition. The row then also has `base`, `difference` and `percent`. `difference=by_trial` first compares the same trial of both sides, and this is the default. `difference=of_statistics` compares the two statistics.
- `mean_low` and `mean_high` are the ends of the 95 percent range of the mean. They say how exact the mean is, and not where a single trial lies. They are null below 5 trials with a value.
- `distance_to_best` is the distance of the mean to the best mean of the selected policies in the same condition. `best` in the answer has the best policy of each condition and the largest distance of each policy. If a policy has no mean in one condition, its largest distance is null. For the three metrics of the days late (`average_days_late`, `max_days_late` and `average_days_late_all`), the distance counts a trial with all lines on time as 0 days. So a policy that is always on time is the best one, but its `mean` stays null.
- These three statistics need rows only by `policy` and `condition`. In a ranking of many items, some differences look real by chance.
- `value_on_time_pct`, `late_value_days` and `not_shipped_value` use the value of each sales line: its quantity at estimated cost. `late_value_days` is the value times the days late. For a line that did not ship, this is a minimum, so show `not_shipped_value` next to it. A line without an estimated cost is not in these values, and `without_cost` has the number of such lines.
- Use `date_basis` to find which local date each metric uses.
- The stock value and the costs of completed jobs can also have the dimension `site`. A job counts completely on the day of its end.
- Two work centers can share a station, so `stop_hours` and `stop_open_hours` of several work centers have no sum. Then `work_center` must be in `by`. The list names such dimensions in `single_value`.
- Before sorting ordinary metric pages without a base, the service counts the selected source values in each table. The limits are 400,000 for days, 300,000 for site days, 4,000,000 for sales lines and 40,000,000 for vendors, work centers without dates, item costs and old weekly stock. Count each selected trial, except that pooled item costs already combine all trials. The separate read limits are 40,000,000 plan entries and 8,000,000 active supplies. Daily item and work center pages keep the row limit below.
- Monthly sales counts keep trials with zero matches. An empty month counts each selected late class with zero lines. Distinct order counts keep incomplete weeks and months.
- The limit of 4,000,000 sales line values includes calendar groups filled with zeros. Count each trial separately. Automatic limits also count hidden cases.
- Automatic distribution classes use the same source limits and allow 40,000,000 daily item or work center values. Count all successful cases and trials, including hidden ones. Fixed classes and limits supplied by the caller need no such count. Above a source limit the error is `too_many_rows`. A smaller page still needs the same calculation.
- New groupings, comparisons and daily item or work center reads have a limit of 500,000 rows before pagination. A larger request gets the error `too_many_rows`.
- If the stored values cannot answer a combination, the answer is HTTP 422. It lists all faults and the possible choices.
- With several conditions, for example several variants of an event, select one `condition` or put it into `by`. A run without them has only number 1 with the name `stored data`.
- `failed` lists the selected policies and conditions without results. A missing row of a count means 0 only for the others.
- A run that is not completed gives HTTP 409. Runs from before migration 0017 answer only by policy, condition, trial and work center, and the costs of supplied units also by item and site.
- `item_stock_quantity` and `item_stock_value` have the stock of every item at every site by day, week and month, also of parts without sales. Without the unit option, select one `item` or put it into `by`. Only usable stock counts. Stock in inspection, defective, held or expired stock and stock at a location that is not nettable are not in it, as in `stock_value`. Runs from before migration 0024 have only the items with the highest sales, and only by week.
- `load_pct`, `efficiency_pct`, `setup_hours`, `run_hours`, `standard_hours` and `stop_hours` have the dimensions day, week, month and `work_center`. Without `work_center`, they are those of all work centers together. A percent of a week or of several work centers comes from the sums of the hours.
- `efficiency_pct` is the planned run time in percent of the real one. It is 100 if the run has no random run times. `load_pct` is null on a day without open hours, and `efficiency_pct` without run hours. Runs from before migration 0024 have no days for these metrics and no efficiency.
- For every chart limit, count the smaller of the case total and the number of threads plus three. Two cases can wait in the queue while one is written. Without a thread setting, use the processor count. The library function `run` keeps and counts every case.
- The complete report, including the command line and the results of a test of changes, accepts up to 500,000 stored trial rows. Above that, the API returns HTTP 422 with `too_many_rows`. Read `sim_result` in pages or select metrics.
- The memory limit is 40,000,000 daily values. Count (items at sites + work centers) * counted days * cases * trials. Above the limit, the check gives the error `too_many_values`, and the run cannot start.
- The old setting `stock_items` has no effect. A start still accepts it.
- In the original pooled reads, `item_supply_cost`, `item_supply_standard_cost` and `item_supply_cost_difference` have the mean cost of every item for the whole run. A base needs `difference=of_statistics` for them.
- You can delete sales orders after a run. The run keeps their numbers. Only a run from before migration 0026 shows the ID, if its order was already deleted at the migration.
- `stop_hours` counts the elapsed time of the repairs. `stop_open_hours` has only the part in the open hours of the stations. Daily station details also support calendar periods. A run from before migration 0029 has no value for it.
- `average_days_late` leaves out the lines that did not ship. To compare policies, use `average_days_late_all`. It counts them with their age at the end of the run.
- `metric/distribution` answers how often a value is high or low, for example on how many days the stock was above a limit. `count_by` is the counted unit, for example `day`, `line` or `trial`. The list has the possible units of each metric.
- Each trial has the percent of its units in each class. Then come the mean, p10 and p90 of these percents over the trials. For a time average, each counted period has the weight of its elapsed seconds. For sums, `left_out_weeks` and `left_out_months` count incomplete periods left out of the distribution. Only extended answers have `left_out_months`.
- Without `limits`, the service chooses round class limits from all policies and conditions, so they do not move if you hide a policy. Send `limits` of an answer again to get the same classes. `target` gives the percent of the units above and below a number.
- With a base, `form=shares` compares the percent of each class. `form=differences` puts the difference of each unit to the same unit of the base into classes.
- `scrapped_value` and `reduced_orders` answer only by policy, condition and trial. A run from before migration 0021 has no value for them, and this does not mean zero.

### Change the forecast

Export the baseline forecast for the demo site.
Increase the first quantity by one unit, upload the file and run MRP again.
The upload reports one update. Use this awk command only with the simple fields in this demo.

```bash
curl -fsS "$api/demand-forecast.csv?site=D10-SITE&scenario=baseline" > target/forecast.csv
awk -F, -v OFS=, 'NR == 2 { $4 += 1 } { print }' target/forecast.csv > target/edited.csv
curl -fsS -H 'Content-Type: text/csv' --data-binary @target/edited.csv "$api/demand-forecast.csv" | jq
curl -fsS --json "$run" "$api/mrp/run" | jq '{run_id,status,counts}'
```

### Try the small demo

Stop the service with Ctrl+C. Repeat [Start the service](#start-the-service) in a new shell for a fresh database, or [reset everything](#clear-and-start-again).
In the second terminal, import [examples/demo.json](examples/demo.json) and use the snapshot date 2026-01-05.
MRP publishes six planned orders. The small demo has no scheduling resources.
The last call returns HTTP 422 with `invalid_data` because a work center lacks a resource or group.

```bash
api=http://127.0.0.1:7820/api
curl -fsS --json @examples/demo.json "$api/import" | jq '.item'
run='{"snapshot_at":"2026-01-05T08:00:00Z","horizon_days":400}'
curl -fsS --json "$run" "$api/mrp/run" | jq
curl -sS --json "$run" "$api/scheduling/run" | jq
```

### Rebuild the OpenAPI document

`GET /api/openapi.json` serves [docs/openapi.json](docs/openapi.json).
Stop the service with Ctrl+C. In that shell, use the migrated database in `DATABASE_URL` to rebuild the file.
Restart the service to serve the new file.

```bash
cargo run -p wamn-planning-api --example make_openapi
```

## Architecture

[wamn-planning-api](crates/wamn-planning-api/) serves the [Planning API](#planning-api) and calls the MRP and scheduling libraries.
[cost-core](crates/cost-core/) calculates the standard cost in memory. `wamn-mrp` reads its inputs and stores the result.

### MRP stages and crates

1. Extract. [wamn-mrp](crates/wamn-mrp/) reads PostgreSQL in one `REPEATABLE READ READ ONLY`
   transaction. It builds an immutable `PlanningSnapshot` and captures the firming counter.
2. Plan. [mrp-core](crates/mrp-core/) runs `plan(&PlanningSnapshot) -> Result<PlanningResult, PlanError>` in memory. It uses sequential identifiers within each run and needs no database, clock, network or asynchronous runtime.
3. Persist. `wamn-mrp` assigns database identifiers (UUIDs), writes the result under `mrp_run` and
   coordinates publication. The same crate owns the command, firming and conversion.

In production, only [`wamn_mrp::run()`](crates/wamn-mrp/src/run.rs) can write and publish a plan. The `test-util` feature exposes individual stages and run handles for tests and benchmarks.
The public function `persist::load_run` only reads results.

The sourcing graph links each planned item to the components and origin sites of all active sources
that touch the calculation period. A cycle fails the run even when the sources never share a day.
The planner visits parents before children to calculate demand. Changing the input row order leaves the plan unchanged.
A separate dependency graph follows actual assignments, including old jobs. It carries delays back to customers without repeating supply selection.

### Scheduling stages and crates

[wamn-sched](crates/wamn-sched/) reads a snapshot in one read-only transaction.
[sched-core](crates/sched-core/) schedules the operations, explains a finite schedule and verifies the result.
`wamn-sched` saves the result and ejected orders together.
See the [adaptation notes](docs/wamn-adaptation.md#schedule-publication) for work order dates and shift segments.

### Simulation crates

[wamn-sim](crates/wamn-sim/) reads the start data in one read-only transaction, controls the run and stores the results.
[sim-core](crates/sim-core/) runs the factory in memory. It calls `mrp-core`, `sched-core` and `cost-core`.

### Database migrations

- [0001](migrations/0001_wamn_base_standin.sql) creates the base catalog stand-ins and lookup rows for MRP. It also creates `lot`, `lot_status`, `shift_calendar`, `shift_calendar_window`, `shift_calendar_exception`, `work_center_shift_calendar` and `system_setting`.
- [0002](migrations/0002_wamn_mrp.sql) creates the MRP tables and protects the output of finished runs.
- [0003](migrations/0003_sched_base_standin.sql) adds the base catalog stand-ins for employees, equipment and production executions.
- [0004](migrations/0004_wamn_sched.sql) creates the scheduling tables for resources, runs and results. It protects the output of finished runs.
- [0005](migrations/0005_combine_days.sql) adds `combine_days` to `item_planning_policy`. The default is one day.
- [0006](migrations/0006_plan_capacity.sql) adds capacity settings, the run switch, daily load tables and the `capacity_delay` message.
- [0007](migrations/0007_capacity_buffer.sql) adds `capacity_buffer_days` and `max_plan_rows` to `system_setting`.
- [0008](migrations/0008_max_days_early.sql) adds `max_days_early` to `sched_run`.
- [0009](migrations/0009_material_scope.sql) adds `material_scope` to `sched_run`.
- [0010](migrations/0010_sched_transfer.sql) creates `sched_transfer` and adds `sched_transfer_id` to `sched_exception_message`.
* Migration 0011 adds `start_qty` to work orders and to planned and firm planned orders.
  It rewrites all stored planned orders once, so it can take minutes on a database with millions of them.
- [0012](migrations/0012_combine_days_setting.sql) adds `combine_days` to `system_setting` and `mrp_run`.
- [0013](migrations/0013_cost.sql) adds `item.unit_cost`, the hourly rates of work centers, `item_source.standard_lot_qty` and the table `item_standard_cost`.
- [0014](migrations/0014_simulation.sql) creates `sim_run`, `sim_result` and `sim_item_cost` for the factory simulation.
- [0015](migrations/0015_simulation_warnings.sql) adds `warnings` to `sim_run`.
- [0016](migrations/0016_simulation_cancel.sql) adds the state `canceled` and `cancel_requested_at` to `sim_run`.
- [0017](migrations/0017_simulation_charts.sql) creates `sim_daily`, `sim_site_daily`, `sim_line_result` and `sim_item_stock` with the values for charts. It adds `condition_number` and `condition_name` to `sim_result` and `sim_item_cost`, adds the nullable `extra_days` to `sim_result` and refuses later changes of finished simulations and their results.
- [0018](migrations/0018_simulation_cases.sql) creates `sim_case` and adds the start of the calculation, its speed and the checksums of the start data to `sim_run`.
- [0019](migrations/0019_sched_explanation.sql) creates `sched_start_reason`, `sched_gap`, `sched_center_day`, `sched_sale`, `sched_holder` and `sched_holder_sale` with the explanation of a finite schedule. It adds `explained` and five numbers of holders to `sched_run`.
- [0020](migrations/0020_whole_units.sql) adds `whole_units` to `unit_of_measure_type` and the function `open_need`, which rounds the open need of a job.
- [0021](migrations/0021_scrap.sql) adds `scrapped_quantity` to work orders and their operations and `scrapped_value` and `reduced_orders` to `sim_result`.
- [0022](migrations/0022_saved_stopped.sql) adds `saved_stopped` to `sched_run`.
- [0023](migrations/0023_simulation_order_numbers.sql) adds the numbers of generated sales orders to `sim_line_result`.
- [0024](migrations/0024_simulation_days.sql) creates `sim_item_daily` with the stock of every item at every site for each counted day of a simulation. New runs write it in place of the weekly `sim_item_stock`. It also creates `sim_center_daily` with the seconds of every work center for each counted day.
- [0025](migrations/0025_clear_order_indexes.sql) adds indexes for the foreign keys to orders, operations and receipts, so that a deletion does not read complete tables.
- [0026](migrations/0026_simulation_live_order_numbers.sql) fills the numbers of the sales orders of stored simulations. A run now stores these numbers for each order.
- [0027](migrations/0027_firm_order_first_dates.sql) added two dates that are no longer used.
- [0028](migrations/0028_simulation_data_set.sql) creates `sim_data_set` for uploaded orders and stock of simulations.
- [0029](migrations/0029_simulation_stop_open_hours.sql) adds the nullable `stop_open_hours` to `sim_result`.
- [0030](migrations/0030_vendors.sql) adds a price and four values of the reliability to `item_source`, and creates `vendor_performance` with the same four values for each vendor. It creates `sim_vendor_result` with the purchases of a simulation by vendor.
- [0031](migrations/0031_simulation_late_days.sql) creates `sim_late_reason` with the late days of a simulation by reason and `sim_late_line` with the steps of each late sales line in its worst trial.
- [0032](migrations/0032_simulation_item_check.sql) adds `holding_cost_pct` to `system_setting` and creates `sim_item_check` and `sim_center_week` with the values of items and work centers to check.
- [0033](migrations/0033_simulation_held_hours.sql) adds the nullable `held_seconds`, `gap_seconds` and `late_days_behind` to `sim_center_week`.
- [0034](migrations/0034_simulation_proposal_values.sql) adds the average daily demand, the late days and the days late of deliveries at 90 percent to `sim_item_check`. They are null for an older run.
- [0035](migrations/0035_scheduled_means_firm.sql) adds MRP dates, the firm window, tolerance, capacity periods and the grouping anchor.
- [0037](migrations/0037_simulation_cases.sql) removes the results of failed and canceled simulations.
- [0038](migrations/0038_simulation_metric_facts.sql) saves historical units, types, demand, rates, shared stops and recording keys.
- [0040](migrations/0040_simulation_center_details.sql) saves daily gaps, waits and stops in open time.
- [0041](migrations/0041_simulation_purchase_cost_days.sql) saves daily purchases, job differences and losses.
- [0046](migrations/0046_sales_date.sql) adds the sales date choice to the system and each MRP run.
* Migration 0047 stores routes with losses in `mrp_run_operation`. MRP saves each input line of a planned job once per run in `mrp_run_component`, including phantom lines and lines with 100 percent yield. Firming uses the saved operation and ratio. If any part lacks a saved row, run MRP again before firming. A firm order keeps `mrp_firm_operation` and its own `mrp_firm_planned_order_line` rows. Keep the operation order, both yields, the switch and the exact line ratio through conversion. Use these copies even after a BOM edit.

* [0048](migrations/0048_firm_sales.sql) adds `firmed_at` to sales lines and releases.

Migration 0002 requires planning records to reference sites, including both ends of a transfer.
`item_source.priority` defaults to 1 and must be at least 1. Several sources can share a priority.
The frozen fields on planned orders and firm planned orders must match the order type.
Purchases need a vendor, work orders need a manufacturing revision and transfers need a distinct origin site.
A run cannot switch between simulation and authoritative mode.
A finished MRP run cannot reopen. A published MRP run can only become `superseded`.

Each run stores one `mrp_supply` row for each supply that a requirement, peg or message names.
A transfer line can supply two legs. Each leg has its own row.
Free stock uses the item, site and demand pool. Each expiring lot also has a `lot_id`.
Its soft pegs and `expiring_stock` message share one supply row. A hard stock peg identifies one inventory row.
A message can refer to a requirement or a supply in the run. With neither link, `show` displays `item_site_pool`.
For a transfer, it displays `transfer_in_transit` or `transfer_awaiting_dispatch` and the line ID.
For a lot, `show` prints the lot ID beside `inventory` and in the message target.
For the same date, item and site, it lists `expiring_stock` after `review_displaced_receipt` and before `shortage`.

When a statement inserts MRP output, the guard locks each run once in ascending ID order.
Row guards protect updates and deletes.
If an insert names a missing run, PostgreSQL reports `23503` at the end of the statement.
If the run exists and its status differs from `running`, the insert guard reports `MR001`.
PostgreSQL rejects deletion of a referenced run immediately.

### Run control

A dedicated PostgreSQL session holds an advisory lock that admits only one authoritative run. During that run, a second authoritative request fails.
Admission assigns an increasing sequence number. Simulations can run concurrently with admission number zero. A successful simulation ends with `completed`.

Publication locks `mrp_planning_control`. The candidate needs both
`admission_seq > published_admission_seq` and `base_firming_seq = last_firming_seq`.
If a call to firm, unfirm or convert changes an order, it increments `last_firming_seq`. If either condition
fails, only the authoritative candidate becomes `stale`.
Otherwise one transaction publishes the candidate, changes the current pointer and marks the previous plan `superseded`.

Day 0 is the local planning date at `snapshot_at`. MRP and scheduling read `system_setting.timezone`, initially `UTC`. Conversion maps dates to local midnight. Each `sched_run` records the zone it used in `planning_timezone`.
The timezone command requests the same advisory lock in shared mode. Simulations can still run concurrently.

## Planning behavior

### Phase 1. Core material planning

- Scope. A node pairs an item with a site. The planner separates demand pools (stock ownership groups) at each node.
- Sources. An item at a site can have several active sources on the same day. Each in-scope
  node that needs a route must have an active source valid for at least a day in the
  calculation period. Otherwise the planner reports a missing route on Day 0.
  At these nodes, every active make source that touches the period needs an eligible
  bill of materials (BOM) and revision. This includes backups. The planner skips the
  revision check for nonphantom nodes with method `none`.
- Source dates. Look up a shortage on its need date. Use Day 0 for past needs and the
  last day for retained needs beyond the horizon. These limits only affect the lookup.
  In a gap, schedule for the latest earlier day in the period with a valid source.
  If none came earlier, use the first later day with a valid source.
- New orders. For the quantity still to cover, the planner sizes each source's lots with its own limits.
  With capacity on, the planner uses daily hours for make lots with rates on every active operation.
  It schedules other lots with their own lead times and calendars.
  The last lot to become available sets the source's available date.
* Multiply the operation yields in route order. Round the percentage half up to six places at each step. It must stay positive.
  Each operation uses the units that reach it after earlier losses. This sets its hours and parts.
  `quantity` counts good units and `start_qty` counts units started. Purchases and transfers have equal quantities.
  The minimum, maximum, multiple and fixed order quantity limit the units started.
  For example, a need of 100 at a yield of 95 with a multiple of 1 starts 106 units and supplies 100.7. An item with whole units supplies 100.
  Good units round up at six decimal places, so the lots always cover the need. For an item with whole units, the good units of each lot round down, and MRP starts enough lots.
  If a maximum splits the need, the last lots start a few millionths less. Together the lots then exceed the need by at most one millionth.
  A minimum or a multiple can add more. Fixed batches keep their size.
  An order keeps both quantities after an edit of its source. Only [lost units](#post-scrap) reduce `quantity`, and `start_qty` never changes. A phantom item needs a yield of 100.
- Source priority. With capacity on, a make source qualifies as on time if all lots finish goods processing by the need or refill day.
  For other sources and runs, every required release must fall on or after the first day the time fence allows.
  For safety stock refills, every lot must also finish processing by the original refill day.
  Among sources on time, the lowest priority number wins, then the
  earliest available date. If all are late, the earliest available date wins, then the
  lowest priority number. The lower source ID breaks a tie. All lots for the need use
  the chosen source, including splits. It sets the vendor, origin or BOM and stays
  with the order through delay calculations.
- Horizons. The display horizon marks the end of the requested period. The calculation horizon extends it along supply routes so later demand can trigger releases inside the display period.
  Only active sources that touch the current calculation interval contribute lead times and dependencies, regardless of priority.
  Extraction also checks future source periods to find gaps.
  The planner takes the longest path and repeats the calculation if it reaches another source's start date.
- Stock. Extraction converts quantities to each item family's base unit before adding them. Only active individual stock in eligible locations contributes free inventory.
- Lot status. MRP excludes stock in held, closed or expired lots. It keeps any reserved units as blocked stock.
  For eligible lots, MRP keeps reservations by inventory ID without checking expiry against the reserved need date.
- Lot expiry. The last usable day is the day before the local date of `expiration_at` in the planning timezone.
  Free units can cover needs through that day. Receipts and planned orders never expire. With material checks on, the scheduler checks the expiry of lots pegged to scheduled operations.
- Stock order. The ordinary queue uses expiring lots first, by last usable day and then by lot ID.
  Next it uses all other free stock as one total per item, site and pool. Receipts follow in date order.
- Expiry messages. For each lot line with unused units and a last usable day before the display horizon,
  `expiring_stock` gives the last usable day and unused quantity. This includes phantom pools.
  Lot lines never receive `excess_within_horizon`, `cancel` or `decrease_qty`.
- Orders. A scheduled release sets a date for part of an order line. Extraction reconciles all releases against the open line total and keeps any remainder on the line.
- Sales dates. The system setting `sales_date` defaults to `promised`. Run `wamn-mrp set-sales-date requested` to use the customer request or `wamn-mrp set-sales-date promised` to use the promise. The API accepts the same values at `PUT /api/setting/capacity`. A full reset restores `promised`.
  A firm line always uses its promise. Use `wamn_mrp::sales::firm` and `wamn_mrp::sales::unfirm` with line and release IDs. Each call changes all selected sales together and leaves jobs alone.
  Unfirm a line before changing its item, pool, unit, ordered quantity or promise. Closing it is allowed.
  For other lines, if one date is missing, use the other. With neither date, plan open demand for today and warn. Releases keep their scheduled dates. Purchases keep their own rule.
  MRP saves the choice and uses it for demand and forecast consumption. Fixed links use the need dates of the published plan. Shared scheduling uses the choice saved in that plan and reads current sales dates. An edit can change the date. An undated sale uses the day of the schedule snapshot. Each simulation saves one choice at start for all policies and measures lateness against those dates.
- Receipt progress. Each receipt carries `received_qty` in base units. Count purchases once across lines and releases, built output for work orders and units already dispatched for transfers awaiting dispatch. Only a work order with built output or consumed input has `started = true`.
- Reservations. A hard allocation reserves supply for specific demand. Even during inspection or a delivery delay, active and unexpired reservations take precedence.
- Future reservations. Extraction records receipt units reserved for demand outside the calculation horizon in `withheld_qty` and excludes them from `remaining_qty`. Reservations for retained demand stay in hard allocations.
- Allocation order. Named releases take precedence over parent line claims. Other claims use remaining quantities in schedule order, with goods in transit first for transfers.
- Netting. Add usable stock and receipts, subtract needs and expiry, and order enough to restore safety stock.
  Count open orders from expected arrival minus `open_order_tolerance_days`, even beyond the horizon.
  Zero means on time. Empty (default) counts all orders from day one. To clear it, send null or run `wamn-mrp set-open-order-tolerance-days` without days.
  Send `reschedule_in` only for a late arrival, even inside the tolerance.
  Stock comes first. Real orders and new lots follow in `mrp_due_date` order. Real orders win ties.
  With capacity off, the MRP start cannot fall after the required release date.
  The MRP dates stay fixed when a job moves. Its finish sets the receipt date.
  With `combine_start` set to `fixed` (default), L4L windows start at multiples of the window length from Monday 1970-01-05.
  With `first_need`, each window starts at the first uncovered need.
- Purchases. The vendor calendar controls lead time (time from release to receipt). If the vendor lacks a calendar, the destination site supplies one.
- Make lead time. For each lot, add setup time and run time for its quantity across all active BOM operations. Use each work center's weekly shift hours per plant working day. Count overlaps once. Round the total up to whole working days. If the revision has no active operations or any rate is missing, use `lead_time_days`.
- Production. MRP nets parts at the MRP start and checks delivery against the scheduled release. Isolated components retain the parent pool. Other components use the common pool.
- Existing jobs. The engine reads remaining good output and open operation inputs, including manual lines. It never rebuilds those inputs from the current BOM.
- Future jobs. From demand inside the calculation horizon, extraction follows matched hard allocations through every work order and transfer awaiting dispatch. It keeps the outstanding inputs and their reservations at each level.
  With capacity on, extraction also keeps open work orders and transfers awaiting dispatch beyond the horizon, including firm planned production and transfer orders.
  It follows their open inputs, dispatches and supplying orders even when a later sale reserves all the output.
- Transfers. The source calendar controls dispatch, transit uses elapsed days and the destination calendar controls receipt. A zero-day transfer needs a shared working day within the 366-day search limit.
- Transfer demand. Only units awaiting dispatch need origin stock, in the same pool on the dispatch date. A transfer from outside a simulation scope needs no local origin supply.
- Scheduling. The engine works backward from the target date through destination processing and lead time. A required order start before Day 0 triggers `past_due_release` and forward scheduling from the first permitted release day.
- Availability. The physical receipt date marks arrival. Stock becomes usable after the destination calendar allows the required processing days.
- Missing dates. Undated demand uses Day 0. For reservation transfers to stock, the local posting date serves as Day 0. Missing receipt dates stay unknown.
- Lot sizes. For order sizing, a lot is one order quantity. Lot-for-lot (`l4l`) covers the remaining shortage subject to minimum, maximum and multiple constraints.
- Combined needs. The engine nets each day. L4L uses `combine_days` to group days. Zero and one both keep days separate.
  The default `combine_start` is `fixed`. Choose `first_need` to start a window at the first shortage.
  MRP finds the source it would use for the first shortage alone.
  The group ends before a day for which that source is no longer valid.
  Another source can win the whole group. A larger order can arrive later.
  POQ keeps its own grouping rule.
  `system_setting.combine_days` or a run option can [replace this value for made items](#combine-the-needs-of-made-items).
  A combined work order takes longer because production time grows with quantity. Set `max_order_qty` on the source to limit each order.
- Splitting. The engine rejects impossible positive lot sizes before netting. It schedules each lot separately. It covers the shortage through the last new lot and reuses surplus from each lot on its availability date.
* Divide the component need by its yield fraction. Multiply before division. Round once per line, half up to six places or up to whole units. Multiply the component yields along a phantom path.
* Subtract actual consumption before rounding the remaining balance.

MRP, posting and scheduling use `mrp_core::open_job`. A finished operation uses its actual loss. For an open operation take the larger of the planned and posted losses, up to the posted loss plus the units still unprocessed. Each next operation uses the balance for work and parts.
MRP counts at most the ordered units and at most the forecast good units, less receipts. Round whole output down. Extra good units become free stock at receipt.
Only real losses can cut claims and orders above the job. Their limit is the smaller of the order and the starts left after real losses, less receipts. A lower forecast affects the next plan only.

- Phantoms. A phantom is a nonstock assembly. Only make sources satisfy its route
  requirement and take part in gap lookup. The planner still checks other active sources
  that touch the period and includes them in the sourcing graph. For example, it checks
  each transfer origin. For each need, choose the make source with the lowest priority
  number, then the lowest source ID.
  The components of that BOM inherit the original need date and supply link without an intermediate order.
- Engineering holds. Items awaiting an engineering definition can use existing supply. The engine holds unassigned demand without generating orders from a generic BOM.
- Manual planning. Method `none` uses existing supply and reports shortages without automatic orders.
- Overdue orders. MRP expects an open work order, purchase or transfer past its receipt date on Day 0. The order covers its need, and MRP plans no second order for that need.
  `late_component` reports the overdue receipt with its projected date. The remaining work of a started work order comes from its rates, or from its planned interval if rates are missing.
  MRP waits for an order that never comes. Cancel such an order, so that MRP can replace it.
- Late orders. The MRP due date tells which need the order covers. It survives firming, conversion and changes to the schedule.
  MRP reports a delay and counts the open units toward total demand.
- Uncertain supply. A missing date prevents
  dependable coverage. A hard reservation still blocks replacement, and reserved inspection stock
  triggers `blocked_allocation`.
- Delay propagation. For a planned make order with late inputs, calculate availability from the late start using the lot's lead time.
  Keep the later of this date and planned availability. Leave bookings unchanged.
  For existing work orders, the planner measures each input against its scheduled operation need date on the plant calendar. Only the largest delay shifts scheduled completion.
- Production time. Firm planned work orders and operational work orders need production time even
  without material inputs. The planner adds the known remaining duration to the earliest attainable
  start. It adds receiving time once and respects the later of original and revised availability.
- Other dependencies. Planned orders, firm planned orders and transfers awaiting dispatch use the
  latest input date. The engine applies receiving time once and reports cycles as `dependency_cycle`
  with unknown dates.
- Reconciliation. Uncovered demand includes both unassigned quantities and uncertain pegs. Late or uncovered units put demand at risk, and any uncovered unit makes the full coverage date unknown.
- Firming. A planner can firm any current planned order independently. The order keeps its
  `item_source_id`, dates and component or dispatch requirements even if the source expires
  or becomes inactive. Conversion uses the frozen route.
- Conversion. The engine creates one operational order per firm planned order. Retries return that
  order, and subsequent runs use its remaining balances instead of the firm planned order.

### Phase 2. Repetitive manufacturing

- Forecast consumption. Open and fulfilled units of eligible common pool sales reduce forecast buckets for the same item and site.
  Each sale consumes the nearest buckets on or before its date first, then later ones.
  An undated line counts fulfilled units on Day 0 only if the header and line are open and no release exists.
- Forecast boundaries. Older buckets and sales beyond the calculation cutoff can affect matching. Extraction withholds reserved supply for those later sales, and the planner creates no requirements for them.
- Fixed order quantity (FOQ). The engine repeats the legal split of one fixed quantity until supply covers the shortage. The fixed quantity counts units started, so a yield of 80 turns a batch of 10 into 8 good units. Later demand can use the surplus.
- Period order quantity (POQ). The period starts at the first uncovered need and lasts `period_order_days` days.
  Past needs stay separate and do not start a period.
  Order for the largest shortage in the window that shares a source. Count each receipt once and keep the limit on total units.
- Reorder point (ROP). This threshold triggers one common pool decision after hard allocations and before free supply assignment. Inventory position equals free stock plus dependable open supply minus remaining demand due through Day 0.
  Free stock includes all lot lines usable on Day 0. Source selection starts on Day 0.
  An ROP lot has no need date, so the planner skips the on-time check. The lowest
  priority number wins, then the earliest available date, then the lowest source ID.
- Reorder size. At or below the threshold, `foq` orders one fixed quantity and `min_max` orders the gap to maximum stock. Both apply lot constraints.
- Safety stock. This reserve targets a minimum free balance in the common pool after demand. Soft policy requests a refill without a shortage, and hard policy also reports the dated shortfall and recovery.
- Reserve refills use the same lot sizes and tolerance.
  Choose a source on the refill day for the remaining gap. Hard safety stock reports include items on engineering hold.
- Expiry and safety stock. Unused units leave free stock the day after the last usable day, before any refill.
  The planner checks for a refill that day within the calculation horizon. The protected margin reflects the loss.
  Hard safety stock reports a shortage even when a refill restores the floor that day.
- Time fence. This interval blocks new releases before Day 0 plus the configured calendar days. Existing orders stay in place and lateness still uses the original need date.
  The order keeps its source even if the fence moves release past expiry.
  With a positive fence, a source that needs release on Day 0 for an immediate
  safety stock refill is late. If all sources are late, the earliest available date wins.
- Existing receipts. For date and quantity advice, match active sources on the physical receipt
  date, even outside the calculation period. Use the revised arrival date if present, otherwise
  the fixed receipt date. Match the item, site and route type, then the vendor for purchases,
  origin for transfers awaiting dispatch or BOM for work orders. Exactly one match supplies
  the minimum and multiple. For purchases, it also supplies the vendor calendar.
  Source priority and gap lookup do not apply. With no unique match, use the site calendar and apply no minimum or multiple.
- Reschedule in or out. The engine subtracts processing time from the earliest assigned need,
  including hard reservations, to suggest a receipt date. It leaves assignments and coverage intact.
- Later receipts. The destination calendar and receiving time determine when a delayed receipt
  can support the protected stock level again.
- Dampeners. A dampener suppresses small date changes. Only shifts beyond the directional threshold in calendar days trigger advice, at most once per eligible receipt or release.
- Protected stock. Both safety stock policies protect the reserve from excess and `reschedule_out` advice. For ROP, protect the higher of safety stock and the reorder level. The level is maximum stock for min/max or the reorder point plus the good units of one fixed lot for FOQ. If several sources share the best priority on Day 0, use the largest of their fixed lots.
- Excess. The planner checks for displaced receipts first. For eligible receipts, it recommends `cancel` for the full balance or `decrease_qty` for a smaller legal balance. It changes no orders or assignments. For a work order with a yield loss, it applies the minimum and multiple to units started and suggests good units. For such an order it ignores the last millionth, which can come from rounding. An item with whole units gets a whole suggestion. One receipt can have both a date change and a decrease.

If you build a snapshot directly for `mrp_core::plan`, supply complete group and POQ windows and full forecast history.
Include matching sales and buckets through the calculation cutoff plus each policy's lookback. See the [snapshot requirements](docs/wamn-adaptation.md#direct-snapshots).

## Regression suite

`cargo test -- --list` lists the tests, including documentation tests.
These groups cover the first external review and the final corrections.

- Planning. `plan` and `propagate` cover priority for each split lot, stock for overdue operations
  and production time without material inputs. `regression` covers receipts moved past a weekend,
  safety stock until the new availability date and displaced receipts through conversion.
- Extraction. `extract_horizon` and `extract_orders` cover nested POQ windows and forecast history. `extract_work_orders` covers exhausted inputs and rejection of initial requirements that round to zero.
- Posting and allocation. `ops` covers reservation transfers, undated demand, exact conversion and totals independent of allocation ID order. `extract_allocations` covers unit conversion and the difference between transfers awaiting dispatch and goods in transit.
- Planned yield. `planned_yield` in both crates covers lot sizes, inputs, hours, firming, conversion, progress and advice. `extract_advisory` covers the operation time in the scheduler.
- Unfirming. `undo` in `wamn-mrp` and in the API tests covers refusals, a new firming, stored runs and calls during the save of a run.
- Production. `extract_work_orders` covers manual jobs before and after progress. `regression_db`
  covers unstarted orders, firm planned orders without inputs and supply for future jobs. `convert`
  and `cli` cover fallback assignments and changes to availability.
- Run control. `publish` covers timezone changes and lock loss. `control` covers snapshot files after an uncertain commit. Four documentation tests in `run.rs` make sure that production callers cannot compile code that bypasses `run()`.
- Schema. `schema_sites`, `schema_order_types` and `schema_mrp` cover site references, frozen order fields, immediate foreign keys and output insert guards.

The table below covers the first 29 scenarios. [Section 5 of the MRP document](docs/plan/wamn_mrp_v2_3.md#5-phased-delivery-sequence--mandatory-regression-suite) describes the remaining scenarios.
Rows 30 to 57 cover receipt advice, 58 to 85 cover lot stock and 86 to 118 cover dated sources.
Rows 119 to 140 cover source priority and 141 to 155 cover lot sizing and replenishment.
Rows 156 to 167 cover horizon extraction and 168 to 170 cover forecast consumption.
Rows 171 to 189 cover grouped needs and receipts. Rows 190 to 227 cover capacity and schedule summaries.
Rows 228 to 243 cover the buffer, separate needs, large runs and the demo catalog.
Rows 253 to 257 cover the setting that combines the needs of made items.
Tests for the first 29 scenarios use `row_NN_` names.
Each cell names one representative test in [mrp-core](crates/mrp-core/tests/) or [wamn-mrp](crates/wamn-mrp/tests/). A dash means that crate has no named test for the row.

| Row | Scenario | Pure test | Database test |
| ---: | --- | --- | --- |
| 1 | Wait for the earlier purchase receipt | `row_01_wait_for_the_earlier_receipt` | `row_01_wait_for_the_earlier_receipt` |
| 2 | Buy only the balance after a partial receipt | `row_02_buy_only_the_balance` | - |
| 3 | Reuse one minimum lot for two needs | `row_03_reuse_the_minimum_lot_and_explode_once` | - |
| 4 | Buy on time and recommend cancelling the distant receipt | `row_04_buy_on_time_and_flag_excess` | - |
| 5 | Split 12 into 6 plus 6 and reject impossible limits | `row_05_split_feasible_lots_and_reject_impossible_bounds` | - |
| 6 | Recover a late release and propagate the component delay | `row_06_delay_completion_from_the_attainable_release` | - |
| 7 | Retain the uncertain job peg without counting coverage | `row_07_uncertain_job_keeps_its_peg_without_coverage` | - |
| 8 | Expect overdue supply today and respect inspection locks | `row_08_overdue_receipts_cover_and_inspection_locks_stay` | `row_08_blocked_stock_prevents_substitute_buy` |
| 9 | Build three and retain seven assemblies and fourteen motors | - | `row_09_partial_build_retains_only_open_receipts_and_inputs` |
| 10 | Follow historical jobs and detect a cycle | `row_10_follow_historical_jobs_and_detect_actual_cycles` | - |
| 11 | Delay only customers of the shared batch | `row_11_only_customers_of_the_delayed_batch_are_at_risk` | - |
| 12 | Reserve in transit first and delay only the dispatch leg | `row_12_only_undispatched_units_inherit_the_origin_delay` | `row_12_transit_first_limits_the_late_quantity_to_fifteen` |
| 13 | Move reservations to stock across units of measure | - | `row_13_receipt_rolls_reserved_pieces_before_free_stock` |
| 14 | Reserve named releases before parent claims | - | `row_14_explicit_release_wins_then_parent_uses_residual_fifo` |
| 15 | Hold the four units that still need engineering | `row_15_hold_the_uncovered_balance_without_exploding_the_generic_bom` | - |
| 16 | Preserve results across row orders and new identifiers | `row_16_shuffled_rows_give_identical_results` | `row_16_shuffled_inserts_and_fresh_uuids_preserve_business_results` |
| 17 | Serialize admissions and concurrent firming | - | `row_17_concurrent_claim_and_admissions_preserve_authority` |
| 18 | Reuse the second fixed lot | `row_18_foq_reuses_the_second_fixed_lot` | - |
| 19 | Order the peak deficit before a receipt | `row_19_poq_covers_the_peak_before_the_receipt` | - |
| 20 | Consume forecast around the sale date | `row_20_sale_consumes_forecast_backward_then_forward` | `row_20_sale_consumes_forecast_backward_then_forward` |
| 21 | Keep fulfilled sales and project demand separate | `row_21_fulfilled_sale_consumes_only_common_forecast` | `row_21_fulfilled_sale_consumes_only_common_forecast` |
| 22 | Trigger one fixed lot at the reorder point | `row_22_rop_at_the_point_orders_one_fixed_lot_once` | `row_22_rop_at_the_point_orders_one_fixed_lot_once` |
| 23 | Refill to maximum without a second reserve order | `row_23_rop_min_max_preserves_late_coverage_without_a_second_refill` | - |
| 24 | Refill soft safety stock once | `row_24_soft_safety_stock_refills_once_without_a_shortage` | - |
| 25 | Report a hard floor breach and recovery | `row_25_hard_safety_stock_reports_the_breach_and_recovery_separately` | `row_25_hard_safety_stock_preserves_customer_coverage` |
| 26 | Reschedule in only beyond the threshold | `row_26_reschedule_in_only_beyond_the_in_dampener` | - |
| 27 | Reschedule out to the first need less processing time | `row_27_reschedule_out_to_the_first_need_less_receiving_time` | - |
| 28 | Delay the release and its components together | `row_28_time_fence_delays_release_and_component_need` | - |
| 29 | Wait for existing supply inside the revised schedule | `row_29_existing_supply_through_fenced_availability_prevents_explosion` | `row_29_fence_preserves_firm_supply_and_waits_for_the_po` |

## Benchmark

### Planning alone

Run the default workload from the repository root.

```bash
cargo bench -p mrp-core --bench plan --features test-util
```

The benchmark builds one synthetic snapshot and times three calls to `plan`.
Each call includes the time to detect invalid inputs and excludes database work. The default workload uses five production levels across two sites.

```text
items=5000 levels=5 sites=2 days=180
policies=5334 BOMs=4000 transfer_routes=334
demands=50000 forecasts=1667 purchase_orders=500 work_orders=500
snapshot_build=48.520ms
plan[1]=696.629ms
planned_orders=66055 requirements=123587 pegs=133858 actions=43081
plan[2]=673.570ms
plan[3]=681.828ms
median=681.828ms
peak_rss=236928 kB
```

The machine uses an 11th Gen Intel(R) Core(TM) i7-1185G7 @ 3.00GHz and 60 GiB of memory.
The software versions are `rustc 1.100.1 (20ddd0171 2026-11-25)` and PostgreSQL `19.0 (Debian 19.0-2.pgdg13+1)`.

On Linux, `peak_rss` reads `VmHWM` from `/proc/self/status`. It measures peak resident memory for the whole process.
The test utilities build a fixture (synthetic input data) before timing the engine. Fixture construction time grows faster than linearly with workload size. This observation applies to the builder alone.

### Full run with PostgreSQL

If the PostgreSQL container is down, run `docker compose up -d --wait` first.
The benchmark creates a scratch database on the server in `DATABASE_URL`. The database user needs permission to create databases.

```bash
DATABASE_URL=postgres://wamn:wamn@127.0.0.1:55432/wamn cargo bench -p wamn-mrp --bench pipeline --features test-util
```

The benchmark applies migrations 0001 through 0004 and loads 500 product families with bulk SQL.
Each family has three item levels, a purchase order, a work order, ten sales lines and five forecast buckets.
The depot buys material and sends it to the plant. The two sites use different work calendars.
The plant works weekdays from 08:00 to 16:00. Each operation takes 25,200 seconds to set up and makes one base unit per hour.
Lots of two to nine units take two working days, matching the source lead time. One unit fits in one shift.
For a smaller workload, set `MRP_BENCH_FAMILIES=50` before the command.

After one warm-up run, the benchmark alternates between runs with and without the five statement-level insert guards.
It drops and restores the guards only in the scratch database and drops that database at the end.
Both variants keep the immediate foreign key checks from migration 0002.
The timers exclude setup, admission and changes to the guards.

The pipeline benchmark ran on 2026-12-20 at commit `4fb1409`.
The machine had an Intel Core i7-1185G7 at 3.00 GHz with 4 cores, 8 threads and 60 GiB of memory.
The machine ran Linux `7.0.0-44-generic` and `rustc 1.100.1 (20ddd0171 2026-11-25)`.
PostgreSQL `19.0 (Debian 19.0-2.pgdg13+1)` ran in Docker.

Each cell shows the median of three runs and the range in parentheses.

| Stage | With insert guards | Without insert guards |
|---|---:|---:|
| Extraction (ms) | 108.302 (107.658 to 124.546) | 131.713 (107.054 to 272.782) |
| Planning (ms) | 289.456 (285.175 to 378.003) | 324.526 (290.938 to 742.437) |
| Persistence and publication (s) | 4.299 (4.136 to 9.295) | 4.995 (4.106 to 8.403) |

The benchmark reports a guard share of -16.2% for persistence and publication.
The ranges overlap, so these runs show no clear cost for the guards.
Every run wrote the same number of rows to each table.

```text
mrp_run=1 mrp_planned_order=49075 mrp_supply=49575 mrp_requirement=41432 mrp_pegging=51433 mrp_action_message=8937
Shared across runs: mrp_planning_control=1 mrp_firm_planned_order=0 mrp_firm_planned_order_line=0
```

### Flow from sales demand to converted orders

The flow benchmark checks how MRP uses converted orders as supply.
By default, it uses the pipeline workload with 500 product families.

```bash
DATABASE_URL=postgres://wamn:wamn@127.0.0.1:55432/wamn cargo bench -p wamn-mrp --bench flow --features test-util
```

Set `MRP_BENCH_WORKLOAD=mixed` before the command to select the second workload.
Use `MRP_BENCH_WORKLOAD=pipeline` for the default. The benchmark rejects other values.
In the mixed workload, each make lot contains 2 to 9 units and takes two working days.
The family number `n` determines the rule for material at the depot. Both vendors use the same calendar.

| `n % 4` | Depot material |
|---|---|
| 0 | The first vendor has priority 1 and a five-day lead time. The second has priority 2 and a two-day lead time. |
| 1 | The vendor changes on day 40. Both vendors take five days. The second requires at least 6 units in multiples of 2. |
| 2 | The depot uses period order quantity (POQ) with a seven-day period. Each purchase lot contains 10 to 20 units. |
| 3 | The depot uses the same sources as group 0 and a three-day planning time fence. |

With 500 families, run 1 of the mixed workload plans 17,321 purchases, 13,930 transfers and 13,430 work orders.
Run 2 plans no new orders. All six checks pass. The two runs give these messages.

| Message in the mixed workload | Run 1 | Run 2 |
|---|---:|---:|
| `late_component` | 4,594 | 4,594 |
| `past_due_release` | 3,702 | 0 |
| `reschedule_in` | 429 | 4,537 |
| `reschedule_out` | 482 | 1,393 |

The benchmark does these steps for both workloads.

1. Load the workload in a scratch database. Run MRP and publish the authoritative plan (run 1).
2. Call `firm_planned_order` for every planned order from run 1 in ID order. Do not run MRP between calls.
3. Call `convert_firm_planned_order` for every firm planned order in ID order.
4. Run MRP again with the same `snapshot_at` and horizon. Publish the authoritative plan (run 2).

The following results come from the pipeline workload with 500 families on 2026-12-21 at commit `0af3d85`.
The machine is the same as for the pipeline benchmark. The benchmark used `rustc 1.97.0 (2d8144b78 2026-07-07)` from `rust-toolchain.toml`.
No other build or database work ran on the machine during the benchmark.

| Check | What the benchmark checks | Result | Failures |
|---|---|---|---:|
| a | Converted orders match the count and total quantity of planned orders from run 1 for each order type. | Pass | 0 |
| b | Run 2 creates no planned orders. | Pass | 0 |
| c | No `excess_within_horizon` message in run 2 names a converted order. | Pass | 0 |
| d | The check covers 6,786 demand keys for sales lines, releases and forecasts. Each requirement keeps the same pegged quantity, uncovered quantity and latest availability date of pegged supply. | Pass | 0 |
| e | Total requirement quantities match across runs for all 2,000 item and site pairs. | Pass | 0 |
| f | None of the 49,075 conversions returns an `availability_change` or a `fallback_assignment`. | Pass | 0 |

Check c now also rejects `cancel` and `decrease_qty` on converted orders in run 2.
Purchase date advice uses days when both the vendor and the receiving site work.
The planner breaks ties by lot sequence for new orders and by creation time for existing orders.
In this benchmark, firming and conversion preserve the tie order.

The integration tests in [tests/flow.rs](crates/wamn-mrp/tests/flow.rs) run the pipeline workload with 3 families and the mixed workload with 4.
Both tests require all six checks to pass.

| Message (`action_type`) | Run 1 | Run 2 |
|---|---:|---:|
| `cancel` | 0 | 0 |
| `decrease_qty` | 0 | 0 |
| `late_component` | 4,503 | 4,503 |
| `past_due_release` | 3,506 | 0 |
| `reschedule_in` | 571 | 4,572 |
| `reschedule_out` | 357 | 357 |
| Total | 8,937 | 9,432 |

| Table | Rows in run 1 | Rows in run 2 |
|---|---:|---:|
| `mrp_run` | 1 | 1 |
| `mrp_planned_order` | 49,075 | 0 |
| `mrp_supply` | 49,575 | 49,575 |
| `mrp_requirement` | 41,432 | 41,432 |
| `mrp_pegging` | 51,433 | 51,433 |
| `mrp_action_message` | 8,937 | 9,432 |

| Stage | Run 1 | Run 2 |
|---|---:|---:|
| Extraction | 95.048 ms | 412.206 ms |
| Planning | 226.913 ms | 495.211 ms |
| Persistence and publication | 2.921 s | 2.014 s |

Firming took 218.538 s in total. Conversion took 145.747 s.
Each stage made one call per order.

| Order type | Orders | Total quantity | Firming total (s) | Firming median (ms/call) | Conversion total (s) | Conversion median (ms/call) |
|---|---:|---:|---:|---:|---:|---:|
| Purchase | 21,715 | 133,948 | 95.851 | 4.713 | 62.893 | 2.550 |
| Transfer | 13,930 | 141,448 | 62.411 | 4.792 | 40.271 | 2.552 |
| Work | 13,430 | 68,724 | 60.276 | 4.815 | 42.583 | 2.906 |

### Render a plan as a Gantt page

`scripts/render-plan.sh` writes one MRP run to a single HTML file that a browser opens without a server.
Each row is one item at one site. Bars run from release to availability, and diamonds mark sales and forecasts.
A dashed bar marked “date unknown” means the planner cannot tell when the supply will be available.
Curves connect each supply to the order or demand that it covers. Click a bar or a diamond to show only its supply chain.

```bash
scripts/render-plan.sh --workload 3            # temporary database, then target/mrp-plan-3.html
scripts/render-plan.sh                         # latest published run in DATABASE_URL, then target/mrp-plan.html
scripts/render-plan.sh --run <run id> --out plan.html
```

With `--workload N`, the script creates a scratch database and loads N product families from the benchmark.
It adds a second weekday shift from 16:00 to midnight. It runs MRP and drops the database on exit.
Keep N small. The page shows every order, and 500 families give 39,287 bars.

## Decisions and defaults

### External review, pass 1

1. Retention. Finished output stays immutable. A future purge must remove one whole run in a
   controlled atomic transaction. Exclude running and authoritative runs. Keep firm planned orders
   and test that retries still return them after the purge. A [clear](#clear-and-start-again) is not
   such a purge. It deletes all runs together, also the published ones.
2. UUID ordering. The review rejected the ordering concern. [Cargo.lock](Cargo.lock) pins `uuid` to `1.29.3`. Within one process, `Uuid::now_v7()` preserves creation order through a shared 42-bit monotonic counter. This needs no extra sequence columns, custom generator or ordering abstraction.
3. Forecasts. Defaults 40 and 41 stand. The sale date anchors consumption, and eligible residual forecasts keep their original dates.
4. Conservation. The planner checks supply and demand totals and returns errors for failed checks or arithmetic failures. WAMN must handle abandoned simulations as part of run execution.
5. Precision and dates. The planner rounds final component requirements once, half-up to six decimal places. Persistence rejects any peg quantity it cannot store exactly and never rounds it silently. One planning timezone applies across the database.
6. PostgreSQL. The proof of concept stays on PostgreSQL 19 because WAMN main targets that version.

### Final correction round

1. Output references. Migration 0002 uses `NOT DEFERRABLE` and `RESTRICT` on all output foreign keys that include the run ID. PostgreSQL checks these keys before the statement-level insert guards run. A missing run gives `23503`. An existing run outside the `running` state gives `MR001`.
2. Production time. With both planned dates, a manual or converted work order keeps its full interval until the first build or material issue. After progress, count working days from the later of planned start and Day 0 to planned end. If either date is missing, estimate the remaining duration from open operations and remaining output. Without open operations or with a missing rate, the duration stays unknown.
3. Material issues. A plant can issue all gross input before it finishes production. The remaining input then equals zero. Record any extra requirement explicitly. The planner never rebuilds existing work order inputs from the BOM or infers consumption from remaining output.
4. Firming. Default 37 lets a planner firm an order from the published snapshot without rechecking
   live demand. For a firmed or converted order, a retry returns the same firm planned order, even after
   a newer publication. A cancelled order becomes firm again only while its run is the published one.

One independent review examined the correction diff. Three narrow checks examined the fixes that
followed. Findings T1 to T5, U1, U2, and V1 to V4 are fixed, and each one has a regression that
failed first. Finding W1 is rejected. It needs a hand-built snapshot with an input line on a firm
planned purchase order, and firming cannot create that input.

### Reading the defaults

The numbers follow Beads issue `wrp-cqf.3`. Letters distinguish rules under one number. The user settled all 37 flagged rules in `wrp-z97.13`. Each rule appears in one class.
The affects column lists planning effects. Advice alone changes no assignments or planned balances.

### specified

The MRP document or an explicit user decision sets these rules.

| No. | Default | Behavior | Affects |
| ---: | --- | --- | --- |
| 1 | Demand priority | Extraction assigns external demand priority zero. After hard reservations, the planner sorts by need date, ascending priority and stable identity. | allocation |
| 2 | Date sources | Releases use `scheduled_at`, firm sales lines use `promised_at`, other sales lines follow `sales_date` and fall back to the other date, purchase lines prefer `promised_at` over `requested_at`, and jobs prefer `planned_end_at` over `required_completion_at`. Transfers use `dispatch_at` and `delivery_at`. Work inputs use the operation start, then the job start. For undated demand, extraction uses Day 0 and reservation rollover uses the local posting date. | dates, coverage, allocation |
| 3 | Overdue supply | Each open receipt past its date counts on Day 0, with a `late_component` message. Only a receipt without a date counts as uncertain. Reservations remain, but free uncertain units neither prevent replacement nor increase inventory position. | dates, coverage, allocation, quantities |
| 4 | Base units | Extraction converts quantities to the family base unit before aggregation. Allocations require compatible units and exact conversion, including both the transferred quantity and the remainder of a split reservation. | quantities, allocation |
| 5 | Posting scope | `ops.rs` updates balances and reservations directly in one transaction per purchase receipt or build. At adoption, WAMN supplies the posting commands and inventory history. | quantities, allocation |
| 6a | Lot order | When a source sets a maximum, each lot starts at its legal minimum. The planner fills earlier lots first, with or without an order multiple. | quantities |
| 6b | Daily lot count | The planner allows 100,000 lots per item, site and MRP due date. Count all pools, safety stock refills and FOQ repetitions together. | quantities |
| 6c | Combined needs | MRP groups POQ shortages for `period_order_days` calendar days and L4L shortages for `combine_days` calendar days. The database defaults to 1. Old snapshots use 0. For values above 1, set `reschedule_out_dampener_days` to `combine_days - 1`. | quantities, dates, coverage |
| 7 | Source interval | Both effective and expiration dates count. Sources can overlap. In a gap, use the last earlier day with a valid source in the calculation period. If none came earlier, use the first later day with a valid source. | quantities, dates, coverage |
| 8 | Phantom rows | Each phantom keeps an intermediate requirement without pegs. Its children inherit demand and supply links, its leaves determine coverage and risk, and firming freezes only the leaves. | coverage, firm planned orders |
| 9 | Planned order surplus | Unused units carry forward. Every open receipt follows the same tolerance. | quantities, dates, coverage |
| 10 | Distant receipts | Extraction retains open receipts beyond the calculation horizon. A late peg can prompt date advice. Unused balances receive no excess, cancellation or quantity advice. | dates, coverage |
| 11 | Uncertain balances | If the pool generates planned orders or leaves demand unassigned, unused uncertain supply gets `review_displaced_receipt`. Otherwise report excess with `excess_within_horizon`. Never recommend `cancel` or `decrease_qty` for an uncertain balance. | none |
| 12 | Engineering and reservations | Blocked allocations remain uncovered and trigger `blocked_allocation`. Only unassigned demand enters `engineering_hold`, so uncertain hard assignments receive no duplicate hold. | coverage, allocation |
| 13 | Unknown duration | Unknown input coverage makes completion unknown. Without a known duration, an input delay makes completion unknown, but on-time inputs or no inputs preserve the scheduled date. | dates, coverage |
| 14 | Earliest projection | Opening stock counts from Day 0 for operation delays, but its pegs stay undated. Work orders use the later of attainable completion and scheduled completion plus the largest working-day delay. Receiving time applies once, and dependent supply respects both original and revised availability floors. | dates, coverage |
| 15 | Component warning | A late or unknown projection for dependent supply triggers `late_component`. The engine reports a cycle with `dependency_cycle` and can omit a separate component warning there. | none |
| 16 | Conservation | The planner returns a `PlanError` if pegs violate supply or demand totals. Use `PlanError::is_internal_invariant()` to distinguish this from invalid input or arithmetic failure. | none |
| 17 | Rounding uncertainty | The planner rejects ambiguous rounding and initially positive requirements that round to zero in base units. Exhaustion of a previously representable gross requirement leaves zero demand at six decimal places. | quantities |
| 18a | Receipts and fulfillment | The stand-in allows over-receipt and over-fulfillment. The receipt command rejects a posting that strands a hard reservation. The stand-in has no fulfillment command. At adoption, the WAMN fulfillment command must preserve or retire hard reservations in the same transaction. | quantities, allocation |
| 18b | Remaining quantity | If purchase receipts or sales fulfillment exceed the ordered quantity, extraction sets the remaining line quantity to zero. | quantities, coverage |
| 19 | Release totals | Named receipts count against their releases first, then unnamed quantities consume closed releases before open ones in schedule order. If another release loses supply for a hard reservation, posting names that release and rolls back the entire receipt. | quantities, dates, allocation |
| 21 | Nonstock parent | A parent without a stock unit uses its family base unit as the production unit. Its conversion rate is one. | quantities |
| 22 | Route duration | The calculation horizon uses `lead_time_days` even when MRP estimates make lead time per lot. The cutoff covers the longest supply path across working calendars, handoffs, processing and time fences. The longer of the group and POQ windows adds its length less one day to both bounds. | quantities, dates, coverage |
| 23 | Phase 2 decisions | The user approved the time fence and advice rules in `wrp-46r.5` and scenarios 18 through 29 in `wrp-46r.7`. Defaults 39 through 47 give the details. | quantities, dates, coverage, allocation, firm planned orders |
| 24 | Storage precision | Intermediate calculations retain extra precision. If a quantity cannot fit `numeric(18, 6)` exactly, `wamn-mrp` rejects the result and names the column and value. | quantities |
| 25 | Simulation status | Successful simulations finish as `completed`. Only authoritative candidates that fail the publication conditions get `stale`. | none |
| 26 | Run admission | A dedicated connection holds the session advisory lock for one authoritative run. The next authoritative admission or timezone change marks abandoned authoritative runs `failed`. | none |
| 27 | Site approval | Work conversion requires active site approval for the frozen BOM revision and retains the frozen inputs. If approval lapses, the firm planned order stays `firmed` for retry. | firm planned orders, quantities |
| 28 | Operation assignment | Conversion copies active operations, including optional ones. Keep the saved operation even if the BOM line is gone. If no operation was saved or it is no longer active on the route, use the first active operation and report the fallback. At creation, it reports each fallback with the frozen firm planned order line ID, line number and operation number. | firm planned orders, dates |
| 29 | Intercompany transfers | For transfers between subsidiaries, conversion creates one transfer order. The firm planned order retains the intercompany flag, and both the catalog and the stand-in omit it from `transfer_order`. | firm planned orders |
| 30 | Order availability | Unstarted work orders keep their full planned interval. If either planned date is missing, MRP can estimate the duration when every open operation has a rate. Firm planned orders keep frozen receiving time. If current processing changes availability at conversion, the command reports the frozen and new dates. | dates, coverage, firm planned orders |
| 31 | Planning timezone | `system_setting.timezone` defaults to UTC. `set-timezone` fails during an authoritative MRP run. After publication, a timezone change affects later reads and conversions of frozen dates. | dates, firm planned orders |
| 32a | Stable ties | For tied requirements and receipts, the planner sorts existing work, transfer, purchase and firm planned orders by UUIDv7 in creation order. New lots follow in planning sequence. Sales and forecasts keep their business keys. | allocation |
| 32b | Firm planned order ties | Firming and conversion each assign new IDs, so ties follow the creation time of the new orders. If lots are firmed or converted out of planning sequence, ties can change once at firming and again at conversion. Within a firm planned order, the planner sorts frozen lines by line number. | allocation, firm planned orders |
| 33 | Boundary dates | Extraction schedules from the display boundary and the next day, carrying both bounds and each POQ extension through parent routes. The cutoff includes the first bound and all dates before the second bound. | dates, quantities |
| 34 | Partial consumption | Divide the need at the operation by the component yield fraction. Subtract consumption in line units, convert to base units and round once. Stop at zero. | quantities |
| 35 | Incompatible units | Extraction rejects incompatible units on retained outstanding inputs and identifies the work order, operation and input line. This includes future inputs with allocation references and every required level of a future dependency chain. | quantities, coverage, allocation |
| 36a | Run control | Successful simulations use `completed`, and all sites share one database timezone. Release statuses cannot mean both open and closed. | dates, coverage |
| 37 | Snapshot firming | Under v2.3, firming uses the published snapshot without revalidating live demand. Cancellation after publication does not prevent a planner from firming the order, and the next run reflects the change. | firm planned orders |
| 38a | Unsupported policies | During Phase 2 development, the engine had to reject active policies that required unavailable features. The error named the item, site and policy. | none |
| 39a | Period lots | POQ starts with the peak cumulative deficit and counts each eligible receipt once. Check source lists before the choice. Check a later need's cutoff only if the lot arrives after its need date. Stop before the first need that fails this check. Check the shorter window and the trigger before the final choice. Use the largest lot after reserving the minimum for each other lot to check the delivery date. | quantities |
| 39b | Fixed lots | FOQ repeats the complete legal split until its actual cumulative quantity covers the shortage. If a target of ten yields two legal lots of six, one repetition covers eleven. | quantities |
| 40 | Forecast window | A sale on `s` consumes `[s - back, s + fwd]` backward from `s`, then forward, nearest first in each direction. Section 5 rows 20 and 21 govern. | quantities, dates |
| 41 | Residual forecast | Eligible positive residual forecasts in the common pool keep their original dates and ordinary late reporting. Matching history outside the demand window, zero residuals, project forecasts and fulfilled sales create no requirements. | quantities, dates |
| 42 | Reorder timing | ROP runs once after hard matching and before soft assignment. It adds dependable unreserved receipts to free stock and subtracts remaining demand due through Day 0. It excludes uncertain and undated receipts and creates no separate safety refill. | quantities, dates, coverage |
| 43 | Reserve priority | Dependable free receipts count once through the attainable refill date. The fastest source sets that date once for the gap left after supply through the refill day. Before explosion, each split lot inherits the priority and rank of its first regular peg. At equal dates and priorities, pure reserve lots rank last. | quantities, dates, coverage, allocation |
| 44a | Fence and advice | A fence of N calendar days keeps automatic releases on or after Day 0 + N and preserves required dates. Existing supply wins ties, and advice leaves orders, reservations and coverage unchanged. | dates, coverage, allocation, firm planned orders |
| 44b | Date advice | Without a working receipt date on or after Day 0, the planner omits date advice. For purchases and work orders, `reschedule_in` advice asks planners to shorten supply time. Lead time and remaining production duration do not limit these requests. For a transfer awaiting dispatch, the route calendars must allow dispatch, transit and receiving to finish by the need date. Otherwise the planner omits `reschedule_in` advice. Advice respects reservations and leaves netting dates unchanged. Each `reschedule_out` recommendation must preserve the stock level in default 46b together with all previous recommendations. Only free units count from original availability through the day before the new availability date. | dates, quantities, coverage |
| 45a | Fulfillment attribution | Extraction attributes cumulative fulfillment once, first to closed releases, then to open releases, then to the line remainder. Each release group uses schedule order. | quantities, dates |
| 45b | Forecast cutoff | Matching uses the full forecast history. It includes sales and buckets through `calc_horizon_date + forecast_consume_back_days`. Only eligible positive residuals from `snapshot_date - forecast_consume_back_days` through `calc_horizon_date` create forecast requirements. | quantities, dates |
| 45c | Policy units | Section 3.1 defines policy quantities in the base unit of each item family. | quantities |
| 46a | Displaced receipts | For late or uncertain soft pegs on delayed or unknown supply, `review_displaced_receipt` identifies strictly earlier dependable alternatives. This covers planned orders, firm planned orders, work orders and transfers awaiting dispatch. If any part of a receipt is an earlier alternative, keep the review and omit `reschedule_out` for the whole receipt. Unknown dates sort last. Equal dates never displace supply. Hard allocations and independent `reschedule_in` advice stay intact. | none |
| 46b | Protected stock | Protect common pool safety stock under both policies. For ROP, protect at least the reorder level even when safety stock is zero. Keep earlier receipts and account for later needs and proposed date changes. Only the surplus counts as excess. A pure safety refill has no customer peg. | none |
| 46c | Quantity advice | Consider purchase lines and releases, unstarted work orders and transfers awaiting dispatch. The balance must be certain. Its scheduled date must fall on or after the fence boundary and on or before the display horizon. A zero fence blocks nothing. Other receipts with excess through the calculation horizon get `excess_within_horizon` after the review checks. | none |
| 46d | Legal quantity | Count withheld units as needed. Recommend `cancel` only if no units are needed. Otherwise add `received_qty` to the units still needed. Apply the matching source's minimum and multiple to the total, then subtract `received_qty`. Recommend `decrease_qty` only if the result is below `remaining_qty + withheld_qty`. Otherwise issue no quantity message. | none |
| 47 | Review outcomes | Method `none` skips floor reports. `reschedule_in` and `reschedule_out` show eligible outstanding quantities. Dates suggested by `reschedule_in` never precede Day 0. Postings protect active reservations. At adoption, WAMN enforces work center site membership. | quantities, dates, coverage, allocation, firm planned orders |

### temporary POC limitation

| No. | Default | Behavior | Affects |
| ---: | --- | --- | --- |
| 38b | Phase 2 rollout | Extraction and planning used temporary restrictions during development. Phase 2 now supports all those policies, so the restrictions no longer apply. | none |

### stand-in schema deviation

These differences apply to the local schema. The WAMN module needs an explicit mapping for each one.

| No. | Default | Behavior | Affects |
| ---: | --- | --- | --- |
| 20 | Open status | Four extra `open` flags cover purchase releases, sales releases, work operations and work operation lines. Releases also use `closed`, and cancelled releases carry neither flag. | quantities, coverage, allocation |
| 36b | Migrations 0001 and 0002 | Migration 0001 names the constraints on release status flags and stores the shared timezone in `system_setting`. Migration 0002 uses `completed` for successful simulations. Historical MRP runs keep their dates without a timezone field. | dates, firm planned orders |

## WAMN adaptation notes

WAMN replaces the operational tables and posting commands that the proof of concept supplies.
The planning engine still takes only a `PlanningSnapshot`.
The [WAMN adaptation guide](docs/wamn-adaptation.md) maps the replacements, explains the module boundaries and lists open questions.

## Known limits

- The factory simulation has [its own limits](docs/plan/wamn_sim_v0_1.md#12-limits).
- With `material_scope = 'operation'`, a job can start and then wait for the parts of a later operation.
- The scheduler plans transfers without trucks and without loading capacity. Any number of transfers can leave at the same time.
- Even if the goods are ready, a transfer never leaves before its planned dispatch date.
- We measured MRP runs with up to 10 million planned orders with capacity planning off.
  With capacity on, we measured MRP and the scheduler with up to 1 million planned orders (471,607 production orders).
- MRP assumes unlimited capacity by default. With capacity on, it books daily hours in one pass.
  Two operations of a lot can be days apart if a work center is full.
  It leaves station assignments to the scheduler. Late inputs can delay projected availability without changing bookings.
- MRP does not divide demand among sources by quota.
- The standard cost has one unit cost for each item, without a price for each vendor, without freight and without the cost of storage.
- Retention. The engine cannot prune a terminal run with output rows. The guards protect immutable output without a blanket `DELETE` exception. Only a [clear](#clear-and-start-again) deletes runs, and always all of them.
- Future orders. With capacity on, a committed order beyond the calculation horizon keeps its open inputs even if no current sale needs its output.
  Other future reservations still withhold supply. A cancelled allocation cannot hide a required input whose gross quantity rounds to zero.
- With capacity off, extraction can miss inputs for needs that arise during planning.
  A reserved pump needs a motor on D2. With a D1 horizon, the planned motor needs a gear.
  The snapshot can include the gear receipt without the existing gear job’s steel input.
- Inputs of unused jobs. A D2 purchase covers a retained D3 motor need. A D3 motor job still needs a
  gear. The planner plans that gear with either a D1 or a D3 cutoff. Extraction keeps the job's
  demand to avoid repeating the planner's supply matching.
- Overdue operations. Opening stock counts as on time for input coverage, and its peg stays undated. For job completion, the planner counts working days from the input need date to Day 0 as delay.
- Scrap exhaustion. An order calls for 10 outputs and 11 gross input units. After the plant builds 5 outputs and consumes all 11 input units, the remaining 5 outputs show zero input demand. If the job needs more material, record it on the work order.
- The planner rejects more than 100,000 lots for one item at one site on one MRP due date. Dividing a need into several lines on that day does not raise the limit.
  Each lot counts on the first date it covers, even when some of its units cover later dates. A source that loses the comparison uses no lots.
  The generator checks dated demand for each day separately, including parts. It still uses grouping periods to estimate setup hours.
- POQ refill sizing counts free stock on the check day. It misses the loss of unused units when a lot expires later in the window.
- With combination off, a lot for a later need can arrive first. A make source can finish a small lot before a larger lot.
  A faster buy source can also become valid between two needs.
  The planner then orders from the slower source for the earlier need and from the faster source for the later need.
  After conversion, the next run can assign the faster receipt to the earlier need and order again for the later need.
- At an exact rounding tie, lead time estimates for a planned lot and an existing work order can differ by one day.
  At 1,500 units per hour and 8 hours per day, a planned lot of 12,000.000006 units takes 1 day.
  The work order takes 2 days. Both estimates give 1 day for 12,000.000005 units and 2 days for 12,000.000007 units.
- Extreme conversion rates. A whole reservation can convert exactly even though one part cannot. If either part needs rounding, the posting names the allocation line and rolls back. For example, a rate of `1.0000000000000000000000000001` prevents a withdrawal of `0.1` base units from one reserved unit.
- Decimal limits in the stand-in postings. Both the quantity and the rate determine how many digits the product needs. A large quantity times a rate with eleven decimal places can exceed the precision of `rust_decimal`. For example, `999999999999.999999 * 0.99999999999 = 999999999989.99999900000000001`. The posting rejects this inexact conversion. An intermediate balance can exceed the limit despite a representable total. The order of withdrawals can affect success, and a later extraction can reject a posted balance. WAMN replaces the stand-in postings.
- PostgreSQL rounds excess fractional digits on assignment to `numeric(18, 6)`. Before writing, the persistence layer of `wamn-mrp` rejects any planning result with a quantity that the type cannot store exactly.
- Extraction reads the full forecast history for each planned node. Until WAMN archives old buckets, that history grows without limit.
- The stand-in stores cumulative fulfillment on the sales line. Extraction attributes it to closed releases first, then open releases in schedule order, then the line remainder.
- `reschedule_in` and `reschedule_out` show eligible outstanding supply in `scheduled_qty`. This
  excludes quantities reserved beyond the horizon and can differ from the full open receipt. Date advice
  leaves `suggested_qty` empty.
- The engine omits rescheduling advice for uncertain, dispatched, frozen or entirely unassigned receipts. The engine also omits date advice without a working receipt date on or after Day 0.
- A planner can still firm a planned order after someone cancels the original demand. Run planning
  again to see operational changes before firming.
- The stand-ins lack revised arrival estimates and a full inventory ledger. After conversion, a policy change can shift usable availability.
