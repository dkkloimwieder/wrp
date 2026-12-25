# Release order: final report

Epic wrp-66c, December 25. The last code change is commit 375ad9e. Commit 27f3fad on sched-poc contains it.
All 2,750 tests pass, 0 fail and 6 are ignored. fmt, clippy and the OpenAPI document are clean. This report changes no code.
Earlier reports: [part 1](release-part1.md) and [part 4](release-part4.md).

## 1. Result

- Without events and with a release window of 7 or 14 days, no planned order changes between two MRP runs. This is true for 250 and 500 lines, with daily and weekly MRP.
- Daily MRP is much better than before. With 250 lines, 233 are on time (old code 212). With 500 lines, 455 and 460 are on time (old code 190 and 237).
- With the example events, both policies fail. No line is on time, and about 220 to 230 of 250 lines are not shipped. The release is not the reason, see 5.1.
- The late lines without events come from the priority rule of the scheduler, see 5.2.
- The 14 ordered runs took 41 minutes. No run was left out.

## 2. Decisions

1. The four settings belong only to a policy of the simulation. The real app has no release command and no new setting.
2. If release_days is left out, the value is 7, or replan_days if that is more. Old runs keep their old behavior.
3. The simulation releases a group completely, also its purchases and transfers. Each order keeps its own dates.
4. Items with a planning time fence are released before the fence. Without this, their orders move with each plan and never start.
5. MRP returns the group of each lot. The simulation keeps the need date, group, number and booked days of each real order and gives them back to MRP. No table stores these values, so there is no migration.
6. MRP calculates lots and sources without the hours of other work. For a route with hourly rates, it uses the time in an empty shop as the lead time.
7. A full station does not send a lot to another source any more. The lot is late.
8. Each lot has the date of its own first need. Its due time in the scheduler comes from this date.
9. A late lot books no hours and gets the message "Insufficient capacity".
10. An early start (max_days_early) has no effect on released work. A policy with both gets a warning and no error.
11. The detail of a run names the values that the user left out (`from_default`), so that a copy can calculate them again.
12. The one-plan run of the order needs release_days 300, because released work must last until the end. Three more runs with one plan and no release make the comparison with the earlier results possible.

## 3. Larger runs

Values are from the end of the counted days, without the extra days. Setup: 180 days of warm-up, 120 counted days, one trial. The runs with events have 5 trials, and their values are means.
"Days late" counts the lines that shipped late. "Open days" counts the days from the need date to the last counted day for lines that did not ship.
All runs make a schedule on each day, except the runs without release in section 4.

### 250 lines, first sales

| Run | On time | Late | Not shipped | Days late | Open days | Stock value, million | Setup hours | s for each MRP run | s for each schedule | Changed orders |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1. One MRP run, all work released | 226 | 22 | 2 | 51 | 3 | 21.70 | 2,620 | 0.75 | 0.21 | 0 |
| 2. Daily MRP, release 7 (base) | 233 | 16 | 1 | 37 | 1 | 21.72 | 2,664 | 0.41 | 0.04 | 0 |
| 3. Daily MRP, release 0 | 209 | 39 | 2 | 104 | 3 | 21.85 | 2,665 | 0.40 | 0.33 | 170 |
| 4. Daily MRP, release 14 | 233 | 16 | 1 | 37 | 1 | 21.71 | 2,666 | 0.40 | 0.04 | 0 |
| 5. Daily MRP, release 7, dates "schedule" | 232 | 17 | 1 | 38 | 1 | 21.73 | 2,664 | 0.39 | 0.04 | 299 |
| 6. Weekly MRP, release 7 | 231 | 17 | 2 | 33 | 3 | 21.77 | 2,664 | 0.38 | 0.03 | 0 |
| Old code, daily | 212 | 35 | 3 | 108 | 5 | 21.83 | 2,570 | 0.26 | 0.29 | not equal |

### 500 lines

