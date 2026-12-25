# Test of the proposal of the owner

Experiment for wrp-98i.9. Worktree worktree fy, branch sched-fy, on top of d9b7f0e. Not committed, not for merge.
Program, scripts and results: sim-proposal/.

## 1. Result

- **The proposal alone does not solve the full load.** P1 ships 190 of 500 lines in time. The present correction ships 181 and one plan 387. In a second set of 500 lines, P1 is behind the present correction (240 and 255).
- P1 does help the late lines. Fewer lines stay unshipped (42 and 63) and they are less late (7.4 and 11.7 days).
- **One more rule gives most of the gain: MRP joins only needs with close fixed dates into one lot.** Today all late needs fall on the day of the plan, and MRP puts them into one large lot. This lot then waits for all its parts.
- P1 with this rule (P1G): 265 / 217 / 18 and 312 / 181 / 7. With max_days_early 14 as well: 321 / 170 / 9 and 331 / 158 / 11.
- With 250 lines all forms are close to one plan.
- The price: one plan changes. With 500 lines, the fixed due time lowers it from 387 to 332 in time. With the group rule as well, it is 354.
- Reason 3 of the owner is real, but "forever" did not happen. MRP placed every purchase of an unshipped line before the end.

## 2. The setup is the same

| Case | Expected | Measured |
|---|---|---|
| Present form, 250 lines, first sales | 216 / 31 / 3 | 216 / 31 / 3 |
| Present form, 500 lines | 181 / 256 / 63 | 181 / 256 / 63 |
| One plan, 250 lines | 219 / 28 / 3 | 219 / 28 / 3 |
| One plan, 500 lines | 387 / 107 / 6 | 387 / 107 / 6 |

Every line has the same ship date as in the runs of the author. This holds for all four cases, with the present form and with one plan.

All runs: no events, one trial, daily replan, capacity on, combine_days 7. max_days_early is 0 except where a table says 14. The plan of day 0 stays until day 140 (May 25). The author showed that this changes nothing.

I added a fifth set, "500 lines, second sales" (seeds 11 and 12). I chose the extra rules with the first 500 lines, so the second set is a check. One plan gives 366 / 131 / 3 there, the same as in the earlier analysis.

## 3. Forms

| Form | Release of a lot that is late from the hours limit | Hours of a past due lot | Due time in the scheduler | Order for scarce parts | Groups |
|---|---|---|---|---|---|
| P0, present | past due: today. Others: first free hours | none | stored dates | need date, priority | need date |
| P1, proposal | date without the hours limit, not before today | booked | fixed | fixed date for needs of today | need date |
| P2 | as P1 | booked | stored dates | as P1 | need date |
| P3 | as P1 | none | fixed | as P1 | need date |
| P4 | as P1 | none | stored dates | as P0 | need date |
| P5 | as P1 | booked | fixed | as P0 | need date |
| P1G, P3G | as P1, P3 | as P1, P3 | fixed | as P1 | **also fixed date** |

How I read the proposal:
- "Date without the hours limit" is `required_release_date`. MRP already stores it for a late lot, from the normal lead time.
- The fixed date starts at the need date of the sale. At each level I subtract the normal lead time and the goods processing days. A lot that serves several sales takes the earliest date.
- An open job keeps the due time that it had at its start.
- **Scarce parts: a small change is enough.** MRP gives parts in the order of the need date. All late lots need their parts today, so the fixed date decides between them.
- Not built: MRP books hours item by item. The fixed date does not change this order. With the new release rule, it decides only the expected finish of a late lot.

## 4. Results

On time / late / not shipped:

| Form | 250, first | 250, second | 250, third | 500, first | 500, second |
|---|---:|---:|---:|---:|---:|
| **One plan, present code** | 219 / 28 / 3 | 223 / 27 / 0 | 226 / 24 / 0 | **387 / 107 / 6** | **366 / 131 / 3** |
| P0, present | 216 / 31 / 3 | 226 / 24 / 0 | 233 / 16 / 1 | 181 / 256 / 63 | 255 / 217 / 28 |
| **P1, proposal** | 216 / 32 / 2 | 225 / 25 / 0 | 223 / 25 / 2 | **190 / 268 / 42** | **240 / 238 / 22** |
| P2 | 215 / 32 / 3 | 225 / 25 / 0 | 231 / 16 / 3 | 286 / 147 / 67 | 302 / 150 / 48 |
| P3 | 213 / 35 / 2 | 222 / 28 / 0 | 222 / 26 / 2 | 216 / 264 / 20 | 252 / 223 / 25 |
| P4 | 216 / 31 / 3 | 225 / 25 / 0 | 232 / 17 / 1 | 198 / 265 / 37 | 264 / 218 / 18 |
| P5 | 216 / 32 / 2 | 225 / 25 / 0 | 223 / 25 / 2 | 175 / 295 / 30 | 224 / 254 / 22 |
| **P1G** | 214 / 34 / 2 | 226 / 24 / 0 | 226 / 22 / 2 | **265 / 217 / 18** | **312 / 181 / 7** |
| P3G | 213 / 35 / 2 | 223 / 27 / 0 | 225 / 23 / 2 | 282 / 206 / 12 | 308 / 184 / 8 |
| **P1G, max_days_early 14** | 218 / 31 / 1 | 233 / 17 / 0 | 228 / 20 / 2 | **321 / 170 / 9** | **331 / 158 / 11** |
| P3G, max_days_early 14 | 218 / 31 / 1 | 233 / 17 / 0 | 228 / 20 / 2 | 316 / 167 / 17 | 350 / 144 / 6 |

Mean days late (only lines shipped late) / average stock value in million / setup hours:

