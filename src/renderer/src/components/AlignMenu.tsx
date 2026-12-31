import { MoveHorizontal } from 'lucide-react'
import { useEffect, useRef, useState } from 'react'
import { isBusy, pickEdges, resetAlignment, setDeviceOffset } from '../actions'
import { formatOffset, parseOffset } from '../devices'
import { set, useStore } from '../store'

/** Lines up the devices of a capture: match edges, type an offset, or drag with Ctrl in the waveform. */
export function AlignMenu({ mod }: { mod: string }) {
  const status = useStore((s) => s.status)
  const picking = useStore((s) => s.edgePick)
  const [open, setOpen] = useState(false)
  const ref = useRef<HTMLDivElement>(null)

  useEffect(() => {
    if (!open) return
    const outside = (e: MouseEvent) => !ref.current?.contains(e.target as Node) && setOpen(false)
    window.addEventListener('mousedown', outside)
    return () => window.removeEventListener('mousedown', outside)
  }, [open])

  const devices = status.devices ?? []
  const clock = devices.find((d) => d.clock)
  if (devices.length < 2 || !clock) return null
  const rough = devices.some((d) => !d.aligned && d.samples > 0)
  const pick = (device: number, second: boolean) => {
    setOpen(false)
    pickEdges(device, second)
  }

  return (
    <div className="field align" ref={ref}>
      <span className="field-label">Align</span>
      <button
        className={`chip ${rough || picking ? 'on-accent' : ''}`}
        disabled={isBusy(status) || status.samples === 0}
        title="Line up the devices"
        onClick={() => {
          set({ edgePick: null })
          setOpen(!open)
        }}
      >
        <MoveHorizontal size={12} />
        {rough ? 'By time' : 'Matched'}
      </button>
      {open && (
        <div className="popover align-popover">
          <div className="popover-title">Line up with {clock.name}</div>
          {rough && <div className="hint">Placed by when the samples arrived, which can be off by milliseconds.</div>}
          {devices.map(
            (d, i) =>
              !d.clock && (
                <div key={i} className="align-device" data-align-device={i}>
                  <div className="align-head">
                    <b>{d.name}</b>
                    <span className="mono muted">
                      {d.ppm !== 0 ? `clock ${d.ppm > 0 ? '+' : ''}${d.ppm.toFixed(1)} ppm` : ''}
                    </span>
                  </div>
                  <div className="align-offset">
                    <button
                      type="button"
                      className="pill"
                      aria-label={`Move ${d.name} one sample earlier`}
                      title="One sample earlier"
                      onClick={() => void setDeviceOffset(i, d.offset - d.step)}
                    >
                      −
                    </button>
                    <OffsetInput
                      key={d.offset}
                      name={d.name}
                      seconds={d.offset / status.samplerate}
                      onCommit={(s) => void setDeviceOffset(i, s * status.samplerate)}
                    />
                    <button
                      type="button"
                      className="pill"
                      aria-label={`Move ${d.name} one sample later`}
                      title="One sample later"
                      onClick={() => void setDeviceOffset(i, d.offset + d.step)}
                    >
                      +
                    </button>
                  </div>
                  <div className="align-actions">
                    <button type="button" className="pill accent" onClick={() => pick(i, false)}>
                      Match edges
                    </button>
                    <button
                      type="button"
                      className="pill"
                      disabled={d.matched === 0}
                      title={
                        d.matched === 0
                          ? 'Match a first edge before this'
                          : 'Match another edge, far from the first one, to correct the drift between the clocks'
                      }
                      onClick={() => pick(i, true)}
                    >
                      Add second point
                    </button>
                    <button type="button" className="link" disabled={!d.aligned && d.ppm === 0} onClick={() => void resetAlignment(i)}>
                      Reset
                    </button>
                  </div>
                </div>
              )
          )}
          <div className="hint">Or hold {mod} and drag one of its channels sideways.</div>
        </div>
      )}
    </div>
  )
}

function OffsetInput({ name, seconds, onCommit }: { name: string; seconds: number; onCommit: (seconds: number) => void }) {
  const shown = formatOffset(seconds)
  const [bad, setBad] = useState(false)
  return (
    <input
      type="text"
      className={`mono ${bad ? 'bad' : ''}`}
      aria-label={`Offset of ${name}`}
      aria-invalid={bad}
      title="When its first sample came, for example 1.25 ms or -300 µs"
      defaultValue={shown}
      onBlur={(e) => {
        if (e.target.value === shown) return setBad(false)
        const next = parseOffset(e.target.value)
        setBad(next === null)
        if (next !== null) onCommit(next)
      }}
      onKeyDown={(e) => {
        e.stopPropagation()
        if (e.key === 'Enter') e.currentTarget.blur()
      }}
    />
  )
}
