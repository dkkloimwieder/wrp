# Simulation measurements

The most reliable vendors gave the best delivery result, with 141.5 late days against 176 for the stored choice.
The cheapest vendors gave the worst result, with 195.5 late days.
Seven of ten safety stock changes reduced mean late days, but only two helped in both trials.
All ten together made delivery worse, with 197.5 late days and six fewer lines on time.
With random events, unlimited early starts cut mean late lines from 62 to 7 and raised work in progress in both trials.
Joining over 14 or 30 days reduced late lines in both trials with events but increased them without events.
Without random events, a one-day joining window put all 250 lines on time at the expense of 220 more setup hours.
All results are provisional because each comparison used only one or two trials.

## Setup

The release build used 9ce6f45 plus the joining rule from 940fef1.
The revision in `tables.md` identifies only the checkout at the time.
The demo had 300 items and the `varied` vendor setting.

The simulation started on 5 January 2026 in UTC with the steady preset and live opening stock.
After 180 warm-up days, it counted 120 days from 4 July and allowed no extra days for shipments.
The generator used 76 items, 80% load and 250 orders with 250 lines due in the counted period.
Sales began after 180 days and continued beyond the counted period into the planning horizon.
Both the order generator and the simulation used seed 1.

The base policy replanned and scheduled daily with a 180-day display horizon and the baseline forecast.
It joined needs over seven days and planned capacity at 90% with no buffer days.
It allowed short production, checked material per operation and gave priority by latest start.
It allowed no start before release and ordered purchased items five days early.

Compare each policy with the base in its own run.
The last column gives the number of late lines in each base trial.

| Comparison | Trials per policy | Release window (days) | Planned yield | Scrap allowance | Mean late lines | Late lines by trial |
| --- | --- | --- | --- | --- | --- | --- |
| Policies without events | 1 | 0 | Catalog | Catalog | 3 | 3 |
| Policies with events | 2 | 0 | 99% | 2% | 62 | 58 and 66 |
| Vendors and item changes | 2 | 7 | 99% | 2% | 25 | 21 and 29 |

Both comparisons with events used the following settings.
Setup time varied from −20% to +50% and run time from −10% to +25%.
Extra part use varied from 0% to 4% and assembly scrap from 0% to 2%.
The general purchase delay setting was 20% with delays of 1 to 15 days.
The delay setting for transfers was 10% with delays of 1 to 5 days.
Station stops averaged 200 open hours apart with repairs of 1 to 24 hours.

Only the vendor and item comparisons used individual vendor reliability and vendor outages.
Vendor reliability replaced the general purchase delay setting where available.
Vendor outages averaged 180 days apart and lasted 3 to 21 days.

The policy tables show means per trial unless a column gives individual results.
Late lines shipped after their due dates. Open lines did not ship.
Late days include the delay of open lines up to the cutoff.
Stock and work in progress (WIP) show average values. Estimated job cost uses standard rates.

## Vendor choices

The stored choice keeps the catalog order.
The other choices rank offers by unit price, lead time or expected late days per delivery.

| Policy | On time | Late | Open | Late days | Stock | WIP | Setup hours | Estimated job cost |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| stored | 225 | 25 | 0 | 176 | 5,041,842 | 596,584 | 1,427.65 | 34,788,735 |
| cheapest | 219 | 30.5 | 0.5 | 195.5 | 5,056,579 | 586,730 | 1,412 | 34,499,424 |
| fastest | 223.5 | 26 | 0.5 | 159.5 | 5,076,499 | 572,564 | 1,408.76 | 34,346,569 |
| most_reliable | 228.5 | 21.5 | 0 | 141.5 | 5,016,549 | 642,579 | 1,419.22 | 34,701,810 |

| Choice | Total price difference | Order-weighted on time (%) |
| --- | --- | --- |
| stored | 93,956.20 | 84.51 |
| cheapest | 7.11 | 82.57 |
| fastest | 132,753.76 | 84.74 |
| most_reliable | 196,666.05 | 87.23 |

For each purchase, multiply quantity by the difference between its unit price and the lowest valid price on the planned receipt date.
Sum the vendor means to get the total price difference per trial.
For the weighted share, sum each vendor’s mean order count times its on-time percentage and divide by total mean orders.
The export gives percentages for deliveries due but only counts for orders placed.
The order weights therefore give an estimate. Both calculations use rounded vendor rows.

Each cell below gives mean orders and the percentage of deliveries on time.

