# Cards on file

Many vendors keep one of the company's cards and charge it themselves: a
hauler bills each job to the card it holds. Payvy never moves money, and here
it doesn't instruct the bank either. The vendor pulls the money. Payvy's part
is to know which card each vendor keeps, read that card's charges from the
bank, say which bill each charge paid when the answer is plain, and show a
person the rest. Commands are `bank.cards`, `vendor.link_card`,
`vendor.unlink_card`, `card.sync`, `card.charges`, `card.match_charge` and
`card.dismiss_charge` (`crates/payvy-server/src/commands/cards.rs`); the
matching rule is `payvy_domain::cards::plain_matches`.

Mercury is the first bank. Its API lists the company's cards and reports each
card charge with the card's id ([cards](https://docs.mercury.com/reference/listcards),
[transactions](https://docs.mercury.com/reference/listtransactions), checked
2026-11-24).

## Setup

1. The connected Mercury token must be allowed to **read cards** (and, as
   always, transactions). Mercury can't add a permission to an existing
   token: make a new one with it and reconnect. Without it, `bank.cards`
   says so.
2. On the vendor's page, **Card on file → Link a card…**: choose the card the
   vendor keeps and, optionally, the day its charges count from (default:
   30 days back; earlier charges are history Payvy leaves alone). Only a
   person links, changes or removes a card (`vendor.link_card`,
   `vendor.unlink_card`), and each change is an event naming the card it
   replaced.

Payvy keeps Mercury's card id and the last four digits, never a card number;
Mercury's API doesn't return one. A card is on file with one vendor at a
time: a card shared by several vendors can't say which vendor a charge paid.
A card linked under a bank connection that has since been replaced doesn't
count.

## Several cards, scoped to purchase orders

A vendor may have several cards on file. Each is either the vendor's
**general** card (at most one) or **scoped to purchase orders** (`po_ids` on
`vendor.link_card`, changed later with `vendor.card_set_pos`): a card for one
job site or contract, tied to its own PO. At most one active card is scoped
to a purchase order, and a scoped card's POs must be the vendor's own.
Suspended and closed POs keep their link. Unlinking a card, or changing its
POs, is refused while an open bill that resolves to it is released and not
yet paid.

Which card a bill belongs to (`payvy_domain::cards::resolve`), in order: the
one card scoped to the POs the bill is allocated to; more than one such card
is **ambiguous** and no card applies — a person's release is refused naming
the cards and POs, and at an automatic pay step the bill waits for a person
(`awaiting_release` with that reason) rather than paying by transfer. With no
scoped card in play, the general card applies; with neither, the vendor
behaves as if it had no card and pays its payee (or is paid elsewhere).

Pairing runs **per card**: a charge's candidate bills are the open bills that
resolve to that charge's card, and the plain rule (same amount to the cent,
the date window, exactly one fit on both sides) is unchanged within that
set. So two $750 bills on two POs with two $750 charges on their own cards
pair plainly, each with its own. A person matching by hand (`card.match_charge`)
may still cross cards; the event records that it did. Changing a bill's PO
allocations re-resolves its card; nothing else follows from that in itself.

## What changes for the vendor's bills

- **Release sends nothing.** Releasing a bill (or reaching an automatic pay
  step) clears it for the vendor to charge. The preview says
  "••4242 … charges the card on file". This holds even if the vendor also has
  an accepted payee: with a card on file, a transfer would pay twice. Remove
  the card to pay the payee again.
- **The charge marks it paid.** When a charge on the card pays a bill and has
  posted, and the bill is released (or at an automatic pay step), the bill is
  marked paid by the agent `bank`: method `card`, the bank's transaction id as
  the reference, the posting date as the paid date. The ledger follows as for
  any payment made outside Payvy.
- **Charged before release.** Vendors often charge first. The charge is
  paired with the bill and shown as charged before release; the bill is
  marked paid the moment a person releases it. The approval workflow still
  runs — but the money already left, so this is where a person looks.
- **Reversed.** A charge that is later cancelled or reversed at the bank
  reopens the bill it paid, waiting for a person to release it, like a
  returned ACH.

## When Payvy pairs a charge with a bill

Only when the answer is plain:

- the charge has **posted** (pending charges are shown, not matched),
- it is a charge, not a refund,
- exactly one open bill of that vendor, not already paid by a charge, has
  **the same amount to the cent** and an invoice date from 14 days after the
  charge to 60 days before it, and
- no other unmatched charge of that vendor fits that bill.

Two $750 bills, two $750 charges, or a charge a cent off are left for a
person: `card.match_charge` (same vendor, same amount; one charge pays one
whole bill) or `card.dismiss_charge` with a reason (a fee, a refunded
mistake). Never widen the rule to the nearest date or a partial amount.
`card.charges { "open": true }` lists what needs a person.

## When it runs

The payment worker runs `card.sync` every five minutes, as the agent `bank`,
for companies with a card on file. Anyone may run it to check now. Each run
asks Mercury for the cards' transactions since the earliest "charges from"
day, records new and changed charges (`card.charge_pending`,
`card.charge_posted`, `card.charge_reversed`), pairs the plain ones
(`card.charge_matched`, rule `amount`) and marks cleared bills paid
(`bill.paid`, `via: card`). A charge is recorded once per bank transaction,
so running it again changes nothing.

## Not yet

- Cards at Ramp, Brex or Rho.
- Mercury webhooks nudging `card.sync` (today it polls).

A charge pairs on the payable amount: a charge for the full invoiced amount on a disputed bill is not paired automatically and waits for a person. See `docs/disputes.md`.

## Recurring sites

A card can also be scoped to a vendor’s service sites with `vendor.card_set_sites` or `site_ids` on `vendor.link_card`. PO-specific cards have first priority. A single derived bill site supplies its site-scoped card next, followed by the general card. This carries the same card across new period POs at the site. Charge pairing still runs per resolved card. [Recurring sites](sites.md)

## Mercury controls for funded cards

On the vendor’s Payment tab, choose **Issue a virtual card**, select the Mercury cardholder and account, then choose a site, purchase orders, or the vendor’s general scope. Review the nickname, scope and zero daily limit before confirming. Give the vendor its card details from Mercury. Existing linked cards keep their bank-managed limit.

Issuance uses `vendor.issue_card`, a person-only confirmed command. Payvy commits the attempt and consumes the confirmation before asking Mercury to issue the card. If the answer is uncertain, the vendor page offers **Recover issued card**. Pick the card after checking it at Mercury. Recovery uses the original vendor and scope, checks the cardholder and account, and records the link without repeating the issuance request.

Mercury exposes absolute spending limits on virtual debit and credit cards. A debit card needs a checking account. A credit card can use the organization’s default credit account. The account must already have a cardholder. Payvy’s `bank.card_holders` command returns their Mercury user IDs and names. [Card creation](https://docs.mercury.com/reference/createcard) · [Mercury users](https://docs.mercury.com/reference/getusers)

Only reusable virtual cards with `spendLimitType: cardLimit` qualify. Mercury can return a spending limit on a budget-governed debit card even though that limit does not govern purchases. Payvy checks the control type and the returned limit when reading an update. [Card update](https://docs.mercury.com/reference/updatecard)

**Bank verification is pending.** The public API accepts a zero-cent limit and describes the interval as rolling. The local test bank models zero as declining purchases and a day as the preceding 24 hours. Before relying on those assumptions, verify a declined authorization at zero, the instant spend leaves the daily window, and the first authorization after a limit update on a dedicated Mercury test card. Record the times, limits and outcomes here.
