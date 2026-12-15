pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Shapes
import Quickshell
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "I18n.js" as I18n
import "panel"
import "components"

// Detail popup: GPU memory split into "held by LLM runtimes" and "everything
// else", GPU load/temperature/power, system CPU/RAM, then one block per runtime
// with its loaded model(s), context, VRAM, CPU, RAM and connected clients.
Panel {
  id: root
  moduleName: "io.github.vk2r.battle-station"
  manageIpc: false

  property var anchorItem: null
  property var hostWidget: null
  readonly property var barIdentity: hostWidget || root
  property var stats: ({})  // pushed by BarWidget on every snapshot
  readonly property var gpu: stats.gpu || ({})
  readonly property var system: stats.system || ({})
  readonly property var runtimes: stats.runtimes || []
  // Every GPU the engine sees, for the settings selector.
  readonly property var gpus: stats.gpus || []
  // Runtimes this machine has: installed, or running even if the install check missed it.
  readonly property var foundRuntimes: runtimes.filter(function(runtime) { return runtime.running || runtime.installed !== false })
  readonly property bool hasRuntimes: foundRuntimes.length > 0
  // BatteryProxy on: the runtimes list is saved, and Refresh checks it again.
  readonly property bool cached: stats.cached === true
  readonly property var validated: stats.validated
  property bool refreshing: false
  function refreshRuntimes() {
    refreshing = true
    refreshGuard.restart()
    EngineHub.refresh()
  }
  // The new check shows up as a new validation time; the timer covers one in the same second.
  onValidatedChanged: refreshing = false
  Timer { id: refreshGuard; interval: 150000; onTriggered: root.refreshing = false }
  readonly property color fg: Commons.Color.popups.text
  readonly property color dim: Qt.darker(fg, 1.45)
  readonly property string font: root.bar ? root.bar.fontFamily : Style.font.family

  function gib(bytes) { return (Number(bytes || 0) / 1073741824).toFixed(1) }
  function pct(value) { return value === null || value === undefined ? "—" : Math.round(value) + "%" }
  // A million tokens and up (Seppia's 1M context): "1.05M", without trailing zeros.
  function millions(value) { return Number((value / 1000000).toFixed(2)) + "M" }
  function ctx(value) {
    if (!value) return ""
    if (value >= 1000000) return t("ctx", [millions(value)])
    return t("ctx", [value >= 1024 ? Math.round(value / 1024) + "k" : value])
  }
  // Same green / yellow / orange / red levels as the bar chip.
  function levelColor(fraction) {
    return root.hostWidget && root.hostWidget.levelColor ? root.hostWidget.levelColor(fraction) : Commons.Color.accent
  }
  function tokens(value) {
    value = Number(value || 0)
    if (value >= 1000000) return millions(value)
    return value >= 1000 ? (value / 1000).toFixed(value >= 10000 ? 0 : 1) + "k" : String(value)
  }
  function mib(bytes) {
    bytes = Number(bytes || 0)
    return bytes >= 1073741824 ? root.gib(bytes) + " GiB" : Math.round(bytes / 1048576) + " MiB"
  }
  function runtimeState(runtime) {
    // Asleep: BatteryProxy starts it on the next model call.
    if (!runtime.running) return t(runtime.asleep ? "proxyAsleep" : "stopped")
    var resident = runtime.models.filter(function(model) { return model.state !== "sleeping" }).length
    if (resident) return tn("modelsLoaded", resident)
    return t("runningNoModel")
  }
  function stateName(state) {
    var key = { sleeping: "stateSleeping", loading: "stateLoading", unloaded: "stateUnloaded" }[state]
    return key ? t(key) : state
  }

  // Settings page (gear in the header). Back with the button, Backspace or Esc.
  property bool settingsOpen: false
  // The GPU picked in the settings, or the engine's default (the one with the
  // most memory) when nothing is stored or the stored card is gone.
  readonly property string gpuChoice: {
    var setting = hostWidget ? hostWidget.gpuSetting : "auto"
    if (setting !== "auto") {
      for (var i = 0; i < gpus.length; i++) {
        if (gpus[i].id === setting) return setting
      }
    }
    return gpus.length ? gpus[0].id : "auto"
  }
  readonly property string lang: hostWidget ? hostWidget.lang : "en"
  readonly property string languageSetting: hostWidget ? hostWidget.languageSetting : "auto"
  readonly property string systemLang: hostWidget ? hostWidget.systemLang : "en"
  function t(key, args) { return I18n.tr(lang, key, args) }
  function tn(key, n, args) { return I18n.trn(lang, key, n, args) }

  // Which meters the bar shows, as picked in this page's Plugin section; the
  // host widget owns the setting, the page only mirrors and writes it.
  readonly property bool showCpu: root.hostWidget ? root.hostWidget.showCpu : true
  readonly property bool showRam: root.hostWidget ? root.hostWidget.showRam : true
  readonly property bool showLoad: root.hostWidget ? root.hostWidget.showLoad : true
  readonly property bool showModels: root.hostWidget ? root.hostWidget.showModels : true
  function setBarVisible(key, on) { if (root.hostWidget) root.hostWidget.setBarVisible(key, on) }
  readonly property bool batteryProxy: root.hostWidget ? root.hostWidget.batteryProxy : false
  function setBatteryProxy(on) { if (root.hostWidget) root.hostWidget.setBatteryProxy(on) }
  readonly property int batteryProxyIdle: root.hostWidget ? root.hostWidget.batteryProxyIdle : 90
  function setBatteryProxyIdle(seconds) { if (root.hostWidget) root.hostWidget.setBatteryProxyIdle(seconds) }
  // Colours for the runtime cards' Ready box: a fixed green, since some themes set their
  // green to a yellow, and the theme's yellow level.
  readonly property color okColor: "#9cba64"
  readonly property color warnColor: root.hostWidget ? root.hostWidget.levelPalette.yellow : Commons.Color.accent


  readonly property bool motionOn: root.hostWidget && root.hostWidget.bar
    ? root.hostWidget.bar.foregroundAnimationEnabled !== false : true
  readonly property real maxCardHeight: Style.space(900)

  // Floating mode: the panel as a card that stays on screen (FloatingPanel).
  // The state is shared by every bar's panel and saved in EngineHub.
  function save(key, value, fallback) { EngineHub.save(key, value, fallback) }
  readonly property bool floating: EngineHub.floating
  readonly property real floatX: EngineHub.floatX
  readonly property real floatY: EngineHub.floatY
  readonly property real floatW: EngineHub.floatW
  readonly property string homeScreenName: panel.screen ? panel.screen.name : ""
  // One output draws the card: the saved one while it exists, else the first.
  readonly property bool ownsFloat: {
    var names = []
    for (var i = 0; i < Quickshell.screens.length; ++i) names.push(Quickshell.screens[i].name)
    var want = EngineHub.floatScreen
    if (want !== "" && names.indexOf(want) >= 0) return root.homeScreenName === want
    return names.length > 0 && root.homeScreenName === names[0]
  }
  readonly property bool floatActive: root.floating && !EngineHub.floatHidden && root.ownsFloat
  readonly property bool surfaceOpen: root.floating ? root.floatActive : root.opened

  function open() {
    if (root.floating) EngineHub.floatHidden = false
    else root.controller.show()
  }
  function close() {
    if (root.floating) {
      EngineHub.floatHidden = true
      return
    }
    root.controller.hide()
    root.settingsOpen = false
  }
  function toggle() {
    if (root.surfaceOpen || (root.floating && !EngineHub.floatHidden)) root.close()
    else root.open()
  }

  function popOut() {
    var card = panel.cardOrigin
    if (EngineHub.floatX < 0 || EngineHub.floatY < 0) {
      EngineHub.save("floatX", card.x, -1)
      EngineHub.save("floatY", card.y, -1)
    }
    EngineHub.save("floatScreen", root.homeScreenName, "")
    root.controller.hide()
    EngineHub.floatHidden = false
    EngineHub.save("floating", true, false)
  }
  function dock() {
    EngineHub.save("floating", false, false)
    EngineHub.floatHidden = false
  }
  function floatDragStart(x, y) { floatCard.dragStart(x, y) }
  function floatDragMove(x, y) { floatCard.dragMove(x, y) }
  function floatDragEnd() { floatCard.dragEnd() }

  // The page, shared by the docked popup and the floating card.
  Component {
    id: panelBody

    PanelKeyCatcher {
      id: keyCatcher
      // Height the card needs: the taller of the two pages with its own
      // header and footer, so switching pages never resizes the card and
      // Settings never scrolls inside a card sized for a short Home.
      readonly property real homeWanted: homeHero.implicitHeight + pageGap + homePage.implicitHeight + pageGap + homeFooter.implicitHeight
      readonly property real settingsWanted: settingsPage.implicitHeight + (versionFooter.text !== "" ? pageGap + versionFooter.implicitHeight : 0)
      readonly property real wanted: Math.max(homeWanted, settingsWanted)
      readonly property real pageGap: Style.space(10)
      anchors.fill: parent
      onCloseRequested: { if (root.settingsOpen) root.settingsOpen = false; else if (!root.floating) root.close() }
      onTextKey: function(text) { if (text === "\b" && root.settingsOpen) root.settingsOpen = false }
      onTabRequested: function(direction) { root.switchPanel(direction) }

      // Plugin version, read from the bundled manifest.json for the
      // Settings footer.
      FileView {
        id: manifestFile
        path: Qt.resolvedUrl("manifest.json").toString().replace(/^file:\/\//, "")
        printErrors: false
        onLoaded: {
          try { versionFooter.text = JSON.parse(manifestFile.text()).version || "" } catch (e) { versionFooter.text = "" }
        }
      }

      // Settings footer: the version, pinned under the scrolling area so it
      // stays on the panel's bottom edge however long the page grows.
      Text {
        id: versionFooter
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        visible: root.settingsOpen && text !== ""
        horizontalAlignment: Text.AlignHCenter
        textFormat: Text.PlainText
        color: root.dim
        font.family: root.font
        font.pixelSize: Style.font.caption
      }

      // Header, fixed on top; the body below scrolls when the card is short.
      PanelHero {
        id: homeHero
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: parent.top
        visible: !root.settingsOpen
        foreground: root.fg
        fontFamily: root.font
        title: "BattleStation"
        // The empty parts of the header drag the floating card.
        FloatDrag {
          parent: homeHero
          anchors.fill: parent
          z: -1
          host: root
        }
        trailingControl: Component {
          // Pop-out beside the gear, both with kit-default sizing; the
          // hero centers the pair against the title and pill.
          Row {
            Button {
              id: popOutButton
              // Same box as the gear: the two glyphs differ in width, so each would size its own.
              implicitWidth: gearButton.implicitWidth
              implicitHeight: gearButton.implicitHeight
              iconText: root.floating ? "\udb81\udc04" : "\udb81\udc03"
              bordered: false
              foreground: root.fg
              fontFamily: root.font
              tooltipText: root.floating ? root.t("dockTip") : root.t("popOut")
              onClicked: root.floating ? root.dock() : root.popOut()
            }
            Button {
              id: gearButton
              iconText: "\udb81\udc93"
              bordered: false
              foreground: root.fg
              fontFamily: root.font
              tooltipText: root.t("settings")
              onClicked: root.settingsOpen = true
            }
          }
        }
        iconComponent: Component {
          // llama-suite's header reticle (assets/icons/reticle.svg), drawn
          // as shapes on its 24-unit grid so it takes the theme accent.
          Item {
            implicitWidth: Style.font.display
            implicitHeight: Style.font.display

            Shape {
              width: 24
              height: 24
              scale: parent.width / 24
              transformOrigin: Item.TopLeft
              preferredRendererType: Shape.CurveRenderer

              ShapePath {
                strokeColor: Commons.Color.accent
                strokeWidth: 2
                fillColor: "transparent"
                capStyle: ShapePath.SquareCap
                joinStyle: ShapePath.MiterJoin
                PathSvg { path: "M2 7 V2 H7 M17 2 H22 V7 M22 17 V22 H17 M7 22 H2 V17" }
              }
              ShapePath {
                strokeColor: Commons.Color.accent
                strokeWidth: 1.75
                fillColor: "transparent"
                capStyle: ShapePath.SquareCap
                PathSvg { path: "M16.17 7.68 A6 6 0 0 1 16.17 16.32 M13.65 17.77 A6 6 0 0 1 6.18 13.45 M6.18 10.55 A6 6 0 0 1 13.65 6.23" }
              }
              ShapePath {
                strokeColor: "transparent"
                fillColor: Commons.Color.accent
                PathSvg { path: "M11 11 H13 V13 H11 Z" }
              }
            }
          }
        }
      }

      // Home footer: separator and Detach / Trace, pinned to the panel's bottom
      // edge (as in Mission) however tall the floating card is.
      Column {
        id: homeFooter
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.bottom: parent.bottom
        visible: !root.settingsOpen
        spacing: Style.space(10)

        PanelSeparator { width: parent.width; foreground: root.fg }

        Item {
          width: parent.width
          height: detachButton.height

          Button {
            id: detachButton
            visible: root.hasRuntimes
            text: root.t("detach")
            iconText: "󰇪"
            bordered: true
            foreground: root.fg
            fontFamily: root.font
            enabled: root.stats.active === true
            tooltipText: root.t("freeGpuTip")
            onClicked: Quickshell.execDetached(["bash", root.hostWidget.scriptDir + "/free-gpu.sh"])
          }
          Button {
            id: traceButton
            anchors.right: parent.right
            text: root.t("trace")
            iconText: "󰐰"
            bordered: true
            foreground: root.fg
            fontFamily: root.font
            onClicked: { root.close(); if (root.bar) root.bar.run("omarchy-launch-or-focus-tui btop") }
          }
        }
      }

      Flickable {
        id: scroller
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.top: homeHero.visible ? homeHero.bottom : parent.top
        anchors.topMargin: homeHero.visible ? keyCatcher.pageGap : 0
        anchors.bottom: versionFooter.visible ? versionFooter.top : (homeFooter.visible ? homeFooter.top : parent.bottom)
        anchors.bottomMargin: versionFooter.visible || homeFooter.visible ? keyCatcher.pageGap : 0
        contentWidth: width
        contentHeight: root.settingsOpen ? settingsPage.implicitHeight : homePage.implicitHeight
        clip: true
        boundsBehavior: Flickable.StopAtBounds
        interactive: contentHeight > height

        // Each page opens at its top: a Home scrolled down would otherwise
        // leave Settings starting part-way, its back button cut off.
        Connections {
          target: root
          function onSettingsOpenChanged() { scroller.contentY = 0 }
        }

        // Both pages stay stacked and laid out, the hidden one faded out
        // and disabled: a Column stops laying out an invisible child, which
        // would leave the card measuring a stale height for either page.
        Item {
          width: scroller.width
          height: scroller.contentHeight

          // ---------------------------------------------------------------- settings
          Settings {
            id: settingsPage
            host: root
            opacity: root.settingsOpen ? 1 : 0
            enabled: root.settingsOpen
            width: parent.width
          }

          // ---------------------------------------------------------------- main view
          Home {
            id: homePage
            host: root
            opacity: root.settingsOpen ? 0 : 1
            enabled: !root.settingsOpen
            width: parent.width
          }
        }
      }
    }
  }

  KeyboardPanel {
    id: panel
    anchorItem: root.anchorItem
    owner: root.barIdentity
    bar: root.bar
    open: root.opened && !root.floating
    focusTarget: panelBodyLoader.item
    contentWidth: panel.fittedContentWidth(Style.space(400))
    // Both pages share the panel: it is as tall as the taller page (see
    // wanted), so switching pages does not resize the card.
    contentHeight: panel.fittedContentHeight(panelBodyLoader.item ? panelBodyLoader.item.wanted : 0)

    Loader {
      id: panelBodyLoader
      anchors.fill: parent
      active: !root.floating
      sourceComponent: panelBody
    }
  }

  FloatingPanel {
    id: floatCard
    host: root
    screen: panel.screen
    shown: root.floatActive
    body: panelBody
  }
}
