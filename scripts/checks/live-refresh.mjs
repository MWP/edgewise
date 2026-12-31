// Issues, Stats and the overview are complete after a capture: node scripts/ui.mjs scripts/checks/live-refresh.mjs
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

export default async ({ page, app, shot }) => {
  await waitForAppReady(page)
  const device = devicePicker(page)
  await device.selectOption('demo')
  await device.close()
  // Count what the app asks the engine for.
  await app.evaluate(({ ipcMain }) => {
    const handle = ipcMain._invokeHandlers.get('engine')
    globalThis.engineCalls = {}
    ipcMain._invokeHandlers.set('engine', (e, method, args) => {
      globalThis.engineCalls[method] = (globalThis.engineCalls[method] ?? 0) + 1
      return handle(e, method, args)
    })
  })
  const call = (method, ...args) => page.evaluate(([m, a]) => window.edgewise.call(m, ...a), [method, args])
  await page.getByRole('tab', { name: /stats/i }).click()
  await call('start', { deviceId: 'demo', samplerate: 20_000_000, sampleLimit: 0, trigger: [] })
  await page.waitForTimeout(3500)
  const calls = await app.evaluate(() => globalThis.engineCalls)
  expect(calls.render > 20, `the waveform keeps drawing (${calls.render})`)
  expect(calls.findAnomalies >= 2 && calls.findAnomalies <= 6, `issues refresh about once a second (${calls.findAnomalies})`)
  expect(calls.channelStats >= 2 && calls.channelStats <= 6, `stats refresh about once a second (${calls.channelStats})`)
  await shot('live-refresh')
  await call('stop')
  await page.waitForTimeout(1500)

  const s = await call('status')
  const edges = (await call('channelStats', 0, s.samples)).find((c) => c.channel === 7).edges
  const shown = await page.locator('.stats-row').nth(7).locator('.mono').first().innerText()
  const fmt = (n) => (n >= 1e6 ? n / 1e6 : n >= 1e3 ? n / 1e3 : n)
  expect(Math.abs(parseFloat(shown.replace(/[^\d.]/g, '')) - fmt(edges)) / fmt(edges) < 0.02 || shown.replace(/\D/g, '') === String(edges), `stats cover the whole capture (${shown}, ${edges})`)
  const activity = await page.locator('.overview canvas').evaluate((cv) => {
    const d = cv.getContext('2d').getImageData(cv.width - 60, cv.height >> 1, 50, 1).data
    return d.filter((v, i) => i % 4 === 3 && v > 0).length
  })
  expect(activity > 0, 'the overview reaches the end of the capture')
}
