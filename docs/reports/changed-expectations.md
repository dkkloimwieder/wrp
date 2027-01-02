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
| `zero_window_and_open_hours` | 3,600 s | 7,200 s | Approved firm-window value. At 07:00 on day 1 the stored operation has two units at one per hour. |
| `order_starts_before_another_job_uses_stock` | Second job starts at 3 | Starts at 5 | Order scope books the only unit at 0. The next unit arrives at 5. |
| `no_schedule_sees_a_sale_that_is_not_known` | Due day 6, compare days 0–6 | Due day 11, compare days 0–5 | With five days of notice the sales become known on day 6. Keep more than 100 schedules with work. |

## Data and values after the one priority list

The owner ordered these changes on December 28, 2026. A supply is due before the job that needs it.
The first six tests keep their old expected values with corrected data.

| Test | Change |
| --- | --- |
| `zero_work_releases_urgent_successor_before_next_pick` | Z is due at 3, not at 20. |
| `zero_chain_releases_urgent_successor_before_the_next_pick` | Z is due at 6, not at 20. The critical ratio puts work without duration last, so A runs 3 to 7 and B 7 to 9. The case with A due at 14 is deleted. |
| `finite_transfer_releases_urgent_work_before_the_next_pick` | The transfer is due on day 4 at 00:00. |
| `ready_transfer_takes_stock_before_blocked_transfer` | Transfer b is due on day 11. |
| `shared_random_plants` | The transfer "wait" is due on day 4. |
| `row_27_work_and_a_transfer_across_two_plans_count_once` | The run uses the priority rule latest_start. |
| `work_without_time_goes_first` → `work_without_time_has_the_same_rank_rule` | B1, A1 → A1, B1. Work without duration has a place in the one priority list. |
| `row_30_the_units_of_each_order_balance_with_short_production` | More than 5 canceled jobs → at least 5. |

## Sales between schedules and jobs with a missing part

These changes supersede the earlier sales results above.

| Step | Test | Old result | New result and rule |
| --- | --- | --- | --- |
| 17 | `a_known_sale_ships_on_its_date_and_not_before` | Days 8, 8, 10, 9, unshipped | Day 8 for all five policies. A sale outside the current schedule can use free stock on its due date. |
| 17 | `a_new_sale_between_two_plans_takes_only_free_units` | Shared (6, open) with either receipt | With 6 incoming both ship on day 6. With 5 the second stays open. The first sale keeps its units. |
| 20 | `an_incomplete_schedule_leaves_the_lot_planned` → `an_incomplete_schedule_starts_the_first_operation` | No job | The first step runs from hour 0 to hour 4. The second waits for a slot. |
| 20 | `row_25_without_events_every_operation_follows_its_schedule` | A job had to wait for a complete schedule. | Check every scheduled operation against actual work, even if later steps have no slot. |
| 20 | `a_job_whose_station_never_opens_again_is_an_error` | Planned order for January 9 | The first step starts, so the error names the work order for January 6. |
| 16 | `row_12_horizon_refill_precedes_later_receipts_and_expiry` → `row_12_horizon_refill_ignores_expiry_after_the_horizon` | Lots of 24 and 8 | Only 24. The stock expires on day 3, after the day 2 horizon. |

## Same-day needs, early starts and priority rules

| Step | Test | Old result | New result and rule |
| --- | --- | --- | --- |
| 28 | `tied_work_input_precedes_sale_then_forecast_through_conversion` | Forecast, work input, sale | Work input, sale, forecast. On the same day the forecast comes last before and after the order becomes firm or converts to work. |
| 29 | `row_30_the_units_of_each_order_balance_with_short_production` | At least 5 canceled jobs | At least 1 canceled job. Early starts can use only free stock, so earlier slots keep their units. All balance checks stay the same. |
| 31 | `each_priority_rule_of_the_list_is_read_and_only_new_input_gets_the_default` | 4 rules | 3 rules. New simulations cannot select `priority_due_date`. |
| 31 | `priority_policy_values_match_help_and_stored_codes` | 5 rules | 4 rules. The command omits `priority_due_date` from help and refuses it for new schedules. |

