import { expect, test } from '@playwright/test'
import { snapshot, target } from './fixtures.mjs'
import { noOverflow, openFixture } from './support'

test('worker links reflow, collapse and navigate by exact incarnation', async ({ page, request }) => {
  const data = snapshot(12, 1)
  const old = { ...target, incarnation: '7c7f4e44-9e69-44a1-918a-6de79a11ace5' }
  const long = '/root/' + 'a-worker-with-a-lengthy-path-'.repeat(5)
  data.actors[2]!.identity = { ...data.actors[2]!.identity, actor: long }
  data.actors.push({
    identity: old, parent: data.actors[0]!.identity, kind: 'model', lifecycle: 'retired',
    modelConversation: null as any, activeRound: null as any,
  })
  await openFixture(page, request, { snapshot: data })
  const source = page.url()
  const tree = page.getByRole('region', { name: 'Worker hierarchy' })
  const worker = tree.getByRole('link', { name: `Open chat with ${target.actor}, waiting`, exact: true })
  await expect(worker).toBeVisible()
  await expect(tree.getByRole('link')).toHaveCount(12)

  for (const width of [1280, 390]) {
    await page.setViewportSize({ width, height: 844 })
    const boxes = await tree.getByRole('link').evaluateAll(links => links.map(link => {
      const { top, bottom, left, right, height } = link.getBoundingClientRect()
      return { top, bottom, left, right, height }
    }))
    for (const [index, box] of boxes.entries()) {
      expect(box.height).toBeGreaterThanOrEqual(44)
      expect(box.left).toBeGreaterThanOrEqual(0)
      expect(box.right).toBeLessThanOrEqual(width)
      if (index > 0) expect(box.top).toBeGreaterThanOrEqual(boxes[index - 1]!.bottom)
    }
    await noOverflow(page)
  }
  await expect(tree.getByText(long, { exact: true })).toBeVisible()
  const collapse = tree.getByRole('button', { name: 'Collapse children of /root', exact: true })
  await collapse.focus()
  await page.keyboard.press('Enter')
  await expect(tree.getByRole('link')).toHaveCount(1)
  const expand = tree.getByRole('button', { name: 'Expand children of /root', exact: true })
  await expect(expand).toBeFocused()
  await page.keyboard.press('Enter')
  await expect(worker).toBeVisible()

  await tree.getByRole('checkbox', { name: 'Include retired and lost workers' }).check()
  const retired = tree.getByRole('link', { name: `Open chat with ${old.actor}, retired, incarnation ${old.incarnation}`, exact: true })
  await expect(retired).toBeVisible()
  const exact = tree.getByRole('link', { name: `Open chat with ${target.actor}, waiting, incarnation ${target.incarnation}`, exact: true })
  await expect(exact).toBeVisible()
  const [tab] = await Promise.all([page.context().waitForEvent('page'), exact.click({ modifiers: ['Control'] })])
  await tab.waitForURL(url => url.searchParams.get('incarnation') === target.incarnation)
  expect(page.url()).toBe(source)
  await tab.close()

  await retired.click()
  await expect(page).toHaveURL(url => url.pathname === '/chat/root/worker' && url.searchParams.get('incarnation') === old.incarnation)
  await page.goBack()
  await expect(tree).toBeVisible()
})
