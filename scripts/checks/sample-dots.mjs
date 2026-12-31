// Sample dots: node scripts/ui.mjs scripts/checks/sample-dots.mjs
//
// Zooms a demo capture in to the maximum and out again, counting the dots drawn on
// the canvas, and saves screenshots of both.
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

  await page.evaluate(() => {
    window.dots = 0
    const arc = CanvasRenderingContext2D.prototype.arc
    CanvasRenderingContext2D.prototype.arc = function (...a) {
      window.dots++
      return arc.apply(this, a)
    }
  })
  // Dots drawn by the redraw that `act` causes.
  const drawn = async (act) => {
    await act()
    await page.waitForTimeout(400)
    await page.evaluate(() => (window.dots = 0))
    await page.keyboard.press('ArrowRight')
    await page.waitForTimeout(400)
    return page.evaluate(() => window.dots)
  }
  const plot = await page.locator('.plot').boundingBox()
  await page.mouse.move(plot.x + plot.width / 2, plot.y + plot.height / 2)
  const zoom = async (delta) => {
    for (let i = 0; i < 12; i++) await page.mouse.wheel(0, delta)
  }

  expect((await drawn(async () => {})) === 0, 'no dots on the whole capture')
  // At 64 px a sample, on 8 digital and 2 analog rows.
  const near = await drawn(() => zoom(-1000))
  expect(near >= (plot.width / 64 - 1) * 10, `a dot on each sample at maximum zoom (${near})`)
  await shot('sample-dots')
  expect((await drawn(() => zoom(1000))) === 0, 'no dots after zooming out')
}