| Vendor | stored | cheapest | fastest | most_reliable |
| --- | --- | --- | --- | --- |
| D10-V01 | 55 / 65.71% | 87 / 66% | 55.5 / 65.73% | 28 / 61.25% |
| D10-V02 | 52 / 99.19% | 53.5 / 99.21% | 42 / 98.92% | 81.5 / 98.95% |
| D10-V07 | 65 / 94.66% | 42.5 / 93.51% | 97.5 / 95.34% | 64.5 / 94.7% |
| D10-V11 | 64 / 88.51% | 23.5 / 88.33% | 91.5 / 89.14% | 64.5 / 89.26% |
| D10-V13 | 67 / 62.59% | 107.5 / 65.77% | 65 / 61.11% | 46 / 64.91% |
| D10-V17 | 71.5 / 64.43% | 99.5 / 66.67% | 69.5 / 67.11% | 41 / 67.82% |
| D10-V18 | 70 / 96.99% | 70.5 / 97.01% | 53 / 96.9% | 97.5 / 96.86% |

The cheapest choice sent 294 orders per trial to V01, V13 and V17, against 115 for the most reliable choice.
Each of these vendors delivered about two thirds on time.
The most reliable choice sent more orders to V02 and V18. Both delivered over 96% on time.
The fastest choice increased orders at V07 and V11. V11 alone accounted for 57,259 of its price difference.

## First ten items to check

The ranking uses the stored vendor choice at D10-SITE.
Late days here measure the share that the analysis assigned to each item.

| Rank | Item | Main problem | Late days | Proposed safety stock (units) |
| --- | --- | --- | --- | --- |
| 1 | D10-P2012 | too much stock | 13.31 | None |
| 2 | D10-P4513 | too little stock | 9.63 | 59 |
| 3 | D10-P0865 | too little stock | 5.99 | 2 |
| 4 | D10-S176 | too little stock | 5 | 13 |
| 5 | D10-P4189 | too little stock | 3.49 | 5 |
| 6 | D10-P3341 | too little stock | 3.49 | 6 |
| 7 | D10-P0441 | too little stock | 2.82 | 10 |
| 8 | D10-P1637 | too little stock | 2.61 | 37 |
| 9 | D10-P1217 | too much stock | 2.35 | None |
| 10 | D10-P4393 | too little stock | 1.75 | 6 |

P2012 and P1217 already had zero safety stock. The analysis suggested smaller orders but gave no quantity to test.
The test took the first available change per item and continued to ranks 11 and 12.

## Test of ten changes

The test reproduced the stored base. All ten items had too little stock.
Each change set safety stock to the quantity below.
The last three columns show changes in total late days against the base. Negative values mean fewer late days.
With two trials, the 10th and 90th percentiles give the two observations in increasing order.
The export does not identify the trial number for each observation.

| Item | Base late days for item | Units | Lower change | Higher change | Mean change |
| --- | --- | --- | --- | --- | --- |
| D10-P4513 | 9.63 | 59 | -44 | 1 | -21.5 |
| D10-P0865 | 5.99 | 2 | -1 | 0 | -0.5 |
| D10-S176 | 5 | 13 | -35 | -13 | -24 |
| D10-P4189 | 3.49 | 5 | 3 | 15 | 9 |
| D10-P3341 | 3.49 | 6 | 0 | 3 | 1.5 |
| D10-P0441 | 2.82 | 10 | -21 | 21 | 0 |
| D10-P1637 | 2.61 | 37 | -35 | -12 | -23.5 |
| D10-P4393 | 1.75 | 6 | -10 | 0 | -5 |
| D10-P3537 | 1.3 | 25 | -38 | 15 | -11.5 |
| D10-P2513 | 0.87 | 3 | -17 | 8 | -4.5 |
| All ten | n/a | n/a | -13 | 56 | 21.5 |

Seven changes helped on average. Only S176 and P1637 helped in both trials.
Three did not help on average. P4189 and P3341 increased late days, and P0441 gave no net change.

All ten together made the result worse.
Late days rose from 176 to 197.5 and late lines rose from 25 to 31. Both policies shipped every line.
Average stock value rose by 60,566 and holding cost rose by 3,982 at an annual rate of 20%.
Setup time rose by 10.81 hours.

The separate mean changes sum to −80 days. The combined result shows that the effects do not add up.
Six reductions exceeded all the base late days for the item itself.
For example, P1637 saved 23.5 days against only 2.61 days for that item.
Even complete removal of those 2.61 days leaves at least 20.89 days of improvement elsewhere.
Four changes switched sign between trials.
The totals cannot show which scheduling decisions changed or why the combined result reversed.

## Late days after all ten changes

| Reason | Mean late days |
| --- | --- |
| station wait | 102.210 |
| late delivery | 58.152 |
| started too late | 32.410 |
| slow work | 2.268 |
| no free hours | 1.911 |
| stop | 0.549 |
| Total | 197.500 |

Station waits accounted for 51.8% of late days and late deliveries for 29.4%.
These shares describe the remaining delay. They do not measure the increase against the base.

### Work centers in the stored base

The work center data cover the base only.
The analysis marks a bottleneck when ready work waits for a busy or stopped station and the work center accounts for late days.

