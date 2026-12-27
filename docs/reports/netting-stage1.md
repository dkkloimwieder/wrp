# Stage 1. Stop after check 1

The new rules change orders when all work finishes on time. Both group settings fail. In the smallest example the old planner keeps the purchase dates. The new planner moves one purchase by one day. Keep the old default.

## Results

MRP and scheduling ran daily. The release window was seven days. Jobs kept their planned hours. Each random plant had five items and 20 days. We ran all 200 plants with each setting. We excluded 65 plants per setting from check 1 because a job was still open on its receipt date. No sale shipped late. Check 3 included all plants.

| Check | first_need | fixed |
|---|---:|---:|
| 1. Changed orders in A to D and the group case, 208 plans each | 0 | 0 |
| 1. Random plants with changes out of 135 on time | 14 | 13 |
| Orders with changed MRP dates | 2 | 2 |
| Orders with only scheduled date changes | 13 | 12 |
| 3. Plans above the unit limit out of 4,208 | 0 | 0 |
| 4. Second purchases for the pump | 0 | 0 |
| 4. Messages to move receipt from day 9 to day 4 | 1 | 1 |

The old planner without history also passed check 4. The stop rule ended the work before checks 2, 5, 6 and 7. We have no comparison of stock value, setups or late lines against the old planner for the full set.

Of 200 plants, 104 had safety stock, 101 had a minimum order, 200 had a multiple above one, 68 had an expiring lot, 101 had two sites and 200 had shared parts. The first sale used the expiring lot before expiry. The test did not simulate disposal. The limit test allows only the surplus that a minimum or multiple can add.

## Two pumps and one steel item

One sale needs two pumps on day 10. Each pump takes a full shift and two units of steel. Stock has one unit. A purchase takes one day and brings at most two units. Both jobs have MRP start 9 and due date 10. The station puts them on days 8 and 9.

| Steel | Plan on day 2 | Plan on day 3 after release |
|---|---|---|
| First need in MRP order | Job on day 9 | Job on day 8 |
| Stock, one unit | First job | First job |
| Purchase of two units | One per job, receipt 8 | One per job, receipt 8 |
| Purchase of one unit | Job on day 8, receipt 8 | Job on day 9, receipt 9 |
| MRP start and due of both purchases | 8 and 9 | 8 and 9 |

The two jobs have equal business keys. The last tie uses the order ID. Capacity gives the first planned job the later shift. Release numbers the real jobs in due time order. This reverses the tie. Rule 4 then moves the purchase. The two jobs are interchangeable for units but not for dates. Rule 2 needs a tie that survives release. The rules exclude scheduled dates and group memory.

## A second reason for the stop

In random plant 21 the later material need gets an earlier shift. The purchase of 18 units becomes real first. Dates below are days of January 2026.

| Steel | Plan on January 8 | Plan on January 9 |
|---|---|---|
| Six units due January 12 | New lot of 6 | Six from the open 18 |
| Eighteen units due January 13 | New lot of 18 | Twelve from the open 18 and six new |
| MRP dates of the six new units | January 9 to 12 | January 10 to 13 |
| Scheduled receipt of the six units | January 12 | January 12 |

The open purchase comes on January 11. A new lot cannot come before January 12. Rules 2b and 2c give the earlier need to the open purchase. Rule 1 then moves the MRP dates of the remaining lot. Plant 16 has the same problem. Neither group setting prevents it.

## Implementation and scope

Rule 2d now buys the missing units when a rework job cannot use its own output. Rule 5 lets a sale use soft safety stock. A hard floor keeps its units. Stock precedes overdue receipts. Fixed blocks start on Monday, January 5, 1970. First_need separates different overdue dates. Each split takes its own first need. A refill forms its own group. Only its surplus serves later needs.

The change adds 736 lines outside tests and fixtures, including 441 in net/dated.rs. If stage 2 proceeds, review these deletions in mrp-core. Remove net/early.rs (518 lines), net/moved.rs (666), history.rs (188) and the assignments in net/places.rs (71–301 and 391–520). Keep record for capacity. Replace wamn-mrp extract/first_needs.rs (95) with stored dates. Move closed bookings before removing sim-core history.rs (157).
