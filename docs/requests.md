# Requests and vendor onboarding

A request is how someone asks for a vendor: a new one (`new_vendor`) or more paperwork and
spend with one the company already has (`existing_vendor`). It follows the approval steps of
its request workflow, and finance completes it: a new vendor is created, or the request's
documents are filed with the existing vendor.

## Request workflows

Settings › Workflows › Request workflows (`/settings/workflows?tab=requests`). Admins only
(`request_workflow.save`, `request_workflow.archive`, person-only); anyone with a role can list
the active ones to start a request.

A workflow is a name, an outcome (fixed for its family), an intake form and steps:

- **Core fields** every request has: vendor name and billing email (new vendor) or the vendor
  (existing), purpose, expected amount (required when `require_amount`), one-time or
  recurring, and owner. Optional phone, website, account number with the vendor, terms and
  preferred method. `Core` refuses any other key, so a request can never carry bank details.
- **Sections of custom fields**: text, long text, amount, number, choice, yes/no, date,
  person, file (with a document kind: `w9`, `w8`, `order_form`, `sow`, `contract`, `coi`
  (certificate of insurance) or `other`) and read-only notices. A file field takes its own
  kind, either tax form if it asks for one, or `other` unless it asks for a tax form
  (`DocKind::fits`). A field may show only when an earlier field or core value
  meets a condition (`eq`, `neq`, `in`, and `gte`/`lt` on numbers).
- **Steps**, in order: named reviewers (any one or all of them) or, when nobody is named, any
  Admin or Payment releaser; optionally only from an expected amount, or only when a condition
  holds. An unknown amount never skips a step.
- **Completion**: by finance (`manual`, the default; needs `Permission::Pay`) or automatic
  after the last approval. A new-vendor workflow can require a W-9 or W-8 first
  (`require_w9`); it must then have a W-9 or W-8 file field, and a request can't be submitted
  without one attached, so it never reaches the end of its approvals unable to complete.

`validate` (pure, in `payvy_domain::requests`) refuses duplicate or reserved ids, conditions
on later fields, `gte`/`lt` on non-numbers, notice links that aren't https, field labels that
ask for bank details, a step that would need the same person twice, and `require_w9` without
a tax-form field or outside a new-vendor workflow. The builder mirrors
these checks (`problems` in `web/src/requests/model.ts`); the server decides.

Saving makes a new immutable version and retires the active one. A request keeps the version
it started under; archiving stops new requests and leaves those in flight alone. "Start from
New Vendor template" loads `new_vendor_template()`.

### Proposals

An agent with prepare scope (or an Admin person) can draft a whole workflow with
`request_workflow.propose` — the same name, outcome, and definition `request_workflow.save`
takes, plus an optional reason. It runs all of save's checks (definition, named approvers,
no-op against the active version) and stores the draft in `request_workflow_proposals`; nothing
becomes active. Open proposals appear in Waiting on you and under an **Open proposals** section
in Settings › Workflows › Request workflows, with the full proposed form, steps, and completion
settings.

An Admin accepts (`request_workflow.accept`, person-only) or declines
(`request_workflow.decline`, person-only, with an optional reason). Acceptance re-validates the
definition and named approvers, then creates the new version through the same transaction as
`save`, so requests in flight keep their pinned version. Declining burns no version number.
A proposal records the version it was drafted against; once that workflow has been saved or
replaced since, accepting is refused (it would undo the newer change) and the proposal can only
be declined.
Proposals are never shown to VendorOwner-only callers.

## A request's life

`draft` → `submitted` → (`sent_back` → `submitted` …) → `completed`, or `declined` or
`withdrawn`.

- Anyone with a role creates and edits a draft (`request.create`, `request.update`,
  `request.upload_document`); agents may draft too. Files are stored like other documents
  (type from the bytes, keyed by content hash) as `vendor_documents` rows linked to the request.
  Once filed with the vendor they start `submitted` and count only after a person accepts them
  on the vendor page (`docs/vendor-documents.md`).
