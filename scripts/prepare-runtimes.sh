#!/usr/bin/env bash
# Prepare the user's runtime configuration folder and print its path. Each
# runtime missing there gets a copy of the plugin's preconfigured file, ready
# to edit; a file already there is never touched.
set -u
defaults="$(dirname "$(readlink -f "$0")")/../app/runtimes"
dir="${XDG_CONFIG_HOME:-$HOME/.config}/battlestation/runtimes"
mkdir -p "$dir" || exit 1
for file in "$defaults"/*.toml; do
  [ -e "$file" ] || continue
  cp -n "$file" "$dir/"
done
printf '%s\n' "$dir"
