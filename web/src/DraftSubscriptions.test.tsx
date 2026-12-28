import { act, renderHook } from '@testing-library/react'
import { afterEach, expect, it, vi } from 'vitest'
import { actorDraftKey, clearDrafts, demoDraftKey, useDraft } from './drafts'

afterEach(() => { clearDrafts(); vi.useRealTimers() })

it('publishes draft changes only to the edited key and keeps an unchanged save quiet', () => {
  vi.useFakeTimers()
  const actor = actorDraftKey({ run: 'run', actor: '/root', incarnation: 'one' })
  const unrelatedRender = vi.fn()
  const demo = renderHook(() => { unrelatedRender(); return useDraft(demoDraftKey) })
  const composer = renderHook(() => useDraft(actor))
  unrelatedRender.mockClear()
  act(() => composer.result.current.setText('  λ\nmessage '))
  expect(composer.result.current.text).toBe('  λ\nmessage ')
  expect(demo.result.current.text).toBe('')
  expect(unrelatedRender).not.toHaveBeenCalled()
  const snapshot = composer.result.current
  act(() => { vi.advanceTimersByTime(200) })
  expect(composer.result.current).toBe(snapshot)
  expect(unrelatedRender).not.toHaveBeenCalled()
})
