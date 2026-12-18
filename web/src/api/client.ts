// The web app calls the same commands as agents and the MCP server, signed in
// by the session cookie. Inputs are typed from the server's command list
// (commands.gen.ts); results are what each command documents.
import type { CommandInputs, CommandName } from './commands.gen';

export class ApiError extends Error {
  constructor(
    public status: number,
    public code: string,
    message: string,
  ) {
    super(message);
  }
}

/** Every cookie-signed call carries this; the server refuses one without it. */
const CLIENT = { 'x-payvy-client': 'web' };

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
    if (res.status === 403) window.dispatchEvent(new Event('payvy:access-changed'));
    const e = data?.error ?? {};
    throw new ApiError(res.status, e.code ?? 'error', e.message ?? res.statusText);
  }
  return data as T;
}

export interface Me {
  roles: import('../permissions').Role[];
  commands: CommandName[];
  person: { actor: string; name: string; email: string };
  /** YYYY-MM-DD at the server clock in this company's zone. */
  today: string;
  organization: { id: string; name: string; time_zone: string; created_at: string };
  /** Features the company turned on. */
  features: { purchase_orders: boolean };
  /** Every company this address can sign in to, this one included.
   *  Optional: a server older than the app doesn't send it. */
  companies?: Company[];
  /** How this browser session was authenticated. */
  session?: { auth_method: 'link' | 'sso' | 'suite'; sso_connection_id: string | null };
  /** Shared sign-in and organisation directory state for this server/company. */
  suite?: { configured: boolean; linked: boolean; enforced: boolean };
  /** What the company's plan includes. Self-hosted: everything. Optional:
   *  a server older than the app doesn't send it, which means everything on. */
  plan?: { hosted: boolean; provisional?: boolean; reader: boolean; payments: boolean; sso?: boolean; billing?: boolean; own_reader_key?: boolean };
  /** Whether this server converts Word and Excel files to PDF. Optional:
   *  a server older than the app doesn't send it, which means it can't. */
  office_converter_available?: boolean;
}

export interface Company {
  id: string;
  name: string;
}

/** Opening a link to an address in several companies: pick one with the ticket. */
export interface Choice {
  choose: Company[];
  ticket: string;
  expires_in_minutes: number;
}

export type LinkResponse = { message: string } | { sso_redirect: string };

export function isSsoRedirect(r: LinkResponse): r is { sso_redirect: string } {
  return 'sso_redirect' in r;
}

export interface SuiteConfig {
  enabled: boolean;
  start_url?: string;
  apps_url?: string;
}

export interface SuiteChoiceInfo {
  email: string;
  companies: Company[];
  creatable_organisations: { directory_organisation_id: string; name: string }[];
  return_to: string;
}

export interface SignOutResult {
  sign_out_url?: string;
}

export const auth = {
  requestLink: (email: string, return_to?: string, by_link = false) =>
    request<LinkResponse>('POST', '/auth/link', { email, return_to, ...(by_link && { by_link }) }),
  redeem: (token: string) => request<Me | Choice>('POST', '/auth/session', { token }),
  choose: (ticket: string, org_id: string) => request<Me>('POST', '/auth/session/choose', { ticket, org_id }),
  switchTo: (org_id: string) => request<Me>('POST', '/auth/session/switch', { org_id }),
  me: () => request<Me>('GET', '/auth/session'),
  signOut: () => request<SignOutResult | null>('DELETE', '/auth/session'),
  suiteConfig: () => request<SuiteConfig>('GET', '/auth/suite/config'),
  suiteChoiceInfo: (ticket: string) => request<SuiteChoiceInfo>('POST', '/auth/suite/choice-info', { ticket }),
  suiteChoose: (ticket: string, org_id: string) => request<Me>('POST', '/auth/suite/choose', { ticket, org_id }),
  suiteCreateCompany: (ticket: string, directory_organisation_id: string, name?: string) =>
    request<Me>('POST', '/auth/suite/create-company', { ticket, directory_organisation_id, ...(name && { name }) }),
};

export function isChoice(r: Me | Choice): r is Choice {
  return 'choose' in r;
}

export interface Committed<R> {
  command: string;
  mode: 'commit';
  result: R;
  events: string[];
}

export interface Previewed<R> {
  command: string;
  mode: 'preview';
  result: R;
  events: string[];
  /** Present for confirmed commands: quote it to commit exactly this. */
  confirm_token?: string;
}

/** Runs a command. Confirmed-tier commands need `confirmToken` from a preview. */
export function run<R = unknown, N extends CommandName = CommandName>(
  name: N,
  input: CommandInputs[N],
  confirmToken?: string,
): Promise<Committed<R>> {
  return request<Committed<R>>('POST', `/api/commands/${name}`, {
    input,
    mode: 'commit',
    confirm_token: confirmToken,
  }).then(result => {
    // Keep navigation counts current after writes, including actions on the same page.
    if (result.events.length) window.dispatchEvent(new Event('payvy:changed'));
    return result;
  });
}

/** Shows what a command would do, changing nothing. */
export function preview<R = unknown, N extends CommandName = CommandName>(
  name: N,
  input: CommandInputs[N],
): Promise<Previewed<R>> {
  return request('POST', `/api/commands/${name}`, { input, mode: 'preview' });
}

/** Issues a single-use download ticket via `nacha.batch_download`, redeems it
 *  over POST (keeping the ticket out of URLs/logs), and triggers a browser
 *  download of the `.ach` file. */
export async function downloadNachaBatch(batchId: string): Promise<{
  filename: string;
  download_count: number;
  sha256: string;
}> {
  const issued = await run<{
    ticket: string;
    filename: string;
    download_count: number;
    sha256: string;
  }>('nacha.batch_download', { batch_id: batchId });
  const { ticket, filename, download_count, sha256 } = issued.result;
  const res = await fetch('/api/nacha-batches/download', {
    method: 'POST',
    credentials: 'same-origin',
    headers: { ...CLIENT, 'content-type': 'application/json' },
    body: JSON.stringify({ ticket }),
  });
  if (!res.ok) {
    if (res.status === 403) window.dispatchEvent(new Event('payvy:access-changed'));
    const text = await res.text();
    let e: { code?: string; message?: string } = {};
    try {
      e = (text ? JSON.parse(text)?.error : null) ?? {};
    } catch {
      // non-JSON error body
    }
    throw new ApiError(res.status, e.code ?? 'error', e.message ?? res.statusText);
  }
  const blob = await res.blob();
  const url = URL.createObjectURL(blob);
  const a = document.createElement('a');
  a.href = url;
  a.download = filename;
  document.body.appendChild(a);
  a.click();
  a.remove();
  window.setTimeout(() => URL.revokeObjectURL(url), 1000);
  return { filename, download_count, sha256 };
}
