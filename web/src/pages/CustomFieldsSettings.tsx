// Settings › Custom fields (Admin): define, edit, reorder, retire and reactivate
// custom fields for bills, purchase orders, and vendors.
import { useCallback, useEffect, useState } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { Dialog, DialogHeader } from '@astryxdesign/core/Dialog';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { Selector } from '@astryxdesign/core/Selector';
import { Spinner } from '@astryxdesign/core/Spinner';
import { Switch } from '@astryxdesign/core/Switch';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { useToast } from '@astryxdesign/core/Toast';
import { VStack } from '@astryxdesign/core/VStack';
import { run } from '../api/client';
import { Page } from '../Page';
import {
  ENTITY_LABEL,
  FIELD_KIND_LABEL,
  type ChoiceOption,
  type CustomFieldDef,
  type EntityKind,
  type FieldKind,
  type RequiredByEntity,
} from '../customFields/CustomFields';

const ENTITIES: EntityKind[] = ['bill', 'purchase_order', 'vendor'];
const KINDS: FieldKind[] = ['text', 'number', 'date', 'boolean', 'choice'];
const MAX_LIVE = 30;

function slugify(label: string): string {
  return label
    .trim()
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, '_')
    .replace(/^_+|_+$/g, '')
    .slice(0, 40);
}