| Run | On time | Late | Not shipped | Days late | Open days | Stock value, million | Setup hours | s for each MRP run | s for each schedule | Changed orders |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| First sales, 1. one MRP run | 443 | 56 | 1 | 146 | 2 | 22.27 | 4,041 | 0.53 | 0.35 | 0 |
| First sales, 2. daily | 455 | 44 | 1 | 117 | 2 | 22.27 | 4,078 | 0.57 | 0.06 | 0 |
| First sales, 6. weekly | 476 | 23 | 1 | 52 | 2 | 22.32 | 4,090 | 0.55 | 0.05 | 0 |
| First sales, old code, daily | 190 | 279 | 31 | 2,147 | 409 | 23.13 | 3,488 | 0.37 | 0.53 | not equal |
| Second sales, 1. one MRP run | 446 | 53 | 1 | 106 | 2 | 22.77 | 3,195 | 0.46 | 0.26 | 0 |
| Second sales, 2. daily | 460 | 40 | 0 | 74 | 0 | 22.80 | 3,236 | 0.49 | 0.05 | 0 |
| Second sales, 6. weekly | 473 | 26 | 1 | 53 | 2 | 22.87 | 3,244 | 0.47 | 0.04 | 0 |
| Second sales, old code, daily | 237 | 237 | 26 | 1,594 | 565 | 23.79 | 3,028 | 0.34 | 0.45 | not equal |

"Not equal" means that the old code has no count by reason. It counts new lots without an equal lot in the plan before: 1,230, 121,074 and 157,646.
The old code is commit d3732dd. The order names 181 for 500 lines daily. That value is from before the corrections of a review.

### 250 lines with the example events, mean of 5 trials

| Run | On time | Late | Not shipped | Days late | Open days | Stock value, million | Setup hours | s for each MRP run | s for each schedule | Changed orders in one trial |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 2. Daily MRP, release 7 | 0 | 28.8 | 221.2 | 1,308 | 12,497 | 25.65 | 3,238 | 0.68 | 0.13 | 19,249 |
| 6. Weekly MRP, release 7 | 0 | 18.6 | 231.4 | 740 | 13,325 | 25.65 | 1,896 | 0.85 | 0.15 | 11,782 |

### Changed orders by reason

Only these runs have changes. The values with events are means of 5 trials. The other runs have zero.

| Reason | Release 0 | Dates "schedule" | Events, daily | Events, weekly |
|---|---:|---:|---:|---:|
| Fewer good units than planned | 1 | 0 | 19,018 | 10,436 |
| New need | 0 | 0 | 170 | 505 |
| Other group | 0 | 0 | 51 | 305 |
| Need on another date | 0 | 6 | 5 | 184 |
| Another order changed | 9 | 39 | 0 | 182 |
| Hours of released work changed | 5 | 230 | 0 | 2 |
| The order did not start on its day | 148 | 0 | 0 | 0 |
| Need disappeared | 0 | 0 | 2 | 5 |
| Not known | 7 | 24 | 2 | 162 |
| Sum | 170 | 299 | 19,249 | 11,782 |

With release 0, 169 of 170 orders change only their dates. With "schedule", all 299 change only their dates.

## 4. How the first plan changed because of part 4

One MRP run and one schedule at the start, no release and no events. This is the form of the earlier results 219 and 387.

| Sales | On time, old and new | Not shipped, old and new | Stock value in million, old and new | Setup hours, old and new | Planned orders, old and new |
|---|---|---|---|---|---|
| 250 lines | 219 and 212 | 3 and 2 | 21.84 and 21.86 | 2,579 and 2,665 | 18,155 and 18,486 |
| 500 lines, first sales | 387 and 404 | 6 and 2 | 22.65 and 22.48 | 3,622 and 4,091 | 26,936 and 31,096 |
| 500 lines, second sales | 366 and 414 | 3 and 1 | 23.14 and 22.95 | 3,120 and 3,241 | 22,280 and 24,594 |

- The new plan has 2 to 15 percent more planned orders and 3 to 13 percent more setup hours.
- With 250 lines, the new first plan is 7 lines worse. The late jobs lost their time in the queue at a station, for the reason in 5.2.
- The small plants A to D ship each sale on time with both plans. Their stock value is in the part 4 report.

## 5. Strange results

### 5.1 With events almost nothing ships

The example events lose units, but the test data plans no loss. Each source has a yield of 100 percent, and no part has a scrap allowance.
A job that gives fewer units makes the next job wait. MRP then orders the missing rest as a new lot with its complete chain, and this lot loses units again.

One trial with weekly MRP shows this:

