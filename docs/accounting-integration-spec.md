---
type: spec
project: Payvy
status: proposed
updated: 2026-12-17
tags: [payvy, ledger, accounting, qbo, xero, visibooks, spec]
---

# Open Accounting Integration Spec

Turn Payvy's existing ledger plumbing into an open, multi-provider accounting
integration supporting **VisiBooks**, **QuickBooks Online (QBO)**, **Xero**,
future **NetSuite**, and any custom or self-hosted ERP through a documented
**Open Accounting HTTP Protocol**.

Payvy handles invoice intake, coding, approvals, and payment initiation through
the customer's own connected bank (Mercury, Ramp, NACHA, cards) or records
payments made outside Payvy. Payvy does not custody funds, and **the accounting
integration never triggers payments**: it reads the company's books and records
approved bills, bank-instructed payments, vendor credit adjustments, and voids.
It never invokes QBO Bill Pay, Xero payment rails, or any ledger-side payout API.

This is a design proposal, not an implemented multi-provider connector. Code
baseline: Payvy `main` at `08c551d`, including the `payvy-ledger` core,
`ledger_jobs` worker, catalog sync, vendor matching, credit adjustments,
VisiBooks adapter, and Ramp staged OAuth patterns.

## Two layers of "open"

1. **Internal pluggable adapter layer (`payvy-ledger`).** Every built-in
   provider (`visibooks`, `open_http`, `qbo`, `xero`, `netsuite`) implements the
   shared `Ledger` trait and declares a static `Capabilities` struct. The
   posting engine, job worker, catalog cache, vendor matcher, REST API, MCP
   tools, and `Settings → Ledger` UI stay completely provider-neutral.
2. **External Open Accounting HTTP Protocol (`open_http`).** Formalize the
   existing VisiBooks HTTPS recording contract (`docs/visibooks-adapter.md`) as
   a versioned, provider-neutral JSON contract. VisiBooks serves as the
   reference implementation, and any in-house ERP or lightweight self-hosted
   bridge (for Sage, Odoo, ERPNext, NetSuite, Beancount, etc.) can plug into
   Payvy over HTTPS without compiling Rust or waiting for an upstream release.

## Current baseline and gaps to close

The pure posting engine (`crates/payvy-ledger/src/lib.rs`), catalog tables
(`ledger_connections`, `ledger_records`, `ledger_links`, `ledger_files`,
`ledger_jobs`), vendor linking (`ledger.vendor_matches`, `ledger.link_vendor`),
and job retry loop (`crates/payvy-server/src/ledger_worker.rs`) are already in
place. Five VisiBooks-specific assumptions in the current codebase need to be
generalized first:

| Current behavior | Location | Required change |
| --- | --- | --- |
| Live adapter dispatch hardcodes `"visibooks"` | `crates/payvy-server/src/commands/ledger.rs` (`adapter_for`) | Replace with provider registry dispatch constructing the adapter from the connection row and unsealed credentials. |
| `check_books` refuses any connection whose currency is not `"USD"` | `crates/payvy-ledger/src/lib.rs` (`check_books`) | Remove the hardcoded `"USD"` check while keeping `draft.currency == books.currency`. Non-USD books (CAD, EUR, GBP, etc.) post in their own currency without FX. |
| `ap_account_id` is configured and stored, never sent to adapters | `crates/payvy-server/src/commands/ledger.rs` (`books_for`), `crates/payvy-ledger/src/lib.rs` | Pass `ap_account_id: Option<String>` on `BillBody`/`PaymentBody`, and pass `bank_account_type: Option<String>` (`bank` vs `credit_card`, derived from `ledger_records`) on `PaymentBody`. QBO requires both (`APAccountRef` and `PayType`). Both are books configuration omitted from the stored `request_hash` (matching `PaymentBody.account_id`), so existing posted bills keep replaying cleanly when `ap_account_id` changes — changing `ap_account_id` after posting is intentionally not flagged as a bill conflict. |
| `ledger_worker` counts `needs_auth` toward the 8-attempt dead-letter cap | `crates/payvy-server/src/ledger_worker.rs` (`transient`) | On `Code::NeedsAuth`, mark the connection `needs_auth` and pause queued jobs for that company instead of dead-lettering them. Re-authorizing or reconnecting resumes them automatically. |
| `ledger.connect` only accepts `{origin, entity, api_key}` and there is no `ledger.disconnect` | `crates/payvy-domain/src/commands.rs`, `crates/payvy-server/src/commands/ledger.rs` | Support API-key/origin connections via `ledger.connect { provider, ... }`, staged OAuth via `ledger.authorize` / `ledger.complete_authorization` / `ledger.activate`, and `ledger.disconnect`. |

