# Project Instructions for AI Agents

This file provides instructions and context for AI coding agents working on this project.

<!-- BEGIN BEADS INTEGRATION v:1 profile:minimal hash:1105d646 -->
## Beads Issue Tracker

This project uses **bd (beads)** for issue tracking. Run `bd prime` to see full workflow context and commands.

### Quick Reference

```bash
bd ready              # Find available work
bd show <id>          # View issue details
bd update <id> --claim  # Claim work
bd close <id>         # Complete work
```

### Rules

- Use `bd` for ALL task tracking — do NOT use TodoWrite, TaskCreate, or markdown TODO lists
- Run `bd prime` for detailed command reference and session close protocol
- Use `bd remember` for persistent knowledge — do NOT use MEMORY.md files

**Architecture in one line:** issues live in a local Dolt DB; sync uses `refs/dolt/data` on your git remote; `.beads/issues.jsonl` is a passive export. See https://github.com/gastownhall/beads/blob/main/docs/core-concepts/sync-concepts.md for details and anti-patterns.

## Agent Context Profiles

The managed Beads block is task-tracking guidance, not permission to override repository, user, or orchestrator instructions.

- **Conservative (default)**: Use `bd` for task tracking. Do not run git commits, git pushes, or Dolt remote sync unless explicitly asked. At handoff, report changed files, validation, and suggested next commands.
- **Minimal**: Keep tool instruction files as pointers to `bd prime`; use the same conservative git policy unless active instructions say otherwise.
- **Team-maintainer**: Only when the repository explicitly opts in, agents may close beads, run quality gates, commit, and push as part of session close. A current "do not commit" or "do not push" instruction still wins.

## Session Completion

This protocol applies when ending a Beads implementation workflow. It is subordinate to explicit user, repository, and orchestrator instructions.

1. **File issues for remaining work** - Create beads for anything that needs follow-up
2. **Run quality gates** (if code changed) - Tests, linters, builds
3. **Update issue status** - Close finished work, update in-progress items
4. **Handle git/sync by active profile**:
   ```bash
   # Conservative/minimal/default: report status and proposed commands; wait for approval.
   git status

   # Team-maintainer opt-in only, unless current instructions forbid it:
   git pull --rebase
   git push
   git status
   ```
5. **Hand off** - Summarize changes, validation, issue status, and any blocked sync/commit/push step

**Critical rules:**
- Explicit user or orchestrator instructions override this Beads block.
- Do not commit or push without clear authority from the active profile or the current user request.
- If a required sync or push is blocked, stop and report the exact command and error.
<!-- END BEADS INTEGRATION -->


## Build & Test

```bash
docker compose up -d --wait   # start Postgres 19 on 127.0.0.1:55432
scripts/gate.sh               # fmt, clippy -D warnings, and all tests
cargo test -p mrp-core        # pure tests, no database
cargo test -p wamn-mrp        # database tests, need DATABASE_URL
cargo bench -p mrp-core --bench plan --features test-util
DATABASE_URL=postgres://wamn:wamn@127.0.0.1:55432/wamn cargo bench -p wamn-mrp --bench pipeline --features test-util
```

- `scripts/gate.sh` starts the container and sets a default `DATABASE_URL`. The default is in `.env.example`.
- The build needs no database. Database tests use `#[sqlx::test]`, which creates one database for each test.
- The pipeline benchmark creates and drops a scratch database. The user in `DATABASE_URL` needs permission to create databases.
- The toolchain is stable Rust (`rust-toolchain.toml`), edition 2024.
- If you need Python, use `uv run python`.

## Architecture Overview

Material requirements planning (MRP) determines what to buy, make or move and on which dates.
This proof of concept implements Phase 1 and Phase 2 of the MRP document.
Phase 2 adds forecast consumption, safety stock, reorder points, fixed and period order quantities, time fences, and rescheduling advice.
See [README.md](README.md) for the demo, regression suite, benchmarks and planning defaults.
See the [WAMN adaptation notes](docs/wamn-adaptation.md) for catalog differences and open questions.

The specification lives in `docs/plan/`.

`wamn_mrp_v2_3.md` defines the engine, the `wamn_mrp` tables, and the regression table.
`wamn_schema_v0_101.md` defines the base catalog and the operational tables that the engine reads.
`wamn_sched_v0_8.md` defines production scheduling and the scheduling tables.
`wamn_sim_v0_1.md` defines the factory simulation, its formulas and its limits.
`wamn_promise_v0_1.md` defines available and capable to promise.

