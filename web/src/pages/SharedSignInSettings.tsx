// Settings › Shared sign-in: link this company to an organisation in the
// shared directory, view break-glass status, and reset per-company subject
// bindings.
import { useCallback, useEffect, useState } from 'react';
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

interface SuiteLink {
  org_id: string;
  directory_organisation_id: string;
  issuer: string;
  enforced: boolean;
  disabled_at: string | null;
  disabled_reason: string | null;
  disabled_by: string | null;
  linked_by: string;
  linked_at: string;
  updated_by: string;
  updated_at: string;
}

interface BoundPerson {
  person_id: string;
  actor: string;
  name: string;
  email: string;
  bound_at: string;
}

interface OwnedOrganisation {
  organisation_id: string;
  name: string;
  app_enabled: boolean;
  already_linked: boolean;
}

interface SuiteState {
  configured: boolean;
  issuer: string | null;
  linked: boolean;
  link: SuiteLink | null;
  bound_people: BoundPerson[];
  sso_active: boolean;
  caller_verified: boolean;
  owned_organisations: OwnedOrganisation[];
  directory_error: boolean;
  hosted: boolean;
}

async function confirmed<R>(name: string, input: object): Promise<R> {
  const p = await preview(name as never, input as never);
  return (await run(name as never, input as never, p.confirm_token)).result as R;
}

function fmtTime(iso: string | null): string {
  if (!iso) return '—';
  const d = new Date(iso);
  return Number.isNaN(d.getTime()) ? iso : d.toLocaleString();
}

