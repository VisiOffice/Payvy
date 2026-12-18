# Open Accounting HTTP Protocol (`v1`)

Payvy records approved bills, sent payments, vendor credit adjustments, attachments, and voids into any accounting system that implements this HTTPS JSON protocol (`provider: "open_http"`). Payvy never asks a ledger to move money: Payvy initiates payments through the company's bank and records the accounting entries in the company's books.

VisiBooks is the reference implementation (`provider: "visibooks"` keeps its existing `/api/v1/books/*` paths and `X-Books-Entity-Id` header); any custom ERP, in-house ledger, or self-hosted bridge (Sage, Odoo, ERPNext, NetSuite, Beancount, Ledger/hledger, etc.) can implement `v1` in any language without compiling Rust.

---

## 1. Transport, Security, and Limits

Payvy enforces these rules on every outbound call:

- **HTTPS only:** Production servers require an `https://` origin with no embedded credentials, no path, no query string, and no fragment (e.g. `https://ledger-bridge.example.com`). Plain `http://` is permitted only for loopback hosts (`127.0.0.1`, `::1`, `localhost`) in development/debug builds.
- **SSRF protection & DNS pinning:** Private, link-local (including cloud metadata), unspecified, multicast, CGNAT, and NAT64-mapped private addresses are refused both on literal IPs and on DNS resolution. Before each adapter build (and at connect time), Payvy resolves the hostname once, fails closed if DNS lookup fails or if **any** returned address is refused, pins the checked `SocketAddr` into the HTTP client (`.resolve(host, addr)`), and disables HTTP proxies (`.no_proxy()`), so DNS rebinding cannot redirect credentials or bill payloads inward.
- **No redirects:** HTTP `3xx` responses are never followed and are treated as `needs_auth`.
- **Timeouts:** Every single request has a 10-second connect timeout and a 30-second request timeout; a full catalog sync (`GET /v1/capabilities` plus all four catalog lists) has a 2-minute overall deadline.
- **Response & catalog size caps:**
  - `64 KiB` (`65,536` bytes) for capability probes, writes (`PUT`/`POST`), follow-ups, and attachment receipts.
  - `128 KiB` (`131,072` bytes) per catalog page.
  - At most `100` rows per catalog page (servers returning more rows than the requested `limit` are refused), at most `200` pages per list, and at most `20,000` total rows per list.
  - Oversized, slow-drip, or unreadable responses fail as `timeout` so the caller can retry with the same idempotency key.
- **Headers sent on every request:**
  - `Authorization: Bearer <token>` — sealed on the Payvy server with `PAYVY_SECRETS_KEY`, installed as a sensitive header, and never logged, printed, or returned by any command.
  - `X-Ledger-Entity-Id: <entity>` — identifies which company/book/entity inside the remote accounting system this connection targets.
  - `Accept: application/json`
- **Identifiers:**
  - Entity IDs and record IDs (accounts, periods, vendors, segments, bills, payments, credit adjustments, attachments) are non-empty safe strings of 1 to 128 ASCII characters matching `[A-Za-z0-9._:-]` (never `.` or `..`).
  - JSON responses may return record `id` values as either strings (`"bill_81"`) or positive integers (`81`, normalized to `"81"`).
  - External keys are Payvy-generated deterministic strings of 1 to 200 characters matching `[A-Za-z0-9:_-]` (e.g. `payvy:bill:<uuid>`, `payvy:payment:<uuid>`, `payvy:bill-credit:<bill_uuid>:<settlement>`).
- **Amounts and currency:**
  - Monetary amounts are transmitted as exact integer minor units (`amount_minor`, e.g. `33001` for `$330.01` USD or `1000` for `¥1000` JPY) alongside exact decimal strings (`amount`, e.g. `"330.01"` or `"1000"`). Binary floating-point values are never used.
  - Payvy enforces same-currency posting: bill, payment, and credit currency must match the connection's home currency. No FX conversion is performed.

---

## 2. Error Envelope

Any non-2xx response should return a JSON object with a stable machine-readable error code:

```json
{
  "error": {
    "code": "PERIOD_CLOSED",
    "message": "Optional diagnostic note for server operators"
  }
}
```

Payvy maps `(HTTP status, error.code)` to fixed, safe Payvy messages and **never** copies `error.message` or raw response bodies into bill history, events, or command responses:

