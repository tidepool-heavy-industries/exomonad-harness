import { memo, useLayoutEffect, useMemo, useState, type ReactNode } from 'react'
import type { TimelineRow } from './chat-timeline'
import { resultExcerpt, toolCallName, toolInputExcerpt, toolJobs, type ExchangeObservation, type ToolJobIndex, type ToolJobObservation } from './ToolActivity'
import { ordinaryItem } from './HistoryItem'
import { compareDecimal } from './decimal'

interface Props {
  memories?: readonly Map<string, boolean>[]
  reveal?: boolean
  streamingActive: boolean
  rows: readonly TimelineRow[]
  renderRow: (row: TimelineRow) => ReactNode
  requests?: ReadonlyMap<string, ExchangeObservation>
  jobIndex: ToolJobIndex
}

function summarize(rows: Props['rows'], jobIndex: ToolJobIndex, requests?: Props['requests']) {
  const results = new Map<string, Extract<TimelineRow, { kind: 'result' }>>()
  const observedJobs = new Map<string, ToolJobObservation>()
  const inputs: Extract<TimelineRow, { kind: 'activity' | 'live' }>[] = []
  let streaming = false
  let interrupted = false
  for (const row of rows) {
    if (row.kind === 'activity' || row.kind === 'result') {
      for (const job of toolJobs(jobIndex, row.entry.tool?.operation)) observedJobs.set(job.id, job)
      interrupted ||= requests?.get(row.entry.requestId)?.state === 'failed'
    }
    if (row.kind === 'result') results.set(row.entry.sequence, row)
    if (row.kind === 'activity' || row.kind === 'live') inputs.push(row)
    if (row.kind === 'live') {
      streaming ||= row.live.some(item => item.streaming)
      interrupted ||= row.live.some(item => requests?.get(item.requestId)?.state === 'failed')
    }
  }
  const jobStates = new Map<string, number>()
  for (const job of observedJobs.values()) jobStates.set(job.state, (jobStates.get(job.state) ?? 0) + 1)
  const failures = jobStates.get('failed') ?? 0
  jobStates.delete('failed')
  return {
    calls: inputs.length, results: results.size, failures, jobStates, interrupted, streaming,
    recentInputs: inputs.slice(-3).map(row => row.kind === 'activity'
      ? { key: row.key, name: toolCallName(row.entry), reference: `Call ${row.entry.sequence}`, preview: toolInputExcerpt(row.entry) }
      : { key: row.key, name: row.live.find(item => item.toolName)?.toolName ?? 'Tool call', reference: 'Input preview', preview: undefined }),
    recentResults: [...results.values()]
      .sort((a, b) => compareDecimal(a.entry.sequence, b.entry.sequence))
      .slice(-3).map(row => ({ entry: row.entry, invocation: row.invocation, excerpt: resultExcerpt(ordinaryItem(row.entry)) })),
  }
}

export default memo(function ToolSequence({ rows, renderRow, requests, jobIndex, streamingActive, memories, reveal }: Props) {
  const [localOpen, setLocalOpen] = useState(false)
  const open = !!reveal || (memories ? memories.some(memory => memory.get('tool-sequence')) : localOpen)
  const { calls, results, failures, jobStates, interrupted, streaming, recentInputs, recentResults } =
    useMemo(() => summarize(rows, jobIndex, requests), [rows, jobIndex, requests])
  function rememberOpen(next: boolean) {
    if (memories) for (const memory of memories) memory.set('tool-sequence', next)
    setLocalOpen(next)
  }
  useLayoutEffect(() => {
    if (reveal) rememberOpen(true)
  }, [reveal, memories])

  return <details className="tool-sequence" aria-label="Tool activity group" open={open} onToggle={event => rememberOpen(event.currentTarget.open)}>
    <summary>
      <span className="tool-sequence-title">{calls ? `${calls} tool ${calls === 1 ? 'call' : 'calls'}` : 'Tool results'}
        {results > 0 && ` · ${results} ${results === 1 ? 'result' : 'results'}`}{streaming && streamingActive && !interrupted && ' · streaming'}</span>
      <span className="tool-sequence-action">{open ? 'Hide calls and results' : 'Show calls and results'}</span>
      {[...jobStates].map(([state, count]) => <span className="tool-sequence-job" key={state}>{count} {state.replaceAll('_', ' ')} {count === 1 ? 'job' : 'jobs'}</span>)}
      {failures > 0 && <span className="tool-sequence-issue">{failures} failed {failures === 1 ? 'job' : 'jobs'}</span>}
      {interrupted && <span className="tool-sequence-issue">Response interrupted</span>}
      {recentInputs.map(input => <span className="tool-sequence-input" key={input.key}>
        <span className="tool-call-reference">{input.reference}</span> <strong>{input.name}</strong>{input.preview && <code>{input.preview}</code>}
      </span>)}
      {calls > 3 && <span className="tool-sequence-result">{calls - 3} earlier calls inside</span>}
      {results > 3 && <span className="tool-sequence-result">{results - 3} earlier result excerpts inside</span>}
      {recentResults.map(({ entry, invocation, excerpt }) => excerpt ? <span className="tool-sequence-result" key={entry.sequence}>
        <span className="tool-call-reference">{invocation ? `Result for call ${invocation.sequence}` : `Result ${entry.sequence}`}</span>{invocation && <> <strong>{toolCallName(invocation)}</strong></>}: {excerpt}
      </span> : null)}
    </summary>
    {open && <div role="list" aria-label="Tool calls and results">{rows.map(renderRow)}</div>}
  </details>
})
