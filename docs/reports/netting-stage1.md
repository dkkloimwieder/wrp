# Stage 1. Daily netting

Test V2 further with fixed groups and seven days of release. V2 reserves soft safety stock when assigning supplies. It removed all 66 plan changes. Three plants had late jobs, but every sale shipped on time. Do not adopt V2 yet. With first-lot release and fixed groups, late sales rose from six to nine. We have no comparison with the old planner on the full set.

## Why check 1 fails

Jobs took parts early in 50 plants and left too little stock for the floor. In 16, step B gave stock to a sale and linked its replacement to later work, so MRP postponed the purchase past its MRP date. V1 limits the date for hours to the earlier of the MRP date and the linked need. Neither trial remains in the code.

Each cell gives affected plants with first_need / fixed among 200 seeds. We exclude late plants. Check 1 includes scheduled dates. Check 2 counts only units, sources, groups and MRP dates. The last two rows use the same draws with safety stock set to zero.

| Variant | Check 1, seven days | Check 2, zero days | Check 2, first lot |
|---|---:|---:|---:|
| Base | 66 / 66 | 103 / 31 | 114 / 60 |
| V1 | 52 / 52 | 88 / 1 | 109 / 52 |
| V2 | 0 / 0 | 87 / 0 | 82 / 0 |
| Base without floor | 0 / 0 | 87 / 0 | 82 / 0 |
| V1 without floor | 0 / 0 | 87 / 0 | 83 / 0 |

In the base run, check 1 failed in 66 of 104 plants with a floor and 0 of 96 without one. At zero days with fixed groups, the counts were 31 of 99 and 0 of 96. Five plants with a floor ran late. All remaining V2 failures first changed group size. When the first shortage moves, first_need can include another day. In plant 8 an early receipt also moved supply into stock.

### Smallest cases by number of sales

Dates are in January. Left gives the allowance after rounding.

Early use, plant 9. V2 had no such floor failure. In V1 a job took two steel units on January 8 for January 13. Stock fell from three to one against a floor of two. The six-unit purchase was due for release on January 10. Only work gets the seven-day window.

| Plan | Day | Need | Supply | Before | Lots | Left | After |
|---|---|---:|---:|---:|---:|---:|---:|
| 8 | 8 | 0 | 0 | 1 | 0 | 19 | 1 |
| 8 | 13 | 6 | 0 | 1 | 6 | 13 | 1 |
| 9 | 9 | 0 | 0 | 0 | 3 | 16 | 2 |
| 9 | 13 | 4 | 0 | 2 | 3 | 13 | 1 |

Early receipt, plant 8 with V2 and first-lot release. Job 2 and lot 11 finished early. Two shafts entered stock. The window moved from January 14 to 15 and took in January 21. Lot 12 had hours on January 13, inside the release window. The test released only lot 11 of that group.

| Plan | Day | Need | Supply | Before | Lots | Left | After |
|---|---|---:|---:|---:|---:|---:|---:|
| 7 | 14 | 2 | 1 | 0 | 9 | 2 | 8 |
| 7 | 15 | 2 | 0 | 8 | 0 | 2 | 6 |
| 8 | 14 | 2 | 0 | 2 | 0 | 10 | 0 |
| 8 | 15 | 2 | 0 | 0 | 10 | 0 | 8 |

## Base checks

Ten hand tables, mixed rows and both rework tests passed. A to D and the group case passed checks 1 and 3 in 208 plans per choice. Each random plant ran for 20 days. Of 200 plants, 104 had safety stock, 101 a minimum, 200 a multiple, 68 expiring stock, 101 two sites and 200 shared parts.

Base counts include late plants. Values give first_need / fixed. Groups compare remaining split sizes. For unchanged units and MRP dates, days sum the larger shift of start or receipt per lot.

| Release | Plants with changed units | Sources | Groups | MRP dates | Moved lots | Days | Max |
|---|---:|---:|---:|---:|---:|---:|---:|
| 7 | 35 / 35 | 0 / 0 | 33 / 33 | 63 / 63 | 6 / 6 | 7 / 7 | 2 / 2 |
| 0 | 2 / 2 | 0 / 0 | 92 / 2 | 32 / 32 | 14 / 14 | 18 / 18 | 2 / 2 |
| First lot | 34 / 34 | 0 / 0 | 109 / 34 | 64 / 63 | 132 / 106 | 172 / 172 | 4 / 5 |

Plant 167 still moves one shaft from January 17 to 19 after an early receipt. See the [daily tables and links](netting-stage1/daily.txt). Base, V1 and V2 passed check 3 in 8,416 plans each. Check 4 kept the pump purchase and asked once to move it from day 9 to day 4. The old mode without history also passed. The stop rule excludes checks 5 to 7.

## Accepted correction 1

The lowest position used to get the latest shift for equal dates, items and sites. Now the highest position gets it. Real parents precede equal planned parents. Release keeps lot order. Two pumps each need two steel units. Stock has one and purchases bring at most two each. The last unit now stays on day 8. Three equal lots over two levels also pass.

## Not clear

- Deduct missing safety stock today after receipts. Give it a separate refill. A soft floor gets the remainder. A hard floor keeps its units.
- Zero days covers one date. First_need separates overdue dates. Fixed blocks start on January 5, 1970. POQ uses its period. Stop at a source boundary. Count receipts in the window.
- Each split takes the first day whose shortage exceeds earlier lots. Rounding raises the balance and reduces the allowance to at least zero. Only needs use expiring stock for the limit. Take first expiry first. Expiry alone triggers a refill for a shortage.
- Exclude a job's own output. One job must start without rework output. Assign by MRP date and business key. Skip expired and circular supplies. Keep the MRP day for hours without a link. Use existing messages.

The prototype adds 824 lines outside tests and fixtures. Step A has 186 lines and step B has 103. Stage 2 can remove net/early.rs (518), net/moved.rs (666), history.rs (188), net/places.rs lines 71–301 and 391–520, extract/first_needs.rs (95) and simulation history.rs (157). Keep capacity links and closed bookings.
