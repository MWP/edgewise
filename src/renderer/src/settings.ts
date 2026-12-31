import { DECODER_DEFAULTS, decoderChannels, sameFx2Model } from './actions'
import { fitAnalog, parseAnalog, parseOff } from './analog'
import { DEVICE_CHANNELS, hasChannel, MAX_DEVICES, uniqueDeviceName, type Drift, type MoreDevice } from './devices'
import { clampRowHeight, isHeightKey } from './layout'
import { SCOPE_DURATIONS, makeChannels, type DecoderPlacement, type State } from './store'
import { isStackedConfig, type AnalogSettings, type Channel, type DecoderConfig, type DeviceInfo, type PairedSerialDevice, type TriggerCondition, VoltageThresholdSpec } from './types'

/** The capture settings kept across launches (spec: app-shell, Remembered capture settings). */
export interface SavedChannel {
  name: string
  color: string
  visible: boolean
  trigger: TriggerCondition | null
}

export interface SavedDecoder {
  config: DecoderConfig
  visible: boolean
  /** Index of parent decoder in `Saved.decoders` when stacked. */
  parentIndex?: number
}

export interface Saved {
  version: 1
  deviceId: string | null
  /** Optional short name of the first device, when set by the user. */
  deviceName?: string
  /** Optional devices recorded together with the first one (omitted when none). */
  moreDevices?: MoreDevice[]
  /** Optional clock errors measured between devices (omitted when none). */
  drift?: Drift
  samplerate: number
  duration: number
  pretrigger: number
  pretriggerTime: number
  /** Optional programmable input voltage threshold in volts (omitted when default 1.5 V). */
  voltageThreshold?: number
  /** Optional inputs recorded as analog (omitted for the device's default). */
  analog?: AnalogSettings
  /** Digital channels switched off (omitted when none). */
  digitalOff?: number[]
  /** Set when captures repeat until stopped. */
  repeat?: boolean
  channels: (SavedChannel | null)[]
  /** Optional display ordering of hardware channel indices (omitted when default 0..n-1). */
  channelOrder?: number[]
  /** Optional decoder row placement relative to signals (omitted when default 'below'). */
  decoderPlacement?: DecoderPlacement
  /** Optional reversed bottom-up channel order (omitted when false). */
  reverseChannels?: boolean
  /** Optional custom interleaved track order (`c:<ch>` and `d:<decoderIdx>:<row>`). */
  trackOrder?: string[]
  /** Optional row heights in pixels set by the user (omitted when none). */
  rowHeights?: Record<string, number>
  /** Optional: scale the channels to the window height (omitted when off). */
  autoLayout?: boolean
  decoders: SavedDecoder[]
}

const KEY = 'edgewise.settings'
const SERIAL_DEFAULTS_KEY = 'edgewise.serialDefaults'
const PAIRED_SERIAL_KEY = 'edgewise.pairedSerialDevices'
export const SERIAL_BAUD_RATES = [115200, 921600, 57600, 230400, 460800, 1000000] as const
/** 0 = Auto (probes 115200 first, then 921600). */
export const DEFAULT_SERIAL_BAUD = 0

export interface SerialConnectDefaults {
  portName: string
  baudRate: number
}

export function pairedSerialKey(entry: Pick<PairedSerialDevice, 'vid' | 'pid' | 'serialNumber'>): string {
  return `${entry.vid.toString(16).padStart(4, '0')}:${entry.pid.toString(16).padStart(4, '0')}:${entry.serialNumber}`
}

export function samePairedSerial(
  a: Pick<PairedSerialDevice, 'vid' | 'pid' | 'serialNumber'>,
  b: Pick<PairedSerialDevice, 'vid' | 'pid' | 'serialNumber'>
): boolean {
  return a.vid === b.vid && a.pid === b.pid && a.serialNumber === b.serialNumber
}
const DEFAULT_DURATION = 0.1
const DEFAULT_PRETRIGGER = 0.1
const DEFAULT_PRETRIGGER_TIME = 0.1
const DEFAULT_VOLTAGE_THRESHOLD = 1.5
const TRIGGERS: (TriggerCondition | null)[] = [null, 'rising', 'falling', 'edge', 'high', 'low']

const SAVED_TRACK_RE = /^(?:c:\d+|d:\d+:\d+)$/

