"""Run a one- or two-CPU Plain RSS Flatpak test on Fedora Atomic."""
import os
from pathlib import Path
import subprocess
import sys
import time

APP = "local.plainrss.Reader"


def running():
    rows = subprocess.check_output(
        ["flatpak", "ps", "--columns=application,child-pid"], text=True
    )
    pids = []
    for row in rows.splitlines():
        fields = row.split()
        if len(fields) == 2 and fields[0] == APP and fields[1].isdecimal():
            pids.append(int(fields[1]))
    return pids


def scope(pid):
    group = Path(f"/proc/{pid}/cgroup").read_text().strip()
    if not group.startswith("0::/"):
        raise SystemExit("No unified cgroup found. Use the manual timing check.")
    path = Path("/sys/fs/cgroup") / group[4:]
    if APP not in path.name or not path.name.endswith(".scope"):
        raise SystemExit("No dedicated Plain RSS scope. Use the manual timing check.")
    return path


def cpu(group):
    for line in (group / "cpu.stat").read_text().splitlines():
        if line.startswith("usage_usec "):
            return int(line.split()[1]) / 1_000_000
    raise SystemExit("CPU accounting unavailable.")


def memory(group, name):
    return int((group / name).read_text()) / 1048576


def idle(group):
    start = time.monotonic()
    before = cpu(group)
    time.sleep(3)
    percent = 100 * (cpu(group) - before) / (time.monotonic() - start)
    print(f"Idle CPU {percent:.2f}% of one CPU, memory {memory(group, 'memory.current'):.1f} MiB")
    # memory.current also includes file cache and kernel allocations.
    try:
        stats = (group / "memory.stat").read_text().splitlines()
    except OSError:
        return
    for line in stats:
        if line.startswith(("anon ", "file ")):
            name, size = line.split()
            print(f"  {name} {int(size) / 1048576:.1f} MiB")


def main():
    if len(sys.argv) != 2 or sys.argv[1] not in ("1", "2"):
        raise SystemExit("Use python3 plain-rss-step7.py 1 or 2")
    count = int(sys.argv[1])
    allowed = sorted(os.sched_getaffinity(0))[:count]
    if len(allowed) != count:
        raise SystemExit("Too few allowed logical CPUs.")
    if running():
        raise SystemExit("Close Plain RSS first, then run the helper again.")
    os.sched_setaffinity(0, allowed)
    app = subprocess.Popen(["flatpak", "run", "--user", APP])
    input("When the reader is open and idle, press Enter here. ")
    pids = running()
    if len(pids) != 1 or pids[0] == 0 or app.poll() is not None:
        raise SystemExit("Expected one running reader. Check flatpak ps.")
    pid = pids[0]
    actual = sorted(os.sched_getaffinity(pid))
    print(f"Logical CPUs {actual}")
    if actual != allowed:
        raise SystemExit("CPU allowance did not match. Skip this measurement.")
    group = scope(pid)
    idle(group)
    input("Press Enter, then immediately click Fetch all. ")
    before = cpu(group)
    start = time.monotonic()
    input("When the fetch finishes, press Enter here. ")
    elapsed = time.monotonic() - start
    used = cpu(group) - before
    print(f"{count} CPU(s) | manual interval ~{elapsed:.1f} s | CPU {used:.3f} s")
    peak = group / "memory.peak"
    if peak.exists():
        print(f"Peak cgroup memory since launch {memory(group, 'memory.peak'):.1f} MiB")
    print("Leave the app idle for 3 seconds.")
    idle(group)
    print("Close Plain RSS when ready. Your subscriptions and cache stay in place.")
    app.wait()


if __name__ == "__main__":
    try:
        main()
    except (OSError, subprocess.CalledProcessError) as exc:
        raise SystemExit(f"Measurement unavailable ({exc}). Use the manual check.") from None
