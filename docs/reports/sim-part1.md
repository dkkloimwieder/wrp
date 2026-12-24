# Part 1: why a daily replan leaves sales lines unshipped

Worktree worktree p1, branch sched-p1, not committed. I changed no planner there.
Raw data and scripts: sim-part1/.

## 1. Result

- One plan leaves 3 of 250 lines unshipped. A daily replan leaves 130.
- **Two reasons work together.** The correction of only one of them is not enough.
  1. MRP books hours for late lots before their parts are there. Lots that can start then get a later release date (A3 to A6).
  2. The due time of a late lot in the scheduler moves to a later day with each plan. The order does not name this reason. I call it D.
- I removed the first reason in six different ways. Without D, 29 to 51 lines stay unshipped. With the correction of D, 2 or 3 lines stay.
- The correction of D alone makes the result worse: 156 lines.
- **Best form: 219 on time, 28 late, 3 not shipped, the same as one plan.** It needs no stored table. A late lot whose required release date is before the plan has no earliest start, and its due time comes from the stored dates.
- The two corrections that part 2 names for A and B do not help. With both, 135 lines stay unshipped.

| Point | State | Figure |
|---|---|---|
| A1: a late open job gets today as its receipt date | The behavior is real. **Not confirmed as a reason.** | Only 14 of 300 plans have a late open job, one each. |
| A2: the hours of open jobs come first | The behavior is real. **Not confirmed as a reason.** | Open jobs have 0.3 percent of the hours before the release of the held lots. Without hours for late jobs 121 lines stay (E2). With the hours on the days of the schedule 135 stay (E3). |
| A3: hours today for late lots without parts | **Confirmed** | 26,614 hours on the days of the plans. In September and October this is 49 percent of all usable hours, nearly all hours of site 1. Without these hours 46 lines stay (E1). |
| A4: lots that can start get a later release date | **Confirmed** | A lot with all its parts moved to a later release 2,735 times. Lots without parts have 89 percent of the hours before the release of the held lots. |
| A5: the scheduler waits for the release date, the station is idle | **Confirmed** | 23,028 station hours lost for lots that MRP moved. With C1, 29 lines stay. With early 14, 30 stay. |
| A6: the next plan repeats this | **Confirmed** | 30,529 moves, 86,347 days. In October, 757 lots are late in the mean plan, and the stations work 224 of 21,120 hours. |
| B: a late lot grows each day | The growth is real. **The window is not confirmed as the reason.** | 1,925 growths with 10,526 hours. Only 137 belong to a need from before the plan. A window from the first need changes nothing: 131 lines (E4). |
| C: parts move between lots | The moves are real. **Not confirmed as an own reason.** | 2,553 moves, 1,794 of them to a lot for a later line. E6 (parts keep their first need date) cuts the moves to 613, and 133 lines stay. |
| D: the due time of a late lot moves (new) | **Confirmed, together with A3 to A5** | C1 alone 29 lines, with D corrected 3. Capacity off alone 37 lines, with D corrected 2. |

B and C are results of A and D. With C1 + C2, one lot grows and 11 parts move in 300 plans.

## 2. Definitions

- **Need:** a sales line together with an item, a site and a pool. The pegs lead from an order up to the line. No identifier of a plan is part of it.
- **First line of a lot:** the served line with the earliest need date, then priority, then key. Each count takes a lot once, at the need of its first line.
- **Lost station hours:** the station is open and idle. An operation of its work center has all parts in stock and a finished predecessor. For each work center I count the smaller number of idle stations and ready operations. A second counts for the schedule first, then for "other", then for the release date. So "release date" means that nothing else was ready.
  - Schedule order: the schedule starts the operation later.
  - Other: the operation has no place in the schedule, its start is over, or its setup is longer than the rest of the shift.
  - "Moved by MRP": the release date is later than the ideal one. The rest waits for a date in time. This is why one plan also has 76,098 hours.
- **Release moved later:** the last release date of the planned lots of a need is later than in the plan before.
- **Quantity grew:** the need has no open job in both plans, its lot is late, and its planned quantity is larger than before. Late means: the lot arrives after its first need date, or this date is before the plan.
- **Hours today for lots without parts:** hours of a planned lot on the day of the plan. They count from the first operation that lacks a part in stock.
- **Parts moved:** a lot or open job still needs units that it had in stock in the plan before. Now another order has them. I count only owners with the same first line.
- **Open job and second lot:** a need with an open job and a planned lot of the same item. This is normal for a need that is larger than one lot. A real second lot shows as an open job with units for nobody while MRP plans the same item ("unused jobs").
- All counts cover the 300 days of the run.

The code is `sim-core/src/delays.rs` with 13 tests on small plants in `sim-core/tests/delays.rs`. The program is `wamn-sim/examples/delays.rs`.

## 3. The eight runs

250 lines due. Same data and settings as the case of the analysis, and the same results: 219/28/3, 97/23/130, 185/35/30, 187/30/33, 178/35/37, 210/38/2.

| Run | On time | Late | Not shipped | Lost: release date (of it moved by MRP) | Lost: schedule order | Lost: other | Release moved later: needs / days | Quantity grew: needs / units / hours | Hours today for lots without parts | Parts moved to another lot: count / of these to a later line | Needs with an open job and a second lot |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 one plan | 219 | 28 | 3 | 76,098 (0) | 1,706 | 7 | 0 / 0 | 0 / 0 / 0 | 0 | 0 / 0 | 0 |
| 2 daily (base) | 97 | 23 | 130 | 96,736 (23,028) | 1,958 | 6 | 30,529 / 86,347 | 1,925 / 16,374 / 10,526 | 26,614 | 2,553 / 1,794 | 11 |
| 3 daily, early 14 | 185 | 35 | 30 | 71,404 (0) | 5,026 | 17 | 4,392 / 9,253 | 169 / 1,301 / 1,508 | 16,127 | 154 / 67 | 46 |
| 4 daily, early -1 | 187 | 30 | 33 | 0 (0) | 4,944 | 19 | 5,039 / 10,406 | 203 / 1,480 / 1,626 | 17,108 | 185 / 78 | 50 |
| 5 daily, capacity off | 178 | 35 | 37 | 72,665 (0) | 7,621 | 8 | 1,411 / 2,096 | 67 / 637 / 1,219 | 0 | 40 / 22 | 17 |
| 6 daily, order scope | 98 | 25 | 127 | 31,517 (22,301) | 2,028 | 4 | 30,264 / 85,902 | 1,895 / 16,010 / 9,662 | 26,500 | 2,635 / 1,821 | 20 |
| 7 every 7 days | 210 | 38 | 2 | 75,862 (62) | 1,989 | 9 | 211 / 576 | 1 / 3 / 16 | 454 | 4 / 2 | 1 |
| 8 daily, combine 1 | 144 | 40 | 66 | 85,903 (12,677) | 3,597 | 9 | 20,501 / 48,109 | 1,368 / 9,418 / 4,601 | 14,609 | 1,275 / 995 | 14 |

