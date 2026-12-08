import { Banner } from '@astryxdesign/core/Banner';
import { Link } from '@astryxdesign/core/Link';
import { VStack } from '@astryxdesign/core/VStack';
import { money } from '../money';
import { useCan } from '../permissions';

export interface CreditWarning {
  kind: string;
  amount_cents: number;
  credit_numbers: string[];
}

export function ReleaseWarnings({ warnings, bills, onLeave }: {
  warnings?: CreditWarning[];
  bills: { id: string; invoice_number: string }[];
  onLeave: () => void;
}) {
  const can = useCan();
  return <>{warnings?.filter(w => w.kind === 'unapplied_vendor_credit').map(w =>
    <Banner key={w.credit_numbers.join(' ')} status="warning" title={`This vendor has ${money(w.amount_cents)} in unused credit`}
      description={w.credit_numbers.join(', ')}
      endContent={can('credit.apply') && <VStack gap={1}>{bills.map(b =>
        <Link key={b.id} href={`/bills/${b.id}?applyCredit=1`} onClick={onLeave}>
          {bills.length === 1 ? 'Apply credit' : `Apply credit to ${b.invoice_number}`}
        </Link>)}</VStack>} />)}</>;
}
