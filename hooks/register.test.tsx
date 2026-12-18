import { describe, expect, mock, test } from 'claude-code/testing'
import type { Engine } from 'claude-code/testing'
import type { On, PaneOpenArgs } from 'claude-code'

// A 1x1 transparent PNG: what typeset-render's pictures stand for here.
const PNG = 'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg=='
// What typeset-render draws of a small tree (mermaid-text's outline).
const TREE = ['╭──────╮', '│ 主题 │', '╰───┬──╯', '    │', '    ├── 一', '    └── 二']

const HEALTHY = {
  ok: true,
  version: 'typeset-render 4.0.0',
  engine: 'ratex',
  cjkFont: '/fonts/NotoSerifCJK-Regular.ttc#2',
  texFallback: true,
  tex: { latex: true, dvipng: true, dvips: true, gs: true, tikzCd: true, works: true },
  cell: { width: 19, height: 42 },
  fg: '#4c4f69',
  problems: [],
}

type Item = { latex: string; display: boolean; kind?: 'tikz' | 'diagram'; engine?: 'tex'; ratexError?: string }
type Request = {
  items: Item[]
  options: { fg: string; cell: string; ptPx?: number | 'auto'; thicken?: number; maxColumns?: number; packages?: string[]; macros?: string; cjkFont?: string; texFallback?: boolean; deferTex?: boolean }
}
// `holdChecks`, while set, keeps every health check from answering until it settles.
type Backend = {
  batches: Item[][]
  checks: number
  detects: number
  engineTexts: string[]
  requests: Request[]
  argv: string[][]
  checkStdin: string[]
  holdChecks?: Promise<void>
}
// What a test's typeset-render answers instead of the usual: a result for the
// call, or undefined for the usual one.
type Respond = (request: Request) => { value: unknown } | { deny: string } | undefined | Promise<undefined>

const RUN = { origin: { kind: 'composer' as const }, presentation: { isFullscreen: false, columns: 80 } }

function ran(stdout: string) {
  return { value: { exitCode: 0, stdout, stderr: '', isStdoutTruncated: false, isStderrTruncated: false } }
}

// Stands for the host: typeset-render (healthy unless told), uname, the command
// registry, settings and the store.
function host(on: On, health: object = HEALTHY, respond?: Respond, detected: object = { cell: { width: 19, height: 42 }, fg: '#4c4f69' }): Backend {
  const backend: Backend = { batches: [], checks: 0, detects: 0, engineTexts: [], requests: [], argv: [], checkStdin: [] }
  mock.store(on)
  on('command.register', (_, e) => ({ value: { command: e.name } }))
  on('session.start', (_, e) => ({ cwd: e.cwd }))
  // A local build of typeset-render (binary.test.tsx covers the download).
  on('fs.exists', (_, e) => ({ value: e.path.endsWith('/renderer/target/release/typeset-render') }))
  on('process.run', async (_, e) => {
    if (e.argv[0] === 'uname') return ran('Linux\n')
    if (e.argv[1] === '--version') return ran('typeset-render 4.0.0\n')
    backend.argv.push([...e.argv])
    if (e.argv.includes('--check')) {
      backend.checks += 1
      backend.checkStdin.push(e.init?.stdin ?? '')
      await backend.holdChecks

      return ran(JSON.stringify(health))
    }
    if (e.argv.includes('--detect')) {
      backend.detects += 1

      return ran(JSON.stringify(detected))
    }
    const request = JSON.parse(e.init?.stdin ?? '{}') as Request
    backend.batches.push(request.items)
    backend.requests.push(request)
    const answer = await respond?.(request)
    if (answer) return answer as ReturnType<typeof ran>
    const results = request.items.map(item =>
      item.latex.includes('\\broken')
        ? { error: '! Undefined control sequence.' }
        : item.kind === 'tikz'
          ? { png: PNG, columns: Math.min(30, request.options.maxColumns ?? 255), rows: 9, textRow: 0, engine: 'tex' }
          : item.kind === 'diagram'
            ? { lines: TREE, columns: 12 }
            : { png: PNG, columns: item.display ? 12 : 4, rows: item.display ? 2 : 1, textRow: 0 },
    )

    return ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results }))
  })
  // The engine's own drawing, for whatever the mod hands on.
  on('ui.render', ($, e) => {
    const { Text } = $.ui.resolve(e)
    if (e.component === 'AssistantMessage') backend.engineTexts.push(e.props.text)

    return <Text>engine</Text>
  })

  return backend
}

const HEADLESS = { cwd: '/', surface: null, isInteractive: false }

// Stands for the engine's panes and toasts: what the mod opened, closed and
// toasted. `placed` false answers as a surface that places no pane does.
type Ui = { opened: PaneOpenArgs[]; closed: string[]; toasts: string[] }
function panes(on: On, placed = true): Ui {
  const ui: Ui = { opened: [], closed: [], toasts: [] }
  on('ui.open', (_, e) => {
    ui.opened.push(e)

    return { value: placed ? { isPlaced: true as const } : { isPlaced: false as const, reason: 'no-surface: a -p run' } }
  })
  on('ui.close', (_, e) => {
    ui.closed.push(e.id)

    return { value: undefined }
  })
  on('ui.toast', (_, e) => {
    ui.toasts.push(e.text)

    return { value: undefined }
  })

  return ui
}

const BAND = {
  plugin: 'typeset',
  component: 'AbovePrompt' as const,
  props: { hasSurvey: false, isCollapsed: false, isWorking: false, maxRows: 40, bodyColumns: 100, scroll: { offset: 0, bodyRows: 39 }, view: {} },
}

// Runs /typeset status at a terminal, checks that it opened no pane and left
// the transcript alone, expands the band and returns what it draws, a line
// per row: the Texts of each row joined.
async function statusBand($: Engine, ui: Ui): Promise<string[]> {
  const { text } = await $.command.run({ ...RUN, command: 'typeset', args: 'status' })
  expect(text).toBeUndefined()
  expect(ui.opened).toHaveLength(0)
  const band = await $.ui.mount({ ...BAND, surface: 'terminal' })
  await band.press({ key: 'details' })
  const lines = rowsOf(await band.drawn())
  await band.unmount()

  return lines
}

// A drawn tree's rows: each Box laid out as a row is one line of its texts,
// a Box of fixed width padded to it, as the label column is.
type Drawn = { type?: string; props?: { flexDirection?: string; width?: number; label?: string }; children?: unknown[] }
function rowsOf(tree: unknown): string[] {
  const lines: string[] = []
  const textOf = (node: unknown): string => {
    if (typeof node === 'string') return node
    if (node === null || typeof node !== 'object') return ''
    const { type, props, children } = node as Drawn
    if (type === 'Button') return props?.label ?? ''
    const text = (children ?? []).map(textOf).join('')

    return typeof props?.width === 'number' ? text.padEnd(props.width) : text
  }
  const walk = (node: unknown) => {
    if (node === null || typeof node !== 'object') return
    const { type, props, children } = node as Drawn
    if (type === 'Box' && props?.flexDirection === 'column') {
      for (const child of children ?? []) walk(child)

      return
    }
    lines.push(textOf(node).trimEnd())
  }
  walk(tree)

  return lines
}

const reply = (text: string, isFirstOfReply = true, requestId = 'msg-1', columns = 80) => ({
  plugin: 'typeset',
  component: 'AssistantMessage' as const,
  requestId,
  viewport: { columns, rows: 40 },
  props: { text, isFirstOfReply },
})

const STEP = { turnId: 'turn-1', index: 0, model: 'm', messageCount: 1 }

// Records the redraws the plugin asks for: its `redraw` state writes (by
// site) and any whole-event invalidate.
function redraws(on: On): { sites: string[]; invalidates: number } {
  const seen = { sites: [] as string[], invalidates: 0 }
  on('state.set', (_, e, next) => {
    if (e.key === 'redraw' && typeof e.id === 'string') seen.sites.push(e.id)

    return next(e)
  })
  on('ui.invalidate', (_, e, next) => {
    if (e.event === 'ui.render') seen.invalidates += 1

    return next(e)
  })

  return seen
}

