# WAMN — Operational Base Schema Catalog

**Status:** PROPOSED v0.101 — supersedes v0.96–v0.100; aligned to WAMN `main` at `4c0a37f` (2026-11-26) and MRP Engine Specification v2.3; includes hierarchical `subsidiary`, unified `location` hierarchy (retiring `facility`), `demand_pool`, `allocation`/`allocation_line` hard reservations, agreed text inventory IDs, and integer lookup-key naming; logical schema, not DDL.  
**Scope:** Complete operational base models for legal/financial hierarchy, master data, stock pools, hard allocations, orders, warehouse, production, builds, inter-site/intercompany transfers, and inventory. This catalog supersedes older warehouse/execution table layouts in the v0.20 architectural draft. MRP-specific planning tables (`calendar`, `item_planning_policy`, `item_source`, `demand_forecast`, `mrp_planning_control`, `mrp_commitment`, `mrp_commitment_line`, `mrp_*`) live in a separate `wamn_mrp` package. Shipment/load, counting detail, quality, outside processing, and other undesigned features remain outside scope.

## Conventions

- Columns use singular `snake_case`; independent application records normally use `id uuid` as PK. In `inventory` and `lot`, a sequence generates a permanent text `id` as the only number. For other models, `number` is a stable business identifier; document, planning, and execution line/operation records generally use hierarchical, parent-prefixed `number` values. The immutable `inv_trx_line` is an exception: its hierarchical display number is derived rather than stored. `line_number` uniquely identifies a line or operation within its immediate parent. For BOM and work-order **planned** operations, increasing `line_number` additionally defines strict operation-precedence order; other line numbers do not imply dependencies.
- **Directional names:** Source/destination qualifiers precede the underlying field name: `src_location_id` / `dst_location_id`, `src_site_location_id` / `dst_site_location_id`, `src_parent_inventory_id` / `dst_parent_inventory_id`, `src_demand_pool_id` / `dst_demand_pool_id`, and `src_quantity` / `dst_quantity`. All reference-column names end in `_id`. On planned/actual warehouse lines, these qualify movement endpoints; on inventory effect lines, they describe before/after state.
- **Record identifiers:** **Preferred strategy:** UUIDv7 uniformly for independently identified application records, including business documents and lines, master data, warehouse/production executions, and `inv_trx`/`inv_trx_line` (`DEFAULT uuidv7()` on PostgreSQL 18), optionally pre-generated for atomic/idempotent commands. **Second choice:** `bigint` uniformly for those independently identified records if storage measurements justify changing the overall strategy, rather than selecting UUIDv7 versus `bigint` by model category. This is a preference ranking, not a proposal to change the current columns: the catalog retains UUID PKs. Established exceptions under either strategy are composite-key bridges, integer type/status lookups, platform-owned records, and the permanent text keys `inventory.id` and `lot.id`. Every FK to either key uses `text`. Other existing UUID FKs remain UUID. Text values (including PostgreSQL varchar) are supported by the current scalar mapping, but generated model CRUD still admits only UUID, int4 and int8 keys. Support for text-key CRUD and the `uuidv7()` default expression remains an implementation dependency; application-generated UUIDv7 values do not require that default.
- **Inventory identity and display:** Generate `inventory.id` inside the creating transaction using the configurable `inventory` sequence, without `reset=` or `per=`. The value is a nonempty ASCII identifier of at most 64 characters, enforced by a length/format constraint on `text` rather than a declared varchar length, unique by PK and never renumbered; pattern changes affect future IDs only and must preserve uniqueness and length. UI/client metadata labels `inventory.id` **Inventory Number**; there is no second key or number lookup. Composite containment identities use the same key convention.
- **Internal bridges:** A relationship row uniquely identified by its members uses a composite primary key of the relationship FKs (including its role/type discriminator where the same members can have different roles). It has no separate `id`; flags such as `active` or `is_primary` do not require a surrogate. These tables are maintained through relationship-aware operations rather than assuming WAMN generated CRUD with a single `id`. If a future relationship needs independent row identity (for example, to distinguish *multiple distinct rows for the same member tuple*), use an explicitly justified surrogate `id` consistent with the selected general-purpose key strategy, while retaining relevant business uniqueness rules; none of the current bridge tables adopts that exception. Operational assignment/execution rows, owned address records, document snapshots, allocation lines, and transaction/requirement lines remain independently identified records, not simple bridges.
- **Number generation:** Only fields marked **platform sequence** use WAMN transactional numbering, initially named for their model. The platform stores patterns in `platform.number_sequence` keyed by `(app, name)` and renders numbers through the guest SQL numbering library within the posting transaction; rollback does not consume a number. The `inventory` and `lot` sequences supply `inventory.id` and `lot.id` respectively. Call the sequence in the command that creates the row. Current generated numbered-field declarations do not admit a primary-key field. Master-data numbers are business identifiers, not mandatory sequences. `line_number` is unique within its parent; PO/SO `release_number` is unique within the order line. Neither local number uses a platform sequence. Where a child persists `number`, it appends `-<line_number>` to the parent number; PO/SO releases append `-<release_number>`. `inv_trx_line` does not persist `number`: its display label may be derived as `inv_trx.number` + `-<line_number>`; `inv_trx_line.id` is its API/integration identity. A BOM revision number combines BOM number, site location number, and site-scoped revision (e.g. `BOM100-PLANT1-A`); its descendants inherit that prefix. Formatted numbers are unique and stable under ordinary operations; parent references and embedded ancestor numbers are not silently changed. Administrative renumbering or reparenting of **mutable business records** must preserve uniqueness and reconcile affected hierarchical numbers and references with an audit trail. Even administrators cannot change `inventory.id` or `lot.id`. Immutable ledger effects reference `inventory.id`. Neither table has a separate `number` column. For other models, business `number`s are display/lookup identities, never FKs. Relationships reference each model's PK: normally UUID, text for inventory and lots, integer for type/status lookups, or the applicable composite or platform-owned key. Only planned BOM/WO operations use `line_number` for prerequisite ordering.
- `?` means nullable; PK/UQ/FK identify established keys and relationships. **Boolean columns are never nullable**: use `boolean NOT NULL` with an explicit default where applicable, not a NULL third state. `numeric` is exact-decimal; precision/scale and physical DDL are not specified except where bounded for MRP compatibility (`numeric(18, 6)` / `numeric(7, 6)`). Timestamps are `timestamptz`.
- Domain classifications use `type_id` and statuses use `status_id` as **integer FKs** to the corresponding lookup table's `id integer` PK. Lookup `id` is database-generated (`GENERATED BY DEFAULT AS IDENTITY`); stable, unique `code` values carry semantic identity and seeds resolve by code rather than hard-coded numeric IDs. Lookup display text is `name`, never `label`. The `unit_of_measure_type` family uses its own UUID `id`; `unit_of_measure.uom_type_id` references that family rather than an integer classification lookup.
- **Common audit:** Business/master records use `created_at timestamptz`, `created_by uuid`, `updated_at timestamptz`, `updated_by uuid` unless they are pure link/lookup records. Declare the selected reserved columns and retention in the relation owner's `audit_log`; WAMN installs compiler-generated history SQL migrations and stamp triggers. Stamps use `transaction_timestamp()` and the principal bound to the transaction (`platform.tx_identity`, read through `wamn_authority.current_principal_id()`); they are server-owned, not supplied by request payloads. Actor UUIDs identify the executing `platform."user"` principal (human, service or platform), but **stamp actor columns do not carry FKs** under the platform contract. The explicit `employee.user_id` business relationship is separate. **Common memo:** Transactional records include `memo text?`. These fields are omitted below.
- **Audit-history policy (planned):** Mutable business records, including posted documents/lines, inventory identities, and inventory-to-business-line bridges, retain authoritative change history. Current platform history retains full INSERT/DELETE row images. The proposed sparse encoding should omit NULL-valued fields in those images; UPDATE deltas must preserve explicit NULLs and the previous/new values of changed fields. Historical reconstruction must remain valid across schema changes. Retention must preserve the required audit history (`unlimited` or an equivalent durable archive). This is a platform history-format change, not an application field. `inv_trx` and `inv_trx_line` instead declare `audit_log.retention = "none"`: their committed ledger entries are themselves the permanent posting record. Retention and stamp-column selection are independent; retain the recording/actor stamps needed for attribution even when no separate row-change log is kept.
- **Administrative correction:** Privileged administrators may edit business documents (including posted builds, receipts, fulfillments, and lines), subject to an audit trail. A change affecting inventory must atomically post a **new** adjustment inventory transaction and reconcile inventory balances, document totals, and quantity-bearing lookup bridges; original ledger rows are never modified. An edit that does not affect inventory needs no adjustment. Corrections must respect subsequent stock movements and cannot silently violate referential or quantity integrity. Detailed correction workflows are deferred.
- **Selective concurrency:** Mutable models that expose stale-client/optimistic-concurrency checks may include `row_version bigint NOT NULL DEFAULT 1`, maintained by authorized update operations. This is not a universal audit field and is not required on immutable inventory-ledger rows or simple lookups. Model-level adoption is determined when its API mutation contract is defined.
- **Materialized operational state:** Cumulative received/fulfilled/consumed quantities on purchase, sales, transfer, receipt, fulfillment, and work-order operation lines, `work_order.built_quantity`, `allocation_line.consumed_quantity`, and current `inventory.quantity` are operational values maintained by authorized business/inventory transactions, not independently edited client totals. Transfer in-transit quantity is the compatible-UOM difference between dispatched and received quantity on its line. Each posted `build.completed_quantity` contributes to `work_order.built_quantity` after conversion to the work-order UOM. A build line records its own absolute `expected_quantity` and actual `quantity` for an input or output; expected consumption and output must not automatically be scaled to good completed quantity when yield or scrap differs. The immutable inventory ledger supports quantity reconciliation; business-record audit history preserves document corrections. Materialized totals replace neither.
- **Inventory business-line lookups and manufacturing state:** `inventory_receipt_line`, `inventory_fulfillment_line`, and `inventory_build_line` connect inventory identities to the business lines they participate in. Each bridge retains the cumulative attributed `quantity` in the inventory identity's UOM, not its current balance. They support operational lookups without scanning `inv_trx_line` and are maintained with posting; earlier associations survive subsequent movements. Inventory effects independently retain business-line attribution and detailed history. `inventory.work_order_operation_id` identifies the last producing/advancing manufacturing stage, and `inventory.bom_revision_id` the applicable manufacturing definition; authorized changes to either are reflected in the before/after inventory effects.
- **Common external identity:** An independently imported record uses `external_system_id? uuid` (FK → `platform.external_system.id`) plus `external_id? text`, with **UQ `(external_system_id, external_id)` within its model** for populated pairs; `external_id` requires `external_system_id`. These common columns are omitted from definitions unless explicitly shown. `platform.external_system` is an identity-only, platform-managed relation **owned by the project database**, with `id uuid PK` and immutable unique `name`; it stores neither protocol nor parameters. Multiple connections may reach the same external system through their optional `external_system_id` FK, so provenance never uses connection, credential, generation, or integration type. Application access is read-only; platform administration creates/deletes the identity, and existing application provenance FKs prevent deletion while referenced. Parent-local subordinate identifiers (currently `build_line.external_id`) remain qualified by their parent, not by a claimed globally unique external-line identity.
- **Integration and connection boundaries:** The system database owns the integration **type and version catalogs** (`registry.integration_type`, `registry.integration_type_version`). The project database owns named `platform.connection` rows with integration type, auth type, optional external-system link, target, active generation, service principal and `active` flag; immutable `platform.connection_generation` rows hold parameters and credential references. `platform.credential` and OAuth state are platform-owned; secrets are not operational data. The old `registry.integration`/`platform.integration` instance model and release-scoped catalog binding tables are removed. `wamn.k` declares a connection alias, one required WIT `interface`, and read/write mode per requirement; `catalog.connection_requirement` records the declaration. `env.yaml` and the system registry (`registry.env_app_connection`, `registry.env_integration`) own the application-alias binding and version selection. Compatible interface and authorized active binding are required for component use: an operational FK is not a capability grant. Connection deactivation stops new use without changing its identity or historical provenance. Operational tables do not own credentials, parameters, integration versions or bindings.
- A model may use its own `active` flag instead of a status lookup. Inventory uses the same ordinary integer-keyed status lookup convention as other models; `status_id` selects one status code, with no bitmask or bitwise semantics. No extra inventory flags column is introduced.
- **Inventory structural classification:** `inventory_type` has a `composite boolean NOT NULL` classification (`false` for individual stock/WIP, `true` for containment identities). Every `inventory.composite` must match its type. Ordinary reclassification stays within the same structural class; administrative corrections must preserve the consistency of the resulting containment, item/UOM, and type relationships.
- **Subsidiary & unified location hierarchy (3-tier movement model):** `subsidiary` models the hierarchical legal and accounting consolidation tree above operational sites (aligned with NetSuite OneWorld). `location` unifies top-level financial/planning sites (`site = true`, retiring the separate `facility` table) with physical warehouse zones, aisles, and bins (`site = false`). Every `location` carries `subsidiary_id`, `parent_location_id?`, and `site_location_id`. Three deterministic movement classes result:
  1. **Physical move (`src.site_location_id = dst.site_location_id`):** Executed via `warehouse_order` / `inv_trx`; crosses no financial boundary.
  2. **Intra-subsidiary transfer (`src.site_location_id <> dst.site_location_id`, same `subsidiary_id`):** Requires a `transfer_order` (source `fulfillment` → `in_transit` → destination `receipt`), even if the two sites share one physical building.
  3. **Intercompany transfer (`src.subsidiary_id <> dst.subsidiary_id`):** Crosses legal/accounting entity boundaries.
