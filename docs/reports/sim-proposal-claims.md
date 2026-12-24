# Test of the proposal of the owner ("Possible fix?")

Read only. I tested the text in tasks/blockG-proposal.txt against the present correction, commit d9b7f0e of the branch sched-fy.
Another agent changes the worktree fy at the same time, so I read the committed state and not the files on disk.
"Measured" means a run of the reports. "Tested" means a small test that I ran on a copy of mrp-core outside the worktrees. "Read" means that I only read the code.

## 1. Result

- The three reasons are right. **The third is not new.** The reports already name and measure it.
- **The proposal finds a real gap in the present correction.** It concerns lots that wait only for hours and have their required release still ahead. They can still get a later release date in each plan, and their purchases move too. After the required release this stops, so it is not endless.
- **Two other gaps:** The due time of the parts of a late lot still moves each day. A past due lot loses its late finish and the reason "not enough hours".
- **The column:** the present correction does not need it. The proposal needs more than the three stored dates, because the present formula then gives a wrong date. The runs show no clear gain in shipped lines from a due time through all levels.
- **The proposal does not name one rule of the present correction: past due lots reserve no hours. Keep it.** In the 500-line case, the forms with this rule leave 30 to 68 lines unshipped. The form of part 1 has no such rule and leaves 346.
- A planning time fence still makes the dates move without end, in the present form and in the proposal.

## 2. The three reasons

| Reason of the owner | Right? | Measured in | Present correction |
|---|---|---|---|
| 1. Late lots without parts block the stations | Yes | Part 1, A3 to A6. Base run: 26,614 hours of today for lots without parts, 23,028 lost station hours, 30,529 moves of a release. E1 (no hours before the parts): 46 lines not shipped in place of 130. | Solved for past due lots: they reserve nothing and release today. Lost hours for moved release dates: 86 (250 lines) and 1,434 (500 lines). **Not solved** for lots that only wait for hours. |
| 2. Late lots lose their place in line | Yes | Part 1, D. C1 alone 29 not shipped, C1 + C2 3. C2 alone is worse: 156. | Solved for the past due lot at the top. **Not solved** for its parts (due time is today in each plan) and for lots that only wait for hours. |
| 3. Parts for late lots are never hurried | Yes for the old code. **Not new.** | Analysis, section 3, point 4. Part 1, section 6: on the last day 57 of 130 lines end at a purchase that MRP has not placed. S1-35-1: the order date moves from September 22 to December 3. E6 removes this rule alone: 133 not shipped, so it is not an own reason. | Solved for past due lots, because their parts are due today. **Not solved** for lots that only wait for hours, and with a time fence. |

"A single plan ships almost everything because its dates stand still" is right: one plan 219 / 28 / 3, a plan every 7 days 210 / 38 / 2, a daily plan 97 / 23 / 130.
(Each group of three numbers is on time / late / not shipped.)

## 3. The three parts of the correction

| Part | Is it right? | Already measured? | Present correction |
|---|---|---|---|
| A. A full station delays neither the start nor the parts | Yes, with three limits: time fence, firm orders, hours of past due lots (section 6) | Start: C1 for all late lots. Start and parts: **E6 + C1 + C2, 250 lines: 215 / 32 / 3, and 217 / 30 / 3 with the stored dates.** Without E6: 215 / 32 / 3 and 218 / 29 / 3. **500 lines: not measured with the parts.** The nearest run has only the start and the original due time: 101 / 70 / 329. | Only for past due lots |
| B. The finish stays late, with the reason | Yes. I did not find this decision in the order files, only in the proposal. | No | **Contradicts it for past due lots**, see section 4 |
| C. A fixed due date through all levels | The idea is right. The gain is not proven. | Yes, with pegs in memory, see below | Top lot only, from three stored dates |

Due time through all levels, against the stored dates. All other rules are equal in each pair:

| Pair | Case | Stored dates | All levels |
|---|---|---|---|
| Form of part 1 | 250 | 219 / 28 / 3 | 216 / 31 / 3 |
| Form of part 1 | 500 | 86 / 68 / 346 | 83 / 66 / 351 |
| Past due lots reserve nothing | 250 | 214 / 33 / 3 | 212 / 35 / 3 |
| Past due lots reserve nothing | 500 | 160 / 282 / 58 | 153 / 300 / 47 |

