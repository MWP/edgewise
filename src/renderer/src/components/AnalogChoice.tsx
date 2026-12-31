import { useEffect, useRef, useState } from 'react'
import { chosenDevices, setDeviceOption } from '../actions'
import { fmtChannels } from '../analog'
import { fmtRate } from '../format'
import { useStore } from '../store'
import type { AnalogSettings, AnalogSpec } from '../types'

const fmtAnalogRate = (rate: number) => (rate === 0 ? 'Same as digital' : fmtRate(rate))

function summary({ channels, samplerate }: AnalogSettings): string {
  if (channels.length === 0) return 'Off'
  const inputs = `A${fmtChannels(channels)}`
  return (inputs.length > 12 ? `${channels.length} inputs` : inputs) + (samplerate ? ` · ${fmtRate(samplerate)}` : '')
}

/** Which inputs to record as analog, and how fast. */
function AnalogForm({ spec, value, onChange }: { spec: AnalogSpec; value: AnalogSettings; onChange: (v: AnalogSettings) => void }) {
  const toggle = (i: number) => {
    const channels = value.channels.includes(i) ? value.channels.filter((c) => c !== i) : [...value.channels, i].sort((a, b) => a - b)
    onChange({ ...value, channels })
  }
  return (
    <>
      <div className="popover-title">Record as analog</div>
      <div className={`analog-grid ${spec.channels.length <= 4 ? 'wide' : ''}`}>
        {spec.channels.map((name, i) => (
          <label key={name}>
            <input type="checkbox" checked={value.channels.includes(i)} onChange={() => toggle(i)} />
            {name}
          </label>
        ))}
      </div>
      <label className="analog-rate">
        Analog rate
        <select
          aria-label="Analog sample rate"
          value={value.samplerate}
          disabled={value.channels.length === 0}
          onChange={(e) => onChange({ ...value, samplerate: Number(e.target.value) })}
        >
          {spec.samplerates.map((r) => (
            <option key={r} value={r}>
              {fmtAnalogRate(r)}
            </option>
          ))}
        </select>
      </label>
    </>
  )
}

/** The analog inputs of a single chosen device, in the top bar. */
export function AnalogChip({ busy }: { busy: boolean }) {
  useStore((s) => s.analog)
  useStore((s) => s.devices)
  useStore((s) => s.deviceId)
  useStore((s) => s.deviceConnected)
  const several = useStore((s) => s.moreDevices.length > 0)
  const [open, setOpen] = useState(false)
  const ref = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    const close = (e: MouseEvent) => !ref.current?.contains(e.target as Node) && setOpen(false)
    window.addEventListener('mousedown', close)
    return () => window.removeEventListener('mousedown', close)
  }, [open])
  useEffect(() => {
    if (busy) setOpen(false)
  }, [busy])

  const c = chosenDevices()[0]
  if (several || !c?.device?.analog || !c.analog) return null
  return (
    <div className="field analog" ref={ref}>
      <span className="field-label">Analog</span>
      <button className="chip" data-testid="analog-chip" onClick={() => setOpen(!open)} disabled={busy} title="Inputs recorded as analog">
        {summary(c.analog)}
      </button>
      {open && (
        <div className="popover sm">
          <AnalogForm spec={c.device.analog} value={c.analog} onChange={(analog) => setDeviceOption(0, { analog })} />
        </div>
      )}
    </div>
  )
}

/** The analog inputs of one of several devices, in the device picker. */
export function AnalogRow({ slot, name, spec, value }: { slot: number; name: string; spec: AnalogSpec; value: AnalogSettings }) {
  const [open, setOpen] = useState(false)
  return (
    <div className="device-analog">
      <button type="button" className="chip" aria-label={`${name} analog inputs`} aria-expanded={open} onClick={() => setOpen(!open)}>
        Analog: {summary(value)}
      </button>
      {open && <AnalogForm spec={spec} value={value} onChange={(analog) => setDeviceOption(slot, { analog })} />}
    </div>
  )
}
