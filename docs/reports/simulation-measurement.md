# Simulation measurement with 10,000 items

**PASS** for all five checks on December 30, 2026. Both versions finished 16 trials. The new version used 78,604 KiB more peak memory. It took 68.09 fewer seconds on a shared host. One pair of runs cannot establish a speed improvement.

| Check | Measured result | Verdict |
|---|---|---|
| a. Old results | 62,502 rows on each side. All 16 table digests match. | PASS |
| b. Total elapsed time | 1,263.69 s to 1,195.60 s. The 125% ceiling was 1,579.6125 s. | PASS |
| c. Peak process memory | 1,551,948 to 1,630,552 KiB. The increase was 80,490,496 bytes. The limit was 4,000,000,000 bytes. | PASS |
| d. Added tables | 65,167,360 bytes in 15 new tables versus 87,384,064 in 16 old tables on schema 45. | PASS |
| e. Missing recordings | 0 of 3 shared and 0 of 44 case recordings missing. | PASS |

## Workload

The old API loaded the normal catalog once. The catalog had one site (D10-SITE), 10,000 items and ten work centers. The separate README demand call made 500 orders with 500 lines for 50 items. The requested dates ran from July 6 to October 30. The simulation started on July 4, the first day of the 120-day sales window. It counted 30 days through August 2. There were 111 lines due in that period.

Both runs used live orders and stock. The only condition was stored data. Policy 1 (base) used each item's grouping rule. Policies 2, 3 and 4 changed only combine_days to 1, 14 and 30. Each had four trials. The default was eight threads. Each run made 480 schedules in the counted days. All trials used the full default of 180 extra days. Each run finished 3,360 schedules in total.

Both runs gave the same five warnings. The warm-up was zero days and the longest lead time chain was 114 days. Results can depend on the start. All four trials of each policy still had open sales after the extra days. The worst trial had 4, 4, 3 and 4 open lines in policy order. No warning reported missing data.

## Time and memory

GNU time measured the full CLI process. Run time comes from completed_at minus started_at. CPU times are in seconds. PostgreSQL ran in its own container. Its CPU counter includes background work. Its memory includes cache and is separate from process RSS.

| Revision | Schema | CLI s | Run s | User s | System s | Peak RSS KiB | PostgreSQL CPU s | Sampled PostgreSQL peak bytes |
|---|---|---|---|---|---|---|---|---|
| 1d0e61a | 37 | 1,263.69 | 1,263.631430 | 6,104.12 | 31.23 | 1,551,948 | 15.315480 | 521,474,048 |
| 57b535a | 45 | 1,195.60 | 1,195.518384 | 6,270.91 | 35.49 | 1,630,552 | 34.878745 | 582,701,056 |

Elapsed time fell by 5.39%. Process CPU rose from 6,135.35 to 6,306.40 seconds. Both commands exited with status 0. Neither hit a limit. The runs went in order with no build of our own during either one.

### Host load

We sampled before launch, about every five seconds and at exit. Ranges below exclude the initial sample. Load at launch covers 1, 5 and 15 minutes. Free and available memory come from Linux in KiB.

**Old** started at load 10.13 / 12.39 / 8.23. Free memory was 23,765,016 and available memory was 50,717,824. One-minute load ranged from 9.37 to 21.49. Free memory ranged from 9,282,464 to 23,340,812. Available memory ranged from 48,087,924 to 51,467,756. PostgreSQL started at 368,484,352 bytes. Other rustc processes were active before launch and appeared among the ten busiest process names in 193 of 251 intervals.

**New** started at load 8.70 / 13.29 / 12.14. Free memory was 11,682,076 and available memory was 51,452,160. One-minute load ranged from 8.42 to 16.37. Free memory ranged from 7,993,956 to 34,257,708. Available memory ranged from 47,948,896 to 55,903,352. PostgreSQL started at 498,704,384 bytes. Other rustc processes were active before launch and appeared among the ten busiest process names in 175 of 238 intervals.