The best result for all levels is 11 fewer unshipped lines, with 7 fewer on time. The reports say that small differences have no meaning.

"Who goes first for scarce parts" is a separate change inside MRP. A stored column alone does not do it.
- Today MRP sorts by need date, then priority, then order number (net/state.rs:205). All parts of late lots are due today, so the order number decides.
- Tested on day 9 with one part in stock: the part goes to the sale of day 5 and not to the sale of day 1. The order for the older sale has the higher number.
- With the rule of E6 the older sale gets the part.
- E6 cut the moves of parts from 2,553 to 613, but no more lines shipped.

## 4. (a) Lots that wait for hours

**Yes, the present form still moves them.** Code: capacity/production.rs, function release_past_due, returns every lot that is not past due without a change. Its parts are due on the moved release (net/explode.rs:43).

Tested example. One station, 8 hours each day. Another product needs the whole station on each of the next 30 days. Each day a new sale comes at the end.
The pump is due on day 8 and takes one day, so its required release is day 7. Its part has 5 days of lead time.

| Day of the plan | Present: release | Present: purchase | Proposal: release | Proposal: purchase |
|---:|---:|---|---:|---|
| 0 | 30 | order on day 25 | 7 | order on day 2 |
| 1 | 31 | order on day 26 | 7 | order on day 2 |
| 2 | 32 | order on day 27 | 7 | **ordered today, arrives on day 7** |
| 7 | 37 | order on day 32 | 7 | in stock |
| 8 | 8 (now past due) | **ordered today, arrives on day 13** | 8 | in stock |

- The purchase stays 25 days away for 8 plans. Then it is 6 days too late.
- **Longest time:** until the day after the required release. From then on the lot is past due and stands on today, with all its levels.
- **Longest loss for a purchase:** its lead time plus one day. For a chain it is the lead time of all levels plus one day. The longest chain of the demo has about 112 calendar days. This needs a station that is full in every plan until the required release.
- The due time in the scheduler also moves, from day 31 to day 38. On day 8 it jumps back to day 8.
- If the factory follows the plan, the release does not move. If new sales, stops or late jobs fill the days again, it moves.
- A late open job alone fills only today, so it moves such a lot by about one day for each level. Test a_late_open_job_holds_other_work_only_until_it_is_past_due: the pump is ready on day 6, not on day 4.
- How many lines this costs in the 500-line case is not measured. There, each plan from July to October has 142 to 352 late lots. The files do not say which of them only wait for hours.

**The late finish is lost.** In the same example, the plans of days 0 to 7 show a finish between day 31 and day 38. They give the reason "Insufficient capacity at Mill". On day 8 the station is as full as before. The plan now shows a receipt on day 9 and no such message.
The reason: a past due lot sees only existing orders. This is the opposite of part B of the proposal.

**The planning time fence keeps the endless move.** Test: the pump has a fence of 3 days, and its part has 2 days of lead time. In 8 of 8 plans the purchase date is tomorrow. The proposal with the fence gives the same.
With 5 days of lead time the purchase goes out on day 0. So this needs a part with a shorter lead time than the fence. The demo has no fence, so no run shows this.

## 5. (b) Is a new column necessary?

**For the present correction: no. For parts A and B of the proposal: the three dates are not enough.**
The formula is receipt date minus (release date minus required release date). Release and receipt must move together for it. In the proposal, the release stays on day 7 and the receipt goes to day 31, so the formula gives day 31. Tested: it gives 31 to 38 on days 0 to 7.

