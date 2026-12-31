// Oscilloscopes: input stage, short captures, Repeat, and next to another device: node scripts/ui.mjs scripts/checks/oscilloscope.mjs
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
  const start = page.locator('.capture-btn')
  const repeat = page.getByLabel('Repeat captures')
  const until = async (what, f) => {
    for (let i = 0; i < 100; i++) {
      const s = await call('status')
      if (f(s)) return s
      await page.waitForTimeout(60)
    }
    throw new Error(`never: ${what}`)
  }
  const done = () => until('done', (s) => s.state === 'done' && !s.decoding)
  const span = async (channel) => {
    const { min, max } = await call('analogRange', channel, 0, 1e9)
    return max - min
  }
  const volts = page.getByTestId('channels-chip')
  const triggerChip = page.locator('.field.trigger > .chip')
  const trigger = async (value, level) => {
    await triggerChip.click()
    await page.getByLabel('analog trigger').selectOption(value)
    await page.getByLabel('trigger level in volts').fill(level)
    await page.mouse.click(5, 5)
  }

  await device.selectOption('demo-scope')
  const field = (label) => page.locator('label.field', { hasText: label }).locator('select')
  await field('Duration').selectOption('0.01')
  await start.click()
  let s = await done()
  expect(s.samples === 200_000 && s.frames === 0, 'one capture fills the chosen time')
  expect(Math.abs((await span(1)) - 3) < 0.1, 'the sine spans 3 V')

  const levels = field('Threshold')
  expect((await levels.locator('option').evaluateAll((all) => all.map((o) => o.value))).join() === '0.6,1.5,2.5', 'only the thresholds the device has')
  await levels.selectOption('2.5')

  await volts.click()
  await page.getByLabel('A1 volts per division').selectOption('200')
  await page.getByLabel('A1 coupling').selectOption('ac')
  await shot('oscilloscope-inputs')
  await page.mouse.click(5, 5)
  expect((await volts.innerText()).includes('A1 200 mV'), 'the top bar shows the ranges')
  await trigger('1r', '0.5')
  await start.click()
  s = await done()
  await page.getByText(/^A1 goes beyond its range/).waitFor()
  expect(Math.abs((await span(1)) - 2.04) < 0.1, 'a range that is too small cuts the signal off')
  expect(Math.abs((await call('analogValueAt', 1, s.trigger)) - 0.5) < 0.02, 'the capture has its trigger at the level')

  await repeat.click()
  await start.click()
  await until('three captures', (s) => s.frames >= 3)
  expect(await repeat.isDisabled(), 'Repeat stays as it is during the run')
  await page.getByText(/^capture \d+$/).waitFor()
  await volts.click()
  await page.getByLabel('A1 probe').selectOption('10')
  await page.mouse.click(5, 5)
  const now = (await call('status')).frames
  await until('more captures', (s) => s.frames > now + 8)
  expect(Math.abs((await span(1)) - 3) < 0.1, 'a new setting applies while it runs')
  // The strip above the ruler shows the run too: bars make it more than one flat colour.
  const colours = await page.locator('canvas').first().evaluate((cv) => {
    const { data } = cv.getContext('2d').getImageData(0, cv.height >> 1, cv.width, 1)
    return new Set(Array.from({ length: cv.width }, (_, i) => data.slice(i * 4, i * 4 + 3).join())).size
  })
  expect(colours > 8, 'the overview follows the run')
  await shot('oscilloscope-repeat')
  await trigger('1r', '4')
  await until('waiting', (s) => s.state === 'waiting')
  expect((await call('status')).samples === 200_000, 'without a trigger the last capture stays')
  await start.click()
  await done()
  await repeat.click()

  await field('Sample rate').selectOption('200000000')
  expect((await start.isDisabled()) && /At most 1 analog/.test(await start.getAttribute('title')), 'Start says why both inputs do not fit')
  await field('Sample rate').selectOption('20000000')

  await trigger('1r', '0.5')
  await device.tick('demo')
  expect((await page.getByLabel(/^Demo scope.* logic level$/).inputValue()) === '2.5', 'the threshold is set per device')
  await device.close()
  expect((await repeat.count()) === 0, 'several devices do not repeat')
  await field('Duration').selectOption('0.1')
  await start.click()
  s = await done()
  const [a, b] = s.devices
  expect(a.samples === 500_000 && b.samples === 2_000_000, 'next to another device it fills its memory, the other one the whole time')
  expect(Math.abs((await call('analogValueAt', 1, s.trigger)) - 0.5) < 0.05, 'its trigger starts both')
  expect(a.start > 0 && a.start < b.samples, 'and lies within the other recording')
  await page.waitForTimeout(300)
  await shot('oscilloscope-two')
}
