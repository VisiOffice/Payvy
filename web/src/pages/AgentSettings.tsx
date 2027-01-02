// Settings > Agents, two tabs. Reading: the company's own Anthropic or OpenAI
// key for Payvy's reader (reader_key.*), so invoices are read as they arrive
// and the provider bills the company. MCP: API keys for outside agents (MCP or
// the command API). An agent prepares work and never signs off; agent_key.* are person-only Admin
// commands, so an agent can't mint or revoke keys (it may list them). The key is in the create
// result only; Payvy keeps a hash, so this page shows it once and forgets it.
import { useCallback, useEffect, useState } from 'react';
import { useSearchParams } from 'react-router';
import { Selector } from '@astryxdesign/core/Selector';
import { Tab, TabList } from '@astryxdesign/core/TabList';
import { AlertDialog } from '@astryxdesign/core/AlertDialog';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { List, ListItem } from '@astryxdesign/core/List';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import type { ConnectionSetToolsetsInput } from '../api/commands.gen';
import { date } from '../money';
import { Page } from '../Page';
import { useSession } from '../session';

interface AgentKey {
  id: string;
  actor: string;
  created_at: string;
  revoked_at: string | null;
}

type ToolsetList = NonNullable<ConnectionSetToolsetsInput['toolsets']>;
type ToolsetId = ToolsetList[number];

interface ToolsetInfo {
  id: ToolsetId;
  label: string;
  description: string;
}

interface AgentConnection {
  id: string;
  client_id: string;
  client_name: string;
  redirect_host: string;
  actor: string;
  scopes: string[];
  toolsets: ToolsetId[] | null;
  approved_by: string;
  approved_at: string;
  expires_at: string;
  last_used_at: string | null;
  revoked_at: string | null;
  revoked_by: string | null;
}

const DEFAULT_LIMITED_TOOLSETS: ToolsetId[] = ['bills', 'documents', 'vendors'];

function sameToolsets(a: string[] | null, b: string[] | null): boolean {
  if (a === null && b === null) return true;
  if (a === null || b === null || a.length !== b.length) return false;
  const sa = [...a].sort();
  const sb = [...b].sort();
  return sa.every((v, i) => v === sb[i]);
}

interface Made extends AgentKey {
  key: string;
}

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

