import { memo, useLayoutEffect, useMemo, useState, type ReactNode } from 'react'
import type { TimelineRow } from './chat-timeline'
import { toolCallName, toolJobs, visibleJobState, type ExchangeObservation, type ToolJobIndex, type ToolJobObservation } from './ToolActivity'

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
  const observedJobs = new Map<string, ToolJobObservation>()
  let calls = 0
  let name: string | undefined
  let streaming = false
  let interrupted = false
  for (const row of rows) {
    if (row.kind === 'activity' || row.kind === 'result') {
      for (const job of toolJobs(jobIndex, row.entry.tool?.operation)) observedJobs.set(job.id, job)
      interrupted ||= requests?.get(row.entry.requestId)?.state === 'failed'
    }
    if (row.kind === 'activity' || row.kind === 'live') {
      calls++
      name = row.kind === 'activity' ? toolCallName(row.entry) : row.live.find(item => item.toolName)?.toolName ?? undefined
    }
    if (row.kind === 'live') {
      streaming ||= row.live.some(item => item.streaming)
      interrupted ||= row.live.some(item => requests?.get(item.requestId)?.state === 'failed')
    }
  }
  const jobStates = new Map<string, number>()
  for (const { state } of observedJobs.values()) {
    if (visibleJobState(state)) jobStates.set(state, (jobStates.get(state) ?? 0) + 1)
  }
  return { calls, name, jobStates, interrupted, streaming }
}

export default memo(function ToolSequence({ rows, renderRow, requests, jobIndex, streamingActive, memories, reveal }: Props) {
  const [localOpen, setLocalOpen] = useState(false)
  const open = !!reveal || (memories ? memories.some(memory => memory.get('tool-sequence')) : localOpen)
  const { calls, name, jobStates, interrupted, streaming } =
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
      <span className="tool-sequence-title">{calls ? `${calls} tool ${calls === 1 ? 'call' : 'calls'}` : 'Tool results'}</span>
      {calls === 1 && name && <span className="tool-sequence-state">{name}</span>}
      {streaming && streamingActive && !interrupted && <span className="tool-sequence-state">Streaming input</span>}
      {[...jobStates].map(([state, count]) => <span
        className={state === 'failed' || state === 'interrupted' || state === 'cancellation_unconfirmed' ? 'tool-sequence-state tool-sequence-issue' : 'tool-sequence-state'}
        key={state}>{count} {state.replaceAll('_', ' ')} {count === 1 ? 'job' : 'jobs'}</span>)}
      {interrupted && <span className="tool-sequence-state tool-sequence-issue">Response interrupted</span>}
    </summary>
    {open && <div role="list" aria-label="Tool calls and results">{rows.map(row => renderRow(row))}</div>}
  </details>
})
