// Drives the top bar's Device picker for the checks. Not a check itself.
//
// Mirrors the parts of a Playwright <select> locator that the checks need.
export const devicePicker = (page) => {
  const field = page.locator('.device-picker')
  const btn = field.locator('.device-btn')
  const popover = field.locator('.device-popover')
  const open = async () => {
    if (await popover.isHidden()) await btn.click()
  }
  const row = (opts) => field.locator('.device-item', opts)
  return {
    open,
    close: async () => {
      if (await popover.isVisible()) await btn.click()
    },
    row,
    btn,
    /** Devices as the options of a select: `option` (or `option[value=…]`) stands for a device's name button. */
    locator: (option, opts) => field.locator(option.replace('option', '.device-row button'), opts),
    inputValue: () => btn.getAttribute('value'),
    isDisabled: () => btn.isDisabled(),
    isEnabled: () => btn.isEnabled(),
    /** Selects only this device, by id or `{ label }`. */
    selectOption: async (v) => {
      await open()
      const label = typeof v === 'object' ? v.label : null
      await (label ? field.locator('.device-row button').getByText(label, { exact: true }).first() : field.locator(`.device-row button[value="${v}"]`)).click()
    },
    /** Ticks or unticks a device by id. */
    tick: async (id) => {
      await open()
      await row({ has: page.locator(`button[value="${id}"]`) }).locator('input[type=checkbox]').click()
    }
  }
}
