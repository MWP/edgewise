import { Check } from 'lucide-react'
import { useEffect, useLayoutEffect, useRef, useState } from 'react'
import { createPortal } from 'react-dom'
import { matchRowHeights, setAnalogRange, setAutoLayout } from '../actions'
import { heightKey, type Row } from '../layout'
import { useStore } from '../store'

/** Right-click menu of the channel list. `row` is null when opened beside the rows. */
export function ChannelMenu({
  x,
  y,
  row,
  visibleRange,
  onClose
}: {
  x: number
  y: number
  row: Row | null
  /** The scale that fits what is visible of an analog channel. */
  visibleRange: (row: Extract<Row, { kind: 'analog' }>) => [number, number]
  onClose: () => void
}) {
  const autoLayout = useStore((s) => s.autoLayout)
  const analogRanges = useStore((s) => s.analogRanges)
  const ref = useRef<HTMLDivElement>(null)
  const [pos, setPos] = useState({ left: x, top: y })

  useLayoutEffect(() => {
    const el = ref.current!
    setPos({
      left: Math.max(4, Math.min(x, window.innerWidth - el.offsetWidth - 4)),
      top: Math.max(4, Math.min(y, window.innerHeight - el.offsetHeight - 4))
    })
    el.querySelector('button')?.focus()
  }, [x, y])

  useEffect(() => {
    const outside = (e: Event) => {
      if (!ref.current?.contains(e.target as Node)) onClose()
    }
    window.addEventListener('mousedown', outside)
    window.addEventListener('wheel', outside, { passive: true })
    window.addEventListener('resize', onClose)
    window.addEventListener('blur', onClose)
    return () => {
      window.removeEventListener('mousedown', outside)
      window.removeEventListener('wheel', outside)
      window.removeEventListener('resize', onClose)
      window.removeEventListener('blur', onClose)
    }
  }, [onClose])

  const onKeyDown = (e: React.KeyboardEvent) => {
    // The app's own shortcuts stay out of it while the menu is open.
    e.stopPropagation()
    if (e.key === 'Escape' || e.key === 'Tab') {
      e.preventDefault()
      onClose()
      return
    }
    const items = [...ref.current!.querySelectorAll('button')]
    const at = items.indexOf(document.activeElement as HTMLButtonElement)
    const to = { ArrowDown: at + 1, ArrowUp: at - 1, Home: 0, End: -1 }[e.key]
    if (to === undefined) return
    e.preventDefault()
    items.at(to % items.length)?.focus()
  }

  const item = (label: string, action: () => void) => (
    <button
      role="menuitem"
      onClick={() => {
        action()
        onClose()
      }}
    >
      <span className="menu-check" />
      {label}
    </button>
  )
  const key = row && heightKey(row)

  return createPortal(
    <div
      ref={ref}
      className="popover context-menu"
      role="menu"
      aria-label="Channel layout"
      style={pos}
      onKeyDown={onKeyDown}
      onContextMenu={(e) => e.preventDefault()}
    >
      <button
        role="menuitemcheckbox"
        aria-checked={autoLayout}
        title="Zoom all channels equally to fill the window height"
        onClick={() => {
          setAutoLayout(!autoLayout)
          onClose()
        }}
      >
        <span className="menu-check">{autoLayout && <Check size={13} />}</span>
        Auto-layout
      </button>
      {key && (
        <>
          <hr />
          {item('Zoom channels to match', () => matchRowHeights(key, false))}
          {item('Zoom similar channels to match', () => matchRowHeights(key, true))}
        </>
      )}
      {row?.kind === 'analog' && (
        <>
          <hr />
          {item('Match voltage range', () => setAnalogRange(row.analog.unit, visibleRange(row)))}
          {analogRanges[row.analog.unit] && item('Automatic voltage range', () => setAnalogRange(row.analog.unit, null))}
        </>
      )}
    </div>,
    document.body
  )
}
