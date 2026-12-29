import { test, expect, type Locator, type Page, type APIRequestContext } from '@playwright/test'
import type { ChatEntry, ChatTool, ChatPage } from '../src/generated/chat'
import { snapshot, target } from './fixtures.mjs'
import { control, openFixture, observations, switchWorker, view } from './support'
const hash = 'a'.repeat(64)
const modelOrigin = { kind: 'embedded' as const, ...target }
const origin: ChatPage['origin'] = { run: target.run, nativeActor: '7', incarnation: '1' }
const message = (sequence: number, text: string, id?: string): Extract<ChatEntry, { kind: 'message' }> => ({ sequence: String(sequence), kind: 'message', requestId: 'request-worker-1', position: String(sequence), hash, tool: null, providerItemId: id ?? null, inputOperation: null, item: { type: 'message', role: 'assistant', content: text, ...(id ? { id } : {}) } })
function actorSnapshot() { const data = snapshot(); data.actors = data.actors.map((actor, index) => index === 1 ? { ...actor, outputOrigin: origin, modelHeadRequest: 'request-worker-1' } : actor); return data }
async function openChat(page: Page, request: APIRequestContext, entries: unknown[]) {
  await openFixture(page, request, { snapshot: actorSnapshot(), chatEntries: entries })
  await page.goto(`/chat/root/worker?run=${target.run}&incarnation=${target.incarnation}`)
  await expect(page.getByRole('textbox', { name: 'Message /root/worker', exact: true })).toBeEnabled()
}

test('chat latest page loads once and older pages preserve chronology and repeated text', async ({ page, request }) => {
  const entries = Array.from({ length: 130 }, (_, index) => message(index + 1, `Conversation entry ${index + 1}`))
  await openChat(page, request, entries)
  await expect(page.getByText('Conversation entry 130', { exact: true })).toBeVisible()
  await expect(page.getByText('Conversation entry 1', { exact: true })).toHaveCount(0)
  expect((await observations(request)).chatReads[0].before).toBeNull()
  const loadOlder = page.getByRole('button', { name: 'Load older messages', exact: true })
  await loadOlder.scrollIntoViewIfNeeded()
  const priorRow = page.locator('[data-sequence="81"]')
  const priorOffset = await priorRow.evaluate(element => element.getBoundingClientRect().top - element.closest('.worker-chat-scroll')!.getBoundingClientRect().top)
  await loadOlder.click()
  await expect(page.getByText('Conversation entry 31', { exact: true })).toHaveCount(1)
  // Browsers round scrollTop to device pixels; fractional line heights can
  // leave a subpixel remainder without moving the reader's visible position.
  await expect.poll(async () => Math.abs(await priorRow.evaluate(element => element.getBoundingClientRect().top - element.closest('.worker-chat-scroll')!.getBoundingClientRect().top) - priorOffset)).toBeLessThan(1)
  await expect(page.getByText('Conversation entry 130', { exact: true })).toHaveCount(1)
  expect((await observations(request)).chatReads.some((read: any) => read.before === '81')).toBe(true)
  const sequences = await page.getByRole('list', { name: 'Conversation entries' }).locator(':scope > [data-sequence]').evaluateAll(elements => elements.map(element => element.getAttribute('data-sequence')))
  expect(sequences).toEqual(Array.from({ length: 100 }, (_, index) => String(index + 31)))
})

