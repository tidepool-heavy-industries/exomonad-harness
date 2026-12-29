import { test, expect, type Page } from '@playwright/test'
import { actorSnapshot, message } from './chat-fixtures'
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

    await page.mouse.wheel(0, 300 - gap)
    await expect.poll(() => remaining(page)).toBe(gap)
    await expect(activity).not.toBeAttached()
    await expect(reply).toBeInViewport()
    await expect.poll(() => remaining(page)).toBe(0)
  })
}
