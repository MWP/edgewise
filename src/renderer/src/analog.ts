import { fmtRate } from './format'
import type { AnalogSettings, AnalogSpec, AnalogTrigger, Coupling, DeviceInfo, ScopeChannel } from './types'

export const PROBES = [1, 10, 100]
export const COUPLINGS: Coupling[] = ['dc', 'ac', 'gnd']

/** Settings of all inputs of an oscilloscope; defaults for what it can't do. */
function fitScope(scope: ScopeChannel[] | undefined, spec: AnalogSpec): Pick<AnalogSettings, 'scope'> {
  if (!spec.scope) return {}
  const { rangesMv, defaultRangeMv } = spec.scope
  return {
    scope: spec.channels.map((_, i) => {
      const c = scope?.[i] ?? { rangeMv: defaultRangeMv, coupling: 'dc', probe: 1 }
      return rangesMv.includes(c.rangeMv) ? c : { ...c, rangeMv: defaultRangeMv }
    })
  }
}

/** "500 mV", "20 V": volts per division at the probe's tip. */
export function fmtRange(c: ScopeChannel, rangeMv = c.rangeMv): string {
  const mv = rangeMv * c.probe
  return mv >= 1000 ? `${mv / 1000} V` : `${mv} mV`
}

function parseScopeChannel(v: unknown): ScopeChannel {
  const c = (typeof v === 'object' && v !== null ? v : {}) as Partial<ScopeChannel>
  return {
    // 0 is no range of any device, so it becomes the default.
    rangeMv: typeof c.rangeMv === 'number' && c.rangeMv > 0 ? c.rangeMv : 0,
    coupling: COUPLINGS.includes(c.coupling!) ? c.coupling! : 'dc',
    probe: PROBES.includes(c.probe!) ? c.probe! : 1
  }
}

/** Settings the device knows: its own inputs, ascending, and one of its rates. Its defaults when nothing was chosen. */
export function fitAnalog(analog: AnalogSettings | null | undefined, spec: AnalogSpec): AnalogSettings {
  if (!analog) return { channels: spec.defaultChannels, samplerate: spec.defaultSamplerate, ...fitScope(undefined, spec) }
  const channels = [...new Set(analog.channels)].filter((c) => c < spec.channels.length).sort((a, b) => a - b)
  const samplerate = spec.samplerates.includes(analog.samplerate) ? analog.samplerate : spec.defaultSamplerate
  const { trigger } = analog
  return { channels, samplerate, ...(trigger && channels.includes(trigger.channel) ? { trigger } : {}), ...fitScope(analog.scope, spec) }
}

/** Reads saved analog settings; `null` when there are none or they are unusable. */
export function parseAnalog(v: unknown): AnalogSettings | null {
  const a = v as Partial<AnalogSettings> | null | undefined
  if (typeof a !== 'object' || a === null || !Array.isArray(a.channels)) return null
  if (typeof a.samplerate !== 'number' || !Number.isFinite(a.samplerate) || a.samplerate < 0) return null
  const channels = a.channels.filter((c) => Number.isInteger(c) && c >= 0 && c < 64)
  const t = a.trigger as Partial<AnalogTrigger> | null | undefined
  const usable = t && channels.includes(t.channel as number) && typeof t.rising === 'boolean' && Number.isFinite(t.level)
  return {
    channels,
    samplerate: a.samplerate,
    ...(usable ? { trigger: { channel: t.channel!, rising: t.rising!, level: t.level! } } : {}),
    ...(Array.isArray(a.scope) ? { scope: a.scope.slice(0, 64).map(parseScopeChannel) } : {})
  }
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

type Dev = Pick<DeviceInfo, 'analog' | 'digitalLimits' | 'samplerates' | 'channels'>

/**
 * The most digital channels the device can record next to `analog`; 0 when it can't record
 * them at all, `null` when it always records all its channels.
 */
export function digitalLimit(dev: Dev, samplerate: number, analog: AnalogSettings | null): number | null {
  if (!dev.digitalLimits) return null
  const rate = dev.samplerates.indexOf(samplerate)
  if (!dev.analog || !analog?.channels.length) return dev.digitalLimits[rate] ?? 0
  return dev.analog.digital?.[dev.analog.samplerates.indexOf(analog.samplerate)]?.[analog.channels.length - 1]?.[rate] ?? 0
}

/** Digital channels to record, ascending; `null` when the device always records them all. */
export function digitalChannels(dev: Dev, off: number[]): number[] | null {
  if (!dev.digitalLimits) return null
  return Array.from({ length: dev.channels }, (_, i) => i).filter((i) => !off.includes(i))
}

/** The rate a capture is timed in: the digital one, or without digital channels the analog one. */
export function timelineRate(samplerate: number, analog: AnalogSettings | null, digital: number[] | null): number {
  return digital?.length === 0 && analog?.channels.length ? analog.samplerate || samplerate : samplerate
}

/** Why these settings can't be recorded; `null` when they can. */
export function channelProblem(dev: Dev, samplerate: number, analog: AnalogSettings | null, digital: number[] | null): string | null {
  const inputs = analog?.channels.length ?? 0
  if (inputs > 0 && (digital === null || dev.analog?.scope)) {
    // An oscilloscope records its digital channels at any rate, but not every number of analog ones fits.
    const fits = dev.analog?.digital?.[dev.analog.samplerates.indexOf(analog!.samplerate)]?.map((l) => l[dev.samplerates.indexOf(samplerate)] !== 0)
    if (fits?.[inputs - 1] === false) return `At most ${fits.lastIndexOf(true) + 1} analog at ${fmtRate(samplerate)}. Switch one off, or lower the rate`
  }
  const limit = digitalLimit(dev, samplerate, analog)
  if (limit === null || digital === null) return null
  const on = digital.length
  if (on === 0 && inputs === 0) return 'Switch on at least one channel'
  const alone = analog && dev.analog?.alone?.[dev.analog.samplerates.indexOf(analog.samplerate)]
  if (typeof alone === 'number' && inputs > alone) {
    const rate = fmtRate(analog!.samplerate || samplerate)
    return alone === 0 ? `Analog at ${rate} is too fast for this connection` : `${inputs} analog channels on, ${alone} possible at ${rate}`
  }
  if (on === 0) return null
  if (limit === 0) return 'Too many analog channels for these rates. Use fewer, or lower a rate'
  return on > limit ? `${on} digital channels on, ${limit} possible at ${fmtRate(samplerate)}` : null
}

/** Reads a saved list of switched-off channels. */
export function parseOff(v: unknown): number[] {
  return Array.isArray(v) ? v.filter((c): c is number => Number.isInteger(c) && c >= 0 && c < 64) : []
}
