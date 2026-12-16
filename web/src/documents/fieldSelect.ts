// Reusable state hook for "Select from invoice" on any review field.
// Today only the vendor field wires it up; other fields can add their key here
// and pass `fieldSelect.viewer(LABELS)` to `DocumentViewer`.
import { useCallback, useState } from 'react';
import type { Selecting, TextSelection } from '../viewer/DocumentViewer';

export interface FieldSelect<F extends string> {
  /** Which field is currently waiting for a drag selection on the page, or null. */
  active: F | null;
  /** Latest captured selection per field. */
  selections: Partial<Record<F, TextSelection>>;
  /** Start selecting text on the invoice for `field`. */
  start: (field: F) => void;
  /** Cancel active selection without changing captured quotes. */
  cancel: () => void;
  /** Clear a field's captured quote. */
  clear: (field: F) => void;
  /** Reset all active and captured selections (e.g. when switching documents). */
  reset: () => void;
  /** Build the `selecting` prop for `DocumentViewer`. */
  viewer: (labels: Record<F, string>, onPicked?: (field: F, sel: TextSelection) => void) => Selecting | null;
}

export function useFieldSelect<F extends string>(): FieldSelect<F> {
  const [active, setActive] = useState<F | null>(null);
  const [selections, setSelections] = useState<Partial<Record<F, TextSelection>>>({});

  const start = useCallback((field: F) => {
    setActive(field);
  }, []);

  const cancel = useCallback(() => {
    setActive(null);
  }, []);

  const clear = useCallback((field: F) => {
    setSelections((prev) => {
      if (!(field in prev)) return prev;
      const next = { ...prev };
      delete next[field];
      return next;
    });
  }, []);

  const reset = useCallback(() => {
    setActive(null);
    setSelections({});
  }, []);

  const viewer = useCallback(
    (labels: Record<F, string>, onPicked?: (field: F, sel: TextSelection) => void): Selecting | null => {
      if (!active) return null;
      const target = active;
      return {
        label: labels[target],
        selection: selections[target] ?? null,
        onSelect: (sel) => {
          setSelections((prev) => ({ ...prev, [target]: sel }));
          setActive(null);
          onPicked?.(target, sel);
        },
        onCancel: () => setActive(null),
      };
    },
    [active, selections],
  );

  return { active, selections, start, cancel, clear, reset, viewer };
}
