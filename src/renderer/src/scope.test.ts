import { beforeEach, describe, expect, it, vi } from 'vitest'

const call = vi.fn()
vi.stubGlobal('window', { edgewise: { call, platform: 'linux' } })

const { bufferedDurationOptions, captureProblem, chosenDevices, effectiveDurationValue, pollStatus, setAnalogTrigger, setScopeChannel, setTrigger, singleScope, startCapture } =
  await import('./actions')
const { fmtRange, parseAnalog } = await import('./analog')
const { parseSaved, toSaved } = await import('./settings')
const { makeChannels, useStore } = await import('./store')

const scope = {
  id: 'scope',
  name: 'Scope',
  driver: 'demo',
  channels: 8,
  samplerates: [1_000_000, 200_000_000],
  defaultSamplerate: 1_000_000,
  note: null,
  missingFirmware: null,
  maxSamples: 500_000,
  analog: {
    channels: ['CH1', 'CH2'],
    samplerates: [0],
    defaultSamplerate: 0,
    defaultChannels: [0, 1],
    digital: [[[8, 8], [8, 0]]],
    scope: { rangesMv: [100, 1000], defaultRangeMv: 1000 }
  }
}
const plain = { ...scope, id: 'plain', name: 'Plain', maxSamples: undefined, analog: undefined }

const status = { ...useStore.getInitialState().status, analogChannels: [] }

describe('oscilloscopes', () => {
  beforeEach(() => {
    call.mockReset().mockResolvedValue(status)
    useStore.setState({ ...useStore.getInitialState(), devices: [scope, plain], deviceId: scope.id, samplerate: 1_000_000, channels: makeChannels(8) })
  })

  it('offers durations that fit the memory', () => {
    const values = (...args: Parameters<typeof bufferedDurationOptions>) => bufferedDurationOptions(...args).map((o) => o.value)
    expect(values(1_000_000, 500_000, true)).toEqual([1e-5, 1e-4, 0.001, 0.01, 0.1, 0])
    expect(values(200_000_000, 500_000, true)).toEqual([1e-6, 1e-5, 1e-4, 0.001, 0])
    expect(effectiveDurationValue(1e-5, 1_000_000, 500_000)).toBe(1e-5)
    // Others list a short one only when it is already chosen.
    expect(values(1_000_000)).not.toContain(1e-5)
    expect(values(1_000_000, undefined, false, 1e-5)).toContain(1e-5)
  })

  it('shows the range at the tip of the probe', () => {
    expect(fmtRange({ rangeMv: 100, coupling: 'dc', probe: 10 })).toBe('1 V')
    expect(fmtRange({ rangeMv: 50, coupling: 'dc', probe: 1 })).toBe('50 mV')
  })

  it('keeps the input stages with the other analog settings', () => {
    expect(chosenDevices()[0].analog!.scope).toEqual(Array(2).fill({ rangeMv: 1000, coupling: 'dc', probe: 1 }))
    setScopeChannel(0, 1, { rangeMv: 100, coupling: 'ac' })
    setAnalogTrigger(0, { channel: 1, rising: true, level: 0.5 })
    setTrigger(3, 'rising')
    useStore.setState({ repeat: true })
    const saved = parseSaved(JSON.stringify(toSaved(useStore.getState())))
    expect(saved).toMatchObject({ repeat: true, analog: { scope: [{ rangeMv: 1000 }, { rangeMv: 100, coupling: 'ac', probe: 1 }] } })
    expect(parseAnalog({ channels: [0], samplerate: 0, scope: [{ rangeMv: 'x', coupling: 'no', probe: 3 }] })!.scope).toEqual([{ rangeMv: 0, coupling: 'dc', probe: 1 }])
  })

  it('explains when a rate has no room for all inputs', () => {
    expect(captureProblem()).toBeNull()
    useStore.setState({ samplerate: 200_000_000 })
    expect(captureProblem()).toBe('At most 1 analog at 200 MS/s. Switch one off, or lower the rate')
  })

  it('repeats only on a single oscilloscope', async () => {
    useStore.setState({ repeat: true, deviceId: plain.id })
    expect(singleScope()).toBeNull()
    await startCapture()
    expect(call.mock.calls.find((c) => c[0] === 'start')![1].repeat).toBeUndefined()
  })

  it('passes changed settings to a repeating run', async () => {
    vi.useFakeTimers()
    const at = (captureId: number, frames: number) => ({
      ...status, state: 'running', samples: 100, captureId, frames,
      analogChannels: [{ index: 0, name: 'CH1', unit: 'V' }]
    })
    call.mockImplementation(async (m: string) => (m === 'status' ? at(1, 1) : undefined))
    useStore.setState({ repeat: true, duration: 0.01 })
    await startCapture()
    expect(call.mock.calls.find((c) => c[0] === 'start')![1]).toMatchObject({ repeat: true, sampleLimit: 10_000 })
    setScopeChannel(0, 0, { rangeMv: 100 })
    setScopeChannel(0, 0, { probe: 10 })
    vi.advanceTimersByTime(200)
    const updates = call.mock.calls.filter((c) => c[0] === 'update')
    expect(updates.length).toBe(1)
    expect(updates[0][1].analog.scope[0]).toEqual({ rangeMv: 100, coupling: 'dc', probe: 10 })
    // The next capture leaves the tracks as the user set them up.
    useStore.setState({ analogChannels: useStore.getState().analogChannels.map((c) => ({ ...c, visible: false })) })
    call.mockImplementation(async (m: string) => (m === 'status' ? at(2, 2) : undefined))
    await pollStatus()
    expect(useStore.getState().analogChannels[0].visible).toBe(false)
    vi.useRealTimers()
  })
})