const roundTenth = (v: number) => Math.round(v * 10) / 10

/** The threshold closest to `v` that the device has. */
export function fitThreshold(v: number, { min, max, step, choices }: VoltageThresholdSpec): number {
  if (choices?.length) return choices.reduce((a, b) => (Math.abs(b - v) < Math.abs(a - v) ? b : a))
  const clamped = Math.min(max, Math.max(min, v))
  const inv = step > 0 ? Math.round(1 / step) : 10
  return Math.round(clamped * inv) / inv
}

export function toSaved(
  s: Pick<State, 'deviceId' | 'samplerate' | 'duration' | 'pretrigger' | 'pretriggerTime' | 'channels' | 'decoders'> &
    Partial<Pick<State, 'decoderPlacement' | 'reverseChannels' | 'trackOrder' | 'voltageThreshold' | 'analog' | 'digitalOff' | 'repeat' | 'rowHeights' | 'autoLayout' | 'deviceName' | 'moreDevices' | 'drift'>>
): Saved {
  // Store channels indexed by hardware index for backward compatibility with v1 settings.
  const byIndex: (SavedChannel | null)[] = Array.from(
    { length: s.channels.reduce((n, c) => Math.max(n, c.index + 1), 0) },
    () => null
  )
  for (const c of s.channels) {
    byIndex[c.index] = { name: c.name, color: c.color, visible: c.visible, trigger: c.trigger }
  }
  const order = s.channels.map((c) => c.index)
  const isDefaultOrder = order.every((idx, pos) => pos === 0 || idx > order[pos - 1])
  const decIdToIdx = new Map<number, number>(s.decoders.map((d, idx) => [d.id, idx]))
  const savedTrackOrder: string[] = []
  for (const key of s.trackOrder ?? []) {
    if (key.startsWith('ch:')) {
      const ch = Number(key.slice(3))
      if (Number.isInteger(ch) && ch >= 0) savedTrackOrder.push(`c:${ch}`)
    } else if (key.startsWith('dec:')) {
      const parts = key.split(':')
      const id = Number(parts[1])
      const row = Number(parts[2])
      const idx = decIdToIdx.get(id)
      if (idx !== undefined && Number.isInteger(row) && row >= 0) savedTrackOrder.push(`d:${idx}:${row}`)
    }
  }
  return {
    version: 1,
    deviceId: s.deviceId,
    ...(s.deviceName ? { deviceName: s.deviceName } : {}),
    ...(s.moreDevices?.length ? { moreDevices: s.moreDevices } : {}),
    ...(s.drift && Object.keys(s.drift).length > 0 ? { drift: s.drift } : {}),
    samplerate: s.samplerate,
    duration: s.duration,
    pretrigger: s.pretrigger,
    pretriggerTime: s.pretriggerTime,
    ...(typeof s.voltageThreshold === 'number' &&
    Number.isFinite(s.voltageThreshold) &&
    roundTenth(s.voltageThreshold) !== DEFAULT_VOLTAGE_THRESHOLD
      ? { voltageThreshold: roundTenth(s.voltageThreshold) }
      : {}),
    ...(s.analog ? { analog: s.analog } : {}),
    ...(s.digitalOff?.length ? { digitalOff: s.digitalOff } : {}),
    ...(s.repeat ? { repeat: true } : {}),
    channels: byIndex,
    ...(isDefaultOrder ? {} : { channelOrder: order }),
    ...(s.decoderPlacement === 'above' ? { decoderPlacement: 'above' as const } : {}),
    ...(s.reverseChannels ? { reverseChannels: true } : {}),
    ...(savedTrackOrder.length > 0 ? { trackOrder: savedTrackOrder } : {}),
    ...(s.rowHeights && Object.keys(s.rowHeights).length > 0 ? { rowHeights: s.rowHeights } : {}),
    ...(s.autoLayout ? { autoLayout: true } : {}),
    decoders: s.decoders.map(({ config, visible }) => {
      if (isStackedConfig(config)) {
        const parentIndex = decIdToIdx.get(config.parentId)
        const { parentId: _drop, ...rest } = config
        return { config: rest, visible, ...(parentIndex !== undefined ? { parentIndex } : {}) }
      }
      return { config, visible }
    })
  }
}

const isObj = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v)

