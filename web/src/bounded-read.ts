const PAGE_TIMEOUT_MS = 10_000

/** Bound decoded response bytes before handing the text to an endpoint validator. */
export async function readBoundedUtf8(response: Response, signal: AbortSignal, limit: number, oversized: () => Error): Promise<string> {
  const cancel = (body: ReadableStream<Uint8Array> | ReadableStreamDefaultReader<Uint8Array> | null) => { void body?.cancel().catch(() => {}) }
  const declaredLength = response.headers.get('content-length')
  if (declaredLength !== null && Number(declaredLength) > limit) {
    cancel(response.body)
    throw oversized()
  }
  if (!response.body) throw new Error('Missing response body.')
  const reader = response.body.getReader()
  const abort = () => cancel(reader)
  signal.addEventListener('abort', abort, { once: true })
  const decoder = new TextDecoder('utf-8', { fatal: true })
  let bytes = 0
  let text = ''
  try {
    while (true) {
      signal.throwIfAborted()
      const part = await reader.read()
      signal.throwIfAborted()
      if (part.done) break
      bytes += part.value.byteLength
      if (bytes > limit) throw oversized()
      text += decoder.decode(part.value, { stream: true })
    }
    return text + decoder.decode()
  } catch (cause) {
    cancel(reader)
    throw cause
  } finally {
    signal.removeEventListener('abort', abort)
    reader.releaseLock()
  }
}

/** Bound both headers and body and settle promptly if the transport ignores cancellation. */
export async function readWithDeadline<T>(signal: AbortSignal, timeout: () => Error, read: (signal: AbortSignal) => Promise<T>): Promise<T> {
  signal.throwIfAborted()
  const controller = new AbortController()
  let timer: ReturnType<typeof setTimeout> | undefined
  let cancel = () => {}
  const deadline = new Promise<never>((_, reject) => {
    cancel = () => {
      const cause = new DOMException('Page read was aborted.', 'AbortError')
      reject(cause)
      controller.abort(cause)
    }
    signal.addEventListener('abort', cancel, { once: true })
    timer = setTimeout(() => {
      const cause = timeout()
      reject(cause)
      controller.abort(cause)
    }, PAGE_TIMEOUT_MS)
  })
  try {
    return await Promise.race([read(controller.signal), deadline])
  } finally {
    clearTimeout(timer)
    signal.removeEventListener('abort', cancel)
  }
}