describe('replies', () => {
  test('text draws at once, pictures land after one batched call', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('Energy $E=mc^2$ and **bold $\\alpha$** `code`, see [docs](https://example.com).\n\n$$\\int_0^1 x\\,dx$$\n\n- item $y$\n- plain item'), surface: 'terminal' })
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(0)
    expect(await ui.find({ type: 'Text', text: /Energy/ })).toBeDefined()
    expect(await ui.find({ type: 'Text', text: '●' })).toBeDefined()

    await clock.advance(100)
    expect(backend.batches).toHaveLength(1)
    expect(backend.batches[0]).toHaveLength(4)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(4)

    // Everything ready: a redraw asks for nothing more.
    await clock.advance(1000)
    expect(backend.batches).toHaveLength(1)
    await ui.unmount()
  })

  test('runs on the top row of a line are drawn bare, without a box each', async ($, on) => {
    const clock = mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('a $x$ b $y$ c\n\nplain line'), surface: 'terminal' })
    await clock.advance(100)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(2)
    // The frame (row, bullet, column), a box for each block, the row of pictures:
    // no box per run.
    expect(await ui.findAll({ type: 'Box' })).toHaveLength(6)
    await ui.unmount()
  })

  test('an item that opens with display math draws its marker beside the picture', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('- $$E=mc^2$$\n- next $a$'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches.flat()).toContainEqual({ latex: 'E=mc^2', display: true })
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(2)
    // The marker, on its own beside the formula; no row of a marker alone.
    expect((await ui.findAll({ type: 'Text' })).map(found => found.text)).toEqual(['●', '- ', '- next '])
    await ui.unmount()
  })

  test('a formula TeX refuses stays readable text and is not asked for again', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('Bad $\\broken{x}$ and good $x^2$.'), surface: 'terminal' })
    await clock.advance(100)
    await clock.advance(1000)
    expect(backend.batches).toHaveLength(1)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    await ui.unmount()
  })

  // A TeX error quotes the command it did not know: `\timeout` is the
  // formula's fault, not a passing one; the renderer's own time limit is.
  const failing = (error: string) => (request: Request) =>
    ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results: request.items.map(() => ({ error })) }))
  for (const [error, isAskedAgain] of [
    ['ParseError: Undefined control sequence: \\timeout; TeX: ! Undefined control sequence. \\timeout', false],
    ['renderer failed on this formula', false],
    ['timeout: the TeX time of this batch is used up', true],
    ['dvipng timed out', true],
  ] as const) {
    test(`a formula that failed with "${error}" is ${isAskedAgain ? '' : 'not '}asked for again`, async ($, on) => {
      const clock = mock.clock(on)
      const backend = host(on, HEALTHY, failing(error))
      await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
      await clock.advance(0)
      for (let i = 0; i < 3; i++) {
        const ui = await $.ui.mount({ ...reply('Then $\\timeout x$.'), surface: 'terminal' })
        await clock.advance(100)
        await clock.advance(1000)
        await ui.unmount()
      }
      expect(backend.batches.length > 1).toBe(isAskedAgain)
    })
  }

  test('the formula of an unclosed tail is not asked for', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('Done $a+b$ and streaming $c+'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches.flat().map(item => item.latex)).toEqual(['a+b'])
    await ui.unmount()
  })

  test('replies without math, summaries and other surfaces are the engine\'s', async ($, on) => {
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })

    for (const surface of ['terminal', 'desktop'] as const) {
      const plain = await $.ui.mount({ ...reply('No formulas, $5 and $10.'), surface })
      expect((await plain.find({ type: 'Text' }))?.text).toBe('engine')
      await plain.unmount()
    }
    const summary = await $.ui.mount({ ...reply('Has $x$.'), props: { text: 'Has $x$.', isFirstOfReply: true, isSummary: true as const }, surface: 'terminal' })
    expect((await summary.find({ type: 'Text' }))?.text).toBe('engine')
    await summary.unmount()
    const desktop = await $.ui.mount({ ...reply('Has $x$.'), surface: 'desktop' })
    expect((await desktop.find({ type: 'Text' }))?.text).toBe('engine')
    await desktop.unmount()
  })

  test('a backend that cannot run is told once and replies stay text', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, { ok: false, problems: ['test formula failed: no fonts'] })
    const toasts: string[] = []
    on('ui.toast', (_, e) => {
      toasts.push(e.text)

      return { value: undefined }
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('Has $x^2$ and $y$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches).toHaveLength(0)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(0)
    expect(await ui.find({ type: 'Text', text: /Has/ })).toBeDefined()
    expect(toasts).toHaveLength(1)
    expect(toasts[0]).toContain('no fonts')
    await ui.unmount()
  })
})

// The Texts drawn in the colour of a formula that failed to typeset, and
// those drawn dim.
type FoundText = { text?: string; props?: unknown }
const marked = (texts: FoundText[]) => texts.filter(found => (found.props as { color?: string }).color === 'error').map(found => found.text)
const dimmed = (texts: FoundText[]) => texts.filter(found => (found.props as { dimColor?: boolean }).dimColor === true).map(found => found.text)

describe('failed formulas', () => {
  test('a formula that failed to typeset is drawn in the error colour, inline and display', async ($, on) => {
    const clock = mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('Bad $\\broken{x}$ and good $x^2$.\n\n$$\\broken y$$'), surface: 'terminal' })
    await clock.advance(100)
    const texts = await ui.findAll({ type: 'Text' })
    expect(marked(texts)).toHaveLength(2)
    expect(marked(texts)).toContain('$\\broken{x}$')
    expect(dimmed(texts)).toHaveLength(0)
    // The text around it and the good formula are not marked.
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    expect((await ui.find({ type: 'Text', text: /Bad/ }))?.props).not.toMatchObject({ color: 'error' })
    await ui.unmount()
  })

  test('a pending formula is dim, not marked', async ($, on) => {
    const clock = mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('Soon $\\broken{x}$.\n\n$$\\broken y$$'), surface: 'terminal' })
    const texts = await ui.findAll({ type: 'Text' })
    expect(marked(texts)).toHaveLength(0)
    expect(dimmed(texts)).toHaveLength(2)
    await clock.advance(100)
    await ui.unmount()
  })

  test('with the renderer down, stand-ins are not marked', async ($, on) => {
    const clock = mock.clock(on)
    host(on, { ok: false, problems: ['typeset-render is downloading'] })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('Has $\\broken{x}$.\n\n$$\\broken y$$'), surface: 'terminal' })
    await clock.advance(100)
    const texts = await ui.findAll({ type: 'Text' })
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(0)
    expect(marked(texts)).toHaveLength(0)
    expect(dimmed(texts)).toHaveLength(0)
    await ui.unmount()
  })

  test('a call that keeps failing leaves its formulas unmarked once the retries are used up', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, HEALTHY, () => ran('not an answer'))
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const view = await $.ui.mount({ ...reply('Has $\\alpha^2$.\n\n$$y^2$$'), surface: 'terminal' })
    for (let i = 0; i < 6; i++) await clock.advance(100)
    // Asked once and again twice (RETRIES), then kept: no more calls.
    expect(backend.batches).toHaveLength(3)
    const texts = await view.findAll({ type: 'Text' })
    expect(marked(texts)).toHaveLength(0)
    expect(dimmed(texts)).toHaveLength(0)
    // The readable Unicode stand-in, not the source of a formula TeX refused.
    expect(texts.map(found => found.text)).toEqual(expect.arrayContaining(['α²', 'y²']))
    expect(texts.map(found => found.text)).not.toContain('$\\alpha^2$')
    await view.unmount()
    expect((await statusBand($, ui)).join('\n')).toContain('the renderer exited 0 with no answer')
  })

  test('a TeX tool that keeps failing leaves its formula unmarked; a TeX error beside it is marked', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, HEALTHY, request => {
      const results = request.items.map(item => ({ error: item.latex.includes('\\broken') ? '! Undefined control sequence.' : 'dvipng exited 1' }))

      return ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results }))
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const view = await $.ui.mount({ ...reply('Bad $\\broken{x}$ and $\\alpha^2$.'), surface: 'terminal' })
    for (let i = 0; i < 6; i++) await clock.advance(100)
    expect(backend.batches.map(batch => batch.length)).toEqual([2, 1, 1])
    const texts = await view.findAll({ type: 'Text' })
    expect(marked(texts)).toEqual(['$\\broken{x}$'])
    expect(dimmed(texts)).toHaveLength(0)
    expect(texts.map(found => found.text)).toContain('α²')
    await view.unmount()
  })

  test('a font whose bitmap cannot be made is asked for again, then left unmarked', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, HEALTHY, request => {
      const results = request.items.map(() => ({ error: 'no bitmap of the font bbm10 could be found or made' }))

      return ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results }))
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const view = await $.ui.mount({ ...reply('Has $\\alpha^2$.'), surface: 'terminal' })
    for (let i = 0; i < 6; i++) await clock.advance(100)
    expect(backend.batches).toHaveLength(3)
    const texts = await view.findAll({ type: 'Text' })
    expect(marked(texts)).toHaveLength(0)
    expect(texts.map(found => found.text)).toContain('α²')
    await view.unmount()
  })

  test('a picture the terminal cannot show is an Image with its stand-in as alt, not marked', async ($, on) => {
    const clock = mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...reply('Has $x^2$.\n\n$$y^2$$'), surface: 'terminal' })
    await clock.advance(100)
    const images = await ui.findAll({ type: 'Image' })
    expect(images.map(image => (image.props as { alt?: string }).alt)).toEqual(['x²', 'y²'])
    expect(marked(await ui.findAll({ type: 'Text' }))).toHaveLength(0)
    await ui.unmount()
  })

  test('off, and math in a table, leave the drawing to the engine, unmarked', async ($, on) => {
    const clock = mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const table = await $.ui.mount({ ...reply('| a |\n|---|\n| $\\broken{x}$ |'), surface: 'terminal' })
    expect((await table.findAll({ type: 'Text' })).map(found => found.text)).toEqual(['engine'])
    await table.unmount()
    await $.command.run({ ...RUN, command: 'typeset', args: 'off' })
    const off = await $.ui.mount({ ...reply('Bad $\\broken{x}$.'), surface: 'terminal' })
    await clock.advance(100)
    expect((await off.findAll({ type: 'Text' })).map(found => found.text)).toEqual(['engine'])
    await off.unmount()
    await $.command.run({ ...RUN, command: 'typeset', args: 'on' })
  })
})