function parseChannel(v: unknown): SavedChannel | null {
  if (!isObj(v)) return null
  const { name, color, visible, trigger } = v
  if (typeof name !== 'string' || typeof color !== 'string' || typeof visible !== 'boolean') return null
  if (!TRIGGERS.includes(trigger as TriggerCondition | null)) return null
  return { name, color, visible, trigger: trigger as TriggerCondition | null }
}

function parseDecoder(v: unknown): SavedDecoder | null {
  if (!isObj(v) || !isObj(v.config)) return null
  const kind = v.config.kind
  if (kind === 'sigrok') {
    const decoderId = v.config.decoderId
    if (typeof decoderId !== 'string' || !decoderId.trim()) return null
    const channels: Record<string, number | null> = {}
    if (isObj(v.config.channels)) {
      for (const [k, val] of Object.entries(v.config.channels)) {
        if (val === null || (typeof val === 'number' && Number.isInteger(val) && val >= 0)) {
          channels[k] = val
        }
      }
    }
    const options: Record<string, string | number> = {}
    if (isObj(v.config.options)) {
      for (const [k, val] of Object.entries(v.config.options)) {
        if (typeof val === 'string' || (typeof val === 'number' && Number.isFinite(val))) {
          options[k] = val
        }
      }
    }
    const parentIndex =
      typeof v.parentIndex === 'number' && Number.isInteger(v.parentIndex) && v.parentIndex >= 0
        ? v.parentIndex
        : undefined
    return {
      config: { kind: 'sigrok', decoderId: decoderId.trim(), channels, options },
      visible: typeof v.visible === 'boolean' ? v.visible : true,
      ...(parentIndex !== undefined ? { parentIndex } : {})
    }
  }
  if (typeof kind !== 'string' || !(kind in DECODER_DEFAULTS)) return null
  const defaults = DECODER_DEFAULTS[kind as keyof typeof DECODER_DEFAULTS]
  const config: Record<string, string | number | boolean | number[] | null | undefined> = { ...defaults }
  for (const [k, val] of Object.entries(v.config)) {
    if (!(k in defaults)) continue
    const def = defaults[k]
    if (Array.isArray(def)) {
      if (Array.isArray(val) && val.every((n) => typeof n === 'number')) config[k] = val as number[]
      continue
    }
    // Numeric fields may be null (e.g. an unused SPI or Parallel clock/enable line).
    const ok = typeof val === typeof def || (val === null && typeof def === 'number') || (def === null && typeof val === 'number')
    if (ok) config[k] = val as string | number | boolean | null
  }
  const parentIndex =
    typeof v.parentIndex === 'number' && Number.isInteger(v.parentIndex) && v.parentIndex >= 0
      ? v.parentIndex
      : undefined
  return {
    config: config as DecoderConfig,
    visible: typeof v.visible === 'boolean' ? v.visible : true,
    ...(parentIndex !== undefined ? { parentIndex } : {})
  }
}

function parseMoreDevices(v: unknown, first: unknown): MoreDevice[] {
  if (!Array.isArray(v)) return []
  const out: MoreDevice[] = []
  for (const d of v) {
    if (!isObj(d) || typeof d.id !== 'string' || typeof d.name !== 'string' || !d.name.trim()) continue
    if (d.id === first || out.some((o) => o.id === d.id) || out.length + 1 >= MAX_DEVICES) continue
    const num = (x: unknown, fallback: number) => (typeof x === 'number' && Number.isFinite(x) && x >= 0 ? x : fallback)
    out.push({
      id: d.id,
      name: uniqueDeviceName(d.name, out.map((o) => o.name)),
      label: typeof d.label === 'string' ? d.label : d.name,
      channels: Math.min(DEVICE_CHANNELS, Math.floor(num(d.channels, 8))),
      samplerate: num(d.samplerate, 0),
      voltageThreshold: num(d.voltageThreshold, DEFAULT_VOLTAGE_THRESHOLD),
      ...(parseAnalog(d.analog) ? { analog: parseAnalog(d.analog) } : {}),
      ...(parseOff(d.digitalOff).length > 0 ? { digitalOff: parseOff(d.digitalOff) } : {})
    })
  }
  return out
}

