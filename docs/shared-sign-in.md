# Shared sign-in and organisation directory

Payvy can optionally sign people in through a single server-wide OpenID Connect (OIDC) provider and read company membership from an upstream organisation directory. When these settings are left unset, Payvy behaves exactly as a self-hosted install: emailed sign-in links and per-company SSO work unchanged.

## What it does and doesn't do

- **Separate from per-company SSO.** Shared sign-in is configured at the server level with its own callback (`/auth/suite/callback`), state, and back-channel logout endpoint (`/auth/suite/backchannel-logout`). A company with per-company SSO switched on cannot be linked until per-company SSO is turned off, and a linked company cannot enable per-company SSO.
- **No accounts are created on sign-in.** Entering a linked company requires both current membership in its directory organisation and a Payvy role in that company. Payvy roles (`Admin`, `AP clerk`, `Approver`, `Payment releaser`, `Vendor owner`) are set only in Payvy and are never derived from directory roles.
- **Verified email required.** Payvy trusts the ID token's `email` claim only when `email_verified` is strictly `true`.
- **Application access check.** If the ID token's enabled-apps claim omits this application (or none of the person's directory organisations have the application enabled), Payvy shows a plain message and creates no session.
- **Per-company subject binding.** Each company binds its people independently: `(company, issuer, person) ↔ sub`. First sign-in into a company binds by verified email only when exactly one active person in that company has that email (zero or ambiguous matches are refused). A changed `sub` for a bound person is refused until an Admin resets the binding (`suite.reset_person`).
- **One directory organisation per company.** Once linked, a company signs in only through shared sign-in; emailed sign-in links stop working for its people.
- **Outside parties are unchanged.** Vendor contacts, payees, the vendor portal, Vendor owner-only people (outside parties who hold only the `Vendor owner` role), and emailed links for parties outside the company are never removed or suspended by the organisation directory.
- **Agents and API keys.** Person API keys, agent API keys, and OAuth agent connections (`/mcp`) continue to work as usual while the person remains a member of the directory organisation; leaving the organisation revokes them immediately.

## Configuration

Set these environment variables together on the server (alongside `PAYVY_PUBLIC_URL`):

| Variable | Purpose |
| --- | --- |
| `PAYVY_SUITE_ISSUER` | HTTPS issuer URL of the shared OIDC provider (exact match against discovery `issuer` and token `iss`). |
| `PAYVY_SUITE_CLIENT_ID` | OIDC client ID registered at the provider (also used with HTTP Basic for directory requests). |
| `PAYVY_SUITE_CLIENT_SECRET` | OIDC client secret registered at the provider (never logged). |
| `PAYVY_DIRECTORY_URL` | Base HTTPS URL of the organisation directory API (defaults to `PAYVY_SUITE_ISSUER` when omitted). |
| `PAYVY_MEMBERSHIP_WEBHOOK_SECRET` | Shared HMAC-SHA256 secret for verifying signed directory membership webhooks at `POST /webhooks/directory` (never logged). |

Optional overrides (defaults are generic, with no provider-specific routes):

| Variable | Default | Purpose |
| --- | --- | --- |
| `PAYVY_SUITE_APPS_CLAIM` | `apps` | ID token claim naming the list of enabled application keys for the account. |
| `PAYVY_SUITE_APP_KEY` | `payvy` | Application key required in the enabled-apps claim when that claim is present. |
| `PAYVY_SUITE_END_SESSION_URL` | *(discovery `end_session_endpoint`)* | Optional upstream RP-Initiated Logout URL override. When neither this nor discovery provides one, browser sign-out ends only the local Payvy session. |
| `PAYVY_SUITE_END_SESSION_REDIRECT_PARAM` | `post_logout_redirect_uri` | Query parameter name for the post-logout redirect URI sent to the upstream logout endpoint alongside `client_id`. |
| `PAYVY_SUITE_APPS_URL` | *(none)* | Optional upstream URL where an organisation owner can enable this application, shown as a link on the app-not-enabled sign-in page. |
| `PAYVY_DIRECTORY_ORGANISATIONS_PATH` | `/organisations` | Relative path on `PAYVY_DIRECTORY_URL` for listing and checking organisation membership. |
| `PAYVY_DIRECTORY_MEMBERS_PATH` | `/organisations/{organisation_id}/members` | Relative path template on `PAYVY_DIRECTORY_URL` for paging organisation members. |
| `PAYVY_DIRECTORY_INVITATIONS_PATH` | `/invitations` | Relative path on `PAYVY_DIRECTORY_URL` for sending organisation invitations. |
| `PAYVY_DIRECTORY_SEATS_PATH` | `/seats` | Relative path on `PAYVY_DIRECTORY_URL` for adding organisation seats. |
| `PAYVY_MEMBERSHIP_WEBHOOK_HEADER_PREFIX` | `X-Webhook` | Header prefix for webhook timestamp (`<prefix>-Timestamp`) and signature (`<prefix>-Signature`). |

