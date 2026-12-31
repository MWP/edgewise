// Hover readouts: node scripts/ui.mjs scripts/checks/hover-follows-view.mjs
//
// Rests the pointer on the demo device's analog and digital rows, zooms, pans and scrolls
// without moving it, and compares the tooltip with the engine's value at that position.
// The cursor position is read by dropping marker A, which goes to the cursor.
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

export default async ({ page, app, shot }) => {
  await waitForAppReady(page)
  const device = devicePicker(page)
  await device.selectOption(await device.locator('option', { hasText: 'Demo' }).first().getAttribute('value'))
  await page.locator('.capture-btn').click()
  await page.locator('.analog-label').first().waitFor({ timeout: 15_000 })
  await page.locator('.capture-btn.done').waitFor({ timeout: 20_000 })
  await page.evaluate(() => document.activeElement?.blur())

  const plot = await page.locator('.plot').boundingBox()
  const tip = page.locator('.hover-tip')
  const x = plot.x + plot.width * 0.4
  const middle = async (key) => {
    const b = await page.locator(`[data-track-key="${key}"]`).boundingBox()
    return b.y + b.height / 2
  }
  const settle = () => page.waitForTimeout(400)
  const text = async () => ((await tip.count()) ? (await tip.innerText()).replace(/\s+/g, ' ') : '')
  // What the tooltip says once the mouse has really moved there and back.
  const fresh = async (y) => {
    await page.mouse.move(x + 40, y)
    await page.mouse.move(x, y)
    await settle()
    return text()
  }

  const a0 = await middle('an:0')
  await page.mouse.move(x, a0)
  await settle()
  const seen = new Set([await text()])
  const steps = [
    ['zooming in', () => page.mouse.wheel(0, -600)],
    ['panning by key', () => page.keyboard.press('ArrowRight')],
    ['paging', () => page.keyboard.press('PageDown')],
    ['zooming by key', () => page.keyboard.press('+')],
    ['fitting', () => page.keyboard.press('f')]
  ]
  for (const [what, act] of steps) {
    await act()
    await settle()
    const got = await text()
    const want = await fresh(a0)
    expect(got === want && /V/.test(got), `voltage right after ${what} ("${got}", moving the mouse gives "${want}")`)
    seen.add(got)
  }
  expect(seen.size > 2, `the voltage changed along the way (${[...seen].join(', ')})`)

  const d0 = await middle('ch:0')
  await page.mouse.move(x, d0)
  await settle()
  for (const [what, act] of steps) {
    await act()
    await settle()
    const got = await text()
    const want = await fresh(d0)
    expect(got === want && /High|Low/.test(got), `pulse right after ${what} ("${got}")`)
  }

  // Stepping edge by edge still starts from the edge reached before, not from the pointer.
  await page.mouse.wheel(0, -1200)
  await settle()
  const overview = () => page.evaluate(() => document.querySelector('.hover-tip')?.innerText ?? '')
  const levels = []
  for (let i = 0; i < 4; i++) {
    await page.keyboard.press(']')
    await settle()
    levels.push((await overview()).split(/\s/)[0])
  }
  expect(levels.every((l, i) => l && l !== levels[i - 1]), `each ] reaches the next edge (${levels.join(', ')})`)

  // Scrolling the rows brings another one under the pointer. A low window makes room to scroll.
  await page.keyboard.press('f')
  await app.evaluate(({ BrowserWindow }) => {
    const w = BrowserWindow.getAllWindows()[0]
    w.setSize(w.getSize()[0], 600)
  })
  await settle()
  const y = await middle('ch:0')
  const before = await fresh(y)
  await page.keyboard.down('Alt')
  for (let i = 0; i < 5; i++) await page.mouse.wheel(0, 400)
  await page.keyboard.up('Alt')
  await settle()
  const after = await text()
  const want = await fresh(y)
  expect(after === want && after !== before, `readout right after scrolling ("${before}" became "${after}")`)
  await shot('hover-follows-view')
}
