import type { ReactNode } from 'react'
import type { HarnessViewModel } from './view-model'
import type { RouteState, Selection, Screen } from './client-contract'
import { actorIdentityKey } from './protocol'
import { identityOfWorker } from './active-worker-tree'
import { pageRows } from './selectors'
import { Empty, Pager } from './view-controls'
import LocalTime from './LocalTime'
import './SupportingViews.css'

const messageTypes = {
  NEW_TASK: 'New task',
  MESSAGE: 'Message',
  FINAL_ANSWER: 'Final answer',
  PROGRESS: 'Progress',
}

interface InboxViewProps {
  inbox: ReturnType<typeof pageRows<HarnessViewModel['inbox'][number]>>
  endpoints: string[]
  endpointNodes: Map<string, HarnessViewModel['nodes']>
  endpointActors: Map<string, NonNullable<HarnessViewModel['actors']>>
  link: (selection: Selection, label: string, screen?: Screen) => ReactNode
  route: RouteState
  navigate: (route: RouteState) => void
  setPage: (page: number) => void
}

export default function InboxView({ inbox, endpoints, endpointNodes, endpointActors, link, route, navigate, setPage }: InboxViewProps) {
  function filter<K extends keyof RouteState['messageFilters']>(key: K, value: RouteState['messageFilters'][K]) {
    navigate({ ...route, messageFilters: { ...route.messageFilters, [key]: value } })
  }

  return <>
    <div className="toolbar filters">
      {(['sender', 'recipient'] as const).map(key => {
        const selected = route.messageFilters[key]
        return <label key={key}>
          {key === 'sender' ? 'Sender' : 'Recipient'}
          <select value={selected ?? ''} onChange={event => filter(key, event.currentTarget.value || undefined)}>
            <option value="">All endpoints</option>
            {selected && !endpoints.includes(selected) && <option>{selected}</option>}
            {endpoints.map(endpoint => <option key={endpoint}>{endpoint}</option>)}
          </select>
        </label>
      })}
      <label>Message type
        <select value={route.messageFilters.type ?? ''} onChange={event => filter('type', (event.currentTarget.value || undefined) as RouteState['messageFilters']['type'])}>
          <option value="">All types</option>
          {Object.entries(messageTypes).map(([value, label]) => <option key={value} value={value}>{label}</option>)}
        </select>
      </label>
    </div>
    <ul role="list" aria-label="Inbox messages" className="support-list">
      {inbox.rows.map(item => {
        const participants = [...new Set(item.recipient ? [item.sender, item.recipient] : [item.sender])]
        return <li key={item.id}>
          <p className="support-payload">{item.message}</p>
          <span className="support-meta">
            {item.type ? messageTypes[item.type] : item.state} · {item.sender}
            {item.recipient && ` → ${item.recipient}`}
            {item.receivedAt && <> · <LocalTime timestamp={item.receivedAt} /></>}
          </span>
          <details className="support-details">
            <summary>Related contexts</summary>
            {participants.map(endpoint => <div key={endpoint}>
              <p><strong>{endpoint}</strong></p>
              <div className="support-links" role="group" aria-label={`Context links for ${endpoint}`}>
                {(endpointNodes.get(endpoint) ?? []).map(node => <span key={node.id}>
                  {link({ kind: 'conversation', conversationId: node.id }, `Open conversation ${node.name} · ${node.id}`)}
                </span>)}
                {(endpointActors.get(endpoint) ?? []).map(actor => <span key={actorIdentityKey(identityOfWorker(actor))}>
                  {link({ kind: 'actor', identity: identityOfWorker(actor) }, `Select actor ${actor.name} · run ${actor.run} · incarnation ${actor.incarnation}`)}
                </span>)}
                <button type="button" onClick={() => filter('sender', endpoint)}>Filter sender {endpoint}</button>
              </div>
            </div>)}
            <dl>
              <dt>Message ID</dt><dd>{item.id}</dd>
              {item.ordinal !== undefined && <><dt>Ordinal</dt><dd>{item.ordinal}</dd></>}
              {item.receivedAt && <><dt>Received</dt><dd>{item.receivedAt}</dd></>}
            </dl>
          </details>
        </li>
      })}
    </ul>
    {!inbox.total && <Empty>No messages match this context and filters.</Empty>}
    <Pager page={inbox.page} count={inbox.pageCount} total={inbox.total} onPage={setPage} />
  </>
}
