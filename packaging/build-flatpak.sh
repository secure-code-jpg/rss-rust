#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$project"

app_id=local.plainrss.Reader
# Cargo executes build scripts here. Keep them off cache and tmpfs mounts.
mkdir -p "$project/.flatpak-work"
stage=$(mktemp -d "$project/.flatpak-work/build.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
destination=${1:-"$project/plain-rss-$(flatpak --default-arch).flatpak"}
case "$destination" in
    /*) ;;
    *) destination="$project/$destination" ;;
esac
mkdir -p "$stage/source/.cargo"
cp -R Cargo.toml Cargo.lock LICENSE src packaging "$stage/source/"
cp "packaging/$app_id.yml" "$stage/$app_id.yml"
cargo vendor --locked --versioned-dirs "$stage/source/vendor" > "$stage/vendor-config.toml"
# Cargo requires a source path relative to the project when building inside Flatpak.
sed 's|^directory = .*|directory = "vendor"|' "$stage/vendor-config.toml" > "$stage/source/.cargo/config.toml"
"$project/packaging/dependency-licenses.sh" "$stage/source/vendor" "$stage/source/third-party-licenses"

# Respect the installed SDK and its extension origins, including filtered
# remotes. A disposable build has no need for a rofiles-fuse cache mount.
flatpak-builder --disable-download --disable-rofiles-fuse \
    --state-dir="$stage/builder" --repo="$stage/repo" \
    "$stage/build" "$stage/$app_id.yml"
if [ ! -s "$stage/build/files/share/app-info/xmls/$app_id.xml.gz" ]; then
    "$project/packaging/compose-appstream.sh" "$stage/build/files"
    flatpak build-export --update-appstream "$stage/repo" "$stage/build" master
fi
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    "$stage/repo" "$destination" "$app_id" master

version=$(sed -n 's/^version = "\([0-9][^"]*\)"$/\1/p' Cargo.toml | head -n 1)
dbus-run-session -- python3 "$project/packaging/verify-flatpak.py" "$destination" "$version"
