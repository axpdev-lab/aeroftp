# Community Benchmark

> _Last updated: 2026-06-28_

Help AeroFTP build a real-world protocol comparison dataset without giving up
your privacy.

## Why this matters

When we say "protocol X is faster than protocol Y on provider Z", we want that
claim to be defensible. AeroFTP is developed and tested from a limited number of
connections, regions, operating systems, and provider accounts. That is not a
credible basis for a public protocol comparison page.

Speed and latency depend on your ISP, your distance from the provider region,
the time of day, the protocol stack, TLS handshake cost, provider throttling,
MTU, and local machine load. One developer cannot cover that space.

The Community Benchmark is our answer: a standard CLI command that any user can
run locally, against their own saved AeroFTP profiles, producing a sanitized JSON
report they can review and submit manually.

The goal is a public comparison page backed by community measurements, with
median, p95, standard deviation, sample counts, and honest caveats. Not marketing
claims. Not one fiber line in one country.

## What you run

The command is:

```bash
aeroftp-cli --profile "My Server" benchmark quick
```

The benchmark uses your existing saved profile. AeroFTP resolves credentials
from the encrypted vault internally. You never paste passwords or tokens into
the command line.

For a shareable report:

```bash
aeroftp-cli --profile "My Server" benchmark standard --consent-publish --report benchmark.json
```

`--consent-publish` does not upload anything automatically. It prints a
paste-ready JSON block that you can submit through GitHub after reviewing the
result.

## Benchmark Levels

| Level | Approximate time | Default payloads | Runs | Operations |
| ----- | ---------------- | ---------------- | ---- | ---------- |
| `quick` | About 30 seconds | 10 MB | 1 | upload, download, latency |
| `standard` | About 5 minutes | 1 MB, 100 MB, 1 GB | 3 plus warm-up | upload, download, latency, list, stat, delete |
| `deep` | About 30 minutes | 1 MB, 10 MB, 100 MB, 1 GB, 5 GB | 5 plus warm-up | upload, download, latency, list, stat, delete |
| `custom` | You decide | configurable | configurable | configurable |

The actual duration depends on provider rate limits and your connection.

## Examples

Run the fastest local check:

```bash
aeroftp-cli --profile "SFTP Lab" benchmark quick
```

Write a private JSON report for your own archive:

```bash
aeroftp-cli --profile "SFTP Lab" benchmark quick --report ./bench-sftp.json
```

Prepare a community submission:

```bash
aeroftp-cli --profile "SFTP Lab" benchmark standard --consent-publish --report ./bench-sftp.json
```

Hide the provider hint as well:

```bash
aeroftp-cli --profile "SFTP Lab" benchmark standard --consent-publish --anonymize-extra
```

Run a small custom test:

```bash
aeroftp-cli --profile "SFTP Lab" benchmark custom --sizes 1M,10M --runs 2 --operations upload,download
```

Compare several saved profiles in one run (prints a combined comparison table):

```bash
aeroftp-cli benchmark standard --compare "S3 Backblaze,SFTP Lab,WebDAV Nextcloud"
```

Use `-i` to type the profiles interactively, or `--tui` for a full-screen
checklist.

Benchmark everything you have saved, with no list to type and no checklist to
tick:

```bash
aeroftp-cli benchmark standard --all-profiles
```

`--all-profiles` (also spelled `--all`) is the whole-vault selection; profiles
that fail to connect are reported as skipped, not fatal. It pairs with
`--all-protocols`, which expands each selected profile into one run per
transport mode its provider offers, so the two together measure every account
over every surface:

```bash
aeroftp-cli benchmark standard --all-profiles --all-protocols
```

A mode with credentials of its own (Filen, FileLu) runs on the credentials the
profile keeps for it: in the GUI, open the profile, switch it to that mode with
"Remember credentials for every protocol of this account" on, and enter them
once. A mode with no credentials saved, or whose endpoint cannot be resolved,
is listed as skipped with what to do, never measured as zero; when another
saved profile is already in that mode, the skip names it so you can add it with
`--compare`, or says that the mode is measured by it when it is already in the
same run.

