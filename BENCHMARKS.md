# Concurrent refresh measurements

The global limit is 50. A slot becomes available when its result is handled.
A quick response can free a slot before the reader reaches the limit. The
single-host test in `tests/isolation.rs` holds 50 requests open at once and
checks that the launcher rejects an extra job.

## Method

The table columns are upper bounds on outstanding jobs in a local test client.
There is no concurrency setting in the app. Each cell is the median of three
50-feed batches in randomized order, using the same locked release binary on
x86-64 Linux with a two-CPU quota. All 3,600 responses matched the expected
article and slot.

The client starts a fresh `plain-rss --fetch-supervisor` per batch, sends
approved loopback URLs, fills vacant slots and collects replies until empty.
It measures from the first request through the final parsed reply, excluding
UI, disk cache, public DNS and TLS. CPU time includes startup and shutdown of
the supervisor and its descendants. Memory samples use Linux process status
at roughly 5 ms intervals. Summed RSS counts shared pages repeatedly. The
anonymous column set helps distinguish private allocations. Short peaks may
fall between samples.

- **Fast** returns one RSS item immediately.
- **Delayed** adds 80 ms to each request.
- **Mixed** adds 200 ms to every fifth request and 10 ms to the others.
- **Large** adds 1 MiB of XML whitespace per feed, with no delay.

## Results for `bba9685`

### Elapsed time in seconds

| Workload | 1 | 4 | 8 | 16 | 32 | 50 |
|---|---:|---:|---:|---:|---:|---:|
| Fast | 0.298 | 0.266 | 0.215 | 0.239 | 0.265 | 0.258 |
| Delayed | 4.449 | 1.163 | 0.619 | 0.360 | 0.306 | 0.368 |
| Mixed | 2.817 | 0.790 | 0.482 | 0.443 | 0.448 | 0.434 |
| Large | 0.504 | 0.470 | 0.452 | 0.439 | 0.423 | 0.449 |

### Process tree CPU time in seconds

| Workload | 1 | 4 | 8 | 16 | 32 | 50 |
|---|---:|---:|---:|---:|---:|---:|
| Fast | 0.274 | 0.261 | 0.210 | 0.234 | 0.258 | 0.250 |
| Delayed | 0.395 | 0.293 | 0.307 | 0.259 | 0.267 | 0.320 |
| Mixed | 0.368 | 0.293 | 0.257 | 0.287 | 0.285 | 0.271 |
| Large | 0.423 | 0.461 | 0.426 | 0.430 | 0.410 | 0.427 |

### Peak summed resident memory in MiB

| Workload | 1 | 4 | 8 | 16 | 32 | 50 |
|---|---:|---:|---:|---:|---:|---:|
| Fast | 13.3 | 18.0 | 18.9 | 18.2 | 17.9 | 16.3 |
| Delayed | 13.5 | 29.9 | 52.0 | 95.5 | 124.3 | 113.5 |
| Mixed | 13.3 | 29.9 | 51.8 | 69.2 | 67.5 | 72.1 |
| Large | 16.3 | 30.7 | 31.3 | 30.7 | 30.5 | 23.9 |

### Peak summed anonymous memory in MiB

| Workload | 1 | 4 | 8 | 16 | 32 | 50 |
|---|---:|---:|---:|---:|---:|---:|
| Fast | 2.5 | 3.2 | 3.4 | 3.5 | 3.2 | 3.2 |
| Delayed | 2.5 | 5.9 | 10.4 | 19.4 | 25.3 | 23.4 |
| Mixed | 2.5 | 5.9 | 10.4 | 14.0 | 13.6 | 14.4 |
| Large | 5.5 | 11.7 | 11.5 | 11.3 | 11.4 | 8.9 |

## Decisions

Keep the 50-job ceiling. At that setting the delayed case was 12.1 times as
fast as one slot, and mixed latency was 6.5 times as fast. For fast and large
feeds, process startup, parsing and data transfer accounted for more of the
batch. The fastest measured limit varied by workload and run.

Two additional comparisons used alternating build order at the 50-slot limit.
Combining writes reduced system calls, but three of four median times were
higher across five pairs per workload. Reading frame headers in one call
where possible saved about 190 reads per fast batch in a trace. Across
14 pairs per workload, median time improved by 9 ms for delayed feeds and
10 ms for large feeds, but increased by 21 ms for fast feeds and 30 ms for
mixed feeds. Neither change produced a consistent improvement. The original
framing and all sandbox checks remain in place.

One supervisor handled 12 more batches of 50 feeds, cycling through all four
workloads. Only the supervisor and launcher remained between batches. After
the first large batch, their combined idle RSS held at 9.9 MiB, including
2.4 MiB anonymous. No processes remained after shutdown.