The MRP engine has three stages with a strict boundary.

1. Extract. `wamn-mrp` reads Postgres in one `REPEATABLE READ READ ONLY` transaction and builds a `PlanningSnapshot`.
2. Plan. `mrp-core` computes `plan(&PlanningSnapshot) -> Result<PlanningResult, PlanError>`.
3. Persist. `wamn-mrp` assigns UUIDs, writes the `mrp_*` rows, and controls publication, firming, and conversion.
   Write planned orders first, then supplies, requirements, pegs and messages.
   Each supply that the run uses has one `mrp_supply` row. Include the run ID in joins between output tables.

In production, only `wamn_mrp::run()` can write and publish a plan.
The `test-util` feature exposes individual stages and run handles for tests and benchmarks.
All sites share one planning timezone. During an authoritative run, `set-timezone` fails.

The repository separates planning, database access, and migrations.

- `crates/mrp-core/` is the pure planning library. It has no database, no network, no clock, and no async code.
- `crates/mrp-core/src/capacity.rs` and its submodules reserve existing hours and place make lots by work center and day when capacity planning is on.
  `capacity/by_date.rs` gives hours to the lots after netting, the latest need first. Netting must not read the hours of other work.
  `net/material.rs` nets by day and assigns stock and orders by MRP due date.
  Count at most 100,000 planned lots per item, site and MRP due date across all pools, including refills and fixed batches. The number of needs does not change this limit.
  Preserve the sizes of grouped lots across due dates. A discarded source uses no lots.
  For `combine_days`, find the source for the first day alone once per group.
  End the group before the first day for which that source is no longer valid.
  Keep the usual source choice for the group. POQ has its own rule.
  For POQ, reserve the minimum of each lot before calculating the first delivery date.
  Check dated generator loads by day, including the needs of parts.
- `crates/mrp-core/src/promise.rs` checks stock and tries sales on copies of the snapshot.
- `crates/mrp-core/src/pooling.rs` decides which items get the grouping window of a run. The extraction and the item settings of the simulation use this one rule.
- `crates/wamn-mrp/` is the Postgres layer and the `wamn-mrp` command.
- `crates/wamn-mrp/src/whole_units.rs` lists the stored quantities of items. Add each new column with a quantity of an item there, or to the list of columns that its test leaves out.
  A new posting locks the unit types with `lock_types` and checks its quantity with `posting_quantity`.
- `crates/sched-core/` schedules operations and verifies results in memory.
  The due date of a late planned order is the last receipt date in time for its first need. Only `schedule::due_date` in `mrp-core` has this rule. The simulation calls it, and `advisory.rs` and `convert.rs` call `schedule::stored_due_date`.
  `weekly_open_s` of a calendar comes from the normal week, never from the expanded intervals. Copy it if you cut or close a calendar. Otherwise days change the order of the rule `latest_start`.
  Set `without_due_time` if `due_at` is only the end of the horizon.
  `src/explain.rs` and its submodules explain a finite schedule. They read the finished result and never change a decision. The rules for sales there and in `wamn-sched/src/extract/sales.rs` are those of `wamn-planning-api/src/read/summary.sql`. Change both together.
- `crates/wamn-sched/` reads scheduling inputs, stores results and provides the `wamn-sched` command.
- `crates/wamn-import/` writes import documents with business numbers into the tables. `apply` is the live import with its lock. `fill` needs an open transaction, takes no lock and also works on temporary tables of the same names.
- `crates/wamn-planning-api/` serves the planning data and actions as JSON over HTTP. It has no planning or scheduling logic.
  If a migration changes a table, rebuild `docs/openapi.json` with the `make_openapi` example.
  To make a catalog record editable, add it to `src/import/records.rs` and rebuild the document.
  `src/clear.rs` deletes orders, items or everything. Give a new table with orders, stock, items or results a place in `src/clear/tables.rs`. A test fails for a table without a place.
  Orders go by rows. So a new table with orders or stock also needs a statement in `src/clear/delete.sql`, and each foreign key to it needs an index.
  `extract::catalog_faults` in `wamn-mrp` and `wamn-sched` collects the errors that refuse such an edit. Reuse the rules of a run there.
