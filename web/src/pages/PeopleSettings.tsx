import type { PersonSetRolesInput } from '../api/commands.gen';
import { MultiSelector } from '@astryxdesign/core/MultiSelector';
import { ROLES, useCan, type Role } from '../permissions';
// Settings > People: who can sign in to this company's Payvy. Adding and
// removing are person.add and person.remove, and person.invite emails someone
// how to sign in (all person_only). In a linked company, adding someone with a
// company role goes through the organisation directory (pending grants + paid
// seats). Company roles are enforced by the command dispatcher for sessions
// and person keys.
import { useCallback, useEffect, useState } from 'react';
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
import { ApiError, preview, run } from '../api/client';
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

/** A pending directory role grant returned by person.list in a linked company. */
interface PendingGrant {
  id: string;
  email: string;
  name: string;
  actor: string;
  roles: Role[];
  granted_by: string;
  granted_at: string;
  expires_at: string;
  invitation_id: string;
  invitation_expires_at: string;
  state: 'pending' | 'expired';
}

interface PeopleListResult {
  people: Person[];
  pending_grants?: PendingGrant[];
  directory_linked?: boolean;
}

type AddedOutcome =
  | { kind: 'person'; person: Person; invited: boolean; linked: boolean }
  | { kind: 'grant'; grant: PendingGrant; updated: boolean };

