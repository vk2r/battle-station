#!/usr/bin/env bash
# Build bin/engine and place all-smi's AMD companion (liball_smi_amd.so) beside it.
# Tools come from mise.toml: `mise install`, then `mise run build`.
# A build in bin/ is marked with the manifest version (bin/engine.version), so bin/run-engine
# runs it instead of downloading the Release. `scripts/build-engine.sh DIR` builds into DIR
# instead and marks nothing (release.yml stages the Release files that way).
#
# Cargo builds outside the plugin folder: Omarchy reloads a plugin whenever a file
# under ~/.config/omarchy/plugins/ changes, and a target/ dir there would keep
# triggering reloads during a build.
set -Eeuo pipefail

root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-${XDG_CACHE_HOME:-$HOME/.cache}/battle-station-engine/target}"

cargo build --locked --release --manifest-path "$root/app/Cargo.toml"

out="${1:-$root/bin}"
mkdir -p "$out"
[[ $out != "$root/bin" ]] || rm -f "$out/engine.version"
install -m 755 "$CARGO_TARGET_DIR/release/engine" "$out/engine"

# The companion must come from the same all-smi release as the crate (shared ABI).
all_smi="$(mise where github:lablup/all-smi 2>/dev/null || true)"
if [[ -f $all_smi/liball_smi_amd.so ]]; then
  install -m 755 "$all_smi/liball_smi_amd.so" "$out/liball_smi_amd.so"
elif [[ $out != "$root/bin" ]]; then
  echo "build-engine: liball_smi_amd.so not found (run 'mise install')" >&2
  exit 1
else
  echo "build-engine: liball_smi_amd.so not found (run 'mise install'); AMD GPUs will not be read" >&2
fi

[[ $out != "$root/bin" ]] || jq -r .version "$root/manifest.json" >"$out/engine.version"
ls -l "$out"
