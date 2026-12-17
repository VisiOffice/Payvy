# Paying bills through your bank

Payvy never holds or moves money. When a person releases a bill, Payvy asks **your** bank to pay
it, then watches the bank until the payment has gone. Mercury and Airwallex pay through their
APIs; Ramp, Brex and Wise fit the same shape (`payvy-pay`).

## Providers

Each bank connection is one provider (`commands/provider.rs`): `Provider` is built from the
`bank_connections` row, and `Provider::can` is the one table of what Payvy does through it.

| Capability | Commands | Mercury | Airwallex | Rho | Ramp (setup) | NACHA |
|---|---|---|---|---|---|---|
| Read accounts | `bank.accounts` | | ✓ | ✓ | | |
| Read transactions | `bank.transactions` | | ✓ | ✓ | | |
| List payees | `bank.recipients`, `vendor.propose_payee` | ✓ | ✓ | | ✓ | |
| Create payees | `vendor.create_recipient` (`bank.recipient_form` for Airwallex) | ✓ | ✓ | | | |
| Invite payees | `vendor.invite_payee`, `vendor.refresh_payee_invite` | ✓ | | | | |
| Pay | `bill.release`, `bill.release_together`, `bill.auto_pay` | ✓ | ✓ | | | |
| Payment status | `payment.refresh`, `payment.recheck`, the payment checker | ✓ | ✓ | | | |
| Webhooks | registered on `bank.connect` | ✓ | | | | |
| Cards | `vendor.link_card`, `vendor.issue_card`, `card.*` | ✓ | ✓ | | | |
| Replace token | `bank.replace_token` | ✓ | ✓ | | | |
| Export files | `nacha.*` | | | | | ✓ |

`bank.accounts` and `bank.transactions` answer from a paying bank when one can read (Airwallex;
the default first), otherwise from a read-only connection beside them (Rho).

A command asks the connection for the capability it needs (`provider::require`). A bank without
it gets the same error from that one place: "<what> is not supported by <bank>.", followed by
what to do instead where there is something (pay elsewhere, export a NACHA batch, add NACHA bank
details). Setting up payees answers `invalid`, everything else `conflict`. Rho is read-only
(`Provider::read_only`): it sits beside the paying banks and never replaces one.

### Several paying banks (#242)

A company may connect several paying banks at once, say Mercury for domestic ACH and Airwallex
beside it (`bank_connections.is_default`, `vendors.preferred_connection_id`, migration 0086).

- **Connecting adds.** A new paying connection (Mercury, Airwallex, NACHA, Ramp) is added beside
  the live ones; the first becomes the **default** (`bank.set_default`, person-only Admin, changes
  it). Only connecting the *same* account again (same provider, environment and account) replaces
  its connection, with today's rules: refused towards `bank.replace_token` unless `replace: true`,
  and only that connection's payees and cards stop applying. A Ramp grant replaces the live Ramp
  connection. Rho stays one read-only connection per provider.
- **A command that needs a capability** names a connection (`connection_id`) or gets the default
  when it can, else the oldest that can (`bank::pick`); with none that can, the default's own
  "not supported by <bank>" refusal, exactly as with one bank. A row that belongs to a connection
  (a payee proposal, an invitation, held portal details, a card) is checked against *its*
  connection still being live, never against "the" live one.
- **Payees are per bank.** A vendor has at most one accepted payee per connection
  (`vendor_payees_one_active_per_connection`); accepting one supersedes only that bank's payee.
  The two-person rule and the change email apply per payee, as before.
- **Which bank pays.** Each vendor may have a **preferred bank** (`vendor.set_preferred_bank`,
  person-only, Payment releaser: it steers where money goes, like accepting a payee). A release
  pays through the preferred bank when the vendor has an accepted payee there, else the default
  when it has one there, else any paying bank that has one. The preview shows it (`pays_through`)
  and every bank the vendor can be paid through (`bank_choices`); `connection_id` overrides it,
  and the payment records its connection. **Auto-pay never switches banks**: it uses the
  preferred bank, then the default, and when the vendor's only payee is elsewhere the bill waits
  for a person with that reason (`Facts::auto_pay_bank`).
- **Disconnecting** a bank (`bank.disconnect { connection_id }`) stops new payments through it
  and only its own payees and cards; vendors that preferred it go back to the default. Payments
  already sent are still followed through their own connection. When the default is
  disconnected and exactly one paying bank is left, that one becomes the default; with several
  left, there is no default until a person chooses one (auto-pay then uses only preferred banks).

Where a command does something different per bank, it matches on `Provider` naming every variant,
never `_`. Adding a bank is therefore: a variant in `Provider` with its name,
its row in `can`, a `bank_connections.provider` value in a migration, and its client calls in
`payvy-pay`; the compiler then lists every match that has to answer for it (connect, payees,
pay, status), and nothing else changes.

## NACHA batch ACH file export (any US commercial bank)

Companies that pay bills by uploading NACHA `.ach` files to their commercial bank portal (Chase,
Bank of America, Wells Fargo, Citi, First Citizens, regional banks) can connect a NACHA originator
instead of Mercury:

1. Set a dedicated `PAYVY_NACHA_KEY` on the server (`openssl rand -hex 32`, distinct from
   `PAYVY_SECRETS_KEY`). Without it, connecting NACHA or storing NACHA recipients returns
   `not_configured`.
2. An Admin connects the originator in **Settings → Bank → NACHA file export** (or via
   `bank.connect` with `provider: "nacha"`), supplying the receiving bank name, 9-digit
   Destination routing number, Immediate Origin ID, company name, default SEC code (`CCD` or
   `PPD`), entry description, and optional bank-specific settings (separate ODFI routing, separate
   Company ID, `crlf`/`lf` line endings, Type `05` addenda, or balanced offset debit account).