describe('edge cases', () => {
  test('math only in a table reaches the engine as Unicode', async ($, on) => {
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    const ui = await $.ui.mount({ ...reply('| sort | time |\n|---|---|\n| merge | $O(n \\log n)$ |'), surface: 'terminal' })
    expect((await ui.find({ type: 'Text' }))?.text).toBe('engine')
    expect(backend.engineTexts.at(-1)).toBe('| sort | time |\n|---|---|\n| merge | O(n log n) |')
    expect(backend.batches).toHaveLength(0)
    await ui.unmount()
  })

  test('a link too long for the terminal is drawn as plain text, not refused', async ($, on) => {
    mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    const ui = await $.ui.mount({ ...reply(`See [the docs](https://example.com/${'a'.repeat(2100)}) and $q_1$.`), surface: 'terminal' })
    expect(await ui.find({ type: 'Text', text: 'engine' })).toBeUndefined()
    expect(await ui.find({ type: 'Text', text: /the docs/ })).toBeDefined()
    expect(await ui.findAll({ type: 'Link' })).toHaveLength(0)
    await ui.unmount()
  })

  test('an answer too big for one call is fetched in halves', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, HEALTHY, request =>
      request.items.length > 1 ? { value: { exitCode: 0, stdout: '{"cell":', stderr: '', isStdoutTruncated: true, isStderrTruncated: false } } : undefined,
    )
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Big $h_1$, $h_2$ and $h_3$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches.map(batch => batch.length)).toEqual([3, 2, 1, 1, 1])
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(3)
    await ui.unmount()
  })

  test('a call that times out is tried again, and the backend stays up', async ($, on) => {
    const clock = mock.clock(on)
    let calls = 0
    const backend = host(on, HEALTHY, () => (++calls === 1 ? { deny: 'timed out after 90000 ms' } : undefined))
    const toasts: string[] = []
    on('ui.toast', (_, e) => {
      toasts.push(e.text)

      return { value: undefined }
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Slow $t_1$ here.'), surface: 'terminal' })
    await clock.advance(100)
    await clock.advance(100)
    expect(backend.batches).toHaveLength(2)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    expect(toasts).toHaveLength(0)
    await ui.unmount()
  })

  test('a fixed colour is sent as set, and polling never redraws for it', { options: { foreground: '#ff0000' } }, async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, HEALTHY, undefined, { cell: { width: 19, height: 42 }, fg: '#cdd6f4' })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Red $r_1$ here.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.requests[0]?.options.fg).toBe('#ff0000')
    await clock.advance(30_000)
    expect(backend.detects).toBeGreaterThan(0)
    expect(backend.batches).toHaveLength(1)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    await ui.unmount()
  })

  test('a desktop switch to dark draws the formulas again within seconds', async ($, on) => {
    const clock = mock.clock(on)
    const detected = { cell: { width: 19, height: 42 }, fg: '#4c4f69' }
    const backend = host(on, HEALTHY, undefined, detected)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Theme $d_1$ here.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches).toHaveLength(1)
    detected.fg = '#cdd6f4'
    await clock.advance(6000)
    await clock.advance(100)
    expect(backend.batches).toHaveLength(2)
    expect(backend.requests[1]?.options.fg).toBe('#cdd6f4')
    await ui.unmount()
  })
})

describe('cache bounds', () => {
  test('more formulas on screen than the cache holds do not loop', { options: { cacheEntries: 3 } }, async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await $.command.run({ ...RUN, command: 'typeset', args: 'clear' })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Many $m_1$ $m_2$ $m_3$ $m_4$ $m_5$.'), surface: 'terminal' })
    const rounds = async () => {
      for (let i = 0; i < 12; i++) {
        await clock.advance(500)
        await ui.findAll({ type: 'Image' })
      }
    }
    await rounds()
    const settled = backend.batches.length
    expect(settled).toBeGreaterThan(1) // it did evict and ask again
    await rounds()
    expect(backend.batches.length).toBe(settled)
    expect(settled).toBeLessThan(12)
    await ui.unmount()
    await $.command.run({ ...RUN, command: 'typeset', args: 'clear' })
  })
})

describe('commands and prompt', () => {
  test('off leaves replies to the engine, on draws them again', async ($, on) => {
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })

    await $.command.run({ ...RUN, command: 'typeset', args: 'off' })
    const off = await $.ui.mount({ ...reply('Has $x$.'), surface: 'terminal' })
    expect((await off.find({ type: 'Text' }))?.text).toBe('engine')
    await off.unmount()

    await $.command.run({ ...RUN, command: 'typeset', args: 'on' })
    const back = await $.ui.mount({ ...reply('Has $x$.'), surface: 'terminal' })
    expect(await back.find({ type: 'Text', text: 'engine' })).toBeUndefined()
    await back.unmount()
  })

  test('on, off and clear answer with a toast at a terminal, and print nothing', async ($, on) => {
    host(on)
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    for (const args of ['off', 'on', 'clear']) {
      const { text } = await $.command.run({ ...RUN, command: 'typeset', args })
      expect(text).toBeUndefined()
    }
    expect(ui.toasts).toEqual([
      'off: replies are drawn as the engine draws them.',
      'on: formulas in replies are drawn as pictures.',
      'forgot the drawn formulas; each is drawn again when it shows.',
    ])
    expect(ui.opened).toHaveLength(0)
  })

  test('an unknown argument is a toast at a terminal, the usage when headless', async ($, on) => {
    host(on)
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    expect((await $.command.run({ ...RUN, command: 'typeset', args: 'stauts' })).text).toBeUndefined()
    expect(ui.toasts).toEqual(['unknown argument "stauts": try status, on, off, demo or clear.'])
    await $.session.start(HEADLESS)
    const { text } = await $.command.run({ ...RUN, command: 'typeset', args: 'stauts' })
    expect(text).toContain('Unknown argument "stauts"')
    expect(text).toContain('/typeset status')
    expect(ui.toasts).toHaveLength(1)
  })

  test('headless, on, off and clear print their answer and toast nothing', async ($, on) => {
    host(on)
    const ui = panes(on)
    await $.session.start(HEADLESS)
    expect((await $.command.run({ ...RUN, command: 'typeset', args: 'off' })).text).toBe('off: replies are drawn as the engine draws them.')
    expect((await $.command.run({ ...RUN, command: 'typeset', args: 'on' })).text).toBe('on: formulas in replies are drawn as pictures.')
    expect((await $.command.run({ ...RUN, command: 'typeset', args: 'clear' })).text).toContain('forgot the drawn formulas')
    expect(ui.toasts).toHaveLength(0)
  })

  test('status opens the band above the prompt as one summary line, and prints nothing', async ($, on) => {
    host(on)
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    for (const args of ['status', '']) {
      const { text } = await $.command.run({ ...RUN, command: 'typeset', args })
      expect(text).toBeUndefined()
    }
    expect(ui.opened).toHaveLength(0)
    expect(ui.toasts).toHaveLength(0)
    const band = await $.ui.mount({ ...BAND, surface: 'terminal' })
    const title = await band.find({ type: 'Text', text: 'typeset ' })
    expect(title?.props).toMatchObject({ bold: true, color: 'warning' })
    expect(await band.find({ type: 'Text', text: /^on · ready 4\.0\.0 · TeX on · 0 pictures · no errors$/ })).toBeDefined()
    expect(await band.findAll({ type: 'Button' })).toHaveLength(2)
    expect(await band.find({ type: 'Text', text: 'Renderer' })).toBeUndefined()
    await band.unmount()
  })

  test('d expands the band to the report and back, x closes it', async ($, on) => {
    host(on)
    panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await $.command.run({ ...RUN, command: 'typeset', args: 'status' })
    const band = await $.ui.mount({ ...BAND, surface: 'terminal' })
    await band.press({ key: 'details' })
    for (const title of ['Renderer', 'Setup', 'Cache']) {
      expect((await band.find({ type: 'Text', text: title }))?.props).toMatchObject({ bold: true })
    }
    expect((await band.find({ type: 'Text', text: 'engine' }))?.props).toMatchObject({ dimColor: true })
    expect((await band.find({ type: 'Text', text: '● ' }))?.props).toMatchObject({ color: 'success' })
    await band.press({ key: 'details' })
    expect(await band.find({ type: 'Text', text: 'Renderer' })).toBeUndefined()
    await band.press({ key: 'close' })
    expect(await band.find({ type: 'Button' })).toBeUndefined()
    await band.unmount()
  })

  test('a typed prompt closes the band; /typeset itself and a task notification do not', async ($, on) => {
    host(on)
    panes(on)
    on('prompt.submit', (_, e) => ({ text: e.text }))
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await $.command.run({ ...RUN, command: 'typeset', args: 'status' })
    const band = await $.ui.mount({ ...BAND, surface: 'terminal' })
    await $.prompt.submit({ text: '/typeset status', origin: { kind: 'composer' }, command: { name: 'typeset', args: 'status' }, wait: false })
    await $.prompt.submit({ text: 'done', origin: { kind: 'task-notification' } as never, wait: false })
    expect(await band.find({ type: 'Button', key: 'close' })).toBeDefined()
    await $.prompt.submit({ text: 'hello', origin: { kind: 'composer' }, wait: false })
    expect(await band.find({ type: 'Button' })).toBeUndefined()
    await band.unmount()
  })

  test('the band yields to a survey', async ($, on) => {
    host(on)
    panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await $.command.run({ ...RUN, command: 'typeset', args: 'status' })
    const band = await $.ui.mount({ ...BAND, props: { ...BAND.props, hasSurvey: true }, surface: 'terminal' })
    expect(await band.find({ type: 'Button' })).toBeUndefined()
    await band.unmount()
  })

  test('headless, status prints the report and opens nothing', async ($, on) => {
    host(on)
    const ui = panes(on)
    await $.session.start(HEADLESS)
    const { text } = await $.command.run({ ...RUN, command: 'typeset', args: 'status' })
    expect(text).toContain('/typeset status: on · ready 4.0.0')
    expect(text).toContain('\n  engine       ready      typeset-render 4.0.0 · ratex\n')
    expect(text).toContain('19×42 px')
    expect(text).toContain('\nRenderer\n')
    expect(ui.opened).toHaveLength(0)
    expect(ui.toasts).toHaveLength(0)
  })

  test('the system prompt gets the hint on a terminal', async ($, on) => {
    host(on)
    on('prompt.compose', () => ({ sections: [{ id: 'intro', text: 'core', scope: 'shared' as const }] }))
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    const base = { model: 'm', promptModel: 'm', tools: [], outputStyle: null, traits: [] }

    const composed = await $.prompt.compose({ ...base, surfaces: ['terminal'] })
    expect(composed.sections.map(section => section.id)).toEqual(['intro', 'typeset:hint'])
    const hint = composed.sections[1]?.text ?? ''
    expect(hint).toContain('```math')
    expect(hint).not.toContain('$$')
    expect(hint).toContain('mermaid')
    expect(hint).toContain('use mindmap for hierarchies')
    expect(hint).toContain('```tikz')
    // Under 100 tokens: at most about 4 characters a token in English prose.
    expect(hint.length).toBeLessThan(400)
    const remote = await $.prompt.compose({ ...base, surfaces: ['desktop'] })
    expect(remote.sections.map(section => section.id)).toEqual(['intro'])
  })

  test('promptHint off adds nothing', { options: { promptHint: false } }, async ($, on) => {
    host(on)
    on('prompt.compose', () => ({ sections: [{ id: 'intro', text: 'core', scope: 'shared' as const }] }))
    const composed = await $.prompt.compose({ model: 'm', promptModel: 'm', tools: [], outputStyle: null, traits: [], surfaces: ['terminal'] })
    expect(composed.sections).toHaveLength(1)
  })
})

