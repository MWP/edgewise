// Saves a capture from both demo devices and opens it again: node scripts/ui.mjs scripts/checks/multi-files.mjs
import { existsSync, mkdtempSync, readdirSync, rmSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { join } from 'node:path'
import { devicePicker } from './device-picker.mjs'
import { waitForAppReady } from './novel_features/helpers.mjs'

const expect = (ok, what) => {
  if (!ok) throw new Error(what)
  console.log(`ok ${what}`)
}

export default async ({ page, app, shot }) => {
  const dir = mkdtempSync(join(tmpdir(), 'edgewise-set-'))
  try {
    await run({ page, app, shot, dir })
  } finally {
    rmSync(dir, { recursive: true, force: true })
  }
}

async function run({ page, app, shot, dir }) {
  await waitForAppReady(page)
  const index = join(dir, 'bench.ewset')
  const call = (method, ...args) => page.evaluate(([m, a]) => window.edgewise.call(m, ...a), [method, args])
  const menu = (label) =>
    app.evaluate(({ Menu }, l) => Menu.getApplicationMenu().items.find((i) => i.label === 'File').submenu.items.find((i) => i.label === l).click(), label)
  // Answers the system dialogs; `replace` is the button pressed when asked about existing files.
  const answer = (path, replace = 1) =>
    app.evaluate(
      ({ dialog }, [p, r]) => {
        globalThis.asked = []
        dialog.showSaveDialog = async (_w, o) => (globalThis.asked.push(o.defaultPath), { canceled: false, filePath: p })
        dialog.showOpenDialog = async () => ({ canceled: false, filePaths: [p] })
        dialog.showMessageBox = async (_w, o) => (globalThis.asked.push(o.detail), { response: r })
      },
      [path, replace]
    )
  const asked = () => app.evaluate(() => globalThis.asked)
  const toast = (text) => page.locator('.toast', { hasText: text }).first().waitFor({ timeout: 10_000 })
  const names = () => page.locator('.ch-label:visible').evaluateAll((els) => els.map((e) => e.textContent.trim()))

  const device = devicePicker(page)
  await device.selectOption('demo')
  await page.locator('.field', { hasText: 'Sample rate' }).locator('select').selectOption('20000000')
  await page.locator('.field', { hasText: 'Duration' }).locator('select').selectOption('0.1')
  await device.tick('demo-2')
  await page.getByLabel('Demo 2 rate').selectOption('5000000')
  await device.close()
  await page.locator('.capture-btn').click()
  await page.locator('.capture-btn.done').waitFor({ timeout: 20_000 })
  await page.waitForTimeout(500)

  await call('setDeviceOffset', 1, 74_000.5)
  await page.getByRole('button', { name: 'Auto', exact: true }).click()
  await page.getByRole('button', { name: 'Add all' }).click()
  await page.waitForTimeout(800)
  const row = page.locator('[data-track-key="ch:65"]')
  await row.locator('.ch-name').dblclick()
  await row.locator('.ch-input').fill('SCL')
  await row.locator('.ch-input').press('Enter')
  await page.waitForTimeout(300)
  const before = await call('status')
  const rows = await names()
  const cards = await page.locator('.section', { hasText: 'Analyzers' }).locator('.card').count()
  expect(cards >= 6, `analyzers on both devices (${cards})`)

  await answer(index)
  await menu('Save As…')
  await toast('Saved bench.ewset')
  expect(readdirSync(dir).sort().join() === 'bench - Demo 2.sr,bench - Demo.sr,bench.ewset', 'one .sr file per device and an index')
  expect((await asked()).join() === 'capture.ewset', 'nothing to replace, so nothing asked')

  await answer(index, 1)
  await menu('Save As…')
  await page.waitForTimeout(500)
  const q = await asked()
  expect(q.length === 2 && q[1].includes('bench - Demo.sr') && q[1].includes('bench - Demo 2.sr'), 'asks before replacing the .sr files')

  await call('clear')
  await device.tick('demo-2')
  await device.close()
  await answer(index)
  await menu('Open…')
  await toast('Opened bench.ewset')
  await page.waitForTimeout(1000)
  const after = await call('status')
  expect(after.samples === before.samples && after.lead === before.lead, 'same time axis')
  expect(after.devices.every((d, i) => d.samples === before.devices[i].samples && Math.abs(d.offset - before.devices[i].offset) < 1e-6), 'same samples and alignment')
  expect((await names()).join('|') === rows.join('|'), 'same channels, names and device tags')
  expect((await page.locator('.section', { hasText: 'Analyzers' }).locator('.card').count()) === cards, 'same analyzers')
  const cut = await page.locator('.ch-source .device-tag').evaluateAll((els) => els.filter((e) => e.scrollWidth > e.clientWidth).length)
  expect(cut === 0, 'device names of renamed channels are readable')
  await shot('multi-files-opened')

  // One device is chosen now, so the next capture is from that one alone.
  await page.locator('.capture-btn').click()
  await page.locator('.capture-btn.done').waitFor({ timeout: 20_000 })
  await page.waitForTimeout(500)
  expect(!(await call('status')).devices?.length && (await names()).filter((n) => /D\d/.test(n)).length === 8, 'the next capture uses the chosen device only')

  rmSync(join(dir, 'bench - Demo.sr'))
  await menu('Open…')
  await toast('bench - Demo.sr')
  await page.waitForTimeout(500)
  const rest = await call('status')
  expect(rest.devices[0].samples === 0 && rest.devices[1].samples === before.devices[1].samples, 'a missing file leaves the other device')
  await shot('multi-files-missing')

  const vcd = join(dir, 'all.vcd')
  await answer(vcd)
  await menu('Export VCD…')
  await toast('Saved all.vcd')
  expect(existsSync(vcd), 'VCD of the set')
}
