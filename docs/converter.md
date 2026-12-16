# The converter service

Word and Excel invoices become PDFs on the way in. That work runs
converters (`vwrite` for Word `.docx` files and LibreOffice for Excel
`.xlsx` files) on files anyone can email in, so it does not run on the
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
  scans it with ClamAV when configured, converts `.docx` with `vwrite`
  and `.xlsx` with LibreOffice, and uploads the PDF. It answers only a
  verdict: `converted` with the page count and the PDF's size and
  SHA-256, `infected`, `failed`, `timed_out`, `too_many_pages`, `busy`
  or `unavailable` (and `401` for a missing or wrong token, `400` for a
  refused link). `failed` means the converter could not convert this
  file. A refused link, a storage download or upload that fails or has
  expired, and a scanner that errors or does not answer are
  `unavailable` (a non-200 answer with that status), never `failed`:
  they say nothing about the file. Never file contents, never `vwrite`'s,
  LibreOffice's or ClamAV's output.
- `GET /health` says whether each program it needs (`vwrite` and
  `libreoffice`) and the scanner are reachable.

It holds nothing: no database, no Payvy keys, no bank credentials. Its
only secret is the token callers present, compared in constant time
and never logged. Signed links are secrets too: the service logs only
a converted PDF's hash, page count and kind (plus, for `vwrite`, the
allowlisted error/limit code or loss-entry count — never raw stderr). It
keeps no file after answering: every conversion runs in a fresh
temporary directory (mode `0700`) that is removed on every path,
including a dropped request, and the whole converter process group is
killed on timeout, error or drop.

## Settings

All from the environment:

| Setting | What it is |
| --- | --- |
| `PAYVY_CONVERTER_TOKEN` | The token callers present (`Authorization: Bearer …`). Required; the service refuses to start without it. |
| `PAYVY_CONVERTER_STORAGE_HOST` | The one host the two signed links may point at (exact host, or `host:port`). Required; the service refuses to start without it. |
| `PAYVY_CONVERTER_BIND` | Where it listens. Default `127.0.0.1:7432`. |
| `PAYVY_CONVERTER_VWRITE` | The `vwrite` program (for `.docx`). Default `/usr/local/bin/vwrite`. |
| `PAYVY_CONVERTER_SOFFICE` | The LibreOffice program (for `.xlsx`). Default `/usr/bin/soffice`. |
| `PAYVY_CONVERTER_CLAMD_ADDR` | Optional `clamd` on TCP (`host:port`) that scans each original before conversion. Unset: no scan. |
| `PAYVY_CONVERTER_CONCURRENCY` | Conversions at once (default 2). A caller that finds no slot is answered `busy` at once. |
| `PAYVY_CONVERTER_ALLOW_NETWORK` | The only way to run without network isolation for converter children. See below. |
| `PAYVY_CONVERTER_ALLOW_PRIVATE_STORAGE` | Let signed links resolve to private, loopback or link-local addresses. Off by default; set it for a local object store, and in tests. |

