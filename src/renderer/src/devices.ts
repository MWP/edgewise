import type { AnalogSettings, Status, PipelineSpec, PipelineStage } from './types'
import type { ViewRange } from './view'

// Channels of several devices share one numbering: device 0 keeps its own numbers.
// Must match timeline.rs in logic-core.
export const MAX_DEVICES = 4
export const DEVICE_CHANNELS = 64
export const DEVICE_ANALOG = 16

export const channelDevice = (channel: number) => Math.floor(channel / DEVICE_CHANNELS)
export const ownChannel = (channel: number) => channel % DEVICE_CHANNELS
export const joinChannel = (device: number, own: number) => device * DEVICE_CHANNELS + own
export const analogDevice = (channel: number) => Math.floor(channel / DEVICE_ANALOG)
export const ownAnalog = (channel: number) => channel % DEVICE_ANALOG

/** Where a device's recording lies: its sample `n` is at `start + n * step` on the time axis. */
export interface DevicePart {
  start: number
  step: number
  samples: number
}

type PartStatus = Pick<Status, 'samples' | 'devices'>

export function devicePart(status: PartStatus, device: number): DevicePart | null {
  if (!status.devices?.length) return device === 0 ? { start: 0, step: 1, samples: status.samples } : null
  return status.devices[device] ?? null
}

export function deviceParts(status: PartStatus): DevicePart[] {
  return status.devices?.length ? status.devices : [devicePart(status, 0)!]
}

/** The view in a device's own samples. */
export function ownView(view: ViewRange, part: DevicePart): ViewRange {
  return { start: (view.start - part.start) / part.step, spp: view.spp / part.step }
}

/** Changes whenever a device's recording moves on the time axis. */
export function placementKey(status: PartStatus): string {
  return status.devices?.map((d) => `${d.start}/${d.step}/${d.samples}`).join(',') ?? ''
}

/** A device recorded together with the first one, with its own settings. */
export interface MoreDevice {
  id: string
  /** Short name shown with its channels. */
  name: string
  /** The device's full name, to show it while it isn't connected. */
  label: string
  channels: number
  samplerate: number
  voltageThreshold: number
  /** Inputs recorded as analog; the device's default when missing. */
  analog?: AnalogSettings | null
  /** The device's own digital channels that are switched off. */
  digitalOff?: number[]
}

const MAX_NAME = 16

/** Short, unique default name for a device: "Demo device" becomes "Demo". */
export function shortDeviceName(full: string, taken: string[] = []): string {
  const short = full
    .replace(/\b(logic analy[sz]er|analy[sz]er|device)\b/gi, ' ')
    .replace(/\boscilloscope\b/i, 'scope')
    .replace(/\s+/g, ' ')
    .trim()
  return uniqueDeviceName(short || full, taken)
}

export function uniqueDeviceName(name: string, taken: string[]): string {
  const base = name.replace(/\s+/g, ' ').trim().slice(0, MAX_NAME).trim() || 'Device'
  let out = base
  for (let n = 2; taken.includes(out); n++) out = `${base.slice(0, MAX_NAME - 2).trim()} ${n}`
  return out
}

/** Channel numbers of devices with these channel counts. */
export function channelIndexes(counts: number[]): number[] {
  return counts.flatMap((n, d) => Array.from({ length: Math.min(n, DEVICE_CHANNELS) }, (_, i) => d * DEVICE_CHANNELS + i))
}

export function hasChannel(counts: number[], channel: number): boolean {
  return ownChannel(channel) < (counts[channelDevice(channel)] ?? 0)
}

/** Channel counts by device of what is recorded. */
export function recordedCounts(status: Pick<Status, 'channels' | 'devices'>): number[] {
  return status.devices?.length ? status.devices.map((d) => d.channels) : [status.channels]
}

export type SlotMap = (device: number) => number | null

/**
 * Where each device's channel settings go when the chosen devices change from `from` to `to`.
 * A device keeps its settings; one that took another's place takes over its settings.
 */
export function slotMap(from: string[], to: string[]): SlotMap {
  return (device) => {
    const same = to.indexOf(from[device])
    if (same >= 0) return same
    return device < to.length && !from.includes(to[device]) ? device : null
  }
}

export function moveChannel(channel: number, map: SlotMap): number | null {
  const device = map(channelDevice(channel))
  return device === null ? null : device * DEVICE_CHANNELS + ownChannel(channel)
}