- `crates/cost-core/` calculates standard costs and `crates/sim-core/` runs the factory simulation. Both have no database.
- `crates/wamn-sim/` reads the start data, controls a simulation run, stores its results and provides the `wamn-sim` command.
  `crates/wamn-sim/src/manage.rs` cancels and deletes runs of any process. Each end of a run locks its `sim_run` row and obeys `cancel_requested_at`.
  A new result table needs a foreign key to `sim_run` with ON DELETE CASCADE and an index that starts with `sim_run_id`.
  Add a new simulation setting to `sim-core/src/settings.rs`, to the field list in `wamn-sim/src/settings.rs` and to the OpenAPI example.
  Also add it to the list in `sim-core/src/registry.rs`. That list has the label, the limits and the modes of each setting.
  `DEFAULT_PRIORITY_RULE` in `settings.rs` is the only place for the default priority rule of a new run. `Policy::new` keeps the rule of an old run.
  Read every item in a policy. A test needs at least one change. Count the base, each change and the combined policy for two or more changes against the limit of 1,000 cases across all conditions. Each policy allows 20 work centers with extra hours.
  A new run allows up to 200,000 entries in `item_settings.items`. Changes for a group or for all items do not count. For `vary`, count all written entries. Add the first policy’s entry count times the number of new policies. For a test, multiply the selected policy’s entry count by the number of test policies. Include the base, each separate policy and the combined policy if present. Add each requested change once, including updates and work center changes.
  A new item setting also needs its rule in `sim-core/src/item_settings.rs`. Such a rule changes only the inputs of the planner, never the costs or the factory.
  Also add it to `ItemEntry` in `settings/items.rs`, the change of a single item. `sim-core/src/proposals.rs` has the proposed changes. `wamn-sim/src/item_check/proposals.rs` fills their values from the run and the catalog, and `wamn-sim/src/test_run.rs` starts and reads a test of changes.
  A condition changes the data in `sim-core/src/conditions.rs`: `apply` for the planner and the sales, `factory` for the shop floor. Change both if a setting is real and planned. The costs must keep the stored data.
  `sim-core/src/extra_hours.rs` gives a policy with `extra_hours` its own factory, open hours and hours of MRP. Read them only with `StartData::factory_of`, `basis_of` and `inputs`, never from the condition or from `StartData::basis`.
  `longer_shifts` in `sched-core` is the only rule for the longer intervals.
  Count the schedules of a policy only with `RunSettings::plans`, and its MRP runs with `RunSettings::mrp_runs`. The totals and the progress count schedules. A replan that nobody calculates goes to `Progress::skip_replans`, so that the speed leaves it out.
- `crates/sim-core/src/charts.rs` records the values of days, sites, sales lines and items for charts, one value for each trial. Never store a statistic over trials there. Only the counted days change these values, also if the factory works on after them.
  Each run stores the stock of every item and the hours of every work center for every counted day. `sim_item_daily` has units * seconds and `sim_center_daily` has seconds, so a reader calculates each average and each percent from sums. Do not store a week, a total or a percent.
  `MAX_DAILY_VALUES` there is the only limit of these values. A run above it cannot start.
  For all chart limits, count at most the worker threads plus two cases in the queue and one in the writer. The library function `run` keeps and counts every case.
  Before sorting ordinary metrics or choosing distribution limits, check source counts with the limits from `charts.rs`. Automatic limits include hidden cases and trials.
  Check a complete report against the metric limit of 500,000 trial rows before loading it.
  `standard_run_s` of an `OperationRun` is its run time before the random factor. Keep it equal to `run_s` without the event, because then the efficiency must be exactly 100.
  `crates/wamn-sim/src/metric.rs` keeps the original metric list. Add measures and unit choices in `metric/units.rs`. Both reads use the same choices.
  Use the local day or the event date for a month. Never split a weekly total. Use elapsed seconds for time averages.
  A distribution can count each dimension with trial data. When counting policies or conditions, combine the class counts for each trial before calculating shares.
  Count generated sales periods across trials before filling zeros. Keep distinct orders in incomplete periods.
  Keep the original list and its limits separate from the extended list. The tests in `metric_periods.rs` cover the calendar and distribution rules.
  When a metric request becomes valid, check its values against the stored rows. Keep the fault check with another request that still fails.
  Combine the stored amounts of each trial before division. Never use current catalog data to decide whether historical quantities can be added.
  Old weekly item rows cover only some items. Use daily factory or site totals for stock shares without an item filter.
  Keep the original responses byte for byte. Do not add an endpoint for a chart. Rebuild `docs/openapi.json` after a change.
  `crates/wamn-sim/src/metric/compare.rs` compares each metric with a base. If a missing group of a new metric means 0, add the metric to `Metric::is_sum`. A metric from `sim_result` is never a sum there.
  A new result that old runs do not have is an `Option` in `TrialValues` and a column that can be null. Never read it as 0.
