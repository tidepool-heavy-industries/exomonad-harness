import { act, fireEvent, render, screen, waitFor } from '@testing-library/react'
import { afterEach, beforeEach, expect, it, vi } from 'vitest'
import App from './App'
import { clearDrafts } from './drafts'
import { clearWorkerChatRetention } from './WorkerChat'
import { readHistoryPage, type HistoryPage } from './history-client'
import type { BrowserCommandRecord } from './pending-commands'
import type { HarnessViewModel } from './view-model'
import type { ChatPage, ChatEntry } from './generated/chat'

const target = { run: 'run', actor: '/worker', incarnation: 'original' }
const origin = { run: 'run', nativeActor: '7', incarnation: '1' }
const data: HarnessViewModel = { hostRun: 'run', actors: [{ id: JSON.stringify(['run', '/worker', 'original']), name: target.actor, run: target.run,
  incarnation: target.incarnation, kind: 'model', lifecycle: 'waiting', modelConversation: 'conversation',
  modelHeadRequest: 'head', outputOrigin: origin }], nodes: [], timeline: [], inbox: [] }
const operationId = '11111111-1111-4111-8111-111111111111'
const otherOperationId = '22222222-2222-4222-8222-222222222222'
const envelope = '9007199254740993'
const input: BrowserCommandRecord = { hostRun: 'run', authority: 'status', state: 'input_admitted', envelopeId: envelope,
  submission: { operation_id: operationId, command: { action: 'input', target, text: 'Equal text' } },
  inputObservation: { state: 'included', request: 'head' } }
const response = (entries: ChatEntry[]) => Response.json({
  origin, cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: null, entries,
} satisfies ChatPage)
const entry = (sequence: string, reference: NonNullable<Extract<ChatEntry, { kind: 'message' }>['inputOperation']>): Extract<ChatEntry, { kind: 'message' }> => ({
  kind: 'message', sequence, requestId: 'head', position: sequence, hash: 'a'.repeat(64), tool: null, providerItemId: null, inputOperation: reference,
  item: { type: 'message', role: 'user', content: 'Equal text' },
})

beforeEach(() => {
  window.history.replaceState(null, '', '/chat/worker?run=run&incarnation=original')
  sessionStorage.clear(); clearDrafts(); clearWorkerChatRetention()
})
afterEach(() => { vi.unstubAllGlobals(); clearDrafts(); clearWorkerChatRetention() })

it('retires included pending bubbles independently of the loaded history window, including remount and replay', async () => {
  let deliver!: (value: Response) => void
  const held = new Promise<Response>(resolve => { deliver = resolve })
  const fetchMock = vi.fn().mockReturnValueOnce(held)
  vi.stubGlobal('fetch', fetchMock)
  const unknown: BrowserCommandRecord = { ...input, authority: 'local', state: 'queued', inputObservation: undefined,
    submission: { ...input.submission, operation_id: otherOperationId } }
  const mounted = render(<App data={data} pendingCommands={[input, unknown]} />)
  const bubble = (id: string) => document.querySelector(`[data-local-operation-id="${id}"]`)
  expect(bubble(operationId)).toBeNull()
  expect(bubble(otherOperationId)).not.toBeNull()
  await act(async () => { deliver(response([{ ...entry('90', { target, operationId: otherOperationId, envelopeId: '9' }),
    inputOperation: null, item: { type: 'message', role: 'assistant', content: 'A later reply in the latest history window' } }])); await held })
  expect(bubble(operationId)).toBeNull()
  expect(bubble(otherOperationId)).not.toBeNull()
  expect(screen.getByText('A later reply in the latest history window')).toBeVisible()
  expect(document.querySelector('.composer-delivery')).not.toBeNull() // The distinct unknown submission remains visible.
  mounted.unmount()
  fetchMock.mockResolvedValue(response([entry('1', { target, operationId, envelopeId: envelope })]))
  render(<App data={data} pendingCommands={[input]} />)
  await waitFor(() => expect(document.querySelector('[data-sequence="1"]')).not.toBeNull())
  expect(bubble(operationId)).toBeNull()
  expect(document.querySelector('.composer-delivery')).toBeNull()
  fireEvent.click(screen.getByText('Host operations', { selector: 'summary' }))
  expect(screen.getByRole('region', { name: 'Retained browser operations' })).toHaveTextContent('Input included · request head')
})

