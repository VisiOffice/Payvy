# Approval and payment-ready notifications

An admin enables company email notices in **Settings → Notifications**. They are
off by default, including after upgrade. Enabling them includes existing open
bills that are currently actionable; it does not mail old completed steps.
The same switch covers requests: reviewers on a request's current step, whoever
completes it, and its requester when it is sent back, completed or declined. See
`docs/requests.md#emails`.
The notification worker starts with web sign-in (`PAYVY_PUBLIC_URL`) and does not
require a bank connection. It checks about once a minute and uses the same
Cloudflare/SES mail adapter as sign-in. No new provider credentials are needed.

## Who receives mail

- A current person with Approver or Admin, eligible for the bill's current approval
  step under its pinned workflow and separation-of-duties rules.
- A current person with Payment releaser or Admin, eligible for the current manual
  release step. An automatic step produces no notice unless it falls back to a
  person (for example, over the auto-pay limit).
- Named lists and `require: all` matter. People who already approved that step, who
  entered/uploaded a bill when prohibited, or who must be saved for a later step
  are excluded. No notice is sent for holds, signals, or completed/closed bills.
- API-key-only identities have no sign-in email and are not recipients. Roles are
  checked again immediately before claiming a send, as are active membership,
  recipient email, the step, and company settings. No arbitrary email recipient,
  subject, or body can be supplied through the notification commands.

Email identifies the company, vendor, invoice, amount, due date (if known), and a
link to the bill. It includes no attachment, bank details, sign-in credential, or
approve/pay link. A signed-out reader signs in, then returns to that bill; only
validated local bill routes may survive sign-in. The app still authorizes actions.
If the email has access to multiple companies, select that company's sign-in link.

## Reminders

The company can turn approval reminders off independently. When enabled, the
first reminder becomes due 48 hours after the initial notice was accepted by the
sender, then every 24 hours after the preceding notice, at most three reminders
per person per step. This is waiting time, not the invoice due date. There are no
payment reminders or escalation recipients in this version. A delayed worker
sends at most one due reminder per pass and starts the next interval at the send;
it never sends accumulated reminders together.

Removing eligibility, moving the bill forward, or turning reminders off cancels
queued mail that is no longer actionable. Turning all notices off pauses pending
mail; re-enabling checks its relevance before sending. A cancelled notice is not
resurrected. A person who is removed and later added has a new membership and can
receive a fresh notice. There are no per-person preferences in this version.

## Delivery and history

The bill's **Email notifications** section shows up to the latest 500 notices and
their recipients, step, reminder number, status, and safe failure reason. Refresh
reads the latest state without sending anything. Queuing, sending, settlement,
and settings changes also append events.

Each `(company, bill, step, person, reminder number)` is unique. Multiple workers
serialize briefly on the bill/notice while queuing and claiming; provider HTTP
holds no bill, company, or role lock. A durable `sending` checkpoint is committed
before HTTP. Preview rolls back database effects and never sends mail.

- **Sent to provider:** accepted by the sender, not proof of inbox delivery. No
  bounce/complaint webhooks or open tracking are implemented.
- **Logged only:** development sender; no email left the server. Configuring a
  real sender later does not replay these notices.
- **Queued:** waiting or rate limited. Explicit HTTP 429 responses retry after
  2, 4, 8, and 16 minutes; five total attempts, then failed.
- **Failed:** explicit refusal/bounce, or rate-limit attempts exhausted. No
  automatic resend or subsequent reminders for this notice.
- **Delivery uncertain:** timeout, ambiguous response, server error, redirect, or
  a `sending` record left unfinished for five minutes. It is never replayed and
  blocks subsequent reminders for that recipient/step. This deliberately trades
  possible missing mail for avoiding duplicate non-idempotent sends. The inbox
  remains the authoritative action queue; review the sender's logs if necessary.
- **No longer needed:** cancelled before sending after a fresh eligibility check.

There is no exactly-once guarantee from the email providers. A crash after the
checkpoint but before HTTP can leave an unsent notice marked uncertain. A role,
workflow, or settings change after the checkpoint cannot retract mail in flight;
the linked app always checks current access. Provider response bodies and
credentials never enter notification history or events. No manual resend button
is provided in this first version.

## Remittance emails to vendors

A remittance tells a vendor what was paid, how, when, and for which invoice.
For a short payment it shows the invoiced amount, each applied credit memo's
number and amount, any amount withheld as disputed, the vendor note a person
wrote for that dispute (never the internal reason), and the amount paid. For a grouped payment, each invoice has its own breakdown and the
invoice payments sum to the group total. Both the text and HTML contain the
same figures.
The remittance uses the dispute and live credits at delivery time, and vendor
payment history uses them when someone reads the outside-paid amount.
Typed values are escaped in HTML.
It is off by default, company-wide (`remittance.configure`, person-only Admin,
in **Settings → Notifications**, beside the workflow notices), with an optional
**reply-to** so a vendor's reply reaches the company's AP inbox. One email goes
out per payment, however it was made, and only once the payment is made:

