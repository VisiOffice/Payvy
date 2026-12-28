// A stand-in OpenID Connect provider + DNS TXT stub for Playwright E2E tests.
// Signs ID tokens with a real RS256 (2048-bit RSA) keypair, enforces PKCE S256
// and client credentials, and serves a tiny interactive authorize page so the
// browser visibly visits the provider and returns to Payvy.
import crypto from 'node:crypto';
import http from 'node:http';

export const OIDC_CLIENT_ID = 'payvy-e2e-client';
export const OIDC_CLIENT_SECRET = 'payvy-e2e-secret-value';

interface IssuedCode {
  nonce: string;
  codeChallenge: string;
  redirectUri: string;
  email: string;
  sub: string;
}

interface FakeDirectoryMember {
  sub: string;
  name: string;
  email: string;
  role: 'owner' | 'admin' | 'member';
  joined_at: string;
}

interface FakeDirectoryOrg {
  organisation_id: string;
  name: string;
  app_enabled: boolean;
  members: FakeDirectoryMember[];
  invitations: Map<string, { invitation_id: string; expires_at: string }>;
}

function b64url(buf: Buffer | string): string {
  return Buffer.from(buf)
    .toString('base64')
    .replaceAll('+', '-')
    .replaceAll('/', '_')
    .replace(/=+$/, '');
}

async function readBody(req: http.IncomingMessage): Promise<string> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) chunks.push(Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk));
  return Buffer.concat(chunks).toString('utf8');
}

function escapeHtml(s: string): string {
  return s
    .replaceAll('&', '&amp;')
    .replaceAll('<', '&lt;')
    .replaceAll('>', '&gt;')
    .replaceAll('"', '&quot;');
}