function isVendorOwnerOnly(roles: Role[] | undefined): boolean {
  return Boolean(roles && roles.length > 0 && roles.every((r) => r === 'vendor_owner'));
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

const PREVIEW_UNAVAILABLE_MESSAGE = "Couldn't check the organisation right now";
const VALID_PREVIEW_EMAIL_RE = /^[^\s@]+@[^\s@.]+\.[^\s@]{2,}$/;

function isDirectoryPreviewUnavailable(e: unknown): boolean {
  if (e instanceof ApiError) {
    return (
      e.code === 'rate_limited' ||
      e.code === 'directory_error' ||
      e.status === 429 ||
      e.status >= 500
    );
  }
  return true;
}

export function PeopleSettings() {
  const { me } = useSession();
  const can = useCan();
  const [editing, setEditing] = useState<Person | null>(null);
  const toast = useToast();
  const [people, setPeople] = useState<Person[] | null>(null);
  const [pendingGrants, setPendingGrants] = useState<PendingGrant[]>([]);
  const [directoryLinked, setDirectoryLinked] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [adding, setAdding] = useState(false);
  const [added, setAdded] = useState<AddedOutcome | null>(null);
  const [inviting, setInviting] = useState<string | null>(null);
  const [cancelling, setCancelling] = useState<string | null>(null);
  const [removing, setRemoving] = useState<Person | null>(null);
  const [busy, setBusy] = useState(false);

  const load = useCallback(async () => {
    try {
      const res = (await run<PeopleListResult>('person.list', {})).result;
      setPeople(res.people);
      setPendingGrants(res.pending_grants ?? []);
      setDirectoryLinked(Boolean(res.directory_linked));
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

  async function cancelGrant(g: PendingGrant) {
    setCancelling(g.id);
    try {
      const res = (await run<{ note?: string }>('person.grant_cancel', { grant_id: g.id })).result;
      toast({ body: res.note ?? `Cancelled pending grant for ${g.email}` });
      if (added?.kind === 'grant' && added.grant.id === g.id) setAdded(null);
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally {
      setCancelling(null);
    }
  }

  async function remove() {
    if (!removing) return;
    setBusy(true);
    try {
      await run('person.remove', { actor: removing.actor });
      toast({ body: `${removing.name} can no longer sign in` });
      if (added?.kind === 'person' && added.person.actor === removing.actor) setAdded(null);
      setRemoving(null);
      await load();
    } catch (e) {
      toast({ body: message(e), type: 'error' });
    } finally {
      setBusy(false);
    }
  }

  const onlyOne = people?.length === 1;
  const removeSeatNote =
    directoryLinked && removing && !isVendorOwnerOnly(removing.roles)
      ? " Their organisation seat isn't removed; an organisation owner manages seats."
      : '';
  return (
    <Page
      title="People"
      narrow
      description="Manage who can sign in and what they can do. Roles combine; workflow assignments and approval rules still apply."
      actions={people && can('person.add') && <Button label="Add person" variant="primary" onClick={() => setAdding(true)} />}
    >
      {error && <Banner status="error" title="Couldn't load people" description={error} />}
      {added && added.kind === 'person' && (
        <Banner
          status="success"
          title={
            added.linked
              ? `${added.person.name} was added`
              : added.invited
                ? `${added.person.name} was invited`
                : `${added.person.name} can sign in now`
          }
          description={
            added.linked
              ? `${added.person.email} is already in your organisation and can sign in through shared sign-in.`
              : added.invited
                ? `Payvy emailed ${added.person.email} how to sign in: they open ${window.location.origin}, enter that address and get a sign-in link.`
                : `Payvy didn't email them. Tell them to open ${window.location.origin} and enter ${added.person.email}: they get a sign-in link by email, good once for 15 minutes.`
          }
          onDismiss={() => setAdded(null)}
        />
      )}
      {added && added.kind === 'grant' && (
        <Banner
          status="success"
          title={
            added.updated
              ? `Updated pending roles for ${added.grant.name}`
              : `${added.grant.name} was invited through your organisation`
          }
          description={`Invited through your organisation; takes effect when they join (${added.grant.email}).`}
          onDismiss={() => setAdded(null)}
        />
      )}
      {!people && !error && <Spinner label="Loading people" />}
      {people && (
        <Card>
          <List hasDividers edge="bleed">
            {people.map((p) => {
              const you = p.actor === me.person.actor;
              const canEmailInvite = !directoryLinked || isVendorOwnerOnly(p.roles);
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
                      {(p.roles ?? []).map((role) => (
                        <Badge key={role} label={ROLES.find((r) => r.value === role)?.label ?? role} variant="neutral" />
                      ))}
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
                  endContent={
                    can('person.set_roles') && (
                      <HStack gap={2}>
                        {!you && !p.last_signed_in_at && canEmailInvite && can('person.invite') && (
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
                        <Button
                          label="Edit roles"
                          aria-label={`Edit roles for ${p.name}`}
                          size="sm"
                          variant="secondary"
                          onClick={() => setEditing(p)}
                        />
                        {!you && !onlyOne && (
                          <Button
                            label="Remove"
                            aria-label={`Remove ${p.name}`}
                            variant="ghost"
                            size="sm"
                            onClick={() => setRemoving(p)}
                          />
                        )}
                      </HStack>
                    )
                  }
                />
              );
            })}
          </List>
        </Card>
      )}
      {directoryLinked && pendingGrants.length > 0 && (
        <VStack gap={3}>
          <Heading level={2}>Pending</Heading>
          <Card>
            <List hasDividers edge="bleed">
              {pendingGrants.map((g) => {
                const expired = g.state === 'expired';
                return (
                  <ListItem
                    key={g.id}
                    itemKey={g.id}
                    isDisabled={expired}
                    label={
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Text weight="semibold" color={expired ? 'disabled' : 'primary'}>
                          {g.name}
                        </Text>
                        {expired && <Badge label="Expired" variant="neutral" />}
                        {(g.roles ?? []).map((role) => (
                          <Badge
                            key={role}
                            label={ROLES.find((r) => r.value === role)?.label ?? role}
                            variant="neutral"
                          />
                        ))}
                      </HStack>
                    }
                    description={
                      <HStack gap={3} wrap="wrap">
                        <span className="payvy-wrap">{g.email}</span>
                        <span>Invited through your organisation; takes effect when they join</span>
                        <span>
                          {expired
                            ? `Expired ${date(g.expires_at)}`
                            : `Granted ${date(g.granted_at)} by ${g.granted_by} · expires ${date(g.expires_at)}`}
                        </span>
                      </HStack>
                    }
                    endContent={
                      !expired && can('person.grant_cancel') && (
                        <Button
                          label="Cancel"
                          aria-label={`Cancel pending grant for ${g.name}`}
                          variant="ghost"
                          size="sm"
                          isLoading={cancelling === g.id}
                          isDisabled={cancelling !== null}
                          onClick={() => void cancelGrant(g)}
                        />
                      )
                    }
                  />
                );
              })}
            </List>
          </Card>
        </VStack>
      )}
      {people && (
        <Text type="supporting">
          {onlyOne
            ? "You're the only person here. Add another admin before you could ever need to be removed."
            : "You can't remove yourself; another admin can. Removing a person signs them out everywhere, and what they did stays on the record."}
        </Text>
      )}
      {editing && (
        <RolesDialog
          person={editing}
          directoryLinked={directoryLinked}
          onClose={() => setEditing(null)}
          onSaved={async () => {
            setEditing(null);
            await load();
          }}
        />
      )}
      {adding && (
        <AddPersonDialog
          directoryLinked={directoryLinked}
          onClose={() => setAdding(false)}
          onAdded={async (outcome) => {
            setAdding(false);
            setAdded(outcome);
            await load();
          }}
        />
      )}
      <AlertDialog
        isOpen={removing !== null}
        onOpenChange={(open) => !open && !busy && setRemoving(null)}
        title={`Remove ${removing?.name ?? 'this person'}?`}
        description={`${removing?.name ?? 'They'} (${removing?.email ?? ''}) can no longer sign in, and is signed out everywhere at once. What they approved, released or entered stays on the record. You can add them again later.${removeSeatNote}`}
        actionLabel="Remove"
        isActionLoading={busy}
        onAction={remove}
      />
    </Page>
  );
}

function AddPersonDialog({
  directoryLinked,
  onClose,
  onAdded,
}: {
  directoryLinked: boolean;
  onClose: () => void;
  onAdded: (outcome: AddedOutcome) => void | Promise<void>;
}) {
  const [sendInvitation, setSendInvitation] = useState(true);
  const [roles, setRoles] = useState<Role[]>(['ap_clerk']);
  const [name, setName] = useState('');
  const [email, setEmail] = useState('');
  const [actor, setActor] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [seatNote, setSeatNote] = useState<string | null>(null);
  const [previewWarning, setPreviewWarning] = useState<string | null>(null);
  const [emailBlurred, setEmailBlurred] = useState(false);
  const [busy, setBusy] = useState(false);

  const trimmedEmail = email.trim();
  const trimmedActor = actor.trim();
  const emailOk = /^[^\s@]+@[^\s@]+$/.test(trimmedEmail);
  const validPreviewEmail = VALID_PREVIEW_EMAIL_RE.test(trimmedEmail);
  const usesDirectory = directoryLinked && !isVendorOwnerOnly(roles);

  useEffect(() => {
    if (!usesDirectory) {
      setSeatNote(null);
      setPreviewWarning(null);
      return;
    }
    const readyToPreview = validPreviewEmail || (emailBlurred && emailOk);
    if (!readyToPreview || !roles.length) {
      setSeatNote('Adds 1 paid seat');
      setPreviewWarning(null);
      return;
    }
    let cancelled = false;
    const delayMs = emailBlurred ? 0 : 350;
    const timer = window.setTimeout(() => {
      preview<{ adds_paid_seat?: boolean; seat_note?: string }>('person.add', {
        roles: roles as PersonSetRolesInput['roles'],
        name: 'Preview',
        email: trimmedEmail,
        ...(trimmedActor ? { actor: trimmedActor } : {}),
      })
        .then((p) => {
          if (cancelled) return;
          setSeatNote(p.result.seat_note ?? (p.result.adds_paid_seat ? 'Adds 1 paid seat' : null));
          setPreviewWarning(null);
          setError(null);
        })
        .catch((e) => {
          if (cancelled) return;
          if (isDirectoryPreviewUnavailable(e)) {
            setSeatNote(null);
            setPreviewWarning(PREVIEW_UNAVAILABLE_MESSAGE);
            setError(null);
          } else {
            setPreviewWarning(null);
            setError(message(e));
          }
        });
    }, delayMs);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [usesDirectory, roles, trimmedEmail, emailOk, validPreviewEmail, emailBlurred, trimmedActor]);

  async function add() {
    setBusy(true);
    setError(null);
    try {
      const r = await run<{
        person?: Person;
        pending_grant?: PendingGrant;
        updated?: boolean;
        invitation?: string | null;
      }>('person.add', {
        roles: roles as PersonSetRolesInput['roles'],
        name: name.trim(),
        email: email.trim(),
        ...(actor.trim() ? { actor: actor.trim() } : {}),
        ...(usesDirectory ? {} : { send_invitation: sendInvitation }),
      });
      if (r.result.pending_grant) {
        await onAdded({
          kind: 'grant',
          grant: r.result.pending_grant,
          updated: Boolean(r.result.updated),
        });
      } else if (r.result.person) {
        await onAdded({
          kind: 'person',
          person: r.result.person,
          invited: r.result.invitation === 'sent',
          linked: usesDirectory,
        });
      }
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
          {usesDirectory
            ? "They sign in through your organisation's shared sign-in. If they aren't a member yet, Payvy invites them through your organisation and applies their roles when they join."
            : 'They sign in with a link sent to this email; there are no passwords. Each time, they open Payvy, enter their address and get a link.'}
        </Text>
        <TextInput label="Name" value={name} onChange={setName} isRequired isDisabled={busy} />
        <TextInput
          label="Email"
          type="email"
          value={email}
          onChange={(v) => {
            setEmail(v);
            setEmailBlurred(false);
          }}
          onBlur={() => setEmailBlurred(true)}
          isRequired
          isDisabled={busy}
        />
        <TextInput
          label="Recorded as"
          value={actor}
          onChange={setActor}
          placeholder={email.includes('@') ? email.split('@')[0]!.split('+')[0]!.toLowerCase() : 'the part of the email before @'}
          description="Optional. The name their actions are recorded under: a-z 0-9 . _ -"
          isDisabled={busy}
        />
        <RolePicker roles={roles} onChange={setRoles} />
        {!usesDirectory && (
          <CheckboxInput
            label="Send an invitation"
            description="A message to their address saying who added them and how to sign in. It carries no sign-in link."
            value={sendInvitation}
            onChange={setSendInvitation}
            isDisabled={busy}
          />
        )}
        {usesDirectory && seatNote && <Banner status="info" title={seatNote} collapsible={false} />}
        {usesDirectory && previewWarning && <Banner status="warning" title={previewWarning} collapsible={false} />}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={close} />
          <Button
            label="Add person"
            variant="primary"
            isDisabled={busy || !roles.length || !name.trim() || !emailOk}
            clickAction={add}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}

function RolePicker({ roles, onChange }: { roles: Role[]; onChange: (roles: Role[]) => void }) {
  return (
    <VStack gap={2}>
      <MultiSelector
        label="Roles"
        options={ROLES}
        value={roles}
        onChange={(values) => onChange(values as Role[])}
        triggerDisplay="badges"
        placeholder="Choose at least one role"
      />
      <Text type="supporting">
        Admin: full access, including approvals and payments. AP clerk: prepare invoices and vendors. Approver: approve
        or reject bills. Payment releaser: release payments and accept payee changes. Everyone can view company
        records.
      </Text>
      <Text type="supporting">
        Named workflow assignments and separation-of-duties rules still apply to every role, including Admin.
      </Text>
    </VStack>
  );
}

function RolesDialog({
  person,
  directoryLinked,
  onClose,
  onSaved,
}: {
  person: Person;
  directoryLinked: boolean;
  onClose: () => void;
  onSaved: () => Promise<void>;
}) {
  const [roles, setRoles] = useState<Role[]>(person.roles);
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [seatNote, setSeatNote] = useState<string | null>(null);
  const [previewWarning, setPreviewWarning] = useState<string | null>(null);
  const unchanged = [...roles].sort().join() === [...person.roles].sort().join();

  useEffect(() => {
    if (!directoryLinked || unchanged || !roles.length) {
      setSeatNote(null);
      setPreviewWarning(null);
      return;
    }
    let cancelled = false;
    preview<{ seat_note?: string }>('person.set_roles', {
      actor: person.actor,
      roles: roles as PersonSetRolesInput['roles'],
    })
      .then((p) => {
        if (!cancelled) {
          setSeatNote(p.result.seat_note ?? null);
          setPreviewWarning(null);
        }
      })
      .catch((e) => {
        if (cancelled) return;
        setSeatNote(null);
        setPreviewWarning(isDirectoryPreviewUnavailable(e) ? PREVIEW_UNAVAILABLE_MESSAGE : null);
      });
    return () => {
      cancelled = true;
    };
  }, [directoryLinked, person.actor, roles, unchanged]);

  return (
    <Dialog isOpen onOpenChange={(open) => !open && !busy && onClose()} width={520} purpose="form">
      <DialogHeader title={`Roles for ${person.name}`} />
      <VStack gap={4} padding={4}>
        <RolePicker roles={roles} onChange={setRoles} />
        <Text type="supporting">
          Changes apply to their next action, including existing sessions and person API keys. The last admin cannot be
          demoted.
        </Text>
        {seatNote && <Banner status="info" title={seatNote} collapsible={false} />}
        {previewWarning && <Banner status="warning" title={previewWarning} collapsible={false} />}
        {error && <Banner status="error" title={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={onClose} />
          <Button
            label="Save roles"
            variant="primary"
            isDisabled={busy || !roles.length || unchanged}
            clickAction={async () => {
              setBusy(true);
              setError(null);
              try {
                await run('person.set_roles', {
                  actor: person.actor,
                  roles: roles as PersonSetRolesInput['roles'],
                });
                await onSaved();
              } catch (e) {
                setError(message(e));
              } finally {
                setBusy(false);
              }
            }}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}
