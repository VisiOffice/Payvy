# Payvy

[![CI](https://github.com/VisiOffice/Payvy/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/VisiOffice/Payvy/actions/workflows/ci.yml)

**The open-source Bill.com alternative.** Bills come in, follow the workflow you set for each
vendor, and get paid from **your own** bank account: Mercury, Ramp or Brex. Payvy never touches
your money, so it doesn't charge you to move it.

Self-host it for free, or let us run it for one flat price per company.

> **Status: early.** Working today: vendor workflows and the workflow builder, bills with approval
> and payment release in the web app, company roles (admin, AP clerk, approver, payment releaser),
> separation of duties, the document inbox on any S3-compatible storage, email intake, reading bills
> with Claude or any OpenAI-compatible model, page tools (reorder, rotate, hide, and a bill from
> selected pages of a multi-invoice PDF), paying through Mercury with an auto-pay limit, opt-in
> email notices and reminders, the audit log, the REST API and the MCP server. Ramp connects and
> maps vendors, but doesn't send payments yet. Coming next: merging documents and adding pages to a
> bill, sync to VisiBooks, QuickBooks Online and Xero, and Brex, Wise and Airwallex.

## Why not Bill.com

Bill.com is a payments company that sells AP software. Its business model shapes the product:
it charges per user, charges per payment, and holds your money in transit. Payvy is AP software
that pays through the bank you already have.

| | Bill.com | Payvy |
|---|---|---|
| Price | $49 to $89 per user per month; Enterprise is custom | Free to self-host; hosted is one flat price per company |
| Adding an approver | Another paid seat | Free |
| ACH payment | $0.59 each | Whatever your bank charges (Mercury: $0) |
| Check | $1.99 each | Your bank's rate (Mercury mails checks) |
| Faster payment | 1% (min $9.99) or $11.99 for faster ACH | Your bank's real-time or same-day rails |
| Your money | Debited from your account first, then paid out to your vendor; users report waits of several days | Stays in your account until your bank sends it |
| Your vendors | Nudged to join Bill.com's network; receiving fees on some options | Paid however they like, with no fee from us |
| PO matching | Corporate tier ($89/user) and up | Included |
| Multiple entities | Corporate tier and up | Included |
| Accounting sync | Automatic sync from Team tier; the most common complaint in reviews | Every sync logged per item, every error visible and fixable |
| AI agents | Added to the product | The product is built for them: every action is an API command and an MCP tool |
| Source code | Closed | AGPL-3.0, on GitHub |

Bill.com figures are from [bill.com/pricing](https://www.bill.com/pricing) as of November 2026.
The sync and payment-timing observations come from public G2 and Capterra reviews. If something here is out of date, open an
issue and we'll fix it.

**What Bill.com has that Payvy doesn't (yet):** a network of millions of vendors already set up
to be paid, broad international payouts with currency conversion, 1099 e-filing, and a mobile
app. Through Mercury, Payvy pays by ACH, check, domestic wire and real-time payment today;
international payments are planned through Wise and Airwallex.

## How it works

**Vendor workflows.** Every vendor's bills follow a workflow you can see as a chart:

| Step | What it does |
|---|---|
| `approve` | Named people (or anyone) sign off; one of them or all of them. Can apply only above an amount. |
| `hold` | Wait a number of days after the previous step. |
| `wait_for` | Wait for something outside Payvy, e.g. `customer_funded` once your customer has paid for the job — recorded on the bill, or on the purchase orders it is matched to. |
| `pay` | Pay automatically, or wait for a person to release it. |

Agents can propose workflows; a person accepts them. A bill keeps the workflow it arrived under,
so changing a workflow never changes a bill already on its way. One person gives a bill one
approval, so two approval steps always mean two people; a company can also require that whoever
entered a bill isn't the one who approves it ([docs/approvals.md](docs/approvals.md)). Company [roles and permissions](docs/roles.md) control who may prepare invoices, approve, release payments, and administer settings.

**Agents prepare, people sign off.** Every action is a command, served the same way over REST
(`POST /api/commands/{name}`) and MCP (`POST /mcp`). Agents can connect with either an API key or
OAuth 2.1 sign-in ([docs/agent-connections.md](docs/agent-connections.md)): add `https://<your-host>/mcp`
as a connector, sign in as an Admin, and grant `read` (always) and optionally `prepare` (unchecked by
default). Agents can read bills, enter them, file documents, signal events and propose workflows.
Only a person can approve, release a payment or accept a workflow, and agents don't even see those
tools. An Admin manages agent keys (`agent_key.create`, `agent_key.revoke`) and OAuth connections
(`connection.approve`, `connection.list`, `connection.revoke`) in Settings → Agents; secrets are
stored only as hashes. Anything that moves money previews first and commits with a single-use token
tied to exactly what was previewed.
Other systems can be told when something happens: an Admin registers an outgoing webhook and
Payvy sends a signed nudge listing event ids and kinds; the receiver reads the events themselves
from the event feed ([docs/webhooks.md](docs/webhooks.md)).

**Documents on your storage.** Original invoices go to any S3-compatible store: Cloudflare R2,
Backblaze B2, AWS S3, or one you run (Garage, SeaweedFS). A file's type is read from its contents,
and the same file arriving twice is caught.

**Workflow notifications.** Opt-in email notices reach eligible approvers and payment releasers, with capped approval reminders and per-bill delivery history. See [notifications](docs/notifications.md).

**Bills by email.** Each company gets an inbound address; attachments land in the inbox, and
forwarded emails work too. Mail comes in through Cloudflare Email Routing, free on your own
domain, or anything else that can post a signed request. See
[`docs/email-intake.md`](docs/email-intake.md).

**Bills read for you, by the model you choose.** New documents are read automatically: vendor,
invoice number, dates, lines, tax and total. Payvy checks the numbers against each other, matches
the vendor, flags duplicates and keeps a draft that someone enters with one command. Use Claude or
anything with an OpenAI-compatible API: OpenAI, Gemini, Grok, OpenRouter, or a model on your own
server so invoices never leave it. Sample invoices in the repo score any model before you trust it.
See [`docs/extraction.md`](docs/extraction.md). An optional [richer reader pilot](docs/extraction-v2.md)
adds quantity/rate details, source citations and checked line review. It is off by default;
real-invoice accuracy evaluation remains a rollout gate.

**Paid from your bank, never twice.** Connect Mercury with an API token and link each vendor to
a recipient you already have there. Payvy never stores account numbers, and only a person can
change where a vendor is paid. A release sends the payment under a key the bank honours, so a
retry can't pay twice; in request mode it also waits for approval in Mercury. Payvy watches the
bank and marks the bill paid when the money has gone, or brings it back if the payment fails or an
ACH is returned. See [`docs/payments.md`](docs/payments.md).

**Every change is on the record.** Each change writes an event in the same database
transaction, and organizations are isolated by Postgres row-level security.

## Running it

Requires Postgres and an S3-compatible store; `docker compose up -d` starts both locally. The
web app in `web/` is built with Vite and served by the same server (one Docker image).
See [`CLAUDE.md`](CLAUDE.md) for setup, configuration and tests.

### Self-hosting from a released image

Multi-architecture container images (`linux/amd64` and `linux/arm64`) are published to GitHub
Container Registry on each release:

```bash
docker pull ghcr.io/visioffice/payvy:X.Y.Z
docker run --rm --env-file .env -p 127.0.0.1:7430:7430 ghcr.io/visioffice/payvy:X.Y.Z
```

- **Pin a version (`X.Y.Z`).** `latest` follows the newest stable release (and `X.Y` follows the
  newest patch on that minor), while pre-releases publish only their exact tag. Payvy is pre-1.0
  and database migrations only go forward, so pin an explicit version and back up Postgres before
  upgrading.
- **Migrations run automatically at startup.** The image serves both the API and the built web app
  on port `7430` (`PAYVY_BIND=0.0.0.0:7430` and `PAYVY_WEB_DIR=/usr/share/payvy/web` are set in the
  image) and includes the local PDF/OCR tools.
- **Configuration:** at minimum set `DATABASE_URL` (connect as a non-superuser Postgres role so
  row-level security is enforced) and `PAYVY_API_KEY`, plus `PAYVY_PUBLIC_URL` for web sign-in and
  `PAYVY_S3_*` for document storage. See [`.env.example`](.env.example) for the full list of
  environment variables and optional integrations.
- **Docker Compose example:** see
  [`docs/docker-compose.self-host.yml`](docs/docker-compose.self-host.yml) for a minimal setup with
  Postgres and an S3-compatible store, and [`docs/deploy.md`](docs/deploy.md#self-hosting-with-the-container-image)
  for more details.
- **Building from source** with the included [`Dockerfile`](Dockerfile) still works
  (`docker build -t payvy .`).

### Self-hosting hardware

For a small production installation, start with **2 vCPUs, 4 GB RAM and 40 GB SSD**
on an x86-64 Linux server, with invoice files in external S3-compatible storage.
These are starting estimates, not benchmarked capacity guarantees.

| Use | Suggested resources |
|---|---|
| Light testing | 2 vCPUs, 2 GB RAM; limited headroom |
| Small production installation | 2 vCPUs, 4 GB RAM, 40 GB SSD |
| Shared server or heavier usage | 4 vCPUs, 8 GB RAM, 80+ GB SSD; size for the other workloads too |

The [deployment configuration](config/deploy.yml) caps the API container at 1 GB RAM
and Postgres at 512 MB. The API's 128 MB temporary filesystem counts inside its memory
limit. Leave additional host memory for Linux, Docker, the proxy and deployment overlap.
If you store invoices locally, add capacity for document retention and backups; the disk
estimates above assume external document storage.

No GPU is needed when using an external invoice-reading model. Local PDF text extraction
and OCR run on the CPU, with one source-extraction job at a time per API process. More
CPU cores alone do not increase that concurrency. Running the model itself locally has
separate hardware requirements that depend on the model.

Use a prebuilt container image where available, or build on a separate machine; compiling
Rust needs additional memory and disk space. The Docker image includes the PDF/OCR tools;
binary-only installations must install them separately. See the
[richer reader documentation](docs/extraction-v2.md) for limits and evaluation requirements
before enabling the pilot. Measure memory, latency and queueing with your invoice mix
before increasing workload or OCR concurrency.

## Contributing

Fork, branch, and open a pull request against `main`: see [CONTRIBUTING.md](CONTRIBUTING.md).
Report a vulnerability privately as [SECURITY.md](SECURITY.md) describes, never in an issue.

## License

[AGPL-3.0-only](LICENSE). Part of the [Visi](https://github.com/VisiOffice) suite; works on its
own or alongside [VisiBooks](https://visibooks.app).
