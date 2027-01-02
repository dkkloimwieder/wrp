# Factory simulation (`sim-core`): specification

**Status:** v0.1. The document describes `sim-core`, `cost-core` and `wamn-sim`.

**Scope:** The simulation runs the factory forward in time under several planning policies.
It compares late sales, stock, work in progress, setup hours and cost.
It runs once without random events, or many times with random events. It does not search for the best policy.

Contents

1. Terms and crates
2. Settings
3. Start data
4. The loop
5. Who can use which stock
6. Running the factory
7. What the planner knows
8. Random events
9. Values and costs
10. Results
11. One run in the database
12. Limits
13. Decisions

## 1. Terms and crates

| Term | Meaning |
| --- | --- |
| Policy | One set of planning rules, for example "plan each day and combine the needs of 7 days" |
| Trial | One run of one policy with its own random events |
| Replan | One new plan: MRP, the release and the schedule |
| Release | Planned orders near their start become real |
| Job | A real work order of the simulation. No later plan changes it. |
| Lot | A planned order. The next replan can change it. |
| Group | All lots of one item, site and pool that MRP planned together, because their first need is on the same day |
| Late lot | A lot that does not fit before its need. It books no hours. |
| Warm-up | The first days of the run. The factory runs, but the results do not count. |
| Counted days | The days after the warm-up |
| T | The end of the counted days, the midnight after the last one |
| Extra days | The days after T in which a trial waits for its open lines |

- `mrp-core` plans and `sched-core` schedules. The simulation calls both without a change of their decisions.
- `cost-core` calculates the standard cost. It has no database.
- `sim-core` holds the factory, the loop, the events, the costs and the report. It has no database, no clock and no async code.
- `wamn-sim` reads the start data, controls the run in the database and stores the results. It provides the command `wamn-sim`.
- No rule of `wamn-mrp` or `wamn-sched` has a second version in `sim-core`. Both sides call the same functions.

The same settings and the same data give the same result, with every number of threads and in every order of the policies.

## 2. Settings

The settings are one JSON document. An unknown field is an error. Null means the same as an omitted field.
Decimal values are text, because JSON readers can round a number.
All faults come in one answer. Each fault names its field, for example `policies[1].capacity_limit_pct`.
If the list has more than 1,000 policies, the answer covers only the first 1,001 of them.
The POST requests to `/api/simulation/run`, `/api/simulation/check`, `/api/simulation/{id}/test` and `/api/simulation/{id}/test/check` accept up to 16 MB (16,777,216 bytes). A larger body gets HTTP 413.

| Setting | Values | If omitted |
| --- | --- | --- |
| `note` | text, at most 500 characters | none |
| `start_date` | date as YYYY-MM-DD, year 0001 to 9999 | required |
| `warm_up_days` | from 0. Together with `days` at most 3650. | the longest chain of lead times, at least 120 |
| `days` | from 1 | 90 |
| `max_extra_days` | 0 to 366. 0 ends each trial at T. | 180 |
| `trials` | 1 to 1000 | 1 |
| `seed` | 0 to 9007199254740991 | 0 |
| `threads` | from 1 to the number of processors | number of processors |
| `start_preset` | `steady`, `seasonal`, `demo`. Only with generated orders, see below | `steady` with generated orders |
| `orders_from` | `live`, `generated`, `data_set` | `live` |
| `stock_from` | `live`, `generated`, `data_set`, `none` | `live` with live orders. With the orders of a data set, its stock if it has some. Otherwise `generated` |
| `orders_data_set` | object with the field `id`, only with `orders_from` `data_set` | required there |
| `stock_data_set` | object with the field `id`, only with `stock_from` `data_set` | required there |
| `generated_orders` | object, only with `orders_from` `generated` | the values of the preset |
| `generated_stock` | object, only with `stock_from` `generated` | the values below |
| `policies` | 1 to 1,000 | required |
| `conditions` | list of entries with a name, see below | one condition with the stored data |
| `event_variants` | see section 8 | no events |
| `vary` | at most 20 entries, see below | none |
| `vary_combinations` | true, false. If true, `vary` has exactly two entries. | false |

| Policy setting | Values | If omitted |
| --- | --- | --- |
| `name` | text, at most 200 characters, different for each policy | required |
| `replan_days` | from 1 | 1 |
| `schedule_days` | from 1 to `replan_days` | 1 |
| `release_days` | 0 for release at start, or at least `replan_days` | the larger of 7 and `replan_days` |
| `released_work_dates` | `planned`, `schedule` | `schedule` |
| `allow_short_production` | true, false. See section 6. | true |
| `display_horizon_days` | from `replan_days` | 180 |
| `combine_days` | from 0, or `"item"` for the policy of each item | system setting |
| `combine_start` | `first_need`, `fixed` | system setting |
| `open_order_tolerance_days` | 0 for on time, N for N days late, null to count all orders from day one | system setting (null) |
| `capacity_period_days` | 1 or 7 | system setting |
| `supply_links` | `shared`, `fixed` | `shared` for new policies. Old policies keep `fixed`. |
| `plan_capacity` | true, false | system setting |
| `capacity_limit_pct` | 1 to 100 | system setting |
| `capacity_buffer_days` | from 0 | system setting |
| `max_days_early` | from -1. -1 means no limit. | 0 |
| `material_scope` | `operation`, `order` | `operation` |
| `priority_policy` | `due_date`, `critical_ratio`, `latest_start` | `due_date` |
| `forecast_scenario` | text | `baseline` |
| `item_settings` | see below | the stored value of each item |
| `vendor_choice` | `stored`, `cheapest`, `fastest`, `most_reliable`. See below. | `stored` |
| `extra_hours` | list of at most 20 work centers with `work_center`, `site` and `hours` from 0 to 24. See below. | no entry |

- `max_extra_days` is one value for all policies. It is not part of the 3650 days. The highest value is one complete year, so each yearly closure is in it. A line that is still open after a year waits for something that does not come.
- A limit on a work center wins over `capacity_limit_pct` of the policy.
- `release_days` 0 means no release ahead. A work order is then real at its start.
- A run from before `schedule_days`, `release_days` and `released_work_dates` has none of them. It made a schedule only with each plan, had no release ahead and used the planned dates.
- A run from before `allow_short_production` has no value for it and works as with false.
- `allow_short_production` is not a system setting. In the real app, a person decides to start a job with fewer units.
- `max_days_early` applies to planned and firm planned orders.
- `latest_start` puts the work with the earliest latest start first. This is the due time minus the remaining work of the job, counted in the normal opening hours of the stations. See section 4.4 of the scheduling document. Days that pass and repairs do not change the order of two waiting jobs. With `critical_ratio`, days alone can change it.
- A run stores its `priority_policy`. Only stored runs can have `priority_due_date`. Choose another rule or omit it when copying the run. Another default changes only new settings that name no rule.
- The first policy is the base of the comparison.
- The old setting `stock_items` has no effect. A start accepts it, so old clients and copies of old runs still work.
- `forecast_scenario` must name a scenario with at least one forecast row. Only `baseline` can have none.
- The run stores the settings with a value for every default. It also stores the planning time zone, the first counted date and the end date.
  The run saves `system_setting.sales_date` at start. All policies use this choice for sales, forecast consumption and lateness. Firm lines always use the promise. A later change has no effect. Older runs used `promised`.
  Uploaded orders use the same rule as live orders. Generated sales have one date.
  A later change of the system settings has no effect on the run.
- If the planning time zone changes between the start and the read of the start data, the run fails.

### Data sets

A data set has sales orders, forecasts, purchases, transfers, work orders and stock that a user uploaded. They are never live rows. The rows have the form of the import with business numbers, so a set stays valid after a new import of the catalog. Nobody can change a stored set.

- A run reads the set with the queries of the live tables, so all rules for live orders and live stock are the same. With the orders of a set, the run leaves out all live orders, also reservations.
- The upload stores all rows or none. The start checks the rows again and names those that do not fit the catalog any more.
- An item of a purchase, a sale, a forecast or usable stock needs a source and a planning policy at its site.
- A set has no lots and no production executions. A work order of a set has its built and lost units and the status of each operation.
- A work order from a CSV file has no operations. Each run gives it those and the parts of the BOM of the make source at the start of the run. The upload refuses an order if its item has no make source with operations at the site.
  1. The units started are those of a new order of MRP for the good units of the order, with the yield of the source.
  2. The good units are at most the units started without the lost units. Without a good unit left, the run leaves the order out with a warning.
  3. The units left start in the same ratio as the good units to the units started. All of them begin at the first operation and need all their parts. The built units used their parts.
- The upload refuses an open transfer line if its item has no transfer source between the two sites.
- The same row of a set has the same ID in each run. Between equal orders, the order of the rows decides.
- With the orders of a set and its stock or live stock, an omitted `warm_up_days` is 0, because the start is the real state of a day.
- After the delete of a set, the results of its simulations stay. A copy of such a simulation needs another set.

### Generated orders and stock

A run can make its own sales orders and its own opening stock. Then the database needs only a catalog with costs and at least one active customer.
`orders_from` decides about every order. With generated orders, the run leaves out all sales, forecasts, purchases, work orders, transfers and firm planned orders of the database.
`stock_from` decides only about the units on hand. Each pair of the two choices is possible. A reservation connects live units with live needs, so it is part of no generated choice.
All policies, conditions and trials have the same orders and the same stock. Nothing goes to the tables of the real system.

`start_preset` fills each value that the settings leave out. A written value wins. The run stores all values, so a later change of a preset does not change a copy.

| Value | Meaning |
| --- | --- |
| `steady` | 500 orders for each site and up to 500 items. The busiest work center has a load of 80 percent. |
| `seasonal` | 250 orders for each site and up to 250 items, a load of 70 percent and one peak of 160 percent |
| `demo` | 50 orders for each site, 5 items and 1 to 10 units for each line |

| Field of `generated_orders` | Values | `steady`, `seasonal`, `demo` |
| --- | --- | --- |
| `site` | number of a site, or null for all sites | null |
| `orders` | 1 to 100000 for each site | 500, 250, 50 |
| `lines_per_order` | 1 to 1000, at most `items`. Without a number of items, each site sells at least as many items. | 1 |
| `items` | 1 to 100000, the most items of each site. A site with fewer items or fewer sales lines sells fewer. | 500, 250, 5 |
| `min_levels` | 1 to 1000 levels of the BOM | 1 |
| `load_percent` | 1 to 200. Not together with `min_qty` or `max_qty`. | 80, 70, none |
| `peak_percent` | 100 to 500 percent of the average demand at the top. Only with a load. | 100, 160, none |
| `peak_day` | 0 to `sales_days` - 1, counted from the first counted day, or from the first sale if that is later. Only with a peak above 100. | the middle |
| `peak_length_days` | 7 to 3650. Only with a peak above 100. | 42 |
| `quantity_variation_percent` | 0 to 100. Only with a load. | 20, 20, none |
| `top_items_percent` | 20 to 95 percent of the volume for a fifth of the items. Only with a load. | 60, 60, none |
| `min_qty`, `max_qty` | 1 to 999999999999 sales units | none, none, 1 and 10 |
| `min_days` | 0 to 3650 days from the start to the first sale | 0 with generated stock, otherwise `warm_up_days` |
| `sales_days` | 1 to 4382 days for the orders | `days` |
| `seed` | 0 to 9007199254740991 | 1 |

| Field of `generated_stock` | Values | All presets |
| --- | --- | --- |
| `cover_lead_time` | true, false | true |
| `min_cover_days`, `max_cover_days` | 0 to 3650 | 2 and 10 |
| `min_stock_percent`, `max_stock_percent` | 0 to 1000 | 100 and 100 |
| `empty_items_percent` | 0 to 100 | 0 |
| `seed` | 0 to 9007199254740991 | 1 |

- If only one value of a pair such as `min_qty` and `max_qty` is written and the preset breaks their order, the other value moves to the written one.
- With a preset, a policy without own values has `plan_capacity` true and `combine_days` 7 in place of the system settings. At a high load, this gives a better result. A run with live orders has no preset.
- The three seeds are separate. The seed of the run changes only the events.
- With generated orders, each policy must have the scenario `baseline`, because there is no forecast.
- `vary` does not accept these fields.
- A run from before these choices has none of them. It used the rows of the database.
- The value `data_set` for an uploaded set of rows has its own refusal until it is built.

### Conditions

A policy contains only our own decisions. A condition is the world outside of them. Each policy runs in each condition.

```json
"conditions": [
  {"name": "today"},
  {"name": "slow suppliers", "supplier_lead_time_days": {"percent": "20"}, "transfer_days": {"set": 5}},
  {"name": "short setups", "setup_time": {"percent": "-30"}},
  {"name": "more sales, late orders", "sales_qty": {"percent": "10"}, "sales_known_days": {"set": 30}}
]
```

| Mode | Example | Meaning |
| --- | --- | --- |
| stored | the setting is omitted or null | Each row keeps its stored value |
| `set` | `"supplier_lead_time_days": {"set": 21}` | One value for all rows |
| `percent` up | `"sales_qty": {"percent": "10"}` | Stored value plus 10 percent |
| `percent` down | `"setup_time": {"percent": "-30"}` | Stored value minus 30 percent |

| Setting | Modes and limits | Effect |
| --- | --- | --- |
| `name` | text, at most 200 characters, different for each condition | Required |
| `supplier_lead_time_days` | `set` 0 to 3650, `percent` -100 to 1000 | Real and planned lead time of all purchase sources |
| `transfer_days` | `set` 0 to 365, `percent` -100 to 1000 | Real and planned days of all transfer sources |
| `setup_time` | `percent` -100 to 1000 | Setup times on the shop floor, in the scheduler and in the hours and lead times of MRP |
| `sales_qty` | `percent` -99.9999 to 1000 | Open quantity of each sales line |
| `sales_known_days` | `set` 0 to 3650 | A plan sees a sale only so many days before its need date |

- `set` is a whole number. `percent` is decimal text with at most four decimal places.
- The planner knows each change. The stored data does not change.
- Days are rounded half up. An open purchase keeps its date.
- MRP uses the exact changed setup time. The scheduler rounds it up to whole seconds.
- The standard costs and all stock values use the stored data in each condition. So a shorter setup appears as a cost difference.
- **Sales quantity.** The number of lines stays the same, and shipped units do not change. For an item with whole units, the new quantity is whole. A whole stored quantity also stays whole for each other item. The fraction is then the probability of one more unit, and a line keeps at least one unit. Another quantity is rounded half up to six places.
  The random number depends on the seed and the line, and not on the trial, the policy or the condition. So a higher percent never gives a line less.
- **Notice of sales.** With `sales_known_days` N, a plan sees only the sales with a need date up to N days after its own date. Section 7 has the rules.
- A policy is compared only with the first policy in the same condition.
- Policies * conditions * combinations of the event variants is at most 1,000.
- If a change has no effect, the run has a warning. An example is a transfer time in a catalog without a transfer source.
- If `sales_known_days` hides a sale and a policy has no forecast that its plans can use, the run has a warning too. MRP then orders too late for each lead time that is longer than the notice.
- `sales_qty` and `sales_known_days` also change generated orders. Generated orders have no forecast, so a hidden generated sale always gives this warning.

### Several values of one setting

`vary` compares several values of a setting without a complete policy for each of them. For example:

```json
"vary": [
  {"place": "policy", "setting": "max_days_early", "values": [14, -1]},
  {"place": "policy", "setting": "combine_days", "values": [7, 30, "item"]}
]
```

