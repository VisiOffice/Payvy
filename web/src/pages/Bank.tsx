// Bank settings: the bank bills are paid from (Mercury, Airwallex) and the banks Payvy
// only reads (Rho). Connecting and disconnecting are a person's acts
// (bank.connect and bank.disconnect are person_only), so they live here.
import { useCallback, useEffect, useState } from 'react';
import { AlertDialog } from '@astryxdesign/core/AlertDialog';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { RadioList, RadioListItem } from '@astryxdesign/core/RadioList';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { preview, run } from '../api/client';
import { date, money } from '../money';
import { Page } from '../Page';
import { Allowed } from '../permissions';
import { RampConnection } from './RampConnection';
import { RampHealth, type RampHealthState } from './RampHealth';

interface NachaOriginator {
  bank_name: string;
  destination_routing: string;
  odfi_routing: string;
  immediate_origin_last_four: string;
  company_id_last_four: string;
  company_name: string;
  entry_description: string;
  default_sec_code: 'CCD' | 'PPD';
  line_ending: 'crlf' | 'lf';
  balanced: boolean;
  offset_routing?: string | null;
  offset_account_last_four?: string | null;
  offset_account_type?: 'checking' | 'savings' | null;
  include_addenda: boolean;
}

/** What an Airwallex key was seen to do, and what its transfers showed. */
interface AirwallexState {
  can: {
    balances: boolean; transactions: boolean; beneficiaries: boolean;
    cards?: boolean;
    transfers: 'unknown' | 'allowed' | 'refused';
    beneficiaries_write?: 'unknown' | 'allowed' | 'refused';
  };
  delegate_cardholder_id?: string | null;
  approval: 'unknown' | 'on' | 'off';
  unknown_status?: string | null;
  webhook_status?: { configured: boolean; last_event_at?: string | null };
}

interface Connection {
  health?: RampHealthState;
  nacha?: NachaOriginator;
  airwallex?: AirwallexState | null;
  id: string;
  provider: 'mercury' | 'rho' | 'ramp' | 'nacha' | 'airwallex';
  environment: 'production' | 'sandbox';
  mode: 'request' | 'direct' | 'read_only' | 'setup' | 'file_export' | 'api';
  account_name: string;
  created_at: string;
  created_by: string;
  webhook_id?: string | null;
  is_default?: boolean;
}

interface BankState {
  ramp_available: boolean;
  nacha_available?: boolean;
  /** The addresses this server calls a bank from, if it was told them. */
  outbound_ips?: string[];
  /** The default paying connection. */
  connection: Connection | null;
  /** Every live paying connection, the default first (#242). */
  paying?: Connection[];
  connections: (Connection & { capability: 'pay' | 'read_only' | 'setup' })[];
}

interface Account {
  id: string;
  name: string;
  available_cents: number;
}

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

export function Bank() {
  const [bank, setBank] = useState<BankState | null>(null);
  const [error, setError] = useState<string | null>(null);

  const load = useCallback(() => {
    run<BankState>('bank.get', {})
      .then((r) => {
        setBank(r.result);
        setError(null);
      })
      .catch((e) => setError(message(e)));
  }, []);
  useEffect(load, [load]);
  useEffect(() => {
    const timer = window.setInterval(() => { if (!document.hidden) load(); }, 30_000);
    const refresh = () => load();
    window.addEventListener('focus', refresh);
    return () => { window.clearInterval(timer); window.removeEventListener('focus', refresh); };
  }, [load]);

  const rho = bank?.connections.find((c) => c.provider === 'rho' && c.capability === 'read_only') ?? null;

  return (
    <Page
      narrow
      title="Bank"
      description="The bank bills are paid from, and the banks Payvy reads. Payvy keeps each token encrypted and never holds money or account numbers."
    >
      {error && <Banner status="error" title="Couldn't load your bank connections" description={error} />}
      {!bank && !error && <Spinner label="Loading" />}
      {bank && (
        <>
          <PayingBank
            paying={bank.paying ?? (bank.connection ? [bank.connection] : [])}
            outboundIps={bank.outbound_ips ?? []}
            nachaAvailable={Boolean(bank.nacha_available)}
            onChange={load}
          />
          <section id="ramp-connect" style={{ scrollMarginTop: 24 }}>
            <RampConnection available={bank.ramp_available} onChanged={load} />
          </section>
          <ReadingBank connection={rho} onChange={load} />
        </>
      )}
    </Page>
  );
}

function Connected({ c }: { c: Connection }) {
  return (
    <Text type="supporting">
      Connected by {c.created_by} on {date(c.created_at)}
    </Text>
  );
}

function Disconnect({ c, consequence, onDone }: { c: Connection; consequence: string; onDone: () => void }) {
  const [open, setOpen] = useState(false);
  const [busy, setBusy] = useState(false);
  const toast = useToast();
  const name = providerName(c.provider);
  return (
    <>
      <Button label="Disconnect" variant="ghost" onClick={() => setOpen(true)} />
      <AlertDialog
        isOpen={open}
        onOpenChange={setOpen}
        title={`Disconnect ${name}?`}
        description={consequence}
        actionLabel="Disconnect"
        isActionLoading={busy}
        onAction={async () => {
          setBusy(true);
          try {
            await run('bank.disconnect', c.provider === 'rho' ? { provider: 'rho' } : { connection_id: c.id });
            toast({ body: `Disconnected ${name}` });
            setOpen(false);
            onDone();
          } catch (e) {
            toast({ body: message(e), type: 'error' });
          } finally {
            setBusy(false);
          }
        }}
      />
    </>
  );
}

