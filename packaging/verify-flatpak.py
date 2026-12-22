#!/usr/bin/env python3
"""Verify the downloadable bundle and smoke-test its installed workers."""
import argparse
import configparser
import ctypes
import functools
import gzip
import http.server
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tempfile
import threading
import xml.etree.ElementTree as ET

APP = "local.plainrss.Reader"
RUNTIME = "org.freedesktop.Platform//26.08"
FLATHUB = "https://dl.flathub.org/repo/flathub.flatpakrepo"


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def verify_catalog(bundle, version):
    flatpak = ctypes.CDLL("libflatpak.so.0")
    gio = ctypes.CDLL("libgio-2.0.so.0")
    glib = ctypes.CDLL("libglib-2.0.so.0")
    gio.g_file_new_for_path.argtypes = [ctypes.c_char_p]
    gio.g_file_new_for_path.restype = ctypes.c_void_p
    flatpak.flatpak_bundle_ref_new.argtypes = [ctypes.c_void_p] * 3
    flatpak.flatpak_bundle_ref_new.restype = ctypes.c_void_p
    flatpak.flatpak_bundle_ref_get_appstream.argtypes = [ctypes.c_void_p]
    flatpak.flatpak_bundle_ref_get_appstream.restype = ctypes.c_void_p
    glib.g_bytes_get_data.argtypes = [ctypes.c_void_p, ctypes.POINTER(ctypes.c_size_t)]
    glib.g_bytes_get_data.restype = ctypes.c_void_p
    ref = flatpak.flatpak_bundle_ref_new(gio.g_file_new_for_path(os.fsencode(bundle)), None, None)
    require(ref, "Could not read the Flatpak bundle")
    catalog = flatpak.flatpak_bundle_ref_get_appstream(ref)
    require(catalog, "Flatpak has no embedded AppStream catalog")
    size = ctypes.c_size_t()
    data = ctypes.string_at(glib.g_bytes_get_data(catalog, ctypes.byref(size)), size.value)
    root = ET.fromstring(gzip.decompress(data) if data.startswith(b"\x1f\x8b") else data)
    component = next((node for node in root.findall("component") if node.findtext("id") == APP), None)
    require(component is not None, f"Catalog is missing {APP}")
    require(component.findtext("project_license") == "GPL-3.0-only", "Incorrect project license")
    require(component.find("releases/release").get("version") == version, "Incorrect catalog release version")
    print(f"Embedded AppStream catalog verified for {APP} {version}", flush=True)


def frame(body):
    return struct.pack("!I", len(body)) + body


def replies(data):
    while data:
        require(len(data) >= 4, "Truncated worker reply header")
        (size,) = struct.unpack("!I", data[:4])
        require(0 < size <= 4 * 1024 * 1024 and len(data) >= 4 + size, "Invalid worker reply")
        yield json.loads(data[4:4 + size])
        data = data[4 + size:]


