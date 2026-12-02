# Plain RSS

Plain RSS is a small, text-only feed reader for Linux Wayland, with Fedora KDE as the target desktop. Add a feed URL or import a subscription list, press **Fetch**, and select an article to read the text supplied by its feed.

- Reads RSS and Atom. Import merges subscriptions by URL. Import and export use OPML 2.0 XML with either a `.xml` or `.opml` filename. Export contains subscription titles and URLs.
- Stores subscriptions and up to 60 articles per feed in private app storage. The reader keeps the selected feed in memory and works offline with cached articles.
- Fetch processes the feed list sequentially. The app does one feed request at a time, follows at most four redirects, and ignores article links, images, enclosures, and embedded media.

## Install on Fedora KDE

From a Plasma Wayland session on x86-64, install the downloaded bundle and launch the app.

```sh
flatpak install --user ./plain-rss-0.1.0-linux-x86_64.flatpak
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

The GUI can create Unix sockets for the desktop and portal. A separate seccomp-restricted process handles DNS, HTTP(S), and parsing untrusted feed data. After loading DNS settings, the worker cannot open files, create Unix sockets, launch programs, inspect other processes, or create executable mappings. It returns bounded plain-text records over pipes. A worker timeout stops fetching until the app restarts. Feed and OPML parsing reject DTDs.

HTTPS uses the bundled Mozilla CA roots and refuses HTTP downgrade redirects. Public feed URLs and their redirects cannot connect to private or special-use IP addresses. Direct private IP feeds, localhost, and private names under `.local` or `.home.arpa` may resolve to private addresses on the explicitly subscribed host and port. DNS uses the servers configured in `/etc/resolv.conf` and entries in `/etc/hosts`. HTTP is supported for feeds that publish only HTTP.

The allocator uses the system allocation ABI. To add GrapheneOS `hardened_malloc`, package its shared library under `/app/lib` and set `LD_PRELOAD` to its path in the Flatpak. The GUI passes that setting to the worker before applying its syscall restrictions.
