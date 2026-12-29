import { useEffect, useRef, useState, type RefObject } from 'react'
import { hasChatSelection } from './chat-selection'

interface ReadingPosition { key: string; offset: number }
const readingPositions = new Map<string, ReadingPosition>()
const RETAINED_WORKERS = 8
const ROW = '[data-timeline-key], [data-conversation-row]'
const LATEST_THRESHOLD = 48
let retentionEpoch = 0

export function clearConversationViewportRetention() {
  readingPositions.clear()
  retentionEpoch++
}

function rowKey(row: HTMLElement) { return row.dataset.timelineKey ?? row.dataset.conversationRow! }
function findRow(content: HTMLElement | null, key: string) {
  return Array.from(content?.querySelectorAll<HTMLElement>(ROW) ?? []).find(row => rowKey(row) === key)
}

function visibleRow(content: HTMLElement, boundary: number) {
  const intersects = (row: HTMLElement) => {
    const rectangle = row.getBoundingClientRect()
    return rectangle.height > 0 && rectangle.bottom > boundary
  }
  const row = Array.from(content.querySelectorAll<HTMLElement>(ROW)).find(intersects)
  // Prefer a nested tool or notebook output when it crosses the reading edge.
  // A result below the current cell's source cannot anchor that source.
  const nested = row && Array.from(row.querySelectorAll<HTMLElement>(ROW)).find(child => {
    const rectangle = child.getBoundingClientRect()
    return rectangle.top <= boundary && rectangle.bottom > boundary
  })
  return nested ?? row
}

