// The components of the plugin API on one page, for the pictures `plugin-full`,
// `plugin-beside`, `plugin-dialog` and `plugin-window`. Written by hand, as what
// JSX becomes: nothing here is built.
var __plugin = (() => {
  const { useState } = sct.ui
  const h = (t, p = {}, ...c) => ({ t, p, c: c.filter(Boolean), k: p.key })
  const text = (value, style) => h("text", { value, style })
  const row = (...c) => h("view", { style: { flexDirection: "row", alignItems: "center", gap: 10, flexWrap: "wrap" } }, ...c)
  const card = (title, ...c) =>
    h("view", { style: { gap: 12, padding: 16, borderRadius: 8, backgroundColor: "#ffffff0d" } }, text(title, { fontSize: 15, fontWeight: 600 }), ...c)
  const options = ["LIVE", "PTU", "EPTU"].map((label) => ({ id: label, label }))

  const draw = (c, width, height) => {
    c.strokeStyle = "#ffffff22"
    for (let y = 20; y < height; y += 24) c.strokeRect(0, y, width, 0)
    c.beginPath()
    for (let x = 0; x <= width; x += 4) c.lineTo(x, height / 2 - Math.sin(x / 34) * Math.cos(x / 90) * height * .36)
    c.strokeStyle = "#4cc2ff"
    c.lineWidth = 3
    c.stroke()
  }

  const Gallery = () => {
    const [on, setOn] = useState(true)
    const [name, setName] = useState("")
    const [channel, setChannel] = useState("LIVE")
    const [volume, setVolume] = useState(.4)
    const [asks, setAsks] = useState(false)
    return h("view", { style: { padding: [16, 24], gap: 14, flex: 1, overflow: "scroll" } },
      h("view", { style: { display: "grid", gridTemplateColumns: { min: 300 }, gap: 14 } },
        card("button, menu",
          row(
            h("button", { label: "primary", kind: "primary", icon: "save", onPress: () => setAsks(true) }),
            h("button", { label: "normal", onPress() {} }),
            h("button", { label: "ghost", kind: "ghost", onPress() {} }),
            h("button", { label: "danger", kind: "danger", onPress() {} })),
          row(
            h("button", { label: "disabled", disabled: true, onPress() {} }),
            h("menu", { key: "menu", label: "menu", items: options, onSelect() {} }))),
        card("select, tabs, toggle, checkbox",
          row(
            h("select", { key: "select", label: "select", value: channel, options, style: { width: 110 }, onChange: setChannel }),
            h("tabs", { key: "tabs", label: "tabs", value: channel, options, onChange: setChannel })),
          row(
            h("toggle", { label: "toggle", on, onChange: setOn }),
            h("checkbox", { label: "checkbox", on, onChange: setOn }))),
        card("input, slider, progress",
          h("input", { key: "input", label: "input", placeholder: "input", value: name, onChange: setName }),
          h("slider", { key: "slider", label: "slider", value: volume, onChange: setVolume }),
          h("progress", { value: volume })),
        card("canvas", h("canvas", { draw, style: { width: "100%", height: 120 } }))),
      h("callout", { tone: "caution", title: "callout", text: "tone: caution" }),
      h("code", { key: "code", language: "ini", value: "; user.cfg\nr_VSync = 0\nsys_maxFps = 120\n", style: { height: 96 } }),
      asks && h("dialog", { key: "dialog", title: "dialog", width: 360, onClose: () => setAsks(false), actions: [h("button", { label: "OK", kind: "primary", onPress: () => setAsks(false) })] }, text("…")))
  }
  return { default: Gallery }
})()
