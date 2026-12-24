# Why a daily replan ships almost nothing

Worktree an, branch sched-an. Experiments only, not committed, not for merge.
Data and code: `sim-replan-analysis/`

## 1. Answer

**It is real behavior of the planners. It is not a defect of the simulation.**

- I wrote the state of the simulation on five days into scratch databases and ran the real commands `wamn-mrp run` and `wamn-sched run`. All planned orders and all scheduled operations are equal (section 2).
- Two lots on one machine reproduce the failure with the real database path (section 3). The shop is empty, the machine stops for one day, and the product is then never made. There is no simulation in this example.
- The explanation of the author is right in part. Rule 1 is not a queue behind real work. The hours are booked by lots that cannot run, because their own parts are late. The plant stands still while MRP shows it as full.
- There is a third rule that the author did not name. When a lot starts, MRP changes the order in which items get hours. So the plan is not stable, even when the factory follows it exactly.

Everything in sections 2 to 6 is measured, except where the text says "I assume".

## 2. Part A: search for a defect of the simulation

### 2.1 Proof with the real commands

The database copy has real stock, purchase orders, transfers, work orders with operations and lines, running executions and shipped sales. Same date, horizon 180 days, capacity on, combine 7, max_days_early 0.

| State of | Open jobs (running) | Planned orders database / simulation | Different | Operations | Different |
|---|---:|---:|---:|---:|---:|
| June 8 (day 154) | 4 (3) | 22,966 / 22,966 | 0 | 11,403 | 0 |
| June 9 (day 155) | 6 (5) | 22,995 / 22,995 | 0 | 11,446 | 0 |
| June 14 (day 160) | 10 (5) | 22,432 / 22,432 | 0 * | 11,431 | 0 * |
| July 4 (day 180) | 6 (2) | 19,358 / 19,358 | 0 * | 10,512 | 0 * |
| July 14 (day 190) | 0 | 17,343 / 17,343 | 0 | 9,883 | 0 |

I compared for each order: item, site, type, release, receipt and quantity. For each operation: order, due time, start, end, days late and reason.

(*) Equal after one correction. The simulation moves the receipt date of an overdue job to today (E2 in the plan). With the original date, the database plans 11 orders more on June 14 and 10 more on July 4. MRP orders the goods of the overdue job again. So a real database gives a slightly worse plan than the simulation.

"Operations" uses the dates of the database (`plan_by_date`). The normal run of the simulation also knows the exact end of running work. On June 9, June 14, July 4 and July 14 this moves 1, 16, 28 and 0 operations by minutes or hours.

### 2.2 The suspects

| Suspect | Result |
|---|---|
| Demand counted twice | No. For every item: stock + open orders + planned orders = need. Checked for 4,860 items and sites on 7 dates. One purchased part has 33 units too many on October 31. |
| Parts ordered again, stock in transit not seen | No, same check |
| The plant makes more than the sales need | No. The 750 lines need 105,007 made units after stock. Until October 31 the plant made or started 20,047. No made item is above its total need. Of 459,980 purchased units, 2 are above the need. |
| Goods in processing not seen | Not possible in the pilot. No item has goods processing days. |
| Yield and lot sizes | No influence. Yield is 100, and there is no minimum and no multiple. |
| Hours of open jobs stay in the load, or finished hours stay | No. Open jobs have 0 to 140 hours of the next 14 days. On July 14 there is no open job and no booked hour of one. |
| Open jobs booked in another way than in the database | **A real difference, without influence.** After `firm` and `convert`, the database keeps the booked days of the lot (`stored_operations`). The simulation books an open job again, as late as possible. This makes the first late lot on June 5. With stored days (test build): 46 on time, 14 late, 440 not shipped. |
| Late open jobs move to today | Few hours, see above |

### 2.3 Hours in the next 14 days, site 1 (10 work centers, 4,320 hours after the 90 percent limit)

