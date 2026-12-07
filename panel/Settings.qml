pragma ComponentBehavior: Bound
import QtQuick
import Quickshell
import qs.Commons
import qs.Commons as Commons
import qs.Ui
import "../components"
import "../I18n.js" as I18n

// The outer column splits the page into blocks — header, Widget
// section, Hardware section — that sit further apart than the rows
// inside them; each block keeps its own tight spacing.
Column {
  id: page
  required property var host
  spacing: Style.space(16)

  // Section title for the settings page: a small bold label above
  // its items.
  component SettingsTitle: Text {
    id: settingsTitle
    property string title: ""
    textFormat: Text.PlainText
    text: settingsTitle.title
    color: host.fg
    font.family: host.font
    font.pixelSize: Style.font.caption
    font.bold: true
    font.letterSpacing: 1
  }

  // BatteryProxy's idle timeout: a compact number input in the card's footer, with up / down
  // arrows like a web number field (also the arrow keys and the wheel), 10 s a step. Typed text is
  // committed on Enter or when it loses focus; invalid text reverts to the stored value and the
  // number is clamped to 10..3600 seconds like the widget clamps it too.
  component TimeoutField: Item {
    id: field
    property int seconds: 90
    readonly property int step: 10
    signal committed(int seconds)

    readonly property int boxWidth: Style.space(56)
    implicitWidth: boxWidth
    // Disabled (no typing, arrows, keys or wheel), it dims like an unchecked SettingCheck.
    opacity: field.enabled ? 1 : 0.4
    Behavior on opacity { NumberAnimation { duration: 160 } }
    implicitHeight: box.height

    function clamp(value) { return Math.max(10, Math.min(3600, value)) }
    function commit() {
      var raw = input.text.trim()
      var value = Math.round(Number(raw))
      if (raw === "" || !isFinite(value)) {
        input.text = String(field.seconds)
        return
      }
      value = field.clamp(value)
      input.text = String(value)
      if (value !== field.seconds) field.committed(value)
    }
    // An arrow, key or wheel step: from the typed value if there is one, saved at once.
    function stepBy(direction) {
      var current = Math.round(Number(input.text.trim()))
      if (!isFinite(current) || input.text.trim() === "") current = field.seconds
      input.text = String(field.clamp(current + direction * field.step))
      field.commit()
    }

    BorderSurface {
      id: box
      anchors.verticalCenter: parent.verticalCenter
      width: field.boxWidth
      height: input.implicitHeight + 2 * (Border.top(borderSpec) + Style.space(2))
      readonly property bool hot: boxArea.containsMouse || upArea.containsMouse || downArea.containsMouse
      color: Style.controlFill(input.activeFocus, box.hot, host.fg, Commons.Color.accent)
      borderSpec: Border.controlSpec(input.activeFocus ? "focus" : (box.hot ? "hover-cursor" : "normal"), host.fg, Commons.Color.accent)
      radius: Style.cornerRadius

      TextInput {
        id: input
        anchors.left: parent.left
        anchors.leftMargin: Style.space(4)
        anchors.right: arrows.left
        anchors.verticalCenter: parent.verticalCenter
        text: String(field.seconds)
        color: host.fg
        font.family: host.font
        font.pixelSize: Style.font.caption
        horizontalAlignment: TextInput.AlignHCenter
        validator: IntValidator { bottom: 0; top: 9999 }
        selectByMouse: true
        onEditingFinished: field.commit()
        Keys.onReturnPressed: field.commit()
        Keys.onEnterPressed: field.commit()
        Keys.onUpPressed: field.stepBy(1)
        Keys.onDownPressed: field.stepBy(-1)
      }

      MouseArea {
        id: boxArea
        anchors.fill: input
        // Hover, cursor and wheel only: clicks reach the TextInput, which takes focus and places the caret.
        acceptedButtons: Qt.NoButton
        hoverEnabled: true
        cursorShape: Qt.IBeamCursor
        onWheel: function(wheel) { field.stepBy(wheel.angleDelta.y > 0 ? 1 : -1) }
      }

      // Up / down arrows at the right edge, one above the other.
      Column {
        id: arrows
        anchors.right: parent.right
        anchors.rightMargin: Style.space(2)
        anchors.verticalCenter: parent.verticalCenter
        width: Style.space(12)

        Text {
          width: parent.width
          height: box.height / 2 - Style.space(1)
          horizontalAlignment: Text.AlignHCenter
          verticalAlignment: Text.AlignVCenter
          textFormat: Text.PlainText
          text: "󰍠"  // menu-up
          color: upArea.containsMouse ? Commons.Color.accent : host.dim
          font.family: host.font
          font.pixelSize: Style.font.caption
          MouseArea {
            id: upArea
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: field.stepBy(1)
          }
        }
        Text {
          width: parent.width
          height: box.height / 2 - Style.space(1)
          horizontalAlignment: Text.AlignHCenter
          verticalAlignment: Text.AlignVCenter
          textFormat: Text.PlainText
          text: "󰍝"  // menu-down
          color: downArea.containsMouse ? Commons.Color.accent : host.dim
          font.family: host.font
          font.pixelSize: Style.font.caption
          MouseArea {
            id: downArea
            anchors.fill: parent
            hoverEnabled: true
            cursorShape: Qt.PointingHandCursor
            onClicked: field.stepBy(-1)
          }
        }
      }
    }

    PanelToolTip {
      visible: box.hot
      text: host.t("bpTimeoutTip")
      fontFamily: host.font
    }

    // Follow the stored value when it changes elsewhere; not while being edited, so typing is not
    // overwritten mid-keystroke.
    onSecondsChanged: if (!input.activeFocus) input.text = String(field.seconds)
  }

  // Checkbox for the Plugin section: a square check and the meter's
  // name in the colour its bar uses. `checked` stays bound to the
  // setting; toggling only emits, so the bar reacts through it.
  component SettingCheck: Item {
    id: settingCheck
    property string label: ""
    property color tint: host.fg
    property bool checked: true
    readonly property bool hot: checkArea.containsMouse
    signal toggled()

    implicitWidth: checkSquare.width + Style.space(6) + checkLabel.implicitWidth
    implicitHeight: Math.max(checkSquare.height, checkLabel.implicitHeight)
    opacity: settingCheck.checked ? 1 : 0.4
    Behavior on opacity { NumberAnimation { duration: 160 } }

    Rectangle {
      id: checkSquare
      anchors.verticalCenter: parent.verticalCenter
      width: Style.space(14)
      height: width
      radius: Style.space(3)
      color: settingCheck.checked ? settingCheck.tint : "transparent"
      border.width: 1
      border.color: settingCheck.checked || settingCheck.hot ? settingCheck.tint : host.dim

      Text {
        anchors.centerIn: parent
        visible: settingCheck.checked
        textFormat: Text.PlainText
        text: "\udb80\udd2c"  // check
        color: Commons.Color.popups.background
        font.family: host.font
        font.pixelSize: Style.font.caption
      }
    }

    Text {
      id: checkLabel
      anchors.verticalCenter: parent.verticalCenter
      anchors.left: checkSquare.right
      anchors.leftMargin: Style.space(6)
      textFormat: Text.PlainText
      text: settingCheck.label
      color: settingCheck.tint
      font.family: host.font
      font.pixelSize: Style.font.caption
      font.bold: true
      font.letterSpacing: 1
    }

    MouseArea {
      id: checkArea
      anchors.fill: parent
      hoverEnabled: true
      cursorShape: Qt.PointingHandCursor
      onClicked: settingCheck.toggled()
    }
  }

  // Header: back button beside the page title, using the hero's
  // title typography instead of duplicating the home header. Its
  // rule stays glued to it whatever the outer spacing.
  Column {
    width: parent.width
    spacing: Style.space(10)

    Item {
      width: parent.width
      height: headerRow.height

      // The empty parts of the header drag the floating card.
      FloatDrag { anchors.fill: parent; host: page.host }

      Row {
        id: headerRow
        anchors.verticalCenter: parent.verticalCenter
        spacing: Style.space(12)
        Button {
          anchors.verticalCenter: parent.verticalCenter
          iconText: "\udb80\udc4d"
          bordered: false
          foreground: host.fg
          fontFamily: host.font
          tooltipText: host.t("backTip")
          onClicked: host.settingsOpen = false
        }
        Text {
          anchors.verticalCenter: parent.verticalCenter
          textFormat: Text.PlainText
          text: host.t("settings")
          color: host.fg
          font.family: host.font
          font.pixelSize: Style.font.title
          font.bold: true
        }
      }
    }

    PanelSeparator { width: parent.width; foreground: host.fg }
  }

  // BatteryProxy card: what it does, and the switch in its footer.
  Rectangle {
    id: proxyCard
    readonly property real pad: Style.space(12)
    width: parent.width
    height: proxyBlock.implicitHeight + 2 * pad
    color: Qt.rgba(host.fg.r, host.fg.g, host.fg.b, 0.04)
    border.width: 1
    border.color: Qt.rgba(host.fg.r, host.fg.g, host.fg.b, 0.2)

    Column {
      id: proxyBlock
      x: proxyCard.pad
      y: proxyCard.pad
      width: proxyCard.width - 2 * proxyCard.pad
      spacing: Style.space(6)

      // Title in the Enable check's colour, with a lightning bolt.
      Row {
        spacing: Style.space(6)
        Text {
          anchors.verticalCenter: parent.verticalCenter
          textFormat: Text.PlainText
          text: "󱐋"  // lightning-bolt
          color: host.okColor
          font.family: host.font
          font.pixelSize: Style.font.body
        }
        Text {
          anchors.verticalCenter: parent.verticalCenter
          textFormat: Text.PlainText
          text: "BatteryProxy"
          color: host.okColor
          font.family: host.font
          font.pixelSize: Style.font.body
          font.bold: true
        }
      }
      Text {
        width: parent.width
        textFormat: Text.PlainText
        wrapMode: Text.WordWrap
        horizontalAlignment: Text.AlignJustify
        text: host.t("bpAbout")
        color: host.dim
        font.family: host.font
        font.pixelSize: Style.font.caption
      }
      // Extra room above and below the footer rule, on top of the column spacing.
      Item {
        width: parent.width
        height: footerRule.height + 2 * Style.space(6)
        PanelSeparator {
          id: footerRule
          width: parent.width
          anchors.verticalCenter: parent.verticalCenter
          foreground: host.fg
        }
      }
      Item {
        id: footerRow
        width: parent.width
        // The buttons and the Enable/timeout group share a line when they fit; otherwise the buttons
        // stay on top and the group drops to its own line, at the bottom right.
        readonly property bool fits: buttonsRow.width + Style.space(10) + endRow.width <= width
        height: fits ? Math.max(buttonsRow.height, endRow.height) : buttonsRow.height + Style.space(6) + endRow.height

        Row {
          id: buttonsRow
          spacing: Style.space(6)
          y: footerRow.fits ? (footerRow.height - height) / 2 : 0

          // Opens the user's runtime configuration in the default file manager; scripts/open-config.sh
          // copies in each preconfigured runtime file the user does not have yet.
          Button {
            id: configButton
            text: host.t("config").toUpperCase()
            iconText: "\udb81\udf70"  // folder-open
            // Drawn like the card Detach: border and fill always on.
            borderSpec: Border.controlSpec("hover-cursor", host.fg, Commons.Color.accent)
            background: Style.hoverFillFor(host.fg, Commons.Color.accent)
            foreground: host.fg
            fontFamily: host.font
            fontSize: Style.font.caption
            horizontalPadding: Style.space(6)
            verticalPadding: Style.space(2)
            onClicked: {
              host.close()
              Quickshell.execDetached(["bash", host.hostWidget.scriptDir + "/open-config.sh"])
            }
          }
          // Opens Omarchy's default AI agent in a terminal, in the runtime configuration folder and told what
          // the runtime files hold; scripts/ask-ai.sh copies in the preconfigured files first, like Config.
          Button {
            id: askAiButton
            text: host.t("askAi").toUpperCase()
            iconText: "\udb81\udea9"  // robot
            borderSpec: Border.controlSpec("hover-cursor", host.fg, Commons.Color.accent)
            background: Style.hoverFillFor(host.fg, Commons.Color.accent)
            foreground: host.fg
            fontFamily: host.font
            fontSize: Style.font.caption
            horizontalPadding: Style.space(6)
            verticalPadding: Style.space(2)
            onClicked: {
              host.close()
              Quickshell.execDetached(["bash", host.hostWidget.scriptDir + "/ask-ai.sh", host.lang])
            }
          }
        }
        Row {
          id: endRow
          anchors.right: parent.right
          anchors.bottom: parent.bottom
          spacing: Style.space(10)
          SettingCheck {
            id: enableCheck
            y: (endRow.height - height) / 2
            label: host.t("bpEnable").toUpperCase()
            tint: host.okColor
            checked: host.batteryProxy
            onToggled: host.setBatteryProxy(!host.batteryProxy)
          }
          // The idle timeout, right of Enable: seconds a runtime stays without calls before its idle
          // action runs (stopping or unloading the model, sleeping the GPU).
          TimeoutField {
            id: timeoutField
            y: (endRow.height - height) / 2
            // Only with BatteryProxy on: the timeout is its own.
            enabled: host.batteryProxy
            seconds: host.batteryProxyIdle
            onCommitted: function(seconds) { host.setBatteryProxyIdle(seconds) }
          }
        }
        }
    }
  }

  // Widget: interface language.
  Column {
    width: parent.width
    spacing: Style.space(10)

    SettingsTitle { title: host.t("sectionWidget").toUpperCase() }

    // The dropdown fills the row after the fixed label, so both
    // selects end flush with the panel edge.
    Item {
      width: parent.width
      height: languageLabel.implicitHeight + Style.space(6)

      Text {
        id: languageLabel
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: Style.space(90)
        textFormat: Text.PlainText
        text: host.t("language")
        color: host.dim
        font.family: host.font
        font.pixelSize: Style.font.caption
      }
      CompactDropdown {
        id: languagePicker
        anchors.left: languageLabel.right
        anchors.leftMargin: Style.space(10)
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        // Wide enough for the longest option, plus padding and the chevron.
        fontSize: Style.font.caption
        rowHeight: languageLabel.implicitHeight + Style.space(6)
        popupRowHeight: languageLabel.implicitHeight + Style.space(8)
        showLabel: false
        fontFamily: host.font
        options: [{ value: "auto", label: host.t("systemLanguage", [I18n.languageName(host.systemLang)]) }]
          .concat(I18n.LANGUAGES.map(function(l) { return { value: l.code, label: l.name } }))
        value: host.languageSetting
        // Picking cuts the value binding inside the dropdown; restore it.
        onChanged: function(picked) {
          if (host.hostWidget) host.hostWidget.setLanguage(picked)
          languagePicker.value = Qt.binding(function() { return host.languageSetting })
        }
      }
    }
  }

  // Hardware: which graphics card the panel follows.
  Column {
    width: parent.width
    spacing: Style.space(10)

    SettingsTitle { title: host.t("sectionHardware").toUpperCase() }

    // Same full-width select as the language row.
    Item {
      width: parent.width
      height: gpuLabel.implicitHeight + Style.space(6)
      visible: host.gpus.length > 0

      Text {
        id: gpuLabel
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: Style.space(90)
        textFormat: Text.PlainText
        text: host.t("gpu")
        color: host.dim
        font.family: host.font
        font.pixelSize: Style.font.caption
      }
      CompactDropdown {
        id: gpuPicker
        anchors.left: gpuLabel.right
        anchors.leftMargin: Style.space(10)
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        // Wide enough for the longest option, plus padding and the chevron.
        fontSize: Style.font.caption
        rowHeight: gpuLabel.implicitHeight + Style.space(6)
        popupRowHeight: gpuLabel.implicitHeight + Style.space(8)
        showLabel: false
        fontFamily: host.font
        options: host.gpus.map(function(gpu) {
          return { value: gpu.id, label: (gpu.name || gpu.id) + " · " + host.gib(gpu.vram_total) + " GiB" }
        })
        value: host.gpuChoice
        // Picking cuts the value binding inside the dropdown; restore it.
        onChanged: function(picked) {
          if (host.hostWidget) host.hostWidget.setGpu(picked)
          gpuPicker.value = Qt.binding(function() { return host.gpuChoice })
        }
      }
    }
  }

  // Plugin: which level meters the bar shows. The checkboxes carry
  // their meter's colour — CPU and RAM in the panel's ink, load in
  // the followed card's brand colour, models in the theme accent.
  Column {
    width: parent.width
    spacing: Style.space(10)

    SettingsTitle { title: host.t("sectionPlugin").toUpperCase() }

    // Same full-width row as the language and GPU selects.
    Item {
      width: parent.width
      height: itemsLabel.implicitHeight + Style.space(6)

      Text {
        id: itemsLabel
        anchors.left: parent.left
        anchors.verticalCenter: parent.verticalCenter
        width: Style.space(90)
        textFormat: Text.PlainText
        text: host.t("items")
        color: host.dim
        font.family: host.font
        font.pixelSize: Style.font.caption
      }
      Row {
        anchors.left: itemsLabel.right
        anchors.leftMargin: Style.space(10)
        anchors.verticalCenter: parent.verticalCenter
        spacing: Style.space(20)

        SettingCheck {
          label: host.t("barCpu")
          tint: host.fg
          checked: host.showCpu
          onToggled: host.setBarVisible("showCpu", !host.showCpu)
        }
        SettingCheck {
          label: host.t("barRam")
          tint: host.fg
          checked: host.showRam
          onToggled: host.setBarVisible("showRam", !host.showRam)
        }
        SettingCheck {
          label: host.t("barLoad")
          tint: host.gpu.color || host.fg
          checked: host.showLoad
          onToggled: host.setBarVisible("showLoad", !host.showLoad)
        }
        SettingCheck {
          label: host.t("barModels")
          tint: Commons.Color.accent
          checked: host.showModels
          onToggled: host.setBarVisible("showModels", !host.showModels)
        }
      }
    }
  }
}
