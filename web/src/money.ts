const usd = new Intl.NumberFormat('en-US', { style: 'currency', currency: 'USD' });

/** Payvy keeps money as integer cents. */
export function money(cents: number): string {
  return usd.format(cents / 100);
}

const formatters = new Map<string, Intl.NumberFormat>();
/** Minor units in their own currency (JPY has no decimals, KWD has 3). */
export function moneyIn(minor: number, currency: string | null | undefined): string {
  const code = (currency ?? 'USD').toUpperCase();
  if (code === 'USD') return money(minor);
  let f = formatters.get(code);
  if (!f) {
    f = new Intl.NumberFormat('en-US', { style: 'currency', currency: code });
    formatters.set(code, f);
  }
  const digits = f.resolvedOptions().maximumFractionDigits ?? 2;
  return f.format(minor / 10 ** digits);
}

export function date(iso: string | null | undefined): string {
  if (!iso) return '';
  // Dates without a time are calendar dates: don't shift them by time zone.
  const d = iso.length === 10 ? new Date(`${iso}T00:00:00`) : new Date(iso);
  return d.toLocaleDateString('en-US', { month: 'short', day: 'numeric', year: 'numeric' });
}

/** How a due date reads against today: null when there's nothing to say. */
export function dueLabel(iso: string | null | undefined, today: string): { text: string; tone: 'bad' | 'soon' | null } | null {
  if (!iso) return null;
  // Both operands are calendar dates. ISO dates parse at a common midnight.
  const days = (Date.parse(iso.slice(0, 10)) - Date.parse(today)) / 86_400_000;
  if (days < 0) return { text: `Overdue by ${-days}d`, tone: 'bad' };
  if (days === 0) return { text: 'Due today', tone: 'bad' };
  if (days === 1) return { text: 'Due tomorrow', tone: 'soon' };
  if (days <= 7) return { text: `Due in ${days}d`, tone: 'soon' };
  return null;
}

/** "1,234.56" or "$1234.5" → cents; null if it isn't an amount. */
export function cents(dollars: string): number | null {
  const m = /^\$?\s*(\d{1,3}(?:,\d{3})*|\d+)(?:\.(\d{1,2}))?$/.exec(dollars.trim());
  if (!m) return null;
  const whole = Number(m[1]!.replaceAll(',', ''));
  const frac = Number((m[2] ?? '0').padEnd(2, '0'));
  return whole * 100 + frac;
}

/** Cents as an editable amount: 123456 → "1234.56". */
export const dollars = (c: number) => (c / 100).toFixed(2);
