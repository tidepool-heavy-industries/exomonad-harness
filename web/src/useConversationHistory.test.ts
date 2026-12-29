import { useEffect } from 'react'
import { act, renderHook } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'
import type { StoredActorForm } from './form-model'
import { useConversationHistory } from './useConversationHistory'

const origin = { run: 'run', nativeActor: '3', incarnation: '1' }
const form: StoredActorForm = { sequence: '1', revisionSequence: '1',
  opening: { origin, mountId: 'test', execution: { kind: 'actor_program' }, conversation: null,
    form: { version: 1, root: { kind: 'text', id: 'name', label: 'Name', initial: null } } },
  state: 'open', attemptId: null, draft: null, errors: [], answer: null }
const entry = { kind: 'form', sequence: form.sequence, form }
const message = { kind: 'message', sequence: '2', requestId: 'request', position: '0', hash: 'a'.repeat(64),
  tool: null, inputOperation: null, providerItemId: null, item: { type: 'message' } }
const firstPage = { origin, entries: [entry], legacyHistory: false, cutoverSequence: '0', previousBefore: null, nextAfter: null }

afterEach(() => { vi.useRealTimers(); vi.unstubAllGlobals() })

function viewport() {
  return { reading: true, pinned: { current: false }, preserveAnchor: vi.fn(), notifyActivity: vi.fn(), clearActivity: vi.fn() }
}

it('keeps a byte-identical poll out of the render and anchor path, but applies same-sequence form metadata changes', async () => {
  vi.useFakeTimers()
  let latest = firstPage
  const fetch = vi.fn(async () => new Response(JSON.stringify(latest)))
  vi.stubGlobal('fetch', fetch)
  const view = viewport()
  const commit = vi.fn()
  const { result } = renderHook(() => {
    const history = useConversationHistory({ origin, ready: true, active: true }, view)
    useEffect(() => { commit() })
    return history
  })
  await act(async () => { await vi.advanceTimersByTimeAsync(0) })
  const first = result.current
  expect(first.entries).toHaveLength(1)
  const count = commit.mock.calls.length
  view.preserveAnchor.mockClear()

  await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
  expect(fetch).toHaveBeenCalledTimes(2)
  expect(result.current.page).toBe(first.page)
  expect(result.current.entries).toBe(first.entries)
  expect(commit).toHaveBeenCalledTimes(count)
  expect(view.preserveAnchor).not.toHaveBeenCalled()

  const revised = { ...form, revisionSequence: '2', errors: [{ field: 'name', message: 'Try again.' }] }
  latest = { ...firstPage, entries: [{ ...entry, form: revised }] }
  await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
  expect(fetch).toHaveBeenCalledTimes(3)
  expect(result.current.entries).toEqual([{ ...entry, form: revised }])
  expect(view.preserveAnchor).toHaveBeenCalledTimes(1)

  act(() => result.current.updateForm({ ...revised, revisionSequence: '3', state: 'submitted' }))
  await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
  expect(result.current.entries).toEqual([{ ...entry, form: { ...revised, revisionSequence: '3', state: 'submitted' } }])
})

it('reapplies a previously held latest page after the reader returns to follow mode', async () => {
  vi.useFakeTimers()
  let entries: unknown[] = [entry]
  const fetch = vi.fn(async () => new Response(JSON.stringify({ ...firstPage, entries })))
  vi.stubGlobal('fetch', fetch)
  const view = viewport()
  const { result, rerender } = renderHook(() => useConversationHistory({ origin, ready: true, active: true }, view))
  await act(async () => { await vi.advanceTimersByTimeAsync(0) })
  entries = [entry, message]
  await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
  expect(result.current.entries).toHaveLength(1)
  expect(view.notifyActivity).toHaveBeenCalled()
  view.pinned.current = true
  view.reading = false
  rerender()
  expect(result.current.entries).toEqual(entries)
  expect(fetch).toHaveBeenCalledTimes(2)
  await act(async () => { await vi.advanceTimersByTimeAsync(2000) })
  expect(fetch).toHaveBeenCalledTimes(3)
  expect(result.current.entries).toEqual(entries)
})

it('backs off idle reads, catches missed events and wakes immediately for revisions', async () => {
  vi.useFakeTimers()
  let entries: unknown[] = [entry]
  const fetch = vi.fn(async () => Response.json({ ...firstPage, entries }))
  vi.stubGlobal('fetch', fetch)
  const view = viewport()
  view.pinned.current = true
  const { result, rerender } = renderHook(revision =>
    useConversationHistory({ origin, ready: true, active: true, revision }, view), { initialProps: '1' })
  await act(async () => { await vi.advanceTimersByTimeAsync(60_000) })
  // Initial, two quick checks, then 4s, 8s, 16s. No event announces the next message.
  expect(fetch).toHaveBeenCalledTimes(6)
  entries = [entry, message]
  await act(async () => { await vi.advanceTimersByTimeAsync(2_000) })
  expect(result.current.entries).toEqual(entries)
  await act(async () => { await vi.advanceTimersByTimeAsync(2_000) })
  expect(fetch).toHaveBeenCalledTimes(8)
  rerender('2')
  expect(fetch).toHaveBeenCalledTimes(9)
})

it('coalesces revisions during a read and cancels the previous head when authority changes', async () => {
  let deliver!: (value: Response) => void
  const held = new Promise<Response>(resolve => { deliver = resolve })
  const fetch = vi.fn((_input: unknown, _options: RequestInit) => new Promise<Response>(() => {}))
    .mockReturnValueOnce(held)
  vi.stubGlobal('fetch', fetch)
  const view = viewport()
  const { rerender } = renderHook(({ revision, requestId }) =>
    useConversationHistory({ origin, ready: true, active: true, revision, requestId }, view),
    { initialProps: { revision: '1', requestId: 'initial' } })
  rerender({ revision: '2', requestId: 'initial' })
  rerender({ revision: '3', requestId: 'initial' })
  expect(fetch).toHaveBeenCalledTimes(1)
  await act(async () => { deliver(Response.json(firstPage)); await held })
  expect(fetch).toHaveBeenCalledTimes(2)
  const signal = fetch.mock.calls[1]![1].signal!
  expect(signal.aborted).toBe(false)
  rerender({ revision: '4', requestId: 'replacement' })
  expect(signal.aborted).toBe(true)
  expect(fetch).toHaveBeenCalledTimes(3)
})