Run only metadata operations:

```bash
aeroftp-cli --profile "SFTP Lab" benchmark custom --sizes 1M --runs 1 --operations list,stat,delete
```

Run a many-small-files workload (a separate axis: this is where per-file
overhead dominates and S3 typically beats WebDAV and FTP):

```bash
aeroftp-cli --profile "SFTP Lab" benchmark --file-count 1000 --file-size 64K
```

This runs `upload-all`, `list-dir`, `stat-all`, `download-all`, and `delete-all`,
each reporting `files_per_second` and per-file latency. On its own it replaces
the single-file size sweep; add explicit `--sizes` to run both. It is never
averaged into the single-file numbers, and its files per second count the time
spent in the provider calls only, not the time spent preparing each file.

## What Happens Remotely

Without `--test-root-prefix`, the benchmark creates temporary files under the
profile's configured remote base path (with a prefix, under that prefix
instead):

```text
aeroftp-bench/<random-report-id>/
```

That layout is used on FTP, FTPS and SFTP, where the server itself refuses to
remove a folder that is not empty. On every other provider (WebDAV, the cloud
APIs, MEGA, the encrypted and compressed overlays) the run works in one folder
of its own instead, directly under the base path, and never touches a shared
`aeroftp-bench` folder:

```text
aeroftp-bench-<random-report-id>/
```

It uploads test payloads, downloads them back, measures metadata operations when
enabled, and then removes the temporary benchmark directory.

Use a non-critical test profile if you are running `standard` or `deep` on a
free-tier provider. The CLI keeps the operation surface small, but provider rate
limits are controlled by the provider.

After a run, the scratch base directory is removed when it is empty. With
`--test-root-prefix`, the folders of the prefix that the run itself created
(they did not exist before it) are removed too, deepest first and only when
empty, on FTP, FTPS and SFTP, whose servers remove a folder only while it is
empty; a folder that was already there is never touched. On the other
providers, and behind an encrypted overlay, the benchmark cannot confirm that a
removal takes only an empty folder (many keep a trash or list a folder before
they delete it), so those prefix folders stay even after a clean run, and the
report names each of them in a note. The benchmark creates the parent folders
it needs first, one request each, and then asks for the run folder, which fixes
pCloud WebDAV refusing a nested collection whose parent did not yet exist. If a
later request fails, the folders made before it may remain, and the report
names them.

Cleanup also runs when the run stops early. Ctrl+C stops the benchmark after
its current step, removes the scratch folder and exits with 130 (a second
Ctrl+C quits at once, without cleanup). `--profile-timeout` ends every
provider call at the deadline, so a server that stops answering cannot hold the
run past it; the run then keeps what it measured, cleans up (each cleanup step
has its own two-minute bound) and exits with 8.

On providers whose delete is a soft delete, the run folder is also purged from
the trash where the provider allows it. pCloud does not allow it through an
OAuth login, OneDrive Personal does not expose its recycle bin through
Microsoft Graph, Koofr is not supported yet, and on Google Drive the run
folder stays in the trash because Drive's delete takes no precondition, so a
folder another client restored in the meantime would be deleted with
everything in it; in those cases the report
carries a note (not an error) saying that the folder was deleted and stays in
the provider's trash, and where to empty it. Dropbox purges only with the
`files.permanent_delete` permission granted at authorization; without it the
report says to reconnect Dropbox once. A purge that was attempted and failed is
still reported as an error.

## Reading the run

A few presentation details make multi-profile runs easier to read:

- The per-profile header, the profile pickers and the comparison tables carry a
  **Server** column and a **Protocol** column. Server answers *who and where*
  (`Koofr`, `TAB.DIGITAL`, `MEGA`), Protocol answers *how* (`WebDAV`, `SFTP`,
  `S3`, `OAuth 2.0`, `REST API`). The two never repeat each other: a profile
  that is a plain transport aimed at a host of your own reads `Custom / WebDAV`,
  not `WebDAV / WebDAV`, and a preconfigured Koofr profile connected over
  WebDAV reads `Koofr / WebDAV`.