## Simulation cases

| Test | Before | After | Rule |
| --- | --- | --- | --- |
| `a_run_has_at_most_one_thousand_cases` | 50 cases, 51 or 60 refused | 200 × 5, 1 × 1000 and 5 × 1 × 200 fit. 77 × 13, 1 × 1001, 7 × 11 × 13 and 1001 × 1 fail | At most 1000 cases and 1000 policies |
| `the_matrix_of_valid_settings_is_valid` | 50 variants, 500 replans, 51 refused | 1000 variants, 10000 replans, 1001 refused | At most 1000 cases |
| `the_size_of_a_run_has_limits` | 50 policies, 51 refused | 1000 policies, 1001 refused | At most 1000 policies |
| `the_number_of_cases_is_exact_for_a_long_list` | 60, 240000 and 3600 cases refused | 77 × 13, 77 × 20000 and 77 × 1 × 13 give 1001, 1540000 and 1001 cases, all refused | At most 1000 cases |
| `vary_names_every_wrong_entry_and_value` | 1 to 49 | 1 to 999 | Values per entry |
| `vary_has_limits_for_its_entries_values_and_combinations` | 49 values, 50 refused | 999 values, 1000 refused | At most 999 values per entry |
| `faults_are_in_the_answer_and_no_data_is_read` | 51 policies, 50 after a duplicate | 999 + 2 gives 1001, then 1000 after a duplicate | Equal changes count once |
| `vary_conditions_counts_single_changes_and_pairs` | 2 × 25 plus the base gives 51 | 2 × 500 plus the base gives 1001 | At most 1000 cases |
| `a_wrong_type_never_hides_the_number_of_policies` | 51 wrong names, 52 faults | 1001 wrong names, 1002 faults | Count fault at index 1001 |
| `a_very_long_list_of_policies_gives_a_short_answer` | 20000 policies, 52 faults | 20000 policies, 1002 faults | Last missing name at index 1000 and count fault at 1001 |
| `all_tables_and_values` | 139 tables after 0038 | 134 tables | General reads exclude the five new simulation result tables. |

## Simulation metric dimensions

| Test | Before | After | Rule |
| --- | --- | --- | --- |
| `all_faults_of_a_request_are_in_one_answer` | Monthly stock gave `unknown_dimension` | January gives 17.2. Quarter still fails. | Weight daily stock by elapsed seconds. |
| `all_faults_of_a_request_are_in_one_answer` | Four sales dimensions gave `too_many` | Item, site, order and line give three rows of one. Eight dimensions fail. | Extended reads allow seven dimensions. |
| `an_impossible_distribution_names_the_reason` | Late lines by line gave `unsupported_count` | On average, two lines have value 0 and one has value 1. Vendor still fails. | Count each late shipment as one and each other line as zero. |
| `an_impossible_distribution_names_the_reason` | Counting items by policy, site and customer gave `too_many` | Each policy has two items. Seven grouping dimensions fail. | Distributions allow six grouping dimensions and seven dimensions in all. |
| `a_distribution_has_the_documented_form` | Stock by item gave HTTP 422 and `unsupported_count` | HTTP 200 with one item. Customer still gives HTTP 422. | Stock value can count items with recorded trial data. |
| `all_tables_and_values` | Include `sim_sales_release` and `sim_sales_release_owner` in general reads (136) | Exclude both (134) | Release rows belong to simulation metrics only. |
| `all_tables_and_values` | Include all three tables of 0040 and 0041 in general reads (137) | Exclude them (134) | Daily station, purchase and job records belong to simulation metrics only. |
| `all_tables_and_values` | Include `sim_line_reason` in general reads (135) | Exclude it (134) | Booking rows belong to simulation metrics only. |
| `all_tables_and_values` | Include the two tables of 0043 in general reads (136) | Exclude both (134) | Orders and eligibility dates belong to simulation metrics only. |
| `discovery_selection_and_faults` | 66 extended measures | 68 extended measures | Add `late_reasons` and `item_orders`. Both are unavailable on a run without their bookings. |
| `all_tables_and_values` | Include both tables of 0044 in general reads (136) | Exclude both (134) | Plan and supply rows belong to simulation metrics only. |
| `discovery_selection_and_faults` | 68 extended measures | 69 extended measures | Add plan changes. |
| `an_impossible_distribution_names_the_reason` | `unsupported_count` on metric | `not_recorded` on count_by | A supply distribution by trial needs the new rows. The fixture has only pooled costs. The vendor count on late lines still checks unsupported counts. |
| `the_cost_of_an_item_has_only_a_mean` | Two `unsupported_dimension` faults for trial and week | `not_recorded` for the old run | Trial and week need daily supplies. Vendor and customer remain unsupported. The statistic fault stays. |

