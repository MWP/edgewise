// Analog stats: node scripts/ui.mjs scripts/checks/analog-stats.mjs
//
// Compares the Stats tab with the demo device's known analog signals (A0 a 250 Hz wave,
// A1 a 500 Hz sine from 0.15 to 3.15 V), for the whole capture and between two markers.
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

export default async ({ page, shot }) => {
  await waitForAppReady(page)
  const device = devicePicker(page)
  await device.selectOption(await device.locator('option', { hasText: 'Demo' }).first().getAttribute('value'))
  await page.locator('.capture-btn').click()
  await page.locator('.analog-label').first().waitFor({ timeout: 15_000 })
  await page.locator('.capture-btn.done').waitFor({ timeout: 20_000 })
  await page.getByTestId('tab-stats').click()

  const read = async (ch) => {
    await page.waitForTimeout(500)
    return page.locator(`[data-analog-stats="${ch}"] dl > div`).evaluateAll((els) =>
      Object.fromEntries(els.map((e) => [e.querySelector('dt').textContent, e.querySelector('dd').textContent]))
    )
  }
  const check = (got, want, what) =>
    expect(Object.entries(want).every(([k, v]) => got[k] === v), `${what}: ${JSON.stringify(got)}`)

  const sine = { Min: '0.15 V', Max: '3.15 V', 'Pk-Pk': '3.00 V', Mean: '1.65 V', RMS: '1.96 V', 'AC RMS': '1.06 V', Freq: '500 Hz', Period: '2 ms', Duty: '50%' }
  check(await read(1), sine, 'A1, a sine')
  check(await read(0), { Freq: '250 Hz', Period: '4 ms', Duty: '50%' }, 'A0, a filtered square wave')
  const fits = await page.locator('[data-analog-stats]').evaluateAll((els) => els.every((e) => e.scrollWidth <= e.clientWidth))
  expect(fits, 'the values fit the panel')
  await page.locator('[data-analog-stats="1"]').scrollIntoViewIfNeeded()
  await shot('analog-stats')

  // Zoom in to less than a cycle and measure between two markers there.
  await page.evaluate(() => document.activeElement?.blur())
  const plot = await page.locator('.plot').boundingBox()
  const at = (f) => page.mouse.move(plot.x + plot.width * f, plot.y + 60)
  await at(0.5)
  for (let i = 0; i < 40; i++) await page.mouse.wheel(0, -120)
  await page.waitForTimeout(300)
  await at(0.3)
  await page.keyboard.press('a')
  await at(0.35)
  await page.keyboard.press('b')
  const part = await read(1)
  expect(/Markers A → B/.test(await page.locator('.scope-pill').innerText()), 'scope is between the markers')
  expect(part.Freq === '—' && part.Period === '—' && part.Duty === '—', 'no frequency for less than a cycle')
  expect(part['Pk-Pk'] !== sine['Pk-Pk'] && part.Mean !== '—', `voltages of that part only: ${JSON.stringify(part)}`)
  await shot('analog-stats-markers')
}
