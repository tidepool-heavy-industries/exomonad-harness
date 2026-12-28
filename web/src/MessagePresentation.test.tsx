import { afterEach, describe, expect, it, vi } from 'vitest'
import { act, fireEvent, render, screen, waitFor, within } from '@testing-library/react'
import { MessageContent, MessagePresentation } from './MessagePresentation'
import { PresentationMemory } from './presentation-state'

const clipboardDescriptor = Object.getOwnPropertyDescriptor(navigator, 'clipboard')
afterEach(() => {
  vi.useRealTimers()
  vi.restoreAllMocks()
  if (clipboardDescriptor) Object.defineProperty(navigator, 'clipboard', clipboardDescriptor)
  else Reflect.deleteProperty(navigator, 'clipboard')
})

function clipboard(writeText = vi.fn().mockResolvedValue(undefined)) {
  Object.defineProperty(navigator, 'clipboard', { configurable: true, value: { writeText } })
  return writeText
}

function overflowingViewport() {
  // JSDOM has no layout. Model a content body taller than the 24rem viewport.
  vi.spyOn(HTMLElement.prototype, 'clientHeight', 'get').mockReturnValue(312)
  vi.spyOn(HTMLElement.prototype, 'scrollHeight', 'get').mockReturnValue(600)
}

describe('message presentation', () => {
  it('keeps long prose open while allowing a long embedded code block to expand', () => {
    overflowingViewport()
    render(<MessageContent text={'First paragraph.\n\n```haskell\n' + 'observe value\n'.repeat(90) + '```\n\nLast paragraph.'} label="Answer" format="markdown" />)
    expect(screen.queryByRole('button', { name: 'Expand Answer' })).toBeNull()
    expect(screen.getByText('Last paragraph.')).toBeVisible()
    fireEvent.click(screen.getByRole('button', { name: 'Expand code' }))
    expect(screen.getByRole('button', { name: 'Collapse code' })).toHaveAttribute('aria-expanded', 'true')
  })

  it('renders Markdown paragraphs, lists, emphasis and code with safe links and no raw HTML', () => {
    const text = '# Result\n\nFirst **strong** paragraph with `inline`.\n\nSecond paragraph.\n\n- one\n- two\n\n[safe](https://example.com) [unsafe](javascript:alert%281%29)\n\n<script>alert(1)</script>\n\n<iframe src="https://example.com"></iframe>'
    const { container } = render(<MessageContent text={text} label="Answer" format="markdown" />)
    expect(screen.getByRole('heading', { name: 'Result' })).toBeInTheDocument()
    expect(container.querySelector('strong')?.textContent).toBe('strong')
    expect(container.querySelector('code')?.textContent).toBe('inline')
    expect(container.querySelectorAll('li')).toHaveLength(2)
    expect(screen.getByRole('link', { name: 'safe' })).toHaveAttribute('href', 'https://example.com')
    expect(screen.getByText('unsafe').getAttribute('href')).toBe('')
    expect(container.querySelector('script, iframe')).toBeNull()
  })

  it('normalizes heading levels within each message and keeps source-level emphasis', () => {
    render(<><h2>Conversation</h2>
      <MessagePresentation kind="assistant" title="First reply">
        <MessageContent text={'## Summary\n\n#### Detail\n\n### Another detail\n\n# Follow-up\n\n## Option\n\n### Example'} label="Answer" format="markdown" />
      </MessagePresentation>
      <MessagePresentation kind="assistant" title="Second reply">
        <MessageContent text="##### Independent" label="Answer" format="markdown" />
      </MessagePresentation>
    </>)
    expect(screen.getAllByRole('heading').map(heading => [heading.tagName, heading.textContent])).toEqual([
      ['H2', 'Conversation'], ['H3', 'First reply'], ['H4', 'Summary'], ['H5', 'Detail'],
      ['H5', 'Another detail'], ['H4', 'Follow-up'], ['H5', 'Option'], ['H6', 'Example'],
      ['H3', 'Second reply'], ['H4', 'Independent'],
    ])
    expect(screen.getByRole('heading', { name: 'Summary' })).toHaveClass('message-heading-2')
    expect(screen.getByRole('heading', { name: 'Follow-up' })).toHaveClass('message-heading-1')
  })

  it('renders semantic GFM tables and task lists under the safe Markdown boundary', () => {
    const text = [
      '| Name | Value |', '| :--- | ---: |',
      '| `left\\|right` | **λ** [safe](https://example.com) [unsafe](javascript:alert%281%29) |',
      '', '- [x] Verified', '- [ ] Pending', '',
      'See https://example.org and ~~earlier wording~~.',
      '<img src="x" onerror="alert(1)">',
    ].join('\n')
    const { container } = render(<MessageContent text={text} label="Answer" format="markdown" />)
    const table = screen.getByRole('table')
    const header = within(table).getByRole('columnheader', { name: 'Value' })
    expect(header).toHaveAttribute('scope', 'col')
    expect(header).toHaveStyle({ textAlign: 'right' })
    expect(within(table).getByRole('cell', { name: 'left|right' })).toBeVisible()
    expect(within(table).getByRole('link', { name: 'safe' })).toHaveAttribute('href', 'https://example.com')
    expect(within(table).getByText('unsafe')).toHaveAttribute('href', '')
    expect(table.parentElement).toHaveAttribute('tabindex', '0')
    const [verified, pending] = screen.getAllByRole('checkbox', { name: 'Task status' })
    expect(verified).toBeChecked()
    expect(verified).toBeDisabled()
    expect(pending).not.toBeChecked()
    expect(pending).toBeDisabled()
    expect(screen.getByRole('link', { name: 'https://example.org' })).toHaveAttribute('href', 'https://example.org')
    expect(container.querySelector('del')).toHaveTextContent('earlier wording')
    expect(container.querySelector('img')).toBeNull()
  })

  it('preserves selection in a streaming table and copies the latest exact Markdown', async () => {
    vi.useFakeTimers()
    const writeText = clipboard()
    const prefix = '| Name | Value |'
    const first = prefix + '\n| --- | --- |\n| λ | 🐈 |'
    const next = first + '\n| Another | Result |'
    const view = (text: string, streaming: boolean) => <MessageContent text={text} label="Answer" format="markdown" streaming={streaming} />
    const { rerender } = render(view(prefix, true))
    expect(screen.queryByRole('table')).toBeNull()
    rerender(view(first, true))
    act(() => vi.advanceTimersByTime(80))
    const cell = screen.getByRole('cell', { name: 'λ' })
    const selection = window.getSelection()!
    const range = document.createRange()
    range.selectNodeContents(cell)
    selection.addRange(range)
    try {
      rerender(view(next, true))
      expect(screen.queryByRole('cell', { name: 'Another' })).toBeNull()
      await act(async () => { fireEvent.click(screen.getByRole('button', { name: 'Copy Answer' })) })
      expect(writeText).toHaveBeenLastCalledWith(next)
      act(() => vi.advanceTimersByTime(80))
      expect(screen.getByRole('cell', { name: 'Another' })).toBeVisible()
      expect(screen.getByRole('cell', { name: 'λ' })).toBe(cell)
      expect(selection.toString()).toBe('λ')
      rerender(view(next + '\n\nFinished.', false))
      expect(screen.getByText('Finished.')).toBeVisible()
      expect(selection.toString()).toBe('λ')
    } finally {
      selection.removeAllRanges()
    }
  })

  it('keeps footnote links and their accessible descriptions local to each message', () => {
    render(<>
      <MessageContent text={'Alpha[^same]\n\n[^same]: First note'} label="First" format="markdown" />
      <MessageContent text={'Beta[^same]\n\n[^same]: Second note'} label="Second" format="markdown" />
    </>)
    const [first, second] = screen.getAllByRole('link', { name: '1' })
    expect(first).not.toHaveAttribute('href', second?.getAttribute('href'))
    for (const [link, text] of [[first, 'First note'], [second, 'Second note']] as const) {
      const id = link?.getAttribute('href')?.slice(1) ?? ''
      const description = link?.getAttribute('aria-describedby') ?? ''
      expect(document.getElementById(id)).toHaveTextContent(text)
      expect(document.getElementById(description)).toHaveTextContent('Footnotes')
      expect(link?.closest('.message-content')).toContainElement(document.getElementById(description))
    }
  })

  it('copies exact code and source, preserving code feedback while streamed source changes', async () => {
    const writeText = clipboard()
    const code = 'const cat = "🐈"\n  next(λ)\n'
    const text = `Paragraph **one**.\n\n\`\`\`typescript\n${code}\`\`\`\n\nLast paragraph.`
    const { container, rerender } = render(<MessageContent text={text} label="Answer" format="markdown" />)
    expect(container.querySelector('pre code')?.textContent).toBe(code)
    fireEvent.click(screen.getByRole('button', { name: 'Copy code from Answer' }))
    await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(code))
    const codeStatus = screen.getByRole('status')
    fireEvent.click(screen.getByRole('button', { name: 'Copy Answer' }))
    await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(text))
    const copySource = screen.getByRole('button', { name: 'Copy Answer' })
    await waitFor(() => expect(within(copySource.parentElement!).getByRole('status')).toBeVisible())
    const updated = `${text}\n\nNext streamed paragraph.`
    rerender(<MessageContent text={updated} label="Answer" format="markdown" />)
    expect(codeStatus).toBeVisible()
    expect(within(copySource.parentElement!).queryByRole('status')).toBeNull()
    fireEvent.click(copySource)
    await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(updated))
  })

  it('retains whitespace, Unicode and HTML as inert plain source', async () => {
    const writeText = clipboard()
    const text = '  λ 🐈\r\n  <script>x</script>\n**literal**  '
    const { container, rerender } = render(<MessageContent text={text} label="Input" />)
    expect(screen.getByLabelText('Input').textContent).toBe(text)
    expect(container.querySelector('script, strong')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Copy Input' }))
    await waitFor(() => expect(writeText).toHaveBeenCalledWith(text))
    rerender(<MessageContent text={text} label="Input" copy={false} />)
    expect(screen.queryByRole('button')).toBeNull()
    expect(screen.getByLabelText('Input').textContent).toBe(text)
  })

  it.each([false, true])('reports unavailable or refused clipboard writes (refused: %s)', async refused => {
    if (refused) clipboard(vi.fn().mockRejectedValue(new Error('denied')))
    else Object.defineProperty(navigator, 'clipboard', { configurable: true, value: undefined })
    render(<MessageContent text="Still retained" label="Answer" />)
    fireEvent.click(screen.getByRole('button', { name: 'Copy Answer' }))
    expect(await screen.findByRole('status')).toHaveTextContent('Copy unavailable. Select the text to copy.')
    expect(screen.getByLabelText('Answer')).toHaveTextContent('Still retained')
  })

  it('copies the retained source when display text is formatted and updates its copy state by source identity', async () => {
    const writeText = clipboard()
    const copyText = ' { "cat" : "🐈 λ" }\n'
    const text = '{\n  "cat": "🐈 λ"\n}'
    const { rerender } = render(<MessageContent text={text} copyText={copyText} label="Result" />)
    expect(screen.getByLabelText('Result').textContent).toBe(text)
    fireEvent.click(screen.getByRole('button', { name: 'Copy Result' }))
    await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(copyText))
    await screen.findByText('Copied to clipboard.')
    rerender(<MessageContent text={text} copyText={`${copyText}\n`} label="Result" />)
    expect(screen.queryByText('Copied to clipboard.')).toBeNull()
    fireEvent.click(screen.getByRole('button', { name: 'Copy Result' }))
    await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(`${copyText}\n`))
  })

  it('collapses by measured display height while preserving complete Unicode source and whole code blocks', async () => {
    overflowingViewport()
    const writeText = clipboard()
    const code = `${'x'.repeat(1999)}🐈\n${'next(λ)\n'.repeat(100)}`
    const text = `\`\`\`text\n${code}\`\`\`\n\n[Retained tail](https://example.com).`
    const { container } = render(<MessageContent text={text} label="Long answer" format="markdown" bounded />)
    expect(screen.getByRole('button', { name: 'Expand Long answer' })).toHaveAttribute('aria-expanded', 'false')
    expect(container.querySelector('pre code')?.textContent).toBe(code)
    fireEvent.click(screen.getByRole('button', { name: 'Expand Long answer' }))
    expect(screen.getByRole('button', { name: 'Collapse Long answer' })).toHaveAttribute('aria-expanded', 'true')
    expect(container.querySelector('pre code')?.textContent).toBe(code)
    fireEvent.click(screen.getByRole('button', { name: 'Copy Long answer' }))
    await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(text))
    fireEvent.click(screen.getByRole('button', { name: 'Collapse Long answer' }))
    expect(screen.getByRole('button', { name: 'Expand Long answer' })).toHaveAttribute('aria-expanded', 'false')
    fireEvent.focus(screen.getByRole('link', { name: 'Retained tail' }))
    expect(screen.getByRole('button', { name: 'Collapse Long answer' })).toHaveAttribute('aria-expanded', 'true')
    expect(container.querySelector('pre code')?.textContent).toBe(code)
  })

})