it('requests filtered legacy messages only inside the disclosure and preserves distinct equal-text messages', async () => {
  const reference = { target, operationId, envelopeId: envelope }
  const published = entry('20', reference)
  const historyItem = (position: string, content: string, hash: string) => ({
    position, hash, byteLen: '100', item: { type: 'message', role: 'user', content },
  })
  let failContinuation = true
  const readHistory = vi.fn(async (requestId: string, offset: string | null, legacy: string | null): Promise<Response> => {
    const page: HistoryPage = { requestId, parentId: null, branch: target.actor, items: [], nextOffset: null, oversizedItem: null }
    if (legacy !== 'true') {
      page.items = [historyItem('0', 'Retained context note', 'b'.repeat(64)), historyItem('20', 'Equal text', published.hash)]
    } else if (requestId === 'head') {
      page.parentId = 'startup'
    } else if (offset === '0') {
      page.items = [historyItem('4', 'Equal text', published.hash)]
      page.nextOffset = '11'
    } else {
      if (failContinuation) return new Response(null, { status: 503 })
      page.items = [historyItem('11', 'Another legacy message', 'c'.repeat(64))]
    }
    return Response.json(page)
  })
  vi.stubGlobal('fetch', vi.fn(async (input: RequestInfo | URL) => {
    const url = new URL(String(input), 'http://localhost')
    if (url.pathname === '/api/chat') return Response.json({
      origin, cutoverSequence: '10', legacyHistory: true, nextAfter: null, previousBefore: null, entries: [published],
    } satisfies ChatPage)
    return readHistory(url.pathname.split('/').at(-1)!, url.searchParams.get('offset'), url.searchParams.get('legacy'))
  }))
  render(<App data={data} />)
  const summary = await screen.findByText('Legacy message history', { selector: 'summary' })
  expect(screen.getAllByText('Equal text', { exact: true })).toHaveLength(1)
  expect(readHistory).not.toHaveBeenCalled()
  const disclosure = summary.closest('details')!
  disclosure.open = true
  fireEvent(disclosure, new Event('toggle'))
  await waitFor(() => expect(screen.getAllByText('Equal text', { exact: true })).toHaveLength(2))
  expect(readHistory.mock.calls).toEqual([['head', '0', 'true'], ['startup', '0', 'true']])
  expect(screen.queryByText('Retained context note')).toBeNull()

  fireEvent.click(screen.getByRole('button', { name: 'More items in this exchange' }))
  expect(await screen.findByRole('alert')).toHaveTextContent('Request history is unavailable.')
  expect(readHistory).toHaveBeenLastCalledWith('startup', '11', 'true')
  expect(screen.getAllByText('Equal text', { exact: true })).toHaveLength(2)
  failContinuation = false
  fireEvent.click(screen.getByRole('button', { name: 'Retry messages' }))
  expect(await screen.findByText('Another legacy message')).toBeVisible()
  expect(readHistory).toHaveBeenLastCalledWith('startup', '11', 'true')
  expect(screen.getAllByText('Equal text', { exact: true })).toHaveLength(1)

  const audit = await readHistoryPage('head', '0', new AbortController().signal)
  expect(readHistory).toHaveBeenLastCalledWith('head', '0', null)
  expect(audit.items[0]?.item).toEqual({ type: 'message', role: 'user', content: 'Retained context note' })
})

