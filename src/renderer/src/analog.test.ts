import { beforeEach, describe, expect, it, vi } from 'vitest'

vi.mock('./api', () => ({
  bridge: { platform: 'linux' },
  engine: { start: vi.fn(async () => {}), status: vi.fn(), listDevices: vi.fn() }
}))

import { chosenDevices, resetSettings, selectDevice, setDeviceOption, startCapture, toggleDevice } from './actions'
import { fitAnalog, fmtChannels, parseAnalog } from './analog'
import { engine } from './api'
import { fitToDevice, parseSaved, toSaved } from './settings'
import { useStore } from './store'
import type { DeviceInfo } from './types'

const dev = (id: string, more: Partial<DeviceInfo> = {}): DeviceInfo => ({
  id,
  name: id,
  driver: 'x',
  channels: 8,
  samplerates: [1_000_000, 20_000_000],
  defaultSamplerate: 20_000_000,
  note: null,
  missingFirmware: null,
  ...more
})
const spec = { channels: ['A0', 'A1', 'A2'], samplerates: [0, 100_000], defaultSamplerate: 0, defaultChannels: [0, 1] }
const mixed = dev('mixed', { analog: spec })
const other = dev('other', { analog: { ...spec, defaultChannels: [] } })
const plain = dev('plain')

describe('analog inputs', () => {
  beforeEach(() => {
    vi.mocked(engine.start).mockClear()
    vi.mocked(engine.status).mockResolvedValue(useStore.getInitialState().status)
    useStore.setState({ ...useStore.getInitialState(), devices: [mixed, other, plain], deviceId: 'mixed', channelDevices: ['mixed'] })
  })

  it('fits inputs and rate to the device, or uses its default', () => {
    expect(fitAnalog(null, spec)).toEqual({ channels: [0, 1], samplerate: 0 })
    expect(fitAnalog({ channels: [2, 0, 9, 2], samplerate: 7 }, spec)).toEqual({ channels: [0, 2], samplerate: 0 })
    expect(fitAnalog({ channels: [], samplerate: 100_000 }, spec)).toEqual({ channels: [], samplerate: 100_000 })
  })

  it('shortens runs of channels', () => {
    expect(fmtChannels([0, 1, 2, 3, 8])).toBe('0–3, 8')
    expect(fmtChannels([0, 1, 4])).toBe('0, 1, 4')
  })

  it('starts each device with its own choice', async () => {
    toggleDevice('other')
    toggleDevice('plain')
    setDeviceOption(1, { analog: { channels: [2], samplerate: 100_000 } })
    await startCapture()
    const sent = vi.mocked(engine.start).mock.calls[0][0].devices!.map((d) => d.analog)
    expect(sent).toEqual([{ channels: [0, 1], samplerate: 0 }, { channels: [2], samplerate: 100_000 }, undefined])
  })

  it('moves the choice along when the first device is taken out, and forgets it for another device', () => {
    const choice = { channels: [2], samplerate: 100_000 }
    toggleDevice('other')
    setDeviceOption(1, { analog: choice })
    toggleDevice('mixed')
    expect(chosenDevices().map((c) => [c.id, c.analog])).toEqual([['other', choice]])
    selectDevice('mixed')
    expect(chosenDevices()[0].analog).toEqual({ channels: [0, 1], samplerate: 0 })
    setDeviceOption(0, { analog: choice })
    resetSettings()
    expect(useStore.getState().analog).toBeNull()
  })

  it('is remembered across launches for every device', () => {
    toggleDevice('other')
    setDeviceOption(0, { analog: { channels: [], samplerate: 0 } })
    setDeviceOption(1, { analog: { channels: [1], samplerate: 100_000 } })
    const back = fitToDevice(parseSaved(JSON.stringify(toSaved(useStore.getState())))!, [mixed, other, plain])!
    expect(back.analog).toEqual({ channels: [], samplerate: 0 })
    expect(back.moreDevices[0].analog).toEqual({ channels: [1], samplerate: 100_000 })
    expect(parseAnalog({ channels: 'x', samplerate: 1 })).toBeNull()
    expect(toSaved(useStore.getInitialState())).not.toHaveProperty('analog')
  })
})
