import type { Status } from './types'
import type { ViewRange } from './view'

// Channels of several devices share one numbering: device 0 keeps its own numbers.
// Must match timeline.rs in logic-core.
export const MAX_DEVICES = 4
export const DEVICE_CHANNELS = 64
export const DEVICE_ANALOG = 16

export const channelDevice = (channel: number) => Math.floor(channel / DEVICE_CHANNELS)
export const ownChannel = (channel: number) => channel % DEVICE_CHANNELS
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
}

const MAX_NAME = 16

/** Short, unique default name for a device: "Demo device" becomes "Demo". */
export function shortDeviceName(full: string, taken: string[] = []): string {
  const short = full
    .replace(/\b(logic analy[sz]er|analy[sz]er|device)\b/gi, ' ')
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
