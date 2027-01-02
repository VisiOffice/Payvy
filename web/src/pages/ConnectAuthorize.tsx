// OAuth 2.1 consent page (/connect/authorize) for remote MCP clients.
// The signed-in Admin sees the registered client name beside the real host of
// its redirect URI, the active company, and the two permission tiers (read is
// always granted; prepare starts unchecked even when requested). Approving
// calls `connection.approve` and redirects with the single-use code; denying
// redirects with `error=access_denied` without calling a command.

import { useEffect, useMemo, useState } from 'react';
import { useSearchParams } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Center } from '@astryxdesign/core/Center';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { VStack } from '@astryxdesign/core/VStack';
import { ApiError, run } from '../api/client';
import type { ConnectionApproveInput } from '../api/commands.gen';
import { useCan } from '../permissions';
import { useSession } from '../session';
import { usePageTitle } from '../title';

type ToolsetList = NonNullable<ConnectionApproveInput['toolsets']>;
type ToolsetId = ToolsetList[number];

interface ToolsetInfo {
  id: ToolsetId;
  label: string;
  description: string;
}

interface ClientInfo {
  client_id: string;
  client_name: string;
  redirect_uris: string[];
  suggested_name: string;
  resource: string;
  available_toolsets?: ToolsetInfo[];
}

const DEFAULT_LIMITED_TOOLSETS: ToolsetId[] = ['bills', 'documents', 'vendors'];

const UUID_RE = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

