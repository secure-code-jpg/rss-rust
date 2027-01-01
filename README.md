# Plain RSS

Plain RSS is a small, text-only feed reader for Linux on Wayland. Add a feed URL or import a subscription list, press **Fetch selected** or **Fetch all**, and select an article to read the text supplied by its feed.

[Keyboard shortcuts](SHORTCUTS.md)

## Reading and folders

- **Unread only** (`U`) shows both new and older unread items. **Next unread** (`J` or `N`) and **Previous unread** (`K`) skip read items and wrap within the selected feed. Opening an item marks it read and keeps it open even when its headline disappears from the filtered list.
- Press `M` to toggle the open item's read status. **Mark all as read** (`Shift+M`) applies to the selected feed's cached items, even when that feed belongs to a folder.
- **Copy article link** (`Ctrl+Shift+C`) copies the stored public HTTPS link for an eligible RSS or Atom story without visiting the page. The same shortcut copies a YouTube video's watch link. Refresh older feeds to populate available links.
- To organize subscriptions, select a feed and choose **Folder…** (`Ctrl+Shift+F`). Click a folder or type a name and press Enter to create one and move the feed into it. A folder can contain ordinary feeds, Mastodon profiles and YouTube channels together. Click its heading to collapse or expand it.
- To rename a folder, enter a new name and click **Rename folder**. Choose **No folder** to move one subscription back to **Feeds** or **YouTube**. **Ungroup all** moves every member back. Empty folders disappear automatically.

## Feeds and storage