| Form | 250, first | 250, second | 250, third | 500, first | 500, second |
|---|---:|---:|---:|---:|---:|
| One plan | 2.6 / 21.84 / 2,579 | 1.9 / 22.10 / 2,250 | 2.2 / 21.89 / 2,122 | 2.5 / 22.65 / 3,622 | 2.6 / 23.14 / 3,120 |
| P0, present | 3.3 / 21.84 / 2,572 | 3.2 / 22.08 / 2,228 | 2.4 / 21.88 / 2,123 | 11.7 / 23.35 / 3,398 | 9.2 / 23.94 / 3,012 |
| P1, proposal | 3.0 / 21.82 / 2,583 | 2.7 / 22.07 / 2,224 | 2.3 / 21.90 / 2,116 | 7.4 / 23.24 / 3,624 | 6.0 / 23.46 / 3,078 |
| P2 | 3.3 / 21.84 / 2,574 | 3.2 / 22.10 / 2,226 | 2.4 / 21.89 / 2,125 | 13.6 / 24.29 / 3,588 | 8.7 / 24.66 / 3,042 |
| P3 | 3.1 / 21.82 / 2,578 | 2.6 / 22.08 / 2,226 | 2.2 / 21.90 / 2,116 | 7.2 / 22.85 / 3,546 | 6.8 / 23.53 / 3,086 |
| P4 | 3.3 / 21.84 / 2,572 | 3.1 / 22.09 / 2,228 | 2.5 / 21.89 / 2,126 | 10.6 / 23.17 / 3,496 | 7.3 / 23.83 / 3,072 |
| P5 | 3.0 / 21.82 / 2,583 | 2.7 / 22.07 / 2,224 | 2.3 / 21.90 / 2,116 | 7.8 / 23.13 / 3,658 | 6.1 / 23.44 / 3,094 |
| P1G | 3.2 / 21.84 / 2,648 | 2.2 / 22.07 / 2,289 | 2.2 / 21.89 / 2,131 | 4.6 / 22.69 / 4,238 | 3.4 / 23.19 / 3,422 |
| P3G | 3.9 / 21.87 / 2,654 | 2.3 / 22.07 / 2,298 | 2.1 / 21.89 / 2,131 | 4.8 / 22.74 / 4,141 | 4.0 / 23.29 / 3,388 |
| P1G, early 14 | 4.5 / 21.75 / 2,651 | 2.0 / 21.96 / 2,296 | 1.8 / 21.78 / 2,136 | 4.9 / 22.64 / 4,281 | 5.1 / 23.37 / 3,496 |
| P3G, early 14 | 4.6 / 21.75 / 2,650 | 2.0 / 21.96 / 2,296 | 1.8 / 21.78 / 2,136 | 6.2 / 22.63 / 4,255 | 3.9 / 23.17 / 3,436 |

The mean days late are the value of the program. The report of the author has slightly higher figures (one plan 2.9), so do not mix both.

What the forms show:
- **The stock does not rise.** The owner expected more stock. The late goods leave the plant earlier, and this has more weight.
- **P2 looks good, but it gives up the late lines.** Its due times move with each plan. New orders pass the late ones, so more lines are in time, but 67 and 48 lines are never shipped. The plant also works fewer hours (25,535, one plan 29,116).
- The fixed date for scarce parts helps the lines in time (P1 and P5: 190 and 175, 240 and 224). For unshipped lines it shows no clear effect.
- Hours booked or not booked for past due lots (P1 and P3): no clear winner. With the group rule both forms are equal in practice.
- The group rule needs 11 to 17 percent more setup hours than P1 at full load, because the lots are smaller.
- In the third 250-line case, the fixed due time costs 7 to 11 lines in time (max_days_early 0). In the other two cases it costs 0 to 4. Such differences are small.

## 5. Which plans stay identical?

| Question | P2, P4 | P1, P3, P5 | P1G, P3G |
|---|---|---|---|
| One plan: lines with another ship date, 250 lines (first, second, third) | 0, 0, 0 | 8, 10, 17 | not counted |
| One plan: lines with another ship date, 500 lines (of 750 lines in the data) | 0 | 148 | 138 |
| One plan, 500 lines | 387 / 107 / 6 | 332 / 160 / 8 | 354 / 138 / 8 |
| Same, max_days_early 14 (present code: 386 / 108 / 6) | not measured | not measured | 385 / 107 / 8 |
| Random plans without a late lot: MRP result | identical | identical | not tested |
| Random plans without a late lot: due time | identical | another in 62 of 71 | not tested |

- The random test has 5,000 small plans. 71 of them have no late lot. MRP is identical in all 71, for P1 to P5.
- **The fixed due time changes plans without a late lot.** The later weeks are full, so the capacity plan makes some lots weeks early. The fixed date does not know this. The scheduler then treats these early lots as not urgent, and they lose their place.
- With max_days_early 14 this loss is gone in one plan.

I tried two ways to keep one plan identical. Both work for one plan, but the daily replan gets worse (500 lines, first sales):

| Way | Without group rule | With group rule |
|---|---|---|
| Fixed due time for all lots (P3, P3G) | 216 / 264 / 20 | **282 / 206 / 12** |
| A lot in time keeps its own dates | 157 / 317 / 26 | 187 / 299 / 14 |
| Due time = receipt date of the first plan (this needs a stored date) | 156 / 289 / 55 | 155 / 326 / 19 |

So all lots need the same measure. A mixture of two measures puts late lots behind lots that are planned early.

## 6. Reason 3 of the owner

A need is one item at one site for one sales line. Every line that an order serves counts. "Moved" means: the last planned release is later than in the plan of the day before.

500 lines, first sales. Late lines include unshipped lines.