- Runs 3 and 4 do not solve the problem alone.
- Run 7 loses almost nothing. A late lot gets only a few chances to move.
- Run 8 has smaller groups, so a late part holds fewer lots.
- Stock value: one plan 21.84 million, base 23.71, early 14 22.47, early -1 22.45.

## 4. The two corrections

| | C1 = correction 5 of the analysis | C2 = correction 1 of the analysis |
|---|---|---|
| What | A planned lot whose release date is later than its required release date gets no earliest start | The due time of a late lot stays at the date that its sales line needs |
| Where | `wamn-sched/src/extract/advisory.rs`, function `load`, column `earliest_start_at`. Simulation: `sim-core/src/sched_input.rs`, function `lots` | `sim-core/src/planner.rs`, function `plan_with`, due time for `read_plan` |
| Changes | Input of the real scheduler and of the simulation. No change of MRP | **Only the simulation.** The real system needs the same in `advisory.rs`, column `due_at` |

| Run | On time | Late | Not shipped | Lost: release date (of it moved by MRP) | Lost: schedule order | Lost: other | Release moved later: needs / days | Quantity grew: needs / units / hours | Hours today for lots without parts | Parts moved to another lot: count / of these to a later line | Needs with an open job and a second lot |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| C1 start limit | 178 | 43 | 29 | 75,588 (0) | 4,968 | 8 | 4,632 / 10,245 | 193 / 1,665 / 1,761 | 14,928 | 133 / 81 | 48 |
| C2 due time | 67 | 27 | 156 | 100,949 (27,384) | 724 | 2 | 38,391 / 109,503 | 2,398 / 20,274 / 12,007 | 28,760 | 3,748 / 2,498 | 17 |
| C1 + C2 | 215 | 32 | 3 | 76,107 (0) | 1,809 | 11 | 535 / 1,037 | 1 / 3 / 16 | 1,900 | 11 / 5 | 7 |

Forms of these corrections:

| Run | On time | Late | Not shipped | Lost: release date (of it moved by MRP) | Lost: schedule order | Lost: other | Release moved later: needs / days | Quantity grew: needs / units / hours | Hours today for lots without parts | Parts moved to another lot: count / of these to a later line | Needs with an open job and a second lot |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| C1 only if the ideal release is before the plan, + C2 | 211 | 36 | 3 | 76,049 (255) | 1,939 | 11 | 743 / 1,342 | 20 / 250 / 256 | 3,170 | not counted | 10 |
| C1 and C2 only for overdue sales | 113 | 62 | 75 | 90,799 (15,612) | 1,373 | 5 | 22,633 / 57,870 | 1,347 / 10,582 / 7,093 | 24,864 | not counted | 45 |
| C1 + C2 from the stored dates | 218 | 29 | 3 | 76,094 (0) | 1,882 | 10 | 757 / 1,387 | 19 / 223 / 243 | 3,091 | 12 / 6 | 10 |
| C1 only if the ideal release is before the plan, + C2 from the stored dates | 219 | 28 | 3 | 76,042 (226) | 1,926 | 12 | 769 / 1,442 | 19 / 223 / 243 | 3,350 | 12 / 6 | 10 |
| E6 + C1 + C2 from the stored dates | 217 | 30 | 3 | 76,015 (0) | 1,897 | 11 | 739 / 1,356 | 20 / 250 / 256 | 2,984 | not counted | 7 |
| early 14 + C2 only for overdue sales | 201 | 43 | 6 | 72,381 (0) | 3,392 | 21 | 1,781 / 3,263 | 78 / 866 / 926 | 8,593 | not counted | 16 |
| early 14 + C2 from the stored dates | 216 | 29 | 5 | 73,245 (0) | 2,281 | 14 | 1,276 / 2,257 | 44 / 359 / 361 | 6,742 | not counted | 29 |
| C1 + C2 with the stored bookings of the agent an | 214 | 33 | 3 | 76,196 (0) | 1,745 | 6 | 560 / 1,082 | 3 / 23 / 43 | 1,984 | not counted | 11 |
| C2 + 2a of the agent an | 213 | 35 | 2 | 75,986 (120) | 1,929 | 8 | 644 / 1,123 | 2 / 7 / 28 | 2,824 | not counted | 5 |

- **C2 needs no new stored field.** Use receipt date minus (release date minus required release date). All three are in `mrp_planned_order`. With C1 this gives 218 on time, 29 late and 3 not shipped, as good as the way through all pegs.
- A rule only for overdue sales is too late. The line is lost before its need date.
- **The best form: C1 only for lots whose ideal release is before the plan, with C2 from the stored dates. It gives 219 on time, 28 late and 3 not shipped, the same numbers as one plan.**
- 2a is the form of the analysis in which late lots do not see the hours of lots on time.

## 5. Experiments: remove one mechanism

Each experiment is a switch in `sim-part1/experiments.patch`. All switches off gives the base result.

