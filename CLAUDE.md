# CLAUDE.md

Payvy: open-source, agent-first accounts payable. Rust workspace (web app to come).
Scope and decisions: `~/Documents/Obsidian Vault/Projects/Payvy/Payvy Rebuild Brief.md`.
Conventions follow Visirent (`~/Code/visirent`).

## Rules that hold the design together

- **Payvy never moves money.** It instructs the customer's own bank (Mercury, Ramp, Brex)
  or records a payment made elsewhere. Never add a rail that holds or transmits funds.
- **Every action is a command** in `payvy-domain/src/commands.rs` (`COMMANDS`), dispatched in
  `payvy-server/src/commands/mod.rs`. Never add a REST route or UI path that writes outside it:
  MCP tools are generated from the registry, so a bypass is invisible to agents.
- **People sign off, agents prepare.** `person_only` commands (approve, reject, release, void,
  accept/decline a workflow) refuse agent keys and OAuth agent connections, and agents don't see
  them in `tools/list`. An OAuth agent connection (`oauth.rs`, `connection.approve`/`.list`/`.set_toolsets`/`.revoke`)
  is always an agent: `read` allows only `RiskTier::Read` commands (enforced in the shared
  dispatcher `permissions::allowed`), `prepare` starts unchecked on `/connect/authorize`, optional
  MCP toolsets (`payvy_domain::toolsets`, migration 0100, and `?toolsets=...` on `/mcp`) narrow
  only `tools/list` and never widen permissions, OAuth
  tokens authenticate only `/mcp` (never `/api/commands`), and removing an approver or their Admin
  role revokes their connections in the same transaction. See `docs/agent-connections.md`.
  Don't clear `person_only` to make an agent flow easier.
- **OpenID Connect SSO vouches only for existing people in one company** (`oidc.rs`, `sso_auth.rs`,
  `commands/sso.rs`, `dns.rs`, migration 0059). General OIDC only (no provider-specific code, no
  provider SDK); RS256 and ES256 ID tokens verified via `ring` (`none`/`HS*` refused), full
  `iss`/`aud`/`azp`/`exp`/`iat`/`nonce`/`email`/`email_verified` checks, PKCE `S256`, single-use
  state consumed before outbound HTTP, HttpOnly browser-binding cookie, and webhook-shared SSRF
  rules (`https://`, no private/loopback IPs, no redirects, bounded responses). Never creates people
  or sets roles; first sign-in binds `(connection_id, person_id) ↔ sub` and refuses changed `sub`
  until `sso.reset_person`; non-member, other-company member, and changed `sub` return the identical
  browser redirect (`/sign-in?sso_error=account`) and differ only in Admin `sso.history`. An SSO
  session (`auth_method = 'sso'`) expires in `session_hours` (1–24h, default 12) and cannot switch
  companies. `sso.require { required: true }` is guarded by an active connection and a current SSO
  session, ends link sessions, and suppresses links for that company; break-glass recovery is
  operator `sso.disable` (hosted) or `payvy sso disable --org <id>` (self-hosted). Client secrets
  are sealed under `PAYVY_SECRETS_KEY` and neither secrets nor provider error bodies ever reach
  results, events, history, or logs. Tenant SSO tables have forced RLS; narrow pre-auth routing
  tables (`sso_org_routes`, `sso_domain_routes`, `sso_attempt_routes`) hold only opaque lookup keys
  to `org_id`. Hosted `sso` entitlement gates `sso.configure`/`sso.activate`, and a lapse
  automatically clears `required` without blocking sign-in or `sso.disable`. See `docs/sso.md`.
- **Shared OIDC sign-in and an organisation directory stay generic in core and opt-in by env**
  (`payvy_domain::directory`, `directory.rs`, `suite_auth.rs`, `directory_webhook.rs`,
  `directory_worker.rs`, `commands/suite.rs`, migration 0097). Configured only when
  `PAYVY_SUITE_ISSUER`, `PAYVY_SUITE_CLIENT_ID`, and `PAYVY_SUITE_CLIENT_SECRET` (plus optional
  `PAYVY_DIRECTORY_URL` and `PAYVY_MEMBERSHIP_WEBHOOK_SECRET`) are set; unset leaves self-hosted
  behaviour unchanged. Uses its own callback (`/auth/suite/callback`), state, and OIDC Back-Channel
  Logout 1.0 (`/auth/suite/backchannel-logout`, `jti` replay cache, narrow pre-auth
  `suite_session_routes` of opaque hashes ending sessions only across every company), signs out
  upstream, strictly requires `email_verified === true`, and shows a plain page with no session
  when the app isn't enabled. Never creates people on sign-in into a company; roles stay in Payvy.
  Linking (`suite.create_company` makes the organisation owner first Admin — signed-in callers use
  Confirmed preview → token → commit, while `/auth/suite/create-company` is a deliberate pre-auth
  exception to the Confirmed tier because a first-time owner has no Payvy session or `org_id` yet,
  so atomically consuming the single-use `suite_choice_tickets` token after OIDC sign-in is the
  confirmation while running the same `person_only` command handler and events; `suite.link`
  requires an existing Payvy Admin who owns the organisation, grants no role, refuses while
  per-company SSO is on, stops emailed links for that company, lists every unbound non-matching
  company person by name and email in preview, requires explicit `acknowledge_unmatched_emails`
  bound into the confirm token, and suspends every acknowledged person in the same commit
  transaction) is person-only with events, and upstream directory errors map to
  fixed Payvy wording. Vendor owner-only people are outside parties and are never removed or
  suspended by the directory. Unbound people who match no directory member are suspended
  (`directory_suspensions`, forced RLS: sessions ended, person API keys and approved MCP agent
  connections revoked, roles kept until removed or bound, `person.directory_suspended` recorded
  once per state change, shown as "Not in the organisation" in Settings → People; a live
  suspension also refuses emailed-link sign-in, company choice, company switch, session lookup,
  person API keys, and approved OAuth agent connections with the same neutral refusal as a
  non-member even after break-glass `suite.disable`), not deleted.
  Per-company subject bindings (`suite_subjects`, forced RLS, also enforced on `intent=link`
  callbacks, clearing any suspension on bind and cleared when a person is removed so leave → re-add
  → sign-in works) bind by verified email only on an exact single match and refuse a changed `sub`
  until `suite.reset_person`. Leaving ends sessions, person API keys, and approved MCP agent
  connections in one transaction via the single shared removal path
  (`commands::people::remove_person_in_cx`, which enforces last-Admin protection — skipping removal,
  recording `directory.reconcile_skipped_last_admin` once per state change via `directory_notices`,
  and surfacing it in Waiting on you — plus Vendor owner-only skip, and warns/records
  `person.removal_stranded_approvals` when a directory removal strands an approval step) from the
  signed membership webhook (`POST /webhooks/directory`, HMAC-SHA256 over `"<timestamp>.<body>"`,
  5-minute tolerance, constant-time compare, deduped in `directory_webhook_events`, unknown org
  refused identically; `member.left` matches bound people by `sub` and unbound people by strictly
  verified `email` (`email_verified === true`) with the same suspension/Vendor-owner/last-Admin
  rules), the ~5-minute cached sign-in
  membership re-check (only explicit `403 not_a_member` revokes; bare 404 or unexpected responses
  are `Unavailable` and remove no one; per-person `app_not_enabled` refuses only that sign-in and
  never wipes the company), and the hourly reconciliation worker (strict paging validation aborts
  the company pass on any page error or missing `next_cursor` mid-list; proportional guard aborts
  if a pass would remove or newly suspend more than `max(2, 20% of covered people)`, plus
  empty-list guard — removing and suspending no one, recording `directory.reconcile_guard_triggered`
  once per state change via `directory_notices`, and surfacing it to Admins in Waiting on you;
  removes no one on outage). Directory paths and upstream RP-Initiated Logout (`post_logout_redirect_uri`,
  `client_id`) / apps admin URLs are configurable with no private defaults in core. Break-glass
  recovery is operator `suite.disable` / `payvy suite disable --org <uuid> --reason …`; switching
  back is confirmed Admin `suite.enable`. Adding company-role people in a linked company goes
  through the directory (`directory_role_grants`, migration 0099; 14-day derived expiry, no stored
  status, `person.grant_cancel`, applied on `member.joined`, verified first shared sign-in, or
  reconciliation), and granting a first company role calls `add_seat` after commit with no locks
  held (`person.seat_added` / `person.seat_refused` + `directory_notices`, bounded hourly/24h
  retry; never lowers seats; Vendor owner-only stays link-based with no invite or seat). See
  `docs/shared-sign-in.md`.
