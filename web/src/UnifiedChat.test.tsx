import { createRef } from 'react'
import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import UnifiedChat, { decodeUnifiedPage } from './UnifiedChat'
import { clearConversationViewportRetention } from './useConversationViewport'
import { clearMountedFormDrafts } from './MountedForm'
import type { LiveOutput } from './live-output'

afterEach(() => { vi.restoreAllMocks(); vi.unstubAllGlobals(); clearMountedFormDrafts(); clearConversationViewportRetention() })

describe('unified conversation pages', () => {
  const origin = { run: 'r', nativeActor: '3', incarnation: '1' }
  it('keeps older committed previews ahead of the cold history page and current streaming output', async () => {
    const modelOrigin = { kind: 'embedded' as const, run: 'r', actor: '/worker', incarnation: 'one' }
    const hash = 'a'.repeat(64)
    const preview = (requestId: string, itemId: string, text: string, committed: boolean): LiveOutput => ({
      origin: modelOrigin, requestId, itemId, text, channel: 'assistant', index: '0', version: '1',
      overflow: false, streaming: !committed, committedHash: committed ? hash : null,
    })
    const liveOutput = [preview('old', 'old-item', 'Older committed preview', true),
      preview('old', 'unfinished-item', 'Incomplete ancestor preview', false),
      preview('recent', 'other-item', 'Unmatched retained-request preview', true),
      preview('unknown', 'unknown-item', 'Unplaced committed preview', true),
      preview('head', 'head-item', 'Current streaming preview', false)]
    const retained = (sequence: number, requestId: string, text: string, id: string) => ({
      kind: 'message', sequence: String(sequence), requestId, position: '0', hash, providerItemId: id,
      tool: null, inputOperation: null, item: { type: 'message', role: 'assistant', id, content: text },
    })
    const entries = Array.from({ length: 50 }, (_, index) => retained(index + 2, 'recent', `Retained reply ${index + 1}`, `item-${index}`))
    const requests = new Map([
      ['old', { id: 'old', parentId: null, state: 'completed' }],
      ['gap', { id: 'gap', parentId: 'old', state: 'completed' }],
      ['recent', { id: 'recent', parentId: 'gap', state: 'completed' }],
      ['head', { id: 'head', parentId: 'recent', state: 'running' }],
    ])
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
      const before = new URL(String(input), 'http://localhost').searchParams.get('before')
      return new Response(JSON.stringify({ origin, cutoverSequence: '0', legacyHistory: false, nextAfter: null,
        entries: before ? [retained(1, 'old', 'Older durable reply', 'old-item')] : entries, previousBefore: before ? null : '2' }))
    }))
    render(<UnifiedChat origin={origin} modelOrigin={modelOrigin} requestId="head" requests={requests}
      liveOutput={liveOutput} ready active={false} />)

    const firstRetained = await screen.findByText('Retained reply 1')
    const latestRetained = screen.getByText('Retained reply 50')
    const isBefore = (first: Element, second: Element) => Boolean(first.compareDocumentPosition(second) & Node.DOCUMENT_POSITION_FOLLOWING)
    expect(isBefore(screen.getByText('Older committed preview'), firstRetained)).toBe(true)
    expect(isBefore(latestRetained, screen.getByText('Incomplete ancestor preview'))).toBe(true)
    expect(isBefore(latestRetained, screen.getByText('Unmatched retained-request preview'))).toBe(true)
    expect(isBefore(latestRetained, screen.getByText('Unplaced committed preview'))).toBe(true)
    expect(isBefore(latestRetained, screen.getByText('Current streaming preview'))).toBe(true)

    fireEvent.click(screen.getByRole('button', { name: 'Load older messages' }))
    expect(isBefore(await screen.findByText('Older durable reply'), firstRetained)).toBe(true)
    expect(screen.queryByText('Older committed preview')).toBeNull()
    expect(screen.getByText('Current streaming preview')).toBeVisible()
  })

  it('clears the pending form indicator from the HTTP response and does not regress on a stale history refresh', async () => {
    const form = { sequence: '1', revisionSequence: '1', opening: { origin, mountId: 'response', execution: { kind: 'actor_program' }, conversation: null,
      form: { version: 1, root: { kind: 'text', id: 'name', label: 'Project', initial: null } } }, state: 'open', attemptId: null, draft: null, errors: [], answer: null }
    const page = { origin, entries: [{ sequence: '1', kind: 'form', form }], cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: null }
    vi.stubGlobal('fetch', vi.fn(async (url: string) => new Response(JSON.stringify(url.includes('/submit')
      ? { ...form, revisionSequence: '2', state: 'submitted', draft: { name: 'Harness' } } : page))))
    render(<UnifiedChat origin={origin} ready active />)
    await screen.findByRole('navigation', { name: 'Pending responses' })
    fireEvent.change(screen.getByLabelText('Project'), { target: { value: 'Harness' } })
    fireEvent.click(screen.getByRole('button', { name: 'Submit' }))
    await waitFor(() => expect(screen.queryByRole('navigation', { name: 'Pending responses' })).toBeNull())
    expect(screen.getByText('Harness')).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: 'Refresh conversation' }))
    await waitFor(() => expect(fetch).toHaveBeenCalledTimes(3))
    expect(screen.queryByRole('button', { name: 'Submit' })).toBeNull()
    expect(screen.queryByRole('navigation', { name: 'Pending responses' })).toBeNull()
  })

  it('keeps tool input visible and execution disclosure open when a preview becomes retained history', async () => {
    const modelOrigin = { kind: 'embedded' as const, run: 'r', actor: '/worker', incarnation: 'one' }
    const live = { origin: modelOrigin, requestId: 'req', itemId: 'cell', channel: 'tool_input' as const, toolName: 'haskell', index: '0', text: 'observe value', streaming: true, version: '1', overflow: false, committedHash: null }
    let entries: unknown[] = []
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ origin, entries, cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: null }))))
    const mounted = render(<UnifiedChat origin={origin} modelOrigin={modelOrigin} ready active={false} liveOutput={[live]} />)
    const cell = await screen.findByRole('region', { name: 'haskell tool call' })
    expect(cell).toBeVisible()
    expect(screen.getByLabelText('Input')).toHaveTextContent('observe value')
    expect(screen.queryByLabelText('Tool activity group')).toBeNull()
    const disclosure = screen.getByText('Cell details').closest('details')!
    disclosure.open = true; fireEvent(disclosure, new Event('toggle'))
    const hash = 'a'.repeat(64)
    entries = [{ sequence: '2', kind: 'message', requestId: 'req', position: '0', hash, providerItemId: 'cell', inputOperation: null,
      tool: { operation: { origin: modelOrigin, request: 'req', call: 'call' }, invocation: { request: 'req', position: '0', hash } },
      item: { type: 'custom_tool_call', id: 'cell', name: 'haskell', call_id: 'call', input: 'observe value' } }]
    mounted.rerender(<UnifiedChat origin={origin} revision="2" modelOrigin={modelOrigin} ready active={false} liveOutput={[live]} />)
    await screen.findByRole('heading', { name: 'Haskell' })
    expect(screen.getByLabelText('Input')).toBeVisible()
    expect(screen.getByLabelText('Input').textContent).toBe('observe value')
    expect(screen.getByText('Cell details').closest('details')).toHaveAttribute('open')
    expect(screen.getByText('No result loaded')).toBeVisible()
    expect(screen.getByRole('region', { name: 'haskell tool call' })).toBe(cell)
    expect(screen.queryByText('Running')).toBeNull()
    const jobs = [
      { id: 'unrelated', nodeId: 'worker', kind: 'job' as const, label: 'job', state: 'running', requestId: 'other-request', callId: 'call' },
      { id: 'owned', nodeId: 'worker', kind: 'job' as const, label: 'job', state: 'settled', requestId: 'req', callId: 'call', startedAtMs: 1000, endedAtMs: 2500 },
    ]
    mounted.rerender(<UnifiedChat origin={origin} revision="2" modelOrigin={modelOrigin} ready active={false} liveOutput={[live]} jobs={jobs} />)
    expect(screen.getByText(/Host duration: 1.5 s/)).toBeVisible()
    expect(screen.queryByText(/Tool running/)).toBeNull()
  })
  it('retains cell evidence and result disclosure when older notebook entries are prepended', async () => {
    const height = vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(312)
    const scroll = vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get').mockReturnValue(600)
    const modelOrigin = { kind: 'embedded' as const, run: 'r', actor: '/worker', incarnation: 'one' }
    const tool = (sequence: string) => ({ sequence, kind: 'message', requestId: 'req', position: sequence, hash: 'a'.repeat(64), providerItemId: null, inputOperation: null,
      tool: { operation: { origin: modelOrigin, request: 'req', call: sequence }, invocation: { request: 'req', position: sequence, hash: 'a'.repeat(64) } },
      item: { type: 'custom_tool_call', name: 'haskell', call_id: sequence, input: `observe value${sequence}` } })
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
      const older = new URL(String(input), 'http://localhost').searchParams.has('before')
      return new Response(JSON.stringify({ origin, entries: older ? [tool('1')] : [tool('2'), { ...tool('2'), sequence: '3', item: { type: 'custom_tool_call_output', call_id: '2', output: 'Long retained result\n'.repeat(100) } }], cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: older ? null : '2' }))
    }))
    render(<UnifiedChat origin={origin} modelOrigin={modelOrigin} ready active={false} />)
    await screen.findByRole('heading', { name: 'Haskell' })
    const evidence = screen.getByText('Cell details').closest('details')!
    evidence.open = true; fireEvent(evidence, new Event('toggle'))
    fireEvent.click(screen.getByRole('button', { name: 'Expand Result 3' }))
    fireEvent.click(screen.getByRole('button', { name: 'Load older messages' }))
    await waitFor(() => expect(screen.getAllByRole('heading', { name: 'Haskell' })).toHaveLength(2))
    const retained = screen.getAllByText('Cell details')[1]!.closest('details')!
    expect(retained).toHaveAttribute('open')
    expect(screen.getAllByLabelText('Input')[1]).toBeVisible()
    expect(screen.getByRole('button', { name: 'Collapse Result 3' })).toHaveAttribute('aria-expanded', 'true')
    height.mockRestore(); scroll.mockRestore()
  })
  it.each([
    ['plain', true], ['binding', true], ['repeated', true], ['warning only', false], ['pruned', false],
    ['ambiguous output', false], ['duplicate claim', false], ['rich', false], ['unavailable', false],
    ['expansion', false], ['rejected', false], ['wrong execution', false], ['wrong text', false], ['substring', false],
  ] as const)('moves only receipt-linked duplicate displays inside cell details (%s)', async (scenario, fold) => {
    const modelOrigin = { kind: 'embedded' as const, run: 'r', actor: '/worker', incarnation: 'one' }
    const hash = 'a'.repeat(64)
    const operation = { origin: modelOrigin, request: 'cell-request', call: 'cell' }
    const tool = { operation, invocation: { request: operation.request, position: '0', hash } }
    const message = { kind: 'message', requestId: operation.request, hash, position: '0', providerItemId: null, inputOperation: null, tool }
    const call = { ...message, sequence: '1', item: { type: 'custom_tool_call', name: 'haskell', call_id: 'cell', input: 'display (2 + 2)' } }
    const multiple = scenario === 'repeated' || scenario === 'ambiguous output'
    const bindings = scenario === 'binding' ? ['x'] : []
    const output = scenario === 'warning only' ? '' : scenario === 'repeated' || scenario === 'duplicate claim' ? '4\n4'
      : scenario === 'substring' ? '14' : '4'
    const warnings = scenario === 'warning only' ? ['4'] : []
    function display(sequence: number) {
      const execution = { kind: 'notebook', execution: 'exact-execution', inputUnitIndex: '0', effectOrdinal: String(sequence) }
      const page = { text: scenario === 'wrong text' ? 'other value' : '4', unavailable: scenario === 'unavailable',
        expansions: scenario === 'expansion' ? [['11', 'more']] : [], view: scenario === 'rich' ? { kind: 'text', text: 'Rich detail' } : undefined }
      return { kind: 'output', sequence: String(sequence), output: { reference: { origin, sequence: String(sequence) }, emission: {
        origin, id: { displaySlot: String(sequence), pageOrdinal: '0' }, execution, conversation: modelOrigin, page,
      } } }
    }
    function evidence(sequence: number) {
      const identity = [3, 1, sequence]
      const output = { run: 'r', sequence }
      return { disposition: scenario === 'rejected' ? 'rejected' : 'committed',
        id: { execution: scenario === 'wrong execution' ? 'wrong' : 'exact-execution', inputUnitIndex: 0, effectOrdinal: sequence },
        display: { identity, output, text: '4' },
        displayPublication: { status: 'published', output, publication: { display: identity, pageOrdinal: 0 } } }
    }
    const operations = [evidence(2)]
    if (multiple) operations.push(evidence(3))
    if (scenario === 'duplicate claim') operations.push(evidence(2))
    const canonical = { nativeResult: { version: 1, kind: 'workbench', presentation: 'notebook_v1',
      operation: { origin: modelOrigin, request_id: operation.request, call_id: 'cell' },
      body: { status: 'committed', publication: { status: 'published', bindings }, items: [
        { index: 0, status: 'committed', presentation: { status: 'notebook', output }, operations, warnings,
          afterTool: scenario === 'pruned' ? { annotation: { kind: 'pruned' } } : undefined },
      ] },
    } }
    const modelItem = { type: 'custom_tool_call_output', call_id: 'cell', output: scenario === 'binding' ? 'Published x\n4' : output || '4' }
    const result = { ...message, sequence: '9', item: { ...modelItem, output: JSON.stringify(canonical) }, modelItem }
    const entries = [call, display(2), display(3), result]
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({
      origin, entries, cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: null,
    }))))
    const { container } = render(<UnifiedChat origin={origin} modelOrigin={modelOrigin} ready active={false} />)
    const cell = await screen.findByRole('region', { name: 'haskell tool call' })
    expect(screen.getByLabelText('Result 9').textContent).toBe(modelItem.output)
    expect(screen.queryAllByRole('heading', { name: 'Displayed values' })).toHaveLength(!fold ? 2 : multiple ? 0 : 1)
    if (scenario === 'rich') expect(screen.getAllByText('Rich detail')).toHaveLength(2)
    if (scenario === 'expansion') expect(screen.getAllByRole('button', { name: 'Show more' })).toHaveLength(2)
    if (!fold) {
      expect(container.querySelector('[data-sequence="2"]')).toBeVisible()
      return
    }
    expect(container.querySelector('[data-sequence="2"]')).toBeNull()
    const details = screen.getByText('Cell details').closest('details')!
    expect(details).not.toHaveAttribute('open')
    details.open = true
    fireEvent(details, new Event('toggle'))
    const publication = cell.querySelector('[data-sequence="2"]')
    expect(publication).toHaveTextContent('Sequence 2')
    expect(publication).toHaveAttribute('data-timeline-key')
  })

  it('shows the exact notebook result once and keeps its publication key when it moves into the cell', async () => {
    const modelOrigin = { kind: 'embedded' as const, run: 'r', actor: '/worker', incarnation: 'one' }
    const hash = 'a'.repeat(64)
    const operation = { origin: modelOrigin, request: 'cell-request', call: 'cell' }
    const tool = { operation, invocation: { request: operation.request, position: '0', hash } }
    const base = { kind: 'message' as const, hash, position: '0', providerItemId: null, inputOperation: null }
    const call = { ...base, sequence: '1', requestId: operation.request, tool,
      item: { type: 'function_call', name: 'haskell_sync', call_id: operation.call, arguments: { source: 'display (2 + 2)' } } }
    const message = { ...base, sequence: '2', requestId: 'introduce', tool: null,
      item: { type: 'message', role: 'assistant', content: 'The result is next.' } }
    const result = { ...base, sequence: '3', requestId: 'claimant', tool,
      item: { type: 'function_call_output', call_id: operation.call, output: 'private retained evidence' },
      modelItem: { type: 'function_call_output', call_id: operation.call, output: '4' } }
    const unrelated = { ...result, sequence: '4', tool: { ...tool, invocation: { ...tool.invocation, position: '1' } },
      item: { ...result.item, output: 'Other result' }, modelItem: undefined }
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({
      origin, entries: [call, message, result, unrelated], cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: null,
    }))))
    render(<UnifiedChat origin={origin} modelOrigin={modelOrigin} ready active={false} />)
    const cell = await screen.findByRole('region', { name: 'haskell_sync tool call' })
    expect(screen.getByLabelText('Input')).toHaveTextContent('display (2 + 2)')
    expect(screen.getAllByText('4', { exact: true })).toHaveLength(1)
    const output = screen.getByLabelText('Result 3').closest<HTMLElement>('[data-sequence="3"]')!
    expect(cell).toContainElement(output)
    expect(output).toHaveAttribute('data-timeline-key')
    expect(cell).not.toHaveTextContent('private retained evidence')
    expect(screen.getByText('The result is next.')).toBeVisible()
    const group = screen.getByLabelText('Tool activity group') as HTMLDetailsElement
    expect(group).not.toHaveAttribute('open')
    expect(screen.queryByText('Other result')).toBeNull()
    group.open = true
    fireEvent(group, new Event('toggle'))
    expect(screen.getByText('Other result')).toBeVisible()
    expect(cell).not.toHaveTextContent('Other result')
  })
  it('preserves server sequence order and rejects timestamp shaped alternatives', () => {
    const page = { origin, cutoverSequence: '4', legacyHistory: true, entries: [
      { sequence: '4', kind: 'message', requestId: 'req', position: '0', hash: 'a'.repeat(64), tool: null, providerItemId: null, inputOperation: null, item: { type: 'message' } },
      { sequence: '5', kind: 'output', output: { reference: { origin, sequence: '5' }, emission: { origin, id: { displaySlot: '1', pageOrdinal: '1' }, execution: { kind: 'actor_program' }, conversation: null, page: { text: 'value', expansions: [], unavailable: false } } } },
    ], nextAfter: null, previousBefore: null }
    expect(decodeUnifiedPage(page, origin, '0').entries.map(entry => entry.sequence)).toEqual(['4', '5'])
    expect(() => decodeUnifiedPage({ ...page, entries: [...page.entries].reverse() }, origin, '0')).toThrow(/sequence/)
    expect(decodeUnifiedPage({ ...page, nextAfter: '5' }, origin, '0').nextAfter).toBe('5')
    expect(() => decodeUnifiedPage({ ...page, nextAfter: '6' }, origin, '0')).toThrow(/cursor/)
  })
  it('starts at latest and prepends older entries using the exact server cursor', async () => {
    const latest = { origin, cutoverSequence: '0', legacyHistory: false, entries: [
      { sequence: '20', kind: 'message', requestId: 'req', position: '1', hash: '2'.repeat(64), tool: null, providerItemId: null, inputOperation: null, item: { type: 'message', role: 'assistant', content: 'Latest page' } },
    ], nextAfter: null, previousBefore: '20' }
    const older = { origin, cutoverSequence: '0', legacyHistory: false, entries: [
      { sequence: '10', kind: 'message', requestId: 'req', position: '0', hash: '1'.repeat(64), tool: null, providerItemId: null, inputOperation: null, item: { type: 'message', role: 'assistant', content: 'Older page' } },
    ], nextAfter: null, previousBefore: null }
    const fetchMock = vi.fn(async (input: RequestInfo | URL) => {
      const before = new URL(String(input), 'http://localhost').searchParams.get('before')
      return new Response(JSON.stringify(before === '20' ? older : latest), { status: 200 })
    })
    vi.stubGlobal('fetch', fetchMock)
    render(<UnifiedChat origin={origin} ready active={false} />)
    await screen.findByText('Latest page')
    expect(new URL(String(fetchMock.mock.calls[0]![0]), 'http://localhost').searchParams.has('after')).toBe(false)
    expect(fetchMock).toHaveBeenCalledTimes(1)
    fireEvent.click(screen.getByRole('button', { name: 'Load older messages' }))
    await screen.findByText('Older page')
    expect(screen.getByText('Latest page')).toBeVisible()
    expect(fetchMock.mock.calls.some(([input]) => new URL(String(input), 'http://localhost').searchParams.get('before') === '20')).toBe(true)
    expect([...screen.getByRole('list', { name: 'Conversation entries' }).children].map(item => item.getAttribute('data-sequence'))).toEqual(['10', '20'])
  })
  it('rejects backward cursors outside the returned page or entries crossing the boundary', () => {
    const page = { origin, cutoverSequence: '0', legacyHistory: false, entries: [
      { sequence: '10', kind: 'message', requestId: 'req', position: '0', hash: 'a'.repeat(64), tool: null, providerItemId: null, inputOperation: null, item: { type: 'message' } },
    ], nextAfter: null, previousBefore: '10' }
    expect(decodeUnifiedPage(page, origin, { before: '20' }).previousBefore).toBe('10')
    expect(() => decodeUnifiedPage({ ...page, previousBefore: '9' }, origin, { before: '20' })).toThrow(/cursor/)
    expect(() => decodeUnifiedPage(page, origin, { before: '10' })).toThrow(/sequence/)
    expect(() => decodeUnifiedPage({ ...page, previousBefore: null, origin: { ...origin, incarnation: '2' } }, origin, {})).toThrow(/invalid page/)
  })
  it('retains exact before cursors above 2^53 and refuses numeric wire substitutes', () => {
    const page = { origin, cutoverSequence: '0', legacyHistory: false, entries: [
      { sequence: '9007199254740993', kind: 'message', requestId: 'req', position: '0', hash: 'a'.repeat(64), item: { type: 'message' }, tool: null, providerItemId: null, inputOperation: null },
    ], nextAfter: null, previousBefore: '9007199254740993' }
    expect(decodeUnifiedPage(page, origin, { before: '9007199254740994' }).previousBefore).toBe('9007199254740993')
    expect(() => decodeUnifiedPage({ ...page, previousBefore: 9007199254740992 }, origin, {})).toThrow(/invalid page/)
    expect(() => decodeUnifiedPage({ ...page, previousBefore: undefined }, origin, '0')).toThrow(/invalid page/)
    expect(() => decodeUnifiedPage({ ...page, nextAfter: undefined }, origin, '0')).toThrow(/invalid page/)
  })
  it('rejects an inconsistent provider identity while retaining historical unknown provenance', () => {
    const entry = { sequence: '1', kind: 'message', requestId: 'request', position: '0', hash: 'a'.repeat(64), tool: null, inputOperation: null, providerItemId: null, item: { type: 'message', id: 'raw-id' } }
    const page = { origin, cutoverSequence: '0', legacyHistory: false, entries: [entry], nextAfter: null, previousBefore: null }
    expect(decodeUnifiedPage(page, origin, {}).entries).toHaveLength(1)
    expect(() => decodeUnifiedPage({ ...page, entries: [{ ...entry, providerItemId: 'different-id' }] }, origin, {})).toThrow(/provider identity/)
    expect(() => decodeUnifiedPage({ ...page, entries: [{ ...entry, providerItemId: '' }] }, origin, {})).toThrow()
  })
  it('does not render unassociated live output when the exact model origin is absent', () => {
    render(<UnifiedChat origin={origin} ready={false} active={false} liveOutput={[
      { origin: { kind: 'embedded', run: 'r', actor: '/different', incarnation: 'one' }, requestId: 'other', itemId: 'other', channel: 'assistant', index: '0', version: '1', text: 'unrelated actor output', overflow: false, streaming: true, committedHash: null },
    ]} />)
    expect(screen.queryByText('unrelated actor output')).toBeNull()
    expect(screen.getByText('Live output is unavailable for this actor.')).toBeVisible()
  })
  it('keeps the streaming element through final fetch and live snapshot eviction', async () => {
    const modelOrigin = { kind: 'embedded' as const, run: 'r', actor: '/worker', incarnation: 'one' }
    const live = { origin: modelOrigin, requestId: 'req', itemId: 'id', channel: 'assistant' as const, index: '0', text: 'partial text', streaming: true, version: '1', overflow: false, committedHash: null }
    let entries: unknown[] = []
    vi.stubGlobal('fetch', vi.fn(async () => new Response(JSON.stringify({ origin, entries, cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: null }))))
    const mounted = render(<UnifiedChat origin={origin} requestId="req" modelOrigin={modelOrigin} ready active={false} liveOutput={[live]} />)
    const partial = await screen.findByText('partial text')
    const row = partial.closest('[data-timeline-key]')
    entries = [{ sequence: '5', kind: 'message', requestId: 'req', position: '0', hash: 'a'.repeat(64), tool: null, providerItemId: 'id', inputOperation: null, item: { type: 'message', id: 'id', role: 'assistant', content: 'final text' } }]
    mounted.rerender(<UnifiedChat origin={origin} requestId="req" revision="5" modelOrigin={modelOrigin} ready active={false} liveOutput={[{ ...live, streaming: false, committedHash: 'a'.repeat(64) }]} />)
    expect((await screen.findByText('final text')).closest('[data-timeline-key]')).toBe(row)
    expect(screen.queryByText('partial text')).toBeNull()
    mounted.rerender(<UnifiedChat origin={origin} requestId="req" revision="5" modelOrigin={modelOrigin} ready active={false} liveOutput={[]} />)
    expect(screen.getByText('final text').closest('[data-timeline-key]')).toBe(row)
  })
  it('does not resurrect a finalized partial preview when the bounded history window evicts its final row', async () => {
    const modelOrigin = { kind: 'embedded' as const, run: 'r', actor: '/worker', incarnation: 'one' }
    const live = { origin: modelOrigin, requestId: 'req', itemId: 'final-item', channel: 'assistant' as const, index: '0', text: 'partial already finalized', streaming: false, version: '1', overflow: false, committedHash: 'a'.repeat(64) }
    const all = Array.from({ length: 9 }, (_, index) => ({ sequence: String(index + 1), kind: 'message', requestId: 'req', position: String(index), hash: 'a'.repeat(64), tool: null, providerItemId: index === 8 ? 'final-item' : null, inputOperation: null,
      item: { type: 'message', role: 'assistant', content: `message ${index + 1}`, retained_metadata: 'x'.repeat(249_950), ...(index === 8 ? { id: 'final-item' } : {}) } }))
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
      const before = new URL(String(input), 'http://localhost').searchParams.get('before')
      const available = all.filter(entry => before === null || BigInt(entry.sequence) < BigInt(before))
      const entries = available.slice(-1)
      return new Response(JSON.stringify({ origin, entries, cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: available.length > entries.length ? entries[0]!.sequence : null }))
    }))
    const mounted = render(<UnifiedChat origin={origin} modelOrigin={modelOrigin} ready active={false} liveOutput={[live]} />)
    await waitFor(() => expect(mounted.container.querySelector('[data-sequence="9"]')).toBeInTheDocument())
    expect(screen.queryByText('partial already finalized')).toBeNull()
    for (let sequence = 8; sequence >= 1; sequence--) {
      fireEvent.click(screen.getByRole('button', { name: 'Load older messages' }))
      await waitFor(() => expect(mounted.container.querySelector(`[data-sequence="${sequence}"]`)).toBeInTheDocument())
    }
    expect(mounted.container.querySelector('[data-sequence="9"]')).toBeNull()
    expect(screen.queryByText('partial already finalized')).toBeNull()
    expect(screen.getByRole('list', { name: 'Conversation entries' }).children).toHaveLength(8)
  })
  it('anchors prepended history and offers new activity without scrolling an unpinned reader', async () => {
    const entry = (sequence: number) => ({ sequence: String(sequence), kind: 'message', requestId: 'req', position: String(sequence), hash: 'a'.repeat(64), tool: null, providerItemId: null, inputOperation: null, item: { type: 'message', role: 'assistant', content: `message ${sequence}` } })
    let latest = [entry(20), entry(30), entry(40)]
    vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
      const before = new URL(String(input), 'http://localhost').searchParams.get('before')
      return new Response(JSON.stringify({ origin, entries: before ? [entry(10)] : latest, cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: before ? null : '20' }))
    }))
    const viewportRef = createRef<HTMLDivElement>()
    const view = (revision = 0) => <div ref={viewportRef} className="worker-chat-scroll"><UnifiedChat viewportRef={viewportRef} origin={origin} revision={String(revision)} ready active={false} /></div>
    const mounted = render(view())
    const scroller = mounted.container.firstElementChild as HTMLElement
    Object.defineProperties(scroller, { clientHeight: { value: 100 }, scrollHeight: { get: () => scroller.querySelectorAll('[data-timeline-key]').length * 100 + 200 } })
    const rect = vi.spyOn(HTMLElement.prototype, 'getBoundingClientRect').mockImplementation(function (this: HTMLElement) {
      const index = this.dataset.timelineKey ? [...this.parentElement!.children].indexOf(this) : 0
      const top = this.dataset.timelineKey ? index * 100 - scroller.scrollTop + 20 : 0
      return { x: 0, y: top, top, bottom: top + 100, left: 0, right: 100, width: 100, height: 100, toJSON: () => ({}) }
    })
    try {
      await screen.findByText('message 40')
      scroller.scrollTop = 0; fireEvent.scroll(scroller)
      const row = screen.getByText('message 20').closest<HTMLElement>('[data-timeline-key]')!
      const offset = row.getBoundingClientRect().top
      fireEvent.click(screen.getByRole('button', { name: 'Load older messages' }))
      await screen.findByText('message 10')
      await waitFor(() => expect(row.getBoundingClientRect().top).toBe(offset))
      expect(scroller.scrollTop).toBe(100)
      latest = [...latest, entry(50)]
      mounted.rerender(view(1))
      await screen.findByRole('button', { name: 'New activity ↓' })
      expect(scroller.scrollTop).toBe(100)
      expect(screen.queryByText('message 50')).toBeNull()
      fireEvent.click(screen.getByRole('button', { name: 'New activity ↓' }))
      await screen.findByText('message 50')
      await waitFor(() => expect(scroller.scrollTop).toBe(scroller.scrollHeight))
    } finally { rect.mockRestore() }
  })

  it('reacts to outgoing content growth without a history or live-output update', async () => {
    const viewportRef = createRef<HTMLDivElement>()
    const contentRef = createRef<HTMLDivElement>()
    const observed: Element[] = []
    let resized: () => void = () => {}
    vi.stubGlobal('ResizeObserver', class {
      constructor(callback: () => void) { resized = callback }
      observe(target: Element) { observed.push(target) }
      disconnect() {}
    })
    const view = (outgoing?: string) => <div ref={viewportRef} style={{ overflowY: 'auto' }}>
      <div ref={contentRef}><UnifiedChat origin={origin} viewportRef={viewportRef} contentRef={contentRef} ready={false} active={false} />
        {outgoing && <div data-conversation-row={outgoing}>{outgoing}</div>}
      </div>
    </div>
    const mounted = render(view())
    const viewport = viewportRef.current!
    expect(observed).toEqual([viewport, contentRef.current])
    Object.defineProperties(viewport, {
      clientHeight: { value: 100 },
      scrollHeight: { get: () => 200 + 90 * viewport.querySelectorAll('[data-conversation-row]').length },
    })
    await waitFor(() => expect(viewport.scrollTop).toBe(200))
    mounted.rerender(view('New local message'))
    act(resized)
    await waitFor(() => expect(viewport.scrollTop).toBe(290))
  })

  it('retains a mounted draft and publication rank through disconnection and a new head', async () => {
    const form = { sequence: '10', revisionSequence: '10', opening: { origin, mountId: 'same-mount', execution: { kind: 'actor_program' }, conversation: null,
      form: { version: 1, root: { kind: 'text', id: 'f0', label: 'Name', initial: null } } },
      state: 'open', attemptId: null, draft: null, errors: [], answer: null }
    const first = { origin, cutoverSequence: '0', legacyHistory: false, entries: [
      { sequence: '10', kind: 'form', form },
      { sequence: '20', kind: 'message', requestId: 'head-a', position: '0', hash: '1'.repeat(64), tool: null, providerItemId: null, inputOperation: null, item: { type: 'message', role: 'assistant', content: 'Model answer' } },
    ], nextAfter: null, previousBefore: null }
    const second = { ...first, entries: [...first.entries,
      { sequence: '30', kind: 'output', output: { reference: { origin, sequence: '30' }, emission: { origin, id: { displaySlot: '1', pageOrdinal: '0' }, execution: { kind: 'actor_program' }, conversation: null,
        page: { text: 'Later display', expansions: [], unavailable: false } } } },
    ] }
    let snapshot: unknown = first
    const fetchMock = vi.fn(async () => new Response(JSON.stringify(snapshot), { status: 200 }))
    vi.stubGlobal('fetch', fetchMock)
    const mounted = render(<UnifiedChat origin={origin} requestId="head-a" revision="10" ready active />)
    await screen.findByLabelText('Name')
    const card = screen.getByRole('region', { name: /^Actor form / })
    fireEvent.change(screen.getByLabelText('Name'), { target: { value: 'unsent edit' } })
    mounted.rerender(<UnifiedChat origin={origin} requestId="head-a" revision="10" ready={false} active />)
    expect((screen.getByLabelText('Name') as HTMLInputElement).disabled).toBe(true)
    snapshot = second
    mounted.rerender(<UnifiedChat origin={origin} requestId="head-b" revision="30" ready active />)
    await screen.findByText('Later display')
    expect(screen.getByRole('region', { name: /^Actor form / })).toBe(card)
    expect((screen.getByLabelText('Name') as HTMLInputElement).value).toBe('unsent edit')
    expect((screen.getByLabelText('Name') as HTMLInputElement).disabled).toBe(false)
    expect([...screen.getByRole('list', { name: 'Conversation entries' }).children].map(item => item.getAttribute('data-sequence'))).toEqual(['10', '20', '30'])
    expect(screen.getAllByRole('listitem')).toHaveLength(3)
  })

})
