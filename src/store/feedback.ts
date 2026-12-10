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
  ask: (request: Omit<ConfirmRequest, 'id' | 'resolve'>) => Promise<boolean>;
  answer: (ok: boolean) => void;
  clearAll: () => void;
}

let nextId = 1;

export const useFeedback = create<FeedbackState>((set, get) => ({
  toasts: [],
  confirm: null,
  push: (item) => {
    const id = nextId++;
    const tone = item.tone ?? 'info';
    set((s) => {
      const next = [...s.toasts, { ...item, tone, id }];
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
      return { toasts: next };
    });
    return id;
  },
  dismiss: (id) => set((s) => ({ toasts: s.toasts.filter((t) => t.id !== id) })),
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
  const text = parts.filter(Boolean).join(' (');
  return text ? `${text}${parts.length > 1 ? ')' : ''}` : String(err);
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
