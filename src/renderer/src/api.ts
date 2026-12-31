import type {
  AnalogSettings,
  Annotation,
  Anomaly,
  AutoDetectResult,
  BusFormat,
  BusSpan,
  CaptureDiffReport,
  AnalogStats,
  ChannelStats,
  DecoderConfig,
  DeviceInfo,
  DeviceStart,
  DiffAnchor,
  EdgewiseSession,
  FilteredPage,
  LinuxUdevInstallResult,
  LoadedCapture,
  Measurement,
  PairedSerialDevice,
  PairedSerialIssue,
  PipelineSpec,
  PipelineTraceReport,
  ProtocolFrame,
  PulseTrigger,
  ReferenceSummary,
  ScalarStateSpan,
  SegmentDetail,
  SegmentPage,
  SegmentRuleMode,
  SerialPortEntry,
  SigrokDecoderConfig,
  SigrokDecoderInfo,
  SigrokHostStatus,
  SigrokStatus,
  SimInspectResult,
  SimulationMeta,
  Status,
  TerminalLine,
  TimingContractResult,
  TimingContractRule,
  WinUsbInstallResult
} from './types'

interface Bridge {
  readOnly?: boolean
  registerDroppedFile?: (file: File) => Promise<string>
  call: (method: string, ...args: unknown[]) => Promise<any>
  openDialog: () => Promise<string | null>
  saveDialog: (kind: 'sr' | 'ewset' | 'vcd' | 'csv' | 'json') => Promise<string | null>
  copyText: (text: string) => Promise<void>
  openFirmwareFolder: () => Promise<void>
  chooseFirmware: (file: string) => Promise<boolean>
  installUsbDriver: (deviceId: string, deviceName: string, confirm?: boolean) => Promise<WinUsbInstallResult>
  installLinuxUdevRules: (deviceName: string, confirm?: boolean) => Promise<LinuxUdevInstallResult>
  sigrokListDecoders?: (forceRefresh?: boolean) => Promise<SigrokHostStatus>
  sigrokSetDecodersDir?: (dir: string | null) => Promise<SigrokHostStatus>
  sigrokChooseDecodersDir?: () => Promise<SigrokHostStatus | null>
  sigrokAddDecoder?: (config: SigrokDecoderConfig, meta: SigrokDecoderInfo) => Promise<number>
  sigrokUpdateDecoder?: (id: number, config: SigrokDecoderConfig) => Promise<void>
  sigrokRemoveDecoder?: (id: number) => Promise<void>
  sigrokDecode?: (id: number) => Promise<{ ok: boolean; cancelled?: boolean; annotationCount: number; error?: string }>
  sigrokCancel?: (id: number) => Promise<void>
  pluginsChooseDecoderFile?: () => Promise<{ path: string; source: string } | null>
  pluginsReadFile?: (filePath: string) => Promise<string>
  pluginsRunDecoder?: (req: {
    source: string
    filename?: string
    decoderId?: number | null
    channels?: number[]
    parentDecoderId?: number | null
    parentRow?: number
    options?: Record<string, string | number | boolean>
    timeoutMs?: number
  }) => Promise<{
    ok: boolean
    decoderId: number | null
    meta: { apiVersion: number; id: string; name: string; description?: string; rows: string[]; input: 'raw' | 'stacked' } | null
    annotationCount: number
    durationMs: number
    logs: string[]
    error: { message: string; line: number | null; column: number | null; stack?: string } | null
  }>
  pluginsRunScript?: (req: {
    source: string
    filename?: string
    decoders?: Array<{ id: number; name: string; rows: string[] }>
    timeoutMs?: number
  }) => Promise<{
    ok: boolean
    durationMs: number
    logs: string[]
    exports: Array<{ filename: string; encoding: 'utf8' | 'base64'; content: string; bytes: number }>
    vcdCapture: string | null
    returnValue: string | null
    error: { message: string; line: number | null; column: number | null; stack?: string } | null
  }>
  pluginsSaveExport?: (artifact: {
    filename: string
    encoding: 'utf8' | 'base64'
    content: string
    bytes: number
  }) => Promise<string | null>
  pluginsLoadSynthesizedVcd?: (vcdText: string) => Promise<LoadedCapture>
  confirmClear: () => Promise<boolean>
  onMenu: (cb: (cmd: string) => void) => () => void
  platform: string
}

declare global {
  interface Window {
    edgewise: Bridge
  }
}

export const bridge = window.edgewise
const call = bridge.call

export interface StartOptions {
  deviceId: string
  samplerate: number
  sampleLimit: number
  trigger: { channel: number; condition: string }[]
  pulseTrigger?: PulseTrigger | null
  pretrigger: number
  pretriggerTime: number
  voltageThreshold?: number
  analog?: AnalogSettings
  digital?: number[]
  /** Two or more devices to record together; replaces the single-device fields. */
  devices?: DeviceStart[]
  /** Capture again and again until stopped. */
  repeat?: boolean
}