| Run | On time | Late | Not shipped | Lost: release date (of it moved by MRP) | Lost: schedule order | Lost: other | Release moved later: needs / days | Quantity grew: needs / units / hours | Hours today for lots without parts | Parts moved to another lot: count / of these to a later line | Needs with an open job and a second lot |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| E1 no hours before the parts | 156 | 48 | 46 | 74,846 (1,785) | 6,300 | 27 | 4,789 / 8,313 | 224 / 1,988 / 2,364 | 3,276 | 132 / 81 | 20 |
| E1 + C2 | 209 | 38 | 3 | 76,006 (215) | 2,024 | 9 | 889 / 2,058 | 19 / 223 / 243 | 732 | not counted | 10 |
| E2 no hours for late open jobs | 102 | 27 | 121 | 95,506 (22,339) | 2,039 | 6 | 30,536 / 82,670 | 1,895 / 15,499 / 9,232 | 26,325 | not counted | 8 |
| E3 hours of open jobs on the days of the schedule | 91 | 24 | 135 | 97,524 (23,549) | 1,950 | 2 | 32,982 / 92,808 | 2,031 / 16,746 / 10,967 | 26,967 | not counted | 5 |
| E4 grouping from the first need | 95 | 24 | 131 | 96,449 (23,111) | 2,054 | 6 | 30,958 / 86,224 | 1,959 / 16,472 / 9,992 | 26,635 | 2,482 / 1,748 | 21 |
| E3 + E4 | 90 | 25 | 135 | 97,079 (23,523) | 2,053 | 2 | 33,359 / 90,892 | 2,019 / 17,280 / 10,295 | 26,791 | not counted | 5 |
| E3 + E4, early 14 | 195 | 39 | 16 | 72,069 (0) | 4,397 | 22 | 3,713 / 7,340 | 124 / 1,006 / 1,062 | 15,370 | not counted | 40 |
| E5 late lots see only open jobs | 169 | 30 | 51 | 70,932 (17) | 9,254 | 33 | 3,693 / 5,728 | 121 / 1,115 / 1,783 | 21,924 | not counted | 33 |
| E5 + C2 | 213 | 34 | 3 | 76,065 (27) | 1,800 | 10 | 490 / 874 | 1 / 3 / 16 | 2,107 | not counted | 4 |
| E5 + C1 + C2 | 214 | 33 | 3 | 76,077 (0) | 1,780 | 11 | 488 / 868 | 1 / 3 / 16 | 2,087 | not counted | 4 |
| E6 part keeps the first need date | 94 | 23 | 133 | 89,732 (24,515) | 1,975 | 5 | 40,738 / 95,761 | 2,280 / 17,420 / 11,492 | 27,163 | 613 / 177 | 9 |
| E6 + C1 + C2 | 215 | 32 | 3 | 76,042 (0) | 1,825 | 10 | 535 / 1,024 | 1 / 3 / 16 | 1,854 | not counted | 6 |

| Run | On time | Late | Not shipped | Lost: release date (of it moved by MRP) | Lost: schedule order | Lost: other | Release moved later: needs / days | Quantity grew: needs / units / hours | Hours today for lots without parts | Parts moved to another lot: count / of these to a later line | Needs with an open job and a second lot |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| early 14 + C2 | 218 | 30 | 2 | 72,895 (0) | 2,432 | 12 | 870 / 1,498 | 1 / 3 / 16 | 3,728 | not counted | 14 |
| early -1 + C2 | 218 | 30 | 2 | 0 (0) | 2,434 | 13 | 865 / 1,483 | 1 / 3 / 16 | 3,723 | not counted | 10 |
| capacity off + C2 | 210 | 38 | 2 | 75,981 (0) | 1,751 | 7 | 187 / 295 | 2 / 7 / 41 | 0 | not counted | 3 |
| one plan + C1 + C2 | 219 | 28 | 3 | 76,098 (0) | 1,706 | 7 | 0 / 0 | 0 / 0 / 0 | 0 | not counted | 0 |

- E1: `mrp-core/src/capacity/production.rs`, function `Placement::commit`. A first pass finds the lots that begin before their parts. The second pass does not book their hours.
- E2 and E3: `sim-core/src/plan_input.rs`, function `update`.
- E4: `mrp-core/src/net/soft.rs`, function `Routes::group`, exactly the rule of part 2.
- E5: correction 6 of the analysis, `Production::place`. It needs load above capacity in a stored table.
- E6: `mrp-core/src/net/explode.rs`, function `run`. The need date of a part is the required release date of its parent.
- Every way to remove A3 to A5 needs C2, and C2 needs one of them.

Smallest example of A3 to A6 (test `hours_of_a_lot_without_its_part_hold_a_lot_that_could_start`): A and B each need one day on the same station, both for day 1. B has its part. The part of A arrives on day 3. MRP books A for today in each plan and B for tomorrow. The station is idle for three days. B ships on day 5. With max_days_early -1, B ships on day 1.

## 6. The unshipped lines of run 2

| Main reason | Lines | On the need date | On the last day |
|---|---:|---:|---:|
| waits for its release date | 50 | 58 | 49 |
| station has no free hours | 0 | 6 | 0 |
| a part is missing, its order was late | 0 | 2 | 0 |
| a part was given to another lot | 12 | 7 | 13 |
| the lot grew | 64 | 57 | 67 |
| other: in work or on its way | 0 | 0 | 1 |
| need date too close to the end | 4 | 0 | 0 |
| **all** | **130** | 130 | 130 |

How I find the reason: on each day from the need date to the end, I go from the line down through its orders.
- All parts of a lot come before its release date: the line waits for its release date. If the lot is released, it waits for its station.
- A part comes later than the release date: I look at the plan in which it began to be late. The lot had units that another order has now: "given to another lot". The lot needs more units than before: "the lot grew". In all other cases I go to the order that brings the part.
- The main reason is the one with the most days. The columns on the right show the reason on the need date and on the last day.
- "Too close to the end": one plan does not ship the line either, or its finished goods are in work on the last day.

**Read the 64 lines "the lot grew" with care.** They show what happened first on the way of the line. They do not prove B. The lots grow because A and D move them behind other needs. With a window from the first need (E4), 61 of 131 lines still have this reason. So the window does not stop the growth, and C1 + C2 stops it without a change of the window.

On the last day, 57 of the 130 lines end at a purchase that MRP has not placed yet. 41 end at a purchase on its way and 32 at a release date. MRP plans these purchases for the moved dates of the late lots, so it moves them too.

**Difference to the definition of the later order (record of wait reasons and late days caused):**
- It records four real times for each operation that starts, and it walks back from the real shipment. My code looks at each plan and asks what holds the line on that day.
- It ends at a lot that waited for its release date, at a purchase or at start stock. I stop earlier at a lot that grew or lost its parts, because this order asks for these two reasons.
- It shares the late days among all steps. I give each line one reason.
- It has "no free hours in the plan" for a lot that MRP moved. This is part of "waits for its release date" here.
- The parts for a final recording exist: `Planner::settled` sees the factory after each second, and `PlanWatch::read` sees each plan. The four times for each operation are not recorded.

