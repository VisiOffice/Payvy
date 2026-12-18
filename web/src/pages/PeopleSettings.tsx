import type { PersonSetRolesInput } from '../api/commands.gen';
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { ROLES, useCan, type Role } from '../permissions';
// Settings > People: who can sign in to this company's Payvy. Adding and
// removing are person.add and person.remove, and person.invite emails someone
// how to sign in (all person_only). Company roles are enforced by the command
// dispatcher for sessions and person keys.
import { useCallback, useEffect, useState } from 'react';
import { AlertDialog } from '@astryxdesign/core/AlertDialog';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { HStack } from '@astryxdesign/core/HStack';
import { List, ListItem } from '@astryxdesign/core/List';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { date } from '../money';
import { Page } from '../Page';
import { useSession } from '../session';

/** A row of person.list. */
interface Person {
  id: string;
  actor: string;
  email: string;
  name: string;
  created_at: string;
  created_by: string;
  roles: Role[];
  /** When they were last emailed an invitation, if ever. */
  invited_at?: string | null;
  last_signed_in_at?: string | null;
  /** Set when an unbound person in a linked company matches no directory member. */
  directory_status?: 'not_in_organisation' | null;
  directory_suspended_at?: string | null;
}

/** Where someone stands on signing in, in a few words. */
function access(p: Person): string {
  if (p.directory_status === 'not_in_organisation') {
    return 'Not in the organisation — access suspended; roles kept until removed or signed in';
  }
  if (p.last_signed_in_at) return `Last signed in ${date(p.last_signed_in_at)}`;
  return p.invited_at ? `Invited ${date(p.invited_at)}, hasn't signed in yet` : "Hasn't signed in yet";
}

const message = (e: unknown) => (e instanceof Error ? e.message : String(e));

