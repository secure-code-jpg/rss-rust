# Concurrent refresh measurements

The global limit is 50. A slot becomes available when its result is handled.
A quick response can free a slot before the reader reaches the limit. The
single-host test in `tests/isolation.rs` holds 50 requests open at once and
checks that the launcher rejects an extra job.

## Method

The table columns are upper bounds on outstanding jobs in a local test client.
There is no concurrency setting in the app. Each cell is the median of three
50-feed batches in randomized order, using the same locked release binary on
x86-64 Linux with a two-CPU quota. Plain RSS pins its processes to a single
logical CPU. All 3,600 responses matched the expected article and slot.

The client starts a fresh `plain-rss --fetch-supervisor` per batch, sends
approved loopback URLs, fills vacant slots and collects replies until empty.
It measures from the first request through the final parsed reply, excluding
UI, disk cache, public DNS and TLS. CPU time includes startup and shutdown of
the supervisor and its descendants. Memory samples use Linux process status
at roughly 5 ms intervals. Summed RSS counts shared pages repeatedly. The
anonymous memory figures help distinguish private allocations. Short peaks
may fall between samples.

- **Fast** returns one RSS item immediately.
- **Delayed** adds 80 ms to each request.
- **Mixed** adds 200 ms to every fifth request and 10 ms to the others.
- **Large** adds 1 MiB of XML whitespace per feed, with no delay.

## Results for `db4dad4`

### Elapsed time in seconds

| Workload | 1 | 4 | 8 | 16 | 32 | 50 |
|---|---:|---:|---:|---:|---:|---:|
| Fast | 0.290 | 0.277 | 0.319 | 0.263 | 0.257 | 0.263 |
| Delayed | 4.631 | 1.191 | 0.635 | 0.401 | 0.352 | 0.351 |
| Mixed | 2.784 | 0.790 | 0.507 | 0.478 | 0.433 | 0.424 |
| Large | 0.584 | 0.527 | 0.452 | 0.455 | 0.511 | 0.510 |

### Process tree CPU time in seconds

| Workload | 1 | 4 | 8 | 16 | 32 | 50 |
|---|---:|---:|---:|---:|---:|---:|
| Fast | 0.263 | 0.268 | 0.306 | 0.256 | 0.249 | 0.257 |
| Delayed | 0.522 | 0.379 | 0.316 | 0.344 | 0.307 | 0.306 |
| Mixed | 0.341 | 0.340 | 0.320 | 0.310 | 0.273 | 0.278 |
| Large | 0.453 | 0.513 | 0.440 | 0.447 | 0.491 | 0.503 |

### Peak summed resident memory in MiB

| Workload | 1 | 4 | 8 | 16 | 32 | 50 |
|---|---:|---:|---:|---:|---:|---:|
| Fast | 14.1 | 18.2 | 20.3 | 19.0 | 19.8 | 17.4 |
| Delayed | 14.3 | 31.9 | 54.6 | 99.0 | 110.4 | 107.1 |
| Mixed | 14.2 | 31.7 | 54.3 | 63.4 | 71.6 | 75.8 |
| Large | 17.4 | 32.9 | 32.4 | 24.7 | 32.6 | 32.1 |

### Peak summed anonymous memory in MiB

| Workload | 1 | 4 | 8 | 16 | 32 | 50 |
|---|---:|---:|---:|---:|---:|---:|
| Fast | 2.6 | 3.3 | 3.8 | 3.4 | 3.5 | 3.3 |
| Delayed | 2.6 | 6.2 | 10.8 | 19.7 | 22.1 | 21.7 |
| Mixed | 2.6 | 6.1 | 10.8 | 12.4 | 14.3 | 15.4 |
| Large | 6.0 | 11.9 | 11.9 | 9.1 | 11.9 | 11.9 |

## Decisions

At the 50-job ceiling the delayed case was 13.2 times as fast as one slot,
and mixed latency was 6.6 times as fast. The fastest limit varied by workload.
The large case used 0.503 seconds of CPU at 50 slots, up from 0.453 at one.
The delayed case reached a median of 16 simultaneous HTTP connections at the
50-slot limit because some requests finished before the others started.

Before the dependency update we compared two alternatives against `bba9685`
using alternating build order at the 50-slot limit.
Combining writes reduced system calls, but three of four median times were
higher across five pairs per workload. Reading frame headers in one call
where possible saved about 190 reads per fast batch in a trace. Across
14 pairs per workload, median time improved by 9 ms for delayed feeds and
10 ms for large feeds, but increased by 21 ms for fast feeds and 30 ms for
mixed feeds. Neither change produced a consistent improvement. The original
framing and all sandbox checks remain in place.

## Isolation and cleanup checks

A loopback server held all 50 connections open. At that point the 50
downloaders, supervisor and launcher used 59.9 MiB of anonymous memory and
296.2 MiB of summed RSS. Closing the supervisor input left no child processes.
A separate run confirmed that a dropped connection affected only its own
slot and that the launcher reaped a stalled downloader and could reuse its
slot.

One supervisor handled 12 more batches of 50 feeds, cycling through all four
workloads. Only the supervisor and launcher remained between batches. After
the first large batch, their combined idle RSS varied by 4 KiB around 9.5 MiB,
including about 2.5 MiB anonymous. No processes remained after shutdown.

A headless reader run sent 199 loopback requests. Two failures were retried,
an unapproved local feed stayed skipped, and selecting a different feed during
refresh preserved the correct article and title. Stopping with 50 of 74 feeds
active finished those 50 and left 24 unstarted. This exercised the reader with
a test event receiver. The Wayland window was not exercised.

The release accepted a test certificate only with its test root installed for
the worker. It rejected an HTTPS downgrade and a local redirect outside the
approved origin. Plain and gzip fixtures accepted a 4 MiB XML body and
rejected an extra byte. The checks also covered script and media filtering,
DTD rejection, and separation of article and feed permissions.

The kernel reported seccomp filtering, no effective capabilities and
`NoNewPrivs` for the worker roles and the headless reader. The sandbox
self-check passed. Optional Landlock scoping of abstract Unix sockets was
unavailable on this host. These checks cover the tested configuration only.
