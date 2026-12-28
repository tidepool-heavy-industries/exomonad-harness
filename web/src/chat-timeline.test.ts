import { describe, expect, it } from 'vitest'
import { boundEntries, mergeEntries, operationKey, projectTimeline, type ChatTool, type MessageEntry } from './chat-timeline'
import type { LiveOutput } from './live-output'
const origin = { run: 'r', nativeActor: '1', incarnation: '2' }
const modelOrigin = { kind: 'embedded' as const, run: 'r', actor: '/worker', incarnation: 'two' }
const hash = 'a'.repeat(64)
const tool = (request: string, incarnation = 'two'): ChatTool => ({ operation: { origin: { ...modelOrigin, incarnation }, request, call: 'reused-call' }, invocation: { request, position: '0', hash } })
const message = (sequence: number, requestId: string, item: MessageEntry['item'], ownership?: ChatTool): MessageEntry => ({ kind: 'message', sequence: String(sequence), requestId, position: '0', hash, item, tool: ownership ?? null, providerItemId: null, inputOperation: null })
const call = (sequence: number, requestId: string, ownership?: ChatTool) => message(sequence, requestId, { type: 'custom_tool_call', name: 'run', call_id: 'reused-call', input: 'exact input' }, ownership)
const result = (sequence: number, requestId: string, ownership?: ChatTool) => message(sequence, requestId, { type: 'custom_tool_call_output', call_id: 'reused-call', output: 'exact result' }, ownership)
const live: LiveOutput = { origin: modelOrigin, requestId: 'request', itemId: 'provider-item', channel: 'assistant', index: '0', text: 'partial', overflow: false, streaming: true, version: '1', committedHash: null }

