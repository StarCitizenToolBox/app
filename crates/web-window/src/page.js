// In every page, before its own scripts. What the program sends arrives in
// `__sctoolbox`; `ipc` is the way back, which only ever says that the page or
// its address is a new one.
(() => {
  'use strict'
  // On Windows also in frames.
  if (window.top !== window || !/^https?:$/.test(location.protocol)) return

  // ---- Words

  const words = new Map()
  const SKIPPED = new Set(['SCRIPT', 'STYLE', 'NOSCRIPT', 'IMG', 'SVG', 'MAT-ICON', 'TEXTAREA', 'CODE', 'PRE'])
  const TIMES = new Set(['RELATIVE-TIME', 'TIME-AGO'])
  // Names on the game's own site have several parts.
  const inParts = /(^|\.)robertsspaceindustries\.com$/.test(location.hostname)

  const spaced = (text) => text.replace(/\s+/g, ' ').trim()

  function meaning(text) {
    const source = spaced(text)
    const key = source.toLowerCase()
    const found = words.get(key)
    if (found !== undefined || !inParts) return found ?? source
    if (source.includes(' - ')) {
      const upgrade = /^upgrade - (.+?) to (.+?)(?: (standard|warbond) edition)?$/.exec(key)
      if (upgrade && key.endsWith('edition')) {
        const from = upgrade[1].replace(/ (standard|warbond) edition$/, '')
        return `升级包 ${meaning(from)} 到 ${meaning(upgrade[2])} ${upgrade[3] === 'warbond' ? '战争债券版' : '标准版'}`
      }
      return source.split(' - ').map(meaning).join(' - ')
    }
    const starter = /^(.+) starter pack(?:age)?$/.exec(key)
    if (starter) return `${meaning(starter[1])} 新手包`
    if (key.startsWith('the ')) return words.get(key.slice(4)) ?? source
    if (key.startsWith('- ')) return words.has(key.slice(2)) ? `- ${words.get(key.slice(2))}` : source
    return source
  }

  /** The text with other words, or `null` where it stays as it is. */
  function translated(text) {
    const source = spaced(text ?? '')
    if (!source) return null
    const result = meaning(source)
    if (result === source) return null
    return /^\s*/.exec(text)[0] + result + /\s*$/.exec(text)[0]
  }

  function translateText(node) {
    const result = translated(node.data)
    if (result !== null) node.data = result
  }

  function translateField(field) {
    const name = field.type === 'button' || field.type === 'submit' ? 'value' : 'placeholder'
    const result = translated(field[name])
    if (result !== null) field[name] = result
  }

  function translateTime(element) {
    const seconds = (Date.parse(element.getAttribute('datetime')) - Date.now()) / 1000
    if (!Number.isFinite(seconds)) return
    const units = [['year', 31536000], ['month', 2592000], ['day', 86400], ['hour', 3600], ['minute', 60], ['second', 1]]
    const [unit, size] = units.find(([, size]) => Math.abs(seconds) >= size) ?? units.at(-1)
    const text = new Intl.RelativeTimeFormat('zh-CN', { numeric: 'auto' }).format(Math.round(seconds / size), unit)
    if (element.textContent !== text) element.textContent = text
  }

  const isSkipped = (element) =>
    SKIPPED.has(element.tagName.toUpperCase()) || element.isContentEditable || element.classList.contains('css-truncate')

  function translate(node) {
    if (node.nodeType === Node.TEXT_NODE) return translateText(node)
    if (node.nodeType !== Node.ELEMENT_NODE) return
    if (node.tagName === 'TEXTAREA') return translateField(node)
    if (isSkipped(node)) return
    if (TIMES.has(node.tagName)) return translateTime(node)
    if (node.tagName === 'INPUT') return translateField(node)
    for (const child of node.childNodes) translate(child)
  }

  const isBelowSkipped = (node) => {
    for (let element = node.parentElement; element; element = element.parentElement) {
      if (isSkipped(element)) return true
    }
    return false
  }

  const observer = new MutationObserver((changes) => {
    for (const change of changes) {
      if (isBelowSkipped(change.target) || (change.target.nodeType === Node.ELEMENT_NODE && isSkipped(change.target))) continue
      if (change.type === 'characterData') translateText(change.target)
      for (const node of change.addedNodes) translate(node)
    }
  })

  let watches = false
  function learn(more) {
    words.clear()
    for (const [word, result] of Object.entries(more)) words.set(word, result)
    if (!words.size || !document.body) return
    translate(document.body)
    if (watches) return
    watches = true
    observer.observe(document.body, { subtree: true, childList: true, characterData: true })
  }

  // ---- The bar above the page

  // Not in the page's own tree and without markup: its styles, its policies and
  // whatever draws it have nothing to do with the bar.
  const STYLE = `
    :host { all: initial; position: fixed; top: 8px; left: 50%; transform: translateX(-50%); z-index: 2147483647; }
    .bar { display: flex; align-items: center; gap: 2px; height: 36px; padding: 0 8px; box-sizing: border-box;
      border-radius: 8px; border: 1px solid rgba(10, 49, 66, .8); background: rgba(19, 36, 49, .95);
      backdrop-filter: blur(12px); box-shadow: 0 2px 12px rgba(0, 0, 0, .4); user-select: none; }
    button { display: flex; align-items: center; justify-content: center; width: 32px; height: 28px; padding: 0;
      border: 0; border-radius: 4px; background: transparent; color: rgba(255, 255, 255, .85); cursor: pointer;
      transition: background .15s ease, transform .15s ease; }
    button:hover:enabled { background: rgba(10, 49, 66, .9); color: #fff; }
    button:active:enabled { transform: scale(.95); }
    button:focus-visible { outline: 2px solid rgba(255, 255, 255, .8); outline-offset: -2px; }
    button:disabled { opacity: .35; cursor: default; }
    svg { width: 16px; height: 16px; fill: none; stroke: currentColor; stroke-width: 1.5; stroke-linecap: round;
      stroke-linejoin: round; }
    .mark { width: 18px; height: 18px; margin-left: 8px; flex: none; }
    .busy { box-sizing: border-box; border: 2px solid rgba(255, 255, 255, .16); border-top-color: rgba(255, 255, 255, .92);
      border-radius: 50%; animation: turn .8s linear infinite; }
    img { object-fit: cover; border-radius: 4px; }
    .url { width: 260px; height: 26px; margin-left: 4px; padding: 0 10px; box-sizing: border-box; line-height: 24px;
      border: 1px solid rgba(10, 49, 66, .6); border-radius: 4px; background: rgba(0, 0, 0, .25);
      color: rgba(255, 255, 255, .9); font: 12px/24px 'Segoe UI', system-ui, sans-serif; overflow: hidden;
      text-overflow: ellipsis; white-space: nowrap; user-select: text; }
    [hidden] { display: none; }
    @keyframes turn { to { transform: rotate(360deg); } }
    @media (prefers-reduced-motion: reduce) { .busy { animation-duration: 4s; } }
    @media print { :host { display: none; } }`

  let bar = null

  function button(path, press) {
    const button = document.createElement('button')
    const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg')
    const line = document.createElementNS('http://www.w3.org/2000/svg', 'path')
    svg.setAttribute('viewBox', '0 0 16 16')
    line.setAttribute('d', path)
    svg.append(line)
    button.append(svg)
    button.addEventListener('click', press)
    return button
  }

  function makeBar() {
    const host = document.createElement('sctoolbox-bar')
    const root = host.attachShadow({ mode: 'closed' })
    const style = new CSSStyleSheet()
    style.replaceSync(STYLE)
    root.adoptedStyleSheets = [style]
    const row = document.createElement('div')
    row.className = 'bar'
    const back = button('M10 12L6 8L10 4', () => history.back())
    const forward = button('M6 4L10 8L6 12', () => history.forward())
    const reload = button('M13.5 8A5.5 5.5 0 1 1 12.8 5.4M10.5 5.5H13V3', () => location.reload())
    const busy = document.createElement('div')
    busy.className = 'mark busy'
    const icon = document.createElement('img')
    icon.className = 'mark'
    icon.alt = ''
    icon.hidden = true
    icon.addEventListener('load', () => { icon.hidden = !busy.hidden })
    icon.addEventListener('error', () => { icon.hidden = true })
    const url = document.createElement('div')
    url.className = 'url'
    row.append(back, forward, reload, busy, icon, url)
    root.append(row)
    return { host, back, forward, reload, busy, icon, url }
  }

  function show(state) {
    if (!document.documentElement) return
    bar ??= makeBar()
    if (!bar.host.isConnected) document.documentElement.append(bar.host)
    for (const name of ['back', 'forward', 'reload']) {
      bar[name].title = state.texts[name]
      bar[name].setAttribute('aria-label', state.texts[name])
    }
    bar.back.disabled = !state.back
    bar.forward.disabled = !state.forward
    bar.url.textContent = bar.url.title = location.href
    bar.busy.hidden = !state.loading
    if (state.loading) {
      bar.icon.hidden = true
      return
    }
    const link = document.querySelector('link[rel~="icon"], link[rel="apple-touch-icon"]')
    const source = link?.href || `${location.origin}/favicon.ico`
    if (bar.icon.src !== source) bar.icon.src = source
    else bar.icon.hidden = !bar.icon.complete || !bar.icon.naturalWidth
  }

  Object.defineProperty(window, '__sctoolbox', { value: Object.freeze({ learn, show }) })

  // ---- When

  // A page that asks whether a person is there is left alone.
  const isChallenge = () =>
    window._cf_chl_opt !== undefined || document.querySelector('script[src*="/cdn-cgi/challenge-platform/h/"]') !== null

  let told = null
  const tell = () => {
    if (told === location.href || isChallenge()) return
    told = location.href
    window.ipc.postMessage('ready')
  }

  // Frameworks first compare the page with what they would draw: not before
  // that. Where pictures take forever, it doesn't wait for them.
  let started = false
  const start = () => {
    if (started) return
    started = true
    setTimeout(() => {
      tell()
      // Pages that change their address without loading another.
      setInterval(tell, 500)
    }, 100)
  }
  addEventListener('load', start)
  addEventListener('DOMContentLoaded', () => setTimeout(start, 4000))
})()