- **Item quantity UOM type:** Every item explicitly declares `uom_type_id uuid FK → unit_of_measure_type.id`, independent of whether it is inventory-tracked. Every UOM used to express that item's quantity—master defaults and transactional, planned, executed, and inventory quantities—must belong to that item's UOM type, always, not only at posting. `item_type.inventory` determines whether the item is inventory-tracked: `true` requires `stock_uom_id` of the declared type, and `false` requires `stock_uom_id = NULL`. Different units within the type are allowed when a valid conversion is defined; cross-type item-quantity conversions are not supported. `item.weight_uom_id` describes unit weight, not an item quantity, and non-item resources (such as labor time) retain their own units.
- **UOM definition stability:** A unit's `uom_type_id`, `base` designation, and `conversion_rate`, and the family's selected base unit, are immutable once adopted. Used units may be deactivated (`active = false`) for future selection, not redefined or deleted; historical references and conversions remain valid. This does not choose the inventory storage unit.
- **Reusable manufacturing definitions:** A `bom` is independent of both item and site. `bom_item` associates eligible produced items; `bom_site` associates sites (`location.site = true`) and records whether their approval is active. Each `bom_revision` belongs to an existing `(bom_id, site_location_id)` association, which remains in place after approval is deactivated, and defines that site's concrete work centers, optional locations, operations, and standard inputs. The BOM and its revisions declare no shared production-output UOM: when applying the BOM, the selected item and work-order UOM choices determine how standard quantities and rates are interpreted. At work-order generation, the site association must be active, its item must be associated through `bom_item`, and its site must match the revision's site. If several eligible BOMs/revisions exist, selection is explicit or follows a separately established rule; no implicit work-center substitution. Work-order operations/requirements are independent planned snapshots, not edits to BOM templates; optional BOM operations can be omitted or retained during work-order generation.
- **Operation dependencies (initial scope):** Operations within each BOM revision form a single strict prerequisite chain in ascending `bom_operation.line_number`: the first has no predecessor, and each later operation depends on the immediately preceding one. Generation copies the applicable operations into an independent `work_order_operation` plan, whose ascending `line_number` defines the predecessor chain after any optional operations are omitted or new operations inserted. A retained optional operation may be marked `bypassed` by an authorized planning/execution decision; this satisfies sequencing for the next operation without treating the bypassed operation as completed or erasing any existing execution or inventory effects. No explicit operation-dependency bridges, parallel branches, or configurable sequence graph are modeled now. This is the planned manufacturing route; `line_number` on warehouse operations, assignments, and actual execution records does not by itself introduce dependencies between those records. Configurable sequencing/branching and conditional automatic operation selection are deferred.
- **BOM operation lineage and plan independence:** `work_order_operation.bom_operation_id` and `work_order_operation_line.bom_operation_line_id` are optional source references, not synchronization constraints. A populated source operation must belong to the work order's selected BOM revision; a populated source line must belong to that revision and, when the parent work-order operation has BOM lineage, to its referenced BOM operation. Manually added work-order operations/lines need no BOM source FK. Planned work centers, locations, quantities, rates, inputs and optionality may be changed independently of the BOM, subject to site and item/UOM compatibility rules. Actual executions and committed inventory effects are not rewritten by such plan changes.
- **Revision ownership:** A specified item revision (`item_revision_id`, including `required_item_revision_id` and directional `src_`/`dst_item_revision_id`) must belong to the associated item, identified on the record itself or through its relevant parent, planned line, or referenced inventory identity. An item revision cannot be used without a resolvable associated item. For example, `work_order.item_revision_id` must belong to that work order's `item_id`; inventory effect revisions must belong to the affected inventory identity's item. Where both a BOM and BOM revision are specified, directly or through the owning work order, the revision must belong to that BOM. These ownership rules apply in addition to individual FKs; enforce with suitable constraints or authorized operations without prescribing the physical mechanism here.
- Item stock (where applicable), purchase, sales and consumption UOMs are defaults; purchase, sales and consumption defaults are optional and may be absent when not applicable. Each transactional quantity uses its recorded UOM, even if the item has no corresponding default. Only one UOM is specified on any one PO/SO line. `unit_of_measure.conversion_rate` applies only to globally fixed conversions within compatible UOM families; item-dependent package quantities (e.g. different counts per BOX for different items) require item-specific definitions and remain deferred. One stable application currency is assumed. Effective-date fields, when used, occur as `effective_at?` / `expiration_at?` pairs.
- **Order and transfer site consistency:** For purchase/sales documents, `receipt.site_location_id` matches its purchase-order site, and `fulfillment.site_location_id` matches its sales-order site. For a transfer order, its fulfillment occurs at `src_site_location_id` and its receipt at `dst_site_location_id`; both documents link to the same transfer order but are **distinct postings**. Every `receipt_line.location_id` belongs to the receipt site (`location.site_location_id = receipt.site_location_id`), and a populated `fulfillment_line.location_id` belongs to the fulfillment site. These cross-record ownership rules require constraints or authorized operations in addition to valid individual FKs. Cross-site receipt/fulfillment of a **purchase or sales order**, rather than an explicit transfer order, remains deferred.
- **Build posting versus production execution:** `work_order` plans production; `production_execution` reports work and resources; `build` records completed primary-product quantity. `build_line` records expected and actual input/output quantities. All inputs and accepted outputs have `stock = true`; only scrap outputs have `stock = false` initially. Scrap still creates inventory effects with a destination `inventory_status.active = false`. `build.completed_quantity` sums accepted output of the work-order item; `work_order.built_quantity` accumulates posted builds, potentially below or above planned quantity. Build input/output effects reference `inv_trx_line.build_line_id`; one physical consumption must not be posted twice. Whether production consumption can post independently before a build is deferred. The inventory ledger supports reconciliation.
- **Inter-site transfer posting:** A `transfer_order` plans movement between two distinct sites (`site = true` locations) in one project environment. A source-site `fulfillment` dispatches it, and a destination-site `receipt` accepts it; multiple partial dispatches and receipts are permitted. Every transfer receipt line identifies the particular transfer fulfillment line being received, so a receipt may be traced to a shipment and cumulative receipts cannot exceed dispatched quantity without an explicit discrepancy/correction action. In-transit inventory has `inventory_status.active = false` and is unavailable for ordinary picking at both sites. Under the current `inventory.location_id` rule, an in-transit identity may retain its last known source location while a protected `inventory_status` code `in_transit` excludes it from available stock; destination receipt moves/creates the appropriate inventory identity at a destination location. Partial transfers may require split identities. Transfer fulfillment is **not** terminal sales fulfillment. Site-local warehouse execution may support either leg, but one warehouse execution does not span sites. Detailed shipment/load custody and transit-loss policies remain deferred.
- **Assignment/execution site consistency:** A production assignment and execution must use the site of the work orders whose operations they serve. Actual production work centers and locations belong to the execution site; planned and actual work centers need not match. An executed warehouse operation must belong to a warehouse order at its `warehouse_execution.site_location_id`. Cross-site execution is outside this initial model.
- **PO/SO issuance:** `issued_at?` records formal order issuance, not document creation. It remains NULL while a purchase or sales order is a draft or awaiting approval. `created_at` already records creation; no separate `ordered_at` is modeled unless a distinct business event is established.
- PO/SO commercial terms, addresses and contacts are copied from master defaults at **document creation**, and the transaction copies can subsequently be edited independently. **Order source references:** Optional master-address/contact FKs provide navigation to the selected source, including after deactivation; they do not determine or update the independent order snapshots. The selected source address/contact must belong to the corresponding order vendor, customer, or site location. Source masters and contact associations are ordinarily deactivated rather than deleted; deletion must not cascade to orders, and referenced sources remain protected by their FKs. Exceptional removal or clearing of optional navigational references requires an explicit application decision, not automatic `ON DELETE SET NULL`.
- Only adopted identifiers/keys, required joins and essential access paths are stated. Referenced operational records normally use restrictive deletion rather than implicit cascades or nulling; preserve historical references and use explicit authorized deletion only where intended. This catalog intentionally omits exhaustive `CHECK` rules, FK index lists, physical migration choices and deferred business policies.
- **Deployment scope:** This catalog covers PostgreSQL-backed operational application models in WAMN cloud environments. Under the current architecture, edge applications are separately packaged without application database models. Deployment targeting belongs to package/release configuration where applicable; this catalog does not add a `targets` attribute to individual tables or preclude future edge persistence support.
- **Platform references and FKs:** The logical targets are `platform.external_system(id)`, `platform.connection(id)` and `platform."user"(id)`, all UUID keys in the same project database as the application; no tenant/project component belongs in these FKs. `platform."user"` now carries `issuer`, `sub`, `type` and `active`, with unique `(issuer, sub)`; application relationships use `id`, not the identity-provider subject or email. Actor stamps are not FKs. The compiler currently admits external application-schema FKs to **only** `platform.external_system(id)` and `platform.file(id)`, and the verification database supplies those keys. The required `employee.user_id` and `equipment_connection.connection_id` relationships remain logical requirements, not yet supported build-time platform references. Extend the explicit permitted-reference list, verification fixtures and migration REFERENCES privileges for these two UUID targets before realizing the full catalog in DDL; do not silently replace them with unconstrained UUIDs. No cross-database or general cross-schema FK feature is implied. Platform objects are not owned or recreated by the application package.

## Model index

**Legal, location, pools & business master data:** `subsidiary`, `location`, `location_address`, `location_contact`, `demand_pool`, `unit_of_measure_type`, `unit_of_measure`, `operation_requirement`, `item`, `item_revision`, `work_center`, `equipment`, `equipment_connection`, `vendor`, `customer`, `address_type`, `vendor_address`, `customer_address`, `contact`, `contact_type`, `vendor_contact`, `customer_contact`, `term`, `position`, `employee`.

**Hard allocations & orders / order-line scheduling:** `allocation`, `allocation_line`, `purchase_order`, `purchase_order_address`, `purchase_order_line`, `purchase_order_line_release`, `sales_order`, `sales_order_address`, `sales_order_line`, `sales_order_line_release`, `transfer_order`, `transfer_order_line`.

**Receiving, fulfillment, and warehouse:** `receipt`, `receipt_line`, `fulfillment`, `fulfillment_line`, `warehouse_order`, `warehouse_operation`, `warehouse_operation_line`, `warehouse_execution`, `warehouse_execution_operation`, `warehouse_execution_line`, `warehouse_execution_operation_employee`, `warehouse_execution_operation_equipment`, `warehouse_execution_event`.

**BOM, work orders, build posting, and production execution:** `bom`, `bom_item`, `bom_site`, `bom_revision`, `bom_operation`, `bom_operation_line`, `work_order`, `work_order_operation`, `work_order_operation_line`, `build`, `build_line`, `production_assignment`, `production_assignment_operation`, `production_assignment_operation_employee`, `production_assignment_operation_equipment`, `production_execution`, `production_execution_operation`, `production_execution_line`, `production_execution_operation_employee`, `production_execution_operation_equipment`, `production_execution_event`.

**Inventory and inventory effects:** `inventory`, `inventory_receipt_line`, `inventory_fulfillment_line`, `inventory_build_line`, `inv_trx`, `inv_trx_line`.

## Table definitions

### 1. Legal, location, pools & business master data

#### `subsidiary`

Hierarchical legal and accounting consolidation entity sitting above top-level `location` sites (aligned with NetSuite OneWorld).

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Subsidiary identity |
| `number` | text UQ | Subsidiary business number |
| `name` | text | Display name |
| `legal_name?` | text | Registered legal entity name |
| `parent_subsidiary_id?` | uuid FK → subsidiary.id | Parent subsidiary; NULL for root holding entity; acyclic |
| `tax_id?` | text | Legal entity tax identifier |
| `transactional` | boolean NOT NULL DEFAULT true | `false` for pure holding/consolidation rollup nodes |
| `elimination` | boolean NOT NULL DEFAULT false | Identifies intercompany elimination subsidiaries |
| `status_id` | integer FK → subsidiary_status.id | Subsidiary lifecycle |

**Note:** Only subsidiaries with `transactional = true` and `elimination = false` may own `location` sites or appear on operational orders.

#### `location`

Unified location hierarchy covering top-level financial/planning sites (`site = true`, retiring `facility`) down through zones, aisles, and bins (`site = false`).

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Location identity |
| `subsidiary_id` | uuid FK → subsidiary.id | Owning transactional subsidiary |
| `number` | text | Location code; globally unique for `site = true`, unique per `site_location_id` for children |
| `name?` | text | Descriptive location name |
| `type_id` | integer FK → location_type.id | Classification; carries `site`, `stockable`, `nettable` capabilities |
| `site` | boolean NOT NULL DEFAULT false | Structural boundary flag; composite FK `(type_id, site)` → `location_type(id, site)` |
| `parent_location_id?` | uuid FK → location.id | Immediate parent; NULL iff `site = true`; acyclic |
| `site_location_id` | uuid FK → location.id | Owning financial/planning site; equals `id` iff `site = true` |
| `status_id` | integer FK → location_status.id | Location state |
| `default_address_id?` | uuid FK → location_address.id | Optional default location-owned address (typically populated on sites or receiving docks) |

**Invariants:**
- `site = (parent_location_id IS NULL)` and `NOT site OR site_location_id = id` (at most one `site = true` boundary on any root-to-leaf path).
- Every child location inherits its parent's `subsidiary_id` and `site_location_id`.
- `UQ (site_location_id, number)` and partial `UQ (number) WHERE site = true` (keeps `bom_revision.number` like `BOM100-PLANT1-A` globally unambiguous).
- Movements where `src.site_location_id = dst.site_location_id` are physical warehouse moves (`warehouse_order`/`inv_trx`); movements where `src.site_location_id <> dst.site_location_id` require a `transfer_order`.

#### `location_address`

Editable address owned by one location (replaces `facility_address`).

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Location-address identity |
| `location_id` | uuid FK → location.id | Owning location (typically a `site = true` location or receiving dock) |
| `type_id` | integer FK → address_type.id | Address purpose |
| `name?` | text | Friendly address label |
| `addressee?` | text | Named recipient, company or department |
| `line_1` | text | Street/address first line |
| `line_2?` | text | Additional address line |
| `line_3?` | text | Additional address line |
| `city` | text | City/locality |
| `state?` | text | State/province |
| `postal_code?` | text | Postal code |
| `country_code` | text | Country code |
| `active` | boolean NOT NULL DEFAULT true | Whether this location address is active |

**Note:** Values belong to the location and are editable; records are not shared across owners. Allows two financial sites under one physical roof to share street-address values or attach dock-specific shipping addresses without polluting bin rows.

#### `location_contact`

Location-to-contact association with role and `is_primary`/`active` flags (replaces `facility_contact`).

| Column | Type / relationship | Description |
|---|---|---|
| `location_id` | uuid FK → location.id | Owning location |
| `contact_id` | uuid FK → contact.id | Contact person |
| `type_id` | integer FK → contact_type.id | Contact role |
| `is_primary` | boolean NOT NULL DEFAULT false | Primary location contact for the applicable role |
| `active` | boolean NOT NULL DEFAULT true | Association active |

**Note:** PK `(location_id, contact_id, type_id)`. Contact roles come from the shared `contact_type`; `is_primary` is scoped to the owning location and role.

#### `demand_pool`

Ownership bucket for inventory and supply/demand lines. Seeded with one default `'common'` pool (`is_default = true`) for single-pool POC deployments; supports project- or customer-ring-fenced stock without schema changes.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Pool identity |
| `number` | text UQ | Stable pool code, e.g. `COMMON`, `PRJ-1042` |
| `name` | text | Display name |
| `subsidiary_id?` | uuid FK → subsidiary.id | Optional owning subsidiary; NULL for cross-subsidiary/default pool |
| `type_id` | integer FK → demand_pool_type.id | Classification (`common`, `project`, `customer`) |
| `status_id` | integer FK → demand_pool_status.id | Lifecycle (extended with `active boolean NOT NULL`) |
| `is_default` | boolean NOT NULL DEFAULT false | Partial UQ: at most one default pool (`WHERE is_default`) |

#### `unit_of_measure_type`

Family of compatible units with one base unit.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | UOM-type identity |
| `code` | text UQ | Type code, e.g. `quantity`, `weight`, `volume` |
| `name` | text | Display name |
| `whole_units` | boolean NOT NULL DEFAULT false | True if each quantity in the base unit is a whole number for the items of this type. 0.5 dozen is allowed, because it is 6 each |

