// The whole top bar stays inside the window at the smallest width the app allows.
import { devicePicker } from './device-picker.mjs'
import assert from 'node:assert'

export default async ({ page, app, shot }) => {
  await page.waitForSelector('.capture-btn')
  const device = devicePicker(page)
  const devices = await device.locator('option').evaluateAll((os) => os.map((o) => o.value).filter((v) => !v.startsWith('__')))
  for (const id of devices) {
    await device.selectOption(id)
    for (const width of [1480, 1445, 1401, 1300, 1201, 1100, 960]) {
      await app.evaluate(({ BrowserWindow }, w) => BrowserWindow.getAllWindows()[0].setContentSize(w, 700), width)
      await page.waitForFunction((w) => Math.abs(innerWidth - w) < 8, width)
      const r = await page.evaluate(() => {
        const box = (e) => e.getBoundingClientRect()
        const items = [...document.querySelectorAll('.topbar > *, .topbar .controls > *')].filter((e) => box(e).width > 0)
        return {
          right: Math.max(...items.map((e) => box(e).right)),
          controls: Math.max(...[...document.querySelectorAll('.topbar .controls > *')].map((e) => box(e).right)),
          controlsBox: box(document.querySelector('.topbar .controls')).right,
          narrowest: Math.min(...[...document.querySelectorAll('.topbar select')].map((e) => box(e).width)),
          scroll: document.querySelector('.app').scrollWidth,
          inner: innerWidth
        }
      })
      console.log(id, JSON.stringify(r))
      // On a scaled screen the width has a fraction, which one is rounded up and the other down.
      assert(r.right <= r.inner && r.scroll <= r.inner + 1, `${id} at ${width}: the top bar is wider than the window`)
      assert(r.controls <= r.controlsBox + 1, `${id} at ${width}: settings overlap the buttons beside them`)
      assert(r.narrowest >= (r.inner > 1440 ? 119 : 55), `${id} at ${width}: a setting is too narrow`)
    }
    await shot(`narrow-topbar-${id.replace(/\W+/g, '-')}`)
  }
}