export function SharedSignInSettings() {
  const { me } = useSession();
  const toast = useToast();

  const [data, setData] = useState<SuiteState | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [manualOrgId, setManualOrgId] = useState('');

  const load = useCallback(() => {
    run<SuiteState>('suite.get', {})
      .then((r) => {
        setData(r.result);
        setError(null);
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
  }, []);

  useEffect(() => {
    load();
    window.addEventListener('focus', load);
    return () => window.removeEventListener('focus', load);
  }, [load]);

  async function linkOrganisation(directoryOrgId: string) {
    try {
      const r = await confirmed<{ organisation_name: string; ended_link_sessions: number }>(
        'suite.link',
        { directory_organisation_id: directoryOrgId },
      );
      setManualOrgId('');
      toast({
        body: `Linked to ${r.organisation_name}. Emailed sign-in links are now disabled for this company.`,
      });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function enableSharedSignIn() {
    try {
      await confirmed('suite.enable', {});
      toast({ body: 'Shared sign-in re-enabled for this company' });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  async function resetPerson(actor: string) {
    try {
      await run('suite.reset_person', { actor });
      toast({ body: `Sign-in binding reset for ${actor}` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    }
  }

  const link = data?.link ?? null;
  const availableToLink = (data?.owned_organisations ?? []).filter((o) => !o.already_linked);
  const verifyUrl = `/auth/suite/start?intent=link&return_to=${encodeURIComponent('/settings/shared-sign-in')}`;

  return (
    <Page
      title="Shared sign-in"
      narrow
      description="Link this company to an organisation in the shared directory. People enter only when they are current directory members and hold a Payvy role here."
    >
      {error && <Banner status="error" title="Couldn't load shared sign-in" description={error} />}
      {!data && !error && <Spinner label="Loading" />}

      {data && !data.configured && (
        <Banner
          status="info"
          title="Shared sign-in isn't configured on this server"
          description="Set PAYVY_SUITE_ISSUER, PAYVY_SUITE_CLIENT_ID, and PAYVY_SUITE_CLIENT_SECRET to enable shared sign-in and organisation directory linking."
          collapsible={false}
        />
      )}

      {data && data.configured && (
        <VStack gap={4}>
          <Card>
            <VStack gap={3}>
              <HStack justify="between" align="center" wrap="wrap">
                <Heading level={2}>Organisation link</Heading>
                <HStack gap={2} wrap="wrap">
                  {link ? (
                    link.enforced ? (
                      <Badge label="Linked" variant="success" />
                    ) : (
                      <Badge label="Break-glass (emailed links allowed)" variant="warning" />
                    )
                  ) : (
                    <Badge label="Not linked" variant="neutral" />
                  )}
                </HStack>
              </HStack>

              {link ? (
                <VStack gap={2}>
                  <Text type="supporting">
                    Directory organisation: <code>{link.directory_organisation_id}</code>
                  </Text>
                  <Text type="supporting">
                    Issuer: <code>{link.issuer}</code>
                  </Text>
                  <Text type="supporting">
                    Linked by @{link.linked_by} on {fmtTime(link.linked_at)}
                  </Text>
                  {!link.enforced && (
                    <Banner
                      status="warning"
                      title="Shared sign-in is temporarily disabled (break-glass)"
                      description={`Disabled on ${fmtTime(link.disabled_at)}${link.disabled_reason ? `: ${link.disabled_reason}` : ''}. Emailed sign-in links are allowed until an Admin re-enables shared sign-in.`}
                      collapsible={false}
                    />
                  )}
                  {!link.enforced && (
                    <HStack gap={2} wrap="wrap">
                      <Button
                        label="Re-enable shared sign-in"
                        variant="primary"
                        isDisabled={data.sso_active}
                        clickAction={enableSharedSignIn}
                      />
                    </HStack>
                  )}
                  {link.enforced && (
                    <Text type="supporting">
                      Emailed sign-in links are off for this company. For break-glass recovery during an identity provider outage,{' '}
                      {data.hosted
                        ? 'contact the Payvy operator to run suite.disable for this company.'
                        : `run payvy suite disable --org ${me.organization.id} on the server.`}
                    </Text>
                  )}
                </VStack>
              ) : (
                <VStack gap={3}>
                  {data.sso_active && (
                    <Banner
                      status="warning"
                      title="Disable per-company single sign-on first"
                      description="This company has per-company SSO switched on. Turn it off in Settings → Single sign-on before linking to a directory organisation."
                      collapsible={false}
                    />
                  )}

                  <Text type="supporting">
                    Linking an existing company requires a Payvy Admin who is also an owner of the directory organisation. Linking grants no Payvy roles and turns off emailed sign-in links for this company.
                  </Text>

                  {!data.caller_verified ? (
                    <HStack gap={2} wrap="wrap">
                      <Button
                        label="Verify with shared sign-in"
                        variant="primary"
                        onClick={() => window.location.assign(verifyUrl)}
                      />
                    </HStack>
                  ) : (
                    <VStack gap={3}>
                      {data.directory_error && (
                        <Banner
                          status="error"
                          title="Couldn't load organisations from the directory"
                          description="Try again shortly, or enter the organisation ID below."
                        />
                      )}

                      {availableToLink.length > 0 && (
                        <VStack gap={2}>
                          <Text type="supporting">Directory organisations you own (with Payvy enabled):</Text>
                          {availableToLink.map((org) => (
                            <HStack key={org.organisation_id} justify="between" align="center" wrap="wrap">
                              <VStack gap={0}>
                                <Text>{org.name}</Text>
                                <Text type="supporting">
                                  <code>{org.organisation_id}</code>
                                </Text>
                              </VStack>
                              <Button
                                label="Link this company"
                                variant="primary"
                                size="sm"
                                isDisabled={data.sso_active}
                                clickAction={() => linkOrganisation(org.organisation_id)}
                              />
                            </HStack>
                          ))}
                        </VStack>
                      )}

                      <HStack gap={2} align="end" wrap="wrap">
                        <TextInput
                          label="Directory organisation ID"
                          value={manualOrgId}
                          onChange={setManualOrgId}
                          placeholder="00000000-0000-0000-0000-000000000000"
                          onEnter={() => {
                            if (manualOrgId.trim() && !data.sso_active) {
                              void linkOrganisation(manualOrgId.trim());
                            }
                          }}
                        />
                        <Button
                          label="Link company"
                          variant="secondary"
                          isDisabled={data.sso_active || !manualOrgId.trim()}
                          clickAction={() => linkOrganisation(manualOrgId.trim())}
                        />
                      </HStack>
                    </VStack>
                  )}
                </VStack>
              )}
            </VStack>
          </Card>

          {link && (
            <Card>
              <VStack gap={3}>
                <Heading level={2}>Bound people</Heading>
                <Text type="supporting">
                  Each person in this company is bound to their provider subject ID on first shared sign-in. Reset a binding if their upstream account was recreated with a new subject ID.
                </Text>
                {data.bound_people.length === 0 ? (
                  <Text type="supporting">No one has signed in through shared sign-in yet.</Text>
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
          )}
        </VStack>
      )}
    </Page>
  );
}
