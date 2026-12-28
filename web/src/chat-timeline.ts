import { actorOutputKey, type ActorOutputOrigin } from './actor-output'
import { type LiveOutput, type OutputOrigin, originKey, outputKey } from './live-output'
import type { ChatOperation } from './generated/chat'
import { compareDecimal } from './decimal'
import type { UnifiedEntry } from './conversation-client'
export type { ChatTool } from './generated/chat'

export type ToolOperation = ChatOperation
export type MessageEntry = Extract<UnifiedEntry, { kind: 'message' }>
export type ToolResultRow = { kind: 'result'; key: string; entry: MessageEntry; invocationKey?: string; invocation?: MessageEntry }
export type TimelineRow =
  | { kind: 'entry'; key: string; entry: UnifiedEntry }
  | { kind: 'live'; key: string; live: readonly LiveOutput[] }
  | { kind: 'activity'; key: string; entry: MessageEntry; results: readonly ToolResultRow[] }
  | ToolResultRow

function sameItems<T>(previous: readonly T[], next: readonly T[]) {
  return previous.length === next.length && previous.every((item, index) => item === next[index])
}

/** Reuse unchanged row inputs when only a live preview or one publication changes. */
export function reuseTimelineRow(previous: TimelineRow | undefined, next: TimelineRow): TimelineRow {
  if (!previous || previous.kind !== next.kind) return next
  if (previous.kind === 'live' && next.kind === 'live') return sameItems(previous.live, next.live) ? previous : next
  if (previous.kind === 'live' || next.kind === 'live' || previous.entry !== next.entry) return next
  if (previous.kind === 'activity' && next.kind === 'activity') {
    return previous.results.length === next.results.length
      && previous.results.every((result, index) => sameToolResult(result, next.results[index]!)) ? previous : next
  }
  if (previous.kind === 'result' && next.kind === 'result') return sameToolResult(previous, next) ? previous : next
  return previous
}

function sameToolResult(previous: ToolResultRow, next: ToolResultRow) {
  return previous.key === next.key && previous.entry === next.entry
    && previous.invocation === next.invocation && previous.invocationKey === next.invocationKey
}

const object = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null && !Array.isArray(value)
export function operationKey(operation: ToolOperation): string { return JSON.stringify([originKey(operation.origin), operation.request, operation.call]) }
export function toolKind(entry: MessageEntry): 'invocation' | 'result' | undefined {
  if (!object(entry.item)) return undefined
  return ['function_call', 'custom_tool_call'].includes(String(entry.item.type)) ? 'invocation'
    : ['function_call_output', 'custom_tool_call_output'].includes(String(entry.item.type)) ? 'result' : undefined
}
function providerItemId(entry: MessageEntry): string | undefined { return entry.providerItemId ?? undefined }
function modelItemKey(origin: string, request: string, item: string): string {
  return JSON.stringify(['model-item', origin, request, item])
}
function storedMessageKey(origin: ActorOutputOrigin, entry: MessageEntry): string | undefined {
  const id = providerItemId(entry)
  // Numeric actor IDs belong to displays; model live origins carry the actor path.
  // The caller supplies live origins, so the exact model key is selected below.
  return id ? JSON.stringify([actorOutputKey(origin), entry.requestId, id]) : undefined
}
export function mergeEntries(current: readonly UnifiedEntry[], incoming: readonly UnifiedEntry[]): UnifiedEntry[] {
  const bySequence = new Map(current.map(entry => [entry.sequence, entry]))
  for (const entry of incoming) {
    const retained = bySequence.get(entry.sequence)
    // A form's HTTP response may be newer than an in-flight history snapshot.
    if (retained?.kind === 'form' && entry.kind === 'form') {
      const order = compareDecimal(retained.form.revisionSequence, entry.form.revisionSequence)
      if (order > 0 || order === 0 && retained.form.state !== 'open' && entry.form.state === 'open') continue
    }
    bySequence.set(entry.sequence, entry)
  }
  return [...bySequence.values()].sort((a, b) => compareDecimal(a.sequence, b.sequence))
}
// Presentation budget: eight 50-entry pages and at most eight 256-KiB responses.
// History remains in Store; eviction never implies deletion or completion.
const retainedSizes = new WeakMap<UnifiedEntry, number>()
export function boundEntries(entries: readonly UnifiedEntry[], keep: 'oldest' | 'latest'): { entries: readonly UnifiedEntry[]; trimmed: boolean } {
  const selected: UnifiedEntry[] = []
  let bytes = 0
  const source = keep === 'latest' ? [...entries].reverse() : entries
  for (const entry of source) {
    let size = retainedSizes.get(entry)
    if (size === undefined) { size = new TextEncoder().encode(JSON.stringify(entry)).length; retainedSizes.set(entry, size) }
    if (selected.length === 400 || bytes + size > 2 * 1024 * 1024) break
    bytes += size; selected.push(entry)
  }
  if (keep === 'latest') selected.reverse()
  return { entries: selected, trimmed: selected.length !== entries.length }
}