## Daily lots (wrp-btb.16)

| Test | Before | After | Rule |
| --- | --- | --- | --- |
| `fixed_lots_share_one_split_limit` | 60,000 units fit and 60,001 fail | 600,000 fit and 600,001 fail | Count all fixed batches against 100,000 lots. |
| `split_total_checks_the_limit_and_uncapped_rounding` | 10,000 fit and 10,001 fail | 100,000 fit and 100,001 fail | Check the daily limit before allocation. |
| `split_accepts_ten_thousand_lots_and_rejects_larger_counts` (now `split_accepts_one_hundred_thousand_lots_and_rejects_larger_counts`) | 10,000 fit and 10,001 fail | 100,000 fit and 100,001 fail | Each lot covers one millionth of a unit. |
| `whole_items_respect_the_split_limit` | 90,000 good units fit | 900,000 fit | Each of 100,000 lots yields nine whole units. |
| `row_05_split_feasible_lots_and_reject_impossible_bounds` | 10,001 bearings | 100,001 bearings | Invalid bounds still fail before the daily lot count. |
| `row_14_plan_limit_takes_precedence_when_both_limits_are_exceeded` | 10,001 or 10,002 lots | 100,001 or 100,002 lots | The run limit still takes precedence. |
| `row_178_the_next_need_starts_a_new_split_at_the_limit` (now `row_178_one_day_keeps_one_split_across_needs`) | Last index 1 | Last index 10,001 | The daily count continues across needs. |
| `row_186_split_limit_names_the_component` | 6,000 gears per pump | 60,000 | Two pumps exceed 100,000 lots. |
| `fixed_batch_must_fit_one_split_on_policy_and_source_edits` | 10,000 fit and 10,001 fail | 100,000 fit and 100,001 fail | A fixed batch must fit the daily limit. |
| `minimum_reorder_must_fit_the_split_limit` | Maximum stock 10,001 | 100,001 | Reorder point 1 fits and 0 fails. |
| `expired_source_does_not_limit_the_current_fixed_batch` | 10,001 | 100,001 | An expired source cannot block a fixed batch above the daily limit of that source. |
| `a_plan_that_mrp_refuses_only_in_the_extra_days_does_not_fail_the_changed_case` | Sale 2,000 and warning 10000 | Sale 20,000 and warning 100000 | Only the larger condition exceeds the daily limit. |
| `a_changed_case_that_mrp_refuses_in_an_extra_day_keeps_its_counted_days` | 20,000 nuts | 200,000 | Only batches of one exceed the daily limit. |
| `an_error_of_a_change_names_the_setting_and_the_item` | Maximum 0.005 and limit 10000 | Maximum 0.0005 and limit 100000 | The reorder still exceeds the daily limit. |
| `a_plan_that_mrp_refuses_in_the_extra_days_does_not_fail_a_changed_case` | 1,000 bolts | 10,000 | Only the larger condition exceeds the daily limit. |
| `a_changed_case_keeps_its_counted_days_if_mrp_refuses_an_extra_day` | 30,000 wires | 300,000 | Only batches of one exceed the daily limit. |
| `each_policy_of_vary_has_a_difference_to_the_first_one` | Forecast 100,000 | 1,000,000 | Lots of six exceed the daily limit. |
| `a_policy_that_fails_later_keeps_the_results_of_the_first_one` | Forecast 100,000 | 1,000,000 | Lots of six exceed the daily limit. |
| `second_condition_of_base_fails_after_first_commit` | Sale 100,000 | 1,000,000 | The visible sale exceeds the daily limit. |
| `an_error_of_a_plan_names_the_item` | Split limit 10000 | Daily limit 100000 | Name the item when the daily count fails. |
| `a_load_that_no_quantity_reaches_is_a_fault` | 10,000 lots of 0.001 | 100,000 lots of 0.0001 | The maximum stays at ten pumps per day. |
| `more_lots_than_mrp_allows_are_refused` | 9,975 frame lots fit and 10,500 fail | 99,750 fit and 105,000 fail | The generator uses the same daily limit as MRP. |
| `a_run_can_start_in_each_pass_of_a_repeated_midnight_hour` | 5,400 seconds on October 24 | 1,800 seconds | The first midnight starts October 25. Both passes of 00:00 belong to that day. |
| `days_without_recordings_use_first_midnight` | 24 hours at run start | 25 hours | A run on November 3 in Havana includes both midnight hours. |
| `repeated_monday_preserves_weekly_gap` | 7,200 and 3,600 seconds | 3,600 and 7,200 seconds | The first Monday midnight starts the new week. |
| `a_plan_can_start_in_each_pass_of_a_repeated_midnight_hour` | Second pass starts 30 minutes before the snapshot. First dispatch and arrival at 01:00 UTC. | Second pass starts 90 minutes before the snapshot. First dispatch at 00:30 UTC and arrival at 01:30 UTC. | Both passes share the first midnight. Transit preserves local time. |

