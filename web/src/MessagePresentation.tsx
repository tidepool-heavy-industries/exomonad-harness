import { useEffect, useId, useLayoutEffect, useMemo, useRef, useState, type ReactNode } from 'react'
import Markdown, { type Components } from 'react-markdown'
import remarkGfm from 'remark-gfm'
import type { Parents, Root } from 'hast'
import './MessagePresentation.css'
import { PresentationDetails, usePresentationChoice } from './presentation-state'
import { copyText } from './clipboard'
import Code, { type CodeLanguage } from './Code'

export type MessageKind = 'assistant' | 'human' | 'reasoning' | 'activity'

export interface MessagePresentationProps {
  readonly kind: MessageKind
  readonly title: string
  readonly children: ReactNode
  readonly status?: ReactNode
  readonly details?: ReactNode
  readonly listItem?: boolean
  readonly collapsed?: boolean
  readonly quietTitle?: boolean
}

/** Content identity and lifecycle remain the caller's responsibility. */
export function MessagePresentation({ kind, title, children, status, details, listItem = true, collapsed = false, quietTitle = false }: MessagePresentationProps) {
  const state = status && <span className="chat-message-status">{status}</span>
  const Element = listItem ? 'div' : 'article'
  return <Element role={listItem ? 'listitem' : undefined} className={`chat-message chat-message-${kind}`}>
    {collapsed ? <PresentationDetails memoryKey={`fold:${kind}`} className="chat-message-fold"
      summary={<h3>{title}{state}</h3>}>
      <div className="chat-message-body">{children}</div>
    </PresentationDetails> : <>
      <header className={quietTitle && !status ? 'visually-hidden' : 'chat-message-header'}>
        <h3 className={quietTitle && status ? 'visually-hidden' : undefined}>{title}</h3>{state}
      </header>
      <div className="chat-message-body">{children}</div>
    </>}
    {details && <PresentationDetails memoryKey="evidence" className="chat-message-details" summary="Message details">{details}</PresentationDetails>}
  </Element>
}

function CopyButton({ text, label, iconOnly = false }: { readonly text: string; readonly label: string; readonly iconOnly?: boolean }) {
  const [result, setResult] = useState<{ text: string; state: 'copied' | 'failed' }>()
  async function copy() {
    try {
      await copyText(text)
      setResult({ text, state: 'copied' })
    } catch {
      setResult({ text, state: 'failed' })
    }
  }
  const state = result?.text === text ? result.state : undefined
  return <>
    <button className="message-copy" type="button" aria-label={label} title={iconOnly ? label : undefined} onClick={() => void copy()}>
      <svg viewBox="0 0 20 20" width="15" height="15" fill="none" stroke="currentColor" strokeWidth="1.4" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true">
        {state === 'copied' ? <path d="m4.5 10 3.5 3.5 7.5-7.5" />
          : <><rect x="7" y="7" width="9" height="9" rx="1.5" /><path d="M5 12H4.5A1.5 1.5 0 0 1 3 10.5v-6A1.5 1.5 0 0 1 4.5 3h6A1.5 1.5 0 0 1 12 4.5V5" /></>}
      </svg>
      {!iconOnly && (state === 'copied' ? 'Copied' : 'Copy')}
    </button>
    {state === 'copied' && <span className="visually-hidden" role="status">Copied to clipboard.</span>}
    {state === 'failed' && <span className="message-copy-status" role="status">Copy unavailable. Select the text to copy.</span>}
  </>
}

export interface MessageContentProps {
  readonly text: string
  /** Original retained string when text is a formatted presentation. */
  readonly copyText?: string
  readonly label: string
  readonly format?: 'markdown' | 'plain'
  readonly streaming?: boolean
  readonly language?: CodeLanguage
  readonly showLanguage?: boolean
  /** Place the content heading next to its compact copy and expansion controls. */
  readonly heading?: ReactNode
  readonly copy?: boolean
  readonly bounded?: boolean
  readonly memoryKey?: string
}