export function CustomFieldsSettings() {
  const [defs, setDefs] = useState<CustomFieldDef[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [editing, setEditing] = useState<CustomFieldDef | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);
  const toast = useToast();

  // New field form state
  const [label, setLabel] = useState('');
  const [key, setKey] = useState('');
  const [keyTouched, setKeyTouched] = useState(false);
  const [appliesTo, setAppliesTo] = useState<EntityKind[]>(['bill']);
  const [kind, setKind] = useState<FieldKind>('text');
  const [choices, setChoices] = useState<string[]>([]);
  const [newChoice, setNewChoice] = useState('');
  const [required, setRequired] = useState<RequiredByEntity>({
    bill: false,
    purchase_order: false,
    vendor: false,
  });
  const [vendorVisible, setVendorVisible] = useState(false);
  const [formError, setFormError] = useState<string | null>(null);
  const [creating, setCreating] = useState(false);

  const load = useCallback(() => {
    run<{ custom_fields: CustomFieldDef[] }>('custom_field.list', { include_retired: true })
      .then((r) => {
        setDefs(r.result.custom_fields);
        setError(null);
      })
      .catch((e) => setError(e.message));
  }, []);

  useEffect(load, [load]);

  const liveDefs = (defs ?? []).filter((d) => !d.retired_at);
  const retiredDefs = (defs ?? []).filter((d) => !!d.retired_at);

  function toggleApplies(entity: EntityKind, checked: boolean) {
    setAppliesTo((prev) => (checked ? [...prev, entity] : prev.filter((e) => e !== entity)));
    if (!checked) {
      setRequired((prev) => ({ ...prev, [entity]: false }));
    }
  }

  function addChoiceOption() {
    const trimmed = newChoice.trim();
    if (!trimmed) return;
    if (choices.includes(trimmed)) {
      setNewChoice('');
      return;
    }
    setChoices((prev) => [...prev, trimmed]);
    setNewChoice('');
  }

  async function defineField() {
    const firstEntity = appliesTo[0];
    if (!firstEntity) return;
    setCreating(true);
    setFormError(null);
    try {
      const choiceList: ChoiceOption[] =
        kind === 'choice'
          ? [...choices, ...(newChoice.trim() && !choices.includes(newChoice.trim()) ? [newChoice.trim()] : [])].map(
              (value) => ({ value, retired: false }),
            )
          : [];
      await run('custom_field.define', {
        key: key.trim(),
        label: label.trim(),
        applies_to: [firstEntity, ...appliesTo.slice(1)],
        kind,
        ...(kind === 'choice' ? { choices: choiceList } : {}),
        required,
        vendor_visible: vendorVisible,
      });
      setLabel('');
      setKey('');
      setKeyTouched(false);
      setAppliesTo(['bill']);
      setKind('text');
      setChoices([]);
      setNewChoice('');
      setRequired({ bill: false, purchase_order: false, vendor: false });
      setVendorVisible(false);
      toast({ body: 'Custom field defined' });
      load();
    } catch (e) {
      setFormError(e instanceof Error ? e.message : String(e));
    } finally {
      setCreating(false);
    }
  }

  async function move(index: number, delta: -1 | 1) {
    const target = index + delta;
    const a = liveDefs[index];
    const b = liveDefs[target];
    if (!a || !b) return;
    setBusyId(a.id);
    try {
      const posA = a.position === b.position ? index : a.position;
      const posB = a.position === b.position ? target : b.position;
      await run('custom_field.update', { field_id: a.id, position: posB });
      await run('custom_field.update', { field_id: b.id, position: posA });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusyId(null);
    }
  }

  async function setFieldVisible(def: CustomFieldDef, vendor_visible: boolean) {
    setBusyId(def.id);
    try {
      await run('custom_field.update', { field_id: def.id, vendor_visible });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusyId(null);
    }
  }

  async function retire(def: CustomFieldDef) {
    setBusyId(def.id);
    try {
      await run('custom_field.retire', { field_id: def.id });
      toast({ body: `${def.label} retired; stored values remain readable` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusyId(null);
    }
  }

  async function reactivate(def: CustomFieldDef) {
    setBusyId(def.id);
    try {
      await run('custom_field.reactivate', { field_id: def.id });
      toast({ body: `${def.label} reactivated` });
      load();
    } catch (e) {
      toast({ body: e instanceof Error ? e.message : String(e), type: 'error' });
    } finally {
      setBusyId(null);
    }
  }

  return (
    <Page
      title="Custom fields"
      narrow
      description="Define structured fields for bills, purchase orders and vendors. Custom fields are stored, shown, searched and filtered only — they never change approvals, workflows, matching or payments."
    >
      {error && <Banner status="error" title="Couldn't load custom fields" description={error} />}
      {!defs && !error && <Spinner label="Loading custom fields" />}

      <VStack gap={5}>
        <Card>
          <VStack gap={3}>
            <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
              <Heading level={2}>Add a custom field</Heading>
              <Text type="supporting">
                {liveDefs.length} of {MAX_LIVE} live fields used
              </Text>
            </HStack>
            <TextInput
              label="Label"
              value={label}
              onChange={(v) => {
                setLabel(v);
                if (!keyTouched) setKey(slugify(v));
              }}
              placeholder="e.g. Cost centre, Job number, Project"
              isRequired
              isDisabled={creating}
            />
            <TextInput
              label="Key"
              value={key}
              onChange={(v) => {
                setKeyTouched(true);
                setKey(v);
              }}
              placeholder="e.g. cost_centre"
              description="Lowercase letters, digits and underscores (1–40 chars). Cannot be changed later."
              isRequired
              isDisabled={creating}
            />
            <Selector
              label="Kind"
              value={kind}
              onChange={(v) => setKind(v as FieldKind)}
              isDisabled={creating}
              options={KINDS.map((k) => ({ value: k, label: FIELD_KIND_LABEL[k] }))}
            />
            {kind === 'choice' && (
              <VStack gap={2}>
                <Text weight="semibold">Allowed values</Text>
                <Text type="supporting">
                  Add 1 to 200 options. Once saved, options can be added or retired, never renamed in place.
                </Text>
                {choices.length > 0 && (
                  <HStack gap={2} wrap="wrap">
                    {choices.map((c) => (
                      <HStack key={c} gap={1} vAlign="center">
                        <Badge label={c} variant="neutral" />
                        <Button
                          label="×"
                          aria-label={`Remove option ${c}`}
                          variant="ghost"
                          size="sm"
                          onClick={() => setChoices((prev) => prev.filter((x) => x !== c))}
                        />
                      </HStack>
                    ))}
                  </HStack>
                )}
                <HStack gap={2} vAlign="end" wrap="wrap">
                  <div style={{ flex: '1 1 180px' }}>
                    <TextInput
                      label="Choice value"
                      value={newChoice}
                      onChange={setNewChoice}
                      placeholder="e.g. Engineering"
                      isDisabled={creating}
                    />
                  </div>
                  <Button
                    label="Add choice"
                    variant="secondary"
                    size="sm"
                    isDisabled={creating || !newChoice.trim()}
                    onClick={addChoiceOption}
                  />
                </HStack>
              </VStack>
            )}
            <VStack gap={2}>
              <Text weight="semibold">Applies to</Text>
              <HStack gap={4} wrap="wrap">
                {ENTITIES.map((entity) => (
                  <CheckboxInput
                    key={entity}
                    label={ENTITY_LABEL[entity]}
                    value={appliesTo.includes(entity)}
                    onChange={(checked) => toggleApplies(entity, checked)}
                    isDisabled={creating}
                  />
                ))}
              </HStack>
            </VStack>
            {appliesTo.length > 0 && (
              <VStack gap={2}>
                <Text weight="semibold">Required when a person saves</Text>
                <HStack gap={4} wrap="wrap">
                  {appliesTo.map((entity) => (
                    <CheckboxInput
                      key={entity}
                      label={`Required on ${ENTITY_LABEL[entity].toLowerCase()}`}
                      value={required[entity]}
                      onChange={(checked) => setRequired((prev) => ({ ...prev, [entity]: checked }))}
                      isDisabled={creating}
                    />
                  ))}
                </HStack>
                <Text type="supporting">
                  Required fields stop a person from saving without a value. Agents, PO senders and email imports can
                  still create records without them, and a missing field never holds a payment.
                </Text>
              </VStack>
            )}
            <Switch
              label="Visible to vendors"
              value={vendorVisible}
              isDisabled={creating}
              changeAction={setVendorVisible}
              description="When this field applies to bills, vendors see its label and value on their invoices. Off by default. It still never drives approval or payment."
            />
            {formError && <Banner status="error" title="Couldn't define field" description={formError} />}
            <HStack gap={2}>
              <Button
                label={creating ? 'Saving…' : 'Define field'}
                variant="primary"
                isDisabled={
                  creating ||
                  liveDefs.length >= MAX_LIVE ||
                  !label.trim() ||
                  !key.trim() ||
                  appliesTo.length === 0 ||
                  (kind === 'choice' && choices.length === 0 && !newChoice.trim())
                }
                clickAction={defineField}
              />
            </HStack>
          </VStack>
        </Card>

        {defs && (
          <VStack gap={3}>
            <Heading level={2}>Live fields ({liveDefs.length})</Heading>
            {liveDefs.length === 0 ? (
              <Text type="supporting">No custom fields defined yet.</Text>
            ) : (
              liveDefs.map((def, idx) => (
                <Card key={def.id}>
                  <VStack gap={2}>
                    <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Text weight="semibold">{def.label}</Text>
                        <Badge label={FIELD_KIND_LABEL[def.kind]} variant="info" />
                        <Text type="supporting">{def.key}</Text>
                      </HStack>
                      <HStack gap={1} wrap="wrap">
                        <Button
                          label="Up"
                          aria-label={`Move ${def.label} up`}
                          variant="ghost"
                          size="sm"
                          isDisabled={idx === 0 || busyId !== null}
                          onClick={() => void move(idx, -1)}
                        />
                        <Button
                          label="Down"
                          aria-label={`Move ${def.label} down`}
                          variant="ghost"
                          size="sm"
                          isDisabled={idx === liveDefs.length - 1 || busyId !== null}
                          onClick={() => void move(idx, 1)}
                        />
                        <Button
                          label="Edit"
                          variant="secondary"
                          size="sm"
                          isDisabled={busyId !== null}
                          onClick={() => setEditing(def)}
                        />
                        <Button
                          label="Retire"
                          variant="ghost"
                          size="sm"
                          isDisabled={busyId !== null}
                          onClick={() => void retire(def)}
                        />
                      </HStack>
                    </HStack>
                    <Text type="supporting">
                      Applies to: {def.applies_to.map((e) => ENTITY_LABEL[e]).join(', ')}
                      {ENTITIES.some((e) => def.required?.[e])
                        ? ` · Required on: ${ENTITIES.filter((e) => def.required?.[e])
                            .map((e) => ENTITY_LABEL[e])
                            .join(', ')}`
                        : ''}
                    </Text>
                    <Switch
                      label="Visible to vendors"
                      value={def.vendor_visible}
                      isDisabled={busyId !== null}
                      changeAction={(vendor_visible) => void setFieldVisible(def, vendor_visible)}
                      description="When this field applies to bills, vendors see its label and value on their invoices. Off by default."
                    />
                    {def.kind === 'choice' && def.choices.length > 0 && (
                      <HStack gap={1} wrap="wrap">
                        {def.choices.map((c) => (
                          <Badge
                            key={c.value}
                            label={c.retired ? `${c.value} (retired)` : c.value}
                            variant={c.retired ? 'neutral' : 'success'}
                          />
                        ))}
                      </HStack>
                    )}
                  </VStack>
                </Card>
              ))
            )}
          </VStack>
        )}

        {retiredDefs.length > 0 && (
          <VStack gap={3}>
            <Heading level={2}>Retired fields ({retiredDefs.length})</Heading>
            <Text type="supporting">
              Retired fields are read-only wherever values were already saved and cannot be written on new records.
            </Text>
            {retiredDefs.map((def) => (
              <Card key={def.id}>
                <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
                  <VStack gap={1}>
                    <HStack gap={2} vAlign="center" wrap="wrap">
                      <Text weight="semibold">{def.label}</Text>
                      <Badge label="Retired" variant="neutral" />
                      <Badge label={FIELD_KIND_LABEL[def.kind]} variant="neutral" />
                      <Text type="supporting">{def.key}</Text>
                    </HStack>
                    <Text type="supporting">
                      Applied to: {def.applies_to.map((e) => ENTITY_LABEL[e]).join(', ')}
                    </Text>
                  </VStack>
                  <Button
                    label="Reactivate"
                    variant="secondary"
                    size="sm"
                    isDisabled={busyId !== null || liveDefs.length >= MAX_LIVE}
                    onClick={() => void reactivate(def)}
                  />
                </HStack>
              </Card>
            ))}
          </VStack>
        )}
      </VStack>

      {editing && (
        <EditFieldDialog
          def={editing}
          onClose={() => setEditing(null)}
          onSaved={() => {
            setEditing(null);
            toast({ body: 'Custom field updated' });
            load();
          }}
        />
      )}
    </Page>
  );
}

function EditFieldDialog({
  def,
  onClose,
  onSaved,
}: {
  def: CustomFieldDef;
  onClose: () => void;
  onSaved: () => void;
}) {
  const [label, setLabel] = useState(def.label);
  const [appliesTo, setAppliesTo] = useState<EntityKind[]>(def.applies_to);
  const [required, setRequired] = useState<RequiredByEntity>({
    bill: Boolean(def.required?.bill),
    purchase_order: Boolean(def.required?.purchase_order),
    vendor: Boolean(def.required?.vendor),
  });
  const [choices, setChoices] = useState<ChoiceOption[]>(def.choices);
  const [vendorVisible, setVendorVisible] = useState(def.vendor_visible);
  const [newChoice, setNewChoice] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  function toggleApplies(entity: EntityKind, checked: boolean) {
    setAppliesTo((prev) => (checked ? [...prev, entity] : prev.filter((e) => e !== entity)));
    if (!checked) setRequired((prev) => ({ ...prev, [entity]: false }));
  }

  function addChoice() {
    const trimmed = newChoice.trim();
    if (!trimmed) return;
    if (choices.some((c) => c.value === trimmed)) {
      setNewChoice('');
      return;
    }
    setChoices((prev) => [...prev, { value: trimmed, retired: false }]);
    setNewChoice('');
  }

  async function save() {
    const firstEntity = appliesTo[0];
    if (!firstEntity) return;
    setBusy(true);
    setError(null);
    try {
      const nextChoices =
        def.kind === 'choice'
          ? [
              ...choices,
              ...(newChoice.trim() && !choices.some((c) => c.value === newChoice.trim())
                ? [{ value: newChoice.trim(), retired: false }]
                : []),
            ]
          : undefined;
      await run('custom_field.update', {
        field_id: def.id,
        label: label.trim(),
        applies_to: [firstEntity, ...appliesTo.slice(1)],
        required,
        vendor_visible: vendorVisible,
        ...(def.kind === 'choice' ? { choices: nextChoices } : {}),
      });
      onSaved();
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setBusy(false);
    }
  }

  return (
    <Dialog isOpen onOpenChange={(o) => !o && !busy && onClose()} width={520} purpose="form">
      <DialogHeader title={`Edit ${def.label}`} subtitle={`Key: ${def.key} · ${FIELD_KIND_LABEL[def.kind]}`} onOpenChange={(o) => !o && !busy && onClose()} />
      <VStack gap={4} padding={4}>
        <TextInput label="Label" value={label} onChange={setLabel} isRequired isDisabled={busy} />
        <Switch
          label="Visible to vendors"
          value={vendorVisible}
          isDisabled={busy}
          changeAction={setVendorVisible}
          description="When this field applies to bills, vendors see its label and value on their invoices. Off by default."
        />
        <VStack gap={2}>
          <Text weight="semibold">Applies to</Text>
          <HStack gap={4} wrap="wrap">
            {ENTITIES.map((entity) => (
              <CheckboxInput
                key={entity}
                label={ENTITY_LABEL[entity]}
                value={appliesTo.includes(entity)}
                onChange={(checked) => toggleApplies(entity, checked)}
                isDisabled={busy}
              />
            ))}
          </HStack>
        </VStack>
        {appliesTo.length > 0 && (
          <VStack gap={2}>
            <Text weight="semibold">Required when a person saves</Text>
            <HStack gap={4} wrap="wrap">
              {appliesTo.map((entity) => (
                <CheckboxInput
                  key={entity}
                  label={`Required on ${ENTITY_LABEL[entity].toLowerCase()}`}
                  value={required[entity]}
                  onChange={(checked) => setRequired((prev) => ({ ...prev, [entity]: checked }))}
                  isDisabled={busy}
                />
              ))}
            </HStack>
          </VStack>
        )}
        {def.kind === 'choice' && (
          <VStack gap={2}>
            <Text weight="semibold">Choice options</Text>
            <Text type="supporting">Existing options can be retired or restored, never renamed or deleted.</Text>
            {choices.map((opt) => (
              <HStack key={opt.value} gap={2} hAlign="between" vAlign="center">
                <Text>{opt.value}</Text>
                <HStack gap={2} vAlign="center">
                  {opt.retired && <Badge label="Retired" variant="neutral" />}
                  <Button
                    label={opt.retired ? 'Restore' : 'Retire'}
                    variant="ghost"
                    size="sm"
                    isDisabled={busy}
                    onClick={() =>
                      setChoices((prev) =>
                        prev.map((c) => (c.value === opt.value ? { ...c, retired: !c.retired } : c)),
                      )
                    }
                  />
                </HStack>
              </HStack>
            ))}
            <HStack gap={2} vAlign="end" wrap="wrap">
              <div style={{ flex: '1 1 180px' }}>
                <TextInput
                  label="Add choice option"
                  value={newChoice}
                  onChange={setNewChoice}
                  isDisabled={busy}
                />
              </div>
              <Button label="Add" variant="secondary" size="sm" isDisabled={busy || !newChoice.trim()} onClick={addChoice} />
            </HStack>
          </VStack>
        )}
        {error && <Banner status="error" title="Couldn't update field" description={error} />}
        <HStack gap={2} hAlign="end">
          <Button label="Cancel" variant="ghost" isDisabled={busy} onClick={onClose} />
          <Button
            label={busy ? 'Saving…' : 'Save changes'}
            variant="primary"
            isDisabled={busy || !label.trim() || appliesTo.length === 0}
            clickAction={save}
          />
        </HStack>
      </VStack>
    </Dialog>
  );
}
