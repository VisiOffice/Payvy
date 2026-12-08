// The vendor portal's calls. Its own session cookie (path /portal) and its
// own endpoints: the portal never calls /api or /auth, and the company app
// never calls these. Every call carries the client header the server
// requires for cookie-authenticated calls.
export class PortalError extends Error {
  constructor(
    public status: number,
    public code: string,
    message: string,
  ) {
    super(message);
  }
}

const CLIENT = { 'x-payvy-client': 'portal' };

async function request<T>(method: string, path: string, body?: unknown): Promise<T> {
  const res = await fetch(path, {
    method,
    credentials: 'same-origin',
    headers: { ...CLIENT, ...(body === undefined ? {} : { 'content-type': 'application/json' }) },
    body: body === undefined ? undefined : JSON.stringify(body),
  });
  const text = await res.text();
  const data = text ? JSON.parse(text) : null;
  if (!res.ok) {
    const e = data?.error ?? {};
    throw new PortalError(res.status, e.code ?? 'error', e.message ?? res.statusText);
  }
  return data as T;
}

/** Who is signed in: `portal.whoami`. */
export interface Whoami {
  company: { name: string };
  vendor: { name: string };
  contact: { name: string; email: string };
}

export const portal = {
  requestLink: (email: string) => request<{ message: string }>('POST', '/portal/auth/link', { email }),
  redeem: (token: string) => request<Whoami>('POST', '/portal/auth/session', { token }),
  me: () => request<Whoami>('GET', '/portal/auth/session'),
  signOut: () => request<null>('DELETE', '/portal/auth/session'),
  run: <R,>(name: `portal.${string}`, input: Record<string, unknown> = {}) =>
    request<{ result: R }>('POST', `/portal/api/commands/${name}`, { input }).then((r) => r.result),
};
