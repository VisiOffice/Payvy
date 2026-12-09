// A vendor's contacts: the people at the vendor who may sign in to the
// company's vendor portal. Only a person at the company adds, removes or
// invites one (the commands are person-only); the vendor's ordinary email is
// never used, because agents and extraction can write it.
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
import { run } from '../api/client';
import { Allowed } from '../permissions';

interface Contact {
  id: string;
  email: string;
  name: string;
  portal_access: boolean;
  added_by: string;
  added_at: string;
  last_signed_in_at: string | null;
  invited_at: string | null;
  invitation_open_until: string | null;
}

interface PortalEvent {
  id: number;
  kind: string;
  actor: string;
  payload: { contact_id?: string; email?: string };
  at: string;
}

interface Data {
  contacts: Contact[];
  portal: { enabled: boolean; available: boolean };
  activity: PortalEvent[];
}

interface VendorKey {
  id: string;
  contact_id: string;
  name: string;
  created_at: string;
  created_by: string;
  expires_at: string | null;
  last_used_at: string | null;
  revoked_at: string | null;
}

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));
const when = (at: string) => new Date(at).toLocaleString();
const day = (at: string) => new Date(at).toLocaleDateString();

const ACTIVITY: Record<string, string> = {
  'vendor.contact_added': 'added a contact',
  'vendor.contact_removed': 'removed a contact',
  'vendor.contact_access_changed': 'changed portal access',
  'vendor.portal_invited': 'sent a portal invitation',
  'vendor.portal_previewed': 'viewed the portal as the vendor sees it',
  'portal.signed_in': 'signed in to the portal',
  'portal.signed_out': 'signed out of the portal',
  'portal.uploaded': 'uploaded an invoice',
  'vendor_api_key.created': 'created a read-only API key',
  'vendor_api_key.revoked': 'revoked a read-only API key',
};

function VendorApiKeys({ vendorId, contacts }: { vendorId: string; contacts: Contact[] }) {
  const [keys, setKeys] = useState<VendorKey[] | null>(null);
  const [busy, setBusy] = useState(false);
  const toast = useToast();
  const load = useCallback(async () => {
    try {
      setKeys((await run<{ keys: VendorKey[] }>('vendor.key_list', { vendor_id: vendorId })).result.keys);
    } catch {
      setKeys(null);
    }
  }, [vendorId]);
  // The contacts are reloaded after every change on this page, and removing
  // a contact or stopping its access revokes its keys: load again with them.
  useEffect(() => {
    void load();
  }, [load, contacts]);
  // Nothing to say until a vendor has made one: keys are made in the portal.
  if (keys === null || keys.length === 0) return null;
  return (
    <VStack gap={2}>
      <Heading level={3}>API keys</Heading>
      <Text type="supporting">
        Read-only keys this vendor made in the portal so its own software can check invoice and payment status. A key
        reads only what the vendor sees in the portal. Revoking one stops it at once; the vendor can make another.
      </Text>
      {keys.map((key) => {
        const by = contacts.find((c) => c.id === key.contact_id)?.name;
        return (
          <HStack key={key.id} gap={3} vAlign="center">
            <div style={{ flex: '1 1 0', minWidth: 0 }}>
              <VStack gap={1}>
                <HStack gap={2} vAlign="center" wrap="wrap">
                  <Text weight="semibold">{key.name}</Text>
                  {key.revoked_at && <Badge label="Revoked" variant="neutral" />}
                </HStack>
                <Text type="supporting">
                  {`Created ${day(key.created_at)}`}
                  {by ? ` by ${by}` : ''}
                  {key.revoked_at
                    ? ` · revoked ${when(key.revoked_at)}`
                    : `${key.expires_at ? ` · expires ${day(key.expires_at)}` : ''}${key.last_used_at ? ` · last used ${when(key.last_used_at)}` : ' · never used'}`}
                </Text>
              </VStack>
            </div>
            {!key.revoked_at && (
              <Allowed command="vendor.key_revoke">
                <Button
                  label="Revoke"
                  aria-label={`Revoke key ${key.name}`}
                  variant="ghost"
                  size="sm"
                  isDisabled={busy}
                  clickAction={async () => {
                    setBusy(true);
                    try {
                      await run('vendor.key_revoke', { id: key.id });
                      toast({ body: `Key ${key.name} revoked` });
                      await load();
                    } catch (e) {
                      toast({ body: message(e), type: 'error' });
                    } finally {
                      setBusy(false);
                    }
                  }}
                />
              </Allowed>
            )}
          </HStack>
        );
      })}
    </VStack>
  );
}

