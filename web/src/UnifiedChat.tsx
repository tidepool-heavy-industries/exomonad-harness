import { memo, useCallback, useLayoutEffect, useMemo, useRef, useState, type ReactNode, type RefObject } from 'react'
import { actorOutputKey, type ActorOutputOrigin } from './actor-output'
import { opaqueReasoning } from './HistoryItem'
import MountedForm from './MountedForm'
import { originKey, type LiveOutput, type OutputOrigin } from './live-output'
import { projectTimeline, reuseTimelineRow, type TimelineRow } from './chat-timeline'
import type { UnifiedEntry } from './conversation-client'
import { indexToolJobs, toolJobs, type ExchangeObservation, type ToolJobObservation } from './ToolActivity'
import { PresentationDetails, PresentationMemory } from './presentation-state'
import { TimelineContent, UnifiedOutput } from './ConversationContent'
import { useConversationHistory } from './useConversationHistory'
import { useConversationViewport } from './useConversationViewport'
import { hasChatSelection, useChatSelection } from './chat-selection'
import ToolSequence from './ToolSequence'
import { groupToolSequences } from './tool-sequences'
import { notebookPublications, type DisplayRow } from './notebook-publications'
import './UnifiedChat.css'

export { decodeUnifiedPage } from './conversation-client'
export type { UnifiedEntry, UnifiedPage } from './conversation-client'

export interface UnifiedChatProps {
  viewportRef?: RefObject<HTMLElement>
  contentRef?: RefObject<HTMLElement>
  viewportKey?: string
  jobs?: readonly ToolJobObservation[]
  origin: ActorOutputOrigin; requestId?: string; revision?: string; ready: boolean; active: boolean; onAuthExpired?: () => void; legacy?: ReactNode
  liveOutput?: readonly LiveOutput[]; modelOrigin?: OutputOrigin; requests?: ReadonlyMap<string, ExchangeObservation>
}
const noOutput: readonly LiveOutput[] = []
const noJobs: readonly ToolJobObservation[] = []

export default memo(function UnifiedChat(props: UnifiedChatProps) {
  const key = props.viewportKey ?? actorOutputKey(props.origin)
  return <UnifiedChatView key={key} {...props} viewportKey={key} />
})

