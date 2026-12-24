# Purchase orders

Purchase orders (PO Matching Spec v2) let a company say what each vendor is authorized to bill
and hold back payment of bills that aren't matched to one. Commands are `po.*` in the registry
(`crates/payvy-domain/src/commands.rs`), implemented in
`crates/payvy-server/src/commands/purchase_orders.rs`.

## The company switch

Purchase orders are **off** until an admin turns them on (`po.configure`, person only, Admin;
Settings > Purchase orders in the app). `po.settings` reports `{enabled, updated_at, updated_by}`.
The setting lives in `po_company_settings`; no row means off. Turning it on or off emits
`po.settings_changed` with `from` and `to`; asking for the state it is already in is refused.

While off:

- Every `po.*` write (create, update, activate, close, cancel, import, set_vendor_settings,
  match_apply, allocation_accept, allocation_reverse, override) is refused with a conflict that
  says an admin can turn them on. Reads (`po.get`, `po.list`, `po.vendor_settings`,
  `po.match_preview`) still work.
- The payment gate does nothing: no bill has a PO exception, so turning purchase orders off never
  blocks a release, auto-pay or mark-paid.
- Rejecting or voiding a bill still releases its allocations, so capacity isn't stranded.
- The app hides the Purchase orders nav entry and the bill page's PO section (`bill.get` reports
  `purchase_orders.enabled`; the signed-in session reports `features.purchase_orders`).

While on, whether a vendor's bills require a PO and its overage caps stay per vendor
(`po.set_vendor_settings`, table `vendor_po_settings`). They apply live, including to bills
already in flight, because the gate is on money leaving rather than on the workflow a bill
pinned.

## Closing and canceling with allocations standing

Closing or canceling (Q6, as proposed in review) stops new allocations — only active
POs take them — but reserved and consumed allocations already made stand, and nothing
is released implicitly. Their bills carry a blocking `ineligible_po` exception until
the allocation is reversed with `po.allocation_reverse` or a person permits the bill
with `po.override`. A closed or canceled PO shows nothing available
(`available_cents` is 0), since it never takes an allocation again; authorized, reserved
and consumed still report what stands. A suspended or draft PO keeps its available
figure, which is what reactivation or activation makes available.

## Suspended purchase orders

`po.suspend` (person only, Admin, with a reason) pauses an active PO without ending it:
existing allocations stand and keep counting, new allocations are refused, and bills
allocated to it carry a blocking `suspended_po` exception until `po.reactivate` (person
only, Admin) makes it active again — or a person permits one bill with `po.override`.
Suspending emits `po.suspended` with the reason; reactivating emits `po.reactivated`.
A suspended PO can still be closed or canceled.

## The enumerated policy registry

