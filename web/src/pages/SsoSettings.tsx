// Settings › Single sign-on: OpenID Connect sign-in for existing people in this
// company. Never creates accounts or changes roles; agents and API keys are
// unaffected.
import { useCallback, useEffect, useState } from 'react';
import { useLocation } from 'react-router';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { preview, run } from '../api/client';
import { Page } from '../Page';
import { useSession } from '../session';

interface SsoConnection {
  id: string;
  org_id: string;
  issuer: string;
  client_id: string;
  status: 'draft' | 'active' | 'disabled';
  required: boolean;
  session_hours: number;
  last_test_actor: string | null;
  last_test_at: string | null;
  last_success_at: string | null;
  last_failure_at: string | null;
  last_failure_reason: string | null;
}

interface SsoDomain {
  id: string;
  domain: string;
  verify_token: string;
  txt_record: string;
  verified_at: string | null;
}

interface BoundPerson {
  person_id: string;
  actor: string;
  name: string;
  email: string;
  bound_at: string;
}

interface SsoState {
  configured: boolean;
  connection: SsoConnection | null;
  domains: SsoDomain[];
  bound_people: BoundPerson[];
  redirect_uri: string | null;
  start_url: string | null;
  caller_is_sso_session: boolean;
  caller_tested: boolean;
  hosted: boolean;
}

interface SsoAttempt {
  id: string;
  is_test: boolean;
  test_actor: string | null;
  email: string | null;
  outcome: string | null;
  created_at: string;
  completed_at: string | null;
}

const STATUS_BADGE: Record<
  SsoConnection['status'],
  { label: string; variant: 'success' | 'warning' | 'neutral' }
> = {
  active: { label: 'Active', variant: 'success' },
  draft: { label: 'Draft', variant: 'warning' },
  disabled: { label: 'Disabled', variant: 'neutral' },
};

const OUTCOME_BADGE: Record<string, 'success' | 'warning' | 'error' | 'neutral'> = {
  ok: 'success',
  not_a_person: 'warning',
  subject_changed: 'warning',
  expired: 'neutral',
  token_invalid: 'error',
  provider_error: 'error',
};

async function confirmed<R>(name: string, input: object): Promise<R> {
  const p = await preview(name as never, input as never);
  return (await run(name as never, input as never, p.confirm_token)).result as R;
}

function fmtTime(iso: string | null): string {
  if (!iso) return '—';
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}

