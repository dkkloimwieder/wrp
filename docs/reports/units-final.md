# Whole units, short production and latest start: final report

Epic wrp-1di, December 26. The larger runs used commit 2879439.
The last code change is commit fee5184. After it, 3,112 tests pass, 0 fail and 6 are ignored. fmt, clippy and the OpenAPI document are clean.
The code after 2879439 changes only part 5, which has no effect in the simulation.
Reports of the order before this one: [release order](release-final.md).

## 1. Result

- With the new example events and the base policy, 236 of 250 lines are on time, and almost every line ships. In the runs of the release order, with the old events, no line was on time.
- The planned values matter most. Without them, 3 of 250 lines are on time and 96 are not shipped.
- Short production helps. Without it, 210 of 250 lines are on time and 2 are not shipped.
- Without events, `latest_start` ships every line on time in all six cases. With `due_date`, 17 to 45 lines are late or not shipped.
- With events, `latest_start` is not better than `due_date`. By the rule of the owner, the default of the simulation stays `due_date`, see section 4.
- Late purchases do the most damage of the three events with a result. Late transfers, and times with stops, have no result, see section 3.
- The check for zero differences holds: cases A to D keep their plans without a lost unit.
- Two results need more work: a joined lot can become late because of a later need (wrp-h83), and 15 late lines had all their units in stock (wrp-31d).

## 2. Setup and larger runs

- 180 days of warm-up and 120 counted days. All values are from the end of the counted days, without extra days.
- The data has 250 lines, and 500 lines with two sets of sales. The sales are the same as in the runs of the release order.
- Release window 7 days, combined days 7, capacity planning on, one schedule on each day.
- Runs A have no events and one trial. Runs B and C have 5 trials. In each trial, all policies use the same random numbers.
- Base policy B1: daily MRP, `latest_start`, short production, planned yield 99 percent, scrap allowance 2 percent, purchases 5 days early.
- Events: scrap of 0 to 2 percent and 0 to 4 percent more use of bought parts. Purchases and transfers can be late, setup and run times change, and stations stop.
- "Late days" counts the lines that shipped late. "Open days" counts the days from the need date to the last counted day for lines that did not ship.
- The limit was two hours. C4 and C5 reached it before their end, so they have no result. An extra run without any event did not start. The time estimate for the C runs was too low.
- The machine had other work, so the times are not exact.

### Runs A: no events

On time / late / not shipped, then the sum of the late and open days.

| Case | latest_start | due_date |
|---|---|---|
| 250 lines, daily | **250 / 0 / 0**, 0 days | 233 / 16 / 1, 38 days |
| 250 lines, weekly | **250 / 0 / 0**, 0 days | 231 / 17 / 2, 36 days |
| 500 lines, first sales, daily | **500 / 0 / 0**, 0 days | 455 / 44 / 1, 119 days |
| 500 lines, first sales, weekly | **500 / 0 / 0**, 0 days | 476 / 23 / 1, 54 days |
| 500 lines, second sales, daily | **500 / 0 / 0**, 0 days | 460 / 40 / 0, 74 days |
| 500 lines, second sales, weekly | **500 / 0 / 0**, 0 days | 473 / 26 / 1, 55 days |

| Case | Stock value, million (latest_start, due_date) | Setup hours (latest_start, due_date) | Seconds for each MRP run / schedule |
|---|---|---|---|
| 250 lines, daily | 21.70, 21.72 | 2,664, 2,664 | 0.99 / 0.09 |
| 250 lines, weekly | 21.78, 21.77 | 2,664, 2,664 | 0.53 / 0.05 |
| 500 lines, first sales, daily | 22.17, 22.27 | 4,084, 4,078 | 1.45 / 0.15 |
| 500 lines, first sales, weekly | 22.36, 22.32 | 4,092, 4,090 | 0.72 / 0.08 |
| 500 lines, second sales, daily | 22.73, 22.80 | 3,242, 3,236 | 0.81 / 0.08 |
| 500 lines, second sales, weekly | 22.88, 22.87 | 3,246, 3,244 | 0.80 / 0.07 |

- In all 12 runs, the scrapped value, the number of reduced orders and the number of changed planned orders are zero.
- With `due_date`, the lines, the stock value and the setup hours are the same as in the release report. The test data had only whole quantities before, so whole units change nothing here.