## Material dates without capacity (wrp-bog)

These changes compare with `a057772`. With capacity off, a lot's MRP start cannot fall after its required release. A split POQ lot can cover a later need while keeping the schedule of the first need.

| Test | Before | After | Rule |
|---|---|---|---|
| `poq_split_ranks_the_parent_refill_between_two_sales_by_its_actual_peg`, renamed `poq_split_gives_parts_to_both_sales_before_the_parent_refill` | B to lots 1 and 2. Sales covered 1 and 0. | B to lots 1 and 3. Sales covered 1 and 1. | All three MRP starts are D0. Both sales take parts before the refill. |
| `plans_without_capacity_and_late_orders_keep_their_digest` (debug) | 11644 lots, 1270678623107816865 | 11543 lots, 17614844887257236139 | Earlier part needs change which shortages share lots. |
| Same test (release) | 113106 lots, 2150636309374643790 | 112542 lots, 16823005732192863461 | Same rule across 1000 plants. |
| `advice_with_fractions_keeps_its_digest` (debug) | 7748 lots, 13 decreases, 13283839204715676519 | 7723 lots, 13 decreases, 16781428711517890495 | Earlier part needs change lots. The number of decreases stays the same. |
| Same test (release) | 38511 lots, 55 decreases, 5439480609563888248 | 38226 lots, 55 decreases, 15359709805194380373 | Same rule across 200 plants. |
| `default_plan_digests` | 13484483150210204483, 13200587712302910974 | 6150294441070626383, 13200587712302910974 | Only the first plan has capacity off. |
| `capacity_01_old_snapshots_and_disabled_plans` | 11261730869910750757 | 10788164239427819417 | The checksum includes MRP starts. In the original 1000 snapshots with capacity off, 1643 lots across 311 seeds started after required release in MRP. All were POQ splits with index above 1. |

## Sales dates

Only two lists of simulation settings changed. No expected number changed.

* `crates/wamn-sim/tests/launch.rs` in `stored_settings_have_every_value_that_the_run_uses` now expects `sales_date` to be `promised` on a new run with the defaults.
* `crates/wamn-sim/tests/store.rs` in `a_finished_run_reads_back_every_value` now expects `sales_date` to be `promised` when an old run has no stored choice.

## Operation and component yields

The percentage of a component that survives is 100 divided by one plus the former allowance as a fraction. A repeating quotient needs six decimal places. The following tests check changed stored numbers or amounts.