- After the counted days, a trial of the simulation works on in extra days until each due line is shipped. `Ledger::close` ends the books at the last counted day.
  Only the shipments of the due lines can use the extra days. A test in `sim-core/tests/extra_days.rs` compares all other values, so add each new value of a trial there.
  Data that is wrong only in the extra days shortens them and gives a warning. It must not prevent the run.
- `crates/wamn-sim/src/generate/` makes the generated orders and the generated opening stock of a simulation. Only `catalog.rs` reads the database. All other modules are pure.
  `profile.rs` has the average demand. `orders.rs` and `stock.rs` read the profile and never the rows of each other, and each one draws with its own seed and name.
  `POST /api/demo/demand` uses the same choice of items and the same draw. Do not change the order of the draws. Fixed digests in the tests show each change.
  `given.rs` turns the settings of a run into the rows of an extraction, and `start_choice.rs` fills the values of a preset. The start draws the orders before it stores the run, and the calculation draws them again.
- `crates/sim-core/src/open_orders.rs` turns the open orders of the start into the records of the world. `crates/wamn-sim/src/open_orders.rs` reads the progress of work orders with the SQL files of `wamn-mrp`. Return a fault with a reason for an order that cannot start, and never leave one out silently.
- `crates/wamn-sim/src/data_set.rs` stores uploaded orders and stock. `start_read.rs` begins the transaction that reads the start. With a data set, it hides the live tables of `ORDERS` or `STOCK` (`wamn-import/src/tables.rs`) behind temporary tables with the same names, so all queries of a live start work for the set.
  Run `DISCARD PLANS` after the last CREATE there. Without it, a cached statement reads the live rows in a later run. After it, the transaction is read-only, so no live row can change.
  A view or an SQL function never sees a temporary table. Do not read orders or stock through one in the start of a run.
  `data_set/rows.rs` fills the omitted values and has the checks that a foreign key makes for live rows, because a temporary table has none. The position of a table in `TABLES` there is a part of the IDs, so add a table only at the end.
  A new generator needs an entry in `GENERATORS` of `sim-core/src/settings/start.rs`, its own place in the registry, a value in each preset and its own name for the draw. It must not change the rows of the others.
  `wamn_mrp::Rows` replaces stored rows in an extraction. The simulation can supply generated rows. Shared scheduling uses the default to read live rows. The saved sales date choice is separate from `Rows`. If a new query reads orders or stock, check it against `Rows`.
  `tests/generated.rs` runs generated rows and the same rows in the tables. Both results must stay equal.
- `crates/wamn-sim/src/start.rs` reads and checks the start data of a simulation. `crates/sim-core/src/planner.rs` gives both planners the state of the simulated factory.
  Do not repeat a rule of `wamn-mrp` or `wamn-sched` there. Move such a rule to `mrp-core` or `sched-core`. The `row_23` and `row_24` tests compare both paths.
  `crates/wamn-sim/src/problems.rs` has the texts for data that prevents a run. Keep each message on one line, because the API shows only the first line of `error_message`.
  `crates/wamn-sim/src/message.rs` replaces IDs by business numbers in the message of a failed run. If an error can name another table, add the table there.
- `crates/sim-core/src/waits.rs` records what each operation, transfer and sale waited for. The main loop writes the records, and no decision may read them.
  If a new event makes units usable, call `Waits::arrived`. If it takes units out of the stock, call `Waits::take` before the world does. A debug build compares the records with the stock after each pass.
- `crates/sim-core/src/engine/late.rs` goes back from each late sale to its first order, and `late_days.rs` divides the late days between the steps. The booked days of a line are always its late days. An assertion checks each line.
  If you add a step, give it a rule in `normal_end`. An earlier input must never give a later end.
- `crates/sim-core/src/world/short.rs` has the rules for lost units. Only a lost unit can make a real order smaller, never a late date.
  Read the units in work with `Job::units()`. Use `Job::step` for the forecast from `mrp_core::open_job`.
  Use `mrp_core::qty::after_loss` for claims. A lower forecast alone never cuts a claim or a parent order.
  After a real loss, refresh the forecast even if the loss is zero. A later operation can need more parts.
  `FactoryData.whole_items` has the items with whole units and `FactoryData.made_items` the items that a site makes. A new calculation of a quantity must keep whole items whole. The `Log` of the sim-core tests checks it.
