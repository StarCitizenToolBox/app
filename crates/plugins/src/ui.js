// The page: components are functions that return plain values, and become a tree
// that is kept between turns. Of a new outcome only what differs goes to the
// app, as the changes `tree.rs` reads:
//   ["n", id, kind, props, owner]   a new node
//   ["p", id, props]                properties that changed; null takes one away
//   ["k", id, [ids]]                its children; who is in no list is gone
//
// The engine allows no circular values: where an object is stored in another or
// in an array, it follows everything below to make sure. Maps, sets and functions
// end that, so a fiber (a component's place in the tree, with its state) is only
// ever held by those.
const __ui = (() => {
  /** A component that sets its own state while it is drawn ends here. */
  const ROUNDS = 50
  /** Rows made beyond the visible ones, so that scrolling has some. */
  const BEYOND = 12
  const DEPTH = 200
  const ORDER = "hooks must run in the same order every time, never in an if or a loop"
  /** The engine has no symbols of our own. */
  const Fragment = { fragment: true }

  let ids = 0, numbers = 0
  /** Handlers by their number. Those of what just went stay for two turns: a press may be on its way. */
  const handlers = new Map()
  let gone = [[], [], []]
  let ops = []
  const dirty = new Set(), reshaped = new Set(), sized = new Set(), lists = new Map(), seen = new Map()
  let effects = new Set()
  let top, current, at = 0
  let size = { width: 640, height: 480 }
  const told = new Set()

  const warn = (text) => {
    if (told.has(text) || told.size > 200) return
    told.add(text)
    console.warn(text)
  }

  const root = { t: "page", id: 0, up: () => undefined, kids: new Map(), sent: {}, list: "", depth: 0 }

  function owner(fiber) {
    for (let up = fiber; up; up = up.up()) if (typeof up.t === "function") return up.t.label || up.t.name || "component"
    return ""
  }
  function trail(fiber) {
    const names = []
    for (let up = fiber; up; up = up.up()) if (typeof up.t === "function") names.unshift(up.t.label || up.t.name || "component")
    return names.join(" › ")
  }
  function host(fiber) {
    while (fiber.id === undefined) fiber = fiber.up()
    return fiber
  }

  const empty = (child) => child === null || child === undefined || typeof child === "boolean"
  const keyOf = (node) => node.k ?? (node.p && node.p.key) ?? undefined
  const words = (child) => ({ t: "text", p: { value: String(child) }, c: [] })

  function same(a, b) {
    if (a === b) return true
    if (typeof a !== "object" || typeof b !== "object" || !a || !b) return a !== a && b !== b
    if (Array.isArray(a) !== Array.isArray(b)) return false
    const names = Object.keys(a)
    if (names.length !== Object.keys(b).length) return false
    for (const name of names) if (!same(a[name], b[name])) return false
    return true
  }
  /** As `memo` compares: one level deep. */
  function alike(a, b) {
    const names = Object.keys(a)
    if (names.length !== Object.keys(b).length) return false
    for (const name of names) if (!Object.is(a[name], b[name])) return false
    return true
  }

  /**
   * Gives a fiber what is in it now: whatever may stand between tags. Most of the
   * time these are the same components with other values, which `follow` sees on
   * the way; only otherwise is it worked out who is who.
   */
  function kids(fiber, children) {
    if (!follow(fiber, children)) rearrange(fiber, children)
  }

  function follow(fiber, children) {
    const { kids } = fiber
    let n = 0
    // `i`: where it is in what it is in. The place is only needed without a key.
    const walk = (child, place, i) => {
      if (empty(child)) return true
      if (Array.isArray(child)) {
        const inside = i === undefined ? place : `${place}.${i}`
        for (let k = 0; k < child.length; k++) if (!walk(child[k], inside, k)) return false
        return true
      }
      const kid = kids.get(n++)
      if (!kid) return false
      const plain = typeof child !== "object", key = plain ? undefined : keyOf(child)
      if (kid.t !== (plain ? "text" : child.t) || kid.key !== key) return false
      if (key === undefined && kid.at !== (i === undefined ? place : `${place}.${i}`)) return false
      if (!plain) update(kid, child)
      else if (kid.node.p.value !== String(child)) update(kid, words(child))
      return true
    }
    return walk(children, "") && n === kids.size
  }

  function rearrange(fiber, children) {
    // Each keeps the place it was written at, also when another before it is
    // missing at times: `{busy && <busy />}`.
    const before = fiber.kids, next = new Map()
    // For a first and only child, most of the time, neither is needed.
    let old, slots
    if (before.size) {
      old = new Map()
      for (const kid of before.values()) old.set(kid.slot, kid)
    }
    const place = (child, at) => {
      if (empty(child)) return
      if (Array.isArray(child)) return child.forEach((inner, i) => place(inner, `${at}.${i}`))
      const node = typeof child === "object" ? child : words(child), i = next.size
      if (node.t === undefined) throw new TypeError(`that is no component: ${JSON.stringify(node)?.slice(0, 80)}`)
      const key = keyOf(node)
      let slot = key === undefined ? at : `k${key}`
      if (i > 0) {
        slots ??= new Set([next.get(0).slot])
        if (slots.has(slot)) {
          warn(`${trail(fiber)}: two children with the key ${JSON.stringify(key)}`)
          slot = `${i}:${slot}`
        }
        slots.add(slot)
      }
      const was = old && old.get(slot)
      if (was && was.t === node.t) {
        Object.assign(was, { key, at })
        next.set(i, was)
        old.delete(slot)
        return update(was, node)
      }
      const kid = { t: node.t, key, at, slot, up: () => fiber, depth: fiber.depth + 1, kids: new Map(), alive: true }
      next.set(i, kid)
      if (kid.depth > DEPTH) throw new RangeError("the page is nested without end")
      create(kid, node)
    }
    try {
      place(children, "")
    } catch (error) {
      const stay = new Set(before.values())
      for (const kid of next.values()) if (!stay.has(kid)) unmount(kid)
      throw error
    }
    fiber.kids = next
    if (old) for (const kid of old.values()) unmount(kid)
    reshaped.add(host(fiber))
  }

  function create(fiber, node) {
    fiber.node = node
    if (typeof fiber.t === "function") {
      fiber.hooks = new Map()
      return render(fiber)
    }
    if (typeof fiber.t !== "string") return kids(fiber, node.p.children)
    fiber.id = ++ids
    fiber.list = ""
    fiber.numbers = {}
    fiber.sent = {}
    fiber.count = 0
    ops.push(["n", fiber.id, fiber.t, wire(fiber, node) ?? {}, owner(fiber)])
    kids(fiber, inner(fiber, node))
  }

  function update(fiber, node) {
    const before = fiber.node
    if (before === node) return
    fiber.node = node
    if (typeof fiber.t === "function") {
      if (!fiber.t.keeps || !fiber.t.keeps(before.p, node.p)) render(fiber)
      return
    }
    if (typeof fiber.t !== "string") return kids(fiber, node.p.children)
    const changed = wire(fiber, node)
    if (changed) ops.push(["p", fiber.id, changed])
    kids(fiber, inner(fiber, node))
  }

  function unmount(fiber) {
    fiber.alive = false
    dirty.delete(fiber)
    sized.delete(fiber)
    if (fiber.hooks) for (const hook of fiber.hooks.values()) if (hook.clean) tidy(hook)
    if (fiber.numbers) gone[2].push(...Object.values(fiber.numbers))
    if (fiber.canvas) fiber.canvas._close()
    if (fiber.t === "list" && lists.get(fiber.node.p.key) === fiber) {
      lists.delete(fiber.node.p.key)
      seen.delete(fiber.node.p.key)
    }
    for (const kid of fiber.kids.values()) unmount(kid)
  }

  function render(fiber) {
    const before = current, place = at
    current = fiber
    at = 0
    dirty.delete(fiber)
    try {
      const out = fiber.t(fiber.node.p)
      if (fiber.drawn && at !== fiber.hooks.size) throw new Error(ORDER)
      fiber.drawn = true
      kids(fiber, out)
    } catch (error) {
      // The rest of the page goes on, and this may be well again next time.
      const where = trail(fiber).split(" › ").slice(-6).join(" › ")
      __rt.failed(`in ${where}: ${error instanceof Error ? error.stack || error : error}`)
      kids(fiber, { t: "callout", k: "error", p: { tone: "bad", title: where, text: String(error) }, c: [] })
    } finally {
      current = before
      at = place
    }
  }

  /**
   * What the app doesn't know yet of a node's properties; null takes one away.
   * Handlers are numbers that stay.
   */
  function wire(fiber, node) {
    let p = node.p
    if (node.t === "canvas") {
      fiber.canvas ??= new __canvas.Canvas()
      p = __canvas.node(fiber.canvas, p)
    }
    if (node.t === "list") {
      const { row, rowHeight, ...rest } = p
      const count = Math.max(0, p.count | 0)
      const heights = typeof rowHeight === "function" ? Array.from({ length: count }, (_, i) => rowHeight(i)) : rowHeight
      p = { ...rest, count, heights, first: near(p)[0] }
    }
    const { sent } = fiber
    let changed, count = 0
    for (const name in p) {
      let value = p[name]
      if (value === undefined || value === null || name === "actions") continue
      if (typeof value === "function") {
        const number = (fiber.numbers[name] ??= ++numbers)
        handlers.set(number, value)
        value = number
      }
      count++
      const known = sent[name]
      if (same(value, known)) continue
      if (known === undefined) fiber.count++
      sent[name] = value
      changed ??= {}
      changed[name] = value
    }
    if (count !== fiber.count) {
      for (const name of Object.keys(sent)) {
        if (p[name] !== undefined && p[name] !== null) continue
        delete sent[name]
        changed ??= {}
        changed[name] = null
      }
      fiber.count = count
    }
    return changed
  }

  /** The rows of a list that are made: those in sight and some around them. */
  function near(p) {
    const [start, end] = seen.get(p.key) ?? [0, 24]
    const count = Math.max(0, p.count | 0)
    return [Math.max(0, Math.min(start, count) - BEYOND), Math.min(count, end + BEYOND)]
  }

  function inner(fiber, node) {
    if (node.t === "list") {
      const { p } = node, [first, last] = near(p)
      lists.set(p.key, fiber)
      const rows = []
      for (let i = first; i < last; i++) {
        const made = p.row(i)
        if (empty(made) || typeof made !== "object" || Array.isArray(made)) throw new TypeError(`${trail(fiber)}: a row of a list is one component`)
        rows.push(keyOf(made) === undefined ? { ...made, k: i } : made)
      }
      return rows
    }
    // A dialog's buttons are components like all others, under one of their own.
    return node.p.actions ? [node.c, { t: "actions", k: "actions", p: {}, c: node.p.actions }] : node.c
  }

  function scrolled(key, start, end) {
    seen.set(key, [start, end])
    const list = lists.get(key)
    if (list) dirty.add(list)
  }

  function redraw(fiber) {
    if (fiber.hooks) return render(fiber)
    dirty.delete(fiber)
    // A list: the same values, other rows.
    update(fiber, { ...fiber.node })
  }

  /** Draws what changed its state. */
  function settle() {
    for (let round = 0; dirty.size; round++) {
      if (round > ROUNDS + DEPTH) {
        let where = ""
        for (const fiber of dirty) where = trail(fiber)
        dirty.clear()
        throw new Error(`${where} changes its own state again and again while it is drawn`)
      }
      // From the top: what is below may be drawn with it, or gone.
      let top = Infinity
      for (const fiber of dirty) top = Math.min(top, fiber.depth)
      for (const fiber of new Set(dirty)) {
        if (fiber.depth !== top || !dirty.has(fiber)) continue
        if (fiber.alive) redraw(fiber)
        else dirty.delete(fiber)
      }
    }
  }

  /** The changes since the last time, or "". */
  function changes() {
    settle()
    for (const fiber of reshaped) {
      if (fiber !== root && !fiber.alive) continue
      const children = []
      const collect = (kid) => (kid.id === undefined ? kid.kids.forEach((below) => collect(below)) : children.push(kid.id))
      fiber.kids.forEach((kid) => collect(kid))
      const list = children.join()
      if (list === fiber.list) continue
      fiber.list = list
      ops.push(["k", fiber.id, children])
    }
    reshaped.clear()
    if (!ops.length) return ""
    const out = JSON.stringify(ops)
    ops = []
    return out
  }

  function tidy(hook) {
    const { clean } = hook
    hook.clean = undefined
    __rt.run(clean)
  }
  /** Runs what waited for the page to be made; whether there was any. */
  function after() {
    const due = effects
    effects = new Set()
    for (const effect of due) effect()
    return due.size > 0
  }

  function hook(make) {
    if (!current) throw new Error("hooks only work while a component is drawn")
    const { hooks, drawn } = current, i = at++
    if (!hooks.has(i)) {
      if (drawn) throw new Error(ORDER)
      hooks.set(i, make(current))
    }
    return hooks.get(i)
  }
  const moved = (before, now) => !before || !now || before.length !== now.length || now.some((value, i) => !Object.is(value, before[i]))

  const hooks = {
    useState(first) {
      const own = hook((fiber) => {
        const state = { value: typeof first === "function" ? first() : first }
        state.set = (next) => {
          const value = typeof next === "function" ? next(state.value) : next
          if (Object.is(value, state.value)) return
          state.value = value
          if (fiber.alive) dirty.add(fiber)
        }
        return state
      })
      return [own.value, own.set]
    },
    useRef: (first) => hook(() => ({ current: first })),
    useMemo(make, needs) {
      const own = hook(() => ({}))
      if (moved(own.needs, needs)) Object.assign(own, { value: make(), needs })
      return own.value
    },
    useCallback: (f, needs) => hooks.useMemo(() => f, needs),
    useEffect(effect, needs) {
      const fiber = current, own = hook(() => ({}))
      if (!moved(own.needs, needs)) return
      Object.assign(own, { effect, needs })
      effects.add(() => {
        if (!fiber.alive) return
        if (own.clean) tidy(own)
        const clean = __rt.run(own.effect)
        if (typeof clean === "function") own.clean = clean
      })
    },
    /** The room the page has, in points. */
    useSize() {
      sized.add(current)
      hook(() => ({}))
      return size
    },
  }

  return {
    ...hooks,
    Fragment,
    memo(component, keeps = alike) {
      const kept = (props) => component(props)
      return Object.assign(kept, { keeps, label: component.label || component.name })
    },
    changes, settle, after, scrolled,
    mount(component) {
      top = { t: component, up: () => root, depth: 1, kids: new Map(), alive: true, hooks: new Map(), node: { t: component, p: {} } }
      root.kids.set(0, top)
      dirty.add(top)
    },
    /** All of it once more, also what `memo` and equal elements keep. */
    renew() {
      const every = (fiber) => {
        if (fiber.hooks) dirty.add(fiber)
        fiber.kids.forEach((kid) => every(kid))
      }
      every(root)
    },
    resize(width, height) {
      if (size.width === width && size.height === height) return
      size = { width, height }
      for (const fiber of sized) dirty.add(fiber)
    },
    handler: (number) => handlers.get(number),
    /** Once a turn: forgets the handlers of what went two turns ago. */
    forget() {
      for (const number of gone.shift()) handlers.delete(number)
      gone.push([])
    },
  }
})()
