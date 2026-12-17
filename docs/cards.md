# Cards on file

Many vendors keep one of the company's cards and charge it themselves: a
hauler bills each job to the card it holds. Payvy never moves money, and here
the vendor charges the card itself. Payvy can change its limit when a bill
is released. Payvy also needs to know which card each vendor keeps, read that card's charges from the
bank, say which bill each charge paid when the answer is plain, and show a
person the rest. Commands are `bank.cards`, `vendor.link_card`,
`vendor.unlink_card`, `card.sync`, `card.charges`, `card.match_charge`,
`card.dismiss_charge`, `card.attach_receipt` and `card.detach_receipt`
(`crates/payvy-server/src/commands/cards.rs`); the matching rules are
`payvy_domain::cards::plain_matches`, `payvy_domain::cards::plain_set_matches`,
and `payvy_domain::cards::plain_receipt_charge`.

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

The Payment tab shows up to five cards, each with its scope and funding mode.
Choose **Change** in the Funding column to review how a card’s limit works.
Expand a PO count to see its orders. **View all cards** opens the full list,
including who linked each card, when they linked it, and the date Payvy starts
matching charges. Both tables have the same row menu for changing funding,
changing scope or removing a card.

When linking a card for a vendor with live sites or multiple active PO addresses, choose its scope explicitly. The general card takes every bill no other card claims. If the dialog cannot load the cards, sites or purchase orders, choose **Retry** to reload the choices.

Payvy keeps Mercury's card id and the last four digits, never a card number;
Mercury's API doesn't return one. A card is on file with one vendor at a
time: a card shared by several vendors can't say which vendor a charge paid.
A card stays tied to the bank connection that issued or linked it (#242):
it counts while that connection is live, whichever bank is the default, and
the card checker reads each card-holding connection's charges against its
own cards. A card under a connection that has been disconnected, or replaced
by connecting the same account again, doesn't count; other banks' cards are
untouched. Issuing or linking uses the default bank when it holds cards, else
the first that does.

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

- **Release sends no transfer.** Releasing a bill (or reaching an automatic pay
  step) clears it for the vendor to charge. The preview identifies the card and says whether its limit will change. This holds even if the vendor also has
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
  reopens every bill it paid, waiting for a person to release them, like a
  returned ACH.

## When Payvy pairs a charge with a bill

Only when the answer is plain. One-to-one pairing (`plain_matches`) runs first:

- the charge has **posted** (pending charges are shown, not matched),
- it is a charge, not a refund,
- exactly one open bill of that vendor, not already paid by a charge, has
  **the same payable amount to the cent** and an invoice date from 14 days
  after the charge to 60 days before it, and
- no other unmatched charge of that vendor fits that bill.

When a posted charge is still unmatched, Payvy checks whether it paid a
**set of several released bills** (`plain_set_matches`):

- only **posted** non-refund charges, per resolved card,
- only **released**, unpaid, unpaired USD bills resolved to that card whose
  invoice date falls inside the same window,
- a set of 2 to 12 (`MAX_SET_BILLS`) such bills whose payable amounts add up
  to the charge **to the cent**,
- plain only when there is **exactly one** such set for that charge and no
  bill in it fits another unmatched charge's unique set (both-sides
  uniqueness),
- bounded: if more than 20 (`MAX_SET_CANDIDATES`) candidate bills are open
  for that charge, Payvy does not search and leaves it for a person, naming
  the reason in `needs`.

A set pairing is recorded with `rule = "set"` and marks every bill in the set
paid, sends one remittance listing all of them, shows as one payment with all
invoices in the vendor portal, and offsets the yearly card limit by the whole
charge.

Two $750 bills, two $750 charges, two subsets that both sum to the charge, a
bill claimed by two charges' sets, or a charge a cent off are left for a
person: `card.match_charge` (pass `bill_id` for one bill or `bill_ids` for
several; same vendor, exact payable sum; unreleased bills are allowed and
settle on release) or `card.dismiss_charge` with a reason (a fee, a refunded
mistake). Never widen the rule to the nearest date, oldest bills first, a
partial amount, or a tolerance. `card.charges { "open": true }` lists what
needs a person.

## Card receipts

Vendors often email card receipts. A receipt files with the card charge it
proves — never as a bill — and shows under that charge on every bill the
charge paid.

- **Automatic filing** (`plain_receipt_charge`, recorded as agent `workflow`):
  only on a plain answer. When a document's reading has `kind: "receipt"`,
  its vendor matched at high or medium confidence, the reading has a date and
  total, exactly one non-reversed charge of that vendor without a receipt has
  the exact total to the cent within 3 days of the receipt date, and no other
  unfiled receipt competes for that charge, Payvy files it on the charge. This
  runs when a reading finishes and when `card.sync` records charges (so a
  receipt that arrives before the charge still files automatically once the
  charge appears). Anything else stays in the inbox with a **Receipt** badge.
