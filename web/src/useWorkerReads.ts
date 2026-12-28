import { useState } from 'react'
import { actorOutputKey, type ActorOutputOrigin } from './actor-output'
import { belongsTo, type HistoryRevision, type LiveOutput } from './live-output'
import { actorIdentityKey, type HostActorIdentity } from './protocol'
import type { HarnessViewModel } from './view-model'

type Activity = HarnessViewModel['timeline'][number]
const empty: readonly never[] = []

/** Retain immutable selected rows across updates to other workers. */
function selectedRows<T>() {
  let source: readonly T[] | undefined
  let selection: string | undefined
  let result: readonly T[] = empty
  return (rows: readonly T[], key: string | undefined, include: (row: T) => boolean) => {
    if (rows === source && key === selection) return result
    const selected = rows.filter(include)
    if (selected.length !== result.length || selected.some((row, index) => row !== result[index])) result = selected
    source = rows
    selection = key
    return result
  }
}

function createWorkerReads() {
  const selectOutput = selectedRows<LiveOutput>()
  const selectRevisions = selectedRows<HistoryRevision>()
  const selectRequests = selectedRows<Activity>()
  const selectConversationRequests = selectedRows<Activity>()
  const selectJobs = selectedRows<Activity>()
  let indexed: readonly Activity[] = empty
  let requests: ReadonlyMap<string, Activity> = new Map()

  return (data: HarnessViewModel, identity: HostActorIdentity | undefined, conversationId: string | undefined,
    outputOrigin: ActorOutputOrigin | undefined) => {
    const liveOutput = selectOutput(data.liveOutput ?? empty, identity && actorIdentityKey(identity),
      output => identity !== undefined && belongsTo(output, identity))
    // The legacy reader checks these run-local revisions against Store-proven
    // request lineage, which may include parents from another actor.
    const historyRevisions = selectRevisions(data.historyRevisions ?? empty, identity?.run,
      revision => identity !== undefined && revision.origin.kind === 'embedded' && revision.origin.run === identity.run)
    const requestRows = selectRequests(data.timeline, undefined, row => row.kind === 'request')
    if (requestRows !== indexed) {
      indexed = requestRows
      requests = new Map(requestRows.map(row => [row.id, row]))
    }
    const conversationRequests = selectConversationRequests(requestRows, conversationId,
      row => conversationId !== undefined && row.nodeId === conversationId)
    const jobs = selectJobs(data.timeline, conversationId,
      row => conversationId !== undefined && row.kind === 'job' && row.nodeId === conversationId)
    const outputIdentity = outputOrigin && actorOutputKey(outputOrigin)
    const outputRevision = outputIdentity === undefined ? undefined : data.actorOutputRevisions?.find(
      reference => actorOutputKey(reference.origin) === outputIdentity)?.sequence
    const conversationVersion = data.nodes.find(node => node.id === conversationId)?.version
    return { liveOutput, historyRevisions, requests, conversationRequests, jobs, outputRevision, conversationVersion }
  }
}

export function useWorkerReads(data: HarnessViewModel, identity: HostActorIdentity | undefined, conversationId: string | undefined,
  outputOrigin: ActorOutputOrigin | undefined) {
  const [project] = useState(createWorkerReads)
  return project(data, identity, conversationId, outputOrigin)
}