- Reads RSS and Atom. Import merges subscriptions by URL and keeps existing folder assignments. Import and export use OPML 2.0 XML with either a `.xml` or `.opml` filename. Export contains subscription titles, URLs and folder names. For nested lists, Plain RSS uses the closest named parent as the folder. Folder names are limited to 64 characters.
- To follow public Mastodon posts, paste a profile URL such as `https://mastodon.social/@Mastodon` or its `.rss` URL. Plain RSS uses the profile's RSS endpoint without visiting the profile page. Posts without a headline use a preview in the article list. The reading pane shows the full post once in larger text and keeps any headline supplied by the feed.
- Follow YouTube channels by adding a channel ID URL (`https://www.youtube.com/channel/UC…`) or its public Atom feed (`https://www.youtube.com/feeds/videos.xml?channel_id=UC…`). The **YouTube** section lists recent uploads with titles, dates and read status. Select a video and press **Copy video link** to paste its canonical HTTPS watch URL into a browser. Fetch selected or Fetch all checks for new uploads using the existing isolated feed workers. No account, API key, browser launch, thumbnails, playback or channel-page scraping is used. Handle URLs (`/@name`) are not resolved. YouTube feeds contain recent uploads rather than a full channel history. Shorts explicitly identified by YouTube's alternate `/shorts/VIDEO_ID` links are excluded automatically; refresh an existing channel to remove those Shorts from its cache. Videos with ordinary watch links are retained, even if their titles contain #shorts. If YouTube does not identify a Short in its feed, the reader cannot reliably distinguish it without extra requests, which it deliberately avoids.
- Stores subscriptions and up to 60 articles per feed in private app storage with a 64 MiB total article cache. The reader keeps the selected feed in memory and works offline with cached articles.
- **Fetch selected** updates one feed. **Fetch all** and **Retry failed** automatically download up to 50 feeds at once, even on one host. **Retry failed** includes only failed subscriptions. A local feed awaiting approval stays skipped until you allow it and fetch again.
- Progress counts processed feeds, including failures and skips. **Stop after active fetches** stops starting new jobs. Downloads already in progress finish and save normally. The summary shows how many feeds never started. You can switch feeds while the batch runs.
- On repeat refreshes, a feed server can return **304 Not Modified**. Plain RSS skips downloading and parsing the body, keeps read status, and changes **New** items to **Unread**. If the cached copy was evicted during the request, the reader retries once with a full download unless you pressed Stop.
- Feed refreshes leave cached articles available on failure. They never visit article pages or load embedded media. YouTube watch links are constructed from validated video IDs and are never fetched by the reader.
- **Fetch full content** contacts the displayed publisher for the open story and follows permitted public HTTPS redirects. Opening a story by itself makes no request. Refresh older feeds once to populate available links. The button appears only for eligible RSS and Atom stories, excluding Mastodon profiles and YouTube channels.
- **Show feed text** and **Show full content** switch between versions without downloading again. Only the original feed text and eligible article link are cached. The downloaded text stays in memory for the open story, up to 128 KiB. A notice marks truncated text. If a page needs JavaScript, a login or a subscription, or has no readable HTML, the feed text stays available. No scripts run and no images load.
- Headlines and the article scroll independently side by side. In a narrow window, select a headline to read the article and use **Back to headlines** to return to the same place in the list.
- Use **Full screen** or **F11** to hide the lists and read just the article. Press **Esc** or **F11** to return. Use **A−** and **A+** or **Ctrl+-** and **Ctrl++** to change article text from 12 to 52 points. **Ctrl+=** and the numeric keypad work too. Click the size or press **Ctrl+0** to reset to 20 points.
- Plain RSS uses available system fonts, including DejaVu and Noto, for characters missing from the bundled fonts. If characters still appear as boxes, install the relevant Noto fonts on the host (for example Noto Sans CJK for Chinese, Japanese and Korean) and restart the reader.
- Articles show **New**, **Unread**, or **Read**. New means the article first appeared in the latest fetch. Opening an article marks it read. Click **Feeds** or **YouTube** to collapse or expand that group without closing the open article. Each heading shows the total number of new items in the group, even when collapsed. Individual feeds show their own counts. The count excludes older unread articles and updates after fetching, reading, deletion and undo. Use **Mark unread** to change a read article back to unread. The most recent 1,024 article statuses per feed survive restarts and refetches.
- Use **Delete article** for an open article. Choose **Select articles** to pick multiple rows. **Select all** selects only the items in the current list, so read items are safe when **Unread only** is on. **Remove** deletes the selected subscription and its readable cache. **Ctrl+Z** or **Undo deletion** restores the latest deletion. A bulk deletion counts as one action. The app keeps the latest five actions in memory until you quit.
- If a cache is unreadable, **Remove** keeps the file. Undo restores the subscription, but articles, reading history and saved deletions may remain unavailable. Retained files still count toward the 64 MiB limit. To recover after removal, undo it or add the same URL again.
- For a malformed, invalid or oversized cache, choose **Reset cache…** and then **Permanently discard cache** to erase that feed’s cached articles, reading history, saved deletions and undo actions. **Cancel** leaves them intact. Use **Fetch selected** to start fresh. For permission errors, unsafe file types or other storage problems, fix the file and select the feed again.
- Deleted article titles and text are removed from the cache. The app keeps an opaque identifier so the article stays gone on future fetches, with room for 8,192 saved deletions per feed. Feeds that supply neither an article ID nor a stable link use the displayed content as the identifier.

## Install

