# Part 1: the small plants and the check between two MRP runs

Issue wrp-66c.1. Worktree worktree rw, branch sched-rw, from 7a4f407. No code of MRP, the scheduler or the simulation changed.

## 1. Result

All work ends on time in every case. MRP and the scheduler run each day.

| Case | Differences | Plans with a difference | First reasons | Paths |
|---|---:|---:|---|---|
| A | 0 | 0 of 25 | | simulation and database |
| B | 27 | 1 of 43 | item order 27 | simulation and database |
| C | 1,034 | 23 of 60 | group 672, item order 276, others 86 | simulation and database |
| D | 1,017 | 23 of 60 | group 750, item order 212, others 55 | simulation |

- **Case B jumps only because of the item order.** Section 4 has the proof.
- **There is a second fault that the order does not name: the groups of combine_days.** In C and D it starts before the item order and gives most differences. Section 5 has a case with two sales. Part 4 must solve it too, or C and D cannot reach zero.
- The commands on the database and the simulation give the same plan on every day of A, B and C. This covers orders, quantities, dates, parts, due times, item order, waiting work and shipments.
- With one plan at the start, every sale of all four cases ships at the first second of its need date. With daily plans, sales 7 and 10 of C and D ship 10 hours later on that day.

## 2. The plants

File: `crates/sim-core/src/fixture/plant.rs`. One `PlantSpec` gives the start data of the simulation (`inputs`) and the rows of the database (`crates/wamn-sim/tests/common/plant.rs`). Both use the same identifiers. Four tests read the start data back from the database and compare it with the description: clock, calendars, routes, sources, policies, capacity and sales.

| Case | Stations | Products and parts | Sales | Lots | Days |
|---|---|---|---|---|---:|
| A | machine | pump < motor < wire | pump 2, 1, 3 on days 9, 16, 23 | 1 unit, 8 hours | 26 |
| B | machine | pump < motor < wire, gate < ring < steel | pump 1 on day 12 (January), gate 2 on day 35, pump 4 on day 40 (February) | 1 unit, 8 hours | 44 |
| C | saw, mill, bench | pump, fan, gate < motor, frame < shaft, plate < steel, wire, bolt | ten, days 31 to 58 | 4 units, 4 hours | 61 |
| D | as C, and lathe, winder in the east | as C. The motor and its shaft come from the east, two days of transit | as C | as C | 61 |

- Day 0 is Monday, January 5, 2026. The shift is 8 hours. C and D are closed on weekends.
- C uses about 66 percent of its hours from the first work to the last sale. A test allows 65 to 75 percent. The lead times are 3, 5 and 10 working days. combine_days is 7 in C and D, and 1 in A and B.
- **Every operation takes 4 or 8 hours, and each route has one operation.** So the scheduler can always do the work on the days of MRP, and no operation runs at midnight.

## 3. The check

File: `crates/sim-core/src/fixture/changes.rs`. `changes(before, after, progress)` compares two plans. The same function reads the simulation (`follow.rs`) and the database rows.

It compares:
- not released before and after: source, quantity, release date, receipt date
- released: item, quantity, parts, due date. This starts with the planned order that became real.
- the waiting work: its order in the scheduler (due time, then sort key)

**How an order finds itself.** Released orders keep their identifier. The factory reports which planned order became real and which order ended. The others are compared only with orders of the same item and site, in this order:
1. The same needs and the same values.
2. The same needs. Several lots of one need get numbers by receipt date, release date and quantity.
3. Some common needs, the most first.
4. No common need, but the same values.
5. The same quantity, if the need of each one is open in both runs. The lot only went to another need.

A need is the sale with the products on the way, for example `sale 2 > gate > ring`. Orders that are left over are split, joined, new or vanished. If orders only exchange their values, there is no difference, because equal lots are the same for the plant.

15 tests with invented plans cover the differences and the cases that must show none. One more test counts all planned orders with their values on every day of C and D. The check and this count find a difference on the same days.

**Reasons.** Each difference has a reason and a first reason. The first reason follows the orders behind it: the steel moved because the ring moved, and the ring because the gate moved.

| Reason | Meaning |
|---|---|
| ItemOrder | MRP handled two items in another order, and one took the hours of the other |
| Group | The first need of the group of this lot changed |
| MovedNeed | The need has another date |
| Units, VanishedNeed, NewNeed | The needs take another number of units, a need disappeared or appeared |
| OpenHours | Released work has other hours. No case shows it today, because no order is open at midnight except purchases and transfers. |
| OtherOrder | Another order took the hours |
| NewDay | The planned day is over |
| DueTime, SortKey | Only for the order of the waiting work |

