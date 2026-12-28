# Scheduled means firm

MRP plans what to buy and make. The scheduler gives each job its time slot.
Publishing a schedule now makes its near jobs firm, and MRP reads their hours, start and finish from this schedule.
The old netting is deleted.

## Tests

Case C has ten sales and safety stock. With empty tolerance and shared supply, the quiet simulation failed on day 25 (January 30). Bolt orders increased from seven to eight. The tests stopped before the database suite.

| Case | Simulation | Moved preview dates |
| --- | --- | ---: |
| a | Failed | — |
| b, one and three days | Passed both | 0, 0 |
| c | Passed | 0 |
| d | Passed | 19 |
| e | Passed | 16 |
| f, last and middle | Passed both | 1199, 530 |
| g, without and with real orders | Passed both | 829, 21 |
| h | Passed | Same plan |

The event runs compare planned dates with the quiet run on the same day. They reported no late sales.

### Bolt balance in case a

| Snapshot | Need on Feb 4 | Available before Feb 4 | New lot Feb 4 | Need Feb 5 | New lot Feb 5 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Jan 29 | 64 | 64 | 0 | 32 | 32 |
| Jan 30 | 64 | 56 | 8 | 24 | 24 |
| Jan 31 | 32 | 56 | 0 | 24 | 0 |

On January 30 the same 32 new units split into two lots. The order count assertion failed. The test and the calculation remain unchanged since that failure.

## Settings

| Setting | Values | Default |
| --- | --- | --- |
| `firm_window_days` | From 0. Empty means all jobs. | 7 |
| `open_order_tolerance_days` | 0 for on time, N for N days late, empty to count all orders | Empty |
| `capacity_period_days` | 1 or 7 | 1 |
| `combine_start` | `fixed` or `first_need` | `fixed` |

`PUT /api/setting/capacity` writes them. A simulation policy can set the last three. It uses `release_days` as its firm window.
`released_work_dates` now has the default `schedule`.
With a period of 7 days, `mrp_capacity_load` has one row for each week.
