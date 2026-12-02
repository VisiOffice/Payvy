// "Email a remittance to {vendor}": the choice a person gets wherever
// they pay or record a payment. Shown only when an email would actually
// go (the company switch or the vendor's "always", an address set, and
// not the vendor's "never"). Ticked by default; unticking is recorded
// on the payment and honoured whenever it settles.
import { useEffect, useState } from 'react';
import { CheckboxInput } from '@astryxdesign/core/CheckboxInput';
import { run } from '../api/client';

interface VendorRemit {
  name: string;
  remittance_email: string | null;
  remittance_mode: 'follow' | 'always' | 'never';
}

/** Would a remittance go to this vendor right now? Null while loading. */
export function useWouldSend(vendorId: string | undefined): boolean | null {
  const [would, setWould] = useState<boolean | null>(null);
  useEffect(() => {
    if (!vendorId) return;
    let active = true;
    Promise.all([
      run<{ settings: { enabled: boolean } }>('remittance.settings', {}),
      run<{ vendor: VendorRemit }>('vendor.get', { vendor_id: vendorId }),
    ])
      .then(([s, v]) => {
        if (!active) return;
        const mode = v.result.vendor.remittance_mode;
        setWould(
          mode !== 'never'
            && !!v.result.vendor.remittance_email
            && (mode === 'always' || s.result.settings.enabled),
        );
      })
      .catch(() => { if (active) setWould(false); });
    return () => { active = false; };
  }, [vendorId]);
  return would;
}

/** Would a remittance go to any of these vendors? For bulk dialogs. */
export function useWouldSendAny(vendorIds: string[]): boolean {
  const [would, setWould] = useState(false);
  const key = [...new Set(vendorIds)].sort().join(',');
  useEffect(() => {
    if (!key) return;
    let active = true;
    (async () => {
      try {
        const s = await run<{ settings: { enabled: boolean } }>('remittance.settings', {});
        for (const id of key.split(',')) {
          const v = await run<{ vendor: VendorRemit }>('vendor.get', { vendor_id: id });
          const mode = v.result.vendor.remittance_mode;
          if (mode !== 'never' && !!v.result.vendor.remittance_email && (mode === 'always' || s.result.settings.enabled)) {
            if (active) setWould(true);
            return;
          }
        }
        if (active) setWould(false);
      } catch { if (active) setWould(false); }
    })();
    return () => { active = false; };
  }, [key]);
  return would;
}

/** The bulk-dialog form of the choice: one toggle for the selection. */
export function RemittanceToggle({ vendorIds, value, onChange }: {
  vendorIds: string[];
  value: boolean;
  onChange: (v: boolean) => void;
}) {
  const would = useWouldSendAny(vendorIds);
  if (!would) return null;
  return <CheckboxInput label="Email a remittance to the vendor" value={value} onChange={onChange} />;
}

export function RemittanceChoice({ vendorId, vendorName, value, onChange }: {
  vendorId: string;
  vendorName?: string;
  value: boolean;
  onChange: (v: boolean) => void;
}) {
  const would = useWouldSend(vendorId);
  if (!would) return null;
  return (
    <CheckboxInput
      label={vendorName ? `Email a remittance to ${vendorName}` : 'Email a remittance to the vendor'}
      value={value}
      onChange={onChange}
    />
  );
}