- The one-line `Benchmark complete:` summary quotes its values
  (`server="Koofr" protocol="REST API"`), because several of them contain a
  space. The escaping is JSON string escaping, so any JSON reader can unquote
  it. For anything beyond a glance, use `--json`, which is the machine-readable
  form.
- A public-IP fairness snapshot flags a run as not-comparable if your public IP
  changed mid-sweep (for example, the connection dropped and reconnected on a
  different address), since that breaks the apples-to-apples comparison.
- Multi-profile runs show `[k/N]` progress per profile, plus the per-operation
  run `k/N` within each profile. Every progress line starts with the time since
  the command started (`[2m 05s]`), and the run ends with `Total time:`.
- Durations read in hours, minutes and seconds (`1h 02m 05s`, `2m 05s`,
  `42s`, `4.2s`); latency stays in milliseconds. `--json` keeps its `_ms`
  fields.
- A parallel-download fallback (`parallel download unavailable: ...`) is
  listed once, under the profile it happened on.
- A profile that has no OAuth authorization is skipped with its name and the
  `aeroftp-cli profile-auth` command that authorizes it; a benchmark never
  starts a browser authorization nor prints an authorization URL.
- On a Yandex endpoint error, or a Yandex run that timed out, the output adds
  a region hint.
- The connection-type field is clarified as downstream Mbps.

### Latency and signal bars

Every level measures latency: five `stat` round trips on the file the run just
uploaded, after one untimed request that may open a connection or warm a cache.
A metadata round trip is what a sync of many small changes waits on, so a
service can be fast for 10 MB files and still slow for notes that change every
few minutes.

The report shows the median round trip as signal bars, like a phone's: four
bars up to 80 ms, three up to 200 ms, two up to 500 ms, one up to 1.5 s, none
above. A service whose slow requests stray more than its median (p95 above
twice the median) loses one bar. The bars describe the service from your
network, not the service in general.

A local bridge (MEGAcmd, Filen Desktop, any profile aimed at `localhost` or
`127.0.0.1`) gets no bars: its round trip ends on your machine, so it measures
the bridge, not the service behind it. The native MEGA client gets none
either: it keeps the account's tree in memory and answers `stat` from it, so
its round trip never leaves your machine.

The time to open the session (DNS, TCP, TLS and the login) is reported as a
`connect` row.

### Comparison and recommendations

The comparison table shows latency next to upload and download throughput, at
the largest payload size of the run. Below it, two short tables say what the
figures mean for you:

- **From this network**: the most responsive service (lowest latency, for
  frequent syncs of small changes), the fastest for backups (upload) and the
  fastest for restores (download).
- **Best protocol per service**: for a service measured over two or more
  protocols (for example Koofr over its REST API and WebDAV, or MEGA over its
  REST API and MEGAcmd), which protocol did best at latency, upload and
  download.

There is no single recommended protocol for everybody: it depends on where you
are, your line and your account. The recommendation comes from your own run.

### Exit codes and skipped profiles

| Code | Meaning |
| ---- | ------- |
| 0 | Every measured operation succeeded |
| 4 | A measured operation failed, or in a comparison some profiles were measured and others failed |
| 8 | The profile timeout ended the run; what was measured is in the report |
| 130 | Stopped with Ctrl+C |

A profile that cannot be benchmarked (authentication refused, scratch folder
not creatable) is listed under `Skipped` with the reason, and a `skipped
<profile>: <reason>` line is written to stderr in every output format.
`--report` and `--consent-publish` work with `--compare`, `--all` and the
pickers too: they write and print the whole comparison as one JSON array.

## Report Format

Reports use schema version 1. The authoritative field set is the serialized
`BenchmarkReport` struct in `src-tauri/src/community_benchmark/mod.rs`, but
contributors do not need to read the full spec.

At a high level, each report contains:

