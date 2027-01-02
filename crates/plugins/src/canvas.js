// The canvas: the shape of a browser's 2D context. What a script draws becomes
// numbers in one buffer, which crosses to the app once a turn; `canvas.rs`
// reads it and holds the same list of commands.
const __canvas = (() => {
  const SET = 1, ALPHA = 2, FILL_STYLE = 3, STROKE_STYLE = 4, LINE = 5, DASH = 6, FONT = 7, TEXT_STYLE = 8, GRADIENT = 9
  const BEGIN = 20, MOVE = 21, LINE_TO = 22, QUAD = 23, CUBIC = 24, ARC = 25, ARC_TO = 26, RECT = 27, ROUND = 28, CLOSE = 29, PATH = 30
  const FILL = 40, STROKE = 41, CLIP = 42, UNCLIP = 43, FILL_RECT = 44, STROKE_RECT = 45, TEXT = 46, IMAGE = 47
  /** In words of four bytes. */
  const MOST = 1 << 20
  const CANVASES = 500

  class Words {
    constructor(size) {
      this.n = 0
      this.grow(size)
    }
    grow(size) {
      const { u } = this
      const buffer = new ArrayBuffer(size * 4)
      this.f = new Float32Array(buffer)
      this.u = new Uint32Array(buffer)
      this.size = size
      if (u) this.u.set(u)
    }
    /** Room for a command with `count` numbers; returns where they go. */
    op(code, count) {
      const at = this.n
      const end = at + count + 1
      if (end > this.size) {
        if (end > MOST) throw new RangeError("too much on the canvas: clear it with clearRect(0, 0, width, height) before each frame")
        this.grow(Math.min(MOST, Math.max(end, this.size * 2)))
      }
      this.u[at] = code | (count << 8)
      this.n = end
      return at + 1
    }
    bytes() {
      return new Uint8Array(this.u.buffer, 0, this.n * 4)
    }
  }

  /** The path commands, which a context and a `Path2D` share. */
  class Path {
    moveTo(x, y) { const w = this._w(), i = w.op(MOVE, 2); w.f[i] = x; w.f[i + 1] = y }
    lineTo(x, y) { const w = this._w(), i = w.op(LINE_TO, 2); w.f[i] = x; w.f[i + 1] = y }
    quadraticCurveTo(...p) { this._put(QUAD, p, 4) }
    bezierCurveTo(...p) { this._put(CUBIC, p, 6) }
    arcTo(...p) { this._put(ARC_TO, p, 5) }
    rect(x, y, width, height) { const w = this._w(), i = w.op(RECT, 4); w.f[i] = x; w.f[i + 1] = y; w.f[i + 2] = width; w.f[i + 3] = height }
    arc(x, y, radius, start, end, back = false) { this.ellipse(x, y, radius, radius, 0, start, end, back) }
    ellipse(x, y, rx, ry, turn, start, end, back = false) {
      if (rx < 0 || ry < 0) throw new RangeError("a radius can't be negative")
      const w = this._w(), i = w.op(ARC, 8), f = w.f
      f[i] = x; f[i + 1] = y; f[i + 2] = rx; f[i + 3] = ry; f[i + 4] = turn; f[i + 5] = start; f[i + 6] = end; f[i + 7] = back ? 1 : 0
    }
    roundRect(x, y, width, height, radii = 0) {
      const r = (Array.isArray(radii) ? radii : [radii]).map((radius) => (typeof radius === "object" ? radius.x : radius))
      const [a, b = a, c = a, d = b] = r
      this._put(ROUND, [x, y, width, height, a, b, c, d], 8)
    }
    closePath() { this._w().op(CLOSE, 0) }
    _put(code, values, count) {
      if (values.length < count) throw new TypeError(`${count} numbers are needed`)
      const w = this._w(), i = w.op(code, count)
      for (let k = 0; k < count; k++) w.f[i + k] = values[k]
    }
  }

  class Path2D extends Path {
    constructor(from) {
      super()
      this.words = new Words(64)
      if (from instanceof Path2D) this.addPath(from)
      else if (from !== undefined) svg(this, String(from))
    }
    _w() { return this.words }
    addPath(path, matrix) {
      if (matrix) throw new TypeError("addPath() takes no matrix here: transform the context instead")
      const { words } = this, from = path.words, count = from.n
      if (words.n + count > words.size) words.grow(Math.min(MOST, (words.n + count) * 2))
      words.u.set(from.u.subarray(0, count), words.n)
      words.n += count
    }
  }

  /** `d` of an SVG path. */
  function svg(path, d) {
    const parts = d.match(/[a-z]|[-+]?(?:\d+\.?\d*|\.\d+)(?:e[-+]?\d+)?/gi) || []
    let i = 0, x = 0, y = 0, sx = 0, sy = 0, cx = 0, cy = 0, last = ""
    const number = () => {
      const value = Number(parts[i++])
      if (Number.isNaN(value)) throw new SyntaxError("bad path")
      return value
    }
    // The flags of an arc may be written without a space after them.
    const flag = () => {
      const part = parts[i]
      if (part === "0" || part === "1") return Number(parts[i++])
      parts[i] = part.slice(1)
      return Number(part[0])
    }
    let code = ""
    while (i < parts.length) {
      if (/[a-z]/i.test(parts[i])) code = parts[i++]
      const own = code >= "a", up = code.toUpperCase(), ox = own ? x : 0, oy = own ? y : 0
      if (up === "M") {
        x = sx = ox + number(); y = sy = oy + number()
        path.moveTo(x, y)
        code = own ? "l" : "L"
      } else if (up === "L" || up === "H" || up === "V") {
        if (up !== "V") x = ox + number()
        if (up !== "H") y = oy + number()
        path.lineTo(x, y)
      } else if (up === "C" || up === "S") {
        const [ax, ay] = up === "C" ? [ox + number(), oy + number()] : "CS".includes(last) && last ? [2 * x - cx, 2 * y - cy] : [x, y]
        cx = ox + number(); cy = oy + number(); x = ox + number(); y = oy + number()
        path.bezierCurveTo(ax, ay, cx, cy, x, y)
      } else if (up === "Q" || up === "T") {
        ;[cx, cy] = up === "Q" ? [ox + number(), oy + number()] : "QT".includes(last) && last ? [2 * x - cx, 2 * y - cy] : [x, y]
        x = ox + number(); y = oy + number()
        path.quadraticCurveTo(cx, cy, x, y)
      } else if (up === "A") {
        const [rx, ry, turn] = [number(), number(), number()], large = flag(), sweep = flag(), [fx, fy] = [x, y]
        x = ox + number(); y = oy + number()
        arc(path, fx, fy, Math.abs(rx), Math.abs(ry), (turn * Math.PI) / 180, large, sweep, x, y)
      } else if (up === "Z") {
        path.closePath()
        ;[x, y] = [sx, sy]
      } else throw new SyntaxError("bad path")
      last = up
    }
  }

  /** From end points to a centre, as SVG's appendix has it. */
  function arc(path, x0, y0, rx, ry, turn, large, sweep, x1, y1) {
    if (!rx || !ry) return path.lineTo(x1, y1)
    const cos = Math.cos(turn), sin = Math.sin(turn), dx = (x0 - x1) / 2, dy = (y0 - y1) / 2
    const px = cos * dx + sin * dy, py = cos * dy - sin * dx
    const wide = Math.sqrt((px / rx) ** 2 + (py / ry) ** 2)
    if (wide > 1) { rx *= wide; ry *= wide }
    const below = (rx * py) ** 2 + (ry * px) ** 2
    const root = (large === sweep ? -1 : 1) * Math.sqrt(Math.max(0, below ? (rx * ry) ** 2 / below - 1 : 0))
    const qx = (root * rx * py) / ry, qy = (-root * ry * px) / rx
    const start = Math.atan2((py - qy) / ry, (px - qx) / rx), end = Math.atan2((-py - qy) / ry, (-px - qx) / rx)
    path.ellipse(cos * qx - sin * qy + (x0 + x1) / 2, sin * qx + cos * qy + (y0 + y1) / 2, rx, ry, turn, start, end, !sweep)
  }

  const NAMES = {
    black: 0x000000ff, white: 0xffffffff, red: 0xff0000ff, lime: 0x00ff00ff, blue: 0x0000ffff, green: 0x008000ff, yellow: 0xffff00ff,
    cyan: 0x00ffffff, aqua: 0x00ffffff, magenta: 0xff00ffff, fuchsia: 0xff00ffff, gray: 0x808080ff, grey: 0x808080ff, silver: 0xc0c0c0ff,
    maroon: 0x800000ff, olive: 0x808000ff, purple: 0x800080ff, teal: 0x008080ff, navy: 0x000080ff, orange: 0xffa500ff, pink: 0xffc0cbff,
    gold: 0xffd700ff, transparent: 0,
  }
  /** The app's colours, by their place in `canvas.rs`. */
  const THEME = ["$ink", "$muted", "$faint", "$accent", "$good", "$caution", "$bad", "$card", "$popup", "$line", "$hover", "$onaccent"]
  const colors = new Map()

  /** A CSS colour as `[0, rgba]`, or one of the theme's (`$accent/0.3`) as `[1, index | alpha << 8]`. */
  function color(text) {
    text = String(text)
    let known = colors.get(text)
    if (known === undefined) {
      known = parse(text.trim().toLowerCase())
      if (colors.size > 4_000) colors.clear()
      colors.set(text, known)
    }
    return known
  }
  function parse(text) {
    if (text[0] === "$") {
      const [name, share = "1"] = text.split("/"), at = THEME.indexOf(name), alpha = Math.round(Number(share) * 255)
      return at < 0 || !(alpha >= 0 && alpha <= 255) ? null : [1, at | (alpha << 8)]
    }
    if (Object.hasOwn(NAMES, text)) return [0, NAMES[text] >>> 0]
    if (/^#([0-9a-f]{3,4}|[0-9a-f]{6}|[0-9a-f]{8})$/.test(text)) {
      let hex = text.slice(1)
      if (hex.length < 6) hex = [...hex].map((digit) => digit + digit).join("")
      return [0, parseInt(hex.padEnd(8, "f"), 16)]
    }
    const parts = /^(rgb|hsl)a?\(([^)]*)\)$/.exec(text)
    if (!parts) return null
    const values = parts[2].split(/[\s,/]+/).filter(Boolean)
    if (values.length < 3 || values.length > 4) return null
    const share = (value, most) => (value.endsWith("%") ? (parseFloat(value) / 100) * most : parseFloat(value))
    let rgb
    if (parts[1] === "rgb") rgb = values.slice(0, 3).map((value) => share(value, 255))
    else {
      const hue = parseFloat(values[0]), s = parseFloat(values[1]) / 100, l = parseFloat(values[2]) / 100
      rgb = [0, 8, 4].map((n) => {
        const k = (((n + hue / 30) % 12) + 12) % 12
        return 255 * (l - s * Math.min(l, 1 - l) * Math.max(-1, Math.min(k - 3, 9 - k, 1)))
      })
    }
    const bytes = [...rgb, values[3] === undefined ? 255 : share(values[3], 1) * 255]
    if (bytes.some(Number.isNaN)) return null
    return [0, bytes.reduce((all, byte) => all * 256 + Math.round(Math.max(0, Math.min(255, byte))), 0)]
  }

  class CanvasGradient {
    constructor(radial, at) {
      if (!at.every(Number.isFinite)) throw new TypeError("a gradient needs finite numbers")
      this.radial = radial
      this.at = at
      this.stops = []
    }
    addColorStop(offset, text) {
      const value = color(text)
      if (!(offset >= 0 && offset <= 1)) throw new RangeError("a stop is between 0 and 1")
      if (!value) throw new SyntaxError(`no colour: ${text}`)
      if (this.stops.length < 64) this.stops.push([offset, value])
    }
  }

  let images = 0
  class ImageBitmap {
    constructor(width, height, id) { Object.assign(this, { width, height, id }) }
    close() {
      __image(this.id)
      this.id = 0
    }
  }
  class PixelBitmap extends ImageBitmap {
    write(pixels) {
      const wrong = __write(this.id, pixels)
      if (wrong) throw new Error(wrong)
    }
  }
  function createBitmap(width, height) {
    const id = ++images
    const wrong = __bitmap(id, width, height)
    if (wrong) throw new Error(wrong)
    return new PixelBitmap(width, height, id)
  }
  async function loadImage(asset) {
    const id = ++images
    const size = __asset(id, String(asset))
    if (typeof size === "string") throw new Error(size)
    return new ImageBitmap(size[0], size[1], id)
  }

  /** What `save` keeps. */
  const first = () => ({
    m: [1, 0, 0, 1, 0, 0], alpha: 1, fill: "#000000", stroke: "#000000", width: 1, cap: "butt", join: "miter", miter: 10,
    dash: [], offset: 0, font: "10px sans-serif", align: "start", baseline: "alphabetic", clips: 0, smooth: true,
  })
  const CAPS = ["butt", "round", "square"], JOINS = ["miter", "round", "bevel"]
  const ALIGNS = ["start", "center", "end", "left", "right"]
  const BASELINES = ["alphabetic", "top", "middle", "bottom", "hanging", "ideographic"]

  const own = new Map()
  /** One of the package's: `bold 40px asset:Title.ttf`. */
  function letters(text) {
    const [, name] = /asset:([\w.\-\/]+)/.exec(text) ?? []
    if (!name) return /mono|courier|consolas/i.test(text) ? 1 : 0
    if (!own.has(name)) own.set(name, __font(name))
    return own.get(name)
  }
  function font(text) {
    const size = /(?:^|\s)(\d*\.?\d+)(px|pt|em|rem)/.exec(text)
    if (!size) return null
    const points = parseFloat(size[1]) * { px: 1, pt: 4 / 3, em: 10, rem: 16 }[size[2]]
    const weight = /(?:^|\s)(bold|bolder|[1-9]00)\s/.exec(text)
    return { size: points, bold: !!weight && !(parseInt(weight[1], 10) < 600), letters: letters(text) }
  }

  class CanvasRenderingContext2D extends Path {
    constructor(canvas) {
      super()
      // No circular values: each would hold the other.
      this._canvas = () => canvas
      this._reset()
    }
    get canvas() { return this._canvas() }
    /** As new, and nothing drawn. */
    _reset() {
      this._s = first()
      this._stack = []
      this._clear()
    }
    _clear() {
      const { canvas } = this
      this._words = canvas._words
      this._words.n = 0
      this._texts = []
      this._text = new Map()
      this._gradients = new Map()
      // The app keeps what was sent for as long as it can be used again.
      if (canvas._paths.size > 1_000) {
        canvas._paths.clear()
        canvas._forget = true
      }
      this._stale()
      canvas._changed = true
    }
    /** Everything has to be said again. */
    _stale() { this._told = { m: null, clips: this._s.clips } }

    /** The buffer, with the transform that path points are under. */
    _w() {
      const { m } = this._s
      if (this._told.m !== m) {
        this._told.m = m
        const w = this._words, i = w.op(SET, 6)
        for (let k = 0; k < 6; k++) w.f[i + k] = m[k]
      }
      this.canvas._changed = true
      return this._words
    }
    _tell(name, code, values) {
      const key = values.join()
      if (this._told[name] === key) return
      this._told[name] = key
      const w = this._words, i = w.op(code, values.length)
      for (let k = 0; k < values.length; k++) w.f[i + k] = values[k]
    }
    _style(name, code) {
      const w = this._w(), s = this._s, style = s[name]
      if (this._told.alpha !== s.alpha) {
        this._told.alpha = s.alpha
        w.f[w.op(ALPHA, 1)] = s.alpha
      }
      if (this._told[name] === style) return w
      let kind, value
      if (style instanceof CanvasGradient) {
        kind = 2
        value = this._gradient(style)
      } else [kind, value] = color(style)
      this._told[name] = style
      const i = w.op(code, 2)
      w.u[i] = kind; w.u[i + 1] = value
      return w
    }
    /** Said again when a stop was added. */
    _gradient(gradient) {
      const known = this._gradients.get(gradient), { stops, at } = gradient
      if (known && known.stops === stops.length) return known.id
      const id = known ? known.id : this._gradients.size, w = this._words
      this._gradients.set(gradient, { id, stops: stops.length })
      const i = w.op(GRADIENT, 8 + stops.length * 3)
      w.u[i] = id; w.u[i + 1] = gradient.radial ? 1 : 0
      for (let k = 0; k < 6; k++) w.f[i + 2 + k] = at[k] ?? 0
      stops.forEach(([offset, [kind, value]], k) => {
        const s = i + 8 + k * 3
        w.f[s] = offset; w.u[s + 1] = kind; w.u[s + 2] = value
      })
      return id
    }
    _line() {
      const s = this._s, told = this._told, w = this._style("stroke", STROKE_STYLE)
      if (told.width !== s.width || told.cap !== s.cap || told.join !== s.join || told.miter !== s.miter) {
        Object.assign(told, { width: s.width, cap: s.cap, join: s.join, miter: s.miter })
        this._tell("line", LINE, [s.width, CAPS.indexOf(s.cap), JOINS.indexOf(s.join), s.miter])
      }
      if (told.dash !== s.dash || told.offset !== s.offset) {
        Object.assign(told, { dash: s.dash, offset: s.offset })
        const i = w.op(DASH, 1 + s.dash.length)
        w.f[i] = s.offset
        s.dash.forEach((part, k) => { w.f[i + 1 + k] = part })
      }
      return w
    }
    _handle(path) {
      const { _paths: paths, _id: id } = this.canvas
      let known = paths.get(path)
      if (!known || known.n !== path.words.n) {
        known = { handle: known ? known.handle : paths.size + 1, n: path.words.n }
        paths.set(path, known)
        __path(id, known.handle, path.words.bytes(), this.canvas._forget)
        this.canvas._forget = false
      }
      return known.handle
    }
    /** `fill`, `stroke` and `clip` take a path, a rule, or both. */
    _shape(code, w, path, rule) {
      if (!(path instanceof Path2D)) [path, rule] = [undefined, path]
      const handle = path ? this._handle(path) : 0, i = w.op(code, 2)
      w.u[i] = handle; w.u[i + 1] = rule === "evenodd" ? 1 : 0
    }

    beginPath() { this._w().op(BEGIN, 0) }
    fill(path, rule) { this._shape(FILL, this._style("fill", FILL_STYLE), path, rule) }
    stroke(path) { this._shape(STROKE, this._line(), path) }
    clip(path, rule) {
      this._shape(CLIP, this._w(), path, rule)
      this._s.clips = ++this._told.clips
    }
    fillRect(x, y, width, height) {
      const w = this._style("fill", FILL_STYLE), i = w.op(FILL_RECT, 4)
      w.f[i] = x; w.f[i + 1] = y; w.f[i + 2] = width; w.f[i + 3] = height
    }
    strokeRect(x, y, width, height) {
      const w = this._line(), i = w.op(STROKE_RECT, 4)
      w.f[i] = x; w.f[i + 1] = y; w.f[i + 2] = width; w.f[i + 3] = height
    }
    /** Only all of the canvas can be cleared: the app keeps commands, no pixels. */
    clearRect(x, y, width, height) {
      const [a, b, c, d, e, f] = this._s.m, all = this.canvas
      const corners = [[0, 0], [all.width, 0], [0, all.height], [all.width, all.height]]
      const det = a * d - b * c
      const covers = corners.every(([cx, cy]) => {
        const px = (d * (cx - e) - c * (cy - f)) / det, py = (a * (cy - f) - b * (cx - e)) / det
        const near = 0.01
        return px >= Math.min(x, x + width) - near && px <= Math.max(x, x + width) + near && py >= Math.min(y, y + height) - near && py <= Math.max(y, y + height) + near
      })
      if (!covers || this._s.clips) return
      this._clear()
    }
    reset() { this._reset() }

    save() { this._stack.push({ ...this._s }) }
    restore() {
      const before = this._stack.pop()
      if (!before) return
      this._s = before
      const extra = this._told.clips - before.clips
      if (extra > 0) {
        const w = this._words
        w.u[w.op(UNCLIP, 1)] = extra
        this._told.clips = before.clips
      }
    }
    transform(a, b, c, d, e, f) {
      const m = this._s.m
      this.setTransform(m[0] * a + m[2] * b, m[1] * a + m[3] * b, m[0] * c + m[2] * d, m[1] * c + m[3] * d, m[0] * e + m[2] * f + m[4], m[1] * e + m[3] * f + m[5])
    }
    setTransform(a, b, c, d, e, f) {
      if (typeof a === "object") ({ a, b, c, d, e, f } = a)
      const m = a === undefined ? [1, 0, 0, 1, 0, 0] : [a, b, c, d, e, f]
      if (m.every(Number.isFinite)) this._s.m = m
    }
    resetTransform() { this.setTransform() }
    getTransform() {
      const [a, b, c, d, e, f] = this._s.m
      return { a, b, c, d, e, f }
    }
    translate(x, y) { this.transform(1, 0, 0, 1, x, y) }
    scale(x, y) { this.transform(x, 0, 0, y, 0, 0) }
    rotate(angle) {
      const cos = Math.cos(angle), sin = Math.sin(angle)
      this.transform(cos, sin, -sin, cos, 0, 0)
    }

    _say(text, x, y, most, outline) {
      const w = outline ? this._line() : this._style("fill", FILL_STYLE), s = this._s
      const { size, bold, letters } = font(s.font)
      this._tell("font", FONT, [size, bold ? 1 : 0, letters])
      this._tell("place", TEXT_STYLE, [ALIGNS.indexOf(s.align), BASELINES.indexOf(s.baseline)])
      text = String(text).replace(/\s/g, " ")
      let id = this._text.get(text)
      if (id === undefined) {
        id = this._texts.push(text) - 1
        this._text.set(text, id)
      }
      const i = w.op(TEXT, 5)
      w.u[i] = id; w.f[i + 1] = x; w.f[i + 2] = y; w.f[i + 3] = most === undefined ? -1 : Math.max(0, most); w.u[i + 4] = outline ? 1 : 0
    }
    fillText(text, x, y, most) { this._say(text, x, y, most, false) }
    strokeText(text, x, y, most) { this._say(text, x, y, most, true) }
    measureText(text) {
      const { size, bold, letters } = font(this._s.font)
      const [width, ascent, descent, above, below] = __measure(String(text), size, bold, letters)
      return {
        width, fontBoundingBoxAscent: ascent, fontBoundingBoxDescent: descent, actualBoundingBoxAscent: above, actualBoundingBoxDescent: below,
        actualBoundingBoxLeft: 0, actualBoundingBoxRight: width, emHeightAscent: ascent, emHeightDescent: descent, alphabeticBaseline: 0,
      }
    }

    drawImage(image, ...at) {
      if (!(image instanceof ImageBitmap) || !image.id) throw new TypeError("drawImage() takes what loadImage() or createBitmap() gave, before its close()")
      const { width, height } = image
      if (at.length === 2) at = [0, 0, width, height, ...at, width, height]
      else if (at.length === 4) at = [0, 0, width, height, ...at]
      else if (at.length !== 8) throw new TypeError("drawImage() takes 3, 5 or 9 arguments")
      const w = this._w()
      w.f[w.op(ALPHA, 1)] = this._told.alpha = this._s.alpha
      const i = w.op(IMAGE, 10)
      w.u[i] = image.id
      for (let k = 0; k < 8; k++) w.f[i + 1 + k] = at[k]
      w.u[i + 9] = this._s.smooth ? 1 : 0
    }
    createLinearGradient(x0, y0, x1, y1) { return new CanvasGradient(false, [x0, y0, x1, y1]) }
    createRadialGradient(...at) {
      if (at.length < 6) throw new TypeError("6 numbers are needed")
      return new CanvasGradient(true, at)
    }
    setLineDash(dash) {
      dash = [...dash].map(Number)
      if (dash.length <= 32 && dash.every((part) => part >= 0 && Number.isFinite(part))) this._s.dash = dash.length % 2 ? [...dash, ...dash] : dash
    }
    getLineDash() { return [...this._s.dash] }

    get fillStyle() { return this._s.fill }
    set fillStyle(style) { if (style instanceof CanvasGradient || color(style)) this._s.fill = style }
    get strokeStyle() { return this._s.stroke }
    set strokeStyle(style) { if (style instanceof CanvasGradient || color(style)) this._s.stroke = style }
    get font() { return this._s.font }
    set font(text) { if (font(String(text))) this._s.font = String(text) }
  }

  /** What a wrong value leaves as it was, as in browsers. */
  const simple = (name, own, fits, of = Number) => Object.defineProperty(CanvasRenderingContext2D.prototype, name, {
    get() { return this._s[own] },
    set(value) {
      value = of(value)
      if (fits(value)) this._s[own] = value
    },
  })
  simple("globalAlpha", "alpha", (value) => value >= 0 && value <= 1)
  simple("imageSmoothingEnabled", "smooth", () => true, Boolean)
  simple("lineWidth", "width", (value) => value > 0 && Number.isFinite(value))
  simple("miterLimit", "miter", (value) => value > 0 && Number.isFinite(value))
  simple("lineDashOffset", "offset", Number.isFinite)
  simple("lineCap", "cap", (value) => CAPS.includes(value), String)
  simple("lineJoin", "join", (value) => JOINS.includes(value), String)
  simple("textAlign", "align", (value) => ALIGNS.includes(value), String)
  simple("textBaseline", "baseline", (value) => BASELINES.includes(value), String)

  const all = new Map()
  let canvases = 0

  /** What a `<canvas>` draws on. Its events are those of a `view`. */
  class Canvas {
    constructor() {
      if (all.size >= CANVASES) throw new RangeError(`a page has ${CANVASES} canvases at most`)
      this._id = `canvas${++canvases}`
      this._words = new Words(1024)
      this._paths = new Map()
      this._changed = false
      this.width = 300
      this.height = 150
      this._context = new CanvasRenderingContext2D(this)
      all.set(this._id, this)
      // Kept: a new function each time would be a change.
      this._sized = (event) => {
        const { width, height } = event, moved = width !== this.width || height !== this.height
        Object.assign(this, { width, height })
        if (moved) this._redraw()
        if (this._told) this._told(event)
      }
    }
    _redraw() {
      this._context._reset()
      if (this._draw) this._draw(this._context, this.width, this.height)
    }
    _close() {
      all.delete(this._id)
      __picture(this._id)
    }
  }

  return {
    Canvas, CanvasGradient, CanvasRenderingContext2D, ImageBitmap, Path2D, createBitmap, loadImage,
    /** At the end of a turn, once for each canvas that changed. */
    flush(failed) {
      for (const canvas of all.values()) {
        if (!canvas._changed) continue
        canvas._changed = false
        const wrong = __picture(canvas._id, canvas._words.bytes(), JSON.stringify(canvas._context._texts))
        if (wrong) failed(new Error(`canvas: ${wrong}`))
      }
    },
    /** The properties of a `<canvas>` as the app gets them. Draws if `draw` is another. */
    node(canvas, { draw, onLayout, ...rest }) {
      canvas._told = onLayout
      if (canvas._draw !== draw) {
        canvas._draw = draw
        canvas._redraw()
      }
      return { ...rest, canvas: canvas._id, onLayout: canvas._sized }
    },
  }
})()
