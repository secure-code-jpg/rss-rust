#!/bin/sh
set -eu

files=$1
app_id=local.plainrss.Reader
catalog_dir=$files/share/app-info
stage=$(mktemp -d)
trap 'rm -rf -- "$stage"' EXIT

if [ -n "${APPSTREAM_COMPOSE:-}" ]; then
    set -- "$APPSTREAM_COMPOSE"
else
    set -- appstreamcli compose
fi
"$@" --no-net --prefix=/ --origin=flatpak --result-root="$stage" \
    --components="$app_id" "$files"
install -Dm644 "$stage/share/swcatalog/xml/flatpak.xml.gz" \
    "$catalog_dir/xmls/$app_id.xml.gz"
for size in 64x64 128x128; do
    install -Dm644 "$stage/share/swcatalog/icons/flatpak/$size/$app_id.png" \
        "$catalog_dir/icons/flatpak/$size/$app_id.png"
done
