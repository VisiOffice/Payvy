# Single sign-on (OpenID Connect)

Payvy supports OpenID Connect (OIDC) single sign-on alongside emailed sign-in links. Any standard OpenID Connect provider works — including Okta, Microsoft Entra ID, and Google Workspace — using Authorization Code flow with PKCE (`S256`) and `RS256` or `ES256` signed ID tokens.

## What it does and doesn't do

- **No accounts are created on first sign-in.** A person must already be added to the company in Payvy (`Settings → People`). Anyone else sent back by the provider is refused with a plain failure page that never reveals who belongs to the company.
- **Payvy roles stay in Payvy.** The provider vouches for who a person is; it never grants, elevates, or changes Payvy roles (`Admin`, `AP clerk`, `Approver`, `Payment releaser`, `Vendor owner`).
- **One provider vouches only for its own company.** A browser session started through SSO belongs to that company and cannot switch into another company the same email belongs to.
- **Requiring SSO is opt-in and guarded.** Turning on *Require single sign-on* requires an active connection and must be done from a session started through that SSO connection, proving the provider works before emailed links are disabled.
- **Short SSO sessions.** SSO sessions last **12 hours** by default (configurable from 1 to 24 hours), after which the person checks back in with the provider. Emailed-link sessions are unaffected unless SSO is required.
- **Agents and API keys are unchanged.** Person API keys, agent API keys, and OAuth agent connections (`/mcp`) are unaffected by SSO settings. Agents cannot read or change SSO configuration.
- **Not included:** SAML, SCIM provisioning/de-provisioning, group-to-role mapping, single logout (SLO) to the provider, or more than one SSO connection per company.

## Setup (any OpenID Connect provider)

You need `PAYVY_PUBLIC_URL` and `PAYVY_SECRETS_KEY` configured on the server (self-hosted), or a plan with `sso` enabled (hosted). Only a company **Admin** can configure SSO in **Settings → Single sign-on**.

1. **Create an OIDC Web Application at your provider:**
   - **Grant type:** Authorization Code with PKCE (`S256`).
   - **Redirect URI (Callback URL):** `<PAYVY_PUBLIC_URL>/auth/sso/callback` (exact value shown in Settings → Single sign-on).
   - **Scopes:** `openid email profile`.
   - **ID token signing algorithm:** `RS256` or `ES256`.
   - **Claims:** `sub` and `email` must be included in the ID token. If `email_verified` is present, it must be `true`.
2. **Save the provider in Payvy:**
   - Open **Settings → Single sign-on** and enter the **Issuer URL**, **Client ID**, and **Client secret**.
   - Payvy fetches `<issuer>/.well-known/openid-configuration` on commit and verifies that its `issuer` matches exactly. The connection starts in **Draft** and the client secret is stored encrypted (`PAYVY_SECRETS_KEY`) and never shown again.
3. **Test sign-in:**
   - Click **Test sign-in** (opens the provider in a new tab). Only a signed-in Admin can test a draft connection.
4. **Activate:**
   - Once your test sign-in succeeds, click **Activate**. People in your company can now sign in via the direct sign-in URL (`/auth/sso/start?connection=<id>`) or, once a domain is verified, from the normal `/sign-in` page.

### Provider-specific field names

| Setting | Okta | Microsoft Entra ID | Google Workspace |
| --- | --- | --- | --- |
| App type | **Applications → Create App Integration → OIDC - OpenID Connect → Web Application** | **App registrations → New registration** (Platform: **Web**) | **Google Cloud Console → APIs & Services → Credentials → Create OAuth client ID → Web application** |
| Redirect URI field | **Sign-in redirect URIs** | **Redirect URI (Web)** | **Authorized redirect URIs** |
| Redirect URI value | `<PAYVY_PUBLIC_URL>/auth/sso/callback` | `<PAYVY_PUBLIC_URL>/auth/sso/callback` | `<PAYVY_PUBLIC_URL>/auth/sso/callback` |
| Scopes | `openid email profile` | `openid email profile` | `openid email profile` |
| **Issuer URL** | `https://<your-domain>.okta.com` (or `https://<your-domain>.okta.com/oauth2/default` for the default custom authorization server) | `https://login.microsoftonline.com/<Directory (tenant) ID>/v2.0` | `https://accounts.google.com` |
| **Client ID** | **Client ID** | **Application (client) ID** | **Client ID** |
| **Client secret** | **Client secret** | **Certificates & secrets → Client secrets → Value** (use *Value*, not *Secret ID*) | **Client secret** |

