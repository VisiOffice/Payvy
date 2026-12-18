// Staged OAuth 2.0 connection flow for accounting ledgers (QuickBooks Online,
// Xero, etc.). Mirrors RampConnection: strips OAuth query params immediately,
// completes the code exchange into a server-staged authorization, lets an Admin
// choose the company/tenant and preview replacement, then commits with a
// single-use confirmation token.
import { useEffect, useRef, useState } from 'react';
import { AlertDialog } from '@astryxdesign/core/AlertDialog';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { HStack } from '@astryxdesign/core/HStack';
import { SegmentedControl, SegmentedControlItem } from '@astryxdesign/core/SegmentedControl';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { VStack } from '@astryxdesign/core/VStack';
import { useToast } from '@astryxdesign/core/Toast';
import { preview, run } from '../api/client';
import type { LedgerActivateInput } from '../api/commands.gen';

export interface OAuthProviderOption {
  provider: 'qbo' | 'xero' | 'netsuite';
  display_name: string;
  configured: boolean;
}

interface DiscoveredEntity {
  entity_id: string;
  entity_name: string;
  currency: string;
}

interface StagedAuthorization {
  authorization_id: string;
  provider: 'qbo' | 'xero' | 'netsuite';
  display_name: string;
  environment: string;
  entities: DiscoveredEntity[];
  replacing: {
    id: string;
    provider: string;
    environment?: string;
    entity: string;
    entity_name?: string | null;
    currency: string;
    status: string;
  } | null;
  expires_at: string;
}

const STAGE_KEY = 'payvy:ledger-oauth-authorization';
const PROVIDER_KEY = 'payvy:ledger-oauth-provider';
const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

