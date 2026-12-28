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
