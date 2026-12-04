export interface SitePeriod {
  start: string;
  end: string;
  po_ids: string[];
  bill_ids: string[];
  missing: boolean;
  extra: boolean;
  amount_differs: string[];
}

export function findings(p: SitePeriod) {
  return [
    p.missing && 'Missing invoice',
    p.extra && 'Extra invoice',
    p.amount_differs.length > 0 && 'Amount differs',
  ]
    .filter(Boolean)
    .join(' · ');
}