function McpTab() {
  const toast = useToast();
  const [keys, setKeys] = useState<AgentKey[] | null>(null);
  const [connections, setConnections] = useState<AgentConnection[] | null>(null);
  const [availableToolsets, setAvailableToolsets] = useState<ToolsetInfo[]>([]);
  const [error, setError] = useState<string | null>(null);
  const [name, setName] = useState('');
  const [busy, setBusy] = useState(false);
  const [made, setMade] = useState<Made | null>(null);
  const [revoking, setRevoking] = useState<AgentKey | null>(null);
  const [revokingConn, setRevokingConn] = useState<AgentConnection | null>(null);
  const [editingToolsets, setEditingToolsets] = useState<AgentConnection | null>(null);
  const [limitToolsets, setLimitToolsets] = useState(false);
  const [selectedToolsets, setSelectedToolsets] = useState<ToolsetId[]>(DEFAULT_LIMITED_TOOLSETS);
  const mcp = `${window.location.origin}/mcp`;

  const load = useCallback(async () => {
    try {
      const [kRes, cRes] = await Promise.all([
        run<{ keys: AgentKey[] }>('agent_key.list', {}),
        run<{ connections: AgentConnection[]; available_toolsets?: ToolsetInfo[] }>('connection.list', {}),
      ]);
      setKeys(kRes.result.keys);
      setConnections(cRes.result.connections);
      setAvailableToolsets(cRes.result.available_toolsets ?? []);
      setError(null);
    } catch (e) {
      setError(message(e));
    }
  }, []);
  useEffect(() => { void load(); }, [load]);

  async function create() {
    setBusy(true);
    try {
      const r = (await run<Made>('agent_key.create', { name: name.trim() })).result;
      setMade(r);
      setName('');
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  async function revoke() {
    if (!revoking) return;
    setBusy(true);
    try {
      await run('agent_key.revoke', { id: revoking.id });
      toast({ body: `Key for ${revoking.actor} revoked` });
      if (made?.id === revoking.id) setMade(null);
      setRevoking(null);
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  async function revokeConnection() {
    if (!revokingConn) return;
    setBusy(true);
    try {
      await run('connection.revoke', { id: revokingConn.id });
      toast({ body: `Connection for ${revokingConn.actor} revoked` });
      setRevokingConn(null);
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  function openToolsets(c: AgentConnection) {
    setEditingToolsets(c);
    if (c.toolsets && c.toolsets.length > 0) {
      setLimitToolsets(true);
      setSelectedToolsets(c.toolsets);
    } else {
      setLimitToolsets(false);
      setSelectedToolsets(DEFAULT_LIMITED_TOOLSETS);
    }
  }

  async function saveToolsets() {
    if (!editingToolsets) return;
    setBusy(true);
    try {
      const [first, ...rest] = selectedToolsets;
      const next: ConnectionSetToolsetsInput['toolsets'] =
        limitToolsets && first !== undefined ? [first, ...rest] : null;
      await run('connection.set_toolsets', { id: editingToolsets.id, toolsets: next });
      toast({ body: `Toolsets for ${editingToolsets.actor} updated` });
      setEditingToolsets(null);
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  async function copy(text: string, what: string) {
    try {
      await navigator.clipboard.writeText(text);
      toast({ body: `${what} copied` });
    } catch {
      toast({ body: `Couldn't copy; select the ${what.toLowerCase()} and copy it`, type: 'error' });
    }
  }

  return (
    <VStack gap={4}>
      <Text type="supporting">AI agents that work in Payvy under their own name. They read invoices, enter bills and prepare payments; approving and paying stay with people.</Text>
      {error && <Banner status="error" title="Couldn't load agents" description={error} />}
      <Card>
        <VStack gap={3}>
          <Text weight="semibold">Connect an AI app</Text>
          <Text type="supporting">Add this address as a connector in your AI app, then sign in to Payvy and choose what it may do. No key to copy.</Text>
          <HStack gap={2} vAlign="end" wrap="wrap">
            <div style={{ flex: '1 1 20rem', minWidth: 0 }}>
              <TextInput label="Server address" value={mcp} onChange={() => {}} isReadOnly />
            </div>
            <Button label="Copy address" variant="secondary" onClick={() => copy(mcp, 'Address')} />
          </HStack>
        </VStack>
      </Card>
      {connections && connections.length > 0 && (
        <Card>
          <List hasDividers edge="bleed">
            {connections.map(c => (
              <ListItem key={c.id} itemKey={c.id}
                label={
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Text weight="semibold">{c.client_name}</Text>
                    <Text type="supporting">({c.actor})</Text>
                    <Badge label={c.scopes.includes('prepare') ? 'Read + Prepare' : 'Read only'} variant={c.scopes.includes('prepare') ? 'info' : 'neutral'} />
                    {c.toolsets && <Badge label={`${c.toolsets.length} toolset${c.toolsets.length === 1 ? '' : 's'}`} variant="neutral" />}
                    {c.revoked_at && <Badge label="Revoked" variant="neutral" />}
                  </HStack>
                }
                description={`${c.redirect_host} · toolsets: ${c.toolsets ? c.toolsets.join(', ') : 'all'} · approved by ${c.approved_by} on ${date(c.approved_at)} · last used ${c.last_used_at ? date(c.last_used_at) : 'never'}${c.revoked_at ? ` · revoked ${date(c.revoked_at)}` : ''}`}
                endContent={!c.revoked_at && (
                  <HStack gap={1}>
                    <Button label="Toolsets" aria-label={`Edit toolsets for ${c.actor}`} size="sm" variant="ghost" onClick={() => openToolsets(c)} />
                    <Button label="Revoke" aria-label={`Revoke connection for ${c.actor}`} size="sm" variant="ghost" onClick={() => setRevokingConn(c)} />
                  </HStack>
                )}
              />
            ))}
          </List>
        </Card>
      )}
      {connections && connections.length === 0 && <Text type="supporting">No apps connected yet.</Text>}


      <VStack gap={1}>
        <Heading level={2}>Keys for software</Heading>
        <Text type="supporting">For scripts and your own systems that can't sign in through a browser. A key works until you revoke it.</Text>
      </VStack>
      {made && (
        <Card>
          <VStack gap={3}>
            <Text weight="semibold">Key for {made.actor}: copy it now</Text>
            <Text type="supporting">This is the only time Payvy shows it. Paste it into the agent's settings or your password manager. If it's lost, revoke it and make another.</Text>
            <HStack gap={2} vAlign="end" wrap="wrap">
              <div style={{ flex: '1 1 20rem', minWidth: 0 }}>
                <TextInput label="API key" value={made.key} onChange={() => {}} isReadOnly />
              </div>
              <Button label="Copy key" variant="primary" onClick={() => copy(made.key, 'Key')} />
            </HStack>
            <HStack gap={2} vAlign="end" wrap="wrap">
              <div style={{ flex: '1 1 20rem', minWidth: 0 }}>
                <TextInput label="Server address" value={mcp} onChange={() => {}} isReadOnly />
              </div>
              <Button label="Copy address" aria-label="Copy address for this key" variant="secondary" onClick={() => copy(mcp, 'Address')} />
            </HStack>
            <Text type="supporting">Send the key as a header: Authorization: Bearer &lt;key&gt;. Append ?toolsets=bills,documents,vendors to the server address to list a smaller set of tools.</Text>
            <Button label="I've saved it" variant="ghost" onClick={() => setMade(null)} />
          </VStack>
        </Card>
      )}
      <Card>
        <VStack gap={3}>
          <Text weight="semibold">New key</Text>
          <TextInput label="Agent name" value={name} onChange={setName} placeholder="acme-agent"
            description="What the agent's work is recorded under: lowercase letters, digits, . _ -" />
          <HStack>
            <Button label="Create key" variant="primary" clickAction={create} isDisabled={busy || !name.trim()} />
          </HStack>
        </VStack>
      </Card>
      {!keys && !error && <Spinner label="Loading agent keys" />}
      {keys && keys.length > 0 && (
        <Card>
          <List hasDividers edge="bleed">
            {keys.map(k => (
              <ListItem key={k.id} itemKey={k.id}
                label={<HStack gap={2} vAlign="center"><Text weight="semibold">{k.actor}</Text>{k.revoked_at && <Badge label="Revoked" variant="neutral" />}</HStack>}
                description={`Made ${date(k.created_at)}${k.revoked_at ? ` · revoked ${date(k.revoked_at)}` : ''}`}
                endContent={!k.revoked_at && <Button label="Revoke" aria-label={`Revoke key for ${k.actor}`} size="sm" variant="ghost" onClick={() => setRevoking(k)} />}
              />
            ))}
          </List>
        </Card>
      )}
      {keys && keys.length === 0 && <Text type="supporting">No keys yet.</Text>}

      <AlertDialog
        isOpen={revoking !== null}
        onOpenChange={(open) => !open && !busy && setRevoking(null)}
        title={`Revoke the key for ${revoking?.actor ?? 'this agent'}?`}
        description="The agent's next call with this key is refused. What it already did stays on the record. This can't be undone; make a new key to let it back in."
        actionLabel="Revoke"
        isActionLoading={busy}
        onAction={revoke}
      />
      <AlertDialog
        isOpen={revokingConn !== null}
        onOpenChange={(open) => !open && !busy && setRevokingConn(null)}
        title={`Revoke ${revokingConn?.client_name ?? 'this connection'} (${revokingConn?.actor ?? 'agent'})?`}
        description="Its access and refresh tokens stop working immediately. What it already did stays on the record."
        actionLabel="Revoke"
        isActionLoading={busy}
        onAction={revokeConnection}
      />
      {editingToolsets && (
        <Dialog isOpen onOpenChange={(open) => !open && !busy && setEditingToolsets(null)} width={520} purpose="form">
          <DialogHeader
            title={`Toolsets for ${editingToolsets.actor}`}
            subtitle={editingToolsets.client_name}
            onOpenChange={(open) => !open && !busy && setEditingToolsets(null)}
          />
          <VStack gap={4} padding={4}>
            <Text type="supporting">
              Toolsets only narrow which tools MCP tools/list returns. Permissions stay controlled by this connection's scopes ({editingToolsets.scopes.join(', ')}).
            </Text>
            <CheckboxInput
              label="Limit listed toolsets"
              description="Leave unchecked to list all allowed tools."
              value={limitToolsets}
              onChange={setLimitToolsets}
              isDisabled={busy}
            />
            {limitToolsets && (
              <div style={{ paddingLeft: 24 }}>
                <VStack gap={2}>
                  {availableToolsets.map((t) => (
                    <CheckboxInput
                      key={t.id}
                      label={t.label}
                      description={t.description}
                      value={selectedToolsets.includes(t.id)}
                      onChange={(checked) =>
                        setSelectedToolsets((prev) =>
                          checked
                            ? (prev.includes(t.id) ? prev : [...prev, t.id])
                            : prev.filter((id) => id !== t.id),
                        )
                      }
                      isDisabled={busy}
                    />
                  ))}
                </VStack>
              </div>
            )}
            <HStack gap={2} hAlign="end">
              <Button label="Cancel" variant="ghost" onClick={() => setEditingToolsets(null)} isDisabled={busy} />
              <Button
                label="Save"
                variant="primary"
                clickAction={saveToolsets}
                isDisabled={
                  busy ||
                  (limitToolsets && selectedToolsets.length === 0) ||
                  sameToolsets(editingToolsets.toolsets, limitToolsets ? selectedToolsets : null)
                }
              />
            </HStack>
          </VStack>
        </Dialog>
      )}
    </VStack>
  );
}

type ProviderName = 'anthropic' | 'openai' | 'gemini' | 'xai' | 'meta';

interface ProviderInfo {
  name: ProviderName;
  label: string;
  hint: string;
  default_model: string | null;
}

interface ReaderKey {
  configured: boolean;
  provider?: ProviderName;
  model?: string;
  key_last4?: string;
  set_at?: string;
  set_by?: string;
  providers?: ProviderInfo[];
}

/** Where each provider's keys are made, for the hint under the key field. */
const KEY_PAGES: Record<ProviderName, string> = {
  anthropic: 'console.anthropic.com → API keys',
  openai: 'platform.openai.com → API keys',
  gemini: 'aistudio.google.com → Get API key',
  xai: 'console.x.ai → API keys',
  meta: 'dev.meta.ai → API keys',
};

function ReadingTab() {
  const toast = useToast();
  const { me, setMe } = useSession();
  const [key, setKey] = useState<ReaderKey | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState(false);
  const [provider, setProvider] = useState<ProviderName>('anthropic');
  const [apiKey, setApiKey] = useState('');
  const [model, setModel] = useState('');
  const [models, setModels] = useState<string[] | null>(null);
  const [listError, setListError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [removing, setRemoving] = useState(false);

  const load = useCallback(async () => {
    try {
      setKey((await run<ReaderKey>('reader_key.get', {})).result);
      setError(null);
    } catch (e) {
      setError(message(e));
    }
  }, []);
  useEffect(() => { void load(); }, [load]);

  const info = key?.providers?.find(p => p.name === provider);
  const label = (name?: string) => key?.providers?.find(p => p.name === name)?.label ?? name ?? '';

  function choose(p: ProviderName) {
    setProvider(p);
    setModels(null);
    setModel('');
    setListError(null);
  }

  /** The models this key can use, from the provider (free). */
  async function listModels() {
    setBusy(true);
    setListError(null);
    try {
      const r = (await run<{ models: string[]; suggested: string | null }>('reader_key.models', { provider, api_key: apiKey.trim() })).result;
      setModels(r.models);
      setModel(r.suggested ?? (r.models.includes(model) ? model : ''));
      if (r.models.length === 0) setListError("The provider listed no models this key can read with.");
    } catch (e) {
      setModels(null);
      setListError(message(e));
    } finally { setBusy(false); }
  }

  /** The session's plan says whether Read buttons show; refresh it. */
  async function refreshPlan() {
    try {
      const org = (await run<{ plan: NonNullable<typeof me.plan> }>('org.get', {})).result;
      setMe({ ...me, plan: { ...me.plan, ...org.plan, own_reader_key: !!org.plan.own_reader_key } });
    } catch { /* the next sign-in has it */ }
  }

  async function save() {
    setBusy(true);
    try {
      await run('reader_key.set', { provider, api_key: apiKey.trim(), ...(model ? { model } : {}) });
      setApiKey('');
      setModel('');
      setModels(null);
      setEditing(false);
      toast({ body: 'Key checked and saved. New invoices are read with it.' });
      await load();
      await refreshPlan();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  async function remove() {
    setBusy(true);
    try {
      await run('reader_key.remove', {});
      setRemoving(false);
      toast({ body: 'Key removed' });
      await load();
      await refreshPlan();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally { setBusy(false); }
  }

  const managed = !!me.plan?.hosted && me.plan.reader && !me.plan.own_reader_key;
  const keyLooksWhole = apiKey.trim().length >= 20;
  const form = (
    <VStack gap={3}>
      <Selector label="Provider" value={provider} onChange={(v) => choose(v as ProviderName)}
        options={(key?.providers ?? []).map(p => ({ value: p.name, label: p.label }))} />
      <TextInput label="API key" type="password" value={apiKey}
        onChange={(v) => { setApiKey(v); setModels(null); setListError(null); }}
        description={`Make one at ${KEY_PAGES[provider]}. It's sealed on the server and never shown again.`} />
      <HStack gap={2} vAlign="end" wrap="wrap">
        {models && models.length > 0 ? (
          <div style={{ flex: '1 1 18rem', minWidth: 0 }}>
            <Selector label="Model" placeholder="Choose a model" value={model} onChange={setModel}
              options={models.map(m => ({ value: m, label: m === info?.default_model ? `${m} (recommended)` : m }))}
              description={info?.hint} />
          </div>
        ) : (
          <div style={{ flex: '1 1 18rem', minWidth: 0 }}>
            <Text weight="semibold">Model</Text>
            <Text type="supporting">{info?.hint}</Text>
          </div>
        )}
        <Button label={models ? 'Refresh models' : 'Show models for this key'} variant="secondary"
          clickAction={listModels} isDisabled={busy || !keyLooksWhole} />
      </HStack>
      {listError && <Banner status="error" title="Couldn't list models" description={listError} />}
      <Text type="supporting">
        Saving has the model read a one-page sample invoice first, about a cent on your key, so a model that
        can't read PDFs is caught now rather than on your invoices.
      </Text>
      <HStack gap={2}>
        <Button label="Check and save key" variant="primary" clickAction={save}
          isDisabled={busy || !keyLooksWhole || !model} />
        {key?.configured && <Button label="Cancel" variant="ghost" onClick={() => setEditing(false)} />}
      </HStack>
    </VStack>
  );

  return (
    <VStack gap={4}>
      <Text type="supporting">
        Payvy reads each invoice as it arrives and drafts the bill. With your own key from Anthropic, OpenAI,
        Google Gemini, xAI Grok or Meta Muse, it reads with that key and the provider bills the reading to you.
        {managed ? ' Your plan already includes Payvy reading for you; a key of your own moves that cost to your provider account.' : ''}
      </Text>
      {error && <Banner status="error" title="Couldn't load the reading settings" description={error} />}
      {!key && !error && <Spinner label="Loading" />}
      {key && key.configured && !editing && (
        <Card>
          <VStack gap={3}>
            <HStack gap={2} vAlign="center">
              <Text weight="semibold">Reading with your {label(key.provider)} key</Text>
              <Badge label="On" variant="success" />
            </HStack>
            <Text type="supporting">
              Key ending {key.key_last4} · {key.model} · set by {key.set_by} on {date(key.set_at!)}.
              Invoices that arrive from then on are read automatically; read earlier ones from Documents.
            </Text>
            <HStack gap={2}>
              <Button label="Replace key" variant="secondary" onClick={() => { choose(key.provider!); setEditing(true); }} />
              <Button label="Remove" variant="ghost" onClick={() => setRemoving(true)} />
            </HStack>
          </VStack>
        </Card>
      )}
      {key && (!key.configured || editing) && (
        <Card>
          <VStack gap={3}>
            <Text weight="semibold">{key.configured ? 'Replace the key' : 'Use your own model key'}</Text>
            {form}
          </VStack>
        </Card>
      )}
      <AlertDialog
        isOpen={removing}
        onOpenChange={(open) => !open && !busy && setRemoving(false)}
        title="Stop reading with your key?"
        description="Payvy forgets the key. Reading then follows your plan: without Payvy reading on it, invoices wait for your agent or for you. Delete the key at the provider too if nothing else uses it."
        actionLabel="Remove"
        isActionLoading={busy}
        onAction={remove}
      />
    </VStack>
  );
}

export function AgentSettings() {
  const [params, setParams] = useSearchParams();
  const tab = params.get('tab') === 'mcp' ? 'mcp' : 'reading';
  return (
    <Page title="Agents" narrow description="How invoices get read, and the AI agents that work in Payvy.">
      <VStack gap={4}>
        <TabList value={tab} onChange={(v) => setParams(v === 'reading' ? {} : { tab: v }, { replace: true })} hasDivider role="tablist">
          <Tab value="reading" label="Reading invoices" panelId="agents-reading" />
          <Tab value="mcp" label="Connected agents" panelId="agents-mcp" />
        </TabList>
        <div role="tabpanel" id={tab === 'reading' ? 'agents-reading' : 'agents-mcp'}>
          {tab === 'reading' ? <ReadingTab /> : <McpTab />}
        </div>
      </VStack>
    </Page>
  );
}