it('shares the Markdown code frame for direct Haskell without interpreting backticks or HTML as Markdown', async () => {
  const writeText = clipboard()
  const source = '{- literal fence markers\n```\n-}\nlet prompt = "<script>λ</script>"\n  observe (`value`)\n'
  const { container } = render(<>
    <MessageContent text={source} label="Input" language="haskell" />
    <MessageContent text={'````haskell\n' + source + '````'} label="Answer" format="markdown" />
  </>)
  const frames = container.querySelectorAll('.message-code-block')
  expect(frames).toHaveLength(2)
  for (const frame of frames) {
    expect(frame.querySelectorAll('pre')).toHaveLength(1)
    expect(frame.querySelector('code.language-haskell')?.textContent).toBe(source)
    expect(frame.querySelectorAll('.message-code-actions')).toHaveLength(1)
    expect(frame.querySelectorAll('button')).toHaveLength(1)
  }
  expect(screen.getByLabelText('Input').textContent).toBe(source)
  expect(container.querySelector('script')).toBeNull()
  fireEvent.click(screen.getByRole('button', { name: 'Copy Input' }))
  await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(source))
  fireEvent.click(screen.getByRole('button', { name: 'Copy code from Answer' }))
  await waitFor(() => expect(writeText).toHaveBeenLastCalledWith(source))
})

it('gives direct Haskell one code-owned expansion control and preserves the choice into retained rendering', () => {
  overflowingViewport()
  const source = 'let value = "' + 'λ'.repeat(1000) + '"\n'
  const { container, rerender } = render(<PresentationMemory>
    <MessageContent key="live" text={source} label="Input" language="haskell" memoryKey="part:0" />
  </PresentationMemory>)
  expect(screen.getAllByRole('button', { name: 'Expand Input' })).toHaveLength(1)
  expect(screen.getAllByRole('button', { name: 'Copy Input' })).toHaveLength(1)
  expect(container.querySelector('.message-content-viewport')).toHaveClass('message-content-expanded')
  fireEvent.click(screen.getByRole('button', { name: 'Expand Input' }))
  expect(screen.getByLabelText('Input')).toHaveClass('code-expanded')
  rerender(<PresentationMemory>
    <MessageContent key="retained" text={source + 'observe value\n'} label="Input" language="haskell" memoryKey="part:0" />
  </PresentationMemory>)
  expect(screen.getByLabelText('Input')).toHaveClass('code-expanded')
  expect(screen.getByLabelText('Input').textContent).toBe(source + 'observe value\n')
  expect(screen.getByRole('button', { name: 'Copy Input' })).toBeVisible()
})