test('chat groups exact issued tools while result markers keep interleaving chronology', async ({ page, request }) => {
  const tool: ChatTool = { operation: { origin: modelOrigin, request: 'issuer', call: 'same' }, invocation: { request: 'issuer', position: '0', hash } }
  const other = { ...tool, operation: { ...tool.operation, request: 'different' }, invocation: { ...tool.invocation, request: 'different' } }
  const entries = [
    { sequence: '1', kind: 'message', requestId: 'issuer', position: '0', hash, tool, providerItemId: null, inputOperation: null, item: { type: 'custom_tool_call', call_id: 'same', name: 'Compile', input: 'exact invocation' } },
    message(2, 'Other activity'),
    { sequence: '3', kind: 'message', requestId: 'claimant', position: '0', hash, tool, providerItemId: null, inputOperation: null, item: { type: 'custom_tool_call_output', call_id: 'same', output: 'exact result' } },
    { sequence: '4', kind: 'message', requestId: 'claimant-other', position: '0', hash, tool: other, providerItemId: null, inputOperation: null, item: { type: 'custom_tool_call_output', call_id: 'same', output: 'other issuance' } },
  ] satisfies ChatEntry[]
  await openChat(page, request, entries)
  const groups = page.getByLabel('Tool activity group', { exact: true })
  await expect(groups).toHaveCount(2)
  const summaries = groups.locator(':scope > summary')
  await expect(summaries.nth(0)).toContainText('1 tool call')
  await expect(summaries.nth(1)).toContainText('Tool results')
  for (const summary of await summaries.all()) {
    await expect(summary).not.toContainText(/exact invocation|exact result|other issuance/)
  }
  await expect(groups.locator('.tool-source, [data-sequence]')).toHaveCount(0)
  await expect(page.getByText('Other activity', { exact: true })).toBeVisible()
  await summaries.nth(1).click()
  const invocation = page.locator('[data-sequence="1"]')
  await expect(invocation).toHaveCount(0)
  await page.getByRole('button', { name: 'Show tool activity' }).click()
  await expect(invocation).toBeFocused()
  const activity = page.getByRole('region', { name: 'Compile tool call', exact: true })
  await expect(activity.getByText('Result retained', { exact: true })).toBeVisible()
  await expect(activity.locator('.tool-result-excerpt')).toHaveCount(0)
  await activity.getByText('Tool evidence', { exact: true }).click()
  await expect(activity).toContainText('exact invocation')
  await expect(activity).toContainText('exact result')
  await expect(activity).not.toContainText('other issuance')
  await activity.getByRole('button', { name: 'Show raw result item', exact: true }).click()
  expect(JSON.parse((await activity.getByLabel('Raw result item', { exact: true }).textContent())!)).toMatchObject({ call_id: 'same', output: 'exact result' })
  await expect(page.getByText('The exact invocation is outside the loaded window.', { exact: true })).toBeVisible()
  await expect(page.locator('.tool-result-marker')).toHaveCount(1)
  await expect(page.locator('.tool-result-marker')).toContainText('Compile · call 1')
  expect((await observations(request)).commands).toHaveLength(0)
})

test('Haskell results appear once under the exact invoking cell', async ({ page, request }) => {
  const tool: ChatTool = { operation: { origin: modelOrigin, request: 'cell-issuer', call: 'reused-call' },
    invocation: { request: 'cell-issuer', position: '0', hash } }
  const result = (sequence: string, output: string, evidence: ChatTool = tool): ChatEntry => ({
    sequence, kind: 'message', requestId: 'cell-claimant', position: sequence, hash, tool: evidence,
    providerItemId: null, inputOperation: null, item: { type: 'custom_tool_call_output', call_id: tool.operation.call, output },
  })
  await openChat(page, request, [
    { sequence: '1', kind: 'message', requestId: tool.invocation.request, position: tool.invocation.position,
      hash: tool.invocation.hash, tool, providerItemId: null, inputOperation: null,
      item: { type: 'custom_tool_call', call_id: tool.operation.call, name: 'haskell', input: 'display (1 + 2)' } },
    message(2, 'Message between the call and its retained result'),
    result('3', 'Exact notebook output'),
    result('4', 'Same call ID from another request', { operation: { ...tool.operation, request: 'other-issuer' },
      invocation: { ...tool.invocation, request: 'other-issuer' } }),
    result('5', 'Same operation with another invocation hash', { ...tool, invocation: { ...tool.invocation, hash: 'b'.repeat(64) } }),
  ])

  const list = page.getByRole('list', { name: 'Conversation entries', exact: true })
  const cell = list.locator(':scope > [data-sequence="1"]').getByRole('region', { name: 'haskell tool call', exact: true })
  await expect(cell.getByRole('heading', { name: 'Haskell', exact: true })).toBeVisible()
  await expect(cell.getByRole('heading', { name: 'Output', exact: true })).toBeVisible()
  await expect(cell.locator('[data-sequence="3"]').getByLabel('Result 3', { exact: true })).toHaveText('Exact notebook output')
  await expect(list.locator('[data-sequence="3"]')).toHaveCount(1)
  await expect(list.locator(':scope > [data-sequence="2"]')).toContainText('Message between the call and its retained result')
  await expect(cell.getByRole('button', { name: 'Show raw result item', exact: true })).toHaveCount(0)
  await cell.getByText('Cell details', { exact: true }).click()
  await cell.getByRole('button', { name: 'Show raw result item', exact: true }).click()
  expect(JSON.parse((await cell.getByLabel('Raw result item', { exact: true }).textContent())!)).toMatchObject({
    call_id: tool.operation.call, output: 'Exact notebook output',
  })

  const unmatched = list.getByLabel('Tool activity group', { exact: true })
  await expect(unmatched).toHaveCount(1)
  await expect(unmatched.locator('[data-sequence]')).toHaveCount(0)
  await unmatched.locator(':scope > summary').click()
  await expect(unmatched.locator('[data-sequence="4"]')).toContainText('Same call ID from another request')
  await expect(unmatched.locator('[data-sequence="5"]')).toContainText('Same operation with another invocation hash')
  await expect(unmatched.getByRole('button', { name: 'Show tool activity' })).toHaveCount(0)
  await expect(cell.locator('[data-sequence="4"], [data-sequence="5"]')).toHaveCount(0)
})