| Date | Open jobs | Late lots | Lots for later needs | Run hours really worked in these 14 days |
|---|---:|---:|---:|---:|
| May 25 (day 140) | 62 | 0 | 1,056 | 990 |
| June 4 (150) | 140 | 0 | 1,673 | 1,118 |
| June 14 (160) | 135 | 676 | 2,592 | 1,251 |
| June 24 (170) | 64 | 1,071 | 3,049 | 712 |
| July 4 (180) | 75 | 1,854 | 2,361 | 280 |
| July 14 (190) | 0 | 2,854 | 1,549 | **222** |
| July 24 (200) | 78 | 3,304 | 1,046 | 323 |

The hours of site 2 are in these numbers, but they are small. It needs 1 to 5 percent of its hours.

Work center D10-W0 on July 14, hours for each day: July 14 and 15 have 43.2 of 43.2 hours booked by late lots. In 14 days it has 432 hours, and MRP books 301 for late lots and 131 for others. No open job uses it. So it is full on paper.

At the same time 240 lots have all parts in stock and can start today (422 hours). **238 of them must wait for their release date, the median is 30 days.** Only 12 hours of work are free to start. In all ten work centers of site 1, exactly 432 of 432 hours are booked. The file `centers-next-14-days.csv` has all of them.

### 2.4 Why the first lots are late at about day 150

- The first sale is due on July 4. The products have many levels, so real production starts in May.
- On June 5 one lot (D10-A3800, 26 units) misses its need by one day. Its work of 53 hours needs station days in a row (`place.rs:164`). The new booking of the open jobs has broken this row on D10-W0. This first step comes from the difference in section 2.2.
- On June 9 the plan has 201 late lots, on June 8 it had 1. The real commands give the same two numbers from the two stored states. The factory had only worked as scheduled.
- The reason: the first lot of D10-A3084 started on June 8. Its next need is July 10. So MRP now gives hours to its chain of parts later: D10-A3079 to D10-A3083 fall 35 places in the order of the items.
- 869 of 3,127 items get units earlier, 174 of them by more than 14 days and one by 71 days. The groups of combine 7 make this larger at each level. The parts were bought for other days, so 144 purchases and 53 make lots are late at once.
- With the stored bookings the first late lots also come on June 9, 187 on one day. So this step does not need the difference of the simulation.

## 3. Part B: the real reasons

1. **MRP books a late parent before its parts.** The part gets its hours after all booked work.
   - `mrp-core/src/capacity/production.rs:102`: a lot that does not fit before its need goes forward from today into the first free hours.
   - `mrp-core/src/net.rs` (`net_pools`) and `net/ready.rs`: a part comes only after all its parents. The late parent takes the hours of today. It cannot use them, because its part is missing. The part gets later hours.
   - The scheduler must respect the release date: `wamn-sched/src/extract/advisory.rs:106` with max_days_early 0. In the simulation: `sim-core/src/sched_input.rs`, function `lots`.
   - The next day the same happens again. The hours are lost each day.
2. **The due time of a late lot moves each day.** `advisory.rs:107` takes the receipt date. `sched-core/src/finite.rs:129` sorts by it. Alone, this rule explains little. After a correction of reason 1 it becomes important (section 4).
3. **The order of the items changes each day.** `net/ready.rs:24` takes the item with the earliest open need. When a lot starts, its item goes back in the line.
4. **The need date of a part follows the moved start of its parent** (`net/explode.rs:43`). So late lots also get their purchased parts later.

### Smallest example

`crates/wamn-sim/tests/late_chain.rs`, with daily runs of `wamn_mrp::run` and `wamn_sched::run`. One machine with 8 hours for each day. A pump needs a motor. Each takes one day on this machine. One sale for day 5. The test reports the finished work as stock. Nothing else is in the shop.

| Case | Pump made |
|---|---|
| No stop | day 4 |
| Machine stops on day 3 | **never** (25 days watched) |
| Same, max_days_early 1 | day 4 (the motor was already made on day 2) |
| Same, capacity off | day 5 |
| Same, motor on another machine | day 5 |
| Sale already due on day 1 | **never** |
| Sale due on day 1, max_days_early 1 or -1 | day 1 |

Each day has the same picture: the pump is booked for today and has no motor. The motor is released tomorrow. The machine is idle.