| Work center | Mean late days | Mean waiting hours |
| --- | --- | --- |
| D10-W3 | 19.81 | 7,261 |
| D10-W5 | 18.58 | 20,600 |
| D10-W2 | 11.43 | 757 |
| D10-W9 | 11.32 | 8,199 |
| D10-W1 | 8.89 | 1,201 |
| D10-W0 | 2.52 | 7,025 |
| D10-W4 | 1.72 | 5,928 |
| D10-W7 | 1.46 | 187 |
| D10-W6 | 0.84 | 73,461 |
| D10-W8 | 0.18 | 3,376 |

W3 and W5 together accounted for 38.39 late days.
W6 had the longest waits but only 0.84 late days. Waiting hours alone give a different ranking.

## Policies without random events

Each row changes one base setting. The safety stock, early purchase and reorder point settings apply to purchased items.

| Policy | On time | Late | Open | Late days | Stock | WIP | Setup hours | Estimated job cost |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| base | 247 | 3 | 0 | 8 | 1,260,754 | 184,419 | 1,109.5 | 27,876,623 |
| combine_days 1 | 250 | 0 | 0 | 0 | 1,272,150 | 153,186 | 1,329.5 | 28,125,323 |
| combine_days 14 | 240 | 10 | 0 | 21 | 1,350,665 | 207,919 | 1,016 | 27,669,190 |
| combine_days 30 | 219 | 23 | 8 | 332 | 1,830,982 | 223,538 | 880 | 24,710,131 |
| max_days_early 14 | 249 | 1 | 0 | 7 | 1,274,984 | 240,826 | 1,128.5 | 28,661,413 |
| max_days_early -1 | 249 | 1 | 0 | 7 | 1,269,418 | 249,259 | 1,128.5 | 28,982,798 |
| material_scope order | 244 | 6 | 0 | 13 | 1,249,746 | 199,131 | 1,106.5 | 27,876,423 |
| replan_days 7 | 247 | 3 | 0 | 9 | 1,281,652 | 165,263 | 1,102 | 27,822,977 |
| safety_stock_days 5 | 239 | 11 | 0 | 25 | 1,391,048 | 194,187 | 1,103.5 | 27,865,741 |
| safety_stock_days 10 | 248 | 2 | 0 | 2 | 1,476,104 | 188,694 | 1,106 | 27,904,112 |
| order_early_days 3 | 244 | 6 | 0 | 13 | 1,129,096 | 190,675 | 1,105 | 27,876,263 |
| order_early_days 7 | 247 | 3 | 0 | 8 | 1,391,395 | 184,413 | 1,110.5 | 27,876,703 |
| planning_method rop | 79 | 99 | 72 | 5,635 | 2,582,200 | 83,549 | 418 | 6,868,865 |

## Policies with random events

Both trials used the seven-day joining window in the base.
The base had 58 and 66 late lines. “Split” means fewer late lines in one trial and more in the other.
The last column lists late days for the trial with 58 base late lines first, then the trial with 66.

| Policy | On time | Late | Open | Late days | Stock | WIP | Setup hours | Estimated job cost | Late lines vs base | Late days by trial |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| base | 187 | 62 | 1 | 232 | 5,478,459 | 398,563 | 1,482.99 | 35,669,697 | Base | 213 / 251 |
| combine_days 1 | 215.5 | 32 | 2.5 | 145.5 | 5,003,062 | 347,659 | 1,626.09 | 33,316,877 | Both lower | 156 / 135 |
| combine_days 14 | 222.5 | 27 | 0.5 | 77.5 | 6,050,899 | 357,357 | 1,333.53 | 33,040,772 | Both lower | 102 / 53 |
| combine_days 30 | 229.5 | 20.5 | 0 | 70.5 | 6,145,126 | 360,415 | 1,137.26 | 30,930,727 | Both lower | 113 / 28 |
| max_days_early 14 | 239.5 | 10.5 | 0 | 81.5 | 5,107,766 | 573,279 | 1,523.9 | 36,294,415 | Both lower | 96 / 67 |
| max_days_early -1 | 243 | 7 | 0 | 39 | 5,015,785 | 625,677 | 1,607.12 | 35,762,811 | Both lower | 60 / 18 |
| material_scope order | 195 | 54 | 1 | 234.5 | 5,470,013 | 410,848 | 1,490.95 | 35,628,207 | Both lower | 226 / 243 |
| replan_days 7 | 190 | 59.5 | 0.5 | 322.5 | 5,395,354 | 479,253 | 1,464.74 | 35,601,729 | Split | 279 / 366 |
| safety_stock_days 5 | 192 | 57 | 1 | 256.5 | 5,693,933 | 415,188 | 1,483.47 | 36,175,596 | Split | 245 / 268 |
| safety_stock_days 10 | 192 | 58 | 0 | 286 | 5,848,243 | 407,061 | 1,474.67 | 35,963,832 | Split | 301 / 271 |
| order_early_days 3 | 188.5 | 60.5 | 1 | 281.5 | 5,300,363 | 401,648 | 1,487.17 | 34,883,460 | Split | 235 / 328 |
| order_early_days 7 | 203 | 45.5 | 1.5 | 185 | 5,716,062 | 381,643 | 1,468.25 | 35,482,370 | Both lower | 177 / 193 |
| planning_method rop | 70 | 103 | 77 | 6,149 | 2,980,793 | 144,806 | 521.42 | 9,416,693 | Both higher | 6,166 / 6,132 |

