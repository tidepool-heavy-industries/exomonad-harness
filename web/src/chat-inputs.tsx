import { createContext, useCallback, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import { canonicalOperationId, isOperationId, sameHostIdentity } from './protocol'
import type { UnifiedEntry } from './conversation-client'
import { inputIsIncluded, inputWasRefused } from './command-presentation'
import type { BrowserCommandRecord } from './pending-commands'

type Evidence = { sequence: string; envelope: string; request: string }
type History = ReadonlyMap<string, Evidence | 'offscreen'>
type ReadObserver = (entries: readonly UnifiedEntry[], pagedLatest: boolean) => void

export const ObserveInputPage = createContext<(() => ReadObserver) | undefined>(undefined)
export const InputHistory = createContext<History>(new Map())

// The publication and command endpoints can arrive in either order. Keep only
// evidence for this worker's local submissions, even when the user pages away.
// No receipt or retry authority is inferred from presentation state.
export function ChatInputs({ records, children }: { records: readonly BrowserCommandRecord[]; children: ReactNode }) {
  const [history, setHistory] = useState<History>(new Map())
  const current = useRef(records)
  useLayoutEffect(() => { current.current = records }, [records])

  const observe = useCallback((): ReadObserver => {
    // A read already in flight when status changes cannot locate that input
    // outside the current window, even when the page has an older cursor.
    const atStart = current.current
    return (entries, pagedLatest) => {
      const inputs = current.current.filter(record => record.submission.command.action === 'input')
      if (!inputs.length) return
      const local = new Map(inputs.map(record => [canonicalOperationId(record.submission.operation_id), record]))
      setHistory(previous => {
        const next = new Map(previous)
        for (const key of next.keys()) if (!local.has(key)) next.delete(key)
        for (const entry of entries) {
          if (entry.kind !== 'message' || !entry.inputOperation) continue
          const ref = entry.inputOperation
          if (!isOperationId(ref.operationId)) continue
          const key = canonicalOperationId(ref.operationId)
          const record = local.get(key)
          if (record && record.hostRun === ref.target.run && sameHostIdentity(record.submission.command.target, ref.target)) {
            next.set(key, { sequence: entry.sequence, envelope: ref.envelopeId, request: entry.requestId })
          }
        }
        if (pagedLatest) {
          for (const record of atStart) {
            if (!inputIsIncluded(record)) continue
            const key = canonicalOperationId(record.submission.operation_id)
            if (local.has(key) && !next.has(key)) next.set(key, 'offscreen')
          }
        }
        return next.size === previous.size && [...next].every(([key, value]) => {
          const old = previous.get(key)
          return old === value || (old && old !== 'offscreen' && value !== 'offscreen'
            && old.sequence === value.sequence && old.envelope === value.envelope && old.request === value.request)
        }) ? previous : next
      })
    }
  }, [])

  // Recheck retained publication evidence when a receipt or status arrives.
  // Both the local bubble and its replacement use this same set of matches.
  const matched = useMemo(() => {
    const result = new Map<string, Evidence | 'offscreen'>()
    for (const record of records) {
      if (record.submission.command.action !== 'input' || inputWasRefused(record)) continue
      const key = canonicalOperationId(record.submission.operation_id)
      const evidence = history.get(key)
      if (evidence === 'offscreen') {
        if (inputIsIncluded(record)) result.set(key, evidence)
      } else if (evidence && (!record.envelopeId || evidence.envelope === record.envelopeId)
        && (record.inputObservation?.state !== 'included' || record.inputObservation.request === evidence.request)) {
        result.set(key, evidence)
      }
    }
    return result
  }, [records, history])
  return <ObserveInputPage.Provider value={observe}><InputHistory.Provider value={matched}>{children}</InputHistory.Provider></ObserveInputPage.Provider>
}

export function inHistory(history: History, record: BrowserCommandRecord) {
  return history.has(canonicalOperationId(record.submission.operation_id))
}

export function localInput(history: History, operationId: string, sequence: string) {
  if (!isOperationId(operationId)) return false
  const match = history.get(canonicalOperationId(operationId))
  return match !== 'offscreen' && match?.sequence === sequence
}
