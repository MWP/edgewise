import type { VoltageThresholdSpec } from '../types'

const PRESET_LABELS: Record<string, string> = {
  '0.6': '0.6 V (1.2V)',
  '0.9': '0.9 V (1.8V)',
  '1.2': '1.2 V (2.5V)',
  '1.5': '1.5 V (3.3V)',
  '2.5': '2.5 V (5V)'
}

function thresholdOptions({ min, max, step, choices }: VoltageThresholdSpec): string[] {
  if (choices?.length) return choices.map((v) => v.toFixed(1))
  const s = step > 0 ? step : 0.1
  const count = Math.round((max - min) / s)
  return Array.from({ length: count + 1 }, (_, i) => (Math.round((min + i * s) * 10) / 10).toFixed(1))
}

/** The `<option>`s of a logic threshold. */
export function ThresholdOptions({ spec }: { spec: VoltageThresholdSpec }) {
  return thresholdOptions(spec).map((key) => (
    <option key={key} value={key}>
      {PRESET_LABELS[key] ?? `${key} V`}
    </option>
  ))
}