// ── Pays bills ──────────────────────────────────────────────────────────────

function providerName(p: Connection['provider']): string {
  return p === 'rho' ? 'Rho' : p === 'ramp' ? 'Ramp' : p === 'nacha' ? 'NACHA file export' : p === 'airwallex' ? 'Airwallex' : 'Mercury';
}

const APPROVAL: Record<AirwallexState['approval'], string> = {
  on: 'On: each payment waits in Airwallex for approval',
  off: 'Off: Airwallex sends payments without approval',
  unknown: 'Not seen yet: shown after the first payment',
};

/** The scopes to tick when making the Airwallex API key. */
const AIRWALLEX_SCOPES = [
  'Balances: Read',
  'Financial Transactions: Read',
  'Beneficiaries: Read',
  'Transfers: Write',
  "Beneficiaries: Write (optional: lets a person enter a vendor's bank details in Payvy)",
  'Issuing → Cardholders: Read / Write (optional: for cards on file)',
  'Issuing → Cards: Read / Write (optional: for cards on file)',
  'Issuing → Authorizations and Transactions: Read (optional: for cards on file)',
];

const MODE: Record<string, string> = {
  request: 'Each payment waits in Mercury for an admin to approve it',
  direct: 'Payments are sent as soon as a bill is released',
  file_export: 'Exported as standard 94-character NACHA .ach batch files for your bank portal',
  api: 'Payvy creates each transfer from the USD wallet when a bill is released',
};

function PayingBank({
  paying,
  outboundIps,
  nachaAvailable,
  onChange,
}: {
  paying: Connection[];
  outboundIps: string[];
  nachaAvailable: boolean;
  onChange: () => void;
}) {
  const [adding, setAdding] = useState(false);
  const [providerTab, setProviderTab] = useState<'mercury' | 'airwallex' | 'nacha'>('mercury');
  const only = paying.length === 1 ? paying[0] : null;
  return (
    <VStack gap={3}>
      <VStack gap={1}>
        <Heading level={2}>{only?.provider === 'ramp' ? 'Selected bank' : 'Pays bills'}</Heading>
        <Text type="supporting">
          {paying.length > 1
            ? "Payvy pays each vendor through its preferred bank when it has a payee there, else through the default bank. Each bank keeps its own payees and cards."
            : only?.provider === 'ramp'
              ? 'Ramp is selected for setup. Payments are not enabled.'
              : only?.provider === 'nacha'
                ? 'Payvy exports standard NACHA .ach batch files for upload to your US commercial bank portal.'
                : 'When a person releases a bill, Payvy asks this bank to pay the vendor.'}
        </Text>
      </VStack>
      {paying.map((c) => (
        <PayingCard
          key={c.id}
          c={c}
          several={paying.length > 1}
          outboundIps={outboundIps}
          onChange={onChange}
        />
      ))}
      {paying.length > 0 && !adding && (
        <Allowed command="bank.connect">
          <HStack gap={2}>
            <Button label="Add another bank" variant="secondary" onClick={() => setAdding(true)} />
          </HStack>
        </Allowed>
      )}
      {(paying.length === 0 || adding) && (
        <Card>
          <VStack gap={4}>
            {paying.length === 0 ? (
              <Text type="supporting">
                No bank pays bills yet. Until one does, you release a bill, pay it however you normally do, and mark it
                paid.
              </Text>
            ) : (
              <Text type="supporting">
                A new bank is added beside the others; the default stays as it is. Connecting an account that is
                already connected again replaces it.
              </Text>
            )}
            <SegmentedControl
              label="Paying bank"
              size="sm"
              value={providerTab}
              onChange={(v) => setProviderTab(v === 'nacha' ? 'nacha' : v === 'airwallex' ? 'airwallex' : 'mercury')}
            >
              <SegmentedControlItem value="mercury" label="Mercury" />
              <SegmentedControlItem value="airwallex" label="Airwallex" />
              <SegmentedControlItem value="nacha" label="NACHA file export (any US bank)" />
            </SegmentedControl>
            {providerTab === 'airwallex' ? (
              <ConnectAirwallex
                outboundIps={outboundIps}
                onCancel={paying.length ? () => setAdding(false) : undefined}
                onConnected={() => {
                  setAdding(false);
                  onChange();
                }}
              />
            ) : providerTab === 'mercury' ? (
              <ConnectMercury
                outboundIps={outboundIps}
                onCancel={paying.length ? () => setAdding(false) : undefined}
                onConnected={() => {
                  setAdding(false);
                  onChange();
                }}
              />
            ) : (
              <ConnectNacha
                available={nachaAvailable}
                onCancel={paying.length ? () => setAdding(false) : undefined}
                onConnected={() => {
                  setAdding(false);
                  onChange();
                }}
              />
            )}
          </VStack>
        </Card>
      )}
    </VStack>
  );
}