| Form | Purchase needs moved | Plans with a move | Make needs moved | Plans with a move | Late lines | with a moved purchase | with 5 or more moves of one purchase |
|---|---:|---:|---:|---:|---:|---:|---:|
| One plan | 0 | 0 | 0 | 0 | 113 | 0 | 0 |
| P0 | 7,469 of 26,438 | 25,000 | 8,914 of 10,715 | 89,639 | 323 | 286 | 191 |
| P1 | 7,447 of 26,455 | 26,825 | 8,916 of 10,764 | 81,582 | 314 | 273 | 184 |
| P2 | 7,552 of 26,471 | 26,225 | 8,290 of 10,769 | 102,865 | 215 | 189 | 126 |
| P3 | 7,298 of 26,373 | 24,550 | 8,607 of 10,744 | 77,212 | 286 | 244 | 160 |
| P4 | 7,277 of 26,365 | 23,328 | 8,932 of 10,747 | 80,637 | 306 | 262 | 162 |
| P5 | 7,463 of 26,525 | 25,879 | 8,894 of 10,774 | 79,062 | 326 | 285 | 193 |
| P1G | 7,106 of 26,142 | 25,239 | 8,089 of 10,673 | 63,462 | 237 | 215 | 152 |
| P3G | 6,953 of 26,080 | 25,095 | 7,865 of 10,651 | 63,273 | 221 | 196 | 138 |

- A moved purchase moves in 2 to 3 plans (median). The highest number is 25.
- **"Forever" did not happen.** No unshipped line has a purchase that MRP still plans on the last day. I counted P0 to P5, P1G and P3G.
- The moves alone do not make a line late. In P3G, 183 lines in time also have a moved purchase.
- The proposal hardly changes the number of moves. Most moves belong to lots that are still in time. In P3G these lots moved by 182,000 days in total, and late lots by 20,000.
- So a test "no order date of an unshipped line keeps moving away" passes with the present form too. It does not show the problem of the full load.

## 7. Why the daily replan stays below one plan

I followed the best form without another setting, P3G. One plan ships 128 lines in time that P3G does not. 98 of these are one to five days late, and 5 are not shipped.

### Ten lines

I took every twelfth line of the list, by need date. "One" is one plan and "daily" is P3G.

| Line | Days late | What happened | Main reason |
|---|---:|---|---|
| S1-9-1 | 1 | The parts came on the same days as in one plan. Two final lots compete on July 14 and 15. | station order |
| S1-170-1 | 2 | Lots of the chain start 6 to 11 days later (A3040: one July 16, daily July 27). The final lot of 7 units starts August 10, one August 3. | release moved later |
| S1-138-1 | 6 | Units of part P4519 go to another lot. The final lot waits for the next purchase. It starts August 25, one August 13. | parts given to another lot |
| S1-144-1 | 3 | The chain starts 4 days later (A0637: August 28, September 1). The released final lot waits from September 3 to 9 for its station. | station order |
| S1-77-1 | 4 | The line waits until September 2 for purchases P1557 and P0838. A0692 starts September 1, one August 19. | purchase too late |
| S2-29-1 | 5 | Lot S113 starts September 16, one August 17. All parts were there on September 11 at the latest, but its planned release was later. | release moved later |
| S1-128-1 | 4 | A lot in the chain grew and waited for purchase P3250. S783 starts 4 days later. | grown lot |
| S1-175-1 | 2 | A lot in the chain grew and waited for purchase P3481 until October 6. The final lot then waits for its station. | grown lot |
| S1-212-1 | 4 | Another lot takes the units of S153. S153 starts October 5, one September 23. | parts given to another lot |
| S2-149-1 | 4 | The parts are there in time. The final lot has one day and waits for its station from October 15 to 20. It then goes to site 2. | station order |

Three lines have the station order, two each a later release, parts of another lot and a grown lot, and one a late purchase.
The main reason is my reading of the plans. Most lines have two or three reasons, and the last lot waits for its station in almost every one.

### All 128 lines

I counted the days from 15 days before the need date to the shipment. This uses the reasons of part 1.

| Main reason | P0 (223 lines) | P1 (211) | P3 (187) | P3G (128) | P3G, early 14 (99) |
|---|---:|---:|---:|---:|---:|
| Parts are there or come in time, the release date is later | 52 | 59 | 52 | **59** | 24 |
| Released with all parts, other work gets the station first | 52 | 54 | 59 | 31 | 26 |
| **The lot grew** | **93** | **74** | **58** | **14** | 17 |
| A purchase is late | 14 | 3 | 8 | 13 | 17 |
| Another lot got the part | 12 | 20 | 10 | 11 | 15 |
| Units in stock | 0 | 1 | 0 | 0 | 0 |

### The chain of events

1. The first plan fills all hours of July to October and puts the rest into March to June. It plans each lot as late as possible, so the plan has no spare time.
2. Until June 4, the daily plans are equal to one plan. On June 9 a few lots miss their day. In P3, 51 lots are late in the new plan. MRP also gives 510 lots that are still in time a later release, by 2,819 days in total.
3. The hours of June are then lost. The stations wait for later release dates. Busy hours in June: one plan 4,972, P0 3,850, P1 3,550, P1G 4,285, P3G 4,401. The first sale is due in July.
4. From then on, more lots are late each day. All their needs fall on the day of the plan. combine_days joins them, although their sales are weeks apart. The lot A3464 grew from 16 to 21 and then to 29 units. Its scheduled start moved from June 9 to June 19 and then to August 12.

The group rule removes point 4. max_days_early 14 removes a part of point 3.

Other forms that support this (500 lines, first sales):

| Form | On time / late / not shipped | What it shows |
|---|---|---|
| P0 with the group rule only | 200 / 281 / 19 | The group rule alone removes most unshipped lines. |
| P0, early 14 | 198 / 260 / 42 | An earlier start alone is not enough. |
| P3, early 14 | 238 / 232 / 30 | Same |
| P3, combine_days 1 (one plan: 390 / 102 / 8) | 199 / 279 / 22 | No groups at all: mean days late 4.3, but 58 percent more setup hours. |
| P3, late lots released on the earlier of the ideal date and the first free hours | 188 / 270 / 42 | Worse: more parts are needed at once. |
| P3, all late lots released today | 176 / 269 / 55 | Same. So the release date of the owner is the best of the three. |