/** Reads saved settings; `null` if missing, unreadable or from an unknown version. */
export function parseSaved(text: string | null): Saved | null {
  if (!text) return null
  let v: unknown
  try {
    v = JSON.parse(text)
  } catch {
    return null
  }
  if (!isObj(v) || v.version !== 1) return null
  const {
    deviceId,
    deviceName,
    moreDevices,
    drift,
    samplerate,
    duration,
    pretrigger,
    pretriggerTime,
    voltageThreshold,
    analog,
    digitalOff,
    repeat,
    channels,
    channelOrder,
    decoderPlacement,
    reverseChannels,
    trackOrder,
    rowHeights,
    autoLayout,
    decoders
  } = v
  const parsedDrift = isObj(drift)
    ? Object.entries(drift).filter((e): e is [string, number] => typeof e[1] === 'number' && Math.abs(e[1]) <= 1000)
    : []
  const parsedAnalog = parseAnalog(analog)
  const parsedOff = parseOff(digitalOff)
  const parsedMore = parseMoreDevices(moreDevices, deviceId)
  const parsedOrder =
    Array.isArray(channelOrder) && channelOrder.every((n) => typeof n === 'number' && Number.isInteger(n) && n >= 0)
      ? (channelOrder as number[])
      : undefined
  const parsedPlacement: DecoderPlacement | undefined = decoderPlacement === 'above' ? 'above' : undefined
  const parsedReverse = reverseChannels === true ? true : undefined
  const parsedTrackOrder =
    Array.isArray(trackOrder) && trackOrder.length > 0
      ? trackOrder.filter((k): k is string => typeof k === 'string' && SAVED_TRACK_RE.test(k))
      : undefined
  const parsedThreshold =
    typeof voltageThreshold === 'number' && Number.isFinite(voltageThreshold) && voltageThreshold >= 0 && voltageThreshold <= 6
      ? roundTenth(voltageThreshold)
      : undefined
  const parsedHeights = isObj(rowHeights)
    ? Object.entries(rowHeights)
        .filter((e): e is [string, number] => isHeightKey(e[0]) && typeof e[1] === 'number' && Number.isFinite(e[1]))
        .map(([k, h]) => [k, clampRowHeight(k, h)] as const)
    : []
  return {
    version: 1,
    deviceId: typeof deviceId === 'string' ? deviceId : null,
    ...(typeof deviceName === 'string' && deviceName.trim() ? { deviceName: deviceName.trim() } : {}),
    ...(parsedMore.length > 0 ? { moreDevices: parsedMore } : {}),
    ...(parsedDrift.length > 0 ? { drift: Object.fromEntries(parsedDrift) } : {}),
    samplerate: typeof samplerate === 'number' ? samplerate : 0,
    duration: typeof duration === 'number' && SCOPE_DURATIONS.includes(duration) ? duration : DEFAULT_DURATION,
    pretrigger: typeof pretrigger === 'number' && pretrigger >= 0 && pretrigger <= 0.9 ? pretrigger : DEFAULT_PRETRIGGER,
    pretriggerTime:
      typeof pretriggerTime === 'number' && pretriggerTime >= 0 && pretriggerTime <= 1 ? pretriggerTime : DEFAULT_PRETRIGGER_TIME,
    ...(parsedThreshold !== undefined && parsedThreshold !== DEFAULT_VOLTAGE_THRESHOLD
      ? { voltageThreshold: parsedThreshold }
      : {}),
    ...(parsedAnalog ? { analog: parsedAnalog } : {}),
    ...(parsedOff.length > 0 ? { digitalOff: parsedOff } : {}),
    ...(repeat === true ? { repeat } : {}),
    channels: Array.isArray(channels) ? channels.map(parseChannel) : [],
    ...(parsedOrder ? { channelOrder: parsedOrder } : {}),
    ...(parsedPlacement ? { decoderPlacement: parsedPlacement } : {}),
    ...(parsedReverse ? { reverseChannels: parsedReverse } : {}),
    ...(parsedTrackOrder && parsedTrackOrder.length > 0 ? { trackOrder: parsedTrackOrder } : {}),
    ...(parsedHeights.length > 0 ? { rowHeights: Object.fromEntries(parsedHeights) } : {}),
    ...(autoLayout === true ? { autoLayout } : {}),
    decoders: Array.isArray(decoders) ? decoders.map(parseDecoder).filter((d): d is SavedDecoder => d !== null) : []
  }
}

