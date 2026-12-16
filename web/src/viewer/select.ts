// Reusable text-selection helpers over a PDF page's words, plus client-side
// mirror of payvy_domain::vendor_markers::validate_marker for quick feedback.
// The server always enforces the canonical validation and grounding rules.
import type { Rect } from './match';
import type { Run } from './runs';

export interface WordBox {
  str: string;
  box: Rect;
}

/** Two boxes share a visual line when their vertical middles are within half a line height. */
const sameLine = (a: Rect, b: Rect) =>
  Math.abs(a.y + a.h / 2 - (b.y + b.h / 2)) < Math.min(a.h, b.h) / 2;

/**
 * Turns every merged word of `runs` into display orientation and orders them
 * in visual reading order (top-to-bottom by line, left-to-right within a line).
 */
export function orderedWords(runs: Run[], turn: (r: Rect) => Rect): WordBox[] {
  const all: WordBox[] = [];
  for (const r of runs) {
    for (const w of r.words) {
      all.push({ str: w.str, box: turn(w) });
    }
  }
  const lines: WordBox[][] = [];
  for (const w of all) {
    const line = lines.find((l) => sameLine(l[0]!.box, w.box));
    if (line) line.push(w);
    else lines.push([w]);
  }
  lines.sort((a, b) => a[0]!.box.y - b[0]!.box.y);
  const out: WordBox[] = [];
  for (const line of lines) {
    line.sort((a, b) => a.box.x - b.box.x);
    out.push(...line);
  }
  return out;
}

/** True when two rectangles overlap (inclusive, with a small 1-unit margin). */
function intersects(a: Rect, b: Rect): boolean {
  const pad = 1;
  return (
    a.x <= b.x + b.w + pad &&
    a.x + a.w >= b.x - pad &&
    a.y <= b.y + b.h + pad &&
    a.y + a.h >= b.y - pad
  );
}

/** Words intersecting `rect`, in reading order. */
export function wordsInRect(words: WordBox[], rect: Rect): WordBox[] {
  return words.filter((w) => intersects(w.box, rect));
}

/** Joins selected words into a clean quote string. */
export function joinSelectedWords(words: WordBox[]): string {
  return words.map((w) => w.str).join(' ').trim();
}

const MAX_QUOTE_CHARS = 200;
const MIN_KEY_NON_SPACE = 4;

const MONTHS = new Set([
  'jan', 'january', 'feb', 'february', 'mar', 'march', 'apr', 'april', 'may',
  'jun', 'june', 'jul', 'july', 'aug', 'august', 'sep', 'sept', 'september',
  'oct', 'october', 'nov', 'november', 'dec', 'december',
]);

const AMOUNT_WORDS = new Set([
  'usd', 'eur', 'gbp', 'cad', 'aud', 'jpy', 'chf', 'mxn', 'nzd', 'sgd', 'hkd',
  'sek', 'nok', 'dkk', 'pln', 'czk', 'inr', 'brl', 'krw', 'cny', 'zar', 'cr',
  'dr', 'dollars', 'cents',
]);

const GENERIC_PHRASES = new Set([
  'invoice', 'invoices', 'invoice number', 'invoice no', 'invoice num', 'invoice date',
  'invoice total', 'invoice amount', 'invoice summary', 'invoice details', 'tax invoice',
  'bill', 'bill to', 'billed to', 'billing', 'billing address', 'billing date', 'billing period',
  'ship to', 'sold to', 'remit to', 'remittance', 'pay to', 'payable to',
  'make checks payable to', 'send payment to',
  'total', 'subtotal', 'sub total', 'grand total', 'total due', 'total amount',
  'total amount due', 'amount', 'amount due', 'amount enclosed', 'balance', 'balance due',
  'previous balance', 'current balance', 'new balance', 'current charges', 'total charges',
  'net amount', 'net total', 'tax', 'sales tax', 'tax total', 'tax rate', 'vat', 'gst',
  'discount', 'credit', 'credit memo', 'credits', 'payment', 'payments',
  'payments received', 'payment terms', 'payment due', 'payment stub',
  'due date', 'date', 'dates', 'service date', 'service dates', 'service period',
  'service address', 'service location', 'date of service', 'terms',
  'due on receipt', 'due upon receipt', 'page', 'continued', 'continued on next page',
  'description', 'quantity', 'qty', 'unit', 'units', 'unit price', 'rate', 'price',
  'item', 'item code', 'line total', 'extended', 'notes', 'memo', 'comments',
  'reference', 'ref', 'account', 'account number', 'account no',
  'customer', 'customer id', 'customer number', 'customer name',
  'po', 'po number', 'p o', 'p o number', 'purchase order', 'purchase order number',
  'order number', 'order date', 'job', 'job number', 'project',
  'statement', 'account statement', 'receipt', 'quote', 'estimate', 'summary',
  'thank you', 'thank you for your business', 'please pay', 'please remit',
  'copy', 'original', 'duplicate', 'paid', 'unpaid', 'past due', 'overdue', 'void',
  'confidential', 'phone', 'fax', 'email', 'website', 'address', 'attn',
]);