describe('backend', () => {
  test('runs typeset-render and sends packages, macros and the CJK font, also to --check', { options: { packages: 'physics, siunitx;\n  mhchem', macros: '\\newcommand{\\RR}{\\mathbb{R}}', cjkFont: '/f/cjk.ttc#2' } }, async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Uses $\\RR^n$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.argv.every(argv => argv[0]?.endsWith('/renderer/target/release/typeset-render'))).toBe(true)
    expect(backend.requests[0]?.options.cjkFont).toBe('/f/cjk.ttc#2')
    expect(backend.requests[0]?.options.packages).toEqual(['physics', 'siunitx', 'mhchem'])
    expect(backend.requests[0]?.options.macros).toBe('\\newcommand{\\RR}{\\mathbb{R}}')
    expect(JSON.parse(backend.checkStdin[0] ?? '{}').options.packages).toEqual(['physics', 'siunitx', 'mhchem'])
    await ui.unmount()
  })

  test('sends texFallback, on unless set, with every request and --check', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Has $\\SI{1}{\\metre}$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.requests[0]?.options.texFallback).toBe(true)
    expect(JSON.parse(backend.checkStdin[0] ?? '{}').options.texFallback).toBe(true)
    await ui.unmount()
  })

  test('texFallback off is sent as false', { options: { texFallback: false } }, async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Has $x$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.requests[0]?.options.texFallback).toBe(false)
    expect(JSON.parse(backend.checkStdin[0] ?? '{}').options.texFallback).toBe(false)
    await ui.unmount()
  })

  test('sends the stroke thickening, 1.8 unless set', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Has $x$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.requests[0]?.options.thicken).toBe(1.8)
    await ui.unmount()
  })

  test('thicken 1 draws strokes as TeX does', { options: { thicken: 1 } }, async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Has $x$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.requests[0]?.options.thicken).toBe(1)
    await ui.unmount()
  })

  test('sends the formula scale as auto unless set', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Has $x$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.requests[0]?.options.ptPx).toBe('auto')
    await ui.unmount()
  })

  for (const [set, sent] of [[2.5, 2.5], [1, 1], [12, 12]] as const) {
    test(`a formula scale of ${JSON.stringify(set)} is sent as ${JSON.stringify(sent)}`, { options: { ptPx: set } }, async ($, on) => {
      const clock = mock.clock(on)
      const backend = host(on)
      await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
      await clock.advance(0)
      const ui = await $.ui.mount({ ...reply('Has $x$.'), surface: 'terminal' })
      await clock.advance(100)
      expect(backend.requests[0]?.options.ptPx).toBe(sent)
      await ui.unmount()
    })
  }
})

describe('redraws', () => {
  test('a landed batch redraws only the replies that waited for it, never the whole transcript', async ($, on) => {
    const clock = mock.clock(on)
    const seen = redraws(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const a = await $.ui.mount({ ...reply('First $a_1$ here.', true, 'msg-a'), surface: 'terminal' })
    await clock.advance(100)
    expect(seen.sites).toEqual(['msg-a'])
    expect(await a.findAll({ type: 'Image' })).toHaveLength(1)

    const b = await $.ui.mount({ ...reply('Second $b_1$ and $b_2$.', true, 'msg-b'), surface: 'terminal' })
    await clock.advance(100)
    expect(seen.sites).toEqual(['msg-a', 'msg-b'])
    expect(await b.findAll({ type: 'Image' })).toHaveLength(2)
    expect(seen.invalidates).toBe(0)

    // Everything ready: drawing both again asks for nothing.
    await clock.advance(1000)
    expect(seen.sites).toEqual(['msg-a', 'msg-b'])
    await a.unmount()
    await b.unmount()
  })

  test('a ready reply drawn again returns the same tree, and a new width lays it out again', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const input = { ...reply('Same $s_1$ and $s_2$.', true, 'msg-same'), surface: 'terminal' as const }
    await $.ui.render(input)
    await clock.advance(100)
    const first = await $.ui.render(input)
    const again = await $.ui.render(input)
    expect(JSON.stringify(again)).toBe(JSON.stringify(first))
    const wide = await $.ui.render({ ...input, viewport: { columns: 120, rows: 40 } })
    expect(JSON.stringify(wide)).not.toBe(JSON.stringify(first))
    expect(backend.batches).toHaveLength(1)
  })

  test('benchmark: 50 replies of 20 formulas, drawn again once ready', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const replies = Array.from({ length: 50 }, (_, r) => {
      const paragraphs = Array.from({ length: 4 }, (_, p) =>
        Array.from({ length: 5 }, (_, k) => `term ${k} is $x_{${r}}^{${p * 5 + k}} + \\frac{1}{${k + 2}}$`).join(', ') + '.',
      )

      return { ...reply(paragraphs.join('\n\n'), r % 2 === 0, `bench-${r}`), surface: 'terminal' as const }
    })
    const plain = { ...reply('No formulas in this reply at all, just some prose.', true, 'bench-plain'), surface: 'terminal' as const }
    for (const input of replies) await $.ui.render(input)
    for (let round = 0; round < 10 && backend.batches.flat().length < 1000; round++) await clock.advance(100)
    expect(backend.batches.flat()).toHaveLength(1000)
    // The engine's own floor: a reply the hook hands straight on.
    let t0 = performance.now()
    for (let round = 0; round < 10; round++) for (let r = 0; r < 50; r++) await $.ui.render(plain)
    const floor = (performance.now() - t0) / 500
    t0 = performance.now()
    for (let round = 0; round < 10; round++) for (const input of replies) await $.ui.render(input)
    const ready = (performance.now() - t0) / 500
    t0 = performance.now()
    for (let round = 0; round < 3; round++) for (const input of replies) await $.ui.render({ ...input, viewport: { columns: 100 + round, rows: 40 } })
    const relayout = (performance.now() - t0) / 150
    ;(globalThis as { console?: { log: (text: string) => void } }).console?.log(`bench: per reply drawn again ${ready.toFixed(3)} ms (engine floor ${floor.toFixed(3)} ms); laid out anew ${relayout.toFixed(3)} ms`)
    expect(ready - floor).toBeLessThan(5)
    expect(backend.batches.flat()).toHaveLength(1000 + 3 * 0)
  })
})

