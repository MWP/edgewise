// Choosing the channels to record: node scripts/ui.mjs scripts/checks/channel-choice.mjs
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
  const chip = page.getByTestId('channels-chip')
  const start = page.locator('.capture-btn')
  const names = async () => (await page.locator('.gutter .ch-name').allInnerTexts()).map((n) => n.trim())
  const capture = async () => {
    await start.click()
    for (let i = 0; i < 100; i++) {
      await page.waitForTimeout(100)
      const s = await call('status')
      if (s.state === 'done' && !s.decoding) return s
    }
    throw new Error('the capture did not finish')
  }

  await device.selectOption('demo')
  expect((await chip.innerText()) === '8 D · 2 A', 'everything is on by default')
  await page.locator('.field:has(> .field-label:text-is("Sample rate")) select').selectOption('200000000')
  expect((await start.isDisabled()) && (await start.getAttribute('title')).includes('2 possible'), 'too many channels: Start is off and says why')
  await chip.click()
  await shot('channel-choice-too-many')
  await page.getByRole('button', { name: 'Keep lowest 2' }).click()
  expect(await page.getByLabel('Digital D5').isDisabled(), 'at the limit no more can be switched on')
  await page.getByLabel('Digital D1').uncheck()
  await page.getByLabel('Digital D7').check()
  await shot('channel-choice-menu')
  await page.mouse.click(5, 5)
  expect((await names()).join().startsWith('D0,D7') && !(await names()).includes('D1'), 'only the chosen channels have rows')
  let s = await capture()
  expect(s.recorded.join() === '0,7', 'only the chosen channels are recorded')
  expect((await call('channelStats', 0, s.samples)).map((c) => c.channel).join() === '0,7', 'and measured')
  await page.waitForTimeout(400)
  await shot('channel-choice-capture')

  await chip.click()
  await page.locator('.channels-form').getByRole('button', { name: 'None', exact: true }).click()
  await page.getByLabel('Analog sample rate').selectOption('1000000')
  await page.mouse.click(5, 5)
  s = await capture()
  expect(s.recorded.length === 0 && s.samplerate === 1e6 && s.analogChannels.every((a) => a.step === 1), 'analog alone sets the rate')
  expect(!(await names()).some((n) => /^D\d/.test(n)), 'and has no digital rows')
  await page.waitForTimeout(400)
  await shot('channel-choice-analog-only')

  await chip.click()
  await page.locator('.channels-form').getByRole('button', { name: 'All', exact: true }).click()
  await page.mouse.click(5, 5)
  await page.locator('.field:has(> .field-label:text-is("Sample rate")) select').selectOption('20000000')
  await device.tick('demo-2')
  await page.getByLabel('Demo 2 channels').click()
  const second = page.locator('.device-channels', { has: page.getByLabel('Demo 2 channels') })
  await second.getByRole('button', { name: 'None', exact: true }).click()
  await second.getByLabel('Digital D3').check()
  await shot('channel-choice-picker')
  await device.close()
  s = await capture()
  expect(s.recorded.join() === '0,1,2,3,4,5,6,7,67', 'each device keeps its choice')
}