- Does it need max_days_early 0? For two lots, yes. For longer chains 14 and -1 help only in part: 353 and 264 lines not shipped in the pilot. I assume the late purchases of reason 4 are the rest.
- Does it need capacity on? For this example, yes. With capacity off the author measured 286 lines not shipped. Then reason 2 decides.

### Is the load too high?

Yes. It makes the effect worse, but it is not the reason.
- With one plan, the ten work centers of site 1 work 65 to 87 percent of their open hours. The limit for MRP is 90 percent. So the busiest center is at 97 percent of the limit, and there is almost no time to recover.
- With half of the sales (250 lines, 36 to 45 percent load), the daily replan still leaves 130 of 250 lines. One plan leaves 3.

## 4. Part C: corrections, each with one run without events

Inventory days = average stock value / (value of the shipped lines for each day). I take the shipped value as the average value of a line. With few shipped lines the number says little. The demo starts with about 22 million of stock, mostly for no sale.

### Full load, 500 lines, daily replan

| Correction | max_days_early | On time | Late | Not shipped | Stock value, million | Inventory days |
|---|---:|---:|---:|---:|---:|---:|
| none (base) | 0 | 47 | 11 | 442 | 30.8 | 1,918 |
| for comparison: one plan | 0 | 387 | 107 | 6 | 22.6 | 165 |
| (1) original due time | 0 | 49 | 13 | 438 | 30.8 | 1,790 |
| (2a) late lots do not see the hours of lots on time | 0 | 46 | 15 | 439 | 30.6 | 1,812 |
| (2b) hours by original need date, parts before parents | 0 | 41 | 15 | 444 | 32.7 | 2,110 |
| (3) firm period of 5 days | 0 | 49 | 7 | 444 | 30.3 | 1,953 |
| (4) = 1 + 2a | 0 | 47 | 14 | 439 | 30.7 | 1,814 |
| (4) = 1 + 2b | 0 | 42 | 15 | 443 | 32.7 | 2,073 |
| (5) late lots have no release limit, with 1 | 0 | 101 | 70 | 329 | 28.9 | 611 |
| (6) late lots see only existing work | 0 | 149 | 62 | 289 | 28.2 | 482 |
| 6 + 1 | 0 | 121 | 303 | 76 | 23.6 | 201 |
| **6 + 5 + 1** | 0 | **153** | **308** | **39** | **23.2** | **181** |
| (1) | 14 | 118 | 28 | 354 | 29.0 | 717 |
| (2a) | 14 | 129 | 34 | 337 | 28.6 | 633 |
| (3) | 14 | 56 | 21 | 423 | 30.2 | 1,414 |
| (4) = 1 + 2a | 14 | 123 | 57 | 320 | 27.6 | 554 |
| (5) with 1 | 14 | 119 | 105 | 276 | 28.3 | 456 |
| 2b + 5 + 1 | 14 | 197 | 201 | 102 | 27.5 | 249 |
| **6 + 5 + 1** | 14 | **180** | **287** | **33** | **23.0** | **178** |

The author measured the base with max_days_early 14: 122, 25 and 353.

### Half load, 250 lines, daily replan, max_days_early 0

| Correction | On time | Late | Not shipped | Stock value, million | Inventory days |
|---|---:|---:|---:|---:|---:|
| none (base) | 97 | 23 | 130 | 23.7 | 728 |
| for comparison: one plan | 219 | 28 | 3 | 21.8 | 326 |
| (1) | 67 | 27 | 156 | 23.9 | 938 |
| (3) | 51 | 17 | 182 | 24.9 | 1,347 |
| (4) = 1 + 2a | 213 | 35 | 2 | 21.8 | 325 |
| (5) without 1 | 178 | 43 | 29 | 22.5 | 375 |
| (5) with 1 | 214 | 33 | 3 | 21.8 | 326 |
| (6) without 1 | 169 | 30 | 51 | 23.1 | 428 |
| 6 + 1 | 213 | 34 | 3 | 21.8 | 326 |
| 6 + 5 + 1 | 212 | 35 | 3 | 21.8 | 326 |

