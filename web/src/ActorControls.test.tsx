import { fireEvent, render, screen } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'
import { ActorComposer } from './ActorControls'
import type { RouteState, SubmitHostCommand } from './client-contract'
import { clearDrafts } from './drafts'
import type { BrowserCommandRecord } from './pending-commands'
import { actorIdentityKey } from './protocol'
import type { HarnessViewModel } from './view-model'

const target = { run: 'run', actor: '/root', incarnation: 'one' }
const route: RouteState = { screen: 'chat', global: false, messageFilters: {}, selection: { kind: 'actor', identity: target } }
const data: HarnessViewModel = {
  hostRun: target.run, nodes: [], timeline: [], inbox: [],
  actors: [{ id: actorIdentityKey(target), run: target.run, name: target.actor, incarnation: target.incarnation, kind: 'model', lifecycle: 'running', activeRound: 'round-one' }],
}
const prior: BrowserCommandRecord = {
  hostRun: target.run, state: 'input_admitted', authority: 'status',
  submission: { operation_id: '00000000-0000-4000-8000-000000000001', command: { action: 'input', target, text: '  same message λ  ' } },
}

afterEach(clearDrafts)

it('keeps local refusal visible beside an older queued input and restores composer focus after a deliberate send', () => {
  const onHostCommand = vi.fn<SubmitHostCommand>()
    .mockReturnValueOnce({ kind: 'blocked', reason: 'This tab could not save the message.' })
    .mockReturnValueOnce({ kind: 'retained', send: 'unknown', operationId: '00000000-0000-4000-8000-000000000002' })
  render(<ActorComposer data={data} route={route} onHostCommand={onHostCommand} unavailable={false} ready operations={[prior]} />)
  const input = screen.getByRole('textbox', { name: 'Message /root' })
  const send = screen.getByRole('button', { name: 'Send input' })
  fireEvent.change(input, { target: { value: '  same message λ  ' } })
  fireEvent.keyDown(input, { key: 'Enter', ctrlKey: true, repeat: true })
  expect(onHostCommand).not.toHaveBeenCalled()
  fireEvent.click(send)
  expect(input).toHaveValue('  same message λ  ')
  expect(screen.getByText('This tab could not save the message.')).toBeVisible()
  send.focus()
  fireEvent.click(send)
  expect(input).toHaveFocus()
  expect(input).toHaveValue('')
  expect(screen.getByText('Delivery unknown. Check the message details.')).toBeVisible()
  expect(onHostCommand).toHaveBeenLastCalledWith({ action: 'input', target, text: '  same message λ  ' })
  fireEvent.click(screen.getByRole('button', { name: 'Interrupt' }))
  expect(onHostCommand).toHaveBeenLastCalledWith({ action: 'interrupt', target, expected_round: 'round-one' })
})
