# Vendor portal: contacts, sign-in links and sessions

A company's vendors check on their invoices in a portal (issue #191). This
page covers who at a vendor may sign in, how they sign in, the wall between
the portal and the company app, the invoices a signed-in contact sees, and
the invoices they upload.

The portal is **off by default** for every company, and the same code runs
self-hosted and hosted.

## Vendor contacts

A contact is a person at a vendor who may sign in: a lowercase email address,
a name, whether they may sign in (`portal_access`), who added them and when,
and when they were removed (`vendor_contacts`, migration 0071).

- Only a person at the company adds, removes or changes a contact
  (`vendor.contact_add`, `vendor.contact_remove`, `vendor.contact_set_access`;
  person-only, AP clerk or Admin). An agent reads them (`vendor.contacts`) but
  never decides who outside the company can sign in.
- A contact is never taken from `vendors.email`. Agents and extraction can
  write that field, so it never becomes a way in: the same reasoning that
  keeps `remittance_email` person-set (see `docs/notifications.md`).
- Removing a contact, or stopping their access, ends their portal sessions
  and revokes their unused links in the same transaction.
- The vendor page's **Contacts** tab lists contacts, when each last signed
  in, any open invitation, and recent portal activity.

## Invitations

`vendor.portal_invite` (person-only, because it emails someone outside the
company) emails a contact a link that opens once and lasts 7 days. A new
invitation revokes the contact's earlier unused one. The mail goes out only
after the command commits, never in preview.

Agents can't send invitations. Drafting one for a person to send is not built
yet; an agent can tell a person who to invite.

## Signing in

The portal's front page (`/portal/sign-in`) takes an email address and always
answers the same way: "If that address can sign in to a vendor portal, a link
is on its way." For each company where the address is a live contact with
portal access and the portal is on, one link goes out, valid for 30 minutes
and once. Mail is sent in the background so the answer takes as long either
way.

- Only SHA-256 hashes of link and session tokens are stored, like
  `email_proofs`. The link carries its token after `#`, so it never reaches a
  server log and a mail scanner that follows links can't use it up: the page
  posts it.
- Asking is rate-limited: 5 links per address and 30 requests per client
  address per 15 minutes. The address limit is silent (the answer doesn't
  change), so it says nothing about which addresses are contacts. Both limits
  are kept in the server's memory, like the OAuth endpoints'.
- Before any company is known, the address is matched through
  `portal_contact_routes`, which holds only the SHA-256 of the address, the
  contact id and the company id. Like `email_proofs` and `sessions`,
  `portal_links`, `portal_sessions` and `portal_contact_routes` have no
  row-level security; they hold only ids and hashes.

## Sessions

Opening a link starts a portal session with its own cookie,
`payvy_portal_session` (`HttpOnly`, `SameSite=Lax`, `Secure` on https, path
`/portal`). It lasts at most 12 hours and ends after an hour idle. It carries
`(org_id, vendor_id, contact_id)` and nothing else.

- The portal cookie authenticates only `/portal/auth/session` and
  `/portal/api/commands/*`. It never authenticates `/api` or `/mcp`, and a
  person's cookie or an API key never authenticates the portal.
- Like every cookie-authenticated call, portal commands need the
  `x-payvy-client` header, which a cross-site form can't add.
- Every request checks again that the contact is live with access, belongs to
  that vendor, and the company's portal is on.

## The vendor contact actor

A portal session acts as `vendor_contact:<contact id>` (`ActorKind::VendorContact`).
Sign-ins and sign-outs are events by that actor (`portal.signed_in`,
`portal.signed_out`, entity the vendor), so the event feed, webhooks and the
vendor page see them.

- A vendor contact runs only `portal.*` commands (`Permission::Portal`), and
  only a vendor contact runs them: a person, an agent, an OAuth connection,
  the bootstrap key and the operator credential are all refused. No company
  role grants `Permission::Portal`, Admin included. This is enforced twice, at
  the top of `commands::run` and in `permissions::allowed`; agents aren't
  shown `portal.*` in `tools/list`.