it('keeps legacy inclusion unconfirmed until fresh authoritative status arrives', async () => {
  vi.stubGlobal('fetch', vi.fn(() => new Promise(() => {})))
  const mounted = render(<App data={data} pendingCommands={[{ ...input, authority: 'legacy' }]} />)
  expect(screen.getByLabelText('outgoing message').textContent).toBe('Equal text')
  mounted.rerender(<App data={data} pendingCommands={[input]} />)
  expect(screen.queryByLabelText('outgoing message')).toBeNull()
})

it('preserves exact multiline drafts and ignores composition Enter before explicit Ctrl/Cmd+Enter', () => {
  vi.stubGlobal('fetch', vi.fn(() => new Promise(() => {})))
  const submit = vi.fn(() => ({ kind: 'retained' as const, operationId, send: 'sent' as const }))
  render(<App data={data} onHostCommand={submit} />)
  const textarea = screen.getByRole('textbox', { name: /^Message / })
  const text = 'First line\n  Unicode 🐚 and spaces  '
  fireEvent.change(textarea, { target: { value: text } })
  fireEvent.keyDown(textarea, { key: 'Enter' })
  fireEvent.compositionStart(textarea)
  fireEvent.keyDown(textarea, { key: 'Enter', ctrlKey: true })
  fireEvent.compositionEnd(textarea)
  fireEvent.keyDown(textarea, { key: 'Enter', ctrlKey: true, isComposing: true })
  fireEvent.keyDown(textarea, { key: 'Enter', metaKey: true, keyCode: 229 })
  expect(submit).not.toHaveBeenCalled()
  expect(textarea).toHaveValue(text)
  fireEvent.keyDown(textarea, { key: 'Enter', metaKey: true })
  expect(submit).toHaveBeenCalledExactlyOnceWith({ action: 'input', target, text })
  expect(textarea).toHaveValue('')
})

it('keeps typing and a quiet draft save inside the composer with loaded conversation rows', async () => {
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(response([entry('1', { target, operationId, envelopeId: envelope })])))
  const serialization = vi.spyOn(JSON, 'stringify')
  const publicationKeys = () => serialization.mock.calls.filter(([value]) => Array.isArray(value) && value[0] === 'publication')
  try {
    render(<App data={data} onHostCommand={vi.fn()} />)
    await waitFor(() => expect(document.querySelector('[data-sequence="1"]')).not.toBeNull())
    expect(publicationKeys().length).toBeGreaterThan(0)
    serialization.mockClear()
    vi.useFakeTimers()
    const textarea = screen.getByRole<HTMLTextAreaElement>('textbox', { name: /^Message / })
    textarea.focus()
    fireEvent.change(textarea, { target: { value: 'Draft λ\nwith selection' } })
    textarea.setSelectionRange(6, 7, 'backward')
    expect(publicationKeys()).toHaveLength(0)
    act(() => { vi.advanceTimersByTime(200) })
    expect(publicationKeys()).toHaveLength(0)
    expect(textarea).toHaveFocus()
    expect(textarea.value).toBe('Draft λ\nwith selection')
    expect([textarea.selectionStart, textarea.selectionEnd, textarea.selectionDirection]).toEqual([6, 7, 'backward'])
  } finally {
    vi.useRealTimers()
    serialization.mockRestore()
  }
})

it('shows one exact input before and after authoritative inclusion status arrives', async () => {
  vi.stubGlobal('fetch', vi.fn().mockResolvedValue(response([entry('1', { target, operationId, envelopeId: envelope })])))
  const local: BrowserCommandRecord = { ...input, authority: 'local', state: 'queued', envelopeId: undefined, inputObservation: undefined }
  const mounted = render(<App data={data} pendingCommands={[local]} />)
  await waitFor(() => expect(document.querySelector('[data-sequence="1"]')).not.toBeNull())
  expect(document.querySelector(`[data-local-operation-id="${operationId}"]`)).toBeNull()
  mounted.rerender(<App data={data} pendingCommands={[input]} />)
  await waitFor(() => expect(document.querySelector(`[data-local-operation-id="${operationId}"]`)).toBeNull())
})

