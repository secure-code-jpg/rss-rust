# Plain RSS

Plain RSS is a small, text-only feed reader for Linux Wayland, with Fedora KDE as the target desktop. Add a feed URL or import a subscription list, press **Fetch selected** or **Fetch all**, and select an article to read the text supplied by its feed.

- Reads RSS and Atom. Import merges subscriptions by URL. Import and export use OPML 2.0 XML with either a `.xml` or `.opml` filename. Export contains subscription titles and URLs.
- To follow public Mastodon posts, paste a profile URL such as `https://mastodon.social/@Mastodon` or its `.rss` URL. Plain RSS uses the profile's RSS endpoint without visiting the profile page. Posts without a headline use a preview of the post text.
- Stores subscriptions and up to 60 articles per feed in private app storage with a 64 MiB total article cache. The reader keeps the selected feed in memory and works offline with cached articles.
- **Fetch selected** updates the current feed. **Fetch all** processes the list sequentially and can stop after the current feed. Only the feed itself is requested. Article links, images, enclosures, and other embedded media are ignored.

## Install on Fedora KDE

From a Plasma Wayland session on x86-64, install the downloaded bundle and launch the app.

```sh
flatpak install --user ./plain-rss-0.1.3-linux-x86_64.flatpak
flatpak run local.plainrss.Reader
```

The bundle uses Freedesktop Platform 26.08. Flatpak may download the runtime on first install. KDE's desktop portal presents the system file picker for import and export.

## Build from source

The app uses Rust 1.95 or newer and pins [the requested egui fork](https://github.com/storytold/egui) to an exact commit. For a native build, use `cargo build --release --locked`. You will need a Wayland session and the Wayland client, XKB, and D-Bus libraries to run the app with its file picker.

For a Flatpak build, install Flatpak and Flatpak Builder, configure the Flathub user remote, and run the packaging script. The script vendors the locked Cargo dependencies and builds offline inside the SDK once the dependencies and SDK are available.

```sh
flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo
./packaging/build-flatpak.sh
```

Run `cargo test --locked` for the feed, XML, and process isolation checks. The release executable can also run `--check-sandbox`.

## Isolation and resources

The Flatpak asks for network access and a Wayland socket. File access is granted through the system picker for the selected files. The app uses shared-memory software rendering, redraws on demand, and pins its processes and threads to the same logical CPU permitted by Linux.

The GUI uses Unix sockets for Wayland and the desktop portal. A seccomp filter blocks it from creating IP sockets. On kernels with Landlock support for abstract Unix socket scoping, the GUI also gives up access to abstract host sockets. Run `--check-sandbox` to see which protections are available.

Each feed uses a fresh process with a shared DNS and HTTP deadline. The worker loads resolver and certificate configuration before seccomp disables file access. It closes the transport and gives up networking before decompressing or parsing RSS or Atom. The GUI reads only the selected OPML file and sends its bytes to a separate worker with filesystem and network access disabled. The workers send bounded records over pipes with deadlines for writes and reads. A failed or timed-out fetch worker does not stop the rest of a batch.

Downloads, decompressed feed bodies, and normalized XML are each limited to 4 MiB. Feed and OPML parsers work on UTF-8 after decoding the input, reject DTDs and misplaced XML declarations, and limit attributes on each element.

HTTPS verifies certificates and refuses HTTP downgrade redirects, including after an HTTP feed upgrades to HTTPS. If an HTTP(S) proxy is configured in the environment, public feed requests respect that proxy and `NO_PROXY`. HTTPS trusts the readable `SSL_CERT_FILE` or system CA bundle, with Mozilla roots as a fallback. The app checks destination addresses for each redirect. A configured proxy is trusted to resolve and route its requests.

Private-IP feeds, localhost, and names under `.local` or `.home.arpa` require **Allow local feed** on the selected subscription. That approval stays in app storage and never enters exported OPML. Imported or older subscriptions need a fresh approval, and approved local feeds are contacted directly on the approved origin. Exports use owner-only file permissions.

The allocator uses the system allocation ABI. To add GrapheneOS `hardened_malloc`, package its shared library under `/app/lib` and set `LD_PRELOAD` to its path in the Flatpak. The GUI passes that setting to the worker before applying its syscall restrictions.