- **Confirmed tier** (release, mark paid, void): preview → single-use token bound to the input →
  commit. A preview runs the real command and rolls back.
- **A supporting document sits beside a bill, never inside what was approved.** Attach and detach
  record both sides of the filing in the same transaction. Only a person can detach. The supporting
  file keeps its own arrangement and never enters the invoice stack, workflow, or payment calculation.
- **Vendor documents stay out of the invoice inbox, count only when accepted by a person, and seal taxpayer IDs.**
  (`payvy_domain::vendor_documents`, `commands/vendor_documents.rs`, migration 0072). Uploading with
  `document.upload { vendor_document: true }` sets `documents.status = 'vendor_document'` and
  `supporting_upload = true`, so vendor paperwork (W-9, W-8, COI, contract, etc.) never enters the
  inbox, invoice stack, or automatic invoice reader — even after removal. Filing (`vendor.file_document`)
  starts `submitted`; agents may file, list, and check expiry, while only a person may accept, reject
  (reason required), remove, request (`vendor.request_document`; email delivery arrives with the portal),
  cancel a request, or set a taxpayer ID. Accepting supersedes any older accepted document of the same
  kind (preserving history) and fulfils matching open `vendor_document_requests` (exact kind or W-9/W-8
  pair). Expiry uses `Cx::today` in the company time zone (`vendor.expiring_documents`). Taxpayer IDs
  (`vendor_tax_ids`, 9-digit EIN/SSN) are sealed under `PAYVY_SECRETS_KEY` bound to `(org_id, vendor_id)`;
  results show only `type` and `last4`, events carry only the type, and the value never appears in results,
  events, errors, or logs. W-9 and W-8 files carry the full number, so a Vendor owner never sees them
  (`commands::tax_form` filters both reads; the file route refuses them). See `docs/vendor-documents.md`.
- **A vendor's portal upload is an ordinary inbox document; the vendor is a hint, never a match.**
  `portal.upload` goes through `documents::receive_from` (`source = 'portal'`, `portal_vendor_id`,
  `submitted_by_contact`), and `extract::check_reading` applies `portal_upload::hinted_match` for every
  reader: a reading pointing to another vendor stays with the signed-in vendor at medium confidence
  and fails `portal_vendor` for a person. Uploads never make a bill, are off by default, size- and
  daily-limited per vendor, and optionally clamd-scanned (`scan.rs`, `PAYVY_CLAMAV_ADDR`). See
  "Uploads" in `docs/vendor-portal.md`.
- **A resent invoice stacks, never pays twice.** Every copy of an invoice (vendor +
  normalized number, as `bill.create` detects) files with its bill in `bill_arrivals`
  and emits `bill.invoice_received`; same amount with the same lines is a recorded
  resend, a different amount — or the same total with different quantities on both
  sides' quantity-bearing lines (`bills::quantities_differ`) — on an open
  bill is a pending revision that blocks `bill.release`/`bill.auto_pay`
  until a person accepts (`bill.revision_accept`: the bill takes the copy's amount and
  lines) or rejects it. `Sent N×`/`Revised` show on the bill, in lists and in Waiting
  on you. `allow_duplicate` remains the recorded override for a separate bill. See
  `docs/duplicate-invoices.md`.
- **A bill carries its currency; amounts never mix currencies** (`payvy_domain::currency`,
  migration 0077, `docs/bill-currencies.md`). `bills.currency` is ISO 4217 (default USD;
  existing rows USD) and amounts stay integer minor units with that currency's exponent
  (JPY 0, KWD 3; no floats). The reader keeps the invoice's currency. Credits, PO matching
  and grouped payments only ever net amounts in one currency, list totals group by
  currency, and USD approval thresholds and auto-pay limits are never applied to another
  currency. No provider pays a non-USD bill until #216: every payment path refuses it
  clearly, and the ledger refuses a bill whose currency differs from the books'. No FX.
- **A disputed bill pays the payable amount, derived, never stored** (`bill_disputes`,
  `bill.dispute`/`bill.dispute_close`, person-only Approve). The bill keeps the invoiced
  amount; `payable_cents` (one pure function, one server helper) is what transfers, limits,
  PO cover, declarations and card charges use. A disputed bill never auto-pays, and whoever
  opened the dispute doesn't release it. See `docs/disputes.md`.
- **A vendor credit pays down only bills of its own vendor.** Agents may record a memo.
  A person applies or removes it under the payment gate. Live applications reduce the
  derived payable and PO cover, leave at least one cent payable, and require a person
  to release the bill. The memo's unused balance is derived. Unused memos warn on release.
  Applied memos appear on the remittance and post as a non-cash ledger adjustment. See `docs/credits.md`.
- **Where a bill stands is derived, never stored.** `workflow::evaluate` over approvals, signals,
  PO period ends (`wait_until` with `what: "po_period_end"` and `days_after` 0–60, evaluated
  against the company date from `Cx::today` and requiring every live allocated PO to have a `period_end`)
  and the release gives the status every time. Commands check the evaluated status before acting.
  Don't add a `status` column to shortcut this. See `docs/workflows.md`.
- **Bills pin their workflow version.** Workflow rows are never edited, only moved
  proposed → active → superseded (or declined). Editing a vendor's workflow never changes a bill
  already in flight.
- **Workflow rules only add requirements** (`payvy_domain::workflow_rules`, `payvy_domain::vendor_groups`,
  `commands/rules.rs`, `commands/vendor_groups.rs`, migrations 0093 and 0098). Company-wide CEL rules (via the
  `cel` crate, bounded by AST size/depth and iteration budgets, deterministic, no I/O, no clock
  beyond `today`) evaluate over read-only bill/vendor/PO facts and person-only vendor groups (max 50
  live, never deleted/renamed; custom fields stay off-limits, enforced by
  `custom_fields_never_drive_behavior`). The action set (`require_approval`, `wait_until`, `pay_by`,
  `hold_for_person`, `no_transfer`, `flag`) has no allow/skip/bypass; evaluation errors become
  `hold_for_person`, so a broken rule never lets a bill through. Proposals (`rule.propose`, Prepare)
  statically type-check against the fact schema, may carry optional additive group changes
  (`groups: { define, add }` only; removing members and retiring groups stay person-only commands),
  validate group slugs, the 50-live limit including proposed groups, vendor existence/visibility, and
  that every group a rule names exists live or is defined in the proposal, records `base_version_id`
  (the active version at propose time, `null` when none), generate a mechanical
  plain-English reading alongside the proposer's description (plus proposed groups with vendor names),
  and run a read-only 90-day replay with proposed groups applied in memory; `rule.accept`/`rule.decline`
  are person-only Admin; under the rule lock `rule.accept` refuses stale proposals whose `base_version_id`
  differs from the active version (leaving them open to decline), re-validates, and on accept applies
  group definitions, idempotent member additions
  (emitting `vendor_group.defined`/`vendor.group_added` with the accepting person and `proposal_id`),
  and the new rule version in one transaction (group-only proposals with unchanged rules record
  `status = 'accepted'` without creating a new rule version; declining changes no groups). Bills pin
  `bills.rule_set_version_id` at creation (unpinned bills have no rules), `workflow::evaluate` surfaces
  `rule_cause` on derived statuses, and `payments::submit` / `bill.auto_pay` re-check `wait_until`,
  `hold_for_person`, and `no_transfer` under the advisory lock. See `docs/workflow-rules.md`.
- **Writes return the new state and append an event in the same transaction** (`Cx::emit`).
  A write that changes nothing is an error, never a bare success.
