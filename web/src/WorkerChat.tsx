import { useEffect, useId, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { useWorkerReads } from './useWorkerReads'
import { clearConversationViewportRetention } from './useConversationViewport'
import ChatHistory, { clearChatHistoryRetention } from './ChatHistory'
import { actorOutputKey, type ActorOutputOrigin } from './actor-output'
import UnifiedChat from './UnifiedChat'
import { clearMountedFormDrafts } from './MountedForm'
import type { RouteState, TransportPhase } from './client-contract'
import { handleNavigationClick, routeUrl } from './navigation'
import { actorIdentityKey, type HostActorIdentity } from './protocol'
import { pageRows, resolveSelection } from './selectors'
import type { HarnessViewModel } from './view-model'
import './WorkerChat.css'

type Actor = NonNullable<HarnessViewModel['actors']>[number]
type Request = HarnessViewModel['timeline'][number]
type Head = Pick<Request, 'id'>
interface RetainedChat { conversationId?: string; head?: Head; outputOrigin?: ActorOutputOrigin }
const retainedChats = new Map<string, RetainedChat>()
const MAX_RETAINED_CHATS = 8

/** Clear alongside drafts when the user deliberately signs out. */
export function clearWorkerChatRetention() {
  retainedChats.clear()
  clearChatHistoryRetention()
  clearConversationViewportRetention()
  clearMountedFormDrafts()
}

function identityOf(actor: Actor): HostActorIdentity {
  return { run: actor.run, actor: actor.name, incarnation: actor.incarnation }
}

function WorkflowMessages({ data, identity }: { data: HarnessViewModel; identity: HostActorIdentity }) {
  const [page, setPage] = useState(0)
  const messages = pageRows(data.inbox.filter(message => message.sender === identity.actor || message.recipient === identity.actor), page, 50)
  return <section tabIndex={0} aria-label="Worker mailbox observations">
    <h3>Mailbox messages</h3>
    <p className="hint">Mailbox endpoint labels do not establish an actor incarnation. Workflow actors have no model exchange.</p>
    <div role="list" aria-label="Workflow messages">{messages.rows.map(message => <div className="message" role="listitem" key={message.id}>
      <strong>{message.sender}{message.recipient && ` → ${message.recipient}`}</strong>
      <span className="meta">{message.type ?? message.state}{message.ordinal !== undefined && ` · #${message.ordinal}`}{message.receivedAt && ` · ${message.receivedAt}`}</span>
      <p>{message.message}</p>
    </div>)}</div>
    {!messages.total && <p>No mailbox messages are retained for this worker endpoint yet.</p>}
    {messages.pageCount > 1 && <div className="history-controls">
      <button disabled={messages.page === 0} onClick={() => setPage(messages.page - 1)}>Previous messages</button>
      <span>Page {messages.page + 1} of {messages.pageCount}</span>
      <button disabled={messages.page + 1 === messages.pageCount} onClick={() => setPage(messages.page + 1)}>Next messages</button>
    </div>}
  </section>
}

export default function WorkerChat({ data, route, navigate, transportPhase, issue, onAuthExpired, children, composer, outgoing }: {
  data: HarnessViewModel; route: RouteState; navigate: (route: RouteState) => void
  transportPhase: TransportPhase; issue?: string; onAuthExpired?: () => void; children?: ReactNode; composer?: ReactNode; outgoing?: ReactNode
}) {
  const viewportRef = useRef<HTMLDivElement>(null)
  const contentRef = useRef<HTMLDivElement>(null)
  const optionsId = useId()
  const options = useRef<HTMLDivElement>(null)
  const selectedLink = useRef<HTMLAnchorElement>(null)
  const jumpPending = useRef(false)
  const workerSwitcher = useRef<HTMLButtonElement>(null)
  const workerPickerId = useId()
  const [narrow] = useState(() => window.matchMedia?.('(max-width: 700px)'))
  const [workersOpen, setWorkersOpen] = useState(() => !narrow?.matches)
  useEffect(() => {
    const resize = () => setWorkersOpen(!narrow.matches)
    narrow?.addEventListener('change', resize)
    return () => narrow?.removeEventListener('change', resize)
  }, [narrow])
  const [search, setSearch] = useState('')
  const [page, setPage] = useState(0)
  const resolved = resolveSelection(data, route.selection)
  const identity = route.selection.kind === 'actor' ? route.selection.identity : undefined
  const context = identity ? actorIdentityKey(identity) : undefined
  useLayoutEffect(() => { options.current?.hidePopover?.() }, [context])
  const retained = context ? retainedChats.get(context) : undefined
  const outputOrigin = resolved.actor?.outputOrigin ?? retained?.outputOrigin
  const conversationId = !issue && identity && (resolved.actor?.kind === 'model' || resolved.missing)
    ? resolved.conversationId ?? retained?.conversationId : undefined
  const exactHead = !issue && identity && resolved.actor?.kind === 'model' ? resolved.actor.modelHeadRequest : undefined
  const ambiguousConversation = conversationId !== undefined && new Set((data.actors ?? [])
    .filter(actor => actor.kind === 'model' && actor.modelConversation === conversationId)
    .map(actor => actorIdentityKey(identityOf(actor)))).size > 1
  const { liveOutput, requests, jobs, historyRevisions, outputRevision, conversationRequests, conversationVersion } =
    useWorkerReads(data, identity, ambiguousConversation ? undefined : resolved.conversationId, outputOrigin)
  // Conversation association alone cannot establish head ownership across incarnations.
  const associated = resolved.actor?.kind === 'model' ? conversationRequests : []
  const parents = new Set(associated.flatMap(item => item.parentId ? [item.parentId] : []))
  const currentHead = exactHead ? { id: exactHead } : associated.filter(item => !parents.has(item.id)).at(-1)
  const head = currentHead ?? (retained?.conversationId === conversationId ? retained?.head : undefined)
  const refreshKey = JSON.stringify([exactHead, exactHead ? requests.get(exactHead)?.historyRefreshKey : undefined,
    conversationVersion ?? data.nodes.find(node => node.id === conversationId)?.version,
    associated.map(item => [item.id, item.historyRefreshKey])])
  const active = !!resolved.actor && ['running', 'waiting'].includes(resolved.actor.lifecycle)
  const ready = transportPhase === 'ready'
  const historyKey = JSON.stringify([context, conversationId])
  const history = resolved.actor?.kind === 'workflow' ? undefined : (conversationId || exactHead) && head
    ? <ChatHistory key={historyKey} cacheKey={historyKey} requestId={head.id}
        requests={requests} historyRevisions={historyRevisions} active={active} refreshKey={refreshKey}
        liveOutput={outputOrigin ? undefined : liveOutput} ready={ready} onAuthExpired={onAuthExpired} />
    : <p>{ambiguousConversation ? 'No exact history head is available for this actor.'
      : resolved.missing ? 'The host has no retained conversation association for this exact actor.'
      : 'No retained model exchange is available yet.'}</p>
  useEffect(() => {
    if (!context || !identity || (!conversationId && !outputOrigin)) return
    retainedChats.delete(context)
    retainedChats.set(context, { conversationId: conversationId ?? retained?.conversationId, head: head ? { id: head.id } : retained?.head, outputOrigin })
    while (retainedChats.size > MAX_RETAINED_CHATS) retainedChats.delete(retainedChats.keys().next().value!)
  }, [context, identity, conversationId, head, outputOrigin])
  const workers = [...(data.actors ?? [])].sort((a, b) =>
    Number(!['running', 'waiting'].includes(a.lifecycle)) - Number(!['running', 'waiting'].includes(b.lifecycle))
    || a.name.localeCompare(b.name) || a.incarnation.localeCompare(b.incarnation))
  const shown = pageRows(workers.filter(actor => `${actor.name} ${actor.kind} ${actor.incarnation} ${actor.lifecycle} ${actor.run}`.toLowerCase().includes(search.toLowerCase())), page, 100)
  useLayoutEffect(() => {
    if (!jumpPending.current) return
    jumpPending.current = false
    selectedLink.current?.focus()
  }, [search, page])
  function jumpToSelectedWorker() {
    if (!identity || !resolved.actor) return
    const selectedIndex = workers.findIndex(actor => actorIdentityKey(identityOf(actor)) === actorIdentityKey(identity))
    if (selectedIndex < 0) return
    const destination = Math.floor(selectedIndex / 100)
    if (!search && page === destination) selectedLink.current?.focus()
    else {
      jumpPending.current = true
      setSearch('')
      setPage(destination)
    }
  }
  function workerLink(target: HostActorIdentity, label: ReactNode) {
    const next: RouteState = { ...route, screen: 'chat', selection: { kind: 'actor', identity: target }, requestId: undefined, global: false }
    const current = context === actorIdentityKey(target)
    return <a href={routeUrl(next, new URL(window.location.href)).toString()}
      ref={current ? selectedLink : undefined} aria-current={current ? 'page' : undefined}
      onClick={event => handleNavigationClick(event, () => {
        navigate(next)
        if (narrow?.matches) {
          setWorkersOpen(false)
          workerSwitcher.current?.focus({ preventScroll: true })
        }
      })}>{label}</a>
  }
  return <div className={`worker-chat${workersOpen ? ' workers-open' : ' workers-closed'}`}>
    <aside className="worker-chat-list" aria-label="Workers" onBlur={event => {
      if (narrow?.matches && !event.currentTarget.contains(event.relatedTarget)) setWorkersOpen(false)
    }}>
      <button title={workersOpen ? 'Hide workers' : 'Show workers'} ref={workerSwitcher} className="worker-switcher" type="button" aria-expanded={workersOpen} aria-controls={workerPickerId}
        onClick={() => setWorkersOpen(!workersOpen)}
        aria-label={`Worker: ${identity?.actor ?? 'Choose worker'} · ${workersOpen ? 'Hide' : 'Show'} workers`}>
        <svg aria-hidden="true" width="18" height="18" viewBox="0 0 20 20" fill="none" stroke="currentColor" strokeWidth="1.5">
          <rect x="2" y="3" width="16" height="14" rx="2" /><path d="M8 3v14" />
        </svg>
        <span>{workersOpen ? 'Hide workers' : 'Show workers'}</span>
      </button>
      <div id={workerPickerId} hidden={!workersOpen} className="worker-picker" onKeyDown={event => {
        if (event.key === 'Escape') { setWorkersOpen(false); workerSwitcher.current?.focus() }
      }}>
        <label>Find worker<input type="search" value={search} onChange={event => { setSearch(event.target.value); setPage(0) }} /></label>
        {identity && resolved.actor && <button type="button" onClick={jumpToSelectedWorker}>Jump to selected worker</button>}
        {identity && !resolved.actor && <p>{workerLink(identity, identity.actor)} · selected exact actor unavailable</p>}
        <ul>{shown.rows.map(actor => <li key={actorIdentityKey(identityOf(actor))}>
          {workerLink(identityOf(actor), actor.name)}
          <span className="meta">{actor.kind} · {actor.lifecycle}</span>
          {actor.lifecycle === 'lost' && actor.terminal && <p>{actor.terminal.summary}</p>}
        </li>)}</ul>
        {!shown.total && <p>No workers match.</p>}
        {shown.pageCount > 1 && <div className="history-controls">
          <button disabled={shown.page === 0} onClick={() => setPage(shown.page - 1)}>Previous workers</button>
          <span>Page {shown.page + 1} of {shown.pageCount}</span>
          <button disabled={shown.page + 1 === shown.pageCount} onClick={() => setPage(shown.page + 1)}>Next workers</button>
        </div>}
      </div>
    </aside>
    <section className="worker-chat-conversation" aria-label="Selected worker Chat">
      <div className="conversation-heading">
        <h2 title={identity?.actor}>{identity?.actor ?? 'Choose a worker'}</h2>
        <button type="button" aria-label="Conversation options" {...{ popovertarget: optionsId }}>Options</button>
        <div ref={options} id={optionsId} {...{ popover: 'auto' }} className="options-panel conversation-options">
          <div className="toolbar"><strong>{identity?.actor ?? 'Conversation'}</strong>
            <button type="button" {...{ popovertarget: optionsId, popovertargetaction: 'hide' }}>Close</button>
          </div>
          {identity && <details className="actor-technical-details"><summary>Actor details</summary>
            <p className="meta">run {identity.run} · incarnation {identity.incarnation}</p>
            {resolved.actor && <dl className="actor-details">
              <dt>Actor</dt><dd>{resolved.actor.kind} · {resolved.actor.lifecycle}</dd>
              {resolved.actor.parentIdentity && <><dt>Parent</dt><dd>{workerLink(resolved.actor.parentIdentity, resolved.actor.parentIdentity.actor)} · incarnation {resolved.actor.parentIdentity.incarnation}</dd></>}
              {resolved.conversationId && <><dt>Conversation</dt><dd className="mono">{resolved.conversationId}</dd></>}
              {resolved.actor.activeRound && <><dt>Active round</dt><dd className="mono">{resolved.actor.activeRound}</dd></>}
              {exactHead && <><dt>History head</dt><dd className="mono">{exactHead}</dd></>}
            </dl>}</details>}
          {children}
        </div>
      </div>
      <div ref={viewportRef} className="worker-chat-scroll" role="region" aria-label="Worker conversation" tabIndex={0}>
        <div ref={contentRef} className="worker-chat-content">
          {issue ? <p role="alert">{issue}</p> : !identity ? <p>Select a worker to open its messages and controls.</p> :
            <>
              {resolved.actor && !['running', 'waiting'].includes(resolved.actor.lifecycle) &&
                <p role="status">This actor is {resolved.actor.lifecycle}. Its Chat is read-only; retained history remains available.</p>}
              {resolved.missing && <p role="status">This exact actor is unavailable. Retained history remains read-only; choose a different worker explicitly.</p>}
              {ambiguousConversation && !exactHead && <p role="status">The host associates this conversation with multiple exact actors. Its current history head is unavailable; only previously retained exact history can be shown.</p>}
              {outputOrigin ? <UnifiedChat key={actorOutputKey(outputOrigin)}
                viewportRef={viewportRef} contentRef={contentRef} viewportKey={context}
                origin={outputOrigin} requestId={head?.id ?? exactHead} modelOrigin={{ kind: 'embedded', ...identity }}
                revision={outputRevision} ready={ready} active={active} onAuthExpired={onAuthExpired}
                liveOutput={liveOutput} requests={requests} jobs={jobs} legacy={history} /> : history}
              {resolved.actor?.kind === 'workflow' && <WorkflowMessages key={context} data={data} identity={identity} />}
            </>}
          {outgoing}
        </div>
      </div>
      {composer}
    </section>
  </div>
}
