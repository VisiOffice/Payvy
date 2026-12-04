// Text a person types that stands for a parsed value (an amount, a list,
// a link). The text is kept as typed, so a trailing comma or a half-typed
// decimal survives the round trip through the parsed value; it is replaced
// only when the value changes from outside (a reload, another control).
import { useState } from 'react';

const same = (a: unknown, b: unknown) => JSON.stringify(a) === JSON.stringify(b);

export function useDraft<T>(value: T, format: (v: T) => string, parse: (text: string) => T) {
  const [text, setText] = useState(() => format(value));
  const [seen, setSeen] = useState(value);
  if (!same(seen, value)) {
    setSeen(value);
    if (!same(parse(text), value)) setText(format(value));
  }
  const type = (t: string): T => {
    const v = parse(t);
    setText(t);
    setSeen(v);
    return v;
  };
  return [text, type] as const;
}