export async function startFakeOidc(port: number): Promise<http.Server> {
  const { publicKey, privateKey } = crypto.generateKeyPairSync('rsa', { modulusLength: 2048 });
  const pubJwk = publicKey.export({ format: 'jwk' }) as Record<string, unknown>;
  const jwk = { ...pubJwk, kid: 'e2e-rsa-1', alg: 'RS256', use: 'sig' };
  const issuer = `http://127.0.0.1:${port}`;

  const codes = new Map<string, IssuedCode>();
  const dnsTxt = new Map<string, string[]>();
  const dirOrgs = new Map<string, FakeDirectoryOrg>();
  let defaultUser = { email: 'sso-admin@sso-corp.test', sub: 'oidc-sub-sso-admin' };

  function signIdToken(payload: Record<string, unknown>): string {
    const header = b64url(JSON.stringify({ alg: 'RS256', kid: 'e2e-rsa-1', typ: 'JWT' }));
    const body = b64url(JSON.stringify(payload));
    const signingInput = `${header}.${body}`;
    const sig = crypto.sign('RSA-SHA256', Buffer.from(signingInput), privateKey);
    return `${signingInput}.${b64url(sig)}`;
  }

  const server = http.createServer(async (req, res) => {
    const url = new URL(req.url ?? '/', issuer);

    if (req.method === 'GET' && url.pathname === '/.well-known/openid-configuration') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          issuer,
          authorization_endpoint: `${issuer}/authorize`,
          token_endpoint: `${issuer}/token`,
          jwks_uri: `${issuer}/jwks`,
          token_endpoint_auth_methods_supported: ['client_secret_basic', 'client_secret_post'],
        }),
      );
      return;
    }

    if (req.method === 'GET' && url.pathname === '/jwks') {
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ keys: [jwk] }));
      return;
    }

    if (req.method === 'GET' && url.pathname === '/authorize') {
      const state = url.searchParams.get('state') ?? '';
      const nonce = url.searchParams.get('nonce') ?? '';
      const codeChallenge = url.searchParams.get('code_challenge') ?? '';
      const redirectUri = url.searchParams.get('redirect_uri') ?? '';
      const loginHint = url.searchParams.get('login_hint') ?? '';
      const email = loginHint || defaultUser.email;
      const sub = email === defaultUser.email ? defaultUser.sub : `oidc-sub-${email}`;
      const code = crypto.randomBytes(16).toString('hex');
      codes.set(code, { nonce, codeChallenge, redirectUri, email, sub });
      const callback = `${redirectUri}?code=${encodeURIComponent(code)}&state=${encodeURIComponent(state)}`;
      res.writeHead(200, { 'content-type': 'text/html; charset=utf-8' });
      res.end(`<!doctype html>
<html>
  <head><title>Fake Identity Provider</title></head>
  <body>
    <h1>Fake Identity Provider</h1>
    <p>Signing in as <strong>${escapeHtml(email)}</strong></p>
    <a href="${escapeHtml(callback)}" role="button">Continue to Payvy</a>
  </body>
</html>`);
      return;
    }

    if (req.method === 'POST' && url.pathname === '/token') {
      const raw = await readBody(req);
      const form = new URLSearchParams(raw);
      let cid = form.get('client_id') ?? '';
      let csec = form.get('client_secret') ?? '';
      const authHeader = req.headers.authorization ?? '';
      if (authHeader.startsWith('Basic ')) {
        const decoded = Buffer.from(authHeader.slice(6), 'base64').toString('utf8');
        const idx = decoded.indexOf(':');
        if (idx >= 0) {
          cid = decodeURIComponent(decoded.slice(0, idx).replaceAll('+', ' '));
          csec = decodeURIComponent(decoded.slice(idx + 1).replaceAll('+', ' '));
        }
      }
      if (cid !== OIDC_CLIENT_ID || csec !== OIDC_CLIENT_SECRET) {
        res.writeHead(401, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'invalid_client' }));
        return;
      }
      const code = form.get('code') ?? '';
      const verifier = form.get('code_verifier') ?? '';
      const redirectUri = form.get('redirect_uri') ?? '';
      const issued = codes.get(code);
      codes.delete(code);
      if (!issued || issued.redirectUri !== redirectUri) {
        res.writeHead(400, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'invalid_grant' }));
        return;
      }
      const expectedChallenge = b64url(crypto.createHash('sha256').update(verifier).digest());
      if (expectedChallenge !== issued.codeChallenge) {
        res.writeHead(400, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'invalid_pkce' }));
        return;
      }
      const now = Math.floor(Date.now() / 1000);
      const idToken = signIdToken({
        iss: issuer,
        sub: issued.sub,
        aud: OIDC_CLIENT_ID,
        exp: now + 300,
        iat: now - 5,
        nonce: issued.nonce,
        email: issued.email,
        email_verified: true,
        apps: ['payvy'],
      });
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ id_token: idToken, token_type: 'Bearer' }));
      return;
    }

    if (req.method === 'GET' && url.pathname === '/_test/dns-txt') {
      const domain = (url.searchParams.get('domain') ?? '').toLowerCase();
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify(dnsTxt.get(domain) ?? []));
      return;
    }

    if (req.method === 'POST' && url.pathname === '/_test/dns-txt') {
      const body = JSON.parse(await readBody(req)) as { domain: string; records: string[] };
      dnsTxt.set(body.domain.toLowerCase(), body.records);
      res.writeHead(204);
      res.end();
      return;
    }

    if (req.method === 'POST' && url.pathname === '/_test/user') {
      const body = JSON.parse(await readBody(req)) as { email: string; sub: string };
      defaultUser = body;
      res.writeHead(204);
      res.end();
      return;
    }

    // ── Fake organisation directory endpoints (for shared sign-in / seats e2e) ──
    if (req.method === 'POST' && url.pathname === '/_test/directory/org') {
      const body = JSON.parse(await readBody(req)) as {
        organisation_id: string;
        name: string;
        app_enabled?: boolean;
        members?: FakeDirectoryMember[];
      };
      dirOrgs.set(body.organisation_id, {
        organisation_id: body.organisation_id,
        name: body.name,
        app_enabled: body.app_enabled ?? true,
        members: (body.members ?? []).map((m) => ({
          ...m,
          email: m.email.trim().toLowerCase(),
          joined_at: m.joined_at ?? new Date().toISOString(),
        })),
        invitations: new Map(),
      });
      res.writeHead(204);
      res.end();
      return;
    }

    if (req.method === 'GET' && url.pathname === '/organisations') {
      const sub = url.searchParams.get('sub') ?? '';
      const orgFilter = url.searchParams.get('organisation_id');
      const matched = [...dirOrgs.values()]
        .filter((o) => (!orgFilter || o.organisation_id === orgFilter) && o.members.some((m) => m.sub === sub))
        .map((o) => {
          const m = o.members.find((x) => x.sub === sub)!;
          return {
            organisation_id: o.organisation_id,
            name: o.name,
            role: m.role,
            app_enabled: o.app_enabled,
          };
        });
      if (orgFilter && matched.length === 0) {
        res.writeHead(403, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'not_a_member' }));
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ organisations: matched }));
      return;
    }

    const membersMatch = /^\/organisations\/([^/]+)\/members$/.exec(url.pathname);
    if (req.method === 'GET' && membersMatch) {
      const org = dirOrgs.get(membersMatch[1]!);
      if (!org) {
        res.writeHead(404, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'not_found' }));
        return;
      }
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          organisation_id: org.organisation_id,
          members: org.members,
          next_cursor: null,
          has_more: false,
        }),
      );
      return;
    }

    if (req.method === 'POST' && url.pathname === '/invitations') {
      const body = JSON.parse(await readBody(req)) as {
        organisation_id: string;
        inviter_sub: string;
        email: string;
      };
      const org = dirOrgs.get(body.organisation_id);
      if (!org) {
        res.writeHead(404, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'not_found' }));
        return;
      }
      const inviter = org.members.find((m) => m.sub === body.inviter_sub);
      if (!inviter || (inviter.role !== 'owner' && inviter.role !== 'admin')) {
        res.writeHead(403, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'forbidden' }));
        return;
      }
      const email = body.email.trim().toLowerCase();
      const existing = org.members.find((m) => m.email === email);
      if (existing) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ status: 'already_member', sub: existing.sub }));
        return;
      }
      const prev = org.invitations.get(email);
      if (prev) {
        res.writeHead(200, { 'content-type': 'application/json' });
        res.end(
          JSON.stringify({
            status: 'invited',
            invitation_id: prev.invitation_id,
            expires_at: prev.expires_at,
            email_sent: false,
          }),
        );
        return;
      }
      const invitation_id = crypto.randomUUID();
      const expires_at = new Date(Date.now() + 7 * 86400 * 1000).toISOString();
      org.invitations.set(email, { invitation_id, expires_at });
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(
        JSON.stringify({
          status: 'invited',
          invitation_id,
          expires_at,
          email_sent: true,
        }),
      );
      return;
    }

    if (req.method === 'POST' && url.pathname === '/seats') {
      const body = JSON.parse(await readBody(req)) as { organisation_id: string; sub: string };
      const org = dirOrgs.get(body.organisation_id);
      if (!org || !org.members.some((m) => m.sub === body.sub)) {
        res.writeHead(403, { 'content-type': 'application/json' });
        res.end(JSON.stringify({ error: 'not_a_member' }));
        return;
      }
      const used = org.members.length;
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ added: true, seat_count: used, seats_used: used, max_seats: null }));
      return;
    }

    res.writeHead(404);
    res.end('not found');
  });

  await new Promise<void>((resolve) => server.listen(port, '127.0.0.1', resolve));
  return server;
}
