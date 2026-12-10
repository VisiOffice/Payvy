// Stand-ins for Mercury and Rho, so bank settings and recipient invitations
// talk to something real over HTTP. The server reaches them only through
// sandbox connections in debug builds (PAYVY_MERCURY_SANDBOX_URL,
// PAYVY_RHO_SANDBOX_URL). A token of "bad" is refused, like an expired one.
// /mercury/test/* lets a test look inside or move an invitation along, or
// put a charge on a card.
import http from 'node:http';
import { randomUUID } from 'node:crypto';

/** A Mercury token that reaches two accounts, so Payvy must ask which pays. */
export const TWO_ACCOUNT_TOKEN = 'merc-good';

const MERCURY_ACCOUNTS = [
  { id: 'merc-ops', name: 'Mercury Checking ••4410', status: 'active', availableBalance: 52_000.25 },
  { id: 'merc-payroll', name: 'Mercury Payroll ••7781', status: 'active', availableBalance: 1_250 },
];

const RHO_ACCOUNTS = [
  { id: 'rho-cash', account_name: 'Cash (Checking)', balance: { amount: 11_726_353, currency: 'USD' } },
  { id: 'rho-treasury', account_name: 'Treasury', balance: { amount: 0, currency: 'USD' } },
];

const RHO_TRANSACTIONS = [
  {
    id: 'txn-1', account_id: 'rho-cash', account_name: 'Cash (Checking)', transaction_type: 'check_payment',
    status: 'settled', amount: { amount: -7000, currency: 'USD' }, counterparty_name: 'Green Grounds Landscaping',
    initiated_at: '2026-10-14T08:00:48Z', posted_at: '2026-10-15T08:00:00Z',
  },
];

/** The company's cards. Only the last four ever reach Payvy. */
const MERCURY_CARDS = [
  { id: 'card-bins', lastFour: '4242', nickname: 'Bins', nameOnCard: 'Ops', kind: 'credit', status: 'active', type: 'virtual' },
  { id: 'card-fuel', lastFour: '1111', nickname: 'Fuel', nameOnCard: 'Ops', kind: 'debit', status: 'active', type: 'physical' },
];

/** The recipient an invitation turns into once the vendor completes it. */
const INVITED_RECIPIENT = {
  id: 'recipient-invited', name: 'Invited vendor', status: 'active', emails: ['vendor@example.com'],
  electronicRoutingInfo: { accountNumber: '000123456789', routingNumber: '121000248' },
};

function send(res: http.ServerResponse, status: number, body: unknown) {
  res.writeHead(status, { 'content-type': 'application/json' });
  res.end(JSON.stringify(body));
}

async function json(req: http.IncomingMessage): Promise<Record<string, unknown>> {
  const chunks: Buffer[] = [];
  for await (const chunk of req) chunks.push(Buffer.from(chunk));
  return chunks.length ? JSON.parse(Buffer.concat(chunks).toString()) : {};
}

