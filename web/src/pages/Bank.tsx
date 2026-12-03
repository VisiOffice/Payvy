// Bank settings: the bank bills are paid from (Mercury) and the banks Payvy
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

interface Connection {
  health?: RampHealthState;
  id: string;
  provider: 'mercury' | 'rho' | 'ramp';
  environment: 'production' | 'sandbox';
  mode: 'request' | 'direct' | 'read_only' | 'setup';
  account_name: string;
  created_at: string;
  created_by: string;
  webhook_id?: string | null;
}

interface BankState {
  ramp_available: boolean;
  /** The addresses this server calls a bank from, if it was told them. */
  outbound_ips?: string[];
  connection: Connection | null;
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
          <PayingBank connection={bank.connection} outboundIps={bank.outbound_ips ?? []} onChange={load} />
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
  const name = c.provider === 'rho' ? 'Rho' : c.provider === 'ramp' ? 'Ramp' : 'Mercury';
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
            await run('bank.disconnect', c.provider === 'rho' ? { provider: 'rho' } : {});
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

const MODE: Record<string, string> = {
  request: 'Each payment waits in Mercury for an admin to approve it',
  direct: 'Payments are sent as soon as a bill is released',
};

function PayingBank({ connection, outboundIps, onChange }: { connection: Connection | null; outboundIps: string[]; onChange: () => void }) {
  const [replacing, setReplacing] = useState(false);
  const [tokenForm, setTokenForm] = useState(false);
  const c = connection;
  return (
    <VStack gap={3}>
      <VStack gap={1}>
        <Heading level={2}>{c?.provider === 'ramp' ? 'Selected bank' : 'Pays bills'}</Heading>
        <Text type="supporting">{c?.provider === 'ramp' ? 'Ramp is selected for setup. Payments are not enabled.' : 'When a person releases a bill, Payvy asks this bank to pay the vendor.'}</Text>
      </VStack>
      <Card>
        {c && !replacing ? (
          <VStack gap={4}>
            <HStack gap={2} vAlign="center" wrap="wrap">
              <Text weight="semibold">{c.provider === 'ramp' ? 'Ramp' : 'Mercury'}</Text>
              {c.environment === 'sandbox' && <Badge label="Sandbox" variant="warning" />}
            </HStack>
            <MetadataList>
              <MetadataListItem label="Pays from">{c.account_name}</MetadataListItem>
              <MetadataListItem label="Payments">{c.mode === 'setup' ? 'Disabled — setup only' : MODE[c.mode] ?? c.mode}</MetadataListItem>
              <MetadataListItem label="Updates">
                {c.provider === 'ramp' ? 'Access renews automatically' : c.webhook_id ? 'As they happen' : 'Checked every minute'}
              </MetadataListItem>
              {c.provider === 'mercury' && c.mode === 'direct' && outboundIps.length > 0 && (
                <MetadataListItem label="Payvy's IP address">
                  <VStack gap={1}>
                    <AllowedAddresses ips={outboundIps} />
                    <Text type="supporting">Keep it on the token's allowlist in Mercury, or Mercury refuses payments.</Text>
                  </VStack>
                </MetadataListItem>
              )}
            </MetadataList>
            {c.provider === 'ramp' && <RampHealth connectionId={c.id} health={c.health} onChanged={onChange} />}
            <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
              <Connected c={c} />
              <HStack gap={2}>
                {c.provider === 'mercury' && (
                  <Allowed command="bank.replace_token">
                    <Button label="Replace token…" variant="ghost" onClick={() => setTokenForm(true)} />
                  </Allowed>
                )}
                <Button label="Replace with Mercury" variant="ghost" onClick={() => setReplacing(true)} />
                <Disconnect
                  c={c}
                  consequence={c.provider === 'ramp' ? 'Ramp setup is disconnected. Bills released afterwards are paid outside Payvy.' : 'No new payments go through Mercury. Payments already sent are still tracked until they finish. Bills released afterwards are paid outside Payvy.'}
                  onDone={onChange}
                />
              </HStack>
            </HStack>
            {tokenForm && c.provider === 'mercury' && (
              <ReplaceToken c={c} onDone={() => { setTokenForm(false); onChange(); }} onCancel={() => setTokenForm(false)} />
            )}
          </VStack>
        ) : (
          <VStack gap={4}>
            {!c && (
              <Text type="supporting">
                No bank pays bills yet. Until one does, you release a bill, pay it however you normally do, and mark it
                paid.
              </Text>
            )}
            {c && <Text type="supporting">Connecting again replaces {c.account_name}.</Text>}
            <ConnectMercury
              outboundIps={outboundIps}
              onCancel={c ? () => setReplacing(false) : undefined}
              onConnected={() => {
                setReplacing(false);
                onChange();
              }}
            />
          </VStack>
        )}
      </Card>
    </VStack>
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
      const input = { token, ...(mode === 'keep' ? {} : { mode }) };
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
      await run('bank.replace_token', { token, ...(mode === 'keep' ? {} : { mode }) }, confirmToken);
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
