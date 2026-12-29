import { test, expect, type Page } from '@playwright/test'
import { actorSnapshot, entries, message, openChat } from './chat-fixtures'
import { chooseWorker, control, openFixture } from './support'

const rows = Array.from({ length: 24 }, (_, i) => message(String(i + 1), `Reply ${i + 1}`))
const updated = [...rows, message('25', 'New reply')]
const conversation = (page: Page) => page.getByRole('region', { name: 'Worker conversation', exact: true })
const remaining = (page: Page) => conversation(page).evaluate(el => el.scrollHeight - el.clientHeight - el.scrollTop)

for (const gap of [0, 5]) {
  test(`wheel return to ${gap}px from the bottom follows a held reply`, async ({ page, request }) => {
    await openFixture(page, request, { snapshot: actorSnapshot(), chatEntries: rows })
    await chooseWorker(page)
    await expect(page.locator('[data-sequence="24"]')).toBeInViewport()
    await expect.poll(() => remaining(page)).toBe(0)

    // A layout refresh while already at the bottom writes the same scrollTop.
    // The browser sends no scroll event for that write.
    await page.setViewportSize({ width: 1260, height: 800 })
    await conversation(page).hover()
    await page.mouse.wheel(0, -300)
    await expect.poll(() => remaining(page)).toBe(300)
    await expect(page.getByRole('button', { name: 'Jump to latest ↓' })).toBeVisible()
    await control(request, 'config', { chatEntries: updated })
    const activity = page.getByRole('button', { name: 'New activity ↓' })
    await expect(activity).toBeVisible()
    const reply = page.locator('[data-sequence="25"]')
    await expect(reply).not.toBeAttached()
    await expect.poll(() => remaining(page)).toBe(300)

    // The held reply can change the height as soon as following resumes.
    // Measure where the wheel landed before that render moves the bottom.
    const landing = await conversation(page).evaluateHandle(el => {
      const result = { gap: -1 }
      el.addEventListener('scroll', () => {
        result.gap = el.scrollHeight - el.clientHeight - el.scrollTop
      }, { once: true, capture: true })
      return result
    })
    await page.mouse.wheel(0, 300 - gap)
    await expect.poll(() => landing.evaluate(result => result.gap)).toBe(gap)
    await landing.dispose()
    await expect(activity).not.toBeAttached()
    await expect(reply).toBeInViewport()
    await expect.poll(() => remaining(page)).toBe(0)
  })
}

test('a selection at the bottom suspends following until released', async ({ page, request }) => {
  await openFixture(page, request, { snapshot: actorSnapshot(), chatEntries: rows })
  await chooseWorker(page)
  const passage = page.getByText('Reply 24', { exact: true })
  await expect(passage).toBeInViewport()
  await passage.evaluate(el => window.getSelection()!.selectAllChildren(el))
  const before = await conversation(page).evaluate(el => el.scrollTop)
  await control(request, 'config', { chatEntries: updated })
  await expect(page.locator('[data-sequence="25"]')).toBeAttached()
  // Let the resize observer and the scheduled layout pass both run.
  await page.evaluate(() => new Promise<void>(resolve => requestAnimationFrame(() => requestAnimationFrame(() => resolve()))))
  expect(await page.evaluate(() => window.getSelection()!.toString())).toBe('Reply 24')
  expect(await conversation(page).evaluate(el => el.scrollTop)).toBe(before)
  expect(await remaining(page)).toBeGreaterThan(0)
  await page.evaluate(() => window.getSelection()!.removeAllRanges())
  await expect.poll(() => remaining(page)).toBe(0)
})

test('a keyboard jump to the final form keeps the reader there when the scroll is clamped', async ({ page, request }) => {
  await page.setViewportSize({ width: 1280, height: 1200 })
  await openChat(page, request)
  await expect(page.locator('[data-sequence="5"]')).toBeInViewport()
  await conversation(page).evaluate(el => { el.scrollTop = 0 })
  await expect(page.getByRole('button', { name: 'Jump to latest ↓' })).toBeVisible()
  await page.getByRole('button', { name: 'Jump to form', exact: true }).press('Enter')
  const field = page.getByRole('textbox', { name: 'Project name', exact: true })
  await expect(field).toBeFocused()
  await expect.poll(() => remaining(page)).toBe(0)
  await field.fill('In progress')
  await control(request, 'config', { chatEntries: [...entries, message('6', 'Another reply')] })
  await expect(page.getByRole('button', { name: 'New activity ↓' })).toBeVisible()
  await expect(field).toBeFocused()
  await expect(field).toHaveValue('In progress')
  await expect(page.locator('[data-sequence="6"]')).not.toBeAttached()
})

test('paging and reflow preserve the same row and offset until End resumes following', async ({ page, request }) => {
  const history = Array.from({ length: 60 }, (_, i) => message(String(i + 1),
    `Reply ${i + 1}. ` + 'A paragraph that wraps differently when the reader resizes the conversation. '.repeat(3)))
  await openFixture(page, request, { snapshot: actorSnapshot(), chatEntries: history })
  await chooseWorker(page)
  await expect(page.locator('[data-sequence="60"]')).toBeInViewport()
  await conversation(page).evaluate(el => { el.scrollTop = 0 })
  await expect(page.getByRole('button', { name: 'Jump to latest ↓' })).toBeVisible()
  const anchor = page.locator('[data-sequence="11"]')
  const offset = () => anchor.evaluate(el => el.getBoundingClientRect().top - el.closest('.worker-chat-scroll')!.getBoundingClientRect().top)
  const before = await offset()
  await page.getByRole('button', { name: 'Load older messages' }).click()
  const first = page.locator('[data-sequence="1"]')
  await expect(first).toBeAttached()
  await expect.poll(async () => Math.abs(await offset() - before)).toBeLessThan(1)
  const height = await first.evaluate(el => el.clientHeight)
  await page.setViewportSize({ width: 390, height: 800 })
  await expect.poll(() => first.evaluate(el => el.clientHeight)).toBeGreaterThan(height)
  await expect.poll(async () => Math.abs(await offset() - before)).toBeLessThan(1)
  await conversation(page).press('End')
  await expect.poll(() => remaining(page)).toBe(0)
  await expect(page.getByRole('button', { name: 'Jump to latest ↓' })).not.toBeAttached()
})
