import { beforeEach, describe, expect, it, vi } from 'vitest'

vi.stubGlobal('window', { edgewise: { call: vi.fn(), platform: 'linux' } })

const { setAnalogTrigger, setSamplerate, setTrigger, cycleTrigger } = await import('./actions')
const { DEFAULT_SCOPE, DURATIONS, durationsFor, fitDuration, fmtRange, parseScope } = await import('./scope')
const { parseSaved, toSaved } = await import('./settings')
const { makeChannels, useStore } = await import('./store')

const scope = { channels: ['CH1', 'CH2'], rangesMv: [100, 1000], maxSamples: 2_097_072 }
const dev = {
  id: 'mso9200:1',
  name: 'MSO',
  driver: 'mso9200',
  channels: 12,
  samplerates: [25_000_000, 1_000_000_000],
  defaultSamplerate: 25_000_000,
  note: null,
  missingFirmware: null,
  scope
}

describe('oscilloscope settings', () => {
  beforeEach(() => {
    useStore.setState({ ...useStore.getInitialState(), devices: [dev], deviceId: dev.id, channels: makeChannels(12) })
  })

  it('offers only durations that fit the memory', () => {
    expect(durationsFor(dev, 25_000_000)).toEqual([1e-5, 1e-4, 0.001, 0.01, 0])
    expect(durationsFor(dev, 1_000_000_000)).toEqual([1e-6, 1e-5, 1e-4, 0.001, 0])
    expect(durationsFor(undefined, 25_000_000)).toBe(DURATIONS)
    expect(fitDuration(0.1, dev, 25_000_000)).toBe(0.01)
    expect(fitDuration(1e-6, dev, 1_000)).toBe(0.1)
    expect(fitDuration(0, dev, 25_000_000)).toBe(0)
  })

  it('shortens the duration when the sample rate goes up', () => {
    useStore.setState({ duration: 0.01, samplerate: 25_000_000 })
    setSamplerate(1_000_000_000)
    expect(useStore.getState()).toMatchObject({ samplerate: 1_000_000_000, duration: 0.001 })
  })

  it('keeps either an analog or a logic trigger', () => {
    setTrigger(3, 'rising')
    setAnalogTrigger({ channel: 0, rising: false, level: 1.5 })
    expect(useStore.getState().channels.some((c) => c.trigger)).toBe(false)
    setTrigger(3, 'high')
    expect(useStore.getState().scope.trigger).toBeNull()
  })

  it('skips "any edge" when cycling a trigger', () => {
    const seen = Array.from({ length: 5 }, () => {
      cycleTrigger(0)
      return useStore.getState().channels[0].trigger
    })
    expect(seen).toEqual(['rising', 'falling', 'high', 'low', null])
  })

  it('shows the range at the probe tip', () => {
    expect(fmtRange({ rangeMv: 100, coupling: 'dc', probe: 10 })).toBe('1 V')
    expect(fmtRange({ rangeMv: 50, coupling: 'dc', probe: 10 })).toBe('500 mV')
  })

  it('remembers settings and drops bad ones', () => {
    expect(toSaved(useStore.getState()).scope).toBeUndefined()
    const mine = {
      channels: [{ rangeMv: 100, coupling: 'ac' as const, probe: 10 }, DEFAULT_SCOPE.channels[1]],
      trigger: { channel: 1, rising: true, level: -0.2 }
    }
    useStore.setState({ scope: mine, repeat: true })
    expect(parseSaved(JSON.stringify(toSaved(useStore.getState())))).toMatchObject({ scope: mine, repeat: true })
    expect(parseScope({ channels: [{ rangeMv: 'x', coupling: 'no', probe: 3 }], trigger: { channel: 7 } })).toEqual(DEFAULT_SCOPE)
    expect(parseScope('junk')).toBeUndefined()
  })
})