- `crates/sim-core/src/fixture/plant.rs` describes small plants for the simulation and for a database, and `fixture/changes.rs` compares two MRP runs of a plant.
  `crates/wamn-sim/tests/common/plant.rs` writes such a plant to a database and repeats there what the simulation does. `common/record.rs` records it. If you change a plant, both sides must stay equal.
- `migrations/0001_wamn_base_standin.sql` creates the base catalog stand-ins and lookup rows for MRP, the shift calendars, `work_center_shift_calendar` and `system_setting`.
- `migrations/0002_wamn_mrp.sql` creates the MRP tables and protects the output of finished runs.
- `migrations/0003_sched_base_standin.sql` adds the base catalog stand-ins for employees, equipment and production executions.
- `migrations/0004_wamn_sched.sql` creates the scheduling tables for resources, runs and results. It protects the output of finished runs.
- `migrations/0005_combine_days.sql` adds `combine_days` to the planning policy.
- `migrations/0006_plan_capacity.sql` adds capacity settings, the run switch, daily load tables and the `capacity_delay` message.
- `migrations/0007_capacity_buffer.sql` adds `capacity_buffer_days` and `max_plan_rows` to `system_setting`.
- `migrations/0008_max_days_early.sql` adds `max_days_early` to `sched_run`.
- `migrations/0009_material_scope.sql` adds `material_scope` to `sched_run`.
- `migrations/0010_sched_transfer.sql` creates `sched_transfer` and adds `sched_transfer_id` to `sched_exception_message`.
- `migrations/0011_planned_yield.sql` adds `start_qty` (units started) to work orders and to planned and firm planned orders.
- `migrations/0012_combine_days_setting.sql` adds `combine_days` to `system_setting` and `mrp_run`.
- `migrations/0013_cost.sql` adds unit costs, hourly rates, normal lots and the calculated table `item_standard_cost`. Only `calculate_standard_costs` writes that table.
- `migrations/0014_simulation.sql` creates `sim_run`, `sim_result` and `sim_item_cost` for the runs and results of the factory simulation.
- `migrations/0015_simulation_warnings.sql` adds `warnings` to `sim_run`.
- `migrations/0016_simulation_cancel.sql` adds the state `canceled` and `cancel_requested_at` to `sim_run`.
- `migrations/0017_simulation_charts.sql` creates `sim_daily`, `sim_site_daily`, `sim_line_result` and `sim_item_stock` for charts, adds `condition_number` and `condition_name` to the other results, adds the nullable `extra_days` to `sim_result` and protects finished simulations and all their results.
- `migrations/0018_simulation_cases.sql` creates `sim_case` for the end of each policy in each condition. It adds the speed and `start_data` to `sim_run`.
  If a migration adds a table with start data, add it to `wamn-sim/src/fingerprint.rs`.
- `migrations/0019_sched_explanation.sql` adds six tables with the explanation of a finite schedule and `explained` with the numbers of holders to `sched_run`. Keep these tables out of `SCHEDULING_RESULTS`, because the read of a whole run has a limit of rows.
- `migrations/0020_whole_units.sql` adds `whole_units` to `unit_of_measure_type` and the SQL function `open_need`.
- `migrations/0021_scrap.sql` adds `scrapped_quantity` to work orders and their operations, two results to `sim_result`.
  Read job inputs with `wamn_mrp::progress::Progress::parts`.
  `start_qty` never changes. The units in work are `start_qty - scrapped_quantity`.
- `migrations/0022_saved_stopped.sql` adds `saved_stopped` to `sched_run`. It is true if the limit of the explanation left some large holders without saved values.
- `migrations/0023_simulation_order_numbers.sql` adds the numbers of the order and of the line to `sim_line_result`.
- `migrations/0024_simulation_days.sql` creates `sim_item_daily` with one row for each item, site and case. Its arrays have all counted days. `sim_center_daily` has the same form for the hours of a work center. Nobody writes `sim_item_stock` any more. It keeps the weekly rows of old runs, and the metrics still read them.
- `migrations/0025_clear_order_indexes.sql` adds the indexes that a clear of orders needs for the foreign keys to orders, operations and receipt lines.
- `migrations/0026_simulation_live_order_numbers.sql` fills the numbers of 0023 for stored runs. A run now stores them for each order, so that they stay after a clear of orders.
- `migrations/0028_simulation_data_set.sql` creates `sim_data_set` for uploaded orders and stock. It has the rows of a set as one JSON document with business numbers, and no foreign key.
- `migrations/0030_vendors.sql` adds the price and the reliability of a vendor to `item_source`, and creates `vendor_performance` and `sim_vendor_result`.
  Read the price of a purchase only with `CostInput::price` or `CostBasis::price`. `sim-core/src/vendors.rs` has the choice between vendors and their values in a run. The choice changes only the planning inputs of a policy, never the estimated cost.