## 8. Recommendation

1. Take P1 of the owner, **and add the group rule**. MRP then joins only needs with fixed dates less than combine_days apart. Without this rule, P1 is not clearly better than the present form.
2. Set max_days_early to 14 as the default, or tell the users to do it. The owner must decide, because he chose 0.
3. MRP needs no new column for this. It calculates the fixed date in each run, from the sale down, in the same pass. The scheduler needs the date of each planned order. A new column on planned orders is the simple way, and users can see it. I did not test the way through the pegs in the database.
4. Tell the owner that one plan changes. This is against his wish that plans without a late lot stay the same. For P1 it is only the order in the schedule. With the group rule, MRP changes too.
5. A daily replan still has 35 to 66 fewer lines in time than one plan at full load. The rest is the lost early production: MRP moves lots in time to later dates. I assume that a lot in time must keep its release date from the plan before. This needs a stored date in MRP. I tested only a small part of it, in the scheduler and with other changes (SGK in section 10). So the effect is open.

## 9. Limits

- One trial without events. Two sets with full load.
- **I ran only the simulation.** The database path of the scheduler does not have these forms, and no stored table changed. The check on `mrp_capacity_load` was not tested.
- I added the group rule after I saw the first results. The second set of 500 lines confirms it (240 to 312 lines in time).
- The 64 active tests of `mrp-core/tests/capacity.rs` pass with all switches off. I did not run the other tests. The row limit of 64 bytes for a planned order is now 72 in the experiment.
- The fixed date of a part for an open job is its need date.
- The machine had much load. A run took 5 to 10 minutes.

## 10. How to repeat it

1. Take commit d9b7f0e and apply `sim-proposal/proposal.patch`. The worktree fy holds this state.
2. Build: `cargo build --release -j 3 -p wamn-sim --example proposal`.
3. Load a case with `load.sh <database> <seed1> <seed2> <orders per site> <orders after> [orders file]`. It needs the programs wamn-mrp and wamn-planning-api in `sim-proposal/bin`.

| Case | Arguments |
|---|---|
| 250, first | 1 2 250 125 sim-part1/orders.txt |
| 250, second and third | 11 12 125 63, and 21 22 125 63 |
| 500, first and second | 1 2 250 125, and 11 12 250 125 |

4. Run: `run.sh <program> <database> <folder>`. Each folder in `sim-proposal/runs` has settings.json and env.txt. `run.sh` skips a folder with a finished run, so use a new folder.

| Switch | Level | Meaning |
|---|---|---|
| EXP_RELEASE | 1 | release rule of the owner for each lot that is late from the hours limit |
| | 2, 3 | first free hours if earlier, always today |
| EXP_HOURS | 1 | a past due lot books hours |
| EXP_DUE | 1 | fixed due time from the first sale and normal lead times |
| | 2, 3 | same, but lots in time keep their dates. Receipt date of the first plan |
| EXP_PARTS | 1 | fixed date decides for scarce parts |
| EXP_GROUP | 1 | group rule |
| EXP_GUARD | 1 | a lot in time passes on its own dates |
| EXP_KEEP | 1 | the scheduler can start a lot on the release date of an earlier plan |
| EXP_FROM | 140 | first daily replan |
| EXP_DUMP | folder | writes each lot of each plan |

| Form | Switches with level 1, all others 0 |
|---|---|
| P1 | RELEASE, HOURS, DUE, PARTS |
| P2 | RELEASE, HOURS, PARTS |
| P3 | RELEASE, DUE, PARTS |
| P4 | RELEASE |
| P5 | RELEASE, HOURS, DUE |
| P1G, P3G | P1 or P3, and GROUP |

Other forms, 500 lines, first sales:

| Folder | Switches | Result |
|---|---|---|
| P0G | PARTS, GROUP, GUARD | 200 / 281 / 19 |
| P2G | P2, GROUP | 247 / 234 / 19 |
| P4G | RELEASE, PARTS, GROUP, GUARD | 212 / 267 / 21 |
| P3g, P3gG | P3 with DUE 2, without and with GROUP | 157 / 317 / 26, 187 / 299 / 14 |
| S, SG | P3 with DUE 3 and GUARD, without and with GROUP | 156 / 289 / 55, 155 / 326 / 19 |
| SK, SGK | S and SG with KEEP | 169 / 295 / 36, 204 / 281 / 15 |
| P6-T, P7 | P3 with RELEASE 2, and 3 | 188 / 270 / 42, 176 / 269 / 55 |

Scripts: `table.py` (section 4), `reason3.py` and `forever.py` (section 6), `ten.py` and `reasons.py` (section 7), `daymoves.py` (moves of each plan), `build_up.py` (busy hours).
I dropped my five databases. The folder has 2 GB of results and 0.5 GB of programs, and `work/tmp` can be deleted.
The random test is `forms_of_the_proposal` in `mrp-core/tests/capacity/random.rs`. It is ignored in a normal run.

## 11. Independent check

By a second agent, December 24. I used my own databases, my own start of the program and a scheduled plan on each day. The files are in `sim-proposal/check`.
All groups of three numbers are on time / late / not shipped.

### 11.1 Verdict

1. **The figures are right.** Every run that I repeated has the same ship date for every line.
2. **P1 is the proposal of the owner**, with four small differences (11.3).
3. **Confirmed: the proposal alone does not solve the full load.** In four sets of sales, P1 has 222 lines on time and the present form 224 (means).
4. **Confirmed: the proposal with the group rule and max_days_early 14 is much better.** This also holds in two new sets of sales that nobody used before.
5. **Corrected: the group rule in the code is not the rule in the text.** The rule of the text is better in all four sets: 354 lines on time in place of 328 (means).
6. **Corrected: the fixed due date does not bring more lines on time.** Its gain is fewer unshipped lines and fewer very late lines.
7. **Best form: the proposal, the strict group rule and max_days_early 14.** Hours booked or not booked for past due lots give the same result.
8. **Not solved:** the best form still has 29 to 84 fewer lines on time than one plan with the same rules.

