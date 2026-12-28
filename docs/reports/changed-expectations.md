# Shared supply in the scheduler

This table covers part 3 of the shared supply order. It compares the tests with
`a837708` and separates changes made before this part began at `1938487`.

| Test | Before | After | Rule |
| --- | --- | --- | --- |
| `goods_in_processing_stay_a_supply_until_they_are_usable` | The operation has a fixed ready time of 09:00 on day 4. | The pool has a receipt of four units at 09:00 on day 4. | R1 and R4. The units become usable at the same instant. A soft link cannot fix the start of an operation. |
| `the_list_has_every_field_of_the_types_and_no_other_one` | 15 policy fields on main, 18 at the start of part 3 | 19 | Part 3 adds the policy setting `supply_links`. |
| `the_settings_list_has_every_setting_and_the_present_defaults` | 15 policy fields on main, 18 at the start of part 3 | 19 | Part 3 requires the setting in the API with default `shared`. |
| `stored_settings_have_every_value_that_the_run_uses` | Neither policy includes `supply_links`. | Both policies store `supply_links` as `shared`. | Part 3 sets the default for new simulation policies to `shared`. |
| `one_call_runs_and_stores_a_complete_simulation` | The base policy omits `supply_links`. | It stores `shared`. | Part 3 sets this default for new simulation policies. |
| `example_sales_and_holders_survive_the_database` | Shared sale at noon in 6035742 | Shared sale at 10:00 | Scheduling summary and review 18. A sale uses the production finish without goods processing. |
| `test_01_late_production_moves_the_transfer_and_the_receiving_job` | Shared dispatch reports `predecessor_delayed` in 6035742 | Shared dispatch reports `material_delayed` | Review 16. A shared material wait gives this reason. |
| `a_later_pick_can_move_a_trip_back_inside_the_horizon` | No fit with the last purchase. | Dispatch on day 2. | Review N3 waits for the earlier maker. |

Part 3 changes one input assertion, two counts and two stored settings documents. The first review changes two shared cases added in 6035742. The second changes one transfer case.
No quantities changed. No tests were deleted. Earlier changes to the dates of released work
belong to the scheduled work change.

Tests that check a specific MRP assignment now select `fixed` under R3.
They keep their expected values.

| Test or fixture | What it checks |
| --- | --- |
| `extract_material` fixtures `Job`, `stocked_input`, `kit_schedule`, `early_schedule`, `only_growth_blocks_an_empty_phantom` and `converted_input_blocks_only_when_a_base_unit_balance_remains` | The links, lots, dates and warnings of a selected MRP run. |
| `swapping_firm_ids_keeps_each_assembly_and_its_component_on_schedule` | Two fixed edges survive the change of IDs. |
| `row_24_open_orders_give_the_same_rows_as_the_database` | The original edge count applies to fixed links. Shared schedules compare operation and transfer needs by item quantity and time. |
| `test_15_random_plants_follow_every_rule` | The SQL check derives every trip from MRP links. |
| `test_01_late_production_moves_the_transfer_and_the_receiving_job` | The fixed edge sets the lead time. A new shared case checks the same dispatch and arrival and both operations. |
| `example_sales_and_holders_survive_the_database` | The original sale times and saved hours use fixed links. The shared case also counts the finish at ten. |
| `each_table_has_pages_filters_groups_and_a_file` | The original totals use the production finish of the fixed link. The sale test above checks the shared finish. |
| `the_path_of_a_sale_without_a_date_ends_at_the_missing_part` | Fixed links keep the predecessor in the path. The new shared case reports the missing item at the consumer under R4 and placement rule 5. |

## Shared sales and order scope

Days start at zero. Times in the scheduler tests are seconds.

