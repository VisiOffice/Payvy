# Posting to the ledger

How a bill and its payment get from Payvy into the company's books
(VisiBooks), top to bottom. Payvy never moves money and never owns the
books: it posts what the bank already did, or is about to do.

## Connecting (Settings → Ledger)

An Admin connects VisiBooks per company (`ledger.connect`, confirmed):
the HTTPS origin, the entity id, and an API key. The key is sealed with
`PAYVY_SECRETS_KEY` on the way in and never read back — not in a result,
an event, or a log. The origin is validated before anything is stored
(the adapter's own constructor, plus a refusal of private, link-local
and unspecified hosts; loopback stays available for development), and
private network addresses are never called.

Reconnecting with the same entity and origin rotates the key on the
same connection, so its links stand. A **different entity or origin is a
different set of books**: the old connection is retired and a new one
starts with no links carried over.

`ledger.configure` (Admin, confirmed) sets how it posts: `post_when`,
the AP account, coding defaults, and the bank account map (Payvy bank
connection id → ledger bank account id, or a payment method like `ach`
for bills paid outside Payvy). Map keys and a named AP account are
validated against the company's bank connections and mirrored accounts.
Like the bank account mapping on payments, `ap_account_id` is books
configuration passed to adapters at post time and omitted from the stored
request hash so existing posted bills keep replaying cleanly when the AP
account is configured or changed (changing `ap_account_id` after a bill
posts is therefore not detected as a changed bill).

`ledger.disconnect` (Admin, person-only, confirmed) retires the active
(or `needs_auth`) connection, stops queued posting jobs, and revokes OAuth
credentials best-effort *after* the disconnect commits (with no database
lock held) while keeping prior links and audit events intact.

OAuth 2.0 ledgers (QuickBooks Online, Xero) use a staged person-only Admin
flow: `ledger.authorize` issues a 10-minute single-use state (plus `S256`
PKCE where supported), `ledger.complete_authorization` consumes the state
before outbound HTTP (`pending` → `exchanging`, then `ready` or `failed`)
and discovers accessible companies/tenants without activating anything,
`ledger.authorization` inspects the staged entities, and `ledger.activate`
(confirmed, explicit `replacing_connection_id`) activates the chosen entity.
Re-authorizing the same `(provider, environment, entity)` rotates credentials
in place so links stand and paused jobs resume; a different environment
(sandbox vs. production) or entity is always treated as a different set of
books. Background maintenance (`ledger.maintain`, run every 60s by
`ledger_oauth_worker`) and manual `ledger.renew` renew expiring access
tokens on `ledger_oauth_tokens` under a per-connection Postgres advisory
lock in a standalone short transaction (bounded by a 30-second HTTP
timeout), preserving or atomically committing rotated refresh tokens without
contending on `ledger_connections` row locks. If Payvy crashes after a
rotating-token provider issues a new refresh token but before Payvy commits
it to Postgres, the next refresh is rejected as `invalid_grant`, which moves
the connection to `needs_auth`, pauses queued jobs, and requires an Admin to
reconnect in place (all links remain intact).

`ledger.settings` exposes `capabilities` for the connected provider and
`available_providers` on the server so the UI and callers adapt without
branching on provider names. Every provider is dispatched through
`payvy_ledger::Provider`.

### QuickBooks Online

To enable QuickBooks Online on a server, set `PAYVY_SECRETS_KEY` along with:

- `PAYVY_QBO_CLIENT_ID` and `PAYVY_QBO_CLIENT_SECRET` (server-only Intuit app credentials; never returned by any command)
- `PAYVY_QBO_REDIRECT_URI` (registered in the Intuit Developer portal, pointing to `/settings/ledger`)
- `PAYVY_QBO_ENVIRONMENT` (`sandbox` or `production`, default `sandbox`)

Once an Admin completes the OAuth flow in **Settings → Ledger**, `ledger.sync`
reads `CompanyInfo`, `Preferences` (home currency, closing date, and
department terminology), and paginated `Account`, `Vendor`, `Class`, and
`Department` lists from QuickBooks Online (`minorversion=75`) into
`ledger_records`, where `ledger.vendor_matches`, `ledger.link_vendor`, and
`ledger.configure` work identically to VisiBooks.

