pragma Singleton
import QtQuick
import Quickshell
import Quickshell.Io

// The one engine behind every bar widget. Quickshell builds a bar per monitor
// and each bar builds its own BarWidget, so a collector inside the widget
// would start one engine per monitor, all printing the same snapshot. Widgets
// attach here instead; the engine runs while at least one is attached.
Scope {
  id: hub

  // Latest snapshot, shared by every widget.
  property var stats: ({})
  property var consumers: []

  // Every widget reads the same shell.json entry, so the first one speaks for all.
  readonly property string gpuSetting: consumers.length > 0 ? String(consumers[0].gpuSetting) : "auto"
  readonly property bool batteryProxy: consumers.length > 0 && consumers[0].batteryProxy === true
  // The idle timeout picked on BatteryProxy's settings card; the engine passes it to the proxy.
  readonly property int batteryProxyIdle: consumers.length > 0 ? consumers[0].batteryProxyIdle : 90
  // run-engine starts the engine of this plugin's version (bin/engine, which comes with the plugin).
  readonly property string runEngine: Qt.resolvedUrl("bin/run-engine").toString().replace(/^file:\/\//, "")

  // Floating mode of the panel: its state lives in this widget's own shell.json
  // entry, read here once for every bar's panel. A drag saves four numbers in a
  // row, so a change stays in `pendingChanges` until the file shows it; without
  // that, each save would be built on an entry that does not have the last one yet.
  readonly property string entryId: consumers.length > 0 ? String(consumers[0].moduleName) : ""
  readonly property string configPath: Quickshell.env("HOME") + "/.config/omarchy/shell.json"
  property var diskEntry: null
  property var pendingChanges: ({})
  property var entry: ({})
  readonly property bool entryReady: diskEntry !== null
  onEntryIdChanged: configFile.reload()

  function findEntry(cfg) {
    if (hub.entryId === "") return null
    var layout = cfg && cfg.bar && cfg.bar.layout ? cfg.bar.layout : null
    var sections = layout ? Object.keys(layout) : []
    for (var i = 0; i < sections.length; i++) {
      var list = layout[sections[i]] || []
      for (var j = 0; j < list.length; j++)
        if (list[j] && String(list[j].id) === hub.entryId) return list[j]
    }
    var plugins = cfg && Array.isArray(cfg.plugins) ? cfg.plugins : []
    for (var k = 0; k < plugins.length; k++)
      if (plugins[k] && String(plugins[k].id) === hub.entryId) return plugins[k]
    return null
  }

  function applyDisk(text, now) {
    var cfg = null
    try { cfg = JSON.parse(text) } catch (e) { return }
    var found = hub.findEntry(cfg)
    if (!found) return
    var disk = JSON.parse(JSON.stringify(found))
    var pending = {}
    for (var key in hub.pendingChanges) {
      var change = hub.pendingChanges[key]
      var shown = change.remove ? !Object.prototype.hasOwnProperty.call(disk, key) : JSON.stringify(disk[key]) === JSON.stringify(change.value)
      if (!shown && now - change.at < 3000) pending[key] = change
    }
    hub.pendingChanges = pending
    hub.diskEntry = disk
    hub.recompute()
  }

  function recompute() {
    var merged = JSON.parse(JSON.stringify(hub.diskEntry || {}))
    for (var key in hub.pendingChanges) {
      var change = hub.pendingChanges[key]
      if (change.remove) delete merged[key]
      else merged[key] = change.value
    }
    hub.entry = merged
  }

  function setting(key, fallback) {
    return hub.entry && Object.prototype.hasOwnProperty.call(hub.entry, key) ? hub.entry[key] : fallback
  }

  function flag(key, fallback) {
    var stored = String(hub.setting(key, fallback)).toLowerCase()
    if (fallback) return ["false", "0", "no", "off", "null", ""].indexOf(stored) < 0
    return ["true", "1", "yes", "on"].indexOf(stored) >= 0
  }

  function number(key, fallback) {
    var raw = hub.setting(key, fallback)
    // null, arrays or booleans in a hand-edited file are not numbers.
    if (typeof raw !== "number" && typeof raw !== "string") return fallback
    var stored = Number(raw)
    return raw !== "" && isFinite(stored) ? stored : fallback
  }

  // Saves one key; a value equal to `fallback` removes it, so the default entry stays clean.
  function save(key, value, fallback) {
    var shell = hub.consumers.length > 0 && hub.consumers[0].bar ? hub.consumers[0].bar.shell : null
    if (!hub.entryReady || !shell || typeof shell.updateEntryInline !== "function") return
    var remove = value === fallback
    var next = JSON.parse(JSON.stringify(hub.entry))
    if (remove) delete next[key]
    else next[key] = value
    var pending = Object.assign({}, hub.pendingChanges)
    pending[key] = { remove: remove, value: value, at: Date.now() }
    hub.pendingChanges = pending
    hub.recompute()
    shell.updateEntryInline(hub.entryId, next)
  }

  readonly property bool floating: hub.flag("floating", false)
  readonly property string floatScreen: String(hub.setting("floatScreen", ""))
  readonly property real floatX: hub.number("floatX", -1)
  readonly property real floatY: hub.number("floatY", -1)
  readonly property real floatW: hub.number("floatW", -1)
  // Hidden by the bar icon; not saved, so a new session shows the card again.
  property bool floatHidden: false

  FileView {
    id: configFile
    path: hub.configPath
    watchChanges: true
    printErrors: false
    onLoaded: hub.applyDisk(text(), Date.now())
    onFileChanged: reload()
  }

  // Hybrid laptops only: have the engine check the runtimes again (it saves the result).
  function refresh() {
    if (collector.running) collector.write("refresh\n")
  }

  function attach(widget) {
    if (consumers.indexOf(widget) < 0) consumers = consumers.concat([widget])
  }
  function detach(widget) {
    consumers = consumers.filter(function(known) { return known !== widget })
  }

  // The engine never starts a runtime; it only reads /proc, the GPU (all-smi)
  // and the runtimes' local APIs, and streams a JSON snapshot every two seconds.
  Process {
    id: collector
    stdinEnabled: true
    // --gpu points every number in the snapshot at the picked card; --battery-proxy
    // reads the runtimes through BatteryProxy's ports.
    command: ["sh", hub.runEngine]
      .concat(hub.gpuSetting !== "" && hub.gpuSetting !== "auto" ? ["--gpu", hub.gpuSetting] : [])
      .concat(hub.batteryProxy ? ["--battery-proxy", "--idle-timeout", String(hub.batteryProxyIdle)] : [])
    stdout: SplitParser {
      onRead: function(line) {
        try {
          var data = JSON.parse(line)
          if (!data.error) hub.stats = data
        } catch (e) { /* partial line during shutdown */ }
      }
    }
    onExited: function(exitCode) {
      if (hub.consumers.length === 0) return
      // A stop we asked for (new GPU, last widget gone) comes back at once;
      // a crash waits five seconds, and an engine that could not be downloaded
      // or verified (exit 3) a minute.
      if (hub.stopped) quickRestart.start()
      else { restart.interval = exitCode === 3 ? 60000 : 5000; restart.start() }
    }
  }

  property bool stopped: false
  onConsumersChanged: {
    if (consumers.length === 0) {
      if (collector.running) { stopped = true; collector.running = false }
    } else if (!collector.running && !restart.running && !quickRestart.running) {
      quickRestart.start()
    }
  }
  onGpuSettingChanged: hub.restartEngine()
  onBatteryProxyChanged: hub.restartEngine()
  // A new timeout goes to the running engine on stdin, which hands it to BatteryProxy at once; the
  // command line above carries it to the next start.
  onBatteryProxyIdleChanged: if (collector.running && hub.batteryProxy) collector.write("idle " + hub.batteryProxyIdle + "\n")
  function restartEngine() {
    if (consumers.length === 0) return
    if (collector.running) { stopped = true; collector.running = false }
    else quickRestart.start()
  }
  Timer { id: quickRestart; interval: 300; onTriggered: { hub.stopped = false; if (hub.consumers.length > 0) collector.running = true } }
  Timer { id: restart; interval: 5000; onTriggered: if (hub.consumers.length > 0) collector.running = true }
}