- `place` is `policy`, `item_settings` or `conditions`.
- For `item_settings` and `conditions`, a value is a change such as `{"set": 5}`. Null means the stored value. The optional field `group` limits a value of `item_settings` to one item group.
- An entry has 1 to 999 values in the form of the setting.
- Each value gives one more policy, a copy of the first one with this value. The new policies follow the given ones in the order of `vary`. The example gives five more policies.
- With the place `conditions`, each value gives one more condition in the same way, for example `{"place": "conditions", "setting": "sales_qty", "values": [{"percent": "-20"}, {"percent": "20"}]}`. Null is the stored value.
- By default, each new policy or condition changes one setting of the first entry. With `vary_combinations` true, two settings of conditions give one condition for each pair of values. Two policy or item settings work the same way. Every policy runs in every condition, so a mixed pair already gives all combinations.
- The name lists each changed setting and value, for example "Sales quantity: +10 %". A repeated name gets " (2)".
- The run skips copies equal to an earlier entry and reports the number skipped. An omitted setting is equal to its system setting.
- Multiply policies by conditions and event combinations. If the result exceeds 1,000 cases, the fault gives the exact count.
- If a rule of the complete run refuses a value, the fault names the value, for example `vary[0].values[1]`.

### Item settings

`item_settings` of a policy changes what the planner assumes about the items. The stored item data does not change.
The standard costs, all stock values and the factory use the stored data for every policy. So two policies differ only by their plans.

| Setting | Label | Modes | `set` | Applies to |
| --- | --- | --- | --- | --- |
| `safety_stock_qty` | Safety stock | set, percent | from 0 | items that MRP plans |
| `safety_stock_days` | Safety stock in days | set | 0 to 366 | the same. Not together with `safety_stock_qty` for one group. |
| `order_period_days` | Order period | set, percent | 1 to 366 | the period of `poq` items and `combine_days` of `l4l` items. Items whose period `combine_days` of the policy replaces stay as they are. |
| `fixed_order_qty` | Fixed order quantity | set, percent | above 0 | `foq` items |
| `reorder_point_qty` | Reorder point | set, percent | from 0 | items with a reorder point |
| `max_stock_qty` | Maximum stock | set, percent | above 0 | `min_max` items |
| `order_early_days` | Order early | set | 0 to 366 | purchased items that MRP plans by need |
| `operation_yield_pct` | Operation yield | set, percent | above 0 to 100 | each make operation |
| `component_yield_pct` | Component yield | set, percent | above 0 to 100 | all lines by parent group |
| `planning_method` | Planning method | set | only `rop` | purchased items whose preferred source is a purchase |
| `forecast_qty` | Forecast quantity | percent | | forecast quantities |

One example for each mode:

| Mode | JSON | Meaning |
| --- | --- | --- |
| stored | the setting is absent or null | each item keeps its stored value |
| set | `{"safety_stock_days": {"set": 10}}` | one value for all items |
| percent up | `{"safety_stock_qty": {"percent": "20"}}` | the stored value plus 20 percent |
| percent down | `{"safety_stock_qty": {"percent": "-20"}}` | the stored value minus 20 percent |
| by group | `{"safety_stock_days": {"purchased": {"set": 10}, "finished": {"set": 5}}}` | assemblies keep their stored value |
| choice | `{"planning_method": {"set": "rop"}}` | purchased items get a reorder point |
| single items | `{"items": [{"item": "D10-P0001", "site": "D10-SITE", "safety_stock_qty": {"percent": "20"}}]}` | only this item at this site has the change |

- The groups are `purchased`, `assembly` and `finished`, as in the stock values. A transferred item has the group of its origin.
- A percent is from -100 to 1000 with at most four decimal places. For `fixed_order_qty`, `max_stock_qty`, `operation_yield_pct` and `component_yield_pct`, the lowest value is -99.9999.
- A percent of a whole quantity gives a whole quantity, rounded up. Other quantities have six decimal places. Days are rounded half up. Zero stays zero.
* Both yields have six decimal places. A percent change gives at least 0.000001 and at most 100. A period has at least one day, but a stored zero stays zero.
* Both settings change only the plan. They need no event.
- A changed quantity of an item with whole units must be whole. If a policy sets a safety stock of 10.5, the policy fails and the message names the items. If the largest order gives no good unit, the policy fails too. An example is a maximum of 1 with a yield of 99.
- The changes act in this order: both yields and forecast, safety stock, period, planning method, order quantity, reorder point and maximum, early days. So the quantities also act on calculated values.
- Early days and periods can need data after the range of the stored items. If this data is wrong, for example after the end of a BOM revision, only this policy fails. If only its extra days need the data, they end early with a warning. The other policies do not change.
- If a changed value breaks a rule of MRP, only this policy fails. The message names at most ten items. The first policy is the base, so its fault ends the run.

**Average demand.** The settings in days use the average daily demand of an item at its site.

```text
average daily demand = need in the simulated days / number of simulated days, warm-up included
```

- The need of an item is the open quantity of its sales with a need date in these days, plus its use as a part. A forecast does not count.
- The use as a part follows the preferred source of each parent, with the stored yields. A transfer passes the need on to its origin.
- Only the common pool counts, because the safety stock and the reorder point belong to it. All policies use the same number.
- A demand is whole for an item with whole units. If all sales and all BOM quantities of another item are whole, its demand is whole too. The component yield does not count here. A quantity calculated from a whole demand goes up to a whole one. 3 days of 4.3 are 13.
- The average does not count that each order rounds up to whole units. A yield below 100 or a fraction in a BOM quantity makes the real need of small orders larger. One unit with a component yield of 98 needs 2 parts, but the average is about 1.02. The run gives a warning with the number of items.

**Order early.** A purchase arrives this number of site working days before its need. It is ordered earlier and lies in stock. The lead time does not change.
If the time is too short, the days shrink, so no need comes later. The choice of the source, the quantity and the late messages stay the same. A refill of the safety stock comes early too.

**Reorder point.** With `planning_method` `rop`, an item has a reorder point and a fixed order quantity. When the stock reaches the point, MRP orders the quantity. Stored values win, and only a missing one is calculated.

```text
reorder point  = average daily demand * (lead time + replan_days) + safety stock
order quantity = average daily demand * the longer of the order period and 2 * replan_days
```

- The lead time has calendar days and includes goods processing. It is the longest one of an order on each of the first seven days of the run.
- The order period is the period of a `poq` item or `combine_days` of an `l4l` item. If it has at most one day, the period is 7 days.
- MRP orders this quantity once in each run. The quantity covers two intervals between MRP runs, so an empty stock comes back to the reorder point.
- The item keeps no maximum stock, because a fixed quantity does not use it.
- The order quantity goes up to the minimum and to the multiple of the source. The lowest calculated quantity of an item with whole units is 1.
- If an item has no demand, its own demand pool or a sale in another pool, it stays with planning by need. `not_possible` gives the number of these items.

**Changed items.** The check, the detail and the command show one row for each policy, condition, setting and group: the items to which the setting can apply, the changed items, and the average before and after. A setting that changes no item gives a warning.

**Single items.** A new run allows up to 200,000 entries in `item_settings.items`. Changes for a group or for all items do not count. For `vary`, count all written entries. Add the first policy’s entry count times the number of new policies. For a test, multiply the selected policy’s entry count by the number of test policies. Include the base, each separate policy and the combined policy if present. Add each requested change once, including updates and work center changes. The request can contain up to 16 MiB. Each entry has the number of an `item` and of a `site`, and the settings of the table with `set` or `percent`, for example `{"item": "D10-P0001", "site": "D10-SITE", "safety_stock_qty": {"set": "10"}}`.

- An entry wins over the group of its item, for each setting alone. The other settings of the item still follow the group.
- One form of the safety stock in an entry replaces the other form of the group.
- `order_period_days` of an entry also wins over `combine_days` of the policy. Otherwise it has no effect on most made items.
- An unknown item, an item without a planning policy and a setting without an effect on the item are a fault of the policy. The message names the item.
- `vary` cannot change the entries.

### Test of changes

A test starts from a policy of a completed run. It has the same seed, trials, events, conditions and data setup. It can also have only one of the conditions.
The selected policy must have results in each of these conditions. A policy of an old run keeps its old rules for schedules, releases and short production.
A test needs at least one change. Count the base, each change and the combined policy for two or more changes against the limit of 1,000 cases across all conditions. Each policy allows 20 work centers with extra hours. The request limit is 16 MiB for both the test and `/test/check`.
Its first policy is the selected policy without a change. One policy follows for each change, and a last policy has all changes together. With one change there is no last policy.

- `settings.test` has the ID of the first run and the changes. A delete of the first run does not delete the test.
- The result of a policy is its value minus the value of the first policy, first in each trial. The mean, the value at 10 percent and the value at 90 percent follow from these differences. The values are the late days, the lines on time, the average stock value and the holding cost.
- The late days are the days of all late lines and of all lines not shipped.
- The holding cost is stock value * percent of one year / 100 * counted days / 365.
- The answer tells whether the first policy has the results of the first run in each trial. If not, somebody changed the data in between.

**Proposals.** Each problem of an item has one proposed change. The present values are those of the selected policy.

| Problem | Proposed change |
| --- | --- |
| Too little stock | safety stock + average daily demand * late days of this item at 90 percent |
| Supply risk | order early by the days late of its late deliveries at 90 percent |
| Too much stock | safety stock - untouched stock, not below 0 |
| Wrong size of the orders | the order period at which the setup cost and the holding cost of half an order are equal, from 1 to 366 days and not above the largest order of the source |
| Unstable plan | twice the order period. A period of 0 counts as 1. |

- Units of an item with whole units go up to a whole number. The order period is rounded half up.
- There is no proposal for an item with a reorder point, for a fixed order quantity, for early orders of an item that nobody buys, for less stock without a safety stock, and if the value does not change. Each of these has its own sentence for the user.
- `GET /api/simulation/{id}/item-check` returns the proposal of each problem. Its `change` is an entry that the start of a test accepts unchanged.
- The present values are the planning policies and sources of the catalog at the time of the read, with the item settings of the selected policy. A change in percent, or in days of demand, gives no present safety stock, so there is no proposal.
- The late days at 90 percent are those of the late lines with days of this item as a late delivery, a late transfer or a late start. Each line counts one time in each trial. The days late are those of the late deliveries only, because the value over all deliveries is 0 for most vendors. Both are rounded up to whole days.
- The average daily demand is the need of the simulated days in the common pool through the preferred sources, in the condition. It is the same as for a safety stock in days.
- An item with too little stock has no proposal for too much stock.
- A run from before migration 0034 does not have these three values, so too little stock and supply risk have no proposal there.

### Choice of the vendor

`vendor_choice` decides which purchase source of an item and site MRP prefers.

| Choice | First source |
| --- | --- |
| `stored` | the lowest stored priority |
| `cheapest` | the lowest price |
| `fastest` | the shortest lead time in this condition |
| `most_reliable` | the lowest (100 - `on_time_pct`) / 100 * (`days_late_low` + `days_late_likely` + `days_late_high`) / 3 |

- The choice orders only the purchase sources of an item and site among themselves. Make and transfer sources keep their place. Sources with equal values keep the stored order.
- A source without a value comes last, because an unknown vendor must not win as a perfect one. If no vendor has values for its reliability, `most_reliable` keeps the stored order, and the run has a warning.
- The change exists only in the memory of the run. It is not in the item settings, and the stored data does not change.
- The choice is a preference. If the first source cannot deliver in time, MRP still takes the source with the earliest date. So `cheapest` can buy from an expensive vendor.
- `cheapest` compares only the prices. It ignores the smallest quantity and the multiple of a source.
- The estimated cost keeps the stored priority. So the stock values of all policies can be compared.
- The choice leaves out a source that is not valid on any day of the plans. Such a source keeps its stored priority.
- The calculated reorder point and order quantity of `planning_method` use the first purchase source after the choice.
- The new order also holds for sources that start or end during the run. For each need, MRP looks only at the sources that are valid on its day. A make source can lie between two purchase sources. If one of these two ends, MRP can prefer the other one to the make source.

### Extra hours of a work center

`extra_hours` lets each station of a work center work longer after its last shift of each day with a shift. The stored shifts never change.

- A shift that starts today and ends tomorrow belongs to today. A day without a shift stays closed.
- The extra time ends at the start of the next shift at the latest. If hours are lost by this, the run has a warning.
- The extra time starts at the end of the shift. A closed time stays closed, also in the extra time. If a closure takes all shifts of a day, the day gets no extra time.
- One function gives the longer intervals. The scheduler, the factory, the hours of MRP and the open hours of the results use it.
- MRP gets the hours of the longest station, and the hours of all stations multiplied by the usable percent. Time after midnight counts on the next date.
- If `plan_capacity` is off, MRP has no hours, and only the other three change.
- A station of two work centers works longer for both, and the run has a warning. If the policy names both, the larger number of hours counts.
- The normal week for the rule `latest_start` gets the extra hours of the middle week: all complete weeks of the run in the order of their extra hours. So a closed week does not change the order of the work.
- A job costs only its working hours at the normal rate. The results have no price of the extra hours.
- The time between two stops counts in open hours. A station with more hours has its stops earlier on the calendar.

### Length of the warm-up

The factory starts with the stock and the open purchases of the database, but without work. The warm-up must be long enough for the first orders to go through all levels.
The longest chain is the number of calendar days from the start date until an order for a sold item gives usable units. The parts come first, then the lead time of the item itself. Each item uses the source that sets its standard cost.

- If `warm_up_days` is omitted, the start reads the item data and uses the longest chain, but at least 120 days. The run stores the number and never changes it.
- With several conditions, the slowest one decides, because all of them have the same days.
- If `warm_up_days` is below the chain or below 120, the run has a warning.
- With generated orders, the chosen items count as sold items.

A run has at most one warning about the warm-up. With a generated stock, the first line that fits decides.
The stock is low if `max_stock_percent` is below 100 or `empty_items_percent` is above 0.
The longest lead time is the one of a single item that the sales need, in the slowest condition.

| Case | Text of the warning |
| --- | --- |
| Low stock, and the warm-up is shorter than the longest lead time | The counted days begin while the low stock has an effect. |
| Low stock, and the warm-up is not shorter | The counted days show almost nothing of the low stock. |
| The warm-up is below the chain or below 120 | The present warning |
| The stock of an item covers more days than the warm-up | The stock can still change the counted days. |

### Check without a start

`wamn-sim check --input FILE` and `POST /api/simulation/check` show the effect of a start. They store nothing, need no lock and also work during a run.
The answer has all faults, all problems of the data, the policies and conditions, the number of replans, the warnings and the expected time.
It cannot find an error that only a later plan has.

The answer also describes the orders, the forecasts and the stock of the run.
The orders have their number, the number of the lines in each part of the run, the first and the last date, and the load of each work center. This load is the need of all sold units and their parts, with one setup for each order period of an item, divided by the normal open hours.
The stock has the number of the items with units, its value and the number of items that the sales need, but that have no unit.

The expected time is the number of replans until the last counted day, multiplied by the time for each replan. This time comes from the last completed run of the same program version. It counts only the replans that this run really calculated. Extra days can add time. The answer names this run and its threads. It has no time without such a run, and another catalog makes the time wrong.

## 3. Start data

The start is local midnight of `start_date` in the planning time zone.
`wamn-sim` reads everything in one `REPEATABLE READ READ ONLY` transaction.
It extracts one planning snapshot for each group of policies with the same planning settings. It also extracts calendars, stations and routes.
The range covers the calculation horizon of the last possible replan, extra days included. The standard costs belong only to the range of the counted replans.

Data that is wrong only for the extra days does not prevent a run. The run then has a warning with the reason, and:

- If MRP refuses the plan of an extra day, the extra days of all policies end before this day. For example, the last source of an item can end before it.
- If the longer range itself is not possible, the run has no extra days. For example, a make source can get a second BOM revision after the counted range.
- If an error appears only when a trial reaches an extra day, the extra days of this trial end before this day. For example, all stations of an operation can close. Section 10 has the rules.

The factory data has the list of items with whole units and the list of items that each site makes. Both are the same for all policies and conditions.

The simulation accepts stock, open purchases, transfers, work orders and sales, firm planned orders, forecasts and the catalog.
If the database has one of these rows, the run does not start. The message gives the number of rows.
Only the rows that the run uses count. `expiring_stock` counts only with live stock, and `setup_matrix` counts always. One warning gives the number of the rows of each type that the run leaves out.
The system setting `max_plan_rows` has no effect here, because a simulation writes no rows of a plan.

| Code | Rows |
| --- | --- |
| `expiring_stock` | Usable stock with an expiration date |
| `setup_matrix` | Setup times that depend on the previous job. The finite scheduler refuses them. |

`wamn-sim` counts these rows before it admits the run. The calculation counts them again in its own transaction, with the same function and the same text.
Other problems need the complete data. They end the admitted run as failed before its first trial.

| Code | Problem |
| --- | --- |
| `undated_purchases` | Open purchases without a receipt date. They never arrive. |
| `open_work_orders`, `open_transfer_orders`, `firm_planned_orders` | Orders that cannot start, with their numbers and reasons |
| `missing_source` | Items that MRP plans, but without a valid source for one of the plans. Demand is not necessary for this problem. The message gives the date of the first such plan and the dates of the nearest sources. |
| `bom_revision` | Make sources without exactly one active BOM revision for the whole range |
| `closed_work_centers` | Work centers without an active station that has open time |
| `cost` | Every other fault of `cost-core`, such as a missing price, rate, standard lot or operation |
| `stock_without_cost` | Items in stock or on order that have no source and so no standard cost |

- One message contains these problems on one line. For each code it names at most ten records and gives the number of the others.
- The check uses the dates of every plan, not only of the first one. A last source must be valid on the date of the last plan or later. Between two sources, each plan must reach the next source with its calculation horizon.
- The scheduler reads the calendars last. So a work center whose stations never open appears only if nothing else is wrong.
- If MRP or the scheduler cannot read other data, the run fails with the error of MRP or of the scheduler. This error appears alone. It names no policy, no trial and no date of a trial.

Some facts look wrong but do not stop the run. For example, the last source of an item can end after the last plan, but within its horizon. The run stores them as warnings.

An open purchase past its receipt date is expected on the start date, as MRP expects it on Day 0. It keeps its old date, so it still covers the need of this date and MRP orders nothing for it. The days of a late event count from the start date. One warning names these purchases with their old dates.

`cost-core` calculates the standard cost once in memory, for every source on the start date.
All policies and trials use it. The run does not read `item_standard_cost`.

### Open orders

The simulation starts with the open orders of the database or of the data set. They become the same records as the orders that the simulation releases itself.

- A work order has only the units that are left: the good units without the built units, and the same part of the units started without the lost units. Its parts are the open needs that MRP calculates.
- An operation without open units is finished. An operation in progress makes its setup again and then only its open units.
- A bypassed or canceled operation needs no work and has no value. As in the finite scheduler, the order goes on without it and without its passive times.
- If a loss leaves only units that an operation finished before the start, this operation needs no setup and no run.
- The parts that the order took for the units that are left and the work on them are in the opening value at standard cost. If the order loses all its units, this value is a loss.
- Goods in transit arrive on the delivery date. Goods past this date arrive on the start date. The value is the standard cost.
- The units of a transfer that did not leave yet are a released transfer with its dispatch date.
- A firm planned order starts as a released order with its saved parts and operations. A released job has no early start limit.
- The simulation does not keep reservations. The reserved units are free. One warning gives the number of the firm planned orders and of the reservations.
- A work order that has all its good units starts no job. A warning names it.

An open work order needs the operations of the make source in route order. Open operations must agree with the BOM on work centers, setup times and run rates. An operation without a setup time and a run rate gets those of the BOM. The order must not have its own scheduling values.

Each input line gives the part, operation, quantity and ratio. A change to the BOM leaves those lines intact. The simulation uses the posted losses and issues of the order. Only a work order from a CSV file takes its parts from the current BOM.

A transfer needs a transfer source of its item. As in MRP, a source counts only if it is valid on the start date. If none is, the first later one counts. The error names each other order with its reason.
The extraction of MRP checks the orders first, so an error of MRP can come before these reasons.

### Generated orders

`wamn-sim` draws the orders before it admits the run, so a setting that the catalog cannot give is a fault of the settings. The calculation draws the same orders again in its own transaction. If MRP refuses the catalog there, the run is admitted and ends as failed with the reason, as with live orders.

- An item can have a generated sale if it has a planning policy, an active make or transfer source with a complete BOM and a valid sales unit. Items that no BOM of the site uses come first.
- The main part has the orders of the settings, on the working days of the site. It starts on the first counted day, or on the first day with a sale if this is later. The parts before and after it repeat the draw with other seeds, so the last plan still sees sales until its horizon. At most 100,000 lines are possible.
- With `load_percent`, the average demand is as large as possible, but no work center has more than this percent of its normal open hours. Setups count with one lot for each order period of an item. Only the busiest work center of all sites reaches the target. A line has at least one unit. With few units for each line, the real share of the top items is lower than `top_items_percent`. The check shows it.
- With a peak, `load_percent` stays the average of the main part. The peak appears one time in the complete run.
- A line belongs to the default demand pool. Its ID comes from its number, its item, its date and its quantity. So the same settings with the same catalog give the same IDs.
- The number of an order is `SIM-{site}-{n}`, and a line adds its own number. An order before the main part has an E before the number.

### Generated stock

The stock takes the place of the open orders that a running factory has.

```text
units = average need of a day * (lead time of the item + a number of days from min_cover_days to max_cover_days)
stock = (units + stored safety stock) * a percent from min_stock_percent to max_stock_percent
```

- The average need contains the need of the parts at all levels, over the preferred source of each item. For generated orders, it comes from the settings and not from the drawn lines. For live orders, it is the average of the open sales that are due in the simulated days.
- The stock covers at most the need of all days with sales. A forecast has no part in it.
- An item with whole units gets a whole number. The rest is the probability of one more unit. So a part with a small need can start without a unit.
- An item that nobody needs gets only its safety stock. Phantoms, items that MRP does not plan and the needs of other demand pools get nothing.
- The stock has no lot and no expiration date. It has the standard cost.
- All cases start with the same stock. A policy, a condition and the seed of the run change nothing in it.

## 4. The loop

For each policy and each trial, the simulation repeats these steps until T.

1. On a replan day at local midnight, build the `PlanningSnapshot` and call `mrp-core`. The factory takes the plan.
2. Release the orders of the window. They are now real.
3. Build the `SchedulingSnapshot` from the state of the factory and call `sched-core`.
4. Run the factory until the next schedule.

A schedule comes every `schedule_days` and counts again from each plan. With 7 and 2 days, the schedules are on days 0, 2, 4 and 6, and the next plan is on day 7.
A day with only a schedule begins with step 3. It has no new order and changes no quantity. Only the scheduled starts and ends change.

Both horizons move forward. If a date has two midnights, the planner runs at the first one.

### Events of the same second

1. Operations and repairs end. Then new stops begin.
2. Goods arrive or leave processing.
3. Late orders get their new promised date.
4. The planner runs, with or without a new plan.
5. Purchases are placed.
6. Transfers leave.
7. Sales ship.
8. Operations start.

Steps 1, 2, 6, 7 and 8 repeat until nothing changes. An operation of zero length and a transfer of zero days need this.
Steps 3, 4 and 5 run once. At T only steps 1, 2 and 7 run.

### When an order becomes real

| Order | Window | Becomes real |
| --- | --- | --- |
| Work order | First scheduled start before the plan date + `release_days` | At the schedule. Later operations may still lack dates. |
| Work order with `release_days` 0 | none | When its first operation is ready and tries to start |
| Transfer | Release date before the next plan | At the plan. It waits at its origin until its scheduled dispatch. |
| Purchase | Release date before the next plan | On the first release date of its group |

- **Whole groups.** If one lot of a group is in the window, all lots of the group become real with it. MRP gives each lot the number of its group. Without this rule, the rest of the group begins at another need, and the next plan moves it.
- Each order keeps its own planned dates. A purchase that goes out early with its group is still promised for its own date.
- If an item has a planning time fence, its window covers at least `replan_days` plus the days of the fence. This does not hold for work orders with `release_days` 0. The first possible release of a new order is the date of the plan plus the fence. Without this rule, the order moves one day with each plan and never starts.
- The new jobs have the order of their due times. For equal due times, the number in the plan decides.
- A transfer without a need at its origin stays planned, because nobody knows its goods.

Before that, the next replan can change or drop the order.
After that, no plan cancels it, moves it or changes its quantity. Only a lost unit makes a real order smaller, see section 6.

Example: two transfers of 10 units for days 10 and 13 take two days, and both belong to one group. Both are ordered on day 8. The first one leaves on day 8 and the second one on day 11.

### The plan stays the same

If all work runs on time and nothing new comes, each new plan has the same orders on the same days. MRP needs some values of its earlier plans for this. The factory remembers them for each real order and gives them back.

| Value | Ends |
| --- | --- |
| Dates and group from the plan that made the order | When the order is closed and its planned dates are over |
| Good units that were ready before their planned date | On this date. For a safety stock refill, after the days that it covers |
| Parts that the order took before its planned release | On this date |
| Hours of each day that MRP booked for a job | Each day until it is over, also for a finished job |

The database does not store these values. A person who releases orders there can get another plan for the rest.
A late lot books no hours before and after its release. Its due time comes from its first need and not from its late receipt.

## 5. Who can use which stock

- The simulation keeps quantities by item, site and demand pool. It keeps cost by item and site.
- The pegs of the current plan assign stock and coming supply to needs.
- A job, a transfer or a sale takes only units that are assigned to it, or units that are assigned to nobody.
- On the same day, all other needs come before the remaining forecast. With fixed links, a forecast keeps its assigned units until the next plan. With shared links, a forecast has no scheduled take.
- If an order loses units, it serves its needs by need date, then priority, then ID. The last needs lose their units first. What they do then is in section 6.
- If supply brings more units than its needs, the rest is free.
- Each replan makes all assignments again. Parts that a job already took stay with the job.
- For the same free units, sales go by need date, priority and key. Stations go by their key and transfers by their scheduled dispatch.

Example: a job has the only unit of part P and waits for part Q until day 2. A sale of P on day 1 is assigned to a receipt on day 3.
The job starts on day 2 and the sale ships on day 3. The sale does not take the unit of the job.

## 6. Running the factory

### Operations

An operation starts when all these conditions are true.

- Its scheduled start is reached.
- Its station is free and open, and the setup fits into the shift. The shift and interruption rules of `sched-core` apply.
- The previous operation ended, and its move, wait and queue times are over.
- Its assigned parts are in stock. With `material_scope` `order`, the first operation waits for all parts of the job and takes them.

If the previous job on the station ended before its scheduled end, the first job in the line can start early.
With shared supply, any early start may use only the stock left after the open needs of other operations, transfers and sales scheduled strictly before its slot. Leave out the job’s own needs.
With `release_days` 0, the simulation releases a job when it starts. Otherwise, it releases a scheduled job only when its first scheduled start falls inside the firm window. In the database a person releases the job. The firm order keeps its limit until then.
If the first job is due and cannot start, the station takes the next job in the line that can start.
An operation without work needs no station.

### Scrap

Each job draws `random_scrap_pct` separately at each operation and for each BOM line. Multiply the arriving units by the fraction lost at that operation and by (1 + draw / 100). Cap the loss at the units available. Only the end of the operation reveals the loss. Post it before calculating later work and parts.
On a line with `variable_consumption`, first multiply the BOM quantity by (1 + the `variable_consumption_pct` draw / 100). This applies to bought and made parts. Compute the extra need by dividing this base need by the component yield fraction and subtracting the base. Multiply only the extra by (1 + the scrap draw / 100), then add the base. A yield of 100 has no loss.
Without events use the planned loss and parts at stored yields. Round a random quantity once at the end. For whole units the fraction is the probability of one more unit.

MRP, posting and scheduling use `mrp_core::open_job`. A finished operation uses its actual loss. For an open operation take the larger of the planned and posted losses, up to the posted loss plus the units still unprocessed. Each next operation uses the balance for work and parts.
MRP counts at most the ordered units and at most the forecast good units, less receipts. Round whole output down. Extra good units become free stock at receipt.
Only real losses can cut claims and orders above the job. Their limit is the smaller of the order and the starts left after real losses, less receipts. A lower forecast affects the next plan only.

* Later operations use the new balance. A smaller loss can increase their work and parts.
- The need of fewer units comes from the BOM quantity and rounds once, as in MRP. It never comes from a need that is rounded already.
- A job without units closes at once. Its other operations never run.

The planned loss is used first.

```text
order quantity = the smaller of the order quantity and (started units - lost units)
```

For example, 106 units start for 100 good ones. After a loss of 6 the order quantity stays 100. After a loss of 8 it is 98.

### Short production

If a real order brings fewer good units than planned, the last needs in its line miss them. The setting `allow_short_production` decides what the orders above do.

- **false:** the orders keep their quantity. They wait for free units or until the missing units are made again.
- **true:** free stock covers the missing units first. If units are still missing, each released order that waits for them runs with the units that its parts allow. Its other needs get smaller, and these parts become free. Its own order quantity falls, so the same rule follows one level higher.

The other rules with true are:

- An order that gets no units ends before its start.
- MRP plans the missing units at its next run, once on each level.
- **Late goods.** A late purchase, transfer or job never makes an order smaller. If an order also waits for such goods, it keeps this need and waits.
- **Transfers.** An ordered transfer follows the same rule until it leaves.
- **Release.** If units are lost below a planned order, its release leaves out the units that come after its planned start because of the loss.
- **Whose units are missing.** At each plan, the factory puts the lost units back in their old place in the line of the units. An order misses a unit because of the loss if two things are true. The unit comes after the need date, and it would come earlier in this line. Each lost unit counts once at each level, for the first of these needs. A sale or a forecast uses its part up without a further effect. If the new units come in time, no order misses the lost ones, and the factory forgets them.
- **The next level.** The plan expects all units of an order late if one of its parts is late. If a released order runs without its late lost parts, its units lose this delay, but they do not come before the need date. If another part is still late, they come earlier only by the days that the last part comes earlier. So the orders above can also run without the lost units. If all units still come together, the order above keeps its quantity.
- **Several lines with one part.** If an order needs one part at several operations, its lines share the units. The order can give units of one line to another one.
- **No release ahead.** With `release_days` 0, the rule looks at each planned lot that starts before the next plan. If only lost units are late for it, the plan makes it real with fewer units.
- **Use of parts.** If the real use of parts is higher than planned, the job starts the whole units that its parts allow. This also holds for an item in kilograms. At a later operation, the other units are scrap. If the parts allow no whole unit, the job waits.
- If the work does not begin, the attempt to start changes nothing.

A sale still ships only as a complete line.

Example: a pump needs a motor, and a motor needs a wire. Each level has a job for 100 units. The motor job loses 2 motors after it took its wires.

| | true | false |
| --- | --- | --- |
| Pump job | Runs with 98 units | Waits for 2 new motors with 100 units |
| Next plan | 2 pumps, 2 motors and 2 wires | 2 motors and 2 wires |

