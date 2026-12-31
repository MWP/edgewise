// Channel list menu: node scripts/ui.mjs scripts/checks/channel-menu.mjs
//
// Right-clicks the demo device's channels: auto-layout, matching heights and voltage ranges.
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
  const settle = () => page.waitForTimeout(300)
  const menu = page.locator('.context-menu')
  const open = async (key) => {
    await page.locator(`[data-track-key="${key}"]`).click({ button: 'right', position: { x: 60, y: 12 } })
    await menu.waitFor()
  }
  const choose = async (key, name) => {
    await open(key)
    await menu.getByText(name, { exact: true }).click()
    await settle()
    expect((await menu.count()) === 0, `the menu closed after "${name}"`)
  }
  const items = async () => (await menu.locator('button').allInnerTexts()).map((t) => t.trim()).join(', ')
  const auto = async () => {
    await open('ch:1')
    const on = await menu.locator('[role=menuitemcheckbox]').getAttribute('aria-checked')
    await page.keyboard.press('Escape')
    return on === 'true'
  }
  const heights = () =>
    page.locator('[data-track-key]').evaluateAll((els) => Object.fromEntries(els.map((e) => [e.dataset.trackKey, e.offsetHeight])))
  const same = (a, b) => JSON.stringify(a) === JSON.stringify(b)
  const gutter = () =>
    page.locator('.gutter').evaluate((g) => {
      const rows = [...g.querySelectorAll('[data-track-key]')].map((e) => e.getBoundingClientRect().bottom)
      return { gap: g.getBoundingClientRect().bottom - Math.max(...rows), scrolls: g.scrollHeight > g.clientHeight }
    })
  const fills = async (what) => {
    await settle()
    const g = await gutter()
    expect(Math.abs(g.gap) < 2 && !g.scrolls, `${what}: the rows fill the window (${g.gap.toFixed(1)} px left, scrolls: ${g.scrolls})`)
  }
  const resize = (h) =>
    app.evaluate(({ BrowserWindow }, height) => {
      const w = BrowserWindow.getAllWindows()[0]
      w.setSize(w.getSize()[0], height)
    }, h)
  const capture = async () => {
    await page.locator('.capture-btn').click()
    await page.locator('[data-track-key="an:0"]').waitFor({ timeout: 15_000 })
    await page.locator('.capture-btn.done').waitFor({ timeout: 20_000 })
  }

  await resize(860)
  const device = devicePicker(page)
  await device.selectOption(await device.locator('option', { hasText: 'Demo' }).first().getAttribute('value'))
  await capture()
  const defaults = await heights()

  await open('ch:0')
  expect((await items()) === 'Auto-layout, Zoom channels to match, Zoom similar channels to match', 'items on a digital channel')
  await page.keyboard.press('Escape')
  await open('an:0')
  await shot('channel-menu')
  expect((await items()).endsWith('Match voltage range'), 'an analog channel also has the voltage range')
  // The menu opens with its first item focused; the arrow keys go round.
  await page.keyboard.press('ArrowUp')
  expect((await page.evaluate(() => document.activeElement.innerText.trim())) === 'Match voltage range', 'arrow keys move through the menu')
  await page.keyboard.press('Escape')
  await resize(600)
  await settle()
  await page.locator('.gutter').evaluate((g) => (g.scrollTop = 1e6))
  await page.locator('[data-track-key="an:1"]').click({ button: 'right', position: { x: 60, y: 60 } })
  const [m, inner] = [await menu.boundingBox(), await page.evaluate(() => innerHeight)]
  expect(m.y + m.height <= inner, `the menu stays inside the window (${m.y + m.height} of ${inner})`)
  await page.keyboard.press('Escape')

  await resize(860)
  await choose('ch:1', 'Auto-layout')
  await fills('auto-layout')
  const filled = await heights()
  expect(filled['an:0'] > filled['ch:0'], 'analog rows are still taller')
  await shot('channel-menu-auto')
  await resize(760)
  await fills('lower window')
  await resize(860)
  await page.locator('[data-track-key="ch:7"]').hover()
  await page.locator('[data-track-key="ch:7"] button[title="Hide channel"]').click()
  await fills('one channel hidden')
  await page.getByText('Show 1 hidden').click()
  await page.waitForTimeout(500)
  await page.reload()
  await waitForAppReady(page)
  await capture()
  await fills('after a reload')
  expect(await auto(), 'auto-layout is still on after a reload')
  await choose('ch:1', 'Auto-layout')
  expect(same(await heights(), defaults), 'switching it off restores the old heights')

  await choose('ch:1', 'Auto-layout')
  const before = await heights()
  const b = await page.locator('[data-track-key="ch:0"]').boundingBox()
  await page.mouse.move(b.x + 90, b.y + b.height - 3)
  await page.mouse.down()
  await page.mouse.move(b.x + 90, b.y + b.height + 27, { steps: 5 })
  await page.mouse.up()
  await settle()
  const after = await heights()
  expect(Math.abs(after['ch:0'] - before['ch:0'] - 30) <= 1, `D0 is 30 px taller (${before['ch:0']} to ${after['ch:0']})`)
  expect(same({ ...after, 'ch:0': 0 }, { ...before, 'ch:0': 0 }), 'the other rows did not jump')
  expect(!(await auto()), 'dragging switched auto-layout off')

  await choose('ch:0', 'Zoom similar channels to match')
  const similar = await heights()
  expect(Object.entries(similar).every(([k, h]) => h === (k.startsWith('ch:') ? after['ch:0'] : after[k])), 'all digital rows match D0')
  await choose('an:0', 'Zoom channels to match')
  expect(Object.values(await heights()).every((h) => h === after['an:0']), 'all rows match A0')

  // The scales are only on the canvas, so note the labels as they are drawn.
  await page.evaluate(() => {
    const draw = CanvasRenderingContext2D.prototype.fillText
    window.volts = []
    CanvasRenderingContext2D.prototype.fillText = function (t, ...rest) {
      if (/^-?[\d.]+ m?V$/.test(t)) window.volts.push(t)
      return draw.call(this, t, ...rest)
    }
  })
  const scales = async () => {
    await page.locator('[data-track-key="an:0"]').scrollIntoViewIfNeeded()
    await page.locator('.gutter').evaluate((g) => (g.scrollTop = 1e6))
    await settle()
    const v = await page.evaluate(() => window.volts.slice(-4))
    return [v.slice(0, 2).join(' to '), v.slice(2).join(' to ')]
  }
  const own = await scales()
  expect(own[0] !== own[1], `each has its own scale (${own.join(', ')})`)
  await choose('an:0', 'Match voltage range')
  const matched = await scales()
  expect(matched[0] === own[0] && matched[1] === own[0], `both have A0's scale (${matched.join(', ')})`)
  await shot('channel-menu-range')
  const plot = await page.locator('.plot').boundingBox()
  await page.mouse.move(plot.x + plot.width / 2, plot.y + plot.height - 40)
  for (let i = 0; i < 12; i++) await page.mouse.wheel(0, -300)
  expect(same(await scales(), matched), 'the scale holds while zooming in')
  await page.keyboard.press('ArrowRight')
  expect(same(await scales(), matched), 'the scale holds while panning')
  await choose('an:1', 'Automatic voltage range')
  await page.keyboard.press('f')
  expect(same(await scales(), own), 'automatic scales are back')
}
