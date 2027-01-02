# Agent Connections (OAuth 2.1 for MCP)

Remote AI clients can connect to Payvy's MCP endpoint (`POST /mcp`) by signing
in with OAuth 2.1 + PKCE instead of copying an API key. API keys continue to
work identically alongside OAuth connections.

## How it works

When `PAYVY_PUBLIC_URL` is set, Payvy exposes standard MCP OAuth discovery and
registration endpoints derived strictly from `PAYVY_PUBLIC_URL` (never from the
`Host` header):

- `GET /.well-known/oauth-protected-resource` and `GET /.well-known/oauth-protected-resource/mcp` (RFC 9728)
- `GET /.well-known/oauth-authorization-server` (RFC 8414)
- `POST /oauth/register` (RFC 7591, public clients only with `token_endpoint_auth_method: "none"`)
- `GET /connect/authorize` (web consent page; redirects unauthenticated users through email-link sign-in with `return_to`)
- `POST /oauth/token` (`authorization_code` with mandatory `S256` PKCE + `resource` + exact `redirect_uri`, and `refresh_token` with rotation)
- `POST /oauth/revoke` (RFC 7009)

When `PAYVY_PUBLIC_URL` is unset, all OAuth and discovery endpoints return JSON
404 and `/mcp` behaves identically to API-key-only mode.

## Permissions and safety boundaries

- **A connection is always an agent.** Even though an Admin approves it, a
  connection can never approve bills, release payments, mark bills paid, void,
  accept workflows, or call any `person_only` command.
- **Two scopes:**
  - `read` (always granted): only `RiskTier::Read` commands. Non-read tools are
    omitted from `tools/list` and refused by the shared command dispatcher.
  - `prepare` (optional, **unchecked by default** on the consent page even if
    requested by the client): everything an agent API key can do.
- **Optional MCP toolsets (listing filter only):**
  - Connections default to `toolsets = null` (all allowed tools listed).
  - An Admin can optionally narrow which toolsets appear in `tools/list` at
    consent (`/connect/authorize`) or later in **Settings → Agents**
    (`connection.set_toolsets`).
  - Any `/mcp` caller (including API keys) may also append
    `?toolsets=bills,documents,vendors` to `POST /mcp` to narrow `tools/list`.
    When both a connection setting and `?toolsets=` are present, Payvy takes
    their intersection so a query parameter can never widen a connection's
    listing.
  - **Toolsets never change permissions.** They filter `tools/list` only;
    `permissions::allowed` and `commands::run` remain unchanged, and a toolset
    can never list a tool the connection isn't already allowed to see.
  - Valid toolsets: `bills`, `documents`, `vendors`, `po`, `banking`, `ledger`,
    `requests`, `rules`, `reading`, `admin`.
- **Endpoint isolation:** OAuth access tokens authenticate **only** `POST /mcp`
  (refused on `/api/commands` and `/api/documents`). Browser session cookies
  cannot authenticate `/mcp`.
- **Origin check:** When an `Origin` header is present on `/mcp`, it must match
  `PAYVY_PUBLIC_URL` or `PAYVY_MCP_ALLOWED_ORIGINS` (comma-separated exact
  origins, defaulting to `https://claude.ai,https://claude.com`). Requests
  without an `Origin` header (native/CLI clients) are allowed.
- **No `key_id`:** OAuth connections authenticate with `connection_id` and
  `key_id = None`. Features keyed to an API key (such as PO source
  authorizations) do not apply to OAuth connections.

## Token lifetimes, reuse detection, and revocation

- **Authorization codes:** 1 minute, single-use. Reusing a consumed code revokes
  the entire connection and all its tokens.
- **Access tokens:** 15 minutes.
- **Refresh tokens:** 30 days, rotated on every use, never widening scopes.
  Reusing a rotated refresh token revokes the entire connection.
- **Connection maximum lifetime:** 90 days from approval.
- **Storage:** Codes and tokens are generated with `auth::random_token` and
  stored only as SHA-256 hashes. No code, token, or verifier is ever written to
  events or logs.
- **Approver coupling:** Removing the person who approved a connection
  (`person.remove`) or removing their Admin role (`person.set_roles`) revokes
  their approved connections in the same transaction.

## Commands and UI

- `connection.approve` (`Routine`, `person_only`, `Admin`): creates the
  connection and authorization code and emits `connection.approved`.
- `connection.list` (`Read`, `Admin`): lists the company's connections (with
  their scopes, toolsets, and `available_toolsets`).
- `connection.set_toolsets` (`Routine`, `person_only`, `Admin`): narrows which
  MCP toolsets an active connection lists on `tools/list`, or resets to `null`
  (all allowed tools), and emits `connection.toolsets_updated`.
- `connection.revoke` (`Routine`, `person_only`, `Admin`): revokes a connection
  and its tokens and emits `connection.revoked`.
- **Settings → Agents** lists connections (client, agent name, scopes, toolsets,
  approver, last used) with **Toolsets** and **Revoke** buttons. Events written
  by a connection record its agent name and carry `connection_id`.
