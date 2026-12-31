import { useEffect, useRef, useState } from 'react'
import { chosenDevices, setAnalogChannels, setDeviceOption, setDigitalChannels, setScopeChannel, type ChosenDevice } from '../actions'
import { COUPLINGS, PROBES, digitalLimit, fmtChannels, fmtRange } from '../analog'
import { joinChannel } from '../devices'
import { fmtRate } from '../format'
import { useStore } from '../store'
import type { AnalogSettings, Coupling, DeviceInfo, ScopeSpec } from '../types'

const fmtAnalogRate = (rate: number) => (rate === 0 ? 'Same as digital' : fmtRate(rate))

const COUPLING_LABEL: Record<Coupling, string> = { dc: 'DC', ac: 'AC', gnd: 'GND' }

function analogSummary({ channels, samplerate, scope }: AnalogSettings): string {
  if (channels.length === 0) return 'Off'
  if (scope && channels.length <= 2) return channels.map((c) => `A${c} ${fmtRange(scope[c])}`).join(' · ')
  const inputs = `A${fmtChannels(channels).replace(/, /g, ', A')}`
  return (inputs.length > 12 ? `${channels.length} inputs` : inputs) + (samplerate ? ` · ${fmtRate(samplerate)}` : '')
}

/** "4 D · 2 A", on an oscilloscope "4 D · A0 1 V", or on devices without a choice of digital channels the analog inputs. */
function summary({ digital, analog }: ChosenDevice): string {
  if (!digital) return analog ? analogSummary(analog) : ''
  const inputs = analog?.scope ? analogSummary(analog) : `${analog?.channels.length} A`
  const parts = [digital.length > 0 && `${digital.length} D`, analog?.channels.length && inputs]
  return parts.filter(Boolean).join(' · ') || 'None'
}

const offersChoice = (dev: DeviceInfo | undefined) => Boolean(dev?.analog || dev?.digitalLimits)

/** Range, coupling and probe of the inputs being recorded. */
function ScopeRows({ slot, spec, names, analog }: { slot: number; spec: ScopeSpec; names: string[]; analog: AnalogSettings }) {
  return (
    <>
      {analog.channels.map((i) => {
        const c = analog.scope![i]
        return (
          <div key={i} className="scope-row" title={names[i]}>
            <span>A{i}</span>
            <select aria-label={`A${i} volts per division`} value={c.rangeMv} onChange={(e) => setScopeChannel(slot, i, { rangeMv: Number(e.target.value) })}>
              {spec.rangesMv.map((r) => (
                <option key={r} value={r}>
                  {fmtRange(c, r)}/div
                </option>
              ))}
            </select>
            <select aria-label={`A${i} coupling`} value={c.coupling} onChange={(e) => setScopeChannel(slot, i, { coupling: e.target.value as Coupling })}>
              {COUPLINGS.map((k) => (
                <option key={k} value={k}>
                  {COUPLING_LABEL[k]}
                </option>
              ))}
            </select>
            <select aria-label={`A${i} probe`} value={c.probe} onChange={(e) => setScopeChannel(slot, i, { probe: Number(e.target.value) })}>
              {PROBES.map((p) => (
                <option key={p} value={p}>
                  ×{p}
                </option>
              ))}
            </select>
          </div>
        )
      })}
    </>
  )
}

