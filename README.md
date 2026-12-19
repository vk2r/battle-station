![BattleStation — hardware monitor for your Omarchy bar, with local LLM support](preview.png)
English | [Español](README.es.md)

**See your GPU, CPU and RAM at a glance, right in the Omarchy bar, and what your local LLM is doing to them.**

BattleStation is a small Omarchy bar widget that monitors your hardware. If you run local models with **Llama.cpp**, **Ollama**, **LM Studio**, **vLLM**, **Basalt** or **Strata**, it also shows how much GPU memory they hold and how full their context is.

- **Live hardware:** GPU, CPU and RAM right in the bar, with GPU temperature and power in the panel.
- **Local LLMs:** the runtimes found on your machine, their VRAM, context and output, and **Detach** to free the GPU.
- **Floating widget:** pop the panel out and keep it on screen while you work.
- **BatteryProxy:** starts a runtime when a model is asked for something and stops it when idle, so the GPU can sleep.
- **Multilingual:** 8 languages.

## Install

Requires Omarchy Quattro on x86_64. Nothing needs to be compiled or downloaded: the plugin comes with the prebuilt engine of its version, built and attested by the GitHub Release.

```sh
omarchy plugin add https://github.com/vk2r/battle-station.git --enable
omarchy plugin enable io.github.vk2r.battle-station
```

### Requirements

- **Omarchy Quattro** with its plugin-capable Quickshell, on **x86_64**.
- **A GPU driver for your card:**
  - **NVIDIA:** the proprietary driver, which provides `libnvidia-ml.so`.
  - **AMD:** `libdrm`, which is part of a standard Omarchy install.
  - **Intel (Arc / Iris Xe):** the `i915` or `xe` kernel driver.

  Without a supported GPU, the CPU, RAM and runtime information still works.

- **`btop`**, for the **Trace** button and the right click.
- **`curl`, `jq` and systemd** (user session), used by **Detach**. They are normally already present on Omarchy.
- **Optional, only if you use them:**
  - A local LLM runtime: **Llama.cpp**, **Ollama**, **LM Studio** or **vLLM**. The runtimes section shows only the ones found on your machine.
  - **`llama-fit-params`**, shipped with Llama.cpp next to `llama-server`, to estimate the context memory of a Llama.cpp model.
  - **LM Studio's `lms` command**, for **Detach** to unload LM Studio models.

## How it works internally

```
/proc · GPU (all-smi) · runtimes' local APIs ──► engine (Rust) ──► EngineHub.qml ──► bar widget + panel
                                                  one JSON snapshot every 2 s
```