**Note:** This is a UUID-identified unit family, not an integer-valued `*_type` classification lookup.

#### `unit_of_measure`

Unit and its conversion rate relative to its type's base unit.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Unit identity |
| `uom_type_id` | uuid FK → unit_of_measure_type.id | Compatible unit family |
| `code` | text UQ | Unit code, e.g. `EA`, `DOZEN`, `KG`, `LB` |
| `name` | text | Descriptive name |
| `symbol?` | text | Optional display symbol |
| `base` | boolean NOT NULL DEFAULT false | Identifies this type's base unit |
| `conversion_rate` | numeric NOT NULL | Number of base units per one unit; `1` for the base unit |
| `active` | boolean NOT NULL DEFAULT true | Available for use |

**Note:** One base unit per type (`base = true`, `conversion_rate = 1`). For globally fixed conversions within a compatible type: converted quantity = source quantity × source rate ÷ destination rate. Base designations and conversion rates are fixed once adopted; deactivate a unit rather than redefining it. Item-dependent packaging (e.g. BOX) requires separate item-specific definitions and remains deferred.

#### `operation_requirement`

Shared classification for material and non-material production inputs.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Requirement identity |
| `code` | text UQ | Examples: material, labor, equipment, external_service, burden |
| `name` | text | Display name |

#### `item`

Inventory-tracked or non-inventory item and its quantity UOM type and default units.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Item identity |
| `number` | text UQ | Item business number |
| `name` | text | Item name |
| `description?` | text | Detailed item description |
| `reference_number?` | text | Alternate item reference |
| `weight?` | numeric | Unit weight |
| `weight_uom_id?` | uuid FK → unit_of_measure.id | Weight UOM |
| `uom_type_id` | uuid FK → unit_of_measure_type.id | Required item quantity UOM family, including for non-inventory items |
| `stock_uom_id?` | uuid FK → unit_of_measure.id | Default inventory and work-order quantity UOM; required when `item_type.inventory = true`, NULL otherwise |
| `purchase_uom_id?` | uuid FK → unit_of_measure.id | Optional default PO-line UOM |
| `sales_uom_id?` | uuid FK → unit_of_measure.id | Optional default SO-line UOM |
| `consumption_uom_id?` | uuid FK → unit_of_measure.id | Optional default production-consumption UOM |
| `type_id` | integer FK → item_type.id | Item classification; selected type determines inventory tracking |
| `status_id` | integer FK → item_status.id | Current item status |

**Note:** `item.uom_type_id` is the authoritative quantity-UOM family even when no stock UOM exists. The selected `item_type.inventory` flag determines whether `stock_uom_id` is required (`true`) or must be NULL (`false`). Purchase, sales, and consumption UOM defaults are optional for every item; for inventory-tracked items they may initially be populated from the stock UOM, while non-inventory items select applicable defaults independently. All item-quantity UOMs must belong to `item.uom_type_id`; the separate `weight_uom_id` measures unit weight.

#### `item_revision`

Engineering revision of an item, independent of BOM revisions.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Revision identity |
| `item_id` | uuid FK → item.id | Owning item |
| `revision` | text | Item revision label |
| `status_id` | integer FK → item_revision_status.id | Revision lifecycle |
| `description?` | text | Revision description |
| `effective_at?` | timestamptz | Effective period start |
| `expiration_at?` | timestamptz | Effective period end |

**Note:** UQ `(item_id, revision)`.

#### `work_center`

Production work center belonging to a site (`location.site = true`).

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Work-center identity |
| `site_location_id` | uuid FK → location.id | Owning site (`location.site = true`) |
| `number` | text | Work-center code within site |
| `name` | text | Display name |
| `type_id` | integer FK → work_center_type.id | Classification |
| `status_id` | integer FK → work_center_status.id | Status |

**Note:** UQ `(site_location_id, number)`.

#### `equipment`

Identified machine, vehicle, or device used in production or warehouse work.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Equipment identity |
| `number` | text UQ | Internal equipment number |
| `name` | text | Equipment name |
| `type_id` | integer FK → equipment_type.id | Equipment classification |
| `status_id` | integer FK → equipment_status.id | Equipment status |
| `site_location_id` | uuid FK → location.id | Owning/assigned site (`location.site = true`) |
| `work_center_id?` | uuid FK → work_center.id | Associated work center, if any |
| `location_id?` | uuid FK → location.id | Current or designated location, if any |
| `manufacturer?` | text | Manufacturer |
| `model?` | text | Manufacturer model |
| `serial_number?` | text | Manufacturer serial number |

**Note:** When specified, `work_center_id` and `location_id` must belong to `site_location_id`. Equipment is independent of its communication connections.

#### `equipment_connection`

Project-database-local association between equipment and a configured platform connection; records assignment, not authorization or connection configuration.

| Column | Type / relationship | Description |
|---|---|---|
| `equipment_id` | uuid FK → equipment.id | Connected equipment |
| `connection_id` | uuid FK → platform.connection.id | Project-local platform connection identity; not an external-system identity |
| `active` | boolean NOT NULL DEFAULT true | Whether this equipment-to-connection association is currently enabled |

**Note:** PK `(equipment_id, connection_id)`. Many equipment records may point to **one shared gateway connection** (for example, several Modbus units behind one TCP endpoint); multiple active associations per equipment are also permitted (e.g. separate protocols or purposes). The platform connection owns the gateway endpoint/authority, transport configuration and credential generations. The operational application owns per-equipment communication settings such as a Modbus unit ID and register mapping; it supplies the relevant device selector and operation arguments through the integration's WIT interface. The location/shape of that configuration is deferred (this bridge adds no settings columns or interface table). An active association records equipment-to-connection assignment, **not authorization**: the component must invoke a declared, compatible, active application binding. The explicit connection FK remains a compiler/verification prerequisite as described in the conventions.

#### `vendor`

Purchasing counterparty and its default commercial terms/addresses.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Vendor identity |
| `number` | text UQ | Vendor number |
| `name` | text | Display/business name |
| `legal_name?` | text | Legal entity name |
| `type_id` | integer FK → vendor_type.id | Vendor classification |
| `status_id` | integer FK → vendor_status.id | Vendor lifecycle |
| `account_number?` | text | Our account number at vendor |
| `tax_id?` | text | Tax identifier when applicable |
| `payment_term_id?` | uuid FK → term.id | Default payment term |
| `delivery_term_id?` | uuid FK → term.id | Default delivery term |
| `default_address_id?` | uuid FK → vendor_address.id | Primary/default vendor-owned address; purpose selection provisional |
| `default_remit_to_address_id?` | uuid FK → vendor_address.id | Default vendor-owned remittance address |

**Note:** Default terms and addresses populate purchase-order snapshots at order creation.

#### `customer`

Sales counterparty and its default commercial terms/addresses.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Customer identity |
| `number` | text UQ | Customer business number |
| `name` | text | Display/business name |
| `legal_name?` | text | Legal name if different |
| `type_id` | integer FK → customer_type.id | Customer classification |
| `status_id` | integer FK → customer_status.id | Customer lifecycle |
| `tax_id?` | text | Tax identifier when applicable |
| `payment_term_id?` | uuid FK → term.id | Default payment term |
| `delivery_term_id?` | uuid FK → term.id | Default delivery term |
| `default_bill_to_address_id?` | uuid FK → customer_address.id | Default customer-owned billing address |
| `default_ship_to_address_id?` | uuid FK → customer_address.id | Default customer-owned shipping address |

**Note:** Default terms and addresses populate sales-order snapshots at order creation.

#### `address_type`

Shared address-purpose lookup.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | integer PK; identity | Address-purpose identity |
| `code` | text UQ | Examples: `billing`, `shipping`, `remittance`, `ordering`, `physical`, `general` |
| `name` | text | Display name |

#### `vendor_address`

Editable address owned by one vendor.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Vendor-address identity |
| `vendor_id` | uuid FK → vendor.id | Owning vendor |
| `type_id` | integer FK → address_type.id | Address purpose, e.g. ordering or remittance |
| `name?` | text | Friendly address label |
| `addressee?` | text | Named recipient, company or department |
| `line_1` | text | Street/address first line |
| `line_2?` | text | Additional address line |
| `line_3?` | text | Additional address line |
| `city` | text | City/locality |
| `state?` | text | State/province |
| `postal_code?` | text | Postal code |
| `country_code` | text | Country code |
| `active` | boolean NOT NULL DEFAULT true | Whether this vendor address is active |

**Note:** Values belong to the vendor and are editable; records are not shared across owners.

#### `customer_address`

Editable address owned by one customer.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Customer-address identity |
| `customer_id` | uuid FK → customer.id | Owning customer |
| `type_id` | integer FK → address_type.id | Address purpose, e.g. billing or shipping |
| `name?` | text | Friendly address label |
| `addressee?` | text | Named recipient, company or department |
| `line_1` | text | Street/address first line |
| `line_2?` | text | Additional address line |
| `line_3?` | text | Additional address line |
| `city` | text | City/locality |
| `state?` | text | State/province |
| `postal_code?` | text | Postal code |
| `country_code` | text | Country code |
| `active` | boolean NOT NULL DEFAULT true | Whether this customer address is active |

**Note:** Values belong to the customer and are editable; records are not shared across owners.

#### `contact`

Contact person independent of an application employee or WAMN user.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Contact identity |
| `name` | text | Full/display name |
| `first_name?` | text | Given name |
| `last_name?` | text | Family name |
| `title?` | text | Role/job title |
| `department?` | text | Department |
| `email?` | text | Primary email |
| `phone?` | text | Telephone |
| `mobile?` | text | Mobile number |
| `active` | boolean NOT NULL DEFAULT true | Active contact master |

#### `contact_type`

Shared contact-role lookup.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | integer PK; identity | Contact-role identity |
| `code` | text UQ | Examples: `billing`, `shipping`, `sales`, `purchasing`, `general` |
| `name` | text | Display name |

#### `vendor_contact`

Vendor-to-contact association with role and `is_primary`/`active` flags.

| Column | Type / relationship | Description |
|---|---|---|
| `vendor_id` | uuid FK → vendor.id | Owning vendor |
| `contact_id` | uuid FK → contact.id | Contact person |
| `type_id` | integer FK → contact_type.id | Contact role |
| `is_primary` | boolean NOT NULL DEFAULT false | Primary vendor contact for the applicable role |
| `active` | boolean NOT NULL DEFAULT true | Association active |

**Note:** PK `(vendor_id, contact_id, type_id)`. Contact roles come from the shared `contact_type`; `is_primary` is scoped to the owning entity and role.

#### `customer_contact`

Customer-to-contact association with role and `is_primary`/`active` flags.

| Column | Type / relationship | Description |
|---|---|---|
| `customer_id` | uuid FK → customer.id | Owning customer |
| `contact_id` | uuid FK → contact.id | Contact person |
| `type_id` | integer FK → contact_type.id | Contact role |
| `is_primary` | boolean NOT NULL DEFAULT false | Primary customer contact for the applicable role |
| `active` | boolean NOT NULL DEFAULT true | Association active |

**Note:** PK `(customer_id, contact_id, type_id)`. Contact roles come from the shared `contact_type`; `is_primary` is scoped to the owning entity and role.

#### `term`

Reusable payment, delivery, or other commercial term.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Term identity |
| `code` | text UQ | Examples: net_30, fob_origin |
| `name` | text | Display name |
| `type_id` | integer FK → term_type.id | Payment, delivery, or other classification |
| `value?` | numeric | Simple numeric value, e.g. 30 days for net_30 |
| `description?` | text | Term wording |
| `active` | boolean NOT NULL DEFAULT true | Available for selection |

#### `position`

Application-owned employee position reference.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Position identity |
| `code` | text UQ | Position code |
| `name` | text | Position name |
| `description?` | text | Optional position description |
| `active` | boolean NOT NULL DEFAULT true | Available for selection |

#### `employee`

Application-owned employee linked to a WAMN human user in the project database.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Employee identity |
| `number` | text UQ | Employee number |
| `user_id` | uuid NOT NULL UQ; FK → platform."user".id | Required WAMN human user in the project database |
| `first_name` | text | First name |
| `last_name` | text | Last name |
| `title?` | text | Job title |
| `department?` | text | Department |
| `position_id` | uuid FK → position.id | Position classification/reference |
| `site_location_id?` | uuid FK → location.id | Primary site (`location.site = true`) |
| `supervisor_id?` | uuid FK → employee.id | Supervising employee |
| `type_id?` | integer FK → employee_type.id | Optional employee classification |
| `status_id` | integer FK → employee_status.id | Employment/application status |

**Note:** `user_id` is mandatory and unique within the application model, and must resolve to `platform."user".id` with `type = 'user'` when assigning the employee. The user's `active` flag controls platform access, independently of the employee's operational status; deactivating a user preserves the employee link and history. This is a business FK, not a stamp FK. Current compiler support for this platform FK must be extended as described in the conventions.

### 2. Hard allocations, orders & order-line scheduling

#### `allocation`

Header grouping coordinated hard supply-to-demand reservations within a site.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Allocation identity |
| `number` | text UQ | Allocation number; platform sequence `allocation` |
| `site_location_id` | uuid FK → location.id | Owning financial/planning site (`location.site = true`) |
| `type_id` | integer FK → allocation_type.id | Classification (e.g. `order_commit`, `pick_lock`, `inbound_dedication`) |
| `status_id` | integer FK → allocation_status.id | Header lifecycle |
| `reference_number?` | text | Optional business reference |
| `expires_at?` | timestamptz | Optional automatic expiration timestamp |

#### `allocation_line`

Hard lock binding one specific supply occurrence to one specific demand occurrence for a quantity.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Allocation-line identity (preserved after retirement for historical `mrp_pegging` references) |
| `allocation_id` | uuid FK → allocation.id | Owning allocation header |
| `line_number` | integer | Number within allocation |
| `number` | text UQ | Parent `allocation` `number` + `line_number` (e.g. `AL100-10`) |
| `status_id` | integer FK → allocation_line_status.id | Line lifecycle (extended with `active boolean NOT NULL`; includes protected code `rolled_over` with `active = false`) |
| `item_id` | uuid FK → item.id | Allocated inventory-tracked item |
| `demand_pool_id` | uuid FK → demand_pool.id | Ownership pool; must strictly match both supply and demand |
| `origin_receipt_line_id?` | uuid FK → receipt_line.id | Originating receipt line when rolled over from an inbound PO/transfer lock onto `supply_inventory_id` (enables exact partial reversal) |
| `supply_inventory_id?` | text FK → inventory.id | Locked individual on-hand inventory identity |
| `supply_purchase_order_line_id?` | uuid FK → purchase_order_line.id | Locked inbound PO line |
| `supply_purchase_order_line_release_id?` | uuid FK → purchase_order_line_release.id | Optional specific PO release (must belong to `supply_purchase_order_line_id`) |
| `supply_work_order_id?` | uuid FK → work_order.id | Locked inbound work order |
| `supply_transfer_order_line_id?` | uuid FK → transfer_order_line.id | Locked inbound transfer leg (at `dst_site_location_id`; transit-first split across in-transit vs. awaiting-dispatch) |
| `demand_sales_order_line_id?` | uuid FK → sales_order_line.id | Covered SO line |
| `demand_sales_order_line_release_id?` | uuid FK → sales_order_line_release.id | Optional specific SO release (must belong to `demand_sales_order_line_id`) |
| `demand_work_order_operation_line_id?` | uuid FK → work_order_operation_line.id | Covered WO component requirement |
| `demand_transfer_order_line_id?` | uuid FK → transfer_order_line.id | Covered outbound transfer leg (at `src_site_location_id`) |
| `quantity` | numeric(18, 6) NOT NULL | Reserved quantity (`> 0`) |
| `consumed_quantity` | numeric(18, 6) NOT NULL DEFAULT 0 | Cumulative fulfilled/issued/dispatched quantity against this lock (`<= quantity`) |
| `uom_id` | uuid FK → unit_of_measure.id | Compatible with `item.uom_type_id` |

