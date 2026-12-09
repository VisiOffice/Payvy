# The converter service

Word and Excel invoices become PDFs on the way in. That work runs
LibreOffice on files anyone can email in, so it does not run on the
Payvy server, next to the database connection, the encryption keys and
the bank tokens. It runs in a separate small service,
`payvy-converter` (crate `payvy-convert`, image `Dockerfile.converter`),
which holds nothing of Payvy's. Object storage is the only thing the
two share.

## What it is

One authenticated endpoint:

- `POST /convert` takes `{kind, input_url, output_url, max_bytes,
  max_pages}`, where `kind` is `docx` or `xlsx` and the two links are
  signed storage links a few minutes old. It downloads the original,
  scans it with ClamAV when configured, converts it with LibreOffice,
  and uploads the PDF. It answers only a verdict: `converted` with the
  page count and the PDF's size and SHA-256, `infected`, `failed`,
  `timed_out`, `too_many_pages` or `busy` (and `401` for a missing or
  wrong token, `400` for a refused link). Never file contents, never
  LibreOffice's or ClamAV's output.
- `GET /health` says whether LibreOffice and the scanner are reachable.

It holds nothing: no database, no Payvy keys, no bank credentials. Its
only secret is the token callers present, compared in constant time
and never logged. Signed links are secrets too: the service logs only
a converted PDF's hash, page count and kind. It keeps no file after
answering: every conversion runs in a fresh temporary directory
(mode `0700`) that is removed on every path, including a dropped
request, and the whole LibreOffice process group is killed on
timeout, error or drop.

## Settings

All from the environment:

| Setting | What it is |
| --- | --- |
| `PAYVY_CONVERTER_TOKEN` | The token callers present (`Authorization: Bearer …`). Required; the service refuses to start without it. |
| `PAYVY_CONVERTER_STORAGE_HOST` | The one host the two signed links may point at (exact host, or `host:port`). Required; the service refuses to start without it. |
| `PAYVY_CONVERTER_BIND` | Where it listens. Default `127.0.0.1:7432`. |
| `PAYVY_CONVERTER_SOFFICE` | The LibreOffice program. Default `/usr/bin/soffice`. |
| `PAYVY_CONVERTER_CLAMD_ADDR` | Optional `clamd` on TCP (`host:port`) that scans each original before conversion. Unset: no scan. |
| `PAYVY_CONVERTER_CONCURRENCY` | Conversions at once (default 2). A caller that finds no slot is answered `busy` at once. |
| `PAYVY_CONVERTER_ALLOW_NETWORK` | The only way to run without network isolation for the LibreOffice child. See below. |

On the Payvy server, the matching settings are
`PAYVY_OFFICE_CONVERTER_URL` (the service's base URL) and
`PAYVY_OFFICE_CONVERTER_TOKEN`. Setting both that and the local
`PAYVY_OFFICE_CONVERTER` is a start-up error. PDFs and images never
touch the converter; when the service is down or busy, Word and Excel
files are refused with "try again in a few minutes" and nothing is
filed.

## Fetching rules

The two links must be `https` and on the configured storage host;
anything else is refused before any request is made (plain `http` is
accepted only to a loopback host, for local object stores). Redirects
are never followed. Before connecting, the host is resolved and every
address it resolves to is checked against the private, loopback and
link-local ranges the outgoing webhooks refuse
(`payvy_domain::webhooks::refused_ip`); the connection is then made
to the checked address, so a DNS change between check and connect
cannot redirect it. Downloads and uploads are size-capped (downloads
stream under the cap) and time-limited.

## Containment

The containment that used to run on the Payvy server moves with
LibreOffice: hostile archives are refused from their bytes first, the
child's environment is cleared, a fresh profile carries the strict
security settings (macro security at the highest level, macros
disabled, no trusted locations, link updates never, untrusted-link
blocking on), one run per file, a 60-second limit that kills the
whole process group, and the output is size- and page-checked.

In the service's own container, network isolation for the LibreOffice
child is required, not best-effort. The conversion wraps LibreOffice
in `unshare -n` inside a user namespace (`--user --map-root-user`, so
the non-root service user can create the namespace), with `prlimit`
memory and file-size limits where available, decided once at start-up
with no fallback to a less isolated run. The image's documented run
options give it what that needs (Docker's default seccomp profile
blocks creating a user namespace):

```
docker run --security-opt seccomp=unconfined \
  -e PAYVY_CONVERTER_TOKEN=... \
  -e PAYVY_CONVERTER_STORAGE_HOST=storage.example.com \
  payvy-converter
```

Without isolation the service refuses to start converting, unless
`PAYVY_CONVERTER_ALLOW_NETWORK=true` is set explicitly — that setting
is the only way to run without it, and it is a deliberate weakening an
operator chooses, never a fallback.

The service's own container needs outbound access only to the storage
host and, when configured, to `clamd`. It needs no other network
access, and nothing needs to reach it except the Payvy server.

## What it must never be given

- No database URL, no `PAYVY_SECRETS_KEY` or `PAYVY_NACHA_KEY`, no
  bank credentials, no model keys. It needs none of them; giving it
  one only puts it at risk.
- No links to anywhere but the configured storage host. It refuses
  them itself, but callers must only ever sign storage links for it:
  the original's read link and a write link for a temporary key under
  the calling company's prefix.
- No trust in its verdict. The caller (Payvy) reads the PDF back,
  runs it through the normal document check and page count, and
  verifies the size and SHA-256 the verdict reported before filing
  it under its own content hash. The temporary object is deleted on
  every path.

## What Payvy does with each verdict

- `converted`: verified as above, filed as the document, with the
  original kept under its own hash. No document row exists until the
  PDF verifies, so a failed call never leaves a row.
- `infected`: recorded as the malware scan refusing the file (for a
  portal upload, a not-accepted upload, as a direct scan refusal is).
- `busy`, `timed_out` past the limit, `failed`, or the service being
  down: the file is refused; down and busy say to try again in a few
  minutes. The conversion is skipped in preview, but a preview with
  no converter configured is refused, so it never succeeds where the
  commit must fail.

Deploying the service and setting the token are operator steps: run
the image where the Payvy server can reach it, give both the same
token, and set `PAYVY_OFFICE_CONVERTER_URL` and
`PAYVY_OFFICE_CONVERTER_TOKEN` on the server. The local backend
(`PAYVY_OFFICE_CONVERTER=/usr/bin/soffice`) stays for self-hosters
who prefer one box; the server image does not gain LibreOffice
either way.

Scanning PDFs and images from the portal still uses
`PAYVY_CLAMAV_ADDR` directly on the Payvy server; routing those
through this service too is a separate change.