Notes
- The results of a daily replan are chaotic. Ignore small differences.
- Some runs also use the stored bookings of section 2.2: every run with (5) and (1) together, "1 + 2b", and "6 + 1" at full load. The stored bookings alone change almost nothing.
- "2b + 5 + 1" with max_days_early 0 gave 86, 42 and 372. In a second form of (5), a late lot can start earlier by its days late, not at any time. This form gave 162, 196 and 142.
- (3) makes the result worse. It fixes the lots that are on time. The late lots stay without hours. I assume that the fixed jobs then wait for them.
- Without combining (combine_days 0 and 1), 432 and 440 lines are not shipped. So the groups are not the main reason.

### Size and effect of each correction

Lines are from the test build, or my estimate for the database path (est.).

| | Change | Existing decisions and documents | Existing tests | Stored fields |
|---|---|---|---|---|
| 1 | about 35 lines, for the database est. 60 | "due time = receipt date" (scheduler document 1205 to 1209, decision 6 of sim-run.md) | `extract_advisory` and row 23 (est.) | new date in `mrp_planned_order` (original due date), because the scheduler cannot see it today |
| 2a | about 45 lines | "a full day offers no time to new lots" (MRP document 968) | same group as 6 (est.) | the check on `mrp_capacity_load` in migration 0006 forbids load above capacity: new migration |
| 2b | about 170 lines, MRP runs twice, so twice the time | order of the items (MRP document 1028) | 3 fail in `mrp-core/tests/capacity.rs`: digests, random load, convert and replan | none |
| 3 | 15 lines in the simulation, for the database a new command and setting (est. 200) | "a work order becomes real when it starts" | not run | new policy setting |
| 5 | **about 5 lines** in `advisory.rs`, 10 in sim-core | "max_days_early 0 keeps the MRP release date" (scheduler document 79 to 81) | 1 of 15 fails in `extract_advisory`: early start across the clock change | none, `required_release_date` exists |
| 6 | about 40 lines | as 2a. Planned load can be above capacity | 7 of 60 fail in `mrp-core/tests/capacity.rs` | as 2a: migration for the check |

(5) in detail: a lot with `required_release_date < release_date` is a lot that MRP had to move. It gets no earliest start. All other lots keep the rule. (5) and (6) change nothing in a plan without late lots.
All four corrections 2a, 2b, 5 and 6 also solve the smallest example on the real database path. For 2a and 6, the test drops the check on `mrp_capacity_load`. Longer chains can still block with 2a (I assume).

## 5. Part D: recommendation

**Do 6 + 5 + 1: a late lot takes the first hours that existing work leaves free. It can start at once. It keeps its original due date.**

Reasons
- It is the only option that recovers the full load: 461 of 500 lines shipped, 29,021 run hours (one plan: 29,115), stock as with one plan.
- At half load it is as good as one plan.
- The rule is easy to explain: MRP says "this is late", and the finite scheduler decides who gets the machine, by the original date.
- The price: the plan shows days with more load than capacity. This is honest, because the plant has more late work than hours. The page and the documents must explain it. It needs a small migration.

If you want no migration now, start with 5 alone. It has about 5 lines and stops the endless waiting. At half load it gives 178 of 250 lines on time, and 29 are not shipped. It does not repair the full load.

Not solved: the order of the items still changes each day (reason 3). The late lines are about 10 days late at full load. A stable order or a buffer is a later topic. The simulation can also keep the booked days of a converted lot, as the database does (about 40 lines, no change of the result).

### Settings for measurement B and C today, without a change of the planners

Use half of the sales (250 lines in the counted days) and **replan_days 7** for every policy. Measured without events:

| Policy, 250 lines | On time | Late | Not shipped | Setup hours | Stock value, million |
|---|---:|---:|---:|---:|---:|
| base (7 days, combine 7) | 210 | 38 | 2 | 2,583 | 21.85 |
| combine 1 | 217 | 31 | 2 | 3,440 | 21.86 |
| combine 14 | 213 | 31 | 6 | 1,884 | 21.97 |
| combine 30 | 136 | 14 | **100** | 609 | 23.53 |
| max_days_early 14 | 216 | 31 | 3 | 2,579 | 21.75 |
| max_days_early -1 | 215 | 31 | 4 | 2,533 | 21.71 |
| material_scope order | 211 | 37 | 2 | 2,583 | 21.84 |
| replan every 14 days | 214 | 34 | 2 | 2,582 | 21.85 |
| replan every 30 days | 217 | 30 | 3 | 2,582 | 21.83 |