**Enforced Operational Invariants:**
1. `UQ (allocation_id, line_number)`.
2. Exactly one primary `supply_*` FK and exactly one primary `demand_*` FK must be populated. Release FKs require their matching parent line FK.
3. **Strict Eligibility:** Supply and demand must match `item_id`, `allocation.site_location_id`, and `demand_pool_id`. Cross-pool reallocation requires an explicit `inv_trx` recording `src_demand_pool_id` → `dst_demand_pool_id`.
4. **No Over-Allocation (Concurrent Safe):** Under `READ COMMITTED`, lock the parent order line, applicable release, and inventory rows `FOR UPDATE` in canonical order, then read aggregate active allocations in a subsequent statement to verify:
   - $\sum (\text{quantity} - \text{consumed\_quantity}) \le \text{supply remaining available quantity}$ (converted to base unit; includes physical inspection stock for `supply_inventory_id`)
   - $\sum (\text{quantity} - \text{consumed\_quantity}) \le \text{demand remaining open requirement}$
5. **Reserved-First Partial Receipt & Build Rollover:**
   - Filter candidate inbound locks to those eligible for the received release (explicit matching release first, then parent-line locks; never roll a lock named for a different release), convert mixed UOMs to base units, and sort competing locks by `(earliest demand need date, created_at, id)`.
   - Move $m = \min(\text{remaining\_receipt}, \text{line.open\_qty})$ onto new `supply_inventory_id` `allocation_line`(s) recording `origin_receipt_line_id`, retiring fully rolled inbound locks (`status = 'rolled_over'`, `active = false`) without writing `quantity = 0`. Remaining receipt quantity lands as free stock.
   - Applies uniformly to PO receipts, WO builds, and inter-site transfer receipts across one or more `inventory` identities; received inspection stock (`inventory_status.active = false`) retains its active lock.
6. **Consumption, Dispatch & Reversals:** Sales fulfillment, build consumption, and outbound transfer dispatch increment `consumed_quantity` (closing the line when `consumed_quantity = quantity`). Reversed receipts use `origin_receipt_line_id` to reverse only their own rolled portion (failing or requiring explicit adjustment if already consumed); inventory splits and cancelled demands atomically split or release only the affected quantity.

#### `purchase_order`

Purchase order with selected commercial terms and contact snapshots.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Order identity |
| `number` | text UQ | Purchase-order number; platform sequence `purchase_order` |
| `subsidiary_id` | uuid FK → subsidiary.id | Owning transactional subsidiary (must match `site_location.subsidiary_id`) |
| `type_id` | integer FK → purchase_order_type.id | Order classification |
| `status_id` | integer FK → purchase_order_status.id | Header lifecycle |
| `vendor_id` | uuid FK → vendor.id | Vendor |
| `site_location_id` | uuid FK → location.id | Receiving site (`location.site = true`) |
| `buyer_id?` | uuid FK → employee.id | Responsible buyer |
| `reference_number?` | text | Vendor/external commercial reference |
| `issued_at?` | timestamptz | Formal issuance to vendor; NULL for drafts/pending approval |
| `closed_at?` | timestamptz | Overall closure |
| `payment_term_id?` | uuid FK → term.id | Selected/source payment term |
| `delivery_term_id?` | uuid FK → term.id | Selected/source delivery term |
| `payment_term_value?` | numeric | Copied or overridden payment-term numeric value |
| `payment_term_text?` | text | Agreed payment-term wording snapshot |
| `delivery_term_value?` | numeric | Copied or overridden delivery-term numeric value |
| `delivery_term_text?` | text | Agreed delivery-term wording snapshot |
| `vendor_address_id?` | uuid FK → vendor_address.id | Optional source vendor-address reference for navigation; not the order snapshot |
| `ship_to_address_id?` | uuid FK → location_address.id | Optional source location shipping address; not copied snapshot values |
| `bill_to_address_id?` | uuid FK → location_address.id | Optional source location billing address; not copied snapshot values |
| `vendor_contact_id?` | uuid FK → contact.id | Contact person in the selected vendor association; source navigation |
| `vendor_contact_type_id?` | integer FK → contact_type.id | Selected vendor-contact role; paired with `vendor_contact_id` |
| `vendor_contact_name?` | text | Contact name snapshot |
| `vendor_contact_email?` | text | Contact email snapshot |
| `vendor_contact_phone?` | text | Contact telephone snapshot |

**Note:** Addresses are copied into `purchase_order_address` at creation; term and contact values are snapshotted on the header. Source address/contact FKs are navigational, including after source deactivation, and never update these snapshots. If selected, `vendor_address_id` must belong to `vendor_id`; `ship_to_address_id` and `bill_to_address_id` must belong to `site_location_id` (or a child location within that site). When selected, `vendor_contact_id` and `vendor_contact_type_id` are both present and `(vendor_id, vendor_contact_id, vendor_contact_type_id)` references the composite PK of `vendor_contact`; neither is required if no source association is selected. Referenced sources must not be cascade-deleted with the order.

#### `purchase_order_address`

Editable address snapshot copied onto a purchase order at creation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Snapshot identity |
| `purchase_order_id` | uuid FK → purchase_order.id | Owning purchase order |
| `type_id` | integer FK → address_type.id | Snapshot address purpose |
| `name?` | text | Copied or edited address label |
| `addressee?` | text | Named recipient, company or department |
| `line_1` | text | Street/address first line |
| `line_2?` | text | Additional address line |
| `line_3?` | text | Additional address line |
| `city` | text | City/locality |
| `state?` | text | State/province |
| `postal_code?` | text | Postal code |
| `country_code` | text | Country code |

#### `purchase_order_line`

Purchased item, ordered/received quantities, price, and delivery dates.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Line identity |
| `purchase_order_id` | uuid FK → purchase_order.id | Owning PO |
| `line_number` | integer | Number within PO |
| `number` | text UQ | Formatted PO number + `line_number` (e.g. `PO100-10`) |
| `status_id` | integer FK → purchase_order_line_status.id | Mandatory independent line status |
| `item_id` | uuid FK → item.id | Purchased item; no item revision FK |
| `demand_pool_id` | uuid FK → demand_pool.id | Ownership pool (defaults to `'common'`) |
| `description?` | text | Line-specific description |
| `vendor_item_number?` | text | Vendor item reference |
| `ordered_quantity?` | numeric | Fixed ordered quantity; NULL for supported blanket/schedule order types |
| `received_quantity` | numeric NOT NULL DEFAULT 0 | Cumulative received quantity; maintained by authorized receiving commands |
| `uom_id` | uuid FK → unit_of_measure.id | Sole quantity/pricing UOM for this line |
| `unit_price?` | numeric | Price for one line UOM |
| `requested_at?` | timestamptz | Requested delivery date |
| `promised_at?` | timestamptz | Vendor commitment date |
| `closed_at?` | timestamptz | Line closed |

**Note:** UQ `(purchase_order_id, line_number)`.

#### `purchase_order_line_release`

Dated scheduled quantity for one purchase-order line.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Internal release identity |
| `purchase_order_line_id` | uuid FK → purchase_order_line.id | Owning PO line |
| `release_number` | integer | Release number local to the parent PO line |
| `number` | text UQ | Formatted PO line number + `release_number` (e.g. `PO100-10-1`) |
| `reference_number?` | text | Vendor/trading-partner release reference |
| `type_id` | integer FK → purchase_order_line_release_type.id | Release classification; vocabulary deferred |
| `status_id` | integer FK → purchase_order_line_release_status.id | Release lifecycle |
| `scheduled_at` | timestamptz | Scheduled delivery date/time |
| `window_end_at?` | timestamptz | Optional end of delivery window |
| `quantity` | numeric | Scheduled requirement quantity, using the parent PO line's `uom_id` |
| `issued_at?` | timestamptz | Time this particular release was issued |

**Note:** UQ `(purchase_order_line_id, release_number)`. Quantities use the parent PO line's UOM. EDI message/revision and multi-release allocation semantics are deferred; MRP reconciles open release balances across the full schedule until explicit release `received_quantity` is adopted.

#### `sales_order`

Sales order with selected commercial terms and contact snapshots.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Sales-order identity |
| `number` | text UQ | Standard business-document number; platform sequence `sales_order` |
| `subsidiary_id` | uuid FK → subsidiary.id | Owning transactional subsidiary (must match `site_location.subsidiary_id`) |
| `type_id` | integer FK → sales_order_type.id | Order classification |
| `status_id` | integer FK → sales_order_status.id | Header status |
| `customer_id` | uuid FK → customer.id | Customer |
| `site_location_id` | uuid FK → location.id | Required sales-order site (`location.site = true`); cross-site fulfillment deferred |
| `salesperson_id?` | uuid FK → employee.id | Responsible employee |
| `reference_number?` | text | Customer's purchase-order/reference number |
| `issued_at?` | timestamptz | Formal issuance to customer; NULL for drafts/pending approval |
| `closed_at?` | timestamptz | Overall closure |
| `payment_term_id?` | uuid FK → term.id | Selected/source payment term |
| `delivery_term_id?` | uuid FK → term.id | Selected/source delivery term |
| `payment_term_value?` | numeric | Transaction snapshot of selected payment-term value |
| `payment_term_text?` | text | Transaction snapshot of agreed payment-term wording |
| `delivery_term_value?` | numeric | Transaction snapshot of selected delivery-term value |
| `delivery_term_text?` | text | Transaction snapshot of agreed delivery-term wording |
| `bill_to_address_id?` | uuid FK → customer_address.id | Optional source customer billing address; not the order snapshot |
| `ship_to_address_id?` | uuid FK → customer_address.id | Optional source customer shipping address; not the order snapshot |
| `customer_contact_id?` | uuid FK → contact.id | Contact person in the selected customer association; source navigation |
| `customer_contact_type_id?` | integer FK → contact_type.id | Selected customer-contact role; paired with `customer_contact_id` |
| `customer_contact_name?` | text | Order-specific contact name snapshot |
| `customer_contact_email?` | text | Order-specific contact email snapshot |
| `customer_contact_phone?` | text | Order-specific contact phone snapshot |

**Note:** Addresses are copied into `sales_order_address` at creation; term and contact values are snapshotted on the header. Source address/contact FKs are navigational, including after source deactivation, and never update these snapshots. If selected, `bill_to_address_id` and `ship_to_address_id` must belong to `customer_id`. When selected, `customer_contact_id` and `customer_contact_type_id` are both present and `(customer_id, customer_contact_id, customer_contact_type_id)` references the composite PK of `customer_contact`; neither is required if no source association is selected. Referenced sources must not be cascade-deleted with the order.

#### `sales_order_address`

Editable address snapshot copied onto a sales order at creation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Snapshot identity |
| `sales_order_id` | uuid FK → sales_order.id | Owning sales order |
| `type_id` | integer FK → address_type.id | Snapshot address purpose |
| `name?` | text | Copied or edited address label |
| `addressee?` | text | Named recipient, company or department |
| `line_1` | text | Street/address first line |
| `line_2?` | text | Additional address line |
| `line_3?` | text | Additional address line |
| `city` | text | City/locality |
| `state?` | text | State/province |
| `postal_code?` | text | Postal code |
| `country_code` | text | Country code |

#### `sales_order_line`

Sold item, ordered/fulfilled quantities, price, and delivery dates.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Sales-order-line identity |
| `sales_order_id` | uuid FK → sales_order.id | Owning sales order |
| `line_number` | integer | Line number within sales order |
| `number` | text UQ | Formatted SO number + `line_number` (e.g. `SO100-10`) |
| `status_id` | integer FK → sales_order_line_status.id | Mandatory independent line status |
| `item_id` | uuid FK → item.id | Sold item |
| `demand_pool_id` | uuid FK → demand_pool.id | Ownership pool (defaults to `'common'`) |
| `description?` | text | Line-specific description |
| `customer_item_number?` | text | Customer's item identifier |
| `ordered_quantity?` | numeric | Fixed quantity, nullable for supported blanket/scheduling agreements |
| `fulfilled_quantity` | numeric NOT NULL DEFAULT 0 | Cumulative fulfilled quantity; command-maintained |
| `uom_id` | uuid FK → unit_of_measure.id | Sole line UOM for quantity and price |
| `unit_price?` | numeric | Price per one line UOM |
| `requested_at?` | timestamptz | Customer-requested delivery time |
| `promised_at?` | timestamptz | Seller-committed delivery. A firm line always uses this date. Otherwise `sales_date` selects the promise or the request. |
| `firmed_at?` | timestamptz | Time of firming. Requires `promised_at`. |
| `closed_at?` | timestamptz | Line closure |

**Note:** UQ `(sales_order_id, line_number)`.

#### `sales_order_line_release`

Dated scheduled quantity for one sales-order line.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Internal release identity |
| `sales_order_line_id` | uuid FK → sales_order_line.id | Owning SO line |
| `release_number` | integer | Release number local to the parent SO line |
| `number` | text UQ | Formatted SO line number + `release_number` (e.g. `SO100-10-1`) |
| `reference_number?` | text | Customer/trading-partner release reference |
| `type_id` | integer FK → sales_order_line_release_type.id | Release classification; vocabulary deferred |
| `status_id` | integer FK → sales_order_line_release_status.id | Release lifecycle |
| `scheduled_at` | timestamptz | Scheduled delivery/fulfillment date/time |
| `firmed_at?` | timestamptz | Time of firming at the scheduled date. |
| `window_end_at?` | timestamptz | Optional end of delivery window |
| `quantity` | numeric | Scheduled requirement quantity, using the parent SO line's `uom_id` |
| `issued_at?` | timestamptz | Time this particular release was issued |

**Note:** UQ `(sales_order_line_id, release_number)`. Quantities use the parent SO line's UOM. EDI message/revision and multi-release allocation semantics are deferred; MRP reconciles open release balances across the full schedule until explicit release `fulfilled_quantity` is adopted.

#### `transfer_order`

