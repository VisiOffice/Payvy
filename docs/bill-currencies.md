# Bills in other currencies

Every bill carries its currency (`bills.currency`, ISO 4217, default `USD`;
existing bills are USD). Its amounts — `amount_cents`, lines, disputes and
credit applications against it — are integer **minor units for that
currency**: cents for USD and EUR, yen for JPY (exponent 0), fils for KWD
(exponent 3). The table of codes and exponents is
`payvy_domain::currency`; no amount is ever a float.

## Reading invoices

Extraction keeps the invoice's own currency. Printed amounts are converted
with that currency's exponent (`extraction::parse_money_for`), so a JPY
total of `5,000` becomes 5000 minor units, never 500000. `bill_input`
suggests that currency, `bill.create` keeps it when entered from a reading
(unless a person names another), and a person can correct it in invoice
review, whose totals and line checks use the same exponent. An unknown
code fails the reading's `currency` check and is refused by `bill.create`.

## No mixing

Amounts in different currencies are never added or compared:

- A vendor credit (`vendor_credits.currency`, default USD) only pays down
  bills in its own currency; `credit.apply` refuses the rest, and payable
  amounts only ever net same-currency credits.
- A dispute withholds part of its own bill, so it is always in the bill's
  currency; a balance bill made when a dispute is withdrawn keeps it.
- Purchase orders carry a currency too (the old `currency = 'USD'` check
  is relaxed). Automatic matching, located-hint checks, diagnoses and
  `po.match_apply` only consider purchase orders in the bill's currency.
- A revised copy of an invoice stacks as a resend only when amount **and**
  currency agree; a currency-changing revision can be accepted only once
  any dispute, credit applications and PO allocations are settled, so the
  old currency's amounts are never netted against the new one's.
- `bill.release_together` refuses bills in different currencies, card
  charges (USD) never pair with or settle a non-USD bill, and list totals
  are grouped by currency (`total_by_currency`, per-tab `tabs_by_currency`;
  `total_cents` is only the total when every bill shares one currency).

## USD thresholds stay USD

Workflow approval thresholds (`min_amount_cents`), the separation-of-duties
lookahead and auto-pay limits are USD amounts. They are **not** applied to
a bill in another currency — no rate is guessed, and Payvy holds no FX
rates. A non-USD bill therefore never skips an approval step for being
small, and never pays automatically: at an automatic pay step it waits for
a person (`awaiting_release`).

## Paying waits for #216

No provider pays a non-USD bill yet. Mercury, Airwallex, NACHA batches and
automatic payments all refuse with "Paying in EUR is not supported yet"
(for that bill's currency), at preview and again when the payment would be sent
(`payments::require_usd_bill`). A person may still release a non-USD bill
with `pay_elsewhere: true` and record the outside payment with
`bill.mark_paid`. The ledger likewise refuses to post a bill or payment
whose currency differs from the books' currency — Payvy does not convert,
so nothing posts at a made-up rate and no FX gain or loss is booked yet.
Both arrive with multi-currency payments (#216).