- **Money is integer cents.**
- **Row-level security**: every query runs through `Store::begin(org_id)`. New tables get
  `org_id`, `ENABLE` + `FORCE ROW LEVEL SECURITY` and the `org_isolation` policy. The dev
  database role is not a superuser, so RLS is really enforced.
- **The company's time zone decides what day it is.** Use `Cx::today` for calendar rules and
  `Cx::date_of` for the date of an instant. The zone defaults to UTC. An Admin changing it
  changes every date rule immediately, including bills already waiting. NACHA uses US Eastern.
- **The clock** is read only through `AppState::clock` (`Cx::now`), so tests can move time.
- `payvy-domain` stays pure: no I/O, no clock.
- **Documents live in S3-compatible storage** (`payvy-storage`: rusty-s3 signing + reqwest, no
  SDK), keyed by content hash per organization. The type comes from the bytes
  (`documents::check`), never the filename or a claimed content type. Effects outside the
  database are skipped when `cx.preview`; the object is written before the row, so a failed
  transaction leaves only an unreferenced object.
- **Word and Excel invoices become PDFs on the way in** (`documents::sniff_office`,
  server `convert.rs`, `payvy-convert`, migration 0085). A `.docx`/`.xlsx` is a ZIP whose `[Content_Types].xml`
  declares the wordprocessing or spreadsheet main part, again from the bytes; macro-enabled
  and old binary (`.doc`/`.xls`) files are refused and told to send a PDF. Conversion
  normally runs in the separate converter service (`payvy-convert`, `docs/converter.md`):
  Payvy puts the original under a temporary key (`converter-temp/{org}/…`, one top-level
  prefix so a storage lifecycle rule can expire leftovers without reaching `orgs/`; never the
  content-addressed key, so an unscanned file is never where a document row could point),
  signs a two-minute read link for it and a write link for a second temporary key, and calls `POST /convert` inside the
  command's transaction but bounded (at most `PAYVY_OFFICE_CONVERTER_CONCURRENCY`
  calls at once, default 2, a 30-second wait then busy, and the whole exchange gives
  up at 90 seconds; the service's own 75-second deadline is shorter, so its download,
  scan, convert and upload finish or are abandoned first); the service (token in
  constant time, checked before the body is read, never logged; links only `https` on
  its one storage host with an exact port rule, checked before any request,
  resolved-and-checked with `webhooks::refused_ip` — private and loopback storage
  only with `PAYVY_CONVERTER_ALLOW_PRIVATE_STORAGE=true` — and connected to the
  checked address with proxies disabled; redirects never followed; streamed size
  cap) scans with clamd when configured and converts, and answers only a verdict,
  never file bytes or tool output: `failed` is only LibreOffice failing on the file,
  while a refused link, a failed storage transfer or a scanner error is
  `unavailable`, which Payvy maps to `ConvertError::Unavailable` (portal uploads
  then file nothing and count nothing; email keeps the message and records the
  attachment as not read). Payvy reads the PDF back with a capped get, runs
  `documents::check` and the page count, verifies size and SHA-256 against the
  verdict, files it under its own hash and deletes the temporary object on every
  path, along with the temporary original (each removal gives up after ten seconds);
  a failed call leaves no document row. The containment lives in `payvy-convert` with
  LibreOffice (hostile archives refused from the bytes first; cleared environment;
  strict profile; fresh 0700 temp directory removed on every path including a drop;
  process group always killed; bounded concurrency with a busy answer; timed, page-
  and size-limited; macro-free; spreadsheets on the workbook's saved page setup). In
  the service, network isolation for the child is required unless
  `PAYVY_CONVERTER_ALLOW_NETWORK=true`. The local backend stays
  (`PAYVY_OFFICE_CONVERTER` names a LibreOffice program; setting both backends is a
  start-up error; the server image carries no LibreOffice), the clamd client is shared
  from `payvy-convert` (never copied), and conversion is skipped in preview but a
  preview with no converter is refused. The PDF is filed as
  the document; the original is stored under its own hash and recorded on the row
  (`original_kind`/`original_sha256`/`original_filename`/`original_size_bytes`), duplicates
  are caught by the original's hash before converting, and the original is downloaded
  through `/api/documents/{id}/file?original=1` under the same authorization. Unset, Word
  and Excel files are refused as PDFs-and-images only. Tests use a fake converter.
- **Email arrives only through the signed webhook** (`/webhooks/email`, `inbound.rs`), which
  runs the `email.import` command as the agent `email`. Parsing is in `payvy-domain/src/email.rs`;
  the Cloudflare worker (`workers/email-inbound`) only signs and forwards raw bytes. Keep it that
  way so any mail front end works. The worker and server share a signature test vector
  (`inbound::tests`); change both or neither. Outbound mail (sign-in links, later notifications) goes
  through one adapter (`mailer.rs`) with two backends: Cloudflare Email Service's REST API, the
  default we document for self-hosters (same account as inbound), and Amazon SES (API v2, signed
  by `sigv4.rs`, tested against AWS's vector), which hosted Payvy uses. No AWS SDK.
- **Models read, Payvy decides.** A bill's amount is what this invoice charges, never a balance
  carried from earlier invoices. Extraction (`document.extract`, `payvy-extract`) asks the model
  only for what is printed, with amounts as strings. Converting to cents, checking, vendor matching
  and duplicates live in `payvy-domain/src/extraction.rs`, which is pure and tested, so a weaker
  model produces drafts that fail checks, never wrong bills. The same schema goes to both backends
  (Claude Messages API, OpenAI-compatible chat completions); don't add a provider-specific schema.
  An extraction never creates a bill: `bill.create` with `extraction_id` does, and records what was
  corrected. A person's vendor correction can record the printed account number in the same step.
  Agents record account numbers only through `vendor.add_account`.
  A person can also teach a vendor's invoices with grounded `vendor_markers` (`vendor.marker_add`/`vendor.marker_retire` person-only Prepare, `bill.create` `remember_marker`, migration 0090): markers match as whole normalized phrases (or the printed `vendor_name` key) at High confidence, never widen fuzzy name matching, refuse short/numeric/date/amount/generic/own-company/duplicate keys, treat cross-vendor marker or account conflicts as no match with a reason, re-check unmatched inbox documents from stored page text with no new model call, and agents may only list them (`vendor.marker_list`).
  When the prompt or schema changes, run `payvy extract-eval fixtures/invoices`.
- **Vendor page rules hide non-invoice pages only with a person's say-so** (`vendor_page_rules`,
  `vendor.page_rule_add`/`vendor.page_rule_retire`, person-only `Prepare`). Each reading classifies
  pages in `page_kinds` (`invoice`, `credit_memo`, `statement`, `remittance`, `terms`, `cover`, `other`); rules
  allow only `statement`, `remittance`, `terms` and `cover` (never `invoice`, `credit_memo` or `other`, enforced
  at command and DB CHECK). `extraction::invoices` drops groups made solely of non-invoice pages.
  On a plain single-vendor match, `extraction::pages_to_hide_by_rules` hides matching visible pages
  as agent `workflow` only when at least one visible `invoice` page remains, no candidate is in a
  suggested invoice group, and any page a person restored is excluded. Clean readings (all checks
  pass, and in v2 no evidence on hidden pages) are stamped to the new arrangement version; dirty
  readings stay out of date so the background reader re-reads once and stops. See
  `docs/document-pages.md`.
- **Payvy never moves money; the customer's bank does** (`payvy-pay`, `commands/bank.rs`,
  `commands/payments.rs`, `commands/nacha.rs`). For **Mercury**, store only the bank's recipient
  id and last four digits — never an account or routing number. Bank tokens are sealed with
  `PAYVY_SECRETS_KEY` (`secrets.rs`) and never appear in a result or event. The sole storage
  exception is **NACHA file export** (`nacha_originators`, `nacha_recipients`, `nacha_batches`,
  `nacha_download_tickets`): vendor bank account numbers, originator IDs, and exported `.ach`
  files are encrypted via `BankVault` under a dedicated `PAYVY_NACHA_KEY` (distinct from
  `PAYVY_SECRETS_KEY`), recipient rows are immutable in Postgres (`BEFORE UPDATE OR DELETE`
  trigger), sealed `.ach` files are purged 14 days after a batch closes while retaining SHA-256
  and totals, batch status is derived (`BatchStatus::derive`, never stored), downloads go through
  `nacha.batch_download` (single-use 60s ticket) + `POST /api/nacha-batches/download` (JSON body,
  fresh `actor_roles` check, zero business events), NACHA payments (`nacha_batch_id IS NOT NULL`)
  are never polled by `payment_worker`, `payment.refresh`, `payment.recheck`, or Mercury webhooks,
  and raw numbers or file bytes never appear in any result, event, error, or log. Payees are
  proposed by anyone and accepted only by a person,
  and not by the person it came from when someone else can. The one exception is
  deliberate and owner-approved (#234): bank details a vendor contact enters in the
  vendor portal are accepted by that contact, unless the company turns on
  `require_payee_approval` (see the vendor portal rule below).
  Every attempt has a deterministic idempotency key; an unclear answer (`BankError::Unclear`)
  leaves the payment `submitting` to be resent with the same key, never a new one. Only the
  bank's answer marks a released bill paid (`payments::apply`). New banks implement the same
  shape in `payvy-pay`; tests use a fake bank (`tests/payments.rs`), never a real one.
- **A bank's abilities live in one table** (`commands/provider.rs`). Never compare
  `bank_connections.provider` as a string to choose behaviour:
  build `Provider::of(&connection)`, ask `provider::require(c, Capability::…)`, which gives the
  one "not supported by <bank>" error, and match on `Provider` naming every variant (no `_`), so
  a new bank fails to compile until each place answers for it. A new bank adds a variant, its
  row in `Provider::can` and its client calls; it never weakens another bank's checks. See
  "Providers" in `docs/payments.md`.
- **Mercury invitations are non-idempotent.** `vendor.invite_payee` is person-only
  and confirmed. It commits an unknown attempt, its event and the consumed token
  before calling Mercury; a crash or unclear response must never automatically
  resend. This is an intentional two-transaction command. Its preview skips the
  checkpoint and the POST. Completion only proposes a payee (except a portal contact's own invitation, accepted as that contact; see the vendor portal rule); the payment worker checks open invitations every five minutes (`check_invites`), and only a person recovers one by its Mercury ID. Invite error bodies
  and onboarding links must never reach events or logs. See `docs/payments.md`.
- **Several bills can pay as one bank payment; automatic payments never group**
  (`bill.release_together`, person-only Confirmed, migration 0054). Every bill keeps its own
  `payments` row; rows sharing a `payment_groups` row share one bank instruction, one idempotency
  key (`payvy-together-{set hash}-{attempt}`) and one bank answer, and a member's status never
  differs from its group's. Release checks are shared with `bill.release` (`check_pay_step`,
  `check_release_duties`, `bank_target`), never copied; grouping refuses cards on file, outside
  declarations and live payments, takes bills in sorted id order under the advisory lock, and
  the confirm token binds the sorted set. One remittance per group. See `docs/payments.md`.
- **Auto-pay is pre-authorization, not a bypass.** `bill.auto_pay` (the payment worker runs it as
  agent `workflow`) pays only `ready_to_pay` bills, only through the vendor's preferred bank or
  else the default (never another), only to an accepted payee there,
  via the same `payments::submit`. A payment that doesn't go sets `bills.release_by_person`, which
  turns the auto pay step into `awaiting_release` (`workflow::Facts`); auto-pay never retries.
  Above the auto-pay limit (`auto_pay_limits`: the company's, default $5,000, never unlimited;
  a vendor's own overrides it either way) the step is `awaiting_release` with a reason naming
  which limit applied, and `payments::submit` checks the limit again under its advisory lock
  before sending; every limit change takes that lock. Anything that raises the limit in force for
  some bill is confirmed (`auto_pay.raise_limit`), the rest routine; both are person-only. Don't
  add a way around it for automatic payments.
- **Typed bank details pass through.** `vendor.create_recipient` (person-only, confirmed) sends
  account and routing numbers to Mercury, or to Airwallex as a beneficiary, and keeps only the
  recipient id and last four (Airwallex: plus the fingerprint); never put them in a result, event,
  error or log (`payvy_pay::redact_numbers`; `NewBeneficiary`'s `Debug` shows paths only). It
  never retries a POST. Airwallex's fields come from its form schema (`bank.recipient_form`,
  cached a month per connection and scenario in `commands/airwallex_beneficiaries.rs`), never a
  hand-made form per country; the preview validates (creates nothing) and Beneficiaries Write is
  `unknown` until first answered, then `allowed`/`refused`.
- **Mercury webhooks are nudges, not truth.** `bank.connect` registers one (`PAYVY_WEBHOOK_URL`,
  production only, never fails the connection); `mercury_webhook.rs` verifies `Mercury-Signature`
  and then runs `payment.refresh`, which asks Mercury. Never take a payment's state from the payload.
- **Vendor/company cases are enumerated policies, never core code** (`vendor_po_policies`,
  `po.policy_get`/`po.policy_set`, person-only Admin). Each change is a new immutable
  version; bills pin the version at creation (`bills.policy_version_id`), so a change
  never rewrites a bill in flight, and no pin reads the defaults (flag; do not silently
  match). First policy: `over_period` (`flag_only` default; `require_full_cover` makes
  out-of-period allocations not count as covering). A partly covered bill is
  `over_available` when no active PO has room for the rest, else `uncovered`; caps are
  unchanged. A PO can be suspended (`po.suspend`/`po.reactivate`, person-only Admin):
  allocations stand, new ones refused, its bills carry `suspended_po` until reactivated
  or overridden. Agents may not set policy, except `period_rule` (nearest_start): an agent
  may set only that field, with a reason, and naming any other policy refuses the call.
  See `docs/purchase-orders.md`.
- **An overridden bill never auto-pays.** A bill payable only because of overrides
  (`Facts::payable_by_override`, computed from `bill_exceptions` + valid overrides)
  evaluates to `awaiting_release` with a reason, never `ready_to_pay`, at any
  workflow's automatic pay step — so the payment worker never picks it up and no
  retry loop exists. Someone other than the overrider releases it (`bill.release`).
- **Automatic PO matching takes only a plain answer** (`purchase_orders::auto_match`,
  `auto_match_bill`). A bill's printed PO number, else its service address in
  period, must name exactly one active PO of its vendor whose unbilled amount
  (never the allowance) covers the whole bill. A printed PO number naming no
  PO, or only POs at another street than the invoice prints, is set aside for
  the address (a vendor's or site's own reference never is); several POs in
  period at the address are settled only by exactly one whose unbilled amount
  is the bill. Under the pinned `period_rule`
  policy `nearest_start` (never the default, never a guess), the identifier
  narrows to the PO whose period starts nearest the invoice date among those
  that can take it (14 days' lead), with no tie-break and no fall-through. It runs on `bill.create` and when
  a PO becomes active or is resent, reserves only, and is recorded as agent
  `workflow`. Under the pinned `matching` policy (`plain` / `suggest` default /
  `auto`), a model may locate verbatim printed text on the invoice
  (`po.match_suggest`), which Payvy grounds against the document text and checks
  with the exact same plain `auto_match` rule (`check_located_hints`); unverified
  or conflicting locations never reserve automatically, and the rule is never
  widened to guess (fuzzy text, partial cover, nearest address). Anything less
  plain stays for a person (`po.suggestion_accept` / `po.suggestion_reject`). See
  `docs/purchase-orders.md`.
- **A bill that doesn't match says why, and a person's match teaches the vendor.**
  Before automatic matching (`place_bill`, `po.match_retry`), missing `po_reference` or
  `service_address` hints are copied from the bill's stored reading (`bill.po_hints_filled`,
  never overwriting existing hints). Every open, unmatched bill whose vendor has active POs
  carries a pure `diagnosis` (`payvy_domain::purchase_orders::diagnose_auto_match`) explaining why
  it didn't match. When a person matches by hand (`po.match_apply` with optional `evidence`, or
  person-only `po.match_tag`), quotes that normalize (`reference_key`/`street_key`) to an
  allocated PO's own identifiers are grounded against the document text, fill NULL bill hints,
  and are saved in `vendor_field_examples` (`po.example_retire` retires wrong ones). See
  `docs/purchase-orders.md`.
- **Sites group recurring service at an address.** A bill derives its site from unanimous
  live PO allocations. An invoice can offer site creation, which always requires an explicit action.
  A site's address only explains PO matching; its vendor reference is an identifier
  of the site's POs in `auto_match` (exact key, unless two live sites share it), learned from
  a person's grounded hand-match quote or set with `site.update`, either of which retries the
  vendor's waiting bills. Cards resolve by PO scope,
  then site scope, then general. Site expectations flag by default. Only a person sets card
  scopes or enforces site findings through the pinned PO policy. See `docs/sites.md`.
- **A card on file is charged by the vendor, never paid by Payvy** (`payvy-pay`'s `CardClient`,
  `commands/cards.rs`, `payvy_domain::cards`). Both Mercury and Airwallex Issuing hold
  `Capability::Cards`; every card command picks its client from the card's own connection
  (`live_paying_connection_by_id`) and matches on `Provider` naming every variant. A person links
  the company's cards to a vendor (`vendor.link_card`, `vendor.card_set_pos`; the bank's card id
  and last four only — never call Airwallex `/details` or request card numbers, CVVs or PAN tokens,
  guarded by test; several cards per vendor, one vendor per card, each general or scoped to its
  POs/sites). A bill resolves to one card by its POs, then site, then general (`cards::resolve`);
  ambiguous bills wait for a person and never transfer. Releasing a resolved bill sends no
  transfer. `card.sync` pairs per card (Mercury transactions; Airwallex `card_transactions` keyed
  by `lifecycle_id` for debits and separately for `CREDIT` refunds); one charge may pay several
  bills only by an exact, unique set of released bills (`plain_set_matches`, 2–12 bills, ≤20
  candidates) or a person's choice (`card.match_charge` with `bill_ids`), and a receipt files with
  its charge (`card.attach_receipt`, `documents.receipt_charge_id`) only on a plain answer
  (`plain_receipt_charge`, within 3 days). Issuing a virtual card (`vendor.issue_card`) is
  person-only and confirmed: record an unknown attempt and consume the token before the bank POST
  (sending the attempt key as Airwallex `request_id`). Recovery selects or looks up the existing
  card without creating again. Airwallex delegate cardholders (`bank.create_cardholder`) are
  person-only and store only their id. A reversed charge reopens every bill it paid. A person
  decides the rest. See `docs/cards.md`.