**What the plans cannot show.** They have values and no calculation. The reason is the first fact that fits, so a date with two reasons shows only one. The group is not a stored value. The check finds it from the split numbers of the lots. The reasons in C and D are therefore a good guide and not a proof.

## 4. Case B

| Plan of | Differences | Values | First reasons |
|---|---:|---|---|
| 2026-01-17 | 27 | 3 Priority, 12 Receipt, 12 Release | 27 ItemOrder |

The first pump starts on January 16. The next plan moves these lots:

| Lots | Release, plan of January 16 | Release, plan of January 17 |
|---|---|---|
| motors for the second pump sale | February 6, 7, 8 (the fourth lot stays) | February 2, 3, 4 |
| gates | February 4, 5 | February 7, 8 |
| rings | February 2, 3 | February 5, 6 |

Item order before: pump, motor, gate, ring. After: pump, gate, ring, motor.

Proof: the test `known_fault_only_the_item_order_makes_case_b_jump` takes the MRP input of January 17 and adds one sale of a motor for today and one motor in stock for it. No order and no hour depends on this. It only gives the motor its old place, because ready.rs ignores the stock. Then all differences are gone.

## 5. The second fault: groups

Test `known_fault_the_rest_of_a_group_gets_a_later_day`: one station, sales of one pump on days 10 and 13, combine_days 7, one lot for each day.

| | Plan of day 0 to 8 | Plan of day 9 |
|---|---|---|
| Lot for day 10 | day 8 | done |
| Lot for day 13 | day 9 | **day 12** |

MRP joins both needs and plans both lots for the first one. When the first lot is done, the group begins at the second need. In a longer chain, the group also gets one more need at its end, so lots and purchases change too. With combine_days 0 this case has no difference. Case C without groups has 232 differences in 8 plans, and they begin with the item order.

**For part 4:** the order says that step 1 calculates the lots as with capacity off. This includes the groups. I expect the same jump with release_days 7, if the window releases one lot of a group and not the next one. I did not test this, because release does not exist yet.

## 6. Differences for each day

The other plans have none. All rows with old value, new value and reason are in `release-part1/` (case-b.txt, case-c.txt, case-c-without-groups.txt, case-d.txt, group.txt).

### Case C

| Plan of | Differences | Values | First reasons |
|---|---:|---|---|
| 2026-01-23 | 38 | 1 Joined, 9 Priority, 4 Quantity, 12 Receipt, 12 Release | 33 Group, 3 NewNeed, 2 Units |
| 2026-01-24 | 28 | 6 Priority, 2 Quantity, 9 Receipt, 9 Release, 2 Split | 24 Group, 2 Units, 2 VanishedNeed |
| 2026-01-27 | 57 | 1 Joined, 13 Priority, 4 Quantity, 19 Receipt, 19 Release, 1 Split | 51 Group, 2 NewNeed, 4 Units |
| 2026-01-28 | 75 | 19 Priority, 4 Quantity, 26 Receipt, 26 Release | 71 Group, 1 NewNeed, 2 Units, 1 VanishedNeed |
| 2026-01-30 | 74 | 22 Priority, 26 Receipt, 26 Release | 74 Group |
| 2026-01-31 | 61 | 15 Priority, 4 Quantity, 20 Receipt, 20 Release, 2 Split | 55 Group, 4 Units, 2 VanishedNeed |
| 2026-02-03 | 26 | 8 Priority, 2 Quantity, 8 Receipt, 8 Release | 9 Group, 15 NewDay, 1 Units, 1 VanishedNeed |
| 2026-02-04 | 37 | 1 Joined, 10 Priority, 13 Receipt, 13 Release | 36 Group, 1 NewNeed |
| 2026-02-05 | 39 | 1 New, 12 Priority, 1 Quantity, 12 Receipt, 12 Release, 1 Vanished | 27 Group, 9 ItemOrder, 1 NewNeed, 2 Units |
| 2026-02-06 | 59 | 15 Priority, 5 Quantity, 19 Receipt, 19 Release, 1 Split | 13 Group, 40 ItemOrder, 5 Units, 1 VanishedNeed |
| 2026-02-07 | 106 | 29 Priority, 4 Quantity, 36 Receipt, 36 Release, 1 Split | 26 Group, 75 ItemOrder, 1 NewNeed, 3 Units, 1 VanishedNeed |
| 2026-02-10 | 98 | 25 Priority, 5 Quantity, 33 Receipt, 33 Release, 1 Split, 1 Vanished | 52 Group, 39 ItemOrder, 6 Units, 1 VanishedNeed |
| 2026-02-11 | 18 | 6 Priority, 6 Receipt, 6 Release | 18 Group |
| 2026-02-13 | 29 | 9 Priority, 10 Receipt, 10 Release | 15 Group, 14 ItemOrder |
| 2026-02-14 | 62 | 20 Priority, 21 Receipt, 21 Release | 10 Group, 52 ItemOrder |
| 2026-02-17 | 66 | 19 Priority, 3 Quantity, 22 Receipt, 22 Release | 44 Group, 8 ItemOrder, 11 NewDay, 2 NewNeed, 1 Units |
| 2026-02-18 | 44 | 14 Priority, 15 Receipt, 15 Release | 44 Group |
| 2026-02-19 | 50 | 16 Priority, 17 Receipt, 17 Release | 50 Group |
| 2026-02-20 | 35 | 11 Priority, 1 Quantity, 11 Receipt, 11 Release, 1 Split | 33 ItemOrder, 1 Units, 1 VanishedNeed |
| 2026-02-21 | 1 | 1 Priority | 1 DueTime |
| 2026-02-24 | 18 | 6 Priority, 6 Receipt, 6 Release | 12 Group, 6 ItemOrder |
| 2026-02-25 | 6 | 2 Priority, 2 Receipt, 2 Release | 6 Group |
| 2026-02-27 | 7 | 1 Priority, 3 Receipt, 3 Release | 2 Group, 5 NewDay |