### 11.2 Repeated runs

| Case | Form | Report | Check | Lines with another ship date |
|---|---|---|---|---:|
| 500, first | one plan | 387 / 107 / 6 | 387 / 107 / 6 | 0 of 750 |
| 500, first | present | 181 / 256 / 63 | 181 / 256 / 63 | 0 of 750 |
| 500, first | P1 | 190 / 268 / 42 | 190 / 268 / 42 | 0 of 750 |
| 500, first | P1G, early 14 | 321 / 170 / 9 | 321 / 170 / 9 | 0 of 750 |
| 500, second | one plan | 366 / 131 / 3 | 366 / 131 / 3 | 0 of 750 |
| 250, first | one plan | 219 / 28 / 3 | 219 / 28 / 3 | 0 of 376 |
| 250, first | present | 216 / 31 / 3 | 216 / 31 / 3 | 0 of 376 |
| 250, first | P1G, early 14 | 218 / 31 / 1 | 218 / 31 / 1 | 0 of 376 |

- The source in fy is equal to `proposal.patch`. My build gives the same program file as the one of the last runs.
- All runs keep the first plan until day 140. The author of the present form showed that this changes nothing, but only for older forms. I ran P1G with early 14 with a plan on all 300 days. Every ship date is equal.

### 11.3 Is P1 the proposal?

Yes. I read the code and checked every plan of the 500-line run of P1.

| Part of the proposal | Result |
|---|---|
| Start and parts on the date without the hours limit, not before today | Right for all 111,377 late lots in the plans from day 140 |
| The finish stays late, with its reason | Right, from the code. The placement and its message stay. |
| Fixed due date from the sale, through all levels | Right. It uses normal lead times and the earliest sale of the lot. |
| It never moves | **Almost.** Between two plans, 4 percent of the late lots get another date: 1,831 a later one and 2,403 an earlier one. A new plan can give a lot other sales. |
| It decides at stations | Right in the scheduler. Not in MRP, which books hours item by item. |
| It decides for scarce parts | Only among needs of today or before. The need date decides for later needs. |

The other two differences: a transfer keeps its receipt date as due time, and the part of an open job has its need date as fixed date.
I do not expect that one of them explains the weak result of P1. The two forms differ by 3 to 15 lines on time, twice in each direction.

### 11.4 Four sets with 500 lines

The third set has the seeds 21 and 22, the fourth 31 and 32. The rules were chosen before I made these sets.
"Strict" is the group rule of 11.5.

| Form | First | Second | Third (new) | Fourth (new) | Mean on time | Mean not shipped |
|---|---:|---:|---:|---:|---:|---:|
| One plan, present code | 387 / 107 / 6 | 366 / 131 / 3 | 388 / 109 / 3 | 393 / 101 / 6 | 384 | 5 |
| P0, present | 181 / 256 / 63 | 255 / 217 / 28 | 255 / 209 / 36 | 204 / 252 / 44 | 224 | 43 |
| P1, proposal | 190 / 268 / 42 | 240 / 238 / 22 | 258 / 216 / 26 | 199 / 256 / 45 | 222 | 34 |
| P1, early 14 | 244 / 231 / 25 | 328 / 150 / 22 | 323 / 162 / 15 | 261 / 207 / 32 | 289 | 24 |
| P1G | 265 / 217 / 18 | 312 / 181 / 7 | 322 / 167 / 11 | 252 / 236 / 12 | 288 | 12 |
| Present form with group rule, early 14 | 253 / 231 / 16 | 297 / 185 / 18 | 331 / 155 / 14 | 285 / 197 / 18 | 292 | 17 |
| P1G without fixed due time, early 14 | 309 / 171 / 20 | 358 / 120 / 22 | 365 / 119 / 16 | 352 / 128 / 20 | 346 | 20 |
| P1G, early 14 | 321 / 170 / 9 | 331 / 158 / 11 | 354 / 137 / 9 | 307 / 183 / 10 | 328 | 10 |
| P3G, early 14 | 316 / 167 / 17 | 350 / 144 / 6 | 361 / 130 / 9 | 338 / 150 / 12 | 341 | 11 |
| **P1, strict, early 14** | 327 / 162 / 11 | 357 / 137 / 6 | 369 / 123 / 8 | 363 / 128 / 9 | **354** | **9** |
| **P3, strict, early 14** | 325 / 164 / 11 | 356 / 140 / 4 | 368 / 125 / 7 | 372 / 122 / 6 | **355** | **7** |
| One plan with the rules of "P1, strict, early 14" | 411 / 80 / 9 | 386 / 110 / 4 | 419 / 76 / 5 | 433 / 60 / 7 | 412 | 6 |

"Present form with group rule" has the switches PARTS and GROUP. The values of P0, P1, P1G and P3G for the first two sets are from section 4, if I did not repeat them.

- **The large gain is not chance.** The best form beats the present form in all four sets. It has 102 to 159 more lines on time and 22 to 52 fewer unshipped lines.
- **Both added rules are necessary.** Alone, the group rule brings 53 to 75 lines more than P1. max_days_early 14 alone brings 54 to 88. Section 7 says that an earlier start alone is not enough. That is right, but the setting is as strong as the group rule.
- The gain of the group rule on top of early 14 is unequal: 77, 3, 31 and 46 lines.
- **The proposal of the owner is still useful.** I compared it with the present form, both with the two added rules. The proposal has 22 to 68 more lines on time.
- P1G and P3G: P3G is better in three of four sets. With the strict rule both are equal.
- 250 lines, first sales, strict: 218 / 31 / 1, the same as P1G. This case cannot tell the forms apart.