| HTTP Status / `error.code` | Payvy `Code` | Meaning / Retry Behavior |
|---|---|---|
| `401`, `403`, or `NEEDS_AUTH`, `UNAUTHORIZED` | `needs_auth` | Pauses queued jobs and marks the connection as needing fresh credentials until an Admin reconnects. |
| `429`, `503`, or `BUSY`, `CONCURRENCY`, `RATE_LIMITED` | `concurrency` | Retried automatically up to 3 times inline, then retried with backoff. |
| `PERIOD_CLOSED` | `period_closed` | Posting date falls in a closed or locked period. |
| `UNKNOWN_ACCOUNT` | `unknown_account` | Referenced account does not exist or is inactive. |
| `VENDOR_UNLINKED` | `vendor_unlinked` | Referenced vendor does not exist or is archived. |
| `CURRENCY` | `currency` | Bill/payment currency does not match the books' currency. |
| `DUPLICATE_INVOICE` | `duplicate_invoice` | Vendor invoice number already exists for that vendor; surfaced in **Waiting on you**. |
| `MISSING_FIELD`, `VALIDATION_ERROR` | `missing_field` | Required coding or payload field missing/invalid. |
| `501`, or `NOT_SUPPORTED`, `UNSUPPORTED` | `not_supported` | Optional capability not supported by this bridge. |
| `CONFLICT`, `BODY_MISMATCH`, or other `4xx` | `conflict` | Same `external_key` reused with a different body, record already voided, or record state conflict. |
| Other `5xx`, network error, timeout, or oversized/malformed JSON | `timeout` | Unclear outcome; retried with backoff using the **exact same `external_key`**. |

---

## 3. Endpoints

### 3.1 Capabilities — `GET /v1/capabilities`

Reports the target entity's display name, home currency, protocol version, and which optional features this server implements. Payvy calls this during `ledger.sync` and caches the result on the connection so **Settings → Ledger** and posting jobs adapt automatically.

**Response (`200 OK`):**

```json
{
  "data": {
    "protocol_version": 1,
    "entity_name": "Acme Corp",
    "currency": "USD",
    "features": {
      "ap_account": true,
      "credit_adjustments": true,
      "attachments": true,
      "document_link": true,
      "bank_reference": true,
      "void_bill": "void",
      "void_payment": "void",
      "max_segments_per_line": null
    }
  }
}
```

- `protocol_version`: integer, must be `1` (omitted defaults to `1`; any other value is refused as `not_supported`).
- `entity_name`: optional string.
- `currency`: optional 3-letter uppercase ISO 4217 currency code (e.g. `"USD"`, `"EUR"`, `"GBP"`, `"CAD"`, `"JPY"`).
- `features` (all fields optional):
  - `ap_account` (bool, default `true`): whether the server accepts a configured Accounts Payable account (`ap_account_id`).
  - `credit_adjustments` (bool, default `false`): whether `PUT /v1/credit-adjustments/{external_key}` and `POST /v1/credit-adjustments/{id}/void` are implemented.
  - `attachments` (bool, default `false`): whether `PUT /v1/bills/{id}/attachments/{sha256}` (with `X-Attachment-Filename`) is implemented.
  - `document_link` (bool, default `false`): whether `PUT /v1/bills/{external_key}/document-link` is implemented.
  - `bank_reference` (bool, default `false`): whether `PUT /v1/payments/{external_key}/bank-reference` is implemented.
  - `void_bill` (`"void" | "unsupported"`, default `"void"`). Protocol `v1` only defines `POST .../void`; `"delete"` is refused as `not_supported`.
  - `void_payment` (`"void" | "unsupported"`, default `"void"`). Protocol `v1` only defines `POST .../void`; `"delete"` is refused as `not_supported`.
  - `max_segments_per_line` (`null` for unlimited, or integer `0..=255`; default `null`). If a bill line carries more dimensions than `max_segments_per_line`, Payvy refuses before sending rather than silently dropping coding.

---

### 3.2 Catalog Sync — `GET /v1/catalog/{kind}`

Read-only endpoints called by `ledger.sync` (`accounts`, `periods`, `vendors`, `segments`). Payvy checks bills against the cached catalog before posting.

#### Pagination Contract

Every catalog endpoint uses cursor pagination:

- First page: `GET /v1/catalog/<kind>?limit=100`
- Subsequent pages: `GET /v1/catalog/<kind>?limit=100&after=<last_row_id>` (URL-encoded)
- Response envelope:

```json
{
  "data": [ /* up to limit rows */ ],
  "page": {
    "has_more": true
  }
}
```

**Strict invariants:**
1. Every row MUST carry a non-empty `id`.
2. Within any single catalog endpoint, `id` values MUST be **strictly increasing** across rows and pages:
   - If IDs are JSON integers, they MUST strictly increase numerically (`id > prev`).
   - If IDs are JSON strings, they MUST strictly increase in UTF-8/byte lexicographical order (`id > prev`).
   - Mixed integer and string IDs within the same list are rejected.
3. Payvy enforces strict bounds per catalog endpoint: every page MUST contain at most `100` rows (no more than the requested `limit`), at most `128 KiB` per page, at most **200 pages** per list, at most **20,000 total rows** per list, and a **2-minute overall deadline** across the entire catalog sync. A server that repeats a page, returns more rows than asked, or drips data slowly fails the sync cleanly rather than looping or holding resources open.
4. Inactive/archived records SHOULD be returned with `active: false` (or `archived: true` for vendors) so Payvy marks them inactive while keeping historical links intact.

