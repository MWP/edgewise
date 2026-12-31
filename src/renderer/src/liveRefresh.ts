/** While recording, results that follow the whole capture are worked out this often (ms). */
export const LIVE_REFRESH_MS = 1000

/**
 * Runs `work` when asked, one run at a time. Requests during a run lead to a single further run.
 * With a `gap`, runs start at least that long after the previous one started; the last request
 * always gets its run.
 */
export class Refresher {
  private running = false
  private again: number | null = null
  private timer: ReturnType<typeof setTimeout> | undefined
  private last = -Infinity
  private stopped = false

  constructor(private work: () => Promise<unknown>) {}

  request(gap = 0) {
    this.stopped = false
    if (this.running) {
      this.again = gap
      return
    }
    clearTimeout(this.timer)
    const wait = this.last + gap - performance.now()
    if (wait > 0) this.timer = setTimeout(() => void this.run(), wait)
    else void this.run()
  }

  /** Drops what is waiting. */
  stop() {
    this.stopped = true
    this.again = null
    clearTimeout(this.timer)
  }

  private async run() {
    this.running = true
    this.last = performance.now()
    try {
      await this.work()
    } catch {
      // The next request tries again.
    } finally {
      this.running = false
      const again = this.again
      this.again = null
      if (again !== null && !this.stopped) this.request(again)
    }
  }
}
