#!/bin/sh
set -eu

vendor=$1
destination=$2
mkdir -p "$destination"
for dependency in "$vendor"/*; do
    name=${dependency##*/}
    find "$dependency" -maxdepth 1 -type f \( -iname 'license*' -o -iname 'licence*' \
        -o -iname 'copying*' -o -iname 'notice*' -o -iname 'copyright*' -o -iname 'unlicense*' \) \
        -exec install -Dm644 -t "$destination/$name" {} +
done

# Cargo's Git vendor layout omits the egui workspace's shared license files.
project=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
cp -R "$project/licenses/egui" "$destination/"
for fonts in "$vendor"/epaint_default_fonts-*/fonts; do
    find "$fonts" -maxdepth 1 -name '*.txt' \
        -exec install -Dm644 -t "$destination/egui/fonts" {} +
done
