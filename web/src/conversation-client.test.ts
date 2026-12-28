import { afterEach, expect, it, vi } from 'vitest'
import { readUnifiedPage } from './conversation-client'

const origin = { run: 'run λ', nativeActor: '9007199254740993', incarnation: '1' }
const page = { origin, entries: [], cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: null }
const signal = () => new AbortController().signal

afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals() })

it('reuses a validated body only at the exact origin, request and cursor', async () => {
  const fetch = vi.fn(async () => new Response(JSON.stringify(page)))
  vi.stubGlobal('fetch', fetch)
  const first = await readUnifiedPage(origin, 'head', undefined, signal())
  expect(first.page).toEqual(page)
  expect(await readUnifiedPage(origin, 'head', undefined, signal(), undefined, first)).toBe(first)
  expect(await readUnifiedPage(origin, 'other head', undefined, signal(), undefined, first)).not.toBe(first)
  expect(await readUnifiedPage(origin, 'head', '9007199254740994', signal(), undefined, first)).not.toBe(first)
  await expect(readUnifiedPage({ ...origin, incarnation: '2' }, 'head', undefined, signal(), undefined, first)).rejects.toThrow('invalid page')
  expect(fetch).toHaveBeenCalledTimes(5)
})

it('rejects an oversized stream before the remaining body is read', async () => {
  let reads = 0
  const cancel = vi.fn()
  const body = new ReadableStream({ pull(controller) {
    reads++
    controller.enqueue(new Uint8Array(256 * 1024 + 1))
  }, cancel }, { highWaterMark: 0 })
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(new Response(body)))
  await expect(readUnifiedPage(origin, undefined, undefined, signal())).rejects.toThrow('exceeded the page limit')
  expect(reads).toBe(1)
  expect(cancel).toHaveBeenCalledTimes(1)
})

it('times out a stalled page, permits retry, and ignores late authentication from a superseded read', async () => {
  vi.useFakeTimers()
  const onAuthExpired = vi.fn()
  const cancel = vi.fn()
  const body = new ReadableStream({ cancel })
  const fetch = vi.fn().mockResolvedValueOnce(new Response(body))
  vi.stubGlobal('fetch', fetch)
  const timeout = readUnifiedPage(origin, undefined, undefined, signal(), onAuthExpired)
  const failed = expect(timeout).rejects.toThrow('Conversation history timed out')
  await vi.advanceTimersByTimeAsync(10_000)
  await failed
  expect(cancel).toHaveBeenCalledTimes(1)

  let respond: (response: Response) => void = () => {}
  fetch.mockReturnValueOnce(new Promise<Response>(resolve => { respond = resolve }))
  const controller = new AbortController()
  const aborted = readUnifiedPage(origin, undefined, undefined, controller.signal, onAuthExpired)
  const cancelled = expect(aborted).rejects.toMatchObject({ name: 'AbortError' })
  controller.abort()
  await cancelled
  respond(new Response(null, { status: 401 }))

  fetch.mockResolvedValueOnce(new Response(JSON.stringify(page)))
  expect((await readUnifiedPage(origin, undefined, undefined, signal(), onAuthExpired)).page).toEqual(page)
  expect(onAuthExpired).not.toHaveBeenCalled()
  expect(vi.getTimerCount()).toBe(0)
})