### Runs B and C: 250 lines with events, mean of 5 trials

| Run | On time | Late | Not shipped | Late days | Open days | Stock value, million | Setup hours | Scrapped value | Reduced orders | Changed orders |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| **B1 base** | 236.4 | 13.2 | 0.4 | 127.8 | 0.4 | 26.08 | 2,657 | 751,436 | 25.0 | 210,270 |
| B2 no short production | 209.8 | 38.0 | 2.2 | 562.0 | 103.4 | 26.32 | 2,639 | 742,585 | 0.2 | 195,530 |
| B3 no planned values | 3.0 | 150.6 | 96.4 | 5,174.6 | 2,857.0 | 23.85 | 7,242 | 1,142,782 | 7,880.4 | 39,134 |
| B4 due_date | 237.2 | 12.4 | 0.4 | 58.6 | 0.4 | 26.06 | 2,677 | 771,897 | 23.8 | 211,221 |
| B5 weekly MRP | 236.6 | 13.2 | 0.2 | 92.2 | 0.2 | 26.26 | 2,639 | 735,301 | 25.2 | 79,075 |
| C1 only scrap | 247.8 | 2.2 | 0 | 62.8 | 0 | 26.35 | 2,262 | 660,084 | 0.2 | 220,810 |
| C2 only use of parts | 247.8 | 2.2 | 0 | 42.8 | 0 | 26.60 | 2,217 | 84,224 | 0 | 220,410 |
| C3 only late purchases | 244.2 | 5.8 | 0 | 100.6 | 0 | 26.71 | 2,202 | 0 | 0 | 222,290 |
| C4 only late transfers | time limit, no result | | | | | | | | | |
| C5 only times and stops | time limit, no result | | | | | | | | | |

In B3, jobs without any good unit cost 143,526 more. The other runs have no such job.

### Changed orders by the first reason, mean of 5 trials

The runs A have no changed order.

| Run | Changed orders | Quantity or source | Only dates | Group | Loss | MovedNeed | NewDay | NewNeed | OpenHours | OtherOrder | Units | Unknown | VanishedNeed |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| B1 | 210,270 | 85,514 | 124,756 | 1,836 | 8 | 18,347 | 0 | 387 | 217 | 118,357 | 65,149 | 4,777 | 1,190 |
| B4 | 211,221 | 87,067 | 124,154 | 1,681 | 9 | 17,805 | 0 | 397 | 204 | 119,412 | 66,028 | 4,458 | 1,225 |
| B2 | 195,530 | 82,633 | 112,896 | 1,864 | 0 | 17,029 | 0 | 362 | 202 | 105,301 | 62,750 | 6,730 | 1,292 |
| B3 | 39,134 | 37,406 | 1,728 | 700 | 6,454 | 295 | 9 | 819 | 32 | 694 | 28,638 | 1,390 | 103 |
| B5 | 79,075 | 40,720 | 38,355 | 1,305 | 1 | 6,961 | 1 | 308 | 161 | 37,942 | 27,852 | 3,366 | 1,180 |
| C1-scrap | 220,810 | 89,471 | 131,339 | 2,149 | 0 | 21,158 | 0 | 380 | 216 | 124,275 | 67,892 | 3,495 | 1,245 |
| C2-part-use | 220,410 | 90,863 | 129,547 | 2,550 | 0 | 19,672 | 0 | 395 | 183 | 122,521 | 69,274 | 4,468 | 1,346 |
| C3-purchases | 222,290 | 90,532 | 131,758 | 1,300 | 0 | 21,567 | 0 | 379 | 168 | 124,550 | 68,866 | 4,098 | 1,362 |

- `Loss` counts real orders with fewer units than at the plan before. Many orders end before the next plan. So `Loss` is lower than the number of reduced orders.
- The comparison now also sees the seconds that another order takes on a shared day. In the first trial of B1, `Unknown` was 27 percent before this change. Now the mean of B1 is 2 percent.

### Late lines: units that were ready on the need date

The table adds the five trials. It counts the lines that shipped late and the lines that did not ship.