- Every portal read goes through one store helper,
  `payvy_store::portal::scope(tx, org, vendor, contact)`, which checks the
  contact again inside the command's transaction. Every portal read is a
  method on the scope it returns and binds both the company and the vendor
  in its SQL, so no portal query can leave the vendor filter out. Unknown
  input is refused. `portal.invoice` takes an id, and that id is still looked
  up inside the scope: another vendor's invoice, another company's invoice,
  and an id that does not exist are the same not-found answer.

`portal.whoami` returns the company, the vendor and the contact.

## Settings → Vendor portal

Admins (`vendor_portal.configure`, person-only) turn the portal on or off,
set the name portal emails come from (default: the company name; the address
is always the server's sender), the reply-to address (the same one remittance
emails use), whether vendors see invoice due dates, and whether remittance
emails print the portal address in the footer. Turning the portal
off ends every portal session and revokes every unused link at once; turning
it back on revives none of them. Anyone with company access can read the
settings (`vendor_portal.settings`).

Due dates are off by default (`portal_settings.show_due_dates`, migration
0075). When the setting is on, an invoice may include `due`, the invoice's
due date, labeled "due". It is never a date the company promises to pay.
When the setting is off, the field is omitted.

Printing the portal address on remittance emails is off by default
(`portal_settings.show_address_on_remittances`, migration 0079). When it is
on, and this server offers the portal, the remittance email ends with the
sign-in address written out (`Your vendor portal: https://…/portal/sign-in`).
The mail does not make that a link: there is no anchor. It is still not an
attachment, and it still has no account digits. A company turns this on so a
vendor knows where the portal is without being trained to click a link in a
payment email. Mail programs may still underline an address they recognize.

A logo is not supported yet.

The company-side commands are named `vendor_portal.*`, not `portal.*`, so
that `portal.*` is exactly what a vendor contact runs.

## Invoices

`portal.invoices` lists this vendor's invoices, newest first (received time,
then id), at most 200. `portal.invoice` is one of them. Both return a
dedicated public object, never a bill: invoice number, invoice date, amount
invoiced, amount payable when a dispute or a credit withholds part of it,
the site when every live purchase-order allocation names one site, the
account number when the vendor has exactly one, and the public status.
Search `q` matches the invoice number (a case-insensitive substring, or the
duplicate key, so `INV-00042` finds `inv 42`) or the invoiced amount in
dollars (`459` and `459.00` are $459.00).

The public status is not stored. It is `workflow::evaluate` mapped by
`payvy_domain::portal_invoice`, and the mapping drops every payload: no
approver, step id, hold reason, memo, external reference, or other internal
field. The first match wins:

| Public status | When |
| --- | --- |
| Received | Not a bill yet. Only an inbox document whose latest reading is one invoice, matched to this vendor at high confidence, with a number, a date, and a positive total. A medium or ambiguous match is not shown. |
| Duplicate | That same unread invoice matches an earlier non-void bill of this vendor (the duplicate key). `duplicate_of` is that bill. |
| Not payable | The bill was rejected or voided. No reason is shown. What a person writes on reject, void, or a dispute's reason is internal and is never copied here. |
| Partly paid | The bill is paid, or a payment the bank has sent, and a dispute (open, written off, credited, or split onto a remainder bill) left it short of the invoiced amount. A credit alone is not this status; the payable amount is still shown when it is lower. |
| Paid | The bill is paid, or a payment the bank has sent. A posted card charge counts as sent. |
| Needs your attention | An open dispute, or a question the company asked. A question is the latest message on the bill having been written to the vendor; a reply clears it, and an open dispute still keeps this status. This beats in review, approved, and a payment that has only been submitted. A sent or paid invoice stays paid. |
| Scheduled | A payment is submitted and not yet sent. |
| Approved | Waiting for release, ready to pay, or released with nothing submitted. |
| In review | Waiting for approval, held, waiting for something, or waiting until a date. Purchase-order matching and holds are this status. The step is not shown. |

