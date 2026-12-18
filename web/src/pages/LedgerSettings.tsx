// Settings > Ledger: connect VisiBooks, read its accounts and vendors
// (ledger.sync), say how bills post, and link each vendor to its ledger
// vendor. The API key is write-only: sealed by the server at connect and
// never shown again. Payvy never moves money and never owns the books; it
// posts what the bank already did (or is about to do, at approval) to the
// company's own ledger, per company, by an Admin.
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { HStack } from '@astryxdesign/core/HStack';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { useToast } from '@astryxdesign/core/Toast';
import { Page } from '../Page';
import { LedgerOAuthPanel, type OAuthProviderOption } from './LedgerOAuthPanel';
import { preview, run } from '../api/client';
import type { CommandName } from '../api/commands.gen';

interface Account {
  id: string;
  name: string;
  account_type?: string | null;
  sub_type?: string | null;
  inactive: boolean;
}

interface LedgerCapabilities {
  provider: string;
  display_name: string;
  auth_kind: 'api_key_with_origin' | 'o_auth2_authorization_code';
  supports_sandbox: boolean;
  supports_ap_account: boolean;
  supports_void_bill: 'void' | 'delete' | 'unsupported';
  supports_void_payment: 'void' | 'delete' | 'unsupported';
  supports_credit_adjustment: boolean;
  reverse_credit_before_void?: boolean;
  supports_document_link: boolean;
  supports_file_attachment: boolean;
  supports_bank_reference: boolean;
}

interface AvailableProvider {
  provider: string;
  display_name: string;
  configured: boolean;
  capabilities: LedgerCapabilities;
}

interface LedgerHealth {
  status: 'connected' | 'retrying' | 'paused' | 'needs_auth';
  reason?: string | null;
  access_expired: boolean;
  access_expires_at?: string | null;
  refresh_expires_at?: string | null;
  last_checked_at?: string | null;
  next_check_at?: string | null;
  failures: number;
}

interface DriftWarning {
  kind: 'ap_account' | 'default_expense_account' | 'default_segment' | 'bank_account_map' | 'linked_vendor';
  external_id: string;
  name?: string | null;
  reason: 'inactive' | 'archived' | 'missing';
  message: string;
  bank_key?: string;
  bank_label?: string;
  vendor_id?: string;
  vendor_name?: string;
  field?: string;
}

interface LedgerSettings {
  connected: boolean;
  connection_id?: string;
  provider?: string;
  capabilities?: LedgerCapabilities | null;
  available_providers?: AvailableProvider[];
  origin?: string | null;
  entity?: string;
  entity_name?: string | null;
  currency?: string;
  post_when?: 'approval' | 'payment';
  ap_account_id?: string | null;
  defaults?: Record<string, unknown>;
  bank_account_map?: Record<string, string>;
  status?: string;
  health?: LedgerHealth | null;
  catalog_synced_at?: string | null;
  accounts?: Account[];
  drift_warnings?: DriftWarning[];
}

interface BankConnection {
  id: string;
  provider: string;
  account_name: string;
  capability: string;
}

interface VendorRow {
  vendor_id: string;
  name: string;
  linked: { external_id: string; name: string; archived: boolean } | null;
  suggestion: { external_id: string; name: string; reason: 'external_id' | 'name' } | null;
}

interface Matches {
  connected: boolean;
  vendors: VendorRow[];
  ledger_vendors: { external_id: string; name: string; linked_to: string | null }[];
  summary?: { linked: number; suggested: number; unmatched: number };
}

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

/** Preview, then commit with the token: the confirmed tier's two steps. */
async function confirmed<R>(name: CommandName, input: never) {
  const p = await preview<R>(name, input);
  return run<R>(name, input, p.confirm_token);
}