| Sales line | Item | Need date | Days to the end | Main reason | Days with each reason |
|---|---|---|---:|---|---|
| S1-180-1 | D10-F20-06@D10-SITE | 2026-07-22 | 102 | a part was given to another lot | part taken 75, station 14, release date 13 |
| S1-42-1 | D10-F20-06@D10-SITE | 2026-07-24 | 100 | a part was given to another lot | part taken 75, release date 13, station 12 |
| S1-188-1 | D10-F20-06@D10-SITE | 2026-07-28 | 96 | a part was given to another lot | part taken 75, release date 11, station 10 |
| S1-81-1 | D10-F20-19@D10-SITE | 2026-08-04 | 89 | waits for its release date | release date 48, lot grew 39, station 1, part taken 1 |
| S1-141-1 | D10-F20-07@D10-SITE | 2026-08-05 | 88 | waits for its release date | release date 78, lot grew 8, station 2 |
| S1-170-1 | D10-F18-18@D10-SITE | 2026-08-11 | 82 | waits for its release date | release date 49, part taken 23, station 10 |
| S1-73-1 | D10-F20-19@D10-SITE | 2026-08-12 | 81 | waits for its release date | release date 41, lot grew 39, part taken 1 |
| S1-168-1 | D10-F18-18@D10-SITE | 2026-08-14 | 79 | waits for its release date | release date 36, part taken 35, station 8 |
| S1-226-1 | D10-F20-19@D10-SITE | 2026-08-14 | 79 | the lot grew | release date 39, lot grew 39, part taken 1 |
| S1-118-1 | D10-F20-07@D10-SITE | 2026-08-21 | 72 | waits for its release date | release date 64, lot grew 8 |
| S1-41-1 | D10-F17-17@D10-SITE | 2026-08-21 | 72 | the lot grew | lot grew 72 |
| S1-134-1 | D10-F10-09@D10-SITE | 2026-08-24 | 69 | the lot grew | lot grew 66, release date 3 |
| S1-48-1 | D10-F06-17@D10-SITE | 2026-08-24 | 69 | the lot grew | lot grew 54, release date 15 |
| S2-151-1 | D10-F07-14@D10-SITE-2 | 2026-08-24 | 69 | the lot grew | lot grew 69 |
| S1-228-1 | D10-F17-00@D10-SITE | 2026-08-25 | 68 | waits for its release date | release date 34, lot grew 31, part taken 3 |
| S1-82-1 | D10-F03-03@D10-SITE | 2026-08-25 | 68 | waits for its release date | release date 67, lot grew 1 |
| S1-138-1 | D10-F17-16@D10-SITE | 2026-08-26 | 67 | the lot grew | lot grew 50, part taken 16, release date 1 |
| S1-199-1 | D10-F06-17@D10-SITE | 2026-08-26 | 67 | the lot grew | lot grew 54, release date 13 |
| S1-95-1 | D10-F06-17@D10-SITE | 2026-08-26 | 67 | the lot grew | lot grew 54, release date 13 |
| S2-113-1 | D10-F07-14@D10-SITE-2 | 2026-08-27 | 66 | the lot grew | lot grew 66 |
| S1-176-1 | D10-F20-06@D10-SITE | 2026-08-28 | 65 | a part was given to another lot | part taken 65 |
| S1-19-1 | D10-F17-17@D10-SITE | 2026-08-31 | 62 | the lot grew | lot grew 62 |
| S1-220-1 | D10-F07-19@D10-SITE | 2026-08-31 | 62 | waits for its release date | release date 51, lot grew 11 |
| S1-35-1 | D10-F14-14@D10-SITE | 2026-08-31 | 62 | the lot grew | lot grew 61, release date 1 |
| S1-96-1 | D10-F03-03@D10-SITE | 2026-08-31 | 62 | waits for its release date | release date 61, lot grew 1 |
| S2-38-1 | D10-F07-14@D10-SITE-2 | 2026-08-31 | 62 | the lot grew | lot grew 62 |
| S1-158-1 | D10-F06-17@D10-SITE | 2026-09-01 | 61 | the lot grew | lot grew 54, release date 7 |
| S1-28-1 | D10-F20-07@D10-SITE | 2026-09-01 | 61 | waits for its release date | release date 53, lot grew 8 |
| S2-58-1 | D10-F09-14@D10-SITE-2 | 2026-09-02 | 60 | the lot grew | lot grew 46, release date 14 |
| S1-171-1 | D10-F10-09@D10-SITE | 2026-09-03 | 59 | the lot grew | lot grew 59 |
| S1-29-1 | D10-F14-14@D10-SITE | 2026-09-04 | 58 | the lot grew | lot grew 58 |
| S2-63-1 | D10-F19-12@D10-SITE-2 | 2026-09-04 | 58 | the lot grew | lot grew 36, release date 22 |
| S2-141-1 | D10-F14-14@D10-SITE-2 | 2026-09-07 | 55 | the lot grew | lot grew 55 |
| S2-37-1 | D10-F07-14@D10-SITE-2 | 2026-09-07 | 55 | the lot grew | lot grew 55 |
| S1-144-1 | D10-F09-09@D10-SITE | 2026-09-08 | 54 | waits for its release date | release date 54 |
| S1-185-1 | D10-F20-06@D10-SITE | 2026-09-08 | 54 | a part was given to another lot | part taken 54 |
| S1-40-1 | D10-F20-07@D10-SITE | 2026-09-08 | 54 | waits for its release date | release date 46, lot grew 8 |
| S1-143-1 | D10-F17-17@D10-SITE | 2026-09-09 | 53 | the lot grew | lot grew 53 |
| S1-179-1 | D10-F07-19@D10-SITE | 2026-09-09 | 53 | waits for its release date | release date 45, lot grew 8 |
| S1-88-1 | D10-F14-14@D10-SITE | 2026-09-10 | 52 | the lot grew | lot grew 52 |
| S1-100-1 | D10-F07-19@D10-SITE | 2026-09-11 | 51 | waits for its release date | release date 43, lot grew 8 |
| S1-131-1 | D10-F09-13@D10-SITE | 2026-09-11 | 51 | waits for its release date | release date 51 |
| S1-77-1 | D10-F09-16@D10-SITE | 2026-09-11 | 51 | the lot grew | lot grew 45, release date 6 |
| S2-147-1 | D10-F14-19@D10-SITE-2 | 2026-09-11 | 51 | the lot grew | lot grew 42, late order 5, release date 4 |
| S2-167-1 | D10-F07-14@D10-SITE-2 | 2026-09-14 | 48 | the lot grew | lot grew 48 |
| S2-195-1 | D10-F15-01@D10-SITE-2 | 2026-09-14 | 48 | a part was given to another lot | part taken 45, release date 3 |
| S2-6-1 | D10-F18-00@D10-SITE-2 | 2026-09-14 | 48 | the lot grew | lot grew 48 |
| S1-223-1 | D10-F10-14@D10-SITE | 2026-09-15 | 47 | waits for its release date | release date 24, lot grew 23 |
| S2-74-1 | D10-F18-00@D10-SITE-2 | 2026-09-15 | 47 | the lot grew | lot grew 47 |
| S1-160-1 | D10-F18-18@D10-SITE | 2026-09-16 | 46 | a part was given to another lot | part taken 34, release date 12 |
| S1-76-1 | D10-F03-03@D10-SITE | 2026-09-16 | 46 | waits for its release date | release date 45, lot grew 1 |
| S2-237-1 | D10-F09-05@D10-SITE-2 | 2026-09-16 | 46 | waits for its release date | release date 36, lot grew 10 |
| S1-16-1 | D10-F17-16@D10-SITE | 2026-09-17 | 45 | the lot grew | lot grew 45 |
| S1-6-1 | D10-F03-03@D10-SITE | 2026-09-17 | 45 | waits for its release date | release date 44, lot grew 1 |
| S2-175-1 | D10-F10-01@D10-SITE-2 | 2026-09-17 | 45 | waits for its release date | release date 45 |
| S2-66-1 | D10-F15-01@D10-SITE-2 | 2026-09-17 | 45 | a part was given to another lot | part taken 44, release date 1 |
| S2-90-1 | D10-F09-05@D10-SITE-2 | 2026-09-17 | 45 | waits for its release date | release date 35, lot grew 10 |
| S2-49-1 | D10-F08-10@D10-SITE-2 | 2026-09-18 | 44 | waits for its release date | release date 44 |
| S1-112-1 | D10-F14-14@D10-SITE | 2026-09-21 | 41 | the lot grew | lot grew 41 |
| S1-238-1 | D10-F17-16@D10-SITE | 2026-09-21 | 41 | the lot grew | lot grew 41 |
| S1-111-1 | D10-F07-19@D10-SITE | 2026-09-22 | 40 | waits for its release date | release date 36, lot grew 4 |
| S1-198-1 | D10-F17-17@D10-SITE | 2026-09-22 | 40 | the lot grew | lot grew 40 |
| S2-104-1 | D10-F06-17@D10-SITE-2 | 2026-09-23 | 39 | the lot grew | lot grew 39 |
| S1-149-1 | D10-F06-17@D10-SITE | 2026-09-24 | 38 | the lot grew | lot grew 38 |
| S2-192-1 | D10-F07-14@D10-SITE-2 | 2026-09-24 | 38 | the lot grew | lot grew 38 |
| S2-36-1 | D10-F18-00@D10-SITE-2 | 2026-09-24 | 38 | the lot grew | lot grew 38 |
| S2-62-1 | D10-F06-17@D10-SITE-2 | 2026-09-25 | 37 | the lot grew | lot grew 37 |
| S1-152-1 | D10-F10-09@D10-SITE | 2026-09-28 | 34 | the lot grew | lot grew 34 |
| S1-52-1 | D10-F01-08@D10-SITE | 2026-09-28 | 34 | waits for its release date | release date 34 |
| S2-86-1 | D10-F09-14@D10-SITE-2 | 2026-09-28 | 34 | the lot grew | lot grew 33, release date 1 |
| S1-122-1 | D10-F11-09@D10-SITE | 2026-09-29 | 33 | the lot grew | lot grew 22, release date 11 |
| S1-98-1 | D10-F18-17@D10-SITE | 2026-09-29 | 33 | the lot grew | lot grew 33 |
| S2-92-1 | D10-F10-01@D10-SITE-2 | 2026-09-29 | 33 | waits for its release date | release date 33 |
| S1-222-1 | D10-F20-07@D10-SITE | 2026-09-30 | 32 | waits for its release date | release date 29, lot grew 3 |
| S2-32-1 | D10-F09-05@D10-SITE-2 | 2026-09-30 | 32 | waits for its release date | release date 28, lot grew 4 |
| S1-240-1 | D10-F18-18@D10-SITE | 2026-10-01 | 31 | a part was given to another lot | part taken 31 |
| S2-238-1 | D10-F10-04@D10-SITE-2 | 2026-10-01 | 31 | the lot grew | lot grew 30, release date 1 |
| S1-166-1 | D10-F18-17@D10-SITE | 2026-10-02 | 30 | the lot grew | lot grew 30 |
| S1-25-1 | D10-F16-18@D10-SITE | 2026-10-02 | 30 | waits for its release date | release date 30 |
| S2-124-1 | D10-F08-10@D10-SITE-2 | 2026-10-02 | 30 | waits for its release date | release date 30 |
| S1-108-1 | D10-F16-18@D10-SITE | 2026-10-06 | 26 | waits for its release date | release date 26 |
| S2-125-1 | D10-F11-03@D10-SITE-2 | 2026-10-06 | 26 | the lot grew | lot grew 14, release date 10, late order 2 |
| S2-242-1 | D10-F18-00@D10-SITE-2 | 2026-10-06 | 26 | the lot grew | lot grew 26 |
| S1-130-1 | D10-F17-17@D10-SITE | 2026-10-07 | 25 | the lot grew | lot grew 25 |
| S1-68-1 | D10-F17-00@D10-SITE | 2026-10-07 | 25 | the lot grew | lot grew 25 |
| S2-184-1 | D10-F09-05@D10-SITE-2 | 2026-10-07 | 25 | waits for its release date | release date 21, lot grew 4 |
| S1-27-1 | D10-F18-18@D10-SITE | 2026-10-08 | 24 | a part was given to another lot | part taken 24 |
| S2-115-1 | D10-F06-17@D10-SITE-2 | 2026-10-08 | 24 | the lot grew | lot grew 24 |
| S1-113-1 | D10-F09-16@D10-SITE | 2026-10-09 | 23 | the lot grew | lot grew 23 |
| S1-155-1 | D10-F17-12@D10-SITE | 2026-10-09 | 23 | waits for its release date | release date 23 |
| S1-44-1 | D10-F09-13@D10-SITE | 2026-10-09 | 23 | waits for its release date | release date 23 |
| S2-218-1 | D10-F14-14@D10-SITE-2 | 2026-10-09 | 23 | the lot grew | lot grew 23 |
| S1-232-1 | D10-F10-09@D10-SITE | 2026-10-12 | 20 | the lot grew | lot grew 20 |
| S1-30-1 | D10-F16-18@D10-SITE | 2026-10-12 | 20 | waits for its release date | release date 20 |
| S2-178-1 | D10-F11-03@D10-SITE-2 | 2026-10-12 | 20 | waits for its release date | release date 10, lot grew 8, late order 2 |
| S2-89-1 | D10-F19-12@D10-SITE-2 | 2026-10-12 | 20 | the lot grew | lot grew 20 |
| S1-4-1 | D10-F10-14@D10-SITE | 2026-10-13 | 19 | waits for its release date | release date 14, lot grew 5 |
| S1-200-1 | D10-F07-19@D10-SITE | 2026-10-14 | 18 | waits for its release date | release date 18 |
| S1-218-1 | D10-F19-02@D10-SITE | 2026-10-14 | 18 | waits for its release date | release date 18 |
| S1-69-1 | D10-F03-03@D10-SITE | 2026-10-14 | 18 | waits for its release date | release date 18 |
| S2-170-1 | D10-F14-19@D10-SITE-2 | 2026-10-14 | 18 | the lot grew | lot grew 18 |
| S1-204-1 | D10-F17-12@D10-SITE | 2026-10-15 | 17 | waits for its release date | release date 17 |
| S2-109-1 | D10-F11-03@D10-SITE-2 | 2026-10-15 | 17 | waits for its release date | release date 8, lot grew 7, late order 2 |
| S1-212-1 | D10-F09-13@D10-SITE | 2026-10-16 | 16 | waits for its release date | release date 16 |
| S1-46-1 | D10-F11-09@D10-SITE | 2026-10-16 | 16 | the lot grew | lot grew 16 |
| S2-155-1 | D10-F15-01@D10-SITE-2 | 2026-10-16 | 16 | a part was given to another lot | part taken 16 |
| S2-193-1 | D10-F10-04@D10-SITE-2 | 2026-10-16 | 16 | the lot grew | lot grew 16 |
| S1-157-1 | D10-F09-13@D10-SITE | 2026-10-19 | 13 | waits for its release date | release date 13 |
| S2-18-1 | D10-F11-03@D10-SITE-2 | 2026-10-19 | 13 | the lot grew | lot grew 7, release date 6 |
| S2-48-1 | D10-F14-19@D10-SITE-2 | 2026-10-19 | 13 | the lot grew | lot grew 13 |
| S1-140-1 | D10-F17-00@D10-SITE | 2026-10-21 | 11 | the lot grew | lot grew 11 |
| S1-37-1 | D10-F20-06@D10-SITE | 2026-10-21 | 11 | a part was given to another lot | part taken 11 |
| S2-209-1 | D10-F11-03@D10-SITE-2 | 2026-10-21 | 11 | the lot grew | lot grew 7, release date 4 |
| S2-34-1 | D10-F06-17@D10-SITE-2 | 2026-10-21 | 11 | the lot grew | lot grew 11 |
| S2-149-1 | D10-F08-10@D10-SITE-2 | 2026-10-22 | 10 | waits for its release date | release date 10 |
| S1-64-1 | D10-F06-17@D10-SITE | 2026-10-23 | 9 | the lot grew | lot grew 9 |
| S2-140-1 | D10-F09-05@D10-SITE-2 | 2026-10-23 | 9 | waits for its release date | release date 9 |
| S2-11-1 | D10-F12-02@D10-SITE-2 | 2026-10-26 | 6 | waits for its release date | part taken 3, release date 3 |
| S1-169-1 | D10-F20-19@D10-SITE | 2026-10-27 | 5 | the lot grew | lot grew 5 |
| S1-235-1 | D10-F09-09@D10-SITE | 2026-10-27 | 5 | waits for its release date | release date 5 |
| S1-51-1 | D10-F16-18@D10-SITE | 2026-10-27 | 5 | waits for its release date | release date 5 |
| S2-24-1 | D10-F04-10@D10-SITE-2 | 2026-10-27 | 5 | need date too close to the end | in progress 4, station 1 |
| S1-189-1 | D10-F14-14@D10-SITE | 2026-10-28 | 4 | the lot grew | lot grew 4 |
| S1-213-1 | D10-F19-02@D10-SITE | 2026-10-28 | 4 | waits for its release date | release date 4 |
| S2-146-1 | D10-F10-04@D10-SITE-2 | 2026-10-28 | 4 | the lot grew | lot grew 4 |
| S1-202-1 | D10-F17-16@D10-SITE | 2026-10-29 | 3 | need date too close to the end | lot grew 3 |
| S1-63-1 | D10-F18-17@D10-SITE | 2026-10-29 | 3 | the lot grew | lot grew 3 |
| S2-41-1 | D10-F18-00@D10-SITE-2 | 2026-10-29 | 3 | the lot grew | lot grew 3 |
| S2-77-1 | D10-F14-19@D10-SITE-2 | 2026-10-29 | 3 | need date too close to the end | lot grew 3 |
| S2-134-1 | D10-F14-14@D10-SITE-2 | 2026-10-30 | 2 | need date too close to the end | lot grew 2 |

