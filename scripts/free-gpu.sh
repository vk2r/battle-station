#!/usr/bin/env bash
# Free the GPU memory held by local LLM runtimes. Models are unloaded through
# each runtime's own API where it has one, so its service keeps running and
# loads them again on the next request:
#   llama.cpp router  POST /models/unload for every loaded model
#   Basalt            POST /models/unload for every loaded model
#   Strata            POST /models/unload for every loaded model
#   Ollama            keep_alive 0 for every model in memory
#   LM Studio         lms unload --all (its daemon keeps running)
# A llama-server without the router, vLLM and Seppia cannot unload a model: the user
# systemd unit that owns the process is stopped instead (whatever its name),
# which ends its workers (KillMode=control-group). Unsloth's inference servers (`unsloth studio`, `unsloth run`; never training or other
# subcommands) are stopped whole (their unit, unless it also runs another subcommand, or SIGTERM to the process of ours, which ends its llama-server children, the
# embeddings one too: unloading the chat model leaves that one on the GPU). Nothing
# outside the user's own units and processes is touched, and nothing runs as root.
#
# With an engine id (llamacpp, ollama, lmstudio, vllm, seppia, unsloth, basalt, strata) only
# that engine is freed; without one, all of them.
#
# With BatteryProxy on, it goes first: it frees what it started (and notes
# that the runtime was freed on purpose); the engines it names are left alone.
set -u

only="${1:-}"
freed=0
detached=""
engine="$(dirname "$0")/../bin/engine"
if [[ -x $engine ]] && detached=$("$engine" detach ${only:+"$only"} 2>/dev/null); then
  freed=1
fi
want() { [[ -z $only || $only == "$1" ]] && ! grep -qx "$1" <<<"$detached"; }

api() { curl -fsS --max-time 5 "$@"; }

# The user systemd unit a process belongs to, e.g. llama-router.service.
user_unit() {
  sed -n 's#^0::/user.slice/user-[0-9]*\.slice/user@[0-9]*\.service/\(.*/\)\{0,1\}\([^/]*\.service\)$#\2#p' "/proc/$1/cgroup" 2>/dev/null
}

# A llama-server (pid) that Unsloth Studio runs: its own executable sits in an Unsloth folder.
# (A model path with "unsloth" in it does not make a plain llama-server one.)
unsloth_child() {
  tr '\0' '\n' <"/proc/$1/cmdline" 2>/dev/null | head -n 1 | grep -qi unsloth
}