## Unified adapter contract (`payvy-ledger`)

### Declarative capabilities

Every provider exposes static capabilities returned by `ledger.settings` so
commands and the web app adapt without branching on provider names:

```rust
pub struct Capabilities {
    pub provider: &'static str,            // "visibooks" | "open_http" | "qbo" | "xero" | "netsuite"
    pub auth_kind: AuthKind,               // ApiKeyWithOrigin | OAuth2AuthorizationCode
    pub supports_sandbox: bool,
    pub supports_ap_account: bool,         // QBO: true; Xero: false (system AP account)
    pub supports_void_bill: VoidMode,      // Void | Delete | Unsupported
    pub supports_void_payment: VoidMode,   // Void | Delete | Unsupported
    pub supports_credit_adjustment: bool,
    pub supports_document_link: bool,      // App URL written to ledger record
    pub supports_file_attachment: bool,    // PDF uploaded to ledger record
    pub supports_bank_reference: bool,
    pub dimension_mode: DimensionMode,     // GenericSegments { max_per_line } | FixedSlots | TrackingCategories { max_per_line }
    pub idempotency_mode: IdempotencyMode, // NativeReceipt | RequestHeader | ClientLookup
}
```

### Safe posting for non-idempotent ledgers

VisiBooks enforces server-side idempotency receipts keyed by `external_key`.
Xero accepts an `Idempotency-Key` header. **QBO does not provide a durable
idempotency key** (its `requestid` query parameter is short-lived and not
queryable as a receipt).

To preserve at-most-once posting across timeouts, worker crashes, and retries:

1. **Commit intent before outbound HTTP.** Before calling `post_bill` or
   `post_payment` on a `ClientLookup` provider, persist `external_key` and
   `request_hash` on `ledger_links` in a `posting` state (or treat an `error`
   link with matching `request_hash` as uncertain).
2. **Deterministic correlation marker.** Every posted record embeds Payvy's
   correlation tag (`[payvy:bill:<uuid>]`, `[payvy:payment:<uuid>]`,
   `[payvy:credit:<key>]`) in a non-customer-facing memo/note field (`PrivateNote`
   in QBO, `Reference` in Xero) alongside the invoice number.
3. **Pre-create reconciliation on retry.** When retrying a `ClientLookup` post
   that may have landed remotely:
   - Query the ledger for records matching vendor + date/number and filter for
     the exact correlation tag.
   - Verify vendor ID, date, currency, and total integer cents against the
     canonical body.
   - An exact match adopts the remote `external_id` as a replay without sending
     a duplicate `POST`. A tag match with different amounts or lines returns
     `Code::Conflict` for a person to resolve.
   - Never generate a fresh `external_key` to recover an uncertain post.

### Normalized catalog

Every adapter implements `catalog(&self) -> Result<Catalog, LedgerError>` and
maps its native entities into `payvy_ledger::Catalog`:

- **Company metadata (new fields on `Catalog`):** `home_currency: String` and
  `entity_name: Option<String>`, stored on `ledger_connections` during
  activation and verified on sync.
- **Accounts:** normalized `account_type` (`expense`, `cogs`, `asset`, `bank`,
  `credit_card`, `accounts_payable`, `liability`, `equity`, `income`),
  `sub_type`, `active`, optional `number`, and `required_segment_type_ids`.