function UnifiedChatView({ viewportRef, contentRef, viewportKey, origin, requestId, revision, ready, active, onAuthExpired, legacy, liveOutput = noOutput, requests, jobs = noJobs, modelOrigin }: UnifiedChatProps & { viewportKey: string }) {
  const attention = useRef<HTMLElement>(null)
  const viewport = useConversationViewport(viewportKey, viewportRef, contentRef, attention)
  const { section, pinned, reading, newActivity } = viewport
  const history = useConversationHistory({ origin, requestId, revision, ready, active, onAuthExpired }, viewport)
  const { page, entries, older, issue, loadingOlder, windowed, loadOlder, refresh } = history
  const historyActions = useRef(history)
  useLayoutEffect(() => { historyActions.current = history })
  const refreshHistory = useCallback(() => historyActions.current.refresh(), [])
  const updateForm = useCallback((form: Parameters<typeof history.updateForm>[0]) => historyActions.current.updateForm(form), [])

  const lastFormJump = useRef<string>()
  const observedFinals = useRef<ReadonlySet<string>>(new Set())
  const committedRows = useRef(new Map<string, TimelineRow>())
  const rowMemory = useRef(new Map<string, Map<string, boolean>>())
  const modelId = modelOrigin && originKey(modelOrigin)
  const outputOriginId = actorOutputKey(origin)
  const scopedOutput = useMemo(() => modelId ? liveOutput.filter(item => originKey(item.origin) === modelId) : noOutput, [liveOutput, modelId])
  const jobIndex = useMemo(() => indexToolJobs(jobs, modelOrigin), [jobs, modelId])
  const pagedRequests = older !== null ? requests : undefined
  const { rows, groups, rowIndex, memories, finals, publications, opaque } = useMemo(() => {
    const projected = projectTimeline(origin, entries, scopedOutput, modelOrigin, pagedRequests)
    // Window eviction cannot revoke an exact publication already rendered here.
    const finals = new Set([...observedFinals.current].filter(key => projected.previewKeys.has(key)))
    for (const row of projected.rows) if (row.kind !== 'live' && projected.previewKeys.has(row.key)) finals.add(row.key)
    const rows = projected.rows.filter(row => row.kind !== 'live' || !finals.has(row.key))
      .map(row => reuseTimelineRow(committedRows.current.get(row.key), row))
    const rowIndex = new Map(rows.map(row => [row.key, row]))
    const memories = new Map(rows.map(row => [row.key, rowMemory.current.get(row.key) ?? new Map<string, boolean>()]))
    const publications = notebookPublications(rows)
    const opaque = new Map<string, Extract<UnifiedEntry, { kind: 'message' }>>()
    for (const row of rows) {
      if (row.kind === 'entry' && row.entry.kind === 'message' && opaqueReasoning(row.entry)) opaque.set(row.key, row.entry)
    }
    const visible = rows.filter(row => !publications.cellByPublication.has(row.key) && !opaque.has(row.key))
    const groups = groupToolSequences(visible).map(group => group.kind === 'row'
      ? group
      : { ...group, memories: group.rows.map(row => memories.get(row.key)!) })
    return { rows, groups, rowIndex, memories, finals, publications, opaque }
  }, [entries, scopedOutput, outputOriginId, modelId, pagedRequests])
  useLayoutEffect(() => {
    committedRows.current = rowIndex
    rowMemory.current = memories
    observedFinals.current = finals
  }, [rowIndex, memories, finals])

  const openForms = useMemo(() => entries.filter((entry): entry is Extract<UnifiedEntry, { kind: 'form' }> => entry.kind === 'form' && entry.form.state === 'open'), [entries])
  function jumpToForm() {
    const index = openForms.findIndex(entry => entry.form.opening.mountId === lastFormJump.current)
    const next = openForms[(index + 1) % openForms.length]
    if (!next) return
    lastFormJump.current = next.form.opening.mountId
    const form = [...(section.current?.querySelectorAll<HTMLElement>('[data-mount-id]') ?? [])].find(element => element.dataset.mountId === next.form.opening.mountId)
    if (!form) return
    const target = form.querySelector<HTMLElement>('input:not(:disabled), textarea:not(:disabled), select:not(:disabled)') ?? form
    viewport.revealRow(form, target)
  }
  const previousLive = useRef(scopedOutput)
  useChatSelection(section, entries, scopedOutput)
  useLayoutEffect(() => {
    if (previousLive.current !== scopedOutput && scopedOutput.length && (!pinned.current || hasChatSelection(section.current))) viewport.notifyActivity()
    previousLive.current = scopedOutput
    viewport.refreshLayout(!!page)
  }, [entries, scopedOutput, page, active])

  const [jumpTarget, setJumpTarget] = useState<string>()
  useLayoutEffect(() => {
    if (jumpTarget && viewport.revealRow(jumpTarget)) setJumpTarget(undefined)
  }, [jumpTarget, rows])
  function returnToLatest() {
    viewport.jumpToLatest()
    history.returnToLatest()
  }
  const failedRequests = useMemo(() => {
    const requestIds = new Set(entries.flatMap(entry => entry.kind === 'message' ? [entry.requestId] : []))
    return [...(requests?.values() ?? [])].filter(item => item.state === 'failed' && requestIds.has(item.id))
  }, [requests, entries])
  const restoringCell = viewport.restoringKey ? publications.cellByPublication.get(viewport.restoringKey) : undefined
  const renderRow = useCallback((row: TimelineRow, inline = false) => {
    const request = row.kind === 'live' ? row.live[0]?.requestId : row.entry.kind === 'message' ? row.entry.requestId : undefined
    const exchange = request ? requests?.get(request) : undefined
    const matchedJobs = row.kind === 'activity' ? toolJobs(jobIndex, row.entry.tool?.operation) : undefined
    return <TimelineItem key={row.key} row={row} inline={inline} memory={memories.get(row.key)!} origin={origin} ready={ready} active={active}
      exchange={exchange} jobs={matchedJobs} publications={publications.byCell.get(row.key)} revealDetails={restoringCell === row.key} onRevealActivity={setJumpTarget} onAuthExpired={onAuthExpired} onExpanded={refreshHistory} updateForm={updateForm} />
  }, [memories, outputOriginId, ready, active, requests, jobIndex, onAuthExpired, refreshHistory, updateForm, publications, restoringCell])
  const groupElements = useMemo(() => groups.map(group => group.kind === 'row' ? renderRow(group.row, true)
    : <div role="listitem" key={group.key} data-timeline-key={group.key} className="tool-sequence-row"><ToolSequence memories={group.memories}
      reveal={group.rows.some(row => row.key === jumpTarget || row.key === viewport.restoringKey)}
      streamingActive={ready && active} rows={group.rows} renderRow={renderRow} requests={requests} jobIndex={jobIndex} /></div>),
  [groups, renderRow, jumpTarget, viewport.restoringKey, ready, active, requests, jobIndex])

  return <section ref={section} className="unified-chat" aria-label="Conversation" aria-busy={ready && !page}>
    {active && openForms.length > 0 && <nav ref={attention} className="chat-attention" aria-label="Pending responses">
      <span role="status">{openForms.length} {openForms.length === 1 ? 'response' : 'responses'} needed <small>in loaded history{!ready ? ' · reconnect to respond' : ''}</small></span>
      <button type="button" onClick={jumpToForm}>{openForms.length === 1 ? 'Jump to form' : 'Jump to next form'}</button>
    </nav>}
    <h2 className="visually-hidden">Conversation</h2>
    <div className="conversation-history-actions">
      <button type="button" disabled={!ready} onClick={refresh}>Refresh conversation</button>
    </div>
    {!ready && <p role="status">Host unavailable; retained conversation entries remain visible.</p>}
    {!modelOrigin && liveOutput.length > 0 && <p role="status">Live output is unavailable for this actor.</p>}
    {issue && <div role="alert"><p>{issue}</p><button type="button" disabled={!ready} onClick={refresh}>Retry conversation</button></div>}
    {older !== null && <button type="button" className="load-older" disabled={!ready || loadingOlder} onClick={() => void loadOlder()}>{loadingOlder ? 'Loading older messages…' : 'Load older messages'}</button>}
    {page?.legacyHistory && older === null && <PresentationDetails memoryKey="legacy-history" summary="Legacy message history" lazy>
      <p className="meta">Older messages use retained request order. Their order relative to displays and forms is unavailable before sequence {page.cutoverSequence}.</p>
      {legacy}
    </PresentationDetails>}
    {opaque.size > 0 && <PresentationDetails memoryKey="exchange-details" className="timeline-metadata" summary="Exchange details" lazy>
      {[...opaque].map(([key, entry]) => <p key={key}>Sequence {entry.sequence} · exchange {entry.requestId} · position {entry.position} · No readable reasoning</p>)}
    </PresentationDetails>}
    {failedRequests.map(item => <div className="error" role="alert" key={item.id}><strong>Response interrupted</strong><details><summary>Response details</summary><p>{item.detail ?? 'The model request failed.'}</p>{item.id}</details></div>)}
    <div className="unified-entries" role="list" aria-label="Conversation entries">{groupElements}</div>
    {(windowed || viewport.positionUnavailable) && <div className="history-controls">
      <p className="meta">{viewport.positionUnavailable ? 'Your previous reading position is outside the loaded messages.' : 'Showing a bounded history window. Additional messages remain in retained history.'}</p>
      <button type="button" onClick={returnToLatest}>Return to latest messages</button>
    </div>}
    {page && !entries.length && !scopedOutput.length && !page.legacyHistory && !issue && <p>No conversation entries have been retained yet.</p>}
    {(reading || newActivity) && <div className="chat-follow-controls">
      <button type="button" className="new-activity" onClick={returnToLatest}>{newActivity ? 'New activity ↓' : 'Jump to latest ↓'}</button>
    </div>}
  </section>
}

