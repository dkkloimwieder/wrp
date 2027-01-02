# Available to promise and capable to promise

D0 means today in the snapshot. Give answers through the display horizon, including its last day. Protect all snapshot needs even beyond the calculation horizon. Keep each item, site and demand pool separate.

## Available to promise (ATP)

ATP is the number of units that can leave on a day without causing a shortage for an existing need that day or later. It never falls below zero. A shortage carries forward until receipts cover it.

Start with usable stock. Add open purchases, jobs, transfers and firm planned orders on their real available dates after processing. Count overdue receipts today. Leave out blocked stock and receipts with no known date. Use projected dates from the normal MRP plan, including delays from missing parts. Ignore unknown arrivals. Subtract sales, parts of open orders and outbound transfers. Apply reservations once to both sides. Ignore forecasts. Use the stock that expires first. A lot stays usable through its last day. Units that would expire unused can leave before then.

For a kit sale beyond the calculation horizon, choose the kit source as MRP does on the last calculation day. Charge the parts on the actual sale date. For example, a D35 receipt can cover a D40 sale even when calculation stops at D30. For an open order, charge its parts on the scheduled need date from MRP, including parts inside kits.

By default count no new orders. With count_planned_orders, set forecast quantities to zero so that sales keep their parent references. Include projected receipts and their part and transfer needs. Protect safety stock only in the common pool each day unless promise_safety_stock is true. Both options default to false.

All days are open. Each answer holds until the next change.

|Case|Inputs|ATP|
|---|---|---|
|a|Stock 10, buy 20 D5 and 10 D12, sell 8 D2 and 15 D8|2 D0, 7 D5, 17 D12|
|b|As a with safety stock 3|0 D0, 4 D5, 14 D12|
|c|Stock 5, sell 8 D4, buy 10 D6|0 D0, 7 D6|
|d|Sell 5 D10, minimum 8, lead 2 days|0 throughout, counting plans 3 D10|
|e|Stock 10, forecast 10 D5|10 D0|
|f|Stock 10 includes 4 reserved for a sale of 4 D9|6 D0|
|g|30 bolts, a job needs 12 D3|18 D0|
|h|Purchase of 5 due two days ago|5 D0|
|i|Stock 5 plus 10 usable through D6, sell 8 D4|7 D0 through D6, 5 D7|
|j|Open job for 5 gears D2 to D4, part arrives D7|0 D0, 5 D9|
|k|Stock 10, horizon 30, sell 6 D40|4 D0|
|l|Project stock 5, common safety stock 3|5 D0|

## Capable to promise (CTP)

Run MRP with capacity on a copy with the new sale. Missing capacity is an error. Keep no plan or state after the answer. Take lines in order. Report ATP at the requested date before adding each line. Use today for past requests and report no ATP outside the display horizon. Keep each accepted line firm at its date for the next line. Omit rejected lines.

Start on the requested date or today, whichever is later. Skip closed days at the selling site except the requested date itself. CTP tries each eligible date in order. Check firm lines and releases with open units in the selected subsidiary. Ignore fully shipped sales and sales outside the run. Count each remaining firm sale beyond the calculation horizon once per request and skip its date check. A firm sale can have a parent. A separate sale that names a kit as its parent cannot delay the kit. ATP and CTP use only the parts from the kit expansion. Those parts keep the original demand reference, even inside nested kits. Count each sale as ready when all its own parts are ready.

A date is good only when all four rules hold.

1. The supplies pegged to the new sale cover it in full by that day. Use real arrival dates. A missing date gives no proof of coverage. A kit waits for its last part. Refuse any planned make lot behind the new sale without a rated route, even if a similar lot existed before. Name the item and BOM revision.
2. Each firm sale stays covered by its own date or its previous coverage date, whichever is later. If its previous coverage is unknown, require proof by its own date. Other sales may move. MRP never changes a promised date.
3. Unless promise_safety_stock is true, compare daily closing stock of the sold item with and without the sale using real receipts and actual needs. Exclude forecasts from stock use. Where stock was below safety stock, it may fall no further. Else it must stay at or above safety stock.
4. Follow pegs from the new sale and each firm sale through every level. Each planned job and transfer must have all inputs by release. An unknown arrival is late. Count open and firm orders at projected availability and stop there. Ignore other sales. If a firm sale already had late parts, check only rule 2 for that sale. Accept an order with late parts at its projected date if a matching order already had late parts. Match item, site, source, quantity, MRP start and due dates and release date. Use each match once and check each shared order once.

A shared job still has to pass for the new sale even when a firm sale is exempt. A refusal names an unrated lot if one prevented an offer. Otherwise it means no day passed through the display horizon. Check positive safety stock through the calculation horizon. For an open order with no outgoing peg, use its settled input dates in the same MRP projection.

A gear takes 2 hours on the press and 2 bolts. One station has 8 hours each day at 100 percent load. Buy bolts in 3 days. Start with 100 bolts and no gears unless stated. Order lot for lot without grouping. Set `combine_days` to 0 for every item in both tables.