Order to move inventory from one site (`location.site = true`) to another within the same project environment; neither a purchase nor a sale.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Transfer-order identity |
| `number` | text UQ | Transfer-order number; platform sequence `transfer_order` |
| `src_site_location_id` | uuid FK → location.id | Dispatching site (`location.site = true`) |
| `dst_site_location_id` | uuid FK → location.id | Receiving site (`location.site = true`); must differ from source |
| `type_id` | integer FK → transfer_order_type.id | Transfer classification; vocabulary deferred |
| `status_id` | integer FK → transfer_order_status.id | Transfer lifecycle |
| `reference_number?` | text | Business reference |
| `issued_at?` | timestamptz | Authorization/issuance date |
| `dispatch_at?` | timestamptz | Expected dispatch/ship timestamp at `src_site_location_id` |
| `delivery_at?` | timestamptz | Expected delivery/arrival timestamp at `dst_site_location_id` |

**Note:** Source and destination sites must differ. One order may have many source fulfillments and destination receipts, each with independent document identity and posting. Neither vendor nor customer is implied. Transfer orders are not cross-project/environment transactions. When `src_site.subsidiary_id <> dst_site.subsidiary_id`, the transfer crosses a legal entity boundary (intercompany transfer).

#### `transfer_order_line`

Requested item quantity and accumulated source dispatch and destination receipt.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Transfer-order-line identity |
| `transfer_order_id` | uuid FK → transfer_order.id | Owning transfer order |
| `line_number` | integer | Number within transfer order |
| `number` | text UQ | Parent `transfer_order` `number` + `line_number` (e.g. `TO100-10`) |
| `status_id` | integer FK → transfer_order_line_status.id | Line lifecycle |
| `item_id` | uuid FK → item.id | Inventory-tracked item requested |
| `item_revision_id?` | uuid FK → item_revision.id | Required item revision, where applicable |
| `demand_pool_id` | uuid FK → demand_pool.id | Ownership pool (defaults to `'common'`) |
| `quantity` | numeric | Planned transfer quantity |
| `fulfilled_quantity` | numeric NOT NULL DEFAULT 0 | Cumulative quantity dispatched at the source |
| `received_quantity` | numeric NOT NULL DEFAULT 0 | Cumulative quantity received at the destination |
| `uom_id` | uuid FK → unit_of_measure.id | Planned and cumulative-quantity UOM |

**Note:** UQ `(transfer_order_id, line_number)`. Transactional fulfillment/receipt quantities use their recorded compatible UOMs and convert to this line's UOM for the two cumulative totals. Posted source dispatch minus posted destination receipt represents in-transit quantity; unmatched, duplicated, or excessive receipts are refused. Over-dispatch, shortage, damage, and adjustment policies beyond that floor remain deferred.

### 3. Receiving, fulfillment, and warehouse

#### `receipt`

Receiving document belonging to one purchase order **or** one inter-site transfer order.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Receipt identity |
| `number` | text UQ | Receipt number; platform sequence `receipt` |
| `purchase_order_id?` | uuid FK → purchase_order.id | Source purchase order, mutually exclusive with transfer order |
| `transfer_order_id?` | uuid FK → transfer_order.id | Source transfer order, mutually exclusive with purchase order |
| `site_location_id` | uuid FK → location.id | Receiving site (`location.site = true`) |
| `type_id` | integer FK → receipt_type.id | Receipt classification |
| `status_id` | integer FK → receipt_status.id | Receipt lifecycle |
| `reference_number?` | text | External/commercial receipt reference |
| `receipt_at?` | timestamptz | Actual receipt timestamp, nullable before physical receipt |

**Note:** Exactly one of `purchase_order_id` and `transfer_order_id` is present. `receipt_at?` is the actual receipt timestamp; the document may exist before receipt. A purchase-order receipt uses that PO's site. A transfer receipt uses the `transfer_order.dst_site_location_id` and can only receive previously fulfilled transfer lines.

#### `receipt_line`

Received quantity against one purchase-order line or a dispatched transfer-order line.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Receipt-line identity |
| `receipt_id` | uuid FK → receipt.id | Parent receipt |
| `line_number` | integer | Number within the receipt |
| `number` | text UQ | Parent `receipt` `number` + `line_number` (e.g. `RC100-10`) |
| `status_id` | integer FK → receipt_line_status.id | Mandatory line status |
| `purchase_order_line_id?` | uuid FK → purchase_order_line.id | Source PO line, only for PO receipts |
| `transfer_order_line_id?` | uuid FK → transfer_order_line.id | Source transfer-order line, only for transfer receipts |
| `fulfillment_line_id?` | uuid FK → fulfillment_line.id | Particular dispatched transfer fulfillment line; required for transfer receipts |
| `purchase_order_line_release_id?` | uuid FK → purchase_order_line_release.id | Optional matching scheduled release |
| `received_quantity` | numeric NOT NULL DEFAULT 0 | Cumulative actual quantity received against this receipt line |
| `uom_id` | uuid FK → unit_of_measure.id | Quantity unit |
| `location_id` | uuid FK → location.id | Recorded receiving location (`location_type.stockable = true`) |

**Note:** UQ `(receipt_id, line_number)`. Exactly one of `purchase_order_line_id` and `transfer_order_line_id` matches the receipt header source. A PO release, if present, belongs to its PO line; it is absent on transfer receipts. On transfers, `fulfillment_line_id` is required and identifies a transfer fulfillment line of the **same** transfer order and item/line; multiple partial receipts may reference one fulfillment line but may not cumulatively exceed the quantity that line dispatched. `location_id` must belong to the receipt site (`location.site_location_id = receipt.site_location_id`).

#### `fulfillment`

Outbound fulfillment document belonging to one sales order **or** one inter-site transfer order.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Fulfillment identity |
| `number` | text UQ | Fulfillment number; platform sequence `fulfillment` |
| `sales_order_id?` | uuid FK → sales_order.id | Source sales order, mutually exclusive with transfer order |
| `transfer_order_id?` | uuid FK → transfer_order.id | Source transfer order, mutually exclusive with sales order |
| `site_location_id` | uuid FK → location.id | Fulfilling site (`location.site = true`) |
| `type_id` | integer FK → fulfillment_type.id | Fulfillment classification |
| `status_id` | integer FK → fulfillment_status.id | Fulfillment lifecycle |
| `reference_number?` | text | External/customer fulfillment reference |
| `fulfilled_at?` | timestamptz | Actual fulfillment/dispatch timestamp, nullable before completion |

**Note:** Exactly one of `sales_order_id` and `transfer_order_id` is present. `fulfilled_at?` is the actual fulfillment/dispatch timestamp; the document may exist before dispatch. Sales-order fulfillment uses the SO site and is terminal to inventory. Transfer fulfillment uses the transfer's `src_site_location_id`, places dispatched stock in transit, and does **not** terminally fulfill its inventory identity.

#### `fulfillment_line`

Fulfilled/dispatched quantity against one sales-order line or transfer-order line.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Fulfillment-line identity |
| `fulfillment_id` | uuid FK → fulfillment.id | Parent fulfillment |
| `line_number` | integer | Number within fulfillment |
| `number` | text UQ | Parent `fulfillment` `number` + `line_number` (e.g. `FL100-10`) |
| `status_id` | integer FK → fulfillment_line_status.id | Mandatory line status |
| `sales_order_line_id?` | uuid FK → sales_order_line.id | Source SO line, only for SO fulfillment |
| `transfer_order_line_id?` | uuid FK → transfer_order_line.id | Source transfer-order line, only for transfer fulfillment |
| `sales_order_line_release_id?` | uuid FK → sales_order_line_release.id | Optional matching scheduled release |
| `fulfilled_quantity` | numeric NOT NULL DEFAULT 0 | Cumulative fulfilled quantity attributed to this fulfillment line |
| `uom_id` | uuid FK → unit_of_measure.id | Quantity unit |
| `location_id?` | uuid FK → location.id | Optional associated staging/dispatch location; actual source locations remain in inventory effects |

**Note:** UQ `(fulfillment_id, line_number)`. Exactly one of `sales_order_line_id` and `transfer_order_line_id` matches the header source. An SO release, if present, belongs to its SO line and is absent on transfers. Transfer dispatch quantities contribute to `transfer_order_line.fulfilled_quantity`, not sales fulfillment totals. When set, `location_id` must belong to the fulfillment site.

#### `warehouse_order`

Site-scoped header collecting planned warehouse activities.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Warehouse-order identity |
| `number` | text UQ | Warehouse-order number; platform sequence `warehouse_order` |
| `reference_number?` | text | Optional business reference |
| `site_location_id` | uuid FK → location.id | Owning site (`location.site = true`) |
| `type_id` | integer FK → warehouse_order_type.id | Order classification |
| `status_id` | integer FK → warehouse_order_status.id | Overall work status |
| `planned_start_at?` | timestamptz | Planned start |
| `planned_end_at?` | timestamptz | Planned completion |

**Note:** No mandatory business-document FK; independent moves/adjustments and work across several documents are supported.

#### `warehouse_operation`

One planned warehouse activity within a warehouse order.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Planned activity identity |
| `warehouse_order_id` | uuid FK → warehouse_order.id | Owning warehouse order |
| `line_number` | integer | Unique number within parent; does not determine execution order |
| `number` | text UQ | Parent `warehouse_order` `number` + `line_number` (e.g. `WH100-10`) |
| `type_id` | integer FK → warehouse_operation_type.id | Activity, e.g. pick, move or stage |
| `status_id` | integer FK → warehouse_operation_status.id | Activity status |
| `planned_start_at?` | timestamptz | Planned activity start |
| `planned_end_at?` | timestamptz | Planned activity completion |

**Note:** UQ `(warehouse_order_id, line_number)`.

#### `warehouse_operation_line`

Required inventory and supported business line for a warehouse activity.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Planned line identity |
| `warehouse_operation_id` | uuid FK → warehouse_operation.id | Owning planned operation |
| `line_number` | integer | Line number within operation |
| `number` | text UQ | Parent `warehouse_operation` `number` + `line_number` (e.g. `WH100-10-1`) |
| `status_id` | integer FK → warehouse_operation_line_status.id | Mandatory line status |
| `receipt_line_id?` | uuid FK → receipt_line.id | Receiving line being supported |
| `fulfillment_line_id?` | uuid FK → fulfillment_line.id | Fulfillment line being supported |
| `work_order_operation_id?` | uuid FK → work_order_operation.id | Production operation being supported (e.g. Op 30) |
| `work_order_operation_line_id?` | uuid FK → work_order_operation_line.id | Specific planned requirement within the supported production operation, when explicit |
| `required_item_id?` | uuid FK → item.id | Required inventory item |
| `required_item_revision_id?` | uuid FK → item_revision.id | Required inventory item revision, where applicable |
| `required_work_order_operation_id?` | uuid FK → work_order_operation.id | Required inventory manufacturing stage |
| `inventory_id?` | text FK → inventory.id | Specific individual/composite identity when prescribed in the plan |
| `quantity?` | numeric | Planned quantity |
| `uom_id?` | uuid FK → unit_of_measure.id | Planned unit |
| `src_location_id?` | uuid FK → location.id | Planned source location |
| `dst_location_id?` | uuid FK → location.id | Planned destination location |
| `src_parent_inventory_id?` | text FK → inventory.id | Planned source containment |
| `dst_parent_inventory_id?` | text FK → inventory.id | Planned destination containment |

**Note:** UQ `(warehouse_operation_id, line_number)`. Business FKs identify supported work; `required_*` fields identify eligible inventory. A production requirement line, if set, belongs to the supported work-order operation.

#### `warehouse_execution`

Actual warehouse work session spanning one or more planned activities.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Execution identity |
| `number` | text UQ | Execution number; platform sequence `warehouse_execution` |
| `site_location_id` | uuid FK → location.id | Execution site (`location.site = true`) |
| `type_id?` | integer FK → warehouse_execution_type.id | Optional execution classification |
| `status_id` | integer FK → warehouse_execution_status.id | Execution status |
| `started_at?` | timestamptz | Start |
| `ended_at?` | timestamptz | End |

#### `warehouse_execution_operation`

Actual performance of one planned warehouse operation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Actual operation identity |
| `warehouse_execution_id` | uuid FK → warehouse_execution.id | Parent execution |
| `line_number` | integer | Unique number within parent; does not determine execution order |
| `number` | text UQ | Parent `warehouse_execution` `number` + `line_number` (e.g. `WEX100-10`) |
| `warehouse_operation_id` | uuid FK → warehouse_operation.id | Planned operation performed |
| `status_id` | integer FK → warehouse_execution_operation_status.id | Actual operation status |
| `quantity?` | numeric | Operation target, only when one meaningful quantity exists |
| `completed_quantity?` | numeric | Operation progress, only when one meaningful quantity exists |
| `uom_id?` | uuid FK → unit_of_measure.id | Unit for operation-level progress |
| `started_at?` | timestamptz | Actual start |
| `ended_at?` | timestamptz | Actual end |

**Note:** UQ `(warehouse_execution_id, line_number)`. Operation-level quantities apply only when one meaningful UOM/quantity exists; mixed-item progress belongs on lines.

#### `warehouse_execution_line`

Actual inventory/requirement work within a warehouse execution operation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Actual line identity |
| `warehouse_execution_operation_id` | uuid FK → warehouse_execution_operation.id | Owning actual operation |
| `line_number` | integer | Actual line number |
| `number` | text UQ | Parent `warehouse_execution_operation` `number` + `line_number` (e.g. `WEX100-10-1`) |
| `warehouse_operation_line_id` | uuid FK → warehouse_operation_line.id | Required planned warehouse-operation line |
| `status_id` | integer FK → warehouse_execution_line_status.id | Actual line status |
| `inventory_id?` | text FK → inventory.id | Actual selected inventory identity |
| `item_id?` | uuid FK → item.id | Item handled |
| `item_revision_id?` | uuid FK → item_revision.id | Item revision handled |
| `work_order_operation_id?` | uuid FK → work_order_operation.id | Actual inventory manufacturing stage |
| `quantity?` | numeric | Target quantity for this line |
| `completed_quantity?` | numeric | Completed work quantity, not inventory balance |
| `uom_id?` | uuid FK → unit_of_measure.id | Quantity unit |
| `src_location_id?` | uuid FK → location.id | Actual source location |
| `dst_location_id?` | uuid FK → location.id | Actual destination location |
| `started_at?` | timestamptz | Line start |
| `ended_at?` | timestamptz | Line end |

**Note:** UQ `(warehouse_execution_operation_id, line_number)`. The referenced planned line must belong to the warehouse operation performed by the parent actual operation. One actual line can affect multiple inventory identities. Direct business-document posting, if adopted, bypasses warehouse execution entirely.

#### `warehouse_execution_operation_employee`

Employees participating in an actual warehouse operation.

| Column | Type / relationship | Description |
|---|---|---|
| `warehouse_execution_operation_id` | uuid FK → warehouse_execution_operation.id | Actual operation |
| `employee_id` | uuid FK → employee.id | Participating employee |

**Note:** PK `(warehouse_execution_operation_id, employee_id)`.

#### `warehouse_execution_operation_equipment`