export function VendorContacts({ vendorId }: { vendorId: string }) {
  const [data, setData] = useState<Data | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const [email, setEmail] = useState('');
  const [name, setName] = useState('');
  const toast = useToast();

  const load = useCallback(async () => {
    try {
      setData((await run<Data>('vendor.contacts', { vendor_id: vendorId })).result);
      setError(null);
    } catch (e) {
      setError(message(e));
    }
  }, [vendorId]);
  useEffect(() => {
    void load();
  }, [load]);

  async function act(fn: () => Promise<unknown>, done: string) {
    setBusy(true);
    try {
      await fn();
      toast({ body: done });
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally {
      setBusy(false);
    }
  }

  const nameOf = (actor: string) => {
    const id = actor.startsWith('vendor_contact:') ? actor.slice('vendor_contact:'.length) : null;
    return id ? (data?.contacts.find((c) => c.id === id)?.name ?? 'A vendor contact') : actor;
  };

  if (error) return <Banner status="error" title="Couldn't load contacts" description={error} />;
  if (!data) return <Spinner label="Loading contacts" />;
  const canInvite = data.portal.enabled && data.portal.available;

  return (
    <VStack gap={4} width={640} maxWidth="100%">
      <Heading level={2}>Contacts</Heading>
      <Text type="supporting">
        People at this vendor who may sign in to your vendor portal with an emailed link. Only a person here adds them;
        the vendor&apos;s billing email is never used.
      </Text>
      {!data.portal.available && (
        <Banner status="info" title="The vendor portal isn't available on this server" description="Ask your server administrator about PAYVY_PORTAL." />
      )}
      {data.portal.available && !data.portal.enabled && (
        <Banner status="info" title="The vendor portal is off" description="An Admin turns it on in Settings → Vendor portal before anyone can be invited." />
      )}
      {data.contacts.length === 0 && <Text type="supporting">No contacts yet.</Text>}
      {data.contacts.map((c) => (
        <Card key={c.id}>
          <VStack gap={2}>
            <HStack gap={2} wrap="wrap">
              <Text weight="semibold">{c.name}</Text>
              <Text type="supporting">{c.email}</Text>
              {!c.portal_access && <Badge label="No portal access" variant="neutral" />}
              {c.invitation_open_until && <Badge label="Invited" variant="info" />}
            </HStack>
            <Text type="supporting">
              {c.last_signed_in_at ? `Last signed in ${when(c.last_signed_in_at)}` : 'Never signed in'}
              {c.invitation_open_until ? ` · invitation open until ${when(c.invitation_open_until)}` : ''}
              {` · added by ${c.added_by}`}
            </Text>
            <HStack gap={2} wrap="wrap">
              {c.portal_access && (
                <Allowed command="vendor.portal_invite">
                  <Button
                    label={c.invited_at ? 'Send a new invitation' : 'Invite to the portal'}
                    variant="secondary"
                    size="sm"
                    isDisabled={busy || !canInvite}
                    clickAction={() => act(() => run('vendor.portal_invite', { contact_id: c.id }), `Invitation sent to ${c.email}`)}
                  />
                </Allowed>
              )}
              <Allowed command="vendor.contact_set_access">
                <Button
                  label={c.portal_access ? 'Stop portal access' : 'Allow portal access'}
                  variant="ghost"
                  size="sm"
                  isDisabled={busy}
                  clickAction={() =>
                    act(
                      () => run('vendor.contact_set_access', { contact_id: c.id, portal_access: !c.portal_access }),
                      c.portal_access ? 'Portal access stopped' : 'Portal access allowed',
                    )
                  }
                />
              </Allowed>
              <Allowed command="vendor.contact_remove">
                <Button
                  label="Remove"
                  variant="ghost"
                  size="sm"
                  isDisabled={busy}
                  clickAction={() => act(() => run('vendor.contact_remove', { contact_id: c.id }), `${c.name} removed`)}
                />
              </Allowed>
            </HStack>
          </VStack>
        </Card>
      ))}
      <Allowed command="vendor.contact_add">
        <Card>
          <form
            onSubmit={(e) => {
              e.preventDefault();
              void act(async () => {
                await run('vendor.contact_add', { vendor_id: vendorId, email: email.trim(), name: name.trim() });
                setEmail('');
                setName('');
              }, 'Contact added');
            }}
          >
            <VStack gap={3}>
              <Text weight="semibold">Add a contact</Text>
              <TextInput label="Name" value={name} onChange={setName} />
              <TextInput label="Email" type="email" value={email} onChange={setEmail} />
              <Button label="Add contact" variant="secondary" size="sm" type="submit" isDisabled={busy || !email.trim() || !name.trim()} />
            </VStack>
          </form>
        </Card>
      </Allowed>
      <VendorApiKeys vendorId={vendorId} contacts={data.contacts} />
      {data.activity.length > 0 && (
        <VStack gap={2}>
          <Heading level={3}>Portal activity</Heading>
          {data.activity.map((e) => (
            <Text key={e.id} type="supporting">
              {when(e.at)} · {nameOf(e.actor)} {ACTIVITY[e.kind] ?? e.kind}
              {e.payload.email ? ` (${e.payload.email})` : ''}
            </Text>
          ))}
        </VStack>
      )}
    </VStack>
  );
}
