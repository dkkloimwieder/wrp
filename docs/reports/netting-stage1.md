# Stage 1. Daily netting

Stop at stage 1. Keep the old planner. Both new modes shipped one more line late in case h and one more in the demo with events and zero release days. Fixed groups kept MRP dates stable. They did not protect the shipment date.

## Why check 1 fails

In the base run, early work took safety stock in 50 plants. In 16 others, step B gave stock to a sale and postponed the replacement. V2 keeps the units for both soft and hard safety stock.

| Plants with changes, first_need / fixed | 1. Seven days | 2. Zero days | 2. First lot |
|---|---:|---:|---:|
| Base | 66 / 66 | 103 / 31 | 114 / 60 |
| V2 | 0 / 0 | 87 / 0 | 82 / 0 |

1. Both modes kept all dates in 197 on-time plants. Jobs in plants 2, 67 and 85 finished 10, 7 and 8 hours after midnight on the receipt date. The old planner had no late job there. All sales shipped on time. Of 200 plants, 104 had safety stock, 101 a minimum, 200 a multiple, 68 expiring stock, 101 two sites and 200 shared parts.
2. The table excludes late work. At zero days 195 plants qualified in each mode. With the first lot only, 187 / 190 qualified. Only first_need changed groups. It also changed MRP dates in plant 112. Neither mode changed units or sources. C and D also changed groups with first_need. At zero days each mode moved two scheduled lots by one day each. With the first lot, 40 / 68 lots moved 59 / 104 days in total, at most four days. In [plant 167](netting-stage1/daily.txt) with fixed groups, the shaft kept January 17 in MRP. Its scheduled receipt moved from January 18 to 20. One sale shipped 14 hours late.
3. All 8,416 plans met the limit, including 208 per mode for A to D and the group. Ten hand tables, mixed rows and rework passed.
4. The pump kept one purchase. Both modes asked once to move it from day 9 to 4. The old planner also passed without history.

## Check 5. First item that changed

In a the [pump](netting-stage1/a.txt) finished one day early or late. In b it took [steel](netting-stage1/b.txt) early. In c a [steel purchase](netting-stage1/c.txt) arrived 1, 5 or 10 days late. Units and MRP dates held in a to c. Without stock the sale waited the full delay. With five units of safety stock, V2 linked the sale to the late purchase. The shop shipped three from stock on time in all modes. Stock fell to two and returned to five ten days later.

Steel orders matched the hand values. In d a [loss](netting-stage1/d.txt) raised three to four. In e a [spare](netting-stage1/e.txt) cut three to two. In f a [new sale](netting-stage1/f.txt) gave two and five. In g a [cancellation](netting-stage1/g.txt) left none. [Case h](netting-stage1/h.txt) gave two and two. Independent orders held.

| h, January | Need | Open supply | Before | New | Allowance left | After |
|---|---:|---:|---:|---:|---:|---:|
| 6 | 0 | 0 | 2 | 0 | 4 | 2 |
| 11 | 4 | 0 | 2 | 2 | 2 | 0 |
| 15 | 5 | 3 | 0 | 2 | 0 | 0 |

Step B gave the January 11 sale two units from the January 15 purchase before it considered new lots. Both lots then served January 15. The schedule moved the first receipt out four days. The old planner shipped on January 11. This case has no safety stock.

<div style="break-before: page"></div>

## Checks 6 and 7

Each triple gives old with history / first_need / fixed. A single value applies to all. Days round each delay up and stop at trial end for open lines. Stock sums daily opening averages at unit cost one or demo standard cost. Lots count released jobs. Changes count distinct orders per day from all_changes. Extra counts units released above the first rounded plan per item and site, after the change for d to h. This estimate includes replacements after losses.

| 6. Seven days | Late lines | Days | Stock | Lots | Changes | Extra |
|---|---:|---:|---:|---:|---:|---:|
| A to D and group | 0 | 0 | 105.53 | 274 | 0 | 0 |
| 200 plants | 0 | 0 | 1302.10 / 1307.70 / 1308.05 | 3119 | 0 | 0 |
| a to g, 11 runs | 3 | 16 | 13.48 | 7 | 9 | 0 |
| h | 0 / 1 / 1 | 0 / 4 / 4 | 1.375 / 1.875 / 1.875 | 0 | 2 | 0 |

Demo catalog request of 300 items, 25 lines, one trial, base policies. We shortened warm-up to 30 days for the one-minute limit. Many sales stayed open. Stock covers 60 counted days. Lots and changes include warm-up.

| 7. Events, release days | Late lines | Days | Stock | Lots | Changes | Extra |
|---|---:|---:|---:|---:|---:|---:|
| No, 7 | 20 | 688 / 687 / 687 | 2221011 / 2225184 / 2225100 | 892 / 892 / 894 | 0 / 53 / 53 | 0 |
| No, 0 | 23 | 625 / 627 / 627 | 2261937 / 2250571 / 2250093 | 408 / 450 / 449 | 30521 / 31094 / 31036 | 98 / 0 / 0 |
| Yes, 7 | 22 / 22 / 21 | 715 / 733 / 722 | 3467659 / 3481067 / 3472346 | 1291 / 1292 / 1295 | 197 / 243 / 248 | 43 / 77 / 92 |
| Yes, 0 | 23 / 24 / 24 | 641 / 678 / 666 | 3514267 / 3519732 / 3516593 | 439 / 495 / 495 | 51752 / 51990 / 51904 | 467 / 229 / 182 |

With events and zero days, [sale 8](netting-stage1/demo.txt) needed 38 D10-S173 units on March 11. Earlier work claimed 589 of 590. Both modes linked 37 to a new lot of 81. Its scheduled receipt slipped to March 12. The sale shipped March 13. The old planner released 82 on March 6 and had 669 on March 11. Safety stock was zero. Sale 25 also ran late on April 3. Sale 19 gained a day on March 26.

Fixed used less demo stock than first_need and changed fewer orders at zero days. With events at seven days it added three jobs and five changes but saved one late line. On March 25 it had 783 D10-A0793 units against 736 with the old planner.

## Choices and decisions

Defer stage 2. For further tests choose fixed for stable groups, seven days for fewer late lines and V2 for both safety policies. Decide whether faster new lots may serve earlier sales. Keep real orders first until the owner changes rule 5.

Refill missing safety stock today after receipts. Zero days means one date. Fixed blocks start January 5, 1970. POQ uses its period. First_need separates overdue dates. Groups stop at source changes and count receipts inside the group. Each split starts at the next uncovered shortage. Surplus reduces the allowance to at least zero. Only needs count expiring stock, earliest expiry first. Expiry alone can trigger refill. Skip expired and circular supplies. Keep unlinked lots on their MRP day and retain closed bookings.

Step A has 186 lines and step B has 103 with links. The prototype adds about 816 production lines. After approval stage 2 can remove net/early.rs (518), net/moved.rs (666), history.rs (188), net/places.rs lines 71–301 and 391–520, extract/first_needs.rs (95) and simulation history.rs (157).