We ranked process names by changes in CPU ticks. Other work included kache-engine in both runs and Node.js and clippy-driver in the second. Short processes can escape sampling.

## Table sizes

These are pg_total_relation_size bytes after both runs. They include indexes and TOAST. An empty table can still have pages. The last column gives schema 45 bytes per row, rounded here only. Fixed includes empty tables. Demand stays fixed for one condition.

| Table | Group | Scale | 37 rows | 37 bytes | 45 rows | 45 bytes | Bytes per row |
|---|---|---|---|---|---|---|---|
| sim_case | old | case | 4 | 32,768 | 4 | 32,768 | 8192.0 |
| sim_center_daily | old | case | 40 | 131,072 | 40 | 131,072 | 3276.8 |
| sim_center_week | old | case | 160 | 122,880 | 160 | 122,880 | 768.0 |
| sim_daily | old | case | 120 | 122,880 | 120 | 122,880 | 1024.0 |
| sim_data_set | old | fixed | 0 | 24,576 | 0 | 24,576 | n/a |
| sim_item_check | old | case | 19,447 | 4,915,200 | 19,447 | 4,915,200 | 252.75 |
| sim_item_cost | old | case | 1,320 | 368,640 | 1,320 | 360,448 | 273.07 |
| sim_item_daily | old | case | 40,000 | 79,839,232 | 40,000 | 79,839,232 | 1995.98 |
| sim_item_stock | old | fixed | 0 | 16,384 | 0 | 16,384 | n/a |
| sim_late_line | old | case | 444 | 827,392 | 444 | 827,392 | 1863.5 |
| sim_late_reason | old | case | 306 | 106,496 | 306 | 106,496 | 348.03 |
| sim_line_result | old | case | 444 | 196,608 | 444 | 196,608 | 442.81 |
| sim_result | old | case | 16 | 65,536 | 16 | 65,536 | 4096.0 |
| sim_run | old | fixed | 1 | 483,328 | 1 | 434,176 | 434176.0 |
| sim_site_daily | old | case | 120 | 98,304 | 120 | 98,304 | 819.2 |
| sim_vendor_result | old | case | 80 | 90,112 | 80 | 90,112 | 1126.4 |
| sim_case_recording | **new** | case | absent | absent | 4 | 32,768 | 8192.0 |
| sim_center_detail | **new** | case | absent | absent | 40 | 106,496 | 2662.4 |
| sim_center_fact | **new** | fixed | absent | absent | 10 | 32,768 | 3276.8 |
| sim_item_demand | **new** | fixed | absent | absent | 3,566 | 704,512 | 197.56 |
| sim_item_fact | **new** | fixed | absent | absent | 10,000 | 1,998,848 | 199.88 |
| sim_item_order_day | **new** | case | absent | absent | 18,832 | 8,126,464 | 431.52 |
| sim_item_supply_day | **new** | case | absent | absent | 6,576 | 1,597,440 | 242.92 |
| sim_line_reason | **new** | case | absent | absent | 3,396 | 720,896 | 212.28 |
| sim_order_period | **new** | case | absent | absent | 4,604 | 794,624 | 172.59 |
| sim_plan_change | **new** | case | absent | absent | 40,000 | 50,028,544 | 1250.71 |
| sim_purchase_day | **new** | case | absent | absent | 1,555 | 745,472 | 479.4 |
| sim_sales_release | **new** | case | absent | absent | 444 | 147,456 | 332.11 |
| sim_sales_release_owner | **new** | fixed | absent | absent | 0 | 16,384 | n/a |
| sim_shared_stop | **new** | fixed | absent | absent | 0 | 16,384 | n/a |
| sim_site_cost_day | **new** | case | absent | absent | 120 | 98,304 | 819.2 |

Schema 37 used 87,441,408 bytes. Schema 45 used 152,551,424 bytes. Its new tables held 89,147 rows. The largest addition was sim_plan_change with 40,000 rows and 50,028,544 bytes. Each item row holds two arrays of 120 quantities. The largest old table was sim_item_daily with 79,839,232 bytes. No check failed, so this sample calls for no code change.