Posting to QuickBooks Online records:

- **Bills** (`POST /bill`), **Payments** (`POST /billpayment`, `PayType: "Check"` for Bank accounts or `"CreditCard"` for Credit Card accounts), **Vendor credits** (`POST /vendorcredit` linked via a `$0` `BillPayment`), **PDF attachments** (`POST /upload` as `Attachable`, tracked in `ledger_files`), **Bank references** (sparse `BillPayment` update with `SyncToken` retry), and **Voids** (voiding `BillPayment`s via `operation=update&include=void` before deleting the `Bill` via `operation=delete`).
- Every mutating call sends a deterministic `requestid` derived from Payvy's external key and body hash, and every create queries QBO for an existing `[payvy:...]` record first (and again after any timeout/5xx unclear answer) so crashes or retries never create duplicate bills, payments, credits, or attachments.
- Bill/payment/credit currency must match the books' home currency, and dates on or before QBO's synced closing date are refused locally before any write call.

### Xero

To enable Xero on a server, set `PAYVY_SECRETS_KEY` along with:

- `PAYVY_XERO_CLIENT_ID` and `PAYVY_XERO_CLIENT_SECRET` (server-only Xero app credentials; never returned by any command)
- `PAYVY_XERO_REDIRECT_URI` (registered in the Xero Developer portal, pointing to `/settings/ledger`)

Xero uses OAuth 2.0 with `S256` PKCE and multi-tenant discovery (`GET /connections` + `GET /Organisation`), so an Admin with access to multiple Xero organisations picks which organisation to connect in **Settings → Ledger**. Xero rotates refresh tokens on every refresh, committed atomically under `ledger_oauth_tokens`'s per-connection advisory lock.

- `ledger.sync` reads `Organisation` (`BaseCurrency`, `PeriodLockDate`, and `EndOfYearLockDate` → synthetic locked period `xero_lock_date`), `Accounts` (bank, payment-enabled clearing/credit-card accounts, expense, and direct costs), paginated `Contacts` (`IsSupplier==true&includeArchived=true`), and `TrackingCategories` (`includeArchived=true`).
- Posting records `ACCPAY` bills (`POST /Invoices`), `Payments` (`PUT /Payments`), native attachments (`PUT /Invoices/{id}/Attachments/{name}?IncludeOnline=false`, tracked in `ledger_files`), `ACCPAYCREDIT` vendor credits + allocations (`POST /CreditNotes` + `PUT /CreditNotes/{id}/Allocations`), and voids/deletes (unlinking allocations and deleting payments before voiding the bill).
- Every mutating call sends a deterministic `Idempotency-Key` UUID header and performs a lookup-before-create (and unclear-answer recovery lookup). Because Xero's API restricts `Reference` to `ACCREC`/`ACCRECCREDIT` on invoices and credit notes, Payvy embeds its `[payvy:...]` marker in the first line's `Description` on `ACCPAY` bills and `ACCPAYCREDIT` credit notes (matching both that marker and the natural key `Contact + InvoiceNumber/CreditNoteNumber + Date + Total`) and in `Reference` on `Payments`. Books currency equality and lock dates are refused locally before any write.

> **Do not edit or remove Payvy's `[payvy:...]` marker:** On QuickBooks Online (`PrivateNote`) and Xero (first line's `Description` on `ACCPAY` bills and `ACCPAYCREDIT` credit notes; `Reference` on `Payments`), Payvy embeds `[payvy:bill:<uuid>]` / `[payvy:payment:<uuid>]` / `[payvy:bill-credit:...]` so lookup-before-create can recover from unclear answers and crashes indefinitely. Removing that marker from a record defeats marker-based lookup (and total-mismatch conflict detection) once the provider's native idempotency window (`requestid` / `Idempotency-Key`, roughly 24 hours) has expired. Duplicate invoice / `DocNumber` collisions are surfaced directly in **Waiting on you** (`inbox.get` → `ledger_notices`) so a person can reconcile them without hunting through error logs.