describe('streaming', () => {
  const CHUNKS = [
    { kind: 'thinking' as const, index: 0, text: 'hmm $x$' },
    { kind: 'text' as const, index: 1, text: 'Energy is $E' },
    { kind: 'text' as const, index: 1, text: '=mc^2$, and ' },
    { kind: 'text' as const, index: 1, text: 'price $5; then $\\alp' },
    { kind: 'text' as const, index: 1, text: 'ha$ ends.\n\n```\n$code$\n```\n' },
  ]

  function model(on: On, gate: Promise<void>) {
    on('turn.step', async function* () {
      yield CHUNKS[0] as (typeof CHUNKS)[number]
      yield CHUNKS[1] as (typeof CHUNKS)[number]
      yield CHUNKS[2] as (typeof CHUNKS)[number]
      await gate
      yield CHUNKS[3] as (typeof CHUNKS)[number]
      yield CHUNKS[4] as (typeof CHUNKS)[number]

      return { turnId: 'turn-1', index: 0, answer: 'Energy...', toolUses: [], stopReason: 'end_turn' as const, usage: null }
    })
  }

  test('every chunk passes unchanged and in order; a formula closed mid-stream is queued before the stream ends', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    let open = () => {}
    model(on, new Promise<void>(resolve => {
      open = resolve
    }))
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const stream = $.turn.step(STEP)
    const out: unknown[] = []
    for (let k = 0; k < 3; k++) out.push((await stream.next()).value)
    // The stream is still open: E=mc^2 closed in the third chunk, and waits
    // a while for more formulas to share its backend call.
    await clock.advance(150)
    expect(backend.batches).toHaveLength(0)
    await clock.advance(400)
    expect(backend.batches.flat().map(item => item.latex)).toEqual(['E=mc^2'])
    open()
    for (;;) {
      const next = await stream.next()
      if (next.done) {
        expect((next.value as { answer: string }).answer).toBe('Energy...')
        break
      }
      out.push(next.value)
    }
    expect(out).toEqual(CHUNKS)
    // The block has ended: what it closed last is sent at once, not after the gathering wait.
    await clock.advance(0)
    // The price is no formula, the thinking and the code are not read.
    expect(backend.batches.flat().map(item => item.latex)).toEqual(['E=mc^2', '\\alpha'])

    // The finished block draws with its pictures at once and asks for nothing.
    const ui = await $.ui.mount({ ...reply('Energy is $E=mc^2$, and price $5; then $\\alpha$ ends.'), surface: 'terminal' })
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(2)
    await clock.advance(200)
    expect(backend.batches).toHaveLength(2)
    await ui.unmount()
  })

  // A tikz picture is kept per width: the prefetch must ask for the width
  // the draw will, or TeX draws it twice.
  for (const isWarm of [false, true]) {
    test(`a streamed tikz block is drawn by one TeX run${isWarm ? ', after a first reply' : ', in the first reply'}`, async ($, on) => {
      const clock = mock.clock(on)
      const backend = host(on)
      const text = 'Then:\n\n```tikz\n\\draw (0,0) circle (1);\n```\n\nDone.'
      on('turn.step', async function* () {
        yield { kind: 'text' as const, index: 0, text }

        return { turnId: 'turn-1', index: 0, answer: text, toolUses: [], stopReason: 'end_turn' as const, usage: null }
      })
      await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
      await clock.advance(0)
      if (isWarm) {
        const warm = await $.ui.mount({ ...reply('Before $x$.'), surface: 'terminal' })
        await clock.advance(1000)
        await warm.unmount()
      }
      const stream = $.turn.step(STEP)
      while (!(await stream.next()).done) {}
      await clock.advance(1000)
      // After a tool call, a text block has no bullet.
      const ui = await $.ui.mount({ ...reply(text, !isWarm, 'msg-2'), surface: 'terminal' })
      await clock.advance(1000)
      expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
      const widths = backend.requests.filter(request => request.items[0]?.kind === 'tikz').map(request => request.options.maxColumns)
      expect(widths).toEqual([78])
      await ui.unmount()
    })
  }

  test('a block that ends at a tool call sends its last formulas at once, even during a scan cooldown', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    const chunks = [
      { kind: 'text' as const, index: 0, text: 'We have $a+b$ and ' },
      { kind: 'text' as const, index: 0, text: 'also $c+d$.' },
      { kind: 'tool' as const, index: 1, id: 'call-1', name: 'Read' },
    ]
    on('turn.step', async function* () {
      for (const chunk of chunks) yield chunk

      return { turnId: 'turn-1', index: 0, answer: '', toolUses: [], stopReason: 'tool_use' as const, usage: null }
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const stream = $.turn.step(STEP)
    const out: unknown[] = []
    for (let k = 0; k < 3; k++) out.push((await stream.next()).value)
    // c+d closed while the block was cooling after the a+b scan; the tool chunk ended the block.
    await clock.advance(0)
    expect(backend.batches.flat().map(item => item.latex)).toEqual(['a+b', 'c+d'])
    expect(backend.batches).toHaveLength(1)
    expect(out).toEqual(chunks)
    await stream.next()
  })

  test('streamed formulas gather into few backend calls', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    const chunks = Array.from({ length: 40 }, (_, k) => ({ kind: 'text' as const, index: 0, text: `step ${k}: $x_{${k}}$ ` }))
    on('turn.step', async function* () {
      for (const chunk of chunks) {
        yield chunk
        await clock.advance(25)
      }

      return { turnId: 'turn-1', index: 0, answer: '', toolUses: [], stopReason: 'end_turn' as const, usage: null }
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    for await (const _ of $.turn.step(STEP)) {
      // passed on
    }
    await clock.advance(0)
    expect(backend.batches.flat()).toHaveLength(40)
    // One second of stream: a call per PREFETCH_MS at most, plus the block's end, not one per formula.
    expect(backend.batches.length).toBeLessThanOrEqual(5)
  })

  test('formulas streamed while a call runs gather for the next call too', async ($, on) => {
    const clock = mock.clock(on)
    // A backend that answers 100 ms (four chunks) later, as a warm daemon does.
    let now = 0
    const calls: { due: number; answer: () => void }[] = []
    const backend = host(on, HEALTHY, () => new Promise(resolve => calls.push({ due: now + 100, answer: () => resolve(undefined) })))
    const answerDue = () => {
      for (const call of calls.filter(c => c.due <= now)) {
        calls.splice(calls.indexOf(call), 1)
        call.answer()
      }
    }
    const chunks = Array.from({ length: 40 }, (_, k) => ({ kind: 'text' as const, index: 0, text: `step ${k}: $x_{${k}}$ ` }))
    on('turn.step', async function* () {
      for (const chunk of chunks) {
        yield chunk
        now += 25
        answerDue()
        await clock.advance(25)
      }

      return { turnId: 'turn-1', index: 0, answer: '', toolUses: [], stopReason: 'end_turn' as const, usage: null }
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    for await (const _ of $.turn.step(STEP)) {
      // passed on
    }
    for (let k = 0; k < 20; k++) {
      now += 25
      answerDue()
      await clock.advance(25)
    }
    expect(backend.batches.flat()).toHaveLength(40)
    // Without the second gathering each call took the 4 that came during the last one: 8 calls.
    expect(backend.batches.length).toBeLessThanOrEqual(4)
  })

  test('off: the stream is passed through and nothing is queued', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    model(on, Promise.resolve())
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await $.command.run({ ...RUN, command: 'typeset', args: 'off' })
    const out: unknown[] = []
    for await (const chunk of $.turn.step(STEP)) out.push(chunk)
    await clock.advance(200)
    expect(out).toEqual(CHUNKS)
    expect(backend.batches).toHaveLength(0)
    await $.command.run({ ...RUN, command: 'typeset', args: 'on' })
  })
})

// A top-level fence as the engine asks for it: open (no source yet) or closed.
const fence = (language: string, source: string, isClosed = true, requestId = 'fence-1', columns = 80) => ({
  plugin: 'typeset',
  component: 'CodeBlock' as const,
  requestId,
  viewport: { columns, rows: 40 },
  props: { language, source: isClosed ? source : '', isClosed },
})

describe('fenced blocks in the stream', () => {
  test('an open math, mermaid or tikz fence holds its source with one dim line', async ($, on) => {
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    for (const [language, label] of [
      ['math', 'formula'],
      ['mermaid', 'mermaid diagram'],
      ['tikz', 'tikz picture'],
    ] as const) {
      const ui = await $.ui.mount({ ...fence(language, '', false), surface: 'terminal' })
      const texts = await ui.findAll({ type: 'Text' })
      expect(texts.map(found => found.text)).toEqual([label])
      expect(dimmed(texts)).toEqual([label])
      await ui.unmount()
    }
  })

  test('a closed math fence draws its stand-in at once, then its picture when the batch lands', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    const seen = redraws(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)

    const ui = await $.ui.mount({ ...fence('math', '\\int_0^1 x^2\\,dx = \\frac{1}{3}'), surface: 'terminal' })
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(0)
    expect(dimmed(await ui.findAll({ type: 'Text' }))).toEqual(['∫₀¹ x² dx = ⅓'])
    await clock.advance(100)
    expect(backend.batches).toEqual([[{ latex: '\\int_0^1 x^2\\,dx = \\frac{1}{3}', display: true }]])
    expect(seen.sites).toEqual(['fence-1'])
    expect(seen.invalidates).toBe(0)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    // No bullet and no blank row above: the engine's preview draws those.
    expect(await ui.find({ type: 'Text', text: '●' })).toBeUndefined()
    expect(JSON.stringify(await ui.drawn())).not.toContain('"marginTop":1')
    await ui.unmount()
  })

  test('a closed math fence of definitions alone draws nothing, as in a finished reply', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...fence('math', '\\newcommand{\\R}{\\mathbb{R}}'), surface: 'terminal' })
    expect(await ui.findAll({ type: 'Text' })).toHaveLength(0)
    expect(await ui.findAll({ type: 'Markdown' })).toHaveLength(0)
    await clock.advance(100)
    expect(backend.batches).toHaveLength(0)
    await ui.unmount()
  })

  test('a closed mermaid fence draws its diagram, with no backend call', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...fence('mermaid', 'flowchart LR\n  A[开始] --> B[End]'), surface: 'terminal' })
    const art = (await ui.findAll({ type: 'Text' })).map(found => found.text ?? '').join('\n')
    expect(art).toMatch(/[┌─│└]/)
    expect(art).toContain('开始')
    await clock.advance(100)
    expect(backend.batches).toHaveLength(0)
    await ui.unmount()
  })

  test('a closed tikz fence keeps its held line until TeX draws it, then the picture', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...fence('tikz', '\\draw (0,0) circle (1);'), surface: 'terminal' })
    expect((await ui.findAll({ type: 'Text' })).map(found => found.text)).toEqual(['tikz picture'])
    expect(await ui.findAll({ type: 'Markdown' })).toHaveLength(0)
    await clock.advance(100)
    expect(backend.batches).toContainEqual([{ latex: '\\draw (0,0) circle (1);', display: true, kind: 'tikz' }])
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    await ui.unmount()
  })

  test('a reply that ends in a tikz fence keeps the held line when it is finished before TeX lands', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const source = '\\draw (0,0) circle (1);'
    const preview = await $.ui.mount({ ...fence('tikz', source), surface: 'terminal' })
    expect(dimmed(await preview.findAll({ type: 'Text' }))).toEqual(['tikz picture'])
    await preview.unmount()
    // The text block ends: the finished reply takes the preview's place while TeX still runs.
    const finished = await $.ui.mount({ ...reply(`A circle:\n\n\`\`\`tikz\n${source}\n\`\`\``), surface: 'terminal' })
    expect((await finished.findAll({ type: 'Markdown' })).map(item => (item.props as { text?: string }).text)).toEqual(['A circle:'])
    expect(dimmed(await finished.findAll({ type: 'Text' }))).toEqual(['tikz picture'])
    await clock.advance(100)
    expect(backend.batches.filter(batch => batch[0]?.kind === 'tikz')).toHaveLength(1)
    expect(await finished.findAll({ type: 'Image' })).toHaveLength(1)
    expect(dimmed(await finished.findAll({ type: 'Text' }))).toEqual([])
    await finished.unmount()
  })

  test('a closed mindmap fence keeps its held line until the renderer draws its tree', async ($, on) => {
    const clock = mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...fence('mermaid', 'mindmap\n  root((主题))\n    一\n    二'), surface: 'terminal' })
    expect((await ui.findAll({ type: 'Text' })).map(found => found.text)).toEqual(['mermaid diagram'])
    await clock.advance(100)
    const art = (await ui.findAll({ type: 'Text' })).map(found => found.text ?? '').join('\n')
    expect(art).toContain('主题')
    await ui.unmount()
  })

  test('a streamed math fence is typeset before it closes in the preview, at the width the preview asks', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    on('turn.step', async function* () {
      yield { kind: 'text' as const, index: 0, text: 'So:\n\n```math\nE = mc^2\n```\n\nand more' }

      return { turnId: 'turn-1', index: 0, answer: '', toolUses: [], stopReason: 'end_turn' as const, usage: null }
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    // A reply drawn earlier at 100 columns: the width the prerender guesses.
    const earlier = await $.ui.mount({ ...reply('Seen $y$.', true, 'msg-0', 100), surface: 'terminal' })
    await clock.advance(100)
    await earlier.unmount()
    for await (const _ of $.turn.step(STEP));
    await clock.advance(0)
    expect(backend.batches.flat().map(item => item.latex)).toContain('E = mc^2')
    const asked = backend.batches.length
    const ui = await $.ui.mount({ ...fence('math', 'E = mc^2', true, 'fence-2', 100), surface: 'terminal' })
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    await clock.advance(100)
    expect(backend.batches).toHaveLength(asked)
    await ui.unmount()
  })

  test('the finished reply draws a math fence as a display formula', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('So:\n\n```math\nE = mc^2\n```\n\nDone $x$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches.flat()).toEqual([
      { latex: 'E = mc^2', display: true },
      { latex: 'x', display: false },
    ])
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(2)
    expect(await ui.findAll({ type: 'Markdown' })).toHaveLength(1) // "So:"
    await ui.unmount()
  })

  test('off, and on another surface, fences are the engine\'s', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const desktop = await $.ui.mount({ ...fence('math', 'x^2'), surface: 'desktop' })
    expect((await desktop.find({ type: 'Text' }))?.text).toBe('engine')
    await desktop.unmount()
    await $.command.run({ ...RUN, command: 'typeset', args: 'off' })
    for (const isClosed of [false, true]) {
      const ui = await $.ui.mount({ ...fence('math', 'x^2', isClosed), surface: 'terminal' })
      expect((await ui.find({ type: 'Text' }))?.text).toBe('engine')
      await ui.unmount()
    }
    await clock.advance(100)
    expect(backend.batches).toHaveLength(0)
    await $.command.run({ ...RUN, command: 'typeset', args: 'on' })
  })

  test('another language never reaches the hook', async ($, on) => {
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    for (const language of ['latex', 'mathematica', 'js', '']) {
      const ui = await $.ui.mount({ ...fence(language, 'x^2'), surface: 'terminal' })
      expect((await ui.find({ type: 'Text' }))?.text).toBe('engine')
      await ui.unmount()
    }
  })
})