/** Moves a gutter order key (`ch:`, `an:`) or a row height key; `null` if its device is gone. */
export function moveRowKey(key: string, map: SlotMap): string | null {
  const [, kind, index] = /^(ch|an):(\d+)$/.exec(key) ?? []
  if (kind === 'ch') {
    const ch = moveChannel(Number(index), map)
    return ch === null ? null : `ch:${ch}`
  }
  if (kind === 'an') {
    const device = map(analogDevice(Number(index)))
    return device === null ? null : `an:${device * DEVICE_ANALOG + ownAnalog(Number(index))}`
  }
  if (!key.startsWith('an:')) return key
  const [, own, name] = /^an:(?:([1-9]\d*)\/)?(.*)$/.exec(key)!
  const device = map(Number(own ?? 0))
  return device === null ? null : `an:${device > 0 ? `${device}/` : ''}${name}`
}

const UNITS: Record<string, number> = { s: 1, ms: 1e-3, us: 1e-6, µs: 1e-6, μs: 1e-6, ns: 1e-9 }

/** Reads a time such as `1.25 ms` or `-300us`, in seconds; plain numbers are milliseconds. */
export function parseOffset(text: string): number | null {
  const m = /^([+\-−]?)\s*(\d+(?:[.,]\d*)?|[.,]\d+)\s*(s|ms|us|µs|μs|ns)?$/i.exec(text.trim())
  if (!m) return null
  const value = Number(m[2].replace(',', '.')) * UNITS[(m[3] ?? 'ms').toLowerCase()]
  return m[1] && m[1] !== '+' ? -value : value
}

/** A time exact to the nanosecond, readable by `parseOffset`. */
export function formatOffset(seconds: number): string {
  const ns = Math.round(seconds * 1e9)
  const [unit, div] = Math.abs(ns) >= 1e6 ? ['ms', 1e6] : Math.abs(ns) >= 1e3 ? ['µs', 1e3] : ['ns', 1]
  return `${ns / (div as number)} ${unit}`
}

/** Clock error in ppm of a device against another, by `deviceId|clockId`. */
export type Drift = Record<string, number>

/** The remembered drift of `id` against `clock`, also if it was measured the other way round. */
export function knownDrift(drift: Drift, id: string, clock: string): number {
  if (id === clock) return 0
  const other = drift[`${clock}|${id}`]
  return drift[`${id}|${clock}`] ?? (other === undefined ? 0 : (1 / (1 + other / 1e6) - 1) * 1e6)
}

export function rememberDrift(drift: Drift, id: string, clock: string, ppm: number): Drift {
  const next = { ...drift }
  delete next[`${clock}|${id}`]
  delete next[`${id}|${clock}`]
  if (ppm !== 0) next[`${id}|${clock}`] = ppm
  return next
}

/** Which of the devices sets the time axis: the fastest, or the first of equally fast ones. */
export function clockDevice(rates: number[]): number {
  return rates.indexOf(Math.max(...rates))
}

/** Conditions of one device must all be met; between devices, any one device is enough. */
export function triggerSummary(terms: { channel: number; text: string }[]): string {
  const byDevice = new Map<number, string[]>()
  for (const t of terms) {
    const d = channelDevice(t.channel)
    byDevice.set(d, [...(byDevice.get(d) ?? []), t.text])
  }
  return [...byDevice.values()].map((v) => v.join(' & ')).join(' or ')
}

/** Contract rules with their channels moved; a rule that loses one is dropped. */
export function moveRules<T extends { sourceCh: number; targetCh: number; qualifierCh: number | null }>(
  rules: T[],
  move: (channel: number) => number | null
): T[] {
  return rules.flatMap((r) => {
    const [sourceCh, targetCh] = [move(r.sourceCh), move(r.targetCh)]
    const qualifierCh = r.qualifierCh === null ? null : move(r.qualifierCh)
    if (sourceCh === null || targetCh === null || (qualifierCh === null && r.qualifierCh !== null)) return []
    return sourceCh === r.sourceCh && targetCh === r.targetCh && qualifierCh === r.qualifierCh ? [r] : [{ ...r, sourceCh, targetCh, qualifierCh }]
  })
}

/** Pipelines with the channels of their edge stages moved; one that loses a channel is dropped. */
export function movePipelines(specs: PipelineSpec[], move: (channel: number) => number | null): PipelineSpec[] {
  return specs.flatMap((spec) => {
    const stages = spec.stages.map((s) => {
      if (s.kind.kind !== 'gpioEdge') return s
      const channel = move(s.kind.channel)
      return channel === null ? null : { ...s, kind: { ...s.kind, channel } }
    })
    return stages.includes(null) ? [] : [{ ...spec, stages: stages as PipelineStage[] }]
  })
}