| Test | Before | Now | Calculation |
| --- | --- | --- | --- |
| `shared_revision_preserves_parent_and_line_units` | 0.10 and 0.05 | 90.909091 and 95.238095 | 100 / 1.10 and 100 / 1.05 |
| `two_level_bom_with_scheduled_supply_and_reserved_stock` | 0.05 | 95.238095 | 100 / 1.05 |
| `an_entry_of_an_item_wins_over_its_group` | 0.07 | 93.457944 | 100 / 1.07 |
| `plan_example_matches_the_hand_calculation` | 2.04 | 2 / 0.98039216 | The unrounded cost basis is about 2.039999993472. At six places it is still 2.04. |
| `a_phantom_adds_only_its_parts_from_its_make_source` | 2.0808, 13.2424 and 3.06 | 3.125, 16.375 and 3.75 | Use exact yields of 80 twice. The count is 2 / 0.8 / 0.8. Material costs 7 + 3 × 3.125. The kit costs 3 / 0.8. |
| `row_09_external_and_converted_inputs_agree_through_partial_build` | 110 and 0 | 100 and 90.909091 | Store 10 × 10 before loss. At the copied yield the gross need rounds to 110. |
| `conversion_keeps_the_exact_ratio_of_each_part` and the changed BOM case | 62 and 1.02, or 62 without a ratio after an edit | 60 and 1 in both | 12 motors per case / 12 pumps gives 1. Store 60 × 1 with yield 98.039216. Round up 60 / 0.98039216 to 62 and 50 / 0.98039216 to 51. |
| `bom_revisions_require_site_membership` and `work_order_keeps_its_plan_and_optional_lineage` | 9.999999 and overflow at 10 | 99.999999 and a check failure at 101 | The yield bound is 100 and the scale limit is six. |
| `a_component_line_changes_the_next_requirement` | 4 with 0.5 | 3 with 50 | Both give 6, since 3 / 0.5 = 6. |
| `a_yield_that_no_plan_can_use_is_refused_with_its_limit` | 50, 10 and 16.666667 | 70.710678, 31.622776 and 40.824829 | For 2, 10 and 6 starts find the smallest percentage p with round(p × p / 100, 6) × starts at least 100. |

The grease examples use 163.2 / 0.8 = 204, so 92 percent still takes 187.68. The schedule balance test uses 0.990001 / 0.9 less 1.100001. Its remainder is one ninth of a millionth. Multiplication by 4 still rounds to zero and multiplication by 5 or 12 rounds to one millionth.

The simulation test `same_stored_rows` uses a pump whose final operation yields 90 percent. Its stored digest changes from `39a102473876771b09958aa6c20ad115` to `abfb0d02cd41dedc06f030992e88f701`. With 5 starts the operation loses 5 × 0.10 = 0.5 units and delivers 4.5. The loss previously had no operation record. It now contributes its share of the parts and work to scrapped value and the daily records. The test checks positive scrapped value and compares all stored rows across worker counts. The planning digest constants are unchanged.

The test `named_stored_rows` uses the same 90 percent pump operation and a one day limit for extra work. The same 0.5 loss per 5 starts changes its digest from `f7dbef60832d003ebd9062c28874c923` to `e305611e8353ac1b686ee45736dc35c5`. Both worker counts must give the same digest.

The ledger examples keep 2.04 parts exactly by using 1.632 / 0.8. The file comparison issues 3 / 0.95238095 = 3.15 parts to six places for the completed motor. The open pump fixture stores 5 before loss instead of 5.1 after loss. Its copied 98.039216 percent gives 5 / 0.98039216 = 5.1 to six places.

The conversion test for a phantom leaf now checks operation 10 instead of 5.
The pump uses the kit at operation 10. Each of 10 pumps needs 3 kits with 4 bolts each.
All 120 bolts stay there. Operation 5 is the first step and needs no bolts.
In `phantom_leaf_keeps_the_consuming_operation_without_foreign_revision_lineage`,
operation 10 is saved, so conversion no longer reports a fallback.

`deleted_source_line_keeps_the_frozen_input_on_the_first_operation` used to place
10 × 2 = 20 motors at operation 5 after the line disappeared and report a fallback.
Its replacement `deleted_cover_stays_at_the_bench` firms both operations before the edit.
At 100 percent yield the press gets 10 × 2 = 20 bolts and the bench keeps 10 × 1 = 10 covers.
Only the reference to the removed line disappears. Neither part needs a fallback.