Vendor/company-specific cases (an invoice larger than its order period, a suspended
order, what customer funding counts) are data, never core code. Policies live in
`vendor_po_policies`, versioned like workflows, either as the **company default**
(`vendor_id` omitted) or **per vendor**: `po.policy_set` (person only, Admin — with the
sole agent exception of per-vendor `period_rule`) supersedes the active version for that
scope with a new immutable one and emits `po.policy_changed`; asking for what is already
in force is refused. Every bill pins the effective version in force when it is created
(the vendor's own active version, else the company default active version, else none) in
`bills.policy_version_id`, so a policy change applies to new bills and never rewrites
one in flight. A bill with no pin reads the defaults. `po.policy_get` reports the
effective version in force (0 is the built-in defaults) and its `source` (`vendor`,
`company`, or `default`). Agents may not set policy (except per-vendor `period_rule`
with a reason); agent-proposed policy changes are a later build.

The first registered policy is `over_period` — an invoice whose date falls outside the
service period of the PO it is allocated to:

- `flag_only` (the default): flagged beside the bill (`notices` in the PO view, and
  `over_period` on `po.match_preview` candidates), never blocks payment.
- `require_full_cover`: the out-of-period allocations do not count as covering the
  bill; the bill carries a blocking `over_period` exception until a person overrides.

A partly covered bill's shortfall is `over_available` when none of the vendor's active
POs has room for the rest (the cumulative caps are the limit), `uncovered` when room
exists and just isn't used. Both are overridable like any other exception; the caps
themselves are unchanged. For override validity the two are one family: the kind flips
as other bills use the vendor's room (or POs are added or closed) without anything
about the bill changing, so an override permits the shortfall either way it is
labelled today. Its fingerprint binds to the family name `uncovered`, which also
keeps overrides written before `over_available` existed valid.

## Automatic matching

A bill is reserved against a PO without anyone choosing it only when the
answer is plain (`payvy_domain::purchase_orders::auto_match`):

- the invoice prints a PO number (`bills.po_reference`) that names exactly
  one active PO of the bill's vendor, by its number or the vendor's
  reference for it (case, spaces, `#` and dashes don't count, nor a "PO#",
  "P.O. No." or "Purchase Order" label printed in front); or
- it prints no PO number, or one that names no PO, or one that names only
  POs at another street than the invoice prints (a hauler that types PO
  numbers by hand can print another job's), and its service address
  (`bills.service_address`) is that of exactly one active PO of the vendor
  whose period holds the invoice date. When several there are in period,
  the one whose unbilled amount is exactly the bill is the answer, if
  exactly one is: a rental and its overweight charge at one site are told
  apart by what each has left. Addresses compare by house number and street name
  ("8932 Beverlywood Street, Los Angeles" = "8932 BEVERLYWOOD ST.", and a
  city printed after the street type on the same line is not the street); a
  block that opens with a name ("Acme LLC, 8932 Beverlywood St") is read
  from its first part that starts with a house number; an address with
  no house number never matches;
- and that PO's unbilled amount (authorized less reserved and consumed,
  never the overage allowance) covers the whole bill, and the bill is open,
  unreleased and has no allocation yet.

A printed PO number naming a PO at the invoice's own street still decides,
even when that PO can't take the bill. Two candidates with no exact amount
between them, a partial cover or nothing printed is left for a person.

### Which period a bill belongs to: `period_rule`

By default (`invoice_date`) a bill belongs to the period its invoice date
falls in, exactly as above. A vendor whose invoices are dated ahead of the
period they bill can be set to `nearest_start` (a per-vendor policy in the
registry, pinned on the bill like the rest; the Purchase orders tab, or
`po.policy_set`):

1. Among the POs the bill's identifier names (its printed PO number or
   vendor reference — several POs sharing one reference are narrowed this
   way under `nearest_start` only — else its service address), a PO **can
   take** the bill when the invoice date is on or after 14 days before its
   period starts (`LEAD_DAYS`) and on or before its period ends. A PO with
   no period start is judged by the invoice-date rule under either policy; beside
   another PO that can take the bill it is never the nearer one, so a person decides.
2. The bill belongs to the PO whose period starts nearest the invoice date.
   A tie is not an answer: nothing is matched and a person decides.
3. That one PO must cover the whole bill from its unbilled amount. If it
   can't, **nothing is matched** — never the next nearest, never the
   earliest with room. The caps are what stop a second payment for the
   same period, and a full PO is exactly the signal a person needs.

Worked example, one container at one address, $99 per 28-day period:

