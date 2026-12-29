import { InputHistory, inHistory } from './chat-inputs'
import { useContext, useLayoutEffect, useMemo, useRef, useState, type FormEvent } from 'react'
import RecoveryControls from './RecoveryControls'
import { InputDeliveryActions } from './InputDeliveryActions'
import { continuationRefusal, currentRecoveryBlock } from './recovery'
import { MessageContent, MessagePresentation } from './MessagePresentation'
import { actorIdentityKey, type HostCommand } from './protocol'
import { operationKey, type BrowserCommandRecord } from './pending-commands'
import type { HarnessViewModel } from './view-model'
import type { RouteState, RetryHostCommand, SubmitHostCommand } from './client-contract'
import { resolveSelection } from './selectors'
import { actorDraftKey, useDraft } from './drafts'
import { inputStatus, inputIsIncluded, inputWasRefused, receiptText } from './command-presentation'
import './ActorControls.css'

export function acceptsDraft(actor: ReturnType<typeof resolveSelection>['actor'], unavailable: boolean) {
  return Boolean(actor && !unavailable && ['running', 'waiting'].includes(actor.lifecycle))
}

function actorControls(data: HarnessViewModel, route: RouteState, unavailable: boolean, ready: boolean, submit?: SubmitHostCommand) {
  const actor = resolveSelection(data, route.selection).actor;
  const target = route.selection.kind === 'actor' ? route.selection.identity : undefined;
  const enabled = Boolean(target && actor && acceptsDraft(actor, unavailable) && actor.run === data.hostRun && ready && submit);
  return { actor, target, enabled };
}
export function OutgoingInputs({ records, editable, unified }: { records: readonly BrowserCommandRecord[]; editable: boolean; unified?: boolean }) {
  const history = useContext(InputHistory)
  const pending = useRef(new Set<string>())
  const inputs = records.filter(record => record.submission.command.action === 'input' && !inHistory(history, record)
    && (!inputIsIncluded(record) || (unified && pending.current.has(operationKey(record)))))
  useLayoutEffect(() => {
    pending.current = new Set(inputs.filter(record => record.authority !== 'legacy').map(operationKey))
  })
  return inputs.length ? <section className="outgoing-inputs" aria-label="Outgoing messages"><div role="list">
    {inputs.map(record => <div key={operationKey(record)} data-conversation-row={operationKey(record)} data-local-operation-id={record.submission.operation_id}>
      <MessagePresentation kind="human" title="You" quietTitle
        status={<span className={inputWasRefused(record) ? 'message-delivery-error' : undefined}>{inputIsIncluded(record) ? 'Sent · syncing history' : inputStatus(record)}</span>} details={<>
        <p className="mono">Operation {record.submission.operation_id} · envelope {record.envelopeId ?? 'unobserved'}</p>
        <p className="mono">{record.submission.command.target.actor} · run {record.hostRun} · incarnation {record.submission.command.target.incarnation}</p>
        <p>Socket send: {record.send ?? 'unknown'}</p>
        {record.lookup && <p>{record.lookup.reason}</p>}
        {record.localRefusal && <p>{record.localRefusal.reason}</p>}
        {record.receipt && <p>{receiptText(record.receipt).title}: {receiptText(record.receipt).detail}</p>}
      </>}>
        <MessageContent text={record.submission.command.action === 'input' ? record.submission.command.text : ''} label="outgoing message" format="plain" />
        {editable && <InputDeliveryActions record={record} />}
      </MessagePresentation>
    </div>)}
  </div></section> : null;
}

const composerIcons = {
  send: 'M12 19V5m-6 6 6-6 6 6',
  interrupt: 'M8 7h8a1 1 0 0 1 1 1v8a1 1 0 0 1-1 1H8a1 1 0 0 1-1-1V8a1 1 0 0 1 1-1Z',
  collapse: 'm7 8 5 5 5-5M6 17h12',
  reopen: 'm17 4 3 3-10 10-4 1 1-4L17 4Z M4 21h16',
}

function ComposerIcon({ name }: { name: keyof typeof composerIcons }) {
  return <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.75" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d={composerIcons[name]} /></svg>
}

