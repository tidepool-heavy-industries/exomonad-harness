import { expect, it } from 'vitest'
import { fireEvent, render, screen } from '@testing-library/react'
import ToolActivity from './ToolActivity'
import { PresentationMemory } from './presentation-state'

it('keeps unnamed live tool input literal instead of guessing Haskell from its source', () => {
  const text = '-- λ\nlet value = "unfinished'
  const { container } = render(<ToolActivity row={{ kind: 'live', key: 'live', live: [{
    origin: { kind: 'embedded', run: 'run', actor: '/root', incarnation: 'one' }, requestId: 'request', itemId: 'item', channel: 'tool_input', index: '0', version: '1',
    text, streaming: true, overflow: false, committedHash: null,
  }] }} streamingActive />)
  expect(screen.getByLabelText('Input').textContent).toBe(text)
  expect(container.querySelector('.token')).toBeNull()
})

it('shows notebook input and output alongside a private evidence disclosure', async () => {
  const entry = { kind: 'message' as const, sequence: '1', requestId: 'req', position: '0', hash: 'a'.repeat(64), providerItemId: null, inputOperation: null, tool: null,
    item: { type: 'custom_tool_call', name: 'haskell', call_id: 'c', input: 'observe value' } }
  const result = { ...entry, sequence: '2', position: '1', hash: 'b'.repeat(64), item: { type: 'custom_tool_call_output', call_id: 'c', output: 'retained value\nsecond line' } }
  render(<PresentationMemory><ToolActivity row={{ kind: 'activity', key: 'tool', entry, results: [{ kind: 'result', key: 'result-key', entry: result }] }} streamingActive={false} /></PresentationMemory>)
  expect(screen.getByRole('heading', { name: 'Haskell' })).toBeVisible()
  expect(screen.getByRole('heading', { name: 'Output' })).toBeVisible()
  expect(screen.getByRole('region', { name: 'haskell tool call' }).querySelector('[data-timeline-key="result-key"]')).toHaveAttribute('data-sequence', '2')
  expect(screen.getByLabelText('Result 2')).toBeVisible()
  expect(screen.queryByText('Execution log')).toBeNull()
  expect(screen.queryByText(/Sequence 2/)).toBeNull()
  expect(screen.queryByLabelText('Raw tool item')).toBeNull()
  fireEvent.click(screen.getByText('Cell details', { exact: true }))
  expect(await screen.findByText(/Sequence 2/)).toBeVisible()
  fireEvent.click(await screen.findByRole('button', { name: 'Show raw result item' }))
  expect(JSON.parse(screen.getByLabelText('Raw result item').textContent!)).toEqual(result.item)
})

it('retains partial failed tool arguments as observational input and never claims invocation or result', async () => {
  const text = '{"code":"unfinished'
  render(<ToolActivity row={{ kind: 'live', key: 'partial', live: [{
    origin: { kind: 'embedded', run: 'run', actor: '/root', incarnation: 'one' }, requestId: 'request', itemId: 'item', channel: 'tool_arguments', index: '0', version: '1',
    text, streaming: false, overflow: false, committedHash: null,
  }] }} streamingActive exchange={{ id: 'request', state: 'failed' }} />)
  expect(screen.getByLabelText('Arguments').textContent).toBe(text)
  expect(screen.getByText('Interrupted input preview')).toBeVisible()
  fireEvent.click(screen.getByText('Tool evidence', { exact: true }))
  expect(await screen.findByText('Tool input preview; execution has not been established.')).toBeVisible()
  expect(screen.queryByText('Tool input recorded.')).toBeNull()
  expect(screen.queryByRole('heading', { name: 'Result' })).toBeNull()
})

it('uses only the Store-certified result for ordinary content, retaining exact raw evidence', async () => {
  const entry = { kind: 'message' as const, sequence: '1', requestId: 'req', position: '0', hash: 'a'.repeat(64), providerItemId: null, inputOperation: null, tool: null,
    item: { type: 'custom_tool_call', name: 'haskell', call_id: 'c', input: 'observe value' } }
  const item = { type: 'custom_tool_call_output', call_id: 'c', output: JSON.stringify({ nativePayload: 'canonical evidence only', presentation: 'not interpreted by browser' }) }
  const result = { ...entry, sequence: '2', position: '1', item, modelItem: { ...item, output: 'Authored presentation\nnext line' } }
  render(<PresentationMemory><ToolActivity row={{ kind: 'activity', key: 'tool', entry, results: [{ kind: 'result', key: 'result-key', entry: result }] }} streamingActive={false} /></PresentationMemory>)
  expect(screen.getByLabelText('Result 2').textContent).toBe('Authored presentation\nnext line')
  expect(screen.queryByText(/canonical evidence only/)).toBeNull()
  fireEvent.click(screen.getByText('Cell details', { exact: true }))
  fireEvent.click(await screen.findByRole('button', { name: 'Show raw result item' }))
  expect(screen.getByLabelText('Raw result item').textContent).toBe(JSON.stringify(item, null, 2))
})