- **Periods and lock dates:** Ledgers without explicit period objects emit a
  synthetic closed period `1900-01-01 ..= lock_date` (matching the existing
  `ledger_start_date` pattern in `commands/ledger.rs`). QBO maps
  `Preferences.AccountingInfoPrefs.ClosingDate`; Xero maps the later of
  `PeriodLockDate` and `EndOfYearLockDate`. Existing `validate_bill` and
  `validate_payment` rules then enforce lock dates before any HTTP write.
- **Vendors:** `id`, `name`, `email`, `archived`, optional
  `default_expense_account_id`, optional `external_source` + `external_id`, and
  optional `currency`.
- **Dimensions / segments:** Normalized into `CatalogSegment` with typed
  `type_id` and human `type_name` (e.g., VisiBooks segment types, QBO `class`
  and `department`, Xero `tracking:<category_id>`).

## Authentication, OAuth 2.0 lifecycle, and deployment

Follow the same open-source hosting and security model established for Ramp
(`docs/ramp.md`):

- **Hosted Payvy** operates shared Intuit (QBO) and Xero OAuth applications via
  server environment variables (`PAYVY_QBO_CLIENT_ID`, `PAYVY_QBO_CLIENT_SECRET`,
  `PAYVY_QBO_ENVIRONMENT`, `PAYVY_QBO_REDIRECT_URI`; equivalent `PAYVY_XERO_*`).
  Secrets stay exclusively on the Rust backend and never enter Vite variables,
  command results, events, or logs.
- **Self-hosted Payvy** supplies its own Intuit/Xero app credentials in `.env`,
  or connects VisiBooks / any `open_http` ledger directly with an HTTPS origin
  and API key (no third-party OAuth registration required).

### Staged OAuth flow (Admin, person-only)

1. `ledger.authorize { provider, environment? }` creates a 10-minute,
   single-use `ledger_authorizations` row with cryptographic `state` (and PKCE
   `S256` verifier where supported), bound to `(org_id, person_id, provider,
   redirect_uri)`. Returns the consent URL; the current ledger connection stays
   active.
2. The provider redirects to `/settings/ledger`. The web app immediately strips
   OAuth query parameters (`code`, `state`, `realmId`) from the browser URL and
   calls `ledger.complete_authorization`.
3. `ledger.complete_authorization` consumes `state` **before** any outbound HTTP
   (expired, replayed, or other-person callbacks are refused; a failed exchange
   requires starting over), exchanges the code for tokens, fetches discoverable
   companies/tenants (QBO `CompanyInfo` for `realmId`; Xero `GET /connections` +
   `Organisation`), and seals the token bundle under `PAYVY_SECRETS_KEY` bound
   to `(org_id, purpose = "ledger:<provider>:<id>")`.
4. `ledger.activate { authorization_id, entity_id, post_when,
   replacing_connection_id }` (**Confirmed** tier, Admin, person-only):
   - Preview shows the target company name, entity ID, home currency, and any
     connection being replaced.
   - Re-authorizing the **same** `(provider, entity_id)` rotates credentials on
     the existing connection row so all vendor, bill, and payment links stand
     and paused jobs resume.
   - Activating a **different** provider or entity retires the old connection
     without carrying over links (vendor matching starts fresh for the new
     books).
5. `ledger.disconnect` (**Confirmed** tier, Admin, person-only) disables the
   active connection, revokes the OAuth refresh token best-effort, and stops
   queued posting jobs while preserving audit history and prior links.

### Atomic refresh-token rotation

QBO access tokens expire in 1 hour and Intuit may rotate the 100-day refresh
token on any refresh. Xero access tokens expire in 30 minutes and **always**
rotate the 60-day refresh token on every refresh. Two concurrent workers
refreshing together—or a rolled-back posting transaction discarding a rotated
refresh token—will break the connection.

Rules:

- **Never refresh tokens inside a posting command's DB transaction.**
- Run a background maintenance pass (`ledger.maintain`, `ledger` agent) every
  60 seconds that renews active OAuth connections within 10 minutes of access
  expiry (and supports manual Admin `ledger.renew`).
- Before building an OAuth adapter for a command or job, if
  `token_expires_at <= now + 2m`, acquire a per-connection Postgres advisory
  lock, re-read the connection (skipping if another worker just refreshed it),
  execute the token refresh outside the posting transaction, and commit the
  newly sealed access + refresh tokens immediately in its own short transaction.