describe('timeline projection evidence', () => {
  it('orders exact decimal publication references above the JavaScript safe integer boundary', () => {
    const a = { ...message(1, 'request', { type: 'message' }), sequence: '9007199254740993' }
    const b = { ...a, sequence: '9007199254740994' }
    const earlier = { ...a, sequence: '9007199254740992' }
    expect(mergeEntries([b, a], [earlier]).map(entry => entry.sequence)).toEqual([earlier.sequence, a.sequence, b.sequence])
    expect(new Set(projectTimeline(origin, [earlier, a, b], []).rows.map(row => row.key)).size).toBe(3)
  })
  it('bounds both rendered entries and retained encoded bytes without changing publication order', () => {
    const many = Array.from({ length: 800 }, (_, index) => message(index + 1, 'request', { type: 'message', content: 'same' }))
    expect(boundEntries(many, 'latest').entries.map(entry => entry.sequence)).toEqual(Array.from({ length: 400 }, (_, index) => String(index + 401)))
    expect(boundEntries(many, 'oldest').entries.map(entry => entry.sequence)).toEqual(Array.from({ length: 400 }, (_, index) => String(index + 1)))
    const large = many.slice(0, 20).map(entry => ({ ...entry, item: { content: 'x'.repeat(250_000) } }))
    const bounded = boundEntries(large, 'latest')
    expect(bounded.trimmed).toBe(true)
    expect(bounded.entries.length).toBeLessThan(20)
    expect(bounded.entries.reduce((bytes, entry) => bytes + new TextEncoder().encode(JSON.stringify(entry)).length, 0)).toBeLessThanOrEqual(2 * 1024 * 1024)
  })
  it('keeps async publication chronology while joining exact issued activity', () => {
    const issued = tool('issuance')
    const entries = [call(1, 'issuance', issued), message(2, 'other', { type: 'message', role: 'assistant', content: 'interleaved' }), result(3, 'claimant', issued)]
    const rows = projectTimeline(origin, entries, [], modelOrigin).rows
    expect(rows.map(row => row.kind)).toEqual(['activity', 'entry', 'result'])
    expect(rows[0]).toMatchObject({ results: [{ key: rows[2]!.key, entry: entries[2] }] })
    expect(rows[2]).toMatchObject({ invocationKey: rows[0]!.key, invocation: entries[0] })
    expect(rows.map(row => 'entry' in row ? row.entry.sequence : null)).toEqual(['1', '2', '3'])
  })
  it('does not attach an unloaded or historical unbound result by wire call ID or hash', () => {
    const rows = projectTimeline(origin, [call(1, 'first', tool('first')), result(2, 'second', tool('second')), result(3, 'legacy')], []).rows
    expect(rows[0]).toMatchObject({ results: [] })
    expect(rows[1]).toMatchObject({ invocationKey: undefined })
    expect(rows[2]).toMatchObject({ invocationKey: undefined })
  })
  it('requires the exact invocation proof and refuses to choose between repeated input occurrences', () => {
    const issued = tool('issuance')
    const input = call(1, 'issuance', issued)
    const exact = result(2, 'claimant', issued)
    const wrongHash = result(3, 'claimant', { ...issued, invocation: { ...issued.invocation, hash: 'b'.repeat(64) } })
    const wrongPosition = result(4, 'claimant', { ...issued, invocation: { ...issued.invocation, position: '1' } })
    const rows = projectTimeline(origin, [input, exact, wrongHash, wrongPosition], [], modelOrigin).rows
    expect(rows[0]).toMatchObject({ results: [{ key: rows[1]!.key, entry: exact }] })
    expect(rows.slice(2)).toMatchObject([{ invocationKey: undefined }, { invocationKey: undefined }])
    const repeated = projectTimeline(origin, [input, { ...input, sequence: '5' }, exact], [], modelOrigin).rows
    expect(repeated).toMatchObject([{ results: [] }, { results: [] }, { invocationKey: undefined }])
  })
  it('keeps one stable root from streaming through final history and live eviction', () => {
    const streamed = projectTimeline(origin, [], [live], modelOrigin).rows
    const final = { ...message(4, 'request', { type: 'message', id: 'provider-item', role: 'assistant', content: 'completed' }), providerItemId: 'provider-item' }
    const joined = projectTimeline(origin, [final], [{ ...live, streaming: false, committedHash: hash }], modelOrigin).rows
    const evicted = projectTimeline(origin, [final], [], modelOrigin).rows
    expect(joined).toHaveLength(1)
    expect(streamed[0]!.key).toBe(joined[0]!.key)
    expect(joined[0]!.key).toBe(evicted[0]!.key)
  })
  it('places committed previews from a partial first request before its retained successor', () => {
    const partial = message(40, 'partial', { type: 'message', role: 'assistant', content: 'Visible end of the first request' })
    const separate = message(41, 'separate', { type: 'message', role: 'assistant', content: 'Unrelated publication' })
    const latest = message(42, 'latest', { type: 'message', role: 'assistant', content: 'Newest retained reply' })
    const committed = { ...live, requestId: 'partial', streaming: false, committedHash: hash }
    const incomplete = { ...live, requestId: 'partial', itemId: 'incomplete' }
    const requests = new Map([['latest', { parentId: 'bridge' }], ['bridge', { parentId: 'partial' }]])
    const rows = projectTimeline(origin, [partial, separate, latest], [committed, incomplete], modelOrigin, requests).rows
    expect(rows.map(row => row.kind === 'live' ? row.live[0] : row.entry)).toEqual([partial, separate, committed, latest, incomplete])
  })
  it('does not consume a preview for raw IDs without exact provider occurrence evidence', () => {
    for (const role of ['user', 'assistant']) {
      const unissued = message(1, 'request', { type: 'message', id: 'provider-item', role, content: 'unissued same ID' })
      const unknown = projectTimeline(origin, [unissued], [live], modelOrigin).rows
      expect(unknown.map(row => row.kind)).toEqual(['entry', 'live'])
      expect(unknown[0]!.key).not.toBe(unknown[1]!.key)
      const issued = { ...message(2, 'request', { type: 'message', id: 'provider-item', role: 'assistant', content: 'issued final' }), providerItemId: 'provider-item' }
      const final = projectTimeline(origin, [unissued, issued], [live], modelOrigin).rows
      expect(final.map(row => row.kind)).toEqual(['entry', 'entry'])
      expect(final[1]!.key).toBe(unknown[1]!.key)
    }
  })
  it('refuses streaming links without the exact model origin and never deduplicates by hash', () => {
    const final = message(4, 'request', { type: 'message', role: 'assistant', content: 'partial' })
    expect(projectTimeline(origin, [final], [{ ...live, committedHash: hash }], modelOrigin).rows).toHaveLength(2)
    const withId = { ...final, providerItemId: 'provider-item', item: { type: 'message', id: 'provider-item' } }
    expect(projectTimeline(origin, [withId], [live]).rows).toHaveLength(1)
    expect(projectTimeline(origin, [withId, { ...withId, sequence: '5', position: '1' }], [live], modelOrigin).rows).toHaveLength(3)
    expect(projectTimeline(origin, [withId], [{ ...live, origin: { ...modelOrigin, incarnation: 'old' } }], modelOrigin).rows).toHaveLength(1)
  })
  it('exhaustively separates equal bytes across issuances, incarnations and page histories', () => {
    for (const requestA of ['a', 'b']) for (const requestB of ['a', 'b']) for (const incarnationA of ['one', 'two']) for (const incarnationB of ['one', 'two']) {
      const a = tool(requestA, incarnationA), b = tool(requestB, incarnationB)
      const invocation = call(1, requestA, a), output = result(4, 'claimant', b)
      const unrelated = message(2, 'other', { type: 'message', content: 'equal bytes', id: 'different' })
      for (const history of [[invocation, unrelated], [unrelated, invocation], [invocation, invocation, unrelated]]) {
        const merged = mergeEntries(history, [output])
        const rows = projectTimeline(origin, merged, []).rows
        const activity = rows.find(row => row.kind === 'activity')!
        expect(activity.kind === 'activity' ? activity.results.length : -1).toBe(operationKey(a.operation) === operationKey(b.operation) ? 1 : 0)
        expect(merged.map(entry => entry.sequence)).toEqual(['1', '2', '4'])
        expect(new Set(rows.map(row => row.key)).size).toBe(rows.length)
      }
    }
  })
})