export function ActorComposer({ data, route, unavailable, ready, onHostCommand, operations, onRetry }: {
  data: HarnessViewModel; route: RouteState; unavailable: boolean; ready: boolean;
  onHostCommand?: SubmitHostCommand; onRetry?: RetryHostCommand; operations: readonly BrowserCommandRecord[];
}) {
  const { actor, target, enabled } = actorControls(data, route, unavailable, ready, onHostCommand);
  const targetKey = target ? actorDraftKey(target) : undefined;
  const draft = useDraft(targetKey);
  const composing = useRef(false);
  const [compact, setCompact] = useState(false);
  const compactChanged = useRef(false);
  const messageInput = useRef<HTMLTextAreaElement>(null);
  const reopen = useRef<HTMLButtonElement>(null);
  useLayoutEffect(() => {
    if (!compactChanged.current) return;
    compactChanged.current = false;
    (compact ? reopen.current : messageInput.current)?.focus({ preventScroll: true });
  }, [compact]);
  function setReadingMode(value: boolean) { compactChanged.current = true; setCompact(value); }
  const lastEdit = useRef(draft.focusRequested);
  useLayoutEffect(() => {
    if (draft.focusRequested && draft.focusRequested !== lastEdit.current) {
      lastEdit.current = draft.focusRequested;
      if (compact) setReadingMode(false);
      else messageInput.current?.focus({ preventScroll: true });
    }
  }, [compact, draft.focusRequested]);
  const interrupt = () => {
    if (target && actor?.activeRound) send({ action: 'interrupt', target, expected_round: actor.activeRound });
  };
  const [feedback, setFeedback] = useState<{ text: string; operationId?: string; refused?: boolean }>();
  const history = useContext(InputHistory)
  const latestInput = useMemo(() => targetKey === undefined ? undefined
    : operations.filter(record => record.submission.command.action === 'input'
      && actorIdentityKey(record.submission.command.target) === targetKey).at(-1), [operations, targetKey]);
  const send = (command: HostCommand) => {
    const result = onHostCommand?.(command);
    if (!result) return;
    if (result.kind === 'blocked') {
      setFeedback({ text: result.reason, refused: true });
    } else if (command.action === 'input') {
      setFeedback({ operationId: result.operationId, text: result.send === 'sent' ? 'Sent to host.'
        : result.send === 'unknown' ? 'Delivery unknown. Check the message details.' : 'Message saved in this tab.' });
      draft.submitted();
      messageInput.current?.focus({ preventScroll: true });
    } else {
      setFeedback({ text: result.send === 'sent' ? 'Interrupt request sent.'
        : result.send === 'unknown' ? 'Interrupt delivery unknown. Check Host operations.' : 'Interrupt request saved in this tab.' });
    }
  };
  const block = actor ? currentRecoveryBlock(actor) : undefined;
  const sendInput = () => { if (target && enabled && !composing.current && draft.text.trim()) send({ action: 'input', target, text: draft.text }); };
  const feedbackAlreadyReported = latestInput && feedback?.operationId === latestInput.submission.operation_id;
  return <section className={`host-controls worker-chat-composer${compact ? ' is-compact' : ''}`} aria-label="Message composer">
    {target && block && <RecoveryControls target={target} block={block} ready={enabled} submit={onHostCommand} retry={onRetry} continuationFailure={continuationRefusal(target, block, operations)} onResult={result => setFeedback(result.kind === 'blocked' ? { text: result.reason, refused: true } : undefined)} operations={operations} />}
    {actor && (actor.activeRound || (actor.inference && actor.inference.state !== 'idle' && !block)) && <div className="composer-state">
      <p role="status">{!['running', 'waiting'].includes(actor.lifecycle) ? `Read-only · ${actor.lifecycle}`
        : !actor.inference || actor.inference.state === 'idle' ? 'Response in progress'
        : actor.inference.state === 'blocked' ? 'Response interrupted'
        : actor.inference.state === 'auto_retry' ? `Retrying response · attempt ${actor.inference.attempt} of ${actor.inference.maximum} after ${actor.inference.delayMs / 1000}s`
        : actor.inference.state === 'recovering' ? 'Retry requested'
        : actor.inference.state === 'running' ? 'Working' : 'Ready for input'}</p>
        {actor.activeRound && <button className="composer-interrupt" type="button" aria-label="Interrupt" title="Interrupt the active response" disabled={!enabled} onClick={interrupt}><ComposerIcon name="interrupt" /><span>Interrupt</span></button>}
    </div>}
    {!ready && <p className="composer-connection" role="status">Disconnected · draft kept; reconnect to send.</p>}
    {!onHostCommand && <p className="composer-connection" role="status">Messaging is unavailable in this view.</p>}
    <form className="composer-form" onSubmit={(event: FormEvent) => { event.preventDefault(); sendInput(); }} aria-label="Send actor message">
      <div className="composer-compact-bar">
        <button ref={reopen} type="button" aria-expanded={!compact} aria-controls="actor-composer-body" onClick={() => setReadingMode(false)}>
          <ComposerIcon name="reopen" />{draft.text ? 'Resume draft' : 'Write message'}
        </button>
      </div>
      <div className="composer-body" id="actor-composer-body">
        <label className="visually-hidden" id="actor-message-label" htmlFor="actor-message">Message {target ? target.actor : 'to selected actor'}</label>
        <span className="visually-hidden" id="actor-message-hint">Enter for a new line. Control or Command and Enter to send.</span>
        <textarea ref={messageInput} id="actor-message" rows={1} placeholder={target ? 'Write a message…' : 'Choose a worker to start'} value={draft.text}
          onChange={event => draft.setText(event.target.value)} disabled={!target || !acceptsDraft(actor, unavailable)}
          aria-describedby="actor-message-hint" onCompositionStart={() => { composing.current = true; }}
          onCompositionEnd={() => { composing.current = false; }} onKeyDown={event => {
            if (event.key === 'Enter' && (event.ctrlKey || event.metaKey) && !event.altKey && !composing.current
              && !event.nativeEvent.isComposing && event.nativeEvent.keyCode !== 229) {
              event.preventDefault();
              if (!event.repeat) sendInput();
            }
          }} />
      </div>
      <div className="composer-toolbar">
        <button className="composer-collapse" type="button" aria-label="Read conversation" title="Hide composer" aria-expanded={!compact} aria-controls="actor-composer-body" onClick={() => setReadingMode(true)}><ComposerIcon name="collapse" /></button>
        <button className="composer-send" type="submit" disabled={!enabled || !draft.text.trim()} aria-label="Send input" aria-keyshortcuts="Control+Enter Meta+Enter" title="Send (Ctrl/Cmd+Enter)"><span>Send</span><ComposerIcon name="send" /></button>
      </div>
    </form>
    {latestInput && !inputIsIncluded(latestInput) && !inHistory(history, latestInput) && <p className="composer-delivery" role="status" data-input-state={latestInput.state} data-input-authority={latestInput.authority} data-input-operation-id={latestInput.submission.operation_id} data-input-observation={latestInput.inputObservation?.state}>{inputStatus(latestInput)}</p>}
    {draft.error && <p className="composer-feedback error" role="status">{draft.error}</p>}
    {feedback && !feedbackAlreadyReported && <p className={`composer-feedback${feedback.refused ? ' error' : ''}`} role="status">{feedback.text}</p>}
  </section>;
}
export function ActorControlPanel({ data, route, unavailable, ready, onHostCommand }: {
  data: HarnessViewModel; route: RouteState; unavailable: boolean; ready: boolean;
  onHostCommand?: SubmitHostCommand;
}) {
  const { target, enabled } = actorControls(data, route, unavailable, ready, onHostCommand);
  const [feedback, setFeedback] = useState('');
  return <details className="actor-controls"><summary>Actor controls</summary>
    <section className="actor-retire" aria-label="Retire actor">
      <h3>Retire this actor</h3><p>Close this exact actor. Retained history remains readable.</p>
      <button type="button" disabled={!enabled} onClick={() => {
        if (target && onHostCommand) {
          const result = onHostCommand({ action: 'retire', target });
          setFeedback(result.kind === 'blocked' ? result.reason : 'Retirement requested.');
        }
      }}>Retire</button>
    </section>
    {feedback && <p role="status">{feedback}</p>}
  </details>;
}
