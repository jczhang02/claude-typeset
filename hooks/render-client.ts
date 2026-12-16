import type { EngineInterface, PluginOptions } from 'claude-code'

import { forgetRenderer, renderer } from './binary'
import { printable, type MathRef, type Picture, type PictureState } from './layout'

// A mermaid block's source for the renderer to draw as a tree (mermaid-text).
export type DiagramRef = { latex: string; display: true; kind: 'diagram' }
// The tree drawn: one string per terminal row, its widest row in cells.
export type Drawing = { lines: string[]; columns: number }
export type DiagramState = Drawing | { error: string; isBackend?: boolean } | 'pending'
type Ref = MathRef | DiagramRef

// The one place that runs the renderer (typeset-render, the Rust program in
// renderer/, one run per batch; binary.ts finds or downloads it). A draw asks `lookup` for each formula and gets
// what is ready now; what is missing is queued, with the drawn site (the
// message's requestId) noted as waiting for it. A worker the session starts
// (`runWorker`) sends the queue in batched calls a moment later; when a batch
// lands, only the sites that waited for one of its formulas are drawn again
// (each reads its member of the `redraw` state family while drawing, and a
// write to it redraws that site alone). A formula that is ready or failed is
// never asked for again, so a redraw that finds everything ready starts no
// work and no further redraw. `prefetch` queues a formula no site waits for
// yet (the streaming prerender), so it is cached by the time it is drawn:
// such formulas gather for up to PREFETCH_MS, so a streaming reply costs a
// few backend calls and not one per formula, and `flush` sends them at once
// when their block has ended (its draw comes next).
//
// A ```tikz block goes the same way, as a ref of kind 'tikz': asked for at
// the width it is drawn in (a TeX run takes far longer than a formula), and
// sent in a call of its own, so formulas never wait for it. So does a
// formula that needs TeX: the renderer answers it as deferred (the option
// deferTex, see renderer/src/protocol.rs), so the RaTeX formulas of its
// batch land at once; it stays pending, its sites still waiting, and goes
// again in a TeX call of its own. TeX calls run beside the formula calls,
// one at a time. A renderer that knows no deferTex answers every formula
// in the one call, as before. A mermaid tree
// (a mindmap, or a flowchart that may be a tree) is a ref of kind
// 'diagram': asked for as a formula is (whole first, then at the width it
// is drawn in when wider), answered as lines of text, and kept apart from
// the colour and cell size, which do not change it.
//
// The engine allows `$` only as `$.noun.event(...)` at a call site and as an
// argument to a function like these, never kept in a variable, so the worker
// holds the session's `$` as its own parameter for the life of the module.

export type Settings = {
  enabled: boolean
  foreground: string // 'auto' or '#rrggbb'
  cell: string // 'auto' or 'WxH'
  baseline: number
  ptPx: number | 'auto' // 'auto': the renderer sizes formulas to the cell height
  minShrink: number
  thicken: number // alpha a drawn as 1 - (1 - a)^thicken: firmer strokes
  promptHint: boolean
  packages: string[] // extra TeX Live packages, for the TeX fallback
  macros: string // the user's own definitions, for every engine
  cjkFont: string // a font file for CJK text ('' finds one)
  diagramColor: boolean
  texFallback: boolean // formulas RaTeX refuses go to TeX Live, when installed
}

// The TeX tools typeset-render --check found.
export type TexTools = { latex: boolean; dvipng: boolean; dvips: boolean; gs: boolean; tikzCd: boolean; works?: boolean | null }

export type Health = {
  ok: boolean
  version?: string
  engine?: string
  cjkFont?: string | null
  texFallback?: boolean
  tex?: TexTools
  cell?: { width: number; height: number }
  fg?: string
  problems: string[]
}

export type Stats = {
  pictures: number
  failed: number
  pending: number
  batches: number
  backendDown: string | undefined
  fg: string | undefined
  cell: string | undefined
  errors: { latex: string; error: string }[]
}

type Failure = { error: string; isBackend?: boolean }
type Result = Picture | Drawing | Failure
type State = Result | 'pending'
// eager: a draw waits for it (sent after COALESCE_MS), else a prefetch.
// tex: the renderer deferred it to TeX, saying why RaTeX refused it.
type Job = { key: string; ref: Ref; maxColumns: number; eager: boolean; tex?: { ratexError: string } }
type Answer = { cell?: { width: number; height: number }; fg?: string; results?: unknown[] }
// What one backend call came to: its answer, a failure (`transient`: worth
// asking again; `down`: the renderer cannot run at all), or 'split' when the answer
// was too big to come back whole.
type Outcome = { answer: Answer } | { failure: string; transient: boolean; down: boolean } | 'split'