- These policies are comparable, except combine 30. It still falls into the endless waiting. Do not compare its setup hours or stock.
- A daily replan is not comparable at any load that I tested. Leave it out, or show it as an example of this problem.
- With events (measurement C), late lots come more often. I did not test this. I assume that some policies collapse again with 7 days. Check "not shipped" first. If it is more than about 5 percent, ignore the other values of this policy.

## 6. Method and limits

- Pilot data loaded again with the script of the author. The base run gives his numbers exactly: 47, 11, 442 and 387, 107, 6.
- One trial, no events, seed 1, one catalog. Half load: every second line of each site, by date.
- Switches in the worktree (environment): EXP_DUE = 1, EXP_LATE = 1 (2a) or 2 (6), EXP_RESERVE (2b), EXP_FIRM, EXP_GATE = 3 (5) or 1 (days late in place of no limit), EXP_STORED. Without them, the results are unchanged and the tests of mrp-core pass.
- The states for the databases were taken at midnight before the replan. `state.sql` writes them.
- (1) and (3) exist only in the simulation. (2a), (2b), (5) and (6) also exist in the database path.

Files in `sim-replan-analysis/`: `results.csv` (all runs), `base-days.csv` (each replan of the base run), `centers-next-14-days.csv`, `database-comparison.json`, `state.sql`, `analyze.rs`, `late_chain.rs`, `experiments.patch`.

## 7. Independent check

By a second agent. The sources were copied outside the worktrees and built there. No file of a worktree was changed. Machine shared, load about 20.
Two runs, each with 4 threads, a limit of 16 GB and less than 12 minutes. In both, the plan of day 0 stays until day 140, and the daily replan starts there. The base run gives exactly the numbers of the author, so this saves time and changes nothing.

### 7.1 Result for each main statement

| Statement | Result | Proof |
|---|---|---|
| Real behavior of the planners, not a defect of the simulation | **Confirmed** | State of a new day, June 24 (not one of the five days of the author): 6 open jobs, 3 running, 4,305 open purchases. The unchanged commands of worktree d4 give 21,078 of 21,078 equal planned orders and 10,994 of 10,994 equal operations (start, end, days late). One job was overdue. Its receipt date was moved to June 24 first (E2). Without this step the database plans 2 orders more and 2 with a larger quantity. |
| Nothing is counted twice, no overproduction | **Confirmed, but two numbers are wrong** | For 4,860 items and sites on June 24, July 14 and October 31, stock plus open orders plus planned orders are never below the need. The only surplus is 33 units of one item on October 31. See 7.2 for the numbers. |
| MRP books a late parent before its parts, then the release date blocks the part | **Confirmed** | Code read: `production.rs:102`, `net/ready.rs`, `net/explode.rs` (need date = release date of the parent), `advisory.rs:106` and `107`. All eight cases of `late_chain.rs` give the results of the author. |
| The smallest example never makes the pump | **Confirmed, with one more condition: nobody firms an order** | See 7.3. |
| Base 47 / 11 / 442, and 6 + 5 + 1 gives 153 / 308 / 39 | **Confirmed** | Same numbers, also stock value and hours. |
| A firm period of 5 days does not help the plant | **Confirmed** | With the stored bookings, as the database has them: 51 / 9 / 440. On October 31, 230 jobs are open and 222 of them wait for parts. |
| 6 + 5 + 1 is the only option that recovers the full load | **Refuted** | Capacity off with option 1 does almost the same. See 7.4. |
| The recommendation needs a migration | **True for option 6 only. Not necessary for a recovery** | See 7.4. |

### 7.2 Correction of the numbers in section 2.2