`missing_saved_operations_fall_back_to_the_first_operation` checks 10 × 2 = 20
and 10 × 3 = 30 motors at operation 5 with both notices. One saved operation is
missing and the other is outside the route. The CLI test
`convert_reports_the_frozen_phantom_leaf_and_fallback_operation` and the API test
`conversion_reports_dates_and_fallbacks_only_on_creation` now clear the saved
operation to exercise a real fallback. Both still check operation 10 and a silent retry.

In `firm_planned_order_line_follows_its_bom_operation_into_the_work_order`, the
fixture now saves operation 20 as firming does when the matching BOM line still exists.
The one unit of raw material stays at operation 20 after conversion, so the first
operation needs no material and the schedule gives no warning.

In `a_run_continues_the_open_orders`, the 5 pumps need 4 bolts each.
All 20 bolts move from step index 0 to index 1 with the kit.
Closing the first operation used to mark the bolts taken with 6 units already used.
Only the shells were issued there, so the bolts now have 0 used and 20 still needed.

### Remaining numeric changes since 4e589f4

This comparison covers the old tests and their helpers in all 77 changed files under tests.
The same field conversion is listed once. The percentages below include values written as scaled integers in Rust.

| Tests or fixtures | Before | Now | Reason |
| --- | --- | --- | --- |
| Component allowances throughout the fixtures and readback tests | 0, 0.0175, 0.02, 0.025, 0.03, 0.05, 0.07, 0.1, 0.125, 0.2, 0.25, 0.5, 1 | 100, 98.280098, 98.039216, 97.560976, 97.087379, 95.238095, 93.457944, 90.909091, 88.888889, 83.333333, 80, 66.666667, 50 | Divide 100 by 1 plus the old fraction. In simulation factors, 0 extra becomes a multiplier of 1. |
| `random_plant.rs` | 0, 2, 10 at scale 2 | 100, 98.039216, 90.909091 | The same conversion for the random choices. |
| `by_date.rs` fractional digest | 1.37 and 0.025 | 1.1234 and 80 | 1.37 × 1.025 = 1.1234 / 0.8 = 1.40425 exactly. |
| `events.rs`, `ledger.rs`, simulation `scrap.rs` and MRP grease in `scrap.rs` | 1, 2 or 200 with 0.02 | 0.816, 1.632 or 163.2 with 80 | Divide by 0.8 to get the same 1.02, 2.04 or 204. |
| `extract_material.rs` converted balance | 1.000001 with 0.1 | 0.990001 with 90 | After consuming 1.100001 the remainder changes from one tenth to one ninth of a millionth. Both cross the rounding boundary at 5. |
| `schema_production.rs` | SQLSTATE 22003 | 23514 | The bound at 100 uses a check constraint. |
| `planned_yield.rs`, `actions/catalog.rs` and import | Buy or transfer at 99 or 90 instead of the required 100 | A component at 0 fails the database check. Both new fields reject out of range values with HTTP 422. | Sources have no yield. An operation or component must have positive yield. |
| `catalog_records.rs` | 10 exceeds numeric(7,6) | 101 exceeds 100 | The lower bound changes from nonnegative to strictly above 0. |
| `demo_items.rs` and `demo_yield.rs` | 0 or 0.0, 2.50 stored as 0.025, 2 stored as 0.02 | 100 or 100.0, 98.50 stored as 98.5, 98 stored as 98 | The demo takes a survival percentage directly. These are example inputs. The losses are 0, 1.5 and 2 percent. Every component gets the setting, including made parts. |
| `demo_yield.rs` invalid precision | 2.00001 | 9.0000001 | Five places in percent used to give seven in a fraction. Seven places in the new percentage exceed six. |
| `demo_yield.rs` refusal and acceptance pairs | 49.999999 and 50, 9.999999 and 10, 16.6 and 16.666667 | 70.710677 and 70.710678, 31.622775 and 31.622776, 40.824828 and 40.824829 | The first value of each pair leaves less than one unit. The second reaches one after rounding the product of two operations as above. |
| `demo_yield.rs` work receipts | floor(starts × 0.95) | floor(starts × last input percentage × 0.0095) | The last operation keeps 95 percent of its input. For two operations the factor is 95 × 0.0095 = 0.9025. Index −1 reads the last input. The database example requests 300 items at the same 2 sites to keep the run small. |