export const DEFAULTS: Settings = {
  enabled: true,
  foreground: 'auto',
  cell: 'auto',
  baseline: 0.773,
  ptPx: 'auto',
  minShrink: 0.8,
  thicken: 1.8,
  promptHint: true,
  packages: [],
  macros: '',
  cjkFont: '',
  diagramColor: true,
  texFallback: true,
}

const REDRAW = { plugin: 'typeset', key: 'redraw' } as const

const MAX_COLUMNS = 255 // widest Image the terminal draws (and the widest tree asked for)
const MAX_DIAGRAM_ROWS = 80
const COALESCE_MS = 30 // requests closer than this share one backend call
const PREFETCH_MS = 400 // prefetches gather this long (a draw's request or flush() ends the wait)
const BATCH_ITEMS = 16 // keeps one call well inside its time limit
const RUN_TIMEOUT_MS = 90_000
const MAX_PACKAGES = 64
const MAX_MACROS = 64 * 1024 // characters of the user's definitions, as the backend takes
const CHECK_TIMEOUT_MS = 15_000
const DETECT_TIMEOUT_MS = 5_000
const DETECT_MS = 5_000 // how often an 'auto' colour and cell size are looked up again
const DOWN_RECHECK_MS = 60_000 // how often a broken backend is checked again
const IDLE_AFTER_MS = 600_000 // no formula drawn this long: look up only every IDLE_DETECT_MS
const IDLE_DETECT_MS = 60_000
// Pictures kept: by count and by base64 size, least recently drawn first out.
// Far above what one session shows at once, so a redraw never evicts what it draws.
const CACHE_LIMIT = 6000
const CACHE_BYTES = 192 * 1024 * 1024
// The bounds in force: the defaults, or a test's (the undocumented option
// `cacheEntries`, which only the tests set).
const cacheLimits = { entries: CACHE_LIMIT, bytes: CACHE_BYTES }
// A formula drawn this many times and evicted each time stops being asked
// for (text instead): more formulas on screen than the cache holds must not
// turn into a render-and-redraw loop.
const RENDER_LIMIT = 3
// Asked again for a formula that failed for a passing reason (the renderer
// timed out or crashed, a TeX tool failed, a font's bitmap could not be
// made), not one TeX refused.
const RETRIES = 2
const ERROR_LOG = 20

let settings: Settings = DEFAULTS
let setupKey = '' // stands for the packages and macros: they change every picture
let resolvedFg: string | undefined
let resolvedCell: string | undefined
let backendDown: string | undefined
let problemHandler: (reason: string) => void = () => {}
let healthHandler: (health: Health) => void = () => {}
let batches = 0
let wake: (() => void) | undefined
// Ends the worker's gathering wait sooner: after `ms`, or at once for 0.
let hurry: ((ms: number) => void) | undefined
let isUrgent = false // flush() came while the worker was not gathering: its next gathering ends at once
let worker = 0 // the running worker's number; an older one stops
let isTexBusy = false // a TeX call (a tikz block, or formulas deferred to TeX) is running
let cacheBytes = 0

const cache = new Map<string, Result>()
const queue = new Map<string, Job>()
const inFlight = new Set<string>()
const retries = new Map<string, number>()
const renders = new Map<string, number>()
const errors: { latex: string; error: string }[] = []
// Which drawn sites wait for a queued formula, and how often each was asked to redraw.
const waiters = new Map<string, Set<string>>()
const redraws = new Map<string, number>()
let diagramsShown = false

function number(value: unknown, fallback: number, low: number, high: number): number {
  const n = typeof value === 'number' ? value : Number(value)

  return Number.isFinite(n) && n >= low && n <= high ? n : fallback
}

function readPtPx(value: unknown): number | 'auto' {
  const n = typeof value === 'string' && value.trim() === '' ? NaN : Number(value)

  return Number.isFinite(n) && n >= 1 && n <= 12 ? n : 'auto'
}

/**
 * The `packages` option: names split at commas, semicolons and white space,
 * or a list of names. The backend checks each name (and says which it
 * skipped in --check), so any word is passed on.
 */
function readPackages(value: unknown): string[] {
  const words = Array.isArray(value) ? value.filter((item): item is string => typeof item === 'string') : typeof value === 'string' ? value.split(/[\s,;]+/) : []
  const out: string[] = []
  for (const word of words) {
    const name = word.trim().slice(0, 64)
    if (name !== '' && !out.includes(name) && out.length < MAX_PACKAGES) out.push(name)
  }

  return out
}

/** A short stable hash (FNV-1a), for keys. */
function hash(text: string): string {
  let h = 0x811c9dc5
  for (let i = 0; i < text.length; i++) {
    h ^= text.charCodeAt(i)
    h = Math.imul(h, 0x01000193) >>> 0
  }

  return h.toString(36)
}