- `migrations/0031_simulation_late_days.sql` creates `sim_late_reason` with sums over all trials and `sim_late_line` with the steps of the worst trial of each line. A step has the ID of its work center without a foreign key.
- `migrations/0032_simulation_item_check.sql` adds `holding_cost_pct` to `system_setting` and creates `sim_item_check` and `sim_center_week`. They have only numbers that nobody can calculate later.
  `crates/sim-core/src/problems.rs` has all rules and limits of the problems. `crates/wamn-sim/src/item_check.rs` calculates the money and the problems at each read, so never store them.
- `migrations/0033_simulation_held_hours.sql` adds the nullable `held_seconds`, `gap_seconds` and `late_days_behind` to `sim_center_week`.
- `migrations/0034_simulation_proposal_values.sql` adds three nullable values to `sim_item_check` that two proposals need. Null means an older run, never 0.
- `migrations/0035_scheduled_means_firm.sql` adds MRP dates and the settings for grouping, tolerance, capacity periods and firming.
  Publication firms a job when its first operation has a slot in the firm window.
  Until the schedule gives the job an end, MRP keeps its due date.
  Count open shifts of the booked station from the actual start to the snapshot. Use the work center only when no station is booked.
  Split published slots and daily loads at the first local midnight. If the clock skips midnight, use the first instant of the day.

- `migrations/0036_supply_links.sql` stores `supply_links` on the system and the schedule.
  Use `mrp_core::shared::pools` for live balances after hard allocations.
  In `sched-core`, `shared.rs` tracks free units by item, site and pool.
  Use `material::resolve` for hard links and for all links in fixed mode.
  In MRP, sort the remaining forecast last on each day. Fixed links follow the requirement IDs.
  In the simulation, use `Engine::free_for` for early starts and sales outside the schedule.
  Keep the warnings for undated sales and missing operations in extraction. Both supply modes use the same operation warning.
  Keep `priority_due_date` readable in stored runs. Reject it for new schedules and simulations.

- `migrations/0037_simulation_cases.sql` removes the results when a simulation fails or ends as canceled.
  In `sim-core/src/runner.rs`, reserve the rows when a case starts. In `wamn-sim/src/engine.rs`, queue at most two cases and write each in its own transaction.
  The writer takes `FOR KEY SHARE` on the running row. Progress and cancel can pass it. The end and recovery take `FOR UPDATE` before cleanup.
  Read result rows only for completed runs. Check `MAX_REPLANS` in `sim-core/src/settings.rs` before narrowing the count.

- `migrations/0038_simulation_metric_facts.sql` saves optional facts. Read historical units, types, demand and rates only from the run.
  `wamn-sim/src/facts.rs` writes shared keys in `sim_run.recorded_metric_facts` and case keys in `sim_case_recording.recorded_metrics`.
  A missing key means that the recording is unavailable. Only a complete recording can give zero for an absent row.
  Give each recording its own `Budget` in `sim-core/src/recording.rs`. Divide case limits once before starting workers.
  Pass case rows through `recorded_cases`. Save them with the case and warn once per missing recording with the number of affected cases.
  Check stock units only for selected days. Use the same group for the days of supply calculation and its `coverage_basis`.
  The new rows cascade through `sim_case`. Shared rows belong to case (1, 1). Keep the original result rows unchanged.

- `migrations/0039_simulation_sales_release.sql` saves `sales_releases` per case. Read the owner from `sim_line_result` or `sim_sales_release_owner`.
  Keep the shipment day separate from the exclusive end of overdue time. A midnight shipment belongs to the new day and can close the previous day.
  Use the open sales at book close and `stats::shipped_late_on`. Extra days change neither array.
  Round shipped value once per site and day before adding periods. Count hidden cases in the distribution limit for every release unit.
  In `metric/read/releases.rs`, use start and end events for overdue balances. Keep earlier due releases in the base after a date filter.

- `migrations/0040_simulation_center_details.sql` records `center_details` in `sim_center_detail`.
  Use the same order as `sim_center_daily`. Count open stops once per station for the factory.
  Use the original weeks for older runs. Never split a week across months.
