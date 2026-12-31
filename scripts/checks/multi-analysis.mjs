// Analysis across two devices: node scripts/ui.mjs scripts/checks/multi-analysis.mjs
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

export default async ({ page, shot }) => {
  await waitForAppReady(page)
  const status = () => page.evaluate(() => window.edgewise.call('status'))
  const device = devicePicker(page)
  await device.selectOption('demo')
  await page.locator('.field', { hasText: 'Duration' }).locator('select').selectOption('0.1')
  await device.tick('demo-2')
  await device.close()
  await page.locator('.capture-btn').click()
  for (let i = 0; i < 80 && (await status()).state !== 'done'; i++) await page.waitForTimeout(100)
  await page.waitForTimeout(400)
  const tab = (name) => page.locator('.inspector-tabs').getByRole('tab', { name }).click()

  await page.getByRole('button', { name: 'Auto', exact: true }).click()
  await page.waitForTimeout(1200)
  await shot('multi-analysis-auto')
  expect((await page.getByText(/^Demo 2 · D0 · /).count()) > 0, 'auto detect finds the UART of the second device')
  await page.keyboard.press('Escape')

  await tab('Contracts')
  await page.getByTestId('contracts-add-btn').click()
  await page.getByTestId('contract-src-ch').selectOption('7')
  await page.getByTestId('contract-dst-ch').selectOption('71')
  await page.getByTestId('contract-save-btn').click()
  await page.waitForTimeout(800)
  const card = await page.getByTestId('contract-card').innerText()
  expect(card.includes('Demo · D7') && card.includes('Demo 2 · D7'), 'a contract names both devices')
  expect((await page.getByTestId('contracts-quantization-warning').innerText()).includes('alignment'), 'and says that it depends on the alignment')
  await shot('multi-analysis-contract')

  await tab('Diff')
  await page.getByTestId('diff-pin-btn').click()
  await page.waitForTimeout(1200)
  expect((await page.getByTestId('diff-span-item').count()) === 0, 'a capture equals itself')
  await page.locator('.field.align .chip').click()
  await page.getByLabel('Move Demo 2 one sample later').click()
  await page.waitForTimeout(200)
  await page.getByLabel('Move Demo 2 one sample later').click()
  await page.waitForTimeout(1500)
  const spans = page.getByTestId('diff-span-item')
  expect((await spans.count()) > 0 && (await spans.allInnerTexts()).every((t) => t.includes('Demo 2')), 'moving a device shows on that device only')
  await shot('multi-analysis-diff')
}
