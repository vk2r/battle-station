pragma ComponentBehavior: Bound
import QtQuick
import Quickshell
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// Home page: GPU gauge, system rings, memory legend and one block per runtime.
Column {
  id: page
  required property var host
  spacing: Style.space(10)
  // Side padding of the runtimes section, the same as the gap above it.
  readonly property real inset: Style.space(10)

  // Staged entrance, fades only: `launch` runs 0 to 1 each time the panel opens and drives five
  // stages one after the other, never overlapping: 1 gauge outlines (rims, ticks, empty blocks),
  // 2 static titles, 3 dynamic values (numbers, details and the filled blocks at their real level),
  // 4 the Models / Apps / Free legend, 5 everything else. The panel header is not animated.
  // Motion off (the bar's animations switch, as in Mission) skips it: launch stays 1.
  property real launch: 1
  // Each stage is a 0.35 s in-out sine swell and the next one starts 0.08 s later, while the
  // previous one is still coming up: the order holds but the stages overlap. Total 0.67 s.
  readonly property real stageSpan: 0.35 / 0.67
  readonly property real stageStep: 0.08 / 0.67
  readonly property real outlineIn: stage(0)
  readonly property real titlesIn: stage(1)
  readonly property real valuesIn: stage(2)
  readonly property real legendIn: stage(3)
  readonly property real restIn: stage(4)
  // The levels fill up like a needle climbing: from the start of the values stage to the end
  // of the entrance, the filled blocks grow from empty to their real level (ease-out).
  readonly property real fillIn: {
    if (page.launch >= 1) return 1
    var t = clamp01((page.launch - 2 * page.stageStep) / (1 - 2 * page.stageStep))
    return 1 - Math.pow(1 - t, 3)
  }
  function clamp01(v) { return Math.max(0, Math.min(1, v)) }
  function stage(n) {
    if (page.launch >= 1) return 1
    var t = clamp01((page.launch - n * page.stageStep) / page.stageSpan)
    return 0.5 - 0.5 * Math.cos(Math.PI * t)
  }
  function relight() {
    launchAnim.stop()
    if (!page.host.motionOn) { page.launch = 1; return }
    page.launch = 0
    launchAnim.start()
  }
  Component.onCompleted: if (page.host.surfaceOpen) page.relight()
  Connections {
    target: page.host
    function onSurfaceOpenChanged() { if (page.host.surfaceOpen) page.relight() }
  }
  onOutlineInChanged: ring.requestPaint()
  onValuesInChanged: ring.requestPaint()
  onFillInChanged: ring.requestPaint()
  NumberAnimation {
    id: launchAnim
    target: page
    property: "launch"
    from: 0
    to: 1
    duration: Style.duration(670)
  }

  // Small sibling of the GPU gauge: one ring of square blocks, percent inside,
  // label and detail beside it. No dial marks, a single rim.
  component MiniGauge: Item {
    id: mini
    property string label: ""
    property string detail: ""
    property color tint: host.fg   // colour of the filled blocks; the stock one is the text colour
    property real fraction: 0
    readonly property real shown: Math.max(0, Math.min(1, fraction))
    width: parent ? parent.width : 180
    height: miniRing.height
    onShownChanged: miniRing.requestPaint()
    // The canvas bakes the fade into its colours, so it must repaint on every frame of it.
    Connections {
      target: page
      function onOutlineInChanged() { miniRing.requestPaint() }
      function onValuesInChanged() { miniRing.requestPaint() }
      function onFillInChanged() { miniRing.requestPaint() }
    }

    Canvas {
      id: miniRing
      width: Style.space(52)
      height: width
      readonly property int blocks: 20
      readonly property real thickness: Style.space(7)
      property color ink: host.fg
      onInkChanged: requestPaint()
      property color fill: mini.tint
      onFillChanged: requestPaint()

      onPaint: {
        var c = getContext("2d")
        c.reset()
        var cx = width / 2, cy = height / 2
        var outer = width / 2 - Style.space(2)
        var step = 2 * Math.PI / blocks
        var gap = step * 0.25
        var top = -Math.PI / 2
        c.lineCap = "butt"
        c.lineWidth = thickness
        // Empty blocks and rim are outline (stage 1); the filled blocks climb to the level (stage 3).
        var level = mini.shown * page.fillIn
        for (var i = 0; i < blocks; i++) {
          var mid = (i + 0.5) / blocks
          if (mid <= level) c.strokeStyle = Qt.rgba(fill.r, fill.g, fill.b, 0.85)
          else c.strokeStyle = Qt.rgba(ink.r, ink.g, ink.b, 0.08 * page.outlineIn)
          c.beginPath()
          c.arc(cx, cy, outer - Style.space(2) - thickness / 2, top + i * step + gap / 2, top + (i + 1) * step - gap / 2, false)
          c.stroke()
        }
        c.lineWidth = Style.space(1)
        c.strokeStyle = Qt.rgba(ink.r, ink.g, ink.b, 0.6 * page.outlineIn)
        c.beginPath(); c.arc(cx, cy, outer, 0, 2 * Math.PI); c.stroke()
      }

      Text {
        anchors.centerIn: parent
        textFormat: Text.PlainText
        text: Math.round(mini.shown * 100) + "%"
        opacity: page.valuesIn
        color: host.fg
        font.family: host.font
        font.pixelSize: Style.font.caption
        font.bold: true
      }
    }

    Column {
      anchors.left: miniRing.right
      anchors.leftMargin: Style.space(8)
      anchors.right: parent.right
      anchors.verticalCenter: miniRing.verticalCenter
      Text {
        width: parent.width
        opacity: page.titlesIn
        textFormat: Text.PlainText
        elide: Text.ElideRight
        text: mini.label.toUpperCase()
        color: host.fg
        font.family: host.font
        font.pixelSize: Style.font.caption
        font.bold: true
        font.letterSpacing: 1
      }
      Text {
        visible: mini.detail !== ""
        width: parent.width
        opacity: page.valuesIn
        textFormat: Text.PlainText
        elide: Text.ElideRight
        text: mini.detail
        color: host.dim
        font.family: host.font
        font.pixelSize: Style.font.caption
      }
    }
  }


  PanelSeparator { width: parent.width; foreground: host.fg }
  // Brutalist gauge: a heavy ring of square blocks that fills clockwise from
  // the top, split into LLM / desktop & apps / free like the legend below.
  // The bar icon shows only the LLM part, and the legend says so.
  // Load, CPU and RAM sit to its right as small rings, spread top to bottom.
  Item {
    id: gauge
    width: parent.width
    height: Style.space(176)
    readonly property real total: host.gpu.vram_total || 0
    property real llm: total ? Math.min(1, (host.stats.llm_vram || 0) / total) : 0
    property real other: total ? Math.min(1 - llm, (host.stats.other_vram || 0) / total) : 0
    Behavior on llm { NumberAnimation { duration: 500; easing.type: Easing.OutCubic } }
    Behavior on other { NumberAnimation { duration: 500; easing.type: Easing.OutCubic } }
    onLlmChanged: ring.requestPaint()
    onOtherChanged: ring.requestPaint()

    // Ring + minis form one block, centred when the panel is wider than it.
    Item {
      id: gaugeBlock
      anchors.horizontalCenter: parent.horizontalCenter
      anchors.top: parent.top
      anchors.bottom: parent.bottom
      width: Math.min(parent.width, parent.height + Style.space(16) + Style.space(200))
    }

    Canvas {
      id: ring
      anchors.left: gaugeBlock.left
      anchors.verticalCenter: parent.verticalCenter
      width: parent.height
      height: width
      readonly property int blocks: 40
      readonly property real thickness: Style.space(20)
      readonly property real tickLength: Style.space(8)
      property color accent: Commons.Color.accent
      property color ink: host.fg
      onAccentChanged: requestPaint()
      onInkChanged: requestPaint()

      function inkAt(alpha) { return Qt.rgba(ring.ink.r, ring.ink.g, ring.ink.b, alpha) }

      onPaint: {
        var c = getContext("2d")
        c.reset()
        var cx = width / 2, cy = height / 2
        var outer = width / 2 - tickLength - Style.space(4)
        var radius = outer - thickness / 2
        var step = 2 * Math.PI / blocks
        var gap = step * 0.22
        var top = -Math.PI / 2
        // Blocks above the level are outline (stage 1); the filled ones climb to it (stage 3).
        var real = Math.min(1, gauge.llm + gauge.other) * page.fillIn

        // The blocks: square-cut slabs, no rounding, no gradients.
        c.lineCap = "butt"
        c.lineWidth = thickness
        for (var i = 0; i < blocks; i++) {
          var middle = (i + 0.5) / blocks
          var isLlm = middle <= gauge.llm && middle <= real
          var isReal = middle <= real
          c.strokeStyle = isLlm ? ring.accent : isReal ? inkAt(0.55) : inkAt(0.08)
          c.globalAlpha = isReal ? 1 : page.outlineIn
          c.beginPath()
          c.arc(cx, cy, radius, top + i * step + gap / 2, top + (i + 1) * step - gap / 2, false)
          c.stroke()
        }
        c.globalAlpha = page.outlineIn

        // Hard rims hugging the slabs, like a cast concrete collar.
        c.lineWidth = Style.space(2)
        c.strokeStyle = inkAt(0.85)
        c.beginPath(); c.arc(cx, cy, outer + Style.space(2), 0, 2 * Math.PI); c.stroke()
        c.lineWidth = 1
        c.strokeStyle = inkAt(0.35)
        c.beginPath(); c.arc(cx, cy, outer - thickness - Style.space(3), 0, 2 * Math.PI); c.stroke()

        // Quarter marks of an old dial: heavy at 0 / 50 %, light at 25 / 75 %.
        for (var q = 0; q < 4; q++) {
          var angle = top + q * Math.PI / 2
          c.lineWidth = q % 2 === 0 ? Style.space(4) : Style.space(2)
          c.strokeStyle = inkAt(q % 2 === 0 ? 0.9 : 0.5)
          c.beginPath()
          c.moveTo(cx + Math.cos(angle) * (outer + Style.space(3)), cy + Math.sin(angle) * (outer + Style.space(3)))
          c.lineTo(cx + Math.cos(angle) * (outer + Style.space(3) + tickLength), cy + Math.sin(angle) * (outer + Style.space(3) + tickLength))
          c.stroke()
        }
        c.globalAlpha = 1
      }
    }

    Column {
      anchors.centerIn: ring
      spacing: 0
      Text {
        anchors.horizontalCenter: parent.horizontalCenter
        opacity: page.titlesIn
        textFormat: Text.PlainText
        text: "GPU"
        color: host.dim
        font.family: host.font
        font.pixelSize: Style.font.caption
        font.bold: true
        font.letterSpacing: 2
      }
      Text {
        anchors.horizontalCenter: parent.horizontalCenter
        opacity: page.valuesIn
        textFormat: Text.PlainText
        text: host.gib(host.gpu.vram_used)
        color: host.fg
        font.family: host.font
        font.pixelSize: Style.font.display
        font.bold: true
      }
      Text {
        anchors.horizontalCenter: parent.horizontalCenter
        opacity: page.valuesIn
        textFormat: Text.PlainText
        text: "/ " + host.gib(host.gpu.vram_total) + " GIB"
        color: host.dim
        font.family: host.font
        font.pixelSize: Style.font.caption
        font.bold: true
      }
      Text {
        anchors.horizontalCenter: parent.horizontalCenter
        opacity: page.titlesIn
        textFormat: Text.PlainText
        text: host.t("ringInUse").toUpperCase()
        color: host.dim
        font.family: host.font
        font.pixelSize: Style.font.caption
        font.letterSpacing: 2
      }
    }

    // justify-content: space-between, vertically: first at the top of the
    // big ring, last at its bottom, the middle one centred.
    Item {
      anchors.left: ring.right
      anchors.leftMargin: Style.space(16)
      anchors.right: gaugeBlock.right
      anchors.top: parent.top
      anchors.bottom: parent.bottom
      MiniGauge {
        anchors.top: parent.top
        label: host.t("load")
        // The engine sends the followed card's brand colour; stock when it has none.
        tint: host.gpu.color || host.fg
        // A hybrid laptop's dGPU in runtime suspend: the engine leaves it closed.
        detail: host.gpu.asleep ? host.t("gpuAsleep")
          : [host.gpu.temp ? Math.round(host.gpu.temp) + " °C" : "", host.gpu.power ? Math.round(host.gpu.power) + " W" : ""]
          .filter(function(part) { return part !== "" }).join(" · ")
        fraction: (host.gpu.busy || 0) / 100
      }
      MiniGauge {
        anchors.verticalCenter: parent.verticalCenter
        label: "CPU"
        // Busy share expressed as cores: 25 % of 16 cores is 4.0 / 16.
        detail: host.system.cores
          ? host.t("coresUsed", [((host.system.cpu || 0) / 100 * host.system.cores).toFixed(1), host.system.cores])
          : ""
        fraction: (host.system.cpu || 0) / 100
      }
      MiniGauge {
        anchors.bottom: parent.bottom
        label: "RAM"
        detail: host.gib(host.system.mem_used) + " / " + host.gib(host.system.mem_total) + " GiB"
        fraction: host.system.mem_total ? host.system.mem_used / host.system.mem_total : 0
      }
    }
  }

  // Level bar of square-cut blocks with gaps, like the GPU ring: a block is
  // lit once the fill reaches it (any usage lights the first), in the same
  // green-to-red level colour.
  component SegmentBar: Item {
    id: seg
    property real fraction: 0
    readonly property int blocks: 30
    readonly property real gap: Style.space(2)
    readonly property real step: (width + gap) / blocks
    property real shown: Math.max(0, Math.min(1, fraction))
    Behavior on shown { NumberAnimation { duration: 400; easing.type: Easing.OutCubic } }
    height: Style.space(8)

    Repeater {
      model: seg.blocks
      delegate: Rectangle {
        required property int index
        x: index * seg.step
        width: seg.step - seg.gap
        height: seg.height
        color: index < Math.ceil(seg.shown * seg.blocks - 0.001)
          ? host.levelColor(seg.fraction) : Qt.rgba(host.fg.r, host.fg.g, host.fg.b, 0.12)
      }
    }
  }

  component LegendRow: Item {
    id: legend
    property color swatch: "transparent"
    property bool outlined: false
    property string name: ""
    property string amount: ""
    property string note: ""
    property real fraction: -1    // >= 0 draws a fill bar in the level colour
    width: parent ? parent.width : 300
    height: Math.max(legendName.height, legendNote.visible ? legendName.height + legendNote.height : 0)
      + (fraction >= 0 ? Style.space(8) : 0)
    Rectangle {
      id: swatchBox
      y: (legendName.height - height) / 2
      width: Style.space(10); height: width; radius: 0
      color: legend.outlined ? "transparent" : legend.swatch
      border.width: legend.outlined ? 1 : 0
      border.color: host.dim
    }
    Text {
      textFormat: Text.PlainText
      id: legendName
      anchors.left: swatchBox.right
      anchors.leftMargin: Style.space(8)
      text: legend.name
      color: host.fg
      font.family: host.font
      font.pixelSize: Style.font.caption
    }
    Text {
      textFormat: Text.PlainText
      anchors.right: parent.right
      text: legend.amount
      color: host.fg
      font.family: host.font
      font.pixelSize: Style.font.caption
    }
    Text {
      textFormat: Text.PlainText
      id: legendNote
      visible: legend.note !== ""
      anchors.top: legendName.bottom
      anchors.left: legendName.left
      anchors.right: parent.right
      elide: Text.ElideRight
      text: legend.note
      color: host.dim
      font.family: host.font
      font.pixelSize: Style.font.caption
    }
    Rectangle {
      visible: legend.fraction >= 0
      anchors.bottom: parent.bottom
      anchors.left: legendName.left
      anchors.right: parent.right
      height: Style.space(4)
      radius: height / 2
      color: Qt.rgba(host.fg.r, host.fg.g, host.fg.b, 0.12)
      Rectangle {
        width: parent.width * Math.max(0, Math.min(1, legend.fraction))
        height: parent.height
        radius: parent.radius
        color: host.levelColor(legend.fraction)
        Behavior on width { NumberAnimation { duration: 400; easing.type: Easing.OutCubic } }
        Behavior on color { ColorAnimation { duration: 400 } }
      }
    }
  }

  // Extra air between the gauges and the VRAM line.
  Item { width: 1; height: Style.space(8) }

  // The VRAM split in one line, one entry per share of the ring: colour,
  // name and GiB, spread like justify-content: space-between.
  Item {
    id: vramRow
    opacity: page.legendIn
    width: parent.width
    height: vramEntries.height
    // Zero shows as "0 MiB", not "0.0": JetBrains Mono's dotted zeros read as "8.8" at caption size.
    function amount(bytes) { return (bytes || 0) > 0 ? host.gib(bytes) + " GiB" : "0 MiB" }
    readonly property var entries: (host.hasRuntimes ? [
      { title: host.t("colModels"), swatch: Commons.Color.accent, outlined: false, amount: amount(host.stats.llm_vram) }
    ] : []).concat([
      { title: host.t("colApps"), swatch: Qt.rgba(host.fg.r, host.fg.g, host.fg.b, 0.5), outlined: false,
        amount: amount(host.stats.other_vram) },
      { title: host.t("free"), swatch: "transparent", outlined: true,
        amount: amount(Math.max(0, (host.gpu.vram_total || 0) - (host.gpu.vram_used || 0))) }
    ])

    Row {
      id: vramEntries
      // space-around: equal air per entry, edges get half the inner gap.
      readonly property real widthOfEntries: {
        var total = 0
        for (var i = 0; i < children.length; i++) if (children[i].visible) total += children[i].implicitWidth
        return total
      }
      readonly property real freeSpace: Math.max(0, vramRow.width - widthOfEntries)
      spacing: Math.max(Style.space(8), freeSpace / vramRow.entries.length)
      x: spacing / 2
      Repeater {
        model: vramRow.entries
        delegate: Row {
          id: entry
          required property var modelData
          spacing: Style.space(6)
          Rectangle {
            anchors.verticalCenter: parent.verticalCenter
            width: Style.space(10); height: width
            color: entry.modelData.outlined ? "transparent" : entry.modelData.swatch
            border.width: entry.modelData.outlined ? 1 : 0
            border.color: host.dim
          }
          Text {
            anchors.verticalCenter: parent.verticalCenter
            textFormat: Text.PlainText
            text: entry.modelData.title
            color: host.fg
            font.family: host.font
            font.pixelSize: Style.font.caption
            font.bold: true
          }
          Text {
            anchors.verticalCenter: parent.verticalCenter
            textFormat: Text.PlainText
            text: entry.modelData.amount
            color: host.dim
            font.family: host.font
            font.pixelSize: Style.font.caption
          }
        }
      }
    }
  }

  Text {
    textFormat: Text.PlainText
    opacity: page.restIn
    visible: (host.stats.llm_spilled || 0) > 268435456
    width: parent.width
    wrapMode: Text.WordWrap
    text: host.t("spilled", [host.gib(host.stats.llm_spilled)])
    color: Commons.Color.urgent
    font.family: host.font
    font.pixelSize: Style.font.caption
  }
  // Air between the VRAM split and the runtimes; with no runtime installed
  // the whole section disappears (except when Refresh is shown).
  Item { width: 1; height: Style.space(3); visible: host.hasRuntimes || host.cached }
  // Title left, Refresh right (BatteryProxy on only).
  Item {
    x: page.inset
    opacity: page.restIn
    width: parent.width - 2 * page.inset
    height: Math.max(runtimesHeader.implicitHeight, refreshButton.visible ? refreshButton.height : 0)
    visible: host.hasRuntimes || host.cached

    PanelSectionHeader {
      id: runtimesHeader
      anchors.verticalCenter: parent.verticalCenter
      width: parent.width - (refreshButton.visible ? refreshButton.width + Style.space(8) : 0)
      text: host.t("runtimes").toUpperCase(); foreground: host.fg; fontFamily: host.font
    }
    Button {
      id: refreshButton
      anchors.right: parent.right
      anchors.verticalCenter: parent.verticalCenter
      visible: host.cached
      text: host.t("refresh")
      // Always drawn as the kit draws a button under the cursor: border and fill.
      borderSpec: Border.controlSpec("hover-cursor", host.fg, Commons.Color.accent)
      background: Style.hoverFillFor(host.fg, Commons.Color.accent)
      foreground: host.fg
      fontFamily: host.font
      fontSize: Style.font.caption
      horizontalPadding: Style.space(6)
      verticalPadding: Style.space(2)
      enabled: !host.refreshing
      opacity: host.refreshing ? 0.5 : 1
      tooltipText: host.t("refreshTip")
      onClicked: host.refreshRuntimes()
    }
  }

  Repeater {
    model: host.hasRuntimes ? host.foundRuntimes : []
    // Every runtime sits in its own card, running or not.
    delegate: Rectangle {
      id: card
      required property var modelData
      readonly property real pad: Style.space(8)
      x: page.inset
      opacity: page.restIn
      width: page.width - 2 * page.inset
      height: block.implicitHeight + 2 * pad
      color: Qt.rgba(host.fg.r, host.fg.g, host.fg.b, 0.04)
      border.width: 1
      border.color: Qt.rgba(host.fg.r, host.fg.g, host.fg.b, 0.2)

      Column {
        id: block
        property var modelData: card.modelData
        x: card.pad
        y: card.pad
        width: card.width - 2 * card.pad
        spacing: Style.space(6)
        readonly property bool loaded: modelData.models.some(function(model) { return model.state !== "sleeping" })

        Item {
          width: parent.width
          height: Math.max(runtimeName.height, readyBox.height)
          Text {
            textFormat: Text.PlainText
            id: runtimeName
            text: block.modelData.name
            color: host.fg
            font.family: host.font
            font.pixelSize: Style.font.body
            font.bold: block.loaded
          }
          // A box with the runtime's state. Running, it says where the panel reaches it:
          // green through BatteryProxy, yellow straight on its official port. Asleep
          // (BatteryProxy wakes it on the next call) is green too; stopped is grey.
          Button {
            id: readyBox
            readonly property bool asleep: !block.modelData.running && !!block.modelData.asleep
            readonly property bool stopped: !block.modelData.running && !asleep
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            // While Refresh reads the runtimes again (its button disabled): yellow, "Updating".
            readonly property bool refreshing: host.refreshing
            readonly property color tint: refreshing ? host.warnColor
              : stopped ? host.dim : block.modelData.proxied || asleep ? host.okColor : host.warnColor
            text: refreshing ? host.t("proxyRefreshing")
              : !block.modelData.running || block.loaded ? host.runtimeState(block.modelData) : host.t("ready")
            // BatteryProxy on: the same lightning bolt as its card title in Settings; off: no icon.
            iconText: host.batteryProxy ? "󱐋" : ""  // lightning-bolt
            borderSpec: Border.controlSpec("hover-cursor", tint, tint)
            background: Qt.rgba(tint.r, tint.g, tint.b, 0.12)
            foreground: tint
            fontFamily: host.font
            fontSize: Style.font.caption
            iconSize: Style.font.caption
            horizontalPadding: Style.space(6)
            verticalPadding: Style.space(2)
            // A click copies the port the panel reaches it on (BatteryProxy's or the official one).
            // Green with the bolt (through BatteryProxy) names it; otherwise just the port.
            tooltipText: host.batteryProxy && (block.modelData.proxied || asleep)
              ? host.t("bpOnPort", [block.modelData.port])
              : String(block.modelData.port)
            onClicked: {
              if (!block.modelData.port) return
              Quickshell.execDetached(["wl-copy", String(block.modelData.port)])
            }
          }
        }

        // Loaded models, with more air between them than inside each one.
        Column {
          width: block.width
          spacing: Style.space(14)
          visible: block.modelData.models.length > 0
          Repeater {
            model: block.modelData.models
            delegate: Column {
              id: modelBlock
              required property var modelData
              readonly property bool hasUsage: modelData.context_used !== undefined && modelData.context_used !== null && modelData.context > 0
              width: block.width
              spacing: Style.space(6)
              Text {
                textFormat: Text.PlainText
                width: parent.width
                elide: Text.ElideMiddle
                text: modelBlock.modelData.name
                  + (modelBlock.modelData.context && !modelBlock.hasUsage ? "  ·  " + host.ctx(modelBlock.modelData.context) : "")
                  + (modelBlock.modelData.state && modelBlock.modelData.state !== "loaded" ? "  ·  " + host.stateName(modelBlock.modelData.state) : "")
                color: host.fg
                font.family: host.font
                font.pixelSize: Style.font.caption
              }
              // Tokens in the context window, and the VRAM llama.cpp reserved for it (KV cache).
              Item {
                visible: modelBlock.hasUsage
                width: parent.width
                height: visible ? Math.max(contextLabel.height, contextValue.height) + Style.space(16) + Style.space(4) : 0
                readonly property real fraction: modelBlock.hasUsage ? modelBlock.modelData.context_used / modelBlock.modelData.context : 0
                Text {
                  textFormat: Text.PlainText
                  id: contextLabel
                  text: host.t("context")
                    + (modelBlock.modelData.context_memory
                      ? " · " + host.mib(modelBlock.modelData.context_memory * parent.fraction)
                        + " / " + host.mib(modelBlock.modelData.context_memory)
                      : "")
                  color: host.dim
                  font.family: host.font
                  font.pixelSize: Style.font.caption
                }
                Text {
                  textFormat: Text.PlainText
                  id: contextValue
                  anchors.right: parent.right
                  text: host.t("tokensPct", [host.tokens(modelBlock.modelData.context_used), host.tokens(modelBlock.modelData.context), Math.round(parent.fraction * 100)])
                  color: parent.fraction >= 0.9 ? host.levelColor(parent.fraction) : host.fg
                  font.family: host.font
                  font.pixelSize: Style.font.caption
                }
                SegmentBar {
                  anchors.bottom: parent.bottom
                  // Air between this bar and the Output one below it.
                  anchors.bottomMargin: Style.space(4)
                  width: parent.width
                  fraction: parent.fraction
                }
              }

              // Tokens generated for the reply in progress (or the last one)
              // and the most it may produce (n_predict), from llama.cpp's slots.
              Item {
                // Without a limit (vLLM does not know it until the reply ends) only while generating,
                // or with the last reply's tokens and speed (Seppia reports a reply once it ends).
                visible: (modelBlock.modelData.output_limit || 0) > 0 || (modelBlock.modelData.output_used !== undefined && (modelBlock.modelData.generating === true || speed >= 1))
                width: parent.width
                height: visible ? Math.max(outputLabel.height, outputValue.height) + Style.space(16) : 0
                readonly property bool limited: (modelBlock.modelData.output_limit || 0) > 0
                readonly property real fraction: modelBlock.modelData.output_limit ? (modelBlock.modelData.output_used || 0) / modelBlock.modelData.output_limit : 0
                // Tokens per second: live while generating, else the last reply's.
                readonly property real speed: modelBlock.modelData.speed ? Number(modelBlock.modelData.generating ? modelBlock.modelData.speed.now : modelBlock.modelData.speed.last) || 0 : 0
                Text {
                  textFormat: Text.PlainText
                  id: outputLabel
                  text: host.t("output")
                  color: host.dim
                  font.family: host.font
                  font.pixelSize: Style.font.caption
                }
                Text {
                  textFormat: Text.PlainText
                  id: outputValue
                  anchors.right: parent.right
                  text: (parent.limited
                    ? host.t(modelBlock.modelData.generating ? "outGenerating" : "outLastReply",
                        [host.tokens(modelBlock.modelData.output_used), host.tokens(modelBlock.modelData.output_limit), Math.round(parent.fraction * 100)])
                    : host.t(modelBlock.modelData.generating ? "outGeneratingOpen" : "outLastReplyOpen", [host.tokens(modelBlock.modelData.output_used)]))
                    + (Math.round(parent.speed) >= 1 ? " · " + host.t("tokSpeed", [Math.round(parent.speed)]) : "")
                  color: parent.fraction >= 0.9 ? host.levelColor(parent.fraction) : host.fg
                  font.family: host.font
                  font.pixelSize: Style.font.caption
                }
                SegmentBar {
                  visible: parent.limited
                  anchors.bottom: parent.bottom
                  width: parent.width
                  fraction: parent.fraction
                }
              }
            }
          }
        }

        // Rule above the usage line, like the one over the footer.
        PanelSeparator { width: block.width; foreground: host.fg }
        // Usage on the left (every card; a stopped runtime reads 0), and on
        // the right a Detach that unloads only this runtime's models, shown
        // only with more than one card (with one, the footer Detach does it).
        Item {
          width: block.width
          height: Math.max(usageLine.implicitHeight, cardDetach.visible ? cardDetach.height : 0)
        Text {
          id: usageLine
          textFormat: Text.PlainText
          anchors.verticalCenter: parent.verticalCenter
          width: parent.width - (cardDetach.visible ? cardDetach.width + Style.space(8) : 0)
          wrapMode: Text.WordWrap
          // The runtime's own usage, with or without BatteryProxy.
          readonly property var usage: block.modelData
          text: [
            (usage.vram || 0) > 0
              ? host.t("rtVram", [host.mib(usage.vram)])
                + ((usage.spilled || 0) > 268435456 ? " " + host.t("rtInRam", [host.gib(usage.spilled)]) : "")
              : "",
            "CPU " + host.pct(usage.cpu),
            host.t("rtRam", [host.mib(usage.memory)])
          ].filter(function(part) { return part !== "" }).join(" · ")
          color: host.dim
          font.family: host.font
          font.pixelSize: Style.font.caption
        }
        Button {
          id: cardDetach
          visible: host.foundRuntimes.length > 1
          anchors.right: parent.right
          anchors.verticalCenter: parent.verticalCenter
          text: host.t("detach")
          // Drawn like Refresh: border and fill always on.
          borderSpec: Border.controlSpec("hover-cursor", host.fg, Commons.Color.accent)
          background: Style.hoverFillFor(host.fg, Commons.Color.accent)
          foreground: host.fg
          fontFamily: host.font
          fontSize: Style.font.caption
          horizontalPadding: Style.space(6)
          verticalPadding: Style.space(2)
          enabled: block.modelData.running && block.modelData.models.length > 0
          opacity: enabled ? 1 : 0.5
          tooltipText: host.t("freeEngineTip", [block.modelData.name])
          onClicked: Quickshell.execDetached(["bash", host.hostWidget.scriptDir + "/free-gpu.sh", block.modelData.id])
        }
        }
      }
    }
  }
}