### Goods

- A purchase arrives at the receiving cutoff of its date.
- A transfer arrives at the dispatch time plus the transit days, at the same local time.
- A transfer never leaves before its scheduled dispatch.
- Received goods and finished jobs pass goods processing. The usable time is the time that the scheduler uses for the dependency.

### Sales

A sale ships from the first midnight of its need date on, as soon as the full open quantity is assigned and in stock.
A line with releases has one sale for each release. If the item is a phantom, the sale waits for all its parts.
If the current schedule does not know a sale on its need date, the sale takes only free units. See section 7.

## 7. What the planner knows

| Subject | Planner |
| --- | --- |
| Forecasts | Known from the start of the run |
| Sales | Known from the start of the run. With `sales_known_days` N, known from N days before the need date. |
| Item settings of the policy | The planner applies the changes. The factory and costs keep stored yields. |
| Shipped sale | Stays in the input as a fulfilled quantity, so it still consumes its forecast |
| Running operation | Known end. MRP counts open shift hours of the booked station from the actual start to the snapshot, even outside the slot. It uses the work center only when no station is booked. The scheduler gets the station closed until then. |
| Later operation of a started job | Starts no earlier than the end of the previous one plus move, wait and queue time |
| Parts of a job | Parts already taken are no longer a need. The other parts need their real quantity. |
| Finish of an open job | With `released_work_dates` `planned`, its planned receipt. With `schedule`, the end of its last operation in the last schedule. Until the job has an end, its supply keeps the MRP due date. |
| Hours of an open job | With `planned`, the days that MRP booked. Open hours of days that are over can only delay the finish of a late lot. With `schedule`, the days of the last schedule. |
| Open job or ordered transfer after its planned date | It keeps its date. MRP itself expects it on the day of the plan, so the need gets no second order. The due time of the scheduler does not change. The remaining days of a job come from the real rest of the work. The database knows only the rates of the open operations or the planned interval, so the projected dates can differ. |
| Late planned lot | Its due time is the last receipt date that is in time for its first need. A job keeps this due time, as in a conversion on the database. |
| Ordered transfer | A transfer that awaits its dispatch, with a need at its origin |
| Free units in stock | The schedule counts them for needs that lack units, in the order of the needs. A forecast gets none. |
| Goods in processing | A supply with its usable date |
| Late purchase or transfer | The promised date until this date. From then on the new date. With a tolerance, MRP counts the order from its new arrival minus the tolerance. |
| Repair | Known end, from the moment of the stop |
| Future stop | Unknown. The daily hours of MRP stay complete. |
| Scrap | Known at the end of each operation. MRP and the scheduler then see the units that are left. |
| Part use | Known when the operation is ready with its planned parts |

MRP uses the same rule for an overdue order of the database. See section 4.1 of the MRP document.
Without it, MRP orders the same goods again at each replan.
With `schedule`, the lots that are not released can take other days in each plan, but their quantities stay the same.

### Sales that become known later

- A sale that is not known yet is no demand, consumes no forecast and does not ship. This also holds in the extra days.
- All sales count in the results. A trial also waits for a due line that no plan knows yet.
- With `replan_days` above 1, a sale can be due before a plan knew it. On its need date it takes free units. With shared links, subtract all units the current schedule still takes before the next schedule from usable stock. This covers jobs, transfers and sales. A forecast takes none. With fixed links, the sale must leave all units assigned to other needs, including forecasts. If too few units are free, the sale waits for more stock or the next plan.
- Until the next schedule, the sale has no scheduled time. The schedule gives free units first to the needs that the plan knows.
- The parts of a phantom are unknown without a plan. So a sale of a phantom waits for the next plan.
- A sale that becomes known changes no real order. MRP covers it with free units, with planned orders and with new orders.
- Such a sale is no loss. With short production, it makes no released order smaller, and it uses up no lost unit.
- A line that shipped completely before the start is always known, so it keeps its part of the forecast.

Example: MRP runs each 7 days, and N is 3. The plan of day 0 sees the sales until day 3. A sale on day 5 gets free units on day 5, or it waits for the plan of day 7.

## 8. Random events

The setting `event_variants` has a list of variants for each event. An event without a variant never happens.
One variant counts in every case. If an event has several variants, the run compares them.
Each combination of the variants of all events is then one condition, and each policy runs in each condition. Policies * conditions is at most 1,000.
The name of a condition has the variants that differ, for example "Late purchases: 40 %, 5 to 15 days". A policy is compared only with the first policy in the same condition.

```json
{
  "event_variants": {
    "run_time_pct": [{"low": "0", "high": "5"}],
    "late_purchases": [
      {"percent": "20", "days": {"low": "1", "high": "5"}, "distribution": "long_tail"}
    ],
    "station_stops": [{"mean_open_hours": "200", "repair_hours": {"low": "1", "high": "8"}}]
  }
}
```

All numbers are decimal text, and `low` is at most `high`. Equal numbers are a fixed value.

| Event | Values and limits | Decimal places | Effect |
| --- | --- | --- | --- |
| `setup_time_pct` | percent change, -100 to 1000 | 4 | Changes the setup seconds of an operation, rounded up to a whole second |
| `run_time_pct` | percent change, -99.9999 to 1000 | 4 | Changes the run seconds of an operation, rounded up to a whole second |
| `variable_consumption_pct` | percent change, minus 100 to 1000 | 4 | Change the base quantity of each enabled line |
| `random_scrap_pct` | percent change, minus 100 to 1000 | 4 | Change expected loss at each operation and line |
| `late_purchases`, `late_transfers` | `percent` 0 to 100, `days` 0 to 100000 | 6 | Share of late orders and their calendar days late, at least 1 |
| `station_stops` | `mean_open_hours` 0.000001 to 100000 | 6 | Mean open time from the end of a repair to the next stop, exponential distribution |
| | `repair_hours` 0 to 100000 | 6 | Elapsed hours of the repair |
| `vendor_performance` | `[true]` | | Each purchase uses the reliability of its source or its vendor |
| `vendor_outages` | `mean_days_between` 1 to 100000 | 6 | Mean calendar days from the end of an outage to the next one, exponential distribution |
| | `days` 0 to 100000 | 6 | Calendar days of an outage, at least 1 |

The value 0 means the planned time for `setup_time_pct` and `run_time_pct`.
Zero keeps the expected quantity or loss. Equal ranges on both sides of zero preserve the mean for even and normal draws before any cap. A long tail can change the mean.

The optional key `distribution` of a variant decides which values of its range are common.
It has no effect on the choice of the late orders and on the time between two stops.

| Distribution | Common values |
| --- | --- |
| `normal`, the default | The middle of the range. The ends are three standard deviations away, and no value is outside. |
| `even` | Every value is equally likely. For days late, every whole day of the range. |
| `long_tail` | Values near `low`. The mean is at 19.3 percent of the way to `high`. |

`normal` and `long_tail` round days late half up. With `normal`, the first and the last day of a range are rare.
With `long_tail`, the first days are the most common ones and the last day is rare.

- Open hours of a stop come from the calendar of the station. An idle station stops too.
- A stopped operation continues after the repair, without a new setup.
* In `events.json`, random scrap varies from minus 50 to plus 50 percent of the stored operation loss.
- For an item with whole units, the use is a whole number: the whole part, and one more unit with a probability equal to the fraction. 4.08 motors are 5 with a probability of 8 percent, and else 4.
- The change 0 also draws. A job of 3 units with 0.5 brackets each uses 1 or 2 brackets. Without the event it takes its planned 2.
- If the assigned and free units do not cover the real part use, the job is real. With `allow_short_production` it runs fewer units, see section 6. Without it, the operation takes nothing and waits, and the next MRP orders the missing units.
* A fractional unit of measure uses six decimal places. Each operation and line has its own draw.
- A job without good units is possible. Its cost is a loss, and the next plan covers its needs again.
- Purchases that are open at the start can be late too.

### Vendors

`vendor_performance` is on or off. Then each purchase has the values of its source. If the source has none, the values of its vendor count.
The chance of a late order is 100 - `on_time_pct`. The days late have a triangular distribution with the three values of the vendor, rounded half up to whole days and at least 1.
A purchase without values uses `late_purchases`, or arrives on time without that event.
A purchase from before the start uses the source of its vendor that is valid on the start date, with the lowest stored priority. If no source is valid on this date, the nearest one in the range of the run counts, as for an open work order. A firm planned order uses its own source.

`vendor_outages` gives each vendor times in which nothing arrives from it.

```text
gap n                 = exponential(mean_days_between), rounded half up, at least 1 day
first day of outage n = last day of outage n - 1 + 1 + gap n      (n = 1: start date + gap 1)
last day of outage n  = first day + days - 1
```

- Goods that are due in an outage arrive on its last day plus one. The days late of a purchase come first. Example: an outage goes from March 10 to 16. A purchase that is due on March 12 arrives on March 17. One that is due on March 8 and 3 days late also arrives on March 17.
- An outage does not delay a purchase that arrives after it.
- The planner learns the new date on the promised date, as for each late purchase.
- The outages depend only on the seed, the trial and the number of the vendor. So all policies have the same ones, also for a vendor without a purchase.
- The gap is drawn before the length, so another length keeps the first gap.
- The third real purchase of X at Y has the same luck with each vendor. Only the chance and the days are those of the vendor.

The values of a vendor are inputs. The simulation cannot calculate them from real history, because a purchase line has a promised date but no real receipt date. This is a later step.

### The same events for every policy

Each value comes from a stable hash of the seed, the trial, the event, a business key and a count.
The count is the number of the real order, for example the third real purchase of item X at site Y.
Station stops depend only on the seed, the trial and the station.
A job and a transfer get their count when they become real. With a release ahead, this is the plan and not the start of the work.
Therefore two policies see the same stops, and the third purchase of X is late in both or in neither. Two release windows can give one count to different lots. Two variants of an event use the same position in their range. So only the ranges make two conditions different.
A second attempt uses the same value.
Each operation uses its own draw and the units that reach it. If short production starts fewer units, the number of lost units can differ between two policies.
The generator uses whole numbers only, so each machine gives the same values.

### What work waited for