Source percentages such as 90 now apply to the final operation of the corresponding fixture.
SQL bind positions moved when that column moved. The percentage itself stays the same.

### Open job progress after the third review

No hand case or older expected result changed. The open order fixtures now supply posted execution quantities and finished flags. The old 5 units open mean 0 completed. The case with 2 open out of 5 posts 3 completed. The bypassed step with 0 open records a bypass. The partial build with 1.25 open still checks 1.25. The cases with 200 and 190 open, 4.75 open, 47.5 and 45 open, and 100 and 90 open now calculate these balances from the original starts and postings.

The W4 validation case in `wamn-sim/tests/open_orders.rs` still sets the expected quantity to 1 on an incompatible motor line. It clears the copied factors so the fixture continues to test the missing ratio case. With copied factors a manual total is authoritative. The random comparison adds 2 to selected totals and checks the resulting balances. M4 now also checks that the converted order retains 72,000 and 68,400 booked seconds.

## Review 1e

M1 through M6 and S1 retain their approved numbers. The generated schedule comparison now requires the exact open balance in base units. For 0.33333333 units at one per hour the ceiling is 1200 seconds. Rounding the units first used to give 1201.

The fourth job in the incompatible order fixture now lacks its motor line. The old fixture changed the total to one and removed the exact ratio. That is a valid manual total even without a ratio. The test still requires five named refusals. Separate cases cover manual totals including zero.

A completed press with no actual loss can deliver 100 against 90 promised. The bench previously recorded ten as scrap. It now records zero, and the ten extra join free stock. Receipt rounding alone never produces scrap.

## Simulation after a posted operation loss

In `sim-core/tests/open_orders.rs`, `complete_press` checks both states.
With the press open, 90% times 66.666667% rounds to 60.000000% of 100.
The third operation takes 60 × 360 = 21,600 seconds.
With the press closed and 10 lost, the next operation starts with 90 actual units.
90 × 0.66666667 = 60.0000003. At 360 seconds per unit the duration is
21,600.000108 seconds, which rounds up to 21,601. The former expectation of
21,600 for the posted loss kept the press in the planned product.

## Split keys after firming

In `wamn-sched/tests/extract_advisory.rs`, `split_keys_follow_split_index_after_swapping_ids`
used to change firm keys when the original plan changed. A firm order now keeps its own
split index. For two lots of 2, index 1 has the plain key and index 2 adds `#2`.
Changing the plan to 3 − 1 = 2 and 3 − 2 = 1 swaps the planned keys.
After firming, the same edit leaves both firm keys in place. Swapping the saved
firm indices swaps the two firm keys.

## Simulation of operation and component yields

The tests in `case_settings.rs` of both simulation crates now accept two yield settings and no events. Both settings have values from 0.000001 through 100. A change of minus 100 percent would give zero, so the minimum change is minus 99.9999. The range test in `settings.rs` uses 1001 as the first whole change above 1000. The matrix displays a change of 3 as +3 percent.

In `item_settings.rs`, a setting of 7 now gives a yield of 7. For the finished item the three line yields are 100, 97.087379 and 100. Their mean rounds to 99.029126. Raising each by half caps all three at 100. Setting 10 gives 10 on all four lines across both products. The three lines of row 28 all get 5. A made frame with yield 2 now gives the same warning about rounding as a bought part. Setting 100 removes the loss. A shared revision still needs one common value. The error for a bolt now names Operation yield.

In `planner_input.rs`, the two yields of 90.909091 percent each give 80 / 0.90909091 / 0.90909091 = 96.8 after rounding. A change of 25 percent gives 121. In `scrap.rs` row 28, ten parts at 83.333333 percent give 12. Changing the base by half gives 15 / 0.83333333 = 18 after rounding. With the switch off the made part stays at 12.