Download `plain-rss-linux-x86_64.flatpak` and `plain-rss-linux-x86_64.flatpak.sha256` from the [latest release](https://github.com/secure-code-jpg/rss-rust/releases/latest). Save them together and run `sha256sum -c plain-rss-linux-x86_64.flatpak.sha256` before installation.

On Mondays, [Weekly Flatpak](.github/workflows/weekly.yml) publishes the verified `main` build and its SHA-256 checksum if the build is new. Tuesday is a retry. Cleanup runs even without a new build and removes published releases older than two calendar months, keeping the latest release and every Git tag.

For a development build, open [Build Flatpak](https://github.com/secure-code-jpg/rss-rust/actions/workflows/flatpak-build.yml) and select **Run workflow**. Leave **release_tag** blank. Extract the single `plain-rss-linux-x86_64.flatpak` file from the resulting ZIP within one day. Maintainers can publish both release downloads by running the workflow on `main` with a new version tag such as `v2.0`.

From a Plasma Wayland session on x86-64, install the downloaded bundle and launch the app.

```sh
flatpak install --user ./plain-rss-linux-x86_64.flatpak
flatpak run local.plainrss.Reader
```

The bundle uses Freedesktop Platform 26.08. Flatpak may download the runtime on first install. KDE's desktop portal presents the system file picker for import and export.

## Build your own Flatpak on Fedora

For Secureblue with an existing SDK, follow the [build and hardware test guide](SECUREBLUE.md).

1. Use Cargo and Rust 1.95 or newer. On conventional Fedora, install any missing build tools with the following command. On Secureblue or Fedora Atomic with the tools already installed, skip this step.

   ```sh
   run0 dnf install flatpak flatpak-builder appstream-compose dbus-tools python3 git cargo rust
   ```

2. Use a standalone checkout outside other Cargo workspaces. For a fresh checkout of the current source, run

   ```sh
   mkdir -p ~/Projects
   git clone https://github.com/secure-code-jpg/rss-rust.git ~/Projects/rss-rust
   cd ~/Projects/rss-rust
   ```

   **Secureblue with an existing compiler setup** — Use the standard user installation. If the following checks pass, skip to step 3. The Rust extension can come from a separate filtered remote such as `local-llm-tools`. Plain RSS does not require LLVM or any change to the verified Flathub subset.

   ```sh
   unset FLATPAK_USER_DIR
   flatpak info org.freedesktop.Platform//26.08
   flatpak info org.freedesktop.Sdk//26.08
   flatpak info org.freedesktop.Sdk.Extension.rust-stable//26.08
   ```

   On systems where Flathub provides all three dependencies, install them with

   ```sh
   flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
   flatpak install --user flathub \
     org.freedesktop.Platform//26.08 \
     org.freedesktop.Sdk//26.08 \
     org.freedesktop.Sdk.Extension.rust-stable//26.08
   ```

   Allow roughly 4 GB for the SDK and Rust extension, plus space for the runtime and build files.

3. Build the bundle, then install and launch it in a Plasma Wayland session.

   ```sh
   bundle="plain-rss-$(flatpak --default-arch).flatpak"
   ./packaging/build-flatpak.sh "$bundle"
   flatpak install --user "./$bundle"
   flatpak run local.plainrss.Reader
   ```

   Cargo downloads missing locked sources into its cache. The script stages a private build under `.flatpak-work/` and compiles offline with the installed SDK. Flatpak Builder leaves the installed SDK and its extensions alone. The script checks the bundle's embedded license, permissions, sandbox startup, local feed refresh and OPML import in a temporary test installation. That installation can download the runtime if it is unavailable system-wide. Verification leaves your installed reader untouched.

4. Check the installed permissions and sandbox from the terminal.

   ```sh
   flatpak info --user --show-permissions local.plainrss.Reader
   flatpak run local.plainrss.Reader --check-sandbox
   ```

For a native build, run `cargo build --release --locked` and launch in a Wayland session with the Wayland client, XKB, and D-Bus libraries available. Run `cargo test --locked` for the feed, XML, article cache, and process isolation checks. The lockfile pins the [requested egui fork](https://github.com/storytold/egui) to an exact commit.

## Isolation and resources

The Flatpak asks for network access and a Wayland socket. File access is granted through the system picker for the selected files. The app uses shared-memory software rendering, redraws on demand, and uses up to two logical CPUs from the set Linux permits. A one-CPU restriction stays in effect.

The GUI uses a seccomp allowlist for Wayland, the desktop portal, local app storage, and its thread runtime. It can create Unix sockets for desktop IPC. A separate supervisor relays bounded requests with networking, file opens, and process creation blocked. It starts a trusted launcher before installing its filter. The launcher uses a seccomp allowlist inherited by its workers. It retains read-only configuration access, process startup and cleanup, and the IPv4 socket operations required during downloads. Run `--check-sandbox` to check the policies. Landlock can also restrict the GUI's use of abstract Unix sockets on supported kernels.

Each fetch starts an IPv4 download worker on demand with a shared DNS and HTTP deadline. The worker allows TCP and UDP sockets for the protocols it uses. A redirect may use port 80, port 443, or the original fetch port. Where Landlock supports the rules, the kernel adds port restrictions for feed connections, DNS, and the configured proxy. The downloader reads resolver and certificate configuration before giving up file opens.

The launcher limits concurrent feed jobs to 50 and samples the waiting downloaders' combined anonymous resident memory against a 384 MiB budget. This budget excludes shared pages and the foreground worker. One offline parser runs at a time. One cache writer saves each result under the original subscription before reusing its slot. The 64 MiB disk cache limit applies across all feeds. See the [release measurements](BENCHMARKS.md) for timings, CPU use and peak memory.

The supervisor arranges for a separate, offline parser to receive the bounded download and turn it into article records. A separate offline worker also parses OPML bytes read by the GUI. Disposable workers have pipe deadlines, a five-second CPU limit, and at most 192 MiB of additional virtual address space above their startup mappings. The launcher also samples worker resident memory every 50 milliseconds and stops a worker that exceeds 128 MiB. This checks memory used within address space reserved by a preloaded allocator, though a brief spike between samples can pass. A failed or timed-out worker leaves the launcher available for later requests.

Downloads, decompressed feed and article bodies, and normalized XML are each limited to 4 MiB. Feed and OPML parsers work on UTF-8 after decoding the input, reject DTDs and misplaced XML declarations, and limit attributes on each element.

The allocator uses the system allocation ABI. To add GrapheneOS `hardened_malloc`, package its shared library under `/app/lib` and set `LD_PRELOAD` to its path in the Flatpak. The GUI passes that setting to the worker before applying its syscall restrictions.

## Network privacy

Direct requests reveal your outgoing IP address to feed servers, permitted redirect destinations and any publisher you contact with **Fetch full content**. HTTPS protects the contents of the connection. The destination still sees the connecting IP. Opening a cached article makes no network request.

Plain RSS checks destination addresses locally even with a proxy, so your DNS resolver can see the hostnames you request. The proxy is trusted to resolve and route its own upstream requests. Approved local feeds and `NO_PROXY` matches bypass it. Review exported OPML before sharing it because subscription URLs can include private tokens.

Plain RSS saves a bounded ETag or Last-Modified value with the feed cache when available. A server can use an ETag to recognize repeat visits. The reader returns the value only for the same subscription and exact destination URL, including its query. It checks redirects independently. Removing the cache clears the value. OPML exports exclude it.

HTTPS verifies certificates and refuses HTTP downgrade redirects, including after an HTTP feed upgrades to HTTPS. HTTPS trusts the readable `SSL_CERT_FILE` or system CA bundle, with Mozilla roots as a fallback.

After HTTPS-first upgrades and on every redirect, Plain RSS selects `HTTPS_PROXY` for HTTPS or `HTTP_PROXY` for HTTP, then falls back to `ALL_PROXY`. If only one proxy is set, it applies to both schemes. Lowercase names work too, with uppercase taking precedence. Only HTTP and HTTPS CONNECT proxies are supported. An empty, invalid, unsupported, or unreachable selected proxy stops the request without a direct retry.

With no proxy configured, requests go directly to the feed. For `NO_PROXY`, use comma-separated `ureq` patterns such as `example.org,*.example.org` or `*` for all hosts. Redirects must pass the same address and approval checks.

Public feeds entered with an HTTP URL are fetched over HTTPS by default. For a known HTTP-only feed, **Allow HTTP for this feed** opts that subscription into unencrypted requests to its original origin. **Require HTTPS** revokes the exception. HTTP exceptions stay in app storage and are excluded from OPML. The local-feed approval remains separate.

Plain RSS uses IPv4 for its own network connections and queries only IPv4 address records. Feeds and system DNS servers that are only reachable over IPv6 require an IPv4 alternative. An external proxy controls its own upstream connections.

Private IPv4 feeds, localhost, and names under `.local` or `.home.arpa` require **Allow local feed** on the selected subscription. That approval stays in app storage and never enters exported OPML. Imported or older subscriptions need a fresh approval, and approved local feeds are contacted directly on the approved origin. Exports use owner-only file permissions.

## License

Plain RSS is free software licensed under GPL version 3 only. See [LICENSE](LICENSE).