> **Microsoft Entra note:** Ensure the user's **Email** (`email` claim) is populated in Entra ID (or configure optional claim `email` on the ID token under **Token configuration → Add optional claim → ID → email**).

## Domain verification

To send people automatically from `/sign-in` to your provider when they type their work email:

1. In **Settings → Single sign-on → Verified domains**, add your domain (for example, `acme.com`).
2. Publish the shown DNS `TXT` record on that domain:
   ```text
   payvy-verify=<token>
   ```
3. Click **Verify**. Payvy looks up the domain's DNS `TXT` records and marks the domain verified.

Details to know:
- **Unverified domains never redirect.** People continue getting emailed links until the domain is verified and the connection is **Active**.
- **One verified domain per company.** A domain already verified by one company cannot be verified by another. If two companies share one email domain, use the direct sign-in URL (`/auth/sso/start?connection=<id>`) for the second company (e.g., as a bookmark or provider app tile).
- **No membership oracle.** Once a domain is verified and active, *every* address at that domain redirects to the provider from `/sign-in`, whether or not that address is a person in Payvy.
- **A verified domain routes sign-in; it does not own the address.** Someone at that domain may also be a person in another company that has no provider. After an attempt through the provider, the sign-in page offers **Use an emailed link instead** (`POST /auth/link` with `by_link: true`), which answers exactly as it does for any address and sends a link only for companies that do not require single sign-on.

## Requiring SSO and break-glass recovery

In **Settings → Single sign-on → Require single sign-on**, an Admin signed in through the active SSO connection can require SSO for the company:

- Emailed sign-in links stop working for that company (asking for a link still returns the same generic response so addresses cannot be probed).
- All existing emailed-link sessions in that company end immediately.
- If a person also belongs to a second company that does not require SSO, emailed links continue working for that other company.
- Changing the connection's **Issuer URL** or **Client ID** puts the connection back into **Draft**, turns off *Require single sign-on*, and clears recorded subject bindings.

### If your provider stops working (break-glass)

- **Self-hosted:** Run the recovery command on the server:
  ```bash
  payvy sso disable --org <company-uuid> --reason "provider outage"
  ```
- **Hosted Payvy:** Contact the Payvy operator, who can run the operator break-glass command (`sso.disable`) for your company.

Both paths disable SSO, turn off *Require single sign-on*, keep the saved configuration so you can fix and re-test it later, record a `sso.disabled` audit event, and immediately allow Admins to sign in with an emailed link again.

On hosted Payvy, if a company's `sso` plan entitlement lapses, Payvy automatically turns *Require single sign-on* off (and records `sso.required_changed`) so a billing lapse can never lock anyone out; existing SSO sign-ins and `sso.disable` remain available.

## What happens when someone leaves

1. **Remove them from Payvy** (`Settings → People`). Removing a person immediately blocks both new sign-ins and active sessions in Payvy.
2. **Deactivate them in your identity provider.** They can no longer start new SSO sign-ins; any existing Payvy SSO session expires automatically within your configured **Session length** (default 12 hours).
3. **Subject binding and account recreation.** The first time someone signs in through SSO, Payvy binds their person record to their provider `sub` claim (`(connection, person) ↔ sub`). If someone leaves and a different person is later given the same email address — or their account is recreated at the provider with a new `sub` — Payvy refuses sign-in (`subject_changed` in **Recent sign-in attempts**) until an Admin clicks **Reset sign-in binding** (`sso.reset_person`).