## 7. Three lines, three reasons

Every row with all days: `uv run python follow.py runs/a 2 <line>`.

**S1-82-1, waits for its release date.** 8 units of F03-03, need August 25. One plan ships it on time.

| Days | Lot: units, release, last need | What the line waits for |
|---|---|---|
| Jan 5 to Aug 17 | 15, Aug 20, Aug 31 | purchase P4190 for its planned date Aug 19 |
| Aug 18 to 19 | 15, Aug 20, Aug 31 | release of S023, then of S003, for the next day |
| Aug 20 to Sep 3 | 15, day of the plan, Aug 31 | S003 has its parts. Its release moves with each plan, from Aug 24 to Sep 10 |
| Sep 4 to 9 | 15, about one day after the plan, Aug 31 | purchase P4190 for Sep 10, because S003 is now a lot of 21 |
| Sep 10 to 30 | 23 to 25, Sep 11 to Oct 7, Sep 17 | release of S003 with 30 units, from Sep 22 to Oct 21 |
| Oct 1 to 31 | 10 to 25, Oct 9 to Nov 17, Aug 31 or Sep 17 | release of S003 with 35 units, from Oct 21 to Nov 30 |

**S1-35-1, the lot grew.** 8 units of F14-14, need August 31. One plan ships it on September 2.

