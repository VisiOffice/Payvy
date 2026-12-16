// The inbox two ways: a table to scan and sort what the reader found in each
// file, and a board grouped by what each file needs next.
import { lazy, Suspense, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import { Link } from '@astryxdesign/core/Link';
import { useNavigate } from 'react-router';
import { Allowed } from '../permissions';
import { useSession } from '../session';
import { date, dueLabel, money } from '../money';
import type { PageRuleOfferItem } from './PageRuleOffer';
import { CHECK } from './checks';
import type { Doc, SplitFrom } from './types';

/** What a document's latest reading found, as document.list reports it. */
export interface Glance {
  status: 'read' | 'failed';
  kind: string | null;
  vendor: {
    id: string | null;
    /** The vendor on file it matched, else the name printed on the document. */
    name: string | null;
    printed: string | null;
    match: { result: 'matched' | 'ambiguous' | 'new' | 'conflict'; confidence?: string } | null;
  };
  invoice_count: number;
  invoice_numbers: (string | null)[];
  total_cents: number | null;
  currency: string | null;
  invoice_date: string | null;
  due_date: string | null;
  failed_checks: string[];
  ready: boolean;
  review_required: boolean;
  read_at: string;
}

/** A row of document.list. */
export type Row = Doc & {
  split_from: SplitFrom | null;
  reading: Glance | null;
  version: number;
  cover: { document_id: string; page: number; rotation: number };
};

export type View = 'table' | 'board' | 'side';

/** What a person still has to do for a document in To review, in words. */
export function needs(d: Row): string[] {
  const r = d.reading;
  if (!r) return [];
  if (r.status === 'failed') return ["Couldn't be read"];
  const out: string[] = [];
  if (r.kind && r.kind !== 'invoice' && r.kind !== 'receipt') out.push(r.kind === 'statement' ? 'Looks like a statement' : `Looks like a ${r.kind.replace('_', ' ')}`);
  if (r.invoice_count > 1) out.push(`Split into ${r.invoice_count} bills`);
  if (r.vendor.match?.result === 'new') out.push('New vendor');
  if (r.vendor.match?.result === 'ambiguous') out.push('Choose the vendor');
  if (r.vendor.match?.result === 'conflict') out.push('Vendor conflict');
  for (const c of r.failed_checks) {
    if (c === 'one_invoice' || (c === 'vendor' && r.vendor.match?.result !== 'matched') || (c === 'is_invoice' && r.kind !== 'invoice')) continue;
    out.push(c === 'not_a_duplicate' ? 'Possible duplicate' : `Check: ${CHECK[c] ?? c}`);
  }
  if (r.review_required && !out.length) out.push('Review the lines');
  return out;
}

/** Where a document in To review sits on the board. */
export function lane(d: Row): 'reading' | 'needs' | 'ready' {
  if (!d.reading) return 'reading';
  return d.reading.ready && d.reading.invoice_count <= 1 ? 'ready' : 'needs';
}

/** "R251006156", or "R251000248 – R251006156" across several. */
function numbers(r: Glance): string {
  const n = r.invoice_numbers.filter((x): x is string => !!x);
  if (!n.length) return '';
  if (n.length === 1) return n[0]!;
  const sorted = [...n].sort();
  return `${sorted[0]} – ${sorted[sorted.length - 1]}`;
}

/**
 * The document's first page, small; an image document is its own cover.
 * Fetched with the client header like every signed-in call (an <img> can't
 * send one), and only once it scrolls into view.
 */
export function Cover({ doc }: { doc: Row }) {
  const [src, setSrc] = useState<string | null>(null);
  const [failed, setFailed] = useState(false);
  const box = useRef<HTMLSpanElement>(null);
  const pdf = doc.content_type === 'application/pdf';
  const url = `/api/documents/${doc.cover.document_id}/cover?page=${doc.cover.page}`;
  useEffect(() => {
    if (doc.page_count === 0 || !box.current) return;
    const abort = new AbortController();
    let made: string | null = null;
    const load = () => {
      fetch(url, { signal: abort.signal, credentials: 'same-origin', headers: { 'x-payvy-client': 'web' } })
        .then(r => (r.ok ? r.blob() : Promise.reject(new Error(String(r.status)))))
        .then(b => { made = URL.createObjectURL(b); setSrc(made); })
        .catch(() => { if (!abort.signal.aborted) setFailed(true); });
    };
    const seen = typeof IntersectionObserver === 'undefined' ? null : new IntersectionObserver(entries => {
      if (entries.some(e => e.isIntersecting)) { seen?.disconnect(); load(); }
    }, { rootMargin: '200px' });
    if (seen) seen.observe(box.current); else load();
    return () => { seen?.disconnect(); abort.abort(); if (made) URL.revokeObjectURL(made); };
  }, [url, doc.page_count]);
  const glyph = failed || doc.page_count === 0 || !src;
  return (
    <span ref={box} className={`payvy-cover payvy-cover-card${glyph ? ' payvy-cover-glyph' : ''}`} aria-hidden="true">
      {glyph ? (pdf ? 'PDF' : 'IMG') : (
        <img src={src} alt="" decoding="async"
          style={doc.cover.rotation ? { transform: `rotate(${doc.cover.rotation}deg)` } : undefined} />
      )}
    </span>
  );
}

function VendorCell({ r }: { r: Glance | null }) {
  if (!r) return <span className="payvy-muted">Reading…</span>;
  if (r.status === 'failed') return <span className="payvy-muted">Not read</span>;
  const m = r.vendor.match?.result;
  return (
    <span className="payvy-inbox-vendor">
      <strong>{r.vendor.name ?? 'Unknown vendor'}</strong>
      {m === 'new' && <span className="payvy-chip payvy-chip-warn">New</span>}
      {m === 'ambiguous' && <span className="payvy-chip payvy-chip-warn">Which one?</span>}
      {m === 'matched' && r.vendor.match?.confidence === 'low' && <span className="payvy-chip">Unsure</span>}
    </span>
  );
}

function Needs({ d }: { d: Row }) {
  if (d.status !== 'inbox') return null;
  if (!d.reading) return <span className="payvy-chip">Reading</span>;
  if (d.reading.kind === 'receipt') return <span className="payvy-chips"><span className="payvy-chip">Receipt</span></span>;
  const n = needs(d);
  if (!n.length) return <span className="payvy-chip payvy-chip-ok">Ready</span>;
  return <span className="payvy-chips">{n.map(t => <span key={t} className="payvy-chip payvy-chip-warn">{t}</span>)}</span>;
}

/** A long filename can break after _ or -, and nowhere else. */
function filenameBreaks(name: string) {
  return name.split(/([_-])/).map((bit, i) => (bit === '_' || bit === '-' ? <span key={i}>{bit}<wbr /></span> : bit));
}

/** The filename, and for a split part, where it came from with Undo. The board card is itself the link, so it shows the name as text. */
function FileCell({ d, undoSplit, linked = true }: { d: Row; undoSplit: (d: Row) => void; linked?: boolean }) {
  const name = filenameBreaks(d.filename);
  const filingCredit = d.credit_id && d.recorded_credits.find(c => c.id === d.credit_id);
  return (
    <span className="payvy-inbox-file" title={d.filename}>
      {linked ? <Link href={`/inbox/${d.id}`}>{name}</Link> : name}
      {filingCredit && <small>Recorded as credit {filingCredit.credit_number}</small>}
      {d.receipt_charge_id && <small>Filed as card receipt</small>}
      {d.status === 'supporting' && <small>Supporting document</small>}
      {d.split_from && (
        <span className="payvy-split-from">
          <span>Split from {d.split_from.filename ?? 'another document'}</span>
          {d.status === 'inbox' && (
            <Allowed command="document.unsplit">
              <button type="button" className="payvy-text-button" aria-label={`Undo split of ${d.filename}`} onClick={() => undoSplit(d)}>Undo</button>
            </Allowed>
          )}
        </span>
      )}
    </span>
  );
}

type SortKey = 'vendor' | 'amount' | 'due' | 'received';
const SORTS: Record<SortKey, (a: Row, b: Row) => number> = {
  vendor: (a, b) => (a.reading?.vendor.name ?? '~').localeCompare(b.reading?.vendor.name ?? '~'),
  amount: (a, b) => (a.reading?.total_cents ?? -1) - (b.reading?.total_cents ?? -1),
  due: (a, b) => (a.reading?.due_date ?? '9999').localeCompare(b.reading?.due_date ?? '9999'),
  received: (a, b) => a.received_at.localeCompare(b.received_at),
};

function SortHeader({ k, label, sort, setSort, className }: { k: SortKey; label: string; sort: [SortKey, 1 | -1]; setSort: (s: [SortKey, 1 | -1]) => void; className?: string }) {
  const active = sort[0] === k;
  return (
    <th className={className} aria-sort={active ? (sort[1] === 1 ? 'ascending' : 'descending') : 'none'}>
      <button type="button" className="payvy-sort" onClick={() => setSort([k, active ? (sort[1] === 1 ? -1 : 1) : 1])}>
        {label}<span aria-hidden="true">{active ? (sort[1] === 1 ? ' ↑' : ' ↓') : ''}</span>
      </button>
    </th>
  );
}

/** Spreadsheet-style: one row per file, with what was read from it. */
export function InboxTable({ docs, undoSplit }: { docs: Row[]; undoSplit: (d: Row) => void }) {
  const navigate = useNavigate();
  const { today } = useSession().me;
  const [sort, setSort] = useState<[SortKey, 1 | -1]>(['received', 1]);
  const rows = useMemo(() => [...docs].sort((a, b) => SORTS[sort[0]](a, b) * sort[1]), [docs, sort]);
  const openDocument = (d: Row) => navigate(`/inbox/${d.id}`);
  const [current] = useRowKeys(rows, { scope: '.payvy-inbox-table', onOpen: openDocument });
  return (
    <div className="payvy-inbox-scroll">
      <table className="payvy-inbox-table">
        <thead><tr>
          <SortHeader k="vendor" label="Vendor" sort={sort} setSort={setSort} />
          <th>Invoices</th>
          <SortHeader k="amount" label="Amount" sort={sort} setSort={setSort} className="payvy-num" />
          <SortHeader k="due" label="Due" sort={sort} setSort={setSort} />
          <th>Needs</th>
          <SortHeader k="received" label="Received" sort={sort} setSort={setSort} />
        </tr></thead>
        <tbody>
          {rows.map((d, i) => {
            const r = d.reading;
            const due = dueLabel(r?.due_date, today);
            return (
              <tr
                key={d.id}
                data-row={i}
                aria-current={i === current ? 'true' : undefined}
                onClick={event => {
                  if (event.defaultPrevented || (event.target as Element).closest('a, button')) return;
                  if (event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return;
                  if (window.getSelection()?.isCollapsed === false) return;
                  openDocument(d);
                }}
              >
                <td><VendorCell r={r} /><FileCell d={d} undoSplit={undoSplit} /></td>
                <td>{r && r.invoice_count > 0 ? <><span className="payvy-inbox-count">{r.invoice_count === 1 ? '1 invoice' : `${r.invoice_count} invoices`}</span><span className="payvy-muted payvy-mono">{numbers(r)}</span></> : <span className="payvy-muted">—</span>}</td>
                <td className="payvy-num">{r?.total_cents != null ? money(r.total_cents) : <span className="payvy-muted">—</span>}</td>
                <td>{r?.due_date ? <>{date(r.due_date)}{due && d.status === 'inbox' && <span className={`payvy-due payvy-due-${due.tone}`}>{due.text}</span>}</> : <span className="payvy-muted">—</span>}</td>
                <td><Needs d={d} />{d.trashed_reason && <span className="payvy-muted">{d.trashed_reason}</span>}</td>
                <td><span>{date(d.received_at)}</span><span className="payvy-muted">{d.source === 'email' ? 'Email' : 'Upload'}</span></td>
              </tr>
            );
          })}
        </tbody>
      </table>
    </div>
  );
}

/**
 * J or Down moves to the next row, K or Up to the one before, Enter opens it
 * and Escape lets go. Without `initial`, the first press picks the first row.
 * `scope` is the list's selector, for scrolling the row into view; arrows
 * pressed inside `arrowsBelongTo` are left alone (they scroll or move there).
 */
export function useRowKeys(rows: Row[], { scope, onOpen, initial = null, arrowsBelongTo }: {
  scope: string;
  onOpen: (d: Row) => void;
  initial?: number | null;
  arrowsBelongTo?: string;
}): [number | null, (i: number | null) => void] {
  const [at, setAt] = useState<number | null>(rows.length ? initial : null);
  const state = useRef({ at, rows, onOpen });
  state.current = { at, rows, onOpen };
  // A shorter list (a search, a filed document) keeps the cursor on a row that exists.
  useEffect(() => {
    setAt(a => (!rows.length ? null : a == null ? (initial == null ? null : Math.min(initial, rows.length - 1)) : Math.min(a, rows.length - 1)));
  }, [rows.length, initial]);
  useEffect(() => {
    if (at == null) return;
    document.querySelector(`${scope} [data-row="${at}"]`)?.scrollIntoView({ block: 'nearest' });
  }, [at, scope]);
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (typing(e) || e.shiftKey) return;
      const { at, rows, onOpen } = state.current;
      if (!rows.length) return;
      const k = e.key;
      const arrow = k === 'ArrowDown' || k === 'ArrowUp';
      if (arrow && arrowsBelongTo && (e.target as HTMLElement | null)?.closest(arrowsBelongTo)) return;
      if (k === 'j' || k === 'J' || k === 'ArrowDown') {
        e.preventDefault();
        setAt(at == null ? 0 : Math.min(at + 1, rows.length - 1));
      } else if (k === 'k' || k === 'K' || k === 'ArrowUp') {
        e.preventDefault();
        setAt(at == null ? 0 : Math.max(at - 1, 0));
      } else if (k === 'Enter' && at != null && rows[at] && !(e.target as HTMLElement | null)?.closest('a,button,input,textarea,select')) {
        e.preventDefault();
        onOpen(rows[at]!);
      } else if (k === 'Escape' && at != null && initial == null) {
        setAt(null);
      }
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [initial, arrowsBelongTo]);
  return [at, setAt];
}

const DocumentReview = lazy(() => import('../pages/DocumentReview').then((m) => ({ default: m.DocumentReview })));

/**
 * The inbox beside the review: a slim list on the left, the chosen document's
 * review on the right. J/K (or Up/Down outside the review) move through the
 * list and the review follows; Left/Right turn its pages. Enter puts the
 * cursor in the review's first field. When a bill is made or a file set
 * aside, the list reloads and the next one is in front of you.
 */
export function InboxSide({ docs, onDone }: { docs: Row[]; onDone: (offers?: PageRuleOfferItem[]) => void }) {
  const focusReview = () => {
    const field = document.querySelector<HTMLElement>('.payvy-inbox-side-pane .payvy-review-body input, .payvy-inbox-side-pane .payvy-review-body [role="combobox"]');
    field?.focus();
  };
  const [at, setAt] = useRowKeys(docs, { scope: '.payvy-inbox-side-list', onOpen: focusReview, initial: 0, arrowsBelongTo: '.payvy-inbox-side-pane' });
  const chosen = at != null ? docs[at] : undefined;
  return (
    <div className="payvy-inbox-side">
      <ol className="payvy-inbox-side-list" aria-label="Documents">
        {docs.map((d, i) => {
          const r = d.reading;
          return (
            <li key={d.id} data-row={i}>
              <button type="button" aria-current={i === at ? 'true' : undefined} onClick={() => setAt(i)}>
                <span className="payvy-inbox-side-top">
                  <strong>{r?.vendor.name ?? r?.vendor.printed ?? d.filename}</strong>
                  <span className="payvy-num">{r?.total_cents != null ? money(r.total_cents) : '—'}</span>
                </span>
                <span className="payvy-inbox-side-sub">
                  {d.status === 'inbox' && r?.kind === 'receipt' ? (
                    <span className="payvy-chip">Receipt</span>
                  ) : (
                    <span className="payvy-muted payvy-mono">{r && r.invoice_count > 1 ? `${r.invoice_count} invoices` : r ? numbers(r) : ''}</span>
                  )}
                  <span className="payvy-muted">{date(d.received_at)}</span>
                </span>
                <span className="payvy-inbox-side-file payvy-muted">{d.filename}</span>
              </button>
            </li>
          );
        })}
      </ol>
      <div className="payvy-inbox-side-pane">
        {chosen ? (
          <Suspense fallback={<div className="payvy-inbox-side-empty" role="status">Loading…</div>}>
            <DocumentReview key={chosen.id} id={chosen.id} embedded onDone={onDone} />
          </Suspense>
        ) : <div className="payvy-inbox-side-empty">Choose a document on the left.</div>}
      </div>
    </div>
  );
}

function Card({ d, undoSplit }: { d: Row; undoSplit: (d: Row) => void }) {
  const r = d.reading;
  const { today } = useSession().me;
  const due = dueLabel(r?.due_date, today);
  return (
    <li className="payvy-inbox-card">
      <Link href={`/inbox/${d.id}`} className="payvy-inbox-card-open"><span className="payvy-sr-only">{d.filename}</span></Link>
      <Cover doc={d} />
      <div>
        <VendorCell r={r} />
        {r?.total_cents != null && <span className="payvy-inbox-amount">{money(r.total_cents)}</span>}
        {r && r.invoice_count > 1 && <span className="payvy-muted">{r.invoice_count} invoices · {numbers(r)}</span>}
        {r && r.invoice_count === 1 && <span className="payvy-muted payvy-mono">{numbers(r)}</span>}
        {r?.due_date && <span className="payvy-inbox-due-line payvy-muted"><span>Due {date(r.due_date)}</span>{due && d.status === 'inbox' && <span className={`payvy-due payvy-due-${due.tone}`}>{due.text}</span>}</span>}
        <Needs d={d} />
        <FileCell d={d} undoSplit={undoSplit} linked={false} />
      </div>
    </li>
  );
}

function Lane({ title, hint, docs, children }: { title: string; hint: string; docs: Row[]; children?: ReactNode }) {
  return (
    <section className="payvy-inbox-lane" aria-label={title}>
      <header><h3>{title}</h3><span className="payvy-inbox-lane-count">{docs.length}</span></header>
      <p className="payvy-muted">{hint}</p>
      {children}
    </section>
  );
}

/** To review grouped by what each file needs next, then what became bills. */
export function InboxBoard({ docs, filed, undoSplit }: { docs: Row[]; filed: Row[] | null; undoSplit: (d: Row) => void }) {
  const by = { reading: [] as Row[], needs: [] as Row[], ready: [] as Row[] };
  for (const d of docs) by[lane(d)].push(d);
  const cards = (list: Row[]) => list.length ? <ul>{list.map(d => <Card key={d.id} d={d} undoSplit={undoSplit} />)}</ul> : <p className="payvy-inbox-lane-empty">Nothing here</p>;
  return (
    <div className="payvy-inbox-board">
      <Lane title="Reading" hint="Being read; they move on by themselves." docs={by.reading}>{cards(by.reading)}</Lane>
      <Lane title="Needs you" hint="A new vendor, a split, or a check to look at." docs={by.needs}>{cards(by.needs)}</Lane>
      <Lane title="Ready to create" hint="Every check passed." docs={by.ready}>{cards(by.ready)}</Lane>
      <Lane title="Filed" hint="Filed with a bill, credit, or card charge, latest first." docs={filed ?? []}>{filed ? cards(filed) : <p className="payvy-inbox-lane-empty">Loading…</p>}</Lane>
    </div>
  );
}

/** A key typed for a field or with a modifier isn't a shortcut. */
export function typing(e: KeyboardEvent): boolean {
  if (e.metaKey || e.ctrlKey || e.altKey || e.defaultPrevented) return true;
  const t = e.target as HTMLElement | null;
  return !!t && (t.isContentEditable || ['INPUT', 'TEXTAREA', 'SELECT'].includes(t.tagName) || !!t.closest('dialog[open],[role="dialog"],[role="alertdialog"],[role="listbox"],[role="menu"]'));
}

const VIEW_KEY = 'payvy.inbox.view';
/** The chosen view, remembered in this browser; T, B and S switch it. */
export function useInboxView(): [View, (v: View) => void] {
  const [view, setViewState] = useState<View>(() => {
    try { const v = localStorage.getItem(VIEW_KEY); return v === 'board' || v === 'side' ? v : 'table'; } catch { return 'table'; }
  });
  const setView = (v: View) => {
    setViewState(v);
    try { localStorage.setItem(VIEW_KEY, v); } catch { /* storage may be blocked */ }
  };
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (typing(e)) return;
      const k = e.key.toLowerCase();
      const v: View | null = k === 't' ? 'table' : k === 'b' ? 'board' : k === 's' ? 'side' : null;
      if (!v) return;
      e.preventDefault();
      setView(v);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  });
  return [view, setView];
}