Leave all of these unset on self-hosted installs. Setting only some of `PAYVY_SUITE_ISSUER`, `PAYVY_SUITE_CLIENT_ID`, and `PAYVY_SUITE_CLIENT_SECRET` is a startup error.

### Provider registration

Register Payvy at the shared OIDC provider with:

- **Grant type:** Authorization Code with PKCE (`S256`) and `nonce`
- **Client authentication:** `client_secret_basic`
- **Scopes:** `openid email profile`
- **Redirect URI:** `<PAYVY_PUBLIC_URL>/auth/suite/callback`
- **Back-channel logout URI:** `<PAYVY_PUBLIC_URL>/auth/suite/backchannel-logout`
- **ID token / logout token signing algorithm:** `RS256` or `ES256`

## Linking a company

1. **New company from a directory organisation (`suite.create_company`):** An **owner** of an unlinked directory organisation (with Payvy enabled) creates a new linked Payvy company and becomes its first **Admin**. Records `org.created`, `person.added`, and `company.suite_linked`.
   - Signed-in callers use the person-only Confirmed command (`suite.create_company`: preview → `confirm_token` → commit).
   - **Pre-auth exception (`/auth/suite/create-company`):** During first-time shared sign-in, an organisation owner who does not belong to any Payvy company yet has no Payvy session and no `org_id`, so they cannot call `/api/commands/suite.create_company` in preview mode or hold an org-scoped HMAC `confirm_token`. Instead, `/auth/suite/create-company` is a deliberate pre-auth exception to the Confirmed tier: the person has just authenticated via OIDC (`email_verified === true`), reviewed the choice page (`/auth/suite/choice-info`), and submitted their short-lived, single-use choice ticket (`suite_choice_tickets`, atomically consumed before any work). That single-use choice ticket is the confirmation; the handler still enforces `person_only` and executes the exact same `suite.create_company` logic and audit events.
2. **Existing company (`suite.link`):** Only someone who is already a Payvy **Admin** of the company and also an **owner** of the directory organisation can link it. Linking grants no roles, refuses while per-company SSO is active, ends emailed-link sessions for company people (leaving Vendor owner-only outside parties untouched), stops emailed links for that company, and records `company.suite_linked`.
   - The `suite.link` preview fetches the directory organisation's full member list and lists, by name and email (`people_losing_access`), every active unbound company person who does not match a directory member (excluding Vendor owner-only people). If anyone would lose access, committing requires passing their emails in `acknowledge_unmatched_emails`, which is canonicalized and bound into the `confirm_token`, and suspends every acknowledged person in the same transaction.

Manage linking, break-glass status, and subject bindings in **Settings → Shared sign-in**.

## Invitations, pending grants, and paid seats

In a linked company, adding anyone with a company role (`Admin`, `AP clerk`, `Approver`, or `Payment releaser`) goes through the organisation directory. Unlinked companies and self-hosted installs behave unchanged.