- The 750 lines need **92,414** made units, not 105,007. The number of the author also contains 12,593 units of planned transfers. These units are made at site 1 and moved to site 2, so they are in the sum twice.
- Until October 31 the plant **made 16,405** units. The 20,047 also contain 3,507 received transfers and the open orders.
- The statement does not change: the plant makes about 18 percent of the need, and nothing too much.

### 7.3 The smallest example and the existing command "firm"

I added three cases with the real function `firm_planned_order`. The planner firms the make lots after the MRP run and before the scheduler run.

| Case | Pump made |
|---|---|
| Machine stops on day 3, firm the lots released today | day 5 (without firming: never) |
| Machine stops on day 3, firm the lots released today or tomorrow | day 5 |
| Sale already due on day 1, firm the lots released today or tomorrow | day 2 (without firming: never) |

So the endless waiting of this example needs a fourth condition: nobody firms an order. The report does not say this. In the simulation an order becomes real only when it starts. For long chains firming is not enough (440 lines not shipped), because the parts are released more than 5 days later.

In the third case the overdue firm pump is not counted on day 2, and MRP plans a second pump. This follows the MRP document (line 729, overdue supply). The simulation hides this effect with E2.

### 7.4 The option that the report does not have: capacity off with option 1

The first report (sim-run.md, section 4) already says that the original due date with capacity off leaves 59 lines, not 290. The analysis tested no correction with capacity off. I ran it, and also with other sales (seeds 11 and 12 in place of 1 and 2, same size).

| Full load, daily replan | Sales | On time | Late | Not shipped | Days late | Stock value, million | Setup hours |
|---|---|---:|---:|---:|---:|---:|---:|
| base | first | 47 | 11 | 442 | 7.5 | 30.8 | 333 |
| 6 + 5 + 1 | first | 153 | 308 | 39 | 10.1 | 23.2 | 3,464 |
| **capacity off + 1** | first | 133 | 313 | 54 | 8.9 | 21.7 | 3,871 |
| firm period 5, stored bookings | first | 51 | 9 | 440 | 19.8 | 30.3 | 267 |
| base | second | 78 | 22 | 400 | 10.5 | 29.9 | 283 |
| 6 + 5 + 1 | second | 224 | 250 | 26 | 6.2 | 23.5 | 2,997 |
| **capacity off + 1** | second | 169 | 288 | 43 | 7.1 | 21.9 | 3,182 |
| capacity off + 1, max_days_early 14 | second | 204 | 259 | 37 | 5.9 | 21.9 | 3,262 |
| one plan | second | 366 | 131 | 3 | 2.6 | 23.2 | 3,121 |

- The collapse and the recovery do not depend on one set of sales.
- Capacity off is the default of `system_setting.plan_capacity`. It needs no change of mrp-core, no option 5 or 6 and no change of the check on `mrp_capacity_load`.
- Option 6 is close to this: a late lot no longer sees the hours of other new lots, so for late lots MRP has almost no capacity limit.
- 6 + 5 + 1 is better in lines on time (20 and 55 lines) and in lines not shipped (15 and 17). Capacity off + 1 has 6 to 7 percent less stock and 6 to 12 percent more setup hours.
- The common part is option 1. With capacity off it is the complete correction (286 to 54). With capacity on it does nothing alone (442 to 438).
- Not tested, only read: the original due date perhaps needs no new column for planned orders. The author calculates it from the pegs and need dates, and `mrp_pegging` and `mrp_requirement` have both. The scheduler already reads these tables (`extract/material.rs`).
- No option reaches one plan. A daily replan still loses more than 140 lines on time in both sets of sales.

### 7.5 Search for a missed defect

- No defect found that explains the result. The balance of every item is correct on the three days: the opening stock plus all units that came in, minus all units that went out, gives the stock.
- Two rules of the simulation differ from a real plant: a lot becomes real only at its start, and an overdue job moves to today. I tested the first (7.1). The second makes the simulation better than the database, not worse.
- Not checked: half load, the runs with replan_days 7, options 2a, 2b, 3 without stored bookings, 5 alone, the changed existing tests, and runs with events.
