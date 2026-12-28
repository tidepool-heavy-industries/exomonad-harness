import { useMemo, type ReactNode } from 'react'
import './ToolActivity.css'
import { usePresentationChoice } from './presentation-state'
import HistoryItem, { readable, haskellSource, ordinaryItem } from './HistoryItem'
import { MessageContent, useStreamingText } from './MessagePresentation'
import { PresentationDetails, PresentationMemory } from './presentation-state'
import type { MessageEntry, TimelineRow, ToolOperation, ToolResultRow } from './chat-timeline'
import type { HarnessViewModel } from './view-model'
import { originKey, type LiveOutput, type OutputOrigin } from './live-output'
import { isNotebookActivity } from './tool-sequences'

export type ExchangeObservation = Pick<HarnessViewModel['timeline'][number], 'id' | 'state' | 'detail' | 'failure' | 'startedAtMs' | 'endedAtMs' | 'parentId'>
export type ToolJobObservation = HarnessViewModel['timeline'][number]

export interface ToolJobIndex {
  origin?: string
  requests: ReadonlyMap<string, ReadonlyMap<string, readonly ToolJobObservation[]>>
}
const noJobs: readonly ToolJobObservation[] = []

export function indexToolJobs(jobs: readonly ToolJobObservation[], origin?: OutputOrigin): ToolJobIndex {
  const requests = new Map<string, Map<string, ToolJobObservation[]>>()
  if (origin) for (const job of jobs) {
    if (job.kind !== 'job' || !job.requestId || !job.callId) continue
    const calls = requests.get(job.requestId) ?? new Map<string, ToolJobObservation[]>()
    if (!requests.has(job.requestId)) requests.set(job.requestId, calls)
    const matches = calls.get(job.callId)
    if (matches) matches.push(job)
    else calls.set(job.callId, [job])
  }
  return { origin: origin && originKey(origin), requests }
}

export function toolJobs(index: ToolJobIndex, operation?: ToolOperation): readonly ToolJobObservation[] {
  return operation && index.origin === originKey(operation.origin)
    ? index.requests.get(operation.request)?.get(operation.call) ?? noJobs
    : noJobs
}

/** Quiet statuses come from observed jobs. Full settlement evidence remains in the disclosure. */
export function visibleJobState(state: string): boolean {
  return ['queued', 'pending', 'running', 'failed', 'cancelled', 'interrupted', 'cancellation_unconfirmed'].includes(state)
}

export default function ToolActivity({ row, streamingActive, exchange, jobs = noJobs, publications, revealDetails }: {
  row: Extract<TimelineRow, { kind: 'activity' | 'live' }>; streamingActive: boolean; exchange?: ExchangeObservation; jobs?: readonly ToolJobObservation[]; publications?: ReactNode; revealDetails?: boolean
}) {
  const notebook = isNotebookActivity(row)
  const entry = row.kind === 'activity' ? row.entry : undefined
  const view = entry ? readable(entry.item) : undefined
  const results = row.kind === 'activity' ? row.results : []
  const name = entry ? toolCallName(entry) : row.kind === 'live' ? row.live.find(item => item.toolName)?.toolName ?? 'Tool call' : 'Tool call'
  const interrupted = row.kind === 'live' && exchange?.state === 'failed'
  const streaming = row.kind === 'live' && streamingActive && row.live.some(item => item.streaming)
  const inputStatus = interrupted ? 'Interrupted input preview' : streaming ? 'Streaming input' : 'Input preview'
  const resultStatus = entry?.tool ? 'No result loaded' : 'Operation ownership unavailable'
  const status = row.kind === 'live' ? inputStatus : results.length === 0 ? resultStatus : notebook ? undefined : 'Result retained'
  const jobStates = [...new Set(jobs.filter(job => visibleJobState(job.state)).map(job => job.state))]
  const notices = [...jobStates.map(state => `Job ${state.replaceAll('_', ' ')}`), ...(status ? [status] : [])]
  const issue = interrupted || jobStates.some(state => state === 'failed' || state === 'interrupted' || state === 'cancellation_unconfirmed')
  const details = <PresentationDetails memoryKey="execution" className="execution-log" summary={notebook ? 'Cell details' : 'Tool evidence'} reveal={revealDetails} lazy>
    <ToolExecutionEvidence entry={entry} results={results} jobs={jobs} exchange={exchange} />
    {publications}
  </PresentationDetails>
  const title = <header className="tool-heading">
    <h3>{notebook ? 'Haskell' : name}</h3>
    {notices.length > 0 && <span className={issue ? 'tool-status tool-status-issue' : 'tool-status'}>{notices.join(' · ')}</span>}
    {notebook && details}
  </header>
  const hasSource = row.kind === 'live' ? row.live.length > 0 : Boolean(view?.texts.length)
  const heading = notebook && hasSource ? title : undefined
  return <section className={notebook ? 'tool-activity notebook-cell' : 'tool-activity'} aria-label={`${name} tool call`}>
    {heading === undefined && title}
    <div className="tool-source" translate="no">{row.kind === 'live'
      ? row.live.map((item, index) => <LiveToolContent key={index} item={item} streamingActive={streamingActive} index={index}
        notebook={notebook} heading={index === 0 ? heading : undefined} />)
      : view?.texts.map((part, index) => <MessageContent key={index} text={part.text} copyText={part.copyText} language={part.language}
        label={part.label} memoryKey={`part:${index}`} bounded showLanguage={!notebook} heading={index === 0 ? heading : undefined} />)}</div>
    {entry && !view && <HistoryItem listItem={false} diagnostics={false} entry={{ position: entry.position, hash: entry.hash, item: entry.item }} />}
    {row.kind === 'live' && row.live.some(item => item.overflow) && <p className="tool-preview-notice">Partial input preview</p>}
    {results.length > 0 && <div className="tool-results">
      {!notebook && <h4>Result</h4>}
      {results.map((result, index) => <ToolOutput key={result.key} result={result} notebook={notebook} first={index === 0} />)}
    </div>}
    {!notebook && details}
  </section>
}