- Preserve the existing refresh token and expiry if a provider omits them on
  refresh.
- On `invalid_grant` or `401` after refresh, set `status = 'needs_auth'`, emit
  `ledger.auth_lost`, pause queued jobs for the org, and show a **Reconnect**
  action in `Settings → Ledger`.

## Provider specifications

### QuickBooks Online (`qbo`)

- **Auth & origins:** OAuth 2.0 Authorization Code, scope
  `com.intuit.quickbooks.accounting`. Fixed origins:
  `https://quickbooks.api.intuit.com` (production) and
  `https://sandbox-quickbooks.api.intuit.com` (sandbox), pinned to a tested
  `minorversion` (e.g. `75`). Debug-only loopback override for tests, refused in
  release builds. Entity ID is `realmId`.
- **Catalog:** Paginated Query API (`STARTPOSITION` / `MAXRESULTS 1000`, capped
  page count) for `Account`, `Vendor`, `Class`, and `Department`, plus
  `GET CompanyInfo/{realmId}` and `GET Preferences` (`ClosingDate`, class and
  department tracking flags).
- **Bill (`post_bill`):** `POST /v3/company/{realmId}/bill`.
  - `VendorRef` = linked vendor external ID.
  - `APAccountRef` = `ap_account_id` when configured.
  - `TxnDate` = `post_date ?? invoice_date`; `DueDate` = `due_date ?? invoice_date`.
  - `DocNumber` = invoice number sanitized to QBO's 21-character limit.
  - `PrivateNote` = `[payvy:bill:<uuid>]` + memo.
  - `DepartmentRef` = header-level location/department if configured (QBO
    departments/locations are transaction-level, not line-level; conflicting
    line-level departments are refused rather than silently dropped).
  - `Line[]` = `AccountBasedExpenseLineDetail` with `AccountRef`, optional
    `ClassRef`, decimal string `Amount`, and `Description`.
- **Payment (`post_payment`):** `POST /v3/company/{realmId}/billpayment`.
  - `VendorRef`, `TxnDate`, `TotalAmt`, `PrivateNote` (`[payvy:payment:<uuid>]`
    + payment method).
  - `Line[]` linking `{ TxnId: bill_external_id, TxnType: "Bill" }`.
  - `PayType` derived from the mapped ledger account's synced `account_type`:
    - Bank account → `PayType: "Check"`, `CheckPayment.BankAccountRef`.
    - Credit card account → `PayType: "CreditCard"`,
      `CreditCardPayment.CCAccountRef`.
- **Bank reference:** Read current `SyncToken` and sparse-update `DocNumber` /
  `PrivateNote` on `BillPayment` (retrying on `5010 Stale Object Error`).
- **Attachments:** Native `attach_file` via `POST /v3/company/{realmId}/upload`
  (`Attachable` multipart upload linked via `AttachableRef` to `Bill`). Record
  result in `ledger_files` so retries never upload duplicate PDFs.
- **Credit adjustments:** Create a `VendorCredit` carrying
  `[payvy:credit:<key>]` in `PrivateNote`, then link it to the posted `Bill`
  via a zero-dollar (or combined) `BillPayment` referencing both `Bill` and
  `VendorCredit`.
- **Voids:**
  - `void_payment`: fetch current `SyncToken` and call
    `POST /v3/company/{realmId}/billpayment?operation=update&include=void`
    (preserves audit trail). Repeated calls on an already-voided payment succeed.
  - `void_bill`: QBO does not support voiding a `Bill`; fetch current
    `SyncToken` and call `POST /v3/company/{realmId}/bill?operation=delete`
    after all linked `BillPayment`s are voided. Missing/already-deleted bills on
    repeat void succeed only when confirmed absent.
- **Error mapping & rate limits:** `401` / fault `3200` → `NeedsAuth`; fault
  `6210` (closing date) → `PeriodClosed`; fault `5010` (stale `SyncToken`) →
  `Concurrency`; fault `6140` (duplicate `DocNumber`) → `DuplicateInvoice`;
  `429` → `Concurrency` honoring `Retry-After`. Never copy raw Intuit error
  strings into bill history.

