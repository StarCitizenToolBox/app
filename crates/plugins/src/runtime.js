// Runs before the plugin in its sandbox: gives it `sct` and calls
// its handlers. Nothing here is trusted; what a plugin
// may do is decided natively, at `__call`.
const __rt = (() => {
  const pending = new Map()
  const listeners = new Map()
  /** Who hears what the plugin's other scripts post, and what came before anybody did. */
  const messages = new Set()
  const kept = []
  let subscriptions = 0
  let calls = 0
  let worker
  let language = JSON.parse(__language)

  const failed = (error) => __error(error instanceof Error ? String(error.stack || error) : String(error))

  const sct = {
    info: JSON.parse(__info),
    locale: () => language.locale,
    direction: () => language.direction,
    format: (kind, value, options) => __format(language.locale, kind, Number(value), JSON.stringify(options || {})),
    t(key, values) {
      for (const [locale, messages] of language.messages) {
        let message = messages[key]
        if (message === undefined) continue
        if (typeof message !== "string") {
          message = message[__plural(locale, Number(values && values.count))] ?? message.other ?? key
        }
        if (!values) return message
        return message.replace(/\{([A-Za-z0-9_]+)\}/g, (all, name) => {
          const value = values[name]
          return value === undefined ? all : typeof value === "number" ? __format(language.locale, "number", value, "{}") : String(value)
        })
      }
      return key
    },
    call(op, args, progress) {
      return new Promise((resolve, reject) => {
        const id = ++calls
        pending.set(id, { resolve, reject, progress })
        __call(id, String(op), JSON.stringify(args === undefined ? null : args))
      })
    },
    /** Returns what ends it. Why it couldn't start is written down. */
    listen(name, handler, options = null, wrong) {
      if (name === "message") {
        messages.add(handler)
        const early = kept.splice(0)
        if (early.length) Promise.resolve().then(() => run(handler, early))
        return () => void messages.delete(handler)
      }
      const id = ++subscriptions
      listeners.set(id, handler)
      const started = sct.call("events.on", { id, name, options }).then(
        () => true,
        (error) => {
          listeners.delete(id)
          if (wrong) run(wrong, error)
          else __error(`listen(${JSON.stringify(name)}): ${error.kind}: ${error.message}`)
        },
      )
      return () => {
        // Not before it began: the app works on both at once.
        if (listeners.delete(id)) started.then((on) => on && sct.call("events.off", { id })).catch(failed)
      }
    },
  }

  /** Errors of handlers are written down; the plugin goes on. */
  function run(f, ...args) {
    try {
      const result = f(...args)
      if (result && typeof result.then === "function") result.then(undefined, failed)
      return result
    } catch (error) {
      failed(error)
    }
  }

  const receive = {
    done({ id, ok, value, kind }) {
      const call = pending.get(id)
      if (!call) return
      pending.delete(id)
      if (ok) call.resolve(value)
      else call.reject(Object.assign(new Error(value), { name: "HostError", kind }))
    },
    press({ handler, args }) {
      // Two presses at once: the second sees what the first changed.
      __ui.settle()
      const f = __ui.handler(handler)
      if (f) run(f, ...args)
    },
    rows: ({ key, start, end }) => __ui.scrolled(key, start, end),
    size: ({ width, height }) => __ui.resize(width, height),
    progress({ id, data }) {
      const call = pending.get(id)
      if (call && call.progress) run(call.progress, data)
    },
    events({ lists }) {
      for (const { id, batch } of lists) {
        const handler = listeners.get(id)
        if (handler) run(handler, batch)
      }
    },
    input({ events }) {
      for (const { handler, event } of events) {
        __ui.settle()
        const f = __ui.handler(handler)
        if (f) run(f, event)
      }
    },
    frame({ time }) {
      __frame(time)
    },
    message(item) {
      const batch = [{ from: item.from, message: item.message }]
      if (!messages.size) return void (kept.length < 50 && kept.push(...batch))
      for (const handler of [...messages]) run(handler, batch)
    },
    locale(change) {
      language = change.language
      __ui.renew()
    },
    start() {},
    work({ trigger }) {
      // Not `run`: how it ends is the worker's result.
      new Promise((resolve) => resolve(worker(trigger))).then(
        () => __finished(""),
        (error) => __finished(error instanceof Error ? String(error.stack || error) : String(error)),
      )
    },
  }

  const { changes, settle, after, scrolled, mount, renew, resize, handler, forget, ...ui } = __ui
  sct.ui = ui
  sct.image = (asset) => __canvas.loadImage(asset)
  sct.bitmap = (width, height) => __canvas.createBitmap(width, height)

  return {
    sct,
    run,
    failed,
    entry(exports) {
      const own = exports && exports.default
      if (typeof own !== "function") throw new TypeError("the script's default export is neither a page nor a worker")
      const { info } = sct
      if (info.view && info.view !== "server") {
        if (info.size) __ui.resize(...info.size)
        __ui.mount(own)
      } else worker = own
      return {
        /** Everything that happened since the last turn; the new page comes back. */
        async turn(batch) {
          for (const item of JSON.parse(batch)) receive[item.type](item)
          // Comes back once every promise that could go on did.
          await __settle()
          if (worker) return ""
          __ui.forget()
          let page = __ui.changes()
          // What an effect sets belongs to the same turn.
          for (let round = 0; __ui.after(); round++) {
            if (round > 50) throw new Error("effects change the page again and again")
            await __settle()
            const more = __ui.changes()
            if (more) page = page ? `${page.slice(0, -1)},${more.slice(1)}` : more
          }
          __canvas.flush(failed)
          return page
        },
      }
    },
  }
})()
const sct = __rt.sct
