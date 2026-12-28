import { fireEvent, render, screen, waitFor } from '@testing-library/react'
import { expect, it, vi } from 'vitest'
import ToolSequence from './ToolSequence'
import type { TimelineRow, ToolResultRow } from './chat-timeline'
import { indexToolJobs, type ToolJobObservation } from './ToolActivity'
const origin = { kind: 'embedded' as const, run: 'r', actor: '/root', incarnation: '1' }
const entry = { kind: 'message' as const, sequence: '1', requestId: 'req', position: '0', hash: 'a'.repeat(64), inputOperation: null, providerItemId: null,
  tool: { operation: { origin, request: 'req', call: 'call' }, invocation: { request: 'req', position: '0', hash: 'a'.repeat(64) } },
  item: { type: 'custom_tool_call', name: 'lookup', call_id: 'call', input: 'Private argument' } }
const result = { ...entry, sequence: '2', item: { type: 'custom_tool_call_output', call_id: 'call', output: 'Result text' } }
const output: ToolResultRow = { kind: 'result', key: 'result', entry: result, invocationKey: 'call' }
const call: TimelineRow = { kind: 'activity', key: 'call', entry, results: [output] }
const rows = [call, output]
const jobs: ToolJobObservation[] = [{ id: 'job', kind: 'job', nodeId: 'conv', requestId: 'req', callId: 'call', label: 'job', state: 'failed' }]

it('keeps typed failures in one summary and mounts details only when opened', async () => {
  const renderRow = vi.fn((row: TimelineRow) => <div key={row.key}>{row.key} details</div>)
  const props = { rows, renderRow, jobIndex: indexToolJobs(jobs, origin), streamingActive: true }
  const mounted = render(<ToolSequence {...props} />)
  expect(screen.getByText('1 failed job')).toBeVisible()
  expect(screen.queryByText('call details')).toBeNull()
  expect(screen.queryByText('Private argument')).toBeNull()
  expect(renderRow).not.toHaveBeenCalled()
  fireEvent.click(screen.getByText('1 tool call'))
  const body = await screen.findByText('call details')
  expect(body).toBeVisible()
  mounted.rerender(<ToolSequence {...props} requests={new Map([['req', { id: 'req', state: 'failed' }]])} />)
  expect(screen.getByText('call details')).toBe(body)
  expect(screen.getByText('Response interrupted')).toBeVisible()
  fireEvent.click(screen.getByText('1 tool call'))
  await waitFor(() => expect(screen.queryByText('call details')).toBeNull())
})

it('matches failed orphan results only to the exact operation owner', () => {
  const props = { rows: [output], renderRow: () => null, streamingActive: true }
  const mounted = render(<ToolSequence {...props} jobIndex={indexToolJobs(jobs, { ...origin, incarnation: 'other' })} />)
  expect(screen.getByText('Tool results')).toBeVisible()
  expect(screen.queryByText('1 failed job')).toBeNull()
  mounted.rerender(<ToolSequence {...props} jobIndex={indexToolJobs(jobs.map(job => ({ ...job, callId: 'other' })), origin)} />)
  expect(screen.queryByText('1 failed job')).toBeNull()
  mounted.rerender(<ToolSequence {...props} jobIndex={indexToolJobs(jobs, origin)} />)
  expect(screen.getByText('1 failed job')).toBeVisible()
})

it('shows observed pending work without treating a missing result as a running job', () => {
  const props = { rows: [call], renderRow: () => null, streamingActive: false }
  const mounted = render(<ToolSequence {...props} jobIndex={indexToolJobs([], origin)} />)
  expect(screen.queryByText(/running job/)).toBeNull()
  mounted.rerender(<ToolSequence {...props} jobIndex={indexToolJobs(jobs.map(job => ({ ...job, state: 'running' })), origin)} />)
  expect(screen.getByText('1 running job')).toBeVisible()
})