type RequestLinks = ReadonlyMap<string, { parentId?: string | null }>

/** Follow request links past every retained occurrence on the oldest row's lineage. */
function ancestorsOutsidePage(entries: readonly UnifiedEntry[], requests?: RequestLinks): ReadonlySet<string> {
  const older = new Set<string>()
  if (!requests) return older
  const retained = new Set(entries.flatMap(entry => entry.kind === 'message' || entry.kind === 'oversized' ? [entry.requestId] : []))
  const seen = new Set<string>()
  for (let request: string | null | undefined = retained.values().next().value; request; request = requests.get(request)?.parentId) {
    if (seen.has(request)) return new Set()
    seen.add(request)
    if (retained.has(request)) older.clear()
    else older.add(request)
  }
  return older
}

/** Presentation joins only issuer evidence and exact provider item identity. */
export function projectTimeline(origin: ActorOutputOrigin, entries: readonly UnifiedEntry[], live: readonly LiveOutput[], modelOrigin?: OutputOrigin, pagedRequests?: RequestLinks) {
  const originId = actorOutputKey(origin)
  const modelId = modelOrigin && originKey(modelOrigin)
  const groups = new Map<string, LiveOutput[]>()
  for (const output of live) {
    if (!modelId || originKey(output.origin) !== modelId) continue
    const key = modelItemKey(modelId, output.requestId, output.itemId)
    const group = groups.get(key)
    if (group) group.push(output)
    else groups.set(key, [output])
  }
  const providerCounts = new Map<string, number>()
  for (const entry of entries) if (entry.kind === 'message') {
    const key = storedMessageKey(origin, entry)
    if (key) providerCounts.set(key, (providerCounts.get(key) ?? 0) + 1)
  }
  function rowKey(entry: UnifiedEntry) {
    if (modelId && entry.kind === 'message') {
      const id = providerItemId(entry)
      const identity = storedMessageKey(origin, entry)
      if (id && identity && providerCounts.get(identity) === 1) return modelItemKey(modelId, entry.requestId, id)
    }
    return JSON.stringify(['publication', originId, entry.sequence])
  }
  const invocations = new Map<string, MessageEntry | undefined>()
  for (const entry of entries) if (entry.kind === 'message' && entry.tool && toolKind(entry) === 'invocation') {
    const key = operationKey(entry.tool.operation)
    invocations.set(key, invocations.has(key) ? undefined : entry)
  }
  const results = new Map<MessageEntry, ToolResultRow[]>()
  const resultRows = new Map<MessageEntry, ToolResultRow>()
  for (const entry of entries) if (entry.kind === 'message' && toolKind(entry) === 'result') {
    const evidence = entry.tool?.invocation
    const candidate = entry.tool && invocations.get(operationKey(entry.tool.operation))
    const invocation = candidate && evidence && candidate.requestId === evidence.request
      && candidate.position === evidence.position && candidate.hash === evidence.hash ? candidate : undefined
    const row: ToolResultRow = { kind: 'result', key: rowKey(entry), entry, invocationKey: invocation && rowKey(invocation), invocation }
    resultRows.set(entry, row)
    if (invocation) {
      const attached = results.get(invocation)
      if (attached) attached.push(row)
      else results.set(invocation, [row])
    }
  }
  const consumed = new Set<string>()
  const rows: TimelineRow[] = entries.map(entry => {
    const key = rowKey(entry)
    if (entry.kind !== 'message') return { kind: 'entry', key, entry }
    if (groups.has(key)) consumed.add(key)
    if (toolKind(entry) === 'invocation') return { kind: 'activity', key, entry, results: results.get(entry) ?? [] }
    const result = resultRows.get(entry)
    if (result) return result
    return { kind: 'entry', key, entry }
  })
  const olderRequests = ancestorsOutsidePage(entries, pagedRequests)
  const olderPreviews: TimelineRow[] = []
  for (const [key, output] of groups) {
    if (consumed.has(key)) continue
    const row: TimelineRow = { kind: 'live', key, live: output.sort((a, b) => compareDecimal(a.version, b.version) || outputKey(a).localeCompare(outputKey(b))) }
    // Completed previews outside the page still represent older work. Unplaced
    // and in-flight previews remain visible at the tail until history can join them.
    const older = olderRequests.has(output[0]!.requestId) && output.every(item => item.committedHash && !item.streaming)
    if (older) olderPreviews.push(row)
    else rows.push(row)
  }
  return { rows: [...olderPreviews, ...rows], previewKeys: new Set(groups.keys()) }
}
