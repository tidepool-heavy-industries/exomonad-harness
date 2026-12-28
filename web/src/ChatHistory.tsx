import OversizedOutput from './OversizedOutput'
import { useEffect, useRef, useState } from 'react'
import { visibleOutput, outputKey, outputLabels, type LiveOutput, type HistoryRevision } from './live-output'
import HistoryItem from './HistoryItem'
import { HistoryReadError, MAX_HISTORY_BYTES, readHistoryPage, type HistoryPage } from './history-client'
import type { HarnessViewModel } from './view-model'

const MAX_REQUESTS = 8
const MAX_ITEMS = 200
interface Cursor { requestId: string; offset: string }
interface Loaded { cursor: Cursor; page: HistoryPage }
interface RetainedSlice { browsing?: Cursor; backStack: Cursor[]; pages: Loaded[]; failures: Map<string, RequestStatus> }
const retainedSlices = new Map<string, RetainedSlice>()
const MAX_RETAINED_SLICES = 4
const MAX_CURSOR_HISTORY = 32

/** Message content stays in memory and is cleared on deliberate signout. */
export function clearChatHistoryRetention() { retainedSlices.clear() }

function retainSlice(key: string, slice: RetainedSlice) {
  retainedSlices.delete(key)
  retainedSlices.set(key, slice)
  while (retainedSlices.size > MAX_RETAINED_SLICES) retainedSlices.delete(retainedSlices.keys().next().value!)
}
type RequestStatus = Pick<HarnessViewModel['timeline'][number], 'id' | 'state' | 'detail' | 'failure'>

function FailedExchange({ request }: { request: RequestStatus }) {
  const failure = request.failure
  const diagnostic = failure?.kind === 'http' ? failure.diagnostic : undefined
  return <div className="error" role="alert" aria-label={`Failed exchange ${request.id}`}>
    <strong>Response interrupted</strong>
    <details><summary>Response details</summary>
    <p className="meta">Exchange {request.id}</p>
    {failure?.kind === 'authentication' ? <p>Provider authentication failed. Check the host's provider credentials before sending a new reply.</p> :
      failure?.kind === 'http' ? <>
        <p>Provider returned HTTP {failure.status}.</p>
        {diagnostic && <>
          {diagnostic.message && <p>{diagnostic.message}</p>}
          <dl>{diagnostic.code && <><dt>Code</dt><dd>{diagnostic.code}</dd></>}
            {diagnostic.error_type && <><dt>Type</dt><dd>{diagnostic.error_type}</dd></>}
            {diagnostic.param && <><dt>Parameter</dt><dd>{diagnostic.param}</dd></>}</dl>
        </>}
      </> : <p>{request.detail ?? 'The model request failed.'}</p>}
    </details>
  </div>
}

interface ChatHistoryProps {
  liveOutput?: readonly LiveOutput[]; historyRevisions?: readonly HistoryRevision[]; active?: boolean; legacy?: boolean
  requestId: string; requests: ReadonlyMap<string, RequestStatus>; refreshKey: string; ready: boolean; onAuthExpired?: () => void; cacheKey?: string
}

export default function ChatHistory({ cacheKey, legacy = false, ...props }: ChatHistoryProps) {
  const scope = legacy ? 'legacy' : 'request'
  // Browsing offsets and retained pages belong to the same server projection.
  const retentionKey = cacheKey ? JSON.stringify([scope, cacheKey]) : undefined
  return <RequestHistory key={retentionKey ?? scope} {...props} legacy={legacy} cacheKey={retentionKey} />
}