Equipment participating in an actual warehouse operation.

| Column | Type / relationship | Description |
|---|---|---|
| `warehouse_execution_operation_id` | uuid FK → warehouse_execution_operation.id | Actual operation |
| `equipment_id` | uuid FK → equipment.id | Participating equipment |

**Note:** PK `(warehouse_execution_operation_id, equipment_id)`.

#### `warehouse_execution_event`

Typed operational event within warehouse execution.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Event identity |
| `warehouse_execution_id` | uuid FK → warehouse_execution.id | Parent execution |
| `warehouse_execution_operation_id?` | uuid FK → warehouse_execution_operation.id | Participating actual operation |
| `warehouse_execution_line_id?` | uuid FK → warehouse_execution_line.id | Specific actual line, when applicable |
| `sequence?` | integer | Optional source-scoped sequence |
| `type_id` | integer FK → warehouse_execution_event_type.id | Occurrence type |
| `occurred_at` | timestamptz | Event time |
| `employee_id?` | uuid FK → employee.id | Employee associated with occurrence |
| `equipment_id?` | uuid FK → equipment.id | Equipment associated with occurrence |
| `location_id?` | uuid FK → location.id | Observation location |
| `payload?` | jsonb | Event-specific details |

**Note:** Actual-line and actual-operation references, when populated, must belong to the stated execution.

### 4. BOM, work orders, builds, and production execution

#### `bom`

Reusable manufacturing method, independent of the items produced and the sites applying it.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | BOM identity |
| `number` | text UQ | Business BOM number |
| `name?` | text | Manufacturing-method name |
| `type_id` | integer FK → bom_type.id | Manufacturing-method class |
| `status_id` | integer FK → bom_status.id | BOM state |

**Note:** A BOM is not owned by a single item or site. Its produced-item eligibility is defined through `bom_item`; site approval and site-specific manufacturing revisions are modeled separately.

#### `bom_item`

Items eligible to be manufactured using this BOM; one BOM may serve many items and one item may have alternative BOMs.

| Column | Type / relationship | Description |
|---|---|---|
| `bom_id` | uuid FK → bom.id | Reusable manufacturing definition |
| `item_id` | uuid FK → item.id | Eligible produced item |

**Note:** PK `(bom_id, item_id)`. The association identifies eligible produced items without constraining them to a common UOM type. Revision selection is governed by site and business applicability, not a BOM-level output-UOM restriction.

#### `bom_site`

Site approval associations for a BOM, independently of which items share it (replaces `bom_facility`).

| Column | Type / relationship | Description |
|---|---|---|
| `bom_id` | uuid FK → bom.id | BOM |
| `site_location_id` | uuid FK → location.id | Site associated with the BOM (`location.site = true`) |
| `active` | boolean NOT NULL DEFAULT true | Whether this BOM is currently approved for new work-order generation at this site |

**Note:** PK `(bom_id, site_location_id)`. Site-specific revisions reference the association regardless of its current `active` value. Deactivation prevents new work orders from being generated using this BOM at this site; it does not delete or invalidate existing revisions, previously generated work orders, or their historical references.

#### `bom_revision`

Site-specific revision of a reusable BOM's operations, work-center assignments, and standard requirements.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Revision identity |
| `bom_id` | uuid FK → bom.id | Owning reusable BOM |
| `site_location_id` | uuid FK → location.id | Site for which this revision's operation resources are defined (`location.site = true`) |
| `revision` | text | Revision label scoped to BOM and site |
| `number` | text UQ | Stable formatted BOM number + site number + revision (e.g. `BOM100-PLANT1-A`) |
| `status_id` | integer FK → bom_revision_status.id | Lifecycle |
| `effective_at?` | timestamptz | Effective period start |
| `expiration_at?` | timestamptz | Effective period end |

**Note:** UQ `(bom_id, site_location_id, revision)` and composite FK `(bom_id, site_location_id) → bom_site(bom_id, site_location_id)`. The same revision label may be used independently at different sites; its full `number` is unique. Manufacturing work centers and locations on this revision's operations must belong to `site_location_id`.

#### `bom_operation`

Planned operation within a BOM revision.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Operation identity |
| `bom_revision_id` | uuid FK → bom_revision.id | Owning revision |
| `line_number` | integer | Unique number within revision; ascending values define the strict operation prerequisite order |
| `number` | text UQ | Parent `bom_revision` `number` + `line_number` (e.g. `BOM100-PLANT1-A-10`) |
| `type_id` | integer FK → bom_operation_type.id | Operation classification |
| `operation_yield_pct` | numeric NOT NULL DEFAULT 100 | Good share in percent, above 0 through 100 with up to six places |
| `status_id` | integer FK → bom_operation_status.id | Planned operation status |
| `optional` | boolean NOT NULL DEFAULT false | Whether this operation may be omitted or bypassed in a work order |
| `work_center_id` | uuid FK → work_center.id | Required work center at the BOM revision's site |
| `location_id?` | uuid FK → location.id | Optional planned location at that site |
| `setup_time?` | numeric | Expected setup duration in seconds |
| `run_rate?` | numeric | Planned output units per hour |

**Note:** UQ `(bom_revision_id, line_number)`. `run_rate` stores output units/hour; positive cycle time (seconds/unit) can be entered and converted to `run_rate = 3600 / cycle_time`, not persisted separately. The unit basis is chosen when applying the BOM to an item/work order; the BOM revision has no output UOM. Setup time is seconds. The work center and location belong to the revision site. Operations form one chain in ascending `line_number`; no parallel branches. Optional operations may be omitted at generation or retained for later bypass.

#### `bom_operation_line`

Input, output, or resource requirement of a BOM operation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Line identity |
| `bom_operation_id` | uuid FK → bom_operation.id | Owning BOM operation |
| `line_number` | integer | Line within operation |
| `number` | text UQ | Parent `bom_operation` `number` + `line_number` (e.g. `BOM100-PLANT1-A-10-1`) |
| `type_id` | integer FK → bom_operation_line_type.id | Input/output role |
| `status_id` | integer FK → bom_operation_line_status.id | Planned requirement/output status |
| `requirement_id?` | uuid FK → operation_requirement.id | Input requirement class; NULL on outputs |
| `item_id?` | uuid FK → item.id | Input material or produced item |
| `item_revision_id?` | uuid FK → item_revision.id | Optional item revision |
| `quantity_per_unit?` | numeric | Standard input/output quantity per produced unit; interpreted for the selected item when planning a work order |
| `component_yield_pct` | numeric NOT NULL DEFAULT 100 | Usable share in percent, above 0 through 100 with up to six places |
| `variable_consumption` | boolean NOT NULL DEFAULT false | Allow variable use in the simulation |
| `uom_id?` | uuid FK → unit_of_measure.id | Unit of requirement/output |
| `inventory_type_id?` | integer FK → inventory_type.id | Stock/WIP classification when applicable |

**Note:** UQ `(bom_operation_id, line_number)`. `requirement_id` classifies input requirements and is NULL for outputs; explicit output lines are optional. The primary produced item is chosen by the work order, so a reusable BOM must not hard-code that item on its primary-output line. An explicit output `item_id`, if present, denotes a fixed secondary output/byproduct. Input item quantities use the input item's applicable UOM. The production-unit basis of `quantity_per_unit` is determined when the BOM is applied to a selected item/work order, not by a UOM field on the BOM revision.

#### `work_order`

Production order with primary product, quantity, and selected BOM.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Order identity |
| `number` | text UQ | Work-order number; platform sequence `work_order` |
| `subsidiary_id` | uuid FK → subsidiary.id | Owning transactional subsidiary (must match `site_location.subsidiary_id`) |
| `type_id` | integer FK → work_order_type.id | Order classification |
| `status_id` | integer FK → work_order_status.id | Order lifecycle |
| `site_location_id` | uuid FK → location.id | Producing site (`location.site = true`) |
| `item_id` | uuid FK → item.id | Primary item being produced |
| `item_revision_id?` | uuid FK → item_revision.id | Selected item engineering version/revision |
| `demand_pool_id` | uuid FK → demand_pool.id | Ownership pool (defaults to `'common'`) |
| `bom_id?` | uuid FK → bom.id | Selected reusable BOM, if planned from one |
| `bom_revision_id?` | uuid FK → bom_revision.id | Selected site-specific BOM revision, if used |
| `quantity` | numeric | Planned good units |
| `start_qty` | numeric NOT NULL | Units started, at least `quantity`. The initial difference is planned loss. Starts stay fixed. Each operation works on the units left by earlier operations |
| `scrapped_quantity` | numeric(18, 6) NOT NULL DEFAULT 0 | Units lost until now, in the unit of the order. The sum of the operations. `quantity <= start_qty - scrapped_quantity` |
| `built_quantity` | numeric NOT NULL DEFAULT 0 | Cumulative posted `build.completed_quantity`, converted to the work-order UOM; excludes inactive output |
| `uom_id` | uuid FK → unit_of_measure.id | Production quantity UOM; defaults from item stock UOM |
| `reference_number?` | text | Business reference |
| `required_completion_at?` | timestamptz | Required manufacturing completion date/time |
| `planned_start_at?` | timestamptz | Planned start |
| `planned_end_at?` | timestamptz | Planned finish |
| `issued_at?` | timestamptz | Formal issuance/authorization of the work order |

**Note:** Planned operations/requirements are independent work-order snapshots; work-order plan revisions are not modeled. BOM-generated work requires an eligible `(bom_id, item_id)`, an active `(bom_id, site_location_id)` in `bom_site`, and a `bom_revision_id` belonging to that BOM and work-order site. If a BOM revision is selected, `bom_id` is required. Later site deactivation does not invalidate existing work. The work-order UOM must belong to the produced item's UOM type; BOMs impose no output-UOM family. Generation interprets standard ratios/rates using the selected item and UOM choices; optional operations may be omitted, and the plan may be edited independently of the template. Selection among multiple eligible revisions must be explicit or governed by a separate rule.

#### `work_order_operation`

Planned operation directly owned by a work order.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Planned operation identity |
| `work_order_id` | uuid FK → work_order.id | Owning work order |
| `line_number` | integer | Unique number within work order; ascending values define the strict planned operation prerequisite order |
| `number` | text UQ | Parent `work_order` `number` + `line_number` (e.g. `WO100-10`) |
| `type_id` | integer FK → work_order_operation_type.id | Operation class |
| `operation_yield_pct` | numeric NOT NULL DEFAULT 100 | Good share in percent, above 0 through 100 with up to six places |
| `status_id` | integer FK → work_order_operation_status.id | Planned operation lifecycle |
| `optional` | boolean NOT NULL DEFAULT false | Whether this planned operation can be bypassed; initialized from BOM when generated |
| `work_center_id` | uuid FK → work_center.id | Planned work center |
| `location_id?` | uuid FK → location.id | Optional planned location |
| `quantity?` | numeric | Operation target; may differ from work-order quantity |
| `uom_id?` | uuid FK → unit_of_measure.id | Target quantity UOM; normally defaults from work order |
| `setup_time?` | numeric | Planned setup duration in seconds |
| `run_rate?` | numeric | Planned output units per hour |
| `planned_start_at?` | timestamptz | Planned start of this operation |
| `planned_end_at?` | timestamptz | Planned end of this operation |
| `scrapped_quantity` | numeric(18, 6) NOT NULL DEFAULT 0 | Units lost at this operation, in the unit of the work order |
| `bom_operation_id?` | uuid FK → bom_operation.id | Optional originating BOM operation; NULL for a manually added operation |

**Note:** UQ `(work_order_id, line_number)`. Operations follow one predecessor chain in ascending `line_number`, which need not be consecutive. Resources belong to the work-order site; rerouting may change the planned work center there without changing actual execution. Optionality comes from the BOM when generated but can change on the work order. An optional operation may be omitted during generation or marked `bypassed` later; bypassing satisfies sequencing but is not completion and does not erase past execution/effects. Manually inserted operations use `bom_operation_id = NULL`; populated BOM lineage must belong to the selected revision but does not require identical plan values. `run_rate` (units/hour) is the only stored speed; cycle time is `3600 / run_rate` for positive rates, and may be accepted as input and converted. Setup time is seconds.

#### `work_order_operation_line`

Planned input, output, or resource requirement of a WO operation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Line identity |
| `work_order_operation_id` | uuid FK → work_order_operation.id | Owning operation |
| `line_number` | integer | Number within operation |
| `number` | text UQ | Parent `work_order_operation` `number` + `line_number` (e.g. `WO100-10-1`) |
| `type_id` | integer FK → work_order_operation_line_type.id | Input/output role |
| `status_id` | integer FK → work_order_operation_line_status.id | Planned requirement/output status |
| `requirement_id?` | uuid FK → operation_requirement.id | Input requirement class; NULL for output |
| `item_id?` | uuid FK → item.id | Material/output item when applicable |
| `item_revision_id?` | uuid FK → item_revision.id | Optional revision |
| `demand_pool_id` | uuid FK → demand_pool.id | Ownership pool (defaults to `'common'`) |
| `expected_quantity?` | numeric | Expected absolute quantity |
| `consumed_quantity` | numeric NOT NULL DEFAULT 0 | Command-maintained cumulative issued/consumed quantity in line UOM |
| `quantity_per_unit?` | numeric | Need for one arriving unit before component loss |
| `ratio_numerator?`, `ratio_denominator?` | numeric | Exact ratio saved at conversion |
| `component_yield_pct` | numeric NOT NULL DEFAULT 100 | Usable share in percent, above 0 through 100 with up to six places |
| `variable_consumption` | boolean NOT NULL DEFAULT false | Allow variable use in the simulation |
| `uom_id?` | uuid FK → unit_of_measure.id | Unit |
| `inventory_type_id?` | integer FK → inventory_type.id | Output/input stock/WIP class where applicable |
| `bom_operation_line_id?` | uuid FK → bom_operation_line.id | Optional originating BOM requirement/output line; NULL for unplanned lines |

**Note:** UQ `(work_order_operation_id, line_number)`. `requirement_id` is NULL on outputs; a planned line may optionally reference its originating BOM operation line. A populated source line must belong to the work order's selected BOM revision and, where the parent work-order operation references a BOM operation, must belong to that source operation. Planned requirements may be changed or added without modifying the BOM; no BOM source FK is required for an unplanned line.

#### `build`

Manufacturing completion for one work order. The header counts accepted primary-product output; lines record consumed components and produced output.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Build identity |
| `number` | text UQ | Build number; platform sequence `build` |
| `work_order_id` | uuid FK → work_order.id | Exactly one work order being built |
| `site_location_id` | uuid FK → location.id | Producing site; must match work order (`location.site = true`) |
| `status_id` | integer FK → build_status.id | Build lifecycle |
| `completed_quantity` | numeric | Accepted quantity of the work-order product; excludes scrap output |
| `uom_id` | uuid FK → unit_of_measure.id | Completed-product quantity UOM, compatible with the work-order item |
| `start_at?` | timestamptz | Actual build start |
| `end_at?` | timestamptz | Actual build completion |
| `reference_number?` | text | Optional production/batch reference |
| `external_system_id?` | uuid FK → platform.external_system.id | Project-scoped source-system identity for an externally imported build; independent of integration/connection used |
| `external_id?` | text | External build identifier within the external system |