- **Through the bank** — when the bank reports the payment sent (the moment the
  bill is marked paid). Never on release, never while it waits for approval in
  the bank, and never on preview. It carries the memo that went on the bank
  transaction.
- **By a card on file** — when a posted charge is matched to the bill: it says
  the vendor charged the card on file, the charge date, and the card's last
  four.
- **Paid another way** — when a person records it (`bill.mark_paid`) or an
  outside-payment declaration settles the bill: it reads as the company's
  record, with the date, method, and any reference that was typed.

It goes to the vendor's **remittance address**, a separate address a person
sets on the vendor's Payment tab (`vendor.set_remittance_email`, person-only,
Pay — the same gate as accepting a payee). It is kept apart from the vendor's
ordinary email on purpose: agents and extraction can write that, and an
automatic mail to it would let any agent key cause mail to an arbitrary
address. A per-vendor override (`vendor.set_remittance_mode`) follows the
company setting by default, or always sends, or never sends.

Wherever a person pays or records a payment — Pay…, bulk release, mark paid,
matching a card charge, confirming a declaration — an **"Email a remittance"**
checkbox appears when an email would actually go, ticked by default. Unticking
records who turned it off on the payment; no email is sent for that payment,
and the bill's history says so.

The row is queued in the same transaction that records the bill paid, unique
per payment, and the notification worker rechecks the switch, the override,
the address, and that the payment is still paid immediately before claiming;
anything no longer true cancels it with the reason. Enabling the setting never
emails about a payment completed before it was enabled. If a bank payment is
later returned or fails after its remittance went out, the row records that
and no follow-up is sent. Delivery discipline is the workflow notices' own:
the `sending` checkpoint commits before the provider call, locks come off
first, an uncertain delivery is never replayed, and only explicit rate limits
retry (Migration `0045_remittances.sql`).

The email never contains any account or routing digits, an anchor, an
attachment, or an internal id. A company may opt in to printing the vendor
portal's sign-in address in the footer, written out and not as a link
(`show_address_on_remittances`, off by default, set with `vendor_portal.configure`).
The address is omitted when the portal is not offered on this server. Mail
programs may still underline an address they recognize; the message itself has
nothing to click and nothing attached. The bill's Activity tab shows the remittance:
queued, sent, not sent with its reason, and "payment later failed" when that
applies. It uses the same mail adapter as sign-in and the workflow notices, so
a self-hoster needs no new provider credentials.

Out of scope for the email: one email covering several payments, attachments
or PDFs (the portal's remittance PDF is a separate download, not part of this
mail), follow-up or correction emails, and any recipient, subject, or body
supplied through a command — agents can read the settings and history but can
never set an address, change the switch or the override, or cause a send.

## Messages to vendors

A message on a bill (`bill.message_send`, person-only) tells each vendor
contact who can sign in that a message is waiting. The email names the
company and the invoice and links to the portal's sign-in page. It does
not contain the message, and it does not carry a one-time token. The words
stay in the portal until the contact signs in.

The notice is a durable outbox row (`bill_message_notices`), one per
contact, queued in the same transaction as the message. Delivery follows
the remittance discipline: the worker rechecks that the portal is on and
the contact can still sign in, commits `sending` before the provider call,
and never replays an uncertain delivery. Only an explicit rate limit is
retried. If the portal is off, not offered, or the contact is gone, the
notice is cancelled and is not sent later; the message itself remains, and
a person can send again. A preview never sends.

Drafts (`bill.message_draft`) are not emailed and do not require the portal.
An agent may draft. Sending is a person.

## Commands and storage

- `notification.settings`: company read access.
- `notification.configure`: admin person only.
- `notification.list {bill_id}`: company read access.
- `notification.queue {bill_id}` / `notification.deliver {notification_id}`:
  admins and automation, constrained by company opt-in and evaluated eligibility.
  Calling them early, repeatedly, or for another company cannot generate extra
  notices. No-change attempts return conflict.

- `request_notification.list {request_id}` (company read access),
  `request_notification.queue {request_id}` and
  `request_notification.deliver {notification_id}` (admins and automation): the
  same rules for requests, in their own outbox (`request_notifications`,
  migration 0063).

Migration `0019_notifications.sql` adds RLS-protected settings and a durable outbox.
No bill status is stored or changed. The worker uses keyset pagination across all
open bills (no newest-N cutoff), handles time-based workflow transitions, and
sends at most 50 notices per company per pass with five concurrent provider calls.
A large backlog or a slow sender can take multiple passes. Deploy the backend and
migration before the frontend, verify the sender, then enable notices per company.