### Case C without groups (combine_days 0), only in the simulation

| Plan of | Differences | Values | First reasons |
|---|---:|---|---|
| 2026-02-06 | 38 | 10 Priority, 3 Quantity, 12 Receipt, 12 Release, 1 Split | 34 ItemOrder, 3 Units, 1 VanishedNeed |
| 2026-02-07 | 41 | 11 Priority, 3 Quantity, 13 Receipt, 13 Release, 1 Split | 1 DueTime, 36 ItemOrder, 1 NewNeed, 3 Units |
| 2026-02-10 | 49 | 11 Priority, 5 Quantity, 16 Receipt, 16 Release, 1 Split | 43 ItemOrder, 1 NewNeed, 4 Units, 1 VanishedNeed |
| 2026-02-13 | 14 | 4 Priority, 5 Receipt, 5 Release | 14 ItemOrder |
| 2026-02-17 | 34 | 9 Priority, 3 Quantity, 11 Receipt, 11 Release | 20 ItemOrder, 11 NewDay, 2 NewNeed, 1 Units |
| 2026-02-20 | 29 | 9 Priority, 1 Quantity, 9 Receipt, 9 Release, 1 Split | 27 ItemOrder, 1 Units, 1 VanishedNeed |
| 2026-02-21 | 5 | 3 Priority, 1 Receipt, 1 Release | 2 DueTime, 3 Group |
| 2026-02-24 | 22 | 6 Priority, 8 Receipt, 8 Release | 11 ItemOrder, 11 NewDay |

### Case D

