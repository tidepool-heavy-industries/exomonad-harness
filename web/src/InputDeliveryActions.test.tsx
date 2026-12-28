import { fireEvent, render, screen } from '@testing-library/react'
import { afterEach, expect, it } from 'vitest'
import { actorDraftKey, clearDrafts, readDraft, writeDraft } from './drafts'
import { InputDeliveryActions } from './InputDeliveryActions'
import type { BrowserCommandRecord } from './pending-commands'

afterEach(clearDrafts)

it('offers edit only on a confirmed refusal and preserves any newer exact draft', () => {
  const target = { run: 'run', actor: '/root', incarnation: 'one' }
  const text = '  original λ\ntext  '
  const commandId = '00000000-0000-4000-8000-000000000001'
  const refused: BrowserCommandRecord = {
    hostRun: target.run, state: 'refused', authority: 'receipt',
    receipt: { commandId, target, outcome: 'refused', reason: 'Refused by host' },
    submission: { operation_id: commandId, command: { action: 'input', target, text } },
  }
  const unknown: BrowserCommandRecord = {
    ...refused, authority: 'local', state: 'queued', send: 'unknown', receipt: undefined,
    submission: { ...refused.submission, operation_id: '00000000-0000-4000-8000-000000000002' },
  }
  const key = actorDraftKey(target)
  const other = actorDraftKey({ ...target, incarnation: 'replacement' })
  writeDraft(key, 'newer draft')
  writeDraft(other, 'other actor draft')
  render(<><InputDeliveryActions record={refused} /><InputDeliveryActions record={unknown} /></>)
  const edit = screen.getByRole('button', { name: 'Edit message' })
  fireEvent.click(edit)
  expect(readDraft(key).text).toBe('newer draft')
  expect(screen.getByRole('status')).toHaveTextContent('The composer already has a draft.')
  writeDraft(key, '')
  fireEvent.click(edit)
  expect(readDraft(key).text).toBe(text)
  expect(readDraft(key).focusRequested).toBeDefined()
  expect(readDraft(other).text).toBe('other actor draft')
  expect(screen.queryByRole('status')).toBeNull()
})