| Events | On time | Late | Not shipped |
|---|---:|---:|---:|
| None | 231 | 17 | 2 |
| Only longer times and station stops | 228 | 21 | 1 |
| Only late purchases and transfers | 62 | 176 | 12 |
| Only scrap | 7 | 62 | 181 |
| Only more use of parts | 0 | 24 | 226 |
| All | 0 | 19 | 231 |
| All, with yield 90 percent and scrap allowance 4 percent in the data | 32 | 201 | 17 |

- The old code has the same problem: 11 on time, 9 late and 230 not shipped with daily MRP (one trial).
- The last line shows the reason. Its values are not a proposal, because they raise the stock value to 67 million.
- Late purchases alone also make most lines late. The plan has no spare days and no safety stock. This was not examined further.
- The two runs with events do not show whether daily or weekly MRP is better.

### 5.2 Less MRP gives more lines on time

With 500 lines, weekly MRP is better than daily MRP, although the plans are the same. Only the scheduler makes the difference.
It takes the job with the earliest due time first and ignores how much work is left. So short jobs that are due one day earlier always go before a long final job. If more work is released, more such short jobs wait at the station.

The existing setting `priority_policy` "critical_ratio" (time left divided by work left) removes this. Nothing else is different in these runs:

| Case, no events | Earliest due time (default), on time | Critical ratio, on time |
|---|---:|---:|
| 250 lines, weekly | 231 | 250 |
| 500 lines, first sales, daily | 455 | 500 |
| 500 lines, first sales, weekly | 476 | 500 |
| 500 lines, second sales, daily | 460 | 500 |
| 500 lines, second sales, weekly | 473 | 500 |

The old code gains little from it (190 and 199), so the new plan is necessary too. It was not tested with events.

### 5.3 Other results

- Release 0 is worse than release 7 (209 and 233). A job then starts on its planned day or later, so each wait at a station makes it late. With an early start of 7 days, 220 lines are on time. The rest of the difference is not explained.
- Release 14 gives the same ship dates as release 7. The jobs start only 0.2 days earlier on average, probably because their parts are not there earlier.
- MRP takes about 50 percent longer than in the old code. The daily schedule is 7 to 9 times faster with a release, because it has only released work.

### 5.4 Not explained

- 7 orders with release 0 and 24 orders with dates "schedule" move by one day, but the check finds no changed need or hours. The base settings do not have this. Issue: wrp-98i.26.
- The runs with events also have orders without a known reason: 2 of 19,249 with daily MRP and 162 of 11,782 with weekly MRP. They belong to the same issue.
- With yield values in the data, the comparison of two plans did not end within 15 minutes. MRP itself is not slow there: the run without the comparison takes 58 seconds.

## 6. Limits of the comparison

- The machine had other work, so the times are not exact.
- The comparison of two large plans includes only planned orders. The check on the small plants also compares released orders.
- The earlier weekly results also had a weekly schedule. Now the schedule is daily.

## 7. For the UI agent

Only the settings of a simulation policy are new. The MRP run, the scheduler run and the system settings have no new option, and there is no new action.

| Key | Label | Values | Default |
|---|---|---|---|
| `replan_days` | Days between MRP runs | whole number from 1 | 1 |
| `schedule_days` | Days between schedules | 1 to `replan_days` | 1 |
| `release_days` | Release window | 0, or `replan_days` and more | 7, or `replan_days` if it is more |
| `released_work_dates` | Dates of released work | `planned` = "As planned at the release", `schedule` = "From the last schedule" | `planned` |

- The list comes from `GET /api/simulation/setting`. `vary` accepts all four settings.
- If the user leaves `release_days` empty, do not send a value.
- A wrong combination gives the code `invalid_setting`: "must be at most Days between MRP runs" or "must be 0 or at least Days between MRP runs".
- Each policy in the detail of a run and in the check has the list `from_default`. In a copy, leave these settings empty.
- The detail of a run has the field `release`. For `false`, a copy needs `schedule_days` equal to `replan_days`, `release_days` 0 and `released_work_dates` "planned" in each policy.
- The check has the new field `mrp_runs`. The fields `replans`, `replans_total` and `replans_done` count schedules.

## 8. Choices for the owner

The present behavior stays if there is no answer. The four choices of the part 4 report are also still open.

1. Make critical ratio the default priority rule of the simulation. Present: earliest due time. Issue: wrp-98i.27.
2. Put yield and scrap allowance into the test data before the policies are compared with events. Present: the data plans no loss. Issue: wrp-98i.28.