- **Per-bill card room belongs to released bills.** Each provider computes its absolute limit with
  its own pure rule over payable amounts:
  - **Mercury** (`cards::funding_target`, yearly `Interval::Yearly` 365-day rolling window): a paid
    amount stays counted for a year at Mercury, and an offset leaving the window is lowered by
    Payvy's boundary sync; if that sync is late, that amount can become chargeable. Charges paired
    to a release, charges resolved by a person once posted, or charges authorized before
    `per_bill_since` once posted offset spend in the window (a charge paired to a release keeps its
    offset while pending); an unresolved charge made since then reduces room until a person resolves
    it, even after it leaves the window. The limit is waiting + offsets in the window − expired
    unresolved, and `chargeable_cents` is that limit minus the spend the bank counts in the window
    (every pending or posted charge there), floored at zero. A pending charge from before following
    bills, or a pending dismissed charge, uses room until it posts, because it is counted but not
    offset, so dismissing does not restore room at once while pending. Posted refunds reduce the
    offsets (floored at zero) without reducing the counted spend, so they reduce the chargeable room
    too. Payvy assumes Mercury's window spend never goes below zero.
  - **Airwallex** (`cards::airwallex_funding_target`, lifetime `Interval::AllTime` limit): no
    rolling window; pending holds and cleared debits decrease `remaining`, while reversals,
    expirations and `CREDIT` refunds restore `remaining`. The limit is waiting payable amounts +
    lifetime offsets − posted refunds (floored at zero, or current net spend when nothing is
    waiting), so a release raises it, a paired charge leaves it unchanged, a refund does not create
    extra room, and an unresolved stray eats room dollar-for-dollar. After every limit change and
    reconciliation, Payvy re-reads `remaining` from `/limits` and records `card.limit_mismatch` for
    a person if it differs from `chargeable_cents` rather than guessing.
  Stopping and restarting bill-following resets `per_bill_since`, so unresolved strays from the
  earlier period count as prior history. Persist the unknown absolute-limit instruction before
  calling the bank, and reconcile its answer under the payment gate. Card authorizations in tests
  use the local fakes.
