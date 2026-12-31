import { beforeEach, describe, expect, it, vi } from 'vitest'

vi.mock('./api', () => ({
  bridge: { platform: 'linux' },
  engine: { start: vi.fn(async () => {}), status: vi.fn(), listDevices: vi.fn() }
}))

import {
  captureProblem,
  chosenDevices,
  offChannels,
  resetSettings,
  setAnalogChannels,
  setAnalogTrigger,
  selectDevice,
  setDeviceOption,
  setDigitalChannels,
  setPulseTrigger,
  setTrigger,
  startCapture,
  toggleDevice
} from './actions'
import { channelProblem, digitalLimit, fitAnalog, fmtChannels, parseAnalog } from './analog'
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

describe('choice of digital channels', () => {
  const count = (n: number) => [n, 8]
  const fewer = dev('fewer', {
    analog: { ...spec, digital: [1, 2].map((r) => [3, 2, 0].map((n) => count(Math.max(0, n - r + 1)))), alone: [3, 2] },
    digitalLimits: [4, 8]
  })
  const channels = Array.from({ length: 8 }, (_, index) => ({ ...useStore.getInitialState().channels[0], index, name: `D${index}`, trigger: null, visible: true }))

  beforeEach(() => {
    vi.mocked(engine.start).mockClear()
    vi.mocked(engine.status).mockResolvedValue(useStore.getInitialState().status)
    useStore.setState({ ...useStore.getInitialState(), devices: [fewer, mixed, plain], deviceId: 'fewer', samplerate: 20_000_000, channels, channelDevices: ['fewer'] })
  })

  it('says how many fit and why a choice does not', () => {
    const analog = (n: number, samplerate = 0) => ({ channels: [0, 1, 2].slice(0, n), samplerate })
    expect([digitalLimit(fewer, 1_000_000, null), digitalLimit(fewer, 1_000_000, analog(1)), digitalLimit(plain, 1_000_000, null)]).toEqual([4, 3, null])
    expect(channelProblem(fewer, 1_000_000, analog(0), [0, 1, 2, 3, 4])).toBe('5 digital channels on, 4 possible at 1 MS/s')
    expect(channelProblem(fewer, 1_000_000, analog(3), [0])).toContain('Too many analog')
    expect(channelProblem(fewer, 1_000_000, analog(3), [])).toBeNull()
    expect(channelProblem(fewer, 1_000_000, analog(3, 100_000), [])).toBe('3 analog channels on, 2 possible at 100 kS/s')
    expect(channelProblem(fewer, 1_000_000, analog(0), [])).toContain('at least one')
  })

  it('starts with the channels that are on, and not at all when they do not fit', async () => {
    setDeviceOption(0, { samplerate: 1_000_000, analog: { channels: [], samplerate: 0 } })
    expect(captureProblem()).toContain('4 possible')
    await startCapture()
    expect(engine.start).not.toHaveBeenCalled()
    setDigitalChannels(0, [1, 6])
    await startCapture()
    expect(vi.mocked(engine.start).mock.calls[0][0]).toMatchObject({ digital: [1, 6], samplerate: 1_000_000 })
  })

  it('times a capture of only analog at the analog rate', async () => {
    setDeviceOption(0, { analog: { channels: [1], samplerate: 100_000 } })
    setDigitalChannels(0, [])
    useStore.setState({ duration: 2 })
    await startCapture()
    expect(vi.mocked(engine.start).mock.calls[0][0]).toMatchObject({ digital: [], samplerate: 100_000, sampleLimit: 200_000 })
  })

  it('removes triggers on channels that are switched off', () => {
    useStore.setState({ channels: channels.map((c) => ({ ...c, trigger: c.index < 2 ? 'rising' : null })), pulseTrigger: { channel: 3, high: true, mode: 'less', durationS: 1e-6 } })
    setDigitalChannels(0, [1, 2])
    expect(useStore.getState().channels.filter((c) => c.trigger).map((c) => c.index)).toEqual([1])
    expect(useStore.getState().pulseTrigger).toBeNull()
  })

  it('hides what is switched off, or once there is a capture what it did not record', () => {
    setDigitalChannels(0, [0, 1, 2, 3, 4, 5])
    expect(offChannels()).toEqual([6, 7])
    useStore.setState({ status: { ...useStore.getState().status, samples: 10, channels: 8, recorded: [0, 1] } })
    expect(offChannels()).toEqual([2, 3, 4, 5, 6, 7])
    useStore.setState({ status: { ...useStore.getState().status, recorded: null } })
    expect(offChannels()).toEqual([])
  })

  it('is remembered and moves along with its device', () => {
    toggleDevice('mixed')
    setDigitalChannels(0, [2])
    const saved = parseSaved(JSON.stringify(toSaved(useStore.getState())))!
    expect(fitToDevice(saved, [fewer, mixed, plain])!.digitalOff).toEqual([0, 1, 3, 4, 5, 6, 7])
    toggleDevice('fewer')
    expect(useStore.getState().digitalOff).toEqual([])
  })
})

describe('analog level trigger', () => {
  const trigger = { channel: 1, rising: true, level: 1.2 }
  const channels = [0, 1, 64, 65].map((index) => ({ ...useStore.getInitialState().channels[0], index, name: `D${index % 64}`, trigger: null, visible: true }))
  const triggers = () => chosenDevices().map((c) => c.analog?.trigger)

  beforeEach(() => {
    vi.mocked(engine.start).mockClear()
    vi.mocked(engine.status).mockResolvedValue(useStore.getInitialState().status)
    useStore.setState({ ...useStore.getInitialState(), devices: [mixed, other], deviceId: 'mixed', channelDevices: ['mixed'] })
    toggleDevice('other')
    setAnalogChannels(1, [1])
    useStore.setState({ channels, channelDevices: ['mixed', 'other'] })
  })

  it('replaces the digital conditions of its own device, and the reverse', async () => {
    setTrigger(0, 'rising')
    setTrigger(65, 'low')
    setAnalogTrigger(1, trigger)
    expect(useStore.getState().channels.map((c) => c.trigger)).toEqual(['rising', null, null, null])
    await startCapture()
    const sent = vi.mocked(engine.start).mock.calls[0][0].devices!
    expect(sent[0].trigger).toHaveLength(1)
    expect(sent[1]).toMatchObject({ trigger: [], analog: { channels: [1], trigger } })
    setPulseTrigger({ channel: 64, high: true, mode: 'less', durationS: 1e-6 })
    expect(triggers()).toEqual([undefined, undefined])
    setAnalogTrigger(1, trigger)
    expect(useStore.getState().pulseTrigger).toBeNull()
  })

  it('goes with its input and is remembered', () => {
    setAnalogTrigger(1, trigger)
    const back = fitToDevice(parseSaved(JSON.stringify(toSaved(useStore.getState())))!, [mixed, other])!
    expect(back.moreDevices[0].analog).toEqual({ channels: [1], samplerate: 0, trigger })
    expect(parseAnalog({ channels: [1], samplerate: 0, trigger: { ...trigger, level: 'x' } })).toEqual({ channels: [1], samplerate: 0 })
    setAnalogChannels(1, [0])
    expect(triggers()).toEqual([undefined, undefined])
    expect(useStore.getState().toast).toBe('Removed the trigger on A1')
  })
})
