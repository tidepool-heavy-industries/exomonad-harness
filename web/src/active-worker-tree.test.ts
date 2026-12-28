import { describe, expect, it } from 'vitest'
import { buildActiveWorkerTree, workerTreeNodeLimit, type WorkerActor } from './active-worker-tree'

const identity = (name: string, run = 'run') => ({ run, actor: name, incarnation: 'incarnation-1' })
const actor = (name: string, lifecycle = 'waiting', parentIdentity: WorkerActor['parentIdentity'] = null, run = 'run'): WorkerActor => ({
  id: JSON.stringify([run, name, 'incarnation-1']), name, run, incarnation: 'incarnation-1', parentIdentity,
  kind: 'model', lifecycle,
})

describe('buildActiveWorkerTree', () => {
  it('keeps an exact retired ancestor and disambiguates a live actor at the same path', () => {
    const retiredParent = actor('/parent', 'retired')
    const activeChild = actor('/parent/child', 'running', identity('/parent'))
    const samePathOtherIncarnation = { ...actor('/parent', 'waiting'), id: 'replacement', incarnation: 'incarnation-2' }
    const otherRun = actor('/elsewhere', 'running', null, 'old-run')

    const tree = buildActiveWorkerTree([retiredParent, activeChild, samePathOtherIncarnation, otherRun], 'run')
    expect(tree.count).toBe(3)
    expect(tree.roots).toMatchObject([
      { actor: samePathOtherIncarnation, children: [], context: false, sharesName: true },
      { actor: retiredParent, children: [{ actor: activeChild }], context: true, sharesName: true },
    ])
  })

  it('shows other finished workers only when requested and counts each exact identity once', () => {
    const live = actor('/live')
    const rows = [live, live, actor('/done', 'retired'), actor('/lost', 'lost')]
    expect(buildActiveWorkerTree(rows, 'run').roots.map(node => node.actor.name)).toEqual(['/live'])
    expect(buildActiveWorkerTree(rows, 'run', true).roots.map(node => node.actor.name)).toEqual(['/live', '/done', '/lost'])
  })

  it('marks missing parents and breaks each cycle into a visible root', () => {
    const orphan = actor('/orphan', 'running', identity('/missing'))
    const first = actor('/first', 'running', identity('/second'))
    const second = actor('/second', 'running', identity('/first'))
    const self = actor('/self', 'running', identity('/self'))
    const tree = buildActiveWorkerTree([orphan, first, second, self], 'run')
    expect(tree.count).toBe(4)
    expect(tree.roots).toMatchObject([
      { actor: orphan, lineage: 'orphan', children: [] },
      { actor: first, lineage: 'cycle', children: [{ actor: second, children: [] }] },
      { actor: self, lineage: 'cycle', children: [] },
    ])
  })

  it('labels omitted parent links and keeps history inside the node limit', () => {
    const child = actor('/parent/child', 'running', identity('/parent'))
    const parent = actor('/parent', 'running')
    const historical = actor('/older', 'lost')
    const tree = buildActiveWorkerTree([child, parent, historical], 'run', true, 1)
    expect(tree).toMatchObject({ count: 1, omitted: 2, roots: [{ actor: child, lineage: 'truncated', children: [] }] })
  })

  it('bounds long chains even when the caller requests a higher limit', () => {
    const rows = Array.from({ length: 900 }, (_, i) => actor(`/worker-${i}`, 'running', i ? identity(`/worker-${i - 1}`) : null))
    const tree = buildActiveWorkerTree(rows, 'run', false, 600)
    expect(tree.count).toBe(workerTreeNodeLimit)
    expect(tree.omitted).toBe(900 - workerTreeNodeLimit)
    let [node] = tree.roots
    for (let i = 0; i < workerTreeNodeLimit; i++) {
      expect(node?.actor.name).toBe(`/worker-${i}`)
      node = node?.children[0]
    }
    expect(node).toBeUndefined()
  })
})
