import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { belongsTo } from './live-output'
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

function workerTitle(actor: Actor, rootKey?: string) {
  return actor.displayLabel || (actor.id === rootKey ? 'Main chat' : actor.name)
}

export function WorkerNavigation({ data, route, navigate, root, children }: {
  data: HarnessViewModel; route: RouteState; navigate: (route: RouteState) => void; root?: HostActorIdentity; children?: ReactNode
}) {
  const [workersOpen, setWorkersOpen] = useState(false)
  const [search, setSearch] = useState('')
  const [page, setPage] = useState(0)
  const optionsId = useId()
  const pickerId = useId()
  const options = useRef<HTMLDivElement>(null)
  const picker = useRef<HTMLElement>(null)
  const workerSwitcher = useRef<HTMLButtonElement>(null)
  const searchField = useRef<HTMLInputElement>(null)
  const selectedLink = useRef<HTMLAnchorElement>(null)
  const jumpPending = useRef(false)
  const focusSearch = useRef(false)
  const identity = route.selection.kind === 'actor' ? route.selection.identity : undefined
  const context = identity && actorIdentityKey(identity)
  const rootKey = root && actorIdentityKey(root)
  const resolved = resolveSelection(data, route.selection)
  const title = resolved.actor ? workerTitle(resolved.actor, rootKey) : identity?.actor ?? 'Choose a worker'

  const { workers, names, titles } = useMemo(() => {
    const workers = [...(data.actors ?? [])].sort((a, b) =>
      Number(!['running', 'waiting'].includes(a.lifecycle)) - Number(!['running', 'waiting'].includes(b.lifecycle))
      || a.name.localeCompare(b.name) || a.incarnation.localeCompare(b.incarnation))
    const names = new Map<string, number>()
    const titles = new Map<string, number>()
    for (const actor of workers) {
      names.set(actor.name, (names.get(actor.name) ?? 0) + 1)
      const label = workerTitle(actor, rootKey)
      titles.set(label, (titles.get(label) ?? 0) + 1)
    }
    return { workers, names, titles }
  }, [data.actors, rootKey])
  const repeatedPath = identity && (names.get(identity.actor) ?? 0) > 1
  const titlePath = identity && title !== identity.actor ? ` · ${identity.actor}` : ''
  const suffix = repeatedPath ? ` · ${identity.incarnation}` : ''
  const recipient = title + titlePath + suffix
  const ambiguous = repeatedPath || (titles.get(title) ?? 0) > 1
  const shown = useMemo(() => {
    if (!workersOpen) return
    const term = search.trim().toLowerCase()
    return pageRows(term ? workers.filter(actor =>
      `${workerTitle(actor, rootKey)} ${actor.name} ${actor.kind} ${actor.incarnation} ${actor.lifecycle} ${actor.run}`.toLowerCase().includes(term)) : workers, page, 100)
  }, [workersOpen, workers, search, page, rootKey])

  useLayoutEffect(() => {
    options.current?.hidePopover?.()
    setWorkersOpen(false)
  }, [context, route.screen])
  useLayoutEffect(() => {
    const panel = picker.current
    const onToggle = (event: Event) => {
      if ((event as ToggleEvent).newState === 'closed') setWorkersOpen(false)
    }
    panel?.addEventListener('toggle', onToggle)
    return () => panel?.removeEventListener('toggle', onToggle)
  }, [])
  useLayoutEffect(() => {
    if (workersOpen) {
      picker.current?.showPopover?.()
      if (focusSearch.current) searchField.current?.focus({ preventScroll: true })
    } else picker.current?.hidePopover?.()
  }, [workersOpen])

  function focusSelectedWorker() {
    selectedLink.current?.focus({ preventScroll: true })
    selectedLink.current?.scrollIntoView?.({ block: 'nearest' })
  }
  useLayoutEffect(() => {
    if (!jumpPending.current) return
    jumpPending.current = false
    focusSelectedWorker()
  }, [search, page])

  function jumpToSelectedWorker() {
    if (!context || !resolved.actor) return
    const selectedIndex = workers.findIndex(actor => actorIdentityKey(identityOf(actor)) === context)
    if (selectedIndex < 0) return
    const destination = Math.floor(selectedIndex / 100)
    if (!search && shown?.page === destination) focusSelectedWorker()
    else {
      jumpPending.current = true
      setSearch('')
      setPage(destination)
    }
  }

  function closePicker(restoreFocus: boolean) {
    setWorkersOpen(false)
    if (restoreFocus) workerSwitcher.current?.focus({ preventScroll: true })
  }

  function workerLink(target: HostActorIdentity, label: ReactNode, name = target.actor, inPicker = false) {
    const next: RouteState = { ...route, screen: 'chat', selection: { kind: 'actor', identity: target }, requestId: undefined, global: false }
    const current = context === actorIdentityKey(target)
    return <a href={routeUrl(next, new URL(window.location.href)).href}
      aria-label={name} ref={current && inPicker ? selectedLink : undefined} aria-current={current ? 'page' : undefined}
      onClick={event => handleNavigationClick(event, () => {
        closePicker(inPicker)
        navigate(next)
      })}>{label}</a>
  }

  return <div className="worker-navigation" onKeyDown={event => {
    if (workersOpen && event.key === 'Escape') {
      event.preventDefault()
      closePicker(true)
    }
  }}>
    <button ref={workerSwitcher} className="worker-switcher" type="button"
      title={recipient} aria-expanded={workersOpen} aria-controls={pickerId}
      onClick={event => {
        focusSearch.current = event.detail === 0 || !window.matchMedia?.('(pointer: coarse)').matches
        setWorkersOpen(open => !open)
      }}
      aria-label={`Worker: ${recipient}`}>
      <span>{ambiguous ? recipient : title}</span>
      <svg aria-hidden="true" width="15" height="15" viewBox="0 0 16 16" fill="none" stroke="currentColor" strokeWidth="1.5">
        <path d="m4 6 4 4 4-4" />
      </svg>
    </button>
    <aside ref={picker} id={pickerId} aria-label="Workers" hidden={!workersOpen} className="worker-picker"
      {...{ popover: 'auto' }}>
      {shown && <>
        <div className="worker-picker-tools">
          <label>Find worker<input ref={searchField} type="search" value={search}
            onChange={event => { setSearch(event.currentTarget.value); setPage(0) }} /></label>
          {identity && resolved.actor && <button type="button" onClick={jumpToSelectedWorker}>Jump to selected worker</button>}
        </div>
        {identity && !resolved.actor && <div className="hint">Selected worker unavailable {workerLink(identity, identity.actor)}</div>}
        <ul role="list">{shown.rows.map(actor => {
          const duplicate = (names.get(actor.name) ?? 0) > 1
          const exact = `run ${actor.run} · incarnation ${actor.incarnation}`
          const label = workerTitle(actor, rootKey)
          const visiblePath = label !== actor.name
          return <li key={actorIdentityKey(identityOf(actor))}>
            {workerLink(identityOf(actor), <>
              <span className="worker-picker-name">{label}</span>
              <span className="meta">{visiblePath && `${actor.name} · `}{actor.kind === 'workflow' ? 'Workflow' : 'Model'} · {actor.lifecycle}{duplicate && ` · ${exact}`}</span>
              {actor.lifecycle === 'lost' && actor.terminal && <span className="worker-terminal">{actor.terminal.summary}</span>}
            </>, `${label}${visiblePath ? ` · ${actor.name}` : ''}${duplicate ? ` · ${exact}` : ''}`, true)}
          </li>
        })}</ul>
        {!shown.total && <p className="hint">No workers match.</p>}
        {shown.pageCount > 1 && <div className="history-controls">
          <button disabled={shown.page === 0} onClick={() => setPage(shown.page - 1)}>Previous workers</button>
          <span>Page {shown.page + 1} of {shown.pageCount}</span>
          <button disabled={shown.page + 1 === shown.pageCount} onClick={() => setPage(shown.page + 1)}>Next workers</button>
        </div>}
      </>}
    </aside>
    {children && <>
      <button type="button" className="conversation-options-trigger" aria-label="Conversation options"
        title="Conversation options" {...{ popovertarget: optionsId }}>
        <svg aria-hidden="true" width="20" height="20" viewBox="0 0 20 20" fill="currentColor">
          <circle cx="4" cy="10" r="1.4" /><circle cx="10" cy="10" r="1.4" /><circle cx="16" cy="10" r="1.4" />
        </svg>
      </button>
      <div ref={options} id={optionsId} {...{ popover: 'auto' }} className="options-panel conversation-options">
        <div className="toolbar"><strong>Conversation options</strong>
          <button type="button" {...{ popovertarget: optionsId, popovertargetaction: 'hide' }}>Close</button>
        </div>
        {identity && <details className="actor-technical-details"><summary>Actor details</summary>
          <p className="meta">run {identity.run} · incarnation {identity.incarnation}</p>
          {resolved.actor && <dl className="actor-details">
            <dt>Actor</dt><dd>{resolved.actor.kind} · {resolved.actor.lifecycle}</dd>
            {resolved.actor.parentIdentity && <><dt>Parent</dt><dd>{workerLink(resolved.actor.parentIdentity, resolved.actor.parentIdentity.actor)} · incarnation {resolved.actor.parentIdentity.incarnation}</dd></>}
            {resolved.conversationId && <><dt>Conversation</dt><dd className="mono">{resolved.conversationId}</dd></>}
            {resolved.actor.activeRound && <><dt>Active round</dt><dd className="mono">{resolved.actor.activeRound}</dd></>}
            {resolved.actor.modelHeadRequest && <><dt>History head</dt><dd className="mono">{resolved.actor.modelHeadRequest}</dd></>}
          </dl>}
        </details>}
        {children}
      </div>
    </>}
  </div>
}