| Section | Meaning |
| ------- | ------- |
| `schema_version` | Always `1` for the current format |
| `report_id` | Random UUID used to deduplicate accidental double submissions |
| `generated_at` | UTC timestamp rounded to the hour |
| `cli` | AeroFTP CLI version, build target, Rust compiler when available |
| `level` | `quick`, `standard`, `deep`, or `custom` |
| `environment` | Coarse OS, architecture, CPU class, and time-of-day bucket |
| `consent` | Whether publish mode and extra anonymization were enabled |
| `results` | One entry per protocol, operation, and payload size |
| `summary` | Total runs, total bytes, duration, and warnings |
| `signal` | Median and jitter of the latency probe, its signal bars, and whether the endpoint is a local bridge |

Each result entry records:

| Field | Meaning |
| ----- | ------- |
| `protocol` | Protocol family, for example `SFTP`, `WebDAV`, `S3`, `Google Drive` |
| `provider_hint` | Coarse provider hint, or `null` with `--anonymize-extra` |
| `operation` | Single-file: `upload`, `download`, `list`, `stat`, `delete`. Round trips: `connect`, `latency`. Many-files: `upload-all`, `download-all`, `list-dir`, `stat-all`, `delete-all` |
| `payload_size_bytes` | Payload size for that measurement (per-file size for the many-files axis) |
| `runs` | Number of measured runs, excluding warm-up (files processed for the many-files axis). `0` means the operation was attempted and failed |
| `file_count` | Many-files axis only: number of files exercised by the batch operation |
| `files_per_second` | Many-files axis only: throughput in files/second over the whole batch |
| `throughput_mbps` | p50, p95, stddev, min, max for transfer operations |
| `latency_ms` | p50, p95, stddev, min, max for operation latency (per-file latency on the many-files axis; p50 is the median per-file time) |
| `errors` | Transient and fatal operation counts |
| `raw_runs` | Per-run measurements so aggregation can be recomputed |

The schema intentionally does not report arithmetic mean. Mean is too easy to
distort on long-tail network measurements. The public comparison will use
median, p95, standard deviation, sample count, and outlier filtering.

## Privacy Model

The benchmark is designed so useful performance data can be shared without
revealing account details.

| Collected | Never collected |
| --------- | --------------- |
| Protocol family | Passwords, access keys, refresh tokens, OAuth secrets |
| Coarse provider hint, unless `--anonymize-extra` is used | Hostnames, IP addresses, MAC addresses |
| Payload size and operation type | Bucket names, drive names, container names |
| Throughput and latency statistics | Paths, directories, filenames |
| AeroFTP CLI version and build target | Usernames, emails, account IDs |
| OS family and CPU class | Exact CPU model, exact OS version, kernel |
| Time-of-day bucket | Exact timestamp, city, postal code |
| Optional coarse region selected in the GitHub Issue form | Local network topology |

The CLI replaces the run's remote paths (the profile's start path and the
scratch folders) with placeholders such as `<run-folder>`, then substitutes
URLs, IPv4 and IPv6 addresses, email addresses, local user folders and common
credential prefixes, wherever they appear, provider error messages included.
A final sweep checks the result: if any of those patterns is still there, it
refuses to write the report.

To detect a network change during the run, the benchmark asks
`api.ipify.org` for your public IP at the start and at the end. The address is
only compared on your machine and never written to the report; if the request
fails, the check is skipped.

If the CLI has to choose between producing a useful report and avoiding a leak,
it must avoid the leak.

## Extra Anonymization

Use:

```bash
aeroftp-cli --profile "My Server" benchmark standard --consent-publish --anonymize-extra
```

With `--anonymize-extra`, the report replaces `provider_hint` with `null` and
stores only a short per-report hash. This lets maintainers group results within
one submission without showing which provider you used.

This is useful if you want to contribute measurements but do not want the public
Issue to reveal "this account tested S3" or "this account tested WebDAV".

## How To Submit

1. Update to the AeroFTP release that includes `aeroftp-cli benchmark`.
2. Pick a saved profile you are comfortable testing.
3. Run:

```bash
aeroftp-cli --profile "My Server" benchmark standard --consent-publish --report benchmark.json
```

4. Review the JSON if you want.
5. Open the benchmark report Issue template:

```text
https://github.com/axpdev-lab/aeroftp/issues/new?template=benchmark-report.yml
```