interface ItemProps {
  row: TimelineRow
  inline: boolean
  memory: Map<string, boolean>
  origin: ActorOutputOrigin
  ready: boolean
  active: boolean
  exchange?: ExchangeObservation
  jobs?: readonly ToolJobObservation[]
  publications?: readonly DisplayRow[]
  revealDetails?: boolean
  onRevealActivity: (key: string) => void
  onAuthExpired?: () => void
  onExpanded: () => void
  updateForm: ReturnType<typeof useConversationHistory>['updateForm']
}

const TimelineItem = memo(function TimelineItem({ row, inline, memory, origin, ready, active, exchange, jobs, publications, revealDetails, onRevealActivity, onAuthExpired, onExpanded, updateForm }: ItemProps) {
  const renderOutput = (entry: DisplayRow['entry']) => <UnifiedOutput entry={entry} origin={origin} ready={ready} active={active} onAuthExpired={onAuthExpired} onExpanded={onExpanded} />
  const displays = publications?.map(({ key, entry }) => <div key={key} tabIndex={-1} data-timeline-key={key} data-sequence={entry.sequence}>
    {renderOutput(entry)}
    <PublicationDetails entry={entry} />
  </div>)
  return <div role="listitem" className="timeline-row" tabIndex={-1} data-timeline-key={row.key} data-sequence={'entry' in row ? row.entry.sequence : undefined}>
    <PresentationMemory memory={memory}><TimelineContent inline={inline} onRevealActivity={onRevealActivity} row={row} streamingActive={ready && active} exchange={exchange} jobs={jobs} publications={displays} revealDetails={revealDetails} /></PresentationMemory>
    {row.kind === 'entry' && row.entry.kind === 'output' && renderOutput(row.entry)}
    {row.kind === 'entry' && row.entry.kind === 'form' && <MountedForm form={row.entry.form} ready={ready} active={active} onAuthExpired={onAuthExpired} onStateChange={updateForm} />}
    {'entry' in row && row.entry.kind !== 'message' && <PublicationDetails entry={row.entry} />}
  </div>
})


function PublicationDetails({ entry }: { entry: Exclude<UnifiedEntry, { kind: 'message' }> }) {
  return <details className="timeline-metadata"><summary>Publication details</summary><p>Sequence {entry.sequence}</p>
    {entry.kind === 'oversized' && <p>Exchange {entry.requestId} · position {entry.position}</p>}
  </details>
}