test('chat preserves the live element only for an exact issued provider occurrence', async ({ page, request }) => {
  const live = { origin: modelOrigin, requestId: 'request-worker-1', itemId: 'provider-item', channel: 'assistant' as const, index: '0', version: '1', text: 'Live provider preview', overflow: false, streaming: true, committedHash: null }
  const unissued = { ...message(1, 'Submitted item with the same ID'), providerItemId: null, item: { type: 'message', role: 'user', id: 'provider-item', content: 'Submitted item with the same ID' } } satisfies ChatEntry
  const initial = { ...actorSnapshot(), liveOutput: [live, { ...live, origin: { ...modelOrigin, actor: '/different' }, text: 'Unrelated actor preview' }] }
  await openFixture(page, request, { snapshot: initial, chatEntries: [unissued] })
  await page.goto(`/chat/root/worker?run=${target.run}&incarnation=${target.incarnation}`)
  const preview = page.getByText('Live provider preview', { exact: true })
  await expect(preview).toBeVisible()
  await expect(page.getByText('Submitted item with the same ID', { exact: true })).toHaveCount(1)
  await expect(page.getByText('Unrelated actor preview', { exact: true })).toHaveCount(0)
  const row = await preview.locator('xpath=ancestor::*[@data-timeline-key][1]').elementHandle()
  expect(row).not.toBeNull()
  const issued = message(2, 'Published provider final', 'provider-item')
  await control(request, 'config', { chatEntries: [unissued, issued] })
  await expect(page.getByText('Published provider final', { exact: true })).toBeVisible()
  await expect(preview).toHaveCount(0)
  expect(await row!.evaluate(element => element === document.querySelector('[data-sequence="2"]'))).toBe(true)
  await control(request, 'snapshot', { ...initial, seq: '11', liveOutput: [] })
  await expect(page.getByText('Published provider final', { exact: true })).toHaveCount(1)
  expect(await row!.evaluate(element => element === document.querySelector('[data-sequence="2"]'))).toBe(true)
  expect((await observations(request)).commands).toHaveLength(0)
})

async function distanceToEnd(row: Locator) {
  return row.evaluate(element => {
    const bottom = element.getBoundingClientRect().bottom
    return bottom - element.closest('.worker-chat-scroll')!.getBoundingClientRect().bottom
  })
}