### 11.5 Defects in the experiment

1. **The group rule is not exact.** The text says: needs less than combine_days apart. The code compares each need only with the first need of the lot, and it ignores a date before the first one. Later needs are not in the order of the fixed date. So needs that are far apart can still join.
   I built the exact rule: all fixed dates of a lot are less than combine_days apart (`check/strict-group.patch`, 10 lines). It brings 6, 26, 15 and 56 lines more on time.
2. **Two wrong names in section 10.** "P0G" is not the group rule only. It also has PARTS and GUARD. "P2G" is not P2 with the group rule, because HOURS is off.
3. **Recommendation 1 rested on two sets,** and the first set also served to choose the rule. The two new sets now support it.
4. **The gap to one plan was too small.** Section 8 says 35 to 66 lines. It compares with one plan of the present code. With the same rules, one plan also gets better. For P1G with early 14 the gap is then 64, 52, 54 and 102.

### 11.6 What the fixed due date does

Same rules in each pair, with and without the fixed due time in the scheduler (P1G, early 14):

| | First | Second | Third | Fourth |
|---|---:|---:|---:|---:|
| On time, without / with | 309 / 321 | 358 / 331 | 365 / 354 | 352 / 307 |
| Not shipped, without / with | 20 / 9 | 22 / 11 | 16 / 9 | 20 / 10 |
| More than 10 days late, without / with | 60 / 10 | 42 / 15 | 34 / 12 | 32 / 14 |
| Sum of late days, without / with | 2,124 / 858 | 1,408 / 895 | 999 / 599 | 1,154 / 964 |

In the last two rows, an unshipped line counts as late until November 1.
**So the column has a real value, but not the one that the report suggests.** It halves the unshipped lines and removes most very late lines. In three of four sets it costs 11 to 45 lines on time.
The owner must decide which goal is more important. I did not measure this pair with the strict rule.

### 11.7 Costs that the report does not name

| Cost | First | Second | Third | Fourth |
|---|---:|---:|---:|---:|
| Setup hours, present form | 3,398 | 3,012 | 3,161 | 3,408 |
| P1G, early 14 | +26 % | +16 % | +17 % | +20 % |
| P1, strict, early 14 | +31 % | +19 % | +21 % | +26 % |
| Late lots in the mean plan, present form | 189 | 150 | 114 | 178 |
| P1, strict, early 14 | 583 | 241 | 244 | 503 |
| P3, strict, early 14 | 241 | 121 | 94 | 210 |

- The report compares setup hours only with P1 (11 to 17 percent). Against the present form it is more.
- **P1 shows two to three times as many late lots as P3,** with the same shipped lines. In P1, past due lots book hours, so more lots look late. The user sees more late messages.
- P3 has its own price: a past due lot loses the reason "not enough hours", which the owner wants (`sim-proposal-claims.md`, section 4). A form that books nothing but keeps this message is not built.
- With "P1, strict, early 14", MRP has 7 to 13 percent more lots than the present form.
- The stock is not a cost. With this form, its average value is 2 to 3 percent below the present form in all four sets.

### 11.8 What stays unsolved

- **The plant falls behind again each month.** Lines on time in July and in October 1 to 24, first set: one plan 92 of 115 and 71 of 94, "P1, strict, early 14" 100 of 115 and 45 of 94. In the other three sets, October is also weaker than one plan. I assume that a longer run gives a larger gap. Nobody measured this.
- Lots in time still move to later dates in each plan. I have no form without this.
- The strict rule changes MRP plans without a late lot. The random test did not include any group rule.
- No events, one catalog, one trial, one station load. All four sets differ only in the sales.
- The database path of the scheduler, firm orders and the time fence are not tested with any of these forms.

### 11.9 My recommendation

1. Take the release rule and the late finish of the owner, the **strict** group rule and max_days_early 14.
2. Take the column if fewer unshipped and very late lines are more important than the number of lines on time.
3. Do not promise the result of one plan. Expect about 355 of 500 lines on time in place of 224, and 7 to 9 unshipped lines in place of 43.
4. Decide between P1 and P3 by the messages, not by the shipped lines.

### 11.10 Files

`check/run.sh`, `load.sh` and the files `queue*.txt` repeat the runs. `proposal-own` is the program of fy, and `proposal-span` has the strict rule (`EXP_GROUP=2`).
Other scripts: `measure.py` (late days, months), `lots.py` (late lots), `same.py` (ship dates), `p1rule.py` and `drift.py` (11.3).
The worktree fy is unchanged. I dropped my five databases.

## 12. A weekly MRP run

By a third agent, December 24. The owner says that MRP will normally run each week. All results before this section have a daily run.
Same programs, same four sets of sales, 500 lines. No events, one trial, capacity on, combine_days 7. The files are in `sim-proposal/weekly`.
All groups of three numbers are on time / late / not shipped.

### 12.1 Verdict

1. **The order of the forms does not change much.** With a weekly run, P1 with the strict group rule and max_days_early 14 is again the best form: 337 / 152 / 12. The present form has 193 / 265 / 42 (means of four sets).
2. **The gain over the present form is clear.** It is 89 to 204 lines on time.
3. **A weekly run costs little with this form.** It has 337 lines on time in place of 354. One set is better and three are worse, so the difference is not clear.
4. **P1 or P3: no clear difference in the shipped lines.** This is also the result of the daily run.
5. **Keep the fixed due time. With the strict rule it costs no lines on time.** Section 11.6 found a cost of 11 to 45 lines in three sets, but with the old group rule. This corrects point 2 of section 11.9.
6. max_days_early 14 gives more lines on time in all four sets, but the size of the gain differs much (15 to 73 lines).

### 12.2 Setup