| Run | Late lines | At least 95 percent ready | One unit missing | At least 50 percent ready | Ready units |
|---|---:|---:|---:|---:|---:|
| **B1 base** | 68 | **0** | 7 | 4 | 15 of 409 |
| B4 due_date | 64 | 0 | 8 | 2 | 16 of 391 |
| B2 no short production | 201 | 6 | 12 | 9 | 39 of 1,239 |
| B3 no planned values | 1,235 | 9 | 141 | 49 | 267 of 6,816 |
| C1 only scrap | 11 | 0 | 3 | 3 | 3 of 67 |
| C2 only use of parts | 11 | 0 | 4 | 4 | 4 of 67 |
| C3 only late purchases | 29 | 0 | 6 | 5 | 7 of 179 |

- None of the 68 late lines of B1 had at least 95 percent of its units ready. A line has 1 to 10 units, so 95 percent means all units.
- 56 of these 68 lines had no unit at all. So a rule that ships a part of a line helps little.
- B5 has no values here, because they need a plan on each day.

### Daily and weekly MRP with events

Daily MRP (B1) has 639 late days in five trials, and weekly MRP (B5) has 461. Daily MRP is worse in three trials and better in two.

| Trial | 1 | 2 | 3 | 4 | 5 |
|---|---:|---:|---:|---:|---:|
| B1 daily | 180 | 29 | 138 | 158 | 134 |
| B5 weekly | 19 | 31 | 44 | 280 | 87 |
| B4 daily, due_date | 28 | 31 | 43 | 169 | 22 |

Three lines of the product F17-00 make 458 of the 639 days. They are 35 to 42 days late in four of the five trials. Two lines were followed from plan to plan in the first trial:

- **F17-00, 39 days late with daily MRP and 3 days with weekly MRP.** Spare units change the next lots. The window of 7 days then joins a lot of 11 units with a later lot of 19 units. The parts of the later lot are now needed about a week earlier. A bought part with 48 days of lead time then comes too late. A second join on July 21 needs 37 new units of a lower part with daily MRP and 19 units with weekly MRP. The bought part for them comes on August 28 and on August 20.
- **F10-01, 29 days late with daily MRP and on time with weekly MRP.** A lot of 11 units gets 4 units of a later need. There are parts for 11 units and not for 15. So all 15 units wait until July 16.

The common reason: a joined lot waits for the parts of all its units. Short production does not help, because no unit was lost. The new rule of part 5 does not help, because no hours moved the need. Issue: wrp-h83.
This trace is from the code before the last corrections. The final code gives the same result for this trial.

## 3. Which event does the most damage

Each run has the base policy and only one kind of event.

| Event alone | Lines not on time, mean | Late days, mean | Late days without the product F17-00, sum of 5 trials |
|---|---:|---:|---:|
| Late purchases | **5.8** | **100.6** | **52** |
| Scrap | 2.2 | 62.8 | 0 |
| More use of parts | 2.2 | 42.8 | 0 |
| Late transfers | no result | no result | no result |
| Times and stops | no result | no result | no result |

- **Late purchases do the most damage of the three events with a result.** This is the sum of all trials. In the second trial, scrap and use of parts have more late days.
- Without the product F17-00, only late purchases make lines late.
- All events together cost 13.6 lines. The three single events cost 2.2 to 5.8 lines each.
- **C4 (late transfers) and C5 (times and stops) are open because of the limit of two hours.** So the order of all five events is not known.

## 4. Default priority of the simulation

The rule of the owner: `latest_start` becomes the default only if it is at least as good as `due_date` in all runs. The table has the exact sums of all trials.

| Pair | On time (latest_start, due_date) | Not shipped | Late and open days | At least as good |
|---|---|---|---|---|
| 250 lines, daily | 250, 233 | 0, 1 | 0, 38 | yes |
| 250 lines, weekly | 250, 231 | 0, 2 | 0, 36 | yes |
| 500 lines, first sales, daily | 500, 455 | 0, 1 | 0, 119 | yes |
| 500 lines, first sales, weekly | 500, 476 | 0, 1 | 0, 54 | yes |
| 500 lines, second sales, daily | 500, 460 | 0, 0 | 0, 74 | yes |
| 500 lines, second sales, weekly | 500, 473 | 0, 1 | 0, 55 | yes |
| **250 lines, events, 5 trials (B1, B4)** | **1,182, 1,186** | 2, 2 | **641, 295** | **no** |

