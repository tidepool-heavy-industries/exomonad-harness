import type { TimelineRow } from './chat-timeline'
import { isHaskellToolName } from './HistoryItem'

export type ConversationGroup =
  | { kind: 'row'; key: string; row: TimelineRow }
  | { kind: 'tools'; key: string; rows: readonly TimelineRow[] }

export function isToolRow(row: TimelineRow): boolean {
  return row.kind === 'activity' || row.kind === 'result'
    || row.kind === 'live' && row.live.every(item => item.channel === 'tool_input' || item.channel === 'tool_arguments')
}

export function isNotebookActivity(row: TimelineRow): boolean {
  if (row.kind === 'activity') {
    const item = row.entry.item
    return !!item && typeof item === 'object' && 'name' in item && isHaskellToolName(item.name)
  }
  return row.kind === 'live' && isToolRow(row) && row.live.some(item => isHaskellToolName(item.toolName))
    && row.live.every(item => !item.toolName || isHaskellToolName(item.toolName))
}

/** Disclosures change presentation only; original row and operation identities stay intact. */
export function groupToolSequences(rows: readonly TimelineRow[]): ConversationGroup[] {
  const groups: ConversationGroup[] = []
  const inlineCells = new Set<string>()
  for (const [index, row] of rows.entries()) {
    // A non-notebook call can absorb its result marker only if every
    // attached publication immediately follows it, in result order.
    if (isNotebookActivity(row) || row.kind === 'activity' && row.results.length
      && row.results.every((result, offset) => rows[index + offset + 1]?.key === result.key)) inlineCells.add(row.key)
  }
  let tools: TimelineRow[] | undefined
  for (const row of rows) {
    // Inline results retain their own timeline keys beneath the call.
    if (row.kind === 'result' && row.invocationKey && inlineCells.has(row.invocationKey)) continue
    if (isToolRow(row) && !inlineCells.has(row.key)) {
      if (!tools) {
        tools = []
        groups.push({ kind: 'tools', key: JSON.stringify(['tools', row.key]), rows: tools })
      }
      tools.push(row)
    } else {
      tools = undefined
      groups.push({ kind: 'row', key: row.key, row })
    }
  }
  return groups
}