- `migrations/0041_simulation_purchase_cost_days.sql` records `purchase_days` in `sim_purchase_day`.
  Count orders on issue, performance on first receipt and money on arrival.
  Check the vendor population even when there are no purchases. Keep factory periods with zero orders.
  Keep `job_reasons` and `scrap_days` independent in `sim_site_cost_day`. Test each key before reading its arrays.
  Use operation end for lost units and job completion for loss value. Keep the original undated totals.

- `migrations/0042_simulation_line_reasons.sql` records `line_reasons` in `sim_line_reason`.
  Combine the positive bookings of each line, reason and trial. Keep all reasons in the base of `days_pct`.
  Use the first need date and sales dimensions from `sim_line_result`.
- `migrations/0043_simulation_item_activity.sql` records `item_orders` and `order_periods` separately.
  Use the original quantity when the order becomes real. Use the operation start for setup.
  Record before extra days. Include open jobs and transfers until completion, dispatch or cancellation.
  Keep a midnight reduction on or after the placement date. Require both recordings in one completed case for the share.
  Count zero orders for a policy or condition with no row in a selected group.
  Sort line bookings by trial, line and reason before returning a case.
  Count eligible orders once per period. Keep plan changes and item supplies in separate recordings with their own limits.

- `migrations/0044_simulation_item_supply.sql` stores `plan_changes` and `item_supplies` independently.
  Use the comparisons in `OrderBook::planned` before combining pools. In `sim_plan_change`, store trials within days.
  Use the arrival date for purchases and transfers in `sim_item_supply_day`. Use the completion date for jobs.
  Keep zero-output costs. Sum unrounded amounts before division. Only actual cost includes the carried cost of parts.
  Register plan units even for zero days. Share supply groups only across selected trials.
  Apply the row limit to trial statistics that pooled reads cannot return.
  Keep the original pooled reads on `sim_item_cost`. Check saved base units for quantities and unit prices.

- `migrations/0045_simulation_recording_checks.sql` rejects negative counts, durations and quantities.
  A null maximum delay still means no late deliveries.
  An empty factory has complete job and scrap recordings. A chart limit can omit site rows in a factory with items.
  Mark shared facts at the end of the first case transaction so that progress and cancellation can pass.
  Reserve shared stops only for duplicate weeks. Charge temporary order events to their own recording before allocation.
  Use day_starts.sql for the first instant of each date. A skipped date has zero seconds in the daily arrays.
  Check saved units across policies for `distance_to_best`. Hidden trials set class limits but do not add answer groups.

- `migrations/0046_sales_date.sql` adds `sales_date` to `system_setting` and `mrp_run`.
  Use `sales_line_date` for sales lines. Releases keep `scheduled_at`.
  Fixed links use stored MRP need dates. Shared scheduling reads live dates with the sales date choice of the published MRP run.
  A simulation saves one choice for all policies.

- `migrations/0047_operation_yields.sql` stores operation and component yields.
  Save routes with losses in `mrp_run_operation`. Save every input line of a planned job in `mrp_run_component` once per run, including lines through phantoms.
  If a part has no saved row, refuse firming and ask for a new MRP run.
  Firm orders use their own operations and lines even after the original run or a component disappears.
  In the simulation, load firm orders and work orders from their own input lines. Only CSV work orders take parts from the current BOM.
  Use `mrp_firm_operation` for the saved steps and `mrp_core::open_job` for the forecast.
  Limit an open loss to posted loss plus unprocessed units. Extra good units become free at receipt.
  Policy settings `operation_yield_pct` and `component_yield_pct` affect only planning and need no events.
  Apply `variable_consumption_pct` first on enabled lines, then `random_scrap_pct` to stored losses.
  Draw separately for each operation and line. Round once at the end.

- `migrations/0048_firm_sales.sql` adds `firmed_at` to sales lines and releases.
  A firm line always uses its promise. A release keeps its scheduled date.
  Keep `Extracted::firm_sales` beside the snapshot for CTP. Give no priority to firm sales in MRP.
  Lock planning control, orders, lines and releases in that order. Unfirm a line before editing its protected values.

### Scheduling milestone 3

`wamn-sched run` publishes a finite schedule without changing work orders or their operations.
Keep ejected orders outside the snapshot. Store their unscheduled operations and `invalid_data` messages with the result.
They add no bookings or load.
Set both `sched_order_id` and `operation_schedule_id` for operation messages.
Set only `sched_order_id` for order faults, including header faults and a BOM with no active operation.
For a capacity overload, leave both IDs null and name the resource or group.
If a direct predecessor is unscheduled, report `predecessor_unscheduled` for the waiting operation.
When the engine reports `material_unavailable`, name the ejected supplies in the message.
Use `--fail-fast` to fail on the first order error. Configuration errors always fail the run.

