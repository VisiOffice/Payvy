# Custom fields

Custom fields let an Admin define structured company-specific data — such as a
job number, cost centre, project, or customer reference — and attach it to
**bills**, **purchase orders**, and **vendors**.

## The rule that keeps custom fields safe

**A custom field never changes what Payvy does.**

No matching rule, approval step, workflow evaluation, card choice, auto-pay
limit, or payment reads a custom field. Custom fields are stored, shown,
searched, filtered, and exported only. This invariant is enforced in
`payvy-domain` by a source-inspection test (`custom_fields_never_drive_behavior`)
that fails if the workflow, PO matching, card, duty, or quantity modules import
or reference `custom_fields`.

If a field ever needs to drive Payvy behaviour, it must become a first-class
domain concept in its own change.

## Definitions

Definitions are stored per company in `custom_field_defs` (forced RLS), with a
maximum of **30 live definitions** per company.

- **`key`**: lowercase `a-z0-9_`, 1–40 characters, unique per company among live
  definitions, immutable once created.
- **`label`**: display name (1–120 characters).
- **`applies_to`**: one or more of `bill`, `purchase_order`, `vendor`.
- **`kind`**:
  - `text` — string up to 200 characters.
  - `number` — decimal string (kept as text to preserve formatting and exactness).
  - `date` — `YYYY-MM-DD`.
  - `boolean` — `true` or `false`.
  - `choice` — 1 to 200 allowed string options. Options may be added and retired,
    never renamed or deleted in place.
- **`required`**: per-entity boolean flags (`bill`, `purchase_order`, `vendor`).
- **`position`**: display order (`position ASC, key ASC`).
- **`vendor_visible`**: off by default. When it is on and the field applies to
  bills, the vendor portal shows the label and the value on that vendor's
  invoices and nothing else about the field. It still never drives behaviour.
- **`retired_at`**: definitions are never deleted. Retiring a field prevents
  writing new values while keeping existing stored values readable (shown
  read-only with a `Retired` badge). A retired field can be reactivated if the
  company has fewer than 30 live fields and no other live field uses its key.

### Bank and card numbers are refused

Custom fields must never become a place where bank details hide. At both
definition time (`key`, `label`, `choice` options) and write time (`text` and
`number` values), Payvy refuses:

- Bank-detail terms detected by `payvy_domain::requests::mentions_bank` (e.g.
  routing, account number, IBAN, SWIFT, sort code, ACH).
- Contiguous runs of 8 or more digits (routing/account numbers) and 13–19
  space/hyphen-grouped digits (card numbers), while allowing shorter numeric
  codes such as 4–7 digit job numbers, cost centres, and years.

## Commands and permissions

- `custom_field.define`, `custom_field.update`, `custom_field.retire`,
  `custom_field.reactivate`: **Admin, person-only**.
- `custom_field.list`: Read (`Permission::Request` so Vendor owners can list
  definitions that apply to vendors; company-wide roles see all definitions).
- Setting values:
  - `bill.create`, `bill.update`
  - `po.create`, `po.update`, and `po.set_custom` (values only: an Admin or an agent;
    places no hold on the PO), plus `po.upsert` for external PO senders. A sender's resend
    replaces the keys it sends and keeps a defined field it does not send.
  - `vendor.create`, `vendor.update`
- Agents with prepare scope may set values on bills, POs, and vendors; only a
  person with the Admin role defines or edits definitions.
- Changing only custom values emits `bill.custom_changed`, `po.custom_changed`,
  or `vendor.custom_changed` with `from` and `to` snapshots. A write that
  changes nothing is refused.
- Reads (`*.get` and `*.list`) return:
  - `custom`: object containing only defined keys with stored values.
  - `custom_fields`: array in exact definition order (`position ASC, key ASC`)
    carrying `key`, `label`, `kind`, `value`, `retired`, `required`, `missing`,
    and `unrecognised`.
  - `missing_required_custom`: list of live required fields currently empty on
    the record.
  - On purchase orders only: `other_metadata` (undefined sender keys) and
    `custom_unrecognised` (defined keys whose stored sender value doesn't match
    the definition's type or choices).

## What `required` does — and does not do

Marking a custom field `required` on an entity means:

- A **person** cannot save that entity in the app or via a person command
  without providing a value (nor clear a required value).
- It **never** blocks an **agent**, the **PO sender path** (`po.upsert`),
  **email import**, or **extraction** from creating a bill, PO, or vendor. Those
  create the record with the field empty, and Payvy flags it with
  `"Missing: <label>"` (`missing_required_custom`).
- A missing required custom field **never changes a bill's evaluated workflow
  status** and **never holds or blocks a payment**.

## Existing PO metadata

Purchase orders store custom field values in the existing `purchase_orders.metadata`
JSONB column with no data migration:

- When an external sender writes `metadata` via `po.upsert`, Payvy **never
  refuses** a key that matches a live definition even if the value has the wrong
  type or isn't in a choice list, and never enforces `required`. That way, an
  Admin defining a field never breaks an existing PO integration. Mismatched
  values are stored as sent and flagged as `"Unrecognised value"` until fixed.
- Keys with no matching definition remain stored and appear in a collapsed
  **"Other data from the sender"** read-only section on the PO.
- An Admin can promote any undefined sender key in one click (**"Make this a
  field"**), which calls `custom_field.define` with that key.

## Search and filtering

- `bill.list`, `po.list`, and `vendor.list` accept
  `custom: { "<key>": value | [value1, value2, ...] }` for exact matching (a
  list matches any of its values).
- All SQL is static with **up to 3 custom field filter slots** per request;
  filtering on more than 3 custom fields in one request is refused.
- `q` text search on `bill.list`, `po.list`, and `vendor.list` also matches
  defined `text` custom fields (case-insensitive substring).
- Vendor owners see and filter custom fields only on vendors they own, and
  `custom_field.list` returns only vendor-scoped definitions to them.
- Outgoing webhooks continue to deliver event IDs and kinds only; the custom
  field values themselves appear in the event feed (`event.list`).
