// Records both demo devices together: node scripts/ui.mjs scripts/checks/multi-view.mjs
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

export default async ({ page, app, shot }) => {
  await waitForAppReady(page)
  await app.evaluate(({ Menu }) => {
    const capture = Menu.getApplicationMenu().items.find((i) => i.label === 'Capture')
    capture.submenu.items.find((i) => i.label === 'Reset Capture Settings').click()
  })
  const call = (method, ...args) => page.evaluate(([m, a]) => window.edgewise.call(m, ...a), [method, args])
  const device = devicePicker(page)
  const rate = page.locator('.field', { hasText: 'Sample rate' }).locator('select')
  await device.selectOption('demo')
  expect((await rate.count()) === 1, 'one device: the rate is in the top bar')

  await device.tick('demo-2')
  await page.getByLabel('Demo 2 rate').selectOption('4000000')
  await page.getByLabel('Demo rate').selectOption('20000000')
  expect((await rate.count()) === 0, 'two devices: rates are in the picker')
  await page.getByLabel('Short name of Demo 2').fill('Slow')
  await page.getByLabel('Short name of Demo 2').press('Enter')
  await shot('multi-view-picker')
  await device.close()
  expect((await device.btn.innerText()).trim() === 'Demo + Slow', 'the picker shows both names')
  expect((await page.locator('.ch-label').count()) === 16, 'channels of both devices are listed')

  const capture = async () => {
    await page.locator('.capture-btn').click()
    for (let i = 0; i < 100; i++) {
      await page.waitForTimeout(100)
      const s = await call('status')
      if (s.state === 'done' && !s.decoding) return s
    }
    throw new Error('the capture did not finish')
  }
  const s = await capture()
  expect(s.devices.map((d) => d.samplerate).join() === '20000000,4000000', 'each device kept its rate')
  expect(s.devices.every((d) => d.samples / d.samplerate > 0.09), 'both recorded the whole time')
  await page.waitForTimeout(400)
  expect((await page.locator('.device-tag').allInnerTexts()).filter((t) => t === 'Slow').length >= 8, 'channels carry the device name')
  await shot('multi-view-capture')

  // The PWM on D7 has the same period on both. One sample of the slower device is 5 on the axis.
  const mid = Math.round(s.samples / 2)
  const [fast, slow] = [await call('measure', 7, mid), await call('measure', 71, mid)]
  expect(Math.abs(fast.period - slow.period) <= 15, `same period on both (${fast.period}, ${slow.period})`)

  // Zoomed in around the middle for a look at both devices' samples.
  const plot = await page.locator('.plot').boundingBox()
  await page.mouse.move(plot.x + plot.width / 2, plot.y + 60)
  for (let i = 0; i < 14; i++) await page.mouse.wheel(0, -240)
  await page.waitForTimeout(500)
  await shot('multi-view-zoomed')

  // Unticking the first leaves the second with its own settings.
  await device.tick('demo')
  await device.close()
  const one = await capture()
  expect(!one.devices && one.samplerate === 4_000_000, 'the remaining device records alone at its rate')
  expect((await page.locator('.ch-label').count()) === 8, 'only its channels are listed')

  // Both are remembered, with name and rate.
  await device.tick('demo')
  await page.waitForTimeout(300)
  await page.reload()
  await waitForAppReady(page)
  await page.waitForTimeout(1500)
  expect((await device.btn.innerText()).trim() === 'Slow + Demo', 'the set of devices is remembered')
}