export default function WorkerChat({ data, inputRevision, route, transportPhase, issue, onAuthExpired, composer, outgoing }: {
  data: HarnessViewModel; inputRevision?: string; route: RouteState
  transportPhase: TransportPhase; issue?: string; onAuthExpired?: () => void; composer?: ReactNode; outgoing?: ReactNode
}) {
  const viewportRef = useRef<HTMLDivElement>(null)
  const contentRef = useRef<HTMLDivElement>(null)
  const resolved = resolveSelection(data, route.selection)
  const identity = route.selection.kind === 'actor' ? route.selection.identity : undefined
  const context = identity ? actorIdentityKey(identity) : undefined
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
  const chatRevision = JSON.stringify([inputRevision, outputRevision, refreshKey,
    identity && historyRevisions.filter(item => belongsTo(item, identity)).map(item => [item.requestId, item.version])])
  const active = !!resolved.actor && ['running', 'waiting'].includes(resolved.actor.lifecycle)
  const ready = transportPhase === 'ready'
  const historyKey = JSON.stringify([context, conversationId])
  const history = resolved.actor?.kind === 'workflow' ? undefined : (conversationId || exactHead) && head
    ? <ChatHistory key={historyKey} cacheKey={historyKey} requestId={head.id} legacy={!!outputOrigin}
        requests={requests} historyRevisions={historyRevisions} active={active} refreshKey={refreshKey}
        liveOutput={outputOrigin ? undefined : liveOutput} ready={ready} onAuthExpired={onAuthExpired} />
    : <p className="conversation-empty">{ambiguousConversation ? 'No exact history head is available for this actor.'
      : resolved.missing ? 'The host has no retained conversation association for this exact actor.'
      : 'No retained model exchange is available yet.'}</p>
  useEffect(() => {
    if (!context || !identity || (!conversationId && !outputOrigin)) return
    retainedChats.delete(context)
    retainedChats.set(context, { conversationId: conversationId ?? retained?.conversationId, head: head ? { id: head.id } : retained?.head, outputOrigin })
    while (retainedChats.size > MAX_RETAINED_CHATS) retainedChats.delete(retainedChats.keys().next().value!)
  }, [context, identity, conversationId, head, outputOrigin])
  return <section className="worker-chat-conversation" aria-label="Selected worker Chat">
      <div ref={viewportRef} className="worker-chat-scroll" role="region" aria-label="Worker conversation" tabIndex={0}>
        <div ref={contentRef} className="worker-chat-content">
          {issue ? <p role="alert">{issue}</p> : !identity ? <p className="conversation-empty">Select a worker to open its messages and controls.</p> :
            <>
              {resolved.actor && !['running', 'waiting'].includes(resolved.actor.lifecycle) &&
                <p role="status">This actor is {resolved.actor.lifecycle}. Its Chat is read-only; retained history remains available.</p>}
              {resolved.missing && <p role="status">This exact actor is unavailable. Retained history remains read-only; choose a different worker explicitly.</p>}
              {ambiguousConversation && !exactHead && <p role="status">The host associates this conversation with multiple exact actors. Its current history head is unavailable; only previously retained exact history can be shown.</p>}
              {outputOrigin ? <UnifiedChat key={actorOutputKey(outputOrigin)}
                viewportRef={viewportRef} contentRef={contentRef} viewportKey={context}
                origin={outputOrigin} requestId={head?.id ?? exactHead} modelOrigin={{ kind: 'embedded', ...identity }}
                revision={chatRevision} ready={ready} active={active} onAuthExpired={onAuthExpired}
                liveOutput={liveOutput} requests={requests} jobs={jobs} legacy={history} /> : history}
              {resolved.actor?.kind === 'workflow' && <WorkflowMessages key={context} data={data} identity={identity} />}
            </>}
          {outgoing}
        </div>
      </div>
      {composer && <div className="chat-composer-frame">{composer}</div>}
  </section>
}