export function PeopleSettings() {
  const { me } = useSession();
  const can = useCan();
  const [editing, setEditing] = useState<Person | null>(null);
  const toast = useToast();
  const [people, setPeople] = useState<Person[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [added, setAdded] = useState<{ person: Person; invited: boolean } | null>(null);
  const [inviting, setInviting] = useState<string | null>(null);
  const [removing, setRemoving] = useState<Person | null>(null);
  const [busy, setBusy] = useState(false);

  const load = useCallback(async () => {
    try {
      setPeople((await run<{ people: Person[] }>('person.list', {})).result.people);
      setError(null);
    } catch (e) {
      setError(message(e));
    }
  }, []);
  useEffect(() => {
    void load();
  }, [load]);

  async function invite(p: Person) {
    setInviting(p.actor);
    try {
      await run('person.invite', { actor: p.actor });
      toast({ body: `Invitation sent to ${p.email}` });
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally {
      setInviting(null);
    }
  }

  async function remove() {
    if (!removing) return;
    setBusy(true);
    try {
      await run('person.remove', { actor: removing.actor });
      toast({ body: `${removing.name} can no longer sign in` });
      if (added?.person.actor === removing.actor) setAdded(null);
      setRemoving(null);
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally {
      setBusy(false);
    }
  }

  const onlyOne = people?.length === 1;
  return (
    <Page
      title="People"
      narrow
      description="Manage who can sign in and what they can do. Roles combine; workflow assignments and approval rules still apply."
      actions={people && can('person.add') && <Button label="Add person" variant="primary" onClick={() => setAdding(true)} />}
    >
      {error && <Banner status="error" title="Couldn't load people" description={error} />}
      {added && (
        <Banner
          status="success"
          title={added.invited ? `${added.person.name} was invited` : `${added.person.name} can sign in now`}
          description={
            added.invited
              ? `Payvy emailed ${added.person.email} how to sign in: they open ${window.location.origin}, enter that address and get a sign-in link.`
              : `Payvy didn't email them. Tell them to open ${window.location.origin} and enter ${added.person.email}: they get a sign-in link by email, good once for 15 minutes.`
          }
          onDismiss={() => setAdded(null)}
        />
      )}
      {!people && !error && <Spinner label="Loading people" />}
      {people && (
        <Card>
          <List hasDividers edge="bleed">
            {people.map((p) => {
              const you = p.actor === me.person.actor;
              return (
                <ListItem
                  key={p.id}
                  itemKey={p.id}
                  label={
                    <HStack gap={2} vAlign="center" wrap="wrap">
                      <Text weight="semibold">{p.name}</Text>
                      {you && <Badge label="You" variant="info" />}
                      {p.directory_status === 'not_in_organisation' && (
                        <Badge label="Not in the organisation" variant="warning" />
                      )}
                      {(p.roles ?? []).map(role => <Badge key={role} label={ROLES.find(r => r.value === role)?.label ?? role} variant="neutral" />)}
                    </HStack>
                  }
                  description={
                    <HStack gap={3} wrap="wrap">
                      <span className="payvy-wrap">{p.email}</span>
                      <span>
                        Added {date(p.created_at)} by {p.created_by}
                        {p.actor !== p.email.split('@')[0]!.split('+')[0] ? ` · recorded as ${p.actor}` : ''}
                      </span>
                      <span>{access(p)}</span>
                    </HStack>
                  }
                  endContent={can('person.set_roles') && <HStack gap={2}>
                    {!you && !p.last_signed_in_at && can('person.invite') && (
                      <Button
                        label={p.invited_at ? 'Resend invitation' : 'Send invitation'}
                        aria-label={`${p.invited_at ? 'Resend' : 'Send'} invitation to ${p.name}`}
                        size="sm"
                        variant="secondary"
                        isLoading={inviting === p.actor}
                        isDisabled={inviting !== null}
                        onClick={() => void invite(p)}
                      />
                    )}
                    <Button label="Edit roles" aria-label={`Edit roles for ${p.name}`} size="sm" variant="secondary" onClick={() => setEditing(p)} />
                    {!you && !onlyOne && (
                      <Button
                        label="Remove"
                        aria-label={`Remove ${p.name}`}
                        variant="ghost"
                        size="sm"
                        onClick={() => setRemoving(p)}
                      />
                    )}
                  </HStack>}
                />
              );
            })}
          </List>
        </Card>
      )}
      {people && (
        <Text type="supporting">
          {onlyOne
            ? "You're the only person here. Add another admin before you could ever need to be removed."
            : "You can't remove yourself; another admin can. Removing a person signs them out everywhere, and what they did stays on the record."}
        </Text>
      )}
      {editing && <RolesDialog person={editing} onClose={() => setEditing(null)} onSaved={async () => { setEditing(null); await load(); }} />}
      {adding && (
        <AddPersonDialog
          onClose={() => setAdding(false)}
          onAdded={async (person, invited) => {
            setAdding(false);
            setAdded({ person, invited });
            await load();
          }}
        />
      )}
      <AlertDialog
        isOpen={removing !== null}
        onOpenChange={(open) => !open && !busy && setRemoving(null)}
        title={`Remove ${removing?.name ?? 'this person'}?`}
        description={`${removing?.name ?? 'They'} (${removing?.email ?? ''}) can no longer sign in, and is signed out everywhere at once. What they approved, released or entered stays on the record. You can add them again later.`}
        actionLabel="Remove"
        isActionLoading={busy}
        onAction={remove}
      />
    </Page>
  );
}

function AddPersonDialog({ onClose, onAdded }: { onClose: () => void; onAdded: (p: Person, invited: boolean) => void | Promise<void> }) {
  const [sendInvitation, setSendInvitation] = useState(true);
  const [roles, setRoles] = useState<Role[]>(['ap_clerk']);
  const [name, setName] = useState('');
  const [email, setEmail] = useState('');
  const [actor, setActor] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const emailOk = /^[^\s@]+@[^\s@]+$/.test(email.trim());
  async function add() {
    setBusy(true);
    setError(null);
    try {
      const r = await run<{ person: Person; invitation: string | null }>('person.add', {
        roles: roles as PersonSetRolesInput['roles'],
        name: name.trim(),
        email: email.trim(),
        ...(actor.trim() ? { actor: actor.trim() } : {}),
        send_invitation: sendInvitation,
      });
      await onAdded(r.result.person, r.result.invitation === 'sent');
    } catch (e) {
      setError(message(e));
      setBusy(false);
    }
  }
  const close = () => {
    if (!busy) onClose();
  };
  return (
    <Dialog isOpen onOpenChange={(o) => !o && close()} width={480} purpose="form">
      <DialogHeader title="Add person" onOpenChange={(o) => !o && close()} />
      <VStack gap={4} padding={4}>
        <Text type="supporting">
          They sign in with a link sent to this email; there are no passwords. Each time, they open Payvy, enter
          their address and get a link.
        </Text>
        <TextInput label="Name" value={name} onChange={setName} isRequired isDisabled={busy} />
        <TextInput label="Email" type="email" value={email} onChange={setEmail} isRequired isDisabled={busy} />
        <TextInput
          label="Recorded as"
          value={actor}
          onChange={setActor}
          placeholder={email.includes('@') ? email.split('@')[0]!.split('+')[0]!.toLowerCase() : 'the part of the email before @'}
          description="Optional. The name their actions are recorded under: a-z 0-9 . _ -"
          isDisabled={busy}
        />
        <RolePicker roles={roles} onChange={setRoles} />
        <CheckboxInput
          label="Send an invitation"
          description="A message to their address saying who added them and how to sign in. It carries no sign-in link."
          value={sendInvitation}
          onChange={setSendInvitation}
          isDisabled={busy}
        />
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={close} />
          <Button label="Add person" variant="primary" isDisabled={busy || !roles.length || !name.trim() || !emailOk} clickAction={add} />
        </HStack>
      </VStack>
    </Dialog>
  );
}

function RolePicker({ roles, onChange }: { roles: Role[]; onChange: (roles: Role[]) => void }) {
  return <VStack gap={2}>
    <MultiSelector label="Roles" options={ROLES} value={roles} onChange={values => onChange(values as Role[])} triggerDisplay="badges" placeholder="Choose at least one role" />
    <Text type="supporting">Admin: full access, including approvals and payments. AP clerk: prepare invoices and vendors. Approver: approve or reject bills. Payment releaser: release payments and accept payee changes. Everyone can view company records.</Text>
    <Text type="supporting">Named workflow assignments and separation-of-duties rules still apply to every role, including Admin.</Text>
  </VStack>;
}
function RolesDialog({ person, onClose, onSaved }: { person: Person; onClose: () => void; onSaved: () => Promise<void> }) {
  const [roles, setRoles] = useState<Role[]>(person.roles);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const unchanged = [...roles].sort().join() === [...person.roles].sort().join();
  return <Dialog isOpen onOpenChange={open => !open && !busy && onClose()} width={520} purpose="form">
    <DialogHeader title={`Roles for ${person.name}`} />
    <VStack gap={4} padding={4}>
      <RolePicker roles={roles} onChange={setRoles} />
      <Text type="supporting">Changes apply to their next action, including existing sessions and person API keys. The last admin cannot be demoted.</Text>
      {error && <Banner status="error" title={error} />}
      <HStack gap={2} hAlign="end"><Button label="Cancel" variant="ghost" isDisabled={busy} onClick={onClose} /><Button label="Save roles" variant="primary" isDisabled={busy || !roles.length || unchanged} clickAction={async () => {
        setBusy(true); setError(null);
        try { await run('person.set_roles', { actor: person.actor, roles: roles as PersonSetRolesInput['roles'] }); await onSaved(); }
        catch (e) { setError(message(e)); } finally { setBusy(false); }
      }} /></HStack>
    </VStack>
  </Dialog>;
}
