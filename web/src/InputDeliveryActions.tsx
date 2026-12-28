import { useState } from 'react'
import { inputWasRefused } from './command-presentation'
import { actorDraftKey, editEmptyDraft } from './drafts'
import type { BrowserCommandRecord } from './pending-commands'

export function InputDeliveryActions({ record }: { record: BrowserCommandRecord }) {
  const [draftOccupied, setDraftOccupied] = useState(false)
  const { command } = record.submission
  if (command.action !== 'input' || command.target.run !== record.hostRun || !inputWasRefused(record)) return null
  return <>
    <button type="button" onClick={() => setDraftOccupied(!editEmptyDraft(actorDraftKey(command.target), command.text))}>Edit message</button>
    {draftOccupied && <p role="status">The composer already has a draft. Copy this message to reuse its text.</p>}
  </>
}
