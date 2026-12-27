-- Everything of the catalog that goes with the items in clear_item, and the orders that name it.
ANALYZE clear_item;

-- A product goes if an active line of its BOM uses a deleted item. MRP reads the same states.
-- Without the product, a plan would make it without the part and nobody would see it.
WITH RECURSIVE needs AS MATERIALIZED (
    SELECT DISTINCT r.bom_id, l.item_id FROM bom_operation_line l
    JOIN bom_operation_line_type t ON t.id = l.type_id AND t.code = 'input'
    JOIN bom_operation_line_status ls ON ls.id = l.status_id AND ls.code = 'active'
    JOIN bom_operation o ON o.id = l.bom_operation_id
    JOIN bom_operation_status os ON os.id = o.status_id AND os.code = 'active'
    JOIN bom_revision r ON r.id = o.bom_revision_id
    JOIN bom_revision_status rs ON rs.id = r.status_id AND rs.code = 'active'
    WHERE l.item_id IS NOT NULL
), makes AS MATERIALIZED (
    SELECT bom_id, item_id FROM bom_item
    UNION
    SELECT bom_id, item_id FROM item_source WHERE bom_id IS NOT NULL
), gone (id) AS (
    SELECT id FROM clear_item
    UNION
    SELECT m.item_id FROM gone JOIN needs n ON n.item_id = gone.id
    JOIN makes m ON m.bom_id = n.bom_id
)
INSERT INTO clear_item SELECT id, false FROM gone ON CONFLICT DO NOTHING;
ANALYZE clear_item;

-- After the products, a BOM is left only if it still makes another item.
CREATE TEMP TABLE clear_bom (id uuid PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_bom
SELECT m.bom_id FROM (SELECT bom_id, item_id FROM bom_item
                      UNION SELECT bom_id, item_id FROM item_source WHERE bom_id IS NOT NULL) m
LEFT JOIN clear_item c ON c.id = m.item_id
GROUP BY m.bom_id HAVING bool_and(c.id IS NOT NULL);

-- An inactive revision with a deleted item goes completely. Nobody can activate it again.
CREATE TEMP TABLE clear_revision (id uuid PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_revision
SELECT r.id FROM bom_revision r JOIN clear_bom b ON b.id = r.bom_id
UNION
SELECT r.id FROM bom_operation_line l JOIN clear_item c ON c.id = l.item_id
JOIN bom_operation o ON o.id = l.bom_operation_id JOIN bom_revision r ON r.id = o.bom_revision_id
JOIN bom_revision_status s ON s.id = r.status_id WHERE s.code <> 'active';

CREATE TEMP TABLE clear_bom_operation (id uuid PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_bom_operation
SELECT o.id FROM bom_operation o JOIN clear_revision r ON r.id = o.bom_revision_id;
CREATE TEMP TABLE clear_bom_line (id uuid PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_bom_line
SELECT id FROM bom_operation_line WHERE bom_operation_id IN (SELECT id FROM clear_bom_operation)
    OR item_id IN (SELECT id FROM clear_item);
CREATE TEMP TABLE clear_source (id uuid PRIMARY KEY) ON COMMIT DROP;
INSERT INTO clear_source
SELECT id FROM item_source WHERE item_id IN (SELECT id FROM clear_item)
    OR bom_id IN (SELECT id FROM clear_bom) OR bom_revision_id IN (SELECT id FROM clear_revision);

-- An order goes completely, also if only one of its lines names a deleted item.
INSERT INTO clear_order
SELECT 'sales', sales_order_id FROM sales_order_line WHERE item_id IN (SELECT id FROM clear_item)
UNION
SELECT 'forecast', id FROM demand_forecast WHERE item_id IN (SELECT id FROM clear_item)
UNION
SELECT 'purchase', purchase_order_id FROM purchase_order_line
WHERE item_id IN (SELECT id FROM clear_item)
UNION
SELECT 'transfer', transfer_order_id FROM transfer_order_line
WHERE item_id IN (SELECT id FROM clear_item)
UNION
SELECT 'work', id FROM work_order WHERE item_id IN (SELECT id FROM clear_item)
    OR bom_id IN (SELECT id FROM clear_bom) OR bom_revision_id IN (SELECT id FROM clear_revision)
UNION
SELECT 'work', work_order_id FROM work_order_operation
WHERE bom_operation_id IN (SELECT id FROM clear_bom_operation)
UNION
SELECT 'work', o.work_order_id FROM work_order_operation_line l
JOIN work_order_operation o ON o.id = l.work_order_operation_id
WHERE l.item_id IN (SELECT id FROM clear_item)
    OR l.bom_operation_line_id IN (SELECT id FROM clear_bom_line)
UNION
SELECT 'firm', id FROM mrp_firm_planned_order WHERE item_id IN (SELECT id FROM clear_item)
    OR item_source_id IN (SELECT id FROM clear_source)
    OR bom_id IN (SELECT id FROM clear_bom) OR bom_revision_id IN (SELECT id FROM clear_revision)
UNION
SELECT 'firm', firm_planned_order_id FROM mrp_firm_planned_order_line
WHERE item_id IN (SELECT id FROM clear_item)
UNION
SELECT 'firm', firm_planned_order_id FROM mrp_firm_planned_order_load
WHERE bom_operation_id IN (SELECT id FROM clear_bom_operation);
