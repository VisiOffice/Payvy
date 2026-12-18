// Display helpers for workflow rule CEL: a layout that puts each top-level
// `&&` / `||` condition on its own line, and a small highlighter for Astryx's
// CodeBlock. Display only: the server parses and checks the real expression.
import { createCodeLanguage } from '@astryxdesign/core/CodeBlock';

/** Split `expr` at top-level `&&` / `||` (outside brackets and strings). */
export function splitConditions(expr: string): string[] {
  const parts: string[] = [];
  let depth = 0;
  let quote: string | null = null;
  let start = 0;
  for (let i = 0; i < expr.length; i++) {
    const c = expr[i];
    if (quote) {
      if (c === '\\') i++;
      else if (c === quote) quote = null;
      continue;
    }
    if (c === '"' || c === "'") quote = c;
    else if (c === '(' || c === '[' || c === '{') depth++;
    else if (c === ')' || c === ']' || c === '}') depth--;
    else if (depth === 0 && (expr.startsWith('&&', i) || expr.startsWith('||', i))) {
      parts.push(expr.slice(start, i).trim());
      start = i;
      i++;
    }
  }
  parts.push(expr.slice(start).trim());
  return parts.filter(Boolean);
}

/** A rule as readable CEL: `when:` conditions one per line, then each action. */
export function formatRule(when: string, actions: string[]): string {
  const conditions = splitConditions(when).map((c) => `  ${c}`);
  return ['when:', ...conditions, 'then:', ...actions.map((a) => `  ${a}`)].join('\n');
}

const FACTS = new Set(['bill', 'vendor', 'pos', 'today']);
const KEYWORDS = new Set(['in', 'when', 'then']);
const CONSTANTS = new Set(['true', 'false', 'null']);

type Token = { type: string; start: number; end: number };

function tokenize(code: string): Token[] {
  const tokens: Token[] = [];
  const re =
    /("(?:[^"\\]|\\.)*"|'(?:[^'\\]|\\.)*')|(\d+(?:\.\d+)?)|([A-Za-z_][A-Za-z0-9_]*)|(&&|\|\||==|!=|<=|>=|[<>!+\-*/%?:])|([()[\]{},.])/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(code))) {
    const start = m.index;
    const end = start + m[0].length;
    if (m[1]) tokens.push({ type: 'string', start, end });
    else if (m[2]) tokens.push({ type: 'number', start, end });
    else if (m[3]) {
      const word = m[3];
      const prev = code[start - 1];
      const next = code.slice(end).trimStart()[0];
      let type = 'variable';
      if (KEYWORDS.has(word)) type = 'keyword';
      else if (CONSTANTS.has(word)) type = 'constant';
      else if (next === '(') type = 'function';
      else if (prev === '.') type = 'property';
      else if (FACTS.has(word)) type = 'variable';
      tokens.push({ type, start, end });
    } else if (m[4]) tokens.push({ type: 'operator', start, end });
    else if (m[5]) tokens.push({ type: 'punctuation', start, end });
  }
  return tokens;
}

export const celLanguage = createCodeLanguage({ name: 'CEL', identifiers: ['cel'], tokenize });