### Xero (`xero`)

- **Auth & origins:** OAuth 2.0 Authorization Code + PKCE (`offline_access
  accounting.transactions accounting.contacts.read accounting.settings.read
  accounting.attachments`). Fixed API origin `https://api.xero.com/api.xro/2.0`,
  sending `xero-tenant-id: <tenantId>`. Multi-tenant picker during
  `ledger.activate`.
- **Catalog:** `GET /Accounts` (recording `EnablePaymentsToAccount` in `detail`
  for bank-map filtering), `GET /Contacts?where=IsSupplier==true`,
  `GET /TrackingCategories`, and `GET /Organisation` (`BaseCurrency`,
  `PeriodLockDate`, `EndOfYearLockDate`).
- **Bill (`post_bill`):** `POST /Invoices` with `Idempotency-Key: <bill_key>`,
  `Type: "ACCPAY"`, `Status: "AUTHORISED"`, `Contact.ContactID`,
  `InvoiceNumber`, `Date`, `DueDate`, `Reference` (carries `[payvy:bill:<uuid>]`),
  `LineAmountTypes: "NoTax"`, and `LineItems[]` (`AccountCode`, `LineAmount`,
  `Description`, up to 2 `Tracking` options per line).
- **Payment (`post_payment`):** `PUT /Payments` with
  `Idempotency-Key: <payment_key>`, `Invoice.InvoiceID`, `Account.AccountID`
  (must have `EnablePaymentsToAccount = true`), `Date`, `Amount`, `Reference`.
- **Attachments:** `PUT /Invoices/{InvoiceID}/Attachments/{FileName}?IncludeOnline=false`.
- **Credit adjustments:** `POST /CreditNotes` (`Type: "ACCPAYCREDIT"`,
  `Status: "AUTHORISED"`) + `PUT /CreditNotes/{id}/Allocations` targeting
  `InvoiceID`.
- **Voids:** `POST /Payments/{id}` (`Status: "DELETED"`) first, then
  `POST /Invoices/{id}` (`Status: "VOIDED"`).
- **Rate limits:** Xero enforces strict tenant quotas (60/min, 5,000/day, 5
  concurrent). Respect `Retry-After` and `X-MinLimit-Remaining`; map `429` to
  `Concurrency`.

### Open Accounting HTTP Protocol (`open_http` and `visibooks`)

Formalize the wire contract in `crates/payvy-ledger/src/visibooks.rs` into a
documented specification (`docs/open-accounting-protocol.md`) that VisiBooks
implements natively and external bridges can implement in any language:

- **Transport rules:** HTTPS only (loopback HTTP allowed in debug builds only),
  fail-closed DNS resolution + SSRF validation via
  `payvy_domain::webhooks::refused_ip` pinned into the HTTP client
  (`.resolve(host, addr)`) with `.no_proxy()`, no redirects, 10-second connect
  timeout, 30-second request timeout, 2-minute overall catalog sync deadline,
  64 KiB cap on write responses, 128 KiB cap on catalog pages,
  `Authorization: Bearer <token>`, entity header (`X-Ledger-Entity-Id`;
  `X-Books-Entity-Id` retained for `visibooks`).
- **Endpoints:**
  - `GET /v1/capabilities` — reports entity name, home currency, and supported
    optional features (`credit_adjustments`, `attachments`, `document_link`,
    `bank_reference`, `max_segments_per_line`).
  - `GET /v1/catalog/{accounts,periods,vendors,segments}` — strictly increasing
    cursor pagination (`limit`, `after`, `page.has_more`, capped at 200 pages /
    20,000 rows per list with a 2-minute overall sync deadline).
  - `PUT /v1/bills/{external_key}` — idempotent create/replay; returns `409` on
    conflicting body under the same key.
  - `PUT /v1/payments/{external_key}` — idempotent payment recording.
  - `PUT /v1/credit-adjustments/{external_key}` — idempotent non-cash credit
    application.
  - `POST /v1/{bills,payments,credit-adjustments}/{id}/void` — idempotent void.
  - Optional follow-ups: `PUT /v1/bills/{external_key}/document-link`,
    `PUT /v1/payments/{external_key}/bank-reference`,
    `PUT /v1/bills/{id}/attachments/{sha256}` (with `X-Attachment-Filename`).
