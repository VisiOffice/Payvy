# Vendor credits

Record a vendor's credit memo as soon as it arrives, even if the invoice it names has
yet to arrive. A person chooses which bills receive the credit and how much goes on
each. An application belongs to one bill and one credit from the same vendor.

## Amounts

All amounts are integer cents. A bill keeps its invoiced amount. Its payable amount
is the invoice less any counting dispute and the sum of its live credit applications.
For example, a 10,000-cent invoice with 700 cents disputed and 2,000 cents of credit
pays 7,300 cents. An application must leave at least one cent payable.

A memo's remaining balance is its original amount less the sum of its live
applications. A bill can take several credits, and a credit can span several bills.
Removing an application restores its amount on both sides. Voiding a memo preserves
its history and excludes it from the vendor's available credit. Neither table stores a
balance or status.

## Commands

| Command | Who | Effect |
| --- | --- | --- |
| `credit.create` | Anyone who can prepare a bill, including agents | Record `vendor_id`, `credit_number`, `credit_date` and positive `amount_cents`. Optionally supply `names_invoice_number`, `document_id` and `memo`. |
| `credit.get` | Reader | Look up `credit_id`. Returns the memo, its live applications, `applied_cents` and `remaining_cents`. |
| `credit.list` | Reader | Optionally filter by `vendor_id`. Set `open_only` to see credits with money available to apply. Vendor owners can read credits only for their own vendors. |
| `credit.apply` | Person with bill approval permission | Apply `amount_cents` from `credit_id` to `bill_id`. The bill must be open and unreleased, with no live payment or pending revision. |
| `credit.unapply` | Person with bill approval permission | Remove the live application by its `application_id`. Release or payment locks the application. |
| `credit.void` | Person with bill approval permission | Preview and confirm `credit_id` with a `reason`. Remove all live applications first. |

The credit number uses invoice-number normalization. For the same vendor, a second
live memo numbered `CM 42` conflicts with `CM-00042` and the error identifies the
existing memo. A voided number can be reused. A named invoice and an attached
document are references. Applying the credit always requires a separate command.

Writes return the updated credit and record `credit.created`, `credit.applied`,
`credit.unapplied` or `credit.voided` in the same transaction. The bill history also records `bill.credit_applied` and
`bill.credit_removed`, with the memo ID and number, the application amount and the new payable.
Rejecting or voiding an unpaid bill returns every live application to its memo,
including after a release to pay elsewhere. The removal events identify the close
as `bill_rejected` or `bill_voided`. A paid bill keeps the credit it used.
If a failed or reversed payment returns a bill to open and unreleased, its
applications stay in place and a person can remove them again.
`bill.get` and `bill.list` expose `credited_cents` beside disputed and payable cents.
`vendor.get` reports the total available as `unapplied_credit_cents`.

## Payment and purchase orders

Bank transfers, grouped releases, NACHA exports, auto-pay limits, card funding,
card-charge pairing, and payments recorded outside Payvy use the payable amount.
A payment's ledger leg records the amount paid. PO cover, matching, diagnoses and
outside-payment pairing use the same amount.

Applying or removing a credit resizes live PO allocations as a dispute does.
A single PO can take a restored amount only if it has room. If resizing fails, both
the credit application and allocations keep their previous values.

At an automatic pay step a credited bill waits at `awaiting_release`. The reason names
an applied memo. The payment command checks live applications again under the
payment gate before it can send an automatic transfer. A person can release the
bill for its payable amount through the usual workflow.

## Not done

Issue #178 tracks the following three limitations.

- Remittance emails show a short payment without the credit memo number. When both a dispute and a credit reduce the bill, the lines in the email do not add up to the amount paid.
- The ledger posts the bill at the invoiced amount and the payment at the payable amount. No entry posts the credit memo, so the books show an open balance for the credited amount.
- `credit.apply` is not idempotent. Repeating the same call creates another application when the memo and bill balances allow it.

Outside-paid rows in the vendor payments list still display the invoiced amount. The payment itself uses the payable amount.
