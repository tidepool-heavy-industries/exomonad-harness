import type { FormEvent, ReactNode } from 'react'
import type { AuthenticationMode } from './session-api'
import type { TransportPhase } from './client-contract'
import './SessionView.css'

export function SessionScreen({ authentication, authenticationAvailable, authenticated, checking, failure, secret, setSecret, submitLogin, checkSession }: { authentication?: AuthenticationMode; authenticationAvailable?: boolean; authenticated?: boolean; checking: boolean; failure: string; secret: string; setSecret: (value: string) => void; submitLogin: (event: FormEvent<HTMLFormElement>) => Promise<void>; checkSession: () => Promise<void> }) {
  return (
    <main className="session-screen" aria-labelledby="session-heading">
      <h1 id="session-heading">{authentication === 'tailscale' ? 'Tailscale access required'
        : authentication === 'disabled' || authenticationAvailable === false ? 'Operator access unavailable'
          : authenticated === false ? 'Operator sign in' : 'Check operator session'}</h1>
      <p className="hint">{authentication === 'tailscale'
        ? authenticationAvailable === false
          ? 'Tailscale authentication is unavailable on this server. Check the server configuration, then retry.'
          : 'Connect to the authorized Tailscale network, then retry the session check.'
        : authentication === 'disabled' || authenticationAvailable === false
          ? 'Browser operator authentication is unavailable on this server. Check the server configuration, then retry.'
          : authentication === 'secret' ? 'Enter the browser session secret.'
            : 'Check the operator session, then retry if needed.'}</p>
      {failure && <p className="session-error" role="alert">{failure}</p>}
      {authentication === 'secret' && authenticationAvailable !== false && <form className="session-form" onSubmit={(event) => void submitLogin(event)}>
        <label htmlFor="session-secret">Session secret</label>
        <input id="session-secret" name="session-secret" type="password" autoComplete="current-password" value={secret}
          onChange={(event) => setSecret(event.target.value)} />
        <button type="submit" disabled={!secret || checking}>Sign in</button>
      </form>}
      <button type="button" className="session-recheck" onClick={() => void checkSession()} disabled={checking}>
        {checking ? 'Checking…' : 'Retry session check'}
      </button>
    </main>
  )
}

const sessionOptionsId = 'session-options'
const connections: Record<TransportPhase, string> = {
  connecting: 'Connecting',
  awaiting_snapshot: 'Waiting for snapshot',
  ready: 'Connected',
  resync: 'Refreshing snapshot',
  disconnected: 'Disconnected',
}

export function SessionBar({ authentication, transportPhase, checking, signOut, checkSession, failure, children }: { authentication?: AuthenticationMode; transportPhase: TransportPhase; checking: boolean; signOut: () => Promise<void>; checkSession: () => Promise<void>; failure: string; children?: ReactNode }) {
  const connection = connections[transportPhase]
  return <section className="session-bar" aria-label="Browser session">
      <span role="status" className="visually-hidden">{connection}</span>
      {failure && <span role="alert" className="visually-hidden">{failure}</span>}
      <button type="button" className="header-action session-trigger" aria-label={failure ? 'Session issue, session options' : 'Session options'}
        title={failure || connection} data-online={transportPhase === 'ready'} data-alert={Boolean(failure)}
        {...{ popovertarget: sessionOptionsId }}>{failure ? 'Session issue' : 'Session'}</button>
      <div id={sessionOptionsId} {...{ popover: 'auto' }} className="options-panel session-actions">
        <div className="toolbar"><strong>Session</strong>
          <button type="button" {...{ popovertarget: sessionOptionsId, popovertargetaction: 'hide' }}>Close</button>
        </div>
        <p className="hint">{connection}{authentication === 'tailscale' ? ' · Tailscale' : authentication === 'disabled' ? ' · No browser authentication' : ''}</p>
        {failure && <p className="session-error">{failure}</p>}
        {children}
        <div className="session-buttons">
          <button type="button" onClick={() => void checkSession()} disabled={checking}>Recheck session</button>
          {authentication === 'secret' && <button type="button" onClick={() => void signOut()} disabled={checking}>Sign out</button>}
        </div>
        <details><summary>Keyboard shortcuts</summary>
          <p className="hint">Press <kbd>g</kbd>, then <kbd>h</kbd> for Chat, <kbd>t</kbd> for Tree, <kbd>l</kbd> for Timeline, or <kbd>i</kbd> for Inbox. Press <kbd>g</kbd>, then <kbd>c</kbd> for Command in standalone mode.</p>
        </details>
      </div>
    </section>
}