|Case|Inputs|Answer|
|---|---|---|
|a|Stock 10 gears, sell 6 D2|D2, no order|
|b|Sell 4 D0|D1|
|c|Sell 6 D0|D2|
|d|Sell 4 D0, job books 8 or 5 hours D0|D2 both|
|e|Sell 4 D0 at 50 percent load|D2|
|f|4 gears and 6 bolts, sell 10 D0|D5, ATP 4|
|g|As f with press full D3 and D4|D7|
|h|As f for D10|D10|
|i|No bolts, sell 10 bolts D0|D3|
|j|Make at main, transit 4 days to east, sell 4 D0|D5|
|k|Firm sale 4 D3, sell 12 D3|D4, firm sale on time|
|l|Buy in 30 days, stock 10, old sale 10 D20, sell 10 D5|D30 if firm, D5 otherwise|
|m|As l with 10 days and firm sale|D5, firm sale on time|
|n|Buy in 30 days, no stock, firm sale 10 D10 covered D30, sell 5 D10|D30|
|o|Buy in 2 days, stock and safety stock 3, sell 3 D0|D2, or D0 with promise_safety_stock|
|p|Buy in 5 days, stock 10, two sales of 10 D1|D1 then D5|
|q|Buy in 30 days, horizon 20 days, no stock|No date within horizon|
|r|Gear without rate|Requested date from stock, otherwise no date with item and revision. Missing capacity gives an error|
|s|As a with one firm sale beyond the calculation horizon|D2, one skipped|
|t|No rate or stock, old sale 4 D10, sell 4 D20|No date, name gear and revision|
|u|Kit of one gear and one bolt, only gear in stock, sell one D0|D3|
|v|Gear minimum 10, lead 2 days, no stock of either item, flexible sale 4 D1, sell 6 D20|D20, no extra gear order|

## Firm sales

A user can firm or unfirm sales lines and releases together. Save all changes or none.
Reject unknown or closed sales. A firm line needs a promised date.
Store the time of firming in `firmed_at`. Clear it to unfirm.
Use `sales_line_date` for each line. While firm, its date is always `promised_at`, even when `sales_date` is requested.
A release keeps `scheduled_at` and can be firm only at that date.
Return the firm sales beside the snapshot for CTP. Saved plans keep their dates.
MRP gives firm sales no priority. Firming a sale leaves its jobs alone.

To change the item, pool, unit, quantity or promised date of a firm line, unfirm it first.
Refuse an import that changes any of these values and name the order and line numbers.
Accept the same values and allow closing. A clear removes firm sales too.

## Check and accept

Check new lines with item, site, quantity and date, or existing open lines.
For an existing line use the open quantity and requested date, falling back to the promised date.
Refuse firm lines and explain why a line with releases cannot take a new date.
Remove all existing lines in the request and their reservations before checking any line.
Put them back one at a time in request order, each with its reservations.
Use normal MRP settings with capacity always on. Keep the daily CTP search.
Return the requested date, free units then and the offer or reason for each line.
Report calculations, elapsed time and skipped firm sales for the request. A check writes nothing.

Accept only existing lines. With a date, try just that date and return HTTP 409 if it fails.
Otherwise take the first good date. Save `promised_at` and `firmed_at` together for every line or save nothing.
Lock planning control and then the lines before saving. If the firming counter or a line has changed since extraction, return HTTP 409 without writing.
Allow only one check or acceptance per database at a time. Return HTTP 409 to a second request.
Keep no state after the response.

## Interfaces and demo

Document POST actions `/api/promise/check`, `/api/promise/accept`, `/api/promise/firm` and `/api/promise/unfirm` in OpenAPI.
Show `firmed_at` on reads of lines and releases.
Provide the same actions under `wamn-mrp promise`.
The command `wamn-mrp promise open` takes open lines without a promise that are not firm.
Read one snapshot, process orders by number and save each order separately.
If any line lacks an offer, leave the order unchanged and list it.
Demo sales should set only `requested_at` and leave `promised_at` null. The demo instructions then run `wamn-mrp promise open`.

## Hand cases for stored promises

Use the gear above with 2 hours and 2 bolts per gear, one press open 8 hours every day at 100 percent load, 100 bolts and no gears unless stated.

|Case|Action|Result|
|---|---|---|
|A|Accept 4 gears for D0, then 4 more for D0|First firm D1, second firm D2, first stays D1|
|B|Request D0, promise D2, firm with sales_date requested|MRP needs D2, then D0 after unfirming|
|C|Check 4 for D0, then accept another 4 for D1|First offer D1, accepting it at D1 now returns 409 and writes nothing|
|D|Run open for two orders of 4 each for D0|D1 and D2, both firm|
|E|One order for 4 gears and an item without stock or a rated route|No offer for that item, nothing saved for the order|
|F|Stock 10 gears, reserve 4 for a line of 4, firm sale of 6 D0|Check the reserved line for D0 gives D0|
|G|Turn plan_capacity off, request 4 for D0|D1|
|H|Import a different promised_at for a firm line|Refused|
|I|Check a date|No row in any table changes|