# An `unsloth` process (pid) that serves inference: the subcommand after the executable
# (python, -m and the script path skipped) is `studio` or `run`.
unsloth_server() {
  local arg seen=0
  while IFS= read -r arg; do
    if ((seen)); then
      [[ $arg == studio || $arg == run ]]
      return
    fi
    [[ ${arg##*/} == unsloth ]] && seen=1
  done < <(tr '\0' '\n' <"/proc/$1/cmdline" 2>/dev/null)
  return 1
}

stop_units_of() {
  local pid unit
  for pid in "$@"; do
    unit="$(user_unit "$pid")"
    [[ -n $unit ]] && systemctl --user stop "$unit" 2>/dev/null
  done
}

# llama.cpp: the router lists its models; a plain llama-server has no /models
# states, so its unit is stopped.
if want llamacpp && pids=$(pgrep -u "$UID" -x llama-server); then
  listing=$(api http://127.0.0.1:8080/models 2>/dev/null)
  if jq -e '.data[0].status' >/dev/null 2>&1 <<<"$listing"; then
    models=$(jq -r '.data[] | select(.status.value | IN("loaded", "loading", "sleeping")) | .id' <<<"$listing")
    while IFS= read -r model; do
      [[ -n $model ]] || continue
      api -X POST -H 'Content-Type: application/json' \
        -d "$(jq -cn --arg model "$model" '{model: $model}')" \
        http://127.0.0.1:8080/models/unload >/dev/null && freed=1
    done <<<"$models"
  else
    # Not a router: LM Studio's and Ollama's engines share the name, leave them alone.
    for pid in $pids; do
      grep -qE 'ollama|lm-studio|\.lmstudio' "/proc/$pid/cmdline" 2>/dev/null && continue
      unsloth_child "$pid" && continue
      stop_units_of "$pid" && freed=1
    done
  fi
fi

# Basalt (basalt-inference.service): unload every loaded model; the server keeps running
# and loads a model again on the next request.
if want basalt && { pgrep -u "$UID" -f -- '-m serve\.server' >/dev/null || pgrep -u "$UID" -x basalt >/dev/null; }; then
  basalt_port=$(jq -r '.server.port // 8080' "$HOME/.config/basalt/basalt_config.json" 2>/dev/null)
  [[ $basalt_port =~ ^[0-9]+$ ]] || basalt_port=8080
  listing=$(api "http://127.0.0.1:$basalt_port/models" 2>/dev/null)
  if jq -e '.data[0].owned_by == "basalt"' >/dev/null 2>&1 <<<"$listing"; then
    models=$(jq -r '.data[] | select(.status.value == "loaded") | .id' <<<"$listing")
    while IFS= read -r model; do
      [[ -n $model ]] || continue
      api -X POST -H 'Content-Type: application/json' \
        -d "$(jq -cn --arg model "$model" '{model: $model}')" \
        "http://127.0.0.1:$basalt_port/models/unload" >/dev/null && freed=1
    done <<<"$models"
  fi
fi

# Strata (managed runtime or serve.server): Basalt is a fork of Strata and speaks the same
# API, so unload through /models/unload and leave the runtime up. Only serve.server /
# strata_control processes are looked at; /usr/bin/strata is an unrelated GTK file manager.
if want strata && pids=$(pgrep -u "$UID" -f 'serve[./]server|strata_control\.runtime'); then
  strata_ports="8080"
  for pid in $pids; do
    cmd=$(tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null)
    case $cmd in *basalt*) continue ;; esac
    if [[ $cmd =~ --port[=\ ]([0-9]+) ]]; then
      strata_ports="${BASH_REMATCH[1]} $strata_ports"
    elif [[ $cmd =~ --config[=\ ]([^ ]+) ]]; then
      port=$(jq -r '.server.port // .port // .profile.port // empty' "${BASH_REMATCH[1]}" 2>/dev/null)
      [[ $port =~ ^[0-9]+$ ]] && strata_ports="$port $strata_ports"
    fi
  done
  for strata_port in $strata_ports; do
    health=$(api "http://127.0.0.1:$strata_port/health" 2>/dev/null)
    listing=$(api "http://127.0.0.1:$strata_port/models" 2>/dev/null)
    jq -e '.data[0].status.value != null' >/dev/null 2>&1 <<<"$listing" || continue
    jq -e '.service == "basalt"' >/dev/null 2>&1 <<<"$health" && continue
    models=$(jq -r '.data[] | select(.status.value == "loaded") | .id' <<<"$listing")
    while IFS= read -r model; do
      [[ -n $model ]] || continue
      api -X POST -H 'Content-Type: application/json' \
        -d "$(jq -cn --arg model "$model" '{model: $model}')" \
        "http://127.0.0.1:$strata_port/models/unload" >/dev/null && freed=1
    done <<<"$models"
    break
  done
fi

# Ollama (user or system service alike): drop every resident model right away.
if want ollama && pgrep -x ollama >/dev/null; then
  while IFS= read -r model; do
    [[ -n $model ]] || continue
    api -X POST -d "$(jq -cn --arg model "$model" '{model: $model, keep_alive: 0}')" \
      http://127.0.0.1:11434/api/generate >/dev/null && freed=1
  done < <(api http://127.0.0.1:11434/api/ps 2>/dev/null | jq -r '.models[]?.name' 2>/dev/null)
fi

# vLLM keeps its model for the life of the server.
if want vllm && pids=$(pgrep -u "$UID" -f 'vllm(\s+serve|\.entrypoints)'); then
  stop_units_of $pids && freed=1
fi

# Seppia holds one model for the life of the process: its user unit is stopped.
if want seppia && pids=$(pgrep -u "$UID" -x seppia); then
  stop_units_of $pids && freed=1
fi

# Unsloth Studio holds its llama-server children (chat model, and an embeddings server
# that outlives an unload) for the life of the process: stop it whole, its unit or else
# the process of ours; Studio ends its children on SIGTERM. Only inference servers
# (`unsloth studio`, `unsloth run`) are freed; training and other subcommands are left
# alone, and so is a unit that also runs one of them.
# (Matched by command line: a console script's process name is that of its interpreter.)
if want unsloth && pids=$(pgrep -u "$UID" -f '(^|[ /])unsloth( |$)'); then
  busy_units=" "
  for pid in $pids; do
    unsloth_server "$pid" && continue
    unit="$(user_unit "$pid")"
    [[ -n $unit ]] && busy_units+="$unit "
  done
  for pid in $pids; do
    unsloth_server "$pid" || continue
    unit="$(user_unit "$pid")"
    if [[ -z $unit ]]; then
      kill -TERM "$pid" 2>/dev/null && freed=1
    elif [[ $busy_units != *" $unit "* ]]; then
      stop_units_of "$pid" && freed=1
    fi
  done
fi
# Children left behind with no Studio (its llama-server by its Unsloth path, never a plain one).
if want unsloth; then
  for pid in $(pgrep -u "$UID" -x llama-server); do
    unsloth_child "$pid" || continue
    if [[ -n $(user_unit "$pid") ]]; then
      stop_units_of "$pid" && freed=1
    else
      kill -TERM "$pid" 2>/dev/null && freed=1
    fi
  done
fi

# LM Studio: unload all models, keep the daemon.
lms_bin="$(command -v lms || echo "$HOME/.lmstudio/bin/lms")"
if want lmstudio && [[ -x $lms_bin ]] && pgrep -f "lm-studio --run-as-service|\.lmstudio/extensions" >/dev/null; then
  "$lms_bin" unload --all >/dev/null 2>&1 && freed=1
fi

if ((freed)); then
  notify-send -a "Engines" "GPU memory freed" "Local LLM models were unloaded." 2>/dev/null || true
else
  notify-send -a "Engines" "Nothing to free" "No local LLM model was holding GPU memory." 2>/dev/null || true
fi
