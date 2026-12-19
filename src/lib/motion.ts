// Shared motion helpers for styling/codex-dark/motion.css. Apps keep this at src/lib/motion.ts.
//
// installMotion() once per window (main.tsx, tray-main.tsx, toast windows):
// - pauses every looping animation while the window is hidden (html.app-hidden),
// - replays the mini view's entrance each time the popover is shown,
// - fades images in once they have loaded (opt out per image with data-no-fade,
//   or per window with { imageFade: false }),
// - slides the highlight of every .segmented-control to the chosen option.
// Everything here moves only opacity and transform, and motion.css turns it off when
// the system asks for reduced motion.
import { useEffect, useRef, useState } from 'react';

export const MOTION_FAST_MS = 120;
export const MOTION_NORMAL_MS = 180;

const prefersReducedMotion = () =>
  typeof window !== 'undefined' &&
  typeof window.matchMedia === 'function' &&
  window.matchMedia('(prefers-reduced-motion: reduce)').matches;

// ---- images ------------------------------------------------------------------

function prepareImage(img: HTMLImageElement) {
  if (img.dataset.noFade !== undefined || img.classList.contains('img-fade')) return;
  if (img.complete && img.naturalWidth > 0) return;
  img.classList.add('img-fade');
  const done = () => img.classList.add('img-ready');
  img.addEventListener('load', done, { once: true });
  img.addEventListener('error', done, { once: true });
  // A source that never answers still shows its box after a while.
  window.setTimeout(done, 4000);
}

function prepareImagesIn(node: Node) {
  if (node instanceof HTMLImageElement) prepareImage(node);
  else if (node instanceof Element) node.querySelectorAll('img').forEach(prepareImage);
}

// ---- sliding highlight for segmented controls -------------------------------

const PRESSED = '[aria-pressed="true"], [aria-checked="true"], [aria-selected="true"], .is-active';

function placeIndicator(control: HTMLElement) {
  const pressed = control.querySelector<HTMLElement>(
    `:scope > ${PRESSED.split(', ').join(', :scope > ')}`,
  );
  if (!pressed || pressed.offsetWidth === 0) {
    control.classList.remove('has-indicator');
    return;
  }
  control.style.setProperty('--seg-x', `${pressed.offsetLeft}px`);
  control.style.setProperty('--seg-y', `${pressed.offsetTop}px`);
  control.style.setProperty('--seg-w', `${pressed.offsetWidth}px`);
  control.style.setProperty('--seg-h', `${pressed.offsetHeight}px`);
  if (!control.classList.contains('has-indicator')) {
    control.classList.add('has-indicator');
    // Turn the glide on after the first placement, so it never sweeps in from the left.
    requestAnimationFrame(() => control.classList.add('indicator-ready'));
  }
}

let segmentFrame = 0;
function placeAllIndicators() {
  if (segmentFrame) return;
  segmentFrame = requestAnimationFrame(() => {
    segmentFrame = 0;
    document.querySelectorAll<HTMLElement>('.segmented-control').forEach(placeIndicator);
  });
}

// ---- install -------------------------------------------------------------------

let installed = false;

export function installMotion(options: { imageFade?: boolean } = {}): void {
  if (installed || typeof document === 'undefined') return;
  installed = true;
  const imageFade = options.imageFade ?? true;
  const root = document.documentElement;

  const onVisibility = () => {
    const hidden = document.visibilityState === 'hidden';
    root.classList.toggle('app-hidden', hidden);
    if (!hidden) {
      document.querySelectorAll<HTMLElement>('.mini-view').forEach((view) => {
        view.classList.remove('is-entering');
        void view.offsetWidth; // restart the entrance
        view.classList.add('is-entering');
      });
      placeAllIndicators();
    }
  };
  document.addEventListener('visibilitychange', onVisibility);
  onVisibility();

  const observer = new MutationObserver((records) => {
    let segmentsChanged = false;
    for (const record of records) {
      if (record.type === 'attributes') {
        segmentsChanged = true;
        continue;
      }
      if (imageFade && !prefersReducedMotion()) record.addedNodes.forEach(prepareImagesIn);
      segmentsChanged = true;
    }
    if (segmentsChanged) placeAllIndicators();
  });
  const start = () => {
    observer.observe(document.body, {
      childList: true,
      subtree: true,
      attributes: true,
      attributeFilter: ['aria-pressed', 'aria-checked', 'aria-selected'],
    });
    placeAllIndicators();
  };
  if (document.body) start();
  else document.addEventListener('DOMContentLoaded', start, { once: true });
  window.addEventListener('resize', placeAllIndicators);
}

// ---- React helpers -------------------------------------------------------------

export interface Presence<T> {
  item: T;
  leaving: boolean;
}

/**
 * Keeps items that just left the list for `ms`, marked `leaving`, so they can fade out
 * (class `is-leaving`) instead of vanishing. Order follows the current list, with leaving
 * items kept near where they were.
 */
export function useLeaving<T>(
  items: readonly T[],
  key: (item: T) => string | number,
  ms = MOTION_FAST_MS,
): Presence<T>[] {
  const [leaving, setLeaving] = useState<Map<string | number, { item: T; index: number }>>(
    () => new Map(),
  );
  const previous = useRef<readonly T[]>(items);
  const timers = useRef<number[]>([]);
  useEffect(() => () => timers.current.forEach((t) => window.clearTimeout(t)), []);

  useEffect(() => {
    const now = new Set(items.map(key));
    const gone = new Map<string | number, { item: T; index: number }>();
    previous.current.forEach((item, index) => {
      const k = key(item);
      if (!now.has(k)) gone.set(k, { item, index });
    });
    previous.current = items;
    if (gone.size === 0 || prefersReducedMotion()) return;
    setLeaving((current) => new Map([...current, ...gone]));
    const timer = window.setTimeout(() => {
      timers.current = timers.current.filter((t) => t !== timer);
      setLeaving((current) => {
        const next = new Map(current);
        gone.forEach((_, k) => next.delete(k));
        return next;
      });
    }, ms);
    timers.current.push(timer);
    // `key` is expected to stay the same for the life of the list.
  }, [items, ms]);

  const result: Presence<T>[] = items.map((item) => ({ item, leaving: false }));
  const present = new Set(items.map(key));
  [...leaving.entries()]
    .filter(([k]) => !present.has(k))
    .sort((a, b) => a[1].index - b[1].index)
    .forEach(([, { item, index }]) => {
      result.splice(Math.min(index, result.length), 0, { item, leaving: true });
    });
  return result;
}

/** `[done, flash]`: call flash() after a copy or save; `done` stays true for `ms`. */
export function useDoneFlash(ms = 1400): [boolean, () => void] {
  const [done, setDone] = useState(false);
  const timer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(timer.current), []);
  const flash = () => {
    setDone(true);
    window.clearTimeout(timer.current);
    timer.current = window.setTimeout(() => setDone(false), ms);
  };
  return [done, flash];
}