export function ConnectAuthorize() {
  usePageTitle('Connect agent');
  const [params] = useSearchParams();
  const { me } = useSession();
  const can = useCan();

  const clientId = params.get('client_id') ?? '';
  const redirectUri = params.get('redirect_uri') ?? '';
  const responseType = params.get('response_type') ?? '';
  const codeChallenge = params.get('code_challenge') ?? '';
  const codeChallengeMethod = params.get('code_challenge_method') ?? '';
  const resource = params.get('resource') ?? '';
  const state = params.get('state') ?? '';
  const rawScope = params.get('scope') ?? '';

  const [client, setClient] = useState<ClientInfo | null>(null);
  const [loadError, setLoadError] = useState<string | null>(null);
  const [submitError, setSubmitError] = useState<string | null>(null);
  const [name, setName] = useState('');
  // `prepare` is always unchecked by default, even when requested by the client.
  const [prepare, setPrepare] = useState(false);
  // Toolsets default to all allowed tools unless the Admin chooses to narrow them.
  const [limitToolsets, setLimitToolsets] = useState(false);
  const [selectedToolsets, setSelectedToolsets] = useState<ToolsetId[]>(DEFAULT_LIMITED_TOOLSETS);
  const [busy, setBusy] = useState(false);

  useEffect(() => {
    if (!UUID_RE.test(clientId)) {
      setLoadError('Missing or invalid client_id.');
      return;
    }
    let live = true;
    setLoadError(null);
    fetch(`/oauth/client/${encodeURIComponent(clientId)}`, { cache: 'no-store' })
      .then(async (res) => {
        if (!res.ok) throw new Error('This client is not registered with Payvy.');
        return (await res.json()) as ClientInfo;
      })
      .then((info) => {
        if (!live) return;
        setClient(info);
        setName(info.suggested_name);
      })
      .catch((e) => {
        if (live) setLoadError(e instanceof Error ? e.message : 'Could not load client.');
      });
    return () => {
      live = false;
    };
  }, [clientId]);

  const validationError = useMemo(() => {
    if (loadError) return loadError;
    if (!client) return null;
    if (!client.redirect_uris.includes(redirectUri)) {
      return 'The redirect_uri does not match any URI registered for this client.';
    }
    if (responseType !== 'code') {
      return 'Only response_type=code is supported.';
    }
    if (codeChallengeMethod !== 'S256' || !codeChallenge) {
      return 'PKCE with code_challenge_method=S256 is required.';
    }
    if (!resource || resource !== client.resource) {
      return `The resource parameter must be ${client.resource}.`;
    }
    if (rawScope.trim()) {
      const parts = rawScope.trim().split(/\s+/);
      const unknown = parts.filter((s) => s !== 'read' && s !== 'prepare');
      if (unknown.length > 0) {
        return `Unknown scope requested: ${unknown.join(', ')}. Allowed scopes are read and prepare.`;
      }
    }
    return null;
  }, [loadError, client, redirectUri, responseType, codeChallengeMethod, codeChallenge, resource, rawScope]);

  const redirectHost = useMemo(() => {
    try {
      return new URL(redirectUri).host;
    } catch {
      return '';
    }
  }, [redirectUri]);

  const canApprove = can('connection.approve');

  async function approve() {
    if (!client) return;
    setBusy(true);
    setSubmitError(null);
    try {
      const scopes: ConnectionApproveInput['scopes'] = prepare ? ['read', 'prepare'] : ['read'];
      const payload: ConnectionApproveInput = {
        client_id: client.client_id,
        redirect_uri: redirectUri,
        code_challenge: codeChallenge,
        code_challenge_method: codeChallengeMethod as 'S256',
        resource,
        scopes,
      };
      if (state) payload.state = state;
      if (name.trim()) payload.name = name.trim();
      const [first, ...rest] = selectedToolsets;
      if (limitToolsets && first !== undefined) {
        payload.toolsets = [first, ...rest];
      }
      const res = await run<{ redirect_url: string }>('connection.approve', payload);
      window.location.assign(res.result.redirect_url);
    } catch (e) {
      setSubmitError(e instanceof ApiError ? e.message : 'Could not approve connection.');
      setBusy(false);
    }
  }

  function deny() {
    if (!client || !client.redirect_uris.includes(redirectUri)) return;
    const url = new URL(redirectUri);
    url.searchParams.set('error', 'access_denied');
    if (state) url.searchParams.set('state', state);
    window.location.assign(url.toString());
  }

  if (!client && !loadError) {
    return (
      <Center height="100%">
        <Spinner size="lg" label="Loading client" />
      </Center>
    );
  }

  return (
    <Center padding={6}>
      <Card width={520} maxWidth="calc(100vw - 32px)" padding={6}>
        <VStack gap={4}>
          <Heading level={1}>Connect an agent</Heading>
          {validationError ? (
            <Banner status="error" title="Invalid authorization request" description={validationError} />
          ) : (
            client && (
              <>
                <VStack gap={1}>
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    <Text weight="semibold">{client.client_name}</Text>
                    <Badge label={redirectHost} variant="neutral" />
                  </HStack>
                  <Text type="supporting">
                    Redirects to <strong>{redirectHost}</strong> · Company: <strong>{me.organization.name}</strong>
                  </Text>
                </VStack>

                <Banner
                  status="info"
                  title="This connection is always an agent"
                  description="It can never approve, release, mark paid, void or accept anything — only people can sign off."
                />

                {!canApprove && (
                  <Banner
                    status="warning"
                    title="Admin role required"
                    description="Only an Admin in this company can approve an agent connection."
                  />
                )}

                {submitError && <Banner status="error" title={submitError} />}

                <VStack gap={3}>
                  <Text weight="semibold">Permissions</Text>
                  <CheckboxInput
                    label="Read (always granted)"
                    description="View bills, vendors, documents, purchase orders and settings. Cannot make changes."
                    value={true}
                    onChange={() => {}}
                    isDisabled
                  />
                  <CheckboxInput
                    label="Prepare"
                    description="Everything an agent API key can do: upload documents, enter bills, propose payees and prepare work."
                    value={prepare}
                    onChange={setPrepare}
                    isDisabled={!canApprove || busy}
                  />
                </VStack>

                {client.available_toolsets && client.available_toolsets.length > 0 && (
                  <VStack gap={2}>
                    <Text weight="semibold">Tools</Text>
                    <CheckboxInput
                      label="Limit listed toolsets"
                      description="Narrow which tools appear in MCP tools/list to keep agent context small. Permissions still follow Read and Prepare above."
                      value={limitToolsets}
                      onChange={setLimitToolsets}
                      isDisabled={!canApprove || busy}
                    />
                    {limitToolsets && (
                      <div style={{ paddingLeft: 24 }}>
                        <VStack gap={2}>
                          {client.available_toolsets.map((t) => (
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
                              isDisabled={!canApprove || busy}
                            />
                          ))}
                        </VStack>
                      </div>
                    )}
                  </VStack>
                )}

                <TextInput
                  label="Agent name"
                  value={name}
                  onChange={setName}
                  description="Recorded on every action this connection takes: lowercase letters, digits, . _ -"
                  isDisabled={!canApprove || busy}
                />

                <HStack gap={2}>
                  <Button
                    label="Approve"
                    variant="primary"
                    clickAction={approve}
                    isDisabled={!canApprove || busy || !name.trim() || (limitToolsets && selectedToolsets.length === 0)}
                  />
                  <Button
                    label="Deny"
                    variant="secondary"
                    onClick={deny}
                    isDisabled={busy}
                  />
                </HStack>
              </>
            )
          )}
        </VStack>
      </Card>
    </Center>
  );
}