/** One paying bank: what it is, how it pays, and what a person can do with it. */
function PayingCard({
  c,
  several,
  outboundIps,
  onChange,
}: {
  c: Connection;
  several: boolean;
  outboundIps: string[];
  onChange: () => void;
}) {
  const [tokenForm, setTokenForm] = useState(false);
  const toast = useToast();
  const afterwards = several
    ? 'Its payees and cards stop applying; your other banks keep paying.'
    : 'Bills released afterwards are paid outside Payvy.';
  async function makeDefault() {
    try {
      await run('bank.set_default', { connection_id: c.id });
      toast({ body: `${providerName(c.provider)} is now the default bank` });
      onChange();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
      throw e;
    }
  }
  return (
    <Card>
          <VStack gap={4}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Text weight="semibold">{providerName(c.provider)}</Text>
              {several && c.is_default && <Badge label="Default" variant="success" />}
              {c.environment === 'sandbox' && <Badge label="Sandbox" variant="warning" />}
              {c.provider === 'nacha' && <Badge label="File export" variant="info" />}
            </HStack>
            {c.provider === 'nacha' && c.nacha ? (
              <MetadataList>
                <MetadataListItem label="Bank">{c.nacha.bank_name}</MetadataListItem>
                <MetadataListItem label="Routing">
                  {c.nacha.destination_routing}
                  {c.nacha.odfi_routing !== c.nacha.destination_routing ? ` (ODFI ${c.nacha.odfi_routing})` : ''}
                </MetadataListItem>
                <MetadataListItem label="Origin">
                  {c.nacha.company_name} · ID ••{c.nacha.immediate_origin_last_four}
                  {c.nacha.company_id_last_four !== c.nacha.immediate_origin_last_four
                    ? ` · Company ID ••${c.nacha.company_id_last_four}`
                    : ''}
                </MetadataListItem>
                <MetadataListItem label="Format">
                  {c.nacha.default_sec_code} · {c.nacha.entry_description} · {c.nacha.line_ending.toUpperCase()} ·{' '}
                  {c.nacha.balanced
                    ? `Balanced (offset ••${c.nacha.offset_account_last_four ?? ''})`
                    : 'Unbalanced'}
                  {c.nacha.include_addenda ? ' · Addenda' : ''}
                </MetadataListItem>
              </MetadataList>
            ) : (
              <MetadataList>
                <MetadataListItem label="Pays from">{c.account_name}</MetadataListItem>
                <MetadataListItem label="Payments">
                  {c.mode === 'setup' ? 'Disabled — setup only' : MODE[c.mode] ?? c.mode}
                </MetadataListItem>
                <MetadataListItem label="Updates">
                  {c.provider === 'ramp'
                    ? 'Access renews automatically'
                    : c.provider === 'airwallex'
                      ? c.airwallex?.webhook_status?.configured
                        ? 'As they happen, and checked every minute'
                        : 'Checked every minute'
                      : c.webhook_id
                        ? 'As they happen'
                        : 'Checked every minute'}
                </MetadataListItem>
                {c.provider === 'airwallex' && c.airwallex && (
                  <>
                    <MetadataListItem label="Key can">
                      <AirwallexAbilities a={c.airwallex} />
                    </MetadataListItem>
                    <MetadataListItem label="Approval in Airwallex">{APPROVAL[c.airwallex.approval]}</MetadataListItem>
                    {c.airwallex.unknown_status && (
                      <MetadataListItem label="Unrecognised status">
                        Airwallex reported {c.airwallex.unknown_status}; Payvy changed nothing. Check the payment in Airwallex.
                      </MetadataListItem>
                    )}
                  </>
                )}
                {c.provider === 'airwallex' && outboundIps.length > 0 && (
                  <MetadataListItem label="Payvy's IP address">
                    <VStack gap={1}>
                      <AllowedAddresses ips={outboundIps} />
                      <Text type="supporting">If the key has an IP allowlist in Airwallex, keep this address on it.</Text>
                    </VStack>
                  </MetadataListItem>
                )}
                {c.provider === 'mercury' && c.mode === 'direct' && outboundIps.length > 0 && (
                  <MetadataListItem label="Payvy's IP address">
                    <VStack gap={1}>
                      <AllowedAddresses ips={outboundIps} />
                      <Text type="supporting">Keep it on the token's allowlist in Mercury, or Mercury refuses payments.</Text>
                    </VStack>
                  </MetadataListItem>
                )}
              </MetadataList>
            )}
            {c.provider === 'ramp' && <RampHealth connectionId={c.id} health={c.health} onChanged={onChange} />}
            <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
              <Connected c={c} />
              <HStack gap={2}>
                {c.provider === 'nacha' && (
                  <Allowed command="nacha.batch_list">
                    <Button label="View NACHA batches" variant="secondary" href="/nacha-batches" />
                  </Allowed>
                )}
                {(c.provider === 'mercury' || c.provider === 'airwallex') && (
                  <Allowed command="bank.replace_token">
                    <Button label={c.provider === 'airwallex' ? 'Replace key…' : 'Replace token…'} variant="ghost" onClick={() => setTokenForm(true)} />
                  </Allowed>
                )}
                {several && !c.is_default && c.mode !== 'setup' && c.mode !== 'file_export' && (
                  <Allowed command="bank.set_default">
                    <Button label="Make default" variant="secondary" clickAction={makeDefault} />
                  </Allowed>
                )}
                <Disconnect
                  c={c}
                  consequence={
                    c.provider === 'ramp'
                      ? 'Ramp setup is disconnected. ' + afterwards
                      : c.provider === 'nacha'
                        ? 'NACHA file export is disconnected. ' + afterwards
                        : c.provider === 'airwallex'
                          ? 'No new payments go through Airwallex. Payments already sent are still tracked until they finish. ' + afterwards
                          : 'No new payments go through Mercury. Payments already sent are still tracked until they finish. ' + afterwards
                  }
                  onDone={onChange}
                />
              </HStack>
            </HStack>
            {tokenForm && c.provider === 'mercury' && (
              <ReplaceToken c={c} onDone={() => { setTokenForm(false); onChange(); }} onCancel={() => setTokenForm(false)} />
            )}
            {tokenForm && c.provider === 'airwallex' && (
              <ReplaceAirwallexKey c={c} onDone={() => { setTokenForm(false); onChange(); }} onCancel={() => setTokenForm(false)} />
            )}
            {c.provider === 'airwallex' && <AirwallexWebhook c={c} onChange={onChange} />}
          </VStack>
    </Card>
  );
}

