# Vendor portal: contacts, sign-in links and sessions

A company's vendors will be able to check on their invoices and payments in a
portal (issue #191). This page covers the groundwork every portal feature
builds on: who at a vendor may sign in, how they sign in, and the wall
between the portal and the company app. What a vendor sees after signing in
arrives with later issues; today a signed-in contact sees who they are, for
which vendor, at which company.

The portal is **off by default** for every company, and the same code runs
self-hosted and hosted.

## Vendor contacts

A contact is a person at a vendor who may sign in: a lowercase email address,
a name, whether they may sign in (`portal_access`), who added them and when,
and when they were removed (`vendor_contacts`, migration 0071).

- Only a person at the company adds, removes or changes a contact
  (`vendor.contact_add`, `vendor.contact_remove`, `vendor.contact_set_access`;
  person-only, AP clerk or Admin). An agent reads them (`vendor.contacts`) but
  never decides who outside the company can sign in.
- A contact is never taken from `vendors.email`. Agents and extraction can
  write that field, so it never becomes a way in: the same reasoning that
  keeps `remittance_email` person-set (see `docs/notifications.md`).
- Removing a contact, or stopping their access, ends their portal sessions
  and revokes their unused links in the same transaction.
- The vendor page's **Contacts** tab lists contacts, when each last signed
  in, any open invitation, and recent portal activity.

## Invitations

`vendor.portal_invite` (person-only, because it emails someone outside the
company) emails a contact a link that opens once and lasts 7 days. A new
invitation revokes the contact's earlier unused one. The mail goes out only
after the command commits, never in preview.

Agents can't send invitations. Drafting one for a person to send is not built
yet; an agent can tell a person who to invite.

## Signing in

The portal's front page (`/portal/sign-in`) takes an email address and always
answers the same way: "If that address can sign in to a vendor portal, a link
is on its way." For each company where the address is a live contact with
portal access and the portal is on, one link goes out, valid for 30 minutes
and once. Mail is sent in the background so the answer takes as long either
way.

- Only SHA-256 hashes of link and session tokens are stored, like
  `email_proofs`. The link carries its token after `#`, so it never reaches a
  server log and a mail scanner that follows links can't use it up: the page
  posts it.
- Asking is rate-limited: 5 links per address and 30 requests per client
  address per 15 minutes. The address limit is silent (the answer doesn't
  change), so it says nothing about which addresses are contacts. Both limits
  are kept in the server's memory, like the OAuth endpoints'.
- Before any company is known, the address is matched through
  `portal_contact_routes`, which holds only the SHA-256 of the address, the
  contact id and the company id. Like `email_proofs` and `sessions`,
  `portal_links`, `portal_sessions` and `portal_contact_routes` have no
  row-level security; they hold only ids and hashes.

## Sessions

Opening a link starts a portal session with its own cookie,
`payvy_portal_session` (`HttpOnly`, `SameSite=Lax`, `Secure` on https, path
`/portal`). It lasts at most 12 hours and ends after an hour idle. It carries
`(org_id, vendor_id, contact_id)` and nothing else.

- The portal cookie authenticates only `/portal/auth/session` and
  `/portal/api/commands/*`. It never authenticates `/api` or `/mcp`, and a
  person's cookie or an API key never authenticates the portal.
- Like every cookie-authenticated call, portal commands need the
  `x-payvy-client` header, which a cross-site form can't add.
- Every request checks again that the contact is live with access, belongs to
  that vendor, and the company's portal is on.

## The vendor contact actor

A portal session acts as `vendor_contact:<contact id>` (`ActorKind::VendorContact`).
Sign-ins and sign-outs are events by that actor (`portal.signed_in`,
`portal.signed_out`, entity the vendor), so the event feed, webhooks and the
vendor page see them.

- A vendor contact runs only `portal.*` commands (`Permission::Portal`), and
  only a vendor contact runs them: a person, an agent, an OAuth connection,
  the bootstrap key and the operator credential are all refused. No company
  role grants `Permission::Portal`, Admin included. This is enforced twice, at
  the top of `commands::run` and in `permissions::allowed`; agents aren't
  shown `portal.*` in `tools/list`.
- Every portal read goes through one store helper,
  `payvy_store::portal::scope(tx, org, vendor, contact)`, which checks the
  contact again inside the command's transaction. Every portal read is a
  method on the scope it returns and binds both the company and the vendor
  in its SQL, so no portal query can leave the vendor filter out. Portal
  commands take no ids, and unknown input is refused.

First command: `portal.whoami` (the company, the vendor and the contact).

## Settings → Vendor portal

Admins (`vendor_portal.configure`, person-only) turn the portal on or off,
set the name portal emails come from (default: the company name; the address
is always the server's sender) and the reply-to address, which is the same
one remittance emails use. Turning the portal off ends every portal session
and revokes every unused link at once; turning it back on revives none of
them. Anyone with company access can read the settings
(`vendor_portal.settings`).

A logo is not supported yet.

The company-side commands are named `vendor_portal.*`, not `portal.*`, so
that `portal.*` is exactly what a vendor contact runs.

## Self-hosting

- `PAYVY_PORTAL_URL`: where vendors open the portal, a scheme and host only
  (`https://vendors.example.com`). Pages and API are under `/portal` on it.
  A separate hostname is recommended, so the portal's cookie never reaches
  the company app's host; the default is `PAYVY_PUBLIC_URL`, which works too
  (the portal cookie is limited to `/portal`). Point the hostname at the same
  server.
- `PAYVY_PORTAL=off`: no portal on this server, for installs kept on a
  private network. Portal routes answer `not_configured` and nobody can be
  invited.
- The portal needs `PAYVY_PUBLIC_URL` and an outgoing mail sender, like the
  company app's sign-in.