Each trial keeps when the conditions of each start became true. These records change no decision and no result. They end with the trial. The [late days](#late-days-and-their-reasons) come from them.

| Condition of an operation | Time at which it became true |
| --- | --- |
| Previous operation | Its end with its move and wait time and the queue time of this operation |
| Last missing part | The usable time of the last units that the operation takes |
| Release date | The first time at which a plan allowed the start. For a released work order, this is the plan that released it. |
| Station free and open | The start of the operation |

- The latest condition is the reason. With equal times the order is part, previous operation, station, release date.
- The first three times give the earliest possible start at an empty and open station. If the work began later, the reason is the station. So this wait also contains the time to a planned start. It does not contain a closed night before the earliest possible start.
- For a part, the record has the item and the order that brought it. A transfer and a sale also have their last goods with the order.
- A purchase has its order date, its first promised date and its real arrival. A transfer has the same times. An operation has its end without random events, its end without stops and its real end.
- At the end of the trial, the records tell what each open job, each ordered transfer and each due sale waits for.

Units in stock have no origin. For the records, the units of an item stay in the order in which they became usable. MRP gives the stock to the needs in a fixed order, and in the same order they own the oldest units. An operation waited for the order of its newest units.

Limits of the records:

- Units in stock can belong to another need. A later plan can give them to this one. The record then has the time at which they came, and the rest of the wait counts for the station.
- Without a release ahead, each plan makes new lots. The first lot of an item that can start at once gets the time of the lot that waited longest in the plan before. So with several lots of one item, two of them can exchange their times. The same rule applies to a lot that becomes real because it runs without lost units.

## 9. Values and costs

### Run cost

"Run cost" is the cost in the simulation. The word "actual" is reserved for data from the shop floor.

- Opening stock has the standard cost. A purchase has the price of its source: `item_source.unit_cost`, or `item.unit_cost` if this is empty. A purchase from before the start has the price of the source of its vendor that is valid on the start date. Without such a source it has `item.unit_cost`, or else the estimated cost of the item at the site. A firm planned order names its source and has the price and the vendor of this source.
  `purchase_order_line.unit_price` has no effect. The difference to the estimated cost is in `cause_source_received`.
- Each item and site has a total value and a quantity. A withdrawal takes the average cost. The last units take the whole remaining value.
- A transfer carries its value unchanged.
- A job collects the average cost of its parts and (setup hours + run hours) * the rates of the work center.
- Repair time is not charged to a job. The report shows it as stop hours.
- The good units share the cost of the job. If there are none, the cost is a loss.

Over the whole run, with every value at its carried cost:

```text
opening assets + purchases received + labor + overhead = shipped goods + closing assets + losses
```

Assets are stock, work in progress, goods in transit and goods in processing.
For the units of each item and site, two equations hold.

```text
opening + released from processing - used - shipped - sent = usable stock
received + good units made - released from processing     = goods in processing
```

### Difference between a job and its standard

S = started units, G = good units, Y = planned yield of the used source.
Cu = standard cost of the used source, Cp = standard cost of the preferred source.
The standard values come from the used source.

| Name | Column | Formula |
| --- | --- | --- |
| Lot size | `cause_lot_size` | (setup hours used - S * setup hours / standard lot) * rates |
| Run time | `cause_run_time` | (run hours used - S / run rate) * rates |
| Material | `cause_material` | (parts used - parts planned for S with component loss) * standard cost of the part |
| Scrap | `cause_scrap` | (S * Y - G) * Cu |
| Source | `cause_source` | G * (Cu - Cp) |
| Parts cost | `cause_parts_cost` | sum of parts used * (average cost - standard cost of the part) |

A positive value means more expensive than the standard.

```text
job cost with parts at standard - G * Cp = the first five
run cost of the job             - G * Cp = all six
```

If units are lost before the last operation, the later operations work on fewer units. u(k) is the number of units that reach operation k. It is 0 for an operation that did not run.

```text
saved run   = sum over the operations of (S - u(k)) * run cost of one unit
saved setup = S * setup cost of one unit in a standard lot, for each operation that did not run
saved parts = sum over the parts of (S - units in work at the start of the operation that took the part)
              * planned need of one started unit * standard cost
```

The simulation adds the saved run to the run time, the saved setup to the lot size and the saved parts to the material. It subtracts all three from the scrap.
So the sum of the differences does not change, and an early loss costs less than a late one.

Example: 100 units start. A unit needs parts for 4.00 and two operations of 6 minutes at 80 for one hour. 8 units are lost at the first operation.
The job costs 400 + 800 + 736 = 1,936 for 92 good units. The standard cost is 20. The scrap difference is 96, and the other differences are 0.

- The totals of a trial use only the first five. The parts cost repeats the differences of lower levels, so a total over items counts them twice.
- Units can also come by purchase or transfer from a source that is not the preferred one.
  Their source difference is units * (cost of the source used - Cp).
  The trial shows it alone in `cause_source_received`. It is not part of the five.
- The cost of jobs without good units is already in the job cost and in the five. `loss_value` shows it again for information.

Example. Rates are 80 for one hour. Part P costs 4.00.
A needs 2 P with component yield 98.039216, setup 0.5 h, 20 units per hour, standard lot 10, yield 95. Its standard cost is 17.010526.
A job starts 20 units and gives 18. It uses 41 P, 0.55 h of setup and 1.1 h of run time.

| | Value |
| --- | ---: |
| Lot size | -36.000000 |
| Run time | 8.000000 |
| Material | 0.800000 |
| Scrap | 17.010526 |
| Source | 0.000000 |
| Sum | -10.189474 |
| Job cost with parts at standard | 296.000000 |
| 18 units at standard cost | 306.189474 |

## 10. Results

### What counts

- Sales lines with a need date in the counted days count. For a line with releases, only the releases with a need date in the counted days decide.
- On time: the full quantity shipped by the end of the need date. A shipment exactly at midnight belongs to the day before.
- The lines on time, shipped late and not shipped add up to the due lines. Missed lines are the due lines without the lines on time.
- The days late of a line are those of its latest release. The age of an open line is counted from its need date to the last extra day of the trial.
- `average_days_late_all` = (days late of the lines shipped late + age of the lines not shipped) / number of these lines. It has no value if all lines were on time. `average_days_late` has only the shipped lines, so a policy that ships less can look better with it.
  Example: 2 lines shipped 3 and 5 days late, and 1 line is open for 20 days. The value is 28 / 3 = 9.333333.
- Jobs that end after the warm-up and at T at the latest count. The complete cost of such a job counts, but only its hours in the counted days.
- Purchases and transfers that arrive from the end of the warm-up on and before T count.
- `scrapped_value` is the value of the lost units until their loss: the parts at standard cost and the finished work. It has the losses in the counted days, also of open jobs, and the planned loss counts too.
  This value is only information. The good units carry this cost, or `loss_value` has it for a job without good units. Do not add it to another value.
- `reduced_orders` counts the work orders and transfers whose order quantity fell for the first time in the counted days. The reason is scrap, a lost unit of a part or a use of parts above the plan.
  The planned loss is used first, so it does not reduce an order. Each order counts once.
- Both values are null for a run from before them. They have no value for a day, an item or a site.
- An average of a value is weighted by time. The highest value is taken between two seconds with events.
- Stock, transit and processing are at standard cost. Work in progress is parts at standard cost plus hours * rates.
- An item that any make source uses is an assembly. This includes an item that is also sold. A purchased item stays a purchased item. All others are finished items. A transfer follows the item to its origin.
- Load of a work center = (setup hours + run hours) / open hours. Stop hours are not load.
- `stop_hours` is the elapsed time of the repairs, also at night and at the weekend. `stop_open_hours` is only the part in the open hours of the station. For a work center, setup, run and these hours together are never above the open hours.
  Example: open from Monday to Friday, 06:00 to 22:00. A stop from Friday 20:00 to Monday 08:00 has 60 stop hours and 4 stop hours in open hours.
  `stop_open_hours` is null for a run from before this value.
- Planned run hours of an operation = its units * 3600 / (rate * efficiency factor of the station), in whole seconds. This is the time before the event `run_time_pct` changes it. The units are those with which the operation really worked, also units that became scrap.
- Efficiency = planned run hours / real run hours. Setup is in neither of them. Without the event `run_time_pct` it is exactly 100 percent.

### Extra days

A trial does not stop at T if a due line is still open. The factory works on with the same replans, events and later sales, so its load does not end suddenly.
The trial ends as soon as each due line is shipped. It ends after `max_extra_days` at the latest. A line that is open then counts as not shipped. It shows a real fault or a real overload.

The books of the simulation close at T. Nothing after T can change them.

| Value | Days that it uses |
| --- | --- |
| Lines due | Need date in the counted days |
| Lines on time, missed lines | Counted days and the second T. The first plan after the counted days can give a line its units at T, and T belongs to the day before. |
| Lines late, average and highest days late, also with the open lines | Counted days and extra days |
| Lines not shipped and their age | Until the last extra day of the trial |
| Extra days of the trial | From T to the shipment of the last due line. If a line stays open, all of them, or those before an error |
| Average and highest stock, work in progress, transit and processing | Counted days |
| Setup, run and stop hours, open hours and load of the work centers | Counted days. An operation that runs at T gives only its hours before T. |
| Output, job cost, the five differences, source difference of received units, losses | Jobs and receipts of the counted days. A job that ends after T does not count. |
| Value of the scrapped units, orders with fewer units | Counted days |
| Item costs | The same jobs and receipts |
| Item and work center checks | Waits, orders and late days as of T. A line still open at T counts as open for these checks. |
| Late lines and sums by reason | The path to shipment or the end of the trial, including extra days, for lines due in the counted days. |
| Comparison with the first policy | The days of its values. The average days late with the open lines and the lines not shipped use the extra days. |

A run with more extra days therefore changes no other value. A plan of a counted day is also the same, because each plan covers its own horizon.

- `sim_result.extra_days` has the number for each trial. It is null for a run from before the extra days. Such a run stopped at T.
- The report has the mean and the highest number of extra days for each policy in each condition. It has the same two numbers for the lines that stayed open.
- A run with open lines after the last extra day gets one warning for each such policy and condition.
- An error in the extra days ends them before its day, but only for its trial. The values of the counted days stay. The run has one warning for each such policy and condition, with the number of trials and the first error.
- If no sale and no forecast is due from T to the end of the last horizon, the factory gets no new work in the extra days. Open lines then ship earlier than with later sales, and the run has a warning.

### Values for charts

Each row has one value for each trial, in the order of the trials. The database stores no statistic over trials.
So a reader can calculate a percentile of a day, a week, an item or a customer. A percentile of percentiles is wrong.

- The value of a day is the average over all seconds of the local day at standard cost. The first midnight starts a day.
  Each average of the run is the average of its days, weighted by their length.
- An open late line has a counted release that is due and not shipped at the end of the day. A line counts once.
  The last day has the lines that are still open at T.
- A day of a site has the average stock value of the site and four sums. These are the output and the cost of the completed jobs, their cost difference from the scrap, and the shipped goods at standard cost.
  A job counts completely at its site on the day of its end. An end exactly at midnight belongs to the day before. A shipment has the date of its time, so a shipment at midnight belongs to the new day. The midnight after the last counted day does not count. The costs of all sites and days together are the costs of the run.
- All values of days, sites and items end at T. Only the result of a sales line also uses its shipment in the extra days.
- The result of a shipped line is its days late. Zero means on time. The result of an open line is its days past the need date on the last extra day.
  The line also has the standard cost of one unit. An item without a source at the site has none, and the run then has a warning that names the lines.
- Each run has the stock of every item at every site for every counted day, also of parts without sales and of items without stock. An item without a source at a site cannot have stock there, so it has no row.
- Only usable stock counts, as in MRP. The run leaves out stock with an inactive status, for example in inspection, held or defective. It also leaves out expired lots, lots with an inactive status and stock at a location that is not nettable. `stock_value` has the same rule. Received goods in processing are in `processing_value`.
- The run stores usable units * seconds in all pools for each day. It also counts the seconds without a usable unit. The average units of a day are its units * seconds divided by its seconds.
- A week starts on Monday. The value of a week, of the run or of any other days is the sum of units * seconds of the counted days divided by their seconds. So it has no error from rounded days.
- Each run also has the seconds of every work center for every counted day: open, setup, run, planned run and stops. An operation that crosses midnight gives each day its part of the setup and run time. The planned run time goes to the days in the same proportion as the run time.
- The seconds of all days are those of the run. Only the time inside the counted days counts, also for an operation that starts before them or ends after them.
- A percent of several days or work centers comes from the sums of the seconds and never from an average of percents. Example: a day with 7 of 10 hours and a day with 2 of 5 hours have a load of 9 / 15 = 60 percent, and not of 55 percent.
- A day without open hours has no load, and a day without run hours has no efficiency. Both are unknown and not 0.
- Work centers can share a station. Its stop counts for each of them, but only once in the total of all work centers. Its open hours count for each of them, also in the load of all work centers together. So this load is lower than the use of the shared station.
- The stock values of all items at a site add up to the stock value of the site on each day. Two small differences stay: the ledger rounds each change of a value to ten places, and storage rounds the value of a site to six places.

| Values | Most rows | Most values for all trials | If a run needs more |
| --- | ---: | ---: | --- |
| Days | 50,000 | 400,000 | no days and no sites |
| Days of sites | 25,000 | 300,000 | no sites |
| Sales lines | 100,000 | 4,000,000 | no lines |
| Stock of items and hours of work centers | no limit | 40,000,000 | no start |

For all seven limits, count the smaller of the number of cases and the number of worker threads plus three. Two cases can wait in the queue while one is written. The default thread count is the number of processors. The library function `run` keeps and counts every case.
The complete report and the results of a test of changes allow 500,000 stored trial rows. Above that, the API returns HTTP 422 with `too_many_rows` and the command cannot print the report. The stored rows remain available in pages.

Above the first three limits, the run stores a warning and all other results.
The stock and hours together have (items at sites + work centers) * counted days * cases * trials values. For example, 500 items at one site and 20 work centers with 180 days, 8 policies, 5 threads and 20 trials have 14,976,000 values. Above its limit, the check gives the error `too_many_values` with these numbers. A start without a check fails before its first trial.

### Late days and their reasons

For each late or open sales line of the counted days, the run goes back from the shipment to the first order. An open line starts at the end of the trial. A line with several releases uses the one that decides about it.

| Step | Extra time | Reason | Belongs to |
| --- | --- | --- | --- |
| Purchase | Days after the first promised date | `late_delivery` | item, site and vendor |
| Transfer | Time after the first promised arrival | `late_transfer` | item, site and origin site |
| Wait for a station | The whole wait, also the one for a planned start | `station_wait` | work center |
| Setup and run | Real end minus the end without random events from the same start | `stop` and `slow_work` | work center |
| Goods processing | None | | |

- The way ends at a purchase, at stock from the start of the run, at a transfer that waited for its planned departure and at work that waited for its release.
  The planned departure is the release date of the order. The departure in a schedule can be later, because the schedule waits for late goods. If the goods came on or after the planned departure, the way goes on with them.
- If an order was overdue at the start, its first promised date is before the start. Its extra time counts from this date.
- After a wait for a station, the way goes on with the reason why the work was not ready before.
- Rest = late days - sum of the extra times, but not below 0. If the goods were there and no plan gave them to the sale, this time comes first in the rest. It is `started_too_late` on the sold item.
  Then each lot that MRP moved because of missing hours takes its moved days as `no_free_hours` on the first work center without free hours. What is left is `started_too_late` on the item of the first order.
- A short delay can go over a night or a weekend. So the run also calculates the end of the same way without the extra times. If this gives a smaller rest, the smaller one counts.
  Example: 4 hours of work wait on Friday from 06:00 to 21:00. They end on Monday, and the sale is 3 days late. Without the wait they end on Friday, so all 3 days belong to the station and no day to the first order.
- The extra times share the other late days in proportion. A delivery that is 5 days late for a sale that is 3 days late has 3 days.
- **The booked days of a line are always its late days.** The run counts them in whole millionths of a day, so the sums have no rounding error.
- For open work, the time of the steps that did not start is in the rest.
- Without a release ahead, a lot is a real order only from its start on. If such a lot has its parts at the end of the trial and waits for its station, this wait is a step too. The step has the number of the planned order.

This shows only the last thing that blocked. After its correction another one can appear. Only a new run with the correction is a proof.

`sim_late_reason` has the sum for each reason and place. `sim_late_line` has the steps of each late line in its worst trial. That is the trial with the most late days. With equal days it is one in which the line was not shipped, and then the first one.
If the charts have no single sales lines because of their limit, `sim_late_line` is empty too. The sums stay complete.

### Values of a vendor

Each run has one row for each policy, condition and vendor with a purchase source of the catalog. Purchases from any other vendor are in no row.

| Value | Definition |
| --- | --- |
| Purchases | Purchases placed on a counted day |
| On time | Purchases that arrived on their first receipt date, in percent of all purchases with this date in the counted days. For a purchase from before the start this is the promised date, also if somebody needs the goods earlier. |
| Average days late | Mean calendar days of the late ones. It has no value without a late one. A purchase that did not arrive counts until the first day after the counted days. |
| Value of the purchases | Units received on counted days * price |
| Price above the cheapest vendor | Sum of units * (price - lowest price of a source of this item and site that is valid on the first receipt date). The own source always counts, so the value is never negative. |
| Stock value | Average stock value of the bought items at estimated cost. If the run ordered an item from several vendors, they share it by the ordered units. Without an order, the first source of the policy has it. |
| Sold items | Sold items that contain, at any level, an item whose first source in this policy is this vendor. One number for the case. |

Example: 100 units cost 10.50 for each, and the lowest valid price is 9.80. The price difference is 70.
The stock of an item at a site that gets it by transfer belongs to no vendor.
The late days that a vendor caused are in `sim_late_reason`. The holding cost of this stock is a later step.

### Items and work centers to check

`GET /api/simulation/{id}/item-check` shows one policy in one condition. The run stores only numbers that nobody can calculate later. The money, the percents and the problems come from them at each read.
A sale without an estimated cost still counts in the shipment results. Its item has no row in the check at that site.
Only a site with a make source as its first source makes the item. A site that gets a made item by transfer has no setup, so it has no problem with the size of its orders.

| Value of an item at a site | Definition |
| --- | --- |
| Holding cost | Average stock value * `holding_cost_pct` / 100 * counted days / 365 |
| Untouched stock | The lowest stock of the counted days in each trial, then the value at 10 percent of the trials |
| Waiting days | Dates on which an operation, a transfer or a sale waited for the item. Each date counts once. Of several missing parts, the last one counts. |
| Orders | Purchases, work orders and transfers that became real on a counted day |
| Late deliveries | Purchases and transfers with a first promised date on a counted day that came later. They delayed a sale if they have late days of it. |
| Plan change | For each plan after the first one: the units with a receipt in the next 28 days that changed since the plan before, divided by the units of that plan. A real order counts with the date and the units of its plan, so an order that becomes real is no change. Only days that the plan before shows count: the days of its display horizon, or with `sales_known_days` the days up to its last receipt of the item. |

`holding_cost_pct` is a system setting with the default 20, a placeholder of the owner. A run can replace it. It changes no decision.
Example: a stock value of 10,000 for 90 days at 20 percent costs 493.150685.

| Problem | Rule |
| --- | --- |
| `too_little_stock` | The item caused late days as `started_too_late` or as a late delivery |
| `supply_risk` | At least 25 percent of its late deliveries delayed a sale |
| `too_much_stock` | The untouched stock has a value above 0 |
| `lot_size` | A site makes the item, and the setup cost of a lot and the holding cost of half a lot until the next lot differ by more than a factor of 4 |
| `unstable_plan` | The plan change is above 50 percent |
| `not_enough_data` | Fewer than 10 orders over all trials. Then only `too_much_stock` is possible. |

The limits are in `sim-core/src/problems.rs`, and `GET /api/simulation/setting` returns them. The list starts with the most late days, then the highest value of the untouched stock.
Do not compare the plan change of policies with different `replan_days`.

`GET /api/simulation/{id}/center-check` shows each work center by calendar week: load, open hours, stop hours in open hours and waiting hours, as mean and at 90 percent of the trials.

- Waiting hours: open hours in which released work with all parts and a finished previous operation waited while its station was busy or stopped. Each waiting operation counts, so the sum can be above the open hours. A wait for a planned start at an idle station does not count. With `release_days` 0, a planned work order that is ready and never starts counts too.
- Hours held: the part of the waiting hours in which another job was on the station. The other part is a stop.
- Gap hours: open hours of the stations without work and without a stop. A station of two work centers gives them to both.
- Late days behind: for each late or open sales line, the way back follows the job that was last on the station during a wait, and then what this job waited for. Each work center at which the way waits behind another job gets the late days of the line once, in the week of the need date.
  A line counts at several work centers, so nobody can add these values.
- A work center is a bottleneck if it caused late days and ready work waited for it. A high load alone is no bottleneck.
- The answer of a run from before these values has `recorded` false, and so has the answer of a failed policy in its condition. The missing values are not zero.

### Metrics

A metric is one value that a chart can show, for example the stock value or the missed lines. One registry in `wamn-sim` has all of them.
Each metric has its dimensions, for example policy, trial, week and item. For each group, the reader first calculates one value for each trial. Then it calculates the statistics over these values.
A station of two work centers stops only once. So stop hours of several work centers, also those in open hours, have no sum, and a request must separate them.
The costs of completed jobs are sums over the days, so a day without a completed job has zero. The stock value and these costs also have the dimension site.
The load, the efficiency and the setup, run, planned run and stop hours have the dimensions day, week, month and work center. Without the work center in the request, they are those of all work centers together. Free hours, waiting hours and stops during open hours have these dimensions with daily station details. A run from before `sim_center_daily` has only the load and the setup, run and stop hours of the complete run. A request by day is then an error with this reason.
The quantity and the value of the stock of an item have the dimensions day, week, month, item and site. The original read requires one item or separate rows by item. A run from before `sim_item_daily` has them only for some items and by week. A request by day is then an error with this reason.
In the original pooled reads, the costs of the supplied units of an item come from `sim_item_cost`, for all items and for the whole run. This table has only sums over all trials, so these metrics have only the mean. They leave out the difference of the parts, because it repeats those of lower levels. The differences of all items together are those of the jobs and of the received goods.
Only by policy and trial, a value comes from `sim_result`, so it is equal to the report. With another dimension it comes from the tables for charts.
Vendor measures support policy, condition, trial and vendor. Daily purchases also support day, week and month. Vendor stock and sold items stay undated. Percent and averages come from the sums of the purchases. Two vendors can share a sold item, so a request for the sold items must name one vendor or separate the rows by vendor. A run from before `sim_vendor_result` does not have these metrics.
For sales lines, day, week and month follow the need date. Other dated values use the local calendar of the run.
An extended read allows one to seven dimensions in `by`. The original list keeps its limit of three.
A week starts on Monday. A month starts on its first day. Use that date for `month`, `month_from` and `month_to`. Both limits are inclusive. Another day gives `invalid_period`.
Apply all date filters before grouping. Grouping by week and month gives their intersection. Only daily facts or dated events can give months. Never split a weekly total. A request for a month from weekly data gives `not_recorded`.
Keep partial periods on ordinary reads. On extended date members, `partial` is true if the run or the filters leave out a calendar day of the period.
Add events, hours and costs. Count a distinct member once per group. Weight stock and overdue balances by elapsed seconds, including clock changes. Divide component sums for ratios and averages.
A request that the stored values cannot answer is an error that names the possible choices.
With several conditions, a request must choose one of them or separate the rows by them.
Each answer lists the selected policies and conditions without results. They have no rows. A missing row of a count means zero only for the others.

Three original metrics use the value of a sales line. This value is the quantity of the line times the estimated cost of one unit. The estimated cost comes from the start of the run and is equal in all policies.

| Metric | Value of one trial |
|---|---|
| Value on time | Value of the lines on time / value of all due lines * 100 |
| Late value days | Sum of the value times the days late. A line that did not ship has the days until the end of the last extra day, so its part is a minimum. |
| Value not shipped | Value of the lines that did not ship |

Example: three lines have the values 100, 100 and 800. Only the last one is late, by 5 days. The value on time is 20 percent, and the late value days are 4,000.
A line without an estimated cost is not in these values, and the answer has the number of such lines. If no line of a group has an estimated cost, the value is unknown and not zero.

#### Units from stored results

The list with `units=true` gives the default first and the rules of each unit. A run limits the list to the dimensions it can answer.
The read and the distribution accept `unit`. One unit can apply to several measures. A list follows the order of the measures.
The original list and reads keep their original fields. An extended answer gives the unit key, text, display digits, percent flag and aggregation.
For each trial, filter and group first. Divide the sums and round only the final value to six decimal places. A zero divisor gives null.
A difference of percentages has percentage points.
A class with no matching line has a zero share if that side has a positive base.
For old weekly item shares without an item filter, use the stock value of all factory or site days in the period.
For undated stop shares, recover the whole seconds of each recorded duration before addition.
An explicit default keeps the row limits of the same original request.

| Measure | Units and facts of one trial |
|---|---|
| `lines_due`, `lines_on_time`, `lines_late`, `lines_not_shipped`, `missed_lines` | Count lines or distinct orders in `sim_line_result`, sum quantity or value, or give each as a percent of all due in that group. A class uses all due classes as its base. An order counts once per group. Exclude missing estimates on both sides of a value share. |
| `open_late_lines` | Use `lines`, `quantity`, `value`, `orders` or each with `_pct`. Count distinct lines and orders with an open due release at day end. Sum the quantity and estimated value of open due releases. Use only counted need dates. Weight by elapsed seconds. For shares divide by all amounts due through each day with the same weights. Keep earlier due releases when filtering dates. In a distribution of `lines_pct`, each counted period has one vote. Without factory days, the default unit uses recorded releases. The factory can still use `sim_daily` and first due dates from `sim_line_result`. |
| `shipped_goods` | Use `value`, `quantity` or distinct `lines` by shipment date. Include shipments of warm-up sales. Count midnight in the new day. Round each site and day subtotal to six places before adding them. Use `sim_site_daily.shipped_value` for existing totals. Both release measures support customer, item, site, order, line, day, week and month. |
| Sales delays | Use average, highest or total days. Count only shipped late lines for `average_days_late`. Include open ages for `average_days_late_all`. Include zeros for `days_past_need`. |
| Usable stock | Divide unit seconds from `sim_item_daily` by elapsed seconds counted once per day. For value, multiply by each estimate first. For `stock_pct`, keep sites and filters in the base and drop item grouping. For finished, assembly and purchased shares use the daily values over total stock value. |
| `items_without_stock` | Divide empty seconds by all selected item and site seconds for `empty_pct`. For `items`, count each item with empty time once across sites. Old weekly rows cover only some items. |
| Work in progress, transit and processing | For `inventory_pct`, divide value seconds by those of usable stock plus work in progress, transit and processing. |
| `open_hours`, setup, production, planned run and stops | Sum seconds from `sim_center_daily` and divide by 3,600. For `open_pct`, divide by open seconds instead. Factory stops count a shared station once. Load hours add setup and production. Lost hours subtract planned production from actual production. |
| `free_hours`, `waiting_hours`, `stop_open_hours` | Sum seconds from `sim_center_detail`. Use `hours`, `open_pct` or `cost`. Divide waiting seconds by open station seconds for `average_queue`. Count each simultaneous wait. On older runs use complete weeks from `sim_center_week`. |
| `vendor_orders`, `vendor_purchase_value`, `vendor_price_difference` | Use the issue date for orders and arrival date for money. Use the cheapest valid source on the first promised date. |
| `vendor_deliveries`, `vendor_late`, vendor performance | Use the first promised receipt date. For `vendor_average_days_late`, `highest_days` takes the largest positive delay or null. Count a missing shipment until the first day after close. Keep `sim_vendor_result` for existing undated measures. Late deliveries are deliveries due less those on time. Give both outcomes as counts or percentages. Sum late days or divide by the late count. Divide the price difference by purchase value less the difference for `cheapest_pct`. |
| `late_reasons` | Sum positive booked millionths per trial and divide by 1,000,000 for `days`. For `days_pct`, divide by all booked days before the reason filter or grouping and multiply by 100. Count distinct affected sales lines for `lines`. Use the first counted need date, including open lines. Group by sales dimensions and `reason`. |
| `item_orders` | Count `orders` when they become real. Sum original units for `quantity`. Divide the sum by the count for `average_size`. Check saved base units before adding quantities. Use the start of each operation for `setup_hours` and `setup_cost`. Divide setup seconds by 3,600. For cost, multiply first by the operation rate. |
| `reduced_orders` | Count `orders` once on the first reduction. A midnight end belongs to the previous day, except at the start of the run. A reduction cannot precede placement. The share needs both recordings in one completed case. When counting policies or conditions, use zero for a missing order sum in a selected group. For `orders_pct`, divide by distinct eligible work orders and transfers open on any selected day and multiply by 100. Include opening and warm-up orders. Exclude purchases. A zero divisor gives null. Both order measures support item, site, item type, order type and all calendar periods. |
| Job costs, differences, losses and scrap | Divide by estimated good output for `estimate_pct`. Use `sim_result` for totals and `sim_site_daily` for dated output, job cost, difference and scrap difference. Use `sim_site_cost_day` for lot size, run time, material, source and zero output losses on completion. Use the operation end for scrapped value, even on an open job. Round each daily amount once per site. |
| `plan_changes` | Compare receipts by pool and date on the new plan date. Use the next 28 days visible to the previous plan and include real orders. Sum absolute differences for `quantity`. Keep the saved base unit even on days with no receipts or changes. For `planned_pct`, multiply by 100 and divide by the previous quantity. Group by item, site, item type and calendar periods. |
| `item_supply_standard_cost`, `item_supply_cost`, `item_supply_cost_difference` | For trial reads, multiply each supplied quantity by its estimate. Supply cost adds the five differences to this value. Use `value`, `estimate_pct` or `per_unit` on each measure. The first also has `quantity`. The second has `actual_value` and `actual_per_unit` at carried cost. Keep costs of jobs with zero output. Add amounts before division. A zero divisor gives null. Check base units for quantities and unit prices. Use the plan change dimensions and `order_type`. Only selected trials supply the groups when counting policies or conditions. New trial statistics have a limit of 500,000 rows before pagination. |
| `cause_source_received` | Sum the source differences of purchases and transfers by arrival date and site. For `estimate_pct`, divide by their estimated value and multiply by 100. Keep the original undated value from `sim_result`. |

For `stock_value`, combine any of `item`, `site` and `item_type` in `by`, or leave out all three.
Choose `quantity`, `value`, `stock_pct` or `days_of_supply`. For example, use `metric=stock_value&unit=days_of_supply&by=site,item_type&item_type=assembly`.
The other types are `finished` and `purchased`. The filter `base_unit` takes a saved unit ID.
Days of supply divides average stock by daily demand from all pools. Zero demand gives null.
When a group mixes base units, both amounts use estimated costs.
Each row gives `coverage_basis` by measure. It is `quantity` for one base unit and `value` for mixed units.
Only an answer that uses value throughout has the label Days of supply at estimated cost.
For stock totals, add the unit seconds before dividing by elapsed seconds.

For a quantity, all items in a group must have the same saved base unit ID. This includes sales lines and both sides of a quantity share.
A distribution uses one unit across its axis. Different IDs give `mixed_units`. Missing IDs across items give `unknown_base_unit`.
Extended answers give `base_unit` when known or `base_units` by measure when units differ.
An older run can still show a single item with an unknown unit. The service never checks the current catalog for historical units.

Use `cost` for hours and `lost_cost` for the cost of actual run time less standard run time.
Each center uses its saved labor and overhead rate. Extra shifts add open time at the same rate.
Check the unit list for unavailable recordings and the cases they affect.

Use the condition total of positive requirements at each item and site. Divide by all input days including warm-up.
An absent demand row means zero only when the run saved demand. Use the selected days for average stock.
For each cost, multiply seconds by the rate of that center, sum the products and divide by 3,600.
For open stops across centers, replace repeated station time with the saved time counted once.
For a copied run, record the inputs of the new run. Never copy recording keys from a previous run.

Two statistics exist only for the total of a policy in a condition:

- **Range of the mean:** mean -/+ t * s / square root of n. n is the number of trials with a value, s is the standard deviation with n - 1, and t is the value of the t distribution for 97.5 percent and n - 1. Below 5 trials there is no range. With a base, it uses the differences of the trials. The range says how exact the mean is, and not where a single trial lies.
- **Distance to the best policy:** the amount of the difference between the mean of the policy and the best mean of the selected policies in the same condition. The largest distance over the conditions says how much a policy can lose. It does not use single trials, because the best value of each trial contains luck. If a policy has no mean in one condition, its largest distance is unknown.
  For the days late, the distance counts a trial with all lines on time as 0 days. This is also the rule for a difference to a base. So a policy that is always on time is the best one.

Example: 10 trials have the mean -6 and s = 4. t is 2.262, so the range is from -8.861 to -3.139.

A request can name a base: another policy, another condition or both. Each row then also has the values of the base with the same day, item or other dimension, the difference and the difference in percent.

- Difference = shown value minus base value. In each trial, both sides have the same random events.
- **In each trial:** first the difference of each trial, then the statistics of these differences. This is the default. It answers how much better a policy is in the same situation.
- **Of the statistics:** first the statistics of both sides, then their difference. It answers how far apart two curves of a chart are.
- Percent uses the amount of the base without its sign. For differences in each trial, the sum uses the sum of the base in the same trials, and all other statistics of a row use its mean. Without this rule, a trial with a base close to zero decides the percent value.
- If only one side has a group, a count and the costs of completed jobs are zero on the other side. All other values have no difference.
- If all due lines of a trial shipped on time, the trial has no average of the days late. In a difference it counts as 0 days, because otherwise the best trials disappear.
- If no line shipped late and a line did not ship, nobody knows the days late. The trial then has no difference, because 0 days make the worst trial look like the best one. The days past the need date also contain the open lines, so use them for this comparison.
- If the base has no results, the rows keep their values and have no difference. The answer names the base.
- Before sorting ordinary metric pages without a base, the service counts the selected source values in each table. The limits are 400,000 for days, 300,000 for site days, 4,000,000 for sales lines and 40,000,000 for vendors, work centers without dates, item costs and old weekly stock. Count each selected trial, except that pooled item costs already combine all trials. Daily item and work center pages keep the row limit below.
- For `distance_to_best`, check the base unit across policies in each condition. A filtered late class with no matches gives zero percent for a positive base.
- For `load_pct` in `open_pct`, use setup plus production time over open time with or without dates. A complete purchase recording with no vendors gives zero factory deliveries even without dates.
- Use the recorded weeks of an item for either stock value name. Never split those weeks into days or months.
- In distributions, give each day one vote for overdue percentages. Keep partial periods for distinct lines by late reason. Hidden trials affect automatic limits only. Count order and supply groups from selected trials.
- Monthly sales counts keep trials with zero matches. An empty month counts each selected late class with zero lines. Distinct order counts keep incomplete weeks and months.
- The limit of 4,000,000 sales line values includes calendar groups filled with zeros. Count each trial separately. Automatic limits also count hidden cases.
- Automatic distribution classes use the same source limits and allow 40,000,000 daily item or work center values. Count all successful cases and trials, including hidden ones. Fixed classes and limits supplied by the caller need no such count. Above a source limit the error is `too_many_rows`. A smaller page still needs the same calculation.
- An answer with a base has at most 500,000 rows on all pages, because the service keeps all of them in memory.
  The same limit applies to new groupings and to daily values of items and work centers. The service counts these rows before it reads them. A larger request gets the error `too_many_rows`.
- The original pooled costs of the supplied units have only a difference of the statistics. Select a unit to compare trials.

Example with 5 trials. Shown: 410, 420, 430, 440, 450. Base: 430, 410, 420, 420, 440. The means differ by 6 in both types. The value at 10 percent is -20 for the differences in each trial, and 0 for the difference of the two values.

### Distribution of a metric

A distribution answers how often a value is high or low, for example on how many days the stock value was above a limit.

- First, each counted unit has one value in each trial. Each unit with trial data can count any of its dimensions. The pooled costs of supplied units have no distribution.
- A work center can pair with a day, week or month. Count a trial alone. Keep trial and all counted dimensions out of `by`. Use at most six dimensions in `by`, seven in all and 500 groups.
- Count policies within one condition and conditions within one policy. Add counts at the same trial number. Skip failed cases and list them in `failed`. A counted dimension cannot be a fixed base.
- A counted period must fit inside the period of the group. A week and a month can cross each other. Neither can count the other.
- Include periods without events for flows. A count of sales lines by line keeps both zero and one.
- For `lines_late` by line, a late shipment gives one. An on-time shipment or an unshipped line gives zero.
- Then each trial has the percent of its units in each class. The statistics over the trials come last. The units of all trials are never put together, because the trials are the independent results.
- For an average over time, a day, week or month counts with its elapsed seconds. All other units count one time.
- For sums, omit incomplete counted weeks and months. Report their numbers in `left_out_weeks` and, on extended reads, `left_out_months`.
- With a filter for classes of days late, an item with due lines counts as a unit with 0 if none of its lines is in the classes. So the number of units does not depend on the results.
- A class contains its lower limit and not its upper limit. A number can also have its own class, and the next class starts above it.
- The service chooses the limits from the values at 1 and 99 percent of all policies, conditions and trials. For trials, it uses the lowest and the highest value. The step is 1, 2 or 5 times a power of ten. It is the smallest step with at most the requested number of classes. Values outside get an open class.
- If a value is 0 and none is below 0, 0 has its own class, and the rule for the step uses only the other values.
- Sales lines by days late always have the classes of the report. The last class has the lines that did not ship.
- With a base, the reader compares the percent of each class in each trial. The other form first takes the difference of each unit to the same unit of the base, and then the classes of these differences. A difference of 0 always has its own class.

Example: the values at 1 and 99 percent are 412,000 and 588,000, and at most 12 classes are possible. A step of 10,000 needs 18 classes, and a step of 20,000 needs 10. So the limits go from 400,000 to 600,000.

### Report

- With several trials, each value has the mean and the values at 10, 50 and 90 percent. The value at p percent is number ceil(p * n / 100) of n sorted values.
- A trial without a value does not count. For example, a trial without late lines has no average of the days late.
- Each policy is compared with the first one, trial by trial. The report counts the trials that are better, equal and worse.
  More lines on time are better. For missed lines, lines not shipped, average days late with the open lines, average stock value and setup hours, less is better.
- The report also has the size of these differences. A difference is the value of the policy minus the value of the first policy in the same trial. The report gives their mean and their values at 10 and 90 percent.
  A trial with all lines on time counts as 0 days late.
  Example: 90, 88, 91, 85 and 90 lines on time against 86, 88, 87, 86 and 85. The differences are 4, 0, 4, -1 and 5. Their mean is 2.4, and the values at 10 and 90 percent are -1 and 5.
- With one trial the report has only the values.

Example: 95 lines on time and 5 late is better than 90 on time and 10 not shipped. The missed lines are 5 and 10.

### Tables

Write shared keys just before the first case commits. Progress and cancellation can then pass the inserts.
Reserve shared stop rows only for weeks with duplicate stops. Weekly checks start at the first instant of Monday. Daily details use the first instant of each date.
For each order recording, reserve half the memory for events across trials and half for case rows. Drop the event list if it exceeds its share.
Daily center, purchase, order and plan counts, durations and quantities cannot be negative. The maximum delay is null without late deliveries.

| Table | Rows |
| --- | --- |
| `sim_run` | One for each run: settings, state, counters, last sign of life, request to cancel, error message, warnings, checksums of the start data, speed |
| `sim_case` | One for each policy and condition: status, error message and the numbers of changed items |
| `sim_case_recording` | Complete recording keys in `recorded_metrics` per case. The shared keys are in `sim_run.recorded_metric_facts`. |
| `sim_item_fact` | Item type and base unit ID, code and symbol per item and site. A sale can lack a type. |
| `sim_center_fact` | Hourly rate per work center |
| `sim_item_demand` | Positive demand over the input days per condition, item and site |
| `sim_sales_release` | One row per case, line and `release_number` for a counted need or a counted shipment. Store `need_date`, `quantity` and two arrays in trial order. `shipment_days` gives offsets from the first counted day or null outside counted time. `overdue_until_days` gives exclusive ends. A sale open at close keeps the offset after the last counted day through all extra days. |
| `sim_center_detail` | One row per case and work center. Use the day and trial order of `sim_center_daily` for `gap_s`, `waiting_s`, `stop_open_s` and `stop_open_once_s`. The last array assigns a shared stop to the first center. Allow 40,000,000 entries and 1,280 MiB for `center_details`. Keep every counted day even if the factory day chart exceeds its limit. Count only the array slice read for a date range. |
| `sim_purchase_day` | One row per active case, vendor and day. Save `orders`, `deliveries`, `on_time`, `late_days`, `highest_late_days`, `purchase_value` and `price_difference` in trial order. Allow 4,000,000 entries and 2,048 MiB for `purchase_days`. Check the separate limit of 40,000,000 vendor and trial pairs before loading vendors. A complete recording with no vendors gives zero orders in each factory period. |
| `sim_site_cost_day` | One row per case, site and day. Save `reason_lot_size`, `reason_run_time`, `reason_material`, `reason_source` and `loss_value` for `job_reasons`. Save `scrapped_value` for `scrap_days`. Missing recordings have null elements or no rows. A factory without costed items keeps both recording keys and has no rows. Each allows 300,000 entries. Allow 32 MiB for job reasons and 8 MiB for scrap. |
| `sim_line_reason` | The case key `line_reasons` covers positive `late_days_millionths` by line, reason and trial. Combine repeated reasons across steps. All booked days have a reason. Use the sales owner from `sim_line_result`. The read limit is 4,000,000 joined rows. |
| `sim_plan_change` | The key `plan_changes` covers each item and site. Save `first_day`, `changed_qty` and `planned_qty`. Store all trials of each day in turn. Allow 52,000,000 entries and 1,664 MiB. Read up to 40,000,000 entries. |
| `sim_item_supply_day` | The key `item_supplies` covers active dates by item, site, order type and trial. Save `quantity`, `standard_cost`, `cost_difference` and `actual_value` without rounding. A job ending at midnight closes the previous day. A purchase or transfer arriving at midnight belongs to the new day. Allow 8,000,000 entries and 2,048 MiB. Divide the case allowance equally among trials. Read up to 8,000,000 entries. |
| `sim_item_order_day` | The case key `item_orders` covers one row per active item, site, date and order type. Types are `make`, `buy` and `transfer`. Save `orders`, `order_qty`, `setup_s`, `setup_cost` and `reduced_orders` in trial order. The read limit is 8,000,000 trial values. |
| `sim_order_period` | The independent case key `order_periods` covers one row per trial and eligible order. Dates are inclusive. End eligibility at job completion, transfer dispatch, cancellation or the last counted day. Count each interval once in each selected period it touches. The read limit is 8,000,000 intervals. |
| `sim_sales_release_owner` | Order, customer, item, site and optional standard cost for a release line without a `sim_line_result`. The case key `sales_releases` covers both tables. Allow 4,000,000 release and trial pairs and 256 MiB across active cases. Read up to 4,000,000 pairs. |
| `sim_shared_stop` | Adjusted open stop seconds by trial for each case, center and week where a station would count twice |
| `sim_result` | One for each policy, condition and trial |
| `sim_item_cost` | One for each policy, condition, item and site over all trials: units, standard cost, run cost for one unit and the six differences |
| `sim_daily` | One for each policy, condition and counted day: length of the day, average values and open late lines. Each value is an array of the trials |
| `sim_site_daily` | One for each policy, condition, site and counted day: average stock value, costs of the completed jobs and shipped value as arrays of the trials |
| `sim_line_result` | One for each policy, condition and counted sales line: standard cost of one unit, arrays of the days late and of the days past the need date of an open line |
| `sim_item_daily` | One for each policy, condition, item and site: first counted day, seconds of each day, standard cost of one unit, and units * seconds and seconds without a unit as arrays. The arrays have all trials of the first day, then those of the second day |
| `sim_center_daily` | One for each policy, condition and work center: first counted day, open seconds of each day, and arrays of all days and trials as in `sim_item_daily` with the seconds of setup, run, planned run and stops |
| `sim_late_reason` | One for each policy, condition, reason and place: late days, late lines and trials, as sums over all trials |
| `sim_item_check` | One for each policy, condition, item and site with stock, an order or a wait: the values of [the items to check](#items-and-work-centers-to-check) |
| `sim_center_week` | One for each policy, condition, work center and week: seconds of waiting, open stops, hours held and gaps, and the late days behind, as arrays of the trials |
| `sim_late_line` | One for each policy, condition and sales line that was late or open in a trial: worst trial, late days, time of the shipment, steps and rest |
| `sim_vendor_result` | One for each policy, condition and vendor: sold items, and arrays of the trials with the purchases, the deliveries, those on time, the sum of the days late, the value, the price difference and the stock value |
| `sim_item_stock` | Only for runs from before `sim_item_daily`: average units of some items for each week |

The run cost of an item is its total cost, including the jobs without good units, divided by its good, bought and transferred units.
Storage rounds each value half-up to six places. The sum of rounded values can differ in the last place.
A condition is one entry of the world outside of a policy, for example a slower supplier. Each row of the result tables has the number of its condition. A run without conditions and without several variants of an event has one condition, with the number 1 and the name `stored data`.
All result tables are empty until the run is completed. Then nobody can change their rows or the row of the run. The delete of the run also deletes them.
`sim_line_result` has the IDs of the sales line, the order and the customer without a foreign key. So a planner can delete sales data after the run.
It also has the numbers of the order and of the line at the start of the run. The metrics show the present number of an order in the database. For a deleted or a generated order they show the stored number, because no other table has it.
A failed case has a row only in `sim_case`.
A completed run without rows in `sim_case` is older than this table. It has one condition with the stored data, and all its cases are completed.

`sim_run.settings` has the complete settings. `conditions` has the entries of the user. The start adds these fields, and a new start does not accept them:

- `condition_matrix` has every combination of the conditions with the event variants. Each entry has its name, the number of its condition and the number of each variant. The conditions of the results have the order of this list.
- `generated_from` has what the user wrote before `vary` made more entries. It is null without `vary`.
- `timezone`, `counted_from` and `end_date` are results of the start.
- `start_from_default` has the paths of the settings of the start that the user left out and whose default follows another setting, for example `generated_orders.min_days`.
- `data_sets` is an empty list until data sets are built.

`sim_run.start_data` has one checksum for each of five parts of the data: `catalog`, `stock`, `purchases`, `sales` and `open_orders`. An older run has no `open_orders`. Two runs with equal checksums started with the same data. Any change of a row counts, also of a name.
If the run made its orders or its stock, these rows count in place of those of the database. With generated orders, the reservations do not count either.
`sim_run.calculation_started_at` is the time after the read of the start data. `sim_run.seconds_per_replan` is the time from there to the end of the calculation, divided by the replans that the run made. Time when all workers wait for storage and the time to finish writing after the calculation do not count. A run in progress has its speed until now. A failed or canceled run has none. `sim_run.open_replans` is the number of plans that a run in progress probably still makes.

## 11. One run in the database

- One simulation runs in a database at a time. Its database session holds the advisory lock `WAMN-SIM` from the start to the end.
  A second start gets an error with the ID of the running run. The API answers HTTP 409.
- The same session writes the counters and the time about every two seconds, also during a case write. If this fails, the run stops.
- The limit of `replans_total` is 200,800,000 schedules, including the warm-up and all extra days of every trial. The fault gives both the total and the limit.
- The number of extra days is not known before the end of a trial. So `replans_total` has the schedules of all extra days, and it never changes. A schedule counts with and without a new plan.
  If a trial ends earlier, `replans_done` also gets the replans that this trial did not need.
  The quotient of both never falls, and it reaches 1 only with the last trial. It jumps at the end of a trial. An estimate of the remaining time from this quotient is too high until the first trials end.
- A cancel also works in the extra days.
- The first trial of a case reserves its result rows. The last trial sends the case to a separate database session. At most two finished cases wait in the queue. If it is full, the threads wait.
- The session writes each case in one transaction and frees its rows. The run stays `running`. The final transaction adds the warnings in case order and sets the state to `completed`. Only then can readers see the results.
- Failure or cancel removes every stored case and its results. After a stop, the next start or cancel does the same.
- If the program stops, the run stays `running` without its lock. The next start marks it as `failed`. Each start of the API service does the same.
- If only the session ends, the program marks the run as `failed` itself. The API service writes the reason of each background run with an error to its log.
- A run cannot continue after a stop.
- Anybody can cancel a running run, also from another process. The request is the time `sim_run.cancel_requested_at`.
  The session of the run reads it with each sign of life. Then each thread stops before its next plan, and the run ends as `canceled` without results and without an error message. Its counters stay.
  The lock stays until the last thread stops, so two runs never calculate at the same time. A run that still reads its start data gives up its queries at once and waits only for the calculation in work. The signs of life go on until the end.
- A cancel and the end of a run lock the same row, so exactly one of them wins. A stored request always wins against later results or a later failure. A cancel can pass a case write. The run waits for at most that write before cleanup. If the final transaction already completed the run, cancel returns HTTP 409.
- If no session holds the lock, the cancel ends the run at once. The next start also marks a lost run with a request as `canceled` and not as `failed`.
- A delete removes up to 100 completed, failed or canceled runs with all their results in one transaction, or none of them. It refuses a run with the state `running`, also one with a dead program. Cancel such a run first.
- The run stores the warnings as soon as it has read its start data. Until then `sim_run.warnings` is null. The command prints them, the API service writes them to its log and the detail of the API shows them.
- The first line of `sim_run.error_message` is complete. A line break in a name becomes a space. If the program records backtraces, they follow in the next lines. The API shows only the first line.
- The message has business numbers in place of the IDs of items, sites, calendars and other catalog records. A record that somebody deleted during the run keeps its ID. Warnings can contain IDs.
- A program error while the run reads its start data or calculates also ends the run as failed with its text.
- If a trial fails, its policy has no results in this condition. The later trials of the pair stop, and the other pairs go on. The message belongs to the first failed trial. It names the trial and the date of its last plan. On a day without a plan, it names the schedule.
- The first policy is the base of the comparison. If it fails in any condition, the run fails. Its message also names the policy.
- A program error after a failed trial of the same pair does not count. So the result is the same with every number of threads.
- The replans that a failed pair does not make count as done. They do not count in the time for each replan.
- The calculation runs on its own threads, so the API service answers other requests during a run.

The command `wamn-sim run --input FILE` waits for the end and prints the report. `wamn-sim show RUN_ID` prints it again.
Ctrl-C during `run` cancels the run. After a cancel, also from another process, `run` returns the exit code 3.
`wamn-sim cancel RUN_ID` and `wamn-sim delete RUN_ID...` follow the rules above.
`POST /api/simulation/run` answers with HTTP 202 before the calculation and works in the background. With generated orders the answer takes some seconds, because the service draws them first.

## 12. Limits

- No sale changes or disappears during the run. With `sales_known_days`, all sales have the same notice.
- A condition changes all rows of the catalog in the same way. It cannot change one vendor or one item.
- One person works at each station. There are no other limits on people.
- No freight cost and no limit on trucks.
- No partial shipments.
- One lost unit makes each level smaller once. MRP can then give units of a later order to the new small orders, because their need is earlier. So a later order can wait for two units with all its units.
- If the new units come in time, but a later order for this item is late for its own reason, the rule of the release cannot always tell the two apart. It then leaves out at most the number of the lost units, once.
- If units are missing, MRP can order again for an early need, because an open order comes much later than a new one. The open units then stay in stock. This also happens without a loss. The rule of MRP for needs that hours moved does not act here, because each order of the simulation has the values of its plan.
- If a unit needs 0.02 kilograms of its part on several levels, a very small rest can need less than 0.0000005 kilograms. MRP refuses such a need, and the run ends with an error.
- If a replacement loses units before the next plan, the next order above waits for them with all its units.
- With `release_days` 0, a loss makes one level smaller at each plan. The next level follows at the next plan.
- If a transfer leaves as the parts of a phantom, its need after a loss can be one part too high until the next plan.
- If the parts of a running job are not enough, the units without parts are scrap at once. Their value has only the operations that are finished.
* Four motors with a component yield of 98 need five whole motors without events.
- A vendor has one price for an item and site. There are no price breaks and no prices by date, except with several sources.
- One currency.
- The start data of section 3 is not supported.
- The scheduler must be finite, forward and with material checks.
- MRP advises to move a purchase that arrives early to its need. The simulation ignores this advice.
- A reorder point lot has one fixed quantity in each plan. After a large sale, several plans are necessary to fill the stock again. A stored quantity that covers only the days until the next plan never fills it.
- If a plan knows all sales from the start, a comparison helps planning by need and not the reorder point. The run has a warning.
- An open purchase from before the start also costs `item.unit_cost`.
- MRP does not know future stops. It plans with complete daily hours.
- MRP waits for each late order. It does not check whether a new purchase can arrive earlier.
- The hours of a late lot are not visible for other lots. MRP can plan new work for days on which late work still waits.
- The due time of a late planned lot can change after the release of other late lots. MRP can then give the lot another need. This changes only the order of late work.
- With `schedule_days` below `replan_days`, the schedule of the simulation knows running work and the present dates of the supplies. The scheduler of the database does not.
- With `release_days` 0, the lots of a group become real one after the other. The plan of the others can change then.
- The calculated reorder point and the safety stock in days use the average of all sales of the simulated days, also of sales that no plan knows yet.
- With fixed links, a sale between plans cannot take units assigned to a forecast.
- Unfinished work at T has no labor for its running operation yet.
- In the extra days, sales that a user enters later are missing. The order book of a real factory is thinner far in the future, so its open lines can ship earlier than in reality.
- A warm-up that is shorter than the longest chain of lead times gives results that depend on the start.

## 13. Decisions

The order of the owner did not settle these points.

### Time and planning

1. Transfers arrive at the dispatch time plus the transit days, as in the scheduler. The text of the order named the receiving cutoff.
2. An open job and an ordered transfer keep a receipt date in the past. MRP counts it as a receipt on the day of the plan. See section 7.
3. Goods in processing stay a supply. Otherwise MRP orders them again.
4. The planner and sales use the first of two midnights.
5. Jobs, purchases and transfers share one sequence of numbers, so ties follow the order of creation.
6. A sales line without a date gets the start date as its need date.
7. An error of a planner in the counted days fails its policy in this condition, not the other ones. See section 11. Decision 50 has the rule for the extra days.

### Factory

8. Only the first operation in the line of a station can use an early end. If the first one is due and cannot start, others can start.
9. If random time makes work longer than every shift, the work pauses at the end of the shift. Without this rule, the work never starts.
   If the open time of the calendar is too short, the rest of the work ends after the calendar. The operation starts anyway.
10. A late transfer keeps its local arrival time. If the destination is closed on that date, the goods arrive at the start of the next working day.
11. A late purchase arrives at the cutoff of its new date, also on a closed day.
12. An order of zero transit days or zero lead time shows its real date at once, because its promised date is already over.
13. If a delay goes past the calendars of the run, the goods arrive after the run and its extra days. This is not an error.

### Events

14. The generator uses whole numbers instead of floating point.
15. Days late are rounded after the draw. A range from 0 has a higher mean than its middle, because a late order is at least one day late.
16. A higher percent of late orders keeps all orders that were late with a lower percent.
17. A number with too many decimal places is an error and is not rounded. A percent change has four, so that its factor is exact.

### Costs and results

18. The run cost of an item includes its jobs without good units. Otherwise the six differences do not explain it.
19. Transferred units have a source difference and a parts cost.
20. The material difference uses the planned quantity without rounding, so a run without events can show a small value. For an item with whole units it can be larger: a job of 4 pumps plans 5 motors in place of 4.08.
    In the same way, the good units of an order round down, and this appears in the scrap difference. The balances of quantities and costs do not change.
21. The start date decides the preferred source and all standard costs. If no source is valid on this date, the first later one decides.
22. A station of two work centers gives its open and stop hours to both, and counts once in the stop hours of the trial.
23. The columns are named `cause_*`. Texts for users say "difference" or "reason".

### Settings and storage

24. A forecast scenario without a forecast is an error, except `baseline`.
25. The rows that prevent a start are counted before the admission. The calculation repeats the check in its own transaction.
26. The seed ends at 9007199254740991, because a web page reads a larger JSON number wrongly.
27. A start tries to get the lock for a quarter of a second, because another session can hold it for a moment.
28. An item that somebody deletes during a run makes the final write fail. The run is then failed.

### Start data and calculation

29. A part of an open job keeps the need date of the plan that made the job. A new schedule never moves it, as after a conversion.
30. Work that fits no shift until the end of the calendars is an error of the planner. The message names the order and the operation.
31. The calendars cover the last horizon, also that of the last schedule. After the last possible extra day they also cover the longest transit time, seven days for each day of goods processing and 366 days, but at most 3660 days.
32. The start data has one text for each problem. A source without a single BOM revision is also a fault of `cost-core`, but only the text with the known revisions appears.
33. The warnings have their own column. They are not settings, and a new start must accept the stored settings.
34. An item without a valid source for one plan of the counted days ends the run before the first trial, even without demand. MRP refuses such a plan, so the run cannot complete.
35. A source has no business number. Messages name its item, its site and its vendor, BOM or origin site.

### Cancel and delete

36. The status `canceled` appears after the stop of the last thread, not at the request. This also applies to the calculations of the start data. Until then the run holds its lock and its memory, and `sim_run.heartbeat_at` changes.
37. A failure after a request does not appear. The run is `canceled` without a message.
38. The command returns one exit code for a cancel by Ctrl-C and by another process. A second Ctrl-C ends the command at once with the code 130, and the next start marks the run as `canceled`. After the end of the run, the first Ctrl-C does this, for example during the read of the results. The stored results stay.
39. A delete names all unknown runs before it looks for running ones. An ID that appears several times counts once.

### Values for charts

40. The value of a day is an average and not the value at a fixed time. Only then do the days agree with the averages of the run.
41. Each run records the values for charts. There is no setting to turn this off.
42. A run above a limit loses a chart and not its result.
43. The run ends at the first midnight after the last counted day, also if the clock shows midnight twice on that date. The run starts at the first instant of its start date. A skipped date has zero seconds.
44. A read of metrics needs a completed run. An empty chart looks like a result.
45. A stored request to cancel cannot disappear or change, because it decides the end of the run.

### Extra days

46. The start of a run gives all policies the same extra days, also if only one policy cannot plan a day. Otherwise the policies have different chances to ship a line.
47. The start of a run calculates the horizons of the counted days and of the first and the last extra day. The planner calculates the others only in a trial that uses them. If a source ends in the extra days, the start adds its last day and the day after it. A source that starts in the extra days can be wrong. Only then the start calculates all days, to find the first plan with this source.
48. The goods have no value in the extra days, because no value of the report needs it. So an item without a standard cost for these days is not a fault.
49. A shipment exactly at T needs no extra day.
50. An error in the extra days ends only this trial, because its counted values are complete. Another trial or policy can have more extra days, so the run has a warning. The missed lines of the comparison do not change, because a line that ships after T is late.
    A cancel and a program error still end the run.
51. A run with `max_extra_days` 0 has no warning about open lines, because the user asked for a stop at T.
52. The end date of a run in the settings and in the API stays the first date after the counted days.

### Storage of conditions

53. The checksums do not contain the system settings, because the settings of the run already have those that it uses. They also leave out tables that must be empty for a start and tables with results.
54. The checksum of the catalog also contains statuses, types and names. A new name then looks like other data, but no change stays hidden.
55. The API estimates the rest of the calculation as `sim_run.open_replans` * `sim_run.seconds_per_replan`. The speed counts only the plans that the run really made. Each open trial counts with the plans of its own policy until the last counted day. The ended trials of the same policy and condition add their average number of plans in the extra days. Without such a trial, the estimate has no extra days. An open trial counts with at least one plan, so the value is never 0 before all trials ended. The API gives no number after a request to cancel and without a sign of life in the last minute. It also gives none until as many trials ended as the run has threads. If the run has fewer trials than threads, all of them must end.
56. A problem that only the changed data of a case has fails this case and not the run.

### Failure, warm-up and estimate

57. A fault of the changed data of the first policy ends the run before any trial. It comes before all other failures.
58. The trials of a failed pair also count as done, so that a completed run shows its total.
59. A failed trial has no effect on this average, because it did not make all of its plans.
60. All items with an open sale count for the chain, on any date. Otherwise the length of the run decides about the warm-up, and the warm-up about the length.
61. If MRP refuses the item data, an omitted warm-up is 120 days. The run or the check then gives the complete list of problems.
62. The check gives every other error of the data as one entry with the code `start_data`.
63. If the first third of the simulated days has no sale, the check gives a warning.
64. `GET /api/simulation/setting` has the field `available`. It is true for each setting now. A later setting can be false until a start accepts it.
65. If MRP refuses the plan of an extra day only for the changed data of a case, the case does not fail. The extra days of its trials end there, as in decision 50.
66. The chain of lead times leaves out a source that starts after the range of the counted plans. So the extra days do not change its length.

### Release

67. The window counts from `replan_days` and not from the date of the next plan. So the number of extra days changes no release in the counted days.
68. A purchase from before the start keeps its first receipt date. If it comes late, it still covers the need of this date. This is also true if the date is over at the start and the purchase arrives on the start date.
69. If fewer good units come from a job than the needs expect, the schedule already leaves out the missing units while the goods are in processing.

### Item settings

70. The early days of a purchase act after the choice of the source and after the netting. So they change no quantity and no other order. With capacity on, a later plan finds the same purchases again.
71. An open sale on any date in another pool keeps an item with planning by need. Otherwise nobody orders for this sale.
72. If one BOM revision makes items of several groups, all these groups need the same component yield. Otherwise the policy fails with a message.
73. An item with several values counts with their mean in the averages, for example with several BOM lines or forecast rows. The component yield is in percent there.
74. Whether a demand is whole is one fact for the item at all its sites.
75. An isolated part below a phantom that is not isolated counts for the pool of the made item. MRP uses the common pool there. Only the settings in days see this difference.
76. A calculated order quantity covers at least two intervals between MRP runs, and one day is no order period. The order named the order period alone. With a quantity for only one interval, the orders equal the use and an empty stock stays empty.
77. The start searches for the last date whose data has no fault. A policy that needs a later date fails, or it loses its extra days. A fault of the first policy ends the run.
78. If a setting has an effect in one policy but not in another one, the warning names the policy. Otherwise the warning has no name.

### Lost units

79. Count an order once if its actual losses reduce the ordered quantity.
80. If the parts of a job allow no unit at its start, the job waits and is not canceled. The order wanted a cancel. A job for one pump with 1 kg of grease and a real use of 1.03 kg shows the reason. Each new job gets 1 kg again, so nobody ever makes the pump.
81. The rule of the release starts only with a lost unit, and it uses each one up once at each level. So a late purchase or transfer never makes an order smaller, and no order gets smaller again on each day.
82. With `release_days` 0, the rule of the release acts at the plan and not at the start. The scheduler places a lot only after its last part comes, so a lot without two motors has no start on its planned day.
83. At the moment of the loss, a released order gets smaller. It does not matter whether the new units can come in time. Only the rule of the release asks for the time.
84. The component yield applies to made and bought parts. The policy changes only planning values.
85. A canceled order gives its booked hours back. A job that lost all its units after work keeps them, as each finished job.
86. A job that starts with fewer units starts a whole number, also of an item in kilograms. In millionths, 100 kg with too few parts became 97.087379 kg, then 2.827787, 0.082363 and so on. Each of these orders needs a setup and a purchase.
87. If nothing is left of a part, the order ends, also if its need for one millionth rounds to 0.

### Conditions and sales that become known later

88. After each plan, an unknown sale that is due before the next one becomes a need without a supply. It has the last place in the order of the needs. So the loop needs no own rule for it.
89. A line that shipped in part follows the rule of its open units. While it is unknown, its shipped units consume no forecast either.
90. The scheduler knows only whole seconds. It multiplies the stored whole seconds and rounds up. If the stored setup time has a fraction of a second, the result can be some seconds longer than with a changed catalog. The difference is less than the factor plus one. So it is at most 1 second up to +100 percent and at most 10 seconds at +1000 percent.
91. `setup_time` also changes the setup part of the lead time that MRP calculates from the rates of a route. The fixed lead time of a made item stays.
92. A percent of 0 gives no warning, because the user knows that it changes nothing.
93. The warnings do not name the condition. The variants of an event can make several conditions from one entry.
94. A sale of 5 kg stays a whole number of kilograms after a change of the sales quantity. The order says that a whole quantity stays whole. So the unit type decides only for quantities with a fraction, and an item with whole units has none.

### Generated orders and stock

95. The stock takes the place of the open orders, so the first sale is on the start date with generated stock. With another stock, the first sale is due after the warm-up, because the run cannot know what this stock covers.
96. The orders and the stock have their own seeds and never read `seed`. So another seed gives the same factory with other events.
97. The items, the quantities and the stock come from one average demand. The stock does not read the drawn lines, so another date of an order changes no stock.
98. If a site has fewer items than the settings ask for, the run has a warning. The number of a preset means as many items as possible, so it gives no warning.
99. With `load_percent`, a policy with a capacity limit below the real load of the busiest work center gives a warning, because MRP then plans with fewer hours than the orders need.
100. The generated orders have no date before the start. So the rule for a start without sales in the first third gives no warning for them.
101. The numbers of the check about the stock use the same rounding as the opening value of the run.
102. The load of the check is an estimate. A policy that combines the needs of more days has fewer setups, so the load of the run can be lower.
103. Fewer sales lines than items limit the items and give no fault. The settings keep the written number, so a copy with more orders sells more items again.


### Factory examples

Use the gear of M2 and M3. The press receives 200 units. For the cover tests the bench receives 190 and the cover yield is 95.

| Case | Expected |
| --- | --- |
| S1. M2 without random scrap | press loses 10, bench loses 19, good 171 |
| S2. Press, 200 started, range minus 40 to +40 | loses 6 to 14, average 10 |
| S3. Press, 200 started, range 0 to +80 | loses 10 to 18, average 14 |
| S4. Yield 100, any range | loses nothing |
| S5. Covers of M3, range minus 40 to +40 | uses 196 to 204, average 200 |
| S6. Covers of M3, variable consumption +10, no random scrap | 209 / 0.95 = 220 |
| S7. Like S6, with a scrap draw of +40 | 209 + 11 x 1.4 = 224.4, so 224 or 225 |

The child starts 10 for an order of 8. The press yield is 100 and the bench yield is 80. A released parent needs one child per unit. There is no free stock. Short production is on and no plan runs between operations. In r even a parent past its first operation loses nothing.

| Case | Press loss | Parent after press | Bench loss | Child delivers | Parent makes |
| --- | --- | --- | --- | --- | --- |
| r | 1 | 8 | 1 | 8 | 8 |
| s | 1 | 8 | 2 | 7 | 7 |
| t | 3 | 7 | 0 | 7 | 7 |
