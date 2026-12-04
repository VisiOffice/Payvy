# Outgoing webhooks

Another system (the one that sends a company's purchase orders, an accounting
tool, an internal dashboard) can be told when something happens in Payvy,
instead of polling. A company's Admin registers an address in
Settings › Webhooks; agents can't — sending a company's activity somewhere
is a person's decision.

## A nudge, not the truth

A webhook says **which events happened**, never what they contain:

```json
{
  "delivery_id": "…uuid…",
  "endpoint_id": "…uuid…",
  "sent_at": "2027-01-05T14:03:22Z",
  "after_id": 18230,
  "through_id": 18244,
  "more": false,
  "events": [
    { "id": 18231, "kind": "bill.paid", "entity_id": "…uuid…", "created_at": "…" }
  ]
}
```

Each event is listed with its id, kind, entity id and time only — no payload,
no actor. The event log is the truth and has the permissions; a webhook can
be lost, repeated or arrive out of order, and none of that may matter. A
mis-typed address leaks only ids and kinds.

**The receiver's loop:** on any delivery, read `event.list` with
`after_id` = your own cursor (not the delivery's), apply what you find, and
advance your cursor to `next_after_id`. Ignore event ids you have already
seen — after a failure, the next delivery covers the same events again plus
anything newer. Nothing is ever skipped on Payvy's side: an endpoint's
cursor (`delivered_through_id`) advances only when a delivery is
acknowledged with a 2xx.

A test delivery (`webhook.test`, the Send test button) has an empty `events`,
equal `after_id` and `through_id`, and `"test": true`.

## The signature

Every delivery is signed the way Mercury signs its webhooks to Payvy, so any
verifier written for one works for the other:

```
Payvy-Signature: t=<unix seconds>,v1=<hex>
```

where `v1` is the hex of HMAC-SHA256 with the endpoint's secret over the
text `"{t}.{raw body}"`. During a secret rotation's 24-hour overlap, two
`v1=` values are sent (new and previous); either verifies.

Worked example (also a unit test in `webhook_delivery.rs`): with secret
`whsec_example_secret_for_docs`, `t=1767225600` and the body
`{"delivery_id":"00000000-0000-0000-0000-000000000001","events":[]}`, the
header is

```
t=1767225600,v1=c2a15aba7de62270da46f47f009819c63bc150d7ab093b1d0b31f2a86bdbb0ec
```

Verify in a few lines, in whatever language the receiver is written in:

```python
import hashlib, hmac
def ok(secret, header, body):
    t, v1 = header.split(",", 1)
    want = hmac.new(secret.encode(), f"{t[2:]}.{body}".encode(), hashlib.sha256).hexdigest()
    return hmac.compare_digest(v1, f"v1={want}")
```

The secret is shown once when the endpoint is created (and once when it is
rotated), sealed at rest with `PAYVY_SECRETS_KEY`, and never appears in a
list, an event, a delivery record or a log.

## Retries and the failing state

At most 500 events go in one delivery; when more are waiting, `more` is
true and the next follows as soon as this one is acknowledged. Events are
held back a few seconds (the event feed's margin) so a delivery never runs
ahead of commits still in flight.

On failure the retry backs off: 1 minute, 5 minutes, 30 minutes, 2 hours,
6 hours, then every 6 hours. After 24 hours of consecutive failures the
endpoint is marked **failing** and attempts stop until an Admin resumes
it — from the same cursor, so nothing was lost. One attempt is in flight
per endpoint; a delivery left `sending` by a crash is retried (a repeated
nudge is harmless by design). Redirects are not followed, and no response
body is ever stored or logged — the history keeps the status code or a
fixed failure word (`timeout`, `connect`, `tls`, `refused_address`,
`status`).

## Where it may send

`https` only (debug builds also accept `http://127.0.0.1` and
`http://localhost`, for tests), no credentials in the URL, at most 2,000
characters, at most 10 live endpoints per company. The host is resolved
and **every** address it resolves to is checked — no private, loopback,
link-local (including cloud metadata), or unspecified addresses — at
registration and again at every delivery, and the connection is made to
the address that was checked, so a DNS change can't redirect it inward.
An endpoint may subscribe to exact kinds (`bill.paid`) or prefixes
(`bill.*`); an empty list means every kind.

Polling stays: reading `event.list` on a schedule with your own cursor
remains the backstop, exactly as it is for the PO payment-status reads.
A webhook is the prompt to go and read, never a replacement for the read.
