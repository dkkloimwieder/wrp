# Part 4: hours by date, whole groups, and the check for zero

Issues wrp-66c.2 to wrp-66c.5 and wrp-98i.24. Code: branch sched-rw-join, commit 375ad9e, on top of d3732dd. No migration.

## 1. Result

The check of part 1 shows zero differences in cases A to D on every day. Settings: release_days 7, daily MRP, released_work_dates "planned", all work on time.

| Case | Differences in part 1 | Now, release 7 | MRP and release each 7 days | Now, release 0 |
|---|---:|---:|---:|---:|
| A | 0 | 0 | 0 | 0 |
| B | 27 | 0 | 0 | 0 |
| C | 1,034 | 0 | 0 | 24 |
| D | 1,017 | 0 | 0 | 8 |
| Section 5 of the part 1 report (one group, two sales) | 2 | 0 | 0 | 0 |
| C without groups | 232 | 0 | 0 | 0 |

- Each sale ships on the same day as with one MRP run at the start.
- Weekly MRP with a daily schedule, and release_days 14, also show zero.
- 600 random small plants with about 16,000 plans show zero.
- A second agent wrote its own comparison, which shares no code with the check. It also found zero.
- With release_days 0 the rest has one reason. When the first need of a group is served, the lots that are left begin a new group and exchange their days. The order does not ask for zero there.

All 2,750 tests pass. fmt, clippy and the OpenAPI document are clean.

## 2. What makes the plan stay the same

1. MRP first calculates needs, lots, groups and sources without the hours of other work. Then it books hours lot by lot, the latest need first.
2. A lot that does not fit before its need is late. It books no hours and gets the message "Insufficient capacity".
3. MRP returns the group of each lot. The simulation releases a group completely, also its purchases and transfers.
4. The simulation remembers for each real order its need date, group, number and booked days, and gives them back to MRP. No table stores these values.
5. An order that is late still covers its need. MRP does not order again.

The two steps of the order alone were not enough. In a trial with 60 random plants, 41,497 of 88,712 lots still changed, because a release moved the needs and MRP formed other groups. Points 3 and 4 remove this.

## 3. The first plan, old and new

One MRP run at the start, no release ahead. The costs are invented: 10 for each bought unit and 30 for each hour.

| Case | Sales on time, old and new | Days late, old and new | Average stock value, old and new |
|---|---|---|---|
| A | 3 and 3 of 3 | 0 and 0 | 246 and 249 |
| B | 3 and 3 of 3 | 0 and 0 | 289 and 292 |
| C | 10 and 10 of 10 | 0 and 0 | 2,940 and 1,681 |
| D | 10 and 10 of 10 | 0 and 0 | 2,631 and 2,212 |

These plants have no setup hours. The larger runs show setup hours, late lines and stock for 250 and 500 sales lines.

## 4. Database commands and simulation

Test 14 uses the existing firm and convert for the orders that the simulation releases. Orders, quantities, dates and hours are equal on each day of A to C. With release_days 0 the schedule is also equal.
The test gives the database run the memory of point 4 in section 2, because no table stores it.

A second pass uses only the plain commands on each day. It showed an error of the new code: MRP gave an open order that came in time to a later need, and planned a new lot for the early need. In case C, five sales were late and one did not ship. The correction is in this commit. Now all ten sales are on time and MRP orders nothing twice. On the old code, sales 6 to 10 are late with the same commands.

## 5. What is left of commit 66677fa

### Removed