test('follows the rendered end of a streaming reply before the next history poll', async ({ page, request }) => {
  const entries = Array.from({ length: 35 }, (_, index) => message(index + 1, `Conversation entry ${index + 1}`))
  await openChat(page, request, entries)
  const retained = page.getByText('Conversation entry 35', { exact: true })
  await expect(retained).toBeInViewport()
  await control(request, 'config', { chatDelay: 8_000 })

  let seq = 10
  async function delta(text: string) {
    await control(request, 'frame', { type: 'event', event: { seq: String(++seq), event: {
      kind: 'model.output.delta', value: {
        origin: modelOrigin, requestId: 'request-worker-1', itemId: 'stream', channel: 'assistant',
        index: '0', version: String(seq), text, overflow: false,
      },
    } } })
  }
  await delta('The reply begins here.')
  await expect(page.getByText('The reply begins here.', { exact: true })).toBeInViewport()
  await delta(Array.from({ length: 20 }, (_, index) => `\n\nStep ${index + 1}. Continue along the footpath and cross the bridge at the marked crossing.`).join(''))
  const last = page.getByText(/^Step 20\./)
  await expect(last).toBeInViewport()
  await expect.poll(() => distanceToEnd(last)).toBeLessThanOrEqual(0)

  const row = page.locator('[data-sequence="15"]')
  await row.evaluate(element => element.scrollIntoView({ block: 'start' }))
  await expect(page.getByRole('button', { name: 'Jump to latest ↓' })).toBeVisible()
  const selected = await row.locator('.message-content-body').evaluate(element => {
    const range = document.createRange()
    range.selectNodeContents(element)
    const selection = window.getSelection()!
    selection.removeAllRanges()
    selection.addRange(range)
    return selection.toString()
  })
  expect(selected).toContain('Conversation entry 15')
  const offset = await row.evaluate(element => element.getBoundingClientRect().top)
  await delta('\n\nAn unread update to the continued reply.')
  await expect(page.getByText('An unread update to the continued reply.')).toBeAttached()
  expect(await page.evaluate(() => window.getSelection()?.toString())).toBe(selected)
  expect(await row.evaluate(element => element.getBoundingClientRect().top)).toBe(offset)
  await page.evaluate(() => window.getSelection()?.removeAllRanges())
  await page.getByRole('button', { name: 'New activity ↓' }).click()
  await expect(page.getByText('An unread update to the continued reply.')).toBeInViewport()
})

test('restores the same reading row and offset after leaving the conversation', async ({ page, request }) => {
  const entries = Array.from({ length: 40 }, (_, index) => message(index + 1, `Conversation entry ${index + 1}`))
  await openChat(page, request, entries)
  await expect(page.getByText('Conversation entry 40', { exact: true })).toBeInViewport()
  const row = page.locator('[data-sequence="19"]')
  const offset = () => row.evaluate(element => element.getBoundingClientRect().top - element.closest('.worker-chat-scroll')!.getBoundingClientRect().top)
  await row.evaluate(element => {
    const viewport = element.closest('.worker-chat-scroll')!
    viewport.scrollTop += element.getBoundingClientRect().top - viewport.getBoundingClientRect().top + 15
  })
  await expect(page.getByRole('button', { name: 'Jump to latest ↓' })).toBeVisible()
  const originalOffset = await offset()
  expect(originalOffset).toBeLessThan(-10)
  await view(page, 'Timeline')
  await control(request, 'config', { chatEntries: [...entries, message(41, 'New activity while looking at Timeline')] })
  await page.goBack()
  await expect(row).toBeInViewport()
  await expect.poll(async () => Math.abs(await offset() - originalOffset)).toBeLessThan(1)
  await expect(page.getByText('New activity while looking at Timeline')).not.toBeInViewport()

  await switchWorker(page, '/root')
  await switchWorker(page, '/root/worker')
  await expect(row).toBeInViewport()
  await expect.poll(async () => Math.abs(await offset() - originalOffset)).toBeLessThan(1)
})

test('a missing saved row lets the reader choose a new position', async ({ page, request }) => {
  const entries = Array.from({ length: 120 }, (_, i) => message(i + 1, `Conversation entry ${i + 1}`))
  await openChat(page, request, entries.slice(0, 40))
  await expect(page.locator('[data-sequence="40"]')).toBeInViewport()
  await page.locator('[data-sequence="20"]').scrollIntoViewIfNeeded()
  const latest = page.getByRole('button', { name: 'Jump to latest ↓' })
  await expect(latest).toBeVisible()
  await view(page, 'Timeline')
  await control(request, 'config', { chatEntries: entries })
  await page.goBack()
  const missing = page.getByText('Your previous reading position is outside the loaded messages.')
  await expect(missing).toBeAttached()
  await page.locator('.worker-chat-scroll').evaluate(el => { el.scrollTop = el.scrollHeight })
  await expect(page.locator('[data-sequence="120"]')).toBeInViewport()
  await expect(missing).not.toBeAttached()
  await expect(latest).not.toBeAttached()
})

