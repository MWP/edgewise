// Devices that end early, recorded together with one that doesn't:
//   EDGEWISE_TEST_DEVICES=1 node scripts/ui.mjs scripts/checks/multi-partial.mjs
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

export default async ({ page, shot }) => {
  await waitForAppReady(page)
  const device = devicePicker(page)
  await device.selectOption('demo')
  await page.locator('.field', { hasText: 'Duration' }).locator('select').selectOption('1')
  await device.tick('demo-short')
  await device.tick('demo-failing')
  expect((await page.locator('.device-short').innerText()).startsWith('Stops after'), 'the picker says that the short one stops early')
  await shot('multi-partial-picker')
  await device.close()
  await page.locator('.capture-btn').click()
  let s
  for (let i = 0; i < 60 && s?.state !== 'done'; i++) {
    await page.waitForTimeout(100)
    s = await page.evaluate(() => window.edgewise.call('status'))
  }
  const [main, short, failing] = s.devices
  expect(main.state === 'done' && main.samples / main.samplerate > 0.99, 'the first device recorded the whole second')
  expect(short.state === 'done' && short.samples === 50_000, 'the short one filled its memory')
  expect(failing.state === 'error' && failing.samples > 0, 'the failing one kept what it had')
  await page.waitForTimeout(300)
  expect((await page.locator('.toast').innerText()).startsWith(`${failing.name}:`), 'the message names the failed device')
  await shot('multi-partial')
}
