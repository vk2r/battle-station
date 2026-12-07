#!/usr/bin/env bash
# Open the user's runtime configuration in the default file manager, with the
# preconfigured files prepare-runtimes.sh copies in.
set -u
dir="$(bash "$(dirname "$(readlink -f "$0")")/prepare-runtimes.sh")" || exit 1
exec xdg-open "$dir"
