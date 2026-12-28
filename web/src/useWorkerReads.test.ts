import { renderHook } from '@testing-library/react'
import { expect, it } from 'vitest'
import { createViewProjector } from './integration'
import { type OutputUpdate } from './live-output'
import { applyStateEvent, normalizeSnapshot, type SequencedEvent } from './protocol'
import { useWorkerReads } from './useWorkerReads'

const selected = { run: 'run', actor: '/root', incarnation: 'first' }
const successor = { ...selected, incarnation: 'second' }
const displayOrigin = { run: selected.run, nativeActor: '3', incarnation: '1' }
const delta: OutputUpdate = { origin: { kind: 'embedded', ...selected }, requestId: 'request', itemId: 'answer',
  channel: 'assistant', index: '0', text: 'foreground ', version: '1', overflow: false }

it('keeps selected transcript inputs stable through unrelated events and projects a selected change', () => {
  let state = normalizeSnapshot({ seq: '0', conversations: [], requests: [{ id: 'request', conversationId: 'foreground',
    parentId: null, createdAtMs: null, endedAtMs: null, state: 'running', failure: null }],
    jobs: [{ id: 'job', conversationId: 'foreground', state: 'running', startedAtMs: null, endedAtMs: null }],
    envelopes: [] })
  const project = createViewProjector()
  function apply(seq: string, event: SequencedEvent['event']) {
    const applied = applyStateEvent(state, { seq, event })
    if (applied.kind !== 'applied') throw new Error('fixture out of sequence')
    state = applied.state
    return project(state)
  }
  const original = apply('1', { kind: 'model.output.delta', value: delta })
  const { result, rerender } = renderHook(data => useWorkerReads(data, selected, 'foreground', displayOrigin), { initialProps: original })
  expect(result.current.liveOutput.map(item => item.text)).toEqual(['foreground '])
  expect(result.current.jobs.map(item => item.id)).toEqual(['job'])
  const before = result.current
  const other = apply('2', { kind: 'model.output.delta', value: { ...delta, origin: { kind: 'embedded', ...successor }, text: 'elsewhere' } })
  expect(other.liveOutput).toHaveLength(2)
  expect(other.actorOutputRevisions).toBe(original.actorOutputRevisions)
  expect(other.historyRevisions).toBe(original.historyRevisions)
  rerender(other)
  rerender(apply('3', { kind: 'job.upsert', value: { id: 'other', conversationId: 'elsewhere',
    state: 'running', startedAtMs: null, endedAtMs: null } }))
  expect(result.current.liveOutput).toBe(before.liveOutput)
  expect(result.current.jobs).toBe(before.jobs)
  expect(result.current.conversationRequests).toBe(before.conversationRequests)
  expect(result.current.requests).toBe(before.requests)
  expect(result.current.historyRevisions).toBe(before.historyRevisions)
  rerender(apply('4', { kind: 'model.output.delta', value: { ...delta, text: 'changed', version: '4' } }))
  expect(result.current.liveOutput).not.toBe(before.liveOutput)
  expect(result.current.liveOutput.map(item => item.text)).toEqual(['foreground changed'])
})