3. On a vendor's **Payment** tab, a person with the Payment releaser or Admin role adds ACH bank
   details (`nacha.recipient_create`, person-only, confirmed). Account numbers are strictly
   validated (never stripped), encrypted via `BankVault` under `PAYVY_NACHA_KEY`, stored in an
   immutable `nacha_recipients` row (a Postgres trigger rejects `UPDATE` and `DELETE`), and
   proposed as the vendor's payee (`Checking ••4821` / `Savings ••4821`) for two-person
   acceptance. Raw account numbers never appear in results, events, errors, or logs.
4. Select 1 to 500 approved bills and export a batch (`nacha.batch_create`, person-only, confirmed).
   Preview runs the same shared release checks as `bill.release` / `bill.release_together`,
   computes each bill's payable amount after disputes, and flags any vendor receiving its first
   payment to those bank details or whose payee was accepted within the last 7 days — without
   writing a batch or consuming a daily File ID Modifier (`A`–`Z`, `0`–`9`, max 36 per day).
   Commit generates a 94-character-per-record NACHA `.ach` file (blocked to multiples of 10),
   seals the file under `PAYVY_NACHA_KEY`, creates one `payments` row per bill in `exported`
   status, and releases the bills.
5. Download the `.ach` file via `nacha.batch_download` (person-only, routine), which verifies the
   file's SHA-256 hash, increments `download_count`, records `nacha.batch_downloaded`, and issues
   a single-use 60-second ticket. Redeem the ticket with `POST /api/nacha-batches/download`
   (`{"ticket": "..."}` in the JSON body, never in the URL, with session cookie + `x-payvy-client`
   or person API key; re-checks `actor_roles` for `Permission::Pay` and writes zero business
   events).
6. Upload the `.ach` file to your commercial bank portal. Once it settles, confirm settlement with
   `nacha.batch_mark_paid` (refused if `download_count == 0`). Remaining `exported` payments move
   to `sent`, bills are marked `paid`, and remittance advice is queued for opted-in vendors.
7. If the bank rejects or returns an individual entry — either before settlement (`exported`) or
   after (`sent`) — record it with `nacha.payment_return`, which marks only that payment
   `returned` and reopens only that bill. To cancel an entire batch while all entries are still
   `exported`, use `nacha.batch_cancel`; if the file was downloaded at least once, commit requires
   `confirmed_not_uploaded: true` to prevent double payment.
8. Batch status (`exported`, `paid`, `partially_returned`, `all_returned`, `cancelled`) is always
   derived from the member payments and cancellation state, never stored as a separate column.
   Exported batches still unsettled more than 5 days past their `effective_date` appear in
   **Waiting on you** (`inbox.get`). Fourteen days after a batch closes (settled, cancelled, or
   all entries returned), the background worker clears `file_sealed` while keeping the SHA-256
   hash, totals, and audit history forever.

Single-bill `bill.release` without `pay_elsewhere: true`, `bill.release_together`, and automatic
payments (`bill.auto_pay`) never run on a NACHA connection. NACHA payments are never polled by the
payment worker, `payment.refresh`, `payment.recheck`, or Mercury webhooks — neither while
`exported` nor after marked `sent`. Download, mark paid, return, and cancel remain available even
if a hosted plan lapses (only creating a new batch requires an active payments plan).

## Setup

1. Set `PAYVY_SECRETS_KEY` on the server (`openssl rand -hex 32`). Bank tokens are sealed with it
   (XChaCha20-Poly1305, bound to the organization and connection), so the database alone can't
   pay anyone. Without the key, bank commands say banks aren't set up. **Losing the key means
   reconnecting every bank**, so keep it with your other secrets.