/** The manifest's userConfig values, checked, with defaults for anything off. */
export function readSettings(options: PluginOptions): Settings {
  const fg = String(options.foreground ?? 'auto').trim()
  const cell = String(options.cell ?? 'auto').trim()
  const macros = typeof options.macros === 'string' ? options.macros.replace(/\r\n?/g, '\n').trim() : ''

  return {
    enabled: options.enabled !== false,
    foreground: /^#[0-9a-fA-F]{6}$/.test(fg) ? fg.toLowerCase() : 'auto',
    cell: /^\d{1,3}x\d{1,3}$/.test(cell) ? cell : 'auto',
    baseline: number(options.baseline, DEFAULTS.baseline, 0.3, 0.95),
    ptPx: readPtPx(options.ptPx),
    minShrink: number(options.minShrink, DEFAULTS.minShrink, 0.3, 1),
    thicken: number(options.thicken, DEFAULTS.thicken, 1, 4),
    promptHint: options.promptHint !== false,
    packages: readPackages(options.packages),
    macros: macros.length <= MAX_MACROS ? macros : '',
    cjkFont: typeof options.cjkFont === 'string' ? options.cjkFont.trim().slice(0, 4096) : '',
    diagramColor: options.diagramColor !== false,
    texFallback: options.texFallback !== false,
  }
}

/** Takes the settings the module loaded with. */
export function configure(next: Settings, options: PluginOptions = {}) {
  settings = next
  setupKey =
    next.packages.length > 0 || next.macros !== '' || next.cjkFont !== '' || !next.texFallback
      ? hash(JSON.stringify([next.packages, next.macros, next.cjkFont, next.texFallback]))
      : ''
  const entries = Number(options.cacheEntries)
  cacheLimits.entries = Number.isInteger(entries) && entries >= 2 ? entries : CACHE_LIMIT
  forgetRenderer() // a reload looks for the program again (a build may have appeared)
}

/** Called once per backend failure, with the reason, when nothing can be drawn. */
export function onProblem(handler: (reason: string) => void) {
  problemHandler = handler
}

/** Called with every health check's answer, whoever ran it: the polling's too. */
export function onHealth(handler: (health: Health) => void) {
  healthHandler = handler
}

function isPicture(value: unknown): value is Picture {
  const p = value as Picture
  return (
    typeof p === 'object' &&
    p !== null &&
    typeof p.png === 'string' &&
    p.png.length > 0 &&
    Number.isInteger(p.columns) &&
    p.columns >= 1 &&
    p.columns <= MAX_COLUMNS &&
    Number.isInteger(p.rows) &&
    p.rows >= 1 &&
    p.rows <= MAX_COLUMNS &&
    Number.isInteger(p.textRow) &&
    p.textRow >= 0 &&
    p.textRow < p.rows
  )
}

function isDrawing(value: unknown): value is Drawing {
  const d = value as Drawing
  return (
    typeof d === 'object' &&
    d !== null &&
    Array.isArray(d.lines) &&
    d.lines.length >= 1 &&
    d.lines.length <= MAX_DIAGRAM_ROWS &&
    d.lines.every(line => typeof line === 'string' && line.length <= 4 * MAX_COLUMNS) &&
    Number.isInteger(d.columns) &&
    d.columns >= 1 &&
    d.columns <= MAX_COLUMNS
  )
}

/**
 * An item error the backend gives for a passing reason, not for the formula:
 * its own wording for one, at the start (a TeX error quotes the formula's
 * commands, `\timeout` among them, after a prefix).
 */
function isTransient(error: string): boolean {
  return /^(?:timeout:|renderer could not|(?:dvipng|dvips|Ghostscript) |no bitmap of the font )/.test(error)
}

function lastLine(text: string): string {
  return text.trim().split('\n').filter(Boolean).pop()?.slice(0, 300) ?? ''
}

const cellText = (cell: { width: number; height: number }) => `${cell.width}x${cell.height}`

/** The colour pictures are drawn in now: the setting, or what 'auto' resolved to. */
function currentFg(): string {
  return settings.foreground === 'auto' ? (resolvedFg ?? 'auto') : settings.foreground
}

function currentCell(): string {
  return settings.cell === 'auto' ? (resolvedCell ?? 'auto') : settings.cell
}

function optionsKey(): string {
  return [currentFg(), currentCell(), settings.baseline, settings.ptPx, settings.minShrink, settings.thicken, setupKey].join(',')
}

/**
 * Light or dark, as the colour formulas are drawn in says (light text: a
 * dark background); undefined while an 'auto' colour is not known yet.
 */