**Note:** The product and revision are inherited from the work order. For posted builds, `completed_quantity` equals the converted sum of `stock = true` output lines for the work-order item. Scrap and any other item outputs do not contribute. Multiple builds may under- or over-complete a work order; overproduction policy is deferred. Posting is idempotent and attributes inventory through `inv_trx_line.build_line_id`, not an inventory-transaction header FK. Execution and build reporting are separate; input consumption is posted only once. `start_at`/`end_at` are actual times. `external_id` requires `external_system_id`; UQ `(external_system_id, external_id)` applies to populated external build identities, including builds imported through different integrations reaching the same system.

#### `build_line`

Input or output item for one build, recording expected and actual quantities.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Build-line identity |
| `build_id` | uuid FK → build.id | Owning build |
| `line_number` | integer | Number within build |
| `number` | text UQ | Parent `build` `number` + `line_number` (e.g. `BL100-10`) |
| `type_id` | integer FK → build_line_type.id | Input or output (`input`, `output`) |
| `work_order_operation_line_id?` | uuid FK → work_order_operation_line.id | Optional originating planned input/output line |
| `item_id` | uuid FK → item.id | Consumed or produced item |
| `item_revision_id?` | uuid FK → item_revision.id | Item revision, when applicable |
| `expected_quantity` | numeric | Expected quantity for this build (not the BOM per-unit rate) |
| `quantity` | numeric | Actual consumed or produced quantity |
| `uom_id` | uuid FK → unit_of_measure.id | Input/output quantity UOM |
| `stock` | boolean NOT NULL DEFAULT true | `true` for inputs and accepted outputs; `false` for scrap output only |
| `external_id?` | text | External line identifier in the parent build's external-system namespace |

**Note:** UQ `(build_id, line_number)`. `build_line_type` has only `input` and `output` codes. Both represent inventory-tracked items. All inputs require `stock = true`; outputs use `true` for accepted product and `false` only for scrap in the initial scope. Scrap still produces inventory effects with a destination status whose `inventory_status.active = false`. `expected_quantity` is an absolute expectation for this build, not automatically scaled to accepted yield: an attempt at 10 units may have output lines of 10 expected/9 actual accepted and 0 expected/1 actual scrap. Unplanned lines may have zero expected quantity. A populated `work_order_operation_line_id` must belong to this build's work order and match the input/output role; item revisions and UOMs must match the line item. Inventory effects use `inv_trx_line.build_line_id`; multiple effects may refer to one build line. Independent material posting before a build, if later supported, requires a separate reconciliation decision. `external_id` is a subordinate, **build-local** line identifier, qualified by the parent `build` (and transitively its `external_system_id`), and requires that parent source to be present.

#### `production_assignment`

Group of planned production work dispatched to resources.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Assignment identity |
| `number` | text UQ | Assignment number; platform sequence `production_assignment` |
| `site_location_id` | uuid FK → location.id | Site (`location.site = true`) |
| `type_id?` | integer FK → production_assignment_type.id | Optional assignment type |
| `status_id` | integer FK → production_assignment_status.id | Assignment state |
| `planned_start_at?` | timestamptz | Expected start |
| `planned_end_at?` | timestamptz | Expected completion |

#### `production_assignment_operation`

Assigned quantity of a particular work-order operation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Assignment-operation identity |
| `production_assignment_id` | uuid FK → production_assignment.id | Owning assignment |
| `line_number` | integer | Unique number within parent; does not determine execution order |
| `number` | text UQ | Parent `production_assignment` `number` + `line_number` (e.g. `PA100-10`) |
| `work_order_operation_id` | uuid FK → work_order_operation.id | Planned operation |
| `quantity` | numeric | Assigned quantity |
| `uom_id` | uuid FK → unit_of_measure.id | Unit |
| `work_center_id?` | uuid FK → work_center.id | Assigned work center |
| `location_id?` | uuid FK → location.id | Assigned location |
| `planned_start_at?` | timestamptz | Expected start |
| `planned_end_at?` | timestamptz | Expected end |
| `status_id` | integer FK → production_assignment_operation_status.id | Assignment-line state |

**Note:** UQ `(production_assignment_id, line_number)`.

#### `production_assignment_operation_employee`

Employees planned for an assignment operation.

| Column | Type / relationship | Description |
|---|---|---|
| `production_assignment_operation_id` | uuid FK → production_assignment_operation.id | Assigned production operation |
| `employee_id` | uuid FK → employee.id | Planned employee |

**Note:** PK `(production_assignment_operation_id, employee_id)`. Planned participation only; actual participants are recorded separately.

#### `production_assignment_operation_equipment`

Equipment planned for an assignment operation.

| Column | Type / relationship | Description |
|---|---|---|
| `production_assignment_operation_id` | uuid FK → production_assignment_operation.id | Assigned production operation |
| `equipment_id` | uuid FK → equipment.id | Planned equipment |

**Note:** PK `(production_assignment_operation_id, equipment_id)`. Planned participation only; actual participants are recorded separately.

#### `production_execution`

Actual production session involving one or more planned operations.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Execution identity |
| `number` | text UQ | Execution number; platform sequence `production_execution` |
| `site_location_id` | uuid FK → location.id | Execution site (`location.site = true`) |
| `type_id?` | integer FK → production_execution_type.id | Optional execution classification |
| `status_id` | integer FK → production_execution_status.id | Execution status |
| `started_at?` | timestamptz | Start |
| `ended_at?` | timestamptz | End |

#### `production_execution_operation`

Actual performance of one planned work-order operation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Actual operation identity |
| `production_execution_id` | uuid FK → production_execution.id | Parent execution |
| `line_number` | integer | Unique number within parent; does not determine execution order |
| `number` | text UQ | Parent `production_execution` `number` + `line_number` (e.g. `PEX100-10`) |
| `work_order_operation_id` | uuid FK → work_order_operation.id | Planned operation performed |
| `production_assignment_operation_id?` | uuid FK → production_assignment_operation.id | Optional matching planned assignment |
| `work_center_id` | uuid FK → work_center.id | Actual work center |
| `location_id` | uuid FK → location.id | Actual production location |
| `status_id` | integer FK → production_execution_operation_status.id | Actual operation status |
| `quantity?` | numeric | Target operation quantity |
| `completed_quantity?` | numeric | Completed operation work; not stock authority |
| `uom_id?` | uuid FK → unit_of_measure.id | Operation progress unit |
| `started_at?` | timestamptz | Operation start |
| `ended_at?` | timestamptz | Operation end |

**Note:** UQ `(production_execution_id, line_number)`. If assigned, `production_assignment_operation_id` must reference the same planned work-order operation.

#### `production_execution_line`

Actual input, output, or requirement work in a production operation.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Actual line identity |
| `production_execution_operation_id` | uuid FK → production_execution_operation.id | Owning actual operation |
| `line_number` | integer | Actual line number |
| `number` | text UQ | Parent `production_execution_operation` `number` + `line_number` (e.g. `PEX100-10-1`) |
| `work_order_operation_line_id?` | uuid FK → work_order_operation_line.id | Planned input/output requirement, if explicit |
| `status_id` | integer FK → production_execution_line_status.id | Actual line status |
| `inventory_id?` | text FK → inventory.id | Actual participating inventory identity, if applicable |
| `item_id?` | uuid FK → item.id | Actual input/output item, if applicable |
| `item_revision_id?` | uuid FK → item_revision.id | Actual revision, if applicable |
| `quantity?` | numeric | Target quantity for this actual line |
| `completed_quantity?` | numeric | Reported line progress, not inventory balance |
| `uom_id?` | uuid FK → unit_of_measure.id | Actual line quantity unit |
| `started_at?` | timestamptz | Line start |
| `ended_at?` | timestamptz | Line end |

**Note:** UQ `(production_execution_operation_id, line_number)`. Optional planned line belongs to the work-order operation of the parent actual operation. Lines for implicit WIP or authorized unplanned work may have no planned-line FK.

#### `production_execution_operation_employee`

Employees participating in an actual production operation.

| Column | Type / relationship | Description |
|---|---|---|
| `production_execution_operation_id` | uuid FK → production_execution_operation.id | Actual operation |
| `employee_id` | uuid FK → employee.id | Participating employee |

**Note:** PK `(production_execution_operation_id, employee_id)`.

#### `production_execution_operation_equipment`

Equipment participating in an actual production operation.

| Column | Type / relationship | Description |
|---|---|---|
| `production_execution_operation_id` | uuid FK → production_execution_operation.id | Actual operation |
| `equipment_id` | uuid FK → equipment.id | Participating equipment |

**Note:** PK `(production_execution_operation_id, equipment_id)`.

#### `production_execution_event`

Typed operational event within production execution.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Event identity |
| `production_execution_id` | uuid FK → production_execution.id | Parent execution |
| `production_execution_operation_id?` | uuid FK → production_execution_operation.id | Participating actual operation |
| `production_execution_line_id?` | uuid FK → production_execution_line.id | Specific actual line, when applicable |
| `sequence?` | integer | Optional source-scoped sequence |
| `type_id` | integer FK → production_execution_event_type.id | Occurrence type |
| `occurred_at` | timestamptz | Event time |
| `employee_id?` | uuid FK → employee.id | Associated employee |
| `equipment_id?` | uuid FK → equipment.id | Associated equipment |
| `location_id?` | uuid FK → location.id | Event location |
| `payload?` | jsonb | Event-specific measurements or details |

**Note:** Actual-line and actual-operation references, when populated, must belong to the stated execution.

### 5. Inventory and inventory effects

#### `lot`

Each lot belongs to one item.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | text PK, platform sequence `lot` | Permanent lot number |
| `item_id` | uuid NOT NULL FK → item.id | Item in this lot |
| `expiration_at?` | timestamptz | Time the lot expires, or NULL if it never expires |
| `status_id` | integer NOT NULL FK → lot_status.id | Current lot status |

`lot_id_format` requires 1 to 64 printable ASCII characters and excludes spaces. The `lot_id_immutable` trigger rejects changes to the lot number.
Use `expiration_at` to tell whether a lot has expired. Expiration does not change the lot status.

#### `inventory`

Permanent identity for individual stock/WIP or composite containment.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | text PK; platform sequence `inventory` | Permanent, scannable inventory number and sole identity; nonempty ASCII, max 64 characters |
| `composite` | boolean NOT NULL DEFAULT false | Structural classification; must match `inventory_type.composite` |
| `parent_inventory_id?` | text FK → inventory.id | Immediate composite parent, if any; acyclic hierarchy |
| `item_id?` | uuid FK → item.id | NOT NULL for individual inventory; must be NULL for composites |
| `lot_id?` | text FK → lot.id | Optional lot for the same item |
| `item_revision_id?` | uuid FK → item_revision.id | Optional manufacturing/engineering revision |
| `demand_pool_id?` | uuid FK → demand_pool.id | NOT NULL for individual inventory (defaults to `'common'`); NULL for composites |
| `bom_revision_id?` | uuid FK → bom_revision.id | Current applicable manufacturing definition, maintained by authorized inventory effects |
| `work_order_operation_id?` | uuid FK → work_order_operation.id | Last producing/advancing WO stage; direct WO lookup |
| `quantity?` | numeric | Individual stock balance; NULL for composites |
| `uom_id?` | uuid FK → unit_of_measure.id | Required and normally fixed for individual identities; NULL for composites |
| `location_id` | uuid NOT NULL FK → location.id | Current or last recorded location (`location_type.stockable = true`) |
| `type_id` | integer FK → inventory_type.id | Stock/WIP or containment classification; must agree with `composite` |
| `status_id` | integer FK → inventory_status.id | Current inventory status; ordinary status lookup |