- **A payment declared outside Payvy blocks the bill, and a person's release settles it.**
  `po.declare_paid` records an outside payment on an active or suspended PO (`po_outside_payments`;
  a person passes `po_id`, the standing-authorization source key passes `external_source` +
  `external_id`, never store card/account/routing numbers in `reference`). A live declaration pairs
  strictly one-to-one with an open bill allocated to that PO by exact amount (and normalized
  `invoice_number` when given, `payvy_domain::purchase_orders::plain_outside_matches`). Paired and
  ambiguous bills evaluate to `awaiting_release` at automatic pay steps (`workflow::Facts`),
  `bill.release` refuses a paired bill while its declaration is not yet effective (even with
  `pay_elsewhere`), sends no transfer and settles immediately once effective, warns on ambiguous
  POs, and `payments::submit` re-checks under an advisory lock. A bill already `Released` before
  the declaration settles when the declaration becomes effective (skipping if a live bank payment
  exists). Settlement goes through `on_outside_payment` (`via: "declaration"`), and effectiveness
  requires confirmation by someone else (`po.confirm_paid`, person-only) or the source key under
  the pinned `paid_outside: accept_from_source` policy. `po.withdraw_paid` (person-only) withdraws
  before settlement. See `docs/purchase-orders.md`.
- **Customer funding is recorded on the PO, never worked out from amounts** (`po_funding`,
  migrations 0052 and 0091, `po.declare_funded`/`po.withdraw_funded`). Status is `full` (settled),
  `held` (secured, not yet settled: card authorization, pending ACH, escrow, payment hold), or
  `partial`; `held -> full` is an upgrade, and `full -> held` or `full/held -> partial` is a
  downgrade (`downgraded_at`). The pinned PO policy `funding_counts` (`vendor_po_policies`,
  company default or per vendor, person-only Admin, versioned and pinned on bills like the rest)
  decides what counts: `settled` (default, and what unpinned bills read) requires a live `full`
  row, while `held` accepts a live `held` or `full` row (`require_funding` still decides whether
  funding is required). A bill is funded by its `customer_funded` signal or when every PO it is
  allocated on satisfies its pinned `funding_counts` policy — one pure rule per level
  (`payvy_domain::purchase_orders::{po_funded, bill_funded}`) and one server helper
  (`bill_customer_funded`) behind the exception, the `wait_for` fact, reads and the payment gate.
  `received_cents`/`due_cents` are the customer's money and are never compared with PO or bill
  amounts. The source key records and withdraws for its own POs (withdrawing only ever stops a
  payment); a withdrawn `event_key` is never revived, and an exact repeat answers
  `po_funding_unchanged:`. Funding commands take the payment gate's advisory lock before the PO
  row, and `payments::submit` and per-bill card release re-check the helper under it (an
  override-permitted funding exception was released knowingly and is honoured). For a bill
  released to a per-bill card on file whose PO funding drops below its pinned policy before the
  vendor charges it (no paired non-reversed charge), Payvy recalls the release under the payment
  gate lock, records an append-only `card_funding_recalls` fact (`card.funding_recalled`), and
  lowers the card limit via the unknown-instruction-first path; where the bill stands stays
  derived (`workflow::evaluate` puts it in `awaiting_release` with a reason naming the lost
  funding, and auto-pay never retries). After a paired charge, or for bank payments, withdrawal
  reverses nothing: the derived `funding_withdrawn` notice shows while the bill stands
  released/paid, requires funding, is unfunded under its pinned policy, was not override-permitted,
  and funding was taken away after the release (switching the requirement on later is not a
  withdrawal). See `docs/purchase-orders.md` and `docs/cards.md`.
