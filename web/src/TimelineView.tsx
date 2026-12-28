import type { ReactNode } from 'react'
import type { HarnessViewModel } from './view-model'
import type { Selection, Screen } from './client-contract'
import { formatActivityTime, pageRows } from './selectors'
import { Empty, Pager } from './view-controls'
import LocalTime from './LocalTime'
import './SupportingViews.css'

interface TimelineViewProps {
  activity: ReturnType<typeof pageRows<HarnessViewModel['timeline'][number]>>
  now: number
  inspect: (requestId: string, trigger?: HTMLElement) => void
  link: (selection: Selection, label: string, screen?: Screen) => ReactNode
  setPage: (page: number) => void
}

export default function TimelineView({ activity, now, inspect, link, setPage }: TimelineViewProps) {
  return <>
    <table aria-label="Conversation activity timeline" className="support-table">
      <thead><tr>
        <th scope="col">Activity</th>
        <th scope="col">State</th>
        <th scope="col">Time</th>
      </tr></thead>
      <tbody>
        {activity.rows.map(item => {
          const time = formatActivityTime(item, now)
          return <tr key={item.key ?? `${item.kind}:${item.id}`}>
            <td>
              <strong>{item.toolName ?? item.label}</strong>
              {(item.kind === 'request' || item.parentId) && <div className="support-links">
                {item.kind === 'request' && <button type="button" onClick={event => inspect(item.id, event.currentTarget)}>Inspect history</button>}
                {item.parentId && <button type="button" onClick={event => inspect(item.parentId!, event.currentTarget)}>Inspect parent request</button>}
              </div>}
              <details className="support-details">
                <summary>Details</summary>
                {item.output !== undefined && <pre>{typeof item.output === 'string' ? item.output : JSON.stringify(item.output, null, 2)}</pre>}
                {item.detail && <p>{item.detail}</p>}
                <dl>
                  <dt>Conversation</dt><dd>{link({ kind: 'conversation', conversationId: item.nodeId }, item.nodeId)}</dd>
                  <dt>{item.kind === 'request' ? 'Request ID' : 'Activity ID'}</dt><dd>{item.id}</dd>
                  {item.commandId && <><dt>Command ID</dt><dd>{item.commandId}</dd></>}
                  {item.requestId && <><dt>Request ID</dt><dd>{item.requestId}</dd></>}
                  {item.callId && <><dt>Call ID</dt><dd>{item.callId}</dd></>}
                  {item.toolKind && <><dt>Tool kind</dt><dd>{item.toolKind}</dd></>}
                  {time.start !== 'Unavailable' && <><dt>Started</dt><dd>{time.start}</dd></>}
                </dl>
              </details>
            </td>
            <td>
              {item.state}
              {item.outcome && item.outcome !== item.state && <span className="support-meta">{item.outcome}</span>}
              {item.delivered !== undefined && <span className="support-meta">{item.delivered ? 'Delivered' : 'Undelivered'}</span>}
            </td>
            <td>
              <LocalTime timestamp={time.start} />
              {time.duration !== 'Unavailable' && <span className="support-meta">{time.duration}</span>}
            </td>
          </tr>
        })}
      </tbody>
    </table>
    {!activity.total && <Empty>No activity is available for this context.</Empty>}
    <Pager page={activity.page} count={activity.pageCount} total={activity.total} onPage={setPage} />
  </>
}