A paid or partly paid invoice may also include the date it was paid, the
method (`ACH`, `Check`, `Wire`, `Real-time payment`, `FedNow instant payment`,
`Card`, `Cash`, `Other`; an unknown method is omitted), and an account mask.
The mask is shown only when
the destination is exactly four digits, or those four digits with mask
characters around them (`••4821`). A check address and a longer run of digits
are not a mask. Failure text, bank ids, and the reference recorded on
`bill.mark_paid` are not included.

The company bill page shows the same words: `visible_to_vendor` is
`{ status, label }` from this mapping. The rest of that page is unchanged
and still shows the workflow.

A custom field is included only when its definition is marked vendor-visible
(off by default, `custom_field_defs.vendor_visible`) and it applies to bills.
The portal shows the label and the value (text, a number as text, or yes/no).
The key is not shown. Nested values are skipped. The field still never
drives approval, matching, or payment.

## Uploads

A signed-in contact can send the company an invoice (`portal.upload`), when
an Admin has turned uploads on (`vendor_portal.configure_uploads`,
person-only; off by default). The Settings → Vendor portal page has the
switch and the limits.

- **The same intake as everything else.** The file goes through
  `documents::receive_from`, like `document.upload` and email: its type is
  read from the bytes (PDF, PNG, JPEG, GIF, WebP or TIFF; anything else is
  refused), it is stored in object storage by content hash, and it lands in
  the inbox. The background reader reads it, or the company's own model key,
  or its own agent through `document.submit_reading`, exactly as it reads an
  emailed invoice; a file of several invoices is split the same way. Payvy
  never makes a bill from an upload: a person or agent still calls
  `bill.create`.
- **Where it came from.** The document has `source = 'portal'`,
  `portal_vendor_id` (the vendor the contact signs in for) and
  `submitted_by_contact`; a document split from it copies both. `document.get`
  shows them as `portal` (vendor, contact, PO number). The inbox has a
  **From portal** filter (`document.list { source: "portal" }`).
- **The vendor is a hint, never a match by itself**
  (`payvy_domain::portal_upload::hinted_match`, applied in
  `extract::check_reading`, so every reader gets it):
  - The reading matches that vendor, matches no vendor on file, or ties
    between vendors including it: matched to that vendor at high confidence,
    with the reason "uploaded through the vendor portal by a contact of …".
  - The reading points to another vendor: the document stays with the
    signed-in vendor at medium confidence, never re-guessed to the other one,
    and the `portal_vendor` check fails, naming the other vendor. Nothing is
    ready until a person decides, and neither vendor sees it in
    `portal.invoices` meanwhile.
- **A PO number** the vendor types is only a matching hint. It becomes the
  bill's `po_reference` when neither the invoice nor `bill.create` gives one,
  and only on a bill of the vendor who sent it.
- **What the vendor is told** (`portal.upload` and `portal.uploads`):
  - *Received*: a new document. Once read as described under Invoices, it
    also shows in `portal.invoices` as Received, then as its bill;
    `invoice_id` points there.
  - *Duplicate, already received on <date>*: the same file arrived earlier
    from this vendor (uploaded by one of its contacts, or filed with one of
    its bills). No second document. The same bytes from someone else are
    answered *Received*, so an upload never says who else sent a file or
    when. A different file with the same invoice number is a new document,
    and the reading's duplicate check and `bill_arrivals` treat it like any
    resent invoice.
  - *Not accepted*: the malware scan refused it (below).
- **Limits.** Each file at most `upload_max_mb` (1 to 25, default 20), and
  each vendor at most `uploads_per_day` files (1 to 500, default 50) over the
  last 24 hours, counting every upload that was received, a duplicate, or
  refused by the scan (a file refused for its type or size isn't counted). The count is
  taken under a per-vendor lock, so two uploads at once can't both slip
  under it. Past the limit the answer is `rate_limited` (429). The portal's
  command route reads its body only after the session check, up to the same
  36 MB as `/api/commands`.
- **Events.** Each upload appends `portal.uploaded` (entity the vendor;
  outcome `received`, `duplicate` or `rejected`) in the same transaction, and
  a new document also `document.received` with `source: "portal"`. The
  vendor page's portal activity shows uploads. `portal_uploads` (migration
  0078) has forced row-level security, and every read of it from the portal
  is a method on the portal scope, bound to the company and the vendor.