/** Which inputs to record, as digital and as analog, and how fast the analog ones. */
function ChannelsForm({ slot, chosen: { device, digital, analog, samplerate, rate, problem } }: { slot: number; chosen: ChosenDevice }) {
  const channels = useStore((s) => s.channels)
  if (!device) return null
  const spec = device.analog
  const limit = digitalLimit(device, samplerate, analog)
  const toggle = (list: number[], i: number) => (list.includes(i) ? list.filter((c) => c !== i) : [...list, i].sort((a, b) => a - b))
  const effect =
    problem ?? (digital?.length === 0 ? `Analog only, at ${fmtRate(rate)}` : `Digital: ${digital?.length} on, up to ${limit} at ${fmtRate(samplerate)}`)
  return (
    <div className="channels-form">
      {digital && limit !== null && (
        <>
          <div className="popover-title">Record as digital</div>
          <div className="chan-grid">
            {Array.from({ length: device.channels }, (_, i) => {
              const name = channels.find((c) => c.index === joinChannel(slot, i))?.name ?? `D${i}`
              return (
                <label key={i} title={name === `D${i}` ? name : `D${i} · ${name}`}>
                  <input
                    type="checkbox"
                    aria-label={`Digital D${i}`}
                    checked={digital.includes(i)}
                    disabled={!digital.includes(i) && digital.length >= limit}
                    onChange={() => setDigitalChannels(slot, toggle(digital, i))}
                  />
                  <span>{name}</span>
                </label>
              )
            })}
          </div>
          <div className="chan-actions">
            <button type="button" className="link" onClick={() => setDigitalChannels(slot, Array.from({ length: device.channels }, (_, i) => i))}>
              All
            </button>
            <button type="button" className="link" onClick={() => setDigitalChannels(slot, [])}>
              None
            </button>
            {limit > 0 && digital.length > limit && (
              <button type="button" className="link" onClick={() => setDigitalChannels(slot, digital.slice(0, limit))}>
                Keep lowest {limit}
              </button>
            )}
          </div>
        </>
      )}
      {spec && analog && (
        <>
          <div className="popover-title">Record as analog</div>
          <div className={`chan-grid ${spec.channels.length <= 4 ? 'wide' : ''}`}>
            {spec.channels.map((name, i) => (
              <label key={name}>
                <input
                  type="checkbox"
                  aria-label={`Analog A${i}`}
                  checked={analog.channels.includes(i)}
                  onChange={() => setAnalogChannels(slot, toggle(analog.channels, i))}
                />
                <span>{name}</span>
              </label>
            ))}
          </div>
          {spec.scope && analog.scope && <ScopeRows slot={slot} spec={spec.scope} names={spec.channels} analog={analog} />}
          {spec.samplerates.length > 1 && <label className="analog-rate">
            Analog rate
            <select
              aria-label="Analog sample rate"
              value={analog.samplerate}
              disabled={analog.channels.length === 0}
              onChange={(e) => setDeviceOption(slot, { analog: { ...analog, samplerate: Number(e.target.value) } })}
            >
              {spec.samplerates.map((r) => (
                <option key={r} value={r}>
                  {fmtAnalogRate(r)}
                </option>
              ))}
            </select>
          </label>}
        </>
      )}
      {(digital || problem) && <div className={`chan-effect ${problem ? 'invalid' : ''}`}>{effect}.</div>}
    </div>
  )
}

/** The channels of a single chosen device, in the top bar. */
export function ChannelsChip({ busy }: { busy: boolean }) {
  useStore((s) => s.analog)
  useStore((s) => s.digitalOff)
  useStore((s) => s.samplerate)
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
  if (several || !c || !offersChoice(c.device)) return null
  return (
    <div className="field channels" ref={ref}>
      <span className="field-label">{c.digital ? 'Channels' : c.analog?.scope ? 'Volts / div' : 'Analog'}</span>
      <button
        className={`chip ${c.problem ? 'invalid' : ''}`}
        data-testid="channels-chip"
        onClick={() => setOpen(!open)}
        disabled={busy}
        title={c.problem ?? 'Inputs to record'}
      >
        {summary(c)}
      </button>
      {open && (
        <div className="popover">
          <ChannelsForm slot={0} chosen={c} />
        </div>
      )}
    </div>
  )
}

/** The channels of one of several devices, in the device picker. */
export function ChannelsRow({ slot, chosen }: { slot: number; chosen: ChosenDevice }) {
  const [open, setOpen] = useState(false)
  if (!offersChoice(chosen.device)) return null
  return (
    <div className="device-channels">
      <button
        type="button"
        className={`chip ${chosen.problem ? 'invalid' : ''}`}
        aria-label={`${chosen.name} channels`}
        aria-expanded={open}
        title={chosen.problem ?? undefined}
        onClick={() => setOpen(!open)}
      >
        {chosen.digital ? 'Channels' : 'Analog'}: {summary(chosen)}
      </button>
      {open && <ChannelsForm slot={slot} chosen={chosen} />}
    </div>
  )
}
