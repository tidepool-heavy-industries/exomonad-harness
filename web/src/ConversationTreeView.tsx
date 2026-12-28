import type { ReactNode } from 'react'
import type { RouteState, Selection, Screen } from './client-contract'
import { actorIdentityKey } from './protocol'
import { identityOfWorker, type WorkerActor } from './active-worker-tree'
import { pageRows, type TreeRow } from './selectors'
import { Empty, Pager } from './view-controls'
import './SupportingViews.css'

interface ConversationTreeProps {
  actors: ReturnType<typeof pageRows<WorkerActor>>
  conversations: ReturnType<typeof pageRows<TreeRow>>
  link: (selection: Selection, label: string, screen?: Screen) => ReactNode
  inspect: (requestId: string, trigger?: HTMLElement) => void
  route: RouteState
  setPage: (page: number) => void
  setActorPage: (page: number) => void
}

export default function ConversationTreeView({ actors, conversations, link, inspect, route, setPage, setActorPage }: ConversationTreeProps) {
  const selected = route.selection
  const selectedActor = selected.kind === 'actor' ? actorIdentityKey(selected.identity) : undefined

  return <>
    <section aria-label="Host actors">
      <h2>Host actors</h2>
      <table aria-label="Host actor lifecycles" className="support-table">
        <thead><tr><th scope="col">Actor</th><th scope="col">State</th></tr></thead>
        <tbody>
          {actors.rows.map(actor => {
            const identity = identityOfWorker(actor)
            const key = actorIdentityKey(identity)
            return <tr key={key} data-current={selectedActor === key || undefined}>
              <td>
                {link({ kind: 'actor', identity }, actor.name)}
                <span className="support-meta">{actor.kind}</span>
                <details className="support-details">
                  <summary>Identity</summary>
                  <dl>
                    <dt>Run</dt><dd>{actor.run}</dd>
                    <dt>Incarnation</dt><dd>{actor.incarnation}</dd>
                    {actor.parentIdentity && <><dt>Parent</dt><dd>{link({ kind: 'actor', identity: actor.parentIdentity }, actor.parentIdentity.actor)}</dd></>}
                    {actor.modelConversation && <><dt>Conversation</dt><dd>{link({ kind: 'conversation', conversationId: actor.modelConversation }, actor.modelConversation)}</dd></>}
                  </dl>
                </details>
              </td>
              <td>{actor.lifecycle}</td>
            </tr>
          })}
        </tbody>
      </table>
      <Pager page={actors.page} count={actors.pageCount} total={actors.total} onPage={setActorPage} />
    </section>
    <section aria-label="Conversations">
      <h2>Conversations</h2>
      <table aria-label="Conversation tree" className="support-table">
        <thead><tr><th scope="col">Conversation</th><th scope="col">State</th></tr></thead>
        <tbody>
          {conversations.rows.map(({ node, depth, lineage }) => <tr key={node.id}
            data-current={(selected.kind === 'conversation' && selected.conversationId === node.id) || undefined}>
            <td style={{ paddingInlineStart: `${.5 + Math.min(depth, 4) * .5}rem` }}>
              {link({ kind: 'conversation', conversationId: node.id }, node.name)}
              {lineage === 'orphan' && <span className="support-meta">Parent unavailable</span>}
              {lineage === 'cycle' && <span className="support-meta">Parent links form a cycle</span>}
              {node.forkSourceRequestId && <div className="support-links">
                <button type="button" onClick={event => inspect(node.forkSourceRequestId!, event.currentTarget)}>Inspect fork source</button>
              </div>}
              <details className="support-details">
                <summary>Details</summary>
                <dl>
                  <dt>Conversation ID</dt><dd>{node.id}</dd>
                  {node.model && <><dt>Model</dt><dd>{node.model}</dd></>}
                  {node.effort && <><dt>Effort</dt><dd>{node.effort}</dd></>}
                  {node.updatedAt && <><dt>Last updated</dt><dd>{node.updatedAt}</dd></>}
                </dl>
                {node.detail && <p>{node.detail}</p>}
              </details>
            </td>
            <td>{node.state}</td>
          </tr>)}
        </tbody>
      </table>
      {!conversations.total && <Empty>No conversations are available.</Empty>}
      <Pager page={conversations.page} count={conversations.pageCount} total={conversations.total} onPage={setPage} />
    </section>
  </>
}
