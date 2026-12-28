import { useMemo } from 'react'
import './ToolActivity.css'
import { usePresentationChoice } from './presentation-state'
import HistoryItem, { readable, haskellSource, ordinaryItem } from './HistoryItem'
import { MessageContent, useStreamingText } from './MessagePresentation'
import { PresentationDetails, PresentationMemory } from './presentation-state'
import type { MessageEntry, TimelineRow, ToolOperation } from './chat-timeline'
import type { HarnessViewModel } from './view-model'
import { originKey, type LiveOutput, type OutputOrigin } from './live-output'

export type ExchangeObservation = Pick<HarnessViewModel['timeline'][number], 'id' | 'state' | 'detail' | 'failure' | 'startedAtMs' | 'endedAtMs'>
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

/** A result's publication is evidence of availability, not of successful execution. */
export default function ToolActivity({ row, streamingActive, exchange, jobs = noJobs }: {
  row: Extract<TimelineRow, { kind: 'activity' | 'live' }>; streamingActive: boolean; exchange?: ExchangeObservation; jobs?: readonly ToolJobObservation[]
}) {
  const entry = row.kind === 'activity' ? row.entry : undefined
  const view = entry ? readable(entry.item) : undefined
  const results = row.kind === 'activity' ? row.results : []
  const name = entry ? toolCallName(entry) : row.kind === 'live' ? row.live.find(item => item.toolName)?.toolName ?? 'Tool call' : 'Tool call'
  const status = row.kind === 'live'
    ? exchange?.state === 'failed' ? 'Interrupted input preview' : row.live.some(item => item.streaming) && streamingActive ? 'Streaming input' : 'Input preview'
    : results.length ? 'Result retained' : entry?.tool ? 'No loaded result' : 'Operation ownership unavailable'
  const excerpt = results.map(result => resultExcerpt(ordinaryItem(result))).find(Boolean)
  return <section className="tool-activity" aria-label={`${name} tool call`}>
    <header className="tool-heading"><div className="tool-call-identity"><h3>{name}</h3>{entry && <span className="tool-call-reference">Call {entry.sequence}</span>}</div><span className="tool-status">{jobs.length ? `${jobs.map(job => `Tool ${job.state.replaceAll('_', ' ')}`).join(' · ')} · ` : ''}{status}</span></header>
    {excerpt && <p className="tool-result-excerpt"><strong>Result excerpt:</strong> {excerpt}</p>}
    <div className="tool-source" translate="no">{row.kind === 'live'
      ? row.live.map((item, index) => <LiveToolContent key={index} item={item} streamingActive={streamingActive} index={index} />)
      : view?.texts.map((part, index) => <MessageContent key={index} text={part.text} copyText={part.copyText} language={part.language}
        label={part.label} memoryKey={`part:${index}`} bounded />)}</div>
    {entry && !view && <HistoryItem listItem={false} diagnostics={false} entry={{ position: entry.position, hash: entry.hash, item: entry.item }} />}
    {row.kind === 'live' && row.live.some(item => item.overflow) && <p className="hint">Partial live preview. Completed content will be available in retained history.</p>}
    {results.length > 0 && <div className="tool-results"><h4>Result</h4>{results.map(result => {
      const resultView = readable(ordinaryItem(result))
      return <PresentationMemory key={result.sequence} namespace={`result:${result.sequence}`}>{resultView ? resultView.texts.map((part, index) =>
        <MessageContent key={index} text={part.text} copyText={part.copyText} label={`Result ${result.sequence}`} memoryKey={`result:${index}`} bounded />)
        : <HistoryItem listItem={false} diagnostics={false} entry={{ position: result.position, hash: result.hash, item: result.item, modelItem: result.modelItem }} />}
      </PresentationMemory>
    })}</div>}
    <PresentationDetails memoryKey="execution" className="execution-log" summary="Tool evidence" lazy>
      <ToolExecutionEvidence entry={entry} results={results} jobs={jobs} exchange={exchange} />
    </PresentationDetails>
  </section>
}

function ToolExecutionEvidence({ entry, results, jobs, exchange }: {
  entry?: MessageEntry; results: readonly MessageEntry[]; jobs: readonly ToolJobObservation[]; exchange?: ExchangeObservation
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
        {results.map(result => <li key={result.sequence}>Tool result available.</li>)}
      </ol>
      {!results.length && entry && <p>No result is loaded for this call.{!jobs.length && ' Its execution outcome is unknown.'}</p>}
      {exchange && <p>Model exchange: {exchange.state.replaceAll('_', ' ')}{elapsed !== undefined && ` · ${new Intl.NumberFormat(undefined, { maximumFractionDigits: 3 }).format(elapsed)} s total`}.
        <span className="hint"> Exchange timing includes model activity; it is not this cell’s execution time.</span></p>}
      <p className="hint">Compiler phases and individual effects are not reported by this host interface.</p>
      {entry && <ToolEvidence entry={entry} label="Tool" />}
      {results.map(result => <ToolEvidence key={result.sequence} entry={result} label="Result" />)}
  </>
}

function LiveToolContent({ item, streamingActive, index }: { item: LiveOutput; streamingActive: boolean; index: number }) {
  const preview = useStreamingText(item.text, item.streaming && streamingActive)
  const source = useMemo(() => haskellSource(item.toolName, item.channel === 'tool_input' ? 'custom_tool_call' : 'function_call', preview),
  [preview, item.toolName, item.channel])
  // Unidentified/incomplete JSON stays literal; only the ordinary parser extracts source.
  const copy = item.channel === 'tool_input' || source === undefined || preview !== item.text ? item.text : source
  return <MessageContent text={source ?? preview} copyText={copy} language={source !== undefined ? 'haskell' : undefined}
    label={source !== undefined || item.channel === 'tool_input' ? 'Input' : 'Arguments'} memoryKey={`part:${index}`} bounded />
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

/** Call references use the input's publication sequence, not an inferred execution order. */
export function toolCallName(entry: MessageEntry): string {
  const item = ordinaryItem(entry)
  return item && typeof item === 'object' && 'name' in item && typeof item.name === 'string' ? item.name : 'Tool call'
}

export function toolInputExcerpt(entry: MessageEntry): string | undefined {
  const item = ordinaryItem(entry)
  if (!item || typeof item !== 'object') return undefined
  if ('input' in item && typeof item.input === 'string') return literalExcerpt(item.input)
  if (!('arguments' in item)) return undefined
  const source = haskellSource(toolCallName(entry), 'function_call', item.arguments)
  const input = source ?? (typeof item.arguments === 'string' ? item.arguments : undefined)
  return input === undefined ? undefined : literalExcerpt(input)
}

/** Literal excerpt only: publication never establishes an execution outcome. */
export function resultExcerpt(item: unknown): string | undefined {
  if (!item || typeof item !== 'object' || !('output' in item)) return undefined
  const output = item.output
  const texts = typeof output === 'string' ? [output] : Array.isArray(output)
    ? output.flatMap(block => block && typeof block === 'object' && ['text', 'output_text'].includes(block.type) && typeof block.text === 'string' ? [block.text] : []) : []
  for (const text of texts) {
    const excerpt = literalExcerpt(text)
    if (excerpt) return excerpt
  }
  return undefined
}

/** Keep previews literal and bounded without splitting a retained multi-line value. */
export function literalExcerpt(text: string): string | undefined {
  const line = /\S[^\r\n]*/.exec(text)?.[0]?.trim()
  return line ? line.length > 180 ? `${line.slice(0, 180).replace(/[\uD800-\uDBFF]$/, '')}…` : line : undefined
}
