const { CanvasGradient, CanvasRenderingContext2D, ImageBitmap, Path2D } = __canvas
/** What a package finds by this name. Its own additions stay on the object. */
const globalThis = {
  AbortController, AbortSignal, Array, ArrayBuffer, BigInt, Boolean, CanvasGradient, CanvasRenderingContext2D, CustomEvent, DOMException, DataView, Date,
  Error, Event, EventTarget, Float32Array, Float64Array, Headers, ImageBitmap, Int16Array, Int32Array, Int8Array,
  JSON, Map, Math, Number, Object, Path2D, Promise, RangeError, RegExp, Response, Set, String, SyntaxError, TextDecoder,
  TextEncoder, TypeError, URL, URLSearchParams, Uint16Array, Uint32Array, Uint8Array, Uint8ClampedArray, WeakMap, WeakSet, atob, btoa,
  cancelAnimationFrame, clearInterval, clearTimeout, console, crypto, decodeURIComponent, encodeURIComponent, fetch, isFinite, isNaN,
  parseFloat, parseInt, performance, queueMicrotask, requestAnimationFrame, setInterval, setTimeout, structuredClone,
  get globalThis() { return globalThis },
}
