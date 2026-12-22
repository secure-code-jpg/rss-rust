# Plain RSS on Secureblue · Step 7

Use a Wayland terminal on the host. These steps assume an existing Fedora Atomic build setup with Flatpak Builder, Cargo, Git, Python 3, AppStream Compose and `dbus-run-session`. No root access, reboot or SELinux change is needed. Leave your verified Flathub subset in place.

## 1. Update the standalone checkout

Use the copy in `~/Projects`. A copy inside another Cargo workspace can fail before compilation.

```bash
unset FLATPAK_USER_DIR
cd ~/Projects/rss-rust &&
git switch main &&
git pull --ff-only &&
git rev-parse --short HEAD
```

If you have no checkout yet, run `mkdir -p ~/Projects` and `git clone https://github.com/secure-code-jpg/rss-rust.git ~/Projects/rss-rust` first. Stop if a command fails. Keep the printed commit ID for your report.

## 2. Check the installed SDK

```bash
flatpak info org.freedesktop.Platform//26.08
flatpak info org.freedesktop.Sdk//26.08
flatpak info --user org.freedesktop.Sdk.Extension.rust-stable//26.08
```

If all three are installed, continue to step 3. The standard user location is normally `~/.local/share/flatpak`. Leave the old cache-based `activate.sh` unused. Plain RSS uses Rust and has no LLVM extension requirement.

If only Rust is missing and you already have the signed, filtered `local-llm-tools` remote, run

```bash
flatpak install --user --no-related local-llm-tools org.freedesktop.Sdk.Extension.rust-stable//26.08
```

## 3. Compile and verify

```bash
time ./packaging/build-flatpak.sh plain-rss.flatpak
```

Cargo fetches any missing locked sources. The build runs offline in the installed SDK under `.flatpak-work/`. Verification uses a temporary installation and may download a separate copy of the platform if it is unavailable system-wide.

**Wait for a successful exit and the message** `Installed bundle passed sandbox, feed and OPML checks`. A bundle can exist even when verification failed. If you see a permission error, check that `printenv FLATPAK_USER_DIR` prints nothing and retry the SDK check in a fresh terminal. Keep SELinux enforcing.

## 4. Install and launch

Close any running Plain RSS window. If you want a backup before replacing an existing installation, run

```bash
if [ -d "$HOME/.var/app/local.plainrss.Reader" ]; then
    cp -a "$HOME/.var/app/local.plainrss.Reader" "$HOME/plain-rss-backup-$(date +%Y%m%d-%H%M%S)"
fi
```

Keep the backup private. It can contain feed URLs, tokens and articles.

```bash
flatpak install --user --reinstall --no-deps --bundle ./plain-rss.flatpak &&
flatpak info --user --show-permissions local.plainrss.Reader &&
flatpak run --user local.plainrss.Reader --check-sandbox &&
flatpak run --user local.plainrss.Reader
```

Expect network and Wayland permissions. Save the sandbox result. Run **Fetch all** with your usual feeds, including HTTPS. Time this first refresh, read one article and close the window.

## 5. Compare one and two logical CPUs

Use the same feeds and network throughout. Run each command separately from the checkout. The [measurement helper](tools/plain-rss-step7.py) launches the installed reader. Follow the prompts and close the reader after each run.

```bash
python3 tools/plain-rss-step7.py 1
python3 tools/plain-rss-step7.py 2
```

If practical, repeat three times per setting, alternating the order. Compare median times. Both runs keep the global ceiling of 50 active feed jobs. These are repeat refreshes with a populated cache. A server may still send a full body.

The elapsed time includes your clicks. Treat it as a rough interval. CPU time covers the app and its workers during the timed interval. Peak memory is the app cgroup's high-water mark since launch, including charged file cache. At idle, `anon` covers anonymous memory such as the heap and `file` includes file cache and shared memory. Other charges, including kernel memory, also count toward the total. If cgroup accounting is unavailable, use a stopwatch and your system monitor. Record any missing measurements as unavailable.

To see where the selected CPUs sit on a hybrid Intel machine, compare the logical IDs printed by the helper with the kernel lists below. This optional check makes no requests. Some kernels omit the core type lists. CPUs with the same socket and core share a physical core.

```bash
lscpu -e=CPU,SOCKET,CORE,ONLINE
grep -H . /sys/bus/event_source/devices/cpu_{core,atom}/cpus 2>/dev/null
```

## 6. Check normal use and report

Spend about 10 minutes switching feeds and reading while fetching. Try **Stop after active fetches** and confirm active work finishes. Use **Retry failed** if applicable. Restart and check cached articles and the read status of the article you opened. Check that idle usage settles. Note GPU activity if your system monitor shows it.

```bash
cat /etc/fedora-release
uname -r
lscpu | grep -E 'Model name|^CPU\(s\)'
free -h
lspci | grep -Ei 'VGA|Display|3D'
echo "$XDG_SESSION_TYPE"
```

Send the results below. Omit private URLs, tokens, OPML files and article contents.

```text
Commit, Fedora version, kernel and session
CPU, graphics and RAM
Sandbox result
Feed count, YouTube count and first refresh time
One CPU — elapsed, CPU seconds, peak memory, idle CPU and memory
Two CPUs — elapsed, CPU seconds, peak memory, idle CPU and memory
Stop, retry, read status after restart, GPU activity
Any failures or freezes and how to repeat them
```
