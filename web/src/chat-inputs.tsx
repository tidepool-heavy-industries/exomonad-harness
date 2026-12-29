import { createContext, useCallback, useLayoutEffect, useRef, useState, type ReactNode } from 'react'
import { canonicalOperationId, isOperationId, sameHostIdentity } from './protocol'
import type { UnifiedPage } from './conversation-client'
import { inputIsIncluded, inputWasRefused } from './command-presentation'
import type { BrowserCommandRecord } from './pending-commands'

type Evidence = { envelope: string; request: string }
type History = ReadonlyMap<string, Evidence>

export const ObserveInputPage = createContext<((page: UnifiedPage, latest: boolean) => void) | undefined>(undefined)
export const InputHistory = createContext<History>(new Map())

// The publication and command endpoints can arrive in either order. Keep only
// evidence for this worker's local submissions, even when the user pages away.
// No receipt or retry authority is inferred from presentation state.
export function ChatInputs({ records, children }: { records: readonly BrowserCommandRecord[]; children: ReactNode }) {
  const [history, setHistory] = useState<History>(new Map())
  const current = useRef(records)
  useLayoutEffect(() => { current.current = records }, [records])

  const observe = useCallback((page: UnifiedPage, latest: boolean) => {
    const inputs = current.current.filter(record => record.submission.command.action === 'input')
    if (!inputs.length) return
    const local = new Map(inputs.map(record => [canonicalOperationId(record.submission.operation_id), record]))
    setHistory(previous => {
      const next = new Map(previous)
      for (const key of next.keys()) if (!local.has(key)) next.delete(key)
      for (const entry of page.entries) {
        if (entry.kind !== 'message' || !entry.inputOperation) continue
        const ref = entry.inputOperation
        if (!isOperationId(ref.operationId)) continue
        const key = canonicalOperationId(ref.operationId)
        const record = local.get(key)
        if (record && record.hostRun === ref.target.run && sameHostIdentity(record.submission.command.target, ref.target)) {
          next.set(key, { envelope: ref.envelopeId, request: entry.requestId })
        }
      }
      if (latest && page.previousBefore !== null) {
        // An already included message can be older than this bounded slice.
        for (const [key, record] of local) {
          if (!next.has(key) && inputIsIncluded(record) && record.inputObservation?.state === 'included') {
            next.set(key, { envelope: record.envelopeId ?? '', request: record.inputObservation.request })
          }
        }
      }
      return next.size === previous.size && [...next].every(([key, value]) =>
        previous.get(key)?.envelope === value.envelope && previous.get(key)?.request === value.request) ? previous : next
    })
  }, [])

  return <ObserveInputPage.Provider value={observe}><InputHistory.Provider value={history}>{children}</InputHistory.Provider></ObserveInputPage.Provider>
}

export function inHistory(history: History, record: BrowserCommandRecord) {
  if (inputWasRefused(record)) return false
  const evidence = history.get(canonicalOperationId(record.submission.operation_id))
  return evidence !== undefined && (!record.envelopeId || evidence.envelope === record.envelopeId)
    && (record.inputObservation?.state !== 'included' || record.inputObservation.request === evidence.request)
}
