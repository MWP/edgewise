// Starting on an analog level: node scripts/ui.mjs scripts/checks/analog-trigger.mjs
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
  const chip = page.locator('.field.trigger > .chip')
  const start = page.locator('.capture-btn')
  const until = async (state) => {
    for (let i = 0; i < 100; i++) {
      await page.waitForTimeout(100)
      const s = await call('status')
      if (s.state === state && !s.decoding) return s
    }
    throw new Error(`the capture did not get to ${state}`)
  }

  await device.selectOption('demo')
  await chip.click()
  await page.locator('.trig-row select').first().selectOption('rising')
  await page.getByLabel('analog trigger').selectOption('1r')
  await page.getByLabel('trigger level in volts').fill('2.4')
  await shot('analog-trigger-menu')
  await page.mouse.click(5, 5)
  expect((await chip.innerText()).trim() === 'A1 ↑ 2.4 V', 'the analog trigger replaces the digital one')
  await start.click()
  let s = await until('done')
  const volts = (channel, at) => call('analogValueAt', channel, Math.round(at))
  expect(Math.abs((await volts(1, s.trigger)) - 2.4) < 0.01, 'the capture starts where the sine rises through 2.4 V')
  expect((await volts(1, s.trigger + s.samplerate / 1e4)) > 2.4, 'on its way up')
  await page.waitForTimeout(300)
  await shot('analog-trigger-capture')

  await chip.click()
  await page.getByLabel('trigger level in volts').fill('4')
  await page.mouse.click(5, 5)
  await start.click()
  await until('waiting')
  await page.waitForTimeout(500)
  expect((await call('status')).state === 'waiting', 'a level that is never reached keeps it waiting')
  await start.click()

  await device.tick('demo-2')
  await device.close()
  await chip.click()
  await page.getByLabel('Demo analog trigger').selectOption('')
  await page.getByLabel('Demo 2 analog trigger').selectOption('0f')
  await page.getByLabel('Demo 2 trigger level in volts').fill('1')
  await shot('analog-trigger-two')
  await page.mouse.click(5, 5)
  await start.click()
  s = await until('done')
  expect(Math.abs((await volts(16, s.trigger)) - 1) < 0.1, 'the second device starts both')
  expect(s.devices.every((d) => d.samples / d.samplerate > 0.099), 'and both hold the whole time')
}
