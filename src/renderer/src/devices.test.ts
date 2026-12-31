import { describe, expect, it } from 'vitest'
import {
  analogDevice,
  channelDevice,
  channelIndexes,
  clockDevice,
  devicePart,
  deviceParts,
  formatOffset,
  knownDrift,
  moveChannel,
  movePipelines,
  moveRowKey,
  moveRules,
  ownAnalog,
  ownChannel,
  ownView,
  parseOffset,
  placementKey,
  rememberDrift,
  shortDeviceName,
  slotMap,
  triggerSummary,
  uniqueDeviceName
} from './devices'

const device = (start: number, step: number, samples: number) => ({ start, step, samples }) as any

describe('several devices on one time axis', () => {
  it('numbers channels by device', () => {
    expect([0, 63, 64, 200].map((c) => [channelDevice(c), ownChannel(c)])).toEqual([[0, 0], [0, 63], [1, 0], [3, 8]])
    expect([1, 17].map((c) => [analogDevice(c), ownAnalog(c)])).toEqual([[0, 1], [1, 1]])
  })

  it('treats a single device as the axis itself', () => {
    const status = { samples: 500 }
    expect(deviceParts(status)).toEqual([{ start: 0, step: 1, samples: 500 }])
    expect(devicePart(status, 1)).toBeNull()
    expect(ownView({ start: 12, spp: 3 }, devicePart(status, 0)!)).toEqual({ start: 12, spp: 3 })
    expect(placementKey(status)).toBe('')
  })

  it("converts the view to a device's own samples", () => {
    const status = { samples: 1000, devices: [device(0, 1, 1000), device(100, 4, 200)] }
    expect(ownView({ start: 60, spp: 2 }, devicePart(status, 1)!)).toEqual({ start: -10, spp: 0.5 })
    const moved = { ...status, devices: [status.devices[0], device(101, 4, 200)] }
    expect(placementKey(moved)).not.toBe(placementKey(status))
  })
})

describe('choosing devices', () => {
  it('makes short, unique names', () => {
    expect(shortDeviceName('Demo device')).toBe('Demo')
    expect(shortDeviceName('Demo device 2')).toBe('Demo 2')
    expect(shortDeviceName('Demo oscilloscope')).toBe('Demo scope')
    expect(shortDeviceName('Demo device', ['Demo'])).toBe('Demo 2')
    expect(shortDeviceName('Device')).toBe('Device')
    expect(uniqueDeviceName('  A  very long name indeed ', [])).toBe('A very long name')
    expect(uniqueDeviceName('Scope', ['Scope', 'Scope 2'])).toBe('Scope 3')
  })

  it('keeps channel settings with their device', () => {
    // The first device is taken out: the second one moves up.
    const out = slotMap(['a', 'b'], ['b'])
    expect([3, 66].map((c) => moveChannel(c, out))).toEqual([null, 2])
    // Another device in the same place takes over the settings.
    const swap = slotMap(['a'], ['c', 'd'])
    expect([3, 66].map((c) => moveChannel(c, swap))).toEqual([3, 66])
    // An opened file has no devices.
    expect(moveChannel(3, slotMap([], ['a', 'b']))).toBe(3)
  })

  it('moves row keys', () => {
    const out = slotMap(['a', 'b'], ['b'])
    const back = slotMap(['b'], ['a', 'b'])
    expect(['ch:2', 'ch:66', 'an:0', 'an:17', 'an:A0', 'an:1/A0', 'dec:3:0'].map((k) => moveRowKey(k, out))).toEqual([
      null, 'ch:2', null, 'an:1', null, 'an:A0', 'dec:3:0'
    ])
    expect(['ch:2', 'an:1', 'an:A0'].map((k) => moveRowKey(k, back))).toEqual(['ch:66', 'an:17', 'an:1/A0'])
  })

  it('lists the channels of several devices', () => {
    expect(channelIndexes([2, 3])).toEqual([0, 1, 64, 65, 66])
  })
})

describe('lining up devices', () => {
  it('reads and shows offsets', () => {
    expect(['1.25 ms', '-300us', '2', '+0,5 s', '−40 ns', 'x', '1 m'].map(parseOffset)).toEqual([
      0.00125, -0.0003, 0.002, 0.5, expect.closeTo(-4e-8, 15), null, null
    ])
    expect([0.00125, -0.0003, 4e-8, 0, 3.7001234].map(formatOffset)).toEqual(['1.25 ms', '-300 µs', '40 ns', '0 ns', '3700.1234 ms'])
    for (const s of [0.0037123, -5e-7]) expect(parseOffset(formatOffset(s))).toBeCloseTo(s, 12)
  })

  it('remembers drift for a pair of devices, whichever sets the axis', () => {
    const drift = rememberDrift({}, 'b', 'a', 50)
    expect(knownDrift(drift, 'b', 'a')).toBe(50)
    expect(knownDrift(drift, 'a', 'b')).toBeCloseTo(-49.9975, 4)
    expect(knownDrift(drift, 'c', 'a')).toBe(0)
    expect(rememberDrift(drift, 'a', 'b', 7)).toEqual({ 'a|b': 7 })
    expect(rememberDrift(drift, 'b', 'a', 0)).toEqual({})
    expect([clockDevice([1, 5, 5]), clockDevice([4, 4])]).toEqual([1, 0])
  })
})

it('joins trigger conditions within a device and between devices', () => {
  const t = (channel: number, text: string) => ({ channel, text })
  expect(triggerSummary([t(0, 'a'), t(65, 'b'), t(3, 'c')])).toBe('a & c or b')
})

it('takes contract rules and pipelines along when devices change places', () => {
  const move = (c: number) => (c < 64 ? null : c - 64)
  const rule = { id: 'r', sourceCh: 65, targetCh: 66, qualifierCh: null as number | null }
  expect(moveRules([rule, { ...rule, targetCh: 3 }, { ...rule, qualifierCh: 3 }], move)).toEqual([{ ...rule, sourceCh: 1, targetCh: 2 }])
  const spec = (channel: number) => ({ id: 'p', stages: [{ kind: { kind: 'gpioEdge', channel } }, { kind: { kind: 'decoder' } }] }) as any
  expect(movePipelines([spec(70), spec(2)], move)).toEqual([spec(6)])
})
