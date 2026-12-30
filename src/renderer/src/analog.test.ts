import { describe, expect, it, vi } from 'vitest'

vi.mock('./api', () => ({ bridge: { platform: 'linux' }, engine: {} }))

import { DEFAULT_ANALOG, digitalChannels, fitAnalog, fmtChannels, parseAnalog } from './analog'
import { fitToDevice, parseSaved, toSaved } from './settings'
import { useStore } from './store'
import type { DeviceInfo } from './types'

const dev: DeviceInfo = {
  id: 'saleae:21a9:1006:0',
  name: 'Saleae Logic Pro 16',
  driver: 'saleae',
  channels: 16,
  samplerates: [12_500_000, 500_000_000],
  defaultSamplerate: 12_500_000,
  note: null,
  missingFirmware: null,
  analog: {
    channels: Array.from({ length: 16 }, (_, i) => `A${i}`),
    samplerates: [3_125_000, 50_000_000],
    defaultSamplerate: 3_125_000,
    digital: [
      [[16, 1], [16, 1]],
      [[0, 2], [0, 0]]
    ]
  }
}

describe('analog settings', () => {
  it('tells how many digital channels are left', () => {
    const at = (rate: number, analog: number[], samplerate: number) => digitalChannels(dev, rate, { channels: analog, samplerate })
    expect(at(12_500_000, [], 3_125_000)).toBeNull()
    expect(at(12_500_000, [4], 3_125_000)).toBe(16)
    expect(at(500_000_000, [4], 50_000_000)).toBe(2)
    expect(at(500_000_000, [4, 5], 50_000_000)).toBe(0)
    expect(at(12_500_000, [4], 50_000_000)).toBe(0)
    expect(at(1, [4], 50_000_000)).toBe(0)
    expect(digitalChannels({ ...dev, analog: null }, 12_500_000, { channels: [1], samplerate: 1 })).toBeNull()
  })

  it('fits channels and rate to the device', () => {
    expect(fitAnalog({ channels: [9, 2, 40, 2], samplerate: 7 }, dev.analog!)).toEqual({ channels: [2, 9], samplerate: 3_125_000 })
  })

  it('shortens runs of channels', () => {
    expect(fmtChannels([0, 1, 2, 3, 8])).toBe('0–3, 8')
    expect(fmtChannels([0, 1, 4])).toBe('0, 1, 4')
  })

  it('survives a restart, and leaves nothing behind when off', () => {
    const analog = { channels: [0, 8], samplerate: 50_000_000 }
    const saved = toSaved({ ...useStore.getInitialState(), deviceId: dev.id, analog })
    const back = parseSaved(JSON.stringify(saved))!
    expect(fitToDevice(back, [dev])?.analog).toEqual(analog)
    expect(toSaved({ ...useStore.getInitialState(), analog: DEFAULT_ANALOG })).not.toHaveProperty('analog')
    expect(parseAnalog({ channels: 'x', samplerate: 1 })).toBeUndefined()
  })
})
