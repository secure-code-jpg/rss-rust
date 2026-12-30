# Concurrent refresh measurements

The global limit is 50. A slot becomes available when its result is handled.
A quick response can free a slot before the reader reaches the limit. The
single-host test in `tests/isolation.rs` holds 50 requests open at once and
checks that the launcher rejects an extra job.

## Step 7 on-device check

The maintainer reported successful normal refreshes and responsive interactive
use with the v1.2.0 Flatpak. The sandbox self-check passed for all five roles.
Landlock scoped abstract host sockets and SELinux remained enforcing.

The reader had roughly 40 subscriptions. The maintainer timed each setting
once using keyboard and mouse input, so the elapsed times are too imprecise
to estimate a speedup. GPU activity was unreported.

| Logical CPUs | Approximate manual interval | CPU time | Peak cgroup memory | Idle memory before / after |
|---|---:|---:|---:|---:|
| 1 | ~6 s | 2.681 s | 149.9 MiB | 51.0 / 72.5 MiB |
| 2 | ~4–5 s | 2.609 s | 159.2 MiB | 51.5 / 68.4 MiB |

The [helper](tools/plain-rss-step7.py) measures the whole app cgroup.
Its peak includes charged file cache since launch. The headless tests below
use a different memory metric. The helper showed 0.00% idle CPU in its
three-second samples. A separate desktop observation showed roughly 60 MB
and 0.1–0.2% idle CPU. See the [repeat procedure](SECUREBLUE.md#5-compare-one-and-two-logical-cpus).

**CPU placement.** The two-CPU run used logical CPUs 0 and 2. Linux listed
both in `cpu_core`, and `lscpu` mapped them to distinct physical cores on
the same socket. The existing policy of selecting the first two allowed
CPUs therefore used two performance cores on this machine. Keep the
two-CPU limit without hard-coding IDs. Other systems can number cores
differently.

## Cache, painting and parser memory

Temporary headless harnesses compared the locked release code at `66602be`
with the optimizations on an AMD Linux VM. Timings are medians of 21
alternating pairs on one logical CPU.

| Workload | Before | After |
|---|---:|---:|
| Cache update, ASCII | 9.72 ms | 5.56 ms |
| Cache update, mixed Unicode | 13.55 ms | 9.02 ms |
| Software paint, dark theme at 1× | 13.26 ms | 6.76 ms |
| Software paint, dark theme at 1.5× | 14.44 ms | 8.40 ms |

The cache test decoded, validated, migrated, refreshed, revalidated and
serialized 40 feeds with 20 articles of 2 KiB each. IDs were stable and
there were no deletions. Output bytes matched. Timing excludes disk and
network I/O. The painter drew a synthetic 1280 × 800 reader layout from
prepared meshes. Across both themes, scales and fullscreen modes, pixel
values differed by at most one level per color channel. These timings
exclude layout and Wayland presentation.

Seven alternating pairs of isolated loopback requests returned identical
articles and left no workers running. With 20 articles in a 41 KiB feed,
median sampled peak anonymous RAM across the supervisor and its children
was about 2.4 MiB in both builds. Padding the XML to 4 MiB with whitespace
raised the peaks to 17.6 MiB before and 13.7 MiB after releasing the
launcher's input buffer early. Sampling can miss brief peaks.

## Short follow-up with 40 local feeds

A temporary headless release harness used the v1.2.0 refresh code on an AMD
VM with a two-CPU quota. Each feed served 20 gzip-compressed articles of
about 2 KiB each. The reader timed the refresh through applying the results,
including cache writes. Each full-download case ran once against loopback.

| Full download | Logical CPUs | Elapsed |
|---|---:|---:|
| HTTP | 2 | 0.31 s |
| HTTPS, 153 certificates in trust bundle | 1 | 1.70 s |
| HTTPS, same bundle | 2 | 0.88 s |
| HTTPS, fixture CA alone | 2 | 0.88 s |

**TLS.** The smaller trust bundle showed no clear gain. The HTTP reference
helps isolate transport overhead. Keep certificate verification, the TLS
provider and single-use workers unchanged.

**Memory.** In the two-CPU HTTPS session with the larger bundle, three
further refreshes each received 40 HTTP 304 responses. Summed idle anonymous
resident memory for the reader, supervisor and launcher was 2,324 KiB after
the full refresh, then 2,336, 2,376 and 2,376 KiB. No disposable workers
remained at these samples. The check preserved read status and cleared New.
This short run excludes rendering and cannot explain the desktop cgroup
increase or rule out longer-term growth.

## HTTPS and cached refreshes

The headless release test refreshed 30 approved loopback HTTPS feeds with
20 articles each. Each run reopened a populated disk cache, checked article
identity and read status, and confirmed that New flags cleared. The server
returned gzip bodies on full requests and HTTP 304 for matching ETags.
The limit was 50 throughout. Timing included scheduling, downloading,
parsing where needed, cache writes and applying the results.

These are medians of five runs per case in shuffled order on an AMD Linux VM
with a two-CPU quota. CPU time includes process startup and shutdown. Peak
anonymous memory sums the process group at roughly 12 ms intervals and can
miss short peaks. The earlier build used the fetch path at `a8b9a4d`.

| Text per article | Build | Logical CPUs | Elapsed | Total CPU | Peak anonymous RAM | Body bytes |
|---|---|---:|---:|---:|---:|---:|
| 2 KiB | Earlier | 1 | 1.380 s | 1.364 s | 12.6 MiB | 302,866 |
| 2 KiB | Conditional | 1 | 1.251 s | 1.261 s | 12.3 MiB | 0 |
| 2 KiB | Conditional | 2 | 0.780 s | 1.409 s | 12.6 MiB | 0 |
| 10 KiB | Earlier | 1 | 1.398 s | 1.418 s | 12.9 MiB | 1,387,976 |
| 10 KiB | Conditional | 1 | 1.267 s | 1.281 s | 12.3 MiB | 0 |
| 10 KiB | Conditional | 2 | 0.705 s | 1.298 s | 13.0 MiB | 0 |

Most elapsed time savings came from letting isolated workers run on two
logical CPUs. CPU time rose about 3% for the smaller workload and fell
about 8% for the larger one. All 30 unchanged feeds avoided body transfers.
A separate mixed run for each size returned 10 full bodies and 20 HTTP 304
responses. Headers, the TLS handshake and the cost of starting a disposable
downloader still apply to every HTTPS feed. Local results exclude public
network latency, the Wayland window and the maintainer's Intel hardware.

### Full downloads

The release supervisor also fetched all 30 bodies with 2 KiB articles,
without the reader or disk cache. Each timing ends at the last parsed reply.
The ceiling was 50. Immediate results use five runs and delayed results use
three.

| Local server | Earlier | Updated |
|---|---:|---:|
| HTTP | 0.181 s | 0.154 s |
| HTTPS | 1.220 s | 0.686 s |
| HTTPS with 80 ms delay | 1.341 s | 0.772 s |

With one job at a time the updated build took 3.802 s on delayed HTTPS.
Across 25 independent processes the median HTTPS downloader used 36.6 ms
of CPU, close to the earlier 37.0 ms. The batch gains come from overlapping
work. The TLS provider, certificate checks and single-use workers remain
in place.

## Earlier HTTP benchmark method

The table columns are upper bounds on outstanding jobs in a local test client.
There is no concurrency setting in the app. Each cell is the median of three
50-feed batches in randomized order, using the same locked release binary on
x86-64 Linux with a two-CPU quota. That build pinned its processes to a single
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
