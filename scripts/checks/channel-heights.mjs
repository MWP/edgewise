// Channel heights: node scripts/ui.mjs scripts/checks/channel-heights.mjs
//
// Resizes a digital and an analog demo channel by their labels' bottom edges, checks
// that rows move without being reordered, that heights survive a reload, and both resets.
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

/** Within a pixel, as display scaling makes positions fractional. */
const near = (got, want, what) => expect(Math.abs(got - want) <= 1, `${what} (${got.toFixed(1)}, expected ${want.toFixed(1)})`)

export default async ({ page, app, shot }) => {
  await waitForAppReady(page)
  const reset = () =>
    app.evaluate(({ Menu }) => {
      const capture = Menu.getApplicationMenu().items.find((i) => i.label === 'Capture')
      capture.submenu.items.find((i) => i.label === 'Reset Capture Settings').click()
    })
  const row = (key) => page.locator(`[data-track-key="${key}"]`)
  const box = (key) => row(key).boundingBox()
  const order = () => page.locator('[data-track-key]').evaluateAll((els) => els.map((e) => e.dataset.trackKey).join())
  const capture = async () => {
    await page.locator('.capture-btn').click()
    await row('an:0').waitFor({ timeout: 15_000 })
    await page.locator('.capture-btn.done').waitFor({ timeout: 20_000 })
  }
  const drag = async (key, dy) => {
    await row(key).scrollIntoViewIfNeeded()
    const b = await box(key)
    const [x, y] = [b.x + b.width / 2, b.y + b.height - 3]
    await page.mouse.move(x, y)
    await page.mouse.down()
    for (let i = 1; i <= 5; i++) await page.mouse.move(x, y + (dy * i) / 5)
    await page.mouse.up()
    await page.waitForTimeout(200)
  }

  await reset()
  const device = devicePicker(page)
  await device.selectOption(await device.locator('option', { hasText: 'Demo' }).first().getAttribute('value'))
  await capture()
  const before = { d0: await box('ch:0'), d1: await box('ch:1'), a0: await box('an:0'), order: await order() }

  await drag('ch:0', 60)
  const d1 = await box('ch:1')
  near((await box('ch:0')).height, before.d0.height + 60, 'D0 is 60 px taller')
  near(d1.y, before.d1.y + 60, 'D1 moved down')
  near(d1.height, before.d1.height, 'D1 kept its height')
  await drag('an:0', 100)
  near((await box('an:0')).height, before.a0.height + 100, 'A0 is 100 px taller')
  expect((await order()) === before.order, 'rows kept their order')
  await shot('channel-heights')

  await page.waitForTimeout(500)
  await page.reload()
  await waitForAppReady(page)
  await capture()
  near((await box('ch:0')).height, before.d0.height + 60, 'D0 height remembered')
  near((await box('an:0')).height, before.a0.height + 100, 'A0 height remembered')

  await row('ch:0').locator('.row-resize').dblclick()
  near((await box('ch:0')).height, before.d0.height, 'double-click resets D0')
  near((await box('an:0')).height, before.a0.height + 100, 'A0 keeps its height')
  await page.locator('.gutter-layout-btn').click()
  await page.getByText('Reset heights').click()
  near((await box('an:0')).height, before.a0.height, 'Reset heights resets A0')
  await page.keyboard.press('Escape') // the menu covers the first rows

  await drag('ch:0', -500)
  const small = (await box('ch:0')).height
  expect(small > 20 && small < before.d0.height, 'height has a lower limit')
  await reset()
  await page.waitForTimeout(500)
}