- **Quantity matching is cumulative, exact, and policy-gated** (`payvy-domain/src/quantity.rs`).
  Bill lines carry quantity/unit/unit-price as printed (extraction details, invoice review,
  or `bill.create`); a bill line maps to a PO line by normalized description (+unit when
  both state one) — unmatched/ambiguous are findings, never silent mappings. Quantities are
  exact micro-units, rates exact to the cent: over-ordered is `quantity_over`, a cent off
  the PO rate is `rate_mismatch`. The registry's `quantity_matching` policy (pinned like
  the rest) is `flag_only` by default and `enforce` to block payment. Amount-only lines
  are never quantity-checked. See `docs/purchase-orders.md`.
- **Several paying banks at once; one is the default** (#242, migration 0086). Connecting a
  bank adds it (the first live paying connection is the default, `bank.set_default` person-only
  Admin); only the same account again (provider, environment, account) replaces its connection.
  Never assume one live paying connection: a command that needs a capability names a
  `connection_id` or uses `bank::pick` (default when it can, else the oldest that can), and a row
  tied to a connection (payee, invitation, card, held portal details, payment) is checked against
  *its* connection being live (`live_paying_connection_by_id`). One accepted payee per vendor
  per connection; accepting supersedes only that bank's. Release pays through the vendor's
  preferred bank (`vendor.set_preferred_bank`, person-only Pay) when it holds the vendor's payee,
  else the default, else any bank that does (`bills::bank_routes`); the preview shows
  `pays_through`/`bank_choices` and `connection_id` overrides. A pay-together group is one bank,
  never split. Auto-pay uses the preferred bank, then the default, and never switches banks: the
  bill waits for a person with a reason (`Facts::auto_pay_bank`). Disconnecting affects only that
  connection's payees and cards and clears vendors' preference for it. See `docs/payments.md`.
- **Rho is a read-only connection** (`payvy-pay`'s `Rho`, mode `read_only`): it coexists with
  the paying banks (any number of live paying connections, plus one read-only connection per
  provider), its client has no pay method, and `bill.release` with only Rho behaves exactly
  as with no paying bank — paid elsewhere, then `bill.mark_paid`. Never route a payment,
  recipient or payee through it; tests use a fake Rho (`tests/rho.rs`), never a real one.
- **Airwallex pays by beneficiary** (`commands/airwallex.rs`, mode `api`): the rail is the
  saved beneficiary's, never sent with a transfer; the accepted beneficiary's fingerprint is
  re-read at preview and commit, and a change blocks paying until the payee is accepted again.
  A transfer's `request_id` is the attempt key, looked up in Airwallex before every create
  (it forgets keys after 7 days); a found transfer or a `request_id_duplicate` is adopted only when
  beneficiary, amount and currencies match, and after 24h Payvy only looks transfers up, never
  creates. Client ID and key are sealed together; tests use a fake (`tests/airwallex.rs`).
- **Airwallex webhooks are nudges, not truth** (`airwallex_webhook.rs`, migration 0075):
  `POST /webhooks/airwallex/{connection}` verifies every delivery with
  `payvy_pay::airwallex::verify_webhook` (5-minute tolerance, constant-time compare)
  against the endpoint secret a person pasted (`bank.airwallex_webhook_secret`, person-only,
  sealed like the key, never in a result, event, error or log). Bad signature, old timestamp
  and unknown connection get the same refusal and change nothing. Verified event ids are
  stored once (`airwallex_webhook_events`), so repeats and out-of-order deliveries are
  harmless; a `payout.transfer.*` event only runs `payment.refresh` as agent `bank` for the
  payment whose `transaction_id` or `request_id` matches, an `issuing.card_transaction.*` event
  only runs `card.sync` as agent `bank` for that card (never taking amounts or statuses from the
  payload), and an unknown transfer or card is accepted and ignored. `bank.get` shows only when
  the last verified event arrived. Polling remains and stays correct without webhooks.
- **Ramp is setup-only** (`mode: setup`): no payment submission or auto-pay. Its
  independent checker runs `bank.maintain` for an already-authorized grant.
  Renewals serialize per grant, then recheck under the bank lock after HTTP. Never
  hold the company bank lock or connection row lock during maintenance HTTP. Discard
  late results for changed/retired connections. Retain the original refresh expiry,
  and persist health/backoff even when the provider fails. Five transient failures
  pause automatic attempts; only person-only `bank.renew` resumes after cooldown.
  Rejected grants require reconnecting. Never clear a person-only gate to renew,
  and never put credentials or provider response bodies in health, events or logs.
- **The web app (`web/`) is one more caller of the commands.** Vite, React 19 and Astryx
  (`@astryxdesign/*`, exact versions pinned; it is in beta). It calls `/api/commands/{name}` with
  the session cookie and the `x-payvy-client` header, which the server requires for cookie
  sign-in so a cross-site form can't use the cookie. Inputs are typed from the registry:
  after changing a command's schema, run `pnpm --dir web gen:api` and commit
  `web/src/api/commands.{json,gen.ts}`. Nothing in the app may write around a command, and
  anything an agent can't do in the API, the app can't do for an agent either. Use Astryx
  components before writing CSS; `pnpm --dir web astryx component <Name> --dense` shows one.
  The workflow builder (`web/src/workflows`) lives on each vendor's page (`/vendors/:id`) for its
  own workflow and on `/workflows` for the default, which also lists the vendors that differ. It
  edits the same steps the server
  evaluates and saves through `workflow.propose` then `workflow.accept`, so a person's edit is
  on the record like an agent's. Its checks (`problems` in `web/src/workflow.ts`) mirror
  `Workflow::validate` for quick feedback; change both together, and the server still decides.
  Workflows are one line of steps, so the chart is CSS, not a graph library.
- **Company roles authorize every person command** (registry `permission`, `actor_roles`).
  Admin is full access, not a workflow bypass. AP clerk, Approver, and Payment releaser
  combine. Read roles on every invocation, including confirmed commits; never trust UI
  capabilities or an actor name as authorization. Membership/role changes take the roles
  lock before checking the caller, protect the last sign-in admin, and emit old/new roles.
  Removing someone revokes their person keys as well as sessions. Agent person-only gates
  remain unchanged. See `docs/roles.md` for migration and operator recovery.
- **Requests are company-wide intake, decided like bills** (`payvy_domain::requests`,
  `commands/requests.rs`, migration 0049). Request workflows are immutable versions an Admin
  saves (`request_workflow.save`); a request pins its version at creation. Agents with prepare
  scope draft whole workflows as proposals (`request_workflow.propose`, migration 0051) that an
  Admin accepts or declines (`request_workflow.accept`/`decline`, person-only); acceptance
  re-validates and creates the version through save's transaction, and declines burn no
  version number. `save`/`archive` stay person-only, and proposals are hidden from
  VendorOwner-only callers. Where a request
  stands is derived (`requests::evaluate` over `request_approvals` of the current revision);
  `lifecycle` records only what a person did (submit, send back, decline, withdraw, complete),
  and a send-back starts a new revision whose approvals start over. Submit, approve, send back,
  decline and complete are person-only; agents draft. Whoever asked for or owns a request never
  reviews it. A request never asks for bank details (`Core` refuses unknown fields; `validate`
  refuses bank words in custom fields): completing a new vendor hands off to
  `vendor.invite_payee`. The Vendor owner role (`Role::reads_company` is false) sees only
  vendors whose `owner_actor` it is and requests it is party to; every company read needs
  `Permission::Read`, which it lacks. See `docs/requests.md`.
- **Custom fields never drive Payvy behaviour** (`payvy_domain::custom_fields`,
  `commands/custom_fields.rs`, migration 0061). Defined per company (max 30 live, Admin
  person-only, never deleted, choice values added/retired never renamed) and stored on the
  entity (`bills.custom`, `vendors.custom`, existing `purchase_orders.metadata`). No workflow,
  approval, matching, card, limit, or payment code may read a custom field (enforced by
  `custom_fields_never_drive_behavior`). Bank words (`requests::mentions_bank`) and
  account/card number patterns are refused at define and write. `required` applies only to
  person saves and never blocks agents, PO senders (`po.upsert`), email import, extraction, or
  payments. PO sender metadata is never refused by custom field definitions; mismatched values
  show as unrecognised and undefined keys stay in `other_metadata`. Filtering uses 3 static SQL
  slots (`custom`) plus `q` on `text` fields; Vendor owners see only vendor definitions and
  custom values on their own vendors. See `docs/custom-fields.md`.
- **Outgoing webhooks are nudges, not truth** (`webhook.*`, Admin person-only, migration 0058,
  `webhook_worker`). A delivery lists event ids and kinds only — never payloads — signed with
  HMAC-SHA256 in Mercury's header shape against a sealed secret shown once (24h overlap on
  rotation). Only a 2xx advances `delivered_through_id`, so retries cover the same events plus
  newer ones; backoff 1m→6h, then `failing` after 24h until an Admin resumes from the cursor.
  The worker claims with `FOR UPDATE SKIP LOCKED`, commits the `sending` row, sends with no lock
  held, and records in a new transaction; a result for an endpoint changed meanwhile moves no
  cursor. Addresses are https-only and re-resolve-and-check at every delivery, connecting to the
  checked address (`payvy_domain::webhooks::refused_ip`). See `docs/webhooks.md`.
- **Workflow emails are a durable outbox, not approvals** (`notification.*`, `notification_worker`).
  Company opt-in, current roles, pinned workflow, and duties determine recipients; recheck before
  claiming. Commit `sending` before non-idempotent provider HTTP, release all business locks,
  and never replay unknown delivery. Only explicit rate limits get bounded retries. Preview
  never sends. Initial notices and capped approval reminders are unique by bill/step/person/
  ordinal. Sender response bodies must never enter history or events. See `docs/notifications.md`.
  Requests use the same discipline in their own outbox (`request_notification.*`,
  `request_notifications`, migration 0063): one function (`requests::notice_targets`) decides
  recipients for queueing and delivery; the worker reconciles only open requests, and
  `completed`/`declined` notices are queued only in the closing transaction (never backfilled,
  never failing the close). Emails never carry duplicates, payment details or custom answers.
- **Remittance emails go only to an address a person set** (`remittance.*`, `vendor.set_remittance_*`,
  migration 0045). One per payment, queued when the bill is recorded paid — bank-sent, card
  charge, or paid another way — never at release or preview, and never to the vendor's contact
  email (agents and extraction can write that). A person's untick at payment time is kept on
  the payment (bank: `payments`, card: `card_charges`) and honoured whenever it settles; the
  worker rechecks switch, override and address before claiming, with the workflow notices'
  discipline. No account digits, anchors or ids in the mail. A company may print the portal
  address in the footer as text (`show_address_on_remittances`, off by default); the mail
  still has no anchor. See `docs/notifications.md`.
- **Hosted plans are entitlements the core enforces** (`entitlements.rs`, `org_entitlements`,
  docs/hosted.md). `PAYVY_HOSTED=true` (needs `PAYVY_OPERATOR_KEY`) gates `reader` before every
  paid model call and `payments` before every new bank payment (`Cx::require`); no stored row
  is provisional (both off). Only the operator's `entitlement.set` changes one, with a strictly
  higher version. A lapse never stops reading, refresh/webhooks, a `submitting` resend,
  `pay_elsewhere` + `bill.mark_paid`, or ledger posting. Self-hosted never checks. Prices and
  Stripe live in the private management app, never here.
- **People sign in with a link sent by email** (`auth.rs`, `people` table). No passwords. The
  token travels after `#` and is posted by the app, so mail scanners can't use it up; only
  hashes of link and session tokens are stored; asking for a link answers the same for unknown
  addresses. A person signs in as the actor of the same name, with a person key's rights.
  A link proves the address, not a company (`email_proofs`): one link however many companies
  the address is in. Opening it signs in to the only company, or to the one it was sent for
  (`org.create` with `send_sign_in_link`); otherwise it returns a ten-minute choice ticket and
  the address's companies. Choosing and switching (`/auth/session/choose`, `/switch`) check
  membership at that moment; a session is always one company's.
  Outbound mail goes through `mailer.rs` (Cloudflare Email Service, or the log in development).
  The words are in `emails.rs`: text that is complete on its own plus an HTML part (inline
  styles, nothing fetched, everything a person typed escaped). A newly created company's first
  Admin gets the welcome instead of the sign-in mail (`org.create` with `send_sign_in_link`),
  with the operator's optional `welcome_note`; the core's own text never names a price, plan,
  trial or site. An Admin's invitation (`person.add` with `send_invitation`, `person.invite`,
  migration 0064) says who added someone and how to sign in and carries no token: it never
  expires and opening it proves nothing. It is queued on the command (`Cx::mail_after_commit`)
  and sent in the background only after the commit, never in preview. Whether someone has
  signed in is read from `sessions`, never stored.