| Plan of | Differences | Values | First reasons |
|---|---:|---|---|
| 2026-01-21 | 29 | 9 Priority, 10 Receipt, 10 Release | 29 Group |
| 2026-01-23 | 26 | 8 Priority, 9 Receipt, 9 Release | 26 Group |
| 2026-01-24 | 88 | 24 Priority, 3 Quantity, 30 Receipt, 30 Release, 1 Split | 84 Group, 3 Units, 1 VanishedNeed |
| 2026-01-28 | 93 | 25 Priority, 4 Quantity, 32 Receipt, 32 Release | 89 Group, 1 NewNeed, 3 Units |
| 2026-01-29 | 51 | 15 Priority, 18 Receipt, 18 Release | 51 Group |
| 2026-01-30 | 123 | 35 Priority, 2 Quantity, 43 Receipt, 43 Release | 121 Group, 1 Units, 1 VanishedNeed |
| 2026-01-31 | 15 | 5 Priority, 5 Receipt, 5 Release | 15 Group |
| 2026-02-03 | 27 | 9 Priority, 9 Receipt, 9 Release | 27 Group |
| 2026-02-04 | 12 | 4 Priority, 4 Receipt, 4 Release | 12 Group |
| 2026-02-05 | 59 | 15 Priority, 2 Quantity, 21 Receipt, 21 Release | 57 Group, 1 NewNeed, 1 Units |
| 2026-02-06 | 87 | 1 Joined, 23 Priority, 5 Quantity, 28 Receipt, 28 Release, 2 Split | 55 Group, 24 ItemOrder, 7 Units, 1 VanishedNeed |
| 2026-02-07 | 91 | 25 Priority, 2 Quantity, 32 Receipt, 32 Release | 6 Group, 83 ItemOrder, 1 NewNeed, 1 Units |
| 2026-02-10 | 88 | 22 Priority, 5 Quantity, 30 Receipt, 30 Release, 1 Split | 35 Group, 47 ItemOrder, 1 NewNeed, 4 Units, 1 VanishedNeed |
| 2026-02-11 | 30 | 10 Priority, 10 Receipt, 10 Release | 30 Group |
| 2026-02-12 | 9 | 3 Priority, 3 Receipt, 3 Release | 9 Group |
| 2026-02-13 | 26 | 8 Priority, 9 Receipt, 9 Release | 12 Group, 14 ItemOrder |
| 2026-02-14 | 32 | 10 Priority, 11 Receipt, 11 Release | 32 Group |
| 2026-02-17 | 50 | 13 Priority, 4 Quantity, 16 Receipt, 16 Release, 1 Split | 18 Group, 22 ItemOrder, 5 NewDay, 2 NewNeed, 3 Units |
| 2026-02-18 | 6 | 2 Priority, 2 Receipt, 2 Release | 6 NewDay |
| 2026-02-19 | 18 | 6 Priority, 6 Receipt, 6 Release | 18 Group |
| 2026-02-20 | 28 | 1 Joined, 7 Priority, 3 Quantity, 8 Receipt, 8 Release, 1 Split | 6 Group, 17 ItemOrder, 2 NewNeed, 2 Units, 1 VanishedNeed |
| 2026-02-21 | 19 | 7 Priority, 6 Receipt, 6 Release | 1 DueTime, 18 Group |
| 2026-02-24 | 10 | 2 Priority, 1 Quantity, 3 Receipt, 3 Release, 1 Split | 5 ItemOrder, 3 NewDay, 2 Units |

## 7. Tests

| File | Tests |
|---|---:|
| crates/sim-core/tests/plan_check.rs, the check itself | 15 |
| crates/sim-core/tests/plan_changes.rs, cases A to D | 11 |
| crates/wamn-sim/tests/plan_changes.rs, cases A to C and the four descriptions | 7 |

- All 368 tests of sim-core and wamn-sim pass. No existing test changed. fmt and clippy are clean.
- The tests with the name `known_fault_*` expect the differences of the present code. Each one fails as soon as one difference disappears. Part 4 changes them to zero.
- The database file takes about 100 seconds on the busy machine. One day of MRP and scheduler takes 1.5 to 2.5 seconds in a debug build.

## 8. Decisions

1. The plants are in the test support of sim-core (feature test-util). wamn-mrp can use them with a dev-dependency on sim-core and the file `crates/wamn-sim/tests/common/plant.rs`.
2. An order that becomes real is compared with its planned order by the rule for released orders, so its dates can differ but not its due date.
3. The waiting work contains released and planned work. A started job does not wait.
4. If one order becomes several, this is one difference and not a new order with a changed quantity.
5. A canceled sale and a new sale are a vanished and a new order, also with the same quantity.
6. The second fault got its own small case. The order did not ask for it.
7. One line about the new files is in AGENTS.md and CLAUDE.md.

## 9. For the next parts

- Part 2, simulation: `follow.rs` learns about a release from `Observer::create_job`. If the release uses another way, report it there.
- Part 2, database: the shop in `common/plant.rs` firms and converts an order at its start (`convert`). Replace this with the release command.
- The scheduler of the database does not know running work. The simulation closes the station until its end. I read this in the code (`Times::Dates` in sched_input.rs) and did not test it. The plants avoid it, so a plant with work over midnight is still missing.
- After a conversion, the database keeps the booked days. The simulation books an open job again as late as possible. The plants do not show it today. They will as soon as released jobs wait at midnight. Part 3 already asks for this change.