| Part of 66677fa | Where | Reason |
|---|---|---|
| `Production::release_past_due`, `keep_hours` and the function `release_past_due` of the netting | mrp-core `capacity/production.rs`, `net/soft.rs` | Lots get their hours after the netting. A late lot books none, so MRP does not release it a second time without hours. |
| `Loads` with `existing`, and `Clone` on the bookings and closures | `capacity/bookings.rs`, `closures.rs` | It kept the existing orders apart for past due lots. One set of bookings is enough now. |
| `Placement.reserves` | `capacity/production.rs` | A lot has hours or it has none. No lot has days that do not count. |
| `Schedule::due_date` | `schedule.rs` | The due date comes from the first need and not from the days by which MRP moved the order. Nobody called it any more. |
| `PlannedOrderView::schedule` | `compact/orders.rs` | Only the old due date of the simulation used it. |
| `is_overdue_job` | `net/state.rs`, `net/actions.rs`, `propagate.rs` | `is_overdue` replaced it. The rule now holds for work orders, purchases, transfers and firm orders. |
| `past_due_release` of lots and jobs, and the forward search for such a job | sim-core `assign.rs`, `world.rs`, `fixture.rs`, `plan_input.rs` | A job from a late lot keeps its receipt date and is placed backward from it, as all other jobs. |
| The required release in the search for hours (`LATERAL late` and the join) | wamn-mrp `capacity_steps.sql`, `capacity_orders.sql` | The same reason, for the database. |
| The exception for past due lots in the total of a day | wamn-mrp `persist.rs` | A late lot has no rows. The check now accepts an order without rows, and all seconds of an order with rows. |
| The query of the moved days (`PastDue`, `past_due_orders`) | wamn-sched `advisory.rs`, wamn-mrp `convert.rs` | Both read the first need from the pegs instead. |
| Comparison of the pegs without the date of an open job (`peg_without_job_date`) | wamn-sim `tests/planners.rs` | The dates are equal in the simulation and on the database. The test passes with the complete rows. |
| Tests of the old rules: rows 261, 263, 265 and 271 with their old names, `plans_without_past_due_lots_keep_their_digest`, `only_an_open_job_of_a_random_plant_has_a_receipt_in_the_past`, `a_late_open_job_holds_other_work_only_until_it_is_past_due` | mrp-core, sim-core, wamn-sim | They tested rules that are gone. The four rows have new tests with the new result. |
| Text about past due lots that reserve no hours and about moved days | README, AGENTS.md, CLAUDE.md, MRP, scheduling and simulation documents | The text describes the new rules. |

### Stays

| Part of 66677fa | Where | Reason |
|---|---|---|
| An overdue order arrives on Day 0, with its own `late_component` text | `net/state.rs`, `propagate.rs` | Without it, MRP orders the same goods again on each day. It is now general. |
| No excess and no cancel for an overdue order that protects the safety stock or the reorder level | `net/actions.rs`, `propagate/recommend.rs` | MRP counts on this order and plans no refill. |
| Remaining work of a started overdue job (`estimate`) | wamn-mrp `extract/work_orders.rs` | A job after its planned end still needs days. Without this, its projected date is too early. |
| The real rest of the work of such a job, and its receipt date in the past | sim-core `plan_input.rs` | The same rule for the simulation. |
| Filter `NOT p.past_due` when an order is firmed | wamn-mrp `firm.rs` | Plans that the old version stored have days for past due lots. These days overlap the hours of other lots. |
| Due time before the start of the simulation keeps its order | sim-core `sched_input.rs` | An old need still goes before a newer one. |
| Dependency on mrp-core | wamn-sched `Cargo.toml` | `advisory.rs` calls `schedule::stored_due_date`. |
| `working_days` for other crates | `schedule.rs` | The due date, the extraction and the simulation count with it. |
| Small functions of `Production` (`first_release`, `shop`, `steps`, `deadline`) and `Replenishment::production` | `capacity/production.rs`, `net/soft.rs` | The new placement by date uses them. |
| Join instead of a second query for the number of the split | wamn-sched `advisory.rs` | It has nothing to do with the old rule and is simpler. |
| Tests rows 258 to 260, 262, 264, 266 to 270 and 272, `late_chain.rs`, `daily_plans.rs` | all test folders | They check results that still hold. Some expected values changed with the new rules. |
| Comparison "late or in time" for a due time before a clock change (`late_or_not`) | wamn-sim `tests/planners.rs` | The simulation knows no clock change before its start. I ran the test without it: the late seconds differ by one hour. |

## 6. Changes in the real app

- A late purchase, transfer or work order still covers its need. It is expected on the day of the plan, with the message "is overdue".
- The conversion of a purchase writes the first need date to requested_at and the promised date to promised_at.
- The due time of a late planned, firm or converted order comes from its first need.
- A full station does not send a lot to another source any more, because the hours come after the choice of the source.
- There is no release command, no new system setting and no new option of a command.

## 7. Known limits

- With capacity off, a plan with released work can change between two runs. The order asks for zero with capacity on.
- With combine_days 0, 12 of about 2.6 million lots changed in random plants. The reason is goods that are ready early.
- The due time of a late planned lot can change when other late lots become real. This changes only the order of late work.
- MRP does not see the hours of late released work. So a later lot can look on time while the station is busy.
- The database does not have the memory of the simulation. If a person firms a part of a plan and runs MRP again, the rest of the plan can change.

## 8. Choices for the owner

The present behavior stays if there is no answer.

1. Keep the plan in the app after firming. This needs five stored values for each firm order. Present: no.
2. Count the hours of late released work in MRP. Present: no, because the order says that a late lot books no hours.
3. Give back the hours of jobs that end early. Present: no for "planned", yes for "schedule".
4. If hours move a need to a day before every open order, MRP plans a new lot that comes in time. The other rule keeps the open order and only advises to expedite it. Present: a new lot.