test('notebook displays keep their multiplicity alongside bindings and warnings', async ({ page, request }) => {
  const tool: ChatTool = { operation: { origin: modelOrigin, request: 'issuer', call: 'cell' }, invocation: { request: 'issuer', position: '0', hash } }
  const base = { kind: 'message' as const, requestId: 'issuer', position: '0', tool, hash, providerItemId: null, inputOperation: null }
  const entries: ChatEntry[] = [{ ...base, sequence: '1', item: {
    type: 'custom_tool_call', name: 'haskell', call_id: 'cell', input: 'let x = 4\ndisplay x\ndisplay x',
  } }]
  const items = [0, 1, 2].map(index => {
    const sequence = index + 1
    const identity = [7, 1, index]
    const output = { run: origin.run, sequence }
    const execution = 'exact-execution'
    if (index) entries.push({ kind: 'output', sequence: String(sequence), output: {
      reference: { origin, sequence: String(sequence) }, emission: {
        origin, conversation: modelOrigin, id: { displaySlot: String(index), pageOrdinal: '0' },
        execution: { kind: 'notebook', execution, inputUnitIndex: String(index), effectOrdinal: '1' },
        page: { text: '4', unavailable: false, expansions: [] },
      },
    } })
    return { index, status: 'committed', presentation: { status: 'notebook', output: index ? '4' : '' },
      warnings: index === 2 ? ['Retained warning'] : [], operations: index ? [{
        disposition: 'committed', id: { execution, inputUnitIndex: index, effectOrdinal: 1 },
        display: { identity, output, text: '4', expansions: [], unavailable: false },
        displayPublication: { status: 'published', output, publication: { display: identity, pageOrdinal: 0 } },
      }] : [] }
  })
  const canonical = { nativeResult: { version: 1, kind: 'workbench', presentation: 'notebook_v1',
    operation: { origin: modelOrigin, request_id: 'issuer', call_id: 'cell' },
    body: { status: 'committed', publication: { status: 'published', bindings: ['x'] }, items },
  } }
  const modelItem = { type: 'custom_tool_call_output', call_id: 'cell', output: 'Published x\n4\n4\nRetained warning' }
  entries.push({ ...base, sequence: '4', requestId: 'result', item: { ...modelItem, output: JSON.stringify(canonical) }, modelItem })
  await openChat(page, request, entries)
  const cell = page.getByRole('region', { name: 'haskell tool call' })
  await expect(cell.getByLabel('Result 4', { exact: true })).toHaveText(modelItem.output)
  await expect(page.getByRole('heading', { name: 'Displayed values' })).toHaveCount(0)
  await cell.getByText('Cell details', { exact: true }).click()
  await expect(cell.getByRole('heading', { name: 'Displayed values' })).toHaveCount(2)
  for (const sequence of ['2', '3']) await expect(cell.locator(`[data-sequence="${sequence}"] pre`)).toHaveText('4')
})

test('one named tool with its adjacent result keeps opaque publications in exchange details', async ({ page, request }) => {
  const tool: ChatTool = { operation: { origin: modelOrigin, request: 'issuer', call: 'browse' }, invocation: { request: 'issuer', position: '1', hash } }
  const base = { kind: 'message' as const, requestId: 'issuer', hash, providerItemId: null, inputOperation: null }
  const opaque = { ...base, position: '0', tool: null, item: { type: 'reasoning', encrypted_content: 'opaque', summary: [] } }
  await openChat(page, request, [
    message(1, 'First message'),
    { ...opaque, sequence: '2' },
    { ...base, position: '1', sequence: '3', tool, item: { type: 'custom_tool_call', name: 'Browse', call_id: 'browse', input: 'Lookup' } },
    { ...base, position: '0', sequence: '4', requestId: 'claimant', tool, item: { type: 'custom_tool_call_output', call_id: 'browse', output: 'Found two records' } },
    { ...opaque, sequence: '5', requestId: 'claimant', position: '1' },
    message(6, 'Last message'),
  ] satisfies ChatEntry[])
  const list = page.getByRole('list', { name: 'Conversation entries' })
  const activity = list.getByRole('region', { name: 'Browse tool call' })
  await expect(activity.getByText('Found two records')).toBeVisible()
  await expect(list.locator(':scope > [role="listitem"]')).toHaveCount(3)
  await expect(list.getByText(/Result retained|Publication details/)).toHaveCount(0)
  await expect(list.locator('[data-sequence="4"]')).toHaveCount(1)
  await page.getByText('Exchange details', { exact: true }).click()
  await expect(page.getByText(/Sequence 2 · exchange issuer/)).toBeVisible()
  await expect(page.getByText(/Sequence 5 · exchange claimant/)).toBeVisible()
  await activity.getByText('Tool evidence', { exact: true }).click()
  await activity.getByRole('button', { name: 'Show raw result item' }).click()
  await expect(activity.getByLabel('Raw result item', { exact: true })).toContainText('Found two records')
})
