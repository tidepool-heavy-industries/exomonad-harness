import { ChatInputs } from './chat-inputs'
import CommandView from './CommandView'
import { Empty } from './view-controls'
import { acceptsDraft, ActorComposer, ActorControlPanel, OutgoingInputs } from './ActorControls'
import HostOperations from './HostOperations'
import TimelineView from './TimelineView'
import ConversationTreeView from './ConversationTreeView'
import InboxView from './InboxView'
import { useCallback, useEffect, useId, useMemo, useRef, useState, type ReactNode } from 'react';
import NodeWindow from './NodeWindow';
import WorkerChat, { WorkerNavigation } from './WorkerChat';
import ActiveWorkerTree from './ActiveWorkerTree';
import type { HostActorIdentity } from './protocol';
import { actorIdentityKey, canonicalOperationId, isOperationId } from './protocol';
import type { BrowserCommandRecord } from './pending-commands';
import type { HarnessViewModel } from './view-model';
import type { Screen, Selection, SubmitHostCommand, RetryHostCommand, SubmitDemoCommand, TransportPhase } from './client-contract';
import { createViewSelector, orderConversationTree, pageRows, resolveSelection, needsActivityClock } from './selectors';
import { handleNavigationClick, routeUrl, useRoute } from './navigation';
export type AppProps = {
  sessionBar?: ReactNode;
  data: HarnessViewModel;
  onHostCommand?: SubmitHostCommand;
  onDemoCommand?: SubmitDemoCommand;
  onRetry?: RetryHostCommand;
  transportPhase?: TransportPhase;
  pendingCommands?: readonly BrowserCommandRecord[];
  acceptedCommandIds?: readonly string[];
  demoFeedback?: string;
  onAuthExpired?: () => void;
};
const screenNames: Record<Screen, string> = { tree: 'Tree', timeline: 'Timeline', inbox: 'Inbox', command: 'Command', chat: 'Chat' };
const identityOf = (actor: NonNullable<HarnessViewModel['actors']>[number]): HostActorIdentity => ({ run: actor.run, actor: actor.name, incarnation: actor.incarnation });
const sameSelection = (left: Selection, right: Selection) => JSON.stringify(left) === JSON.stringify(right);
const emptyCommands: readonly BrowserCommandRecord[] = [];
const emptyTimeline: HarnessViewModel['timeline'] = [];
const emptyInbox: HarnessViewModel['inbox'] = [];
export default function App({ sessionBar, data, onHostCommand, onDemoCommand, onRetry, transportPhase = 'ready', pendingCommands = emptyCommands, acceptedCommandIds = [], demoFeedback, onAuthExpired }: AppProps) {
  const embedded = data.hostRun !== undefined;
  const embeddedRoot = useMemo(() => {
    if (!data.hostRun) return;
    const roots = data.actors?.filter(actor => actor.run === data.hostRun && actor.kind === 'model' && actor.parentIdentity === null
      && (actor.lifecycle === 'waiting' || actor.lifecycle === 'running'));
    if (roots?.length === 1 && roots[0]) return identityOf(roots[0]);
  }, [data.hostRun, data.actors]);
  const { route, issue, navigate } = useRoute(embeddedRoot);
  const resolved = useMemo(() => resolveSelection(data, route.selection), [data.actors, data.nodes, route.selection]);
  const showDemo = route.screen === 'command' && !embedded;
  const showActivity = route.screen === 'timeline' || showDemo;
  const showInbox = route.screen === 'inbox';
  const showStandaloneTree = route.screen === 'tree' && !embedded;
  const showChat = route.screen === 'chat' && embedded;
  const selector = useMemo(() => createViewSelector(), []);
  const view = useMemo(() => showActivity || showInbox ? selector({ ...data,
    timeline: showActivity ? data.timeline : emptyTimeline,
    inbox: showInbox ? data.inbox : emptyInbox,
  }, route.selection, route.global, route.messageFilters) : undefined,
  [selector, data, route.selection, route.global, route.messageFilters, showActivity, showInbox]);
  const screens = useMemo<Screen[]>(() => embedded ? ['tree', 'chat', 'timeline', 'inbox'] : ['tree', 'timeline', 'inbox', 'command'], [embedded]);
  const heading = useRef<HTMLHeadingElement>(null);
  const workspaceOptionsId = useId();
  const workspaceOptions = useRef<HTMLDivElement>(null);
  const previousScreen = useRef(route.screen);
  const inspectionTrigger = useRef<HTMLElement | null>(null);
  const previousInspection = useRef(route.requestId);
  const [search, setSearch] = useState('');
  const [page, setPage] = useState(0);
  const [actorPage, setActorPage] = useState(0);
  const [allOperations, setAllOperations] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  useEffect(() => {
    if (previousScreen.current !== route.screen) {
      workspaceOptions.current?.hidePopover?.();
      heading.current?.focus();
      previousScreen.current = route.screen;
    } setSearch(''); setPage(0); setActorPage(0);
  }, [route.screen]);
  useEffect(() => {
    if (previousInspection.current !== undefined && route.requestId === undefined) {
      if (inspectionTrigger.current?.isConnected)
        inspectionTrigger.current.focus();
      else
        heading.current?.focus();
      inspectionTrigger.current = null;
    }
    previousInspection.current = route.requestId;
  }, [route.requestId]);
  useEffect(() => { setPage(0); setActorPage(0); }, [route.selection, route.global, route.messageFilters]);
  useEffect(() => { setAllOperations(false); }, [route.selection]);
  const searchTerm = search.toLowerCase();
  const timelineRows = view?.timeline ?? emptyTimeline;
  const activity = useMemo(() => {
    if (!showActivity) return;
    const rows = searchTerm ? timelineRows.filter(item => `${item.label} ${item.id} ${item.detail ?? ''}`.toLowerCase().includes(searchTerm)) : timelineRows;
    return pageRows(rows, page, 50);
  }, [showActivity, timelineRows, page, searchTerm]);
  const activeVisible = activity?.rows.some(needsActivityClock);
  useEffect(() => {
    if (!activeVisible)
      return;
    let timer: ReturnType<typeof setInterval> | undefined;
    const visibility = () => {
      if (timer)
        clearInterval(timer); if (!document.hidden) {
          setNow(Date.now());
          timer = setInterval(() => setNow(Date.now()), 1000);
        }
    };
    visibility();
    document.addEventListener('visibilitychange', visibility);
    return () => {
      if (timer)
        clearInterval(timer); document.removeEventListener('visibilitychange', visibility);
    };
  }, [activeVisible]);
  useEffect(() => {
    let prefix = false;
    let timer: ReturnType<typeof setTimeout>;
    const handle = (event: KeyboardEvent) => {
      const element = event.target instanceof Element ? event.target : null;
      if (event.altKey || event.ctrlKey || event.metaKey || element?.closest('input,textarea,select,[contenteditable]:not([contenteditable="false"])')) {
        prefix = false;
        return;
      }
      if (event.key === 'g') {
        prefix = true;
        clearTimeout(timer);
        timer = setTimeout(() => { prefix = false; }, 900);
        return;
      }
      if (!prefix)
        return;
      prefix = false;
      const target = ({ t: 'tree', l: 'timeline', i: 'inbox', h: 'chat', c: embedded ? 'chat' : 'command' } as Record<string, Screen>)[event.key];
      if (target && screens.includes(target)) {
        event.preventDefault();
        navigate({ ...route, screen: target, requestId: target === 'chat' ? undefined : route.requestId });
      }
    };
    window.addEventListener('keydown', handle);
    return () => { window.removeEventListener('keydown', handle); clearTimeout(timer); };
  }, [route, embedded]);
  const link = useCallback((selection: Selection, label: string, screen = selection.kind === 'actor' && embedded ? 'chat' : route.screen) => {
    const next = { ...route, screen, selection, requestId: selection.kind === 'actor' ? undefined : route.requestId };
    return <a href={routeUrl(next, new URL(window.location.href)).toString()} onClick={event => handleNavigationClick(event, () => navigate(next))}>
      {label}
    </a>;
  }, [route, navigate, embedded]);
  const inspect = useCallback((requestId: string, element?: HTMLElement) => { inspectionTrigger.current = element ?? null; navigate({ ...route, requestId }); }, [route, navigate]);
  const closeInspector = useCallback(() => {
    navigate({ ...route, requestId: undefined });
  }, [route, navigate]);
  const selectedContext = route.selection.kind === 'actor' ? route.selection.identity.actor
    : route.selection.kind === 'conversation' ? route.selection.conversationId : 'All contexts';
  const orderedNodes = useMemo(() => showStandaloneTree ? orderConversationTree(data.nodes) : [], [showStandaloneTree, data.nodes]);
  const nodes = useMemo(() => searchTerm ? orderedNodes.filter(({ node }) => `${node.name} ${node.id}`.toLowerCase().includes(searchTerm)) : orderedNodes, [orderedNodes, searchTerm]);
  const conversations = useMemo(() => pageRows(nodes, page, 100), [nodes, page]);
  const filteredActors = useMemo(() => showStandaloneTree ? (data.actors ?? []).filter(actor => !searchTerm || `${actor.name} ${actor.incarnation}`.toLowerCase().includes(searchTerm)) : [], [showStandaloneTree, data.actors, searchTerm]);
  const actors = useMemo(() => pageRows(filteredActors, actorPage, 100), [filteredActors, actorPage]);
  const inboxRows = view?.inbox ?? emptyInbox;
  const filteredInbox = useMemo(() => searchTerm ? inboxRows.filter(item => `${item.message} ${item.sender} ${item.recipient ?? ''}`.toLowerCase().includes(searchTerm)) : inboxRows, [inboxRows, searchTerm]);
  const inbox = useMemo(() => pageRows(filteredInbox, page, 50), [filteredInbox, page]);
  const endpoints = useMemo(() => showInbox ? [...new Set(['/operator', ...data.inbox.flatMap(item => [item.sender, ...(item.recipient ? [item.recipient] : [])])])].sort() : [], [showInbox, data.inbox]);
  const endpointNodes = useMemo(() => {
    const index = new Map<string, HarnessViewModel['nodes']>();
    for (const node of showInbox ? data.nodes : []) {
      const rows = index.get(node.name) ?? [];
      rows.push(node);
      index.set(node.name, rows);
    }
    return index;
  }, [showInbox, data.nodes]);
  const endpointActors = useMemo(() => {
    const index = new Map<string, NonNullable<HarnessViewModel['actors']>>();
    for (const actor of showInbox ? data.actors ?? [] : []) {
      const rows = index.get(actor.name) ?? [];
      rows.push(actor);
      index.set(actor.name, rows);
    }
    return index;
  }, [showInbox, data.actors]);
  const commandIds = useMemo(() => new Set(showDemo ? data.timeline.flatMap(item => item.commandId ? [item.commandId] : []) : []), [showDemo, data.timeline]);
  const timeline = activity && <TimelineView {...{ activity, now, inspect, link, setPage }} />;
  const selectedIdentity = route.selection.kind === 'actor' ? actorIdentityKey(route.selection.identity) : undefined;
  const showAllOperations = allOperations || !selectedIdentity;
  const selectedCommands = useMemo(() => showChat && selectedIdentity !== undefined
    ? pendingCommands.filter(record => actorIdentityKey(record.submission.command.target) === selectedIdentity) : emptyCommands,
  [showChat, selectedIdentity, pendingCommands]);
  const inputRevision = useMemo(() => JSON.stringify(selectedCommands
    .filter(record => record.submission.command.action === 'input')
    .map(record => [record.submission.operation_id, record.state, record.inputObservation?.state])), [selectedCommands]);
  const chatCommands = showChat && showAllOperations ? pendingCommands : selectedCommands;
  const chatReceipts = useMemo(() => {
    if (!showChat) return [];
    if (showAllOperations) return data.commandReceipts ?? [];
    const ids = new Set(selectedCommands.map(record => canonicalOperationId(record.submission.operation_id)));
    return (data.commandReceipts ?? []).filter(receipt => receipt.target ? actorIdentityKey(receipt.target) === selectedIdentity
      : isOperationId(receipt.commandId) && ids.has(canonicalOperationId(receipt.commandId)));
  }, [showChat, showAllOperations, selectedCommands, selectedIdentity, data.commandReceipts]);
  const inspected = useMemo(() => route.requestId ? data.timeline.find(item => item.kind === 'request' && item.id === route.requestId) : undefined,
    [route.requestId, data.timeline]);
  function screenLink(screen: Screen) {
    const next = { ...route, screen, requestId: screen === 'chat' ? undefined : route.requestId };
    return <a className="tab" key={screen} href={routeUrl(next, new URL(window.location.href)).href}
      aria-current={route.screen === screen ? 'page' : undefined}
      onClick={event => handleNavigationClick(event, () => {
        workspaceOptions.current?.hidePopover?.();
        navigate(next);
      })}>{screenNames[screen]}</a>;
  }

  const conversationControls = showChat && <>
    <ActorControlPanel key={selectedIdentity ?? 'none'} data={data} route={route} unavailable={Boolean(issue || resolved.missing)}
      ready={transportPhase === 'ready'} onHostCommand={onHostCommand} />
    <details className="actor-operation-details"><summary>Host operations</summary>
      <section className="actor-operations" aria-label="Host operations">
        {selectedIdentity && <label><input type="checkbox" checked={allOperations} onChange={event => setAllOperations(event.target.checked)} />All host operations</label>}
        <HostOperations key={JSON.stringify([selectedIdentity ?? 'all', showAllOperations])} commands={chatCommands} receipts={chatReceipts}
          run={data.hostRun} data={data} ready={transportPhase === 'ready' && !issue} onRetry={onRetry} />
        {!chatCommands.length && !chatReceipts.length && <p className="hint">No operations retained for {showAllOperations ? 'this browser or host' : 'this exact actor'}.</p>}
      </section>
    </details>
  </>;

  return <div className={`harness${showChat ? ' is-chat' : ''}${embedded ? ' is-embedded' : ''}${route.requestId ? ' has-inspector' : ''}`}>
    <a className="skip-link" href="#main-content">Skip to content</a>
    <header className="top">
      <div className="top-inner">
        {embedded ? <WorkerNavigation {...{ data, route, navigate }} root={embeddedRoot}>{conversationControls}</WorkerNavigation> : <span className="brand">Harness</span>}
        <div className="top-actions">
          {embedded ? <nav className="workspace-nav" aria-label="Views">
            {!showChat && screenLink('chat')}
            <button type="button" className="header-action" aria-label="Workspace views" {...{ popovertarget: workspaceOptionsId }}>Workspace</button>
            <div ref={workspaceOptions} id={workspaceOptionsId} {...{ popover: 'auto' }} className="options-panel workspace-options">
              <div className="toolbar"><strong>Workspace</strong>
                <button type="button" {...{ popovertarget: workspaceOptionsId, popovertargetaction: 'hide' }}>Close</button>
              </div>
              {screens.filter(screen => screen !== 'chat').map(screenLink)}
            </div>
          </nav> : <nav className="tabs" aria-label="Views">{screens.map(screenLink)}</nav>}
          {sessionBar}
        </div>
      </div>
    </header>
    {transportPhase !== 'ready' && <p className="snapshot-status" role="status">Showing last snapshot. Controls resume after reconnection.</p>}
    <main id="main-content" tabIndex={-1}>
      <h1 className={route.screen === 'chat' ? 'visually-hidden' : 'screen-heading'} ref={heading} tabIndex={-1}>
        {screenNames[route.screen]}
      </h1>
      {!showChat && <section className="selection-context" aria-label="Selected context">
        <strong>{selectedContext}</strong>
        {(route.selection.kind !== 'none' || issue) && <button onClick={() => navigate({ ...route, selection: { kind: 'none' } })}>Clear selection</button>}
        <label><input type="checkbox" checked={route.global} onChange={event => navigate({ ...route, global: event.currentTarget.checked })} />Global activity</label>
        {issue && <p className="error" role="status">{issue}</p>}
        {resolved.missing && <p className="error" role="status">The selected actor or conversation is unavailable. Choose another context to continue.</p>}
        {resolved.actor?.kind === 'workflow' && !resolved.conversationId && <p role="status">Workflow actor model history is unavailable.</p>}
      </section>}
      {!screens.includes(route.screen) ? <Empty>This view is unavailable in this host mode. Choose a view above.</Empty> : <>
        {((route.screen === 'tree' && !embedded) || ['timeline', 'inbox'].includes(route.screen)) && <div className="toolbar">
          <label>Search <input type="search" value={search} onChange={event => { setSearch(event.target.value); setPage(0); setActorPage(0); }} />
          </label>
          {route.screen === 'tree' && <button disabled={route.selection.kind === 'none'} onClick={() => {
            setSearch(''); if (route.selection.kind === 'actor') {
              const index = (data.actors ?? []).findIndex(actor => sameSelection(route.selection, { kind: 'actor', identity: identityOf(actor) }));
              setActorPage(Math.max(0, Math.floor(index / 100)));
            }
            else if (route.selection.kind === 'conversation') {
              const selectedId = route.selection.conversationId;
              const index = orderedNodes.findIndex(({ node }) => node.id === selectedId);
              setPage(Math.max(0, Math.floor(index / 100)));
            }
          }}>Jump to selected</button>}
        </div>}
        {route.screen === 'tree' && (embedded ? <ActiveWorkerTree data={data} route={route} navigate={navigate} /> : <ConversationTreeView {...{ actors, conversations, link, inspect, route, setPage, setActorPage }} />)}
        {route.screen === 'timeline' && timeline}
        {showInbox && <InboxView {...{ inbox, endpoints, endpointNodes, endpointActors, link, route, navigate, setPage }} />}
        {showChat && <ChatInputs key={selectedIdentity} records={selectedCommands}><WorkerChat inputRevision={inputRevision} data={data} route={route} transportPhase={transportPhase} issue={issue} onAuthExpired={onAuthExpired}
          outgoing={<OutgoingInputs unified={!!resolved.actor?.outputOrigin} records={selectedCommands} editable={acceptsDraft(resolved.actor, Boolean(issue || resolved.missing))} />}
          composer={<ActorComposer onRetry={onRetry} key={selectedIdentity ?? 'none'} data={data} route={route} unavailable={Boolean(issue || resolved.missing)} ready={transportPhase === 'ready'} onHostCommand={onHostCommand} operations={selectedCommands} />} /></ChatInputs>}
        {showDemo && <CommandView {...{ onDemoCommand, transportPhase, demoFeedback, acceptedCommandIds, commandIds, timeline }} />}
      </>}{route.requestId && <NodeWindow requestId={route.requestId} conversationId={inspected?.nodeId} hostRun={data.hostRun} refreshKey={inspected?.historyRefreshKey} onAuthExpired={onAuthExpired} onClose={closeInspector} />}
    </main>
  </div>;
}