const SUFFIXES = new Set([
  'inc', 'incorporated', 'llc', 'ltd', 'limited', 'co', 'corp', 'corporation',
  'company', 'lp', 'llp', 'pllc', 'pc',
]);

function normalizeText(s: string): string {
  return s.trim().replace(/\s+/g, ' ').toLowerCase();
}

function alnumWords(s: string): string[] {
  return s
    .toLowerCase()
    .split(/[^a-z0-9\p{L}\p{N}]+/u)
    .filter(Boolean);
}

function nameKey(s: string): string {
  const words = s
    .toLowerCase()
    .replace(/&/g, ' and ')
    .split(/[^a-z0-9\p{L}\p{N}]+/u)
    .filter(Boolean);
  if (words[0] === 'the') words.shift();
  while (words.length > 1 && SUFFIXES.has(words[words.length - 1]!)) words.pop();
  return words.join(' ');
}

function isOrdinalDay(w: string): boolean {
  const m = /^(\d{1,2})(st|nd|rd|th)$/.exec(w);
  if (!m) return false;
  const d = Number(m[1]);
  return d >= 1 && d <= 31;
}

/**
 * Mirrors `payvy_domain::vendor_markers::validate_marker`.
 * Returns a human-readable refusal message, or `null` if the quote is valid.
 */
export function validateMarkerQuote(quote: string, companyName: string): string | null {
  const trimmed = quote.trim();
  if (!trimmed) return "Marker quote can't be empty.";
  if ([...trimmed].length > MAX_QUOTE_CHARS) {
    return `Marker quote is at most ${MAX_QUOTE_CHARS} characters.`;
  }
  const key = normalizeText(trimmed);
  const nonSpace = [...key].filter((c) => !/\s/.test(c)).length;
  if (nonSpace < MIN_KEY_NON_SPACE) {
    return `Select at least ${MIN_KEY_NON_SPACE} characters that identify the vendor.`;
  }
  if (!/\p{L}/u.test(key)) {
    return "A marker can't be only digits, dates or amounts — select text that identifies the vendor.";
  }
  const words = alnumWords(key);
  let sawMonth = false;
  let allDate = words.length > 0;
  for (const w of words) {
    if (MONTHS.has(w)) sawMonth = true;
    else if (w === 'of' || /^\d+$/.test(w) || isOrdinalDay(w)) continue;
    else {
      allDate = false;
      break;
    }
  }
  if (allDate && sawMonth) {
    return "A marker can't be a date — select text that identifies the vendor.";
  }
  let sawDigit = false;
  let allAmount = words.length > 0;
  for (const w of words) {
    if (/^\d+$/.test(w)) sawDigit = true;
    else if (AMOUNT_WORDS.has(w)) continue;
    else {
      allAmount = false;
      break;
    }
  }
  if (allAmount && sawDigit) {
    return "A marker can't be an amount — select text that identifies the vendor.";
  }
  const joined = words.join(' ');
  const isPageNum =
    words[0] === 'page' &&
    ((words.length === 2 && /^\d+$/.test(words[1]!)) ||
      (words.length === 4 && /^\d+$/.test(words[1]!) && words[2] === 'of' && /^\d+$/.test(words[3]!)));
  const isNetTerms =
    words[0] === 'net' &&
    ((words.length === 2 && /^\d+$/.test(words[1]!)) ||
      (words.length === 3 && /^\d+$/.test(words[1]!) && (words[2] === 'day' || words[2] === 'days')));
  if (words.length === 0 || GENERIC_PHRASES.has(joined) || isPageNum || isNetTerms) {
    return `“${trimmed}” is too generic — select text specific to this vendor.`;
  }
  const orgKey = normalizeText(companyName);
  const orgNameKey = nameKey(companyName);
  if (orgKey && (key === orgKey || (orgNameKey && nameKey(trimmed) === orgNameKey))) {
    return `That matches your own company name (${companyName}) and can't identify a vendor.`;
  }
  if (orgNameKey) {
    for (const prefix of ['bill to', 'billed to', 'ship to', 'sold to']) {
      if (key.startsWith(prefix)) {
        const rest = key.slice(prefix.length).replace(/^[^a-z0-9\p{L}\p{N}]+/u, '');
        if (rest && nameKey(rest) === orgNameKey) {
          return `That matches your own company name (${companyName}) and can't identify a vendor.`;
        }
      }
    }
  }
  return null;
}
