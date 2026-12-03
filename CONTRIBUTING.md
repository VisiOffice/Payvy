# Contributing to Payvy

Payvy is open source under [AGPL-3.0-only](LICENSE). Bug reports, fixes and features are
welcome.

## How to send a change

1. For anything larger than a small fix, open an issue first and say what you want to change.
   Payvy instructs banks to pay people, so some changes are refused on design grounds (see
   "What won't be merged") and it is better to find that out before writing the code.
2. Fork the repository, create a branch from `main`, and push it to your fork.
3. Open a pull request against `main`. Say what changed, why, and how you tested it. If you
   were unsure about something, say so; it helps the review.

People with write access push branches to this repository instead of a fork. Everything else
is the same: nobody commits to `main` directly.

To report a security problem, do not open an issue or a pull request. See
[SECURITY.md](SECURITY.md).

## Setting up

[`CLAUDE.md`](CLAUDE.md) has the full setup under "Running". In short: `docker compose up -d`
starts Postgres and an S3-compatible store, `.env.example` becomes `.env`, and `cargo test`
and `pnpm e2e` run against those. You need Rust (stable), Node with pnpm, and Docker.

No bank account, model key or mail account is needed. The tests use a fake bank, a fake model
and the server log in place of mail. Never use real bank credentials in a test.

## Before you open the pull request

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test                    # needs PAYVY_TEST_* from .env, or the database tests skip
pnpm -r check                 # when web/ or workers/ changed
pnpm e2e                      # when the web app or a command it uses changed
```

If you changed a command's input or output, run `pnpm --dir web gen:api` and commit the
generated files. If you changed the reader's prompt or schema, run
`payvy extract-eval fixtures/invoices` and put the result in the pull request.

CI runs the same checks on every pull request, using only fakes and no repository secrets. A
first-time contributor's run waits for a maintainer to approve it.

## The rules a change must keep

`CLAUDE.md` lists the rules that hold the design together, with the reason for each. Read it
before changing anything that touches money, permissions or stored data. The ones that come
up most:

- Every action is a command in the registry. No route or screen writes around it.
- People sign off, agents prepare. A `person_only` command stays that way.
- Payvy never moves money and never stores account, routing or card numbers.
- Every write appends an event in the same transaction, and a write that changes nothing is
  an error.
- Money is integer cents.
- Every new table has `org_id`, forced row-level security and the `org_isolation` policy.
- Nothing in the core names a company or a vendor. A case that differs by company or vendor
  is a policy that company sets.

Add tests with the change: domain tests for pure logic, server tests for commands (including
who is refused), and a browser test when a person's path through the app changes. Update the
page in `docs/` that describes the behavior.

## What won't be merged

- A way to hold or transmit funds, or a payment that does not go through the customer's bank.
- A write that bypasses the command registry, or a shortcut around a person's sign-off.
- Automatic matching or payment that guesses where the rule today requires a plain answer.
- A provider's SDK where the code signs and sends its own requests (S3, SES, the model APIs).
- Prices, plans or billing for hosted Payvy. Those live outside this repository.

## Migrations

Migrations are numbered files and are never edited once merged. If another pull request took
your number while yours was open, rename yours to the next free one before it is merged.

## Licence of contributions

By opening a pull request you agree that your contribution is licensed under AGPL-3.0-only,
the same licence as the project, and that you have the right to submit it. You keep the
copyright in your work.

## Review and merging

A maintainer reviews every pull request against the rules above. Changes that touch payments,
permissions or row-level security get a slower and closer review. Merging to `main` publishes
the web app, so a change to the web app and a server command together is merged when the
server is deployed with it. That can mean an approved pull request waits a little.