export function load(): Saved | null {
  try {
    return parseSaved(localStorage.getItem(KEY))
  } catch {
    return null
  }
}

export function save(saved: Saved) {
  try {
    localStorage.setItem(KEY, JSON.stringify(saved))
  } catch {}
}

/** Parses last-used serial popover defaults (convenience only; never auto-probed on startup). */
export function parseSerialDefaults(text: string | null): SerialConnectDefaults | null {
  if (!text) return null
  let v: unknown
  try {
    v = JSON.parse(text)
  } catch {
    return null
  }
  if (!isObj(v)) return null
  const portName = typeof v.portName === 'string' ? v.portName.trim() : ''
  const baudRate =
    typeof v.baudRate === 'number' && Number.isInteger(v.baudRate) && v.baudRate >= 0
      ? v.baudRate
      : DEFAULT_SERIAL_BAUD
  if (!portName && baudRate === DEFAULT_SERIAL_BAUD) return null
  return { portName, baudRate }
}

export function loadSerialDefaults(): SerialConnectDefaults | null {
  try {
    return parseSerialDefaults(localStorage.getItem(SERIAL_DEFAULTS_KEY))
  } catch {
    return null
  }
}

export function saveSerialDefaults(defaults: SerialConnectDefaults) {
  try {
    localStorage.setItem(SERIAL_DEFAULTS_KEY, JSON.stringify(defaults))
  } catch {}
}

/** Parses persisted paired USB serial devices (matched by vid, pid, and USB serial number). */
export function parsePairedSerialDevices(text: string | null): PairedSerialDevice[] {
  if (!text) return []
  let raw: unknown
  try {
    raw = JSON.parse(text)
  } catch {
    return []
  }
  if (!Array.isArray(raw)) return []
  const out: PairedSerialDevice[] = []
  const seen = new Set<string>()
  for (const item of raw) {
    if (!isObj(item)) continue
    const { vid, pid, serialNumber, baudRate, name } = item
    if (
      typeof vid !== 'number' ||
      !Number.isInteger(vid) ||
      vid < 0 ||
      vid > 0xffff ||
      typeof pid !== 'number' ||
      !Number.isInteger(pid) ||
      pid < 0 ||
      pid > 0xffff ||
      typeof serialNumber !== 'string'
    ) {
      continue
    }
    const trimmedSerial = serialNumber.trim()
    if (!trimmedSerial) continue
    const validBaud =
      typeof baudRate === 'number' && Number.isInteger(baudRate) && baudRate >= 0 ? baudRate : DEFAULT_SERIAL_BAUD
    const entry: PairedSerialDevice = {
      vid,
      pid,
      serialNumber: trimmedSerial,
      baudRate: validBaud,
      ...(typeof name === 'string' && name.trim() ? { name: name.trim() } : {})
    }
    const key = pairedSerialKey(entry)
    if (seen.has(key)) continue
    seen.add(key)
    out.push(entry)
  }
  return out
}

export function loadPairedSerialDevices(): PairedSerialDevice[] {
  try {
    return parsePairedSerialDevices(localStorage.getItem(PAIRED_SERIAL_KEY))
  } catch {
    return []
  }
}

export function savePairedSerialDevices(entries: PairedSerialDevice[]) {
  try {
    localStorage.setItem(PAIRED_SERIAL_KEY, JSON.stringify(entries))
  } catch {}
}

/** Default channels for one or several devices' channel counts, with the given per-index settings laid over them. */
export function overlayChannels(n: number | number[], over: (SavedChannel | null)[], order?: number[]): Channel[] {
  const list = makeChannels(n).map((c) => (over[c.index] ? { ...c, ...over[c.index], index: c.index } : c))
  const byIndex = new Map(list.map((c) => [c.index, c]))
  if (!order?.length) return list
  const seen = new Set<number>()
  const ordered: Channel[] = []
  for (const idx of order) {
    const c = byIndex.get(idx)
    if (c && !seen.has(idx)) {
      seen.add(idx)
      ordered.push(c)
    }
  }
  for (const c of list) {
    if (!seen.has(c.index)) ordered.push(c)
  }
  return ordered
}

export interface Fitted {
  deviceId: string
  deviceName: string
  moreDevices: MoreDevice[]
  samplerate: number
  voltageThreshold: number
  analog: AnalogSettings | null
  digitalOff: number[]
  channels: Channel[]
  decoderPlacement: DecoderPlacement
  reverseChannels: boolean
  trackOrder: string[]
  decoders: SavedDecoder[]
}

