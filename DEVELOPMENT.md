# Development notes

English | [Español](DEVELOPMENT.es.md)

Usage is in [README.md](README.md); this file covers what you need to change the plugin.

## Setup

The build tools are pinned in `mise.toml`: Rust, `protoc` (needed by all-smi's build script), the all-smi release that provides `liball_smi_amd.so`, `cargo-about` for the third-party license notice and `uv` for the preview scripts. `publish` also needs `git`, `curl`, `jq` and `cosign`, from the system.

```sh
mise install            # Rust, protoc, all-smi, cargo-about, uv
mise run build          # build bin/engine and copy bin/liball_smi_amd.so beside it
mise run test           # the engine's tests
mise run licenses       # regenerate licenses/THIRD-PARTY.txt (after changing dependencies)
mise run snapshot       # print one snapshot (bin/run-engine --once)
mise run validate       # omarchy plugin validate .
mise run preview        # regenerate preview.png from assets/presentation.pptx
mise run publish        # tag the version in manifest.json, push the tag to Forgejo, wait for its GitHub Release, then push main
mise run publish -- v1.2.0   # the same, after setting that version in manifest.json
```

- Cargo builds into `~/.cache/battle-station-engine/target`, outside the plugin folder, because Omarchy reloads a plugin whenever a file in it changes.
- On `dev`, `bin/` tracks only `run-engine`. Omarchy installs plugins with a plain `git clone` of `main` and never builds, so `main` carries the engine of its version in `bin/`, committed by `publish.sh` from that version's verified GitHub Release (see [Binaries and releases](#binaries-and-releases)). `mise run build` writes `bin/engine`, `bin/liball_smi_amd.so` and `bin/engine.version` (the manifest version), which git ignores; `bin/run-engine` runs that build while it matches the manifest version. Use it for testing, or for other architectures (e.g. aarch64), where it is run once in the plugin folder.
- Commit `app/Cargo.lock`, and `licenses/THIRD-PARTY.txt` after `mise run licenses`, when the dependencies change.
- The all-smi crate (`app/Cargo.toml`) and the all-smi tool in `mise.toml` must stay on the same version: the engine loads the companion library through a versioned ABI.
- The JSON the engine prints is the contract with the QML (`EngineHub.qml` → `BarWidget.qml` / `Panel.qml`); keep its shape when changing the engine.
- `mise run preview` runs `scripts/make-preview.py` through `uv`, which installs its pinned Pillow in an isolated environment, and draws the first slide of `assets/presentation.pptx` (1920×1080 pt) as `preview.png` at 2400×1350, the image the README and the plugin marketplace show. The slide uses a plain `#150a1b` background, JetBrains Mono throughout and the yellow (`#d4a600`) of the reticle and tagline. Its pieces sit in `assets/` beside their sources: the reticle, title and tagline (`battlestation-icon/title/subtitle.svg/png`); the five-item feature list in Mission's format, a yellow diamond, the name in white and one grey line under it (`features/feature-*.svg/png`); a footer row with the `Compatible with:` label and one yellow-outlined pill per runtime (`features/compatible-with`, `pills/pill-*`) and, right-aligned with the panels, the `Works with:` label with each GPU brand's swatch and name (`features/works-with`, `features/brand-*`); and in `preview/` the bar strip over each panel plus the captures, taken on HDMI-A-1 at its 1.33 scale: `panel-with-runtimes.png` (the live panel), `panel-without-runtimes.png` (`screenshots/without-runtimes.png` with the current header) and `card-batteryproxy.png` (the BatteryProxy card from Settings, cropped to its own border); both panels sit in their yellow frame. `scripts/make-slide-assets.py` (`uv run --script scripts/make-slide-assets.py`, needs JetBrains Mono and `rsvg-convert`) writes the drawn pieces as SVG with outlined text plus a PNG at slide size, with the words and colours at its top. Edit the presentation, not the images, and regenerate the preview.

## Engine details

- **One-shot llama.cpp tools** (`llama-tts`, `llama-cli`, `llama-mtmd-cli`, ...) count as llama.cpp while they run. They have no HTTP API, so they show model, VRAM, CPU, RAM and the parent program, but no context or output buffers.
- **Evicted memory (AMD).** VRAM the driver moved to system RAM is read from DRM `fdinfo` (`amd-requested-vram` minus `drm-resident-vram`) and shown as the `!` in the bar; other drivers do not expose it.DD
- **Context and output buffers.** llama.cpp: tokens from `/slots`, with the KV-cache size projected once per model load by `llama-fit-params` (CPU only). vLLM: KV-cache fill from `/metrics`, no output limit. Ollama and LM Studio: configured context size only.
- **Installed or not** is checked about once a minute (command on `PATH`, systemd unit or `~/.lmstudio`), so a runtime never installed shows _not installed_ instead of _stopped_.
- **Hybrid laptops** (two display adapters in `/sys/class/drm` plus a portable chassis or a battery, read from sysfs only, never from the GPU): the engine validates the runtimes once (the check above plus a readable configuration: the defaults in `app/runtimes/<id>.toml`, `llama.toml` for llama.cpp, with the user's optional `$XDG_CONFIG_HOME/battlestation/runtimes/<id>.toml` (default `~/.config`) laid on top key by key; the user file holds only what it changes, so plugin updates keep reaching the rest), keeps the result in `$XDG_STATE_HOME/battlestation/engines.json` (default `~/.local/state`) and stops rescanning. BatteryProxy on (Settings) does the same on any machine. The panel's Refresh button, next to RUNTIMES, shows in both cases; it writes `refresh` to the engine's stdin and the engine validates again. The snapshot carries `hybrid`, `cached` (hybrid or BatteryProxy) and `validated` (Unix time). `BATTLESTATION_HYBRID=1|0` forces the detection and `BATTLESTATION_CONFIG_DIR` points at another defaults folder.
- **User services taken over.** When `engine proxy` starts and the process on a runtime's upstream port lives in a user unit (cgroup `user@UID.service/.../X.service`, a real unit file that is `enabled` or `disabled`) and the runtime's `[lifecycle] mode` is `child`, `app/src/units.rs` records the unit and whether it was enabled and active in `$XDG_STATE_HOME/battlestation/units.json` (before touching it), runs `systemctl --user disable` and `stop`, and the runtime behaves as `systemd-user` with that unit (the user's TOML is never written). System services (`system.slice`), scopes and transient or static units are never taken, and there is no sudo. SIGUSR1 (sent by `stop_running`, i.e. BatteryProxy turned off in Settings, or by `engine restore`) makes the proxy put the units back (enable if it was enabled, start or stop to match) and delete the file; with no proxy running the engine does the same from the file. SIGTERM (bar restart, another widget's engine) leaves them taken and does not stop them on exit; the next `engine proxy` reads the file, keeps them disabled and carries on, so a dead proxy never strands a unit for good.
- **Detach** runs `scripts/free-gpu.sh`; it only touches user systemd units, never root.

## Settings and languages

Translations live in `lang/`. Without a choice, the language follows the Hyprland keyboard layout, then `LC_ALL` / `LC_MESSAGES` / `LANG`, then English.

Settings are stored in the widget's entry in `~/.config/omarchy/shell.json`: `language`, `gpu`, and `showCpu` / `showRam` / `showLoad` / `showModels` (only stored as `false`; the default removes the key).

## Binaries and releases

The engine is not in git on `dev`; on `main` it is, added by `publish.sh` from the Release. A version is one thing: `manifest.json` holds the number, the tag `vX.Y.Z` points at the commit with that number, and [`release.yml`](.github/workflows/release.yml) builds the engine from exactly that commit when the tag reaches GitHub. Its build job (read-only token, no secrets) checks that the tag equals the `version` in `manifest.json` (`app/Cargo.toml` keeps its own version), builds `engine` and `liball_smi_amd.so`, runs the tests and writes `SHA256SUMS`; a second job that never checks out repository code attests both files with GitHub's build provenance and publishes the Release `vX.Y.Z` with `engine`, `liball_smi_amd.so`, `SHA256SUMS` and `provenance.sigstore.json`. GitHub commits nothing back to a branch.

`EngineHub.qml` runs `sh bin/run-engine`, which:

1. runs `bin/engine` if `bin/engine.version` names the manifest version (the engine that came with `main`, a Release downloaded before, or a local `mise run build`). This is the normal path: an installed plugin downloads nothing;
2. otherwise (a checkout without its engine, e.g. the tag itself) downloads the four assets from `https://github.com/vk2r/battle-station/releases/download/vX.Y.Z/` (HTTPS only, with timeouts and a size limit), requires both checksums to match, **and** requires the build attestation of both files to be valid for `vk2r/battle-station` and `release.yml@refs/tags/vX.Y.Z` (checked with `cosign verify-blob-attestation`, so `cosign` must be installed). Only then it installs `bin/engine` and `bin/liball_smi_amd.so`, writes `bin/engine.version` and runs it.

The engine stays at `bin/engine`: it finds `app/runtimes` from its own path, BatteryProxy recognises it by that name, and all-smi loads `liball_smi_amd.so` from beside it. Without network, or if a check fails, it runs no engine: it prints `{"error":"engine_unavailable","version":"X.Y.Z","reason":"..."}`, exits 3, and the hub tries again after a minute. It never runs an engine of another version. The checksums come from the same Release as the files, so they only prove the download is intact, not who built it; the attestation is what does, so without `cosign` the launcher fails closed. The only way past it is `BATTLESTATION_SKIP_ATTESTATION=1` in the engine's environment, which accepts the checksums alone and warns on every run. `BATTLESTATION_REPO` and `BATTLESTATION_RELEASE_BASE` (which admits `file://`) exist for tests and only count with `BATTLESTATION_TEST=1`. `sh bin/run-engine --verify-only DIR` downloads and verifies a Release into an empty directory with the same checks (and no opt-out), installing and running nothing; `publish.sh` uses it.

Branches: daily work goes on `dev`; `main` only moves with published versions and always points at the **engine commit** of a tag: the tagged release commit plus one commit `📦 engine vX.Y.Z` that adds `bin/engine`, `bin/liball_smi_amd.so`, `bin/engine.version`, `bin/SHA256SUMS` and `bin/provenance.sigstore.json` (an engine cannot be inside the commit it is built from, so the tag stays one commit behind). `omarchy plugin update` pulls `main`, so the interface and the engine arrive together, in the same version, and the plugin writes nothing in its own folder.

Publish with `mise run publish` (`scripts/publish.sh`), on `dev` with a clean tree; `mise run publish -- v1.2.0` first sets that version in `manifest.json` and commits it. It only writes to Forgejo; GitHub is only read. Forgejo has a push mirror to GitHub (branch filter `main`, so `dev` exists only on Forgejo; tags are always pushed). `main` never receives `dev`'s commits: the script builds a **release commit** with `dev`'s tree minus the dev-only paths (`PUBLISH_DEV_ONLY`, by default `scripts/publish.sh` and `development`), message `🔖 vX.Y.Z`, whose parent is Forgejo's `main`. Then:

1. it creates the annotated tag `vX.Y.Z` on the release commit and pushes **only the tag** to Forgejo (`main` stays where it was, so the mirror cannot carry a `main` whose engine does not exist);
2. it waits for the Release `vX.Y.Z` on GitHub with its four assets (polling every `PUBLISH_POLL_INTERVAL` s, at most `PUBLISH_TIMEOUT` s, 1800 by default; `GITHUB_TOKEN` is optional, for the rate limit; without it the token of a logged-in `gh` is used) and for the `release.yml` run of that commit to finish, and stops early if it failed;
3. it requires that run to have succeeded and verifies the assets with `bin/run-engine --verify-only`; any failure stops here with `main` untouched;
4. it commits the files it has just verified into `bin/` on top of the release commit (the engine commit, which changes nothing else);
5. only then it pushes the engine commit as `main` to Forgejo (a fast-forward), and the mirror carries it to GitHub.

If the time runs out it stops before step 3; run `mise run publish` again to keep waiting. If the build failed, the tag stays: fix it and publish a new version (a published tag is never moved).

The script does not use git remotes. It reads `FORGEJO_URL` and `GITHUB_URL` from `.env` at the repository root (ignored by git). A value ending in `.git` is the full repository URL; otherwise it is the account and the folder name is appended:

```sh
FORGEJO_URL=ssh://git@git.vk-studios.net:2222/vk3r          # + battle-station-plugin.git
GITHUB_URL=git@github.com:vk2r/battle-station.git
```

To check a Release by hand:

```sh
sha256sum -c SHA256SUMS
for f in engine liball_smi_amd.so; do
  cosign verify-blob-attestation --bundle provenance.sigstore.json --type slsaprovenance1 \
    --certificate-identity https://github.com/vk2r/battle-station/.github/workflows/release.yml@refs/tags/vX.Y.Z \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com "$f"
done
```
