// Triggers on either of two devices that record together: node scripts/ui.mjs scripts/checks/multi-trigger.mjs
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

export default async ({ page, shot }) => {
  await waitForAppReady(page)
  const call = (method, ...args) => page.evaluate(([m, a]) => window.edgewise.call(m, ...a), [method, args])
  const device = devicePicker(page)
  await device.selectOption('demo')
  await page.locator('.field', { hasText: 'Duration' }).locator('select').selectOption('0.1')
  await device.tick('demo-2')
  await device.close()
  const chip = page.locator('.field.trigger .chip')
  const setTrigger = async (row, value) => {
    await chip.click()
    await page.locator('.trig-row').nth(row).locator('select').selectOption(value)
    await shot(`multi-trigger-${row}`)
    await chip.click()
  }
  const capture = async () => {
    await page.locator('.capture-btn').click()
    for (let i = 0; i < 80; i++) {
      await page.waitForTimeout(100)
      const s = await call('status')
      if (s.state === 'done' && s.samples > 0) return s
    }
    throw new Error('the capture did not finish')
  }
  // D5 of the first device, then of the second one.
  for (const [row, ch, slot] of [[5, 5, 0], [13, 69, 1]]) {
    await setTrigger(row, 'rising')
    const s = await capture()
    const [before, after] = [await call('findEdge', ch, s.trigger + 1, false), s.trigger]
    expect(before === after, `device ${slot + 1}: the trigger is on its edge`)
    const ends = s.devices.map((d) => [d.start, d.start + d.samples * d.step])
    expect(ends.every(([a, b]) => a <= s.trigger + 1 && b > s.trigger), `device ${slot + 1}: both devices cover the trigger`)
    expect(s.devices.every((d) => Math.abs(d.samples / d.samplerate - 0.1) < 1e-6), `device ${slot + 1}: both recorded the whole duration`)
    if (slot === 0) await setTrigger(row, '')
  }
  await setTrigger(5, 'high')
  await setTrigger(6, 'high')
  const text = (await chip.innerText()).trim()
  expect(/^Demo · D5 \S & Demo · D6 \S or Demo 2 · D5 \S$/.test(text), `the summary tells which conditions belong together (${text})`)
}
