// The parts of the web platform that are cheap to have and that packages from
// npm expect. There is no document here, and nothing a plugin's manifest
// doesn't allow: `fetch` is the app's `net.fetch`.

class Event {
  constructor(type, { cancelable = false, bubbles = false } = {}) {
    Object.assign(this, { type: String(type), cancelable, bubbles, defaultPrevented: false, target: null, currentTarget: null, timeStamp: performance.now() })
    this._stop = false
  }
  preventDefault() { if (this.cancelable) this.defaultPrevented = true }
  stopPropagation() {}
  stopImmediatePropagation() { this._stop = true }
}
class CustomEvent extends Event {
  constructor(type, options = {}) {
    super(type, options)
    this.detail = options.detail ?? null
  }
}
class EventTarget {
  _handlers = new Map()
  addEventListener(type, handler, options) {
    if (!handler) return
    const { once = false, signal } = typeof options === "object" && options ? options : {}
    if (signal?.aborted) return
    const list = this._handlers.get(type) ?? []
    if (list.some((entry) => entry.handler === handler)) return
    this._handlers.set(type, [...list, { handler, once }])
    signal?.addEventListener("abort", () => this.removeEventListener(type, handler), { once: true })
  }
  removeEventListener(type, handler) {
    this._handlers.set(type, (this._handlers.get(type) ?? []).filter((entry) => entry.handler !== handler))
  }
  dispatchEvent(event) {
    event.target = event.currentTarget = this
    for (const { handler, once } of this._handlers.get(event.type) ?? []) {
      if (once) this.removeEventListener(event.type, handler)
      __rt.run(() => (typeof handler === "function" ? handler.call(this, event) : handler.handleEvent(event)))
      if (event._stop) break
    }
    return !event.defaultPrevented
  }
}
class DOMException extends Error {
  constructor(message = "", name = "Error") {
    super(message)
    this.name = name
  }
}
class AbortSignal extends EventTarget {
  aborted = false
  reason = undefined
  onabort = null
  throwIfAborted() { if (this.aborted) throw this.reason }
  static abort(reason) {
    const control = new AbortController()
    control.abort(reason)
    return control.signal
  }
  static timeout(ms) {
    const control = new AbortController()
    setTimeout(() => control.abort(new DOMException("it took too long", "TimeoutError")), ms)
    return control.signal
  }
}
class AbortController {
  signal = new AbortSignal()
  abort(reason = new DOMException("it was aborted", "AbortError")) {
    const { signal } = this
    if (signal.aborted) return
    signal.aborted = true
    signal.reason = reason
    const event = new Event("abort")
    if (signal.onabort) __rt.run(() => signal.onabort(event))
    signal.dispatchEvent(event)
  }
}

const performance = { timeOrigin: Date.now(), now: () => __now() }

const { setTimeout, setInterval, clearTimeout, clearInterval } = (() => {
  let last = 0
  const live = new Set()
  const start = (again, handler, ms = 0, ...args) => {
    const id = ++last
    live.add(id)
    const wait = () => __rt.sct.call("app.sleep", { ms: Math.max(1, Number(ms) || 0) }).then(() => {
      if (!live.has(id)) return
      if (!again) live.delete(id)
      __rt.run(handler, ...args)
      if (again) return wait()
    })
    wait()
    return id
  }
  const clear = (id) => void live.delete(id)
  return {
    setTimeout: (...args) => start(false, ...args), setInterval: (...args) => start(true, ...args), clearTimeout: clear, clearInterval: clear,
  }
})()
const queueMicrotask = (handler) => void Promise.resolve().then(() => __rt.run(handler))

const { requestAnimationFrame, cancelAnimationFrame, __frame } = (() => {
  let last = 0
  let waiting = new Map()
  return {
    requestAnimationFrame(handler) {
      waiting.set(++last, handler)
      __animate()
      return last
    },
    cancelAnimationFrame: (id) => void waiting.delete(id),
    __frame(time) {
      const due = waiting
      waiting = new Map()
      for (const handler of due.values()) __rt.run(handler, time)
    },
  }
})()

class Response {
  constructor(body = "", { status = 200, statusText = "", headers = {}, url = "", bytes } = {}) {
    Object.assign(this, { status, statusText, ok: status >= 200 && status < 300, url, headers: new Headers(headers), bodyUsed: false })
    this._text = typeof body === "string" ? body : new TextDecoder().decode(body)
    this._bytes = bytes
  }
  async text() { this.bodyUsed = true; return this._text }
  async json() { return JSON.parse(await this.text()) }
  async arrayBuffer() {
    this.bodyUsed = true
    if (this._bytes === undefined) return new TextEncoder().encode(this._text).slice().buffer
    return Uint8Array.from(atob(this._bytes), (c) => c.charCodeAt(0)).buffer
  }
}
async function fetch(url, { method = "GET", headers = {}, body, signal } = {}) {
  signal?.throwIfAborted()
  if (body instanceof URLSearchParams) {
    headers = { "content-type": "application/x-www-form-urlencoded", ...headers }
    body = String(body)
  } else if (body !== undefined && body !== null && typeof body !== "string") throw new TypeError("a body is text or URLSearchParams")
  const args = { url: String(url), method: method.toUpperCase(), headers: Object.fromEntries(new Headers(headers).entries()), body: body ?? undefined }
  const asked = __rt.sct.call("net.fetch", args)
  const answer = await (signal
    ? Promise.race([asked, new Promise((_, reject) => signal.addEventListener("abort", () => reject(signal.reason), { once: true }))])
    : asked)
  return new Response(answer.text, { status: answer.status, headers: answer.headers, url: answer.url, bytes: answer.bytes })
}