- **Manual filing**: `card.attach_receipt { charge_id, document_id }`
  (`Permission::Prepare`, Routine, people and agents) files an inbox document
  on a charge (`status = 'filed'`, `supporting_upload = true`, skipped by the
  automatic reader thereafter). `card.detach_receipt { charge_id, document_id }`
  is person-only and returns the receipt to the inbox.

## When it runs

The payment worker runs `card.sync` every five minutes, as the agent `bank`,
for companies with a card on file. Anyone may run it to check now. Each run
asks Mercury for the cards' transactions since the earliest "charges from"
day, records new and changed charges (`card.charge_pending`,
`card.charge_posted`, `card.charge_reversed`), pairs the plain ones
(`card.charge_matched`, rule `amount` or `set`), files plain receipts on their
charges, and marks cleared bills paid (`bill.paid`, `via: card`). A charge is recorded once per bank transaction,
so running it again changes nothing.

## Not yet

- Cards at Ramp, Brex or Rho.
- Mercury webhooks nudging `card.sync` (today it polls).

A charge pairs on the payable amount: a charge for the full invoiced amount on a disputed bill is not paired automatically and waits for a person. See `docs/disputes.md`.

## Recurring sites

A card can also be scoped to a vendor’s service sites with `vendor.card_set_sites` or `site_ids` on `vendor.link_card`. PO-specific cards have first priority. A single derived bill site supplies its site-scoped card next, followed by the general card. This carries the same card across new period POs at the site. Charge pairing still runs per resolved card. [Recurring sites](sites.md)

## Mercury controls for funded cards

On the vendor’s Payment tab, choose **Issue a virtual card**, select the Mercury cardholder and account, then choose a site, purchase orders, or the vendor’s general scope. Review the nickname, scope and zero yearly limit before confirming. Give the vendor its card details from Mercury. An issued card starts with **Limit follows released bills**.

Issuance uses `vendor.issue_card`, a person-only confirmed command. Payvy commits the attempt and consumes the confirmation before asking Mercury to issue the card. If the answer is uncertain, the vendor page offers **Recover issued card**. Pick the card after checking it at Mercury. Recovery uses the original vendor and scope, checks the cardholder and account, and records the link without repeating the issuance request.