On the Payvy server, the matching settings are
`PAYVY_OFFICE_CONVERTER_URL` (the service's base URL) and
`PAYVY_OFFICE_CONVERTER_TOKEN`. The URL must be `https` unless its
host is loopback (a debug build also accepts a plain local address,
for tests). Setting both that and the local
`PAYVY_OFFICE_VWRITE` or `PAYVY_OFFICE_CONVERTER` is a start-up error. PDFs and images never
touch the converter; when the service is down or busy, Word and Excel
files are refused with "try again in a few minutes" and nothing is
filed.

The remote call is made inside the command's transaction, because
the commands that file documents run in one transaction and the
conversion is part of preparing the file. It is therefore bounded
tightly: at most `PAYVY_OFFICE_CONVERTER_CONCURRENCY` calls at
once (default 2, the same limiter the local backend has) with a
30-second wait and then a `busy` answer, and the whole exchange —
storing the original, the POST, reading the PDF back and deleting
the temporary object — gives up at 90 seconds, well under two
minutes, with a 5-second connect timeout. An open transaction can
therefore hold one of the pool's ten connections for at most that
long. Email import adds its own cap: converting the attachments of
one email gets 60 seconds in total, not per file, and attachments
past the cap are recorded as not converted.

The service keeps the tighter budget. Payvy sends a 75-second
deadline with each request (the service clamps anything longer to
75 seconds); download and upload allow 20 seconds each, the scan
and the conversion run under the same deadline, and the request is
abandoned as `unavailable` when the deadline passes. The signed
links Payvy sends are valid for two minutes, the shortest signing
that covers the 90-second exchange. One request to the service
also has a whole-request ceiling just above the deadline, its body
is capped at 8 KB (three short fields and two links), and the
token is checked before the body is read or parsed, so an
unauthenticated caller always gets `401`.

Configure `clamd` with `AlertExceedsMax yes`: without it, an
archive that exceeds the scanner's size or recursion limits can be
reported as scanned when only part of it was.

## Fetching rules

The two links must be `https` and on the configured storage host;
anything else is refused before any request is made (plain `http` is
accepted only to a loopback host, for local object stores). When
the configured host names a port, the link's port must match it
exactly; when it names none, only the scheme's default port is
allowed. Redirects are never followed, on the download or the
upload. Before connecting, the host is resolved and every address
it resolves to is checked against the private, loopback and
link-local ranges the outgoing webhooks refuse
(`payvy_domain::webhooks::refused_ip`), whatever the build; the
connection is then made to the checked address, so a DNS change
between check and connect cannot redirect it. The service's client is built with proxies disabled, so a proxy
from the environment cannot reroute the checked address.
Private, loopback and link-local storage addresses are allowed
only when `PAYVY_CONVERTER_ALLOW_PRIVATE_STORAGE=true`, which is
how a local object store (and the tests) work; that is decided by
configuration, not by whether the build is a debug build.
Downloads and uploads are size-capped (downloads stream under
the cap, and a larger declared length is refused before reading)
and time-limited.

## Containment

The containment that used to run on the Payvy server moves with the
converters: hostile archives are refused from their bytes first, each
child's environment is cleared (with `HOME` in the fresh temporary
directory and stdin closed), one run per file, a 60-second limit that
kills the whole process group, and the output is size- and
page-checked.

- **`vwrite` (`.docx`)** is a single static binary with built-in fonts
  that opens no network sockets and runs no macros or scripts. It is
  invoked with `--max-pages`, `--max-input-bytes` and `--timeout` (set
  a few seconds under the remaining deadline so it stops itself before
  Payvy kills it). Its stderr (loss report or failure JSON) is capped
  at 16 KiB and never logged or returned.
- **LibreOffice (`.xlsx`)** gets a fresh profile carrying the strict
  security settings (macro security at the highest level, macros
  disabled, no trusted locations, link updates never, untrusted-link
  blocking on).

In the service's own container, network isolation for every converter
child is required, not best-effort. Each conversion wraps the child in
`unshare`, in a user namespace (`--user --map-root-user`, so the
non-root service user can create the namespace) with a network
namespace, and — where the start-up probe finds they work — its
own PID and mount namespaces with a fresh `/proc`
(`--pid --fork --mount-proc`), so one conversion cannot see
another conversion's processes or read `/proc/<pid>/environ`. The
probe runs once at start-up and the chosen prefix never changes
per run, with `prlimit` memory and file-size limits where
available.

Each conversion runs in a fresh temporary directory (mode `0700`,
a random name). All conversions run as the same service user, so
the mode does not by itself stop one conversion from reading
another's directory: a hostile file that could run code in its own
conversion and learn another directory's name could read it,
because both processes have the same user id. The random name is
not guessable and nothing prints it, but that is obscurity, not
isolation, and it is stated here rather than claimed otherwise.

The image's documented run options give `unshare` what it needs
(Docker's default seccomp profile blocks creating a user
namespace). No extra capability is granted; the Dockerfile's
comment that said the container needs a system-admin capability
was wrong. `converter-seccomp.json`, shipped next to
`Dockerfile.converter`, is the narrowest profile that works: it is
Docker's default profile plus one entry allowing `unshare`,
`mount`, `umount2` and `setns`, which is all the namespace setup
needs. It was verified by converting a real `.docx` through the
running container with network isolation in force (below). Use
it in the run command:

```
docker run --security-opt seccomp=converter-seccomp.json \
  -e PAYVY_CONVERTER_TOKEN=... \
  -e PAYVY_CONVERTER_STORAGE_HOST=storage.example.com \
  payvy-converter
```

Running with `--security-opt seccomp=unconfined` instead would
remove Docker's syscall filtering for the whole container, not
just the `unshare` calls: every process in the container, the
service included, could use any syscall the kernel offers. There
is no reason to run it that way where the shipped profile works.