## Old results

We selected every old column in its original ordinal position except the fields below. We sorted by the primary key without the run ID. The empty data set table uses its unique name. The single run needs no sort. Each SHA-256 covers the complete PostgreSQL COPY text stream with tabs, escaped values and line endings. Each digest below was computed independently in both databases. There was no first difference.

| Table | Rows each | Order | SHA-256 in both |
|---|---|---|---|
| sim_case | 4 | policy_number, condition_number | `16e2c75b7ad2e4ce7cba5d91f3d1a07dace8392c276153637aa6af019e066be6` |
| sim_center_daily | 40 | policy_number, condition_number, work_center_id | `4cb6745980ad79a60522cd97b9388ae900872b4fa35bc61ab6496a035e375913` |
| sim_center_week | 160 | policy_number, condition_number, work_center_id, week | `39c314a4198a0ed757b5f98f51e027aaec886350fee11655c8618bac3ac0539d` |
| sim_daily | 120 | policy_number, condition_number, day | `5bd1b55cdfe6ed59a350f4686d9e0110c72aa93202e64a832a203394e5aa3ed4` |
| sim_data_set | 0 | name | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` |
| sim_item_check | 19,447 | policy_number, condition_number, item_id, site_location_id | `39f73b5f7d82fd0bd203d928233f1b3257df69650fa5ce40b47dfca912ca3ecd` |
| sim_item_cost | 1,320 | policy_number, condition_number, item_id, site_location_id | `9001ec0d826ce6dacd59da2fd61625dcc166380bb985c2a73ac1deae055fa078` |
| sim_item_daily | 40,000 | policy_number, condition_number, item_id, site_location_id | `a3ee629f0429fc467a712b96a0430dce53406b3712246b13dc8c23caa84cf73c` |
| sim_item_stock | 0 | policy_number, condition_number, item_id, site_location_id, week | `e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855` |
| sim_late_line | 444 | policy_number, condition_number, sales_order_line_id | `47e669b73a6751e963d9b0a779763d1025c1d9452827fb27859b7ba5674e61ae` |
| sim_late_reason | 306 | policy_number, condition_number, row_number | `02cabb3e4ffa0561ea2a877b303685fa1456320e4837f9ced26efb8325f3a9c2` |
| sim_line_result | 444 | policy_number, condition_number, sales_order_line_id | `de0f9a1c03a4a678f781b7b36fb3c9c75b15d07ba5f79be062e3ace44aa42262` |
| sim_result | 16 | policy_number, condition_number, trial | `29aea4db435f586ddc9627312b22f7b6fc9f548f1a72b3dda8e8f07133240f08` |
| sim_run | 1 | single row | `1e113506847279afceca9c71373a3a2e5863479b7b4cb0f446517d6ba26feafc` |
| sim_site_daily | 120 | policy_number, condition_number, site_location_id, day | `b51bf2443d2a2ca7cdf177e754c137260781e0f0c6b766591e5f1c8c0f144f00` |
| sim_vendor_result | 80 | policy_number, condition_number, vendor_id | `5745ccebf402cbe594fc63b2d8a3333b3956fa25720f7e0e663d8a2c0269186e` |

We left out sim_run_id in every old table except sim_run and sim_data_set. In sim_run we left out id, started_at, heartbeat_at, completed_at, calculation_started_at, cancel_requested_at and seconds_per_replan. Schema 45 alone has sim_run.recorded_metric_facts. We checked it separately. We left out sim_data_set.created_at. We kept the data set ID, settings, warnings, progress counts and every simulated time.

All five start_data fingerprints matched.

| Input | Fingerprint in both |
|---|---|
| sales | 84655d12f7699015a25626b3d7a43548 |
| stock | d8b104b224e1dc6f054787ae400da9c9 |
| catalog | 3ab51275402fa46e725d4276ae9fc551 |
| purchases | 7f32b433b7f0a448e8ecb2d7a75a9c3a |
| open_orders | c661ada19e82e7bed3dd13d8d8995a12 |

## Recording checks

We read sim_run.warnings, sim_run.recorded_metric_facts and every sim_case_recording.recorded_metrics array. The following keys were present even when a table had no rows.

| Scope | Keys saved | Left out |
|---|---|---|
| Run | 3 of 3 | none |
| base in condition 1 | 11 of 11 | none |
| group 1 in condition 1 | 11 of 11 | none |
| group 14 in condition 1 | 11 of 11 | none |
| group 30 in condition 1 | 11 of 11 | none |

### Shared limits

The limits in wamn-sim/src/facts.rs apply once. Each item uses 512 budget bytes. Each rate and demand row uses 128. A unit code and symbol together must fit in 192 bytes.

| Key | Values used | Value limit | Bytes charged | Byte limit |
|---|---|---|---|---|
| item_facts | 10,000 | 1,000,000 | 5,120,000 | 134,217,728 |
| center_rates | 10 | 100,000 | 1,280 | 16,777,216 |
| demand | 3,566 | 1,000,000 | 456,448 | 134,217,728 |

### Case limits

These counts follow sim-core/src/recording.rs and item_check.rs. The four middle columns give values used per case. The byte column gives the largest charge for saved rows in any one case. These are budget charges, separate from disk use and RSS. The last two columns give the total budgets before division.

| Key | Base | 1 day | 14 days | 30 days | Peak bytes | Value budget | MiB budget |
|---|---|---|---|---|---|---|---|
| plan_changes | 1,200,000 | 1,200,000 | 1,200,000 | 1,200,000 | 38,400,096 | 52,000,000 | 1,664 |
| item_supplies | 1,688 | 1,700 | 1,576 | 1,612 | 435,392 | 8,000,000 | 2,048 |
| item_orders | 21,092 | 21,700 | 17,608 | 14,928 | 2,430,400 | 8,000,000 | 2,048 |
| order_periods | 1,088 | 1,528 | 1,016 | 972 | 97,888 | 8,000,000 | 512 |
| line_reasons | 844 | 852 | 852 | 848 | 54,528 | 4,000,000 | 256 |
| center_details | 1,200 | 1,200 | 1,200 | 1,200 | 38,496 | 40,000,000 | 1,280 |
| job_reasons | 120 | 120 | 120 | 120 | 9,696 | 300,000 | 32 |
| scrap_days | 120 | 120 | 120 | 120 | 2,016 | 300,000 | 8 |
| purchase_days | 1,592 | 1,580 | 1,544 | 1,504 | 178,304 | 4,000,000 | 2,048 |
| sales_releases | 444 | 444 | 444 | 444 | 42,180 | 4,000,000 | 256 |
| shared_stops | 0 | 0 | 0 | 0 | 0 | 1,000,000 | 128 |

The CLI divides each budget by the smaller of the case count and the worker count plus three. Two cases can wait and one can be in the writer. This gave four slots here. It gives 11 slots at both larger sizes. The code rounds down. For orders, periods and purchases, half the bytes go to saved rows. The other half covers temporary events or maps across trials.

| Key | 4 slots values per case | 4 slots bytes per case for rows | 11 slots values per case | 11 slots bytes per case for rows |
|---|---|---|---|---|
| plan_changes | 13,000,000 | 436,207,616 | 4,727,272 | 158,620,951 |
| item_supplies | 2,000,000 | 536,870,912 | 727,272 | 195,225,786 |
| item_orders | 2,000,000 | 268,435,456 | 727,272 | 97,612,893 |
| order_periods | 2,000,000 | 67,108,864 | 727,272 | 24,403,223 |
| line_reasons | 1,000,000 | 67,108,864 | 363,636 | 24,403,223 |
| center_details | 10,000,000 | 335,544,320 | 3,636,363 | 122,016,116 |
| job_reasons | 75,000 | 8,388,608 | 27,272 | 3,050,402 |
| scrap_days | 75,000 | 2,097,152 | 27,272 | 762,600 |
| purchase_days | 1,000,000 | 268,435,456 | 363,636 | 97,612,893 |
| sales_releases | 1,000,000 | 67,108,864 | 363,636 | 24,403,223 |
| shared_stops | 250,000 | 33,554,432 | 90,909 | 12,201,611 |

Plan, center, job and scrap arrays charge 32, 32, 80 and 16 bytes per value plus 96 bytes per case each. Order and purchase rows charge 448 bytes for four values. Periods and reasons charge 64 bytes each. Periods add 96 bytes per case. Each release charges 380 bytes including a 36-byte line ID. The line results supplied every owner. No week needed a shared stop adjustment.

Supply maps charge 48 bytes per trial plus 256 per entry. Each trial gets one fourth of the remaining bytes and values. The largest had 425 entries. Temporary purchase maps used at most 398 entries or 101,888 bytes per trial. Their smallest projected allowance is 90,909 entries and 24,403,223 bytes per trial.

There were no open production, purchase or transfer orders at the start. The order arrays give 9,897, 10,606, 7,753 and 6,225 placements per trial in policy order. Each of the two event lists uses one 32-byte entry per order. The largest used 339,392 bytes of entries. Its capacity can grow to 16,384 entries or 524,288 bytes. The smaller event budget gives 16,777,216 bytes per trial here and 6,100,805 at 11 slots. The engine discards these lists before extra days.

## Estimated disk use

We calculated both larger sizes without running them. One case is one policy in one condition with four trials. We kept one condition and repeated the measured mix of policies. For each nonempty case table we multiplied its measured bytes per row by its row count times the target case count divided by four. We used exact ratios. We kept sim_run and the three shared tables once. We counted empty table pages once.

These estimates use schema 45 for both groups. They cover simulation tables only. They exclude WAL, input data and temporary files. They assume the same page use, compression and mix of results. Settings and progress updates can change the size of the single run row and its table.

| Basis | Old bytes | New bytes | Total bytes |
|---|---|---|---|
| Fixed | 475,136 | 2,768,896 | 3,244,032 |
| Mean per case | 21,727,232 | 15,599,616 | 37,326,848 |
| 4 cases | 87,384,064 | 65,167,360 | 152,551,424 |
| 100 cases | 2,173,198,336 | 1,562,730,496 | 3,735,928,832 |
| 1,000 cases | 21,727,707,136 | 15,602,384,896 | 37,330,092,032 |

### Limits at larger sizes

Neither size exceeds a known start limit or implies a missing recording for this mix on eight threads. The largest plan array needs 1,200,000 values per case. At 11 slots it has room for 4,727,272. All other case counts and byte charges also fit. Different events or more threads can change this conclusion.

| Check | 100 cases | 1,000 cases | Limit |
|---|---|---|---|
| Policies and cases | 100 | 1,000 | 1,000 |
| Trials per case | 4 | 4 | 1,000 |
| Item overrides | 0 | 0 | 200,000 |
| Schedules including extra days | 84,000 | 840,000 | 200,800,000 |
| Daily values in memory | 13,213,200 | 13,213,200 | 40,000,000 |
| Day rows and values | 330 and 1,320 | 330 and 1,320 | 50,000 and 400,000 |
| Site rows and values | 330 and 1,320 | 330 and 1,320 | 25,000 and 300,000 |
| Line rows and values | 1,221 and 4,884 | 1,221 and 4,884 | 100,000 and 4,000,000 |

The settings limits come from sim-core/src/settings.rs. The counted period plus warm-up is 30 of 3,650 days. Extra days use 180 of 366. The CLI streams cases through runner.rs. In charts.rs, MAX_DAILY_VALUES counts (10,000 items + 10 centers) × 30 days × 4 trials × slots. The measured run used 4,804,800 values. At 34 slots the daily check would refuse a start. The library path that retains all cases would need 120,120,000 or 1,201,200,000 values and would refuse both sizes. Day, site and line limits can omit charts. The CLI stays below them.

## How to repeat the measurement

Use separate checkouts of 1d0e61a and 57b535a. Build each from its root with Rust 1.97.0. Use a separate target directory in each checkout. Finish both before timing. The commands below use shell variables old and new for the two release binary directories. Set the PostgreSQL client variables for an isolated server. Select a maintenance database for commands that have no database argument. Use an account that can create databases and run CHECKPOINT. Use the default safe write settings. We used PostgreSQL 19.0 with 100 connections and 1 GiB of shared memory. We verified that fsync, synchronous_commit and full_page_writes were on.

```bash
cargo build --locked --release --workspace --bins --target-dir "$PWD/target"
```

Verify distinct binaries with sha256sum. These were the SHA-256 values for wamn-sim.

| Revision | SHA-256 |
|---|---|
| 1d0e61a | 51b7a3635922a139e11255200c077cb468a68da912c99b9d0fea3e7636c9282b |
| 57b535a | 198c427baffdedf23ccc7178ccfc890e9d7a2f075155a0f4d524652542ad1b36 |

Set base to the connection URL without the database name. Use the old API on a private port. Wait for it to listen before importing. Run the following commands in Bash.

```bash
set -eo pipefail
psql -X -c 'create database measure_old'
export DATABASE_URL=$base/measure_old
$old/wamn-mrp migrate
$old/wamn-planning-api --listen 127.0.0.1:55475 >api.log 2>&1 &
pid=$!
trap 'kill "$pid" || true' EXIT
for i in {1..50}; do grep -q 'Listening on' api.log && break; sleep .2; done
grep 'Listening on' api.log
api=http://127.0.0.1:55475/api
curl -fsS "$api/demo/catalog" | curl -fsS --json @- "$api/import" | jq '.item'
demand='{"site":"D10-SITE","start_date":"2026-07-04","orders":500,"items":50,"min_qty":1,"max_qty":10,"sales_days":120,"forecast_weeks":0,"seed":1}'
curl -fsS --json "$demand" "$api/demo/demand" | curl -fsS --json @- "$api/import" | jq
kill "$pid"
wait "$pid" || true
trap - EXIT
psql -X -v ON_ERROR_STOP=1 -c 'create database measure_new template measure_old'
DATABASE_URL=$base/measure_new $new/wamn-mrp migrate
for v in old new; do
psql -X -v ON_ERROR_STOP=1 measure_$v -c 'analyze' -c 'select max(version),bool_and(success) from _sqlx_migrations' -c 'select (select count(*) from item),(select count(*) from sales_order),(select count(*) from sales_order_line),combine_days from system_setting'
done
```

Check for versions 37 and 45 in that order. Save this as settings.json.

```json
{"start_date":"2026-07-04","days":30,"warm_up_days":0,"trials":4,
 "policies":[{"name":"base"},{"name":"group 1","combine_days":1},
 {"name":"group 14","combine_days":14},{"name":"group 30","combine_days":30}]}
```

Run the following once. Make sure the time executable on PATH is GNU time. Collect load averages, free memory and process CPU ticks from procfs. Sample memory.current and cpu.stat in the PostgreSQL container control group.

```bash
for v in old new; do
  export DATABASE_URL=$base/measure_$v
  psql -X measure_$v -c 'CHECKPOINT'
  systemd-run --user --scope -p MemoryMax=36G -p MemorySwapMax=0 \
    timeout 1800 time -v -o "$v.time" "${!v}/wamn-sim" run --input settings.json \
    >"$v.out" 2>"$v.err"
done
```

Compare start_data before interpreting the results. Read both run rows and the new case keys. For each public table whose name starts with sim_, count its rows and read pg_total_relation_size. Use the order and exclusions above for each old table. Pass each COPY stream to sha256sum.
