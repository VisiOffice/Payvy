import { useEffect, useState, type ComponentProps } from 'react';
import { Badge } from '@astryxdesign/core/Badge';
import { Banner } from '@astryxdesign/core/Banner';
import { Button } from '@astryxdesign/core/Button';
import { Card } from '@astryxdesign/core/Card';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Heading } from '@astryxdesign/core/Heading';
import { HStack } from '@astryxdesign/core/HStack';
import { MetadataList, MetadataListItem } from '@astryxdesign/core/MetadataList';
import { Popover } from '@astryxdesign/core/Popover';
import { Selector } from '@astryxdesign/core/Selector';
import { Text } from '@astryxdesign/core/Text';
import { TextInput } from '@astryxdesign/core/TextInput';
import { Token } from '@astryxdesign/core/Token';
import { VStack } from '@astryxdesign/core/VStack';
import { date } from '../money';

export type EntityKind = 'bill' | 'purchase_order' | 'vendor';
export type FieldKind = 'text' | 'number' | 'date' | 'boolean' | 'choice';

export interface ChoiceOption {
  value: string;
  retired: boolean;
}

export interface RequiredByEntity {
  bill: boolean;
  purchase_order: boolean;
  vendor: boolean;
}

export interface CustomFieldDef {
  id: string;
  key: string;
  label: string;
  applies_to: EntityKind[];
  kind: FieldKind;
  choices: ChoiceOption[];
  required: RequiredByEntity;
  position: number;
  vendor_visible: boolean;
  retired_at: string | null;
}

export interface ProjectedCustomField {
  key: string;
  label: string;
  kind: FieldKind;
  value: unknown;
  retired: boolean;
  required: boolean;
  missing: boolean;
  unrecognised: boolean;
}

export const MAX_CUSTOM_FILTER_SLOTS = 3;

export const FIELD_KIND_LABEL: Record<FieldKind, string> = {
  text: 'Text',
  number: 'Number',
  date: 'Date',
  boolean: 'Yes / No',
  choice: 'Choice',
};

export const ENTITY_LABEL: Record<EntityKind, string> = {
  bill: 'Bills',
  purchase_order: 'Purchase orders',
  vendor: 'Vendors',
};

type ISODate = NonNullable<ComponentProps<typeof DateInput>['value']>;
const toIso = (s: string): ISODate | undefined => (/^\d{4}-\d{2}-\d{2}$/.test(s) ? (s as ISODate) : undefined);

/** Formats a stored custom field value for read-only display. */
export function formatCustomValue(kind: FieldKind, value: unknown): string {
  if (value === null || value === undefined || value === '') return '—';
  if (kind === 'boolean') {
    if (value === true || value === 'true') return 'Yes';
    if (value === false || value === 'false') return 'No';
  }
  if (kind === 'date' && typeof value === 'string' && /^\d{4}-\d{2}-\d{2}$/.test(value)) {
    return date(value);
  }
  if (typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') {
    return String(value);
  }
  return JSON.stringify(value);
}

/** Converts a stored value into a form string ('' = unset, 'true'/'false' for boolean). */
export function toDraftString(value: unknown): string {
  if (value === null || value === undefined) return '';
  if (typeof value === 'boolean') return value ? 'true' : 'false';
  if (typeof value === 'string' || typeof value === 'number') return String(value);
  return '';
}

/** Converts form draft strings into the JSON payload expected by custom field writes. */
export function draftsToPayload(
  defs: CustomFieldDef[],
  drafts: Record<string, string>,
  includeNulls: boolean,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const def of defs) {
    if (def.retired_at) continue;
    const raw = (drafts[def.key] ?? '').trim();
    if (!raw) {
      if (includeNulls) out[def.key] = null;
      continue;
    }
    if (def.kind === 'boolean') {
      if (raw === 'true') out[def.key] = true;
      else if (raw === 'false') out[def.key] = false;
      else if (includeNulls) out[def.key] = null;
    } else {
      out[def.key] = raw;
    }
  }
  return out;
}

