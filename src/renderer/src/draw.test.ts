import { describe, expect, it, vi } from 'vitest'
import type { Frame } from './draw'
import type { AnalogChannel, Channel } from './types'

vi.stubGlobal('window', { edgewise: { call: vi.fn() } })
const { drawFrame } = await import('./draw')
const { layoutRows, RULER_H } = await import('./layout')

type Rect = { x: number; y: number; w: number; h: number; style: string }

/** Draws zoomed out and returns the bars, and the most corners any line had. */
function draw(f: Partial<Frame>, dpr = 1) {
  const rects: Rect[] = []
  let corners = 0
  let longest = 0
  const state: Record<string, unknown> = { fillStyle: '' }
  const ctx = new Proxy(state, {
    get: (t, k: string) => {
      if (k === 'fillRect') return (x: number, y: number, w: number, h: number) => rects.push({ x, y, w, h, style: String(t.fillStyle) })
      if (k === 'beginPath') return () => (corners = 0)
      if (k === 'lineTo') return () => (longest = Math.max(longest, ++corners))
      if (k === 'measureText') return () => ({ width: 40 })
      return t[k] ?? (() => {})
    }
  }) as unknown as CanvasRenderingContext2D
  drawFrame(ctx, 800, 400, dpr, {
    view: { start: 0, spp: 100 },
    samplerate: 1_000_000,
    samples: 80_000,
    trigger: null,
    rows: [],
    scrollY: 0,
    wave: null,
    annotations: new Map(),
    markers: [],
    hover: null,
    measurement: null,
    hoverChannel: null,
    highlight: null,
    burst: null,
    ...f
  })
  return { rects, longest }
}

const RED = '#ff0000'
const digital = (cols: [first: number, changed: number][], dpr = 1, more: Partial<Frame> = {}) => {
  const rows = layoutRows([{ index: 0, name: 'D0', color: RED, visible: true, trigger: null } as Channel], [])
  const data = new Uint16Array(cols.flat())
  const r = draw({ rows, wave: { kind: 'lod', data, start: 0, spp: 100 }, ...more }, dpr)
  return { ...r, trace: r.rects.filter((b) => b.style === RED) }
}

describe('zoomed-out digital traces', () => {
  it('draws one bar per stretch of the same level and one per edge', () => {
    // Low for 3 columns, rising in the fourth, then high.
    const { trace, longest } = digital([[0, 0], [0, 0], [0, 0], [0, 1], [1, 0], [1, 0]])
    expect(trace).toHaveLength(3)
    const [high, low, edge] = trace
    expect([high.x, high.w]).toEqual([4, 2])
    expect([low.x, low.w]).toEqual([0, 3])
    expect(low.y).toBeGreaterThan(high.y)
    // The edge joins both levels.
    expect(edge.x).toBe(3)
    expect(edge.y).toBe(high.y)
    expect(edge.y + edge.h).toBe(low.y + low.h)
    expect(longest).toBeLessThanOrEqual(1)
  })

  it('joins busy columns into one block', () => {
    const { trace } = digital(Array.from({ length: 500 }, (_, i) => [i % 2, 1] as [number, number]))
    expect(trace).toHaveLength(1)
    expect([trace[0].x, trace[0].w]).toEqual([0, 500])
  })

  it('shows an edge that lies exactly between two columns', () => {
    const { trace } = digital([[0, 0], [0, 0], [1, 0], [1, 0]])
    expect(trace.filter((b) => b.h > 10)).toHaveLength(1)
  })

  it('lies on whole screen pixels at any scale', () => {
    for (const dpr of [1, 1.25, 1.5, 2]) {
      const { trace } = digital([[0, 0], [0, 1], [1, 0], [1, 0]], dpr)
      for (const b of trace) {
        const top = (b.y + RULER_H) * dpr
        expect(top).toBeCloseTo(Math.round(top), 6)
        expect(b.h * dpr).toBeCloseTo(Math.round(b.h * dpr), 6)
      }
    }
  })

  it('draws ghosts without long lines', () => {
    const cols = Array.from({ length: 800 }, (_, i) => [(i >> 2) & 1, i % 4 === 3 ? 1 : 0]).flat()
    const { longest, rects } = digital([[0, 0]], 1, { ghosts: [new Uint16Array(cols)] })
    expect(longest).toBeLessThanOrEqual(1)
    expect(rects.length).toBeGreaterThan(400)
  })
})

describe('zoomed-out analog traces', () => {
  const analog = (cols: [lo: number, hi: number][]) => {
    const ch: AnalogChannel = { index: 0, name: 'A0', unit: 'V', color: RED, visible: true }
    const rows = layoutRows([], [], { analogChannels: [ch] })
    const r = draw({ rows, analogWaves: new Map([[0, { kind: 'lod', data: new Float32Array(cols.flat()), start: 0, spp: 100 }]]) })
    return { ...r, line: r.rects.filter((b) => b.style === RED) }
  }

  it('leaves no gap on slopes', () => {
    const { line, longest } = analog(Array.from({ length: 100 }, (_, i) => [i / 10, i / 10] as [number, number]))
    expect(line).toHaveLength(100)
    for (let i = 1; i < line.length; i++) {
      expect(line[i].x).toBeLessThanOrEqual(line[i - 1].x + line[i - 1].w)
      expect(line[i].y + line[i].h).toBeGreaterThanOrEqual(line[i - 1].y)
    }
    expect(longest).toBeLessThanOrEqual(1)
  })

  it('joins alike columns and leaves out missing samples', () => {
    const { line } = analog([[0, 1], [0, 1], [0, 1], [NaN, NaN], [0, 1], [0, 1]])
    expect(line.map((b) => [Math.abs(Math.round(b.x)), Math.round(b.w)])).toEqual([[0, 3], [4, 2]])
  })
})
