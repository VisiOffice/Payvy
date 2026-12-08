# Vendor documents

Tax forms (W-9, W-8), certificates of insurance (COI), contracts, order forms, SOWs, and other paperwork filed on a vendor (`vendor_documents`, `vendor_document_requests`, `vendor_tax_ids`, migration 0072).

This covers the company-side workflow: people and agents file paperwork on a vendor, and people review, request, and maintain it from the vendor page. Vendor portal uploads, emailed document requests, and expiry reminder emails arrive with the vendor portal.

## Filing without entering the invoice inbox

Filing a vendor document follows the two-step upload-and-attach pattern used by supporting documents (`docs/document-pages.md`), while keeping vendor paperwork completely separate from invoices:

1. **Upload** with `document.upload` passing `vendor_document: true` (routine, `Permission::Prepare`, people and agents). The file's type is verified from its bytes (`documents::check`: PDF or image, up to 25 MB), written to object storage by content hash, and stored in `documents` with `status = 'vendor_document'` and `supporting_upload = true`.
   - It never enters `status = 'inbox'`.
   - The background invoice reader (`documents_to_extract`) skips it.
   - `document.extract`, `bill.create`, `bill.attach_document`, `document.arrange`, `document.split`, `document.merge`, and `document.trash` all refuse it.
2. **Attach** to the vendor with `vendor.file_document { vendor_id, document_id, kind, expires_on?, note? }` (routine, `Permission::Prepare`, people and agents). This creates a `vendor_documents` row in `submitted` status linked to `document_id`, using the existing `DocKind` values (`w9`, `w8`, `order_form`, `sow`, `contract`, `coi`, `other`), and emits both `vendor.document_filed` and `document.filed_on_vendor`.
   - If a vendor's W-9 or COI arrived in the invoice inbox by mistake, `vendor.file_document` also accepts an unfiled `inbox` `document_id` and transitions `documents.status` to `'vendor_document'` in the same transaction so it leaves the inbox permanently.
   - Removing a vendor document (`vendor.remove_document`) never returns the underlying file to the inbox.

Documents uploaded through vendor onboarding requests (`request.upload_document` → `request.complete`, `docs/requests.md`) live in the same `vendor_documents` table and start in `submitted` status once linked to the vendor. Files are served from `/api/vendor-documents/{id}/file` only to callers who can open the request or vendor, and removed documents return 404.

## Acceptance, rejection, superseding, and removal

A document counts only once a person accepts it. Agents can upload, file, list, and check expiry, but cannot accept, reject, or remove.

