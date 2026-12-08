# Hosted plans and entitlements

Hosted Payvy sells two flat plans per company. The plan decides two things, and the core
enforces both on the server for the browser, the API, MCP and the workers:

| Entitlement | Gates | Bring your own agent (`byoa`) | Payvy reads for you (`managed`) |
| --- | --- | --- | --- |
| `reader` | Every paid model call: `document.extract` (direct, retried or a split part), the background reader, and the reads behind *Create N bills* | off | on |
| `payments` | Every new payment through the bank: `bill.release` with a paying bank, `bill.auto_pay`, and `payments::submit` | on | on |
| `sso` | Configuring and activating OpenID Connect single sign-on (`sso.configure`, `sso.activate`, turning `sso.require` on) | optional | optional |

On `byoa` the company's own agent reads instead and submits its reading with
`document.submit_reading`, which Payvy checks like its own (docs/extraction.md). That makes no
model call, so the `reader` entitlement doesn't gate it.

A company can also read with **its own model key** (Settings → Agents → Reading invoices,
`reader_key.set`, Admin): a key from Anthropic, OpenAI, Google Gemini, xAI Grok or Meta Muse
(the last four through their OpenAI-compatible APIs, each at an address fixed in the server).
`reader_key.models` lists the models the key can use, from the provider (free), with a hint on
which to pick. Before saving, Payvy checks the model is on that list and has it read a one-page
sample invoice (about a cent on the key), so a model that can't read PDFs through that API is
refused at once. The key is sealed with `PAYVY_SECRETS_KEY` and never shown again. With one, `document.extract`
and the background reader use that key, the provider bills the company, and the `reader`
entitlement isn't needed (`org.get` reports `reader: true, own_reader_key: true`). The background
reader reads only what arrives after the key was set, so a key never reads a backlog on the
company's bill; earlier invoices are read from Documents. The key only ever goes to the provider's
own address. `reader_key.remove` forgets it, and reading follows the plan again.

Self-hosted Payvy has no plans: nothing is checked and everything is on.

## Mode

`PAYVY_HOSTED=true` turns enforcement on. It needs `PAYVY_OPERATOR_KEY` (startup fails
without it), because only the operator can grant a plan. The mode is set explicitly and never
inferred from which secrets are present.

In hosted mode a company with no stored entitlement is **provisional**: reader off, payments
off, sso off. `org.get` returns the company's `plan` (`hosted`, `provisional`, `reader`, `payments`, `sso`) so
the app can say so up front; the server still checks on every command.

## Setting a plan

Only the operator command `entitlement.set` (`/operator/commands/entitlement.set`, or
`payvy org entitle --org … --reader … --payments … --sso … --version …`) changes a plan:

