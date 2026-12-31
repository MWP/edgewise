// Analog at its own rate: node scripts/ui.mjs scripts/checks/analog-rates.mjs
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
  const chip = page.getByTestId('analog-chip')
  const capture = async () => {
    await page.locator('.capture-btn').click()
    for (let i = 0; i < 100; i++) {
      await page.waitForTimeout(100)
      const s = await call('status')
      if (s.state === 'done' && !s.decoding) return s
    }
    throw new Error('the capture did not finish')
  }
  // The demo's sine, 500 Hz around 1.65 V, read back at a few moments.
  const onTheSine = async (s, channel, late = 0) => {
    const { step } = s.analogChannels.find((a) => a.index === channel)
    const steepest = 1.5 * 2 * Math.PI * 500
    for (const t of [0.0031, 0.0102, 0.0457]) {
      const v = await call('analogValueAt', channel, Math.round(t * s.samplerate))
      const want = 1.65 + 1.5 * Math.sin(2 * Math.PI * 500 * (t + late))
      const slack = 0.02 + steepest * ((step + 5) / s.samplerate)
      if (Math.abs(v - want) > slack) throw new Error(`channel ${channel} at ${t} s: ${v} V, expected ${want}`)
    }
  }

  await device.selectOption('demo')
  expect((await chip.innerText()) === 'A0, 1', 'both inputs at the digital rate by default')
  const plain = await capture()
  expect(plain.analogChannels.every((a) => a.step === 1), 'the default capture has one rate')

  await chip.click()
  await page.locator('.analog-grid input').first().uncheck()
  for (const [rate, step] of [['100000', 200], ['12500000', 1.6], ['50000000', 0.4]]) {
    if (!(await page.locator('.field.analog .popover').count())) await chip.click()
    await page.getByLabel('Analog sample rate').selectOption(rate)
    if (rate === '100000') await shot('analog-rates-menu')
    await page.keyboard.press('Escape')
    await page.mouse.click(5, 5)
    const s = await capture()
    expect(s.analogChannels.length === 1 && s.analogChannels[0].step === step, `A1 alone at ${rate} S/s`)
    await onTheSine(s, 0)
    const [stats] = await call('analogStats', 0, s.samples)
    expect(Math.abs(stats.freqHz - 500) < 1, `and measured right (${stats.freqHz.toFixed(2)} Hz)`)
  }
  expect((await page.locator('.analog-tag').innerText()) === 'A1', 'the label names the input')

  // Two devices, each with its own analog settings.
  await device.tick('demo-2')
  expect((await chip.count()) === 0, 'two devices: the choice moves to the picker')
  await page.getByLabel('Demo 2 analog inputs').click()
  await page.locator('.device-analog', { has: page.getByLabel('Demo 2 analog inputs') }).getByLabel('Analog sample rate').selectOption('1000000')
  await shot('analog-rates-picker')
  await device.close()
  const s = await capture()
  expect(s.analogChannels.map((a) => a.step).join() === '0.4,5,5', 'each device keeps its analog rate')
  await onTheSine(s, 0)
  await shot('analog-rates-capture')

  // Zoomed in until the slow track shows its samples but the digital ones don't.
  const plot = await page.locator('.plot').boundingBox()
  await page.mouse.move(plot.x + plot.width / 2, plot.y + 60)
  for (let i = 0; i < 9; i++) await page.mouse.wheel(0, -240)
  await page.waitForTimeout(500)
  await shot('analog-rates-zoomed')
}