- **Error envelope:** `{ "error": { "code": "<stable_code>" } }` mapped
  directly to `payvy_ledger::Code` with fixed safe user-facing messages.

### NetSuite (later phase)

Slots into the same `Ledger` trait and `Capabilities` matrix (OAuth 2.0 M2M /
client credentials with JWT assertion, `subsidiary_id` required, fixed
`department` / `class` / `location` slots, `externalId` native idempotency on
`vendorBill` and `vendorPayment`). No schema or command-surface redesign needed.

## Database and command surface

### Migrations (all tables carry `org_id` with `ENABLE` + `FORCE ROW LEVEL SECURITY`)

1. Expand `ledger_connections.provider` `CHECK` to include `'open_http'`.
2. Add connection metadata and OAuth health columns to `ledger_connections`:
   - `entity_name text`
   - `oauth_client_id text`
   - `token_expires_at timestamptz`
   - `refresh_expires_at timestamptz`
   - `last_health_check_at timestamptz`
   - `last_health_error text`
3. Add `ledger_authorizations` (mirroring `bank_authorizations`): `id`,
   `org_id`, `person_id`, `provider`, `environment`, `state_hash`,
   `pkce_verifier_sealed`, `redirect_uri`, `status`, `tokens_sealed`,
   `discovered_entities jsonb`, `expires_at`, `created_at`.
4. Add `paused` state (or `paused_reason`) on `ledger_jobs` so `needs_auth`
   pauses queued jobs without consuming retry attempts, and reconnecting
   unpauses them in the same transaction.
5. Allow `'posting'` status on `ledger_links` so `ClientLookup` providers commit
   intent before outbound creates.

### Commands (`crates/payvy-domain/src/commands.rs`)

All state changes stay in `COMMANDS` so REST and MCP remain identical:

- **Updated:**
  - `ledger.settings` (Read) — includes `available_providers`, `capabilities`,
    `entity_name`, `currency`, and connection health (never tokens).
  - `ledger.connect` (Confirmed, Admin, person-only) — accepts `provider`
    (`"visibooks"` | `"open_http"`, defaulting to `"visibooks"`), `origin`,
    `entity`, `api_key`, `post_when`, and explicit `replacing_connection_id`.
- **Added:**
  - `ledger.authorize` (Routine, Admin, person-only) — begin OAuth for `qbo` or
    `xero`.
  - `ledger.complete_authorization` (Routine, Admin, person-only) — exchange
    code, stage sealed tokens, return discovered entities/tenants.
  - `ledger.authorization` (Read, Admin, person-only) — inspect staged
    authorization without credentials.
  - `ledger.activate` (Confirmed, Admin, person-only) — activate selected
    entity/tenant with replacement preview.
  - `ledger.disconnect` (Confirmed, Admin, person-only) — retire connection and
    revoke OAuth grant best-effort.
  - `ledger.maintain` / `ledger.renew` (Routine, `ledger` agent / Admin) —
    background token refresh and connection health check.

## User experience (`Settings → Ledger`)

`web/src/pages/LedgerSettings.tsx` becomes capability-driven:

- **Disconnected:** Shows provider cards (`VisiBooks`, `QuickBooks Online`,
  `Xero`, `Open HTTP Ledger`). Self-hosted installs without OAuth env vars show
  setup guidance on QBO/Xero cards instead of a failing button.
- **Connecting via OAuth:** Clicking **Connect QuickBooks Online** or **Connect
  Xero** runs `ledger.authorize`, redirects to the provider, strips query params
  on return, lets the Admin pick the tenant/company (when multiple) and
  `post_when`, previews any replacement, commits `ledger.activate`, and runs
  `ledger.sync`.