**The default stays `due_date`**, in the simulation and in the app. A policy or a scheduler run can choose `latest_start`.

- The six pairs without events are clear. The pair with events is not clear.
- With events, `latest_start` has more lines on time in three trials and fewer in two. The difference is between 6 lines fewer and 2 lines more.
- The three lines of F17-00 cause the difference. Without them, `latest_start` has 1,179 lines on time and `due_date` has 1,178. The late and open days are 183 and 197.
- Nobody followed these lines in a run with `due_date`. So it is not known why they are late in only one trial there. It can be chance.
- Compare both rules again after wrp-h83.

## 5. Decisions and contradictions

### Whole units

1. One unit at a yield of 99 percent starts 2 units. If each level needs one unit, each level adds one. A chain of 20 levels then starts 21 units for one good unit. This follows from the rule of the order.
2. Closed and canceled orders with fractions do not block `whole_units`. The order says "stored quantities", but no plan and no action reads these rows. Shipped units of closed sales lines count, because they use up the forecast.
3. A forecast with a fraction is refused too. For an average of 2.5 in each week, enter 3 and 2.
4. `quantity_per_unit` of a BOM line can stay a fraction. MRP rounds the need of each order line up one time.
5. One piece is not an exact part of a dozen, so a quantity such as 0.083333 dozen is refused.
6. A calculated reorder point, order quantity or safety stock can be too low for whole parts in small lots. The average demand does not count that each small order rounds up. The simulation gives a warning with the number of these items.
7. A calculated order quantity of a reorder point covers at least two intervals between MRP runs. With one interval, an empty stock stays empty.

### Scrap

8. The planned loss is used first. An order starts 100 units for 95 good ones. After 3 lost units it keeps 95. After 8 lost units it has 92.
9. `post_scrap` can post the used parts in the same call. If no unit is left, the order closes and takes no build. So this is the last chance to post them.
10. An allowance that is stored on a made part stays in MRP of the app and in the standard costs. Only the item setting `scrap_allowance_pct` of the simulation and the demo catalog leave made parts out.
11. After a loss, the need comes from the ratio of the BOM and not from a rounded need. Orders from before migration 0021 have no stored ratio. Their need can be one part too high for each line.

### Short production

12. A job whose parts allow no unit at its start waits. It is not canceled. The order says that an order with zero units is canceled. With a use of parts above the plan, this rule cancels each new job of one unit again, and nobody makes the unit.
13. A lost unit makes each level smaller one time. The factory counts the lost units, so late goods alone never make an order smaller.
14. With `release_days` 0, a loss makes one level smaller at each plan and not all levels at once.
15. If a replacement loses units again before the next plan, the rule does not count this loss. The next order then waits for its units.
16. MRP can still order again for an early need, if an open order comes much later than a new one. This happened in 2 of 640 random runs.
17. A need of about 0.02 kg that short production reduces over several levels can round to zero. The run then ends with an error. Issue: wrp-w10. The test data has only counted units, so the larger runs do not have this problem.
18. Short production makes 8 to 18 percent more jobs in the small cases C and D. These cases have no setup hours. In the larger runs, B1 has about the same setup hours as B2.

### Latest start

19. The value of an operation is the due time minus the work of this operation and all later ones. It does not depend on the time of the schedule, so waiting jobs keep their order.
20. An order without a due time comes after all others.
21. Waiting times between operations do not count, because the order names only the work.
22. `critical_ratio` stays as a choice. It is no candidate for the default, because days alone change its order.

### Part 5: no second order if hours move a need

The rule was built in three forms, because each review found real errors. The final form gives the open orders to the needs as if each moved need still had its plan day.