For each trial, multiply the mean delay across late and open lines by their combined count.
The paired differences from the base and the overall means identify the total late days for each trial.

These results differ from the results without events.
With `max_days_early` at −1, both trials improved from 58 and 66 late lines to 9 and 5, respectively.
Both trials also required more setup hours and more work in progress.
Without events, the same change reduced late lines from three to one.

With events, both longer joining windows reduced late lines and setup hours but raised stock in both trials.
Without events, the same windows increased late lines from three to 10 and 23.
Weekly replanning and both safety stock settings gave mixed results for late lines but increased late days in both trials.

## Joining rules (wrp-h83)

Each comparison used 250 orders and one trial without random events.
The base window was seven days. The other window was 14 days.

| Rule | Base late lines | Base setup hours | Late lines at 14 days | Setup hours at 14 days |
| --- | --- | --- | --- | --- |
| Old rule | 3 | 1,109.5 | 9 | 1,015 |
| Overdue boundary only | 3 | 1,109.5 | 10 | 1,016 |
| Second planning pass only | 21 | 1,494.5 | 26 | 2,060 |
| Both changes | 23 | 1,565 | 27 | 2,126 |

The retained rule keeps overdue needs separate from later needs for both lot-for-lot and period orders.
It matched the old base and added one late line and one setup hour at 14 days.
The second pass increased both measures in both windows, with or without the boundary.

## Results that need explanation

### Differences between runs

With events, all three alternatives to the seven-day joining window reduced late lines in both trials.
The reason for the reversal at 14 and 30 days is not explained.
The runs also changed planned yield and scrap allowance, so the comparison cannot isolate the effect of random events.

Both vendor base trials had fewer late lines than either policy base trial with events.
The release window and vendor delay settings changed together. The figures cannot separate their effects.

### Safety stock and early purchases without events

With `safety_stock_days` at 0, 5 and 10, late lines numbered 3, 11 and 2.
All 222 purchased items changed at both positive settings.
Average purchased stock value rose from 459,669 to 602,634 and then 671,777.
The peak in late lines at five days is not explained.

Setting `order_early_days` to 3, 5 and 7 gave 6, 3 and 3 late lines.
Purchased stock value rose from 329,290 to 459,669 and then 589,872.
Run hours and estimated output value stayed the same to one decimal place.
The shorter allowance gives less time before need. The three additional late lines are not explained.

### Early starts without events

`max_days_early` limits how far a lot can start before release. A value of −1 removes the limit.
Both 14 and −1 gave one line seven days late against three lines eight days late in total at zero.
The longest delay thus grew from six to seven days.
WIP rose from 184,419 to 240,826 and then 249,259.
Removing the limit added 41.5 run hours over the 14-day setting without improving delivery.
The extra work and the identical delivery totals are not explained at the order level.

### Reorder points without events

The `rop` policy switched all 222 purchased items to reorder points. Early ordering then applied to no item.
The planner knew all sales from the start. This favors planning by dated need and limits the comparison.
The policy left 72 lines open with a mean age of 56.9 days.
Purchased stock value almost quadrupled to 1,830,304 while run hours fell from 16,242.5 to 6,434.3.
Estimated output value fell from 27.86 million to 6.86 million.
The estimated job cost of 24.6% of base therefore accompanied much less output.
The figures show no saving for equal output. The reason for such a large shortfall is not explained.

### Joining over 30 days without events

A longer window lets the planner group more needs. A later need can still delay a joint lot.
Setup hours fell to 880, but run hours also fell to 14,777.7 and stock value rose by 45%.
The eight open lines averaged 22.9 days overdue. They account for 183 of the 332 late days.
The totals do not connect these lines to individual lots. The size of the delay at `combine_days` 30 is not explained.

### Price differences and recording time

The cheapest choice still paid 7.11 above the minimum across V03, V11 and V15.
The planner ranks offers for a horizon, while the price comparison uses the planned receipt date.
The export lacks individual offers and receipts, so the small difference is not explained.

One build cannot measure the slowdown from recording.
That comparison needs the same workload with recording on and off.