/** Renders inputs for a list of live custom field definitions (used on create/edit forms). */
export function CustomValuesEditor({
  defs,
  entity,
  values,
  onChange,
  disabled = false,
}: {
  defs: CustomFieldDef[];
  entity: EntityKind;
  values: Record<string, string>;
  onChange: (next: Record<string, string>) => void;
  disabled?: boolean;
}) {
  const live = defs.filter((d) => !d.retired_at && d.applies_to.includes(entity));
  if (live.length === 0) return null;

  const set = (key: string, val: string) => onChange({ ...values, [key]: val });

  return (
    <VStack gap={3}>
      {live.map((def) => {
        const val = values[def.key] ?? '';
        const req = Boolean(def.required?.[entity]);
        if (def.kind === 'boolean') {
          return (
            <Selector
              key={def.key}
              label={def.label}
              isRequired={req}
              isDisabled={disabled}
              value={val}
              onChange={(v) => set(def.key, v)}
              options={[
                { value: '', label: 'Not set' },
                { value: 'true', label: 'Yes' },
                { value: 'false', label: 'No' },
              ]}
            />
          );
        }
        if (def.kind === 'choice') {
          const liveChoices = def.choices.filter((c) => !c.retired);
          const hasCurrent = val && liveChoices.some((c) => c.value === val);
          const options = [
            { value: '', label: 'Not set' },
            ...(val && !hasCurrent ? [{ value: val, label: `${val} (retired)` }] : []),
            ...liveChoices.map((c) => ({ value: c.value, label: c.value })),
          ];
          return (
            <Selector
              key={def.key}
              label={def.label}
              isRequired={req}
              isDisabled={disabled}
              value={val}
              onChange={(v) => set(def.key, v)}
              options={options}
            />
          );
        }
        if (def.kind === 'date') {
          return (
            <DateInput
              key={def.key}
              label={def.label}
              isRequired={req}
              isDisabled={disabled}
              format="date"
              value={toIso(val)}
              onChange={(v) => set(def.key, v ?? '')}
            />
          );
        }
        return (
          <TextInput
            key={def.key}
            label={def.label}
            isRequired={req}
            isDisabled={disabled}
            value={val}
            onChange={(v) => set(def.key, v)}
            placeholder={def.kind === 'number' ? 'e.g. 4100 or 12.5' : undefined}
          />
        );
      })}
    </VStack>
  );
}

/**
 * "Details" group for Bill, PO and Vendor pages: shows fields that apply in
 * definition order, flags missing required fields and unrecognised sender
 * values, shows retired values read-only, and supports in-place editing.
 */