describe('reply macros', () => {
  test('the renderer gets the expanded formula, and a definition-only formula draws nothing', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('$$\\newcommand{\\norm}[1]{\\lVert #1 \\rVert}$$\n\nSo $\\norm{v} \\le 1$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches.flat()).toEqual([{ latex: '\\lVert v \\rVert \\le 1', display: false }])
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    await ui.unmount()
  })
})

describe('mermaid', () => {
  const FLOW = 'Here:\n\n```mermaid\nflowchart LR\n  A[开始] --> B[End]\n```\n\nDone.'

  test('a mermaid block draws as coloured box art, with no backend call', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(FLOW), surface: 'terminal' })
    expect(await ui.find({ type: 'Text', text: 'engine' })).toBeUndefined()
    const texts = await ui.findAll({ type: 'Text' })
    const art = texts.map(text => text.text ?? '').join('\n')
    expect(art).toMatch(/[┌─│└]/)
    expect(art).toContain('开始')
    expect(await ui.findAll({ type: 'Markdown' })).toHaveLength(2) // the prose around it
    // Light text colour (Latte): borders in Latte blue.
    expect(JSON.stringify(await ui.drawn())).toContain('#1e66f5')
    // Labels take the terminal's text colour, as the body text does: the
    // theme's 'text' is black under a light theme, unreadable on a dark terminal.
    const row = JSON.stringify(await ui.find({ type: 'Text', text: '开始' }))
    expect(row).toContain('"children":["开始"]')
    expect(row).not.toContain('"color":"text"')
    await clock.advance(100)
    expect(backend.batches).toHaveLength(0)
    await ui.unmount()
  })

  test('diagramColor off draws it in the text colour alone', { options: { diagramColor: false } }, async ($, on) => {
    const clock = mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(FLOW), surface: 'terminal' })
    const tree = JSON.stringify(await ui.drawn())
    expect(tree).not.toContain('#1e66f5')
    expect(tree).not.toContain('#7287fd')
    await ui.unmount()
  })

  test('a diagram it cannot draw shows its source and one dim reason line', async ($, on) => {
    const clock = mock.clock(on)
    host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('```mermaid\npie title Pets\n  "Dogs" : 386\n```'), surface: 'terminal' })
    const markdown = await ui.findAll({ type: 'Markdown' })
    expect(markdown.map(item => (item.props as { text?: string }).text)).toEqual(['```mermaid\npie title Pets\n  "Dogs" : 386\n```'])
    expect(await ui.find({ type: 'Text', text: /mermaid diagram shown as source/ })).toBeDefined()
    await ui.unmount()
  })
})

describe('mermaid trees', () => {
  const MINDMAP = 'A map:\n\n```mermaid\nmindmap\n  root((主题))\n    一\n    二\n```'
  const TREE_FLOW = 'A tree:\n\n```mermaid\nflowchart LR\n  R[主题] --> A[一]\n  R --> B[二]\n```'
  const text = async (ui: { findAll: (query: { type: 'Text' }) => Promise<{ text?: string }[]> }) => (await ui.findAll({ type: 'Text' })).map(item => item.text ?? '').join('\n')
  // A diagram item answered with an error, everything else as usual.
  const refusing = (error: string) => (request: Request) =>
    request.items.some(item => item.kind === 'diagram')
      ? ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results: request.items.map(item => (item.kind === 'diagram' ? { error } : { png: PNG, columns: 4, rows: 1, textRow: 0 })) }))
      : undefined

  test('a mindmap shows one dim line while the renderer draws it, then the tree', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(MINDMAP), surface: 'terminal' })
    const waiting = await ui.findAll({ type: 'Markdown' })
    expect(waiting.map(item => (item.props as { text?: string }).text)).toEqual(['A map:'])
    expect(dimmed(await ui.findAll({ type: 'Text' }))).toEqual(['mermaid diagram'])
    expect(await ui.find({ type: 'Text', text: /shown as source/ })).toBeUndefined()
    await clock.advance(100)
    expect(backend.batches).toEqual([[{ latex: 'mindmap\n  root((主题))\n    一\n    二', display: true, kind: 'diagram' }]])
    expect(backend.requests[0]?.options.maxColumns).toBe(255)
    const art = await text(ui)
    expect(art).toContain('├──')
    expect(art).toContain('二')
    expect((await ui.findAll({ type: 'Markdown' })).map(item => (item.props as { text?: string }).text)).toEqual(['A map:'])
    // The root's box in the border colour, the branches in the edge colour,
    // the labels in the text colour.
    expect(JSON.stringify(await ui.find({ type: 'Text', text: '╭──────╮' }))).toContain('#1e66f5')
    expect(JSON.stringify(await ui.find({ type: 'Text', text: '├──' }))).toContain('#7287fd')
    expect(JSON.stringify(await ui.find({ type: 'Text', text: '    ├── 一' }))).toContain('{"type":"Text","children":["一"]}')
    // Drawn: a redraw asks for nothing more.
    await clock.advance(1000)
    expect(backend.batches).toHaveLength(1)
    await ui.unmount()
  })

  test('a tree flowchart is drawn by the renderer, by beautiful-mermaid until then', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(TREE_FLOW), surface: 'terminal' })
    expect(await text(ui)).toContain('┌')
    await clock.advance(100)
    expect(backend.batches.flat()).toEqual([{ latex: 'flowchart LR\n  R[主题] --> A[一]\n  R --> B[二]', display: true, kind: 'diagram' }])
    const art = await text(ui)
    expect(art).toContain('╭──────╮')
    expect(art).not.toContain('┌')
    await ui.unmount()
  })

  test('a tree wider than the reply is asked for again at its width', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, HEALTHY, request =>
      request.items.some(item => item.kind === 'diagram')
        ? ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results: [{ lines: TREE, columns: Math.min(120, request.options.maxColumns ?? 255) }] }))
        : undefined,
    )
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(MINDMAP), surface: 'terminal' })
    await clock.advance(200)
    expect(backend.requests.map(request => request.options.maxColumns)).toEqual([255, 78])
    expect(await text(ui)).toContain('├──')
    await ui.unmount()
  })

  test('a flowchart the renderer says is not a tree is drawn by beautiful-mermaid, and not asked for again', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, HEALTHY, refusing('not a tree: it has a cycle'))
    const panesUi = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(TREE_FLOW), surface: 'terminal' })
    await clock.advance(100)
    const art = await text(ui)
    expect(art).toContain('┌')
    expect(art).not.toContain('shown as source')
    await clock.advance(1000)
    expect(backend.batches).toHaveLength(1)
    // Drawn after all: not among the errors /typeset status lists.
    const status = (await statusBand($, panesUi)).join('\n')
    expect(status).toContain('Cache')
    expect(status).not.toContain('not a tree')
    await ui.unmount()
  })

  test('a refusal that names a node "timed out" is kept, not asked for again', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on, HEALTHY, refusing('not a tree: Request timed out has two parents'))
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    for (let i = 0; i < 3; i++) {
      const ui = await $.ui.mount({ ...reply(TREE_FLOW), surface: 'terminal' })
      await clock.advance(100)
      expect(await text(ui)).toContain('┌')
      await ui.unmount()
    }
    expect(backend.batches).toHaveLength(1)
  })

  test('a mindmap the renderer refuses shows its source and why', async ($, on) => {
    const clock = mock.clock(on)
    host(on, HEALTHY, refusing('mindmap has more than one root'))
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(MINDMAP), surface: 'terminal' })
    await clock.advance(100)
    const reason = await ui.find({ type: 'Text', text: /mindmap shown as source/ })
    expect(reason?.text).toBe('mermaid mindmap shown as source: mindmap has more than one root')
    expect((await ui.findAll({ type: 'Markdown' })).map(item => (item.props as { text?: string }).text)).toContain('```mermaid\nmindmap\n  root((主题))\n    一\n    二\n```')
    await ui.unmount()
  })

  test('a mindmap streamed in a reply is drawn by the time the reply is', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    const chunks = [
      { kind: 'text' as const, index: 0, text: 'A map:\n\n```mermaid\nmindmap\n  root((主题))\n' },
      { kind: 'text' as const, index: 0, text: '    一\n    二\n```' },
    ]
    on('turn.step', async function* () {
      for (const chunk of chunks) yield chunk

      return { turnId: 'turn-1', index: 0, answer: '', toolUses: [], stopReason: 'end_turn' as const, usage: null }
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    for await (const _ of $.turn.step(STEP)) {
      // passed on
    }
    await clock.advance(0)
    expect(backend.batches.flat()).toEqual([{ latex: 'mindmap\n  root((主题))\n    一\n    二', display: true, kind: 'diagram' }])
    const ui = await $.ui.mount({ ...reply(MINDMAP), surface: 'terminal' })
    expect(await text(ui)).toContain('├──')
    await clock.advance(200)
    expect(backend.batches).toHaveLength(1)
    await ui.unmount()
  })

  test('without the renderer a tree flowchart is drawn by beautiful-mermaid, a mindmap shown as source', async ($, on) => {
    const clock = mock.clock(on)
    host(on, { ok: false, problems: ['typeset-render not found'] })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(100)
    const flow = await $.ui.mount({ ...reply(TREE_FLOW), surface: 'terminal' })
    expect(await text(flow)).toContain('┌')
    await flow.unmount()
    const map = await $.ui.mount({ ...reply(MINDMAP, true, 'msg-2'), surface: 'terminal' })
    expect(await map.find({ type: 'Text', text: /mermaid mindmap shown as source: typeset-render not found/ })).toBeDefined()
    await map.unmount()
  })
})

