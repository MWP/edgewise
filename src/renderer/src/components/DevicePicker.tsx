import { ChevronDown } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { chosenDevices, renameDevice, selectDevice, setDeviceOption, toggleDevice } from '../actions'
import { MAX_DEVICES } from '../devices'
import { fmtRate, fmtTime } from '../format'
import { set, useStore } from '../store'
import { AnalogRow } from './AnalogChoice'
import { ThresholdOptions } from './ThresholdOptions'

export const CONNECT_SERIAL_OPTION_VALUE = '__edgewise_connect_serial__'

/** Chooses the devices to record from: click a name for just that one, tick several to record together. */
export function DevicePicker({ busy }: { busy: boolean }) {
  const devices = useStore((s) => s.devices)
  const deviceId = useStore((s) => s.deviceId)
  const deviceConnected = useStore((s) => s.deviceConnected)
  const duration = useStore((s) => s.duration)
  const hasSerial = useStore((s) => s.pairedSerialDevices.length > 0 || s.devices.some((d) => d.driver === 'sump'))
  const moreDevices = useStore((s) => s.moreDevices)
  useStore((s) => s.deviceName)
  useStore((s) => s.samplerate)
  useStore((s) => s.voltageThreshold)
  const [open, setOpen] = useState(false)
  const ref = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    const outside = (e: MouseEvent) => !ref.current?.contains(e.target as Node) && setOpen(false)
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== 'Escape') return
      e.stopPropagation()
      setOpen(false)
    }
    window.addEventListener('mousedown', outside)
    window.addEventListener('keydown', onKey, true)
    return () => {
      window.removeEventListener('mousedown', outside)
      window.removeEventListener('keydown', onKey, true)
    }
  }, [open])
  useEffect(() => {
    if (busy) setOpen(false)
  }, [busy])

  const chosen = chosenDevices()
  const several = chosen.length > 1
  const first = devices.find((d) => d.id === deviceId)
  const gone = moreDevices.filter((m) => !devices.some((d) => d.id === m.id))
  const list = [
    ...devices.map((d) => ({
      id: d.id,
      name: d.name + (d.driver === 'sigrok' ? ' via sigrok-cli' : ''),
      connected: d.id !== deviceId || deviceConnected
    })),
    ...gone.map((m) => ({ id: m.id, name: m.label, connected: false }))
  ]
  const label = several
    ? chosen.map((c) => c.name).join(' + ')
    : first
      ? list.find((d) => d.id === first.id)!.name + (deviceConnected ? '' : ' (disconnected)')
      : 'No device'

  return (
    <div className="device-picker" ref={ref}>
      <button
        type="button"
        className="device-btn"
        value={deviceId ?? ''}
        aria-haspopup="dialog"
        aria-expanded={open}
        disabled={busy}
        title={label}
        onClick={() => setOpen(!open)}
      >
        <span>{label}</span>
        <ChevronDown size={12} />
      </button>
      <div className="popover device-popover" role="dialog" aria-label="Devices" hidden={!open}>
        <div className="device-list">
          {list.map((d) => {
            const slot = chosen.findIndex((c) => c.id === d.id)
            const c = chosen[slot]
            const dev = c?.device
            return (
              <div key={d.id} className={`device-item ${c ? 'on' : ''}`}>
                <div className="device-row">
                  <input
                    type="checkbox"
                    checked={Boolean(c)}
                    disabled={c ? !several : chosen.length >= MAX_DEVICES || !d.connected}
                    aria-label={`Record from ${d.name}`}
                    title={!c && chosen.length >= MAX_DEVICES ? `At most ${MAX_DEVICES} devices` : 'Tick several to record them together'}
                    onChange={() => toggleDevice(d.id)}
                  />
                  <button
                    type="button"
                    value={d.id}
                    title="Use only this device"
                    onClick={() => {
                      selectDevice(d.id)
                      setOpen(false)
                    }}
                  >
                    {d.name}
                    {d.connected ? '' : ' (disconnected)'}
                  </button>
                </div>
                {several && c && (
                  <div className="device-settings">
                    <NameInput key={c.name} name={c.name} onCommit={(name) => renameDevice(slot, name)} />
                    <select
                      aria-label={`${c.name} rate`}
                      value={c.samplerate}
                      onChange={(e) => setDeviceOption(slot, { samplerate: Number(e.target.value) })}
                    >
                      {(dev?.samplerates ?? [c.samplerate]).map((r) => (
                        <option key={r} value={r}>
                          {fmtRate(r)}
                        </option>
                      ))}
                    </select>
                    {dev?.voltageThreshold && (
                      <select
                        aria-label={`${c.name} logic level`}
                        value={c.voltageThreshold.toFixed(1)}
                        onChange={(e) => setDeviceOption(slot, { voltageThreshold: Number(e.target.value) })}
                      >
                        <ThresholdOptions spec={dev.voltageThreshold} />
                      </select>
                    )}
                    {dev?.analog && c.analog && <AnalogRow slot={slot} name={c.name} spec={dev.analog} value={c.analog} />}
                    {dev?.maxSamples && (duration === 0 || duration * c.samplerate > dev.maxSamples) && (
                      <div className="device-short">
                        Stops after {fmtTime(dev.maxSamples / c.samplerate)}, when its memory is full. The others carry on.
                      </div>
                    )}
                  </div>
                )}
              </div>
            )
          })}
        </div>
        <button
          type="button"
          className="link"
          value={CONNECT_SERIAL_OPTION_VALUE}
          onClick={() => {
            setOpen(false)
            set({ serialConnectOpen: true })
          }}
        >
          {hasSerial ? 'Manage / connect serial devices…' : 'Connect serial / SUMP device…'}
        </button>
      </div>
    </div>
  )
}

function NameInput({ name, onCommit }: { name: string; onCommit: (name: string) => void }) {
  return (
    <input
      type="text"
      aria-label={`Short name of ${name}`}
      title="Short name shown with its channels"
      maxLength={16}
      defaultValue={name}
      onBlur={(e) => e.target.value.trim() !== name && onCommit(e.target.value)}
      onKeyDown={(e) => {
        e.stopPropagation()
        if (e.key === 'Enter') e.currentTarget.blur()
      }}
    />
  )
}