it('keeps refused text readable but offers editing only while this worker accepts drafts', async () => {
  vi.stubGlobal('fetch', vi.fn(async () => response([])))
  const refused: BrowserCommandRecord = {
    hostRun: target.run, submission: input.submission, authority: 'receipt', state: 'refused',
    receipt: { commandId: operationId, target, outcome: 'refused', reason: 'Refused by host' },
  }
  const view = render(<App data={data} pendingCommands={[refused]} />)
  expect(await screen.findByRole('button', { name: 'Edit message' })).toBeVisible()
  const retired: HarnessViewModel = { ...data, actors: data.actors?.map(actor => ({ ...actor, lifecycle: 'retired' })) }
  view.rerender(<App data={retired} pendingCommands={[refused]} />)
  expect(screen.getByText('Equal text')).toBeVisible()
  expect(screen.queryByRole('button', { name: 'Edit message' })).toBeNull()
})

it('keeps a newly included input visible until its history arrives, without a second pending status', async () => {
  let deliver!: (value: Response) => void
  const held = new Promise<Response>(resolve => { deliver = resolve })
  vi.stubGlobal('fetch', vi.fn().mockReturnValueOnce(held))
  const mounted = render(<App data={data} pendingCommands={[{ ...input, inputObservation: undefined }]} />)
  expect(screen.getByLabelText('outgoing message')).toHaveTextContent('Equal text')
  mounted.rerender(<App data={data} pendingCommands={[input]} />)
  expect(screen.getByText('Sent · syncing history')).toBeVisible()
  expect(screen.getAllByText('Equal text')).toHaveLength(1)
  expect(document.querySelector('.composer-delivery')).toBeNull()
  await act(async () => { deliver(response([entry('1', { operationId, envelopeId: envelope, target })])); await held })
  expect(screen.queryByText('Sent · syncing history')).toBeNull()
  expect(screen.getAllByText('Equal text')).toHaveLength(1)
  expect(document.querySelector('[data-sequence="1"]')).toHaveTextContent('Equal text')
})

it('reconciles a published input before status by exact target, operation and known envelope', async () => {
  const published = entry('3', { operationId, target, envelopeId: envelope })
  const pending: BrowserCommandRecord = { ...input, authority: 'local', state: 'queued', inputObservation: undefined, envelopeId: undefined }
  const wrongTarget = entry('1', { operationId, target: { ...target, incarnation: 'another' }, envelopeId: envelope })
  const equalText = entry('2', { operationId: otherOperationId, target, envelopeId: envelope })
  vi.stubGlobal('fetch', vi.fn().mockResolvedValueOnce(response([wrongTarget, equalText]))
    .mockResolvedValueOnce(response([wrongTarget, equalText, published])))
  const mounted = render(<App data={data} pendingCommands={[pending]} />)
  await waitFor(() => expect(document.querySelector('[data-sequence="2"]')).not.toBeNull())
  expect(screen.getByLabelText('outgoing message')).toBeVisible()
  fireEvent.click(screen.getByText('Refresh conversation'))
  await waitFor(() => expect(document.querySelector('[data-sequence="3"]')).not.toBeNull())
  expect(screen.queryByLabelText('outgoing message')).toBeNull()
  expect(document.querySelector('.composer-delivery')).toBeNull()
  expect(screen.getAllByText('Equal text')).toHaveLength(3)
  mounted.rerender(<App data={data} pendingCommands={[{ ...pending, authority: 'receipt', state: 'input_admitted', envelopeId: '44' }]} />)
  expect(screen.getByLabelText('outgoing message')).toBeVisible()
})