#### `GET /v1/catalog/accounts`

```json
{
  "data": [
    {
      "id": "500",
      "number": "6100",
      "name": "Equipment Rental",
      "account_type": "expense",
      "sub_type": null,
      "active": true,
      "required_segment_type_ids": ["dept"]
    }
  ],
  "page": { "has_more": false }
}
```

- `account_type`: `"expense"`, `"cogs"`, `"asset"`, `"liability"`, `"equity"`, `"revenue"`, `"bank"`, `"credit_card"`, or `"accounts_payable"`.
- `sub_type` (optional): e.g. `"bank"`, `"cash"`, `"credit_card"`.
- `required_segment_type_ids` (optional): segment type IDs required on bill lines posting to this account when `segmentation_enabled` is `true`.

#### `GET /v1/catalog/periods`

```json
{
  "currency": "USD",
  "entity_name": "Acme Corp",
  "ledger_start_date": "2024-01-01",
  "data": [
    {
      "id": "2026-10",
      "name": "October 2026",
      "start_date": "2026-10-01",
      "end_date": "2026-10-31",
      "status": "closed"
    },
    {
      "id": "2026-11",
      "name": "November 2026",
      "start_date": "2026-11-01",
      "end_date": "2026-11-30",
      "status": "open"
    }
  ],
  "page": { "has_more": false }
}
```

- `status`: `"open"`, `"closed"`, or `"locked"`. Any value other than `"open"` prevents postings whose date falls in `[start_date, end_date]`.
- `ledger_start_date` (optional, `YYYY-MM-DD`): Payvy refuses postings dated earlier than this date.

#### `GET /v1/catalog/vendors`

```json
{
  "data": [
    {
      "id": "vend_38",
      "name": "Allied Waste",
      "email": "ar@allied.example",
      "archived": false,
      "ap_owner": null,
      "default_expense_account_id": "500",
      "currency": "USD",
      "external_source": "ops",
      "external_id": "ops_vendor_9"
    }
  ],
  "page": { "has_more": false }
}
```

- `external_source` + `external_id` (both optional): used by `ledger.vendor_matches` to suggest exact vendor matches when both are present.

#### `GET /v1/catalog/segments`

Return `"data": []` with `"segmentation_enabled": false` if your accounting system does not use tracking dimensions/segments.

```json
{
  "segmentation_enabled": true,
  "data": [
    {
      "id": "seg_71",
      "name": "Phoenix Yard",
      "code": "PHX",
      "active": true,
      "accepts_postings": true,
      "segment_type": {
        "id": "loc",
        "name": "Location"
      }
    }
  ],
  "page": { "has_more": false }
}
```

---

### 3.3 Post Bill — `PUT /v1/bills/{external_key}`

Idempotently creates or replays a vendor bill under `external_key` (e.g. `payvy:bill:<uuid>`).

**Request body:**

```json
{
  "bill": {
    "vendor_id": "vend_38",
    "ap_account_id": "25",
    "vendor_invoice_number": "INV-1042",
    "issue_date": "2026-11-12",
    "due_date": "2026-11-26",
    "currency": "USD",
    "notes": "Container rental",
    "service_period": {
      "starts_on": "2026-11-01",
      "ends_on": "2026-11-30"
    },
    "lines": [
      {
        "account_id": "500",
        "amount_minor": 33001,
        "amount": "330.01",
        "description": "Container",
        "segment_ids": ["seg_71"]
      }
    ]
  }
}
```

- `ap_account_id` and `service_period` are omitted when not set.
- `due_date` falls back to `issue_date` if the source invoice had no due date.
- `lines[].segment_ids` is omitted when empty.

**Response (`200 OK` on replay, `201 Created` on new):**

```json
{
  "data": {
    "id": "bill_81",
    "external_key": "payvy:bill:...",
    "status": "posted"
  }
}
```

**Idempotency & conflict rules:**
- Repeating the same `external_key` with the same financial body MUST return `200 OK` with the original `id` and `external_key` without creating a second bill.
- Sending the same `external_key` with a **different** body MUST return `409 Conflict` with `{ "error": { "code": "CONFLICT" } }`.
- `data.status` MUST be an active posted status (`"posted"`, `"matched"`, `"approved"`, `"partially_paid"`, `"closed"`, or `"confirmed"`). If the record was voided (`"void"` / `"voided"`), Payvy treats the response as `conflict` and never accepts it as a replay.

---

### 3.4 Post Payment — `PUT /v1/payments/{external_key}`

Idempotently records an already-sent bank/card payment applied to one posted bill.

**Request body:**