describe('TeX deferral', () => {
  const MIXED = 'Fast $a_1$ and slow $\\SI{3}{\\metre}$.'
  const WHY = 'unknown control sequence \\SI'
  const needsTex = (item: Item) => item.latex.includes('\\SI')

  // A renderer that defers the \SI formula to TeX, and holds each TeX call
  // until the test lets it land.
  function deferring(on: On) {
    const held: (() => void)[] = []
    const backend = host(on, HEALTHY, request => {
      if (request.items.some(item => item.engine === 'tex')) return new Promise<undefined>(resolve => held.push(() => resolve(undefined)))
      if (!request.items.some(needsTex)) return undefined
      const results = request.items.map(item => (needsTex(item) ? { deferred: true, ratexError: WHY } : { png: PNG, columns: 4, rows: 1, textRow: 0, engine: 'ratex' }))

      return ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results }))
    })

    return { backend, held }
  }

  test('the RaTeX formula lands after the first call, the deferred one after its TeX call', async ($, on) => {
    const clock = mock.clock(on)
    const seen = redraws(on)
    const { backend, held } = deferring(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(MIXED), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.requests[0]?.options).toMatchObject({ deferTex: true })
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    expect(seen.sites).toEqual(['msg-1'])
    // Sent again alone, straight to TeX, with why RaTeX refused it.
    expect(backend.batches[1]).toEqual([{ latex: '\\SI{3}{\\metre}', display: false, engine: 'tex', ratexError: WHY }])
    expect(held).toHaveLength(1)

    // A reply drawn while TeX runs does not wait for it.
    const later = await $.ui.mount({ ...reply('Then $b_1$.', true, 'msg-2'), surface: 'terminal' })
    await clock.advance(100)
    expect(await later.findAll({ type: 'Image' })).toHaveLength(1)
    expect(seen.sites).toEqual(['msg-1', 'msg-2'])

    held.shift()?.()
    await clock.advance(100)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(2)
    expect(seen.sites).toEqual(['msg-1', 'msg-2', 'msg-1'])
    expect(seen.invalidates).toBe(0)
    // Everything ready: drawing again asks for nothing.
    await clock.advance(1000)
    expect(backend.batches).toHaveLength(3)
    await ui.unmount()
    await later.unmount()
  })

  test('a reply that waits for TeX alone is drawn again once, when TeX lands', async ($, on) => {
    const clock = mock.clock(on)
    const seen = redraws(on)
    const { backend, held } = deferring(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('Only $\\SI{4}{\\metre}$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches).toHaveLength(2)
    expect(seen.sites).toEqual([])
    held.shift()?.()
    await clock.advance(100)
    expect(seen.sites).toEqual(['msg-1'])
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    await ui.unmount()
  })

  test('a renderer that does not defer answers both in the one call, as before', async ($, on) => {
    const clock = mock.clock(on)
    const seen = redraws(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(MIXED), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches).toEqual([
      [
        { latex: 'a_1', display: false },
        { latex: '\\SI{3}{\\metre}', display: false },
      ],
    ])
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(2)
    expect(seen.sites).toEqual(['msg-1'])
    await clock.advance(1000)
    expect(backend.batches).toHaveLength(1)
    await ui.unmount()
  })

  test('a deferred formula TeX refuses is logged once with both reasons; one that timed out is asked for again', async ($, on) => {
    const clock = mock.clock(on)
    let texCalls = 0
    const backend = host(on, HEALTHY, request => {
      const results = request.items.map(item =>
        item.engine === 'tex'
          ? item.latex.includes('\\bad')
            ? { error: `${item.ratexError}; TeX: ! Undefined control sequence.` }
            : ++texCalls === 1
              ? { error: 'timeout: the TeX time of this batch is used up' }
              : { png: PNG, columns: 4, rows: 1, textRow: 0, engine: 'tex' }
          : { deferred: true, ratexError: WHY },
      )

      return ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results }))
    })
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const view = await $.ui.mount({ ...reply('Bad $\\bad{1}$.'), surface: 'terminal' })
    await clock.advance(100)
    expect(await view.findAll({ type: 'Image' })).toHaveLength(0)
    await view.unmount()
    const slow = await $.ui.mount({ ...reply('Slow $\\slow{2}$.', true, 'msg-2'), surface: 'terminal' })
    await clock.advance(100)
    await clock.advance(100)
    expect(await slow.findAll({ type: 'Image' })).toHaveLength(1)
    await slow.unmount()
    // Each formula once to RaTeX and once to TeX; the timed-out one again.
    expect(backend.batches.map(batch => batch.map(item => item.engine ?? 'ratex'))).toEqual([['ratex'], ['tex'], ['ratex'], ['tex'], ['ratex'], ['tex']])
    const report = (await statusBand($, ui)).join('\n')
    expect(report).toContain(`${WHY}; TeX: ! Undefined control sequence.`)
    expect(report).not.toContain('timeout:')
  })
  test('a formula deferred by the call that found the colour and cell size is filed under the key they make', async ($, on) => {
    const clock = mock.clock(on)
    const seen = redraws(on)
    const { backend, held } = deferring(on)
    // No check answers: the first call's answer is what fills in 'auto'.
    let answerChecks = () => {}
    backend.holdChecks = new Promise<void>(resolve => {
      answerChecks = resolve
    })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(MIXED), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.requests[0]?.options).toMatchObject({ fg: 'auto', cell: 'auto' })
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    // The redraw for a_1 asks for the \SI formula under the new key and
    // finds it queued for TeX: it is not sent to RaTeX again.
    expect(backend.batches.map(batch => batch.map(item => item.engine ?? 'ratex'))).toEqual([['ratex', 'ratex'], ['tex']])
    expect(backend.requests[1]?.options).toMatchObject({ fg: '#4c4f69', cell: '19x42' })
    held.shift()?.()
    await clock.advance(100)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(2)
    expect(seen.sites).toEqual(['msg-1', 'msg-1'])
    await clock.advance(1000)
    expect(backend.batches).toHaveLength(2)
    answerChecks()
    await ui.unmount()
  })

  // Draws two replies that need TeX alone: the first one's TeX call is held
  // running, and the second's formula waits behind it as a draw's does.
  async function texWaiting($: Engine, clock: ReturnType<typeof mock.clock>, backend: Backend, held: (() => void)[]) {
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const first = await $.ui.mount({ ...reply('Only $\\SI{1}{\\metre}$.'), surface: 'terminal' })
    await clock.advance(100)
    const second = await $.ui.mount({ ...reply('Then $\\SI{2}{\\metre}$.', true, 'msg-2'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches.map(batch => batch.map(item => item.engine ?? 'ratex'))).toEqual([['ratex'], ['tex'], ['ratex']])
    expect(held).toHaveLength(1)

    return [first, second] as const
  }

  // The RaTeX calls made after the first `skip`.
  const ratexCalls = (backend: Backend, skip: number) => backend.batches.slice(skip).filter(batch => batch.every(item => item.engine !== 'tex'))

  test('a formula waiting behind a TeX call does not keep streamed formulas from gathering', async ($, on) => {
    const clock = mock.clock(on)
    const { backend, held } = deferring(on)
    const chunks = Array.from({ length: 40 }, (_, k) => ({ kind: 'text' as const, index: 0, text: `step ${k}: $x_{${k}}$ ` }))
    on('turn.step', async function* () {
      for (const chunk of chunks) {
        yield chunk
        await clock.advance(25)
      }

      return { turnId: 'turn-1', index: 0, answer: '', toolUses: [], stopReason: 'end_turn' as const, usage: null }
    })
    const [first, second] = await texWaiting($, clock, backend, held)
    for await (const _ of $.turn.step(STEP)) {
      // passed on
    }
    await clock.advance(0)
    expect(ratexCalls(backend, 3).flat()).toHaveLength(40)
    // As without TeX waiting: a call per PREFETCH_MS at most, plus the block's end.
    expect(ratexCalls(backend, 3).length).toBeLessThanOrEqual(5)
    held.shift()?.()
    await clock.advance(100)
    held.shift()?.()
    await clock.advance(100)
    expect(await first.findAll({ type: 'Image' })).toHaveLength(1)
    expect(await second.findAll({ type: 'Image' })).toHaveLength(1)
    await first.unmount()
    await second.unmount()
  })

  test('a block that ends with only TeX formulas waiting leaves the next prefetches to gather', async ($, on) => {
    const clock = mock.clock(on)
    const { backend, held } = deferring(on)
    let open = () => {}
    const gate = new Promise<void>(resolve => {
      open = resolve
    })
    let steps = 0
    on('turn.step', async function* () {
      steps += 1
      if (steps === 1) {
        yield { kind: 'text' as const, index: 0, text: 'No formulas here.' }
      } else {
        yield { kind: 'text' as const, index: 0, text: 'Now $y_1$ and ' }
        await gate
        yield { kind: 'text' as const, index: 0, text: 'more.' }
      }

      return { turnId: 'turn-1', index: 0, answer: '', toolUses: [], stopReason: 'end_turn' as const, usage: null }
    })
    const [first, second] = await texWaiting($, clock, backend, held)
    // Its end flushes, with nothing queued but the TeX formula.
    for await (const _ of $.turn.step(STEP)) {
      // passed on
    }
    await clock.advance(0)
    const stream = $.turn.step(STEP)
    await stream.next()
    // y_1 waits a while for more formulas to share its call.
    await clock.advance(150)
    expect(ratexCalls(backend, 3)).toHaveLength(0)
    await clock.advance(400)
    expect(ratexCalls(backend, 3)).toEqual([[{ latex: 'y_1', display: false }]])
    open()
    while (!(await stream.next()).done) {}
    held.shift()?.()
    await clock.advance(100)
    held.shift()?.()
    await clock.advance(100)
    await first.unmount()
    await second.unmount()
  })
})

