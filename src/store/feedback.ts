import { create } from 'zustand';

export type ToastTone = 'info' | 'success' | 'error';

export interface Toast {
  id: number;
  message: string;
  tone: ToastTone;
}

export interface ConfirmRequest {
  id: number;
  title: string;
  message?: string;
  confirmLabel: string;
  resolve: (ok: boolean) => void;
}

export const TOAST_MS = 4000;
export const TOAST_ERROR_MS = 8000;

interface FeedbackState {
  toasts: Toast[];
  confirm: ConfirmRequest | null;
  push: (toast: Omit<Toast, 'id' | 'tone'> & { tone?: ToastTone }) => number;
  dismiss: (id: number) => void;
  setToastPaused: (id: number, paused: boolean) => void;
  ask: (request: Omit<ConfirmRequest, 'id' | 'resolve'>) => Promise<boolean>;
  answer: (ok: boolean) => void;
  clearAll: () => void;
}

let nextId = 1;

// Single expiry authority shared by BOTH surfaces (toast stack + status
// banner): per-toast timers live here, pause counts union hover+focus
// across surfaces, so neither surface can expire a toast the other is
// interacting with.
const expiryTimers = new Map<number, ReturnType<typeof setTimeout>>();
const expiryDeadlines = new Map<number, number>();
const expiryRemaining = new Map<number, number>();
const pauseCounts = new Map<number, number>();

function cleanupToastTimer(id: number) {
  const t = expiryTimers.get(id);
  if (t !== undefined) clearTimeout(t);
  expiryTimers.delete(id);
  expiryDeadlines.delete(id);
  expiryRemaining.delete(id);
  pauseCounts.delete(id);
}

function armToastTimer(id: number, ms: number) {
  cleanupToastTimer(id);
  expiryRemaining.set(id, ms);
  expiryDeadlines.set(id, Date.now() + ms);
  expiryTimers.set(
    id,
    setTimeout(() => {
      useFeedback.getState().dismiss(id);
    }, ms),
  );
}

export const useFeedback = create<FeedbackState>((set, get) => ({
  toasts: [],
  confirm: null,
  push: (item) => {
    const id = nextId++;
    const tone = item.tone ?? 'info';
    const beforeIds = new Set(get().toasts.map((t) => t.id));
    const next = [...get().toasts, { ...item, tone, id }];
    // Cap at 3, but NEVER evict an error and never evict the just-pushed
    // toast: evict the oldest pre-existing non-error; if none exists, an
    // error overflows (kept) and a new non-error is dropped instead.
    while (next.length > 3) {
      const idx = next.findIndex((t) => t.tone !== 'error' && t.id !== id);
      if (idx >= 0) {
        next.splice(idx, 1);
        continue;
      }
      if (tone === 'error') break;
      const selfIdx = next.findIndex((t) => t.id === id);
      if (selfIdx >= 0) next.splice(selfIdx, 1);
      break;
    }
    set({ toasts: next });
    const kept = new Set(next.map((t) => t.id));
    for (const oldId of beforeIds) {
      if (!kept.has(oldId)) cleanupToastTimer(oldId);
    }
    if (kept.has(id)) {
      armToastTimer(id, tone === 'error' ? TOAST_ERROR_MS : TOAST_MS);
    }
    return id;
  },
  dismiss: (id) => {
    cleanupToastTimer(id);
    set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) }));
  },
  setToastPaused: (id, paused) => {
    const count = pauseCounts.get(id) ?? 0;
    if (paused) {
      pauseCounts.set(id, count + 1);
      if (count === 0) {
        // Running → paused (only on this transition: repeated pauses from
        // the second input source must not shrink the remaining time).
        const t = expiryTimers.get(id);
        if (t !== undefined) clearTimeout(t);
        expiryTimers.delete(id);
        const deadline = expiryDeadlines.get(id);
        if (deadline !== undefined) {
          expiryRemaining.set(id, Math.max(0, deadline - Date.now()));
        }
      }
    } else {
      const next = Math.max(0, count - 1);
      if (next === 0) {
        pauseCounts.delete(id);
        if (get().toasts.some((t) => t.id === id)) {
          armToastTimer(id, expiryRemaining.get(id) ?? TOAST_MS);
        }
      } else {
        pauseCounts.set(id, next);
      }
    }
  },
  ask: (request) =>
    new Promise<boolean>((resolve) => {
      get().confirm?.resolve(false);
      set({ confirm: { ...request, id: nextId++, resolve } });
    }),
  answer: (ok) => {
    const cur = get().confirm;
    set({ confirm: null });
    cur?.resolve(ok);
  },
  clearAll: () => {
    const cur = get().confirm;
    // Clean the union of ALL FOUR timer-map keys: a paused toast has no
    // live timer entry, so iterating expiryTimers alone leaks its
    // deadline/remaining/pause bookkeeping forever.
    const ids = new Set<number>([
      ...expiryTimers.keys(),
      ...expiryDeadlines.keys(),
      ...expiryRemaining.keys(),
      ...pauseCounts.keys(),
    ]);
    for (const id of ids) cleanupToastTimer(id);
    set({ toasts: [], confirm: null });
    cur?.resolve(false);
  },
}));

const errText = (err: unknown): string => {
  // Iterative cause walk: cyclic causes (err.cause === err) or very long
  // chains must truncate, never RangeError inside the error reporter.
  const seen = new Set<unknown>();
  const parts: string[] = [];
  let cur: unknown = err;
  for (let depth = 0; depth < 5 && cur !== undefined && cur !== null; depth += 1) {
    if (typeof cur === 'object' || typeof cur === 'function') {
      if (seen.has(cur)) {
        parts.push('…(circular)');
        break;
      }
      seen.add(cur);
    }
    if (cur instanceof Error) {
      parts.push(cur.message);
      cur = (cur as Error & { cause?: unknown }).cause;
      continue;
    }
    if (cur && typeof cur === 'object') {
      const msg = (cur as { message?: unknown }).message;
      if (typeof msg === 'string' && msg) {
        parts.push(msg);
        break;
      }
      try {
        parts.push(JSON.stringify(cur));
      } catch {
        parts.push(String(cur));
      }
      break;
    }
    parts.push(String(cur));
    break;
  }
  const clean = parts.filter(Boolean);
  if (clean.length === 0) return String(err);
  return clean[0] + (clean.length > 1 ? ` (${clean.slice(1).join(') (')})` : '');
};

export const notifyInfo = (message: string) =>
  useFeedback.getState().push({ message, tone: 'info' });
export const notifySuccess = (message: string) =>
  useFeedback.getState().push({ message, tone: 'success' });
export const notifyError = (err: unknown, prefix?: string) =>
  useFeedback
    .getState()
    .push({ message: prefix ? `${prefix}: ${errText(err)}` : errText(err), tone: 'error' });

export const confirmAction = (
  title: string,
  confirmLabel: string,
  message?: string,
): Promise<boolean> => useFeedback.getState().ask({ title, confirmLabel, message });