- **Inviter requirements:** The Payvy Admin adding someone must be bound in that company (`suite_subjects`) and be an organisation owner or admin. Otherwise the directory answers `Forbidden` or `SignInRequired`, nothing is stored, and Payvy states plainly that an organisation owner or admin must invite them. Explicit rate limits (`429`) record and send nothing and are never auto-retried.
- **Already an organisation member:** `person.add` creates the person with their roles, binds them to their directory `sub`, and adds a paid seat after the transaction commits. Its preview includes `"adds_paid_seat": true` and `"Adds 1 paid seat"`.
- **Not yet a member (pending grants):** `person.add` creates a pending grant (`directory_role_grants`) instead of an active person and invites the address through the directory (`open_url` set to `<PAYVY_PUBLIC_URL>/sign-in`). Its preview says `"Adds 1 paid seat when they join"`.
  - **14-day expiry:** A pending grant expires 14 days after `granted_at`, regardless of the directory invitation's own expiry. Expiry is derived from `granted_at` and the server clock (`Cx::now`), never stored as a status column. Expired grants never take effect; Settings → People shows them greyed for 7 days, then hides them.
  - **One live grant per (company, email):** Calling `person.add` again with different roles updates the grant (recording `person.grant_updated`) without sending a second invitation. Repeating the same roles returns an error.
  - **Taking effect:** A live, unexpired grant becomes an active person with its roles, binds `sub`, adds a paid seat, and records `person.added` with `via: "directory_grant"` and `grant_id` when any of three things happens: the signed `member.joined` webhook arrives, the person completes first shared sign-in with a verified email (`email_verified === true`), or hourly reconciliation sees a unique email match in the member list. Grants are never applied when an email matches more than one member or more than one live grant.
  - **Cancelling and checking:** `person.grant_cancel { grant_id }` (person-only Admin) cancels a live grant and emits `person.grant_cancelled` without withdrawing the upstream organisation invitation (already-cancelled or expired grants error). `person.invite` re-checks a pending grant with the directory and reports whether they have joined; Payvy never sends its own emailed sign-in links to company members of a linked company.