| Days | Lot: units, release, last need | What the line waits for |
|---|---|---|
| Jan 5 to Aug 6 | 12, Aug 25, Sep 4 | purchase P4279 for its planned date Aug 25 |
| Aug 7 to 14 | 12, Aug 25, Sep 4 | release of S456, then of S457, one day later in each plan |
| Aug 15 to 20 | 12, Aug 25, Sep 4 | purchase P2787 for Aug 20, because S456 needs more units. S457 is now 21 units |
| Aug 21 to 31 | 12, Aug 25 to Aug 31, Sep 4 | release of S461, then purchase P4896 for Sep 2 |
| Sep 1 to 14 | 12 to 13, day of the plan, Sep 4 to Sep 14 | S456 is now 24 units. Purchase P4030, then a release from Sep 16 to Oct 2 |
| Sep 15 to 18 | 15, day of the plan, Sep 21 | purchase P1111 for Sep 25 |
| Sep 19 to Oct 31 | 8 to 15, day of the plan, Sep 21 | a new purchase of P1111. It grows from 18 to 81 units. Its order date moves from Sep 22 to Dec 3, so nobody places it |

**S1-180-1, a part was given to another lot.** 8 units of F20-06, need July 22. One plan ships it on July 27.

| Days | Lot: units, release, last need | What the line waits for |
|---|---|---|
| Jan 5 to Jul 9 | 21, Jul 16, Jul 28 | the chain of 20 parts, each in time |
| Jul 10 to 15 | 21, Jul 16, Jul 28 | release on Jul 16, all parts in stock |
| Jul 16 to 21 | 21, Jul 17 to Jul 22, Jul 28 | release date, one to four days later in each plan |
| Jul 22 to Aug 17 | 21, day of the plan or later, Jul 28 | its station. The lot is often released, but each plan schedules it 2 to 6 days later (D) |
| Aug 18 | 21, Aug 27, Jul 28 | **MRP moves the release to Aug 27. A lot of 5 for the line of Aug 28 has the release Aug 26 and gets the finished parts** |
| Aug 19 to Sep 14 | 21 to 22, Aug 27 to Sep 30, Jul 28 to Sep 8 | a new lot of S433, then new lots of the parts, 15 levels below |
| Sep 15 to Oct 31 | 22 to 25, Oct 1 to Dec 14, Sep 8 to Nov 4 | new purchases of P4283, P3445 and P2841 with moving dates |