class QuietHandler(http.server.SimpleHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass


def smoke(flatpak, directory, options=()):
    flatpak("run", "--user", *options, APP, "--check-sandbox")
    handler = functools.partial(QuietHandler, directory=directory)
    with http.server.ThreadingHTTPServer(("127.0.0.1", 0), handler) as server:
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        try:
            url = f"http://127.0.0.1:{server.server_port}/feed.xml".encode()
            opml = b'<opml><body><outline text="Example" xmlUrl="https://example.org/rss"/></body></opml>'
            result = flatpak(
                "run", "--user", *options, APP, "--fetch-supervisor",
                input=frame(b"\x00" + url) + frame(b"\x01" + url) + frame(b"\x02" + opml),
                capture_output=True,
            )
            ready, denied, fetched, imported = replies(result.stdout)
            require(ready == "Ready", "Worker did not start")
            require("requires approval" in denied.get("Error", ""), "Local access was not checked")
            # SimpleHTTPRequestHandler supplies Last-Modified for the fixture.
            require("Validated" in fetched, f"Expected feed and validator, got {fetched!r}")
            feed, validator = fetched["Validated"]
            require(feed["articles"][0]["text"] == "Bundle smoke test", "Incorrect feed content")
            require(imported["Subscriptions"] == [{
                "title": "Example", "url": "https://example.org/rss", "local_access": False, "allow_http": False,
            }], "Incorrect OPML import")
            conditional = b"\x01" + url + b"\x00" + json.dumps(validator).encode()
            repeat = flatpak(
                "run", "--user", *options, APP, "--fetch-supervisor",
                input=frame(conditional), capture_output=True,
            )
            require(list(replies(repeat.stdout)) == ["Ready", "Unchanged"],
                    "Expected HTTP 304 on repeat feed request")
        finally:
            server.shutdown()
            thread.join()
    print("Installed bundle passed sandbox, feed and OPML checks", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("bundle", type=Path)
    parser.add_argument("version")
    parser.add_argument("--allocator", type=Path, help="also test with a hardened_malloc shared library")
    parser.add_argument("--test-installation", type=Path,
                        help="reuse a dedicated Flatpak test installation and replace its Plain RSS build")
    args = parser.parse_args()
    bundle = args.bundle.resolve(strict=True)
    verify_catalog(bundle, args.version)

    # The test installation contains executables. Use the normal Flatpak
    # storage location on systems that restrict execution from caches.
    data_home = os.environ.get("XDG_DATA_HOME") or Path.home() / ".local/share"
    storage = Path(data_home) / "flatpak"
    with tempfile.TemporaryDirectory(prefix=".plain-rss-verify-",
                                     dir=storage if storage.is_dir() else None) as temporary:
        root = Path(temporary)
        installation = args.test_installation or root / "flatpak"
        env = dict(os.environ, FLATPAK_USER_DIR=str(installation.resolve()))

        def flatpak(*command, **kwargs):
            return subprocess.run(["flatpak", *map(str, command)], env=env, check=True, timeout=600, **kwargs)

        try:
            flatpak("info", "--user", RUNTIME, capture_output=True)
        except subprocess.CalledProcessError:
            try:
                flatpak("info", "--system", RUNTIME, capture_output=True)
            except subprocess.CalledProcessError:
                flatpak("remote-add", "--user", "--if-not-exists", "flathub", FLATHUB)
                flatpak("install", "--user", "--noninteractive", "--no-related", "flathub", RUNTIME)
        flatpak("install", "--user", "--noninteractive", "--no-related", "--no-deps", "--reinstall",
                "--bundle", bundle)
        output = flatpak("info", "--user", "--show-permissions", APP, capture_output=True).stdout
        permissions = configparser.ConfigParser(interpolation=None)
        permissions.read_string(output.decode())
        require(dict(permissions["Context"]) == {"shared": "network;", "sockets": "wayland;"},
                f"Unexpected Flatpak permissions: {output.decode()}")
        require(permissions.sections() == ["Context"], "Unexpected additional Flatpak permissions")

        (root / "feed.xml").write_text(
            '<rss version="2.0"><channel><title>Fixture</title><link>http://localhost</link>'
            '<description>Fixture</description><item><title>Test</title><description>Bundle smoke test'
            '</description></item></channel></rss>', encoding="utf-8"
        )
        smoke(flatpak, root)
        if args.allocator:
            location = flatpak("info", "--user", "--show-location", APP, capture_output=True).stdout
            app_files = root / "allocator-app"
            shutil.copytree(Path(os.fsdecode(location).strip()) / "files", app_files, symlinks=True)
            library = app_files / "lib" / "libhardened_malloc.so"
            library.parent.mkdir(exist_ok=True)
            shutil.copy2(args.allocator.resolve(strict=True), library)
            smoke(flatpak, root, (f"--app-path={app_files}", "--env=LD_PRELOAD=/app/lib/libhardened_malloc.so"))


if __name__ == "__main__":
    main()