/** Typed wrapper over the Rust engine living in the main process. */
export const engine = {
  listDevices: (): Promise<DeviceInfo[]> => call('listDevices'),
  /** Full scan including sigrok-cli; can take seconds. */
  rescanDevices: (): Promise<DeviceInfo[]> => call('rescanDevices'),
  /** Lists available OS serial ports without probing them. */
  listSerialPorts: (): Promise<SerialPortEntry[]> => call('listSerialPorts'),
  /** Explicitly probes a serial port for an OLS/SUMP logic analyzer and registers it (baudRate 0 = Auto). */
  connectSerialDevice: (portName: string, baudRate: number): Promise<DeviceInfo> =>
    call('connectSerialDevice', portName, baudRate),
  /** Unregisters a previously connected OLS/SUMP serial device. */
  disconnectSerialDevice: (deviceId: string): Promise<boolean> => call('disconnectSerialDevice', deviceId),
  /** Syncs the list of remembered paired USB serial devices to the native SUMP scanner. */
  setPairedSerialDevices: (entries: PairedSerialDevice[]): Promise<void> => call('setPairedSerialDevices', entries),
  /** Lists actionable issues for plugged-in paired serial devices that failed auto-reconnect. */
  listPairedSerialIssues: (): Promise<PairedSerialIssue[]> => call('listPairedSerialIssues'),
  sigrokStatus: (): Promise<SigrokStatus> => call('sigrokStatus'),
  start: (opts: StartOptions): Promise<void> => call('start', opts),
  /** New settings for a repeating run. */
  update: (opts: StartOptions): Promise<void> => call('update', opts),
  stop: (): Promise<void> => call('stop'),
  /** Discards the capture and goes back to idle; ignored while capturing. */
  clear: (): Promise<void> => call('clear'),
  setGlitchFilter: (minSamples: number): Promise<void> => call('setGlitchFilter', minSamples),
  /** Moves a device: its first sample comes `offset` clock device samples after the clock device's. */
  setDeviceOffset: (device: number, offset: number): Promise<void> => call('setDeviceOffset', device, offset),
  resetDeviceAlignment: (device: number): Promise<void> => call('resetDeviceAlignment', device),
  /** Moves the first channel's device so that its edge falls on the one of another device. */
  matchEdges: (ownChannel: number, own: number, otherChannel: number, other: number, second: boolean): Promise<void> =>
    call('matchEdges', ownChannel, own, otherChannel, other, second),
  /** Renames a device of the current capture. */
  setDeviceName: (device: number, name: string): Promise<void> => call('setDeviceName', device, name),
  setSamplerate: (rate: number): Promise<void> => call('setSamplerate', rate),
  status: (): Promise<Status> => call('status'),
  /** `render` and `samples` read one device, in its own samples. */
  render: (start: number, spp: number, width: number, device = 0): Promise<BigUint64Array> =>
    call('render', start, spp, width, device),
  samples: (start: number, count: number, device = 0): Promise<BigUint64Array> => call('samples', start, count, device),
  analogRender: (channel: number, start: number, spp: number, width: number): Promise<Float32Array> =>
    call('analogRender', channel, start, spp, width),
  analogSamples: (channel: number, start: number, count: number): Promise<Float32Array> =>
    call('analogSamples', channel, start, count),
  analogValueAt: (channel: number, sample: number): Promise<number | null> => call('analogValueAt', channel, sample),
  analogRange: (channel: number, start: number, end: number): Promise<{ min: number; max: number } | null> =>
    call('analogRange', channel, start, end),
  measure: (channel: number, sample: number): Promise<Measurement | null> => call('measure', channel, sample),
  findEdge: (channel: number, from: number, forward: boolean): Promise<number | null> =>
    call('findEdge', channel, from, forward),
  burstAt: (channel: number, sample: number, maxGap: number, tolerance: number): Promise<{ start: number; end: number } | null> =>
    call('burstAt', channel, sample, maxGap, tolerance),
  analogStats: (start: number, end: number): Promise<AnalogStats[]> => call('analogStats', start, end),
  channelStats: (start: number, end: number): Promise<ChannelStats[]> => call('channelStats', start, end),
  autoDetect: (): Promise<AutoDetectResult> => call('autoDetect'),
  autoDetectWithNames: (channelNames: string[]): Promise<AutoDetectResult> =>
    call('autoDetectWithNames', channelNames),
  detectUartBaud: (channel: number, invert: boolean): Promise<number | null> => call('detectUartBaud', channel, invert),
  findAnomalies: (channelNames: string[], glitchMaxSamples: number, limit: number): Promise<Anomaly[]> =>
    call('findAnomalies', channelNames, glitchMaxSamples, limit),
  diagnosticReport: (channelNames: string[]): Promise<string> => call('diagnosticReport', channelNames),
  addDecoder: (cfg: DecoderConfig): Promise<number> => call('addDecoder', cfg),
  updateDecoder: (id: number, cfg: DecoderConfig): Promise<void> => call('updateDecoder', id, cfg),
  removeDecoder: (id: number): Promise<void> => call('removeDecoder', id),
  decode: (id: number): Promise<void> => call('decode', id),
  decoderRows: (cfg: DecoderConfig): Promise<string[]> => call('decoderRows', cfg),
  decoderBusy: (id: number): Promise<boolean> => call('decoderBusy', id),
  decoderFrames: (
    id: number
  ): Promise<{ captureId: number; samplerate: number; totalSamples: number; busy: boolean; frames: ProtocolFrame[] }> =>
    call('decoderFrames', id),
  annotations: (id: number, row: number, start: number, end: number, minWidth: number, limit: number): Promise<Annotation[]> =>
    call('annotations', id, row, start, end, minWidth, limit),
  annotationPage: (id: number, row: number, offset: number, limit: number): Promise<{ total: number; items: Annotation[] }> =>
    call('annotationPage', id, row, offset, limit),
  annotationPageFiltered: (
    id: number,
    row: number,
    offset: number,
    limit: number,
    query: string,
    classFilter: string
  ): Promise<FilteredPage> => call('annotationPageFiltered', id, row, offset, limit, query, classFilter),
  annotationTerminal: (id: number, row: number, maxLines: number): Promise<TerminalLine[]> =>
    call('annotationTerminal', id, row, maxLines),
  annotationIndex: (id: number, row: number, sample: number): Promise<number> => call('annotationIndex', id, row, sample),
  segmentPage: (
    id: number,
    rule: SegmentRuleMode | null,
    offset: number,
    limit: number,
    query: string
  ): Promise<SegmentPage> => call('segmentPage', id, rule, offset, limit, query),
  segmentDetail: (id: number, rule: SegmentRuleMode | null, index: number): Promise<SegmentDetail | null> =>
    call('segmentDetail', id, rule, index),
  exportAnnotations: (decoderId: number | null, format: 'csv' | 'json', path: string): Promise<number> =>
    call('exportAnnotations', decoderId, format, path),
  pinReference: (markerA: number | null, channelNames: string[]): Promise<ReferenceSummary> =>
    call('pinReference', markerA, channelNames),
  loadReferenceFile: (path: string, selectedVars?: number[] | null): Promise<ReferenceSummary> =>
    selectedVars != null ? call('loadReferenceFile', path, selectedVars) : call('loadReferenceFile', path),
  clearReference: (): Promise<void> => call('clearReference'),
  referenceStatus: (): Promise<ReferenceSummary | null> => call('referenceStatus'),
  referenceRender: (
    startS: number,
    sppS: number,
    width: number,
    anchor: DiffAnchor,
    curMarkerA: number | null,
    curChannels: string[],
    device = 0
  ): Promise<BigUint64Array | null> => call('referenceRender', startS, sppS, width, anchor, curMarkerA, curChannels, device),
  computeDiff: (
    anchor: DiffAnchor,
    curMarkerA: number | null,
    tolNs: number,
    curChannels: string[],
    perBurstResync: boolean
  ): Promise<CaptureDiffReport> => call('computeDiff', anchor, curMarkerA, tolNs, curChannels, perBurstResync),
  suggestTimingContracts: (): Promise<TimingContractRule[]> => call('suggestTimingContracts'),
  evaluateTimingContracts: (
    rules: TimingContractRule[],
    startSample: number | null,
    endSample: number | null
  ): Promise<TimingContractResult[]> => call('evaluateTimingContracts', rules, startSample, endSample),
  suggestPipelines: (channelNames: string[]): Promise<PipelineSpec[]> => call('suggestPipelines', channelNames),
  tracePipeline: (spec: PipelineSpec): Promise<PipelineTraceReport> => call('tracePipeline', spec),
  load: (path: string): Promise<string[]> => call('load', path),
  loadSession: (path: string): Promise<LoadedCapture> => call('loadSession', path),
  loadSrWithRate: (path: string, samplerate?: number | null): Promise<LoadedCapture> =>
    call('loadSrWithRate', path, samplerate ?? null),
  inspectSim: (path: string): Promise<SimInspectResult> => call('inspectSim', path),
  loadSim: (path: string, selectedVars?: number[] | null): Promise<LoadedCapture> =>
    selectedVars != null ? call('loadSim', path, selectedVars) : call('loadSim', path),
  simMeta: (): Promise<SimulationMeta | null> => call('simMeta'),
  scalarStates: (channel: number, start: number, end: number, minWidth: number, limit: number): Promise<ScalarStateSpan[]> =>
    call('scalarStates', channel, start, end, minWidth, limit),
  busSpans: (
    busId: number,
    start: number,
    end: number,
    minWidth: number,
    format: BusFormat,
    limit: number
  ): Promise<BusSpan[]> => call('busSpans', busId, start, end, minWidth, format, limit),
  busValueAt: (busId: number, sample: number, format: BusFormat): Promise<BusSpan | null> =>
    call('busValueAt', busId, sample, format),
  save: (path: string, names: string[], session?: EdgewiseSession | null): Promise<void> =>
    call('save', path, names, session ?? null),
  /** Saves a capture from several devices as one file each and an index. */
  saveSet: (path: string, names: string[], session?: EdgewiseSession | null): Promise<void> =>
    call('saveSet', path, names, session ?? null),
  exportVcd: (path: string, names: string[]): Promise<void> => call('exportVcd', path, names)
}
