# Security

Payvy instructs banks to pay people and keeps companies' invoices. Please report a
vulnerability privately so it can be fixed before it is public.

## Reporting a vulnerability

Use GitHub's private reporting: on this repository open **Security**, then **Report a
vulnerability**. Only the maintainers see the report.

Do not open a public issue or pull request for a security problem, and do not put details in
a commit message.

Include what you can of:

- what an attacker could do, and as whom (no account, a person of another company, an agent
  key, a person without the role);
- the steps or a proof of concept against a local installation;
- the commit or version you tested.

Never include a real credential, bank token, account number or another company's data. If you
came across any, say that you did and where, not what it was.

## What to expect

- An acknowledgement within 3 working days.
- An assessment and a plan within 10 working days.
- Credit in the fix's release notes if you want it.

Please give us a reasonable time to fix the problem before publishing it. We will tell you
when the fix is released.

## Testing

Test only against your own installation. Do not test against hosted Payvy, another
installation you do not run, or any real bank, and do not send mail or payments to other
people while testing. The repository's tests show how to run everything against a fake bank
and a fake model.

## What counts

Especially wanted:

- one company reading or changing another's data (row-level security, sessions, keys);
- an agent key doing what only a person may do, or a person acting without the role;
- a payment sent twice, to the wrong payee, for the wrong amount, or without the required
  sign-off;
- bank tokens, account or routing numbers, or sign-in tokens appearing in a result, event,
  log or email;
- forged inbound email or bank webhooks being accepted;
- a document or email that makes the server read or run something it should not.

Not security problems (open an ordinary issue): a bug that needs an Admin of the same company
to act against their own company, missing hardening with no way to exploit it, and findings
from an automated scanner with no demonstrated effect.

## Supported versions

Fixes go to `main`. Self-hosted installations should run a recent `main`; older commits are
not patched separately.