## 8. What part 2 must build

**Build:**
1. **D, original due time.** Real system: `wamn-sched/src/extract/advisory.rs`, function `load`, column `due_at` = receipt date minus (release date minus required release date). It needs no new stored field. Firm planned orders have no required release date, so keep the present rule for them or read it from the origin order. Simulation: the closure for `read_plan` in `sim-core/src/planner.rs`. Put the formula in `sched-core` or `mrp-core`, so both use the same code. A converted job keeps this date: `wamn-mrp/src/convert.rs` writes `required_completion_at`.
2. **One way against A3 to A5.** C1 is the smallest. Use it only for lots whose required release date is before the date of the plan. Change `earliest_start_at` in the same function, and `lots` in `sim-core/src/sched_input.rs`. The other way is E1 inside MRP: a late lot books no hours before its parts can arrive. Then the plan itself is right, but MRP needs two passes and more time.

**Do not build for this problem:** E3 (hours of open jobs on the days of the schedule) and E4 (window from the first need). They change nothing here, alone or together.

| Requirement of part 2 | C1 | C2 |
|---|---|---|
| Works in the real system | yes, input of the scheduler | after point 1 |
| A plan without open jobs and overdue needs stays identical | MRP: yes. Schedule: **no, not in every case** | MRP: yes. Schedule: **no, not in every case** |
| No second lot for a late open job | yes. MRP input does not change. No unused job in C1 + C2 | yes |
| Keep "today" for late jobs | yes | yes |
| Default of max_days_early stays 0 | yes | yes |

- Example for "not in every case": the smallest example of section 5 on day 0. No job is open and no sale is overdue. MRP gives B the release date day 1. Today B starts on day 1. With C1 it starts on day 0.
- In the 250-line case the first plan has no late lot. "One plan + C1 + C2" is equal to run 1.
- The rule "ideal release before the plan" reduces this effect. It does not remove it: a new sale with a need date inside the lead time has such a release date too.
- A rule that is exact, only for overdue sales, leaves 75 lines unshipped. **So this way needs the consent of the owner to a changed schedule for late lots.** The MRP plan stays identical in all forms.

Acceptance: the best form reaches it in this case, with 219 on time, 28 late and 3 not shipped. The other forms have 211 to 218 on time. These differences are small and one case proves little. Test the form with other sets of sales.

Test 1 of part 2 asks more: each line that one plan ships on time is also on time. **The best form does not pass this.** 6 lines are late that one plan ships on time, and 6 others are on time that one plan ships late. The 6 late ones are S1-141-1 (15 days), S2-180-1 (5), S2-109-1 (4), S1-81-1 (2), S1-235-1 (1) and S1-75-1 (1). I followed only S1-141-1: it waits from July 31 to August 5 for purchase P1155, and eight more levels follow.

The 3 lines that stay unshipped are S1-202-1, S2-77-1 (both October 29) and S2-134-1 (October 30). One plan does not ship them either. At the end of the run their finished goods are in work or on their way.

## 9. Decisions and open points

1. All switches are in one program. I applied the patch for the build and removed it again. The corrections run alone and together by their switches.
2. I count made items only for moves and growth. Purchases have no hours.
3. The data has the orders of the case of the analysis. I built it again from the same files, and every common result is equal.
4. Runs 3 and 4 have a few open jobs with units for nobody while MRP plans the same item: 5 and 7 job days. The base has none. I assume that a job which starts early keeps its late planned receipt date, so MRP plans a lot that arrives earlier. I did not follow these jobs.
5. With early 14 + C2, line S2-174-1 ships 40 days late. A new grouping needs one more unit of P0495, and this purchase takes 56 days. This is an effect of new groups in each plan, not of A or D.
6. One trial, no events, one catalog, one set of sales. Differences of a few lines have no meaning.
7. The files `lines-*.csv` are packed with gzip, except for the runs `a` and `gate4-due3`. The old runs of the four settings 5 to 8 in one program (`b`) are equal to the new single runs `b5` to `b8`. The repeated run `b` passed the limit of 20 minutes, so I split it.
8. I did not test the corrections on the real database path. The analysis did this for C1.

## 10. More figures

| Run | Station hours worked | Moved with all parts there | Lost its parts | Growth because of a later need | Growth of a need before the plan | Hours before the parts, all days | Unused jobs | Held lots | Before their release: usable h | open jobs | without parts | later lines | others | Stock value |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 one plan | 19,236 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 21,839,419 |
| 2 daily (base) | 8,647 | 2,735 | 619 | 1,691 | 137 | 678,946 | 0 | 4,457 | 2,232,360 | 6,184 | 1,977,193 | 152,170 | 95,170 | 23,707,651 |
| 3 daily, early 14 | 18,024 | 202 | 24 | 154 | 22 | 204,215 | 3 | 685 | 63,331 | 5,186 | 39,138 | 9,262 | 7,781 | 22,469,534 |
| 4 daily, early -1 | 17,751 | 194 | 27 | 192 | 22 | 213,956 | 6 | 690 | 68,861 | 5,400 | 43,722 | 9,052 | 8,274 | 22,445,931 |
| 5 daily, capacity off | 17,806 | 554 | 35 | 61 | 13 | 0 | 0 | 234 | 0 | 0 | 0 | 0 | 0 | 22,678,112 |
| 6 daily, order scope | 8,668 | 2,701 | 618 | 1,677 | 119 | 675,327 | 0 | 4,546 | 2,245,320 | 6,673 | 1,981,596 | 155,889 | 99,633 | 23,687,047 |
| 7 every 7 days | 19,241 | 1 | 0 | 0 | 0 | 5,881 | 0 | 14 | 605 | 146 | 7 | 107 | 345 | 21,850,179 |
| 8 daily, combine 1 | 13,552 | 3,125 | 431 | 1,244 | 44 | 278,153 | 0 | 4,608 | 1,699,877 | 5,301 | 1,494,752 | 122,699 | 76,212 | 22,699,929 |

