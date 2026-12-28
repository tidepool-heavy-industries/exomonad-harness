import CommandView from './CommandView'
import { Empty } from './view-controls'
import { acceptsDraft, ActorComposer, ActorControlPanel, OutgoingInputs } from './ActorControls'
import HostOperations from './HostOperations'
import TimelineView from './TimelineView'
import ConversationTreeView from './ConversationTreeView'
import InboxView from './InboxView'
import { useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from 'react';
import NodeWindow from './NodeWindow';
import WorkerChat from './WorkerChat';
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
  const { route, issue, navigate } = useRoute();
  const resolved = useMemo(() => resolveSelection(data, route.selection), [data.actors, data.nodes, route.selection]);
  const embedded = data.hostRun !== undefined;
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
        navigate({ ...route, screen: target });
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
  const selectedDescription = route.selection.kind === 'actor' ? `${route.selection.identity.actor} · run ${route.selection.identity.run} · incarnation ${route.selection.identity.incarnation}` : route.selection.kind === 'conversation' ? `Conversation ${route.selection.conversationId}` : 'All contexts';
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
  return <div className={`harness${route.screen === 'chat' ? ' is-chat' : ''}`}>
    <a className="skip-link" href="#main-content">Skip to content</a>
    <header className="top">
      <span className="brand">Harness</span>
      <nav className="tabs" aria-label="Views">
        {screens.map(screen => <a className="tab" key={screen} href={routeUrl({ ...route, screen }, new URL(window.location.href)).toString()} aria-current={route.screen === screen ? 'page' : undefined} onClick={event => handleNavigationClick(event, () => navigate({ ...route, screen }))}>
          {screenNames[screen]}
        </a>)}
      </nav>
      {sessionBar}
    </header>
    {transportPhase !== 'ready' && <p className="snapshot-status" role="status">{route.screen === 'chat' ? 'Host unavailable · ' : ''}Showing last snapshot · {transportPhase}; controls await a fresh snapshot.</p>}
    {route.screen !== 'chat' && <section className="selection-context" aria-label="Selected context">
      <strong>Selected context:</strong> <span>
        {selectedDescription}
      </span>
      <button disabled={route.selection.kind === 'none' && !issue} onClick={() => navigate({ ...route, selection: { kind: 'none' } })}>Clear selection</button>
      <label>
        <input type="checkbox" checked={route.global} onChange={event => navigate({ ...route, global: event.target.checked })} />Global activity</label>
      {issue && <p className="error" role="status">
        {issue}
      </p>}{resolved.missing && <p className="error" role="status">The selected actor or conversation is unavailable. The exact selection remains preserved; choose a new context explicitly.</p>}{resolved.actor?.kind === 'workflow' && !resolved.conversationId && <p role="status">Workflow actor model history is unavailable.</p>}
    </section>}
    <main id="main-content" tabIndex={-1}>
      <h1 className={route.screen === 'chat' ? 'visually-hidden' : 'screen-heading'} ref={heading} tabIndex={-1}>
        {screenNames[route.screen]}
      </h1>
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
        {route.screen === 'chat' && <WorkerChat data={data} route={route} navigate={navigate} transportPhase={transportPhase} issue={issue} onAuthExpired={onAuthExpired}
          outgoing={<OutgoingInputs records={selectedCommands} editable={acceptsDraft(resolved.actor, Boolean(issue || resolved.missing))} />}
          composer={<ActorComposer onRetry={onRetry} key={selectedIdentity ?? 'none'} data={data} route={route} unavailable={Boolean(issue || resolved.missing)} ready={transportPhase === 'ready'} onHostCommand={onHostCommand} operations={selectedCommands} />} >
          <ActorControlPanel key={selectedIdentity ?? 'none'} data={data} route={route} unavailable={Boolean(issue || resolved.missing)} ready={transportPhase === 'ready'} onHostCommand={onHostCommand} />
          <details className="actor-operation-details"><summary>Host operations</summary>
          <section className="actor-operations" aria-label="Host operations">
            <div className="toolbar"><h2>Host operations</h2>
              {selectedIdentity && <label><input type="checkbox" checked={allOperations} onChange={event => setAllOperations(event.target.checked)} />All host operations</label>}
            </div>
            <HostOperations key={JSON.stringify([selectedIdentity ?? 'all', showAllOperations])} commands={chatCommands} receipts={chatReceipts} run={data.hostRun} data={data} ready={transportPhase === 'ready' && !issue} onRetry={onRetry} />
            {!chatCommands.length && !chatReceipts.length && <p className="hint">No operations retained for {showAllOperations ? 'this browser or host' : 'this exact actor'}.</p>}
          </section></details>
        </WorkerChat>}
        {showDemo && <CommandView {...{ onDemoCommand, transportPhase, demoFeedback, acceptedCommandIds, commandIds, timeline }} />}
      </>}{route.requestId && <NodeWindow requestId={route.requestId} conversationId={inspected?.nodeId} hostRun={data.hostRun} refreshKey={inspected?.historyRefreshKey} onAuthExpired={onAuthExpired} onClose={closeInspector} />}
    </main>
  </div>;
}