23. If the hours of a station move an open job to an earlier day, MRP keeps the open order for its parts and gives `reschedule_in`. It plans no new lot. If a later need uses the same purchase, this need gets the new lot, but only if the lot comes in time. A real earlier need and missing units still give a new lot.
24. For a made part, no need gives its order away. MRP plans the parts of a new lot later, so it cannot see if a new lot comes in time. In random plants with a made part, 38 of 337,417 sales that were on time are late with the rule, and 387 other sales become on time.
    - The rule removes most second orders but not all. In random plants in which only hours moved the jobs, MRP orders 8,030 units again. Without the rule it is 28,191. If hours change the order of two jobs, one of them needs more parts early.
    - If nobody follows the message, a job can end late. In the projection, 583 of 153,695 sales that were on time are late.
    - With a minimum lot or with stock that expires, MRP can order more units than the plan days need. The MRP document lists each limit in section 4.3.
25. Goods in transit count like a work order in process. This is a decision of the owner. MRP keeps such a transfer for the need, although nobody can speed it up.
26. Parts of a job that covers no need can be ordered again. The exact rule needs stored values of the plan. This is choice 1 of the part 4 report, and the owner moved it to a later order.
27. The case does not exist in the simulation, because the simulation remembers the plan of each real order. So the larger runs show nothing about part 5.

### Larger runs

28. The rule "at least 95 percent of the units ready" is not possible for lines of 1 to 10 units. The report counts it as ordered and adds three other values: one unit missing, at least 50 percent ready, and the ready units of all late lines.
29. The program refuses the planned yield and the scrap allowance without their events. So each run C has the other one of the two events, or both, with a range of 0 to 0.
30. For the same reason, the example file without events has no planned values.
31. The planned values are not in the catalog. The example policies set them as item settings. This answers wrp-98i.28.

## 6. Results that look wrong or that nobody can explain

1. **A joined lot becomes late because of a later need.** Issue: wrp-h83. Section 2 has two examples. Proposal: if a later need makes a lot late, MRP does not add this need to the lot. Another way is a safety stock or more early days for bought parts with a long lead time. Nobody measured these proposals.
2. **15 late lines in B2 and B3 had all their units in stock on the need date.** Issue: wrp-31d. They shipped 3 to 73 days late, and two did not ship. A line ships only units that the plan gave to it. All these items are also parts of other items or go to the other site. So the units probably belong to other orders. Proposal: follow two of these lines, and then check the rule of the assignment.
3. **Spare units change many planned orders.** B1 changes about 210,000 orders in 300 plans. In one plan of an earlier probe with weekly MRP, 14 lots got fewer units, and about 1,900 orders got another release date. MRP places each lot as late as possible, so a few free minutes move many lots.
4. **The planned values raise the stock.** The stock value of B1 is 26.1 million. Without events and planned values it is 21.7 million.
5. **Three lines of one product stay open for 78 to 88 days in B2.** This happens in two trials. In the other three trials they are 60 to 80 days late. Nobody searched for the reason.
6. **MRP takes longer with events:** 1.4 to 1.9 seconds in place of 0.5 to 1.5 seconds. A part of this comes from the other work on the machine.
7. `Unknown` is still the reason of 2 to 4 percent of the changed orders with events.
8. The comparison of two large plans does not check the dates of released orders. The check on the small plants does.

## 7. For the UI agent

### Whole units

| Place | Name | Values |
|---|---|---|
| Catalog and import | `unit_of_measure_type.whole_units` | true or false, default false. The field is optional in the import |
| Edit | `PUT /api/catalog/unit-of-measure-type/{id}` with `{"whole_units": true}` | `code` and `name` are read only. There is no POST and no DELETE |

- HTTP 422 for `true`: `errors[0]` has `table` "unit_of_measure_type", `row` 0, `field` "whole_units" and a `message`. The message names at most ten quantities and the complete number. `false` is always possible.
- HTTP 422 of the import: one entry with `table`, `row`, `field` and `message` for each fraction.
- HTTP 422 of an edit of a policy or a source: only a `message`, for example "max_order_qty: 7.5 is not whole, but item BOLT has whole units."
- HTTP 409 of firming: a planned order from before the change can have a fraction. Run MRP again and firm the new order. The bulk call has the same text in `failures`.
- `GET /api/demo/catalog`: the demo has whole units. `yield_pct` must be at least 50 with `max_order_factor` 1 and at least 10 with `max_order_factor` 5. `scrap_allowance_pct` changes only lines with a bought component. The old rule for `order_multiple` is gone.

### Scrap

