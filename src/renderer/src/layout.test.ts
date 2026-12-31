import { describe, expect, it, vi } from 'vitest'

vi.mock('./api', () => ({ bridge: {}, engine: {} }))

import { DECODER_DEFAULTS } from './actions'
import { analogRange, drawFrame } from './draw'
import { CH_H, channelTrackKey, DEC_H, decoderTrackKey, layoutRows, rowTrackKey, type Row } from './layout'
import { makeChannels } from './store'
import type { AnalogChannel, CausalTrace, DecoderInst } from './types'

const uartDec = (id = 1): DecoderInst => ({
  id,
  name: 'UART',
  color: '#7c6cff',
  config: { ...DECODER_DEFAULTS.uart, channel: 0 },
  rows: ['Data', 'Errors'],
  visible: true
})

const i2cDec = (id = 2): DecoderInst => ({
  id,
  name: 'I²C',
  color: '#22d3ee',
  config: { ...DECODER_DEFAULTS.i2c, scl: 1, sda: 2 },
  rows: ['Data', 'Events'],
  visible: true
})

describe('layoutRows', () => {
  it('gives channels and analog tracks the heights set by the user', () => {
    const analog = { index: 0, name: 'A4', unit: 'V', color: '#fff', visible: true, samples: 1, min: 0, max: 1 } as AnalogChannel
    const rows = layoutRows(makeChannels(2), [uartDec(1)], { analogChannels: [analog], rowHeights: { 'ch:0': 100, 'an:A4': 200, 'an:A0': 300 } })
    expect(rows.map((r) => [rowTrackKey(r), r.y, r.h])).toEqual([
      ['ch:0', 0, 100],
      ['dec:1:0', 100, DEC_H],
      ['dec:1:1', 100 + DEC_H, DEC_H],
      ['ch:1', 100 + 2 * DEC_H, CH_H],
      ['an:0', 100 + 2 * DEC_H + CH_H, 200]
    ])
  })

  it('scales channels and analog tracks by one factor to a given height', () => {
    const analog = { index: 0, name: 'A0', unit: 'V', color: '#fff', visible: true, samples: 1, min: 0, max: 1 } as AnalogChannel
    const fit = (fitHeight: number, rowHeights = {}) =>
      layoutRows(makeChannels(3), [uartDec(1)], { analogChannels: [analog], rowHeights, fitHeight })
    const total = (rows: Row[]) => rows.at(-1)!.y + rows.at(-1)!.h
    const heights = (rows: Row[]) => Object.fromEntries(rows.map((r) => [rowTrackKey(r), r.h]))

    // 3 × 44 + 72 = 204 px of channels, doubled, plus two decoder rows that keep their height.
    expect(heights(fit(408 + 2 * DEC_H))).toEqual({ 'ch:0': 88, 'dec:1:0': DEC_H, 'dec:1:1': DEC_H, 'ch:1': 88, 'ch:2': 88, 'an:0': 144 })
    expect(heights(fit(496 + 2 * DEC_H, { 'ch:0': 88 }))['ch:0']).toBe(176)
    for (const h of [333, 401.7, 1000, 2000]) {
      const rows = fit(h)
      expect(total(rows)).toBe(Math.floor(h))
      rows.slice(1).forEach((r, i) => expect(r.y).toBe(rows[i].y + rows[i].h))
    }
    // The tall one gives way once the others are at their minimum of 28 and 44.
    expect(heights(fit(200 + 2 * DEC_H, { 'ch:0': 400 }))).toMatchObject({ 'ch:0': 100, 'ch:1': 28, 'ch:2': 28, 'an:0': 44 })
    expect(heights(fit(50))).toMatchObject({ 'ch:0': 28, 'ch:1': 28, 'ch:2': 28, 'an:0': 44 })
    expect(layoutRows([], [], { fitHeight: 500 })).toEqual([])
  })

  it('places decoders directly below the last visible channel they read by default', () => {
    const rows = layoutRows(makeChannels(4), [uartDec(1), i2cDec(2)])
    expect(rows.map(rowTrackKey)).toEqual([
      'ch:0',
      'dec:1:0',
      'dec:1:1',
      'ch:1',
      'ch:2',
      'dec:2:0',
      'dec:2:1',
      'ch:3'
    ])
    // Verify contiguous Y coordinates and row heights.
    let expectedY = 0
    for (const r of rows) {
      expect(r.y).toBe(expectedY)
      expect(r.h).toBe(r.kind === 'channel' ? CH_H : DEC_H)
      expectedY += r.h
    }
  })

  it('places decoders directly above the first visible channel they read when decoderPlacement is "above"', () => {
    const rows = layoutRows(makeChannels(4), [uartDec(1), i2cDec(2)], { decoderPlacement: 'above' })
    expect(rows.map(rowTrackKey)).toEqual([
      'dec:1:0',
      'dec:1:1',
      'ch:0',
      'dec:2:0',
      'dec:2:1',
      'ch:1',
      'ch:2',
      'ch:3'
    ])
    expect(rows[0].y).toBe(0)
    expect(rows[2].y).toBe(DEC_H * 2) // D0 starts right below UART's 2 rows
  })

  it('places decoders whose channels are hidden at the bottom (below) or top (above)', () => {
    const chs = makeChannels(4).map((c) => (c.index === 0 ? { ...c, visible: false } : c))
    const below = layoutRows(chs, [uartDec(1)], { decoderPlacement: 'below' })
    expect(below.map(rowTrackKey)).toEqual(['ch:1', 'ch:2', 'ch:3', 'dec:1:0', 'dec:1:1'])

    const above = layoutRows(chs, [uartDec(1)], { decoderPlacement: 'above' })
    expect(above.map(rowTrackKey)).toEqual(['dec:1:0', 'dec:1:1', 'ch:1', 'ch:2', 'ch:3'])
  })

  it('supports reverseChannels (bottom-up) with both below and above decoder placement', () => {
    const chs = makeChannels(4)
    const bottomUpBelow = layoutRows(chs, [uartDec(1), i2cDec(2)], { decoderPlacement: 'below', reverseChannels: true })
    expect(bottomUpBelow.map(rowTrackKey)).toEqual([
      'ch:3',
      'ch:2',
      'ch:1',
      'dec:2:0',
      'dec:2:1',
      'ch:0',
      'dec:1:0',
      'dec:1:1'
    ])

    const bottomUpAbove = layoutRows(chs, [uartDec(1), i2cDec(2)], { decoderPlacement: 'above', reverseChannels: true })
    expect(bottomUpAbove.map(rowTrackKey)).toEqual([
      'ch:3',
      'dec:2:0',
      'dec:2:1',
      'ch:2',
      'ch:1',
      'dec:1:0',
      'dec:1:1',
      'ch:0'
    ])
  })

  it('respects custom interleaved trackOrder and inserts newly added decoders at their anchor', () => {
    const chs = makeChannels(4)
    const customOrder = [
      decoderTrackKey(2, 0),
      channelTrackKey(0),
      decoderTrackKey(1, 0),
      channelTrackKey(1),
      channelTrackKey(2),
      decoderTrackKey(2, 1),
      channelTrackKey(3)
    ]
    // Notice dec:1:1 is omitted from customOrder (simulating a new row) — it should follow dec:1:0.
    const rows = layoutRows(chs, [uartDec(1), i2cDec(2)], { trackOrder: customOrder })
    expect(rows.map(rowTrackKey)).toEqual([
      'dec:2:0',
      'ch:0',
      'dec:1:0',
      'dec:1:1',
      'ch:1',
      'ch:2',
      'dec:2:1',
      'ch:3'
    ])
    expect(rows[0].y).toBe(0)
    expect(rows[1].y).toBe(DEC_H)
    expect(rows[2].y).toBe(DEC_H + CH_H)
  })

  it('keeps causal trace arcs and timing brackets aligned to reordered decoder and channel Y-coordinates', () => {
    const chs = makeChannels(4)
    const decs = [uartDec(1), i2cDec(2)]
    const customOrder = [decoderTrackKey(2, 0), channelTrackKey(0), channelTrackKey(1), channelTrackKey(2), channelTrackKey(3)]
    const rows = layoutRows(chs, decs, { trackOrder: customOrder })
    const i2cRow = rows.find((r) => r.kind === 'decoder' && r.dec.id === 2 && r.row === 0)!
    const ch0Row = rows.find((r) => r.kind === 'channel' && r.ch.index === 0)!

    const moves: [number, number][] = []
    const ctx = {
      save: vi.fn(),
      restore: vi.fn(),
      beginPath: vi.fn(),
      rect: vi.fn(),
      clip: vi.fn(),
      translate: vi.fn(),
      fillRect: vi.fn(),
      strokeRect: vi.fn(),
      moveTo: vi.fn((x: number, y: number) => moves.push([x, y])),
      lineTo: vi.fn(),
      bezierCurveTo: vi.fn(),
      closePath: vi.fn(),
      stroke: vi.fn(),
      fill: vi.fn(),
      arc: vi.fn(),
      roundRect: vi.fn(),
      setLineDash: vi.fn(),
      fillText: vi.fn(),
      measureText: vi.fn(() => ({ width: 40 })),
      fillStyle: '',
      strokeStyle: '',
      lineWidth: 1,
      lineJoin: 'miter',
      font: '',
      textBaseline: 'middle',
      textAlign: 'left'
    } as unknown as CanvasRenderingContext2D

    const trace: CausalTrace = {
      id: 1,
      status: 'complete',
      stalledAtHop: null,
      totalUs: 10,
      events: [
        {
          stageIndex: 0,
          rowKey: { kind: 'channel', channel: 0 },
          startSample: 100,
          endSample: 120,
          anchorSample: 120,
          summary: 'rise',
          deltaFromPrevUs: null
        },
        {
          stageIndex: 1,
          rowKey: { kind: 'decoder', decoderId: 2, row: 0 },
          startSample: 300,
          endSample: 340,
          anchorSample: 340,
          summary: '0x50',
          deltaFromPrevUs: 10
        }
      ]
    }

    drawFrame(ctx, 800, 400, 1, {
      view: { start: 0, spp: 1 },
      samplerate: 1_000_000,
      samples: 1000,
      trigger: null,
      rows,
      scrollY: 0,
      wave: null,
      annotations: new Map(),
      markers: [],
      hover: null,
      measurement: null,
      hoverChannel: null,
      highlight: null,
      burst: null,
      causalTrace: trace,
      contractBracket: {
        ruleId: 'r1',
        srcCh: 0,
        dstCh: 2,
        srcSample: 100,
        dstSample: 250,
        label: '150 µs',
        status: 'pass'
      }
    })

    // Causal arc moves from ch0Row center (y = DEC_H + CH_H / 2) up to i2cRow center (y = DEC_H / 2).
    expect(moves.some(([, y]) => Math.abs(y - (ch0Row.y + ch0Row.h / 2)) < 0.01)).toBe(true)
    const bezierCalls = vi.mocked(ctx.bezierCurveTo).mock.calls
    expect(bezierCalls.length).toBeGreaterThan(0)
    expect(bezierCalls[0][5]).toBeCloseTo(i2cRow.y + i2cRow.h / 2, 2)
  })

  it('marks samples with dots once zoomed in far enough', () => {
    const analog = { index: 0, name: 'A0', unit: 'V', color: '#fff', visible: true, samples: 3, min: 0, max: 1 } as AnalogChannel
    const rows = layoutRows(makeChannels(1), [], { analogChannels: [analog] })
    const dots = (spp: number) => {
      const arcs: [number, number][] = []
      const ctx = new Proxy({} as Record<string, unknown>, {
        get: (t, k: string) =>
          k === 'arc' ? (x: number, y: number) => arcs.push([x, y]) : k === 'measureText' ? () => ({ width: 40 }) : (t[k] ?? (() => {}))
      }) as unknown as CanvasRenderingContext2D
      drawFrame(ctx, 800, 400, 1, {
        view: { start: 10, spp },
        samplerate: 1_000_000,
        samples: 1000,
        trigger: null,
        rows,
        scrollY: 0,
        wave: { kind: 'raw', data: new Uint16Array([0, 1, 0]), first: 10 },
        analogWaves: new Map([[0, { kind: 'raw', data: new Float32Array([0, NaN, 1]), start: 10, step: 1 }]]),
        annotations: new Map(),
        markers: [],
        hover: null,
        measurement: null,
        hoverChannel: null,
        highlight: null,
        burst: null
      })
      return arcs
    }
    // 16 px per sample.
    const near = dots(1 / 16)
    expect(near.map(([x]) => x)).toEqual([0, 16, 32, 0, 32])
    expect(near[0][1]).toBeGreaterThan(near[1][1])
    expect(near[2][1]).toBe(near[0][1])
    expect(near[3][1]).toBeGreaterThan(near[4][1])
    // 4 px per sample: no room.
    expect(dots(1 / 4)).toEqual([])
  })

  it('groups stacked child decoder rows directly beneath (or above) their parent recursively', () => {
    const chs = makeChannels(4)
    const parent = i2cDec(2)
    const filter: DecoderInst = {
      id: 10,
      name: 'I2C Filter',
      color: '#f59e0b',
      config: { kind: 'sigrok', decoderId: 'i2cfilter', channels: {}, options: {}, parentId: 2 },
      rows: ['Filtered'],
      visible: true
    }
    const eeprom: DecoderInst = {
      id: 11,
      name: '24xx EEPROM',
      color: '#34d399',
      config: { kind: 'sigrok', decoderId: 'eeprom24xx', channels: {}, options: {}, parentId: 10 },
      rows: ['Operations', 'Warnings'],
      visible: true
    }

    const below = layoutRows(chs, [uartDec(1), parent, filter, eeprom], { decoderPlacement: 'below' })
    expect(below.map(rowTrackKey)).toEqual([
      'ch:0',
      'dec:1:0',
      'dec:1:1',
      'ch:1',
      'ch:2',
      'dec:2:0',
      'dec:2:1',
      'dec:10:0',
      'dec:11:0',
      'dec:11:1',
      'ch:3'
    ])
    const filterRowBelow = below.find((r) => r.kind === 'decoder' && r.dec.id === 10)!
    const eepromRowBelow = below.find((r) => r.kind === 'decoder' && r.dec.id === 11)!
    expect(filterRowBelow.kind === 'decoder' && filterRowBelow.stackDepth).toBe(1)
    expect(eepromRowBelow.kind === 'decoder' && eepromRowBelow.stackDepth).toBe(2)

    const above = layoutRows(chs, [parent, filter, eeprom], { decoderPlacement: 'above' })
    expect(above.map(rowTrackKey)).toEqual([
      'ch:0',
      'dec:11:0',
      'dec:11:1',
      'dec:10:0',
      'dec:2:0',
      'dec:2:1',
      'ch:1',
      'ch:2',
      'ch:3'
    ])
  })
})

describe('analogRange', () => {
  it('fits the visible signal with room around it, or else the whole capture', () => {
    const near = (got: number[], want: number[]) => want.forEach((w, i) => expect(got[i]).toBeCloseTo(w))
    near(analogRange(0, 10, { data: new Float32Array([1, NaN, 3]) }), [0.8, 3.2])
    near(analogRange(0, 10, null), [-1, 11])
    near(analogRange(2, 2, null), [1.4, 2.6])
  })
})