/** The store retains request-local items; only its parent edges establish lineage. */
function RequestHistory({ requestId, requests, refreshKey, ready, onAuthExpired, cacheKey, liveOutput = [], historyRevisions = [], active = true, legacy = false }: ChatHistoryProps) {
  const initial = useRef(cacheKey ? retainedSlices.get(cacheKey) : undefined)
  const [browsing, setBrowsing] = useState<Cursor | undefined>(initial.current?.browsing)
  const [backStack, setBackStack] = useState<Cursor[]>(initial.current?.backStack ?? [])
  const cursor = browsing ?? { requestId, offset: '0' }
  const [pages, setPages] = useState<Loaded[]>(initial.current?.pages ?? [])
  const [loading, setLoading] = useState(false)
  const [error, setError] = useState('')
  const [attempt, setAttempt] = useState(0)
  const retainedFailures = useRef(new Map<string, RequestStatus>(initial.current?.failures))
  initial.current = undefined
  const auth = useRef(onAuthExpired)
  auth.current = onAuthExpired
  // Remember proven request IDs across progressive loads; presentation changes
  // must not restart those loads or relabel a predecessor's live output.
  const provenLineage = useRef(new Set([cursor.requestId, ...pages.map(({page}) => page.requestId)]))
  for (const id of [cursor.requestId, ...pages.map(({page}) => page.requestId)]) provenLineage.current.add(id)
  while (provenLineage.current.size > MAX_REQUESTS + 1) provenLineage.current.delete(provenLineage.current.values().next().value!)
  const observedRevisions = useRef(new Map(historyRevisions.map(revision => [revision.requestId, revision.version])))
  useEffect(() => {
    let changed = false
    for (const revision of historyRevisions) {
      const old = observedRevisions.current.get(revision.requestId)
      if (BigInt(revision.version) > BigInt(old ?? '0') && provenLineage.current.has(revision.requestId)) changed = true
      observedRevisions.current.set(revision.requestId, revision.version)
    }
    while (observedRevisions.current.size > 128) observedRevisions.current.delete(observedRevisions.current.keys().next().value!)
    if (changed) setAttempt(value => value + 1)
  }, [historyRevisions])
  useEffect(() => {
    if (!ready) { setLoading(false); return }
    const controller = new AbortController()
    setLoading(true)
    setError('')
    const loaded: Loaded[] = []
    void (async () => {
      const visited = new Set<string>()
      let next: Cursor | undefined = cursor
      let bytes = 0n
      let count = 0
      while (next && loaded.length < MAX_REQUESTS) {
        if (visited.has(next.requestId)) throw new Error('Retained history has a cyclic parent link.')
        visited.add(next.requestId)
        const page: HistoryPage = await (legacy
          ? readHistoryPage(next.requestId, next.offset, controller.signal, true)
          : readHistoryPage(next.requestId, next.offset, controller.signal))
        if (controller.signal.aborted) return
        const pageBytes = page.items.reduce((total, entry) => total + BigInt(entry.byteLen), 0n)
        if (loaded.length && (bytes + pageBytes > BigInt(MAX_HISTORY_BYTES) || count + page.items.length > MAX_ITEMS)) break
        loaded.push({ cursor: next, page })
        // Show the newest retained response before reading potentially slow ancestors.
        setPages([...loaded].reverse())
        bytes += pageBytes
        count += page.items.length
        // Offset paging stays within one request. Never silently omit a large item.
        if (page.nextOffset !== null || next.offset !== '0') break
        next = page.parentId === null ? undefined : { requestId: page.parentId, offset: '0' }
      }
      if (!controller.signal.aborted) setPages(loaded.reverse())
    })().catch((cause: unknown) => {
      if (controller.signal.aborted) return
      if (loaded.length) setPages(previous => previous.length ? previous : [...loaded].reverse())
      setError(cause instanceof Error ? cause.message : 'Conversation history failed.')
      if (cause instanceof HistoryReadError && cause.kind === 'authentication') auth.current?.()
    }).finally(() => { if (!controller.signal.aborted) setLoading(false) })
    return () => controller.abort()
  }, [cursor.requestId, cursor.offset, refreshKey, ready, attempt, legacy])
  const loadedHashes = new Map(pages.map(({page}) => [page.requestId, new Set(page.items.map(item => item.hash))]))
  const output = browsing ? [] : visibleOutput(liveOutput.filter(item => item.requestId === requestId || loadedHashes.has(item.requestId)), loadedHashes)
  const oldest = pages[0]
  const paged = pages.find(({ page }) => page.nextOffset !== null)
  // Retain only evidence for the current slice and its exact cursor during an outage.
  const visibleRequests = new Set([cursor.requestId, ...pages.map(({ page }) => page.requestId)])
  for (const id of visibleRequests) {
    const status = requests.get(id)
    if (status?.state === 'failed') retainedFailures.current.set(id, status)
    else if (status) retainedFailures.current.delete(id)
  }
  for (const id of retainedFailures.current.keys()) if (!visibleRequests.has(id)) retainedFailures.current.delete(id)
  useEffect(() => {
    if (cacheKey) retainSlice(cacheKey, { browsing, backStack, pages, failures: new Map(retainedFailures.current) })
  }, [cacheKey, browsing, backStack, pages, requests])
  const visiblePages = legacy ? pages.filter(({ page }) => page.items.length > 0 || retainedFailures.current.has(page.requestId)) : pages
  const cursorFailure = !pages.some(({ page }) => page.requestId === cursor.requestId) ? retainedFailures.current.get(cursor.requestId) : undefined
  function go(next?: Cursor) {
    if (next) setBackStack(stack => [...stack, cursor].slice(-MAX_CURSOR_HISTORY))
    else setBackStack([])
    setBrowsing(next)
  }
  function newer() {
    const previous = backStack.at(-1)
    if (!previous) return
    setBackStack(stack => stack.slice(0, -1))
    setBrowsing(previous)
  }
  return <section tabIndex={0} className="chat-history" aria-label="Conversation messages" aria-busy={loading}>
    <div className="toolbar"><h2>Conversation</h2><div className="history-controls">
      <button disabled={!ready || loading} onClick={() => setAttempt(value => value + 1)}>Refresh messages</button>
      {browsing && <button disabled={!ready || loading} onClick={() => go()}>Latest messages</button>}
      {backStack.length > 0 && <button disabled={!ready || loading} onClick={newer}>Newer messages</button>}
    </div></div>
    {oldest?.page.parentId && <div className="history-controls">
      <button disabled={!ready || loading} onClick={() => go({ requestId: oldest.page.parentId!, offset: '0' })}>Earlier exchanges</button>
      <span className="meta">Showing a recent slice; earlier exchanges remain in retained history.</span>
    </div>}
    {!ready && <p role="status">Host unavailable; retained messages remain visible. Reconnect to refresh or reply.</p>}
    {error && <div role="alert"><p>{error}</p><button disabled={!ready || loading} onClick={() => setAttempt(value => value + 1)}>Retry messages</button></div>}
    {error && pages.some(({page}) => page.items.length > 0) && <p role="status">Showing previously loaded messages. The requested messages could not be loaded.</p>}
    {loading && <p role="status">Loading conversation messages…</p>}
    {cursorFailure && <FailedExchange request={cursorFailure} />}
    <div role="group" aria-label="Retained conversation items">
      {visiblePages.map(({ page, cursor: source }) => <div className="chat-exchange" key={`${page.requestId}:${source.offset}`}>
        <details className="meta"><summary>Exchange details</summary>Exchange {page.requestId}{source.offset !== '0' ? ` · offset ${source.offset}` : ''}</details>
        <div role="list" aria-label={`Messages in exchange ${page.requestId}`}>{page.items.map(entry => <HistoryItem key={`${page.requestId}:${entry.position}:${entry.hash}`} entry={entry} />)}</div>
        {retainedFailures.current.has(page.requestId) && <FailedExchange request={retainedFailures.current.get(page.requestId)!} />}
      </div>)}
    </div>
    {output.length > 0 && <div role="list" aria-label="Live model output">
      {output.map(item => <div role="listitem" className="message" key={outputKey(item)}>
        <h3>{outputLabels[item.channel]}{item.committedHash ? '' : item.streaming && ready && active ? ' · streaming' : ' · incomplete'}</h3>
        <pre className={`history-content ${item.channel === 'tool_arguments' || item.channel === 'tool_input' ? 'history-code' : 'history-prose'}`}>{item.text}</pre>
        {item.overflow && <p role="status">Live preview is partial after its size or active-item limit. Completed content remains available in retained history.</p>}
      </div>)}
    </div>}
    {!loading && !error && pages.length > 0 && pages.every(({ page }) => page.items.length === 0) && <p>No retained messages in this slice.</p>}
    {paged?.page.oversizedItem && <div><OversizedOutput entry={paged.page.oversizedItem} />
      <button disabled={!ready || loading} onClick={() => go({ requestId: paged.page.requestId, offset: paged.page.oversizedItem!.skipOffset })}>Skip large item</button></div>}
    <div className="history-controls">
      {paged && !paged.page.oversizedItem && <button disabled={!ready || loading} onClick={() => go({ requestId: paged.page.requestId, offset: paged.page.nextOffset! })}>More items in this exchange</button>}
    </div>
  </section>
}