2. In Mercury, create an API token (Settings → API tokens) and pick how payments are sent:

   | Mode | Mercury token | What happens on release |
   |---|---|---|
   | `request` (default) | Custom token: read **accounts**, **transactions** and **recipients**, plus **RequestSendMoney** (and webhooks if offered). See the scopes below. | The payment waits in Mercury until a Mercury admin approves it. The approver can't be the person who made the token. No IP allowlist needed. |
   | `direct` | Read & Write token | Mercury sends it at once. Mercury requires the server's IP address on the token's allowlist. |

   Request mode gives a second sign-off in the bank itself; direct mode is for teams that want
   Payvy's approval workflow to be the only one.

   What Payvy calls in Mercury, so a Custom token can be scoped to it (Mercury names its scopes on
   the token screen; scopes marked with an asterisk are writes and need an IP allowlist, except
   RequestSendMoney):

   | Payvy | Mercury endpoints | Needed |
   |---|---|---|
   | Read accounts | `GET /accounts` | Always: connecting reads them first, and fails with "You must have a token with access to this endpoint" without it |
   | Read transactions | `GET /account/{id}/transactions`, `/transaction/{id}`, `/transactions` | Always: whether a payment went, and marking the bill paid |
   | Request payments | `POST /account/{id}/request-send-money`, `GET /request-send-money/{id}` | Request mode (RequestSendMoney) |
   | Read recipients | `GET /recipients`, `/recipient/{id}` | Linking vendors to Mercury payees |
   | Read cards | `GET /cards` | Cards on file: linking a card a vendor keeps and charges ([cards.md](cards.md)) |
   | Webhooks | `POST /webhooks` | Optional: without it the payment worker checks every five minutes |
   | Create recipients | `POST /recipients` | Optional: `vendor.create_recipient` (needs an allowlist) |
   | Invite recipients | `POST /recipients/invites` | Optional: `vendor.invite_payee` (needs an allowlist) |

   Mercury can't change a Custom token's scopes after it's made: make a new token — and swap it in
   with `bank.replace_token` (Settings → Bank → Replace token…), which reseals the new token on the
   same connection, so accepted payees and cards on file keep applying. The new token must reach the
   same account the connection pays from; a different account is connected with `bank.connect`
   and is added beside the others (see "Several paying banks"). Connecting again for the same
   account is refused towards `bank.replace_token` unless `replace: true` says a clean start is
   really wanted (the result counts that connection's payees and cards that stop applying; other
   banks' are untouched). With several connections of one bank, `bank.replace_token` takes
   `connection_id`. Mercury also lowers
   a token's permissions to what it has used in the last 45 days and deletes one unused for 45 days.

   For direct mode, set `PAYVY_OUTBOUND_IP` to the public address this server calls Mercury from
   (several are separated by commas). Settings → Bank then shows it with a Copy button, on the
   connect form and on a connected direct-mode bank, and `bank.get` returns it as `outbound_ips`.
   The server doesn't work the address out itself: behind NAT or a proxy it can't see it. Unset,
   the form says the address isn't known.
3. A person connects it:
   ```
   bank.connect { "provider": "mercury", "token": "secret-token:…", "mode": "request" }
   ```
   Payvy checks the token by listing your accounts. With more than one active account it asks
   which one bills are paid from (`account_id`). Use `"environment": "sandbox"` with a Mercury
   sandbox token to try it out.

## Who gets paid

Payvy doesn't store bank account numbers. Each vendor is linked to a **recipient you already set
up in Mercury**, and Payvy keeps only that recipient's id, the method, and what people see: the
last four digits, or the check's city. With several paying banks a vendor has one accepted payee
per bank: `vendor.propose_payee` and `bank.recipients` take `connection_id` (default: the default
bank), and `vendor.get` groups payees by bank (`banks`) with the vendor's preferred bank.

```
bank.recipients     { "search": "king" }
vendor.propose_payee { "vendor_id": "…", "recipient_id": "…", "method": "ach" }
vendor.accept_payee  { "proposal_id": "…" }
```

Anyone, agents included, can propose a payee. **Only a person can accept one, and not the person
the proposal came from when someone else in the company can accept it.** The rule covers every way
a payee gets proposed: picking a recipient from the bank (`vendor.propose_payee`), typing bank
details (`vendor.create_recipient`), and vendor invitations (`vendor.invite_payee`, where the
origin is the person who sent the invitation rather than the worker that noticed its completion).
Whether another person can accept is checked from current roles at acceptance time. When nobody
else in the company holds the Payment releaser or Admin role, the proposer may accept their own
proposal after confirming the details with the vendor by phone; the acceptance and event record
`sole_approver: true`. A proposal from an agent can be accepted by any person with the role, and
declining is open to anyone who can decline (including the proposer). The event log records the
payee it replaced. Changing where a vendor is paid is the classic AP fraud, so it always gets a
second pair of eyes whenever one exists. **The one exception** is bank details a vendor contact
enters in the vendor portal: unless the company turns on `require_payee_approval`, they are accepted
at once by that contact (`auto_accepted: true`), the vendor is always emailed, and the company sees
the change in Waiting on you. See "Payment details" in `docs/vendor-portal.md`. Methods: `ach`, `check`, `domestic_wire`,
`real_time_payment`.

## Inviting a vendor to supply payment details

On the vendor page, choose **Invite payment details…**, enter the email and method,
review the invitation, then send it. Mercury sends the email and collects the
banking details. Payvy never stores the onboarding link or the vendor's account
or routing numbers. The connected token needs permission to create and read
recipient invites and read recipients; payment-request permission alone is not
sufficient for this flow.

The API uses the same commands as the page:

```
vendor.invite_payee { "vendor_id": "…", "email": "vendor@example.com", "method": "ach" }
```

This is a **person-only, confirmed** command: preview sends nothing, and commit
uses the preview's single-use token. Supported methods are `ach`, `check`,
`domestic_wire`, and `real_time_payment`. It invites a new recipient; it does not
change an existing Mercury recipient's details or ask for tax documents.

Payvy checks open invitations with Mercury every five minutes, as the agent
`bank`, through the same command the vendor page's **Check now** button and
any agent can run:

```
vendor.refresh_payee_invite { "invite_id": "…" }
vendor.accept_payee         { "proposal_id": "…" }
```

The checker skips invitations whose delivery is uncertain and ones on a
disconnected or replaced bank connection; both need a person. An invitation
belongs to its own connection: with several paying banks, `vendor.invite_payee`
takes `connection_id` (default: the default bank when it invites, else a
Mercury one). When Mercury reports completion and the recipient is
active with the requested method, refresh creates one payee proposal. Review
and accept it in **Waiting on you** before it can be used to pay. (An invitation a vendor contact
started in the vendor portal is accepted at once as that contact, unless the company requires a
person to accept portal bank details; see `docs/vendor-portal.md`.) Refresh previews
roll back the proposal; repeated or concurrent refreshes cannot create another.
Expired and declined invitations can be replaced with a new invitation. A bank
connection change requires a new invitation on that connection.

Mercury does not document an idempotency key for sending invitations. Before the
POST, Payvy commits an `unknown` attempt and consumes its confirmation. If the
process stops, the response is lost, or the final database write fails, the
attempt stays visible and blocks another invite for that vendor and connection.
It is **never automatically resent**. A definite bank refusal is recorded as
`failed` and permits another attempt after fixing the cause.

For uncertain delivery, find the invitation in Mercury and enter its ID on the
vendor page, or run:

```
vendor.refresh_payee_invite { "invite_id": "…", "mercury_invite_id": "…" }
```

Only a person may recover an invitation this way. Recovery checks the email and requested method and never sends another email.
If no invitation can be found, leave the uncertain attempt for investigation;
you can still set up a recipient in Mercury and use the existing
`vendor.propose_payee` → `vendor.accept_payee` flow. Payvy does not infer that an
invitation was never sent from a missing response.

Mercury's [invite endpoint](https://docs.mercury.com/reference/createrecipientinvite)
and [invite status endpoint](https://docs.mercury.com/reference/getrecipientinvite)
define this flow (checked 2026-11-10). Tests use a local fake bank, never a live
account. A debug server can point **only sandbox** connections at an HTTP
loopback fake with `PAYVY_MERCURY_SANDBOX_URL` (Rho with `PAYVY_RHO_SANDBOX_URL`, Airwallex with `PAYVY_AIRWALLEX_SANDBOX_URL`);
a release build refuses to start with any of them set.

A vendor contact can also ask for the invitation themselves in the vendor
portal: Mercury emails that contact, and the proposal's origin is the vendor
contact. See [Payment details](vendor-portal.md#payment-details).

## Entering a vendor's bank details

When a vendor has already sent their details, a person can enter them on the
vendor page (**Enter bank details…**) or run:

```
vendor.create_recipient { "vendor_id": "…", "method": "ach", "email": "ar@vendor.com",
  "routing_number": "121000248", "account_number": "…", "account_type": "business_checking",
  "address": { "address1": "1 Main St", "city": "Mesa", "region": "AZ", "postal_code": "85201" } }
```

It is **person-only and confirmed**. Payvy checks the routing number's check
digit and the account number's shape first; the preview shows only the last
four and sends nothing. On commit, Payvy creates the recipient in Mercury
(`POST /recipients`, with the legal address Mercury requires; a check needs only
the mailing address) and proposes it as the vendor's payee. A person still
accepts it in Waiting on you, ideally after confirming the details with the
vendor by phone. The numbers go to Mercury and are never stored, logged, or put
in a result or event; Mercury errors are passed on with any long numbers
replaced by `[number]`.

Mercury has no idempotency key for creating recipients, so Payvy never retries
one. If the answer is unclear, look in Mercury's recipients before entering the
details again; if it's there, propose it with `vendor.propose_payee`. The token
needs permission to create recipients. Prefer invitations where you can: they
keep the numbers out of Payvy entirely.

On an Airwallex connection the same command takes Airwallex's own fields; see
[Entering bank details for Airwallex](#entering-bank-details-for-airwallex).

## Paying

`bill.release` previews the payment (bank, account, recipient, last four, method, amount) and
commits with the confirm token. With several paying banks the preview names the bank that pays
(`pays_through`: the vendor's preferred bank, else the default, else any bank holding its accepted
payee) and the others it could go through (`bank_choices`); `connection_id` chooses another, and
the payment records its connection. Once a bank is connected, a bill can't be released without an
accepted payee at the chosen bank, unless the release says `"pay_elsewhere": true` (then `bill.mark_paid` records it
when it's paid some other way).

The payment checker asks the bank about every open payment each minute (`payment.refresh` runs
the same check on demand; `payment.list` shows them):

| Bank says | Payment | Bill |
|---|---|---|
| Waiting for approval in Mercury | `awaiting_bank_approval` | released |
| Approved / in progress | `pending` | released |
| Sent | `sent` | **paid**, with the bank's transaction id as the reference |
| Failed, cancelled, rejected | `failed` / `cancelled` / `rejected` | back to waiting for release, with the reason |
| ACH returned (watched for 14 days after sending) | `returned` | reopened, waiting for release |

The money is the truth, not the request. A transaction made from a request decides whatever the
request says, and Payvy checks each listed transaction's `requestId` itself. A request the bank
closed (cancelled, rejected) with no transaction under it is believed only after the account is
searched for the one transaction carrying this payment's note ("Payvy bill …"), recipient and
exact amount: the bank can close a request while the money goes out as a transaction that
doesn't name it. One match is the payment; several is unclear and changes nothing.

A payment recorded as failed, cancelled or rejected is final for the checker: Payvy does not ask
about it again. If that record is wrong (the bank changed its answer, or an earlier lookup was
refused), a person runs `payment.recheck { "payment_id": "…" }`, also on the bill's Activity tab
as "Check again with the bank". It asks the bank once. Sent marks the payment sent and an open
bill paid; still in progress makes the payment live again, so the bill can't be released a second
time; the same answer, a refused lookup, a payment the bank never created, or another live
payment for the bill changes nothing and says why. Agents can't run it.

### Updates as they happen

With `PAYVY_WEBHOOK_URL` set (where Mercury can reach this server, e.g.
`https://dev.payvy.com`), connecting a production Mercury account registers a
webhook for `transaction.created` and `transaction.updated` at
`{PAYVY_WEBHOOK_URL}/webhooks/mercury/{org}/{connection}`. Mercury returns the
signing secret only then; Payvy seals it like the token. Replacing or
disconnecting the connection deletes the webhook.

Each delivery must carry a valid `Mercury-Signature` (HMAC-SHA256 over
`{t}.{raw body}`, signed within 5 minutes), or it's refused. A valid one is only
a nudge: Payvy runs `payment.refresh` for the payments it may concern (the one
with that transaction, and any still waiting for theirs), asking Mercury itself.
So a duplicate or out-of-order event changes nothing, and a missed one is caught
by the checker, which keeps polling every minute.

The token needs permission to create webhooks. Without it, or without
`PAYVY_WEBHOOK_URL`, or in Mercury's sandbox (no webhooks there), connecting
still works and the result says updates are checked every minute. Settings >
Bank shows which.

While a payment is open, the bill can't be marked paid by hand, rejected or voided. Cancel it in
the bank first.

### Paying automatically

When a bill reaches a workflow `pay` step set to `auto` (status `ready_to_pay`), the payment
worker pays it within a minute: `bill.auto_pay`, run as the agent `workflow`, releases the bill
and sends the payment exactly as a release would (same plan, same idempotency key rule), with
the event `bill.auto_released`. The authority is the workflow a person accepted, so any key may
run `bill.auto_pay` to pay a ready bill now; it pays nothing a person hasn't set to pay
automatically. It needs:

- a live paying bank that can pay (with Rho only, or no bank, the bill waits to be paid elsewhere
  and marked paid, as before), and
- an accepted payee for the vendor at the vendor's preferred bank, else at the default bank
  (without one the bill waits; nothing is sent). Auto-pay never switches to another bank on its
  own: when the vendor's only accepted payee is at some other bank, the pay step waits for a
  person (`awaiting_release`) with that reason, and the person chooses the bank on release.

In `request` mode the payment still waits for a Mercury admin's approval.

A bill over the auto-pay limit (below) waits for a person instead.

A payment that fails, is cancelled or rejected, or comes back as an ACH return sets the bill's
`release_by_person`: from then on its automatic pay step waits for a person to release it
(`awaiting_release`, shown in Waiting on you). Auto-pay never retries a bill. This matters for
recurring identical bills, which Mercury's 24-hour duplicate rule refuses (below).

### The auto-pay limit

A workflow saying "pay automatically" is never enough on its own for a large bill. Every company has
an **auto-pay limit**: a bill above it waits for a person to release it (`awaiting_release`, in
Waiting on you, with the reason, e.g. "Over the $5,000.00 auto-pay limit"), whatever its workflow
says. It is a safety net against a bad extraction or a fraudulent invoice. Nothing fails: the bill
just needs a person, exactly like a manual pay step. A bill exactly at the limit still pays
automatically.

```
auto_pay.limits      {}
auto_pay.lower_limit { "limit_cents": 250000 }
auto_pay.raise_limit { "limit_cents": 1000000, "reason": "monthly rent" }   # preview, then commit
auto_pay.lower_limit { "vendor_id": "…", "limit_cents": 50000 }
auto_pay.raise_limit { "vendor_id": "…", "limit_cents": 2000000 }           # above the company's
auto_pay.lower_limit { "vendor_id": "…", "limit_cents": null }              # back to the company's
```

- **Defaults.** Every company, new or existing, starts at **$5,000.00**
  (`workflow::DEFAULT_AUTO_PAY_LIMIT_CENTS`) until a person sets its own. Companies that already
  had automatic workflows get the same ceiling when they upgrade: a bill above it waits for a
  release instead of paying, which delays a payment but never makes a wrong one. Look at Waiting on
  you after upgrading if you pay larger recurring bills automatically, and raise the limit if that
  was intended.
- **There is no "no limit".** The highest limit is $1,000,000,000.00; $0.00 means nothing pays
  automatically.
- **Vendor limits** are optional overrides, higher or lower than the company's, with the same
  range. The limit in force for a bill is the vendor's own if it has one, else the company's. So
  changing the company's limit never changes a vendor that has its own (Settings says so, and the
  vendor page shows which limit it uses and its value). The reason on a held bill names which
  applied: "Over this vendor's $20,000.00 auto-pay limit" or "Over the company's $5,000.00
  auto-pay limit".
- **Only a person changes a limit**, and each change is an event (`auto_pay.limit_lowered`,
  `auto_pay.limit_raised`, with the old and new limits, who, and the bills it moved). Lowering
  is immediate. Anything that raises the limit in force is confirmed like a release
  (`auto_pay.raise_limit`): raising the company's (its preview counts only vendors without their
  own), setting or raising a vendor's above what applies to it now (including above the company's
  for a vendor that had none), and removing a vendor's own when the company's is higher. Removing
  one when the company's is lower or equal is routine (`auto_pay.lower_limit`). The preview lists
  the bills that would start paying automatically and commits only with its token. Vendor changes
  take the same lock as company changes.
- **Where it is enforced.** The limit is part of where a bill stands (`workflow::evaluate`), so an
  over-limit bill is never `ready_to_pay` and the payment worker never picks it. `bill.auto_pay`
  re-evaluates the bill, and the payment is checked against the limit in force once more as it is
  created and sent (`payments::submit`), under a lock that limit changes also take: a limit
  lowered while the worker is mid-way through a batch applies to every bill not yet sent, and a
  change made while one payment is in flight waits for it.
- **Resends are not new payments.** An automatic payment whose first answer was unclear
  (`submitting`) is resent with the same idempotency key even if the limit was lowered meanwhile.
  It was decided under the limit then in force, and the bank may already have it; refusing to ask
  again would only leave its state unknown. A person's release is never capped by the limit.

## Paying several bills as one payment

A person releasing several bills of one vendor can pay them as **one
bank payment** for the sum of their payable amounts
(`bill.release_together`, person-only, confirmed tier; the bulk release
dialog offers it per vendor, with Separate payments as the other
choice). One approval at a bank that holds payments, no repeat-amount
refusals, and one deposit the vendor can match.

**The model** (`payment_groups`, migration 0054): every bill keeps its
own `payments` row, exactly as for a single payment — the live-payment
index, `bill.get`, lists, the ledger hook and remittance choices read
members unchanged. What is new is that several rows can share one
instruction to the bank: the group carries the connection, payee,
vendor, total, method, **one idempotency key**, and the bank's request
and transaction ids. A group goes through **one bank**: it is chosen once
for the group (the person's `connection_id`, else the vendor's preferred
bank, else the default, else any bank holding the vendor's payee), every
bill must be payable there, and a bill that would go elsewhere is refused
by name rather than split into a second payment (a group is one vendor,
so in practice its bills always share a bank). A member row's status never differs from its
group's (`payments::submit_group` / `apply_group` update them in one
transaction), a member's `amount_cents` is its bill's payable amount,
and the members sum to the group's total. A member's own key is derived
from the group's and is never sent. A payment with no `group_id`
behaves exactly as before.

**The command** is all or nothing: 2 to 50 distinct bills, all of one
vendor, one accepted payee on the connected paying bank, the hosted
`payments` entitlement required once. Each bill runs the same checks
`bill.release` runs, through the same code (`check_pay_step`,
`check_release_duties`, `bank_target` in `commands/bills.rs`), plus the
grouping refusals: a card on file, an outside-payment declaration
paired or ambiguous, or a live payment — those bills are released one
at a time, as today. `pay_elsewhere` does not exist here. Bills are
locked in sorted id order under the outside-payment advisory lock, so
two overlapping calls cannot deadlock; the loser sees the winner's live
payment and refuses. Preview returns one payment (the total) and the
bills in it, and sends nothing; the confirm token is bound to the exact
set of bills — the input is canonicalized (sorted) in `commands::run`,
so the same ids in a different order are the same input and a different
set is not. Each bill is released as `bill.release` records it, with its
`bill.released` payment block showing the group's total and a
`together_with` list; one `payment.group_created` is emitted.

**The bank's answers** work on the group: `payment.refresh`, the
payment checker, the Mercury webhook nudge and `payment.recheck` (from
any member) ask the bank once per group and apply the answer to the
group and all members together. Sent marks every bill paid with the
bank's transaction id (each `bill.paid` and ledger post is per bill,
for its own amount); failed, cancelled or rejected sends every bill
back to waiting for release; returned reopens every bill. A closed
request with no transaction is searched for by the group's note
("Payvy payment group …"), the recipient and the **total**, exactly as
the single-payment search works by a bill's note and amount.
`payment.list` shows a grouped payment once, for its total, with its
bills. While a group is live, whatever is refused for a bill with a
live payment is refused for its members; a bill cannot be taken out of
a group.

**Remittance**: one email for the group, not one per bill — the total,
the date, and each invoice number with its amount (and "of $X invoiced"
where a dispute made a bill's payable smaller). The release-time
`send_remittance` choice is kept on the group and honoured when it
settles; the usual rules hold (a person's address only, queued when the
bank says sent, rechecked before claiming, never at release or
preview).

**Automatic payments never group.** `bill.auto_pay` is unchanged and
still sends one payment per bill.

## Never paying twice

Every attempt has an idempotency key (`payvy-{bill}-{attempt}`) that Mercury honours. If the bank
doesn't answer clearly (a timeout, a 5xx), the payment stays `submitting` and the checker sends it
again **with the same key**: Mercury returns the payment it already made instead of making a
second. A definite refusal fails the attempt; the next release is a new attempt with a new key.

Mercury also refuses a payment that matches one to the same recipient, amount and method in the
last 24 hours. Payvy shows that as a failed payment with Mercury's reason.

A group's key follows the same rule, one level up:
`payvy-together-{set-hash}-{attempt}`, where the set hash names the
sorted bill ids and the attempt is the first bill's payment count + 1.
A resend of a `submitting` group reads the stored key back, so it is
always the same; a new attempt after a failure counts the failed member
rows and gets a new key. Two equal invoices paid together are one
payment for double, which the repeat-amount refusal never sees.

## Rho: read-only visibility

Rho's API (v1) only reads: accounts and transactions. So a Rho connection
coexists with the paying banks — it never replaces one, holds no payees, and
cannot pay. It answers "what's in the bank, and what moved":

1. In Rho, create an API Access Token (Settings → API → Access Tokens) with
   `accounts:read` and `transactions:read` only. It's shown once.
2. A person connects it: `bank.connect { "provider": "rho", "token": "rhobat_…" }`
   (`"environment": "sandbox"` against Rho's sandbox, which takes any token).
   Payvy seals the token like Mercury's. With several Rho accounts, the result
   names the display account it picked (the first, unless `account_id` chose one).
3. Anyone with a key can then call `bank.accounts` (balances, in cents) and
   `bank.transactions` (signed cents — negative is money out — with
   counterparty, status and posted time; filter by account, dates, search,
   limit). Amounts come from Rho as integer minor units, unchanged.
4. `bill.release` with only Rho connected behaves as with no paying bank:
   Payvy won't send the payment — pay it another way, then `bill.mark_paid`.
   `bank.disconnect` with `"provider": "rho"` removes just Rho; without it,
   `connection_id` names the paying bank to remove (the only one, when there
   is one).

Rho tokens expire after 45 days unused (a year at most). When one lapses,
reads fail with a clear "Rho refused this token" and a person reconnects.
Stored transaction sync and matching bank transactions to bills are not
built yet — reads are live from Rho each time.

## Airwallex

Airwallex pays bills from the company's own USD wallet by ACH, Fedwire, FedNow or paper check.
Payvy never holds the money; it creates a transfer through Airwallex's API and watches it.

### Connecting

1. In Airwallex: Settings → Developer → API keys → create a restricted key with
   **Balances: Read**, **Financial Transactions: Read**, **Beneficiaries: Read** and
   **Transfers: Write**. **Beneficiaries: Write** is optional: it lets a person enter a vendor's
   bank details in Payvy (below). For cards on file (Issuing), also enable
   **Issuing → Cardholders: Read / Write**, **Cards: Read / Write**, and
   **Authorizations & Transactions: Read** (**PAN Tokens** and **Digital Wallet Tokens** are not
   needed). If
   you give the key an IP allowlist, add the address Settings → Bank shows (`PAYVY_OUTBOUND_IP`).
2. A person connects it (`bank.connect` is person-only):
   `bank.connect { "provider": "airwallex", "client_id": "…", "api_key": "…",
   "environment": "production" | "sandbox", "account_id": "…" }`. `account_id` is only for a key
   that reaches several accounts: Payvy acts as that account (`x-login-as`). Airwallex is added
   beside any other paying bank (Mercury stays as it was); connecting the same Airwallex account
   again needs `replace: true`.
3. Payvy logs in and reads the balances (refused with the list of scopes if that fails), then
   probes financial transactions and beneficiaries and records what the key can do on the
   connection (`airwallex_connections`). Creating a transfer can't be probed without making one,
   so it is `unknown` until Airwallex first answers a transfer; once Airwallex refuses one for
   permissions it is `refused`, and every release says to replace the key with one that has
   Transfers Write. Creating beneficiaries (Beneficiaries Write) is recorded the same way, from
   the first beneficiary form, validation or creation. `bank.get` shows the abilities and the
   approval mode.
4. The client ID and key are sealed together under `PAYVY_SECRETS_KEY`, bound to the org and
   connection, like Mercury's token. They never appear in a result, event, error or log; Payvy
   keeps Airwallex's 30-minute bearer token in memory only, one login per connection.
5. `bank.replace_token { "client_id": "…", "api_key": "…" }` swaps the key on the same
   connection (with several Airwallex connections, name it with `connection_id`): payees stay, the read abilities are probed again, and transfers and creating
   beneficiaries go back to `unknown`.

`PAYVY_AIRWALLEX_SANDBOX_URL` points sandbox connections at a local fake (debug builds only, an
`http://127.0.0.1` address; a release build refuses to start with it set), as
`PAYVY_MERCURY_SANDBOX_URL` does for Mercury.

### Who gets paid: beneficiaries

A payee is a beneficiary saved in Airwallex. The rail belongs to the beneficiary
(`local_clearing_system`), not to the transfer, so paying by a rail means choosing a
beneficiary that has it:

| Payvy method | Airwallex rail |
|---|---|
| `ach` | ACH (or next-day ACH) |
| `domestic_wire` | Fedwire |
| `fednow` | FedNow |
| `check` | Paper check |
| `real_time_payment` | refused: Airwallex sends FedNow, not RTP |

`fednow` is its own method (the Federal Reserve's rail), never a relabelled RTP. Mercury refuses
it; Airwallex refuses `real_time_payment`. FedNow sends at most $500,000 a payment.

`bank.recipients` lists the beneficiaries with a display (`USD ACH ••6789`) and a fingerprint,
never an account number; only USD beneficiaries can be paid. `vendor.propose_payee` takes a
beneficiary id and a method the beneficiary has, and records the beneficiary's fingerprint (its
country, currency, rail, routing and account, not its name) on the proposal
(`vendor_payees.destination_fingerprint`). `vendor.accept_payee` reads the beneficiary again and
refuses if it changed since the proposal. Beneficiaries are added in Airwallex, or created from
bank details a person types (below); Airwallex has no invitation.

### Entering bank details for Airwallex

The fields a beneficiary needs differ by bank country, currency, rail and whether the payee is a
company or a person, so Payvy asks Airwallex instead of keeping a form per country:

```
bank.recipient_form { "method": "ach", "entity_type": "company" }
```

answers with Airwallex's form schema (`POST /beneficiary_form_schemas/generate`): each field's
`path`, label, whether it is required, its validation pattern and any options. Fields Payvy sets
itself from the scenario (entity type, bank country, currency, rail, transfer method, address
country, beneficiary type) and fields Airwallex marks disabled (it sends their default, e.g.
routing type `aba`) are not shown. The web form on the vendor page (**Enter bank details…**) is
built from this answer. Phase 1 offers US bank accounts in USD with a US address, by ACH, Fedwire
(`domestic_wire`), FedNow and paper check; another country is a new scenario, not new form code.

Payvy keeps each form in memory for 30 days per connection and scenario (Airwallex recommends
refreshing cached schemas monthly, and says schemas can differ by account). It is Airwallex's
description of a form, neither company data nor secret, so there is no table: a restart costs one
call per form. The month is measured on Payvy's clock (`Cx::now`).

Then a person (person-only, confirmed) sends the values keyed by path:

```
vendor.create_recipient { "vendor_id": "…", "method": "ach", "entity_type": "company",
  "fields": { "beneficiary.bank_details.account_name": "Acme Supply LLC",
              "beneficiary.bank_details.account_routing_value1": "…",
              "beneficiary.bank_details.account_number": "…",
              "beneficiary.address.street_address": "1 Main Street", "beneficiary.address.city": "Mesa",
              "beneficiary.address.state": "US-AZ", "beneficiary.address.postcode": "85201" } }
```

- Payvy first checks the values against the form: every missing required field, unknown path and
  attempt to set a field Payvy sets is named in one answer.
- The **preview** asks Airwallex to validate the beneficiary (`POST /beneficiaries/validate`),
  which lists every field error at once (by the form's labels) and creates nothing. It shows the
  destination as `USD ACH ••4321`.
- The **commit** creates the beneficiary (`POST /beneficiaries/create`) and proposes it as the
  vendor's payee with its fingerprint, exactly as `vendor.propose_payee` does. A person accepts it
  as usual (`vendor.accept_payee` reads the beneficiary again).
- The numbers go straight to Airwallex and are never stored, logged, or put in a result, event or
  error: Payvy keeps the beneficiary id, the last four and the fingerprint, and every Airwallex
  error passes through `redact_numbers`.
- **Never retried.** Airwallex documents no idempotency key for creating beneficiaries. An unclear
  answer (timeout, 5xx) tells the person to look for the beneficiary in Airwallex first, and to
  propose it with `vendor.propose_payee` if it is there, instead of entering the details again.
- **Beneficiaries Write** can't be probed without creating one, so like Transfers Write it is
  `unknown` until Airwallex first answers a form, validation or creation. A permission refusal is
  recorded as `refused` (in its own transaction, so it stands although the command fails), and
  from then on Payvy asks for a key with Beneficiaries Write before sending anything again;
  `bank.replace_token` sets it back to `unknown`.

### Paying

Release, release-together and auto-pay use the same durable payment rows as Mercury:

- At **preview**, Payvy re-reads the beneficiary: missing, or a fingerprint that differs from the
  one accepted, refuses the release until a person proposes and accepts the payee again. It then
  asks Airwallex to validate the transfer (creating nothing) and shows the fee.
- At **commit**, it re-reads the beneficiary again and creates the transfer with the payment's
  attempt key as `request_id`, from USD to USD, to the beneficiary.
- Before **every** create, Payvy first looks the `request_id` up in Airwallex (its last 30 days)
  and adopts what it finds instead of posting. The key is deterministic and Airwallex refuses a
  repeated `request_id` for only 7 days, so without the lookup a lost database write followed by
  a later release could send the same key after Airwallex forgot it, and pay twice. A lookup
  that fails sends nothing.
- An unclear answer (timeout, 5xx, 429) leaves the payment `submitting`. The next check finds the
  transfer under the same `request_id` (or Airwallex answers `request_id_duplicate`), and Payvy
  adopts it **only** when its beneficiary, amount and currencies match (the wallet is the
  login). Anything else is left `submitting` for a person, under Waiting on you.
- A day after the first attempt Payvy never creates the transfer again: it only looks it up by
  `request_id`, and Waiting on you says "Check Airwallex for this payment" until it turns up.

### Statuses

| Airwallex | Payvy |
|---|---|
| `IN_APPROVAL` | `awaiting_bank_approval` (the approval mode becomes "on") |
| `APPROVAL_REJECTED`, `APPROVAL_BLOCKED` | `rejected`: the bill waits for release again |
| `APPROVAL_RECALLED`, `CANCELLED` | `cancelled` |
| `SCHEDULED`, `PROCESSING`, `SENT` | `pending` |
| `OVERDUE` | `pending`, plus "Airwallex can't fund this payment" under Waiting on you |
| `PAID` | `sent`: the bill is paid |
| `FAILED` | `failed`; after `PAID`, `returned` and the bill opens again (watched 14 days) |
| anything else | nothing changes; the status is shown on the connection in `bank.get` |

The approval mode (`on`, `off`, `unknown`) is what the latest created transfer showed: a
transfer that starts `IN_APPROVAL` means the company's Airwallex sends API transfers through its
approval rules.

### Updates as they happen: webhooks

A scoped API key can't register its own webhook, so a person sets one up in Airwallex:
Settings → Bank shows this connection's address, `/webhooks/airwallex/{connection}`, with a
Copy button. In Airwallex (Developer → Webhooks) the person adds that address, chooses the
events `payout.transfer.*` (and `issuing.card_transaction.*` if using Airwallex cards on file),
and pastes the endpoint secret it shows into the field beside it
(`bank.airwallex_webhook_secret`, person-only). The secret is sealed like the API key and
never appears in a result, event, error or log; `bank.get` shows only whether one is set and
when the last verified event arrived (`airwallex.webhook_status`), so a broken setup can be
seen.

Each delivery must pass `payvy_pay::airwallex::verify_webhook`: `x-signature` is the hex
HMAC-SHA256 of `x-timestamp` followed by the raw body, keyed with that secret, compared in
constant time, and a timestamp more than 5 minutes old is refused. A bad signature, an old
timestamp and an unknown connection all get the same refusal, and nothing changes. A verified
event's `id` is stored once (`airwallex_webhook_events`), so repeats are accepted and ignored,
and out-of-order deliveries are harmless.

Like Mercury's, a webhook is only a nudge: for a `payout.transfer.*` event Payvy runs the
same `payment.refresh` the checker runs, as the agent `bank`, for the payment whose
`transaction_id` (or `request_id`) matches — it asks Airwallex where the transfer stands and
never takes a state from the event body. For an `issuing.card_transaction.*` event Payvy runs
`card.sync` for that card as agent `bank`, asking Airwallex's `card_transactions` endpoint
directly and never taking amounts from the event body. An event for a transfer or card Payvy
doesn't know is accepted and ignored. Polling stays and remains correct without webhooks: the
payment checker still asks every minute (and syncs cards every five minutes), and webhooks for
connections made through Airwallex's sign-in come with that work, not this.

Not yet: paying several currencies, beneficiaries outside the US, and FedNow's per-state restrictions.

## Vendors that charge a card on file

A vendor that keeps one of the company's cards charges it itself, so
releasing its bills sends no payment; Payvy reads the card's charges and marks
a bill paid when one plainly pays it. See [cards.md](cards.md).

## Not yet

- Paying bills in other currencies (#216), and Wise for international payments. Bills already carry their currency; no provider pays a non-USD bill yet — see [bill-currencies.md](bill-currencies.md).
- Ramp and Brex.
- Paying through Rho (its current API doesn't offer it to us), and stored
  Rho transaction sync for reconciliation matching.

A disputed bill pays its payable amount (the invoiced amount less what a dispute withholds), never the invoiced amount. See `docs/disputes.md`.

## Automatic funding of a card on file

When a bill resolves to a Mercury or Airwallex card with per-bill funding, an automatic pay step can authorize the vendor’s card charge. The workflow must put the bill at `ready_to_pay`. The same auto-pay limit, outside-payment, customer-funding and dispute checks apply under the payment lock. A bill payable by override, a revised bill or an ambiguous card waits for a person. A refused automatic instruction sends the bill back for a person to release. A lost response is checked against the bank before another decision. Hosted companies need the payments entitlement to fund a bill. Lowering the limit after an invoice charge or cancellation continues after a lapse. [Card limits and reconciliation](cards.md)
