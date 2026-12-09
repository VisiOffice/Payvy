// The vendor portal's calls. Its own session cookie (path /portal) and its
// own endpoints: the portal never calls /api or /auth, and the company app
// never calls these. Every call carries the client header the server
// requires for cookie-authenticated calls.
import { createContext, useContext } from 'react';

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
  /** Null when a person at the company is previewing: nobody is signed in. */
  contact: { name: string; email: string } | null;
  /** Only in a preview: whether the company's portal is on. */
  preview?: { portal_enabled: boolean };
  /** Whether this server converts Word and Excel files to PDF. */
  office_converter_available?: boolean;
}

export const portal = {
  requestLink: (email: string) => request<{ message: string }>('POST', '/portal/auth/link', { email }),
  redeem: (token: string) => request<Whoami>('POST', '/portal/auth/session', { token }),
  me: () => request<Whoami>('GET', '/portal/auth/session'),
  signOut: () => request<null>('DELETE', '/portal/auth/session'),
  run: <R,>(name: `portal.${string}`, input: Record<string, unknown> = {}) =>
    request<{ result: R }>('POST', `/portal/api/commands/${name}`, { input }).then((r) => r.result),
};

export type Run = <R,>(name: `portal.${string}`, input?: Record<string, unknown>) => Promise<R>;

/** Where the portal's pages get their data and hang their links. A signed-in
 *  vendor contact has the default. A person at the company previewing a
 *  vendor's portal (`Preview.tsx`) gets the same pages with another `run`,
 *  another base path, and `preview` set, which disables everything that
 *  writes; the server refuses those commands whatever the page does. */
export interface PortalView {
  run: Run;
  /** The path the pages are under: `/portal`, or the preview's. */
  base: string;
  preview: { portalEnabled: boolean; back: string } | null;
}

export const PortalViewContext = createContext<PortalView>({ run: portal.run, base: '/portal', preview: null });
export const usePortal = () => useContext(PortalViewContext);