- `work_order.scrapped_quantity` and `work_order_operation.scrapped_quantity` are new in the readings of these tables and in the import. Both have the unit of the work order. The value of the order is the sum of its operations.
- If the two values do not agree, the import returns HTTP 422: `field` is "scrapped_quantity", and the message asks for the units of each operation.
- **No HTTP action posts scrap.** `post_scrap` is a function of the database layer (`wamn_mrp::ops`), as for builds and receipts.

### Policy setting `allow_short_production`

| | |
|---|---|
| Place | a policy of the simulation, and `vary` with the place "policy". It is no system setting and no option of an MRP run |
| Values | true or false. A new run without a value gets true |
| Label | "Short production", with "Yes" and "No" |
| Errors | `invalid_setting`: "must be true or false" |

- The detail `GET /api/simulation/{id}` has the new field `short_production`. False means that the run is older than the setting. Show "No" for it.
- For a copy of a run with `short_production` false, send `allow_short_production` false in each policy. Without a value, the copy gets true.
- True only means that each policy has its own value. It does not mean that the setting is on.

### Priority rule `latest_start`

- `priority_policy` has the new value `latest_start` in `POST /api/scheduling/run` and in a policy of the simulation, also in `vary`. The label in the list of settings is "Latest start".
- The default stays `due_date` in both places.
- With `latest_start` or `critical_ratio`, `holder_due_later` in the explanation of a schedule is often true. Do not show it as an error.

### New results of a simulation

| Key | Label | Unit | Better |
|---|---|---|---|
| `scrapped_value` | Value of the scrapped units | money | lower |
| `reduced_orders` | Orders with fewer units | count | lower |

- Both are in `results[].values` of the detail, in the table `sim_result` and in `GET /api/simulation/metric`. The metric has the dimensions policy, condition and trial.
- Both are null for an older run. Show "-" and not 0.
- Do not add `scrapped_value` to another cost. The good units already carry it, or `loss_value` has it.
- With short production, more orders can have fewer units, because the rule goes up through the levels. Say this in a comparison of two policies.

### Other changed fields

- `cause_scrap` leaves out the work and the parts that the lost units did not need any more.
- The event `part_use_pct` and the item setting `scrap_allowance_pct` concern only bought parts.
- A firm planned order can now have the message `reschedule_in`.
- `events.json` has scrap of 0 to 2 percent and three policies. The policy "no planned loss" shows the effect of the planned values.
- The simulation has a new warning for calculated stock values that can be too low.
- The API document also has the item settings of the simulation and the explanation of a schedule. They belong to other orders.

## 8. Tests on the small plants

All tests ran on commit fee5184 and pass. "sim" means `crates/sim-core/tests`, "mrp" means `crates/mrp-core/tests`, "sched" means `crates/sched-core/src`, "db" means `crates/wamn-mrp/tests` and "joint" means `crates/wamn-sim/tests`. The last two use a database.

