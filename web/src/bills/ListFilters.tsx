import { useState, type ComponentProps } from 'react';
import { Button } from '@astryxdesign/core/Button';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { DateInput } from '@astryxdesign/core/DateInput';
import { Popover } from '@astryxdesign/core/Popover';
import { Selector } from '@astryxdesign/core/Selector';
import { TextInput } from '@astryxdesign/core/TextInput';
import { Token } from '@astryxdesign/core/Token';
import { dollars, money } from '../money';
import {
  amount,
  clearFilters,
  dates,
  presetRange,
  statuses,
  type DateField,
  type Update,
  type View,
} from './view';

export type Vendor = { id: string; name: string };
type ISODate = ComponentProps<typeof DateInput>['value'];
type Group = 'Vendor' | 'Date' | 'Amount' | 'Status' | 'Filters';

function FilterForm({
  group,
  view,
  vendors,
  error,
  update,
  close,
}: {
  group: Group;
  view: View;
  vendors: Vendor[];
  error: string;
  update: Update;
  close: () => void;
}) {
  const [chosen, setChosen] = useState(view.vendors);
  const [field, setField] = useState<DateField>(view.dateField ?? 'invoice');
  const [from, setFrom] = useState(view.from ?? '');
  const [to, setTo] = useState(view.to ?? '');
  const [min, setMin] = useState(view.min === undefined ? '' : dollars(view.min));
  const [max, setMax] = useState(view.max === undefined ? '' : dollars(view.max));
  const [status, setStatus] = useState<string>(view.narrow ?? '');
  const [query, setQuery] = useState('');
  const show = (g: Group) => group === g || group === 'Filters';
  const low = amount(min),
    high = amount(max);
  const invalid =
    (min.trim() !== '' && low === undefined) ||
    (max.trim() !== '' && high === undefined) ||
    (low !== undefined && high !== undefined && low > high) ||
    !!(from && to && from > to);
  return (
    <form
      className="payvy-bill-filter-form"
      onSubmit={(e) => {
        e.preventDefault();
        if (invalid) return;
        update({
          ...(show('Vendor') && { vendor: chosen }),
          ...(show('Date') && { date: from || to ? field : null, from: from || null, to: to || null }),
          ...(show('Amount') && { min: min || null, max: max || null }),
          ...(show('Status') && { status: status || null }),
        });
        close();
      }}
    >
      {show('Vendor') && (
        <>
          <TextInput label="Find vendor" type="search" value={query} onChange={setQuery} />
          <div className="payvy-bill-vendors">
            {error ||
              vendors
                .filter((v) => v.name.toLowerCase().includes(query.toLowerCase()))
                .map((v) => (
                  <CheckboxInput
                    key={v.id}
                    label={v.name}
                    value={chosen.includes(v.id)}
                    onChange={(checked) =>
                      setChosen((current) =>
                        checked ? [...current, v.id] : current.filter((id) => id !== v.id),
                      )
                    }
                  />
                ))}
          </div>
        </>
      )}
      {show('Date') && (
        <>
          <Selector
            label="Date field"
            value={field}
            onChange={(v) => setField(v as DateField)}
            options={Object.entries(dates)
              .filter(([v]) => v !== 'paid' || view.paidDates)
              .map(([value, label]) => ({ value, label }))}
          />
          <div className="payvy-bill-chips">
            {['This month', 'Last month', 'Last 30 days', 'This year'].map((label) => (
              <Button
                key={label}
                label={label}
                size="sm"
                variant="secondary"
                onClick={() => {
                  const [a, b] = presetRange(label);
                  setFrom(a);
                  setTo(b);
                }}
              />
            ))}
          </div>
          <DateInput
            label="From date"
            format="date"
            value={(from as ISODate) || undefined}
            onChange={(v) => setFrom(v ?? '')}
          />
          <DateInput
            label="To date"
            format="date"
            value={(to as ISODate) || undefined}
            onChange={(v) => setTo(v ?? '')}
          />
        </>
      )}
      {show('Amount') && (
        <>
          <TextInput label="Minimum payable amount" value={min} onChange={setMin} placeholder="0.00" />
          <TextInput label="Maximum payable amount" value={max} onChange={setMax} placeholder="No maximum" />
        </>
      )}
      {view.fine && show('Status') && (
        <Selector
          label="Bill status"
          value={status}
          onChange={setStatus}
          options={[
            { value: '', label: 'All statuses' },
            ...view.allowedStatuses.map((s) => ({ value: s, label: statuses[s as keyof typeof statuses] })),
          ]}
        />
      )}
      {invalid && <span role="alert">Enter a valid range with the minimum first.</span>}
      <Button label="Apply filters" type="submit" variant="primary" size="sm" isDisabled={invalid} />
    </form>
  );
}

export function ListFilters({
  view,
  update,
  vendors,
  error,
}: {
  view: View;
  update: Update;
  vendors: Vendor[];
  error: string;
}) {
  const [open, setOpen] = useState<Group | null>(null);
  function control(group: Group) {
    return (
      <Popover
        key={group}
        isOpen={open === group}
        onOpenChange={(v) => setOpen(v ? group : null)}
        presentation="adaptive"
        content={
          open === group && (
            <FilterForm
              group={group}
              view={view}
              vendors={vendors}
              error={error}
              update={update}
              close={() => setOpen(null)}
            />
          )
        }
      >
        <Button label={group} variant="secondary" size="sm" />
      </Popover>
    );
  }
  return (
    <>
      <div className="payvy-bill-filter-buttons">
        {(['Vendor', 'Date', 'Amount', ...(view.fine ? ['Status'] : [])] as Group[]).map(control)}
      </div>
      <div className="payvy-bill-filter-mobile">{control('Filters')}</div>
    </>
  );
}

export function FilterChips({ view, update, vendors }: { view: View; update: Update; vendors: Vendor[] }) {
  const chips: { label: string; remove: () => void }[] = view.vendors.map((id) => ({
    label: vendors.find((v) => v.id === id)?.name ?? id,
    remove: () => update({ vendor: view.vendors.filter((v) => v !== id) }),
  }));
  if (view.q) chips.push({ label: view.q, remove: () => update({ q: null }) });
  if (view.narrow) chips.push({ label: statuses[view.narrow], remove: () => update({ status: null }) });
  if (view.from || view.to)
    chips.push({
      label: `${dates[view.dateField ?? 'invoice']} · ${view.from ?? 'Any date'} – ${view.to ?? 'Any date'}`,
      remove: () => update({ date: null, from: null, to: null }),
    });
  if (view.min !== undefined || view.max !== undefined)
    chips.push({
      label:
        view.max === undefined
          ? `At least ${money(view.min!)}`
          : view.min === undefined
            ? `Up to ${money(view.max)}`
            : `${money(view.min)} – ${money(view.max)}`,
      remove: () => update({ min: null, max: null }),
    });
  return (
    chips.length > 0 && (
      <div className="payvy-bill-chips">
        {chips.map((c, i) => (
          <Token key={i} size="sm" label={c.label} onRemove={c.remove} />
        ))}
        <Button size="sm" label="Clear filters" variant="ghost" onClick={() => update(clearFilters)} />
      </div>
    )
  );
}