## Conventions & Patterns

### Specification

- Do not edit the documents in `docs/plan/`, except when the owner orders it.
- If the code and the specification disagree, the code is wrong.
- If the specification is ambiguous, use the conservative reading and record it in the beads issue.

### Determinism in mrp-core

- The same snapshot gives the same result for every order of the input rows.
- Do not let `HashMap` or `HashSet` order reach the output. Use `BTreeMap`, `BTreeSet`, or a sort with a stable key.
- Do not read the clock or random numbers. All dates come from the snapshot.
- Create run-local ids from sequential counters in a deterministic order.
- `mrp-core` depends only on `rust_decimal`, `chrono`, `serde`, and `thiserror`.

### Quantities and dates

- A quantity is a `rust_decimal::Decimal` in the base unit of the item UOM family. Do not use floats.
- Use checked arithmetic. Multiply before you divide.
- Round half-up to 6 decimal places one time, at the final requirement. For an item with whole units, round up to a whole number one time.
- A date is a `chrono::NaiveDate`. An unknown date is `None`.

### Rust

The rule ids refer to the Pragmatic Rust Guidelines.

- An error is a struct with a private `ErrorType` enum, a `Backtrace`, and `is_*()` helper methods (M-ERRORS-CANONICAL-STRUCTS). `PlanError` follows this rule.
- Bad input is an error. A detected programming bug is a panic with a helpful message (M-PANIC-ON-BUG, M-PANIC-MESSAGE).
- Use `assert!` with a message for internal invariants. Do not use `unwrap` or `expect` on values that come from input.
- If the code has no receiver, use a regular function (M-REGULAR-FN).
- Do not define a prelude and do not use glob re-exports (M-NO-PRELUDE, M-NO-GLOB-REEXPORTS).
- Override a lint with `#[expect(..., reason = "...")]`, not with `#[allow]` (M-LINT-OVERRIDE-EXPECT).
- Each public type implements `Debug` (M-PUBLIC-DEBUG).
- Each public item has rustdoc. The first sentence is one line (M-FIRST-DOC-SENTENCE).
- Test helpers that other crates use are behind the `test-util` feature (M-TEST-UTIL).
- Integration tests are in `tests/` (M-INTEGRATION-TESTS).
- A test asserts behavior, not a copy of the implementation (M-TAUTOLOGICAL-TESTS).
- Name each regression test after its row in the MRP document: `row_NN_*`.
- Use `TryFrom` for a narrowing cast, not `as`.
- Library code does not print (M-LOG-NOT-PRINT). The `wamn-mrp` command prints its results.
- The `wamn-mrp` library has its own error struct. The command can use `anyhow` (M-APP-ERROR).

### Database

- Use sqlx with runtime queries. Do not use `sqlx::query!` or other macros that need a database at build time.
- In the stand-in tables, keep the names, types, and lookup conventions of the base catalog.
- Take row locks in one fixed order. An MRP coordination transaction (admission, publication, firming, conversion) locks `mrp_planning_control` first. The operational stand-in transactions in `ops.rs` do not take that lock.
- Unfirming (`undo.rs`) also locks `mrp_planning_control` first. The save of a run holds `FOR KEY SHARE` on the firm orders that it names, so lock them `FOR NO KEY UPDATE` there.
- Scheduling admission locks `sched_planning_control` first. Publication locks `mrp_planning_control`, then `sched_planning_control`, then the `mrp_run` table and the `sched_run` row.
- Each read of start data begins with `LOCK TABLE mrp_run IN ACCESS SHARE MODE`, before its first query. A clear uses TRUNCATE and takes the exclusive lock on `mrp_run` first, so no read sees a mix of old and empty tables. Use `wamn_mrp::extract::begin_read`. `wamn-sched` repeats the statement.
- A clear takes its locks in this order: the advisory lock of the import, `mrp_planning_control`, `sched_planning_control`, the tables `mrp_run`, `sched_run` and `sim_run`, then `item_source`.
- Lock rows within each table in ascending UUID order.
- A build and a loss lock their rows `FOR NO KEY UPDATE` in this order: work order, operations, input lines, unit types, items, reservations, inventory.
- Convert each quantity to the family base unit during extraction, before aggregation.
- Keep the foreign keys to demand sources, supply sources and converted order headers. If a source disappears after extraction, let persistence fail.
- In `validate_result`, reject hard pegs on free stock and planned demand that disagrees with the order type.