/** Mercury lists the accounts to choose from in its refusal; offer them as a choice. */
function accountChoices(err: string): { value: string; label: string }[] | null {
  const m = /pick the account bills are paid from with account_id: (.+)$/.exec(err);
  if (!m) return null;
  const out = [...(m[1] ?? '').matchAll(/(.+?) \(([^)]+)\)(?:, |$)/g)].map((x) => ({
    value: x[2] ?? '',
    label: x[1] ?? '',
  }));
  return out.length ? out : null;
}

/** Each address with its own Copy button: Mercury's allowlist takes one at a time. */
function AllowedAddresses({ ips }: { ips: string[] }) {
  const toast = useToast();
  async function copy(ip: string) {
    try {
      await navigator.clipboard.writeText(ip);
      toast({ body: 'Copied' });
    } catch {
      toast({ body: "Couldn't copy. Select the address and copy it instead.", type: 'error' });
    }
  }
  return (
    <VStack gap={1}>
      {ips.map((ip) => (
        <HStack key={ip} gap={3} vAlign="center" wrap="wrap">
          <code aria-label="Payvy's IP address">{ip}</code>
          <Button label="Copy" variant="secondary" size="sm" onClick={() => void copy(ip)} />
        </HStack>
      ))}
    </VStack>
  );
}