- **A small engine does the reading.** `bin/engine` (Rust, source in `app/`) runs while the widget is loaded and prints one JSON snapshot every two seconds. It uses under 1% of one CPU core and about 30 MiB of RAM.
- **One engine, many views.** `EngineHub.qml` runs a single engine process and shares its snapshots with every bar widget and the panel. This matters with several monitors, where Omarchy builds one bar per screen: they all read the same engine instead of each starting its own.
- **Hardware comes from the system.** CPU and RAM are read from `/proc`. GPU memory, load, temperature and power come from [all-smi](https://github.com/lablup/all-smi), which also tells the brand of the card.
- **Runtimes are asked only when they are already running.** The engine queries their local status endpoints on `127.0.0.1` (Llama.cpp 8080, Ollama 11434, LM Studio 1234, vLLM 8000, Basalt and Strata 8080) and tells them apart by their systemd unit and executable path. It sends nothing over the network, and it never starts, stops or reconfigures a runtime unless you turn on [BatteryProxy](#batteryproxy).
- **GPU memory per runtime** is taken from the GPU's per-process memory, so the bar can show how much VRAM the models hold, separate from the other apps.
- **The interface only draws.** The bar widget and the panel are QML; they show whatever the latest snapshot says. The only things that change a runtime are **Detach** and BatteryProxy, both your choice.

The engine is built by GitHub Actions for each version and carries a build provenance attestation; the plugin runs it only after checking it. More details, including how to build the engine yourself, are in [DEVELOPMENT.md](DEVELOPMENT.md).

## Usage

The widget lives in the bar and opens a panel with a click. It looks different depending on whether it finds a local LLM runtime on your machine:

<table>
  <tr>
    <th align="center">With runtimes</th>
    <th align="center">Without runtimes</th>
  </tr>
  <tr>
    <td align="center" valign="top"><img src="assets/preview/bar-with-runtimes.png" alt="Bar with a model loaded"></td>
    <td align="center" valign="top"><img src="assets/preview/bar-without-runtimes.png" alt="Bar with no model loaded"></td>
  </tr>
  <tr>
    <td align="center" valign="top"><img src="screenshots/with-runtimes.png" alt="Panel with a runtime"></td>
    <td align="center" valign="top"><img src="screenshots/without-runtimes.png" alt="Panel without runtimes"></td>
  </tr>
</table>

- **Left click** opens the panel.
- **Right click** opens btop.

When the panel opens, its rings fill up from zero to their current values.

### The bar

Three level meters show **CPU**, **RAM** and **GPU load**. A ring appears only while a model is loaded and shows the GPU memory the models hold. The meters pulse while the GPU is generating.

Hover the widget to see the figures behind the meters:

![Bar tooltip](screenshots/tooltip.png)

The tooltip also shows the generation speed of the loaded model (tokens per second, live and average) on Llama.cpp with `--metrics`, and on vLLM.

### GPU colour

The brand of your GPU is detected automatically and the plugin is coloured to match: the **GPU load** meter, in the bar and in the panel, is green for NVIDIA, red for AMD and blue for Intel. With another card it keeps the default colour.

### The panel

- **GPU memory** as a ring, split into _Models_, _Apps_ and _Free_.
- **Load**, **CPU** and **RAM** rings, with temperature and power for the GPU.
- **Runtimes:** Llama.cpp, Ollama, LM Studio, vLLM, Basalt and Strata, only the ones found on your machine. A running one gets its own card with its state, model, context and output fill, VRAM, CPU and RAM. With no runtime installed, the section is hidden.
- **Context and output bars** turn green, yellow, orange and red as they fill up (50%, 75% and 90%).
- **Detach** frees the GPU memory by unloading every loaded model. Ollama, LM Studio, Basalt, Strata and the Llama.cpp router keep running and load a model again on the next request. A `llama-server` without the router, or vLLM, cannot unload a model, so its user systemd service is stopped instead.
- **Trace** opens btop.

The plugin only reads information. It never starts, stops or changes a runtime unless you click **Detach** or turn on BatteryProxy.

### Floating widget

The pin (📌) at the top right of the panel pops it out as a floating card that stays on screen above your windows, so you can watch the GPU while a model works. Drag it by its header and set its width from its corner; its height always follows the content. Its width, position and screen are remembered. Click the pin again to dock it back to the bar.

### Settings

![Settings](screenshots/settings.png)

Open them with the gear (⚙) at the top right of the panel; **← Back**, Backspace or Esc closes them.

- **Language:** English, German, French, Spanish, Italian, Portuguese, Dutch or Polish. By default it follows your keyboard layout, then your system locale.
- **GPU:** the card to follow, if you have more than one. By default, the one with the most memory.
- **Items:** choose which meters the bar shows: CPU, RAM, LOAD and MODELS.
- **BatteryProxy:** turns it on or off. **Config** opens your runtime settings (see below).

## BatteryProxy

On a laptop with a dedicated GPU, just asking a runtime for its status every two seconds keeps the dedicated GPU awake and drains the battery. BatteryProxy puts a small proxy in front of each runtime so the GPU only wakes up when a model is really used.

![Runtime ready behind BatteryProxy](screenshots/batteryproxy-ready.png)

**How it works:**

- **One port per runtime.** BatteryProxy listens on `127.0.0.1` on its own port, in front of the runtime's official one. Point your apps at the BatteryProxy port (you can change the ports):

  | Runtime   | BatteryProxy | Runtime (official port) |
  | --------- | ------------ | ----------------------- |
  | Llama.cpp | `9080`       | `8080`                  |
  | Ollama    | `9434`       | `11434`                 |
  | LM Studio | `9234`       | `1234`                  |
  | vLLM      | `9000`       | `8000`                  |
  | Basalt    | `9081`       | `8080`                  |
  | Strata    | `9082`       | `8080`                  |

- **Model calls wake the runtime.** A request that needs a model (chat, completions, embeddings, rerank, TTS... the list is per runtime) starts the runtime if it is down, waits until it answers its health check and then forwards the request untouched, streaming included (SSE, chunked and WebSockets). Unknown requests also wake it, so nothing new is ever lost.
- **Monitoring never wakes it.** Status requests (`/health`, `/models`, `/metrics`, `/slots`, `/api/ps`, ...) are forwarded while the runtime is up and answered by BatteryProxy while it is down, with an empty reply or the last answer it remembers. The widget reads the runtimes through these ports too, so watching the bar does not wake the GPU.
- **Idle runtimes go back to sleep.** After 90 s without model calls (requests still in progress count as use), the runtime is stopped or its models unloaded: Llama.cpp and vLLM are stopped, LM Studio unloads and stops its server and daemon, and Ollama keeps its service but unloads the models.
- **Your own services.** If a runtime is already kept running by a service of your user (for example a `llama-router.service` that starts Llama.cpp at login), BatteryProxy takes it over when it starts: it remembers whether the service was enabled and running, disables it and stops it. From then on it starts that service on the first model call and stops it after 90 s without use, so the runtime really sleeps (Llama.cpp shows no RAM). Turning BatteryProxy off in Settings puts every service back as it was: enabled again if it was enabled, started if it was running. It never touches services of the system (such as Ollama's, installed by its official installer): that would need root, so Ollama keeps running and only its models are unloaded. This only works with the BatteryProxy ports: anything that still talks to the runtime's official port (Llama.cpp 8080) fails while its service sleeps, so point your apps at the BatteryProxy port. The record of what it took is `~/.local/state/battlestation/units.json`; if BatteryProxy stops or the bar restarts, the next BatteryProxy continues from it, and `engine restore` (in the plugin's `bin/`) puts the services back by hand.
- **How each runtime is started:** otherwise Llama.cpp and vLLM run as children of BatteryProxy (and stop with it), LM Studio through `lms daemon up` and `lms server start`. Ollama is left running as its own service and only its models are loaded and unloaded. BatteryProxy adds only what it needs to the command: the official port and, for Llama.cpp, `--metrics --slots` so the panel can show context and output.
- **The runtime list is remembered.** With BatteryProxy on, and always on hybrid laptops, the engine checks which runtimes are installed once and keeps the result in `~/.local/state/battlestation/engines.json`; it does not scan again until you press **Refresh** in the panel, because scanning can wake the dedicated GPU.
- **In the panel** a runtime waiting behind BatteryProxy shows **⚡ Ready**; its tooltip says on which port BatteryProxy listens.
- BatteryProxy runs apart from the widget's engine, so restarting the bar does not stop your runtimes. Turning it off in Settings stops it.

**Configuration.** Each runtime has a preconfigured TOML file in the plugin (`app/runtimes/`): ports, the command that starts it, which requests wake it, the idle time and what to do when idle. **Config** in Settings copies them to `~/.config/battlestation/runtimes/` and opens that folder; **Ask AI** opens your default Omarchy AI agent there, ready to help you edit them. Your file is laid over the plugin's key by key, so you can leave in it only what you change (for example `[idle] after = "5m"`, or the absolute path of `llama-server`) and still get the plugin's updates for the rest. vLLM reads its `vllm serve` settings from `~/vllm/config.yaml`.

## Update or remove

```sh
omarchy plugin add https://github.com/vk2r/battle-station.git --enable
```

```sh
omarchy plugin disable io.github.vk2r.battle-station
omarchy plugin remove io.github.vk2r.battle-station
```

Turn BatteryProxy off in Settings **before** you disable or remove the plugin: that puts back any service of yours it had taken over (see [Your own services](#batteryproxy)). If you removed the plugin with BatteryProxy on, the service stays disabled; read its name in `~/.local/state/battlestation/units.json` and run `systemctl --user enable --now <name>` (for example `llama-router.service`).

The plugin creates no services. Outside its own folder it only writes its settings into `~/.config/omarchy/shell.json` and, if you used BatteryProxy, `~/.local/state/battlestation/` and `~/.config/battlestation/` (the latter only if you pressed **Config**); remove those two folders to clean up completely.

## Acknowledgements

Thanks to [LLM Monitor](https://github.com/uBruckhaus/omarchy-llm-usage) for the project structure and some of the components BattleStation is built on.

## License

[MIT](LICENSE). The bundled engine includes [all-smi](https://github.com/lablup/all-smi) under the [Apache License 2.0](licenses/all-smi-Apache-2.0.txt); see [`licenses/THIRD-PARTY.txt`](licenses/THIRD-PARTY.txt) for the rest.
