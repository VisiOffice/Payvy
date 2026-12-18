# Workflows

Every open bill follows the workflow version it arrived under (a vendor's own
active workflow, else the company default, else the built-in default of manual
release by any eligible payment releaser). Editing a workflow creates a new
version through `workflow.propose` and person-only `workflow.accept`, so bills
already in flight are never rewritten.

Where a bill stands is always derived by `payvy_domain::workflow::evaluate` from
live facts (approvals, signals, release, purchase orders, and the current clock).
No status column is stored.

## Step kinds

Every workflow is an ordered list of steps ending in exactly one `pay` step:

1. **`approve`** — one (`require: "any"`) or all (`require: "all"`) of the
   named approvers (or any eligible approver when `approvers` is empty) must
   approve. Bills below `min_amount_cents` skip the step.
2. **`hold`** — waits `days` (1–365) from when the previous step finished.
3. **`wait_for`** — waits for an external signal (`bill.signal`), or for
   `customer_funded` satisfied via PO funding rows (`docs/purchase-orders.md`).
4. **`wait_until`** — waits until a derived calendar date has passed:
   - `what`: `"po_period_end"` (the only supported target).
   - `days_after`: optional integer `0`–`60` (default `0`).
5. **`pay`** — must be the final step (`release: "manual"` or `release: "auto"`).

## `wait_until` (`po_period_end`)

A `wait_until` step with `what: "po_period_end"` holds a bill until the service
period covered by its purchase orders is over (for example, rentals, recurring
services, or containers where credits arrive during the period):

- **Satisfied when:**
  1. The bill has at least one live purchase-order allocation (`state <> 'released'`),
  2. **Every** purchase order the bill is allocated on has a `period_end`, and
  3. The current date is **strictly after** `max(period_end) + days_after`
     (i.e. `today >= max(period_end) + days_after + 1 day`).
- **Time zone:** The company's calendar decides when the date passes. An Admin
  can choose an IANA time zone in Settings → Company or with `org.set_time_zone`.
  Existing and new companies default to UTC unless a zone is chosen. Changing
  it applies immediately to every date rule, including bills already waiting.
  A following hold starts from the instant the wait cleared, or the end of the
  preceding step if that was later.
- **Not satisfied reasons (`status: "waiting_until"`):**
  - No live PO allocation: `"not matched to a purchase order"` (`until` omitted).
  - Any allocated PO lacks `period_end`: `"PO <po_number> has no period end"`
    (or `"POs <list> have no period end"`) (`until` omitted).
  - Target date not yet passed: `"waiting until YYYY-MM-DD, after the period ends"`
    (or `"waiting until YYYY-MM-DD (N days after the period ends)"`) with
    `until: "YYYY-MM-DD"` naming the first company date on which the step passes.
- **No command or job lifts the wait:** once the clock passes `max(period_end) + days_after`,
  re-evaluating the bill moves it past the step automatically.
- **Matches `wait_for`:**
  - A bill in `waiting_until` is never `ready_to_pay`, so the payment worker
    never pays it automatically until the date passes.
  - A bill in `waiting_until` is not waiting on a person and does not appear in
    **Waiting on you** (`inbox.get` / `bill.list { mine: true }`).
  - `bill.release` refuses a bill in `waiting_until` with a conflict naming its
    status (`check_pay_step`), matching `wait_for` and `hold` (there is no
    bypass or override around workflow wait steps).

## Currency

Approval thresholds (`min_amount_cents`) and auto-pay limits are USD amounts. They apply only to USD bills: a bill in another currency never skips an approval for being small and never pays automatically (it waits for a person at its pay step). See [bill-currencies.md](bill-currencies.md).

## Workflow rules (CEL)

Companies can layer company-wide CEL rules on top of their workflows (`rule.propose`, person-only Admin `rule.accept` / `rule.decline`) using person-only vendor groups (`vendor_group.*`, `vendor.group_*`). Rules only add requirements (`require_approval`, `wait_until`, `pay_by`, `hold_for_person`, `no_transfer`, `flag`) and can never weaken person sign-off, separation of duties, limits, or the payment gate. Proposals are statically type-checked against the fact schema and replayed read-only over the last 90 days of bills before acceptance, and bills pin their rule set version at creation (`bills.rule_set_version_id`). See [workflow-rules.md](workflow-rules.md).