- **`vendor.accept_document`** (`person_only`, `Permission::Prepare`): transitions a `submitted` document to `accepted`, recording `accepted_by`, `accepted_at`, and an optional updated `expires_on` (for example when reading a COI's expiry date off the PDF).
  - **Superseding**: at most one live `accepted` document per `(vendor_id, kind)` exists at a time (`vendor_documents_one_accepted`). Accepting a newer document of the same kind marks the previous accepted row `status = 'superseded'` with `superseded_by` and `superseded_at`, preserving full history, and emits `vendor.document_superseded` before `vendor.document_accepted`.
  - **W-9 taxpayer ID**: when accepting a `w9`, the caller may optionally supply `tin_type` and `tin` in the same transaction to record or confirm the vendor's taxpayer ID.
  - **Request fulfilment**: accepting a document automatically fulfils matching open `vendor_document_requests` on that vendor in the same transaction.
- **`vendor.reject_document`** (`person_only`, `Permission::Prepare`): transitions a `submitted` document to `rejected` with a **required** `reason` (1–500 characters).
- **`vendor.remove_document`** (`person_only`, `Permission::Prepare`): soft-removes a vendor document (`removed_by`, `removed_at`), hiding it from default reads while retaining audit history.
- Acting on a document that is already in the target state, already decided, or already removed is a conflict error (no-op writes always error).

## Document requests

`vendor_document_requests` tracks paperwork the company has asked a vendor for: `kind`, optional `due_on`, optional `note`, `status` (`open`, `fulfilled`, `cancelled`), and `created_by`.

- **`vendor.request_document`** (`person_only`, `Permission::Prepare`): records an `open` request on the vendor and emits `vendor.document_requested`. At most one open request per `(vendor_id, kind)` is allowed at a time. **No email is sent yet** — outbound request emails and overdue/expiry reminders arrive with the vendor portal.
- **`vendor.cancel_document_request`** (`person_only`, `Permission::Prepare`): cancels an `open` request (`vendor.document_request_cancelled`).
- **Automatic fulfilment**: accepting a vendor document fulfils every open request on that vendor where `fulfils_request(doc_kind, requested_kind)` holds — either an exact `DocKind` match or either tax form (`w9` / `w8`) for a tax-form request (mirroring `DocKind::fits` for tax forms without allowing an unrelated `other` document to close a specific paperwork request). Filing a `submitted` document does not fulfil a request until a person accepts it.
- Open requests whose `due_on` is strictly before `Cx::today` are flagged `overdue: true`.

## Expiry tracking

Expiry is evaluated in the **company's time zone** via `Cx::today` (`payvy_domain::vendor_documents::classify_expiry`). Changing the company's time zone (`org.set_time_zone`) updates expiry classifications immediately.

- **`vendor.expiring_documents`** (`Read`, `Permission::Read`, people and agents): returns `today`, `within_days` (default 30, range 0–365), `expired` (`expires_on < today`), and `expiring_soon` (`today <= expires_on <= today + within_days`) across live `accepted` vendor documents, with optional `vendor_id` and `kind` filters. Superseded, rejected, submitted, and removed documents are never reported as expiring.
- **`vendor.list_documents`** (`Read`, `Permission::Request`) and **`vendor.get`** attach `expiry_state` (`expired`, `expiring_soon`, `valid`, or `null`) and `days_until_expiry` to each live `accepted` document with an `expires_on`, and `vendor.get` includes `document_expiry` summary counts.

## Taxpayer ID (EIN / SSN)

A vendor's US taxpayer ID is stored in `vendor_tax_ids` (one row per vendor, forced RLS), sealed with XChaCha20-Poly1305 under `PAYVY_SECRETS_KEY` with AAD bound to `org_id` and `vendor_id` (`payvy:{org_id}:vendor_tin:{vendor_id}`). Neither plaintext nor a brute-forceable hash is ever stored.

- **Entry and updates**: a person enters or confirms the TIN when accepting a W-9 (`vendor.accept_document`) or later with **`vendor.set_tax_id`** (`person_only`, `Permission::Prepare`). Agents are refused.
- **Validation**: `validate_tin` accepts 9 ASCII digits (`123456789`), `XX-XXXXXXX` for `ein`, or `XXX-XX-XXXX` for `ssn` (refusing all-zeros and malformed strings). `SecretTin` and `TinError` never echo input in deserialization errors, validation errors, or `Debug` output.
- **No leakage**: API results (`vendor.get`, `vendor.list_documents`, `vendor.accept_document`, `vendor.set_tax_id`) return only `type` (`ein` / `ssn`), `last4`, `source_document_id`, `updated_by`, and `updated_at`. Events (`vendor.tax_id_set`) record only `vendor_id`, `tin_type`, `source_document_id`, and `changed` — no digits of the TIN, not even the last four (events fan out to webhooks). Setting the exact same TIN again is a conflict error.
- **Vendor owner scoping**: a person whose only role is `vendor_owner` can read documents and requests on vendors they own (`vendor.get`, `vendor.list_documents`), except W-9 and W-8 forms: those carry the full taxpayer ID, so they are left out of both reads and `/api/vendor-documents/{id}/file` refuses them (404). `tax_id` is withheld (`null`) and all write commands are refused.

## Web

The **Documents** section on `/vendors/:id` (`web/src/pages/VendorDocuments.tsx`) shows:

- Taxpayer ID summary (masked `EIN · ••-•••1234` / `SSN · •••-••-1234`) with **Enter / Update taxpayer ID** for people with `vendor.set_tax_id`.
- Document requests with kind, due date, overdue badge, cancel action, and **Request document**.
- Documents on file with clickable download link, kind badge, status badge, expiry badge, **Accept** (with optional expiry date and W-9 TIN confirmation), **Reject** (required reason dialog), **Remove**, and an **Upload document** control with kind picker, optional expiry date, and note.

## Tests

- Domain: `crates/payvy-domain/src/vendor_documents.rs` (expiry boundaries, overdue calculation, request fulfilment rules, TIN format validation, redaction).
- Server: `crates/payvy-server/tests/vendor_documents.rs` (lifecycle and superseding, agent person-only refusals, TIN sealing and serialized non-leakage across results/events/errors, inbox/reader/bill isolation, company time zone expiry, request fulfilment and cancellation, reject reason requirement, no-op conflict errors, cross-company RLS and VendorOwner scoping).