- **Connected:**
  - Shows provider, real company name, currency, last catalog sync time, health
    status (with a **Reconnect** banner if `needs_auth`), **Sync now**, and
    **Disconnect**.
  - Renders the **AP Account** selector only when
    `capabilities.supports_ap_account` is true.
  - Filters **Bank Account Map** dropdowns to valid payment accounts (bank +
    credit card accounts in QBO; `EnablePaymentsToAccount` accounts in Xero).
  - Renders coding default selectors dynamically from synced segment types
    (Classes, Departments, Tracking Categories, or VisiBooks Segments).
  - Keeps **Vendor Links** (`ledger.vendor_matches` + `ledger.link_vendor`)
    identical across all providers.

## Explicit non-goals for v1

- **No ledger-side vendor creation.** Payvy links to existing ledger vendors
  with person confirmation, preventing duplicate vendor records. Optional
  person-confirmed vendor creation can be a separate follow-up.
- **No multi-currency FX conversion.** Bills post only when `bill.currency ==
  connection.currency`; multi-currency FX lands together with international
  payments.
- **No ledger payment execution.** Payvy never calls QBO Bill Pay or Xero
  payment initiation rails.
- **No bank-feed auto-reconciliation.** Confirming whether a payment has already
  cleared a ledger's bank feed before voiding remains a separate reconciliation
  phase.

## Phased rollout

1. **Phase 1 — Multi-provider core & Open HTTP Protocol.** Add `Capabilities`,
   wire `ap_account_id` + `bank_account_type` into post bodies, lift hardcoded
   `"USD"` restriction in `check_books`, add `needs_auth` job pausing in
   `ledger_worker`, generalize `adapter_for`, add `ledger.disconnect`, and
   publish `docs/open-accounting-protocol.md` with the `open_http` adapter.
2. **Phase 2 — OAuth lifecycle & QBO read/sync.** Add `ledger_authorizations`
   and health columns, implement `ledger.authorize` / `complete_authorization` /
   `activate` / `maintain` with advisory-locked atomic token rotation, and ship
   QBO `catalog()` verified against a loopback fake and an ignored QBO sandbox
   contract test.
3. **Phase 3 — QBO posting, voiding, attachments & credits.** Implement QBO
   `post_bill`, `post_payment` (`Check` + `CreditCard`), `ClientLookup`
   duplicate recovery, `attach_file` (`Attachable`), `void_payment` (void) +
   `void_bill` (delete), and `VendorCredit` credit adjustments.
4. **Phase 4 — Xero adapter.** Implement Xero OAuth multi-tenant selection,
   `catalog()`, `ACCPAY` bills with `Idempotency-Key`, `Payments`,
   `ACCPAYCREDIT` allocations, attachments, voids, and strict rate-limit
   handling.
5. **Phase 5 — Operational polish.** Scheduled catalog sync, drift warnings when
   mapped accounts or linked vendors are archived in the books, and self-hosted
   Intuit/Xero developer setup guides.

## Acceptance criteria

- **Offline CI coverage:** Every adapter (`visibooks`, `open_http`, `qbo`,
  `xero`) is tested against an in-process loopback HTTP fake with zero external
  network calls—covering pagination, posting, replay, conflict, stale
  `SyncToken`, `429` backoff, closed/locked dates, and void ordering.
- **No duplicate QBO posts on crash or timeout:** A simulated timeout or crash
  after QBO accepts a `Bill` or `BillPayment` causes the retry to discover the
  existing `[payvy:...]` record via `ClientLookup` and adopt its `external_id`
  without issuing a second `POST`.
- **Safe concurrent token refresh:** Two workers hitting an expired QBO or Xero
  access token concurrently issue a single refresh call, commit the rotated
  refresh token atomically outside the posting transaction, and both succeed.
- **Auth loss does not burn jobs:** Revoking a QBO/Xero grant moves the
  connection to `needs_auth`, pauses queued jobs, and resumes posting cleanly
  after re-authorization without losing vendor or bill links.
- **Permissions and tenant isolation:** Agents cannot authorize, connect,
  activate, disconnect, or void; OAuth state is single-use and bound to
  `(org_id, person_id)`; credentials and raw provider error bodies never appear
  in results, events, or logs; all new tables enforce Postgres RLS.