In `events.rs` row 10 each operation gets its own draw. One unit at yield 66.666667 has about one chance in three of being lost at each operation it reaches. A 5 percent loss on 10.51 gives 0.5255. On 0.01 and 0.009999 it gives 0.0005 after six places. A change of 100 percent doubles a loss of half to all units. For the fixed keys, the consumption draw gives 1 + 0.029608 = 1.029608. The operation draw gives 12.5 times 0.065 times 0.849021 = 0.689830 after rounding.

The following fixtures keep their original checks.

* In `engine.rs` rows 39 and 40 the test posts losses of 3 and 10 on 10, leaving 7 and 0. In `scrap_costs.rs` the comparison with no planned loss posts one actual lost unit on the first job of each product. Its lost work and parts still explain the difference.
* In `short.rs` row 25 the base is 100. A change of 3 percent and a scrap change of minus 100 percent give 103. Row 18 removes all planned losses and has no variable use. The rows that test variable use in the engine, condition, cost, lost unit and planner tests now enable it on the relevant lines.
* In `daily_details.rs` a loss of half doubled gives no output. A loss of one quarter doubled loses half the work at the first step. Half of 155 is 77.50.
* Random balance and shortage tests use losses on routes with a yield below 100. A yield of 80 and changes of 50 through 250 percent give losses of 30 through 70 percent. The early loss test goes through 500 percent to include complete loss. The kilogram chain uses 98 percent and a change up to 4 percent, so the loss reaches 2.08 percent.
* In the database comparison of row 23 each operation gets its own yield. Two operations at 80 give 64 percent, and two at 95 give 90.25. Component settings are 90 and 98. The generated sales comparison enables variable use and gives the pump steps 90 percent, so the change of 50 through 150 percent gives 15 through 25 percent loss per step.
* The example and its checks use 98 usable parts per 100 and change the expected loss from 98 through 102 percent of its value. The sorted keys in `check.rs` now start with component yield.
* The complete suite also checks scrap in `charts.rs` and `extra_days.rs`. At 100 percent yield the scrap value is always zero. The chart comparison now loses 5 percent per step before the draw. The extra days and runner comparisons use yield 80 and changes of 50 through 250 percent on runs with losses. All original checks on values and counts remain.

## Saved component operations

In `wamn-mrp/tests/extract_master.rs`, `duration_falls_back_for_the_whole_revision_with_a_missing_rate` starts with one operation. Adding the active finish operation gives 1 + 1 = 2 ordered IDs, even after its rate is removed. With both rates, (1/10 + 1/20) × 7/24 = 0.04375 days per unit. Without the second rate, the whole route uses the original lead time of 5 days. The complete plan stays equal.

Four scheduling tests built planned inputs without saved component rows. Their fixtures now save the part and its operation before publication. The planned lot starts 2 units and needs 1 part per input, so each saved quantity per unit is 1 / 2 = 0.5. All dates, quantities, slots and firm counts stay the same.

* `planned_order_follows_firming_and_conversion_on_both_sides`
* `before_release_the_first_step_can_wait_for_the_second_receipt`
* `after_release_the_first_step_can_wait_for_the_second_receipt`
* `step_20_the_first_slot_firms_work_with_an_undated_second_part`

The plant fixture in `sim-core` now includes one operation ID per active step. In `wamn-sim/tests/plan_changes.rs`, the comparisons `the_description_of_case_a_equals_its_database` through `the_description_of_case_d_equals_its_database` and `a_description_without_whole_units_equals_its_database` still compare the complete snapshot. Case A has 2 made items, B has 4, and C and D each have 2 made frame parts, 2 made motor parts and 3 finished items. Each has one step, so the totals are 2, 4, 7 and 7 IDs. The transfer in D adds none. Fractional units in A leave the count at 2.

## Work orders keep their own parts

In `wamn-sim/tests/open_orders.rs`, `an_order_with_its_own_values_has_a_name_and_a_reason` deletes the motor input of W4. Its order now has zero motor lines, so it needs zero motors and can start. W6 can still bypass its last operation. Of six orders, only four fail. W1 has another rate, W2 another setup time, W3 another work center and W5 no operations.