/** Airwallex webhooks: the URL to register there, and the secret to paste here. */
function AirwallexWebhook({ c, onChange }: { c: Connection; onChange: () => void }) {
  const [secret, setSecret] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const toast = useToast();
  const status = c.airwallex?.webhook_status;
  const url = `${window.location.origin}/webhooks/airwallex/${c.id}`;

  async function copyUrl() {
    try {
      await navigator.clipboard.writeText(url);
      toast({ body: 'Copied' });
    } catch {
      toast({ body: "Couldn't copy. Select the address and copy it instead.", type: 'error' });
    }
  }

  async function save() {
    setBusy(true);
    setError(null);
    try {
      await run('bank.airwallex_webhook_secret', { secret, connection_id: c.id });
      setSecret('');
      toast({ body: 'Webhook secret saved' });
      onChange();
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <VStack gap={2}>
      <Text weight="semibold">Payment updates as they happen</Text>
      <Text type="supporting">
        In Airwallex, open Developer → Webhooks, add this address, and choose the events{' '}
        <code>payout.transfer.*</code> and <code>issuing.card_transaction.*</code>. Then paste the endpoint secret Airwallex shows for it here. Payvy still
        checks every minute, so nothing is lost if an event is missed.
      </Text>
      <HStack gap={3} vAlign="center" wrap="wrap">
        <code aria-label="Airwallex webhook address">{url}</code>
        <Button label="Copy" variant="secondary" size="sm" onClick={() => void copyUrl()} />
      </HStack>
      <Text type="supporting">
        {status?.configured
          ? status.last_event_at
            ? `Last verified event arrived ${date(status.last_event_at)}.`
            : 'Secret saved; no verified event has arrived yet.'
          : 'No webhook secret saved yet.'}
      </Text>
      <Allowed command="bank.airwallex_webhook_secret">
        <TextInput
          label={status?.configured ? 'Replace webhook secret' : 'Webhook secret'}
          type="password"
          value={secret}
          onChange={(v) => setSecret(v)}
          isDisabled={busy}
        />
        {error && <Banner status="error" title={error} />}
        <Button label="Save secret" variant="secondary" isDisabled={busy || !secret.trim()} clickAction={save} />
      </Allowed>
    </VStack>
  );
}

function ReplaceToken({ c, onDone, onCancel }: { c: Connection; onDone: () => void; onCancel: () => void }) {
  const [token, setToken] = useState('');
  const [mode, setMode] = useState<'keep' | 'request' | 'direct'>('keep');
  const [reviewed, setReviewed] = useState<string | null>(null);
  const [confirmToken, setConfirmToken] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const toast = useToast();

  async function review() {
    setBusy(true);
    setError(null);
    try {
      const input = { token, connection_id: c.id, ...(mode === 'keep' ? {} : { mode }) };
      const p = await preview<{ account_name: string }>('bank.replace_token', input);
      setConfirmToken(p.confirm_token ?? null);
      setReviewed(`The new token reaches ${p.result.account_name}. Payees and cards on file keep applying.`);
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  async function replace() {
    if (!confirmToken) return;
    setBusy(true);
    setError(null);
    try {
      await run('bank.replace_token', { token, connection_id: c.id, ...(mode === 'keep' ? {} : { mode }) }, confirmToken);
      setToken('');
      toast({ body: 'Token replaced; payees and cards on file keep applying' });
      onDone();
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <VStack gap={3}>
      <Text weight="semibold">Replace the Mercury token</Text>
      <Text type="supporting">
        For {c.account_name}. Mercury can't add a permission to an existing token, so a new token is how this
        connection gains one. Payees and cards on file belong to this connection and keep applying.
      </Text>
      <TextInput label="New Mercury API token" type="password" value={token}
        onChange={(v) => { setToken(v); setReviewed(null); setConfirmToken(null); }} isDisabled={busy} />
      <Selector label="Payments" value={mode} onChange={(v) => { setMode(v as typeof mode); setReviewed(null); setConfirmToken(null); }}
        options={[
          { value: 'keep', label: `Keep as now (${c.mode === 'direct' ? 'send at once' : 'approve in Mercury'})` },
          { value: 'request', label: 'Approve each one in Mercury' },
          { value: 'direct', label: 'Send at once' },
        ]} isDisabled={busy} />
      {reviewed && <Banner status="info" title={reviewed} />}
      {error && <Banner status="error" title={error} />}
      <HStack gap={2}>
        {!reviewed
          ? <Button label="Review" variant="secondary" isDisabled={busy || !token.trim()} clickAction={review} />
          : <Button label="Replace token" variant="primary" isDisabled={busy} clickAction={replace} />}
        <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={onCancel} />
      </HStack>
    </VStack>
  );
}

function ConnectMercury({ outboundIps, onConnected, onCancel }: { outboundIps: string[]; onConnected: () => void; onCancel?: () => void }) {
  const [mode, setMode] = useState<'request' | 'direct'>('request');
  const [token, setToken] = useState('');
  const [sandbox, setSandbox] = useState(false);
  const [choices, setChoices] = useState<{ value: string; label: string }[] | null>(null);
  const [account, setAccount] = useState<string | undefined>();
  const [error, setError] = useState<string | null>(null);
  const toast = useToast();

  async function connect() {
    setError(null);
    try {
      await run('bank.connect', {
        provider: 'mercury',
        token,
        mode,
        environment: sandbox ? 'sandbox' : 'production',
        ...(account ? { account_id: account } : {}),
      });
      toast({ body: 'Mercury connected' });
      onConnected();
    } catch (e) {
      const m = message(e);
      const options = accountChoices(m);
      if (options) setChoices(options);
      else setError(m);
    }
  }

  return (
    <VStack gap={4}>
      <RadioList
        label="How payments are sent"
        value={mode}
        onChange={(v) => setMode(v === 'direct' ? 'direct' : 'request')}
      >
        <RadioListItem
          value="request"
          label="Approve each one in Mercury (recommended)"
          description="Payvy asks Mercury to pay; a Mercury admin approves it there. Use a new Custom token with read access to accounts, transactions and recipients, plus RequestSendMoney (and webhooks, if offered). Mercury can't add scopes to a token later."
        />
        <RadioListItem
          value="direct"
          label="Send at once"
          description={`Mercury pays as soon as a person releases the bill in Payvy. Use a Read and Write token, with Payvy's IP address${outboundIps.length ? ` (${outboundIps.join(', ')})` : ''} on its allowlist.`}
        />
      </RadioList>
      {mode === 'direct' && (outboundIps.length > 0 ? (
        <VStack gap={2}>
          <Text>
            {outboundIps.length === 1
              ? "When you make the token in Mercury, add this address to its IP allowlist. Mercury refuses the token from anywhere else."
              : "When you make the token in Mercury, add each of these addresses to its IP allowlist. Mercury refuses the token from anywhere else."}
          </Text>
          <AllowedAddresses ips={outboundIps} />
        </VStack>
      ) : (
        <Banner
          status="warning"
          title="This server hasn't been told its public IP address"
          description="Mercury needs it on the token's allowlist. Ask whoever runs this server for the address; setting PAYVY_OUTBOUND_IP shows it here."
        />
      ))}
      <TextInput
        label="Mercury API token"
        type="password"
        description="In Mercury: Settings → Tokens. To let Payvy invite vendors to enter their bank details, also give the token permission to create recipient invites. The token is shown once there; Payvy never shows it again."
        value={token}
        onChange={setToken}
        autoComplete="off"
      />
      <CheckboxInput label="Sandbox account" description="For testing with Mercury's sandbox." value={sandbox} onChange={setSandbox} />
      {choices && (
        <Selector
          label="Pay bills from"
          placeholder="Choose an account"
          options={choices}
          value={account}
          onChange={setAccount}
        />
      )}
      {choices && !account && <Text type="supporting">This token can use more than one account. Choose the one bills are paid from.</Text>}
      {error && <Banner status="error" title={error} />}
      <HStack gap={2}>
        <Button
          label="Connect Mercury"
          variant="primary"
          isDisabled={!token.trim() || (!!choices && !account)}
          clickAction={connect}
        />
        {onCancel && <Button label="Cancel" variant="ghost" onClick={onCancel} />}
      </HStack>
    </VStack>
  );
}

function AirwallexAbilities({ a }: { a: AirwallexState }) {
  const item = (ok: boolean, label: string) => `${ok ? '✓' : '✗'} ${label}`;
  return (
    <VStack gap={0}>
      <Text>{item(a.can.balances, 'Read balances')}</Text>
      <Text>{item(a.can.transactions, 'Read transactions')}</Text>
      <Text>{item(a.can.beneficiaries, 'Read beneficiaries')}</Text>
      <Text>{item(Boolean(a.can.cards), 'Read cards (Issuing)')}</Text>
      <Text>
        {a.can.transfers === 'unknown'
          ? '? Create transfers (known after the first payment)'
          : item(a.can.transfers === 'allowed', 'Create transfers')}
      </Text>
      {a.can.transfers === 'refused' && (
        <Text type="supporting">Airwallex refused this key a transfer. Replace it with one that has Transfers: Write.</Text>
      )}
      <Text>
        {(a.can.beneficiaries_write ?? 'unknown') === 'unknown'
          ? "? Create beneficiaries (known when someone first enters a vendor's bank details)"
          : item(a.can.beneficiaries_write === 'allowed', 'Create beneficiaries')}
      </Text>
      {a.can.beneficiaries_write === 'refused' && (
        <Text type="supporting">Airwallex refused this key a beneficiary. To enter vendors' bank details in Payvy, replace it with one that has Beneficiaries: Write.</Text>
      )}
    </VStack>
  );
}

function AirwallexScopes() {
  return (
    <VStack gap={1}>
      <Text>In Airwallex: Settings → Developer → API keys → Create a restricted key, and tick:</Text>
      <ul style={{ margin: 0, paddingLeft: 20 }}>
        {AIRWALLEX_SCOPES.map((s) => <li key={s}><Text>{s}</Text></li>)}
      </ul>
      <Text type="supporting">PAN Tokens and Digital Wallet Tokens are not needed.</Text>
    </VStack>
  );
}

function ConnectAirwallex({ outboundIps, onConnected, onCancel }: { outboundIps: string[]; onConnected: () => void; onCancel?: () => void }) {
  const [clientId, setClientId] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [accountId, setAccountId] = useState('');
  const [sandbox, setSandbox] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const toast = useToast();

  async function connect() {
    setError(null);
    try {
      const r = await run<{ warnings?: string[] }>('bank.connect', {
        provider: 'airwallex',
        client_id: clientId,
        api_key: apiKey,
        environment: sandbox ? 'sandbox' : 'production',
        ...(accountId.trim() ? { account_id: accountId.trim() } : {}),
      });
      setApiKey('');
      const warnings = r.result.warnings ?? [];
      toast({ body: warnings.length ? `Airwallex connected. ${warnings.join(' ')}` : 'Airwallex connected' });
      onConnected();
    } catch (e) {
      setError(message(e));
    }
  }

  return (
    <VStack gap={4}>
      <Text type="supporting">
        Payvy pays from your Airwallex USD wallet to the beneficiaries you save in Airwallex, by ACH, wire, FedNow or
        check. If your Airwallex account requires approval for transfers, each payment waits there for it.
      </Text>
      <AirwallexScopes />
      {outboundIps.length > 0 && (
        <VStack gap={2}>
          <Text>Optional: to limit the key to this server, add {outboundIps.length === 1 ? 'this address' : 'these addresses'} to its IP allowlist.</Text>
          <AllowedAddresses ips={outboundIps} />
        </VStack>
      )}
      <TextInput label="Client ID" value={clientId} onChange={setClientId} autoComplete="off" />
      <TextInput
        label="API key"
        type="password"
        description="Airwallex shows the key once; Payvy keeps it encrypted and never shows it again."
        value={apiKey}
        onChange={setApiKey}
        autoComplete="off"
      />
      <TextInput
        label="Account ID (optional)"
        description="Only for a key that reaches several Airwallex accounts: the one bills are paid from."
        value={accountId}
        onChange={setAccountId}
        autoComplete="off"
      />
      <CheckboxInput label="Sandbox account" description="For testing with Airwallex's sandbox." value={sandbox} onChange={setSandbox} />
      {error && <Banner status="error" title={error} />}
      <HStack gap={2}>
        <Button label="Connect Airwallex" variant="primary" isDisabled={!clientId.trim() || !apiKey.trim()} clickAction={connect} />
        {onCancel && <Button label="Cancel" variant="ghost" onClick={onCancel} />}
      </HStack>
    </VStack>
  );
}

function ReplaceAirwallexKey({ c, onDone, onCancel }: { c: Connection; onDone: () => void; onCancel: () => void }) {
  const [clientId, setClientId] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [confirmToken, setConfirmToken] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const toast = useToast();
  const input = { client_id: clientId, api_key: apiKey, connection_id: c.id };
  const reset = () => setConfirmToken(null);

  async function review() {
    setBusy(true);
    setError(null);
    try {
      const p = await preview('bank.replace_token', input);
      setConfirmToken(p.confirm_token ?? null);
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  async function replace() {
    if (!confirmToken) return;
    setBusy(true);
    setError(null);
    try {
      await run('bank.replace_token', input, confirmToken);
      setApiKey('');
      toast({ body: 'Key replaced; payees on file keep applying' });
      onDone();
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <VStack gap={3}>
      <Text weight="semibold">Replace the Airwallex key</Text>
      <Text type="supporting">For {c.account_name}. Payees on file belong to this connection and keep applying.</Text>
      <AirwallexScopes />
      <TextInput label="Client ID" value={clientId} onChange={(v) => { setClientId(v); reset(); }} isDisabled={busy} autoComplete="off" />
      <TextInput label="API key" type="password" value={apiKey} onChange={(v) => { setApiKey(v); reset(); }} isDisabled={busy} autoComplete="off" />
      {confirmToken && <Banner status="info" title="Airwallex accepted the new key." />}
      {error && <Banner status="error" title={error} />}
      <HStack gap={2}>
        {!confirmToken
          ? <Button label="Review" variant="secondary" isDisabled={busy || !clientId.trim() || !apiKey.trim()} clickAction={review} />
          : <Button label="Replace key" variant="primary" isDisabled={busy} clickAction={replace} />}
        <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={onCancel} />
      </HStack>
    </VStack>
  );
}

function abaCheck(r: string): boolean {
  if (!/^\d{9}$/.test(r) || r === '000000000') return false;
  const d = [...r].map((c) => Number(c));
  return (3 * (d[0]! + d[3]! + d[6]!) + 7 * (d[1]! + d[4]! + d[7]!) + (d[2]! + d[5]! + d[8]!)) % 10 === 0;
}

function ConnectNacha({
  available,
  onConnected,
  onCancel,
}: {
  available: boolean;
  onConnected: () => void;
  onCancel?: () => void;
}) {
  const [bankName, setBankName] = useState('');
  const [destinationRouting, setDestinationRouting] = useState('');
  const [immediateOrigin, setImmediateOrigin] = useState('');
  const [companyName, setCompanyName] = useState('');
  const [defaultSec, setDefaultSec] = useState<'CCD' | 'PPD'>('CCD');
  const [entryDescription, setEntryDescription] = useState('VENDOR PAY');
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [odfiRouting, setOdfiRouting] = useState('');
  const [companyId, setCompanyId] = useState('');
  const [lineEnding, setLineEnding] = useState<'crlf' | 'lf'>('crlf');
  const [includeAddenda, setIncludeAddenda] = useState(false);
  const [balanced, setBalanced] = useState(false);
  const [offsetRouting, setOffsetRouting] = useState('');
  const [offsetAccount, setOffsetAccount] = useState('');
  const [offsetAccountType, setOffsetAccountType] = useState<'checking' | 'savings'>('checking');
  const [error, setError] = useState<string | null>(null);
  const toast = useToast();

  if (!available) {
    return (
      <Banner
        status="info"
        title="NACHA file export isn't configured on this server"
        description="Set PAYVY_NACHA_KEY (64 hex characters, distinct from PAYVY_SECRETS_KEY) in the server environment to enable NACHA batch export."
      />
    );
  }

  const badRouting = destinationRouting.length === 9 && !abaCheck(destinationRouting);

  async function connect() {
    setError(null);
    try {
      await run('bank.connect', {
        provider: 'nacha',
        bank_name: bankName,
        destination_routing: destinationRouting,
        immediate_origin: immediateOrigin,
        company_name: companyName,
        default_sec_code: defaultSec,
        entry_description: entryDescription,
        line_ending: lineEnding,
        include_addenda: includeAddenda,
        balanced,
        ...(odfiRouting.trim() ? { odfi_routing: odfiRouting.trim() } : {}),
        ...(companyId.trim() ? { company_id: companyId.trim() } : {}),
        ...(balanced
          ? {
              offset_routing: offsetRouting,
              offset_account: offsetAccount,
              offset_account_type: offsetAccountType,
            }
          : {}),
      });
      toast({ body: 'NACHA file export connected' });
      onConnected();
    } catch (e) {
      setError(message(e));
    }
  }

  const ready =
    bankName.trim() &&
    destinationRouting.trim() &&
    immediateOrigin.trim() &&
    companyName.trim() &&
    (!balanced || (offsetRouting.trim() && offsetAccount.trim()));

  return (
    <VStack gap={4}>
      <Text type="supporting">
        Export standard 94-character NACHA .ach files to upload into Chase, Bank of America, Wells Fargo, Citi, or any
        US commercial bank portal. Vendor bank numbers are encrypted under PAYVY_NACHA_KEY.
      </Text>
      <TextInput label="Bank name" description="Immediate Destination Name (up to 23 ASCII characters)." value={bankName} onChange={setBankName} isRequired />
      <TextInput
        label="Destination routing number"
        description={badRouting ? 'That 9-digit routing number fails the ABA check digit.' : '9-digit ABA routing number from your bank’s ACH spec.'}
        value={destinationRouting}
        onChange={setDestinationRouting}
        isRequired
      />
      <TextInput
        label="Immediate Origin ID"
        description="10-character bank-assigned origin ID (e.g. 1 + 9-digit EIN) or 9-digit routing number."
        type="password"
        value={immediateOrigin}
        onChange={setImmediateOrigin}
        isRequired
        autoComplete="off"
      />
      <TextInput label="Company name" description="Up to 16 ASCII characters shown on vendor bank statements." value={companyName} onChange={setCompanyName} isRequired />
      <HStack gap={2} wrap="wrap">
        <Selector
          label="Default SEC code"
          value={defaultSec}
          onChange={(v) => setDefaultSec(v === 'PPD' ? 'PPD' : 'CCD')}
          options={[
            { value: 'CCD', label: 'CCD (business)' },
            { value: 'PPD', label: 'PPD (individual)' },
          ]}
        />
        <TextInput
          label="Entry description"
          description="Up to 10 ASCII characters."
          value={entryDescription}
          onChange={setEntryDescription}
        />
      </HStack>

      <Button
        label={showAdvanced ? 'Hide bank-specific options' : 'Bank-specific options'}
        variant="ghost"
        size="sm"
        onClick={() => setShowAdvanced((v) => !v)}
      />

      {showAdvanced && (
        <VStack gap={3}>
          <TextInput
            label="ODFI routing number (optional)"
            description="Leave blank to use Destination routing."
            value={odfiRouting}
            onChange={setOdfiRouting}
          />
          <TextInput
            label="Company ID (optional)"
            description="Leave blank to use Immediate Origin ID."
            type="password"
            value={companyId}
            onChange={setCompanyId}
            autoComplete="off"
          />
          <Selector
            label="Line ending"
            value={lineEnding}
            onChange={(v) => setLineEnding(v === 'lf' ? 'lf' : 'crlf')}
            options={[
              { value: 'crlf', label: 'CRLF (\\r\\n — standard)' },
              { value: 'lf', label: 'LF (\\n)' },
            ]}
          />
          <CheckboxInput
            label="Include addenda records"
            description="Appends a Type 05 addenda record with the invoice reference after each entry."
            value={includeAddenda}
            onChange={setIncludeAddenda}
          />
          <CheckboxInput
            label="Balanced file (include offset debit)"
            description="Appends an offsetting debit entry to your own account in each batch. Verify with your bank before enabling."
            value={balanced}
            onChange={setBalanced}
          />
          {balanced && (
            <VStack gap={3}>
              <TextInput label="Offset routing number" value={offsetRouting} onChange={setOffsetRouting} isRequired />
              <TextInput label="Offset account number" type="password" value={offsetAccount} onChange={setOffsetAccount} isRequired autoComplete="off" />
              <Selector
                label="Offset account type"
                value={offsetAccountType}
                onChange={(v) => setOffsetAccountType(v === 'savings' ? 'savings' : 'checking')}
                options={[
                  { value: 'checking', label: 'Checking' },
                  { value: 'savings', label: 'Savings' },
                ]}
              />
            </VStack>
          )}
        </VStack>
      )}

      {error && <Banner status="error" title={error} />}
      <HStack gap={2}>
        <Button label="Connect NACHA" variant="primary" isDisabled={!ready} clickAction={connect} />
        {onCancel && <Button label="Cancel" variant="ghost" onClick={onCancel} />}
      </HStack>
    </VStack>
  );
}

// ── Reads balances ──────────────────────────────────────────────────────────

function ReadingBank({ connection, onChange }: { connection: Connection | null; onChange: () => void }) {
  const [accounts, setAccounts] = useState<Account[] | null>(null);
  const [error, setError] = useState<string | null>(null);

  useEffect(() => {
    setAccounts(null);
    setError(null);
    if (!connection) return;
    run<{ accounts: Account[] }>('bank.accounts', {})
      .then((r) => setAccounts(r.result.accounts))
      .catch((e) => setError(message(e)));
  }, [connection]);

  const c = connection;
  return (
    <VStack gap={3}>
      <VStack gap={1}>
        <Heading level={2}>Reads balances</Heading>
        <Text type="supporting">
          A bank Payvy only reads: balances and transactions, for you and your agents. It never pays a bill.
        </Text>
      </VStack>
      <Card>
        {c ? (
          <VStack gap={4}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Text weight="semibold">Rho</Text>
              <Badge label="Read only" />
              {c.environment === 'sandbox' && <Badge label="Sandbox" variant="warning" />}
            </HStack>
            {error && <Banner status="error" title="Couldn't read Rho" description={error} />}
            {!accounts && !error && <Spinner label="Reading accounts" />}
            {accounts && (
              <VStack gap={2}>
                {accounts.map((a) => (
                  <HStack key={a.id} gap={3} hAlign="between">
                    <Text>{a.name}</Text>
                    <Text hasTabularNumbers weight={a.available_cents ? 'semibold' : undefined}>
                      {money(a.available_cents)}
                    </Text>
                  </HStack>
                ))}
              </VStack>
            )}
            <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
              <Connected c={c} />
              <Disconnect
                c={c}
                consequence="Payvy stops reading Rho. Nothing about paying bills changes."
                onDone={onChange}
              />
            </HStack>
          </VStack>
        ) : (
          <ConnectRho onConnected={onChange} />
        )}
      </Card>
    </VStack>
  );
}

function ConnectRho({ onConnected }: { onConnected: () => void }) {
  const [token, setToken] = useState('');
  const [sandbox, setSandbox] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const toast = useToast();

  async function connect() {
    setError(null);
    try {
      await run('bank.connect', { provider: 'rho', token, environment: sandbox ? 'sandbox' : 'production' });
      toast({ body: 'Rho connected' });
      onConnected();
    } catch (e) {
      setError(message(e));
    }
  }

  return (
    <VStack gap={4}>
      <Text type="supporting">Not connected.</Text>
      <TextInput
        label="Rho API token"
        type="password"
        description="In Rho: Settings → API → Access Tokens, with accounts:read and transactions:read only."
        value={token}
        onChange={setToken}
        autoComplete="off"
      />
      <CheckboxInput label="Sandbox account" description="For testing with Rho's sandbox." value={sandbox} onChange={setSandbox} />
      {error && <Banner status="error" title={error} />}
      <HStack gap={2}>
        <Button label="Connect Rho" variant="primary" isDisabled={!token.trim()} clickAction={connect} />
      </HStack>
    </VStack>
  );
}
