import { ObserveInputPage } from './chat-inputs'
import { useContext, useEffect, useRef, useState } from 'react'
import { actorOutputKey, type ActorOutputOrigin } from './actor-output'
import type { StoredActorForm } from './form-model'
import { mergeEntries, boundEntries } from './chat-timeline'
import { readUnifiedPage, type UnifiedPage, type UnifiedEntry } from './conversation-client'
import type { ConversationViewport } from './useConversationViewport'

export interface ConversationHistoryOptions {
  origin: ActorOutputOrigin
  requestId?: string
  revision?: string
  ready: boolean
  active: boolean
  onAuthExpired?: () => void
}
type LatestRead = Awaited<ReturnType<typeof readUnifiedPage>>
type HistoryViewport = Pick<ConversationViewport, 'reading' | 'pinned' | 'preserveAnchor' | 'notifyActivity' | 'clearActivity'>

/** Owns retained data only. Viewport policy is supplied by the mounted chat. */
export function useConversationHistory({ origin, requestId, revision, ready, active, onAuthExpired }: ConversationHistoryOptions, { reading, pinned, preserveAnchor, notifyActivity, clearActivity }: HistoryViewport) {
  const observeInputs = useContext(ObserveInputPage)
  const [page, setPage] = useState<UnifiedPage>()
  const [entries, setEntries] = useState<readonly UnifiedEntry[]>([])
  const entriesRef = useRef(entries)
  const [older, setOlder] = useState<string | null>(null)
  const [issue, setIssue] = useState('')
  const [attempt, setAttempt] = useState(0)
  const [loadingOlder, setLoadingOlder] = useState(false)
  const [windowed, setWindowed] = useState(false)
  const controllerOlder = useRef<AbortController>()
  const generation = useRef(0)
  const replaceLatest = useRef(false)
  const latestSequence = useRef('0')
  const applied = useRef<{ read: LatestRead; requestId?: string; pinned: boolean }>()
  const identity = actorOutputKey(origin)
  function publishEntries(next: readonly UnifiedEntry[]) {
    entriesRef.current = next
    setEntries(next)
  }
  function updateForm(form: StoredActorForm) {
    publishEntries(mergeEntries(entriesRef.current, [{ kind: 'form', sequence: form.sequence, form }]))
  }
  function applyLatest(read: LatestRead) {
    applied.current = { read, requestId, pinned: pinned.current }
    const next = read.page
    const newest = next.entries.at(-1)?.sequence ?? '0'
    if (latestSequence.current !== '0' && BigInt(newest) > BigInt(latestSequence.current) && !pinned.current) notifyActivity()
    latestSequence.current = newest
    if (!pinned.current) preserveAnchor()
    setPage(next)
    const current = entriesRef.current
    const existing = new Set(current.map(entry => entry.sequence))
    const overlap = next.entries.some(entry => existing.has(entry.sequence))
    const newerWindow = current.length > 0 && next.entries.length > 0 && !overlap && BigInt(next.entries[0]!.sequence) > BigInt(current.at(-1)!.sequence)
    if (newerWindow && !pinned.current && !replaceLatest.current) {
      setWindowed(true)
      notifyActivity()
    } else if (replaceLatest.current || newerWindow) {
      replaceLatest.current = false
      const latest = new Set(next.entries.map(entry => entry.sequence))
      publishEntries(mergeEntries(current.filter(entry => latest.has(entry.sequence)), next.entries))
      setOlder(next.previousBefore ?? null)
      setWindowed(false)
    } else {
      const incoming = !pinned.current && current.length ? next.entries.filter(entry => existing.has(entry.sequence)) : next.entries
      const merged = mergeEntries(current, incoming)
      const bounded = boundEntries(merged, 'latest')
      if (bounded.trimmed) { setWindowed(true); setOlder(bounded.entries[0]!.sequence) }
      else if (!current.length) setOlder(next.previousBefore ?? null)
      publishEntries(bounded.entries)
    }
  }
  const wake = useRef<() => void>()
  useEffect(() => { wake.current?.() }, [revision])
  useEffect(() => {
    const held = applied.current
    if (!reading && pinned.current && held && !held.pinned && held.requestId === requestId) {
      applyLatest(held.read)
      // A retained read predates the current input status. Only visible
      // publications can settle a bubble without a fresh page.
      observeInputs?.()(entriesRef.current, false)
    }
  }, [reading])
  useEffect(() => {
    if (!ready) return
    const controller = new AbortController()
    const currentGeneration = ++generation.current
    controllerOlder.current?.abort()
    setLoadingOlder(false)
    let timer: ReturnType<typeof setTimeout> | undefined
    let busy = false
    let pending = false
    let idleDelay = 0
    const load = async () => {
      if (busy) { pending = true; return }
      busy = true
      try {
        const observe = observeInputs?.()
        const previous = applied.current
        const read = await readUnifiedPage(origin, requestId, undefined, controller.signal, onAuthExpired, previous?.read)
        if (!controller.signal.aborted && currentGeneration === generation.current) {
          setIssue('')
          // Reconcile missed events even on idle connections. Only unchanged
          // responses back off, so bursts still get two quick follow-up reads.
          idleDelay = read === previous?.read ? Math.min(30_000, idleDelay * 2 || 2_000) : 0
          // A reader who resumes following may need rows held back when the
          // identical page last arrived. An unpinned reader already has their slice.
          if (read === previous?.read && (!pinned.current || previous.pinned) && !replaceLatest.current) {
            if (pinned.current && read.page.previousBefore !== null) observe?.(entriesRef.current, true)
            return
          }
          applyLatest(read)
          observe?.(entriesRef.current, pinned.current && read.page.previousBefore !== null)
        }
      } catch (error) { if (!controller.signal.aborted) setIssue(error instanceof Error ? error.message : String(error)) }
      finally {
        busy = false
        if (!controller.signal.aborted) {
          if (pending) { pending = false; void load() }
          else if (active) timer = setTimeout(load, idleDelay || 2_000)
        }
      }
    }
    // Coalesce a burst into one follow-up. An in-flight read may be the only
    // available view of a submission, and revisions never invalidate old pages.
    wake.current = () => {
      clearTimeout(timer)
      idleDelay = 0
      void load()
    }
    void load()
    return () => { wake.current = undefined; controller.abort(); controllerOlder.current?.abort(); clearTimeout(timer) }
  }, [identity, requestId, ready, active, attempt, onAuthExpired, observeInputs])
  async function loadOlder() {
    if (older === null || loadingOlder || !ready) return
    const controller = new AbortController()
    controllerOlder.current = controller
    const currentGeneration = generation.current
    const cursor = older
    setLoadingOlder(true); setIssue('')
    try {
      const { page: next } = await readUnifiedPage(origin, requestId, cursor, controller.signal, onAuthExpired)
      if (controller.signal.aborted || currentGeneration !== generation.current) return
      pinned.current = false
      preserveAnchor()
      const merged = mergeEntries(entriesRef.current, next.entries)
      const bounded = boundEntries(merged, 'oldest')
      if (bounded.trimmed) setWindowed(true)
      publishEntries(bounded.entries)
      observeInputs?.()(bounded.entries, false)
      setOlder(next.previousBefore ?? null)
    } catch (error) { if (!controller.signal.aborted) setIssue(error instanceof Error ? error.message : String(error)) }
    finally { if (!controller.signal.aborted) setLoadingOlder(false) }
  }
  function returnToLatest() { replaceLatest.current = true; pinned.current = true; clearActivity(); setAttempt(value => value + 1) }
  return { page, entries, older, issue, loadingOlder, windowed, updateForm, loadOlder, returnToLatest, refresh: () => setAttempt(value => value + 1) }
}