- **Paid seats (add only, never lower):**
  - Granting someone their first company role (`person.add` for an existing member, `person.set_roles` promoting from no company role or Vendor owner-only, or a pending grant taking effect) commits the role change first, then calls `add_seat` outside the transaction with no database locks held, and records the result in a new transaction. Seat calls never run in preview.
  - Both `added: true` and `added: false` (the organisation's seat count already covers every member) are recorded as `person.seat_added` with the seat counts.
  - A seat refusal (`SeatRefusal` fixed variant name only, never an upstream body) is recorded as `person.seat_refused` and opens a Waiting-on-you notice for Admins (`directory_notices`): `"<name> has a role but no paid seat: <reason>. An organisation owner can add a seat in the organisation's billing."` The person's Payvy role stands; Payvy never removes access because a seat was refused. Hourly reconciliation retries refused seats (at most once per person per hour, backing off to 24 hours while the same reason persists) and clears the notice on success.
  - Payvy never lowers seats. Removing someone's last company role (`person.set_roles`) or removing the person (`person.remove`) makes no seat call, and their previews say `"Their organisation seat isn't removed; an organisation owner manages seats."`
- **Outside parties stay link-based:** `person.add` with only the `Vendor owner` role (and vendor contacts / the vendor portal) stays completely outside the directory — emailed links work as today, with no directory invitation and no paid seat. Mixing `Vendor owner` with any company role follows the company-role path.

## Leaving ends everything

When a bound person leaves a linked company's directory organisation, Payvy ends their sessions, revokes their person API keys, revokes any OAuth agent connections they approved, clears their subject binding (so leaving and later rejoining does not lock them out), removes them from the company, and records `connection.revoked` and `person.removed` — all in one database transaction, using the exact same removal path as `person.remove` (`remove_person_in_cx`).

- **Vendor owner-only people** hold only the `Vendor owner` role (outside parties) and are never removed or suspended by the directory.
- **Unbound non-matching people** (for example, someone whose Payvy email is an alias that hasn't bound yet) are **suspended**, not deleted: Payvy ends their sessions and revokes their person API keys and approved OAuth agent connections, records `person.directory_suspended` once per state change, keeps their Payvy roles intact until an Admin removes them or they bind, and shows them in **Settings → People** as **"Not in the organisation"**. A live suspension also refuses emailed sign-in links, company choice, company switching, session lookup, person API keys, and approved OAuth agent connections with the same neutral refusal as a non-member (even after break-glass `suite.disable`).
- **Last-Admin protection** lives inside `remove_person_in_cx` (and unbound suspension) for every directory-driven path (webhook, sign-in re-check, and hourly reconciliation): Payvy skips removing the last Admin, records `directory.reconcile_skipped_last_admin` once per state change (not every hour), and surfaces an alert to Admins in **Waiting on you**.
- **Stranded approvals:** If removing a person leaves any open bill with no remaining eligible approver, Payvy still completes the directory revocation, logs a warning, and records a `person.removal_stranded_approvals` event in the same transaction.

Three layers enforce this:

1. **Signed membership webhook (`POST /webhooks/directory`):** Verifies `<prefix>-Timestamp` (5-minute tolerance) and `<prefix>-Signature` (`v1=<hex>` HMAC-SHA256 over `"<timestamp>.<raw body>"`, constant-time compare) before parsing JSON. An unknown organisation gets the same `400` refusal as a bad signature and changes nothing. Verified event IDs are deduplicated per company in `directory_webhook_events` in the same transaction as the revocation.
   - `member.left`: matches bound people by `sub` (removing them via `remove_person_in_cx` with last-Admin and Vendor owner-only protection) and, when no bound person matches, matches unbound people by strictly verified `email` (`email_verified === true`, absent counts as unverified) with the same rules: keys, sessions, and agent connections revoked; roles kept; Vendor owner-only untouched; last Admin protected.
   - `app.disabled`: revokes sessions, person API keys, and approved OAuth agent connections for company people (excluding Vendor owner-only outside parties).
2. **Membership re-check on sign-in:** Entering or switching into a linked company re-checks current membership against the directory (cached for ~5 minutes). Only an explicit `403 {"error": "not_a_member"}` answer revokes that person's access (through `remove_person_in_cx` for bound people or unbound suspension, preserving last-Admin and Vendor owner-only protection); a bare `404` or any unexpected response is treated as unavailable and removes no one. A per-person `app_not_enabled` (or `app_enabled: false`) response refuses only that sign-in and never revokes access for the rest of the company.
3. **Hourly reconciliation worker:** Pages through each linked organisation's active member list hourly, removing departed bound people (matched by `sub`) and suspending unmatched unbound people (matched by verified email), while leaving Vendor owner-only people untouched. Any paging failure (page error, mismatched `organisation_id`, missing `next_cursor` when `has_more` is true, empty cursor, empty intermediate page, cursor loop, or truncated total) aborts the whole pass for that company without removing or suspending anyone. Two safety guards protect against empty or partial member lists: an empty list for a company with active people, or a pass that would remove or newly suspend more than `max(2, 20% of covered people)`, removes and suspends no one, records `directory.reconcile_guard_triggered` once per state change (not every hour), and surfaces an alert to Admins in **Waiting on you**. Reconciliation also revokes company access only when the organisation-level read returns `app_not_enabled`, and removes no one on a directory outage.

## Sign-out and back-channel logout

- **Browser sign-out (`DELETE /auth/session`):** Ends the local Payvy session and, when `PAYVY_SUITE_END_SESSION_URL` or OIDC discovery `end_session_endpoint` is available, returns an upstream RP-Initiated Logout URL with `client_id` and `post_logout_redirect_uri=<PAYVY_PUBLIC_URL>/` (or the configured redirect parameter name) so the browser also signs out upstream.
- **Back-channel logout (`POST /auth/suite/backchannel-logout`):** Implements OpenID Connect Back-Channel Logout 1.0 (`typ: logout+jwt`, `events` containing `http://schemas.openid.net/event/backchannel-logout`, no `nonce`, `jti` replay cache in `suite_logout_jtis`, and `sub` and/or `sid`). Routed through the narrow pre-auth `suite_session_routes` table of opaque hashes, it ends matching sessions across every company without revoking API keys or agent connections.

## Break-glass recovery

Because a linked company does not accept emailed sign-in links, an upstream identity provider outage would otherwise block approvals and releases.

- **Operator API:** Run `suite.disable` with `{ "org_id": "<company-uuid>", "reason": "…" }`.
- **CLI:**
  ```bash
  payvy suite disable --org <company-uuid> --reason "provider outage"
  ```

Both record `company.suite_disabled` and immediately allow emailed sign-in links for that one company while preserving its directory link and bindings. Switching back to shared sign-in is a confirmed Admin command (`suite.enable`, or **Re-enable shared sign-in** in **Settings → Shared sign-in**).
