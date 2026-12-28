import { actorIdentityKey, type HostActorIdentity } from './protocol'
import type { HarnessViewModel } from './view-model'

export type WorkerActor = NonNullable<HarnessViewModel['actors']>[number]

export interface WorkerTreeNode {
  readonly key: string
  readonly actor: WorkerActor
  readonly children: readonly WorkerTreeNode[]
  readonly context: boolean
  readonly sharesName: boolean
  readonly lineage?: 'orphan' | 'cycle' | 'truncated'
}

export interface WorkerTree {
  readonly roots: readonly WorkerTreeNode[]
  readonly count: number
  readonly omitted: number
}

const terminal = (actor: WorkerActor) => actor.lifecycle === 'retired' || actor.lifecycle === 'lost'
export const workerTreeNodeLimit = 500

export const identityOfWorker = (actor: WorkerActor): HostActorIdentity => ({ run: actor.run, actor: actor.name, incarnation: actor.incarnation })
const workerKey = (actor: WorkerActor) => actorIdentityKey(identityOfWorker(actor))

/** Build an exact-identity actor hierarchy with a hard DOM bound. */
export function buildActiveWorkerTree(
  actors: readonly WorkerActor[] | undefined,
  hostRun: string | undefined,
  includeHistory = false,
  requestedLimit = workerTreeNodeLimit,
): WorkerTree {
  const limit = Math.min(workerTreeNodeLimit, Math.floor(requestedLimit))
  if (!hostRun || !actors?.length || !(limit > 0)) return { roots: [], count: 0, omitted: 0 }

  const byIdentity = new Map<string, WorkerActor>()
  for (const actor of actors) {
    if (actor.run === hostRun) byIdentity.set(workerKey(actor), actor)
  }

  const current = [...byIdentity.values()]
  const active = current.filter(actor => !terminal(actor))
  const selected = new Map<string, { actor: WorkerActor; context: boolean }>()
  const activePriorityLimit = Math.max(1, limit - Math.min(100, Math.floor(limit / 5)))
  const priority = active.slice(0, activePriorityLimit)
  for (const actor of priority)
    selected.set(workerKey(actor), { actor, context: false })

  // Keep terminal ancestors only when needed to connect an active actor to its
  // real parent. Shared paths are visited once, even in very large trees.
  const visitedAncestors = new Set<string>()
  for (const actor of priority) {
    let parentIdentity = actor.parentIdentity
    while (parentIdentity) {
      const parentKey = actorIdentityKey(parentIdentity)
      if (visitedAncestors.has(parentKey)) break
      visitedAncestors.add(parentKey)
      const parent = byIdentity.get(parentKey)
      if (!parent) break
      if (terminal(parent) && !selected.has(parentKey)) {
        if (selected.size >= limit) break
        selected.set(parentKey, { actor: parent, context: true })
      }
      if (!selected.has(parentKey) && selected.size >= limit) break
      parentIdentity = parent.parentIdentity
    }
  }

  // Use any room left after ancestor context for additional active workers.
  for (const actor of active.slice(activePriorityLimit)) {
    if (selected.size >= limit) break
    const key = workerKey(actor)
    if (!selected.has(key)) selected.set(key, { actor, context: false })
  }

  if (includeHistory) {
    for (const actor of current) {
      if (selected.size >= limit) break
      const key = workerKey(actor)
      if (!selected.has(key)) selected.set(key, { actor, context: false })
    }
  }

  const omitted = includeHistory
    ? current.length - selected.size
    : active.length - [...selected.values()].filter(value => !value.context).length
  const parentKeys = new Map<string, string | undefined>()
  const lineage = new Map<string, WorkerTreeNode['lineage']>()
  for (const [key, value] of selected) {
    const parent = value.actor.parentIdentity
    if (!parent) continue
    const parentKey = actorIdentityKey(parent)
    if (!selected.has(parentKey)) {
      lineage.set(key, byIdentity.has(parentKey) ? 'truncated' : 'orphan')
    } else {
      parentKeys.set(key, parentKey)
    }
  }

  // Parent relationships are a functional graph. Break one exact edge in each
  // detected cycle so rendering always terminates.
  const settled = new Set<string>()
  for (const start of selected.keys()) {
    if (settled.has(start)) continue
    const path: string[] = []
    const positions = new Map<string, number>()
    let key: string | undefined = start
    while (key && selected.has(key) && !settled.has(key)) {
      const earlier = positions.get(key)
      if (earlier !== undefined) {
        const cycleRoot = path[earlier]!
        parentKeys.delete(cycleRoot)
        lineage.set(cycleRoot, 'cycle')
        break
      }
      positions.set(key, path.length)
      path.push(key)
      key = parentKeys.get(key)
    }
    for (const item of path) settled.add(item)
  }

  const nameCounts = new Map<string, number>()
  for (const { actor } of selected.values()) {
    nameCounts.set(actor.name, (nameCounts.get(actor.name) ?? 0) + 1)
  }
  const nodes = new Map([...selected].map(([key, value]) => [key, {
      key,
      actor: value.actor,
      children: [] as WorkerTreeNode[],
      context: value.context,
      sharesName: nameCounts.get(value.actor.name)! > 1,
      lineage: lineage.get(key),
    }] as const))
  const roots: WorkerTreeNode[] = []
  for (const [key, node] of nodes) {
    const parentKey = parentKeys.get(key)
    if (parentKey === undefined) roots.push(node)
    else nodes.get(parentKey)!.children.push(node)
  }
  return { roots, count: nodes.size, omitted }
}