describe('tikz', () => {
  const PICTURE = 'A circle:\n\n```tikz\n\\draw (0,0) circle (1);\n```\n\nAnd $x$.'

  test('a tikz block draws as a picture, asked for alone at the reply width', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(PICTURE), surface: 'terminal' })
    // One dim line while TeX draws it, never its source.
    const waiting = await ui.findAll({ type: 'Markdown' })
    expect(waiting.map(item => (item.props as { text?: string }).text)).toEqual(['A circle:'])
    expect(dimmed(await ui.findAll({ type: 'Text' }))).toContain('tikz picture')
    await clock.advance(100)
    expect(backend.batches).toContainEqual([{ latex: '\\draw (0,0) circle (1);', display: true, kind: 'tikz' }])
    expect(backend.batches).toContainEqual([{ latex: 'x', display: false }])
    const tikz = backend.requests.find(request => request.items[0]?.kind === 'tikz')
    expect(tikz?.options.maxColumns).toBe(78)
    const images = await ui.findAll({ type: 'Image' })
    expect(images).toHaveLength(2)
    expect(images.map(image => (image.props as { rows?: number }).rows)).toContain(9)
    expect(await ui.find({ type: 'Text', text: /shown as source/ })).toBeUndefined()
    // Drawn: a redraw asks for nothing more.
    const calls = backend.batches.length
    await clock.advance(1000)
    expect(backend.batches).toHaveLength(calls)
    await ui.unmount()
  })

  test('in a list item it hangs under the item text', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply('1. Draw:\n\n   ```tikz\n   \\draw (0,0) -- (1,1);\n   ```\n2. Done'), surface: 'terminal' })
    await clock.advance(100)
    expect(backend.batches.flat()).toContainEqual({ latex: '\\draw (0,0) -- (1,1);', display: true, kind: 'tikz' })
    expect(backend.requests.find(request => request.items[0]?.kind === 'tikz')?.options.maxColumns).toBe(75)
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1)
    await ui.unmount()
  })

  test('a block TeX cannot draw shows its source and one dim reason line', async ($, on) => {
    const clock = mock.clock(on)
    host(on, HEALTHY, request =>
      request.items[0]?.kind === 'tikz'
        ? ran(JSON.stringify({ cell: { width: 19, height: 42 }, fg: '#4c4f69', results: [{ error: 'tikz pictures need TeX Live and Ghostscript: gs not found' }] }))
        : undefined,
    )
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const ui = await $.ui.mount({ ...reply(PICTURE), surface: 'terminal' })
    await clock.advance(100)
    const markdown = await ui.findAll({ type: 'Markdown' })
    expect(markdown.map(item => (item.props as { text?: string }).text)).toContain('```tikz\n\\draw (0,0) circle (1);\n```')
    const reason = await ui.find({ type: 'Text', text: /tikz picture shown as source/ })
    expect(reason?.text).toBe('tikz picture shown as source: tikz pictures need TeX Live and Ghostscript: gs not found')
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(1) // the formula alone
    await ui.unmount()
  })

  test('a renderer that cannot run shows the source with its reason', async ($, on) => {
    const clock = mock.clock(on)
    host(on, { ok: false, problems: ['typeset-render not found'] })
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(100)
    const ui = await $.ui.mount({ ...reply(PICTURE), surface: 'terminal' })
    await clock.advance(100)
    expect(await ui.find({ type: 'Text', text: /tikz picture shown as source: typeset-render not found/ })).toBeDefined()
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(0)
    await ui.unmount()
  })
})

describe('status', () => {
  test('the band opens on the latest health check, the polling one too', async ($, on) => {
    const clock = mock.clock(on)
    const health: Record<string, unknown> = { ok: false, problems: ['typeset-render not found'] }
    const backend = host(on, health)
    const ui = panes(on)
    let release = () => {}
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    expect(backend.checks).toBe(1)
    // Repaired: the polling's next check finds it ready.
    Object.assign(health, HEALTHY)
    await clock.advance(65_000)
    expect(backend.checks).toBe(2)
    // The band's own check is held: what it opens on is the polling's answer.
    backend.holdChecks = new Promise<void>(resolve => {
      release = resolve
    })
    const lines = await statusBand($, ui)
    expect(lines).toContain('engine       ● ready      typeset-render 4.0.0 · ratex')
    expect(lines.join('\n')).not.toContain('not ready')
    release()
    await clock.advance(0)
  })

  test('lists the renderer, CJK font, packages, macros and diagram colour', { options: { packages: 'physics', macros: '\\newcommand{\\a}{1}\n\\DeclareMathOperator{\\tr}{tr}' } }, async ($, on) => {
    host(on)
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    const lines = await statusBand($, ui)
    expect(lines).toContain('engine       ● ready      typeset-render 4.0.0 · ratex')
    expect(lines).toContain('CJK font       /fonts/NotoSerifCJK-Regular.ttc#2')
    expect(lines).toContain('packages       physics')
    expect(lines).toContain('macros         2 definitions')
    expect(lines.some(line => line.startsWith('diagrams       colour'))).toBe(true)
    expect(lines).toContain('prompt hint    on')
    expect(lines).toContain('TeX          ● on         found latex · dvipng · dvips · gs · tikz-cd')
  })

  test('the TeX line says what is missing, or that the fallback is off', async ($, on) => {
    host(on, { ...HEALTHY, tex: { latex: false, dvipng: false, dvips: false, gs: true, tikzCd: false, works: null } })
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    const text = (await statusBand($, ui)).join('\n')
    expect(text).toContain('TeX            not available   missing latex · dvipng · dvips · tikz-cd')
  })

  test('a TeX fallback whose test failed marks the summary broken too', async ($, on) => {
    host(on, { ...HEALTHY, tex: { ...HEALTHY.tex, works: false } })
    panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await $.command.run({ ...RUN, command: 'typeset', args: 'status' })
    const band = await $.ui.mount({ ...BAND, surface: 'terminal' })
    expect(await band.find({ type: 'Text', text: /· TeX failed ·/ })).toBeDefined()
    expect((await band.find({ type: 'Text', text: '● ' }))?.props).toMatchObject({ color: 'error' })
    await band.unmount()
  })

  test('texFallback off: the TeX line says so', { options: { texFallback: false } }, async ($, on) => {
    host(on)
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    const text = (await statusBand($, ui)).join('\n')
    expect(text).toContain('TeX            off')
    expect(text).toContain('texFallback')
  })

  test('no CJK font, no extra packages or macros', async ($, on) => {
    host(on, { ...HEALTHY, cjkFont: null })
    const ui = panes(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    const lines = await statusBand($, ui)
    expect(lines).toContain('CJK font       none found')
    expect(lines).toContain('packages       none extra')
    expect(lines).toContain('macros         0 definitions')
  })
})

describe('demo', () => {
  test('the demo output draws formulas, a reply macro and a diagram', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    const { text } = await $.command.run({ ...RUN, command: 'typeset', args: 'demo' })
    const ui = await $.ui.mount({
      plugin: 'typeset',
      component: 'CommandOutput',
      requestId: 'demo-1',
      viewport: { columns: 100, rows: 40 },
      props: { command: 'typeset', args: 'demo', text: text ?? '', isErrored: false },
      surface: 'terminal',
    })
    await clock.advance(100)
    expect(await ui.findAll({ type: 'Image' })).not.toHaveLength(0)
    const latex = backend.batches.flat().map(item => item.latex)
    expect(latex).toContain('\\operatorname{tr} A \\in \\mathbb{R}')
    expect(latex.some(item => item.includes('newcommand'))).toBe(false)
    const art = (await ui.findAll({ type: 'Text' })).map(found => found.text ?? '').join('\n')
    expect(art).toContain('回复 reply')
    expect(art).toContain('picture')
    expect(art).toContain('text')
    expect(art).not.toContain('shown as source')
    await ui.unmount()
  })

  test('off: the demo output is left to the engine too', async ($, on) => {
    const clock = mock.clock(on)
    const backend = host(on)
    await $.session.start({ cwd: '/', surface: 'terminal', isInteractive: true })
    await clock.advance(0)
    await $.command.run({ ...RUN, command: 'typeset', args: 'off' })
    const { text } = await $.command.run({ ...RUN, command: 'typeset', args: 'demo' })
    const ui = await $.ui.mount({
      plugin: 'typeset',
      component: 'CommandOutput',
      requestId: 'demo-1',
      viewport: { columns: 100, rows: 40 },
      props: { command: 'typeset', args: 'demo', text: text ?? '', isErrored: false },
      surface: 'terminal',
    })
    await clock.advance(100)
    expect((await ui.find({ type: 'Text' }))?.text).toBe('engine')
    expect(await ui.findAll({ type: 'Image' })).toHaveLength(0)
    expect(backend.batches).toHaveLength(0)
    await ui.unmount()
  })
})