export function SsoSettings() {
  const { me } = useSession();
  const location = useLocation();
  const toast = useToast();

  const [data, setData] = useState<SsoState | null>(null);
  const [history, setHistory] = useState<SsoAttempt[]>([]);
  const [error, setError] = useState<string | null>(null);

  const [issuer, setIssuer] = useState('');
  const [clientId, setClientId] = useState('');
  const [clientSecret, setClientSecret] = useState('');
  const [newDomain, setNewDomain] = useState('');
  const [sessionHours, setSessionHours] = useState('12');

  const justTested = new URLSearchParams(location.search).get('tested') === '1';

  const load = useCallback(() => {
    Promise.all([
      run<SsoState>('sso.get', {}),
      run<{ attempts: SsoAttempt[] }>('sso.history', { limit: 25 }),
    ])
      .then(([g, h]) => {
        setData(g.result);
        setHistory(h.result.attempts);
        setError(null);
        if (g.result.connection) {
          setIssuer((prev) => prev || g.result.connection!.issuer);
          setClientId((prev) => prev || g.result.connection!.client_id);
          setSessionHours(String(g.result.connection.session_hours));
        }
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, []);

  useEffect(() => {
    load();
    window.addEventListener('focus', load);
    return () => window.removeEventListener('focus', load);
  }, [load]);

  async function copy(text: string, what: string) {
    try {
      await navigator.clipboard.writeText(text);
      toast({ body: `${what} copied` });
    } catch {
      toast({ body: `Couldn't copy; select the ${what.toLowerCase()} and copy it`, type: 'error' });
    }
  }

  async function saveConfig() {
    try {
      const payload: { issuer: string; client_id: string; client_secret?: string } = {
        issuer: issuer.trim(),
        client_id: clientId.trim(),
      };
      if (clientSecret) payload.client_secret = clientSecret;
      const r = await confirmed<{ connection: SsoConnection; bindings_cleared: boolean }>(
        'sso.configure',
        payload,
      );
      setClientSecret('');
      setIssuer(r.connection.issuer);
      setClientId(r.connection.client_id);
      toast({
        body: r.bindings_cleared
          ? 'Saved in draft. Existing sign-in bindings were cleared.'
          : 'Saved in draft. Run Test sign-in before activating.',
      });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function activate() {
    try {
      await confirmed('sso.activate', {});
      toast({ body: 'Single sign-on is now active' });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function disable() {
    try {
      await confirmed('sso.disable', {});
      toast({ body: 'Single sign-on disabled' });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function toggleRequired(required: boolean) {
    try {
      const r = await confirmed<{ ended_link_sessions: number }>('sso.require', { required });
      toast({
        body: required
          ? `Single sign-on is now required (${r.ended_link_sessions} link session${r.ended_link_sessions === 1 ? '' : 's'} ended)`
          : 'Single sign-on is no longer required',
      });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function saveSessionHours() {
    const hours = Number.parseInt(sessionHours, 10);
    if (!Number.isFinite(hours) || hours < 1 || hours > 24) {
      toast({ body: 'Enter a whole number between 1 and 24', type: 'error' });
      return;
    }
    try {
      await run('sso.set_session_hours', { hours });
      toast({ body: `SSO sessions now last ${hours} hour${hours === 1 ? '' : 's'}` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function addDomain() {
    try {
      await run('sso.domain_add', { domain: newDomain.trim() });
      setNewDomain('');
      toast({ body: 'Domain added; publish the TXT record and click Verify' });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function verifyDomain(domain: string) {
    try {
      await run('sso.domain_verify', { domain });
      toast({ body: `${domain} verified` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function removeDomain(domain: string) {
    try {
      await run('sso.domain_remove', { domain });
      toast({ body: `${domain} removed` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function resetPerson(actor: string) {
    try {
      await run('sso.reset_person', { actor });
      toast({ body: `Sign-in binding reset for ${actor}` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  const conn = data?.connection ?? null;
  const planBlocksSso = Boolean(me.plan?.hosted && me.plan?.sso === false);
  const testUrl = conn
    ? `/auth/sso/start?connection=${encodeURIComponent(conn.id)}&return_to=${encodeURIComponent('/settings/sso?tested=1')}`
    : null;

  return (
    <Page
      title="Single sign-on"
      narrow
      description="Sign people in through your company's OpenID Connect provider. Only people already added to this company can sign in; Payvy roles are unchanged."
    >
      {error && <Banner status="error" title="Couldn't load single sign-on" description={error} />}
      {!data && !error && <Spinner label="Loading" />}

      {data && (
        <VStack gap={4}>
          {planBlocksSso && (
            <Banner
              status="info"
              title="Single sign-on isn't included in your current plan"
              description="Configuring or activating a provider requires a plan with single sign-on. Existing connections can still sign people in or be disabled."
              collapsible={false}
            />
          )}

          {justTested && data.caller_tested && (
            <Banner
              status="success"
              title="Test sign-in succeeded"
              description="You can activate single sign-on below."
            />
          )}

          <Card>
            <VStack gap={3}>
              <HStack justify="between" align="center" wrap="wrap">
                <Heading level={2}>Provider setup</Heading>
                {conn && (
                  <HStack gap={2} wrap="wrap">
                    <Badge
                      label={STATUS_BADGE[conn.status].label}
                      variant={STATUS_BADGE[conn.status].variant}
                    />
                    {conn.required && <Badge label="Required" variant="info" />}
                  </HStack>
                )}
              </HStack>

              {data.redirect_uri && (
                <VStack gap={1}>
                  <Text type="supporting">Redirect URI (register this at your provider; scopes: openid email profile)</Text>
                  <HStack gap={2} align="center" wrap="wrap">
                    <code>{data.redirect_uri}</code>
                    <Button
                      label="Copy"
                      variant="secondary"
                      size="sm"
                      onClick={() => void copy(data.redirect_uri!, 'Redirect URI')}
                    />
                  </HStack>
                </VStack>
              )}

              {data.start_url && conn && (
                <VStack gap={1}>
                  <Text type="supporting">Direct sign-in URL (for provider tiles or bookmarks)</Text>
                  <HStack gap={2} align="center" wrap="wrap">
                    <code>{data.start_url}</code>
                    <Button
                      label="Copy"
                      variant="secondary"
                      size="sm"
                      onClick={() => void copy(data.start_url!, 'Sign-in URL')}
                    />
                  </HStack>
                </VStack>
              )}

              <TextInput
                label="Issuer URL"
                value={issuer}
                onChange={setIssuer}
                placeholder="https://company.okta.com/oauth2/default"
              />
              <TextInput
                label="Client ID"
                value={clientId}
                onChange={setClientId}
                placeholder="0oa..."
              />
              <TextInput
                label="Client secret"
                type="password"
                value={clientSecret}
                onChange={setClientSecret}
                placeholder={conn ? 'Leave blank to keep the saved secret' : 'Paste client secret'}
              />

              <HStack gap={2} wrap="wrap">
                <Button
                  label={conn ? 'Save changes' : 'Save provider'}
                  variant="primary"
                  isDisabled={planBlocksSso || !issuer.trim() || !clientId.trim() || (!conn && !clientSecret)}
                  clickAction={saveConfig}
                />
                {conn && testUrl && (
                  <Button
                    label="Test sign-in"
                    variant="secondary"
                    onClick={() => window.open(testUrl, '_blank', 'noopener')}
                  />
                )}
                {conn && conn.status !== 'active' && (
                  <Button
                    label="Activate"
                    variant="primary"
                    isDisabled={planBlocksSso || !data.caller_tested}
                    clickAction={activate}
                  />
                )}
                {conn && conn.status !== 'disabled' && (
                  <Button label="Disable" variant="ghost" clickAction={disable} />
                )}
              </HStack>

              {conn && conn.status !== 'active' && !data.caller_tested && (
                <Text type="supporting">
                  Run Test sign-in above before activating. Saving a new issuer or client ID puts the connection back in draft and clears recorded sign-in bindings.
                </Text>
              )}

              {conn && (conn.last_success_at || conn.last_failure_at) && (
                <Text type="supporting">
                  Last sign-in: {fmtTime(conn.last_success_at)}
                  {conn.last_failure_at
                    ? ` · Last failure: ${fmtTime(conn.last_failure_at)} (${conn.last_failure_reason ?? 'error'})`
                    : ''}
                </Text>
              )}
            </VStack>
          </Card>

          {conn && (
            <>
              <Card>
                <VStack gap={3}>
                  <Heading level={2}>Verified domains</Heading>
                  <Text type="supporting">
                    Anyone entering an email at a verified domain on the sign-in page is sent to this provider when the connection is active.
                  </Text>

                  {data.domains.map((d) => (
                    <Card key={d.id} padding={3}>
                      <VStack gap={2}>
                        <HStack justify="between" align="center" wrap="wrap">
                          <HStack gap={2} align="center" wrap="wrap">
                            <Text>{d.domain}</Text>
                            <Badge
                              label={d.verified_at ? 'Verified' : 'Unverified'}
                              variant={d.verified_at ? 'success' : 'warning'}
                            />
                          </HStack>
                          <HStack gap={2} wrap="wrap">
                            {!d.verified_at && (
                              <Button
                                label="Verify"
                                variant="primary"
                                size="sm"
                                clickAction={() => verifyDomain(d.domain)}
                              />
                            )}
                            <Button
                              label="Remove"
                              variant="ghost"
                              size="sm"
                              clickAction={() => removeDomain(d.domain)}
                            />
                          </HStack>
                        </HStack>
                        {!d.verified_at && (
                          <HStack gap={2} align="center" wrap="wrap">
                            <Text type="supporting">TXT record on {d.domain}:</Text>
                            <code>{d.txt_record}</code>
                            <Button
                              label="Copy"
                              variant="secondary"
                              size="sm"
                              onClick={() => void copy(d.txt_record, 'TXT record')}
                            />
                          </HStack>
                        )}
                      </VStack>
                    </Card>
                  ))}

                  <HStack gap={2} align="end" wrap="wrap">
                    <TextInput
                      label="Domain"
                      value={newDomain}
                      onChange={setNewDomain}
                      placeholder="acme.com"
                      onEnter={() => {
                        if (newDomain.trim()) void addDomain();
                      }}
                    />
                    <Button
                      label="Add domain"
                      variant="secondary"
                      isDisabled={!newDomain.trim()}
                      clickAction={addDomain}
                    />
                  </HStack>
                </VStack>
              </Card>

              <Card>
                <VStack gap={3}>
                  <Heading level={2}>Require single sign-on</Heading>
                  <Text type="supporting">
                    When required, emailed sign-in links stop working for this company and existing emailed-link sessions end immediately. People must sign in through your provider.
                  </Text>
                  <Text type="supporting">
                    {data.hosted
                      ? 'Recovery: if your provider stops working, contact the Payvy operator to turn off the requirement so an Admin can sign in with an emailed link.'
                      : `Recovery: if your provider stops working, run payvy sso disable --org ${me.organization.id} on the server to turn off the requirement.`}
                  </Text>
                  {!conn.required && (!data.caller_is_sso_session || conn.status !== 'active') && (
                    <Text type="supporting">
                      Activate this connection and sign in through it before turning on Require single sign-on.
                    </Text>
                  )}
                  <HStack gap={2} wrap="wrap">
                    {conn.required ? (
                      <Button
                        label="Stop requiring single sign-on"
                        variant="secondary"
                        clickAction={() => toggleRequired(false)}
                      />
                    ) : (
                      <Button
                        label="Require single sign-on"
                        variant="primary"
                        isDisabled={
                          planBlocksSso || conn.status !== 'active' || !data.caller_is_sso_session
                        }
                        clickAction={() => toggleRequired(true)}
                      />
                    )}
                  </HStack>
                </VStack>
              </Card>

              <Card>
                <VStack gap={3}>
                  <Heading level={2}>Session length</Heading>
                  <Text type="supporting">
                    How long an SSO session stays signed in before checking with your provider again (1 to 24 hours).
                  </Text>
                  <HStack gap={2} align="end" wrap="wrap">
                    <TextInput
                      label="Hours"
                      value={sessionHours}
                      onChange={setSessionHours}
                    />
                    <Button
                      label="Save"
                      variant="secondary"
                      isDisabled={Number.parseInt(sessionHours, 10) === conn.session_hours}
                      clickAction={saveSessionHours}
                    />
                  </HStack>
                </VStack>
              </Card>

              <Card>
                <VStack gap={3}>
                  <Heading level={2}>Bound people</Heading>
                  <Text type="supporting">
                    Each person is bound to their provider subject ID on first SSO sign-in. Reset a binding if their account was recreated at your provider.
                  </Text>
                  {data.bound_people.length === 0 ? (
                    <Text type="supporting">No one has signed in through this provider yet.</Text>
                  ) : (
                    data.bound_people.map((p) => (
                      <HStack key={p.person_id} justify="between" align="center" wrap="wrap">
                        <VStack gap={0}>
                          <Text>{p.name}</Text>
                          <Text type="supporting">
                            {p.email} · @{p.actor} · bound {fmtTime(p.bound_at)}
                          </Text>
                        </VStack>
                        <Button
                          label="Reset sign-in binding"
                          variant="secondary"
                          size="sm"
                          clickAction={() => resetPerson(p.actor)}
                        />
                      </HStack>
                    ))
                  )}
                </VStack>
              </Card>

              <Card>
                <VStack gap={3}>
                  <Heading level={2}>Recent sign-in attempts</Heading>
                  {history.length === 0 ? (
                    <Text type="supporting">No sign-in attempts recorded yet.</Text>
                  ) : (
                    history.map((a) => (
                      <HStack key={a.id} justify="between" align="center" wrap="wrap">
                        <VStack gap={0}>
                          <Text>{a.email ?? 'Unknown address'}</Text>
                          <Text type="supporting">
                            {fmtTime(a.completed_at ?? a.created_at)}
                            {a.is_test ? ' · test' : ''}
                          </Text>
                        </VStack>
                        <Badge
                          label={a.outcome ?? 'pending'}
                          variant={OUTCOME_BADGE[a.outcome ?? ''] ?? 'neutral'}
                        />
                      </HStack>
                    ))
                  )}
                </VStack>
              </Card>
            </>
          )}
        </VStack>
      )}
    </Page>
  );
}
