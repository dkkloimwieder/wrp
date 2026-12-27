# Stage 1. Daily netting

Keep the old planner. Daily sums pass the hand tests, the unit limit and the pump check. But even when all work finishes on time, new plans change quantities and MRP dates. Fixed blocks do not prevent this. Step B gives real receipts priority even when a new lot comes sooner. We stopped before the comparison with the old planner. We cannot say whether more sales ship late or stock costs more.

## Tests

All ten hand tables passed. They cover sales, early and late receipts, equal dates, safety stock, minimum lots, expiry and seven-day windows. Mixed input rows gave the same result. A rework job got five new units. Two jobs could not use each other in a circle.

Daily MRP and scheduling used planned work dates. A to D and the group case passed checks 1 and 3 in 208 plans per choice. Each of 200 random plants ran for 20 days. Of these, 104 had safety stock on purchases, 101 a minimum, 200 a multiple, 68 expiring stock, 101 two sites and 200 shared parts. A sale used the expiring lot before expiry.

In check 1 all 200 random plants finished on time. With seven days of release, 66 changed per choice. Of these, 63 changed MRP dates. Both choices changed quantities in 35 plants.

Each row covers 205 plants. Units, source sets, remaining group sizes and MRP date pairs count affected plants. Moves count lots with unchanged units and MRP dates. Days sum the larger shift of start or receipt per move.

| Release | Window | Units | Sources | Groups | MRP dates | Moves | Days | Max |
|---|---|---:|---:|---:|---:|---:|---:|---:|
| 7 | first_need | 35 | 0 | 33 | 63 | 6 | 7 | 2 |
| 7 | fixed | 35 | 0 | 33 | 63 | 6 | 7 | 2 |
| 0 | first_need | 2 | 0 | 92 | 32 | 14 | 18 | 2 |
| 0 | fixed | 2 | 0 | 2 | 32 | 14 | 18 | 2 |
| First lot | first_need | 34 | 0 | 109 | 64 | 132 | 172 | 4 |
| First lot | fixed | 34 | 0 | 34 | 63 | 106 | 172 | 5 |

At zero days five plants ran late per choice. With first-lot release nine ran late with first_need and five with fixed. Even among on-time plants, fixed moved MRP dates in 31 at zero days and 60 with first-lot release.

Check 3 found no excess in 8,416 plans. In check 4 all three modes kept the pump purchase and asked once to move it from day 9 to day 4. The old mode used no history here. The stop rule excludes checks 5 to 7. We have no comparison of setups, average stock, days late or second orders for those checks.

## Why orders change

Plant 0 has two wire units and a soft floor of two. On January 8 a sale takes one expiring unit. Step A plans one unit for January 8. Step B gives the sale stock and links the new unit to later work. Its scheduled release is January 14. On January 9 stock is one. The missing unit now triggers a refill due January 9. The MRP date moves even with seven days of release.

In plant 167 with fixed blocks and first-lot release, the first change is steel at the east site. An operation takes one unit before January 14. The stock and the need both fall by one. The floor of one now needs a refill. Lot sizing raises it to four units. Its surplus covers the three units left for January 14.

The shaft also moves from January 17 to 19. Job 11 finishes early. Its unit enters stock and leaves the five due on January 19. Stock covers both units on January 17. The next shortage starts on January 19. Job 36 covers one unit on January 20. Each new lot has one unit.

| Plan | Day | Need | Supply | Balance before | New units | Allowed left | Balance after |
|---|---|---:|---:|---:|---:|---:|---:|
| Jan 16 | 16 | 2 | 1 | 1 | 0 | 4 | 0 |
| Jan 16 | 17 | 2 | 0 | 0 | 2 | 2 | 0 |
| Jan 16 | 19 | 5 | 5 | 0 | 0 | 2 | 0 |
| Jan 16 | 20 | 2 | 0 | 0 | 2 | 0 | 0 |
| Jan 17 | 17 | 2 | 0 | 2 | 0 | 2 | 0 |
| Jan 17 | 19 | 5 | 4 | 0 | 2 | 0 | 1 |
| Jan 17 | 20 | 2 | 1 | 1 | 0 | 0 | 0 |

See the [full daily tables and links](netting-stage1/daily.txt).

## Accepted correction 1

The lowest position used to get the latest shift for equal dates, items and sites. Now the highest position gets it. Real parents precede equal planned parents. Release keeps lot order. Two pumps each need two steel units. Stock has one and purchases bring at most two each. The last unit now stays on day 8. Three equal lots over two levels also pass.

## Not clear

- Reserve stock up to the floor. Deduct missing units today after receipts. Give a refill its own lot. A soft floor gets the remainder in step B. A hard floor keeps its units.
- Zero days covers one date. First_need starts at the shortage and separates overdue dates. Fixed uses blocks from January 5, 1970. POQ uses its period. Stop at a source boundary. Count receipts inside the window.
- Each split takes the first day whose shortage exceeds the earlier lots. Rounding raises the balance and reduces the allowance to at least zero. Only needs can use expiring units for the limit. Use first expiry first. A shortage from expiry alone triggers a refill.
- Exclude a job's own output for its input. One job must start without rework output. Assign by MRP date and business key. Skip expired and circular supplies. Keep the MRP day for hours without a link. Use the existing messages.

The prototype adds 824 lines outside tests and fixtures. Step A has 186 lines in by_day.rs. Step B has 103 in assign and peg. Stage 2 can remove net/early.rs (518), net/moved.rs (666), history.rs (188), net/places.rs lines 71–301 and 391–520, extract/first_needs.rs (95) and simulation history.rs (157). Keep capacity links and closed bookings.