function CodeBlock({ children, text, copyText = text, label, memoryKey, copy = true, bounded = true, sourceLabel, caption, heading }: {
  children: ReactNode; text: string; copyText?: string; label: string; memoryKey: string; copy?: boolean; bounded?: boolean
  sourceLabel?: string; caption?: string; heading?: ReactNode
}) {
  const [expanded, setExpanded] = usePresentationChoice(memoryKey)
  const [overflowing, setOverflowing] = useState(expanded)
  const pre = useRef<HTMLPreElement>(null)
  const id = useId()
  useLayoutEffect(() => {
    if (expanded || !bounded) return
    const measure = () => { if (pre.current) setOverflowing(pre.current.scrollHeight > pre.current.clientHeight + 1) }
    measure()
    const observer = typeof ResizeObserver === 'undefined' ? undefined : new ResizeObserver(measure)
    if (pre.current) observer?.observe(pre.current)
    return () => observer?.disconnect()
  }, [text, expanded, bounded])
  const canExpand = bounded && overflowing
  return <div className="message-code-block">
    {(heading || caption || canExpand || copy) && <div className="message-code-bar">
      {heading ?? (caption && <span className="message-code-caption">{caption}</span>)}
      {(canExpand || copy) && <div className="message-code-actions">
        {canExpand && <button type="button" aria-expanded={expanded} aria-controls={id} onClick={() => setExpanded(!expanded)}>{expanded ? 'Collapse' : 'Expand'} {sourceLabel ?? 'code'}</button>}
        {copy && <CopyButton text={copyText} label={sourceLabel ? `Copy ${sourceLabel}` : `Copy code from ${label}`} iconOnly={heading !== undefined} />}
      </div>}
    </div>}
    <pre ref={pre} id={id} tabIndex={0} aria-label={sourceLabel} className={`${expanded || !bounded ? 'code-expanded' : 'code-preview'}${heading === undefined ? '' : ' message-content-body'}`} onFocus={() => { if (overflowing) setExpanded(true) }}>{children}</pre>
  </div>
}

const headingTags = ['h1', 'h2', 'h3', 'h4', 'h5', 'h6']

function rehypeMessageOutline(footnoteLabelId: string) {
  return (tree: Root) => {
    const outline: number[] = []
    function visit(parent: Parents) {
      for (const node of parent.children) {
        if (node.type !== 'element') continue
        const sourceLevel = headingTags.indexOf(node.tagName) + 1
        if (node.properties.dataFootnoteRef) node.properties.ariaDescribedBy = [footnoteLabelId]
        if (node.properties.id === 'footnote-label') {
          node.properties.id = footnoteLabelId
          node.tagName = 'h4'
          node.properties.className = ['message-heading', 'message-heading-3']
        } else if (sourceLevel > 0) {
          // Message titles are h3. Descend one level for each authored child,
          // even when the source starts deeper or skips heading levels.
          while ((outline.at(-1) ?? 0) >= sourceLevel) outline.pop()
          outline.push(sourceLevel)
          node.tagName = `h${Math.min(6, 3 + outline.length)}`
          node.properties.className = ['message-heading', `message-heading-${sourceLevel}`]
        }
        visit(node)
      }
    }
    visit(tree)
  }
}

