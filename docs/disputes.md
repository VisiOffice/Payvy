# Disputing part of a bill

A vendor's invoice is sometimes wrong by a little: a delivery fee above
the quote, a charge that was never agreed. The company pays what it owes
and withholds the rest (`bill.dispute`, person-only, the permission
`bill.approve` uses — the people who sign off on bills).

## Dispute or credit?

Open a dispute when the company challenges a charge on a particular bill. Record a
vendor-issued memo with `credit.create` when the company needs to track the memo,
use part of it, or carry the remainder to another bill. Closing a dispute as
`credited` already reduces what that bill pays. Applying the same memo for the
same charge would count it twice. See [Vendor credits](credits.md).

## The model

The bill keeps the invoiced amount (`bills.amount_cents` never changes).
A dispute (`bill_disputes`, at most one open per bill) withholds part of
it with a required reason and an optional evidence document of the same
company. What Payvy pays is **derived, never stored**:

```
payable = invoiced − (the open dispute's cents, or those of a dispute
                     closed as written_off or credited, or withdrawn
                     after the bill was paid short)
                  − live vendor credit applications
```

Only one dispute reduces a bill at a time: a bill with part written off
or credited can't be disputed again, so what it pays is never withheld
twice over.

One pure function (`payvy_domain::bills::payable_cents`) and one
server helper (`bills::payable`) that every payer and matcher uses. A
dispute is always partial: refusing a whole invoice is `bill.reject`.

## Closing a dispute (`bill.dispute_close`)

- **withdrawn** — we were wrong or concede; the full amount is owed
  again. Before release, the payable amount goes back up. Approvals are
  treated exactly as when `bill.revision_accept` raises a bill's amount:
  nothing explicit happens to them — evaluation over the restored
  amount re-engages any amount-gated approval step, and approvals
  already given on other steps stand. Whoever opened the dispute may
  not release the bill (the same separation as for an override). After
  the bill was paid short, the bill stays paid and a **new bill** is
  created for the remainder (invoice number `<original>-BAL`), through
  the vendor's workflow like any bill, linked to the original by its
  `bill.balance_created` and `bill.dispute_closed` events and by the
  dispute's `remainder_bill_id`. No second payment is ever attached to
  the original bill, which goes on reading as paid short: the rest is
  the balance bill's. Between release and payment a withdrawal is
  refused: the reduced amount is already on its way, so withdraw once
  the bill is paid.
- **corrected** — the vendor sent a corrected invoice. Only accepting
  that invoice on the bill sets this (see resends), because that is what
  lowers the bill's own amount; `bill.dispute_close` refuses it. If the
  vendor agreed without sending one, use credited or written_off.
- **credited** — the vendor issued a credit. A note is required.
- **written_off** — the vendor let it go or it is being left. A note is
  required.

## What pays the payable amount

The transfer in `payments::submit` (re-read under its locks), the
auto-pay limit, `bill.release`'s plan, `bill.mark_paid`,
`on_outside_payment` and its ledger leg, PO cover everywhere (automatic
matching, the diagnosis, manual match, the cover exceptions), outside-
payment declaration pairing, and card-charge pairing. Opening or
withdrawing a dispute resizes the bill's allocations to the new payable
amount in the same transaction, or refuses clearly when a PO has no
room to grow (or the bill is split across POs — match by hand then).
Invoice lines and quantity findings are untouched: the lines stay as
printed.

A disputed bill **never auto-pays**: an open dispute, or one closed as
written off or credited, makes its automatic pay step `awaiting_release`
with the reason, and `payments::submit` refuses an automatic payment
for it as a second check.

## Resent copies

A copy at the invoiced amount is a recorded resend, as before; the
dispute stands. A copy at the invoice amount less the dispute, before applying separate credit memos, is a corrected
invoice: still a pending revision for a person, and accepting it closes
the open dispute as `corrected` in the same transaction. A copy at any
other amount is a pending revision as today; accepting is refused while
the dispute would no longer be partial — close the dispute first. A
resent copy of a rejected bill files with that bill and never becomes a
new payable bill.

## Telling the vendor

The dispute's `reason` is internal. The vendor never sees it: not on the
portal, and not in the remittance.

What the vendor sees is the amount withheld and, when a person wrote one,
`vendor_note`. Leave the note blank and the vendor sees only the amount.
The note is text, shown escaped, and it is not copied from the reason.

The remittance email is unchanged otherwise: it goes out only when one
would be sent anyway, and for a short payment it adds the invoiced amount,
the amount paid, and the amount withheld. No mail when a dispute is
opened; nothing new is fetched; no links or ids.

A person can also write to the vendor on the bill (`bill.message_send`).
That message, and `vendor_note`, are the only company prose a vendor sees.
See `docs/vendor-portal.md`.

## The ledger

The books post the bill at the invoiced amount (the liability the
vendor claims) and the payment at what was paid. A withheld dispute
therefore stays visible as a balance in the books until it is settled
there; Payvy does not write it off in the books on its own.

## Reading it back

`bill.get` returns the dispute (open, or the last closed), the invoiced,
disputed and payable amounts, and the events. `bill.list` rows carry the
disputed and payable amounts; lists show a Disputed badge and the amount
that will be paid. `vendor.get` reports open dispute count and total,
and the vendor page lists each open dispute with a link to its bill.
`bill.disputes` lists disputes across bills.

On All bills, the tab caption sums the payable amounts of every matching
bill. Search, vendor, date and amount filters also apply to each tab's
count. The same view is available through `bill.list`. Set `counts: true`
for tab totals, and pass `next_cursor` back as `cursor` with the same
filters and sort to continue. Workflow-status counts evaluate up to 5,000
matching open bills. A response with `truncated: true` still gives exact
state totals for Open, Paid and All.