/** Fits the settings of a further device to what it supports. */
export function fitMoreDevice(m: MoreDevice, dev: DeviceInfo): MoreDevice {
  const t = dev.voltageThreshold
  return {
    ...m,
    id: dev.id,
    label: dev.name,
    channels: dev.channels,
    samplerate: dev.samplerates.includes(m.samplerate) ? m.samplerate : dev.defaultSamplerate,
    voltageThreshold: t ? fitThreshold(m.voltageThreshold, t) : m.voltageThreshold,
    ...(m.analog ? { analog: dev.analog ? fitAnalog(m.analog, dev.analog) : null } : {})
  }
}

/** Fits saved settings to the listed devices; `null` if no device is listed. */
export function fitToDevice(saved: Saved, devices: DeviceInfo[]): Fitted | null {
  const { deviceId } = saved
  const dev =
    (deviceId && (devices.find((d) => d.id === deviceId) ?? devices.find((d) => sameFx2Model(d.id, deviceId)))) || devices[0]
  if (!dev) return null
  // The others stay chosen even if they aren't connected right now.
  const used = new Set([dev.id])
  const moreDevices: MoreDevice[] = []
  for (const m of saved.moreDevices ?? []) {
    const now = devices.find((d) => d.id === m.id) ?? devices.find((d) => !used.has(d.id) && sameFx2Model(d.id, m.id))
    if (used.has(now?.id ?? m.id)) continue
    used.add(now?.id ?? m.id)
    moreDevices.push(now ? fitMoreDevice(m, now) : m)
  }
  const counts = [dev.channels, ...moreDevices.map((m) => m.channels)]
  const oldToNewIdx = new Map<number, number>()
  const decoders: SavedDecoder[] = []
  // Admit root decoders whose channels fit, then iteratively admit stacked children whose parents were admitted.
  let progress = true
  while (progress) {
    progress = false
    saved.decoders.forEach((d, oldIdx) => {
      if (oldToNewIdx.has(oldIdx)) return
      if (d.parentIndex !== undefined) {
        const mappedParent = oldToNewIdx.get(d.parentIndex)
        if (mappedParent === undefined) return
        oldToNewIdx.set(oldIdx, decoders.length)
        decoders.push({ ...d, parentIndex: mappedParent })
        progress = true
        return
      }
      if (decoderChannels(d.config).every((ch) => hasChannel(counts, ch))) {
        oldToNewIdx.set(oldIdx, decoders.length)
        decoders.push(d)
        progress = true
      }
    })
  }
  const trackOrder: string[] = []
  for (const key of saved.trackOrder ?? []) {
    if (key.startsWith('c:')) {
      const ch = Number(key.slice(2))
      if (Number.isInteger(ch) && ch >= 0 && hasChannel(counts, ch)) trackOrder.push(key)
    } else if (key.startsWith('d:')) {
      const parts = key.split(':')
      const newIdx = oldToNewIdx.get(Number(parts[1]))
      const row = Number(parts[2])
      if (newIdx !== undefined && Number.isInteger(row) && row >= 0) trackOrder.push(`d:${newIdx}:${row}`)
    }
  }
  const baseThreshold = saved.voltageThreshold ?? dev.voltageThreshold?.default ?? DEFAULT_VOLTAGE_THRESHOLD
  const fittedThreshold = dev.voltageThreshold
    ? fitThreshold(baseThreshold, dev.voltageThreshold)
    : baseThreshold
  return {
    deviceId: dev.id,
    deviceName: dev.id === deviceId ? (saved.deviceName ?? '') : '',
    moreDevices,
    samplerate: dev.samplerates.includes(saved.samplerate) ? saved.samplerate : dev.defaultSamplerate,
    voltageThreshold: fittedThreshold,
    analog: saved.analog && dev.analog ? fitAnalog(saved.analog, dev.analog) : null,
    digitalOff: saved.digitalOff ?? [],
    channels: overlayChannels(counts, saved.channels, saved.channelOrder),
    decoderPlacement: saved.decoderPlacement ?? 'below',
    reverseChannels: saved.reverseChannels ?? false,
    trackOrder,
    decoders
  }
}