Without isolation the service refuses to start converting, unless
`PAYVY_CONVERTER_ALLOW_NETWORK=true` is set explicitly — that setting
is the only way to run without it, and it is a deliberate weakening an
operator chooses, never a fallback. The local backend on the Payvy
server keeps its own isolation order from before this service
existed (plain `unshare -n` is tried before the user-namespace
form); only the service prefers the user namespace, because it
runs as a non-root user.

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
  `converter-temp/`, which carries the calling company's id.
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
  portal upload, a not-accepted upload, as a direct scan refusal is,
  and likewise for an attachment on a portal message reply).
- `busy` or `unavailable`, or the service being down: the file is
  refused with "try again in a few minutes" and nothing is filed.
  A portal upload records no not-accepted upload in this case and
  does not count against the vendor's daily limit. An email is
  kept, and the attachment is recorded as not read because the
  converter was unavailable, telling the reader to upload it
  again; resending the same message is answered as already here
  and does not retry it, so the original is not stored again.
- `timed_out` past the limit or `failed`: the file is refused (a
  portal upload records it as not accepted, as a scan refusal is).
  The conversion is skipped in preview, but a preview with
  no converter configured is refused, so it never succeeds where the
  commit must fail.

The original the service reads is a temporary copy under
`converter-temp/{org}/`, never the content-addressed key a
document row points at, so a file that has not been scanned is
never at a key a row could reference. Both temporary objects, the
original and the PDF, are deleted on every outcome; each removal
gives up after ten seconds. Only after `converted` verifies does
Payvy file the original under its own hash. If Payvy is killed between the service
uploading the PDF and Payvy deleting it, one temporary object
can be left behind; the storage layer cannot list objects, so
Payvy cannot sweep them itself. Put a bucket lifecycle rule on
the prefix `converter-temp/` (expire objects after one day) to
clear those leftovers. Temporary keys sit under that one
top-level prefix, apart from every company's documents under
`orgs/`, precisely so that one rule can cover them: lifecycle
rules match a key prefix, and a rule on `orgs/` would expire
documents. Never write such a rule on a broader prefix.

Payvy never reads an unbounded answer back: the PDF is fetched
with a streaming size cap at the normal document limit (a larger
declared length is refused before reading), and the verdict body
is capped at 8 KB.

Deploying the service and setting the token are operator steps: build
the image (`GITHUB_TOKEN=$(gh auth token) docker build --secret id=github_token,env=GITHUB_TOKEN -f Dockerfile.converter -t payvy-converter .`
while `VisiOffice/visiwrite` is private; once public, `docker build -f Dockerfile.converter -t payvy-converter .`
works without a secret), run it where the Payvy server can reach it,
give both the same token, and set `PAYVY_OFFICE_CONVERTER_URL` and
`PAYVY_OFFICE_CONVERTER_TOKEN` on the server. The local backend
(`PAYVY_OFFICE_VWRITE=/usr/local/bin/vwrite` for `.docx` and
`PAYVY_OFFICE_CONVERTER=/usr/bin/soffice` for `.xlsx`) stays for
self-hosters who prefer one box; the server image carries neither
binary.

## Known gaps (`vwrite`)

Word (`.docx`) conversion uses `vwrite` `v0.2.2`. Known differences from
LibreOffice:

- **Damaged pictures:** a picture that does not decode (for example a
  truncated JPEG logo), or one over 20 MiB or with absurd dimensions, is
  left out and the rest of the invoice converts. vwrite records it as an
  `image_dropped` loss. A file
  whose pictures together exceed 200 MiB, or that has more than 2,000
  pictures, is still refused (`max_total_image_bytes`, `max_images`).
- **Floating tables:** tables Word pins to a spot on the page (common in
  invoice headers) are placed where Word puts them, but body text does
  not flow beside them yet; it moves below. A floating table that can't
  be placed (in a header or footer, or taller than the page) is kept
  inline and recorded as a `floating_table_inlined` loss.
- **Fonts:** there are no CJK, Indic or Thai fonts bundled, so text in
  those scripts shows as missing glyphs.
- **Cropping:** picture cropping is ignored.

Scanning PDFs and images from the portal still uses
`PAYVY_CLAMAV_ADDR` directly on the Payvy server; routing those
through this service too is a separate change.
