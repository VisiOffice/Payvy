// Sign-in links. With no mail sender configured the server writes each
// message to its log; the tests read links from there, so signing in runs
// the same code a person's email link does.
import fs from 'node:fs';

const LINK = /(http:\/\/[^\s"]+\/sign-in(?:\?return_to=[^\s"#]+)?#token=[0-9a-f]{64})/g;

/** Where the log ends now: links after this point are new. */
export function logMark(log: string): number {
  return fs.existsSync(log) ? fs.statSync(log).size : 0;
}

const SENT_TO = /was not sent to ([^\s:]+):/g;

/** The first sign-in link written after `mark`, waiting for the background send.
 *  With `email`, the link must be in a message addressed to that email:
 *  the log's mailer writes `to = <address>` ahead of each message body,
 *  so a link can never be taken from a message sent to somebody else. */
export async function linkAfter(log: string, mark: number, timeoutMs = 10_000, email?: string): Promise<string> {
  const until = Date.now() + timeoutMs;
  for (;;) {
    const text = fs.readFileSync(log, 'latin1').slice(mark);
    if (!email) {
      const found = [...text.matchAll(LINK)][0]?.[1];
      if (found) return found;
    } else {
      // Each message starts at its `to = ` marker; take the first link
      // inside the message addressed to `email`.
      const starts = [...text.matchAll(SENT_TO)];
      for (let i = 0; i < starts.length; i++) {
        if (starts[i]![1] !== email) continue;
        const from = starts[i]!.index;
        const to = starts[i + 1]?.index ?? text.length;
        const found = [...text.slice(from, to).matchAll(LINK)][0]?.[1];
        if (found) return found;
      }
    }
    if (Date.now() > until) throw new Error('no sign-in link reached the server log');
    await new Promise((r) => setTimeout(r, 100));
  }
}