export function LedgerSettings() {
  const [data, setData] = useState<LedgerSettings | null>(null);
  const [matches, setMatches] = useState<Matches | null>(null);
  const [banks, setBanks] = useState<BankConnection[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [apiProvider, setApiProvider] = useState<'visibooks' | 'open_http'>('visibooks');
  const [origin, setOrigin] = useState('');
  const [entity, setEntity] = useState('');
  const [apiKey, setApiKey] = useState('');
  const [postWhen, setPostWhen] = useState<'approval' | 'payment'>('approval');
  const [apAccount, setApAccount] = useState('');
  const [expenseAccount, setExpenseAccount] = useState('');
  const [bankMap, setBankMap] = useState<Record<string, string>>({});
  const [picks, setPicks] = useState<Record<string, string>>({});
  const toast = useToast();

  const load = useCallback(async () => {
    try {
      const s = (await run<LedgerSettings>('ledger.settings', {})).result;
      setData(s);
      if (s.post_when) setPostWhen(s.post_when);
      setApAccount(s.ap_account_id ?? '');
      const expense = s.defaults?.expense_account_id;
      setExpenseAccount(typeof expense === 'string' ? expense : '');
      setBankMap(s.bank_account_map ?? {});
      if (s.connected) {
        setMatches((await run<Matches>('ledger.vendor_matches', {})).result);
        const b = (await run<{ connections: BankConnection[] }>('bank.get', {})).result;
        setBanks((b.connections ?? []).filter(c => c.capability === 'pay'));
      }
      setError(null);
    } catch (e) {
      setError(message(e));
    }
  }, []);
  useEffect(() => { void load(); }, [load]);

  async function connect() {
    setBusy(true);
    try {
      const input = {
        provider: apiProvider,
        origin: origin.trim(),
        entity: entity.trim(),
        api_key: apiKey,
        post_when: postWhen,
      };
      await confirmed<LedgerSettings>('ledger.connect', input as never);
      setApiKey('');
      const label = apiProvider === 'open_http' ? 'Open HTTP Ledger' : 'VisiBooks';
      toast({ body: `${label} connected. Syncing its accounts and vendors…` });
      await sync(label);
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  async function reconnectOAuth() {
    if (!data?.provider) return;
    setBusy(true);
    try {
      const r = await run<{ authorize_url: string }>('ledger.authorize', {
        provider: data.provider as 'qbo' | 'xero' | 'netsuite',
      });
      sessionStorage.setItem('payvy:ledger-oauth-provider', data.provider);
      window.location.assign(r.result.authorize_url);
    } catch (e) {
      toast({ body: message(e), type: 'error' });
      setBusy(false);
    }
  }

  async function renewOAuth() {
    if (!data?.connection_id) return;
    setBusy(true);
    try {
      await run('ledger.renew', { connection_id: data.connection_id });
      toast({ body: `${providerName} connection checked` });
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  async function disconnect() {
    setBusy(true);
    try {
      await confirmed('ledger.disconnect', {} as never);
      toast({ body: `${providerName} disconnected` });
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  async function sync(label?: string) {
    setBusy(true);
    try {
      const r = (await run<{ counts: Record<string, { total: number }>; vendors: { linked: number; suggested: number; unmatched: number } }>('ledger.sync', {})).result;
      toast({ body: `Synced ${r.counts.accounts?.total ?? 0} accounts and ${r.counts.vendors?.total ?? 0} vendors from ${label ?? providerName}` });
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  async function save() {
    setBusy(true);
    try {
      const defaults = { ...(data?.defaults ?? {}) } as Record<string, unknown>;
      if (expenseAccount) defaults.expense_account_id = expenseAccount; else delete defaults.expense_account_id;
      const map = Object.fromEntries(Object.entries(bankMap).filter(([, v]) => v));
      await confirmed<LedgerSettings>('ledger.configure', {
        post_when: postWhen,
        ap_account_id: apAccount || null,
        defaults,
        bank_account_map: map,
      } as never);
      toast({ body: 'Ledger settings saved' });
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
      await load();
    } finally { setBusy(false); }
  }

  async function link(vendor: VendorRow, externalId: string | null) {
    setBusy(true);
    try {
      await run('ledger.link_vendor', { vendor_id: vendor.vendor_id, external_id: externalId });
      toast({ body: externalId ? `${vendor.name} linked` : `${vendor.name} unlinked` });
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  const providerName = data?.capabilities?.display_name ?? data?.provider ?? 'Ledger';
  const supportsApAccount = data?.capabilities?.supports_ap_account ?? true;
  const isOAuth = data?.capabilities?.auth_kind === 'o_auth2_authorization_code';
  const oauthProviders: OAuthProviderOption[] = (data?.available_providers ?? [])
    .filter(p => p.capabilities.auth_kind === 'o_auth2_authorization_code')
    .map(p => ({
      provider: p.provider as 'qbo' | 'xero' | 'netsuite',
      display_name: p.display_name,
      configured: p.configured,
    }));
  const accounts = (data?.accounts ?? []).filter(a => !a.inactive);
  const option = (a: Account) => ({ value: a.id, label: a.name });
  const expenseOptions = accounts
    .filter(a => !a.account_type || a.account_type === 'expense' || a.account_type === 'cogs')
    .map(option);
  const apOptions = accounts
    .filter(a => !a.account_type || a.account_type === 'liability' || a.account_type === 'accounts_payable')
    .map(option);
  const bankOptions = accounts
    .filter(a =>
      !a.account_type
      || a.account_type === 'bank'
      || a.account_type === 'credit_card'
      || (a.account_type === 'asset' && (a.sub_type === 'bank' || a.sub_type === 'cash'))
      || a.sub_type === 'credit_card'
    )
    .map(option);
  const free = (matches?.ledger_vendors ?? []).filter(v => !v.linked_to);
  const synced = data?.catalog_synced_at ? new Date(data.catalog_synced_at).toLocaleString() : null;

  return (
    <Page title="Ledger" narrow description="Post bills and payments to the company's own books. Payvy initiates payments through your bank and records them in your ledger.">
      {error && <Banner status="error" title="Couldn't load ledger settings" description={error} />}
      {data?.connected && data.status === 'needs_auth' && (
        <Banner status="warning" title={`${providerName} needs authentication`}
          description="Queued posts are paused until an Admin reconnects with fresh credentials. Existing vendor and bill links are preserved." />
      )}
      {data?.connected && (data.drift_warnings?.length ?? 0) > 0 && (
        <Banner
          status="warning"
          title={
            data.drift_warnings!.length === 1
              ? `1 ${providerName} mapping needs attention`
              : `${data.drift_warnings!.length} ${providerName} mappings need attention`
          }
          description={data.drift_warnings!.map(w => w.message).join(' ')}
        />
      )}
      {!data && !error && <Spinner label="Loading ledger settings" />}
      {data && (
        <LedgerOAuthPanel
          providers={oauthProviders}
          connected={data.connected}
          onActivated={async () => {
            await load();
            await sync('the ledger');
          }}
        />
      )}
      {data && !data.connected && (
        <Card>
          <VStack gap={3}>
            <Text weight="semibold">
              {apiProvider === 'open_http' ? 'Connect Open HTTP Ledger' : 'Connect VisiBooks'}
            </Text>
            <SegmentedControl label="Provider" value={apiProvider} onChange={(v) => setApiProvider(v as 'visibooks' | 'open_http')}>
              <SegmentedControlItem value="visibooks" label="VisiBooks" />
              <SegmentedControlItem value="open_http" label="Open HTTP Ledger" />
            </SegmentedControl>
            <TextInput
              label="Origin"
              value={origin}
              onChange={setOrigin}
              placeholder={apiProvider === 'open_http' ? 'https://ledger-bridge.example.com' : 'https://books.example.com'}
            />
            <TextInput
              label="Entity ID"
              value={entity}
              onChange={setEntity}
              placeholder={apiProvider === 'open_http' ? 'acme-us' : '12'}
            />
            <TextInput label="API key" type="password" value={apiKey} onChange={setApiKey} />
            <Text type="supporting">
              {apiProvider === 'open_http'
                ? 'Connect any bridge implementing the Open Accounting HTTP Protocol v1 over HTTPS. The API key is sealed on the server and never shown again.'
                : 'The key is sealed on the server and never shown again. Reconnecting with a new key replaces it on the same connection.'}
            </Text>
            <SegmentedControl label="Post bills" value={postWhen} onChange={(v) => setPostWhen(v as 'approval' | 'payment')}>
              <SegmentedControlItem value="approval" label="When approved" />
              <SegmentedControlItem value="payment" label="When paid" />
            </SegmentedControl>
            <Button label="Connect" variant="primary" clickAction={connect} isDisabled={busy || !origin.trim() || !entity.trim() || !apiKey} />
          </VStack>
        </Card>
      )}
      {data?.connected && (
        <VStack gap={4}>
          <Card>
            <VStack gap={3}>
              <HStack hAlign="between" vAlign="center">
                <VStack gap={1}>
                  <Text weight="semibold">
                    {providerName} · {data.entity_name ? `${data.entity_name} (${data.entity})` : `entity ${data.entity}`}
                  </Text>
                  <Text type="supporting">
                    {[data.origin, data.currency, data.status].filter(Boolean).join(' · ')}
                  </Text>
                </VStack>
                <HStack gap={2}>
                  {isOAuth && data.status === 'needs_auth' && (
                    <Button label={`Reconnect ${providerName}`} variant="primary" clickAction={reconnectOAuth} isDisabled={busy} />
                  )}
                  {isOAuth && data.status === 'active' && (
                    <Button label="Check access" variant="secondary" clickAction={renewOAuth} isDisabled={busy} />
                  )}
                  <Button label={synced ? 'Sync now' : 'Sync accounts and vendors'} variant={synced ? 'secondary' : 'primary'} clickAction={() => void sync()} isDisabled={busy} />
                  <Button label="Disconnect" variant="ghost" clickAction={disconnect} isDisabled={busy} />
                </HStack>
              </HStack>
              <Text type="supporting">
                {synced
                  ? `Accounts, periods and vendors last read from ${providerName} ${synced}. Bills are checked against them before they post.`
                  : `Nothing has been read from ${providerName} yet. Sync before posting: bills are checked against its accounts, periods and vendors.`}
              </Text>
            </VStack>
          </Card>

          <Card>
            <VStack gap={3}>
              <Text weight="semibold">How bills post</Text>
              <SegmentedControl label="Post bills" value={postWhen} onChange={(v) => setPostWhen(v as 'approval' | 'payment')}>
                <SegmentedControlItem value="approval" label="When approved" />
                <SegmentedControlItem value="payment" label="When paid" />
              </SegmentedControl>
              <Text type="supporting">
                When approved: a bill posts as soon as its approval completes, and its payment posts when the bank
                sends it. When paid: bill and payment post together at payment. A bill paid outside Payvy posts its
                bill and leaves the payment leg out (it has no Payvy bank account to draw on).
              </Text>
              {accounts.length > 0 ? (
                <>
                  {supportsApAccount && (
                    <Selector label="Accounts payable account" placeholder="Choose an account" options={apOptions} value={apAccount} onChange={setApAccount} />
                  )}
                  <Selector label="Default expense account" placeholder="Choose an account" options={expenseOptions} value={expenseAccount} onChange={setExpenseAccount}
                    description={`For bill lines with no account, when the vendor has no default expense account in ${providerName}.`} />
                  {banks.map(b => (
                    <Selector key={b.id} label={`${b.account_name} (${b.provider}) pays from`} placeholder={`Choose an account in ${providerName}`}
                      options={bankOptions} value={bankMap[b.id] ?? ''} onChange={v => setBankMap(m => ({ ...m, [b.id]: v }))}
                      description="Payments sent through this bank post against this account. Without one, a payment waits until it is mapped." />
                  ))}
                  {banks.length === 0 && <Text type="supporting">Connect the bank that pays (Settings → Bank) to map it to a ledger bank account.</Text>}
                </>
              ) : (
                <Text type="supporting">Sync to choose the accounts payable, default expense and bank accounts by name.</Text>
              )}
              <Button label="Save ledger settings" variant="primary" clickAction={save} isDisabled={busy} />
            </VStack>
          </Card>

          <Card>
            <VStack gap={3}>
              <Text weight="semibold">Vendors in {providerName}</Text>
              <Text type="supporting">
                Each vendor's bills post to the {providerName} vendor linked here. Payvy suggests a match (the same vendor id from another system,
                else the same name); a person links it. Once a bill has posted, the link can't change.
              </Text>
              {matches?.summary && (
                <HStack gap={2}>
                  <Badge label={`${matches.summary.linked} linked`} variant="success" />
                  <Badge label={`${matches.summary.suggested} suggested`} variant="info" />
                  <Badge label={`${matches.summary.unmatched} not matched`} variant="neutral" />
                </HStack>
              )}
              {!synced && <Text type="supporting">Sync first to see {providerName}&apos;s vendors.</Text>}
              {synced && (matches?.vendors ?? []).map(v => (
                <HStack key={v.vendor_id} gap={3} hAlign="between" vAlign="center" wrap="wrap">
                  <VStack gap={1}>
                    <Text weight="semibold">{v.name}</Text>
                    <Text type="supporting">
                      {v.linked
                        ? `Linked to ${v.linked.name || v.linked.external_id}${v.linked.archived ? ` (archived in ${providerName})` : ''}`
                        : v.suggestion
                          ? `Suggested: ${v.suggestion.name} (${v.suggestion.reason === 'external_id' ? 'same vendor id' : 'same name'})`
                          : `No match in ${providerName}`}
                    </Text>
                  </VStack>
                  <HStack gap={2} vAlign="end">
                    {v.linked && <Button label="Unlink" variant="ghost" size="sm" clickAction={() => link(v, null)} isDisabled={busy} />}
                    {!v.linked && v.suggestion && (
                      <Button label="Link" variant="primary" size="sm" clickAction={() => link(v, v.suggestion!.external_id)} isDisabled={busy} />
                    )}
                    {!v.linked && free.length > 0 && (
                      <>
                        <Selector label="Or choose" placeholder={`Choose a ${providerName} vendor`} size="sm"
                          options={free.map(f => ({ value: f.external_id, label: f.name }))}
                          value={picks[v.vendor_id] ?? ''} onChange={x => setPicks(p => ({ ...p, [v.vendor_id]: x }))} />
                        <Button label="Link chosen" variant="secondary" size="sm" clickAction={() => link(v, picks[v.vendor_id] ?? null)}
                          isDisabled={busy || !picks[v.vendor_id]} />
                      </>
                    )}
                  </HStack>
                </HStack>
              ))}
            </VStack>
          </Card>
        </VStack>
      )}
    </Page>
  );
}