export function CustomDetailsCard({
  entity,
  fields,
  defs,
  canEdit,
  onSave,
  title = 'Details',
  headingLevel = 2,
}: {
  entity: EntityKind;
  fields: ProjectedCustomField[];
  defs: CustomFieldDef[];
  canEdit: boolean;
  onSave?: (custom: Record<string, unknown>) => Promise<void>;
  title?: string;
  headingLevel?: 2 | 3;
}) {
  const [editing, setEditing] = useState(false);
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const liveDefs = defs.filter((d) => !d.retired_at && d.applies_to.includes(entity));
  const retiredWithValues = fields.filter((f) => f.retired && f.value !== null && f.value !== undefined);

  useEffect(() => {
    setEditing(false);
    setError(null);
  }, [fields]);

  if (fields.length === 0 && liveDefs.length === 0) return null;

  function startEditing() {
    const initial: Record<string, string> = {};
    for (const def of liveDefs) {
      const f = fields.find((x) => x.key === def.key);
      initial[def.key] = f && !f.unrecognised ? toDraftString(f.value) : '';
    }
    setDrafts(initial);
    setError(null);
    setEditing(true);
  }

  async function save() {
    if (!onSave) return;
    setBusy(true);
    setError(null);
    try {
      const payload = draftsToPayload(liveDefs, drafts, true);
      await onSave(payload);
      setEditing(false);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  }

  return (
    <VStack gap={3}>
      <HStack gap={2} hAlign="between" vAlign="center" wrap="wrap">
        <Heading level={headingLevel}>{title}</Heading>
        {canEdit && onSave && liveDefs.length > 0 && !editing && (
          <Button label="Edit details" variant="secondary" size="sm" onClick={startEditing} />
        )}
      </HStack>
      <Card>
        <VStack gap={3}>
          {editing ? (
            <>
              <CustomValuesEditor
                defs={liveDefs}
                entity={entity}
                values={drafts}
                onChange={setDrafts}
                disabled={busy}
              />
              {retiredWithValues.length > 0 && (
                <MetadataList>
                  {retiredWithValues.map((f) => (
                    <MetadataListItem key={f.key} label={f.label}>
                      <HStack gap={2} vAlign="center" wrap="wrap">
                        <Text>{formatCustomValue(f.kind, f.value)}</Text>
                        <Badge label="Retired" variant="neutral" />
                      </HStack>
                    </MetadataListItem>
                  ))}
                </MetadataList>
              )}
              {error && <Banner status="error" title="Couldn't save details" description={error} />}
              <HStack gap={2} wrap="wrap">
                <Button label={busy ? 'Saving…' : 'Save details'} variant="primary" size="sm" isDisabled={busy} onClick={() => void save()} />
                <Button label="Cancel" variant="ghost" size="sm" isDisabled={busy} onClick={() => { setEditing(false); setError(null); }} />
              </HStack>
            </>
          ) : (
            <MetadataList>
              {fields.map((f) => (
                <MetadataListItem key={f.key} label={f.label}>
                  <HStack gap={2} vAlign="center" wrap="wrap">
                    {f.missing ? (
                      <Badge label={`Missing: ${f.label}`} variant="warning" />
                    ) : (
                      <Text>{formatCustomValue(f.kind, f.value)}</Text>
                    )}
                    {f.unrecognised && <Badge label="Unrecognised value" variant="warning" />}
                    {f.retired && <Badge label="Retired" variant="neutral" />}
                  </HStack>
                </MetadataListItem>
              ))}
            </MetadataList>
          )}
        </VStack>
      </Card>
    </VStack>
  );
}

/** Single custom field filter popover content (used by Bill, PO, and Vendor lists). */
export function CustomFieldFilterForm({
  def,
  selected,
  onApply,
  onClose,
}: {
  def: CustomFieldDef;
  selected: string[];
  onApply: (values: string[]) => void;
  onClose: () => void;
}) {
  const [choices, setChoices] = useState<string[]>(selected);
  const [single, setSingle] = useState<string>(selected[0] ?? '');

  return (
    <form
      className="payvy-bill-filter-form"
      onSubmit={(e) => {
        e.preventDefault();
        if (def.kind === 'choice') {
          onApply(choices);
        } else {
          const trimmed = single.trim();
          onApply(trimmed ? [trimmed] : []);
        }
        onClose();
      }}
    >
      {def.kind === 'choice' ? (
        <VStack gap={2}>
          <Text weight="semibold">{def.label}</Text>
          {def.choices.map((opt) => (
            <CheckboxInput
              key={opt.value}
              label={opt.retired ? `${opt.value} (retired)` : opt.value}
              value={choices.includes(opt.value)}
              onChange={(checked) =>
                setChoices((cur) => (checked ? [...cur, opt.value] : cur.filter((v) => v !== opt.value)))
              }
            />
          ))}
        </VStack>
      ) : def.kind === 'boolean' ? (
        <Selector
          label={def.label}
          value={single}
          onChange={setSingle}
          options={[
            { value: '', label: 'Any' },
            { value: 'true', label: 'Yes' },
            { value: 'false', label: 'No' },
          ]}
        />
      ) : def.kind === 'date' ? (
        <DateInput
          label={def.label}
          format="date"
          value={toIso(single)}
          onChange={(v) => setSingle(v ?? '')}
        />
      ) : (
        <TextInput
          label={def.label}
          value={single}
          onChange={setSingle}
          placeholder={def.kind === 'number' ? 'Exact number' : 'Exact value'}
        />
      )}
      <HStack gap={2}>
        <Button label="Apply filters" type="submit" variant="primary" size="sm" />
        {selected.length > 0 && (
          <Button
            label="Clear"
            variant="ghost"
            size="sm"
            onClick={() => {
              onApply([]);
              onClose();
            }}
          />
        )}
      </HStack>
    </form>
  );
}

/** Reusable search + custom field filter buttons and Token chips for PO and Vendor lists. */
export function CustomFilterBar({
  defs,
  q,
  onQChange,
  searchPlaceholder,
  active,
  onChange,
}: {
  defs: CustomFieldDef[];
  q: string;
  onQChange: (next: string) => void;
  searchPlaceholder: string;
  active: Record<string, string[]>;
  onChange: (next: Record<string, string[]>) => void;
}) {
  const [openKey, setOpenKey] = useState<string | null>(null);
  const activeKeys = Object.keys(active).filter((k) => (active[k]?.length ?? 0) > 0);
  const atLimit = activeKeys.length >= MAX_CUSTOM_FILTER_SLOTS;

  const chips: { key: string; label: string; remove: () => void }[] = [];
  if (q.trim()) {
    chips.push({ key: '__q', label: q.trim(), remove: () => onQChange('') });
  }
  for (const key of activeKeys) {
    const def = defs.find((d) => d.key === key);
    const label = def?.label ?? key;
    const vals = active[key] ?? [];
    for (const v of vals) {
      const display = def?.kind === 'boolean' ? (v === 'true' ? 'Yes' : 'No') : v;
      chips.push({
        key: `${key}:${v}`,
        label: `${label}: ${display}`,
        remove: () => {
          const rest = vals.filter((x) => x !== v);
          const next = { ...active };
          if (rest.length === 0) delete next[key];
          else next[key] = rest;
          onChange(next);
        },
      });
    }
  }

  return (
    <VStack gap={2}>
      <HStack gap={2} vAlign="center" wrap="wrap">
        <div style={{ flex: '1 1 220px', minWidth: 180, maxWidth: 360 }}>
          <TextInput
            label={searchPlaceholder}
            isLabelHidden
            type="search"
            placeholder={searchPlaceholder}
            value={q}
            onChange={onQChange}
            width="100%"
          />
        </div>
        {defs.map((def) => {
          const selected = active[def.key] ?? [];
          const isSelected = selected.length > 0;
          const disabled = !isSelected && atLimit;
          return (
            <Popover
              key={def.key}
              isOpen={openKey === def.key}
              onOpenChange={(v) => setOpenKey(v ? def.key : null)}
              presentation="adaptive"
              content={
                openKey === def.key && (
                  <CustomFieldFilterForm
                    def={def}
                    selected={selected}
                    onApply={(vals) => {
                      const next = { ...active };
                      if (vals.length === 0) delete next[def.key];
                      else next[def.key] = vals;
                      onChange(next);
                    }}
                    onClose={() => setOpenKey(null)}
                  />
                )
              }
            >
              <Button
                label={isSelected ? `${def.label} (${selected.length})` : def.label}
                variant="secondary"
                size="sm"
                isDisabled={disabled}
              />
            </Popover>
          );
        })}
      </HStack>
      {atLimit && (
        <Text type="supporting">
          Up to {MAX_CUSTOM_FILTER_SLOTS} custom field filters can be combined at once. Remove one to pick another.
        </Text>
      )}
      {chips.length > 0 && (
        <div className="payvy-bill-chips">
          {chips.map((c) => (
            <Token key={c.key} size="sm" label={c.label} onRemove={c.remove} />
          ))}
          <Button
            size="sm"
            label="Clear filters"
            variant="ghost"
            onClick={() => {
              onQChange('');
              onChange({});
            }}
          />
        </div>
      )}
    </VStack>
  );
}

/** Converts active filter map `{ key: string[] }` into the command payload `{ key: val | vals }`. */
export function buildCustomFilterPayload(
  active: Record<string, string[]>,
): Record<string, string | string[]> | undefined {
  const out: Record<string, string | string[]> = {};
  for (const [k, vals] of Object.entries(active)) {
    const first = vals[0];
    if (vals.length === 1 && first !== undefined) out[k] = first;
    else if (vals.length > 1) out[k] = vals;
  }
  return Object.keys(out).length > 0 ? out : undefined;
}