- **The simulation has one interval for MRP and the scheduler.** With replan_days 7, both run only each Monday. The shop follows the same plan and the same schedule for one week. I did not measure a weekly MRP run with a daily schedule. The programs cannot do this.
- The daily runs keep the first plan until day 140. The weekly runs make a plan each week from day 0. The switch EXP_FROM works only with a daily run.
- I loaded the four sets into my own databases. The input files are equal to those of section 11. One plan with the present code has the same ship date for each of the 750 lines, in all four sets.
- 42 runs, 134 minutes in total, the longest 8 minutes.

| Form | Program | Switches |
|---|---|---|
| Present (P0) | proposal-own | none |
| P1 strict | proposal-span | RELEASE, HOURS, DUE, PARTS, and GROUP=2 |
| P3 strict | proposal-span | RELEASE, DUE, PARTS, and GROUP=2 |
| P1 strict without fixed due time | proposal-span | RELEASE, HOURS, PARTS, and GROUP=2 |

### 12.3 Results

Means of the four sets. Each cell is **weekly run** (daily run).

| Form | On time | Late | Not shipped | More than 10 days late | Sum of late days | Setup hours | Stock, million |
|---|---:|---:|---:|---:|---:|---:|---:|
| One plan, present code | 384 | 112 | 5 | 0 | 359 | 3,396 | 22.66 |
| One plan, rules of "P1 strict, early 14" | 412 | 82 | 6 | 0 | 255 | 3,791 | 22.40 |
| Present, early 0 | **193** (224) | **265** (234) | **42** (43) | **96** (85) | **3,562** (2,896) | **3,147** (3,245) | **23.73** (23.37) |
| Present, early 14 | **224** (259) | **235** (201) | **41** (41) | **84** (75) | **3,180** (2,665) | **3,180** (3,332) | **23.34** (23.25) |
| P1 strict, early 0 | **293** (288) | **195** (200) | **12** (12) | **4** (8) | **817** (893) | **3,796** (3,951) | **22.74** (22.82) |
| **P1 strict, early 14** | **337** (354) | **152** (138) | **12** (9) | **13** (8) | **834** (613) | **3,835** (4,035) | **22.69** (22.71) |
| P3 strict, early 14 | **323** (355) | **167** (138) | **10** (7) | **13** (9) | **851** (594) | **3,899** (4,055) | **22.77** (22.76) |
| P1 strict, early 14, without fixed due time | **313** (350) | **166** (133) | **22** (17) | **35** (34) | **1,361** (1,220) | **3,806** (4,032) | **23.11** (23.13) |

"Early" is max_days_early. In "more than 10 days late" and "sum of late days", an unshipped line counts as late until November 1.

Lines on time in July and in October 1 to 24. The means of the lines due are 122.5 and 94.

| Form | July, weekly (daily) | October, weekly (daily) |
|---|---:|---:|
| One plan, present code | 96 | 71 |
| One plan, rules of "P1 strict, early 14" | 111 | 74 |
| Present, early 0 | 73 (69) | 27 (33) |
| Present, early 14 | 81 (80) | 30 (39) |
| P1 strict, early 0 | 100 (96) | 35 (33) |
| **P1 strict, early 14** | 101 (101) | 49 (54) |
| P3 strict, early 14 | 103 (105) | 43 (55) |
| P1 strict, early 14, without fixed due time | 92 (96) | 52 (60) |

The plant falls behind until October with the weekly run too. Section 11.8 describes the same for the daily run.

Each set with the weekly run. "Spread" is the highest number of lines on time minus the lowest.

| Form | First | Second | Third | Fourth | Spread, weekly (daily) |
|---|---:|---:|---:|---:|---:|
| Present, early 0 | 137 / 310 / 53 | 225 / 218 / 57 | 248 / 237 / 15 | 161 / 295 / 44 | 111 (74) |
| Present, early 14 | 185 / 259 / 56 | 253 / 220 / 27 | 282 / 186 / 32 | 175 / 276 / 49 | 107 (106) |
| P1 strict, early 0 | 283 / 203 / 14 | 313 / 177 / 10 | 322 / 167 / 11 | 255 / 231 / 14 | 67 (80) |
| **P1 strict, early 14** | 341 / 149 / 10 | 341 / 147 / 12 | 337 / 148 / 15 | 328 / 162 / 10 | 13 (42) |
| P3 strict, early 14 | 307 / 177 / 16 | 333 / 159 / 8 | 337 / 156 / 7 | 316 / 175 / 9 | 30 (47) |
| P1 strict, early 14, without fixed due time | 282 / 196 / 22 | 346 / 126 / 28 | 328 / 156 / 16 | 294 / 185 / 21 | 64 (46) |

The same for the daily runs that are new here:

| Form, daily run | First | Second | Third | Fourth |
|---|---:|---:|---:|---:|
| P1 strict, early 14, without fixed due time | 325 / 159 / 16 | 371 / 109 / 20 | 354 / 135 / 11 | 351 / 130 / 19 |
| P1 strict, early 0 | 269 / 215 / 16 | 314 / 178 / 8 | 324 / 166 / 10 | 244 / 242 / 14 |
| Present, early 14 | 198 / 260 / 42 | 304 / 159 / 37 | 298 / 172 / 30 | 235 / 212 / 53 |

### 12.4 Which differences are clear?

The four sets differ much from each other. So I compare two forms inside each set and get four differences.
- **Clear:** all four differences have the same sign, and their mean is larger than their own spread (highest minus lowest).
- **Same direction:** all four have the same sign, but the size differs too much for "clear".
- **Not clear:** the sign changes.

Weekly run:

