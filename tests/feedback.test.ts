import { beforeEach, describe, expect, it } from 'vitest';
import { notifyError, useFeedback } from '../src/store/feedback';

describe('feedback store', () => {
  beforeEach(() => {
    useFeedback.getState().clearAll();
    useFeedback.setState({ toasts: [], confirm: null });
  });

  it('never evicts error toasts and never drops the just-pushed toast', () => {
    const push = useFeedback.getState().push;
    push({ message: 'e1', tone: 'error' });
    push({ message: 'e2', tone: 'error' });
    push({ message: 'e3', tone: 'error' });
    // Only errors present: a new info is dropped (not the errors, not itself kept-then-evicted).
    push({ message: 'i1', tone: 'info' });
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual(['e1', 'e2', 'e3']);
    // A 4th error overflows (kept) instead of evicting the oldest error.
    push({ message: 'e4', tone: 'error' });
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual(['e1', 'e2', 'e3', 'e4']);
    // Mixed: a new error evicts the OLDEST pre-existing non-error, errors survive.
    useFeedback.getState().clearAll();
    push({ message: 'i0', tone: 'info' });
    push({ message: 'e1', tone: 'error' });
    push({ message: 'e2', tone: 'error' });
    push({ message: 'e3', tone: 'error' });
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual(['e1', 'e2', 'e3']);
  });

  it('drops a new non-error when only errors are present (new toast excluded from victims)', () => {
    const push = useFeedback.getState().push;
    push({ message: 'e1', tone: 'error' });
    push({ message: 'e2', tone: 'error' });
    push({ message: 'e3', tone: 'error' });
    push({ message: 'new-info', tone: 'info' });
    expect(useFeedback.getState().toasts.map((t) => t.message)).toEqual(['e1', 'e2', 'e3']);
  });

  it('errText survives cyclic causes without throwing', () => {
    const inner = new Error('inner');
    (inner as Error & { cause?: unknown }).cause = inner;
    const outer = new Error('outer', { cause: inner });
    expect(() => notifyError(outer)).not.toThrow();
    const msgs = useFeedback.getState().toasts.map((t) => t.message);
    expect(msgs.some((m) => m.includes('outer'))).toBe(true);
    // Intermediate causes must actually be walked (a discarding walk that
    // kept only the outermost message would pass the assertions above).
    const msg = msgs.find((m) => m.includes('outer')) ?? '';
    expect(msg).toContain('inner');
    expect(msg).toContain('circular');
  });

  it('errText truncates very long cause chains', () => {
    let err: Error = new Error('level-30');
    for (let i = 29; i >= 0; i -= 1) {
      err = new Error(`level-${i}`, { cause: err });
    }
    notifyError(err);
    const msg = useFeedback.getState().toasts[0]?.message ?? '';
    expect(msg).toContain('level-0');
    // Depth cap is 5 entries (levels 0-4): level-4 present, level-5 absent
    // (pins the exact truncation point, not just "eventually stops").
    expect(msg).toContain('level-4');
    expect(msg).not.toContain('level-5');
    expect(msg).not.toContain('level-30');
  });

  it('superseded confirm resolves false; clearAll resolves false and clears toasts', async () => {
    const first = useFeedback.getState().ask({ title: 'One', confirmLabel: 'OK' });
    const second = useFeedback.getState().ask({ title: 'Two', confirmLabel: 'OK' });
    await expect(first).resolves.toBe(false);
    useFeedback.getState().push({ message: 'x', tone: 'info' });
    useFeedback.getState().clearAll();
    await expect(second).resolves.toBe(false);
    expect(useFeedback.getState().toasts).toEqual([]);
    expect(useFeedback.getState().confirm).toBeNull();
  });
});
