# Scheduled means firm

MRP plans what to buy and make. The scheduler gives each job its time slot.
Publishing a schedule now makes its near jobs firm, and MRP reads their hours, start and finish from this schedule.
The old netting is deleted.

## Tests

The tests use case C with ten sales and safety stock. MRP and the scheduler run each day until all sales are shipped.
Each run has one event. The simulation has ten runs and the database has eleven. All pass.

| Letter | Event | Simulation | Database | New orders |
| --- | --- | --- | --- | --- |
| a | Nothing happens | Pass, 0 dates moved | Pass, 0 | None |
| b | A job moves one day | Pass, 2 | Pass, 19 | None |
| b | A job moves three days | Pass, 0 | Pass, 16 | None |
| c | A job ends early | Pass, 0 | Pass, 0 | None |
| d | A purchase is 5 days late | Pass, 52 | Pass, 35 | None |
| e | One shaft is scrapped | Pass, 5 | Pass, 6 | One lot of four shafts and four steel |
| f | A new sale after the last one | Pass, 0 | Pass, 0 | Only for this sale |
| f | A new sale in the middle | Pass, 405 | Pass, 6 | Only for this sale |
| g | A sale without real orders is canceled | Pass, 351 | Pass, 10 | None |
| g | A sale with real orders is canceled | Pass, 4 | Pass, 0 | None, and a message on the same day |
| h | MRP runs twice on one day | Pass, same plan | Pass, same plan | None |

The numbers count moved dates of planned orders that are not firm. The two columns count in different ways.
The simulation compares each day with run a. The database compares each day with the day before.

In d, one sale is late in the simulation and three are late on the database, by one to three days.
The two tests delay the purchase on different days. No other run has a late sale.

`scripts/gate.sh` passed with 3,418 tests.

## Size since 70adf7b

| Files | Added | Deleted |
| --- | ---: | ---: |
| Production | 1,819 | 4,445 |
| Tests | 2,957 | 7,353 |
| Documents before this report | 611 | 1,193 |

## Settings

| Setting | Values | Default |
| --- | --- | --- |
| `firm_window_days` | From 0. Empty means all jobs. | 7 |
| `open_order_tolerance_days` | From 0 | 5 |
| `capacity_period_days` | 1 or 7 | 1 |
| `combine_start` | `fixed` or `first_need` | `fixed` |

`PUT /api/setting/capacity` writes them. A simulation policy can set the last three. It uses `release_days` as its firm window.
`released_work_dates` now has the default `schedule`.
With a period of 7 days, `mrp_capacity_load` has one row for each week.

## Open points

- The limit on new units is stronger than the tolerance. If a sale is due on day 2 and an open order arrives on day 30, MRP buys nothing. The sale waits, and MRP sends a message.
- MRP sends the tolerance message also if the order arrives on time, because it compares the MRP date with the need.
- MRP keeps the safety stock out of the units for sales. With 10 units in stock and a safety stock of 5, a sale of 8 shows 3 late units. The shop floor still ships all 8 units.
- If a new need lies between an early need and an open order inside the tolerance, the early need takes the new lot. The new need then gets the open order.
- If a job starts early and takes parts from the safety stock, MRP can split a planned purchase in two. The total stays the same.
- If MRP publishes a newer plan during a scheduler run, the publication of the schedule fails. Run the scheduler again.
- Section 5 of the MRP document and the settings table of the simulation document still describe the old rules.