| Test of the order | Result | Names of the Rust tests |
|---|---|---|
| 1. Need of 4.08 each gives 5, and 4.08 kg stays | pass | mrp `whole_units.rs`: `the_need_of_a_whole_part_rounds_up_after_the_allowance`, `a_yield_starts_the_smallest_whole_number`, `each_order_and_each_line_rounds_once`. mrp `by_date.rs`: `each_quantity_of_a_plan_with_whole_units_is_whole`. db `whole_units.rs`: `whole_items_stay_whole_from_the_plan_to_the_build` |
| 2. Random plants stay whole on each day | pass | sim `engine_random.rs`: `whole_items_stay_whole_in_random_plants_with_losses` |
| 3. Started 100, planned 95: 3 lost units give 95, 8 give 92 | pass | db `scrap.rs`: `only_more_scrap_than_planned_reduces_the_order`. sim `scrap.rs`: `row_11_the_planned_loss_is_used_first`. sim `short.rs`: `row_20_the_planned_loss_changes_no_order_above` |
| 4. Two lost motors: the pump job runs 98, and MRP plans 2 pumps once | pass | sim `short.rs`: `row_15_a_loss_below_a_released_job_makes_it_smaller_and_frees_its_parts`, `row_15_the_missing_units_are_planned_once_on_each_level` |
| 5. Free stock of 2 motors: the pump job runs 100 | pass | sim `short.rs`: `row_16_free_stock_replaces_the_lost_units` |
| 6. Two released levels above the scrap get smaller | pass | sim `short.rs`: `row_17_two_released_levels_get_smaller_together`, `row_33_a_chain_of_twenty_levels_ends` |
| 7. A late purchase changes no quantity | pass | sim `short.rs`: `row_18_late_goods_never_make_an_order_smaller`, `row_19_an_order_waits_for_its_other_late_parts` |
| 8. Scrap in operation 10: operation 20 needs fewer parts and less time | pass | sim `scrap.rs`: `row_11_later_operations_work_on_fewer_units_and_take_fewer_parts`. db `scrap.rs`: `later_operations_need_parts_for_the_units_left` |
| 9. All units lost: the order closes, and the orders above follow | pass | sim `scrap.rs`: `row_13_a_job_without_units_ends_at_once`. sim `short.rs`: `row_13_a_loss_of_all_units_cancels_the_orders_above`. db `scrap.rs`: `an_order_without_units_closes_and_frees_everything` |
| 10. `post_scrap` and the simulation give the same quantity and the same next orders | pass | joint `plan_changes.rs`: `row_10_lost_units_give_the_same_orders_as_post_scrap`, `row_10_a_job_without_units_gives_the_same_new_orders` |
| 11. Two waiting jobs keep their order over 30 daily schedules. `critical_ratio` changes it | pass | sched `finite/latest_start.rs`: `row_11_two_waiting_jobs_keep_their_order_over_30_days`. sim `latest_start.rs`: `row_11_two_waiting_jobs_keep_their_order_over_30_daily_schedules` |
| 12. A need moves before an open order: one message, no new lot | pass | mrp `by_date/moved.rs`: `a_need_that_hours_moved_keeps_the_open_order` |
| 13. No events and all work on time: zero differences in cases A to D | pass | sim `plan_changes.rs`: `row_01_case_a_keeps_its_plan`, `row_01_case_b_keeps_its_plan`, `row_01_case_c_keeps_its_plan`, `row_01_case_d_keeps_its_plan`, `row_13_nothing_changes_without_a_lost_unit`, `row_13_nothing_changes_with_the_rule_latest_start`. joint `plan_changes.rs`: `row_14_case_a_on_the_database` to `row_14_case_d_on_the_database` |
| 14. Quantities and costs balance in random plants | pass | sim `engine_random.rs`: `row_14_units_and_costs_balance_with_scrap_and_extra_use`. sim `scrap_costs.rs`: `row_30_no_money_is_lost_with_scrap` |

- Test 10 does not compare the hours of open work. After a loss, the database books hours for the units that are left, and the simulation keeps the hours of the plan. On a full station this can give other dates.
- The database has no short production, because a person decides it in the app. So test 10 uses the value false.

## 9. Each trial of the runs with events