/** Collapse the reading viewport, never the retained source or Markdown input. */
export function MessageContent({ text, copyText = text, label, format = 'plain', language, showLanguage = true, heading, streaming = false, copy = true, bounded = format === 'plain', memoryKey = label }: MessageContentProps) {
  const preview = useStreamingText(text, streaming)
  const contentBounded = bounded && !language
  const [expanded, setExpanded] = usePresentationChoice(`content:${memoryKey}`)
  const [overflowing, setOverflowing] = useState(expanded)
  const viewport = useRef<HTMLDivElement>(null)
  const body = useRef<HTMLDivElement>(null)
  const id = useId()
  useLayoutEffect(() => {
    if (expanded || !contentBounded) return
    const measure = () => {
      const element = viewport.current
      if (element) setOverflowing(element.scrollHeight > element.clientHeight + 1)
    }
    measure()
    const observer = typeof ResizeObserver === 'undefined' ? undefined : new ResizeObserver(measure)
    if (body.current) observer?.observe(body.current)
    window.addEventListener('resize', measure)
    return () => { observer?.disconnect(); window.removeEventListener('resize', measure) }
  }, [text, format, expanded, contentBounded])
  const components = useMemo<Components>(() => ({
    table({ children }) {
      return <div className="message-table-scroll" role="group" aria-label="Table" tabIndex={0}><table>{children}</table></div>
    },
    th({ children, style }) {
      return <th scope="col" style={style}>{children}</th>
    },
    input({ checked }) {
      return <input type="checkbox" checked={checked} disabled aria-label="Task status" />
    },
    code({ children, className }) {
      return typeof children === 'string' && /(?:^|\s)language-(?:haskell|hs)(?:\s|$)/i.test(className ?? '')
        ? <Code text={children} language="haskell" /> : <code className={className}>{children}</code>
    },
    pre({ children, node }) {
      // Markdown's code text is the rendered block, including its final newline.
      const code = node?.children.find(child => child.type === 'element' && child.tagName === 'code')
      const codeText = code?.type === 'element' ? code.children.map(child => child.type === 'text' ? child.value : '').join('') : ''
      const classes = code?.type === 'element' ? code.properties.className : undefined
      const languageClass = Array.isArray(classes) && classes.find(value => typeof value === 'string' && /^language-[a-z0-9_+-]{1,28}$/i.test(value))
      const name = typeof languageClass === 'string' ? languageClass.slice('language-'.length) : undefined
      const caption = /^(hs|haskell)$/i.test(name ?? '') ? 'Haskell' : name
      return <CodeBlock text={codeText} label={label} caption={showLanguage ? caption : undefined} memoryKey={`code:${node?.position?.start.offset ?? 0}`}>{children}</CodeBlock>
    },
  }), [label, showLanguage])
  const markdown = useMemo(() => format === 'markdown' ? <Markdown skipHtml components={components}
    remarkPlugins={[remarkGfm]} remarkRehypeOptions={{ clobberPrefix: `user-content-${id}-` }}
    rehypePlugins={[[rehypeMessageOutline, `${id}-footnote-label`]]}>{preview}</Markdown>
    : null, [format, preview, components, id])
  const content = useMemo(() => format === 'markdown'
    ? markdown
    : language ? <CodeBlock text={preview} copyText={copyText} label={label} sourceLabel={label} caption={showLanguage ? 'Haskell' : undefined} heading={heading} memoryKey={`content:${memoryKey}`} bounded={bounded} copy={copy}>
      <Code text={preview} language={language} />
    </CodeBlock> : <pre className="history-content" tabIndex={bounded ? 0 : undefined}>{preview}</pre>, [preview, copyText, label, memoryKey, copy, format, markdown, bounded, language, showLanguage, heading])
  const actions = !language && (copy || contentBounded && overflowing) && <div className="message-content-actions">
      {contentBounded && overflowing && <button type="button" aria-expanded={expanded} aria-controls={id} onClick={() => setExpanded(!expanded)}>
        {expanded ? 'Collapse' : 'Expand'} {label}
      </button>}
      {copy && <CopyButton text={copyText} label={`Copy ${label}`} iconOnly={heading !== undefined} />}
    </div>
  return <div className={`message-content message-content-${format}`}>
    {!language && heading !== undefined && <div className="message-content-bar">{heading}{actions}</div>}
    <div className={`message-content-viewport${expanded || !contentBounded ? ' message-content-expanded' : ''}`} ref={viewport}
      onFocusCapture={() => { if (contentBounded && overflowing) setExpanded(true) }}>
      <div id={id} ref={body} aria-label={language ? undefined : label} className={language && heading !== undefined ? undefined : 'message-content-body'}>
        {content}
      </div>
    </div>
    {heading === undefined && actions}
  </div>
}

/** Coalesce live parsing/highlighting, whose inputs are bounded by the output owner.
 * Copy always uses the latest source; completion renders immediately. A fixed
 * cadence avoids re-tokenizing the accumulated prefix for every provider token.
 */
export function useStreamingText(text: string, streaming: boolean): string {
  const [preview, setPreview] = useState(text)
  const latest = useRef(text)
  latest.current = text
  useEffect(() => {
    if (!streaming) return
    const timer = window.setInterval(() => setPreview(latest.current), 80)
    return () => window.clearInterval(timer)
  }, [streaming])
  return streaming ? preview : text
}
