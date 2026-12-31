import type { AnalogSettings, AnalogSpec } from './types'

/** Settings the device knows: its own inputs, ascending, and one of its rates. Its defaults when nothing was chosen. */
export function fitAnalog(analog: AnalogSettings | null | undefined, spec: AnalogSpec): AnalogSettings {
  if (!analog) return { channels: spec.defaultChannels, samplerate: spec.defaultSamplerate }
  const channels = [...new Set(analog.channels)].filter((c) => c < spec.channels.length).sort((a, b) => a - b)
  const samplerate = spec.samplerates.includes(analog.samplerate) ? analog.samplerate : spec.defaultSamplerate
  return { channels, samplerate }
}

/** Reads saved analog settings; `null` when there are none or they are unusable. */
export function parseAnalog(v: unknown): AnalogSettings | null {
  const a = v as Partial<AnalogSettings> | null | undefined
  if (typeof a !== 'object' || a === null || !Array.isArray(a.channels)) return null
  if (typeof a.samplerate !== 'number' || !Number.isFinite(a.samplerate) || a.samplerate < 0) return null
  return { channels: a.channels.filter((c) => Number.isInteger(c) && c >= 0 && c < 64), samplerate: a.samplerate }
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