- `request.submit` (person-only) checks required and visible answers.
- `request.approve`, `request.send_back`, `request.decline` (person-only). Who may act is
  `requests::turn`: never whoever asked for or owns the request (or drafted it, for an
  agent's draft); never the same person twice in a request; the last approver of a company
  with more than one person can't be the only reviewer of every step. Sending back starts a
  new revision: earlier approvals stay on the record but no longer count.
- `request.complete` (person-only, `Pay`) creates the vendor with its owner and account
  number, optionally makes the owner approve its bills (through `workflow.propose` and
  `workflow.accept`, so it is on the record), files the documents, and returns
  `next.invite_payee`: the app opens the vendor's Payment tab to send a bank details invite.
- `request.withdraw` (person-only) by whoever asked for or owns it, while it is open.
- With every step approved, whoever may complete the request may still send it back (to get
  a signed W-9, say) or decline it. The request view says what the caller may do
  (`can_edit`, `can_withdraw`, `can_send_back`, `can_decline`, `can_complete`), so the app
  never works it out for itself.

Whoever asked for or owns a request reviews an open step (one naming nobody) only when no one
else in the open pool still can: an Admin alone with Vendor owners finishes their own
requests. They complete it on the same terms: only when no other Admin or Payment releaser
exists. A step that names people never falls back to the requester.

Progress is never stored: `requests::evaluate` over the current revision's approvals gives
each step done, skipped (with why), active or pending.

Before creating a vendor, `duplicate_reasons` compares the name, email domain and account
number with existing vendors and shows any match on the request.

## Vendor owners

Drafts are private to whoever started and owns them, Admins included; a draft an agent
prepares for someone (`owner_actor`) is theirs to find, submit and, when it is sent back,
revise.

`vendors.owner_actor` names who owns the relationship. People set it on the vendor
(`vendor.update`, person-only) or through a request.

A person whose only role is Vendor owner:

- sees Waiting on you, Requests and Vendors;
- lists and opens only vendors they own, with name, billing email, terms, whether payment
  details are set up (never what they are), documents and requests;
- sees only requests they asked for, own, or are named on a step that applies to (a step
  skipped by its amount or condition doesn't count), or have approved;
- can review a step that names them;
- is refused every bill, document, bank, people and company read, including
  `/api/documents/{id}/file`. Request files are served from `/api/vendor-documents/{id}/file`
  only to someone who can open the request or vendor.

Combined with any other role, a person reads the company as that role allows.

## Emails

With company notifications on (**Settings → Notifications**, the same switch as bills),
Payvy emails people about requests through the notification outbox (`request_notifications`,
migration 0063, `commands/request_notifications.rs`). Each email links to `/requests/{id}`;
it never approves, completes or declines anything.

| Notice | When | Who |
| --- | --- | --- |
| `approve` | Submitted, on a step | Everyone who could approve that step now (`requests::turn`), Vendor owners named on it included; reminders after 48 hours, then daily, at most three, while reminders are on |
| `complete` | Every step approved and nothing missing | Admins and Payment releasers who may complete it (not its requester or owner while someone else can) |
| `sent_back` | Sent back | Its requester and owner |
| `completed` / `declined` | Closed that way | Its requester and owner, never whoever closed it |

Recipients are people still in the company with a role, worked out from the request's current
revision and everyone's current roles by one function (`requests::notice_targets`) that both
queueing and delivery call, so a notice that no longer applies is cancelled at send time. Notices
are unique per request, revision, step, kind, person and reminder: a resubmitted request
(a new revision) tells its reviewers again.

The worker reconciles open requests (submitted or sent back) every pass through
`request_notification.queue`. Closing notices are queued only by the transaction that completes
or declines the request (`queue_closing`), best effort: with notifications off or no sender it
does nothing and never fails the close. So switching notifications on never emails anyone about
requests that had already closed.

Emails say only what the recipient could see on the request: the workflow, step, vendor name,
expected amount, and who asked, sent back or decided, with the note or reason. Never possible
duplicates, payment details, other vendors or custom answers. `request_notification.list` needs
company read access, so a Vendor owner alone never sees who else was emailed.

## Tests

Domain: `payvy-domain/src/requests.rs`. Commands, permissions and storage:
`payvy-server/tests/requests.rs`; emails: `payvy-server/tests/request_notifications.rs`. Browser: `web/e2e/requests.spec.ts`.