| Case | Column, written by MRP | Three stored dates (present) | Way through mrp_pegging and mrp_requirement |
|---|---|---|---|
| Part of a late lot | Fixed. MRP must pass the date down before it plans the part. | **Moves each day.** Tested: motor due on day 5, 6, 7 and so on, pump always on day 5 | Fixed, but needs all levels above |
| Combined lot, several sales | Needs a rule. Use the earliest date of all needs of the lot, not only of the first need. | Date of the first need in the group. Good at the top. For parts all late needs are "today". | Earliest date of all pegs. The latest delay is also possible, so it needs the same rule. |
| Safety stock, reorder point | No sale, so no fixed date. Use the receipt date. It moves each day, because no table holds the first day of the low stock. | The same: the required release is never before today | No peg for the stock itself. The same fallback. |
| Forecast | Date of the forecast. It is fixed. | Fixed at the top level | Fixed |
| Firm order, origin run deleted | Right. Firming must copy the column. | Receipt date at firming. It is too late, but it does not move. | Works through the pegs of the present run |
| Converted order | Copy it into required_completion_at. No new column for work orders. | Already written there. For a part it is the date of the last plan. It does not move after that. | Must be calculated at conversion, with the old run |
| Weekends | Exact | **Up to 2 days wrong and back again.** Tested: a sale due on Friday gets Sunday, then Friday again | Exact with calendars, else the same error |
| Visible for users | Yes | No, only the result in the schedule | No |

- A deleted origin run cannot happen today. The database refuses to delete a run with rows (wamn-adaptation.md, "Run cleanup and retention").
- The way through the pegs needs one step for each level. A plain recursive query follows each path again, so shared parts multiply. Do it in memory, level by level. The simulation did this for the measurements.
- **A fourth way without a column:** use the rule of E6. The parts of a late lot keep the required release of their parent as need date. Then the present formula is fixed at all levels. Tested: motor always due on day 4. Measured at 250 lines: 217 / 30 / 3. But the need date in mrp_requirement can then lie before today. The MRP document does not allow this. The formula also still fails with part B.

**My choice:** take the column for parts A and B. It is then the simplest exact form, and users can see it. Do not promise more shipped lines from it.

Writers and readers. The line counts are my estimate:

| Place | Change | Lines |
|---|---|---:|
| Migration (0016 to 0020 are taken) | One date on mrp_planned_order and one on mrp_firm_planned_order. Allow null for old runs. A required value needs an update of finished runs, as in 0011. | 15 to 25 |
| mrp-core | Result and compact row (its size limit of 64 bytes must grow), need of a part, lot, group, sort, phantom parts, transfers | 100 to 150 |
| persist.rs, persist/load.rs | Write and read the column | 5 |
| validate_result | A work order for a need must have a date | 5 to 10 |
| firm.rs | Copy at firming | 5 |
| convert.rs | Simpler: no join to the origin run | about 0 |
| Scheduler: advisory.rs | Simpler: read the column, else the receipt date. transfers.rs is optional, only for the count of late transfers. | -10 to +10 |
| API | Table reads find columns in the database. The answer of the firm command needs one line. | 1 to 5 |
| openapi.json | Built by the example, three places | about 20, generated |
| Simulation | planner.rs takes the column in place of the formula | 5 |
| **Program code** | | **about 150 to 220** |
| Tests and documents | MRP, scheduling and adaptation documents, README. A required value also changes 11 test inserts for planned orders and 9 for firm orders. | 200 to 300 |

## 6. (c) Where the proposal could make a plan worse