### Open HTTP Ledger (`open_http`)

Any custom accounting system or self-hosted bridge (Sage, Odoo, ERPNext, NetSuite, Beancount, etc.) can connect without compiling Rust by implementing the versioned [Open Accounting HTTP Protocol (`v1`)](open-accounting-protocol.md). An Admin connects it via **Settings → Ledger** or `ledger.connect` with `provider: "open_http"`, an HTTPS origin, an entity ID, and a bearer API key (sealed with `PAYVY_SECRETS_KEY`). On `ledger.sync`, Payvy probes `GET /v1/capabilities` to record the entity name, home currency, and optional feature flags (`ap_account`, `credit_adjustments`, `attachments`, `document_link`, `bank_reference`, `void_bill`, `void_payment`, `max_segments_per_line`) on the connection, then reads cursor-paginated accounts, periods, vendors, and segments. All origin SSRF checks, HTTPS-only enforcement, no-redirect rules, timeouts, response size caps, and redacted error mappings are shared with `visibooks`.

## The catalog and vendor links (`ledger.sync`, `ledger.link_vendor`)

Every post is checked against Payvy's copy of the books before anything is
sent, so a closed month or a wrong account is caught as a named refusal on
the bill. `ledger.sync` (Routine; an agent may run it) reads the books into
`ledger_records`: accounts (type, active, required segment types),
periods (and a closed span before the books' start date), vendors
(archived, default expense account, and their id in another system) and
segments. For every provider (VisiBooks, QuickBooks Online, Xero, and Open HTTP), `ledger.sync` also updates the connection's `entity_name` and `currency` from the remote books' reported home currency when a valid 3-letter ISO 4217 code is published. Nothing is sent to the ledger. A row that leaves the books is
marked inactive, never deleted. Settings → Ledger runs it after connecting
and on **Sync now**. Note that `ledger.sync` holds no row locks on `ledger_connections`, but the outbound catalog fetch runs inside the command's database transaction (keeping one pooled Postgres connection open for the duration of the fetch), and scheduled sync's failure cooldowns are per process (so running multiple replicas with `PAYVY_LEDGER_SYNC_INTERVAL_SECS` set lets each replica sync independently).

The checks it feeds, in `payvy-ledger`: a bill line's account must be in
the catalog, active, and an expense account; it must carry a segment of
each type the account requires while the books enforce segmentation; a
segment must be active and take postings; the bill date must not fall in a
closed or locked period or before the books start. A line with no account
takes the vendor's default expense account from the books, then the
company's default.

A bill posts only for a **linked** vendor (`vendor_unlinked` otherwise).
`ledger.vendor_matches` suggests each vendor's ledger vendor: the same id
in another system, matched by source and id together (VisiBooks writes
Acme Ops' vendor 9 as `acme_vendor_9` with source `acme`; an id with no
source never matches), else a unique same name. A person links it
(`ledger.link_vendor`, person-only Admin); the ledger vendor must be
synced, not archived and not linked to another vendor. Once one of the
vendor's bills is posted the link can't change or be removed: its
payments must post to the same ledger vendor as the bill.

## When things post (`post_when`)

Hooks never call the ledger. They queue a job in the same transaction
as the fact that caused it, and the ledger worker posts afterwards in
its own transaction — a slow or failing ledger can stall or roll back
nothing but itself.

- **approval**: when a bill's last approval lands and it reaches its pay
  step, a `post_bill` job is queued.
- **payment**: when the bank reports a payment sent, `post_bill` then
  `post_payment` jobs are queued; the bill carries the **payment date**
  as its issue date. A bill already posted just replays to its stored id.
- **A bill paid outside Payvy** (`bill.mark_paid`) queues the same two:
  the payment leg is keyed by the bill and drawn on the ledger account
  the bank map names for its method. Unmapped, it fails on its link
  where a person can see it.
- After a bill posts, its **document link** is set to its page in the
  app. When the bank reference is learned — including arriving with no
  status change — it is sent once and recorded on the payment's link;
  polls that change nothing send nothing.

## Failure, retry, and doing it by hand

Every post first decides (purely, in `payvy-ledger`) whether the ledger
already has exactly this body: a replay returns the stored id, a changed
body under the same key is a conflict, and a changed bill voids and
reposts. A failure is written on the bill's ledger link (status, code,
detail — the per-item sync log on the bill page) and on the job, which
retries with backoff (attempts² minutes, capped at an hour). A claimed
job carries a two-minute lease: if the worker dies mid-post the job is
reclaimed when the lease expires, which the post's idempotency key
makes safe. After eight failed attempts the job is `dead` — it stops
retrying, its last error stays on the job and on the bill's link, and a
person retries by hand. A bill whose approval-mode post is queued
before its pay step (still approving, or held) defers without spending
an attempt and posts when it gets there. Only a hold defers: a bill
still being approved or waiting on a signal ends its job, and the
approval or signal that finishes the workflow queues a fresh one (a
rejected or voided bill's job ends too — there is nothing to post).
A failure that says nothing about the job — the ledger unreachable, a
call timed out — never counts toward the eight: an outage of any
length retries with the same capped backoff and posts when the ledger
returns, where a refusal (closed period, unmapped account) goes dead
at eight for a person to sort out. An authentication refusal (`needs_auth`)
marks the connection `needs_auth` (emitting `ledger.auth_lost`) and pauses
queued jobs without spending retry attempts, only when the active connection
still carries the exact `(connection_id, token_sealed)` snapshot the failing
job ran against — so a stale failure from an old connection or rotated key
never pauses a freshly connected or rotated ledger. Reconnecting with fresh
credentials restores the connection and resumes paused jobs automatically. No row lock is held across a ledger
call, including the document-link follow-up after a post. The manual
commands remain the by-hand path and run at once: `ledger.post_bill`,
`ledger.post_payment`, `ledger.void`.

## Vendor credit adjustments

Once a paid bill has a posted bill link, each applied memo and its amount goes
on a single non-cash adjustment against that bill. A bill posted at approval
gets this adjustment when its payment is recorded. A $100 invoice with $20 in
credits closes with an $80 payment and a $20 adjustment. If another $7 was
withheld in dispute, the payment is $73 and $7 remains open. Closing a dispute
as `credited` or `written_off` still leaves that dispute balance for the
bookkeeper to settle.

The `post_credit_adjustment` job uses a separate ledger link and a key containing
the bill ID and its `bill.paid` event ID. An identical retry returns the stored
receipt. A ledger void reverses the bill's posted adjustment. A bank return
(including a grouped payment), NACHA return or reversed card charge queues a
reversal for that settlement. In the local books the worker reverses its posted
payment and credit adjustment, leaving the invoice open at its original date.
Repayment posts the applications then in force under a fresh key, even on the
same day. A memo removed before repayment stays available for another bill.

The remote adapter records `not_supported` on the adjustment link and one
`ledger.credit_adjustment_not_supported` event in bill history. The job
finishes on that attempt. Replaying the bill on that connection keeps the
refusal and queues no adjustment. Replacing the connection gives the new books
their own link and posting attempt. Bill and payment postings keep their own
receipts.

## Not done

- The remote ledger needs an entity-scoped operation to reduce the open AP on
  an existing posted bill without moving cash. It must accept the bill's ledger
  ID, the effective date and applied memo lines with source IDs, numbers and
  positive integer cents. It must atomically record the adjustment and a receipt
  for its external key, return the same ID on identical retries, refuse a
  changed body under that key, and reverse the adjustment on a payment return or bill void. Until then, settle the credit in the remote books manually.


See [ledger-self-hosted-setup.md](ledger-self-hosted-setup.md) for step-by-step Intuit Developer (QBO) and Xero Developer app setup, redirect URIs, scopes, scheduled catalog sync (`PAYVY_LEDGER_SYNC_INTERVAL_SECS`), and a minimal reference bridge for `open_http`.

## Currency

A bill posts only into books in its own currency. Payvy holds no exchange rates and converts nothing, so a bill or payment whose currency differs from the connection's currency is refused (`currency`) instead of posting at a made-up rate; FX gain or loss arrives with multi-currency payments. See [bill-currencies.md](bill-currencies.md).
