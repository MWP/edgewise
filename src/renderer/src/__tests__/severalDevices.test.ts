import { beforeEach, describe, expect, it, vi } from 'vitest'

const { calls } = vi.hoisted(() => {
  const calls: [string, ...any[]][] = []
  let nextId = 1
  const answers: Record<string, (...args: any[]) => unknown> = {
    addDecoder: () => nextId++,
    decoderRows: () => ['Data'],
    status: () => (globalThis as any).__status
  }
  const store = new Map<string, string>()
  Object.assign(globalThis, {
    localStorage: { getItem: (k: string) => store.get(k) ?? null, setItem: (k: string, v: string) => store.set(k, v) },
    window: {
      edgewise: {
        platform: 'linux',
        call: async (method: string, ...args: any[]) => {
          calls.push([method, ...args])
          return answers[method]?.(...args)
        }
      }
    }
  })
  return { calls }
})

import { addDecoder, chosenDevices, decoderChannels, pollStatus, renameDevice, selectDevice, startCapture, toggleDevice, updateDecoder } from '../actions'
import { fitToDevice, parseSaved, toSaved } from '../settings'
import { deviceTags, get, set, useStore } from '../store'
import type { DeviceInfo } from '../types'

const dev = (id: string, name: string, channels: number, extra: Partial<DeviceInfo> = {}): DeviceInfo => ({
  id, name, channels, driver: 'demo', samplerates: [1e6, 4e6, 20e6], defaultSamplerate: 4e6, note: null, missingFirmware: null, ...extra
})
const A = dev('a', 'Alpha device', 8)
const B = dev('b', 'Beta device', 4, { maxSamples: 1000, voltageThreshold: { min: 0, max: 5, step: 0.1, default: 1.2 } as any })

beforeEach(() => {
  calls.length = 0
  set(useStore.getInitialState(), true)
  ;(globalThis as any).__status = { ...get().status }
  set({ devices: [A, B] })
  selectDevice('a')
})

describe('several devices', () => {
  it('adds and removes devices, keeping settings with each', async () => {
    set({ channels: get().channels.map((c) => (c.index === 1 ? { ...c, name: 'TX' } : c)) })
    toggleDevice('b')
    expect(chosenDevices().map((c) => [c.id, c.name, c.samplerate, c.voltageThreshold])).toEqual([
      ['a', 'Alpha', 20e6, 1.5],
      ['b', 'Beta', 4e6, 1.2]
    ])
    expect(get().channels.map((c) => c.index)).toEqual([0, 1, 2, 3, 4, 5, 6, 7, 64, 65, 66, 67])
    expect(deviceTags(get())).toEqual(['Alpha', 'Beta'])
    set({ channels: get().channels.map((c) => (c.index === 66 ? { ...c, name: 'CS' } : c)) })

    const onA = await addDecoder({ kind: 'pwm', channel: 1 } as any)
    const onB = await addDecoder({ kind: 'pwm', channel: 66 } as any)
    await updateDecoder(onB!, { channel: 66 } as any)
    toggleDevice('a')
    expect(chosenDevices().map((c) => [c.id, c.name, c.samplerate])).toEqual([['b', 'Beta', 4e6]])
    expect(get().channels.map((c) => c.name)).toEqual(['D0', 'D1', 'CS', 'D3'])
    expect(get().decoders.map((d) => [d.id, decoderChannels(d.config)])).toEqual([[onB, [2]]])
    expect(calls).toContainEqual(['removeDecoder', onA])
    toggleDevice('b')
    expect(chosenDevices()).toHaveLength(1)
  })

  it('starts all chosen devices with their own settings', async () => {
    toggleDevice('b')
    // Measured with the second device setting the axis; now the first one does.
    set({ drift: { 'a|b': 50 } })
    set({ duration: 0.1, channels: get().channels.map((c) => (c.index === 65 ? { ...c, trigger: 'rising' as const } : c)) })
    await startCapture()
    const [, opts] = calls.find(([m]) => m === 'start')!
    expect(opts.devices).toEqual([
      { deviceId: 'a', name: 'Alpha', samplerate: 20e6, sampleLimit: 2e6, trigger: [], ppm: 0 },
      { deviceId: 'b', name: 'Beta', samplerate: 4e6, sampleLimit: 1000, trigger: [{ channel: 1, condition: 'rising' }], voltageThreshold: 1.2, ppm: expect.closeTo(-49.9975, 4) }
    ])
    calls.length = 0
    selectDevice('a')
    await startCapture()
    expect(calls.find(([m]) => m === 'start')![1]).not.toHaveProperty('devices')
  })

  it("doesn't start while one of them is missing", async () => {
    toggleDevice('b')
    set({ devices: [A] })
    await startCapture()
    expect(calls.some(([m]) => m === 'start')).toBe(false)
    expect(get().toast).toBe("Beta isn't connected")
  })

  it('takes the other channels of a decoder along to another device', async () => {
    toggleDevice('b')
    const id = await addDecoder({ kind: 'i2c', scl: 2, sda: 6 } as any)
    await updateDecoder(id!, { scl: 65 } as any)
    // Channel 6 doesn't exist there.
    expect(get().decoders[0].config).toMatchObject({ scl: 65, sda: 64 })
  })

  it('keeps names unique', () => {
    toggleDevice('b')
    renameDevice(1, 'Alpha')
    renameDevice(0, ' Main ')
    expect(chosenDevices().map((c) => c.name)).toEqual(['Main', 'Alpha 2'])
  })

  it('moves the view and markers when the time axis gets an earlier start', async () => {
    const part = (start: number) => ({ name: 'x', state: 'running', message: '', samples: 10, samplerate: 1, channels: 1, clock: true, offset: 0, ppm: 0, start, step: 1, aligned: true })
    const status = (lead: number) => ({ ...get().status, state: 'running', samples: 1000, captureId: 7, lead, devices: [part(lead), part(0)] })
    ;(globalThis as any).__status = status(0)
    set({ follow: false })
    await pollStatus()
    set({ view: { start: 100, spp: 1 }, markers: [{ id: 'm', badge: 'A', label: 'A', color: '#fff', sample: 150 } as any] })
    ;(globalThis as any).__status = status(40)
    await pollStatus()
    expect([get().view.start, get().markers[0].sample]).toEqual([140, 190])
  })

  it('remembers the devices, also while one is missing', () => {
    toggleDevice('b')
    set({ channels: get().channels.map((c) => (c.index === 65 ? { ...c, name: 'CS' } : c)) })
    const saved = parseSaved(JSON.stringify(toSaved(get())))!
    for (const list of [[A, B], [A]]) {
      const fitted = fitToDevice(saved, list)!
      expect(fitted.moreDevices).toEqual(get().moreDevices)
      expect(fitted.channels.map((c) => [c.index, c.name])).toEqual(get().channels.map((c) => [c.index, c.name]))
    }
    expect(parseSaved(JSON.stringify({ ...saved, moreDevices: [{ id: 3 }, { id: 'a', name: 'x' }] }))!.moreDevices).toBeUndefined()
  })
})