- **The vendor portal is its own world** (`portal.rs`, `commands/vendor_contacts.rs`,
  `commands/portal_commands.rs`, `payvy_store::portal`, migration 0071). Only a person adds,
  removes or invites a vendor contact (`vendor.contact_*`, `vendor.portal_invite`, person-only);
  a contact is never taken from `vendors.email`. A portal session (`payvy_portal_session`, path
  `/portal`, 12h, 1h idle, hashes only, carries `(org, vendor, contact)` only) acts as
  `vendor_contact:<id>` (`ActorKind::VendorContact`), which runs only `portal.*`
  (`Permission::Portal`, granted by no role), and nobody else runs `portal.*` (a person's
  read-only preview, below, is the one exception) — enforced at the
  top of `commands::run` and in `permissions::allowed`. The portal cookie authenticates only
  `/portal/api` and `/portal/auth`; company credentials never authenticate those. Every portal
  read goes through `payvy_store::portal::scope(tx, org, vendor, contact)` and is a method on the
  scope it returns, binding org and vendor. `portal.invoice` takes an id, and a foreign id is
  not found, the same answer as a missing one. The public status
  (`payvy_domain::portal_invoice`, migration 0075) is `workflow::evaluate` mapped onto a fixed
  vocabulary and never carries an approver, a step, a hold reason, or any other internal field.
  Due dates appear only when `show_due_dates` is on (off by default) and are a due date, not a
  promised payment date. A payment appears on `portal.payments`, `portal.payment` and
  `portal.payment_pdf` once the bank has sent it, a card charge has posted, or it was recorded
  paid another way. A payment still submitting or pending stays off that list and the invoice
  shows Scheduled. The vendor sees the amount, date, method, last four, bank memo, invoices
  covered, and what a dispute or credit withheld, and a returned payment is marked returned.
  Approver names, internal notes, rejection or dispute reasons, bank ids and failure text are
  not included. A portal read includes a custom field only when that field is marked
  vendor-visible; custom fields still never drive behaviour. Asking for a link
  answers the same for any address and is rate-limited per address and client. Company-side
  settings are `vendor_portal.*` (off by default; off ends every session and link). Agents
  never email a vendor. See `docs/vendor-portal.md`.