export function LedgerOAuthPanel({
  providers,
  connected,
  onActivated,
}: {
  providers: OAuthProviderOption[];
  connected: boolean;
  onActivated: () => Promise<void>;
}) {
  const handled = useRef(false);
  const [stage, setStage] = useState<StagedAuthorization | null>(null);
  const [selectedEntity, setSelectedEntity] = useState<string>('');
  const [postWhen, setPostWhen] = useState<'approval' | 'payment'>('approval');
  const [plan, setPlan] = useState<{
    input: LedgerActivateInput;
    token: string;
    title: string;
    description: string;
  } | null>(null);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const toast = useToast();

  async function loadStage(id: string) {
    const r = await run<StagedAuthorization>('ledger.authorization', { authorization_id: id });
    setStage(r.result);
    const only = r.result.entities.length === 1 ? r.result.entities[0] : undefined;
    setSelectedEntity(only ? only.entity_id : '');
  }

  useEffect(() => {
    if (handled.current) return;
    handled.current = true;
    const params = new URLSearchParams(window.location.search);
    const code = params.get('code');
    const state = params.get('state');
    const realmId = params.get('realmId');
    const denied = params.has('error');
    if (code || state || realmId || denied) {
      window.history.replaceState(window.history.state, '', window.location.pathname);
    }
    if (denied) {
      sessionStorage.removeItem(STAGE_KEY);
      sessionStorage.removeItem(PROVIDER_KEY);
      setError('Ledger authorization was cancelled or denied. You can start again.');
      return;
    }
    setBusy(true);
    (async () => {
      if (code && state) {
        const provider = (params.get('provider') ?? sessionStorage.getItem(PROVIDER_KEY) ?? '') as
          | 'qbo'
          | 'xero'
          | 'netsuite'
          | '';
        if (!provider) {
          throw new Error('Could not determine which ledger returned this callback. Start authorization again.');
        }
        const completed = await run<{
          authorization_id: string;
          status: string;
          error?: string;
        }>('ledger.complete_authorization', {
          provider,
          state,
          code,
          realm_id: realmId || null,
        });
        if (completed.result.status !== 'ready') {
          throw new Error(completed.result.error ?? 'Ledger authorization failed. Start again.');
        }
        sessionStorage.setItem(STAGE_KEY, completed.result.authorization_id);
        await loadStage(completed.result.authorization_id);
      } else {
        const stagedId = sessionStorage.getItem(STAGE_KEY);
        if (stagedId) await loadStage(stagedId);
      }
    })()
      .catch(e => {
        sessionStorage.removeItem(STAGE_KEY);
        setError(message(e));
      })
      .finally(() => setBusy(false));
  }, []);

  async function begin(provider: 'qbo' | 'xero' | 'netsuite') {
    setError(null);
    setBusy(true);
    try {
      const r = await run<{ authorize_url: string }>('ledger.authorize', { provider });
      sessionStorage.removeItem(STAGE_KEY);
      sessionStorage.setItem(PROVIDER_KEY, provider);
      window.location.assign(r.result.authorize_url);
    } catch (e) {
      setError(message(e));
      setBusy(false);
    }
  }

  async function review() {
    if (!stage || !selectedEntity) return;
    const entity = stage.entities.find(e => e.entity_id === selectedEntity);
    if (!entity) return;
    setBusy(true);
    setError(null);
    const input: LedgerActivateInput = {
      authorization_id: stage.authorization_id,
      entity_id: entity.entity_id,
      post_when: postWhen,
      replacing_connection_id: stage.replacing?.id ?? null,
    };
    try {
      const p = await preview('ledger.activate', input);
      if (!p.confirm_token) throw new Error('Could not prepare ledger activation. Try again.');
      const sameBooks =
        stage.replacing?.provider === stage.provider
        && stage.replacing?.environment === stage.environment
        && stage.replacing?.entity === entity.entity_id;
      const replaceNote = sameBooks
        ? `Refreshes credentials in place for ${entity.entity_name}. Existing vendor and bill links stand and paused posts resume.`
        : stage.replacing
          ? `Replaces ${stage.replacing.provider} (${stage.replacing.entity_name ?? stage.replacing.entity}). Old queued posts stop and vendor links start fresh for the new books.`
          : `Connects ${stage.display_name} (${entity.currency}). Bills post ${postWhen === 'approval' ? 'when approved' : 'when paid'}.`;
      setPlan({
        input,
        token: p.confirm_token,
        title: sameBooks ? `Reconnect ${stage.display_name}?` : `Connect ${stage.display_name}?`,
        description: `${entity.entity_name} (${entity.entity_id}) · ${entity.currency} · ${stage.environment}. ${replaceNote}`,
      });
    } catch (e) {
      setError(message(e));
    } finally {
      setBusy(false);
    }
  }

  const visibleProviders = providers.filter(p => p.provider === 'qbo' || p.provider === 'xero');
  if (!stage && connected && !error) return null;

  return (
    <VStack gap={3}>
      {error && <Banner status="error" title={error} />}
      {stage && (
        <Card>
          <VStack gap={3}>
            <Text weight="semibold">
              Finish connecting {stage.display_name} ({stage.environment})
            </Text>
            {stage.entities.length > 1 ? (
              <Selector
                label="Company / tenant"
                placeholder="Choose which books to connect"
                options={stage.entities.map(e => ({
                  value: e.entity_id,
                  label: `${e.entity_name} (${e.currency})`,
                }))}
                value={selectedEntity}
                onChange={v => {
                  setSelectedEntity(v);
                  setPlan(null);
                }}
                isDisabled={busy}
              />
            ) : stage.entities.length === 1 && stage.entities[0] ? (
              <Text>
                Company: {stage.entities[0].entity_name} ({stage.entities[0].currency})
              </Text>
            ) : (
              <Text>No accessible company was returned by {stage.display_name}.</Text>
            )}
            <SegmentedControl
              label="Post bills"
              value={postWhen}
              onChange={v => setPostWhen(v as 'approval' | 'payment')}
            >
              <SegmentedControlItem value="approval" label="When approved" />
              <SegmentedControlItem value="payment" label="When paid" />
            </SegmentedControl>
            <HStack gap={2}>
              <Button
                label={`Review ${stage.display_name} activation`}
                variant="primary"
                clickAction={review}
                isDisabled={busy || !selectedEntity}
              />
              <Button
                label="Cancel"
                variant="ghost"
                clickAction={() => {
                  sessionStorage.removeItem(STAGE_KEY);
                  sessionStorage.removeItem(PROVIDER_KEY);
                  setStage(null);
                  setPlan(null);
                }}
                isDisabled={busy}
              />
            </HStack>
          </VStack>
        </Card>
      )}
      {!connected &&
        visibleProviders.map(p => (
          <Card key={p.provider}>
            <HStack hAlign="between" vAlign="center" gap={3} wrap="wrap">
              <VStack gap={1}>
                <Text weight="semibold">{p.display_name}</Text>
                <Text type="supporting">
                  {p.configured
                    ? `Connect ${p.display_name} with OAuth 2.0 to sync accounts, vendors, and post bills and payments.`
                    : `${p.display_name} OAuth is not configured on this server yet.`}
                </Text>
              </VStack>
              <Button
                label={`Connect ${p.display_name}`}
                variant="primary"
                clickAction={() => begin(p.provider)}
                isDisabled={busy || !p.configured}
              />
            </HStack>
          </Card>
        ))}
      <AlertDialog
        isOpen={!!plan}
        onOpenChange={open => {
          if (!open && !busy) setPlan(null);
        }}
        title={plan?.title ?? 'Activate ledger?'}
        description={plan?.description ?? ''}
        actionLabel="Confirm"
        isActionLoading={busy}
        onAction={async () => {
          if (!plan) return;
          setBusy(true);
          setError(null);
          try {
            await run('ledger.activate', plan.input, plan.token);
            sessionStorage.removeItem(STAGE_KEY);
            sessionStorage.removeItem(PROVIDER_KEY);
            setPlan(null);
            setStage(null);
            toast({ body: 'Ledger connected' });
            await onActivated();
          } catch (e) {
            setPlan(null);
            setError(message(e));
          } finally {
            setBusy(false);
          }
        }}
      />
    </VStack>
  );
}