| Test | Before | After | Rule and evidence |
| --- | --- | --- | --- |
| `zero_work_cannot_feed_itself` → `replay_counts_simultaneous_output` | Reject | Accept | Count arrivals before uses at one instant. One unit arrives and one leaves. |
| `zero_work_cycle_requires_stock` → `replay_counts_a_later_maker_in_the_same_second` | Reject without opening stock | Accept balanced exchange, reject a one-unit shortage | Both makers finish in the second of use. Count arrivals first. |
| `the_shipped_value_of_a_day_has_the_shipments_with_its_date` | Subtract 12 from the line sum | Exclude that subtraction | Approved chart correction. Seed 7 sale 52 was due and shipped at the Jan 17 cutoff, outside both sums. |
| `a_known_sale_ships_on_its_date_and_not_before` | Day 8 for every policy | Days 8, 8, 10, 9, unshipped | Sales ship at scheduled times. With 9 P available and 4 due, the first schedule after notice is on day 10, day 9 or outside the 12 days for the last three policies. |
| `a_new_sale_between_two_plans_takes_only_free_units` | Shared days (6, 5) with 6 incoming, (open, 5) with 5 | (6, open) in both | Sales ship at scheduled times. Day 0 sees only the 12-unit sale. Stock 10 plus either day 6 receipt covers it. The 4-unit sale becomes known on day 2 and has no schedule before day 14. |
| `a_job_that_needs_fewer_parts_gives_the_others_back` | Start and shipment on day 0 at 00:00 and 02:00 | Both on day 2 at the same hours | The scheduled sale takes 2 of 10 shared P at 0. The job waits for 2 P on day 2. Actual use of 8 P and 8 Q is known only on the floor. |
| `a_loss_reaches_a_planned_lot_through_real_orders` | (3,3), (3,9), (4,9) day 24, (7,7) day 28 | Day 25 and day 29 respectively, 07:50:24 | Approved one-day changes. House lots tie on type and due time. Name 2 precedes 98. After cancellations the 98s run at the next schedule. Daily plans unchanged. |
| `row_13_nothing_changes_with_the_rule_latest_start` | No late sale | D daily, sale 7 at +10 hours | Schedule planned transfers. Jobs 135 and 136 use the bench on Feb 20. Job 122 finishes the last 4 of 20 pumps Feb 23 at 10:00. Without planned transfers in the schedule it finishes Feb 20 at 10:00. |
| `the_check_agrees_with_a_plain_count_of_all_orders` | No changes with release 7 | D changes Feb 14, 17 and 18 | Schedule planned transfers. With the old transfer exclusion, all three dates have zero changes. The independent count agrees on every day. |
| `a_notice_changes_no_released_order_in_the_cases_a_to_d` | No changes with unrestricted notice | D has 6, 28 and 12 planned date changes on Feb 14, 17 and 18 | Schedule planned transfers. The same run excluding planned transfers has zero changes. The first three 4-pump lots move two days earlier. Both notice settings match the same 46 changes. |
| `zero_window_and_open_hours` | 3,600 s | 7,200 s | Approved firm-window value. At 07:00 on day 1 the stored operation has two units at one per hour. |
| `runs_with_all_events_keep_their_digest` | 621 completions, 1,450 withdrawals, 343 shipments, 13354622422359193069 | 618, 1,447, 306, 15249941958596655696 | Sales ship at scheduled times. Shared jobs book all parts at the first operation under order scope. |
| `runs_without_a_loss_keep_their_digest` | 1,306 starts, 576 completions, 8,322 lots, 874 lines, 5194023163034909493 | 1,317, 582, 8,471, 874, 6192251299858794535 | Planned transfers are scheduled and sales take stock at scheduled times. Under order scope the first operation takes all shared parts. |

### Not changed

These three tests fail. The order of December 28 demands the new behavior in its points 1 and 2.
The list of rules for new expected values does not name it. The owner decides.

| Test | Expected | Now | Evidence |
| --- | --- | --- | --- |
| `order_starts_before_another_job_uses_stock` | Second job starts at 3 | Starts at 5 | Order scope books the only unit at 0. The next unit arrives at 5. |
| `order_scope_expiry` | Starts at 5, then no start | Starts at 5 and 6 | The unit is booked at 5, its last usable second. Step 2 takes nothing. |
| `no_schedule_sees_a_sale_that_is_not_known` | Equal schedules on days 0 to 6 | Seed 0 differs on day 2 | The sale is due on day 6 with a notice of five days. It is known from day 1. |