- **The only company text a vendor sees is written for the vendor** (`bill_messages`,
  `bill.dispute`'s `vendor_note`, migration 0081). What a person types on `bill.reject`,
  `bill.void`, or a dispute's `reason` is internal and is never copied into a message, a
  vendor note, a portal response, or a remittance. A message (`bill.message_send`, person-only;
  an agent may only `bill.message_draft`) and `vendor_note` are the exceptions, each stored as
  text. A vendor's reply is untrusted text too: stored as written, shown escaped, never
  interpreted. An open question is the latest `bill_messages` row on the bill having direction
  `to_vendor`; that drives the portal's `question` flag ("Needs your attention"), as does an
  open dispute. The notice email names the company and the invoice and links to the portal
  sign-in page; it does not contain the message, and a cancelled notice is not sent later.
  See `docs/vendor-portal.md`.
- **Portal payment details are accepted by the vendor contact unless the company requires a
  person** (`commands/portal_payee.rs`, `payvy_domain::portal_payee`, migrations 0083, 0084).
  A submission becomes a payee proposal with origin `vendor_contact:<id>`. With
  `require_payee_approval` off (the default, `vendor_portal.configure`, person-only), it is
  accepted in the same transaction by that contact: `bank::accept_proposal` with
  `Acceptor::VendorContact`, which deliberately skips the two-person rule
  (`check_payee_accept`) — nobody at the company accepts, the setting is the authority. The
  `vendor.payee_accepted` event's actor is the contact, with `auto_accepted: true`; the change
  email always goes (no opt-out), and Waiting on you shows "<vendor> changed where it is paid"
  with old and new last four (`payee_change_notices`) until a person marks it seen
  (`vendor.acknowledge_payee_change`). It needs the portal on and able to email, and the
  contact still live; otherwise a person accepts. With the setting on, a person accepts
  (`vendor.accept_payee`, `vendor.accept_portal_details`). Payments already released keep
  their payee. Mercury: the contact's own Mercury invitation (`payee_invites::start`/`send`,
  never resent); the invitation checker proposes, and accepts as the contact. Airwallex: its
  form's values validated, sealed under `PAYVY_SECRETS_KEY` (purpose
  `portal_payment_details:<id>`); only the display, last four and fingerprint are clear. The
  beneficiary is created from them (#213) on submission, or when a person accepts them:
  `details::take_sealed` reads and deletes the sealed values and records `create_attempt =
  'sending'`, committed before the one create POST, so a crash or an unclear answer never sends
  them again (`unclear` waits in Waiting on you for a person to look in Airwallex; a refusal
  closes the submission as `refused`). Otherwise the sealed values are deleted whenever the
  submission closes (declined, replaced, 30 days, or a payee with the same fingerprint is
  accepted). Every accepted payee emails the vendor's other portal contacts and remittance
  address a link-free change notice; a person may untick it, a contact's own change can't.
  Three a day per vendor.
- **A vendor's API key is read-only and belongs to one vendor** (`vendor_api_keys`,
  `commands/vendor_api_keys.rs`, migration 0082). A signed-in contact creates and revokes its
  vendor's keys in the portal (`portal.key_create`/`portal.key_list`/`portal.key_revoke`); the
  company lists them on the vendor page and a person revokes (`vendor.key_list`/`vendor.key_revoke`).
  Only a hash is stored, the secret (`pvk_<org>_<secret>`, the company id in plain text so the
  lookup opens that company's RLS scope) is shown once, and it never appears in a later result,
  event, error or log. The key actor (`vendor_key:<id>`, `ActorKind::VendorKey`) runs only the
  commands listed in `payvy_domain::commands::VENDOR_KEY_COMMANDS` (portal reads of invoices and
  payments; a new portal command reaches no key until listed, and never add a write), only on
  `/portal/api/commands` and `/mcp`, never on a company route, and every read re-checks it through
  `portal::scope_for_key`. Keys expire (a year at most), a completed read appends
  `vendor_api_key.used` under the key's actor at most once an hour per key and command, calls are rate-limited per key, and removing the
  contact, stopping its access or turning the portal off revokes its keys in the same
  transaction, for good. Create and revoke emit `vendor_api_key.*` events in the same
  transaction; a no-op revoke is an error. See `docs/vendor-portal.md`.
- **A portal preview is the person, read-only, never a vendor contact** (`commands/portal_preview.rs`,
  `vendor.portal_preview`, person-only, `Permission::Request` + `visible_vendor`). Opening one emits
  `vendor.portal_previewed` and returns a 30-minute ticket (a confirm token over person + vendor,
  not stored) that the company command route takes in `x-payvy-portal-preview`; it makes no
  session, cookie or contact row, and works with no contacts and the portal off. The previewing
  person (`Actor::previewing`, people only) runs exactly the portal reads in
  `payvy_domain::commands::PORTAL_PREVIEW_COMMANDS`, through the same handlers and serializers as
  a contact, scoped by `portal::scope_for_preview` after `visible_vendor`; every other portal
  command answers "Preview is read-only" in `commands::run`, previewed or committed. A new portal
  command is not previewable until listed, and never list a write. Preview reads emit nothing and
  touch no key, session or upload count; nothing is "yours". The UI's disabled buttons are a
  courtesy, never the gate. See "Viewing a vendor's portal" in `docs/vendor-portal.md`.
- **The README compares Payvy with Bill.com.** Keep every Bill.com figure sourced and dated, and
  keep the "what Bill.com has that Payvy doesn't" list honest.
- SQL is static strings (`concat!` with the column macros); sqlx 0.9 refuses runtime-built SQL.

## Running

```bash
docker compose up -d                      # Postgres on :5446, SeaweedFS (S3) on :8336
echo 's3.bucket.create -name payvy-dev' | docker compose exec -T s3 weed shell  # once; then
                                          # docker compose restart s3 (SeaweedFS takes uploads to a
                                          # missing bucket and then 404s every download)
cp .env.example .env                      # set PAYVY_API_KEY
set -a; . ./.env; set +a
cargo test                                # integration tests need PAYVY_TEST_* from .env
cargo run -- serve                        # http://127.0.0.1:7430, MCP at /mcp
cargo run -- person add --email you@example.com --name You --actor robert --roles admin
cargo run -- key create --actor robert --kind person        # optional API access for that person
pnpm install                              # once: the web app and the email worker
pnpm web                                  # the app on http://127.0.0.1:5173; the sign-in link
                                          # is printed in the server's log
pnpm e2e                                  # builds both, then the browser tests (web/e2e)
```

Before committing: `cargo clippy --all-targets -- -D warnings && cargo fmt --all -- --check`,
and `pnpm -r check` when `web/` or `workers/` changed.

### End-to-end tests (`web/e2e`)

Playwright drives the built app on the real server (`target/debug/payvy`) against a fresh
database it drops afterwards, and a per-lane bucket in the compose SeaweedFS. `pnpm e2e` runs
three parallel lanes by default (`scripts/e2e-parallel.mjs`, `E2E_LANES` overrides): each lane
is a complete isolated invocation with its own server (ports 17431+lane×10), database, bucket,
fake bank/model and server log, sharded with `--shard`, so no test sees another lane's company,
sign-in links or bank state; every database and bucket is dropped afterwards. A plain
`playwright test` (or `e2e:only`) is the single-lane layout on port 7431 with the `payvy-e2e`
bucket. Debug builds only: `POST /debug/tick-webhooks` ticks the webhook worker so a spec can
drive it instead of waiting for its pass; a release build never registers the route. Nothing
else is mocked except the model and the banks: `fake-model.ts` answers as an OpenAI-compatible API
with what each fixture invoice prints, so extraction, checks and vendor matching run for real;
`fake-bank.ts` stands in for Mercury and Rho, reached only through sandbox connections
(`PAYVY_MERCURY_SANDBOX_URL`, `PAYVY_RHO_SANDBOX_URL`, accepted only by debug builds and only on
`http://127.0.0.1`; production connections always go to the real bank). Sign-in
links are read from the server log (no mailer configured), so the tests sign in as a person
does. Setup data is made through the command API with an agent key; what only a person may do
(accept, approve, release, reject) is done in the browser. Run them when a change touches the
web app or a command it uses. First time: `pnpm --dir web exec playwright install chromium`.
`pnpm --dir web e2e:only` reruns without rebuilding.

The bank tests (`bank.spec.ts`, `payee-invite.spec.ts`) need no documents:
`PAYVY_E2E_BANK_ONLY=true pnpm --dir web e2e:only payee-invite.spec.ts bank.spec.ts` runs them
without S3; the full suite still needs the document store. It creates its own
database like the other browser tests. Never use production bank credentials.