| Run | Trial | On time | Late | Not shipped | Days late | Open days | Stock, million | Setup h | Scrapped value | Reduced orders |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| B1 | 1 | 235 | 15 | 0 | 180 | 0 | 26.17 | 2,648 | 693,181 | 23 |
| B1 | 2 | 238 | 11 | 1 | 29 | 1 | 25.98 | 2,629 | 748,580 | 14 |
| B1 | 3 | 235 | 14 | 1 | 138 | 1 | 26.04 | 2,656 | 718,755 | 32 |
| B1 | 4 | 235 | 15 | 0 | 158 | 0 | 26.08 | 2,655 | 766,947 | 28 |
| B1 | 5 | 239 | 11 | 0 | 134 | 0 | 26.12 | 2,696 | 829,718 | 28 |
| B4 | 1 | 241 | 9 | 0 | 28 | 0 | 26.06 | 2,646 | 730,699 | 31 |
| B4 | 2 | 237 | 12 | 1 | 31 | 1 | 25.98 | 2,648 | 747,888 | 12 |
| B4 | 3 | 233 | 16 | 1 | 43 | 1 | 26.06 | 2,700 | 747,929 | 31 |
| B4 | 4 | 234 | 16 | 0 | 169 | 0 | 26.13 | 2,677 | 796,415 | 24 |
| B4 | 5 | 241 | 9 | 0 | 22 | 0 | 26.07 | 2,716 | 836,552 | 21 |
| B2 | 1 | 213 | 35 | 2 | 557 | 5 | 26.32 | 2,651 | 667,554 | 0 |
| B2 | 2 | 207 | 42 | 1 | 652 | 1 | 26.32 | 2,686 | 754,998 | 0 |
| B2 | 3 | 210 | 40 | 0 | 661 | 0 | 26.32 | 2,655 | 723,543 | 0 |
| B2 | 4 | 202 | 43 | 5 | 568 | 265 | 26.36 | 2,614 | 757,363 | 1 |
| B2 | 5 | 217 | 30 | 3 | 372 | 246 | 26.28 | 2,591 | 809,466 | 0 |
| B3 | 1 | 3 | 152 | 95 | 5,161 | 2,797 | 23.83 | 7,166 | 1,080,972 | 7,896 |
| B3 | 2 | 1 | 150 | 99 | 5,192 | 2,977 | 23.89 | 7,096 | 1,069,665 | 7,548 |
| B3 | 3 | 3 | 148 | 99 | 5,172 | 3,023 | 23.92 | 7,319 | 1,203,105 | 7,938 |
| B3 | 4 | 3 | 156 | 91 | 5,200 | 2,584 | 23.75 | 7,255 | 1,121,950 | 8,039 |
| B3 | 5 | 5 | 147 | 98 | 5,148 | 2,904 | 23.87 | 7,375 | 1,238,218 | 7,981 |
| B5 | 1 | 243 | 7 | 0 | 19 | 0 | 26.28 | 2,638 | 644,802 | 27 |
| B5 | 2 | 235 | 14 | 1 | 31 | 1 | 26.23 | 2,647 | 694,327 | 14 |
| B5 | 3 | 237 | 13 | 0 | 44 | 0 | 26.24 | 2,641 | 768,629 | 31 |
| B5 | 4 | 232 | 18 | 0 | 280 | 0 | 26.32 | 2,643 | 772,207 | 29 |
| B5 | 5 | 236 | 14 | 0 | 87 | 0 | 26.24 | 2,626 | 796,541 | 25 |
| C1-scrap | 1 | 250 | 0 | 0 | 0 | 0 | 26.36 | 2,265 | 623,695 | 0 |
| C1-scrap | 2 | 247 | 3 | 0 | 101 | 0 | 26.35 | 2,258 | 641,293 | 0 |
| C1-scrap | 3 | 247 | 3 | 0 | 109 | 0 | 26.35 | 2,274 | 630,764 | 0 |
| C1-scrap | 4 | 247 | 3 | 0 | 101 | 0 | 26.37 | 2,260 | 667,649 | 1 |
| C1-scrap | 5 | 248 | 2 | 0 | 3 | 0 | 26.32 | 2,256 | 737,019 | 0 |
| C2-part-use | 1 | 248 | 2 | 0 | 5 | 0 | 26.58 | 2,208 | 98,620 | 0 |
| C2-part-use | 2 | 247 | 3 | 0 | 104 | 0 | 26.62 | 2,200 | 92,747 | 0 |
| C2-part-use | 3 | 247 | 3 | 0 | 59 | 0 | 26.60 | 2,220 | 79,421 | 0 |
| C2-part-use | 4 | 247 | 3 | 0 | 46 | 0 | 26.58 | 2,248 | 86,922 | 0 |
| C2-part-use | 5 | 250 | 0 | 0 | 0 | 0 | 26.60 | 2,207 | 63,412 | 0 |
| C3-purchases | 1 | 246 | 4 | 0 | 90 | 0 | 26.72 | 2,179 | 0 | 0 |
| C3-purchases | 2 | 243 | 7 | 0 | 65 | 0 | 26.68 | 2,208 | 0 | 0 |
| C3-purchases | 3 | 244 | 6 | 0 | 117 | 0 | 26.70 | 2,206 | 0 | 0 |
| C3-purchases | 4 | 244 | 6 | 0 | 112 | 0 | 26.72 | 2,207 | 0 | 0 |
| C3-purchases | 5 | 244 | 6 | 0 | 119 | 0 | 26.71 | 2,207 | 0 | 0 |
