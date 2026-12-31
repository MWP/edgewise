import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest'
import { Refresher } from './liveRefresh'

describe('Refresher', () => {
  beforeEach(() => void vi.useFakeTimers({ toFake: ['setTimeout', 'clearTimeout', 'performance'] }))
  afterEach(() => void vi.useRealTimers())

  it('spaces runs while recording and still runs the last request', async () => {
    const work = vi.fn(async () => {})
    const r = new Refresher(work)
    for (let t = 0; t < 2950; t += 50) {
      r.request(1000)
      await vi.advanceTimersByTimeAsync(50)
    }
    expect(work).toHaveBeenCalledTimes(3)
    await vi.advanceTimersByTimeAsync(5000)
    expect(work).toHaveBeenCalledTimes(4)
  })

  it('runs straight away once recording has ended', async () => {
    const work = vi.fn(async () => {})
    const r = new Refresher(work)
    r.request(1000)
    await vi.advanceTimersByTimeAsync(100)
    r.request(1000)
    r.request(0)
    expect(work).toHaveBeenCalledTimes(2)
    await vi.advanceTimersByTimeAsync(5000)
    expect(work).toHaveBeenCalledTimes(2)
  })

  it('never runs twice at once, and catches up after a slow or failed run', async () => {
    let fail = () => {}
    const work = vi.fn(() => new Promise<void>((_, reject) => (fail = () => reject(new Error('gone')))))
    const r = new Refresher(work)
    r.request()
    r.request()
    r.request()
    expect(work).toHaveBeenCalledTimes(1)
    fail()
    await vi.advanceTimersByTimeAsync(0)
    expect(work).toHaveBeenCalledTimes(2)
  })

  it('drops waiting requests when stopped', async () => {
    const work = vi.fn(async () => {})
    const r = new Refresher(work)
    r.request(1000)
    await vi.advanceTimersByTimeAsync(10)
    r.request(1000)
    r.stop()
    await vi.advanceTimersByTimeAsync(5000)
    expect(work).toHaveBeenCalledTimes(1)
  })
})
