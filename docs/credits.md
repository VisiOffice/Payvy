# Vendor credits

Record a vendor's credit memo as soon as it arrives, even if the invoice it names has
yet to arrive. A person chooses which bills receive the credit and how much goes on
each. An application belongs to one bill and one credit from the same vendor.

## In the app

In **Inbox**, open the document and choose **Record credit**. Check the vendor,
credit number, date, amount and any invoice number printed on the memo. A person
with permission to apply credits sees **Apply to a bill (optional)** only when
the vendor has an open, unreleased bill. If there are no eligible bills,
choose **Record credit** to save the memo. A named invoice preselects a bill
only when its normalized number matches exactly one choice. Picking a bill leaves
the printed invoice number as entered. Check the amount the bill will pay, then
choose **Record and apply**.
The application uses as much of the memo as possible while leaving at least one
cent payable. Any excess stays available. Choose **Don't apply yet** to record
the whole memo as unused credit. That choice holds if you edit the printed
invoice number. If the bill changes and the application is refused, the dialog
shows the server’s reason. If the application response is lost, the dialog retries
once with the same request ID. If the outcome is still unknown, choose **Open bill**
to check. The memo has already been recorded in both cases.

A file stays in **To review** until every memo in its reading matches a live
credit recorded from that file by normalized credit number. Review lists the
recorded credits and offers **Record credit** for the remaining memos. Once
all match, the document is filed if the reading shows no visible invoice.
**Recorded as credit** opens the memo's vendor credits. When a file
includes invoice pages, record the memo beside the **Credit memo pages** check.
The file stays in **To review** so you can use **Create bill** for the invoice.
If you void the filing memo, its document stays filed with the earliest remaining
live credit from the file. Voiding the last live credit returns the file to **To review**.

On the vendor’s overview, **Credits** shows each memo’s amount, how much has
been applied, which bills received it and how much remains. Choose **Record
credit** to enter a memo by hand and optionally apply it in the same dialog.
You can also open **Record a credit** from the command menu.

Look for **Credit available** on All bills or Waiting on you. Open the bill and
choose **Apply credit**. Memos naming this invoice appear first. Check the
proposed amount or enter a smaller one. At least one cent must remain payable.
The bill shows its invoiced amount, applied credits, disputed amount withheld
and final payable amount. A dispute already closed as credited has already
reduced the bill for that charge.

When releasing one bill or several together, the payment preview lists any
unused credit and its memo numbers. You can apply a credit before paying or
continue with the release. To undo an application, choose **Remove** on the
open, unreleased bill. To void a memo, remove all its applications, then choose
**Void** on the vendor page, enter the reason, and confirm the preview.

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
existing memo. A voided number can be reused. A named invoice and a source
document can be supplied independently of an application. Applying the credit always requires a separate command.

A `request_id` is a UUID reserved for one application within the company.
Retrying the same credit, bill and amount returns the live application and the
current credit without another event, even after release or payment. Changing
any of those fields returns a conflict naming the difference. Removing the
application retires its request ID permanently. Use a new ID to apply the memo
again. Omitting the ID makes each call a separate application.

Writes return the updated credit and record `credit.created`, `credit.applied`,
`credit.unapplied` or `credit.voided` in the same transaction. The bill history also records `bill.credit_applied` and
`bill.credit_removed`, with the memo ID and number, the application amount and the new payable.
Rejecting or voiding an unpaid bill returns every live application to its memo,
including after a release to pay elsewhere. The removal events identify the close
as `bill_rejected` or `bill_voided`. A paid bill keeps the credit it used.
If a failed or reversed payment returns a bill to open and unreleased, its
applications stay in place and a person can remove them again.
`bill.get` and `bill.list` expose `credited_cents` beside disputed and payable cents.
`bill.get.credits` lists each live application with its `credit_id`, `credit_number`
and applied `amount_cents`, including after payment. An open, unreleased bill also
returns `vendor_unapplied_credit_cents` and `suggested_credits`. A suggestion
has a positive `remaining_cents` and names this invoice under its normalized key.
The vendor's other available memos count toward the total.
`bill.list` and the bills in `inbox.get` flag these open, unreleased bills with
`vendor_has_unapplied_credit`. `vendor.get` reports the total available as
`unapplied_credit_cents`. Vendor owners retain their existing scoped vendor
and credit reads. Company bill reads require a company read role.

## Payment and purchase orders

Bank transfers, grouped releases, NACHA exports, auto-pay limits, card funding,
card-charge pairing, and payments recorded outside Payvy use the payable amount.
A payment's ledger leg records the amount paid. PO cover, matching, diagnoses and
outside-payment pairing use the same amount.

Applying or removing a credit resizes live PO allocations as a dispute does.
The bill page refreshes the payable amount, PO matches and funding status after
each change. On an open, unreleased bill without a PO allocation, it checks
again at five-second intervals for up to 15 seconds so a background reservation
can appear while the bill is open. The checks stop when a match appears or
you leave the bill.

A single PO can take a restored amount only if it has room. If resizing fails, both
the credit application and allocations keep their previous values.

At an automatic pay step a credited bill waits at `awaiting_release`. The reason names
an applied memo. The payment command checks live applications again under the
payment gate before it can send an automatic transfer. A person can release the
bill for its payable amount through the usual workflow.

The previews for `bill.release` and `bill.release_together` include a `warnings`
array. A warning of kind `unapplied_vendor_credit` gives the available
`amount_cents` and `credit_numbers`. A person can confirm the release as
previewed, including when the vendor's unused balance has since changed.

Vendor payment history calculates each outside-paid amount from the dispute and
live credits when the list is read, and each remittance itemizes those details
as they stand at delivery time.

When a paid bill posts to the ledger, a separate job posts its applied memos as
a non-cash bill adjustment. A payment return reverses the posted adjustment,
and repayment posts the credits then applied under a fresh key.
See [Remittance emails](notifications.md#remittance-emails-to-vendors) and
[Posting to the ledger](ledger.md#vendor-credit-adjustments).

## Not done

The remote ledger needs a receipted bill-adjustment operation. Until it supports
one, the credited amount stays open there and the bill history reports the refusal.
The required contract is in [Posting to the ledger](ledger.md#not-done).

## Currency

A credit memo has a currency (`credit.create { currency }`, default USD) and only pays down bills in that same currency. `credit.apply` refuses a bill in another currency, and a bill's payable amount only nets credits that share its currency. See [bill-currencies.md](bill-currencies.md).