6. Paste the block between `BEGIN BENCHMARK REPORT` and `END BENCHMARK REPORT`.
7. Select a coarse region and connection type.
8. Submit.

Please do not hand-edit the JSON. If something looks wrong, open a normal bug
report and attach the exact CLI error instead.

## What We Do With Reports

Maintainers will manually validate early submissions, check the schema version,
deduplicate accidental repeats by `report_id`, and aggregate compatible results.

The first public output will be a docs page under:

```text
https://docs.aeroftp.app/test-reports/
```

The page will report results in cautious language, for example:

```text
In the community dataset for SFTP uploads, N=18, median throughput was X Mbps
and p95 latency was Y ms across Z coarse regions.
```

It will not claim universal winners from a small sample.

## Bias And Limitations

This dataset is voluntary. That means it has selection bias.

People who run benchmarks often have better-than-average connections, newer
machines, more technical confidence, and a higher chance of using fiber or data
center links. The published comparison page will say that clearly.

We especially value reports from:

- slow or metered connections
- mobile and 4G/5G connections
- corporate proxies
- rural links
- regions far from provider data centers
- self-hosted WebDAV, SFTP, FTP, and FTPS servers

Those reports make the dataset more honest.

## Phase Gate

This project deliberately starts small.

Phase 1 uses manual GitHub Issue submissions and manual aggregation. There is no
automatic upload endpoint and no live dashboard.

If the community submits fewer than 10 usable reports in the 2 months after the
benchmark release, we will close the initiative as `wontfix` and publish a
manual qualitative protocol comparison instead.

If 10 or more useful reports arrive, Phase 2 can open with a dedicated
submission endpoint, static dashboard, filters, and automated aggregation.

That gate prevents us from maintaining empty infrastructure.

## Good Benchmark Hygiene

- Close large downloads, cloud sync clients, video calls, and game launchers.
- Avoid running `standard` or `deep` during a provider outage.
- If possible, run the same profile at different times of day and submit each
  report separately.
- Prefer real saved profiles over synthetic local-only endpoints.
- Use `quick` first if you are unsure about quota or rate limits.
- Use `standard` for the most useful community submission.
- Use `deep` only on non-critical accounts with enough bandwidth and quota.

## Troubleshooting

If the command says the report failed sanitization, do not bypass it. Open a bug
report and include the error message. The sweep is intentionally strict.

If cleanup fails, the report names the leftover run folder in its warnings:
`aeroftp-bench/<id>/` or `aeroftp-bench-<id>/` under the profile's base path,
or the run folder under your `--test-root-prefix`. Check that the named path is
the one you expect and holds only the benchmark's own files before you remove
it: its `payload-*` files and, after a `--file-count` run, a `manyfiles/`
folder of `f<number>-<id>` files. Leave anything else in it alone. Running the benchmark again
does not need it gone: every run uses a new id, and so a new folder. Remove
the shared `aeroftp-bench/` folder itself only when it is empty: other run
folders may still be in it. The report also
names, in its notes, the folders of your `--test-root-prefix` that the run
created and left on a provider where it cannot confirm an empty-only removal:
check that each one is a folder you did not have before the run and that it is
empty, then remove it, deepest first.

A folder already at the run's own unique path before the run started was not
made by it: the run writes nothing there and removes nothing, and you should
leave it alone. A run folder the benchmark could not identify (its identity
could not be read, or another client put a folder at its path during the run)
and a folder that was at the run folder's path again after a stop are also left
alone and named rather than removed by path, also when it is empty. File names such as `payload-*` or
`manyfiles/` do not prove who made a folder or what is in it: remove such a
folder only if you can confirm by other means (the provider's activity log, or
knowing that nothing else writes there) that this run created it and
everything it holds. Otherwise leave it in place and run the benchmark again,
which uses a new folder.

If a provider returns rate-limit or quota errors, retry later with `quick` or a
smaller custom run:

```bash
aeroftp-cli --profile "My Server" benchmark custom --sizes 1M,10M --runs 1 --operations upload,download
```

If authentication fails, re-authorize the saved profile in AeroFTP first. The
benchmark does not ask for credentials and does not accept credentials on the
command line.