it('keeps an outgoing input visible while its published row is held back from an older reading window', async () => {
  const earlier = entry('1', { operationId: otherOperationId, target, envelopeId: '1' })
  const previous = { ...earlier, sequence: '2', position: '2', inputOperation: null }
  const latest = entry('3', { operationId, target, envelopeId: envelope })
  const paged = () => Response.json({
    origin, cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: '2', entries: [previous],
  } satisfies ChatPage)
  vi.stubGlobal('fetch', vi.fn().mockResolvedValueOnce(paged()).mockResolvedValueOnce(response([earlier]))
    .mockImplementation(async () => response([earlier, previous, latest])))
  render(<App data={data} pendingCommands={[{ ...input, inputObservation: undefined }]} />)
  fireEvent.click(await screen.findByText('Load older messages'))
  await waitFor(() => expect(document.querySelector('[data-sequence="1"]')).not.toBeNull())
  fireEvent.click(screen.getByText('Refresh conversation'))
  const latestButton = await screen.findByText('New activity ↓')
  expect(document.querySelector('[data-sequence="3"]')).toBeNull()
  expect(screen.getByLabelText('outgoing message')).toBeVisible()
  fireEvent.click(latestButton)
  await waitFor(() => expect(document.querySelector('[data-sequence="3"]')).not.toBeNull())
  expect(screen.queryByLabelText('outgoing message')).toBeNull()
})

it('does not infer that a just included input is offscreen from a page read before inclusion', async () => {
  const previous = entry('2', { operationId: otherOperationId, target, envelopeId: '2' })
  let deliver!: (value: Response) => void
  const held = new Promise<Response>(resolve => { deliver = resolve })
  vi.stubGlobal('fetch', vi.fn().mockReturnValueOnce(held).mockImplementation(() => new Promise(() => {})))
  const mounted = render(<App data={data} pendingCommands={[{ ...input, inputObservation: undefined }]} />)
  mounted.rerender(<App data={data} pendingCommands={[input]} />)
  await act(async () => {
    deliver(Response.json({
      origin, cutoverSequence: '0', legacyHistory: false, nextAfter: null, previousBefore: '2', entries: [previous],
    } satisfies ChatPage))
    await held
  })
  await screen.findByText('Load older messages')
  expect(screen.getByText('Sent · syncing history')).toBeVisible()
})

it('refreshes immediately on selected input, inclusion and model commit, ignoring unrelated revisions', async () => {
  const fetch = vi.fn(async () => response([]))
  vi.stubGlobal('fetch', fetch)
  const mounted = render(<App data={data} />)
  const revision = { origin: { kind: 'embedded' as const, ...target }, requestId: 'head', version: '2' }
  const unrelated = { ...revision, origin: { ...revision.origin, incarnation: 'another' } }
  await act(async () => mounted.rerender(<App data={{ ...data, historyRevisions: [unrelated] }} />))
  expect(fetch).toHaveBeenCalledTimes(1)
  const changed = { ...data, historyRevisions: [unrelated, revision] }
  await act(async () => mounted.rerender(<App data={changed} />))
  expect(fetch).toHaveBeenCalledTimes(2)
  const sending: BrowserCommandRecord = { ...input, authority: 'local', state: 'queued', inputObservation: undefined }
  await act(async () => mounted.rerender(<App data={changed} pendingCommands={[sending]} />))
  expect(fetch).toHaveBeenCalledTimes(3)
  await act(async () => mounted.rerender(<App data={changed} pendingCommands={[input]} />))
  expect(fetch).toHaveBeenCalledTimes(4)
  await act(async () => mounted.rerender(<App data={changed} pendingCommands={[{ ...input }]} />))
  expect(fetch).toHaveBeenCalledTimes(4)
})

it('clears a newly included input immediately for workers without a unified transcript', () => {
  vi.stubGlobal('fetch', vi.fn(() => new Promise(() => {})))
  const legacy: HarnessViewModel = { ...data, actors: data.actors?.map(actor => ({ ...actor, outputOrigin: undefined })) }
  const mounted = render(<App data={legacy} pendingCommands={[{ ...input, inputObservation: undefined }]} />)
  expect(screen.getByLabelText('outgoing message')).toHaveTextContent('Equal text')
  mounted.rerender(<App data={legacy} pendingCommands={[input]} />)
  expect(screen.queryByLabelText('outgoing message')).toBeNull()
})
