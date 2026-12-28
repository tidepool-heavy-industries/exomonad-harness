import { useCallback, useSyncExternalStore } from 'react';
import type { HostActorIdentity } from './protocol';
const prefix = 'harness.draft.v1:';
export const demoDraftKey = 'demo';
export function actorDraftKey(identity: HostActorIdentity): string { return JSON.stringify([identity.run, identity.actor, identity.incarnation]); }
type Draft = {
  readonly text: string;
  readonly lastSubmitted: string;
  readonly error?: string;
  readonly focusRequested?: symbol;
};
const empty: Draft = { text: '', lastSubmitted: '' };
const invalid: Draft = { ...empty, error: 'Invalid draft context.' };
const memory = new Map<string, Draft>();
let cleared = false;
const listeners = new Map<string, Set<() => void>>();
const timers = new Map<string, ReturnType<typeof setTimeout>>();
const notify = (key: string) => listeners.get(key)?.forEach(listener => listener());
function validKey(key: string): boolean {
  if (key === demoDraftKey)
    return true;
  try {
    const parts: unknown = JSON.parse(key);
    return Array.isArray(parts) && parts.length === 3 && parts.every(part => typeof part === 'string' && part.length > 0);
  }
  catch {
    return false;
  }
}
export function readDraft(key: string): Draft {
  const existing = memory.get(key);
  if (existing)
    return existing;
  if (!validKey(key))
    return invalid;
  let draft = empty;
  try {
    const raw = cleared ? null : sessionStorage.getItem(prefix + key);
    if (raw) {
      const value: unknown = JSON.parse(raw);
      if (typeof value !== 'object' || value === null || !('key' in value) || value.key !== key || !('text' in value) || typeof value.text !== 'string' || !('lastSubmitted' in value) || typeof value.lastSubmitted !== 'string')
        throw new Error('Invalid stored draft');
      draft = { text: value.text, lastSubmitted: value.lastSubmitted };
    }
  }
  catch {
    draft = { ...empty, error: 'Draft storage is unavailable or invalid. Text remains in this tab while it is open.' };
  }
  memory.set(key, draft);
  return draft;
}
function persistDraft(key: string): void {
  const draft = memory.get(key);
  if (!draft) return;
  let error: string | undefined;
  try {
    sessionStorage.setItem(prefix + key, JSON.stringify({ key, text: draft.text, lastSubmitted: draft.lastSubmitted }));
  } catch {
    error = 'Draft could not be saved. Text remains in this tab while it is open.';
  }
  if (error !== draft.error) {
    memory.set(key, { ...draft, error });
    notify(key);
  }
}
function updateDraft(key: string, draft: Draft): void {
  memory.set(key, draft);
  const timer = timers.get(key);
  if (timer !== undefined)
    clearTimeout(timer);
  timers.set(key, setTimeout(() => {
    timers.delete(key);
    persistDraft(key);
  }, 200));
  notify(key);
}
export function writeDraft(key: string, text: string, lastSubmitted?: string): void {
  const previous = readDraft(key);
  lastSubmitted ??= previous.lastSubmitted;
  if (previous === invalid || (previous.text === text && previous.lastSubmitted === lastSubmitted)) return;
  updateDraft(key, { ...previous, text, lastSubmitted });
}

/** An explicit edit uses the operation's original text when the composer is empty. */
export function editEmptyDraft(key: string, text: string): boolean {
  const previous = readDraft(key);
  if (previous === invalid || previous.text !== '') return false;
  updateDraft(key, { ...previous, text, focusRequested: Symbol() });
  return true;
}
/** Called only after confirmed deliberate signout, never on transport loss. */
export function clearDrafts(): void {
  timers.forEach(clearTimeout);
  timers.clear();
  memory.clear();
  cleared = true;
  try {
    for (let i = sessionStorage.length - 1; i >= 0; i--) {
      const key = sessionStorage.key(i);
      if (key?.startsWith(prefix))
        sessionStorage.removeItem(key);
    }
  }
  catch { /* Memory still clears on deliberate signout. */ }
  listeners.forEach((_, key) => notify(key));
}
function flushPendingDrafts(): void {
  const pending = [...timers.keys()];
  timers.forEach(clearTimeout);
  timers.clear();
  pending.forEach(persistDraft);
}
function subscribeDraft(key: string, listener: () => void): () => void {
  if (listeners.size === 0) window.addEventListener('pagehide', flushPendingDrafts);
  let scoped = listeners.get(key);
  if (!scoped) {
    scoped = new Set();
    listeners.set(key, scoped);
  }
  scoped.add(listener);
  return () => {
    scoped.delete(listener);
    if (scoped.size === 0) listeners.delete(key);
    if (listeners.size === 0) {
      flushPendingDrafts();
      window.removeEventListener('pagehide', flushPendingDrafts);
    }
  };
}

export function useDraft(key?: string) {
  const subscribe = useCallback((listener: () => void) => key === undefined ? () => {} : subscribeDraft(key, listener), [key]);
  const snapshot = useCallback(() => key === undefined ? empty : readDraft(key), [key]);
  const draft = useSyncExternalStore(subscribe, snapshot);
  return {
    ...draft, setText: (text: string) => {
      if (key)
        writeDraft(key, text);
    }, submitted: (lastSubmitted = '') => {
      if (!key) return;
      writeDraft(key, '', lastSubmitted);
      const timer = timers.get(key);
      if (timer !== undefined) clearTimeout(timer);
      timers.delete(key);
      persistDraft(key);
    }, restore: () => {
      if (key)
        writeDraft(key, draft.lastSubmitted);
    }
  };
}