```json
{
  "payment": {
    "vendor_id": "vend_38",
    "bank_account_id": "bank_10",
    "ap_account_id": "25",
    "method": "ach",
    "paid_on": "2026-11-20",
    "currency": "USD",
    "amount_minor": 33001,
    "amount": "330.01",
    "applications": [
      {
        "bill_id": "bill_81",
        "amount_minor": 33001,
        "amount": "330.01"
      }
    ]
  }
}
```

- `method`: one of `"ach"`, `"wire"`, `"check"`, `"card"`, or `"other"`.
- `ap_account_id` is omitted when not configured.

**Response (`200 OK` or `201 Created`):**

```json
{
  "data": {
    "id": "pmt_91",
    "external_key": "payvy:payment:...",
    "status": "confirmed"
  }
}
```

Same idempotency, conflict (`409`), and active-status rules as `PUT /v1/bills/{external_key}`.

---

### 3.5 Post Credit Adjustment (Optional) — `PUT /v1/credit-adjustments/{external_key}`

Idempotently records non-cash vendor credit memos applied against an existing posted bill. Enabled when `features.credit_adjustments` is `true`.

**Request body:**

```json
{
  "credit_adjustment": {
    "bill_id": "bill_81",
    "paid_on": "2026-11-20",
    "credits": [
      {
        "credit_id": "00000000-0000-0000-0000-000000000001",
        "credit_number": "CM-100",
        "amount_minor": 2000
      }
    ]
  }
}
```

**Response (`200 OK` or `201 Created`):**

```json
{
  "data": {
    "id": "cred_14",
    "external_key": "payvy:bill-credit:...",
    "status": "posted"
  }
}
```

If a server does not support credit adjustments, it should set `features.credit_adjustments: false` in `/v1/capabilities` (and return `501` with `{ "error": { "code": "NOT_SUPPORTED" } }` if called).

---

### 3.6 Void Records — `POST /v1/{kind}/{id}/void`

Idempotently voids a previously posted record where `{kind}` is `bills`, `payments`, or `credit-adjustments`, and `{id}` is the ledger's `data.id` returned when the record was posted.

Payvy always voids payments and credit adjustments **before** voiding their bill.

**Request body:** `{}`

**Response (`200 OK`):**

```json
{
  "data": {
    "id": "bill_81",
    "status": "void"
  }
}
```

- Repeating a void on an already-voided record MUST succeed (`200 OK`) with `status: "void"` (or `"voided"`).
- Voiding an unknown `{id}` MUST return `404` / `409`.
- Payvy verifies `data.id` matches `{id}` and `data.status` is `"void"` or `"voided"`.

---

### 3.7 Optional Follow-Ups

Each follow-up is idempotent and outside the bill/payment request hash:

1. **Document link** (when `features.document_link: true`):
   - `PUT /v1/bills/{external_key}/document-link`
   - Body: `{ "document_link": "https://app.payvy.example/bills/<uuid>" }`
   - Response: `200 OK` JSON (e.g. `{ "data": { "ok": true } }`).

2. **Bank reference** (when `features.bank_reference: true`):
   - `PUT /v1/payments/{external_key}/bank-reference`
   - Body: `{ "bank_reference": "ACH-998877" }`
   - Response: `200 OK` JSON (e.g. `{ "data": { "ok": true } }`).

3. **Native file attachment** (when `features.attachments: true`):
   - `PUT /v1/bills/{id}/attachments/{sha256}`
   - `{sha256}` is the lowercase hex SHA-256 digest of the raw file bytes.
   - Request headers:
     - `Content-Type: application/pdf` (for `.pdf` files) or `application/octet-stream`.
     - `X-Attachment-Filename: <filename>` — sanitized, percent-encoded original basename for display in the ledger.
   - Request body: raw file bytes (at most `20 MiB`).
   - Response (`200 OK` or `201 Created`):
     ```json
     {
       "data": {
         "id": "att_1"
       }
     }
     ```
   - Idempotency: keying by `{sha256}` means uploading identical bytes twice returns the existing attachment `id` (`200 OK`), while uploading two distinct files that happen to share a filename (e.g. two `invoice.pdf` files) stores both without conflict. A server MAY verify `sha256(body) == {sha256}` and return `409 Conflict` on mismatch.

---

## 4. Connecting in Payvy

An Admin connects an Open HTTP Ledger via **Settings → Ledger** (selecting **Open HTTP Ledger**) or the `ledger.connect` command:

```json
{
  "provider": "open_http",
  "origin": "https://ledger-bridge.example.com",
  "entity": "acme-us",
  "api_key": "<bearer-token>",
  "post_when": "approval"
}
```

Then run `ledger.sync` (triggered automatically by **Settings → Ledger**) to probe `GET /v1/capabilities`, record the entity name, home currency, and supported features, and mirror accounts, periods, vendors, and segments.
