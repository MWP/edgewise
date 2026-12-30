import type { AnalogSettings, AnalogSpec, DeviceInfo } from './types'

export const DEFAULT_ANALOG: AnalogSettings = { channels: [], samplerate: 0 }

type Dev = Pick<DeviceInfo, 'analog' | 'samplerates' | 'channels'> | undefined

/**
 * Digital channels recorded, from D0 up, with these settings; 0 when the device can't
 * record them, `null` when it doesn't record analog next to digital.
 */
export function digitalChannels(dev: Dev, samplerate: number, analog: AnalogSettings): number | null {
  if (!dev?.analog || analog.channels.length === 0) return null
  const byCount = dev.analog.digital[dev.analog.samplerates.indexOf(analog.samplerate)]
  return byCount?.[analog.channels.length - 1]?.[dev.samplerates.indexOf(samplerate)] ?? 0
}

/** Settings the device knows: its own channels, ascending, and one of its rates. */
export function fitAnalog(analog: AnalogSettings, spec: AnalogSpec): AnalogSettings {
  const channels = [...new Set(analog.channels)].filter((c) => c < spec.channels.length).sort((a, b) => a - b)
  const samplerate = spec.samplerates.includes(analog.samplerate) ? analog.samplerate : spec.defaultSamplerate
  return { channels, samplerate }
}

/** Reads saved analog settings; `undefined` when there are none or they are unusable. */
export function parseAnalog(v: unknown): AnalogSettings | undefined {
  const a = v as Partial<AnalogSettings> | null | undefined
  if (typeof a !== 'object' || a === null || !Array.isArray(a.channels) || typeof a.samplerate !== 'number') return undefined
  const channels = a.channels.filter((c) => Number.isInteger(c) && c >= 0 && c < 64)
  return channels.length > 0 && Number.isFinite(a.samplerate) ? { channels, samplerate: a.samplerate } : undefined
}

/** "0–3, 8" for [0, 1, 2, 3, 8]. */
export function fmtChannels(channels: number[]): string {
  const parts: string[] = []
  for (let i = 0; i < channels.length; ) {
    let j = i
    while (channels[j + 1] === channels[j] + 1) j++
    parts.push(j > i + 1 ? `${channels[i]}–${channels[j]}` : channels.slice(i, j + 1).join(', '))
    i = j + 1
  }
  return parts.join(', ')
}