Mercury exposes absolute spending limits on virtual debit and credit cards. A debit card needs a checking account. A credit card can use the organization’s default credit account. The account must already have a cardholder. Payvy’s `bank.card_holders` command returns their Mercury user IDs and names. [Card creation](https://docs.mercury.com/reference/createcard) · [Mercury users](https://docs.mercury.com/reference/getusers)

Only reusable virtual cards with `spendLimitType: cardLimit` qualify. Mercury can return a spending limit on a budget-governed debit card even though that limit does not govern purchases. Payvy checks the control type and the returned limit when reading an update. [Card update](https://docs.mercury.com/reference/updatecard)

**Mercury card owner’s report, December 4, 2026.** A zero limit declined an authorization. After the owner changed the limit, the next authorization used the new limit immediately. The exact point at which a charge leaves Mercury’s yearly window is still unverified. Payvy and its local fake banks use 365 days from authorization.

### Funding and releasing a bill

A newly linked card starts with **Limit set at the bank**. Payvy doesn't
change this card's limit. Releasing a bill sends no transfer and leaves the
amount the vendor can charge alone. Set the limit yourself at the bank.

If you can change funding and the linked card qualifies, Payvy asks **Let
Payvy set this card's limit?** Choose **I'll set it at the bank** to keep
the current setting, or review the limit it will set and choose **Let Payvy
set it**. You can also choose **Change** in the Funding column later.

With **Limit follows released bills**, the vendor can charge only what you've
released. The preview shows what the vendor can charge and the number of
released bills still waiting for a charge; the bank's limit figure is the
secondary line, because it can be higher (it carries charges Payvy offsets,
below). With nothing released, the limit becomes $0.00 until you release a
bill. The bank uses a yearly limit: each charge counts against it for a
year, so a paid amount does not become chargeable again the next day. It is
not a new allowance each year either; Payvy rewrites the absolute limit as
bills are released and paid. **Stop following bills** needs a person's
confirmation and leaves the last limit in place at the bank. Following bills
sets a yearly limit immediately, including on a card previously limited
daily.

When a card starts following bills is recorded (`per_bill_since`).
Charges authorized before that moment are the card's prior history: if
the bank still counts them in the yearly window, Payvy offsets them in
the limit, so earlier spend on a used card does not eat a release.
Payvy's feed for a per-bill card reaches back to the start of the window
(365 days), past the card's "match charges from" day; that earlier spend
is recorded as history only — never matched to a bill or shown as
waiting on a person. The year is read only for per-bill cards, by card
id; the other cards on the same connection keep their shorter feed, so
one card's history cannot crowd recent charges off the bank's pages.
Spend from before the feed can reach is not
offset: Payvy only accounts for charges it has recorded, which errs
toward less room, never more. Stopping and restarting bill-following
resets `per_bill_since`, so unresolved strays from the earlier period
count as prior history in the new period.

Releasing a bill in this mode authorizes its payable amount on the resolved
card. The release preview shows the card and the bill amount. Multiple bills may share a card. The vendor initiates purchases. A posted charge paired with the bill marks it paid. A reversal reopens a previously funded bill and restores its authorization — unless its PO customer funding was already lost after release, in which case the release is recalled instead. Voiding, rejecting, disputing, receiving a revised invoice, or losing PO customer funding below the bill's pinned `funding_counts` policy before the vendor charges recalls the affected release: Payvy lowers the card's limit under the payment gate lock using the same unknown-instruction-first path, and the bill waits for a person with a derived reason naming the lost funding (if the vendor has already charged, nothing on the card changes and the funding-withdrawn notice shows instead). A person can release a disputed bill for its payable amount after the usual checks.

### How much the vendor can spend

When a card has waiting releases, Payvy sets its bank limit to **waiting payable amounts + offset charges inside the last 365 days − unresolved charges made since the card started following bills that have already left the window**, with a floor of zero. Offset charges are the ones the bank still counts but that must not take released room: charges paired to a release, charges a person resolved (paired by hand or dismissed), and prior-history charges from before the card followed bills. The room the vendor can actually charge is **that limit − the spend the bank counts in the window, floored at zero**. The spend the bank counts is every pending or posted charge still in the window, offset or not. Payvy assumes Mercury's window spend never goes below zero: each counted charge is nonnegative, and a refund does not make the counted spend negative. Two choices err toward less room where Mercury's counting is unknown: posted refunds (credits) inside the window are subtracted from the offsets, floored at zero — if Mercury nets a refund against its charge, the offset would otherwise leave extra room, and if it does not, subtracting only gives less room — and, because a posted refund reduces the offsets without reducing the spend the bank counts, it also reduces the chargeable room; and prior-history or person-resolved charges are offset only once posted, never while still pending, so a hold that vanishes from Mercury's count does not stay as room (a charge paired to a release keeps its offset while pending). So a pending charge from before following bills, and a pending dismissed charge, use room until they post: they are counted by the bank but not yet offset. With no waiting releases the target is zero. A reversal removes the purchase from the calculation. If the bank corrects a paired purchase to a different amount, its previous pairing is cleared and the revised debit is accounted for again. A person can resolve a stray purchase by pairing it or dismissing it as a separate expense; dismissing restores the room only once the dismissed charge has posted and joins the offsets — while it is still pending, dismissing does not restore the room at once, and the charge keeps using room until it posts.

| One $100 release | Yearly limit | Available at the fake bank |
| --- | ---: | ---: |
| Before any charge | $100 | $100 |
| An unmatched $30 charge lands | $100 | $70 |
| The $30 charge is a day, then a month old, still unresolved | $100 | $70 |
| A person dismisses the $30 charge while it is still pending | $100 | $70 |
| The dismissed $30 charge posts and joins the offsets | $130 | $100 |
| The $100 invoice charge posts and pairs | $0 | $0 |

A correct charge can decline while an earlier stray charge uses part of the release. The bill continues to show when it was funded. After 14 days it appears in **Waiting on you**. An admin can change the number of days in **Settings → Auto-pay limit**.

Payvy records the intended absolute limit before sending an update. An unclear response stays pending until a fresh bank read settles it. The worker syncs charges periodically and wakes for observed 365-day boundaries (a charge leaving the window changes the target). It also repairs a bank limit that someone changed and records the observed and expected amounts in a `card.limit_drift` event; a limit left on a daily interval with the expected amount is the planned move to yearly, so it records `card.limit_converted` instead and is not shown as a bank limit that differed. Bank-side authorization uses the limit Mercury has received. What remains true while Payvy is offline: Mercury enforces the last limit it received, so a delayed limit update leaves the previous limit active, and a charge Payvy has never seen (a late feed) is not in its target. A paid amount stays counted for a year at Mercury, and an offset leaving the window is lowered by Payvy's boundary sync; if that sync is late, that amount can become chargeable.