| PO | Period | Invoice dated | Goes to |
|---|---|---|---|
| P15 | 11/03 – 11/30 | 11/05 | P15 (2 days from its start; outside P16's lead) |
| P16 | 12/01 – 12/28 | 11/25 | P16 (6 days from its start, 22 from P15's) |

The bill says why when it doesn't match: no PO can take this date (naming
the nearest period), two periods start equally near (naming both), or the
nearest period has no room (naming it and what is left). An allocation to a
PO that can take the bill under the bill's pinned rule is not out of period
for `over_period` either.

Set the policy **before** entering that vendor's bills: a bill pins its
policy at creation, so changing it does not re-match bills already entered
(`po.match_retry` uses the pin too); earlier bills are matched by hand.

`period_rule` is the one policy an agent may set: it chooses between a
vendor's own POs and cannot raise a cap, skip an approval, or create cover
that no PO gives. An agent's `po.policy_set` naming any other policy is
refused outright, and an agent must give a reason (recorded on the version
and its event, with the agent's name). Every other policy stays person-only
Admin.

It runs when a bill is created (`bill.create`, which takes `po_number` and
`service_address`, or reads them from the extraction) and whenever a PO
becomes active or is sent again (`po.activate`, `po.reactivate`,
`po.upsert`), for the vendor's open bills with no PO yet, so an invoice
that arrives before its PO is placed when the PO comes. Results carry
`auto_matched`. Like `po.match_apply` it only reserves: approval, release
and every exception are unchanged, and `po.allocation_reverse` undoes it.
It is recorded as `po.match_applied` by Payvy's `workflow` agent, with
`automatic`, the `rule` and the caller in `triggered_by`.

On the bill page, **Available purchase orders** puts orders with a matching site, address or reference first when their period includes the invoice date. Each row shows its address and service period. A reference counts as printed when it matches the invoice’s vendor reference, account number or PO number, or a whole token in the invoice text with at least five normalized letters and digits. If a different available order agrees with a printed address or reference, the reservation offers both orders. **Reserve all** checks each allocation before saving the batch. When the alternate order has less room, choose the amount and review the shortfall. After a hand match, a person can click matching invoice text to save an example or skip the form. These comparisons use the same street and reference keys as automatic matching.

If a match or reservation is refused on the bill page, the page refreshes the
bill, its funding status and the available purchase orders before showing the
reason. If another reservation already covers the payable amount, the message
shows how much is matched. If a proposed match would exceed the payable
amount, the message shows both the proposed total and what the bill pays.

Bills from before this change kept no PO number or address, so they are
matched by a person as before.

## Hint backfill, match retry, and learned examples

When an open, unmatched bill has a NULL `po_reference` or `service_address`
but its stored reading has a value for it, automatic matching (`place_bill` /
`auto_match_bill`, including when a PO activates or is resent) copies the
missing hint onto the bill first and emits `bill.po_hints_filled` (source
`stored_reading`). A hint already on the bill is never overwritten.

- **`po.match_retry`** (Routine, `Prepare` permission) runs that hint fill and
  the plain automatic-matching rule on one open, unmatched bill. Its result
  always returns a structured `diagnosis` (`payvy_domain::purchase_orders::diagnose_auto_match`):
  either `matched` (PO and rule) or `not_matched` with a closed reason
  (`purchase_orders_off`, `no_active_po`, `no_hints`, `po_number_names_none`,
  `address_names_none`, `several_candidates`, `not_in_period`, or
  `not_covered`), the candidate count, and the PO number for single-candidate
  cases. `bill.get` also includes `purchase_orders.diagnosis` for any open,
  unmatched bill whose vendor has active POs.
- **Tagging evidence on a manual match** (`vendor_field_examples`):
  `po.match_apply` accepts an optional `evidence` array (`{ field, quote, page? }`),
  and **`po.match_tag`** (Routine, person-only, `Prepare`) records evidence
  for a bill that already has allocations. Supported fields are
  `po_reference`, `service_address`, and `vendor_reference`. The two reference fields accept the PO number, the PO’s vendor reference or its live site’s reference. A vendor reference can also teach a live site its first reference if the quote is found in the invoice text. Service addresses use the same street key as PO matching.
  `po.match_evidence` reports `matches`, `teaches` or `differs` per field. The form sends the first two kinds to `po.match_tag` with the selected allocated `po_id`. The command returns the saved examples and a per-field outcome in one transaction. If a teaching quote cannot be found, the other valid examples still save. A call that saves nothing returns an error.
  Saved quotes record whether they occur in the document’s extracted text (`grounded`), emit
  `vendor.field_example_added`, and fill NULL `po_reference`/`service_address`
  hints on the bill (`bill.po_hints_filled`, source `person_tag`).
  **`po.example_retire`** (Routine, person-only, `Admin`, with a reason)
  retires a wrong example (`vendor.field_example_retired`). `vendor.get` lists
  the vendor's live examples. In Phase 1, examples are recorded for future
  model guidance and do not change the plain matching rule.

## Quantity matching

Bill lines carry the quantity, unit and unit price as printed (from extraction's
line details, the invoice review, or `bill.create` input); PO lines already stored
theirs. Quantities are exact micro-units — no float enters the arithmetic
(`payvy-domain::quantity`, `invoice_evidence::quantity_micro`).

A bill line belongs to a PO line by normalized description, with the unit agreeing
when both sides state one. More than one fit is `ambiguous_line`, none is
`unmatched_line`; both are identification findings and never silently map a line.
Against that mapping, quantities are cumulative across every live allocation to
the PO: billing past the ordered quantity is `quantity_over`, and a billed rate
one cent off the PO line's rate is `rate_mismatch` (exact to the cent).

The registry's `quantity_matching` policy decides what findings do, under the
version the bill pinned: `flag_only` (default) shows them beside the bill — with
ordered/billed/remaining per line and on `po.match_preview` candidates — and
never blocks; `enforce` makes `quantity_over` and `rate_mismatch` block payment
like other exceptions (overridable). Lines without quantities, on either side,
are amount-only and not quantity-checked.

Counting rules: a bill counts against a PO only in the share that PO carries of
it — this PO's allocations divided by the bill's allocations across all POs, so
a partly allocated bill is not shrunk by its unallocated remainder, and a bill
split across POs counts its share against each. "Earlier bills" means bills
whose first allocation to the PO came first (`po_allocations.seq`, backfilled
in creation order); a bill that is reversed and re-allocated takes a new place
at the back of that queue.

A bill can stand under several exceptions at once (say, partly uncovered and
quantity-over). The gate requires each to be permitted: an override for one
kind never clears another, and `po.override` permits the first unpermitted one
each time it is used.

## Before deploying the all-exceptions gate (PR #21)

Bills that pass today on one override but carry a second, unpermitted exception
become blocked — the safe direction, but know first. Read-only; run per company
(set `payvy.org_id` or run as a role that can see the company):

```sql
WITH covered AS (
    SELECT bill_id, sum(amount_cents)::bigint AS c FROM po_allocations
    WHERE state <> 'released' AND bill_id IS NOT NULL GROUP BY bill_id)
SELECT b.id, v.name AS vendor, b.invoice_number, o.exception_kind AS override_for
FROM bills b
JOIN vendors v ON v.id = b.vendor_id
JOIN po_overrides o ON o.bill_id = b.id AND o.bill_amount_cents = b.amount_cents
LEFT JOIN covered c ON c.bill_id = b.id
LEFT JOIN vendor_po_settings s ON s.vendor_id = b.vendor_id
WHERE b.state = 'open'
  AND (
       (COALESCE(c.c, 0) < b.amount_cents
        AND o.exception_kind NOT IN ('uncovered', 'over_available', 'no_po'))
    OR (COALESCE(s.require_funding, false)
        AND NOT EXISTS (SELECT 1 FROM signals g WHERE g.bill_id = b.id AND g.key = 'customer_funded'))
    OR EXISTS (SELECT 1 FROM po_allocations a JOIN purchase_orders p ON p.id = a.po_id
               WHERE a.bill_id = b.id AND a.state <> 'released' AND p.status <> 'active'))
ORDER BY b.received_at;
```

Quantity findings under an enforcing policy are computed by the server, not
stored; check bills on vendors whose policy enforces `quantity_matching`
separately in the app after deploy.

## Overrides and automatic payment

A bill payable only because of overrides is never `ready_to_pay`, even at a
workflow's automatic pay step: `workflow::evaluate` gets `payable_by_override`
as a fact (like `release_by_person`) and the bill sits at `awaiting_release`
with the reason "a PO exception was overridden; someone other than the
overrider releases it". The payment worker, which only picks up
`ready_to_pay` bills, never sees it, and `bill.auto_pay` run directly refuses
and names the person step. This is what keeps one person's override from
becoming a payment with no second person involved.

## The gate holds its locks

`ensure_payable` (in `bill.release` and `bill.auto_pay`) first locks the bill's
POs — in the sorted order `match_apply` uses — and its live allocation rows,
then evaluates the exceptions. A concurrent `po.suspend`, `po.close` or
`po.cancel` (an UPDATE of the PO row) or `po.allocation_reverse` (an UPDATE of
an allocation row) waits for the release transaction, and the gate's re-read
then sees their result; a release never goes through on state that changed
underneath it. The race is covered deterministically in
`crates/payvy-server/tests/release_race.rs`: the test holds the PO (or
allocation) lock, proves the release waits, changes the state, and proves
the waiting release then refuses.

## Overrides and separation of duties

`po.override` permits one bill's PO exception (Confirmed tier, person only, Admin), bound to the
bill, its current allocations, the exception and an authorized excess. Two rules always apply
(`payvy-domain/src/duties.rs`):

1. **The preparer can't override.** Whoever entered the bill (`created_by`) or uploaded a document
   filed with it can't permit its exception — the same people the "submitter can't approve" rule
   names. `bill.get` reports `purchase_orders.can_override` so the app only offers it when it
   will work.
2. **The overrider can't release.** When a bill is payable only because of a currently valid
   override, its author can't `bill.release` it; someone else with release permission must.
   `bill.get`'s `can_release` is false for them, and workflow notifications don't ask them to
   release it. If the override no longer applies (the bill was matched, or the exception
   changed), there is no restriction. Auto-pay is unaffected (no person releases), and
   `bill.mark_paid` still only warns about an open exception, since it records a payment that
   already happened.

## POs sent by another system

An outside system (for example the company's order software) can send POs through an agent key:
`po.upsert` creates or revises a PO by `external_source` + `external_id`, and `po.cancel` /
`po.close` end one by the same pair. A person who is an Admin first grants that key a standing
authorization in Settings > Purchase orders (`po.source_authorize`): the source name, the key, the
vendors it may send POs for, a per-PO limit, and the owner recorded on those POs. Within the limit
a PO is active at once (`activated_by` is the admin who granted it); above it, it stays a draft
for a person. Only that key can change the POs it sent, and not after a person has edited one.
`po.source_list` lists the grants (standing first, with the key's actor and the vendors' names);
`po.source_revoke` stops new syncs and leaves POs already sent as they are. A grant whose key was
revoked in Settings > Agents shows as "Key revoked" and matches nothing.

An Admin can change which vendors a standing grant covers without revoking it:
`po.source_add_vendors` and `po.source_remove_vendors` (person-only, Admin) each take an
`authorization_id` and `vendor_ids`. Adding is all-or-nothing: a vendor already named on that
grant, or on another standing grant of the same source, refuses the whole call, naming the
vendor. Removing a vendor the grant doesn't name is refused, and removing its last vendor is
refused too — revoke the grant instead. Removal is revocation for one vendor: the key can no
longer create, revise, activate, close or cancel that vendor's POs for the source, while POs
already sent and their allocations stand; the result reports how many of the source's POs that
are not closed or canceled belong to the removed vendors (`removed_po_count`), and both changes
emit `po.source_vendors_added` / `po.source_vendors_removed` with the vendor list after. The
vendor's own page also lists the senders that can send for it, with the same Add and Remove for
an Admin. To bring a new vendor on: create or find the vendor, add it to the sender (Settings >
Purchase orders, or the vendor's page), then let the system send.

A refused send says which of three things is wrong, and keeps the `po_source:` prefix:

- The calling key holds a standing grant for the source but the vendor isn't named on it:
  the message starts `po_source_vendor:`, names the vendor, and says an Admin can add it in
  Settings > Purchase orders. That prefix is the stable detail a sending system can branch on
  (as `po_already_declared:` is for declarations).
- A different key holds the source's grant: the existing "only the authorized key" message.
- No system is authorized for the source at all: the message says so, and that an Admin grants
  one in Settings > Purchase orders.

## Reading a PO's payment status from the system that sent it

The system that sent a PO can read back what happened to it, two ways:

1. **Ask about one PO.** `po.get` takes `external_source` + `external_id`
   instead of `po_id` (exactly one form; any key that can read may use
   either). Alongside the usual lifecycle and amounts it returns `bills`:
   every bill standing on the PO, oldest first, with its allocated share,
   its evaluated status, and — when the bill is paid now — `paid` with
   `paid_on`, `method`, `reference` and `via` (`bank`, `card`,
   `declaration` with `declaration_id`, or `mark_paid`). `paid_cents` sums
   the paid bills' shares; `paid_in_full` is true once that reaches the
   authorized amount. A bill paid and then reopened (a returned ACH, a
   reversed card charge) is not paid: `paid` is null again and its share
   leaves `paid_cents`. Status is evaluated, never stored, as everywhere.
   It also returns `funding` (below): whether the PO is customer funded
   and the live `event_key`s, so a sender can reconcile what it recorded.
2. **Follow the event feed.** `event.list` with `kinds` and `after_id`
   reads forward in id order and returns `next_after_id` to pass next
   time. Follow `bill.paid` and `bill.payment_returned`, take the bill id
   to `bill.get` (its allocations name each PO's `external_source` and
   `external_id`), then `po.get` by that key. Events younger than a few
   seconds (`EVENT_CURSOR_MARGIN_SECONDS`) are held back from a forward
   read, so a cursor never runs ahead of a transaction that started
   earlier and commits a moment later. The margin does not cover a
   transaction that stays open longer than the margin: it can still be
   passed over, so a reader must not rely on the feed alone and should
   also re-read (`po.get`) the POs it still holds as unpaid, on a
   schedule.

`po.get` is the truth and the event feed is the prompt to go and read it,
so a reader should be safe to re-read a PO it already handled: reconcile
from `po.get`, never from the events alone. References never carry an
account, routing or card number; they are the value already shown on the
bill.

## Customer funding on a purchase order

A company can require that its customer has paid before a vendor's bill
is paid: the vendor setting `require_funding`, and the workflow step
`wait_for customer_funded`. The system that knows the customer has paid
is usually the one that sends the POs — it never sees Payvy's bills — so
funding is recorded on the **purchase order**, by that system or by a
person, and a bill counts as funded when the purchase orders it is
matched to are funded.

**The model** (`po_funding`, migrations 0052 and 0091): each row is one customer
payment as the caller reports it — the caller's own stable `event_key`
(unique per PO), `status` (`full`, `held`, or `partial`), `received_cents` and
optional `due_cents`, `funded_on`, optional `method`, `reference` (at
most 64 characters, never a card, account or routing number) and `note`,
who and when recorded it, and who, when and why it was withdrawn. Rows
are never deleted. `full` means the customer has paid in full and funds
are settled; `held` means the customer's money is secured for this PO
but not yet settled (a card authorization, pending ACH, escrow deposit,
or payment hold); `partial` means only part has been paid. Payvy never
works out the funding level from amounts. Customer prices and vendor
costs are different money: `received_cents` and `due_cents` are **never
compared** with the PO's amounts or a bill's amount. They are recorded
and shown, nothing more.

**The `funding_counts` policy** (`vendor_po_policies`, migration 0091, company
default or per vendor, person-only Admin, versioned and pinned on each bill
at creation):

- `settled` (default, and what an unpinned bill reads): only a live `full`
  row funds a PO.
- `held`: a live `held` **or** `full` row funds a PO.

`require_funding` is unchanged: it still decides *whether* funding is
required, while `funding_counts` decides *what* satisfies it. Agents may not
set `funding_counts` (naming it from an agent refuses the call, like every
policy except per-vendor `period_rule`).

Derived, never stored:

- A PO's display funding state is `"funded"` (at least one live `full`
  row), `"held"` (no live `full` row, at least one live `held` row),
  `"partial"` (live `partial` row only), or `"none"`. Whether a PO counts
  as funded under a pinned `funding_counts` policy is `po_funded(entries,
  policy)`.
- A bill is **customer funded** under its pinned `funding_counts` policy
  when it has a `customer_funded` signal (`bill.signal`, unchanged), or it
  has at least one live allocation and **every** PO it is allocated on is
  funded under that policy. An unmatched bill is not funded by the second
  route. One pure rule per level lives in
  `payvy-domain/src/purchase_orders.rs` (`po_funded`, `bill_funded`), and
  one server helper (`bill_customer_funded`) passes the bill's pinned
  policy and feeds every caller: the `funding_not_verified` exception
  (whose detail names the PO that is not funded — or held when settled is
  required — or that the bill is matched to no PO), the workflow `wait_for
  customer_funded` step (passed to `workflow::evaluate` as the
  `customer_funded` fact — who recorded the latest qualifying live funding
  and when), lists and bill/PO/inbox reads, and the payment gate. Funding
  declared or withdrawn runs `ledger::on_bill_progressed` for every open
  bill allocated on the PO, as `bill.signal` does.

**The commands.** `po.declare_funded` (Routine, `Permission::Prepare`)
takes `po_id`, or `external_source` + `external_id` exactly as
`po.declare_paid` resolves a PO, plus `event_key`, `status`,
`received_cents`, `funded_on` (not in the future) and optional
`due_cents`, `method` (the outside-payment enum), `reference` and
`note`. Purchase orders must be switched on. A person calls by `po_id`;
the agent key on the standing authorization calls by the external form
for its own source and vendors (reusing `standing_auth`; the standing
limit does not apply — this moves no money); any other agent is
refused. Any PO whose status is not `canceled` accepts funding — draft,
active and closed, since a customer can pay before a PO is activated
and after it is closed; suspension is a separate flag and is ignored.
A new `event_key` inserts and emits `po.funding_declared`. The same key
with different details updates and emits `po.funding_updated` with
before and after: `partial -> held -> full` are upgrades, while `full ->
held`, `full -> partial`, and `held -> partial` are downgrades (recording
`downgraded_at` just as a withdrawal records `withdrawn_at`). An exact
repeat is refused with a conflict starting `po_funding_unchanged:`, as
`po_already_declared:` does for `po.declare_paid`. A withdrawn key is
never revived: it is refused and the caller sends a new `event_key`.
`po.withdraw_funded` (same callers, including the source key — on purpose,
unlike person-only `po.withdraw_paid`: the sending system is the one that
learns of a refund, and withdrawing can only stop a payment) takes the PO,
`event_key` and a required `reason`, marks the row withdrawn and emits
`po.funding_withdrawn`. Both return the PO as `po.get` does. `po.get`
returns `funding: { funded, state, live_keys, rows }` (`state` is
`"funded"`, `"held"`, `"partial"`, or `"none"`), `po.list` rows carry the
same `funding`, `bill.get`'s `purchase_orders` carries `customer_funded`,
`funding_state`, `funded_by` (`signal` | `purchase_orders`) and a
per-allocation `po_funded` and `po_funding_state`, and `bill.list` /
`inbox.get` bills carry `funding_state`.

**Withdrawal and payment.** Before a bill is released there is nothing
to do: the bill is derived, so it goes back to waiting and an automatic
pay step no longer sees it as ready. `payments::submit` and the per-bill
card release path (`cards::limits::release_checks`) re-check under their
locks, as they do for the auto-pay limit and outside declarations: a bill
whose vendor requires funding, or whose pinned workflow waits for
`customer_funded`, is not sent or released if it is not funded under its
pinned `funding_counts` policy at that moment, unless a person permitted
its funding exception by override (such a bill was released knowingly; the
gate honours that). Funding commands take the same per-org advisory lock
`submit` takes (`lock_outside_payments`), then the PO row — the documented
order — so a withdrawal or downgrade and a payment or card charge pairing
never interleave (`tests/po_funding.rs` and `tests/held_funding.rs`).

After release:

- **Per-bill card on file, before the vendor charges:** if PO funding
  drops below what the bill's pinned `funding_counts` policy counts
  (withdrawn, or downgraded to `partial` — or `full -> held` under
  `settled`) and no non-reversed card charge is paired to that bill yet,
  Payvy recalls the release under the payment gate lock, appends a recall
  fact (`card_funding_recalls`, emitting `card.funding_recalled`), and
  queues the same unknown-instruction-first limit update (`card_fundings`)
  used for every card limit change so the bill stops contributing to the
  card's room. Where the bill stands remains derived by
  `workflow::evaluate`: it now waits for a person (`awaiting_release`)
  with a reason naming the lost funding, and automatic payment will not
  retry even if funding is declared again later.
- **After a paired charge, or for bank payments / open cards:** nothing is
  reversed and nothing on the card changes. The derived
  `funding_withdrawn` notice (released or paid, funding required, not now
  funded under the pinned policy, not permitted by an override, and
  funding was taken away at or after the release; a bill released while
  funding was not required had nothing withdrawn and gets no notice) shows
  on the bill's Purchase orders tab and beside the bill on the PO with the
  latest withdrawal reason for as long as it holds, and in Waiting on you
  — for bills released and not yet paid, for people who can release — as a
  notice with no action. It goes away when funding is declared again. If a
  paired card charge on a per-bill card is later reversed while funding is
  still lost, reopening does not restore card room and recalls the release
  instead.

## Payments made outside Payvy

Sometimes a vendor is paid outside Payvy before its invoice is processed — a staff member lets the
vendor charge a card by phone, hands over a check, or pays cash. The invoice still arrives, matches
the PO, and looks payable. Recording that knowledge against the PO as a **declaration** stops Payvy
from paying the bill a second time.

- **`po.declare_paid`** (Routine, `Prepare` permission) records a declaration on an `active` or
  `suspended` PO (`po_outside_payments`): amount (positive, not above the PO's authorized amount),
  method (`card`, `check`, `ach`, `wire`, `cash`, or `other`), `paid_on` (not in the future),
  required `note`, optional `reference` (at most 64 characters — a check number, auth code, or bank
  trace; **never put a card number, account number, or routing number in `reference`**), and
  optional `invoice_number`. A person passes `po_id`; the agent key on the PO's standing
  authorization passes `external_source` and `external_id` for its own source and vendors; any other
  agent is refused. Draft, closed, and canceled POs are refused, as is an exact repeat of a live
  declaration (same PO, amount, method, date, and reference, treating two absent references as
  equal); a repeat refusal's message starts with `po_already_declared:`, which a sender should treat
  as "already recorded" and not retry. A PO may hold several declarations; each settles at most one
  whole bill, never a partial amount. Declaring does not change the PO's status.
- **`po.confirm_paid`** (Routine, person-only, `Pay` permission) moves a declaration from
  `declared` to `confirmed`. Someone other than the declarer must confirm it.
- **`po.withdraw_paid`** (Routine, person-only, `Pay` permission, with a reason) withdraws a
  declaration while no bill has been marked paid by it. Withdrawn declarations do nothing.

### Pairing and payment blocking

A live declaration (`declared` or `confirmed`, no `bill_id` yet) concerns an open bill of the PO's
vendor with a live (reserved or consumed) allocation on that PO when the bill's amount equals the
declaration's amount to the cent — and, if the declaration names an `invoice_number`, its
normalized invoice number (`payvy_domain::bills::invoice_key`) equals the bill's. Pairing
(`payvy_domain::purchase_orders::plain_outside_matches`) is strictly one-to-one; anything ambiguous
(two bills of the same amount, a cent off, two matching declarations) is not paired and stays for a
person.

From the moment of declaration, in either `declared` or `confirmed` status:

- At an automatic pay step, the bill evaluates to `awaiting_release` (via `workflow::Facts`), never
  `ready_to_pay`, so `bill.auto_pay` never runs on it. This also holds when an unpaired live
  declaration on the PO *might* concern the bill.
- `bill.release` is refused while a paired declaration is not yet effective (even with
  `pay_elsewhere: true`): confirm or withdraw the declaration first. Once effective, `bill.release`
  sends no bank transfer and marks the bill paid immediately. `payments::submit` re-checks under an
  advisory lock so a race cannot send money.
- If a bill was already `Released` before the declaration existed (for example, released to be paid
  elsewhere), it is marked paid the moment the declaration becomes effective. If a live bank
  payment is already in flight or sent for the bill, the declaration does not mark it paid; a person
  resolves it.
- When a person releases a bill with an ambiguous (unmatched) declaration on its PO, `bill.release`
  returns a warning naming the PO so the person knows an outside payment may concern it.
- Settling marks the bill paid with `paid_on` floored at the invoice date, emits `bill.paid` with
  `via: "declaration"` and `declaration_id`, and queues the ledger through `on_outside_payment`. A
  `cash` declaration is kept as `cash` on the declaration and recorded as `other` on the bill to
  match `bill.mark_paid` and ledger bank maps. The approval workflow is never skipped.

### The `paid_outside` policy

The policy registry (`vendor_po_policies`, `po.policy_get`/`po.policy_set`, pinned on each bill at
creation) includes `paid_outside`:

- `person_confirms` (default): a declaration is effective only once `confirmed` by someone else.
- `accept_from_source`: a declaration made by the standing-authorization source key is effective at
  once; one made by anyone else still needs confirming.

Under either value, the payment block applies immediately upon declaration.

## Model-located PO hints and suggestions

When the plain rule does not match an open, unallocated bill — even after backfilling missing
`po_reference` or `service_address` hints from the bill's stored reading (`extract::bill_reading`,
which accepts an invoice-review link, a matching invoice number and total, or a null-invoice-number
single-invoice reading whose total matches and whose document belongs to this bill alone) — Payvy
can ask the configured extraction model to locate printed text on the invoice.

- **Models locate text; Payvy checks and decides.** `po.match_suggest` (Routine, `Prepare`) runs
  the deterministic retry first. Only if that does not match and the bill's pinned `matching`
  policy allows a model does it make one call (`Extractor::locate_po_hints_tracked`, gated by
  `Need::Reader`, metered in `ai_usage_attempts`, skipped in preview). The model receives only the
  invoice's pages, candidate PO identifiers and periods (no amounts), and up to five live grounded
  `vendor_field_examples`. It returns verbatim `{ field, quote, page }` locations in one schema
  shared by both backends.
- **Pure verification (`payvy_domain::purchase_orders::check_located_hints`).** Every quote is
  grounded against the document's extracted text (`quote_located`); ungrounded quotes are discarded
  and counted. Each grounded quote is normalized and fed to the existing `auto_match`. A quote that
  produces a plain match is **verified**; conflicting verified locations yield nothing verified. A
  grounded quote that names a PO failing the plain rule (`not_in_period`, `not_covered`,
  `several_candidates`) becomes an **unverified suggestion** carrying that reason and can never
  reserve by itself.
- **The `matching` policy** (`vendor_po_policies`, pinned on bills at creation):
  - `plain`: no model call (Phase 1 only).
  - `suggest` (default): verified and unverified results are stored in `po_match_suggestions` for a
    person to accept (`po.suggestion_accept`, Confirmed, person-only) or reject
    (`po.suggestion_reject`, Confirmed, person-only, with optional `reason` and `chosen_po_id`). Accepting
    reserves via `po.match_apply` and saves grounded matching quotes as `vendor_field_examples`
    (`source: suggestion_accepted`).
  - `auto`: a verified location reserves immediately as `workflow` (`rule: "model_located"`, quote
    in the event) and records an `applied` suggestion; unverified ones stay suggestions.
  - When no model is configured or a hosted plan excludes `Need::Reader`, `matching` behaves as
    `plain` with no error and explains why in `matching_note`.
- **Background worker & attempt limits.** `payment_worker::suggest_po_matches` runs
  `po.match_suggest` as `workflow` for open unallocated bills whose vendor has an active PO when
  the bill has no open suggestion, or when its open suggestion is older than a newly created,
  activated, or revised active PO for that vendor. At most one model attempt is made per bill per
  candidate PO fingerprint, capped at 3 total attempts per bill; a new attempt supersedes any
  earlier open suggestion in the same transaction, and failed calls are recorded and counted so
  nothing loops.

Cover, matching and declaration pairing judge a bill by what it will pay (the payable amount), not the invoiced amount, when part of it is disputed. See `docs/disputes.md`.

## Service sites

A PO may name a vendor site explicitly or acquire one by its exact normalized street address. A missing address allows an exact, unique vendor reference. A bill derives its site from all its live allocations. A site provides context in match diagnoses and can flag missing, extra or unexpectedly priced invoices. Person-set policy can enforce bill findings through the existing override gate. [Recurring sites](sites.md)

## Currency

A purchase order has a currency (`po.create { currency }`, default USD). A bill only ever matches purchase orders in its own currency: automatic matching, located-hint checks, the not-matched diagnosis and `po.match_apply` all ignore or refuse the rest, so amounts are never compared across currencies. See [bill-currencies.md](bill-currencies.md).