- The `version` must be higher than the stored one. The management app uses its own ordering
  (for example the Stripe event's time), so a late or reordered call can't undo a newer one.
- The same version with the same values is a replay: `changed: false`, no event.
- A version no higher than the stored one, with different values, is refused (409).
- Every change appends `entitlement.set` with the old and new values, by `operator`.
- `entitlement.get` (or `payvy org entitlement --org …`) shows what is stored and in force.

An outage of the management app changes nothing: only an explicit `entitlement.set` revokes.

## What a lapse never stops

- Signing in (including existing SSO connections), reading, exporting, and the audit history.
- `sso.disable`: turning SSO off is never blocked. If a company had *Require single sign-on* on when `sso` is removed, `entitlement.set` automatically turns `required` off (and records `sso.required_changed`) so a billing lapse can never lock a company out.
- `payment.refresh`, bank webhooks and the payment checker, so settlements and ACH returns
  still land.
- Resending an attempt that is already `submitting`, with its own idempotency key.
- `bill.release` with `pay_elsewhere: true`, then `bill.mark_paid`.
- Ledger posting.
- Bring-your-own-agent work: upload, download, review, and `bill.create`.

When the reader is switched on (`reader_since`), the background reader reads only documents
received from then on. Documents left unread under a plan without it, the backlog, are read
only when someone asks (`document.extract`), so an upgrade never reads a backlog at Payvy's cost
unasked. Staying on keeps the time; switching off clears it.

The plan is read inside each command's own transaction, so a confirmation token issued before a
lapse is refused when it is committed after it. The payment worker skips a company without
`payments`; its bills stay `ready_to_pay` and are never sent to a person for it. The background
reader skips a company without `reader`.

## Signing up

The management app's signup page calls the operator command `org.create` with
`send_sign_in_link: true`. The core creates the company and its first Admin, then emails one
sign-in link that opens in the new company. Opening it is what proves the address; the Rails app
never signs anyone in. The link is sent only when the company is created, never on a replay
(the result's `sign_in_link` is `sent`, `not_sent`, `not_configured` or `failed`). `sent` means
queued, not delivered. On anything but `sent` the company still exists: the signup page tells the
person to ask for a link on the sign-in page, and never creates the company again.

`org.create` accepts an optional IANA `time_zone`, such as `Pacific/Auckland`. It defaults to UTC.
The CLI accepts the same setting through `payvy org create --time-zone`.

That first mail is a welcome, not the ordinary sign-in mail (`emails.rs`): subject
`Welcome to Payvy: {company} is ready`, the same link with the same rules (once, 15 minutes, the
per-address limit), then what to do first: send a bill, connect the bank that pays, add the
people who approve. A link asked for on the sign-in page is always the ordinary mail. Both go out
as plain text with an HTML alternative: inline styles, no images, no tracking, nothing fetched.

The core's words describe the product only. What the operator wants a new company to know, such
as trial or plan terms, goes in `org.create`'s optional `welcome_note`:

```json
{ "input": { "idempotency_key": "signup-8f2c", "name": "Acme Rentals",
             "admin_email": "dana@example.com", "admin_name": "Dana",
             "send_sign_in_link": true,
             "welcome_note": "Your 14-day trial has started, no card needed." } }
```

- Plain text, at most 500 characters after trimming. Longer, or with control characters other
  than line breaks, is refused before anything is created: 422, `invalid_input`.
- It is its own paragraph after the steps in both parts, escaped in the HTML part and never
  made into a link by Payvy. (A mail client may still make a URL typed in it clickable.) Absent
  or blank, there is no paragraph.
- It is used once, in the welcome mail, and not stored. It isn't part of the idempotency check:
  a replay with a different note is still a replay, and sends nothing.

Anyone can sign up with someone else's address. They get no access, but the owner of the address
gets mail and an extra company in their chooser. The signup app rate-limits signups, and hides or
removes companies whose link was never opened.

A person whose address belongs to several companies gets one link. Opening it lists only those
companies, and they pick one; the company menu switches between them later. Each choice and
switch checks membership at that moment, and a session belongs to one company.

## Billing (Settings > Billing)

Plans are paid through Stripe, which the private management app owns: prices, Checkout, the
customer portal, webhooks and the plan policy. The core keeps no Stripe state. It asks the
management app, server to server, with `PAYVY_BILLING_URL` and `PAYVY_BILLING_KEY`:

- `billing.get` shows the subscription as the management app last saw it, the company's trial
  (`trial: {ends_at, running}`, or null when it was given none), the plans it offers (name,
  price with its terms, description) and the plan in force.
- `billing.checkout {plan: byoa|managed}` returns a Checkout link. A company that already
  subscribes gets the portal instead, never a second subscription.
- `billing.portal` returns the portal link, to change plan or card, see invoices or cancel.

Prices and terms (trial length, the past-due grace and the date payments stop) live only in the
management app; the open-source app shows what `billing.get` returns and states none of its
own. The trial is the management app's too: it starts one when a company signs up, with no
card, by setting the entitlement, and ends it the same way. `trial.running` is true while the
trial is what the company runs on: it hasn't ended and no subscription has taken over. Settings >
Billing says "Trial until {date}" while it runs and "Your trial ended on {date}" once it is over
with no plan. An older management app that sends no `trial` is shown as having none. The core passes on only the known fields of the management app's answer, so nothing else
it sends (a link, a Stripe id) reaches the page or an agent. If the management app can't be
reached, `billing.get` still answers, with `available: false` and the plan in force. The app
shows Settings > Billing only when `me.plan.billing` is true (hosted, with both settings).

`billing.get` is a shared read, open to agents too: it carries no links. The other two are
person-only and need Admin. The company id comes from the session and the
email from the person asking; the return URL is `PAYVY_PUBLIC_URL/settings/billing`, or
`PAYVY_PUBLIC_URL/start` (the first-run checklist) when `billing.checkout` is called with
`return_to: start`. It is one of those two pages, never a path from the caller. A link that
isn't https is refused before it reaches the browser. Opening a
link appends `billing.checkout_opened` or `billing.portal_opened`, without the link, which is a
bearer URL for the company's billing. Nothing here changes what a company may do: the plan
changes only when Stripe confirms and the management app calls `entitlement.set`. Preview asks
nothing. Self-hosted Payvy, or a hosted install without the two settings, answers
`not_configured`; a refusal or an outage of the management app is `billing_error` (502).

## The first-run checklist (`/start`)

A company with setup left lands on a checklist instead of Waiting on you: send the first bill,
connect the bank that pays, invite the people who approve and, on hosted Payvy with billing,
choose a plan (the same plan cards as Settings > Billing, for people who may run
`billing.checkout`). Self-hosted installs get the first three steps and no trial line. Each
step is ticked from what exists, read with the ordinary commands (`document.list`, `bill.list`,
`bank.get`, `person.list`, `billing.get`): nothing records that the page was seen. The plan step
is done when a subscription is live, or when payments are on by something other than the trial
(a plan the operator granted). `/` goes there only on arrival (not when a link inside the app
is followed), only for someone who can do one of the open steps, and only until every step is
done or the person skips it, which is remembered in that browser alone. The menu keeps it until
every step is done. A company whose payments are off and whose trial isn't running goes to
Settings > Billing instead, as before.

During the trial the reader is off. Where the app would ask Payvy to read a document, it shows
"Included in {plan} ({price})" from the offers instead of a button the server would refuse.

## Turning hosted mode on (rollout)

Before setting `PAYVY_HOSTED=true` on an install with companies already in use, give each of
them an explicit entitlement, or the first deploy turns their reader and payments off:

```bash
payvy org list
payvy org entitle --org <id> --reader true --payments true --version 1
```