**Note:** `id` is generated once, immutable, and displayed as Inventory Number; no separate `number` exists. Enforce the immutable key against updates through application SQL, not only by withholding a generated CRUD action. Individual inventory requires an inventory-tracked `item_id`, `demand_pool_id`, nonnegative `quantity`, and `uom_id` (defaulted from the item's `stock_uom_id`); composites have none of these. `location_id` is always present. Structural classification is stable in ordinary operation; parent/descendant locations must agree. Zero-balance identities retain their last location. Composites may be created without an inventory transaction.

The foreign key `inventory_lot_fk` matches `(lot_id, item_id)` to the unique key `lot(id, item_id)`. The check `inventory_composite_has_no_lot` requires `lot_id IS NULL` for composite rows.

**Type/structure consistency:** `inventory.composite = inventory_type.composite` for the selected `type_id`, on creation and every subsequent type change. Enforce the match with a composite FK `(type_id, composite)` to `inventory_type(id, composite)`; the lookup carries `UQ (id, composite)` for this FK in addition to its `id` PK.

**UOM and ledger history:** Individual inventory has a normally fixed UOM; effects and inventory-business-line bridges use that identity's UOM without repeating it. Ordinary availability requires `inventory_status.active = true` and `location_type.nettable = true`, alongside other eligibility rules.

#### `inventory_receipt_line`

Direct inventory-to-receipt association for fast operational lookup, including PO and transfer receipts.

| Column | Type / relationship | Description |
|---|---|---|
| `inventory_id` | text FK → inventory.id | Associated individual inventory identity |
| `receipt_line_id` | uuid FK → receipt_line.id | Posted purchase-order or transfer receipt line |
| `quantity` | numeric NOT NULL | Cumulative received quantity attributed to this identity and line, in `inventory.uom_id` |

**Note:** PK `(inventory_id, receipt_line_id)`. Each bridge row references individual (`composite = false`) inventory. Repeated postings to the same pair accumulate quantity. Posting maintains the bridge atomically with the receipt and inventory changes.

#### `inventory_fulfillment_line`

Direct inventory-to-fulfillment association for fast operational lookup, including SO and transfer dispatches.

| Column | Type / relationship | Description |
|---|---|---|
| `inventory_id` | text FK → inventory.id | Associated individual inventory identity |
| `fulfillment_line_id` | uuid FK → fulfillment_line.id | Posted sales-order or transfer fulfillment line |
| `quantity` | numeric NOT NULL | Cumulative dispatched quantity attributed to this identity and line, in `inventory.uom_id` |

**Note:** PK `(inventory_id, fulfillment_line_id)`. Each bridge row references individual inventory. Transfer dispatch is nonterminal; sales fulfillment is terminal for ordinary inventory use.

#### `inventory_build_line`

Direct inventory-to-build-line association for fast lookup of component consumption and produced output.

| Column | Type / relationship | Description |
|---|---|---|
| `inventory_id` | text FK → inventory.id | Associated individual inventory identity |
| `build_line_id` | uuid FK → build_line.id | Posted build input or output line |
| `quantity` | numeric NOT NULL | Cumulative consumed or produced quantity attributed to this identity and line, in `inventory.uom_id` |

**Note:** PK `(inventory_id, build_line_id)`. Each bridge row references individual inventory. Input and output build lines use the same association; `build_line.type_id` identifies the direction, and posted `stock = false` output still creates an inventory effect and a bridge row.

**Bridge quantity semantics:** The three bridges record nonnegative business-line participation quantities, not live `inventory.quantity`. They are operational summaries maintained with posting and reconciled with the business lines and `inv_trx_line` history.

#### `inv_trx`

Atomic posted inventory transaction, with optional execution origin.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Transaction identity |
| `number` | text UQ | Inventory transaction business number; platform sequence `inv_trx` |
| `occurred_at` | timestamptz | Authoritative business/financial transaction time; distinct from the recording stamp `created_at` |
| `reason_code?` | text | Administrative/exception reason when required |
| `production_execution_id?` | uuid FK → production_execution.id | Originating production execution, if any |
| `warehouse_execution_id?` | uuid FK → warehouse_execution.id | Originating warehouse execution, if any |

**Note:** At most one execution origin (production or warehouse). Build posting may occur with or without an execution; only `inv_trx_line.build_line_id` provides its business attribution. Posting must be idempotent. `occurred_at` governs business chronology, including backdated entries; `created_at` provides a separate recording chronology, not exact commit order.

**Ledger immutability and correction:** Once committed, an `inv_trx` and all its `inv_trx_line` effects are immutable: no update, delete, renumbering, or addition to that transaction, including by administrators. Neither model retains a separate row-change audit history (`audit_log.retention = "none"`). Enforce no update/delete through database guards (e.g. authored triggers) and ensure effects can be inserted only as part of the original atomic posting, never appended to an already committed transaction. Inventory-affecting edits to mutable business documents instead create a new `inv_trx` with adjustment-classified `inv_trx_line` effects; `reason_code` records a correction reason when required.

#### `inv_trx_line`

Quantity or state change for one inventory identity.

| Column | Type / relationship | Description |
|---|---|---|
| `id` | uuid PK | Effect-line identity |
| `inv_trx_id` | uuid FK → inv_trx.id | Atomic parent transaction |
| `line_number` | integer | Unique order/display number within transaction, not execution sequence |
| `ref?` | text | Repeatable transaction-local effect grouping tag |
| `inventory_id` | text FK → inventory.id | Single affected identity |
| `type_id` | integer FK → inv_trx_line_type.id | Inventory action classification, including adjustments |
| `src_quantity` | numeric NOT NULL | Participating input quantity; nonnegative |
| `dst_quantity` | numeric NOT NULL | Participating output quantity; nonnegative |
| `src_location_id?` | uuid FK → location.id | Before location of continuing identity |
| `dst_location_id?` | uuid FK → location.id | After location of continuing identity |
| `src_parent_inventory_id?` | text FK → inventory.id | Before direct parent |
| `dst_parent_inventory_id?` | text FK → inventory.id | After direct parent |
| `src_demand_pool_id?` | uuid FK → demand_pool.id | Before ownership pool |
| `dst_demand_pool_id?` | uuid FK → demand_pool.id | After ownership pool |
| `src_status_id?` | integer FK → inventory_status.id | Before inventory status |
| `dst_status_id?` | integer FK → inventory_status.id | After inventory status |
| `src_inventory_type_id?` | integer FK → inventory_type.id | Before inventory type (stock/WIP or composite category) |
| `dst_inventory_type_id?` | integer FK → inventory_type.id | After inventory type (stock/WIP or composite category) |
| `src_item_revision_id?` | uuid FK → item_revision.id | Before item revision |
| `dst_item_revision_id?` | uuid FK → item_revision.id | After item revision |
| `src_bom_revision_id?` | uuid FK → bom_revision.id | Before BOM revision |
| `dst_bom_revision_id?` | uuid FK → bom_revision.id | After BOM revision |
| `src_work_order_operation_id?` | uuid FK → work_order_operation.id | Before manufacturing stage |
| `dst_work_order_operation_id?` | uuid FK → work_order_operation.id | After manufacturing stage |
| `production_execution_line_id?` | uuid FK → production_execution_line.id | Actual production requirement-line attribution |
| `build_line_id?` | uuid FK → build_line.id | Build input or output business-line attribution for this inventory effect |
| `warehouse_execution_line_id?` | uuid FK → warehouse_execution_line.id | Actual warehouse requirement-line attribution |
| `receipt_line_id?` | uuid FK → receipt_line.id | Associated receipt business line |
| `fulfillment_line_id?` | uuid FK → fulfillment_line.id | Associated sales or transfer fulfillment business line; only sales fulfillment is terminal |

**Note:** UQ `(inv_trx_id, line_number)`. No persisted `number` or redundant text unique index: render a display number from immutable `inv_trx.number` and `line_number` (e.g. `IT100-10`). Signed quantity delta is always `dst_quantity - src_quantity` in the referenced inventory identity's UOM. A shared `(inv_trx_id, ref)` tags related effects; `ref` is not unique or a FK. Composite state-only effects use `0 → 0`. Changing stock ownership between pools (e.g., releasing leftover project stock back to `'common'`) posts an immutable `inv_trx_line` recording `src_demand_pool_id` → `dst_demand_pool_id`.

## Standard type/status lookups

| Lookup family | Fields |
|---|---|
| `*_type` | `id integer PK`, identity-generated; `code text UQ`, `name text` |
| `*_status` | `id integer PK`, identity-generated; `code text UQ`, `name text` |

Both families use `GENERATED BY DEFAULT AS IDENTITY`; normal seed inserts omit `id` and resolve existing records by `code`. Existing referencing columns retain their role-specific names (`type_id`, `status_id`, `src_status_id`, etc.). `address_type` and `contact_type` follow the same convention; pure relationship tables retain their composite PKs.

- **Location type:** `location_type` extends `*_type` with `site boolean NOT NULL DEFAULT false`, `stockable boolean NOT NULL DEFAULT true`, `nettable boolean NOT NULL DEFAULT true`, and `UQ (id, site)` to support the composite FK `(type_id, site)` from `location`.
- **Item type:** `item_type` extends `*_type` with `inventory boolean NOT NULL`. A type with `inventory = true` identifies inventory-tracked items; `false` identifies non-inventory items.
- `lot_status` extends `*_status` with `active boolean NOT NULL DEFAULT true`. The codes are `active`, `hold` and `closed`. Only `active` has `active = true`.
- **Inventory type:** `inventory_type` extends `*_type` with `composite boolean NOT NULL` and `UQ (id, composite)` to support the composite FK from `inventory`.
- **Inventory status:** `inventory_status` extends `*_status` with `active boolean NOT NULL DEFAULT true`, denoting eligibility for ordinary active-stock selection. `active`, `defective`, `consumed`, `fulfilled`, and the protected `in_transit` are individual status codes.
- **Demand-pool & allocation-line status:** `demand_pool_status` and `allocation_line_status` extend `*_status` with `active boolean NOT NULL DEFAULT true`. `allocation_line_status` includes the protected code `rolled_over` (`active = false`) for retired inbound reservations.
- **Order-status lookups:** `purchase_order_status`, `purchase_order_line_status`, `sales_order_status`, `sales_order_line_status`, `work_order_status`, `transfer_order_status`, and `transfer_order_line_status` extend `*_status` with `open boolean NOT NULL` so MRP and operational dashboards deterministically filter active/plannable supply and demand without hardcoding status codes.
- **Build-line type:** `build_line_type` has the seeded codes `input` and `output`; `stock` and destination inventory status distinguish accepted output from scrap.
- **Work-order operation status:** `work_order_operation_status` requires an application-package seed row with stable protected code `bypassed` in every installed environment.

**Referenced type lookups:**

`location_type`, `demand_pool_type`, `allocation_type`, `item_type`, `work_center_type`, `equipment_type`, `vendor_type`, `customer_type`, `address_type`, `contact_type`, `term_type`, `employee_type`, `purchase_order_type`, `purchase_order_line_release_type`, `sales_order_type`, `sales_order_line_release_type`, `transfer_order_type`, `receipt_type`, `fulfillment_type`, `warehouse_order_type`, `warehouse_operation_type`, `warehouse_execution_type`, `warehouse_execution_event_type`, `bom_type`, `bom_operation_type`, `bom_operation_line_type`, `work_order_type`, `work_order_operation_type`, `work_order_operation_line_type`, `build_line_type`, `production_assignment_type`, `production_execution_type`, `production_execution_event_type`, `inventory_type`, `inv_trx_line_type`.

**Referenced status lookups:**

`subsidiary_status`, `location_status`, `demand_pool_status`, `allocation_status`, `allocation_line_status`, `item_status`, `item_revision_status`, `work_center_status`, `equipment_status`, `vendor_status`, `customer_status`, `employee_status`, `purchase_order_status`, `purchase_order_line_status`, `purchase_order_line_release_status`, `sales_order_status`, `sales_order_line_status`, `sales_order_line_release_status`, `transfer_order_status`, `transfer_order_line_status`, `receipt_status`, `receipt_line_status`, `fulfillment_status`, `fulfillment_line_status`, `warehouse_order_status`, `warehouse_operation_status`, `warehouse_operation_line_status`, `warehouse_execution_status`, `warehouse_execution_operation_status`, `warehouse_execution_line_status`, `bom_status`, `bom_revision_status`, `bom_operation_status`, `bom_operation_line_status`, `work_order_status`, `work_order_operation_status`, `work_order_operation_line_status`, `build_status`, `production_assignment_status`, `production_assignment_operation_status`, `production_execution_status`, `production_execution_operation_status`, `production_execution_line_status`, `lot_status`, `inventory_status`.

## Essential access paths

- `location(site_location_id)` and `location(parent_location_id)` — O(1) site containment checks, MRP site rollups, and warehouse tree traversal.
- `inventory(parent_inventory_id)` — immediate children and recursive containment traversal.
- `inventory_lot_idx` indexes `inventory(lot_id)` where `lot_id IS NOT NULL` to find inventory for a lot.
- `inventory_receipt_line(inventory_id, receipt_line_id)` — direct inventory → receipt lines and quantities, backed by the bridge PK.
- `inventory_fulfillment_line(inventory_id, fulfillment_line_id)` — direct inventory → fulfillment lines and quantities, backed by the bridge PK.
- `inventory_build_line(inventory_id, build_line_id)` — direct inventory → build lines and quantities, backed by the bridge PK.
- `allocation_line` partial indexes on active supply/demand FKs (`WHERE status_id` active) — fast operational over-allocation checks and MRP snapshot extraction.
- `inv_trx_line` PK `(id)` — single-effect identity lookup; required by its declared primary key.
- `inv_trx_line` UQ `(inv_trx_id, line_number)` — transaction-local uniqueness, ordering, and retrieving a transaction's effects via the leading `inv_trx_id`; **do not duplicate** with a standalone `inv_trx_line(inv_trx_id)` index absent measured justification.
- `inv_trx_line(inventory_id)` — inventory-effect history and reconciliation; prefer a B-tree as the initial physical access path, and measure actual workload/size before considering alternatives.

**Ledger index economy (physical design guidance, not additional logical keys):** Do not create indexes on every `inv_trx_line` FK by default. For frequently queried sparse attribution FKs such as `receipt_line_id`, `fulfillment_line_id`, `build_line_id`, and warehouse/production execution-line references, consider a *selective* partial B-tree index `ON inv_trx_line (field_id) WHERE field_id IS NOT NULL` only where the access path is justified. Avoid unnecessary `INCLUDE` columns, which enlarge indexes and disable B-tree deduplication.

## Deferred scope and open boundaries

- **General-purpose ID strategy (preference, no schema change):** Rank **(1) all UUIDv7** ahead of **(2) all `bigint`** for independently identified application records; avoid a third, mixed UUIDv7/`bigint` regime chosen by perceived table volume alone.
- **Intercompany transfer mechanics:** Decide whether cross-subsidiary transfers (`src_site.subsidiary_id <> dst_site.subsidiary_id`) execute via an intercompany `transfer_order` (carrying transfer price/valuation) or paired internal `purchase_order` + `sales_order` documents.
- **Multi-currency:** `subsidiary` provides the future anchor for `base_currency_code` and FX revaluation when WAMN expands beyond a single application currency.
- **Same-building instant financial transfer:** Optional single-command atomic dispatch + receipt for zero-distance intra-subsidiary transfers (e.g., warehouse site → production-line site under one roof), preserving the full `transfer_order` audit trail.
- **Posting attribution:** Determine when an inventory effect must carry exactly one of `receipt_line_id`, `fulfillment_line_id`, or `build_line_id`; ordinary moves and adjustments may carry none. No exclusivity constraint is fixed now.
- **Administrative correction:** Define permissions, adjustment reasons, and resolution of edits affecting inventory already consumed, transferred, or fulfilled.
- **Inventory quantity UOM (decision pending):** **Preferred — family base unit.** Persist `inventory.quantity`, all `inv_trx_line` quantities, and the three inventory-business-line bridge quantities in the immutable base unit of the item's `uom_type_id`. **Alternative — item stock unit.** No inventory-quantity storage-unit change is adopted in this catalog: the current `inventory.uom_id` description remains the previously agreed per-identity rule until finalized.
- **Direct business-document posting (deferred):** Investigate a lightweight path in which an authorized command posts a `receipt` or `fulfillment` and its `inv_trx`/`inv_trx_line` effects atomically, without creating `warehouse_order`/`warehouse_execution` rows.
- As in v0.96, the catalog defers warehouse logistics and counts, production, inventory serialization, integrations and EDI, quality and outside processing.
- **Platform dependencies (verified against `main` `4c0a37f`, 2026-11-26):** Permit application FKs to `platform."user"(id)` and `platform.connection(id)` in the compiler and verification database, including migration privileges; support text-key generated operations if exposed and `uuidv7()` defaults if used; keep protected lookup seed codes (`bypassed`, `in_transit`, `rolled_over`, `input`, `output`) stable.

## Platform alignment reference

Platform baseline: WAMN [`4c0a37f`](https://github.com/dkkloimwieder/wamn/commit/4c0a37f994928623122a099b97cd56639c214b18) (2026-11-26).

- [Application platform schema](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/deploy/sql/app-schema.sql) — user, role, file, numbering and settings.
- [Project catalog and connection schema](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/deploy/sql/catalog-schema.sql) and [system schema](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/deploy/sql/system-schema.sql) — project-owned connection/provenance authority and environment/application bindings.
- [Data access](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/docs/architecture/data-access.md), [record history](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/deploy/sql/record-history.sql) and [migration grants](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/crates/env/src/project_migration.rs) — stamping, numbering, migrations and runtime privileges.
- [Public platform FK validation](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/crates/codegen/src/catalog.rs), [verification database](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/crates/codegen/src/build_database.rs), [generated key support](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/crates/codegen/src/key.rs), [scalar mapping](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/crates/scalar/src/lib.rs) and [default-expression IR](https://github.com/dkkloimwieder/wamn/blob/4c0a37f994928623122a099b97cd56639c214b18/crates/schema/src/ir.rs) — implementation boundaries.

This is a logical catalog revision; no SQL migration, platform implementation or runtime test was performed.