### Malware scan

Optional and off unless configured. Set `PAYVY_CLAMAV_ADDR` to a `clamd`
listening on TCP (`host:port`); every portal upload is then streamed to it
(`INSTREAM`) before it is stored. A file it refuses is never stored and never
reaches the inbox: the upload is recorded as `rejected` with what the scanner
found (the company's record only) and the vendor is told it wasn't accepted.
When the scanner can't be reached the upload is refused for now, so a
configured scan is never skipped. Files people upload or email aren't
scanned.

### Not done

- Images are stored and read as images, like a phone photo uploaded in the
  app; there is no conversion to PDF, and PDFs aren't re-rendered before
  reading. Payvy has no such step for any intake yet.
## Payment details

Changing where a vendor is paid is the classic AP fraud, and a vendor's
mailbox can be taken over. A vendor contact's details become a payee
proposal, with origin `vendor_contact:<id>`. What happens next is the
company's choice, **Require a person to accept bank details vendors enter**
(`vendor_portal.configure`'s `require_payee_approval`, person-only Admin,
recorded in `vendor_portal.configured`; migration 0084):

- **Off (the default, for existing companies too).** The details take effect
  at once: the proposal is accepted in the same transaction by the vendor
  contact it came from. `vendor.payee_accepted` is recorded with that contact
  as actor and `auto_accepted: true`, so the history shows exactly who changed
  it. Nobody at the company accepts, so the two-person payee rule does not
  apply; this is deliberate and owner-approved (#234). The safety nets: the
  change email (below) **always** goes out, with no opt-out, and Waiting on
  you shows "<Vendor> changed where it is paid", with the old and new last
  four (`vendor_payee_changes`), until a person marks it seen
  (`vendor.acknowledge_payee_change`, person-only). This needs the portal on
  and able to send email, and the contact still able to sign in; otherwise
  the proposal waits for a person as below.
- **On.** A person at the company accepts under the rules in
  `docs/payments.md` (`vendor.accept_payee`, person-only, never the person it
  came from when someone else can), or `vendor.accept_portal_details` for
  held Airwallex details. Waiting on you and the payee's `confirm_by_phone`
  tell the person to confirm by phone, **at a number already on file, not one
  from the request**.

Either way, payments already released keep their destination; only payments
released after the change use the new payee. The portal's **Payment details**
page (`portal.payment_details`) says which way details can be given, and lists
what was sent with a public status.

Which way the details go follows the bank they are for: the vendor's
preferred bank (`vendor.set_preferred_bank`), else the company's default
paying bank (else, with no default chosen, the oldest paying bank). With
several paying banks (#242) the details go to that one bank only; the payee
they become is that bank's, and the vendor's payees at other banks stay.
Waiting on you's change notice names the bank (`bank`, `connection_id`).
Creating them at every connected bank that can pay the currency waits for
the price-comparison work (#243).

| The company pays through | The vendor | Payvy keeps |
| --- | --- | --- |
| Mercury | Presses a button (`portal.payment_details_invite`): Mercury emails the signed-in contact its own page, through the same invitation as `vendor.invite_payee`, for ACH. The details are entered on Mercury's page. | Nothing of the details. The invitation checker proposes the payee as for any invitation, and (setting off) accepts it as the contact. |
| Airwallex | Fills in Airwallex's own beneficiary form (`portal.payment_details_form`, the same schema as `bank.recipient_form`, ACH to a US account) and sends it (`portal.payment_details_submit`). Airwallex validates it, creating nothing. | The values sealed under `PAYVY_SECRETS_KEY`, bound to the company and the submission, until the beneficiary is created from them; the masked display (`USD ACH ••4321`), the last four and the destination fingerprint in the clear. |
| Anything else, or no bank | Is told to contact the company. | Nothing. |

- **Airwallex beneficiaries from portal details** (#213). With the setting
  off, the submission creates the beneficiary at once (the same create path
  as `vendor.create_recipient`, #212), proposes it and accepts it as the
  contact. With it on, the held details wait in Waiting on you
  (`portal_payment_details`) and a person accepts them
  (`vendor.accept_portal_details`, person-only, confirmed), which creates the
  beneficiary then and makes it the payee in the same step. Creating is sent
  **once**: the sealed values are read and deleted, and `create_attempt =
  'sending'` recorded and committed, before Airwallex is asked. An unclear
  answer is recorded as `unclear` and waits in Waiting on you: the person looks
  in Airwallex and, if the beneficiary is there, proposes it
  (`vendor.propose_payee`) and accepts it, which closes the submission; if not,
  declines it and asks the vendor to send its details again. Payvy never sends
  them again, and the vendor can't send new ones until a person has. A clear
  refusal closes the submission as `refused` (the vendor sees "Not sent: try
  again").
- **Held details** may also be declined (`vendor.decline_portal_details`,
  person-only; the sealed values are deleted in the same transaction), or a
  person may call the vendor, enter the same details (**Enter bank
  details…**), and accept a payee with the same destination fingerprint: the
  held submission closes as accepted in that transaction. A newer submission
  replaces an open one, and after 30 days the payment worker lets them expire
  (`vendor.portal_payment_details_expired`). Whichever way they close, the
  sealed values are deleted; the fingerprint and last four remain.
- **What the vendor sees** is derived, never stored twice
  (`payvy_domain::portal_payee`): check your email to finish on the bank's page,
  pending review by <Company>, accepted, declined, expired, not sent (the bank
  refused to send its page or to create the beneficiary), or replaced. The
  masked account is shown only once accepted. Never who decided, a reason, or
  anything internal.
- **One at a time, three a day.** A new Mercury request waits for an open one;
  a vendor sends details at most three times in 24 hours, every contact and
  route together.
- **Change notice.** When any payee is accepted for a vendor and the
  company's portal is on, the vendor's other live portal contacts (not the one
  who sent the details) and its remittance address get an email: "Your payment
  details at <Company> were changed; if this wasn't you, call them." No link,
  no account, no amount. A person accepting may untick it; a vendor contact's
  own change always sends it. The event `vendor.payment_change_notice` records
  how many were told.
- The existing caution on a first payment to a payee accepted within 7 days
  still applies.

## Payments

`portal.payments` lists payments this vendor has been sent, newest date first,
at most 200. `portal.payment` is one of them. `portal.payment_pdf` is a
one-page PDF of that payment, named `remittance-{date}.pdf`.

A payment is listed once the bank says it was sent, a card charge has posted,
or the company recorded it as paid another way (`bill.mark_paid` or a settled
outside-payment declaration). One row per payment: invoices paid together as
one bank payment are one row, and the row's id is the group's. A single bank
payment's id is the payment, a card's id is the charge, and a payment recorded
another way uses the bill's id. Submitting, pending, exported, failed,
cancelled and rejected payments are not listed. On the invoice they stay
Scheduled while the bank has not yet sent them. A payment the bank sent and
later returned is listed, with `returned: true`, and the words say it was
returned. They do not say why. A payment that fails after it was sent is not
listed, and the failure text is not shown.

The fields are the ones a remittance states:

- the date (the day it was paid, or the day the remittance was recorded, in
  the company's time zone), the amount, and the method, named the same way as
  on an invoice
- the last four of the account, masked, when the destination is nothing but
  those four digits; a card shows the last four of the card that was charged
- the bank memo, when there is one. If remittance emails were off and no memo
  was stored, a bank payment still shows the words the email would have used
  (`Invoice 100`, or `Invoices 100, 200`)
- each invoice it covered: number, date, amount invoiced, and amount applied.
  When the amount applied is less than the invoice, the line also shows each
  credit memo's number and amount, and the amount withheld as disputed
- for a payment recorded another way, the amount is the current payable (the
  same figure the remittance email uses), and a reference a person typed, with
  account-shaped numbers replaced by `[number]`

An outside payment is not also listed when a sent bank payment or a posted
card charge already pays that bill. A returned bank payment reopens the bill,
so a later record of paying another way can stand beside it.

The portal shows these payments whether or not a remittance email was queued.
Emails stay off until the company turns them on, and turning them on never
emails a payment that was already completed.

Nothing else is on the payment. No approver, no internal note, no bill memo,
no rejection, void or dispute reason (vendor-facing dispute notes are #186),
no bank connection, no idempotency key, no bank transaction id, and no failure
reason from the bank. The PDF is built only from those public fields plus the
company and vendor names. It has no link.

An id that is not this vendor's sent payment — another vendor's, another
company's, a payment still pending, or one that does not exist — is not found,
and those answers are the same.
## Read-only API keys for vendors

A signed-in vendor contact can make a read-only API key for the vendor's
own systems — its accounts-receivable software or an agent — so they can
check invoice and payment status without anyone signing in
(`vendor_api_keys`, migration 0082).

- **Who makes and revokes one.** In the portal, **API keys**
  (`/portal/api-keys`) makes a key (`portal.key_create`), lists the vendor's
  keys (`portal.key_list`) and revokes one (`portal.key_revoke`); any
  signed-in contact of the vendor manages all of the vendor's keys. On the
  company side the vendor page's Contacts tab lists the same keys
  (`vendor.key_list`, anyone who can read the vendor, agents included) and a
  person who can prepare revokes one (`vendor.key_revoke`, person-only, the
  same people who can remove the contact). Nobody at the company makes a
  key. Either side's revoke takes effect on the key's next call.
- **The secret is shown once**, in the result of `portal.key_create`. Only
  its SHA-256 hash is stored, like an agent key, and the secret and hash
  never appear in a later result, an event, an error or a log. The key is
  `pvk_<company id>_<secret>`: the company id is plain text so the key can
  be looked up inside that company's row-level-security scope, and the
  hash decides whether it is real.
- **What it runs** is a list, `payvy_domain::commands::VENDOR_KEY_COMMANDS`:
  `portal.whoami`, `portal.invoices`, `portal.invoice`, `portal.payments`,
  `portal.payment` and `portal.payment_pdf` — what the portal shows of
  invoices, payments and remittances, through the same commands, so the
  same fields. Nothing else: no upload and no list of uploads, no key
  management, no portal write, no company command. A portal command added
  later reaches no key until it is added to the list, and a test holds
  every entry to a read-tier portal command. The key is its own actor,
  `vendor_key:<key id>` (`ActorKind::VendorKey`), with no company role;
  `permissions::allowed` checks the list and `commands::run` refuses
  anything that isn't a portal command before that. Every read goes through
  the store's one door, here `portal::scope_for_key`, which binds the
  company and the vendor and checks the key, its contact and the portal
  switch again inside the read's own transaction: another vendor's invoice
  or payment, another company's, and a missing id are the same not-found
  answer.
- **Where it works.** `Authorization: Bearer pvk_...` on
  `POST /portal/api/commands/{name}` (no cookie and no `x-payvy-client`
  header: it is not a cookie) and on MCP at `POST /mcp`, where `tools/list`
  shows only those six tools. It is refused on every company route
  (`/api/commands`, document files, NACHA downloads) before any lookup, and
  on a server with no vendor portal configured. A company key or a portal
  cookie never becomes a vendor key.
- **It ends.** A key lasts until `expires_at`, at most a year after it is
  made (a year when none is given). An expired or revoked key is refused
  the same way as an unknown one. Removing the contact that made a key,
  stopping that contact's portal access, or turning the company's portal
  off revokes its keys in the same transaction (`keys_revoked` on the
  event). Giving access back or turning the portal on again revives none.
  Creating a key takes the settings row and the contact's row first and
  checks again, so a key is never created behind a revoke that could not
  see it. A vendor has at most 20 live keys and makes at most 40 in 24 hours,
  revoked ones included.
- **What the vendor sees about a key** is its name, dates, last use, whether
  it is revoked, and whether this contact made it. Who at the company
  revoked it, and any acting name or other contact's id, is not included.
- **Use is on the record, once an hour.** The first read a key completes
  with a command in any hour appends `vendor_api_key.used` on the vendor,
  under the key's actor, naming the key and the command, in the read's own
  transaction. Further reads with that command in the hour add nothing, so
  a system that polls cannot fill the company's events or nudge its
  webhooks at will: at most six events an hour per key. A read that is
  refused or finds nothing leaves no event. The key's `last_used_at` is
  set whenever it authenticates, and lists show it. These events are not in
  the vendor page's portal activity; they are in `event.list`, and an
  outgoing webhook subscribed to every kind is nudged by them.
- **Rate limit.** 600 calls per key per 15 minutes, in the server's memory
  like the OAuth limits (so per server process); past it the answer is
  `429 rate_limited`.
- **Events.** Creating and revoking are writes: each emits
  `vendor_api_key.created` or `vendor_api_key.revoked` on the vendor in the
  same transaction, naming the key by id and never the secret, and a revoke
  that changes nothing (already revoked) is an error.

## Viewing a vendor's portal (preview)

A person at the company can open a vendor's portal as the vendor sees it:
**View vendor portal** on the vendor's page. It is for checking what a vendor
will see before inviting anyone, and for looking at the same screen as a
vendor who calls. It works when the vendor has no contacts and when the
company's portal is off (the banner then says vendors can't see it yet).

- **Nobody signs in as the vendor.** There is no portal session, no portal
  cookie and no contact row, real or made up. The actor stays the person.
  `vendor.portal_preview { vendor_id }` (person-only; anyone who can open
  that vendor's page, so a Vendor owner previews only vendors they own, and
  another company's vendor is not found) appends `vendor.portal_previewed`
  on the vendor with the person and returns a ticket. The ticket is a signed
  token for that person, that vendor and that company, good for 30 minutes;
  it is not stored. A preview of the command itself returns no ticket.
- **Reads go to the company's route.** The pages call
  `POST /api/commands/portal.*` with the person's own session (or person
  key) and the header `x-payvy-portal-preview: <vendor_id>:<ticket>`. The
  portal's own routes (`/portal/api`, `/portal/auth`) still take only a
  vendor contact's session or a vendor's key, and `/mcp` takes no preview.
  The header means nothing on a company command, and an agent, an OAuth
  connection or a ticket that is someone else's is refused.
- **Read-only, by a list.** A preview runs only the commands in
  `payvy_domain::commands::PORTAL_PREVIEW_COMMANDS`: `portal.whoami`,
  `portal.invoices`, `portal.invoice`, `portal.messages`,
  `portal.attachment`, `portal.uploads`, `portal.payments`, `portal.payment`,
  `portal.payment_pdf`, `portal.payment_details`,
  `portal.payment_details_form` and `portal.key_list`. Every other portal
  command (reply, upload, payment details invite and submit, key create and
  revoke, and any added later) answers `403` "Preview is read-only",
  previewed or committed, in the dispatcher. A new portal read is not
  previewable until it is added to the list, and a test fails until someone
  decides. The app disables the same buttons; the server does not depend on
  that.
- **The same answers.** Each read goes through the same handler and the
  same serializer as a contact's, scoped to `(company, vendor)` by
  `portal::scope_for_preview` after `visible_vendor` is checked again in the
  read's own transaction. Masked and sealed values stay masked; a preview
  shows nothing a contact of that vendor would not get. Three answers
  depend on who is signed in, and in a preview nobody is:
  `portal.whoami` returns `contact: null` and
  `preview: { portal_enabled }`; `portal.key_list` lists every key with
  `yours: false`; `portal.messages` marks no message `yours`, including one
  the previewing person wrote to the vendor.
- **No trace of a vendor.** Reads in a preview append no event (no
  `vendor_api_key.used`, nothing under a `vendor_contact:` or `vendor_key:`
  actor) and touch no key's `last_used_at`, no session, no link and no
  upload count. The only record is the `vendor.portal_previewed` event,
  which shows in the vendor page's portal activity.

## Messages

`portal.messages` is the conversation on one invoice of this vendor, oldest
first, plus the amount a dispute withholds and the note a person wrote for
the vendor. The dispute's reason is not included, and neither is a rejection
or a void reason. A draft the company has not sent is a different table and
is not selected. An id that is not this vendor's is not found, the same as
an id that does not exist.

Each message is `id`, `direction` (`to_vendor` or `from_vendor`), `body`,
`created_at`, `yours` (this contact wrote it), and `attachments`
(`document_id`, `filename`, `kind`). The body is text. The portal shows it
as text. It is never interpreted as markup. No person name and no actor id
is included.

`portal.reply` stores the vendor's words the same way and may attach up to
three files: an ordinary file, a credit memo, or one corrected invoice. A
file or a credit memo is a supporting document on the bill, recorded on both
the bill and the document as `bill.attach_document` records it. A credit memo
does not record a credit. A corrected invoice is not filed on the bill: it
goes to the company's inbox like any portal upload, the reader reads what it
prints, and a person files it. Because it carries the same invoice number,
filing it stacks it on the bill as a revision under the existing rules
(`bill.revision_accept`). Nothing the vendor types becomes an amount. The
reply answers `corrected_invoice_received: true` and never the company's bill.

A file on a reply is an upload like any other. It needs the company to take
uploads (`vendor_portal.configure_uploads`), obeys the same size limit, counts
against the same files-a-day limit, and goes through the same malware scan
when one is configured. A file the scan refuses is recorded for the company
like a refused upload, kept out of storage, and named in the reply's
`not_accepted`; the words and the other files still go. The exact file the
company already holds is not filed twice; the reply still goes, and the
message links the file only when this vendor sent the earlier copy. A void or
rejected invoice takes no files. A reply with no file needs none of that, on
any invoice of the vendor, whether or not the company wrote first; a vendor
may write 50 replies in 24 hours. Messages are ordered by the order they were
written (`bill_messages.seq`), not by their timestamps.

`portal.attachment` signs a 15-minute download link for a file that is on a
message of this vendor. A company document that is not on such a message is
not found, the same as a missing id. The storage key is not returned.

On the company side, the bill's Vendor tab reads `bill.messages` (the
thread, the unsent draft, and notice status). `bill.message_draft` saves a
draft; an agent may do that, and the same words as the current draft are an
error. `bill.message_send` is person-only. It requires the portal on and at
least one contact who can sign in, deletes the draft, and queues one notice
per such contact. A second send of the same words is a new message. The
company may attach up to five files, each one filed on this bill (a copy of
the invoice or a supporting document): the vendor can download what is
attached, so a document from anywhere else in the company is refused. Sending a message to a
vendor is the person-only act that emails an outsider; the email itself
does not contain the message (see `docs/notifications.md`).

While the latest message was written to the vendor, the invoice's public
status is "Needs your attention" (unless a paid or sent payment, or not
payable, already won). The company bill page shows the same words in
`visible_to_vendor`.

A dispute the vendor can see adds `withheld_cents` on the invoice, and
`vendor_note` when a person wrote one. Counting disputes (open, written
off, credited, or split onto a remainder bill) supply the amount. Only an
open dispute sets the public "needs your attention" flag. The reason stays
on the company bill.

## Self-hosting

- `PAYVY_PORTAL_URL`: where vendors open the portal, a scheme and host only
  (`https://vendors.example.com`). Pages and API are under `/portal` on it.
  A separate hostname is recommended, so the portal's cookie never reaches
  the company app's host; the default is `PAYVY_PUBLIC_URL`, which works too
  (the portal cookie is limited to `/portal`). Point the hostname at the same
  server.
- `PAYVY_PORTAL=off`: no portal on this server, for installs kept on a
  private network. Portal routes answer `not_configured` and nobody can be
  invited.
- The portal needs `PAYVY_PUBLIC_URL` and an outgoing mail sender, like the
  company app's sign-in.
- `PAYVY_CLAMAV_ADDR`: optional `host:port` of a `clamd` that scans portal
  uploads. Unset, uploads aren't scanned.
