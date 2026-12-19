# WAMN material requirements planning (MRP)

## What this is

Material requirements planning (MRP) determines what to buy, make or move and on which dates. This engine matches demand with supply at each site. It shows how a late part can delay an assembly and a customer order.

## Status

This proof of concept (POC) implements Phase 1 and Phase 2 of the [MRP document](docs/plan/wamn_mrp_v2_3.md). Phase 3 and WASM fall outside its scope. PostgreSQL tables stand in for the [WAMN base catalog](docs/plan/wamn_schema_v0_101.md).
All 749 workspace tests pass. The [regression suite](#regression-suite) covers 29 numbered scenarios and the fixes from the first external review and its follow-up.

## Quick start

Use stable Rust with rustfmt and Clippy, Docker Compose, Bash and awk. Run the commands from the repository root in one shell.

The gate runs rustfmt, Clippy with warnings as errors, and all workspace tests. It starts PostgreSQL 19. If you omit `DATABASE_URL`, the gate uses the URL in [.env.example](.env.example). Each database test creates its own database.

```bash
docker compose up -d --wait
scripts/gate.sh
```

The demo creates a separate database on the same server. The seed command requires an empty item table. For another demo in the same shell, choose a fresh database name.

The demo turns two proposals (suggested orders) into real orders in this database. A commitment records a proposal that a planner accepts. The commands read the generated identifiers from the demo output.

```bash
cargo build -p wamn-mrp
export PATH="$PWD/target/debug:$PATH"
demo="mrp_demo_$$"
docker compose exec -T postgres createdb -U wamn "$demo"
export DATABASE_URL="postgres://wamn:wamn@127.0.0.1:55432/$demo"
wamn-mrp migrate
wamn-mrp set-timezone UTC
wamn-mrp seed-demo --as-of 2026-01-05
wamn-mrp run --snapshot-at 2026-01-05T08:00:00Z
wamn-mrp show
pump=$(wamn-mrp show | awk '$2 == "PUMP" && $5 == "work" {print $1}')
accepted=$(wamn-mrp accept "$pump")
echo "$accepted"
job=$(echo "$accepted" | awk '$1 == "Commitment" {print $2}')
wamn-mrp convert "$job"
wamn-mrp convert "$job"

bearing=$(wamn-mrp show | awk '$2 == "BEARING" && $5 == "purchase" && $6 == 10 {print $1}')
purchase=$(wamn-mrp accept "$bearing" | awk '$1 == "Commitment" {print $2}')
wamn-mrp convert "$purchase"
wamn-mrp run --snapshot-at 2026-01-05T10:00:00Z
wamn-mrp show
wamn-mrp simulate --snapshot-at 2026-01-05T11:00:00Z
```

## The wamn-mrp command

The command reads `DATABASE_URL` or accepts `--database-url`. A snapshot captures the planning inputs at one instant. The authoritative run supplies the current published plan.

- `migrate` applies pending database migrations (schema changes).
- `set-timezone NAME` stores one PostgreSQL timezone name for the database. During an authoritative run, the command fails.
- `seed-demo` loads two sites and their orders. Use `--as-of` to choose the first planning day.
- `run` plans all sites and attempts to publish the result.
- `simulate` saves a plan without publishing it. Use `--subsidiary` with a subsidiary identifier to limit the scope.
- `show` displays the current plan. Use `--run` for a specific run or `--commitment` for one commitment and its origin.
- `accept PROPOSAL_ID` freezes a proposal from the current plan or returns its existing commitment.
- `convert COMMITMENT_ID` creates or retrieves the purchase, work or transfer order for that commitment. If the new order changes availability, the command prints the frozen date and the new date. For a new work order, it also prints one line for each fallback assignment. Retries return the order without repeating these notices.

Both planning commands accept `--snapshot-at` for the planning instant and `--horizon-days` for the display period (default 180 days).
The instant sets the planning date and reservation expiry boundary. Extraction reads current database rows and selects the `baseline` forecast scenario by default.
Use `--snapshot-file` with a new local path to save the inputs.

### Read the demo

These excerpts use identifiers from a scratch database. Each peg links a quantity of supply to a requirement. Coverage measures how much demand supply meets.

The first `run` publishes six proposals. In `show`, the plant expects ten bearings on January 15, one day after assembly needs them. The projected pump delivery moves from January 19 to January 20.

```text
Run 01a28d93-d89f-7521-9320-ed7d07aa11b6  status published  admission 1
Proposals 6  Requirements 7  Pegs 9  Actions 4  Warnings 0

ID                                    Item     Site                    Type      Qty  Release     Receipt     Available   Projected
01a28d93-d8fc-74aa-b1ae-58881dfb59e9  BEARING  PLANT Plant             purchase  10   2026-01-05  2026-01-15  2026-01-15  2026-01-15
01a28d93-d8fc-74aa-b1ae-5886f6512417  PUMP     PLANT Plant             work      10   2026-01-14  2026-01-17  2026-01-17  2026-01-18
01a28d93-d8fc-74aa-b1ae-58852ece1acc  PUMP     DC Distribution Center  transfer  10   2026-01-17  2026-01-19  2026-01-19  2026-01-20
```

The planner accepts the plant work proposal for ten pumps. The `accept` output identifies the original snapshot. The first `convert` creates a work order. The retry returns the same order.

```text
Commitment 01a28d94-0422-7157-a240-d3c43d0923b9  created true
Origin run 01a28d93-d89f-7521-9320-ed7d07aa11b6  snapshot at 2026-01-05T08:00:00Z
Order 01a28d94-06c7-773e-9ea8-20667d4ec425  type work  created true
Order 01a28d94-06c7-773e-9ea8-20667d4ec425  type work  created false
```

The demo also accepts and converts the purchase of ten bearings. The second `run` leaves four proposals. In `show`, one work order supplies the transfer without duplicate pump supply.
The work order still requires all 20 bearings and 10 rotors. The rotor proposal still requires 10 shafts.

```text
Proposals 4  Requirements 7  Pegs 9  Actions 5  Warnings 0

Requirement ID                        Demand type                Demand ID                             Item     Site                    Demand pool  Need        Qty  On-time  Late  Uncertain  Uncovered  At risk  Projected coverage  Pegged supply
01a28d94-0955-7658-b45a-4856db0c54a1  planned_work_order         01a28d94-0955-7658-b45a-484dc95b04cd  SHAFT    PLANT Plant             COMMON       2026-01-12  10   10       0     0          0          no       2026-01-12          planned_order
01a28d94-0955-7658-b45a-4854a67f214f  work_order_operation_line  01a28d94-06cb-7326-a190-2f1ab5335102  BEARING  PLANT Plant             COMMON       2026-01-14  20   10       10    0          0          yes      2026-01-15          inventory, purchase_order_line
01a28d94-0955-7658-b45a-48530844e9fb  work_order_operation_line  01a28d94-06ca-7edf-ad0c-9cfc9b546917  ROTOR    PLANT Plant             COMMON       2026-01-14  10   10       0     0          0          no       2026-01-14          planned_order
01a28d94-0955-7658-b45a-4852fd3413a0  planned_transfer_order     01a28d94-0955-7658-b45a-484cf0caa9b6  PUMP     PLANT Plant             COMMON       2026-01-17  10   0        10    0          0          yes      2026-01-18          work_order
```

Finally, `simulate` completes without replacing the published plan.

```text
Run 01a28d94-0a75-76b7-baef-2e76c542d46a  status completed  admission 0
Proposals 4  Requirements 7  Pegs 9  Actions 5  Warnings 0
```

## Architecture

### Three stages and two crates

1. Extract. [wamn-mrp](crates/wamn-mrp/) reads PostgreSQL in one `REPEATABLE READ READ ONLY` transaction. It builds an immutable `PlanningSnapshot` and captures the acceptance counter.
2. Plan. [mrp-core](crates/mrp-core/) runs `plan(&PlanningSnapshot) -> Result<PlanningResult, PlanError>` in memory. It uses sequential identifiers within each run and needs no database, clock, network or asynchronous runtime.
3. Persist. `wamn-mrp` assigns database identifiers (UUIDs), writes the result under `mrp_run` and coordinates publication. The same crate owns the command, acceptance and conversion.

In production, only [`wamn_mrp::run()`](crates/wamn-mrp/src/run.rs) can write and publish a plan. The `test-util` feature exposes individual stages and run handles for tests and benchmarks.
The public function `persist::load_run` only reads results.

A sourcing graph links items to the parts and sites that supply them. The planner visits parents before children to calculate demand. Changing the input row order leaves the plan unchanged.
A separate dependency graph follows actual assignments, including old jobs. It carries delays back to customers without repeating supply selection.

### Database migrations

- [0001](migrations/0001_wamn_base_standin.sql) creates the operational stand-ins and lookup rows.
- [0002](migrations/0002_wamn_mrp.sql) adds calendars, policies, sources, forecasts, planning control, commitments, runs and output tables. It protects the output of finished runs.
- [0003](migrations/0003_simulation_and_planning_timezone.sql) adds `completed`, stores the planning timezone and names the release status constraints.
- [0004](migrations/0004_mrp_run_transitions.sql) prevents changes to run kind and reopening of finished runs. A published run can only become `superseded`.
- [0005](migrations/0005_planning_sites.sql) requires planning records to reference sites, including both ends of a transfer.
- [0006](migrations/0006_frozen_order_types.sql) requires the frozen fields of proposals and commitments to match the order type. Purchases need a vendor, work orders need a manufacturing revision and transfers need a distinct origin site.
- [0007](migrations/0007_output_insert_guards.sql) locks each distinct run once per output insert statement in ascending ID order. Updates and deletes keep their row guards.
- [0008](migrations/0008_immediate_output_foreign_keys.sql) restores immediate checks for the six output foreign keys that include the run ID.

If an insert names a missing run, PostgreSQL reports `23503` at the end of the statement.
If the run exists and its status differs from `running`, the insert guard reports `MR001`.
PostgreSQL rejects deletion of a referenced run immediately.

### Run control

A dedicated PostgreSQL session holds an advisory lock that admits only one authoritative run. During that run, a second authoritative request fails.
Admission assigns an increasing sequence number. Simulations can run concurrently with admission number zero. A successful simulation ends with `completed`.

Publication locks `mrp_planning_control`. The candidate needs both `admission_seq > published_admission_seq` and `base_acceptance_seq = last_acceptance_seq`.
Each new acceptance or conversion increments `last_acceptance_seq`. If either condition fails, only the authoritative candidate becomes `stale`.
Otherwise one transaction publishes the candidate, changes the current pointer and marks the previous plan `superseded`.

Day 0 is the local planning date at `snapshot_at`. Admission, extraction and conversion use `mrp_planning_control.planning_timezone`, initially `UTC`. Conversion maps dates to local midnight.
The timezone command requests the same advisory lock in shared mode. Simulations can still run concurrently.

## Planning behavior

### Phase 1. Core material planning

- Scope. A node pairs an item with a site. The planner separates demand pools (stock ownership groups) at each node.
- Sources. Each automatic route needs one effective source across the calculation period. A make route also needs one eligible bill of materials (BOM), the list of production inputs, and its revision.
- Horizons. The display horizon marks the end of the requested period. The calculation horizon extends it along supply routes so later demand can trigger releases inside the display period.
- Stock. Extraction converts quantities to each item family's base unit before adding them. Only active individual stock in eligible locations contributes free inventory.
- Orders. A scheduled release sets a date for part of an order line. Extraction reconciles all releases against the open line total and keeps any remainder on the line.
- Reservations. A hard allocation reserves supply for specific demand. Even during inspection or a delivery delay, active and unexpired reservations take precedence.
- Allocation order. Named releases take precedence over parent line claims. Other claims use remaining quantities in schedule order, with goods in transit first for transfers.
- Netting. Netting subtracts eligible supply from demand in date order. After on-time supply, the engine uses successive late receipts through the earliest attainable new supply date.
- Purchases. The vendor calendar controls lead time (time from release to receipt). If the vendor lacks a calendar, the destination site supplies one.
- Production. Each new order creates component demand at its attainable start on the plant calendar. Isolated components retain the parent pool. Other components use the common pool.
- Existing jobs. The engine reads remaining good output and open operation inputs, including manual lines. It never rebuilds those inputs from the current BOM.
- Future jobs. From demand inside the calculation horizon, extraction follows matched hard allocations through every work order and transfer awaiting dispatch. It keeps the outstanding inputs and their reservations at each level.
- Future inputs. For these work orders, inputs beyond the cutoff can use dependable purchases and goods in transit through the input need date. These later receipts stay out of ordinary demand matching and reorder calculations.
- Transfers. The source calendar controls dispatch, transit uses elapsed days and the destination calendar controls receipt. A zero-day transfer needs a shared working day within the 366-day search limit.
- Transfer demand. Only units awaiting dispatch need origin stock, in the same pool on the dispatch date. A transfer from outside a simulation scope needs no local origin supply.
- Scheduling. The engine works backward from need through destination processing and lead time. A required order start before Day 0 triggers `past_due_release` and forward scheduling from Day 0.
- Availability. The physical receipt date marks arrival. Stock becomes usable after the destination calendar allows the required processing days.
- Missing dates. Undated sales and dispatch needs use Day 0. Missing receipt dates stay unknown.
- Lot sizes. A lot is one order quantity. Lot-for-lot (`l4l`) covers the remaining shortage subject to minimum, maximum and multiple constraints.
- Splitting. The engine rejects impossible positive lot sizes before netting. It splits large orders into legal lots and reuses surplus on its availability date.
- Components. Gross demand includes a scrap allowance for expected loss. The engine multiplies before division and rounds each final requirement half-up once to six decimal places.
- Consumption. Actual consumption includes scrap. The planner applies no second allowance to frozen gross inputs.
- Phantoms. A phantom is a nonstock assembly. Its components inherit its need date and supply link without an intermediate order.
- Engineering holds. Items awaiting an engineering definition can use existing supply. The engine holds unassigned demand without generating orders from a generic BOM.
- Manual planning. Method `none` uses existing supply and reports shortages without automatic orders.
- Uncertain supply. A missing date or an overdue receipt without a credible revision prevents dependable coverage. A hard reservation still blocks replacement, and reserved inspection stock triggers `blocked_reservation`.
- Delay propagation. For existing work orders, the planner measures each input against its scheduled operation need date on the plant calendar. Only the largest delay shifts scheduled completion.
- Production time. Work commitments and work orders need production time even without material inputs. The planner adds the known remaining duration to the earliest attainable start. It adds receiving time once and respects the later of original and revised availability.
- Other dependencies. Proposed orders, commitments and transfers awaiting dispatch use the latest input date. The engine applies receiving time once and reports cycles as `dependency_cycle` with unknown dates.
- Reconciliation. Uncovered demand includes both unassigned quantities and uncertain pegs. Late or uncovered units put demand at risk, and any uncovered unit makes the full coverage date unknown.
- Acceptance. A planner can accept any current proposal independently. The engine freezes the lot and its actual component or dispatch requirements, then uses them on later runs.
- Conversion. Each firm commitment creates one operational order. Retries return that order, and subsequent runs use its remaining balances instead of the commitment.

### Phase 2. Repetitive manufacturing

- Forecast consumption. Open and fulfilled common pool sales reduce forecast buckets (dated demand estimates) for the same item and site. Each sale consumes the nearest buckets on or before its date first, then later ones.
- Forecast boundaries. Older buckets and sales beyond the calculation cutoff can affect matching. Extraction withholds reserved supply for those later sales, and the planner creates no requirements for them.
- Fixed order quantity (FOQ). The engine repeats the legal split of one fixed quantity until supply covers the shortage. Later demand can use the surplus.
- Period order quantity (POQ). The engine sizes the order for the largest cumulative deficit within the period starting on the need date. Each eligible receipt counts once.
- Reorder point (ROP). This threshold triggers one common pool decision after hard allocations and before free supply assignment. Inventory position equals free stock plus dependable open supply minus remaining demand due through Day 0.
- Reorder size. At or below the threshold, `foq` orders one fixed quantity and `min_max` orders the gap to maximum stock. Both apply lot constraints.
- Safety stock. This reserve targets a minimum free balance in the common pool after demand. Soft policy requests a refill without a shortage, and hard policy also reports the dated shortfall and recovery.
- Reserve refills. The planner counts dependable receipts through the attainable refill date once. Hard safety stock reports include items on engineering hold.
- Time fence. This interval blocks new releases before Day 0 plus the configured calendar days. Existing orders stay in place and lateness still uses the original need date.
- Expedite and defer. The engine subtracts processing time from the earliest assigned need, including hard reservations, to suggest a receipt date. It leaves assignments and coverage intact.
- Deferral dates. The destination calendar and receiving time determine availability after a deferral. From that day, the deferred units can support the hard safety stock floor again.
- Dampeners. A dampener suppresses small date changes. Only shifts beyond the directional threshold in calendar days trigger advice, at most once per eligible receipt or release.
- Excess. The engine reports unused receipts inside the calculation horizon. After delay propagation, it highlights better alternatives for review without moving assignments or cancelling orders.

If you build a snapshot directly for `mrp_core::plan`, supply complete POQ windows and full forecast history.
Include matching sales and buckets through the calculation cutoff plus each policy's lookback. See the [snapshot requirements](docs/wamn-adaptation.md#direct-snapshots).

## Regression suite

`cargo test --workspace` passes 407 tests in `mrp-core` and 342 in `wamn-mrp`, including five documentation tests. It reports zero failures and zero ignored tests.
The first review added 48 tests. The seven follow-up fixes added 10 more across the same groups.

- Planning. `plan` and `propagate` cover refill priority, stock for overdue operations and production time without material inputs. `regression` covers deferrals across weekends, safety stock until deferred availability and displaced receipts after acceptance.
- Extraction. `extract_horizon` and `extract_orders` cover nested POQ windows and forecast history. `extract_work_orders` covers rejection of future inputs whose gross quantity rounds to zero, including inputs with cancelled reservations.
- Posting and allocation. `ops` covers reservations across releases, exact reservation splits and totals independent of allocation ID order. `extract_allocations` covers unit conversion and the difference between transfers awaiting dispatch and goods in transit.
- Production. `extract_work_orders` covers manual jobs before and after progress. `regression_db` covers unstarted converted jobs, changes in receiving time and shortages across multiple future jobs.
- Run control. `publish` covers timezone changes and lock loss. Four documentation tests in `run.rs` make sure that production callers cannot compile code that bypasses `run()`.
- Schema. `schema_sites`, `schema_order_types` and `schema_mrp` cover site references, frozen order fields and output insert guards.

Section 5 of the MRP document defines 17 Phase 1 scenarios and 12 Phase 2 scenarios.
The 95 tests with `row_NN_` names include 56 pure tests and 39 database tests.
Each cell names one representative test in [mrp-core](crates/mrp-core/tests/) or [wamn-mrp](crates/wamn-mrp/tests/). A dash means that crate has no named test for the row.

| Row | Scenario | Pure test | Database test |
| ---: | --- | --- | --- |
| 1 | Wait for the earlier purchase receipt | `row_01_wait_for_the_earlier_receipt` | `row_01_wait_for_the_earlier_receipt` |
| 2 | Buy only the balance after a partial receipt | `row_02_buy_only_the_balance` | - |
| 3 | Reuse one minimum lot for two needs | `row_03_reuse_the_minimum_lot_and_explode_once` | - |
| 4 | Buy on time and report the distant receipt | `row_04_buy_on_time_and_flag_excess` | - |
| 5 | Split 12 into 6 plus 6 and reject impossible limits | `row_05_split_feasible_lots_and_reject_impossible_bounds` | - |
| 6 | Recover a late release and propagate the component delay | `row_06_delay_completion_from_the_attainable_release` | - |
| 7 | Retain the uncertain job peg without counting coverage | `row_07_uncertain_job_keeps_its_peg_without_coverage` | - |
| 8 | Replace overdue supply and respect inspection locks | `row_08_replace_overdue_receipts_but_respect_inspection_locks` | `row_08_blocked_stock_prevents_substitute_buy` |
| 9 | Build three and retain seven assemblies and fourteen motors | - | `row_09_partial_build_retains_only_open_receipts_and_inputs` |
| 10 | Follow historical jobs and detect a cycle | `row_10_follow_historical_jobs_and_detect_actual_cycles` | - |
| 11 | Delay only customers of the shared batch | `row_11_only_customers_of_the_delayed_batch_are_at_risk` | - |
| 12 | Reserve in transit first and delay only the dispatch leg | `row_12_only_undispatched_units_inherit_the_origin_delay` | `row_12_transit_first_limits_the_late_quantity_to_fifteen` |
| 13 | Move reservations to stock across units of measure | - | `row_13_receipt_rolls_reserved_pieces_before_free_stock` |
| 14 | Reserve named releases before parent claims | - | `row_14_explicit_release_wins_then_parent_uses_residual_fifo` |
| 15 | Hold the four units that still need engineering | `row_15_hold_the_uncovered_balance_without_exploding_the_generic_bom` | - |
| 16 | Preserve results across row orders and new identifiers | `row_16_shuffled_rows_give_identical_results` | `row_16_shuffled_inserts_and_fresh_uuids_preserve_business_results` |
| 17 | Serialize admissions and concurrent acceptance | - | `row_17_concurrent_claim_and_admissions_preserve_authority` |
| 18 | Reuse the second fixed lot | `row_18_foq_reuses_the_second_fixed_lot` | - |
| 19 | Order the peak deficit before a receipt | `row_19_poq_covers_the_peak_before_the_receipt` | - |
| 20 | Consume forecast around the sale date | `row_20_sale_consumes_forecast_backward_then_forward` | `row_20_sale_consumes_forecast_backward_then_forward` |
| 21 | Keep fulfilled sales and project demand separate | `row_21_fulfilled_sale_consumes_only_common_forecast` | `row_21_fulfilled_sale_consumes_only_common_forecast` |
| 22 | Trigger one fixed lot at the reorder point | `row_22_rop_at_the_point_orders_one_fixed_lot_once` | `row_22_rop_at_the_point_orders_one_fixed_lot_once` |
| 23 | Refill to maximum without a second reserve order | `row_23_rop_min_max_preserves_late_coverage_without_a_second_refill` | - |
| 24 | Refill soft safety stock once | `row_24_soft_safety_stock_refills_once_without_a_shortage` | - |
| 25 | Report a hard floor breach and recovery | `row_25_hard_safety_stock_reports_the_breach_and_recovery_separately` | `row_25_hard_safety_stock_preserves_customer_coverage` |
| 26 | Expedite only beyond the threshold | `row_26_expedite_only_beyond_the_in_dampener` | - |
| 27 | Defer to the first need less processing time | `row_27_defer_to_the_first_need_less_receiving_time` | - |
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

The benchmark applies the migrations and loads 500 product families with bulk SQL.
Each family has three item levels, a purchase order, a work order, ten sales lines and five forecast buckets.
The depot buys material and sends it to the plant. The two sites use different work calendars.
For a smaller workload, set `MRP_BENCH_FAMILIES=50` before the command.

After one warm-up run, the benchmark alternates between runs with and without the four output insert guards.
It changes the guards only in the scratch database and drops that database at the end.
Each time below is the median of three runs. The timers exclude setup, admission and changes to the guards.

The machine used an Intel Core i7-1185G7 at 3.00 GHz, 60 GiB of memory, Rust 1.100.1 and PostgreSQL 19.0 in Docker.

| Output insert guards | Extraction | Planning | Persistence and publication |
|---|---:|---:|---:|
| Row guards before 0007 | 112.629 ms | 407.798 ms | 4.336 s |
| Disabled before 0007 | 102.438 ms | 450.140 ms | 2.664 s |
| Statement guards after 0007 | 111.885 ms | 426.985 ms | 2.509 s |
| Disabled after 0007 | 107.739 ms | 425.131 ms | 2.522 s |

The row guards accounted for 38.6% of the original persistence time.
After migration 0007, the median persistence time fell by 42.1%.
The 13 ms difference between the two new medians was smaller than the variation between runs.
Every run wrote the same number of rows to each table.

```text
mrp_run=1 mrp_planned_order=48359 mrp_requirement=41432 mrp_pegging=51076 mrp_action_message=9079
```

## Decisions and defaults

### External review, pass 1

1. Retention. Finished output stays immutable. A future purge must remove one whole run in a controlled atomic transaction. Exclude running and authoritative runs. Keep commitments. After actual deletion, test acceptance retries.
2. UUID ordering. The review rejected the ordering concern. [Cargo.lock](Cargo.lock) pins `uuid` to `1.29.3`. Within one process, `Uuid::now_v7()` preserves creation order through a shared 42-bit monotonic counter. This needs no extra sequence columns, custom generator or ordering abstraction.
3. Forecasts. Defaults 40 and 41 stand. The sale date anchors consumption, and eligible residual forecasts keep their original dates.
4. Conservation. Internal assertions protect supply and demand totals. Checked arithmetic returns errors without a separate hierarchy for invariant failures. WAMN must handle abandoned simulations as part of run execution.
5. Precision and dates. The planner rounds final component requirements once, half-up to six decimal places. Persistence rejects any peg quantity it cannot store exactly and never rounds it silently. One planning timezone applies across the database.
6. PostgreSQL. The proof of concept stays on PostgreSQL 19 because WAMN main targets that version.

### Reading the defaults

The numbers follow Beads issue `wrp-cqf.3`. Letters separate rules that belong to different classes under one number. Each rule appears in one class.
The affects column lists planning effects. Advice alone changes no assignments or planned balances.

### Defaults for explicit review

- Default 5. Decide which WAMN commands must post balances, move reservations and record inventory history together.
- Default 6a. Decide whether earlier lots take the surplus first.
- Default 6b. Decide whether 10,000 lots suffice for one split.
- Default 7. Decide whether a source remains eligible throughout its expiration day.
- Default 8. Decide whether planners need an intermediate phantom row with coverage from its components.
- Default 10. Decide whether planners need excess advice for receipts beyond the calculation horizon.
- Default 11. Decide which unused uncertain receipts warrant review instead of an excess message.
- Default 12. Decide whether a blocked reservation also needs an engineering hold message.
- Default 13. If the remaining duration is unknown, decide whether an input delay must make completion unknown.
- Default 14. Decide whether an earlier revised arrival can advance a dependent receipt. Decide whether stock for an overdue operation counts as late from the input need date to Day 0.
- Default 15. Decide whether an unknown projection warrants the same warning as a known delay.
- Default 18a. Decide whether to allow receipts and fulfillment above the ordered quantity.
- Default 18b. If postings exceed the order, decide whether to set the remaining quantity to zero or report an error.
- Default 19. Decide how closed releases absorb receipts that name no release.
- Default 21. If a nonstock parent lacks a stock unit, decide which production unit applies.
- Default 22. Decide whether the extraction cutoff must cover the longest route across different working calendars.
- Default 29. Decide whether intercompany transfers need one transfer order or a paired purchase order and sales order.
- Default 32b. Decide which business number can replace a commitment UUID in ties.
- Default 33. Decide whether the cutoff must include needs between two feasible deliveries.
- Default 35. Decide whether an incompatible unit on any input that extraction loads must stop the run.
- Default 39b. Decide whether actual split quantities count toward FOQ coverage.
- Default 42. Decide which due demand and dependable receipts enter the single reorder calculation.
- Default 43. Decide which pending receipts prevent a refill and how to rank lots that serve demand and reserve stock.
- Default 44b. If no feasible receipt date exists, decide whether to omit advice. Decide how reservations influence suggested dates.
- Default 45a. Decide how to attribute cumulative fulfillment to releases.
- Default 45b. Decide how to retain enough history for stable matching across both forecast boundaries.
- Default 46a. Decide how equal and unknown projected dates affect receipt advice.
- Default 46b. If an earlier receipt remains free, decide whether a delayed reserve refill needs review.
- Default 47. Decide who enforces site and reservation rules, which balances advice shows and whether unplanned items need floor reports.

### specified

The MRP document or an explicit user decision sets these rules.

| No. | Default | Behavior | Affects |
| ---: | --- | --- | --- |
| 1 | Demand priority | Extraction assigns external demand priority zero. After hard reservations, the planner sorts by need date, ascending priority and stable identity. | allocation |
| 2 | Date sources | Releases use `scheduled_at`, lines prefer `promised_at` over `requested_at`, and jobs prefer `planned_end_at` over `required_completion_at`. Transfers use `dispatch_at` and `delivery_at`. Work inputs use the operation start, then the job start. For undated demand, extraction uses Day 0 and reservation rollover uses the local posting date. | dates, coverage, allocation |
| 3 | Overdue supply | An open physical receipt before Day 0 without a credible revised arrival date counts as uncertain. Reservations remain, but free uncertain units neither prevent replacement nor increase inventory position. | dates, coverage, allocation, quantities |
| 4 | Base units | Extraction converts quantities to the family base unit before aggregation. Allocations require compatible units and exact conversion, including both the transferred quantity and the remainder of a split reservation. | quantities, allocation |
| 16 | Conservation | Internal assertions panic on a violation of supply or demand totals. Invalid inputs and arithmetic failures return errors. | none |
| 23 | Phase 2 decisions | The user approved the time fence and advice rules in `wrp-46r.5` and scenarios 18 through 29 in `wrp-46r.7`. Defaults 39 through 47 give the details. | quantities, dates, coverage, allocation, commitments |
| 24 | Storage precision | Intermediate calculations retain extra precision. If a quantity cannot fit `numeric(18, 6)` exactly, `wamn-mrp` rejects the result and names the column and value. | quantities |
| 25 | Simulation status | Successful simulations finish as `completed`. Only authoritative candidates that fail the publication conditions get `stale`. | none |
| 26 | Run admission | A dedicated connection holds the session advisory lock for one authoritative run. The next authoritative admission or timezone change marks abandoned authoritative runs `failed`. | none |
| 27 | Site approval | Work conversion requires active site approval for the frozen BOM revision and retains the frozen inputs. If approval lapses, the commitment stays `firmed` for retry. | commitments, quantities |
| 28 | Operation assignment | Conversion copies active operations, including optional ones. If an input has no matching source line, the first active operation receives it. This includes phantom leaves. The work order input keeps the frozen line number and has no BOM line reference. Conversion reports the commitment line ID, line number and operation number. | commitments, dates |
| 31 | Planning timezone | One database timezone defaults to UTC, and `set-timezone` fails during an authoritative run. After publication, a timezone change affects later reads and conversions of frozen dates. | dates, commitments |
| 32a | Stable ties | The planner uses durable business keys to break ties before database identifiers. Order, line and release numbers distinguish order records. | allocation |
| 36a | Run control | Successful simulations use `completed`, and all sites share one database timezone. Release statuses cannot mean both open and closed. | dates, coverage |
| 37 | Snapshot acceptance | Under v2.3, acceptance uses the published snapshot without revalidating live demand. Cancellation after publication does not prevent first acceptance, and the next run reflects the change. | commitments |
| 38a | Unsupported policies | During Phase 2 development, the engine had to reject active policies that required unavailable features. The error named the item, site and policy. | none |
| 39a | Period lots | POQ covers the peak cumulative deficit in the period and counts each eligible receipt once. | quantities |
| 40 | Forecast window | A sale due on `s` consumes buckets in `[s - back, s + fwd]` backward from `s`, then forward from the next day. Section 4.3 agrees with rows 20 and 21 of section 5. | quantities, dates |
| 41 | Residual forecast | Within the demand window, positive residual buckets keep their dates and normal late reporting. Zero buckets, project forecasts and fulfilled sales create no demand of their own. | quantities, dates |
| 44a | Fence and advice | A fence of N calendar days keeps automatic releases on or after Day 0 + N and preserves required dates. Existing supply wins ties, and advice leaves orders, reservations and coverage unchanged. | dates, coverage, allocation, commitments |
| 45c | Policy units | Section 3.1 defines policy quantities in the base unit of each item family. | quantities |

### implementation decision

These rules fill gaps in the documents or select how to implement a broader rule.

| No. | Default | Behavior | Affects |
| ---: | --- | --- | --- |
| 6a | Lot order | When a source sets a maximum, each lot starts at its legal minimum. The planner fills earlier lots first, with or without an order multiple. | quantities |
| 7 | Source interval | Both effective and expiration dates count as eligible days. Even a single shared day can make two routes ambiguous. | dates, coverage |
| 8 | Phantom rows | Each phantom retains one requirement without pegs, and its children preserve the demand and supply links. The children determine coverage, and acceptance freezes only leaves. | coverage, commitments |
| 9 | Proposal surplus | Later needs can use proposal surplus from its availability date, even beyond the cutoff. Only retained future work order inputs can use later independent receipts for soft matching. | quantities, dates, coverage |
| 10 | Distant receipts | Extraction retains open receipts beyond the cutoff for review. The planner issues no excess advice for unused balances beyond the cutoff. | none |
| 11 | Uncertain balances | If the pool generates a proposal or leaves demand unassigned, unused uncertain supply gets `review_displaced_receipt`. Otherwise it gets `excess_within_horizon`. | none |
| 12 | Engineering and reservations | The planner excludes uncertain hard assignments from `engineering_hold`. Those units still count as uncovered. | coverage, allocation |
| 13 | Unknown duration | Unknown input coverage makes completion unknown. Without a known duration, an input delay makes completion unknown, but on-time inputs or no inputs preserve the scheduled date. | dates, coverage |
| 14 | Earliest projection | For operation delays, opening stock counts as available on Day 0, like a receipt usable that day. Work orders use the later of attainable completion and scheduled completion plus the largest delay in working days. | dates, coverage |
| 15 | Component warning | A late or unknown projection for dependent supply triggers `late_component`. The engine reports a cycle with `dependency_cycle` and can omit a separate component warning there. | none |
| 17 | Rounding uncertainty | If intermediate precision loss makes the final rounding direction uncertain near a midpoint, component arithmetic returns an error. The planner rejects a positive initial requirement that rounds to zero in base units. | quantities |
| 18b | Remaining quantity | If purchase receipts or sales fulfillment exceed the ordered quantity, extraction sets the remaining line quantity to zero. | quantities, coverage |
| 19 | Release totals | Named receipts count against their releases first, then unnamed quantities consume closed releases before open ones in schedule order. If another release loses supply for a hard reservation, posting names that release and rolls back the entire receipt. | quantities, dates, allocation |
| 21 | Nonstock parent | A parent without a stock unit uses its family base unit as the production unit. Its conversion rate is one. | quantities |
| 22 | Route duration | The calculation cutoff covers the longest supply path across calendars, handoffs and time fences. Each POQ route with a window of W days adds `W - 1` calendar days to both bounds. | quantities, dates, coverage |
| 29 | Intercompany transfers | For transfers between subsidiaries, conversion creates one transfer order. The commitment retains the intercompany flag, and both the catalog and the stand-in omit it from `transfer_order`. | commitments |
| 32b | Commitment ties | A commitment lacks a business number, so extraction uses its UUID as the key. | allocation, commitments |
| 33 | Boundary dates | Extraction schedules from the display boundary and the next day, carrying both bounds and each POQ extension through parent routes. The cutoff includes the first bound and all dates before the second bound. | dates, quantities |
| 34 | Partial consumption | Remaining input equals `max(0, expected_quantity × (1 + scrap_allowance_rate) - consumed_quantity)`. Convert the balance to base units before rounding. If the gross quantity rounds to a positive value and the balance rounds to zero, the input is exhausted. | quantities |
| 35 | Incompatible units | Extraction rejects incompatible units on outstanding inputs through the cutoff and names the line. Beyond the cutoff, this covers inputs with allocation references and inputs at every level of a hard allocation chain serving current demand. | quantities, coverage, allocation |
| 39b | Fixed lots | FOQ counts actual split quantities. If a target of ten yields two legal lots of six, one repetition covers eleven. | quantities |
| 42 | Reorder timing | ROP counts demand due through Day 0 and excludes uncertain receipts, undated receipts and arrivals beyond the calculation horizon. It schedules the earliest feasible release from Day 0 subject to calendars and the fence, without a separate refill. | quantities, dates, coverage |
| 43 | Reserve priority | Before explosion, each split lot takes the priority and rank of the first regular demand pegged to it. At equal dates and priorities, pure reserve refills rank last. | quantities, dates, coverage, allocation |
| 44b | Advice details | Only free units support the hard floor, and the planner accounts for earlier deferrals. If a deferral breaches the floor from original availability through the day before deferred availability, the planner suppresses it. | dates, quantities, coverage |
| 45a | Forecast history | Matching uses the full bucket history and all eligible dated sales, including fulfilled sales. Cumulative fulfillment goes to closed releases first, then open releases in schedule order, then the line remainder. | quantities, dates |
| 45b | Forecast cutoff | Matching includes sales and buckets through `calc_horizon_date + forecast_consume_back_days` so later sales prefer nearer buckets. Only residual buckets from `as_of_date - forecast_consume_back_days` through `calc_horizon_date` create forecast requirements. | quantities, dates |
| 46a | Displaced receipts | If a reliable receipt arrives before delayed supply with a late or uncertain soft peg, the planner issues `review_displaced_receipt`. This applies to proposals, commitments, work orders and transfers awaiting dispatch. Unknown dates sort last. Equal dates and hard reservations do not trigger review. Expedite advice remains independent. | none |
| 46b | Hard safety stock | If an unassigned receipt protects or restores the hard floor, only the surplus counts as excess. The planner keeps earlier receipts for the floor and accounts for later needs and suggested deferrals. A pure safety refill has no customer peg. | none |
| 47 | Review outcomes | Method `none` skips floor reports, advice uses eligible outstanding quantity, and expedite dates never precede Day 0. Builds reject excess remaining reservations, and conversion relies on WAMN for work center site integrity. | quantities, dates, coverage, allocation, commitments |

### temporary POC limitation

These entries cover current limits and the former Phase 2 restriction.

| No. | Default | Behavior | Affects |
| ---: | --- | --- | --- |
| 5 | Posting scope | `ops.rs` posts purchase receipts and builds directly to balances without an `inv_trx` ledger or build documents. After exact conversion of each reservation, postings use PostgreSQL `numeric` sums so allocation ID order cannot change the total. | quantities, allocation |
| 6b | Split size | One split allows at most 10,000 lots, including FOQ repetitions. | quantities |
| 30 | Order availability | If both built quantity and material consumption are zero, manual and converted work orders keep their full known production interval. Firm commitments keep their frozen receiving time. Conversion compares frozen availability with availability under the current receiving policy and calendar. If the dates differ, it reports both. The next run shows the effect on projected coverage. | dates, coverage, commitments |
| 38b | Phase 2 rollout | Extraction and planning used temporary restrictions during development. Phase 2 now supports all those policies, so the restrictions no longer apply. | none |

### stand-in schema deviation

These differences apply to the local schema. The WAMN module needs an explicit mapping for each one.

| No. | Default | Behavior | Affects |
| ---: | --- | --- | --- |
| 18a | Quantities, indexes and stock | Receipts and fulfillment can exceed orders, and allocation indexes select nonnull references. Inventory identifiers exclude spaces, and a trigger supplies the common pool for individual stock. | quantities, allocation |
| 20 | Open status | Four extra `open` flags cover purchase releases, sales releases, work operations and work operation lines. Releases also use `closed`, and cancelled releases carry neither flag. | quantities, coverage, allocation |
| 36b | Migration 0003 | The migration adds `completed`, stores `planning_timezone` on planning control and names the constraints on release status flags. Historical runs keep their dates without a timezone field. | dates, commitments |

## WAMN adaptation notes

WAMN replaces the operational tables and posting commands that the proof of concept supplies.
The planning engine still takes only a `PlanningSnapshot`.
The [WAMN adaptation guide](docs/wamn-adaptation.md) maps the replacements, explains the module boundaries and lists open questions.

## Known limits

- The plan assumes unlimited capacity, fixed lead times and one effective route. It reports delays without repeating the planning pass.
- Retention. The engine cannot prune a terminal run with output rows. The guards protect immutable output without a blanket `DELETE` exception.
- Future work orders. Beyond the cutoff, extraction keeps input demand only along matched hard allocations from current demand. Other future reservations still withhold supply. A cancelled allocation cannot hide a required input whose gross quantity rounds to zero.
- Overdue operations. Opening stock counts as on time for input coverage, and its peg stays undated. For job completion, the planner counts working days from the input need date to Day 0 as delay.
- Scrap exhaustion. An order calls for 10 outputs and 11 gross input units. After the plant builds 5 outputs and consumes all 11 input units, the remaining 5 outputs show zero input demand. If the job needs more material, record it on the work order.
- The lot splitter rejects more than 10,000 lots per split.
- Extreme conversion rates. A whole reservation can convert exactly even though one part cannot. If either part needs rounding, the posting names the allocation line and rolls back. For example, a rate of `1.0000000000000000000000000001` prevents a withdrawal of `0.1` base units from one reserved unit.
- Decimal limits in the stand-in postings. Both the quantity and the rate determine how many digits the product needs. Even an eleven-place rate can exceed the precision of `rust_decimal` when multiplied by a large quantity. For example, `999999999999.999999 * 0.99999999999 = 999999999989.99999900000000001`. The posting rejects this inexact conversion. Even when the total fits, an intermediate reservation balance can exceed the limit. The order of withdrawals can affect success, and a later extraction can reject a posted balance. WAMN replaces the stand-in postings.
- PostgreSQL rounds excess fractional digits on assignment to `numeric(18, 6)`. Before writing, the persistence layer of `wamn-mrp` rejects any planning result with a quantity that the type cannot store exactly.
- Extraction reads the full forecast history for each planned node. Until WAMN archives old buckets, that history grows without limit.
- The stand-in stores cumulative fulfillment on the sales line. Extraction attributes it to closed releases first, then open releases in schedule order, then the line remainder.
- A firm refill later than the attainable refill date cannot prevent a new refill. If the alternative receipt protects the hard floor, the planner excludes those units from excess advice.
- Expedite and defer show eligible outstanding supply in `scheduled_qty`. This excludes quantities reserved beyond the horizon and can differ from the full open receipt. Advice leaves `suggested_qty` empty.
- The engine omits rescheduling advice for uncertain, dispatched, frozen or entirely unassigned receipts. If no feasible date exists, the engine also omits advice.
- Acceptance can still firm a proposal after cancellation of its original demand. Run planning again to see operational changes before acceptance.
- The stand-ins lack revised arrival estimates and a full inventory ledger. After conversion, a policy change can shift usable availability.
