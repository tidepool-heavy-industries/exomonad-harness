import type { MessageEntry, TimelineRow } from './chat-timeline'
import type { UnifiedEntry } from './conversation-client'
import { isNotebookActivity } from './tool-sequences'

export type DisplayRow = { kind: 'entry'; key: string; entry: Extract<UnifiedEntry, { kind: 'output' }> }

function record(value: unknown): Record<string, unknown> | undefined {
  return value !== null && typeof value === 'object' && !Array.isArray(value)
    ? value as Record<string, unknown>
    : undefined
}

// The native receipt uses JSON integers; Store references use decimal strings.
function decimal(value: unknown): string | undefined {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? String(value) : undefined
}

function identityMatches(value: unknown, nativeActor: string, incarnation: string, displaySlot: string) {
  return Array.isArray(value) && value.length === 3
    && decimal(value[0]) === nativeActor && decimal(value[1]) === incarnation && decimal(value[2]) === displaySlot
}

function notebookReceipt(entry: MessageEntry) {
  const operation = entry.tool?.operation
  const item = record(entry.item)
  const model = record(entry.modelItem)
  if (operation?.origin.kind !== 'embedded' || !item || !model
    || (item.type !== 'custom_tool_call_output' && item.type !== 'function_call_output')
    || item.type !== model.type || item.call_id !== operation.call || model.call_id !== operation.call
    || typeof item.output !== 'string' || typeof model.output !== 'string' || !model.output) return
  let parsed: unknown
  try { parsed = JSON.parse(item.output) } catch { return }
  const native = record(record(parsed)?.nativeResult)
  const issuer = record(native?.operation)
  const origin = record(issuer?.origin)
  const body = record(native?.body)
  if (native?.kind !== 'workbench' || native.version !== 1 || native.presentation !== 'notebook_v1'
    || issuer?.call_id !== operation.call || issuer.request_id !== operation.request
    || origin?.kind !== 'embedded' || origin.run !== operation.origin.run
    || origin.actor !== operation.origin.actor || origin.incarnation !== operation.origin.incarnation
    || body?.status !== 'committed' || record(body.publication)?.status !== 'published'
    || !Array.isArray(body.items)) return
  const bindings = record(body.publication)?.bindings
  if (!Array.isArray(bindings)) return
  return { items: body.items as unknown[], text: model.output, hasBindings: !!bindings.length, origin: operation.origin }
}

type NotebookReceipt = NonNullable<ReturnType<typeof notebookReceipt>>

function duplicateDisplay(receipt: NotebookReceipt, value: unknown, outputs: ReadonlyMap<string, DisplayRow>) {
  const effect = record(value)
  const display = record(effect?.display)
  const publication = record(effect?.displayPublication)
  const reference = record(publication?.output)
  const displayReference = record(display?.output)
  const sequence = decimal(reference?.sequence)
  if (effect?.disposition !== 'committed' || publication?.status !== 'published'
    || sequence === undefined || reference?.run !== receipt.origin.run || displayReference?.run !== reference.run
    || decimal(displayReference?.sequence) !== sequence) return
  const row = outputs.get(sequence)
  if (!row) return
  const { reference: stored, emission } = row.entry.output
  const { conversation, execution, id, page, origin } = emission
  const issued = record(publication.publication)
  const coordinates = record(effect.id)
  if (stored.origin.run !== receipt.origin.run || origin.run !== stored.origin.run
    || origin.nativeActor !== stored.origin.nativeActor || origin.incarnation !== stored.origin.incarnation
    || conversation?.kind !== 'embedded' || conversation.run !== receipt.origin.run
    || conversation.actor !== receipt.origin.actor || conversation.incarnation !== receipt.origin.incarnation
    || execution.kind !== 'notebook' || execution.execution !== coordinates?.execution
    || execution.inputUnitIndex !== decimal(coordinates.inputUnitIndex) || execution.effectOrdinal !== decimal(coordinates.effectOrdinal)
    || !identityMatches(issued?.display, origin.nativeActor, origin.incarnation, id.displaySlot)
    || !identityMatches(display?.identity, origin.nativeActor, origin.incarnation, id.displaySlot)
    || id.pageOrdinal !== decimal(issued?.pageOrdinal)) return

  if (!page.view && !page.unavailable && !page.expansions.length && page.text === display?.text && page.text) return row
}

// Notebook v1 places one binding line before the ordered item outputs and
// warnings. Check the complete content without searching for a value inside
// prose, a warning, or another item's output. The certified result stays intact.
function presentedDisplays(receipt: NotebookReceipt) {
  const blocks: string[] = []
  const effects: unknown[] = []
  for (const [index, value] of receipt.items.entries()) {
    const item = record(value)
    const annotation = record(record(item?.afterTool)?.annotation)
    const presentation = record(item?.presentation)
    const warnings = item?.warnings ?? []
    const operations = item?.operations ?? []
    if (item?.status !== 'committed' || item.index !== index || annotation?.kind === 'pruned'
      || presentation?.status !== 'notebook' || typeof presentation.output !== 'string'
      || !Array.isArray(warnings) || !warnings.every(warning => typeof warning === 'string')
      || !Array.isArray(operations)) return []
    if (presentation.output) blocks.push(presentation.output)
    blocks.push(...warnings)
    const displays = operations.filter(effect => record(effect)?.display !== undefined)
    if (displays.length && displays.every(effect => {
      const text = record(record(effect)?.display)?.text
      return record(record(effect)?.id)?.inputUnitIndex === index && typeof text === 'string' && text.length > 0
    }) && displays.map(effect => record(record(effect)?.display)?.text).join('\n') === presentation.output) {
      effects.push(...displays)
    }
  }
  const start = receipt.hasBindings ? receipt.text.indexOf('\n') + 1 : 0
  if (receipt.hasBindings && start === 0) return []
  return receipt.text.slice(start) === blocks.join('\n') ? effects : []
}

/** Keep exact, fully duplicated notebook publications under their cell's evidence. */
export function notebookPublications(rows: readonly TimelineRow[]) {
  const outputs = new Map<string, DisplayRow>()
  for (const row of rows) {
    if (row.kind === 'entry' && row.entry.kind === 'output') {
      outputs.set(row.entry.output.reference.sequence, { ...row, entry: row.entry })
    }
  }
  const cellByPublication = new Map<string, string>()
  const byCell = new Map<string, DisplayRow[]>()
  if (!outputs.size) return { cellByPublication, byCell }
  // Competing claims cannot establish a unique owner for a publication.
  const claims = new Map<string, { owner: string; row: DisplayRow } | undefined>()
  for (const cell of rows) {
    if (cell.kind !== 'activity' || !isNotebookActivity(cell)) continue
    for (const result of cell.results) {
      const receipt = notebookReceipt(result.entry)
      if (!receipt) continue
      for (const effect of presentedDisplays(receipt)) {
        const row = duplicateDisplay(receipt, effect, outputs)
        if (row) claims.set(row.key, claims.has(row.key) ? undefined : { owner: cell.key, row })
      }
    }
  }
  for (const claim of claims.values()) {
    if (!claim) continue
    const { owner, row } = claim
    cellByPublication.set(row.key, owner)
    const publications = byCell.get(owner)
    if (publications) publications.push(row)
    else byCell.set(owner, [row])
  }
  return { cellByPublication, byCell }
}