| Comparison | Measure | First | Second | Third | Fourth | Result |
|---|---|---:|---:|---:|---:|---|
| P1 strict, early 14, minus present, early 0 | on time | +204 | +116 | +89 | +167 | **clear** |
| | not shipped | -43 | -45 | 0 | -34 | not clear, third set equal |
| | more than 10 days late | -126 | -92 | -22 | -90 | same direction |
| | setup hours | +908 | +673 | +471 | +700 | **clear**, 15 to 27 percent more |
| | stock, million | -0.92 | -1.77 | -0.19 | -1.26 | same direction |
| P1 strict, early 14, minus present, early 14 | on time | +156 | +88 | +55 | +153 | **clear** |
| | not shipped | -46 | -15 | -17 | -39 | same direction |
| P1 strict: early 14 minus early 0 | on time | +58 | +28 | +15 | +73 | same direction |
| | more than 10 days late | +5 | +12 | +24 | -3 | not clear |
| Present: early 14 minus early 0 | on time | +48 | +28 | +34 | +14 | same direction |
| P1 strict minus P3 strict, early 14 | on time | +34 | +8 | 0 | +12 | not clear |
| | not shipped | -6 | +4 | +8 | +1 | not clear |
| P1 strict, early 14, minus one plan with the same rules | on time | -70 | -45 | -82 | -105 | **clear** |
| | October | -25 | -4 | -30 | -43 | same direction |

What the fixed due time does ("with" minus "without", P1 strict, early 14):

| Run | Measure | First | Second | Third | Fourth | Result |
|---|---|---:|---:|---:|---:|---|
| Weekly | on time | +59 | -5 | +9 | +34 | not clear |
| | not shipped | -12 | -16 | -1 | -11 | same direction |
| | more than 10 days late | -39 | -21 | -3 | -23 | same direction |
| | sum of late days | -882 | -459 | -160 | -606 | same direction |
| Daily | on time | +2 | -14 | +15 | +12 | not clear |
| | not shipped | -5 | -14 | -3 | -10 | same direction |
| | more than 10 days late | -39 | -23 | -16 | -26 | **clear** |
| | sum of late days | -872 | -504 | -452 | -599 | **clear** |
| | stock, million | -0.52 | -0.43 | -0.19 | -0.55 | **clear** |

Weekly run minus daily run, lines on time:

| Form | First | Second | Third | Fourth | Result |
|---|---:|---:|---:|---:|---|
| Present, early 0 | -44 | -30 | -7 | -43 | same direction |
| Present, early 14 | -13 | -51 | -16 | -60 | same direction |
| P1 strict, early 0 | +14 | -1 | -2 | +11 | not clear |
| P1 strict, early 14 | +14 | -16 | -32 | -35 | not clear |
| P3 strict, early 14 | -18 | -23 | -31 | -56 | same direction |
| P1 strict, early 14, without fixed due time | -43 | -25 | -26 | -57 | **clear** |

- For no form is the number of unshipped lines clearly different between the weekly and the daily run.
- For P1 strict with early 14, the setup hours fall by 123 to 346 with the weekly run (same direction). The stock does not change.

### 12.5 One weak point of the weekly run

In the third set, "P1 strict, early 14" has 26 lines that are more than 10 days late. The daily run has 3.
16 of the 26 lines are at site 2, need only four items, and have need dates from July 22 to September 3. The longest delay is 46 days.
I followed three of these lines. Each of them waited for one purchase that arrived in the second half of August. For two of them, the program says that another order got the part.
The same set has 2 such lines with max_days_early 0, and 10 with a run every 14 days. So the interval alone does not explain this. I did not search further.

### 12.6 A run every 14 days

P1 strict, early 14. I ran all four sets, because a run takes only 90 seconds.

| Interval | First | Second | Third | Fourth | Mean |
|---|---:|---:|---:|---:|---:|
| 1 day | 327 / 162 / 11 | 357 / 137 / 6 | 369 / 123 / 8 | 363 / 128 / 9 | 354 / 138 / 9 |
| 7 days | 341 / 149 / 10 | 341 / 147 / 12 | 337 / 148 / 15 | 328 / 162 / 10 | 337 / 152 / 12 |
| 14 days | 321 / 167 / 12 | 340 / 151 / 9 | 362 / 129 / 9 | 309 / 173 / 18 | 333 / 155 / 12 |

| Mean of | Every 7 days | Every 14 days |
|---|---:|---:|
| More than 10 days late | 13 | 9 |
| Sum of late days | 834 | 733 |
| Setup hours | 3,835 | 3,783 |
| Stock, million | 22.69 | 22.63 |
| On time in July / October 1 to 24 | 101 / 49 | 101 / 52 |

No difference between 7 and 14 days is clear. This holds only without events. With delays and scrap, a longer interval can be worse.

### 12.7 What this means for the choice

1. **Take the release rule, the strict group rule and the fixed due time.** The weekly run gives no reason for another form.
2. **Take the column.** It cuts the very late lines, and with the strict rule I found no price for it in lines on time. This holds for the weekly and for the daily run.
3. **Decide between P1 and P3 by the messages.** With the weekly run, the mean plan has 429 late lots with P1 and 195 with P3 (daily: 393 and 167). This difference is clear.
4. max_days_early 14 is the better default for lines on time. If very late lines are more important, max_days_early 0 is not worse.
5. Expect about 335 of 500 lines on time with a weekly run, in place of 193, and about 12 unshipped lines in place of 42. One plan with the same rules has 412 and 6.

### 12.8 Limits

- No events, one catalog, one trial, full load. The four sets differ only in the sales. Four sets are few, so "clear" is a simple test and not a proof.
- The weekly run also makes the schedule weekly (12.2). A plant that makes a new schedule each day can get another result.
- I did not measure 250 lines.

### 12.9 Files

`weekly/run.sh`, `load.sh` and `queue1.txt` to `queue4.txt` repeat the runs. The programs are `check/proposal-own` and `check/proposal-span`.
`weekly/compare.py` prints every measure for each set and all differences of 12.4. In the names of the folders, P1span is P1 strict, P2span is P1 strict without the fixed due time, and d1, d7 and d14 are the interval.
No worktree changed. I dropped my four databases and deleted `work/tmp` and the two build logs in `work`.
