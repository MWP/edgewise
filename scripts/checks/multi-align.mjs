// Lines up the two demo devices by clicking, dragging and typing: node scripts/ui.mjs scripts/checks/multi-align.mjs
//
// Demo device 2 runs 50 ppm slow, so the right answer is known.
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
  await device.selectOption('demo')
  await page.locator('.field', { hasText: 'Sample rate' }).locator('select').selectOption('20000000')
  await page.locator('.field', { hasText: 'Duration' }).locator('select').selectOption('0.1')
  await device.tick('demo-2')
  await page.getByLabel('Demo 2 rate').selectOption('5000000')
  await device.close()

  const status = () => call('status')
  const slow = async () => (await status()).devices[1]
  const capture = async () => {
    await page.locator('.capture-btn').click()
    for (let i = 0; i < 100; i++) {
      await page.waitForTimeout(100)
      if ((await status()).state === 'done') return page.waitForTimeout(500)
    }
    throw new Error('the capture did not finish')
  }
  await capture()

  // D5 rises for 4 ms once per 20 ms on both devices.
  const rises = async (ch) => {
    const out = []
    for (let p = 0; ; ) {
      const a = await call('findEdge', ch, p, true)
      if (a === null) return out
      const b = await call('findEdge', ch, a, true)
      if (b !== null && b - a > 60_000 && b - a < 100_000) out.push(a)
      p = a
    }
  }
  const plot = async () => page.locator('.plot').boundingBox()
  const clickEdge = async (ch, sample) => {
    const box = await plot()
    const row = await page.locator(`[data-track-key="ch:${ch}"]`).boundingBox()
    const { samples } = await status()
    await page.mouse.click(box.x + (sample / samples) * box.width, row.y + row.height / 2)
    await page.waitForTimeout(150)
  }
  const fit = async () => {
    await page.keyboard.press('f')
    await page.waitForTimeout(200)
  }
  const align = page.locator('.field.align')
  const chip = align.locator('.chip')
  const openMenu = async () => {
    if ((await page.locator('.align-popover').count()) === 0) await chip.click()
  }
  expect((await chip.innerText()).trim() === 'By time', 'at first the devices are placed by time')
  await openMenu()
  await shot('multi-align-menu')
  expect(await page.getByRole('button', { name: 'Add second point' }).isDisabled(), 'a second point needs a first one')

  await page.getByRole('button', { name: 'Match edges' }).click()
  await fit()
  const [a, b] = [await rises(5), await rises(69)]
  await clickEdge(5, a[0])
  await shot('multi-align-first-edge')
  await clickEdge(69, b[0])
  let d = await slow()
  expect(d.aligned && d.matched === 1, 'one edge is matched')
  expect((await chip.innerText()).trim() === 'Matched', 'the button says so')
  const near = Math.abs((await rises(5))[0] - (await rises(69))[0])
  expect(near <= 5, `the edges fall together (${near} samples apart)`)

  await openMenu()
  await page.getByRole('button', { name: 'Add second point' }).click()
  await fit()
  const [a2, b2] = [await rises(5), await rises(69)]
  const last = a2.findLast((s) => b2.some((t) => Math.abs(t - s) < 2000))
  await clickEdge(69, b2.find((t) => Math.abs(t - last) < 2000))
  await clickEdge(5, last)
  d = await slow()
  expect(d.matched === 2 && Math.abs(d.ppm - 50) < 6, `the drift is found (${d.ppm.toFixed(1)} ppm)`)
  await openMenu()
  await shot('multi-align-matched')

  // One own sample is 4 on the axis; typed offsets are taken as they are.
  const before = d.offset
  await page.getByLabel('Move Demo 2 one sample later').click()
  await page.waitForTimeout(150)
  expect(Math.abs((await slow()).offset - before - d.step) < 1e-6, 'a step moves it by one of its samples')
  const field = page.getByLabel('Offset of Demo 2')
  await field.fill('1.5 ms')
  await field.press('Enter')
  await page.waitForTimeout(150)
  expect((await slow()).offset === 30_000, 'a typed offset is taken over')
  await page.mouse.click(5, 700)
  await page.keyboard.press('Escape')

  const drag = async (ch, dx) => {
    await fit()
    const box = await plot()
    const row = await page.locator(`[data-track-key="ch:${ch}"]`).boundingBox()
    const [x, y] = [box.x + 500, row.y + row.height / 2]
    await page.keyboard.down('Control')
    await page.mouse.move(x, y)
    await page.mouse.down()
    for (let i = 1; i <= 10; i++) await page.mouse.move(x + (dx * i) / 10, y)
    await page.mouse.up()
    await page.keyboard.up('Control')
    await page.waitForTimeout(300)
  }
  const spp = (await status()).samples / (await plot()).width
  await drag(69, 60)
  const moved = (await slow()).offset - 30_000
  expect(Math.abs(moved - 60 * spp) < spp, `dragging moves it with the pointer (${Math.round(moved)} samples)`)
  await drag(5, 60)
  expect(Math.abs((await slow()).offset - 30_000 - moved) < 1e-6, "the device that sets the axis can't be dragged")

  // The next capture keeps the drift and is placed by time again.
  await capture()
  const next = await slow()
  expect(!next.aligned && Math.abs(next.ppm - d.ppm) < 1e-9, 'the next capture keeps only the drift')
  await openMenu()
  await page.getByRole('button', { name: 'Reset' }).click()
  await page.waitForTimeout(150)
  expect((await slow()).ppm === 0, 'reset clears the drift')
}