| Point | Effect | Advice |
|---|---|---|
| **Hours of late lots** | The proposal does not name this point. Lines not shipped with 500 lines: 329 to 351 for late lots that wait behind others and book hours. 39, 76 and 132 for late lots that see only existing work but still book hours. 30 to 68 for late lots that book nothing. | Keep the present rule: past due lots reserve nothing. |
| Hours of a lot that waits | MRP books it on day 30, but the scheduler can start it on day 7. MRP still shows day 7 as full with other work, so another lot must wait. | Accept it. The daily load of MRP is then a forecast. Say so in the document. |
| Early stock | In the example, the part arrives on day 7. If the station really is full until day 30, it waits 23 days. With a due date of day 8 the scheduler can also put the pump first, and other lots become late. | The amount is not measured with 500 lines. At 250 lines E6 changes the stock value by less than 0.1 percent. |
| Purchases today although a station is full for weeks | Yes. This is the wish of the owner. Money goes out for all late sales at the same time. | Show the late finish (part B), so a buyer can see it. |
| "On-time lots do not change their start dates" | **Not exact.** Parts of late lots take earlier hours and join other groups. Tested with 619 random plans that have a waiting lot: 194 of 6,848 on-time make lots changed, in 122 plans. 9 sales had less on time, 20 had more. | Do not promise it. |
| Firming a lot that waits | Read: a firm order counts the days from release to receipt as its run time (extract/firm_planned_orders.rs:61). With release day 7 and receipt day 31 that is 24 days for one day of work. If its part is late, the projected finish is far too late. | Must be corrected together with part A |
| max_days_early | With 0, the lot can start on its required release. N gives N more days. With -1 only the parts and the due time change. | No conflict |
| capacity_buffer_days | The required release after a failed search is calculated without the buffer. A lot that misses only its buffer is not late. | No conflict |
| Planning time fence | "Not before today" breaks the fence. With the fence the dates move without end (section 4). | **Decision of the owner.** I propose: the release keeps the fence, but the parts of a past due lot are due today. |
| Transfers | No hours, so part A does not apply to them. A late transfer leaves today, and the lot at the other site is due today. This due time moves each day, as for other parts. The scheduler gives transfers no priority. | Pass the date down through transfers too |
| Planned receipts of late lots | If the finish of a past due lot becomes late again (part B), more existing late receipts can cover the same need. | Good for stock, but the plans change. Test it. |

## 7. (d) Conflicts with documents and decisions

| Source | Text | Conflict |
|---|---|---|
| tasks/blockE.txt, "Stop only if" | Stop for a change of a stored table in part 2 | Yes. The owner names it himself. Only his yes removes it. |
| tasks/blockE.txt, part 2 | A plan without open jobs and without overdue needs stays identical | Yes. Part A changes each plan with a lot that waits for hours, also without an overdue sale. In the measured cases the first plan has no late lot (0 of 5,331 and 0 of 7,877). So one plan stays equal there. The present form already breaks this rule for past due lots. |
| tasks/blockE.txt | max_days_early stays 0 | No conflict |
| MRP document 4.1, daily placement, step 5 | Release on the first booked date | Yes, must change |
| MRP document 4.1, child need dates | Always the release date | Part A: no, the release date itself changes. The rule of E6: yes. |
| MRP document 4.1 and rows 28 and 197, time fence | Release not before the fence | Yes, for the literal text "not before today" |
| MRP document, rows 199, 218 and 265 | Lots that wait release on the first free day | The release dates change. The finish and the messages can stay. |
| MRP document, "Hours of existing orders" | A full day offers no time to new lots | No for the booking, yes for the start date |
| Scheduling document 4 | max_days_early 0 keeps the release date of MRP | No, because MRP sets the earlier date |
| Scheduling document, "Orders and results" | Due time = receipt date, now minus the moved days, without a stored column | Yes, must change |
| Block E, "do not replace the receipt date today of a late job" | - | No conflict |

## 8. What I would answer to the owner

1. Yes to part A, as an addition to the present correction and not as a replacement. In my copy it needed about 10 lines in mrp-core. The correction for firm orders is not in this number.
2. Yes to part B. The present correction lost it for past due lots.
3. Yes to the column, for exact dates and for the user. The runs do not show that it ships more lines.
4. Two decisions are open: the time fence, and the rule for lots without a sale (receipt date).
5. Before a decision on the replacement: measure A + B + C together with "past due lots reserve no hours" at 500 lines. The 250-line case cannot tell the forms apart. Nearly all good forms have 209 to 219 lines on time and 2 or 3 unshipped.
6. The owner asks for a test that no order date keeps moving away. In the example of section 4, the present form fails it. With a time fence, both forms fail it.

## 9. Method and limits

- Tests: scratch/claims-core/crates/mrp-core/tests/claims.rs, and zz_compare_forms in tests/capacity/random.rs of the same copy. "Proposal" there means a new release date for a lot that waits for hours. It is the later of the required release and the first allowed day. The lot keeps its booked hours and its late receipt.
- These tests use MRP alone. No scheduler and no factory ran, so they show dates and not shipped lines.
- I started no simulation run. The figures for shipped lines come from the reports and the files in sim-correction/runs and sim-part1/runs.
- I created no database and changed no worktree. My build files are deleted.