export function theme(): 'light' | 'dark' | undefined {
  const fg = currentFg()
  if (!/^#[0-9a-f]{6}$/i.test(fg)) return undefined
  const [r, g, b] = [1, 3, 5].map(at => parseInt(fg.slice(at, at + 2), 16) / 255) as [number, number, number]

  return 0.2126 * r + 0.7152 * g + 0.0722 * b > 0.5 ? 'dark' : 'light'
}

/** A diagram was drawn: a light/dark switch must redraw it, formulas or not. */
export function noteDiagram() {
  diagramsShown = true
  isDrawn = true
}

function keyOf(ref: Ref, maxColumns: number): string {
  if (ref.kind === 'diagram') return `diagram|${maxColumns}|${ref.latex}`

  return `${optionsKey()}|${maxColumns}|${ref.kind === 'tikz' ? 'T' : ref.display ? 'D' : 'I'}|${ref.latex}`
}

function sizeOf(result: Result): number {
  if ('png' in result) return result.png.length
  if ('lines' in result) return result.lines.reduce((sum, line) => sum + 2 * line.length, 64)

  return 64
}

function forget(key: string) {
  const old = cache.get(key)
  if (old === undefined) return
  cacheBytes -= sizeOf(old)
  cache.delete(key)
}

function remember(key: string, result: Result) {
  forget(key)
  cache.set(key, result)
  cacheBytes += sizeOf(result)
  while (cache.size > 1 && (cache.size > cacheLimits.entries || cacheBytes > cacheLimits.bytes)) {
    const oldest = cache.keys().next().value
    if (oldest === undefined) break
    forget(oldest)
  }
}

/** A cache hit, moved to the recent end (the cache is least recently used first out). */
function hit(key: string): Result | undefined {
  const found = cache.get(key)
  if (found !== undefined) {
    cache.delete(key)
    cache.set(key, found)
  }

  return found
}

function reportDown(reason: string) {
  if (backendDown !== undefined) return
  backendDown = reason
  problemHandler(reason)
}

/** Queues `ref`, or false when it was drawn and evicted too often to ask again. */
function enqueue(ref: Ref, maxColumns: number, eager = true): boolean {
  const key = keyOf(ref, maxColumns)
  if (inFlight.has(key)) return true
  const queued = queue.get(key)
  if (queued) {
    if (eager && !queued.eager) {
      queued.eager = true
      if (isSendable(queued)) hurry?.(COALESCE_MS)
    }

    return true
  }
  if ((renders.get(key) ?? 0) >= RENDER_LIMIT) return false
  queue.set(key, { key, ref, maxColumns, eager })
  wake?.()
  if (eager) hurry?.(COALESCE_MS)

  return true
}

// Set by every lookup, so the poller knows formulas are being drawn.
let isDrawn = false

const EVICTED: Failure = { error: 'more formulas on screen than the picture cache holds', isBackend: true }
// The same object for as long as the backend stays down, so a draw that
// compares what it drew with what is ready now sees no change.
let downFailure: Failure = { error: '', isBackend: true }

function waitFor(key: string, site: string | undefined) {
  if (site === undefined) return
  if (waiters.size > 4 * CACHE_LIMIT) waiters.clear()
  const sites = waiters.get(key)
  if (sites) sites.add(site)
  else waiters.set(key, new Set([site]))
}

/** Queues `key` (noting `site` as waiting for it): 'pending', or EVICTED when it may not be asked for again. */
function ask(ref: Ref, maxColumns: number, site: string | undefined): State {
  if (!enqueue(ref, maxColumns)) return EVICTED
  waitFor(keyOf(ref, maxColumns), site)

  return 'pending'
}

/**
 * What is ready for `ref` at `width` columns: a picture (a drawing for a
 * diagram), an error, or 'pending' (then queued for the worker, with `site`
 * noted as waiting for it). A picture wider than `width` is asked for again
 * at that width, so a long formula shrinks to fit (a tree cuts its long
 * labels). The same state comes back as the same object until it changes.
 */
export function lookup(ref: DiagramRef, width: number, site?: string): DiagramState
export function lookup(ref: MathRef, width: number, site?: string): PictureState
export function lookup(ref: Ref, width: number, site?: string): PictureState | DiagramState
export function lookup(ref: Ref, width: number, site?: string): State {
  isDrawn = true
  if (backendDown !== undefined) {
    if (downFailure.error !== backendDown) downFailure = { error: backendDown, isBackend: true }

    return downFailure
  }
  if (ref.kind === 'tikz') {
    const room = columnsFor(width)

    return hit(keyOf(ref, room)) ?? ask(ref, room, site)
  }
  const base = hit(keyOf(ref, MAX_COLUMNS))
  if (base === undefined) return ask(ref, MAX_COLUMNS, site)
  if ('error' in base || base.columns <= width) return base
  const fit = columnsFor(width)
  const narrow = hit(keyOf(ref, fit))
  if (narrow === undefined) return ask(ref, fit, site)

  return narrow
}

/**
 * Queues `ref` for `width` columns ahead of any draw (a formula seen closed
 * while the reply streams), so its picture is ready when the reply is drawn.
 * Nothing waits for it, so its landing redraws nothing.
 */
export function prefetch(ref: Ref, width: number) {
  if (backendDown !== undefined) return
  if (ref.kind === 'tikz') {
    if (!cache.has(keyOf(ref, columnsFor(width)))) enqueue(ref, columnsFor(width), false)

    return
  }
  const base = cache.get(keyOf(ref, MAX_COLUMNS))
  if (base === undefined) {
    enqueue(ref, MAX_COLUMNS, false)

    return
  }
  if ('error' in base || base.columns <= width) return
  const fit = columnsFor(width)
  if (!cache.has(keyOf(ref, fit))) enqueue(ref, fit, false)
}

/**
 * Sends the prefetched formulas now: the block they came from has ended,
 * and its draw comes next.
 */
export function flush() {
  if (!hasWork()) return
  if (hurry) hurry(0)
  else isUrgent = true
}

/** The columns a picture may take in `width` columns of room. */
function columnsFor(width: number): number {
  return Math.max(1, Math.min(MAX_COLUMNS, Math.floor(width)))
}

/** Does `job` go in a TeX call: a tikz block, or a formula the renderer deferred to TeX? */
function isTex(job: Job): boolean {
  return job.ref.kind === 'tikz' || job.tex !== undefined
}

/** The queued jobs of one kind of call: TeX calls (`tex`) or the others. */
function queued(tex: boolean): Job[] {
  return [...queue.values()].filter(job => isTex(job) === tex)
}

/** May the worker send `job` now? A TeX job waits while a TeX call runs. */
function isSendable(job: Job): boolean {
  return !isTex(job) || !isTexBusy
}

/** Is there a job the worker may send now? */
function hasWork(): boolean {
  return [...queue.values()].some(isSendable)
}

/** The jobs of the next call of one kind (`tex`): a tikz block alone, else up to BATCH_ITEMS of one width. */
function takeBatch(tex: boolean): Job[] {
  if (!tex) isUrgent = false // what was queued when flush() came goes now
  const batch: Job[] = []
  // What a draw waits for first, then prefetches.
  const jobs = queued(tex).sort((a, b) => Number(b.eager) - Number(a.eager))
  const isTikz = (job: Job) => job.ref.kind === 'tikz'
  for (const job of jobs) {
    const first = batch[0]
    if (first === undefined || (!isTikz(first) && !isTikz(job) && job.maxColumns === first.maxColumns && batch.length < BATCH_ITEMS)) {
      batch.push(job)
    }
  }
  for (const job of batch) {
    queue.delete(job.key)
    inFlight.add(job.key)
  }

  return batch
}

/**
 * Keeps what `job` came to under `storeKey`. A failure for a passing reason
 * (`transient`) is asked for again RETRIES times; then it is kept as not
 * the formula's own (`isBackend`), so it draws as its Unicode stand-in, not
 * as a formula that failed to typeset.
 */
function settle(job: Job, result: Result, storeKey: string, transient: boolean) {
  if (transient) {
    const tries = (retries.get(job.key) ?? 0) + 1
    retries.set(job.key, tries)
    if (tries <= RETRIES) return // not kept: the next draw asks again
  }
  const kept = transient && 'error' in result ? { ...result, isBackend: true } : result
  if ('error' in result) {
    // "not a tree" only sends a flowchart back to beautiful-mermaid, which draws it: no error to report.
    if (!result.error.startsWith('not a tree')) errors.push({ latex: job.ref.latex, error: result.error })
    errors.splice(0, Math.max(0, errors.length - ERROR_LOG))
  } else {
    renders.set(storeKey, (renders.get(storeKey) ?? 0) + 1)
    if (renders.size > 4 * CACHE_LIMIT) renders.clear()
  }
  remember(storeKey, kept)
}

/** Does a failed run mean the renderer cannot run at all? */
function isStartFailure(text: string): boolean {
  return /ENOENT|EACCES|ENOEXEC|not found|No such file|exec format|cannot (?:start|run|spawn|execute)|spawn/i.test(text)
}

/** The renderer's command line, with `flags`; rejects with the reason there is no renderer to run. */
async function backend($: EngineInterface, ...flags: string[]): Promise<string[]> {
  return [await renderer($), ...flags]
}

function reasonOf(err: unknown): string {
  return (err instanceof Error ? err.message : String(err)).slice(0, 300)
}

/** What every request carries besides its items: the user's packages, macros, CJK font and the TeX fallback switch. */
function setupOptions(): { packages: string[]; macros: string; cjkFont: string; texFallback: boolean } {
  return { packages: settings.packages, macros: settings.macros, cjkFont: settings.cjkFont, texFallback: settings.texFallback }
}

/** What the renderer is sent for `job`: a deferred formula goes to TeX, with why RaTeX refused it. */
function itemOf(job: Job) {
  const { ref } = job
  if (ref.kind !== undefined) return { latex: ref.latex, display: true, kind: ref.kind }
  if (job.tex !== undefined) return { latex: ref.latex, display: ref.display, engine: 'tex', ratexError: job.tex.ratexError }

  return { latex: ref.latex, display: ref.display }
}

/** One backend call for `batch`. */
async function callRender($: EngineInterface, batch: Job[]): Promise<Outcome> {
  const request = {
    items: batch.map(itemOf),
    options: {
      // The resolved values when known, so each call draws for the key it is
      // filed under and the backend skips its own lookup.
      fg: currentFg(),
      cell: currentCell(),
      baseline: settings.baseline,
      ptPx: settings.ptPx,
      minShrink: settings.minShrink,
      thicken: settings.thicken,
      maxColumns: batch[0]?.maxColumns ?? MAX_COLUMNS,
      ...setupOptions(),
      deferTex: true, // a renderer older than this option answers every formula in this call
    },
  }
  // Found down since this batch was queued: only a check looks for the program again.
  if (backendDown !== undefined) return { failure: backendDown, transient: false, down: true }
  let argv: string[]
  try {
    argv = await backend($)
  } catch (err) {
    return { failure: reasonOf(err), transient: false, down: true }
  }
  let run: Awaited<ReturnType<EngineInterface['process']['run']>>
  try {
    run = await $.process.run(argv, {
      stdin: JSON.stringify(request),
      timeoutMs: RUN_TIMEOUT_MS,
    })
  } catch (err) {
    const text = String(err).slice(0, 200)
    if (/time ?out|timed out/i.test(text)) return { failure: `the renderer timed out (${text})`, transient: true, down: false }
    if (isStartFailure(text)) forgetRenderer() // gone or broken: look again at the next check

    return { failure: `could not run the renderer: ${text}`, transient: !isStartFailure(text), down: isStartFailure(text) }
  }
  if (run.isStdoutTruncated) return 'split'
  try {
    const answer = JSON.parse(run.stdout) as Answer
    if (Array.isArray(answer?.results)) return { answer }
  } catch {
    // reported below
  }
  const reason = lastLine(run.stderr) || `the renderer exited ${run.exitCode} with no answer`

  return { failure: reason, transient: true, down: false }
}

/**
 * Runs the backend for `batch` and keeps what it answered; halves a batch
 * whose answer was too big. Returns the formulas the renderer deferred to
 * TeX, each as the TeX job it becomes (nothing kept for them yet).
 */
async function runBatch($: EngineInterface, batch: Job[]): Promise<Job[]> {
  const outcome = await callRender($, batch)
  batches += 1
  if (outcome === 'split') {
    if (batch.length > 1) {
      const half = Math.ceil(batch.length / 2)
      const first = await runBatch($, batch.slice(0, half))

      return [...first, ...(await runBatch($, batch.slice(half)))]
    }
    const job = batch[0] as Job
    settle(job, { error: 'picture too large to pass back' }, job.key, false)

    return []
  }
  if ('failure' in outcome) {
    // Nothing kept when the renderer cannot run: once a check finds it again
    // (downloaded, built), the redraw asks for these formulas afresh.
    if (outcome.down) reportDown(outcome.failure)
    else for (const job of batch) settle(job, { error: outcome.failure, isBackend: true }, job.key, outcome.transient)

    return []
  }

  // Kept under the colour and cell size the pictures were drawn for; when
  // those changed, every lookup now misses and asks again.
  const { answer } = outcome
  adopt(answer)
  const deferred: Job[] = []
  batch.forEach((job, i) => {
    const raw = answer.results?.[i]
    const marker = raw as { deferred?: unknown; ratexError?: unknown } | undefined
    // Deferred once only: a TeX job answered so has no picture.
    if (job.ref.kind === undefined && !isTex(job) && marker?.deferred === true) {
      const ratexError = typeof marker.ratexError === 'string' ? marker.ratexError.slice(0, 1000) : ''
      deferred.push({ ...job, tex: { ratexError } })

      return
    }
    const isDiagram = job.ref.kind === 'diagram'
    const result: Result =
      !isDiagram && isPicture(raw)
        ? { png: raw.png, columns: raw.columns, rows: raw.rows, textRow: raw.textRow }
        : isDiagram && isDrawing(raw)
          ? { lines: [...raw.lines], columns: raw.columns }
          : { error: typeof (raw as Failure)?.error === 'string' ? printable((raw as Failure).error) : isDiagram ? 'no drawing' : 'no picture' }
    // A diagram's error is about its source (which may name a node "Timeout"), never a passing one.
    settle(job, result, keyOf(job.ref, job.maxColumns), !isDiagram && 'error' in result && isTransient(result.error))
  })

  return deferred
}

/**
 * Runs `batch` as runBatch does and frees its keys; what the renderer
 * deferred is queued again, still pending, for a TeX call of its own (see
 * requeue). Then draws again the sites that waited for the rest.
 */
async function send($: EngineInterface, batch: Job[], me: number) {
  let deferred: Job[] = []
  try {
    deferred = await runBatch($, batch)
  } catch {
    // runBatch keeps its own failures; nothing reaches here but a bug
  } finally {
    for (const job of batch) inFlight.delete(job.key)
  }
  // In the same turn as the redraw below, which skips what is queued.
  for (const job of deferred) requeue(job)
  if (me === worker) await redrawWaiting($, batch)
}

/**
 * Queues `job`, which the renderer deferred to TeX, under the key in force
 * now. The answer that deferred it may have filled in an 'auto' colour or
 * cell size, and so changed its key: a draw now asks under the new key,
 * and the TeX picture is kept under it. The sites that wait for the job
 * move with it. A TeX call already running for the new key needs no other.
 */
function requeue(job: Job) {
  const key = keyOf(job.ref, job.maxColumns)
  if (key !== job.key) {
    const sites = waiters.get(job.key) ?? []
    waiters.delete(job.key)
    for (const site of sites) waitFor(key, site)
  }
  if (inFlight.has(key)) return
  // It takes the place of a draw's request for the formula under the new key.
  const queued = queue.get(key)
  queue.set(key, { ...job, key, eager: job.eager || queued?.eager === true })
}

function waitForWork(): Promise<void> {
  return new Promise(resolve => {
    wake = () => {
      wake = undefined
      resolve()
    }
    if (hasWork()) wake()
  })
}

/**
 * Lets queued requests gather before a call: COALESCE_MS when a draw waits
 * for one, PREFETCH_MS when all are prefetches (until a draw's request comes,
 * or flush()).
 */
function gather($: EngineInterface): Promise<void> {
  return new Promise<void>(resolve => {
    let isDone = false
    const done = () => {
      if (isDone) return
      isDone = true
      hurry = undefined
      resolve()
    }
    hurry = ms => {
      if (ms <= 0) done()
      else $.clock.after(ms, done)
    }
    if (isUrgent) {
      done()

      return
    }
    // Only what the worker sends now: a TeX job behind a running TeX call
    // waits for that call, not for this gathering.
    const eager = [...queue.values()].some(job => job.eager && isSendable(job))
    $.clock.after(eager ? COALESCE_MS : PREFETCH_MS, done)
  })
}

/**
 * The session's render loop: waits for queued formulas, lets requests that
 * arrive close together gather, sends them, and asks for one redraw per round.
 * TeX jobs go in calls it starts without waiting for them (see startTex),
 * so a formula call never waits behind TeX. Started from `session.start`,
 * whose `$` outlives the hook; a newer worker (a reload's) ends the older one.
 */
export async function runWorker($: EngineInterface) {
  worker += 1
  const me = worker
  wake?.()
  for (;;) {
    await waitForWork()
    if (me !== worker) return
    await gather($)
    while (me === worker) {
      startTex($, me)
      const batch = takeBatch(false)
      if (batch.length === 0) break
      const isLeftOver = queued(false).length > 0 // already gathered: goes after this call without a wait
      await send($, batch, me)
      // What came during the call gathers as the first requests did (a
      // stream's prefetches would otherwise go one or two to a call); what
      // the call deferred to TeX goes at once.
      const next = queued(false).length
      if (!isLeftOver && next > 0 && next < BATCH_ITEMS && me === worker) {
        startTex($, me)
        await gather($)
      }
    }
  }
}

/**
 * Starts a TeX call for the queued TeX jobs, unless one is running, and
 * returns at once. When it lands, the sites that waited for its jobs are
 * drawn again and the next TeX call starts.
 */
function startTex($: EngineInterface, me: number) {
  if (isTexBusy) return
  const batch = takeBatch(true)
  if (batch.length === 0) return
  isTexBusy = true
  void send($, batch, me)
    .finally(() => {
      isTexBusy = false
      if (me === worker) startTex($, me)
      else wake?.() // a newer worker sends what is left
    })
    .catch(() => {
      // send keeps its failures; nothing reaches here but a bug in a redraw
    })
}

/**
 * Draws again the sites that waited for a formula of `batch`, and no other:
 * one write each to their member of the `redraw` family, which they read
 * while drawing. Where that write is refused, one redraw of everything.
 */
async function redrawWaiting($: EngineInterface, batch: Job[]) {
  const sites = new Set<string>()
  for (const job of batch) {
    if (queue.has(job.key)) continue // deferred to TeX: its sites wait for that call
    for (const site of waiters.get(job.key) ?? []) sites.add(site)
    waiters.delete(job.key)
  }
  if (sites.size === 0) return
  if (redraws.size > 4 * CACHE_LIMIT) redraws.clear()
  const written = await Promise.all(
    [...sites].map(async site => {
      const count = (redraws.get(site) ?? 0) + 1
      redraws.set(site, count)
      try {
        await $.state.set({ ...REDRAW, id: site }, count)

        return true
      } catch {
        return false
      }
    }),
  )
  if (written.includes(false)) $.ui.invalidate('ui.render')
}

async function runCheck($: EngineInterface): Promise<Health> {
  let argv: string[]
  try {
    argv = await backend($, '--check')
  } catch (err) {
    return { ok: false, problems: [reasonOf(err)] }
  }
  try {
    const run = await $.process.run(argv, {
      stdin: JSON.stringify({ options: setupOptions() }),
      timeoutMs: CHECK_TIMEOUT_MS,
    })
    const health = JSON.parse(run.stdout) as Health

    return { ...health, problems: Array.isArray(health.problems) ? health.problems.map(problem => printable(String(problem))) : [] }
  } catch (err) {
    return {
      ok: false,
      problems: [`typeset-render --check failed: ${String(err).slice(0, 300)}`],
    }
  }
}

/**
 * Adopts a looked-up 'auto' colour and cell size (only for the settings that
 * are 'auto'); true when either changed and pictures must be drawn again.
 */
function adopt(found: { fg?: unknown; cell?: unknown }): boolean {
  const before = optionsKey()
  if (settings.foreground === 'auto' && typeof found.fg === 'string' && /^#[0-9a-f]{6}$/i.test(found.fg)) {
    resolvedFg = found.fg.toLowerCase()
  }
  const cell = found.cell as { width?: unknown; height?: unknown } | undefined
  if (settings.cell === 'auto' && typeof cell?.width === 'number' && typeof cell.height === 'number') {
    resolvedCell = cellText({ width: cell.width, height: cell.height })
  }

  return optionsKey() !== before
}

/**
 * Runs `typeset-render --check` and adopts what it found: a broken backend (told
 * once, then every formula shows as text), a repaired one, or a new colour or
 * cell size (the desktop switched light and dark, the font size changed).
 */
export async function check($: EngineInterface): Promise<Health> {
  if (backendDown !== undefined) forgetRenderer() // look for the program afresh: it may be there now
  const health = await runCheck($)
  healthHandler(health)
  if (!health.ok) {
    reportDown(health.problems.join('; ') || 'the renderer is not ready')

    return health
  }
  const wasDown = backendDown !== undefined
  backendDown = undefined
  const changed = adopt(health)
  if ((changed && (cache.size > 0 || diagramsShown)) || wasDown) $.ui.invalidate('ui.render')

  return health
}

/** `typeset-render --detect`: the 'auto' colour and cell size alone, without a test render. */
async function detect($: EngineInterface) {
  try {
    const run = await $.process.run(await backend($, '--detect'), {
      timeoutMs: DETECT_TIMEOUT_MS,
    })
    if (adopt(JSON.parse(run.stdout) as { fg?: unknown; cell?: unknown }) && (cache.size > 0 || diagramsShown)) $.ui.invalidate('ui.render')
  } catch {
    // the next round tries again
  }
}

/**
 * Follows the desktop: while the colour or cell size is 'auto', looks them
 * up again every few seconds for ten minutes after a formula was last drawn
 * (light and dark switch at once), then once a minute. A broken backend is checked again now and
 * then, and comes back by itself once repaired.
 */
export function startPolling($: EngineInterface) {
  const me = worker
  let busy = false
  let sinceCheck = 0
  let idleMs = 0
  const timer = $.clock.every(DETECT_MS, () => {
    if (me !== worker) {
      timer.cancel()

      return
    }
    if (busy) return
    if (backendDown !== undefined) {
      sinceCheck += DETECT_MS
      if (sinceCheck < DOWN_RECHECK_MS) return
      sinceCheck = 0
      busy = true
      void check($).finally(() => {
        busy = false
      })

      return
    }
    const auto = settings.foreground === 'auto' || settings.cell === 'auto'
    if (!auto || (cache.size === 0 && !diagramsShown)) return
    idleMs = isDrawn ? 0 : idleMs + DETECT_MS
    isDrawn = false
    if (idleMs >= IDLE_AFTER_MS && idleMs % IDLE_DETECT_MS !== 0) return
    busy = true
    void detect($).finally(() => {
      busy = false
    })
  })
}

/** Forgets every picture and failure; the caller asks for the redraw. */
export function clear() {
  cache.clear()
  cacheBytes = 0
  retries.clear()
  renders.clear()
  errors.length = 0
  waiters.clear()
  backendDown = undefined
}

export function stats(): Stats {
  let pictures = 0
  let failed = 0
  for (const value of cache.values()) {
    if ('error' in value) failed += 1
    else pictures += 1
  }

  return {
    pictures,
    failed,
    pending: queue.size + inFlight.size,
    batches,
    backendDown,
    fg: currentFg(),
    cell: currentCell(),
    errors: [...errors],
  }
}
