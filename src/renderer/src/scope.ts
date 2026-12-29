import type { Coupling, DeviceInfo, ScopeChannel, ScopeSettings } from './types'

/** Durations offered for streaming devices, in seconds; 0 = until stopped. */
export const DURATIONS = [0.001, 0.01, 0.1, 0.5, 1, 2, 5, 10, 30, 0]
/** Scopes fill their memory in a short time at high sample rates; 0 = the whole memory. */
export const SCOPE_DURATIONS = [1e-6, 1e-5, 1e-4, ...DURATIONS]

const MIN_SAMPLES = 100
export const PROBES = [1, 10, 100]
export const COUPLINGS: Coupling[] = ['dc', 'ac', 'gnd']
export const DEFAULT_SCOPE_CHANNEL: ScopeChannel = { rangeMv: 1000, coupling: 'dc', probe: 1 }
export const DEFAULT_SCOPE: ScopeSettings = {
  channels: [DEFAULT_SCOPE_CHANNEL, DEFAULT_SCOPE_CHANNEL],
  trigger: null
}
export const DEFAULT_TRIGGER_LEVEL = 1.5

type Dev = Pick<DeviceInfo, 'scope'> | undefined

/** The durations a device can record at a sample rate. */
export function durationsFor(dev: Dev, samplerate: number): number[] {
  const scope = dev?.scope
  if (!scope) return DURATIONS
  return SCOPE_DURATIONS.filter((d) => {
    const n = Math.round(d * samplerate)
    return d === 0 || (n >= MIN_SAMPLES && n <= scope.maxSamples)
  })
}

/** The given duration, or the longest possible one that is shorter. */
export function fitDuration(duration: number, dev: Dev, samplerate: number): number {
  const all = durationsFor(dev, samplerate)
  if (all.includes(duration)) return duration
  const timed = all.filter((d) => d > 0)
  return timed.filter((d) => d < duration).pop() ?? timed[0] ?? 0
}

/** "500 mV", "20 V": volts per division at the probe tip. */
export function fmtRange(c: ScopeChannel, rangeMv = c.rangeMv): string {
  const mv = rangeMv * c.probe
  return mv >= 1000 ? `${mv / 1000} V` : `${mv} mV`
}

const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v)

/** Reads saved scope settings; anything unusable gets its default. */
export function parseScope(v: unknown): ScopeSettings | undefined {
  if (!isObj(v) || !Array.isArray(v.channels)) return undefined
  const channels = DEFAULT_SCOPE.channels.map((def, i) => {
    const c = (v.channels as unknown[])[i]
    if (!isObj(c)) return def
    return {
      rangeMv: typeof c.rangeMv === 'number' && c.rangeMv > 0 ? c.rangeMv : def.rangeMv,
      coupling: COUPLINGS.includes(c.coupling as Coupling) ? (c.coupling as Coupling) : def.coupling,
      probe: PROBES.includes(c.probe as number) ? (c.probe as number) : def.probe
    }
  })
  const t = v.trigger
  const trigger =
    isObj(t) &&
    (t.channel === 0 || t.channel === 1) &&
    typeof t.rising === 'boolean' &&
    typeof t.level === 'number' &&
    Number.isFinite(t.level)
      ? { channel: t.channel, rising: t.rising, level: t.level }
      : null
  return { channels, trigger }
}