function ToolOutput({ result, notebook, first }: { result: ToolResultRow; notebook: boolean; first: boolean }) {
  const entry = result.entry
  const view = readable(ordinaryItem(entry))
  const parts = view?.texts.filter(part => part.text !== '')
  const heading = notebook && first ? <h4>Output</h4> : undefined
  return <div className="tool-result" data-timeline-key={notebook ? result.key : undefined}
    data-sequence={notebook ? entry.sequence : undefined} tabIndex={notebook ? -1 : undefined}>
    <PresentationMemory namespace={`result:${entry.sequence}`}>
      {!view ? <>{heading}<HistoryItem listItem={false} diagnostics={false} entry={entry} /></>
        : !parts?.length ? <>{heading}<p className="tool-status">No text output</p></>
        : parts.map((part, index) => <MessageContent key={index} text={part.text} copyText={part.copyText}
          label={`Result ${entry.sequence}`} memoryKey={`result:${index}`} bounded
          heading={notebook ? index === 0 && heading ? heading : null : undefined} />)}
    </PresentationMemory>
  </div>
}

function ToolExecutionEvidence({ entry, results, jobs, exchange }: {
  entry?: MessageEntry; results: readonly ToolResultRow[]; jobs: readonly ToolJobObservation[]; exchange?: ExchangeObservation
}) {
  const elapsed = exchange?.startedAtMs !== undefined && exchange.endedAtMs !== undefined && exchange.endedAtMs >= exchange.startedAtMs
    ? (exchange.endedAtMs - exchange.startedAtMs) / 1000 : undefined
  return <>
      <h4>Execution log</h4>
      <ol>
        <li>{entry ? 'Tool input recorded.' : 'Tool input preview; execution has not been established.'}</li>
        {jobs.map(job => <li key={job.id}>Tool job {job.state}.
          {job.startedAtMs !== undefined && job.endedAtMs !== undefined && job.endedAtMs >= job.startedAtMs
            ? ` Host duration: ${new Intl.NumberFormat(undefined, { maximumFractionDigits: 3 }).format((job.endedAtMs - job.startedAtMs) / 1000)} s.` : ' Duration unavailable.'}
        </li>)}
        {results.map(result => <li key={result.key}>Tool result available.</li>)}
      </ol>
      {!results.length && entry && <p>No result is loaded for this call.{!jobs.length && ' Its execution outcome is unknown.'}</p>}
      {exchange && <p>Model exchange: {exchange.state.replaceAll('_', ' ')}{elapsed !== undefined && ` · ${new Intl.NumberFormat(undefined, { maximumFractionDigits: 3 }).format(elapsed)} s total`}.
        <span className="hint"> Exchange timing includes model activity; it is not this cell’s execution time.</span></p>}
      <p className="hint">Compiler phases and individual effects are not reported by this host interface.</p>
      {entry && <ToolEvidence entry={entry} label="Tool" />}
      {results.map(result => <ToolEvidence key={result.key} entry={result.entry} label="Result" />)}
  </>
}

function LiveToolContent({ item, streamingActive, index, notebook, heading }: {
  item: LiveOutput; streamingActive: boolean; index: number; notebook: boolean; heading?: ReactNode
}) {
  const preview = useStreamingText(item.text, item.streaming && streamingActive)
  const source = useMemo(() => haskellSource(item.toolName, item.channel === 'tool_input' ? 'custom_tool_call' : 'function_call', preview),
  [preview, item.toolName, item.channel])
  // Unidentified/incomplete JSON stays literal; only the ordinary parser extracts source.
  const copy = item.channel === 'tool_input' || source === undefined || preview !== item.text ? item.text : source
  return <MessageContent text={source ?? preview} copyText={copy} language={source !== undefined ? 'haskell' : undefined}
    label={source !== undefined || item.channel === 'tool_input' ? 'Input' : 'Arguments'} memoryKey={`part:${index}`} bounded showLanguage={!notebook} heading={heading} />
}

function ToolEvidence({ entry, label }: { entry: MessageEntry; label: 'Tool' | 'Result' }) {
  const [rawVisible, setRawVisible] = usePresentationChoice(`raw:${entry.sequence}`)
  return <div className="timeline-metadata">
    <h4>{label} details</h4>
    <p>Sequence {entry.sequence} · exchange {entry.requestId} · position {entry.position}</p><p>Hash {entry.hash}</p>
    {readable(entry.item)?.metadata?.map(field => <p key={field.label}>{field.label}: {field.value}</p>)}
    <button type="button" aria-expanded={rawVisible} onClick={() => setRawVisible(!rawVisible)}>{rawVisible ? 'Hide' : 'Show'} raw {label.toLowerCase()} item</button>
    {rawVisible && <MessageContent text={JSON.stringify(entry.item, null, 2)} label={`Raw ${label.toLowerCase()} item`} />}
  </div>
}

export function toolCallName(entry: MessageEntry): string {
  const item = ordinaryItem(entry)
  return item && typeof item === 'object' && 'name' in item && typeof item.name === 'string' ? item.name : 'Tool call'
}
