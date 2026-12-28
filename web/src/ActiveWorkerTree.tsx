import { useId, useMemo, useState } from 'react'
import { handleNavigationClick, routeUrl } from './navigation'
import type { RouteState } from './client-contract'
import { buildActiveWorkerTree, identityOfWorker, type WorkerTreeNode } from './active-worker-tree'
import { actorIdentityKey } from './protocol'
import type { HarnessViewModel } from './view-model'
import './ActiveWorkerTree.css'

export interface ActiveWorkerTreeProps {
  readonly data: HarnessViewModel
  readonly route: RouteState
  readonly navigate: (route: RouteState) => void
}

const lineageNotes = {
  orphan: 'Parent unavailable in this run',
  cycle: 'Parent links form a cycle',
  truncated: 'Parent omitted by the tree limit',
}

function WorkerBranch({ node, level, route, navigate }: {
  node: WorkerTreeNode
  level: number
  route: RouteState
  navigate: ActiveWorkerTreeProps['navigate']
}) {
  const [expanded, setExpanded] = useState(true)
  const childrenId = useId()
  const { actor, children } = node
  const identity = identityOfWorker(actor)
  const isCurrent = route.selection.kind === 'actor' && actorIdentityKey(route.selection.identity) === node.key
  const destination: RouteState = { ...route, screen: 'chat', requestId: undefined, selection: { kind: 'actor', identity } }
  const label = actor.kind === 'model' ? `Open chat with ${actor.name}` : `Open actor page for workflow actor ${actor.name}`
  const disambiguation = node.sharesName ? `, incarnation ${actor.incarnation}` : ''

  return <li className={node.context ? 'worker-tree-item is-context' : 'worker-tree-item'}>
    <div className="worker-tree-row">
      <a href={routeUrl(destination, new URL(window.location.href)).href}
        aria-current={isCurrent || undefined}
        aria-label={`${label}, ${actor.lifecycle}${disambiguation}`}
        onClick={event => handleNavigationClick(event, () => navigate(destination))}>
        <strong>{actor.name}</strong>
        <span className="worker-tree-meta">
          {actor.kind === 'workflow' && 'Workflow · '}{actor.lifecycle}
          {node.context && ' · ancestor'}
          {node.sharesName && ` · incarnation ${actor.incarnation}`}
        </span>
        {node.lineage && <span className="worker-tree-meta">{lineageNotes[node.lineage]}</span>}
      </a>
      {children.length > 0 && <button type="button" className="worker-tree-toggle"
        aria-label={`${expanded ? 'Collapse' : 'Expand'} children of ${actor.name}${disambiguation}`}
        aria-expanded={expanded} aria-controls={childrenId}
        onClick={() => setExpanded(value => !value)}>
        <span aria-hidden="true">{expanded ? '▾' : '▸'}</span>
      </button>}
    </div>
    <details className="worker-tree-identity">
      <summary>Identity</summary>
      <dl>
        <dt>Incarnation</dt><dd>{actor.incarnation}</dd>
        {actor.parentIdentity && <>
          <dt>Parent</dt><dd>{actor.parentIdentity.actor} · incarnation {actor.parentIdentity.incarnation}</dd>
        </>}
      </dl>
    </details>
    {children.length > 0 && <ul id={childrenId} role="list" hidden={!expanded}
      className={level < 4 ? 'worker-tree-list worker-tree-indent' : 'worker-tree-list'}>
      {children.map(child => <WorkerBranch key={child.key} node={child} level={level + 1} route={route} navigate={navigate} />)}
    </ul>}
  </li>
}

export default function ActiveWorkerTree({ data, route, navigate }: ActiveWorkerTreeProps) {
  const [includeHistory, setIncludeHistory] = useState(false)
  const tree = useMemo(
    () => buildActiveWorkerTree(data.actors, data.hostRun, includeHistory),
    [data.actors, data.hostRun, includeHistory],
  )

  return <section className="active-worker-tree" aria-label="Worker hierarchy">
    <div className="active-worker-tree-heading">
      <div>
        <h2>Workers</h2>
        {data.hostRun && <p className="hint">Run {data.hostRun}</p>}
      </div>
      <label className="worker-history-toggle">
        <input type="checkbox" checked={includeHistory} onChange={event => setIncludeHistory(event.currentTarget.checked)} />
        Include retired and lost workers
      </label>
    </div>
    {tree.count === 0 && <p className="empty" role="status">{data.hostRun ? 'No workers are available for this run.' : 'The host run is unavailable.'}</p>}
    {tree.omitted > 0 && <p className="hint" role="status">Showing {tree.count} workers. {tree.omitted} more are outside the tree limit.</p>}
    {tree.count > 0 && <ul role="list" className="worker-tree-list">
      {tree.roots.map(node => <WorkerBranch key={node.key} node={node} level={0} route={route} navigate={navigate} />)}
    </ul>}
  </section>
}
