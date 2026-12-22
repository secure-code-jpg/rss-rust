# Plain RSS

Keep the reader minimal, Wayland-only and manual. Prefer safe Rust, the standard
library and static dispatch. Use current stable Rust and the committed lockfile.
Forbid unsafe code in new modules where possible. Keep necessary system calls
in dedicated modules and document the safety invariants of each unsafe block.

Bound all external data, queues and IPC frames. Check arithmetic on lengths and
offsets. Never unwrap untrusted input or put it in a shell command. Use established
libraries for URLs, cryptography and protocol parsing. Avoid global mutable state,
unnecessary copies, allocations and reference counting. Preserve security checks
when optimizing. Raise security tradeoffs with the maintainer before proceeding.

## Concurrent feed refresh

Push each completed step to the working branch. Share the result, measurements
and next decision with the maintainer so they can steer the next step.

1. **Measure the existing path.** Trace Fetch all and Retry failed from the UI
   through the supervisor, launcher, downloader, offline parser and cache. Use
   repeatable local feeds to measure the sequential release build.
2. **Overlap downloads on demand.** Keep one supervisor and launcher. Enforce
   a hard maximum of 50 active feed fetches in the launcher. Count a job until
   its result is handled. Bound aggregate memory, open pipes and parser work.
   Preserve per-worker deadlines, memory checks, isolation and child cleanup.
3. **Connect the reader.** Use the same scheduler for Fetch all and Retry failed.
   Associate each result with its original subscription and approvals even when
   replies arrive out of order. Keep one cache writer and the 64 MiB cache limit.
   Report completed work. Stop admitting work on Stop and finish active jobs.
   Keep single-feed, full-article and OPML operations separate.
4. **Compare performance.** Repeat release measurements at 1, 4, 8, 16, 32
   and 50 concurrent downloads using fast, delayed, mixed and large local feeds.
   Record elapsed time, CPU time, peak memory across processes and failures.
   Check repeated batches for retained workers or memory. Tune from the results.
5. **Verify security and fix regressions.** Test approval separation, HTTPS,
   redirects, DNS and proxy policy, bounded responses, timeouts, worker failures
   and offline parsing. Check the 50-job limit with more than 50 feeds. Fix
   confirmed defects and add focused regression tests. For a confirmed security
   issue affecting a release, prepare a private advisory and assess CVE eligibility.
6. **Verify and document.** Run the locked Rust tests and sandbox self-check.
   Repeat the benchmarks after fixes. Update the README with actual behavior
   and report measured costs, remaining limitations and any unverified checks.
7. **Test on the maintainer’s hardware.** Initial results for v1.2.0 are
   [recorded in BENCHMARKS.md](BENCHMARKS.md#step-7-on-device-check).
   Retain the two-CPU ceiling. For future comparisons, use the release
   Flatpak in the maintainer’s usual Wayland session.
   - Run `flatpak run local.plainrss.Reader --check-sandbox`. Record the build,
     CPU, Intel graphics model, RAM and sandbox result.
   - Spend about 10 minutes reading and switching feeds during **Fetch all**.
     Time a full refresh with the usual subscriptions, including HTTPS feeds.
     Repeat with the same feeds after restarting to check the warm cache.
     Try **Stop after active fetches** on another run and **Retry failed**
     if any feeds fail.
   - Compare elapsed time, total CPU time and peak app plus worker RAM
     with one and two permitted logical CPUs. Record idle CPU and GPU
     activity where available. Check that active fetches finish after Stop,
     idle usage settles, and cached articles and read status survive
     a restart.
   - Report the feed count, timings, any freezes or crashes and how to repeat
     them. Keep private feed URLs and tokens out of reports.