export function startFakeBank(port: number): Promise<http.Server> {
  const invites = new Map<string, Record<string, unknown>>();
  let posts = 0;
  let recipientPosts = 0;
  let rampTokenStatus = 200;
  let rampTokenTtl = 3600;
  let rampTokenRequests = 0;
  let rampWrites = 0;
  const cardHolder = { userId: '00000000-0000-4000-8000-000000000042', firstName: 'Test', lastName: 'Cardholder' };
  const cards = new Map<string, Record<string, unknown>>(
    MERCURY_CARDS.map(card => [card.id, {
      ...card, userId: cardHolder.userId, accountId: '00000000-0000-4000-8000-000000000007',
      spendLimitType: 'cardLimit', isAgentCard: false, isSingleUse: false,
      spendLimit: { amountCents: 100_000, interval: 'yearly' },
    }]),
  );
  const cardTransactions: Record<string, unknown>[] = [];
  const transfers: Record<string, unknown>[] = [];
  let approved = false;

  const server = http.createServer(async (req, res) => {
    const path = new URL(req.url ?? '/', 'http://bank').pathname;

    if (path === '/ramp/test/config') {
      const config = await json(req);
      if (config.reset) { rampTokenStatus = 200; rampTokenTtl = 3600; rampTokenRequests = 0; rampWrites = 0; }
      if (typeof config.tokenStatus === 'number') rampTokenStatus = config.tokenStatus;
      if (typeof config.tokenTtl === 'number') rampTokenTtl = config.tokenTtl;
      return send(res, 200, { tokenRequests: rampTokenRequests, writes: rampWrites });
    }
    if (path.startsWith('/developer/v1/')) {
      const id = '00000000-0000-4000-8000-000000000001';
      const second = '00000000-0000-4000-8000-000000000002';
      const page = (data: unknown) => ({ data, page: { next: null } });
      if (path === '/developer/v1/token' && req.method === 'POST') {
        rampTokenRequests++;
        if (rampTokenStatus !== 200) return send(res, rampTokenStatus, { private: 'fake-secret-error-must-stay-server-side' });
        return send(res, 200, {
          access_token: 'fake-ramp-access', refresh_token: 'fake-ramp-refresh', expires_in: rampTokenTtl,
          token_type: 'Bearer', scope: 'business:read entities:read bank_accounts:read vendors:read payments:read',
        });
      }
      if (req.method !== 'GET') { rampWrites++; return send(res, 405, { error: 'Ramp writes are forbidden' }); }
      if (req.headers.authorization !== 'Bearer fake-ramp-access') return send(res, 401, {});
      if (path.endsWith('/business')) return send(res, 200, { id, business_name_legal: 'Ramp Test Company', active: true });
      if (path.endsWith('/entities')) return send(res, 200, page([{ id, entity_name: 'US Operations', currency: 'USD', payment_accounts: [{ id, account_name: 'Operating', account_number_last_four: '0042', currency: 'USD' }] }]));
      if (path.endsWith('/bank-accounts')) return send(res, 200, page([{ id, account_name: 'Operating', account_number_last_four: '0042', has_ach_details: true }]));
      if (path === `/developer/v1/vendors/${id}`) return send(res, 200, { id, name: 'Ramp Supplier', is_active: true });
      if (path.endsWith('/vendors')) return send(res, 200, page([{ id, name: 'Ramp Supplier', is_active: true }]));
      if (path.endsWith('/payment-methods')) return send(res, 200, page([
        { id, type: 'ACH', account_number_last_four: '1234', fee: { amount: 0, currency_code: 'USD', minor_unit_conversion_rate: 100 } },
        { id: second, type: 'ACH', account_number_last_four: '5678', fee: { amount: 100, currency_code: 'USD', minor_unit_conversion_rate: 100 } },
      ]));
      return send(res, 404, {});
    }

    // Test controls: how many invitations were sent; complete them all.
    if (path === '/mercury/test/posts') return send(res, 200, { posts, recipientPosts, transfers });
    if (path === '/mercury/test/approve') {
      approved = true;
      return send(res, 200, {});
    }
    if (path === '/mercury/test/charge') {
      const charge = await json(req);
      const at = String(charge.at ?? new Date().toISOString());
      const previous = cardTransactions.findIndex(t => t.id === charge.id && t.cardId === charge.cardId);
      const card = cards.get(String(charge.cardId));
      const limit = card?.spendLimit as { amountCents: number; interval: string } | undefined;
      // Authorizations consume room immediately, settlement of the same transaction consumes it once.
      // Each interval is a rolling window: a charge counts from its
      // authorization until the window has passed (a year for yearly).
      const windowMs = { daily: 86_400_000, weekly: 7 * 86_400_000, monthly: 30 * 86_400_000, yearly: 365 * 86_400_000 }[limit?.interval ?? ''];
      if (previous < 0 && limit && windowMs && Number(charge.amount) < 0
          && ['pending', 'sent'].includes(String(charge.status ?? 'sent'))) {
        const now = Date.parse(at);
        const spend = cardTransactions.filter(t => t.cardId === charge.cardId
          && ['pending', 'sent'].includes(String(t.status))
          && Date.parse(String(t.createdAt)) > now - windowMs && Date.parse(String(t.createdAt)) <= now)
          .reduce((cents, t) => cents + Math.max(0, -Math.round(Number(t.amount) * 100)), 0);
        if (spend - Math.round(Number(charge.amount) * 100) > limit.amountCents) {
          return send(res, 422, { declined: true });
        }
      }
      if (previous >= 0) cardTransactions.splice(previous, 1);
      cardTransactions.push({
        id: charge.id, cardId: charge.cardId, amount: charge.amount, status: charge.status ?? 'sent',
        kind: 'creditCardTransaction', counterpartyName: 'CARD VENDOR', createdAt: at,
        postedAt: charge.status === 'pending' ? null : at,
      });
      return send(res, 200, {});
    }
    if (path === '/mercury/test/complete') {
      for (const invite of invites.values()) Object.assign(invite, { status: 'completed', recipientId: INVITED_RECIPIENT.id });
      return send(res, 200, {});
    }

    if (req.headers.authorization === 'Bearer bad') {
      return send(res, 401, { title: 'Unauthorized', detail: 'token is not valid', errors: [{ message: 'token is not valid' }] });
    }

    if (path === '/mercury/accounts' && new URL(req.url ?? '/', 'http://bank').searchParams.has('limit')) {
      return send(res, 200, { accounts: [{ id: '00000000-0000-4000-8000-000000000008', name: 'Test Checking', kind: 'checking', status: 'active' }], page: {} });
    }
    if (path === '/mercury/accounts') {
      const accounts =
        req.headers.authorization === `Bearer ${TWO_ACCOUNT_TOKEN}` ? MERCURY_ACCOUNTS : MERCURY_ACCOUNTS.slice(0, 1);
      return send(res, 200, { accounts });
    }
    if (path === '/mercury/users') return send(res, 200, { users: [cardHolder], page: {} });
    if (path === '/mercury/cards' && req.method === 'POST') {
      const input = await json(req);
      if (input.type !== 'virtual' || input.userId !== cardHolder.userId ||
          !['debit', 'credit'].includes(String(input.kind)) || (input.kind === 'debit' && !input.accountId)) {
        return send(res, 400, {});
      }
      const id = randomUUID();
      const card = { ...input, id, accountId: input.accountId ?? '00000000-0000-4000-8000-000000000007', lastFour: '8402', status: 'active', isAgentCard: false,
        isSingleUse: false, spendLimitType: 'cardLimit' };
      cards.set(id, card);
      return send(res, 200, card);
    }
    if (path === '/mercury/cards') return send(res, 200, { cards: [...cards.values()], page: {} });
    if (path.startsWith('/mercury/cards/')) {
      const card = cards.get(path.slice('/mercury/cards/'.length));
      if (!card) return send(res, 404, {});
      if (req.method === 'POST') {
        const input = await json(req);
        const limit = input.spendLimit as { amountCents?: number; interval?: string } | undefined;
        const old = card.spendLimit as { amountCents: number; interval: string };
        if (!limit || !Number.isSafeInteger(limit.amountCents) || limit.amountCents! < 0 ||
            !['daily','weekly','monthly','yearly'].includes(String(limit.interval)) ||
            (old.interval === limit.interval && old.amountCents === limit.amountCents)) return send(res, 400, {});
        card.spendLimit = limit;
      }
      return send(res, 200, card);
    }
    if (path === '/mercury/transactions') {
      const cards = new URL(req.url ?? '/', 'http://bank').searchParams.getAll('cardId');
      return send(res, 200, { transactions: cardTransactions.filter((t) => cards.includes(String(t.cardId))), page: {} });
    }
    if (path === '/mercury/recipients' && req.method === 'POST') {
      const body = await json(req);
      recipientPosts++;
      return send(res, 200, { ...body, id: `recipient-entered-${recipientPosts}`, status: 'active', defaultPaymentMethod: 'ach' });
    }
    if (path === '/mercury/recipients' && req.method !== 'POST') {
      return send(res, 200, {
        recipients: [{
          id: 'recipient-1', name: 'Fake Bank Recipient', status: 'active', emails: ['ar@example.com'],
          electronicRoutingInfo: { accountNumber: '000123456789', routingNumber: '121000248' },
        }],
      });
    }
    if (path.startsWith('/mercury/account/') && path.endsWith('/request-send-money') && req.method === 'POST') {
      const body = await json(req);
      transfers.push(body);
      return send(res, 200, { requestId: `req-${transfers.length}`, status: 'pendingApproval' });
    }
    if (path.startsWith('/mercury/request-send-money/')) {
      return send(res, 200, { requestId: path.split('/').pop(), status: approved ? 'approved' : 'pendingApproval' });
    }
    if (path.startsWith('/mercury/account/') && path.endsWith('/transactions') && req.method !== 'POST') {
      // A payment the bank approved becomes a sent transaction.
      const txns = approved
        ? transfers.map((_, i) => ({
            id: `txn-req-${i + 1}`, status: 'sent', amount: transfers[i]!.amount,
            requestId: `req-${i + 1}`, counterpartyName: 'Fake Bank Recipient',
            createdAt: new Date().toISOString(),
          }))
        : [];
      return send(res, 200, { transactions: txns });
    }
    if (path.startsWith('/mercury/account/') && path.includes('/transaction/') && req.method !== 'POST') {
      const id = path.split('/').pop() ?? '';
      return send(res, 200, { id, status: 'sent', createdAt: new Date().toISOString() });
    }
    if (path === '/mercury/recipients/invites' && req.method === 'POST') {
      const body = await json(req);
      const id = `invite-${++posts}`;
      const invite = {
        id, status: 'created', name: body.name, contactEmail: body.contactEmail, paymentMethods: body.paymentMethods,
        requireTaxDocument: body.requireTaxDocument, recipientId: null, createdAt: new Date().toISOString(),
        // A capability link: Payvy must never store or show it.
        onboardingUrl: 'https://mercury.com/secret-invite-capability',
      };
      invites.set(id, invite);
      return send(res, 201, invite);
    }
    if (path.startsWith('/mercury/recipients/invites/')) {
      const invite = invites.get(path.split('/').pop() ?? '');
      return send(res, invite ? 200 : 404, invite ?? {});
    }
    if (path === `/mercury/recipient/${INVITED_RECIPIENT.id}`) return send(res, 200, INVITED_RECIPIENT);
    if (path === '/mercury/recipient/recipient-1') {
      return send(res, 200, {
        id: 'recipient-1', name: 'Fake Bank Recipient', status: 'active', emails: ['ar@example.com'],
        electronicRoutingInfo: { accountNumber: '000123456789', routingNumber: '121000248' },
      });
    }

    if (path === '/rho/accounts') return send(res, 200, { accounts: RHO_ACCOUNTS, page: { next_page_token: null } });
    if (path === '/rho/transactions') {
      return send(res, 200, { transactions: RHO_TRANSACTIONS, page: { next_page_token: null } });
    }
    send(res, 404, { title: 'Not found' });
  });
  return new Promise((resolve) => server.listen(port, '127.0.0.1', () => resolve(server)));
}
