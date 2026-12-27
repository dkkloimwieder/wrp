# Stage 1. Stop at check 2

Keep the old default. Both new choices keep orders stable with a seven-day release window. Both move scheduled dates when jobs become real at their start. Fixed blocks also fail when only the first lot of a group becomes real. The rules do not give a stable order for shared parts in stock.

## Two corrections for approval

Rule 4. Before, the lowest position got the latest shift for equal dates, items and sites. Now the highest position gets that shift. Real parents precede planned parents on a tie. Release keeps the lot order. Two equal pumps each need two steel units. Stock has one. Purchases bring at most two each. Before, the last unit moved from day 8 to day 9 after release. Now it stays on day 8. Three equal lots over two levels also keep their dates.

Rule 2b. Before, MRP made a new lot only if it came before the open order. Now it makes the lot if it comes by the need date or before the open order. The unit limit still applies. In plant 21 an open purchase brings 18 on January 11 for January 13. A new lot can bring six on January 12. It now keeps the January 12 need. Plant 16 also passes.

## Daily plans

Each choice ran A to D, the group case and 200 five-item plants. Each random plant ran for 20 days. Of these plants, 104 had safety stock, 101 a minimum, 200 a multiple, 68 expiring stock, 101 two sites and 200 shared parts. The first sale used the lot before expiry. We put safety stock on purchased items. A refill on day zero no longer needs production before parts arrive. With seven days of release, late plants fell from 65 to zero per choice. We skipped none.

| Check | first_need | fixed |
|---|---:|---:|
| 1. Plans with changes out of 4,208 | 0 | 0 |
| 2. Zero days, on-time plants with date changes | 2 of 200 | 2 of 200 |
| 2. Zero days, late plants with date changes | 3 of 5 | 3 of 5 |
| 2. First lot, on-time plants with order changes | 8 of 199 | 5 of 204 |
| 2. First lot, late plants with order changes | 6 of 6 | 1 of 1 |
| 3. Plans above the unit limit out of 4,208 | 0 | 0 |
| 4. Second purchases / expedite messages | 0 / 1 | 0 / 1 |

The old planner without history also asked for day 4 instead of day 9 once. Checks 5 to 7 stopped before any runs. We cannot compare stock value, setups or late lines with the old planner.

## Why fixed blocks fail

One pump takes one hour. Two gates take one shift each on the same bench. Each needs a shaft. A shaft takes four hours on a mill. Both sales ship on time on January 18. With zero days of release, a job becomes real at its start. All three shaft needs have MRP date January 17. Each shaft lot has MRP dates January 16 to 17. The table gives scheduled dates in January.

| Need | Date | Supply on plan of 14 | Supply on plan of 15 |
|---|---:|---|---|
| Pump | 17 | Lot 4, 16 to 17 | Stock, one shaft |
| First gate | 15 | Lot 5, 14 to 15 | Lot 4, 15 to 16 |
| Second gate | 16 | Lot 6, 15 to 16 | Lot 5, 15 to 16 |

The mill finishes the first gate shaft. Rule 2 gives stock to the pump because its item key comes first. Rule 4 then moves the remaining receipt from 17 to 16. The parents have different keys. Their order by hours can change with other work. A different tie for equal lots cannot fix this. The hour plan comes after the stock decision. We stopped without adding a second pass or memory.

## Other changes in check 2

A to D and the group case stayed stable. With zero days, both choices changed 35 fields across 12 random plants. Seven changed priority only. On-time plants 91 and 173 moved a shaft receipt. In late plants 30 and 72 only the due time order changed. In 2 and 67 stock changed the shaft schedule and jobs missed starts. In 85 the gate missed its start after a priority change.

The test hook releases the first lot per group per daily plan with seven days of release. Other lots can miss their start. First_need changed 174 fields. Late plant 45 missed starts. In 47, 56, 73, 162 and 167 groups also changed. Fixed changed 16 fields. In its only late plant, 162, two shaft lots missed three starts. In plant 167 only one of two shafts became real on January 16. An open job then covered the shortage on January 17. The remaining lot moved to the need of January 19.

## Choices and size

Fixed blocks start on January 5, 1970. First_need separates different overdue dates. Each split uses its first need. A refill stands alone. Only a hard floor reserves stock at output. Undated orders use planned dates. Finished jobs keep their booked days with planned dates.

The prototype adds 761 lines outside tests and fixtures, including 451 in net/dated.rs. Stage 2 can remove net/early.rs (518), net/moved.rs (666), history.rs (188) and assignments in net/places.rs (71–301 and 391–520). Keep the capacity links. Stored dates can replace extract/first_needs.rs (95). Move closed bookings before removing simulation history.rs (157).