| Run | Station hours worked | Moved with all parts there | Lost its parts | Growth because of a later need | Growth of a need before the plan | Hours before the parts, all days | Unused jobs | Held lots | Before their release: usable h | open jobs | without parts | later lines | others | Stock value |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| C1 start limit | 17,576 | 388 | 41 | 176 | 18 | 194,560 | 2 | 696 | 57,931 | 4,677 | 31,830 | 8,424 | 11,799 | 22,466,087 |
| C2 due time | 7,290 | 3,594 | 703 | 2,129 | 148 | 814,148 | 0 | 5,832 | 3,488,746 | 8,771 | 3,102,104 | 264,173 | 112,106 | 23,926,637 |
| C1 + C2 | 19,240 | 105 | 1 | 0 | 0 | 45,380 | 0 | 106 | 4,622 | 1,075 | 453 | 1,216 | 1,901 | 21,829,845 |
| E1 no hours before the parts | 17,022 | 741 | 65 | 218 | 28 | 94,908 | 1 | 1,032 | 58,406 | 7,577 | 11,000 | 13,779 | 24,816 | 22,798,711 |
| E1 + C2 | 19,232 | 141 | 2 | 18 | 1 | 40,052 | 0 | 189 | 5,227 | 1,996 | 57 | 1,370 | 2,195 | 21,835,696 |
| E2 no hours for late open jobs | 9,047 | 2,739 | 572 | 1,686 | 102 | 652,218 | 0 | 4,479 | 2,188,512 | 7,298 | 1,956,622 | 151,396 | 71,884 | 23,510,429 |
| E3 hours of open jobs on the days of the schedule | 8,315 | 2,896 | 594 | 1,824 | 148 | 714,995 | 0 | 4,734 | 2,493,504 | 7,298 | 2,218,173 | 168,875 | 97,324 | 23,745,316 |
| E4 grouping from the first need | 8,571 | 2,745 | 602 | 1,754 | 113 | 686,291 | 0 | 4,479 | 2,287,526 | 6,944 | 2,019,364 | 165,698 | 93,943 | 23,759,688 |
| E3 + E4 | 8,428 | 2,983 | 588 | 1,800 | 117 | 703,029 | 0 | 4,781 | 2,457,605 | 7,860 | 2,195,666 | 161,907 | 90,463 | 23,764,806 |
| E3 + E4, early 14 | 18,463 | 183 | 16 | 121 | 10 | 195,489 | 2 | 632 | 51,710 | 5,250 | 31,485 | 6,885 | 6,937 | 22,249,474 |
| E5 late lots see only open jobs | 17,485 | 635 | 45 | 115 | 19 | 109,691 | 1 | 272 | 216 | 584 | 0 | 0 | 0 | 23,102,389 |
| E5 + C2 | 19,239 | 113 | 0 | 0 | 0 | 32,697 | 0 | 60 | 173 | 421 | 0 | 0 | 0 | 21,829,121 |
| E5 + C1 + C2 | 19,239 | 113 | 0 | 0 | 0 | 32,286 | 0 | 54 | 173 | 254 | 0 | 0 | 0 | 21,828,908 |
| E6 part keeps the first need date | 8,693 | 5,196 | 604 | 1,657 | 1,839 | 703,150 | 0 | 9,237 | 6,256,829 | 10,874 | 5,544,398 | 521,306 | 177,718 | 23,766,214 |
| E6 + C1 + C2 | 19,240 | 105 | 1 | 0 | 0 | 45,502 | 0 | 117 | 5,314 | 1,289 | 473 | 1,290 | 2,273 | 21,824,820 |
| early 14 + C2 | 19,300 | 86 | 6 | 0 | 0 | 50,572 | 0 | 89 | 3,888 | 924 | 607 | 699 | 1,608 | 21,758,187 |
| early -1 + C2 | 19,329 | 86 | 6 | 0 | 0 | 44,911 | 4 | 89 | 3,888 | 946 | 602 | 694 | 1,601 | 21,715,788 |
| capacity off + C2 | 19,235 | 111 | 3 | 0 | 0 | 0 | 0 | 70 | 0 | 0 | 0 | 0 | 0 | 21,818,925 |
| one plan + C1 + C2 | 19,236 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 21,839,419 |
| C1 only if the ideal release is before the plan, + C2 | 19,228 | 122 | 2 | 19 | 1 | 51,175 | 0 | 165 | 7,387 | 1,711 | 1,116 | 1,916 | 2,689 | 21,826,211 |
| C1 and C2 only for overdue sales | 12,301 | 1,580 | 290 | 1,165 | 71 | 484,161 | 2 | 2,344 | 755,698 | 7,910 | 667,206 | 39,478 | 40,735 | 22,754,867 |
| C1 + C2 from the stored dates | 19,216 | 115 | 1 | 18 | 1 | 49,149 | 0 | 119 | 3,974 | 1,232 | 442 | 626 | 1,657 | 21,835,316 |
| C1 only if the ideal release is before the plan, + C2 from the stored dates | 19,216 | 131 | 1 | 18 | 1 | 56,349 | 0 | 178 | 7,603 | 1,399 | 1,228 | 1,753 | 3,185 | 21,835,173 |
| E6 + C1 + C2 from the stored dates | 19,215 | 113 | 1 | 19 | 19 | 49,754 | 0 | 123 | 4,406 | 1,246 | 464 | 735 | 1,936 | 21,836,944 |
| early 14 + C2 only for overdue sales | 19,031 | 139 | 6 | 77 | 7 | 93,728 | 1 | 201 | 10,584 | 1,988 | 3,332 | 1,543 | 3,567 | 21,811,885 |
| early 14 + C2 from the stored dates | 19,255 | 81 | 6 | 44 | 3 | 78,207 | 1 | 131 | 5,357 | 1,004 | 1,870 | 612 | 1,786 | 21,781,327 |
| C1 + C2 with the stored bookings of the agent an | 19,239 | 100 | 1 | 2 | 1 | 49,752 | 0 | 144 | 6,523 | 1,830 | 696 | 1,412 | 2,669 | 21,833,640 |
| C2 + 2a of the agent an | 19,239 | 154 | 1 | 1 | 0 | 39,971 | 0 | 181 | 5,443 | 2,131 | 1,436 | 1,713 | 1,874 | 21,836,894 |