function isPage(element: HTMLElement) { return element === document.scrollingElement }
function viewportTop(element: HTMLElement) { return isPage(element) ? 0 : element.getBoundingClientRect().top }
/** Owns following and reading position for one exact worker's mounted transcript. */
export function useConversationViewport(key: string, viewportRef?: RefObject<HTMLElement>, contentRef?: RefObject<HTMLElement>, attentionRef?: RefObject<HTMLElement>) {
  const section = useRef<HTMLElement>(null)
  const initial = useRef(readingPositions.get(key))
  const epoch = useRef(retentionEpoch)
  const pinned = useRef(!initial.current)
  const readingPosition = useRef(initial.current)
  const [reading, setReading] = useState(!pinned.current)
  const [restoringKey, setRestoringKey] = useState(initial.current?.key)
  const [newActivity, setNewActivity] = useState(false)
  const [positionUnavailable, setPositionUnavailable] = useState(false)
  const hasLoaded = useRef(false)
  const expectedScroll = useRef<{ element: HTMLElement; top: number }>()
  const explicitJump = useRef(false)
  const outgoing = useRef<{ tail: string | undefined }>()
  const schedule = useRef<() => void>()

  function content() { return contentRef?.current ?? section.current }
  function surface() {
    const element = viewportRef?.current ?? section.current
    const overflow = element && getComputedStyle(element).overflowY
    return overflow === 'visible' || overflow === 'clip' ? document.scrollingElement as HTMLElement | null : element
  }
  function retain(position: ReadingPosition | undefined) {
    readingPosition.current = position
    if (epoch.current !== retentionEpoch) return
    readingPositions.delete(key)
    if (position) readingPositions.set(key, position)
    if (readingPositions.size > RETAINED_WORKERS) readingPositions.delete(readingPositions.keys().next().value!)
  }
  function preserveAnchor() {
    const element = surface(), transcript = content()
    if (!element || !transcript || initial.current) return
    const boundary = viewportTop(element)
    const row = visibleRow(transcript, boundary)
    if (row) retain({ key: rowKey(row), offset: row.getBoundingClientRect().top - boundary })
  }
  function scroll(element: HTMLElement, move: () => void) {
    const before = element.scrollTop
    move()
    const top = element.scrollTop
    // No event is queued for a no-op, including a write clamped at the end.
    expectedScroll.current = top === before ? undefined : { element, top }
  }
  function revealRow(target: string | HTMLElement, focus?: HTMLElement) {
    const row = typeof target === 'string' ? findRow(content(), target) : target
    const element = surface()
    if (!row || !element) return false
    explicitJump.current = false
    pinned.current = false
    initial.current = undefined
    setRestoringKey(undefined)
    setPositionUnavailable(false)
    setReading(true)
    scroll(element, () => row.scrollIntoView?.({ block: 'start' }))
    const destination = focus ?? row
    destination.focus({ preventScroll: true })
    preserveAnchor()
    return true
  }
  function jumpToLatest() {
    explicitJump.current = true
    pinned.current = true
    initial.current = undefined
    retain(undefined)
    setReading(false)
    setNewActivity(false)
    setRestoringKey(undefined)
    setPositionUnavailable(false)
    schedule.current?.()
  }

  useEffect(() => {
    const scrollport = viewportRef?.current ?? section.current
    const transcript = content()
    if (!scrollport || !transcript) return
    let frame: number | undefined
    function refresh() {
      frame = undefined
      const element = surface()
      if (!element) return
      const attentionHeight = attentionRef?.current?.getBoundingClientRect().height ?? 0
      const margin = `${attentionHeight}px`
      if (section.current?.style.getPropertyValue('--chat-attention-height') !== margin) {
        section.current?.style.setProperty('--chat-attention-height', margin)
      }
      const tail = Array.from(transcript!.querySelectorAll<HTMLElement>('[data-conversation-row]')).at(-1)?.dataset.conversationRow
      const selected = hasChatSelection(transcript!)
      if (tail && outgoing.current && outgoing.current.tail !== tail && (!pinned.current || selected)) setNewActivity(true)
      outgoing.current = { tail }
      if (selected && !explicitJump.current) return

      const position = readingPosition.current
      if (!pinned.current && position) {
        const row = findRow(transcript!, position.key)
        if (!row) {
          if (hasLoaded.current) {
            // The saved row may be outside this page. Let the next scroll
            // establish a new anchor even if the reader never loads older rows.
            initial.current = undefined
            setRestoringKey(undefined)
            setPositionUnavailable(true)
          }
          return
        }
        const shift = row.getBoundingClientRect().top - viewportTop(element) - position.offset
        if (Math.abs(shift) > 0.5) scroll(element, () => { element.scrollTop += shift })
        if (initial.current) {
          initial.current = undefined
          setRestoringKey(undefined)
        }
        setPositionUnavailable(false)
      } else if (pinned.current) {
        scroll(element, () => { element.scrollTop = element.scrollHeight })
        explicitJump.current = false
        setNewActivity(false)
      }
    }
    function queue() {
      if (frame === undefined) frame = window.requestAnimationFrame(refresh)
    }
    const observeScroll = (event: Event) => {
      const element = surface()
      if (!element || (isPage(element) ? event.currentTarget !== window : event.currentTarget !== element)) return
      // A different destination supersedes the write. Never suppress a later
      // manual return to the same coordinate.
      const expected = expectedScroll.current
      expectedScroll.current = undefined
      if (expected?.element === element && expected.top === element.scrollTop) return
      // The browser can scroll while focusing the jump action or switching
      // workers. Let the caller's explicit target settle first.
      if (explicitJump.current || initial.current) return
      const distance = element.scrollHeight - element.scrollTop - element.clientHeight
      pinned.current = distance <= LATEST_THRESHOLD
      setReading(!pinned.current)
      setPositionUnavailable(false)
      if (pinned.current) {
        initial.current = undefined
        setRestoringKey(undefined)
        setNewActivity(false)
        retain(undefined)
      } else preserveAnchor()
    }

    schedule.current = queue
    queue()
    const observer = typeof ResizeObserver === 'undefined' ? undefined : new ResizeObserver(queue)
    observer?.observe(scrollport)
    if (transcript !== scrollport) observer?.observe(transcript)
    scrollport.addEventListener('scroll', observeScroll, { passive: true })
    window.addEventListener('scroll', observeScroll, { passive: true })
    window.addEventListener('resize', queue)
    document.addEventListener('selectionchange', queue)
    return () => {
      if (frame !== undefined) window.cancelAnimationFrame(frame)
      expectedScroll.current = undefined
      schedule.current = undefined
      observer?.disconnect()
      scrollport.removeEventListener('scroll', observeScroll)
      window.removeEventListener('scroll', observeScroll)
      window.removeEventListener('resize', queue)
      document.removeEventListener('selectionchange', queue)
    }
  }, [key, viewportRef, contentRef, attentionRef])

  return { section, pinned, reading, newActivity, restoringKey, positionUnavailable, preserveAnchor, revealRow, jumpToLatest,
    refreshLayout(loaded: boolean) { hasLoaded.current = loaded; schedule.current?.() },
    notifyActivity: () => setNewActivity(true), clearActivity: () => setNewActivity(false) }
}
export type ConversationViewport = ReturnType<typeof useConversationViewport>
