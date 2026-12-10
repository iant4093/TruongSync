import { useEffect, useId, useLayoutEffect, useRef, useState } from 'react';
import type { CSSProperties, KeyboardEvent } from 'react';
import { createPortal } from 'react-dom';
import { Check, ChevronDown } from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { useSyncStore } from '../store/useSyncStore';

type Option<T> = readonly [value: T, label: string];

export function Dropdown<T extends string | number>({
  label,
  value,
  options,
  onChange,
  placeholder = 'Select…',
  className = '',
  disabled = false,
}: {
  label: string;
  value: T;
  options: ReadonlyArray<Option<T>>;
  onChange: (value: T) => void;
  placeholder?: string;
  className?: string;
  disabled?: boolean;
}) {
  const id = useId();
  const triggerId = `${id}-trigger`;
  const activeNav = useSyncStore((s) => s.activeNav);
  const trigger = useRef<HTMLButtonElement>(null);
  const lastPosSig = useRef('');
  const menu = useRef<HTMLUListElement>(null);
  const optionRefs = useRef<Array<HTMLLIElement | null>>([]);
  const [open, setOpen] = useState(false);
  // Highlight tracked by option KEY, not index: same-length reorders (async
  // option lists) must not retarget highlight/Enter to the new occupant of
  // a stale index.
  const [activeKey, setActiveKey] = useState<T | null>(null);
  const [position, setPosition] = useState<CSSProperties>({});
  const selected = options.findIndex(([key]) => key === value);
  const activeIdxRaw =
    activeKey === null ? -1 : options.findIndex(([key]) => key === activeKey);
  const activeSafe =
    activeIdxRaw >= 0
      ? activeIdxRaw
      : Math.max(0, Math.min(selected >= 0 ? selected : 0, Math.max(0, options.length - 1)));
  const effectiveOpen = open && !disabled && options.length > 0;

  // Close any open portaled menu when switching tabs so hidden views never keep portals visible
  // or swallow Escape key events.
  useEffect(() => {
    setOpen(false);
  }, [activeNav]);

  useEffect(() => {
    if (disabled || options.length === 0) setOpen(false);
  }, [disabled, options.length]);

  useEffect(() => {
    if (!effectiveOpen) return;
    const el = optionRefs.current[activeSafe];
    if (el && typeof el.scrollIntoView === 'function') {
      el.scrollIntoView({ block: 'nearest' });
    }
  }, [effectiveOpen, activeSafe]);

  const choose = (index: number) => {
    if (disabled) return;
    const option = options[index];
    if (option && option[0] !== value) onChange(option[0]);
    setOpen(false);
    trigger.current?.focus();
  };

  useLayoutEffect(() => {
    if (!effectiveOpen) return;
    const place = () => {
      const rect = trigger.current?.getBoundingClientRect();
      if (!rect) return;
      const inset = 8;
      const gap = 5;
      const below = window.innerHeight - rect.bottom - inset - gap;
      const above = rect.top - inset - gap;
      const upwards = below < Math.min(options.length * 34 + 12, 240) && above > below;
      const width = Math.min(window.innerWidth - 2 * inset, Math.max(150, rect.width));
      const next: CSSProperties = {
        left: Math.max(inset, Math.min(rect.left, window.innerWidth - width - inset)),
        width,
        maxHeight: Math.max(0, Math.min(256, upwards ? above : below)),
        ...(upwards
          ? { bottom: window.innerHeight - rect.top + gap }
          : { top: rect.bottom + gap }),
      };
      const sig = JSON.stringify(next);
      if (sig !== lastPosSig.current) {
        lastPosSig.current = sig;
        setPosition(next);
      }
    };
    place();
    window.addEventListener('resize', place);
    window.addEventListener('scroll', place, true);
    // Trigger resized/moved without window scroll/resize (panel layout
    // shifts): re-place on trigger size changes too.
    const ro =
      typeof ResizeObserver !== 'undefined' && trigger.current
        ? new ResizeObserver(() => place())
        : null;
    if (ro && trigger.current) ro.observe(trigger.current);
    // Pure translation (layout shift/transform, no scroll/resize/size
    // change) is invisible to both: poll rects per frame while open and
    // re-place only on change (sig-guarded above).
    let raf = 0;
    const tick = () => {
      place();
      raf = requestAnimationFrame(tick);
    };
    raf = requestAnimationFrame(tick);
    return () => {
      cancelAnimationFrame(raf);
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', place, true);
      ro?.disconnect();
    };
  }, [effectiveOpen, options.length]);

  useEffect(() => {
    if (!effectiveOpen) return;
    const layer = pushEscapeLayer();
    const dismiss = (event: Event) => {
      if (
        event.target instanceof Node &&
        !trigger.current?.contains(event.target) &&
        !menu.current?.contains(event.target)
      ) {
        setOpen(false);
      }
    };
    const onDocKeyDown = (event: globalThis.KeyboardEvent) => {
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        setOpen(false);
        trigger.current?.focus();
      }
    };
    document.addEventListener('pointerdown', dismiss);
    document.addEventListener('keydown', onDocKeyDown);
    return () => {
      document.removeEventListener('pointerdown', dismiss);
      document.removeEventListener('keydown', onDocKeyDown);
      popEscapeLayer(layer);
    };
  }, [effectiveOpen]);

  const onKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    const last = options.length - 1;
    // Held Enter/Space repeats must not toggle back open (native button
    // activation on the unprevented repeat keydown) after a selection
    // closes the menu; Arrow-key repeats stay intentional.
    if (event.repeat && (event.key === 'Enter' || event.key === ' ')) {
      event.preventDefault();
      return;
    }
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const step = event.key === 'ArrowDown' ? 1 : -1;
      // Closed with no selection in options: virtual base so ArrowDown
      // lands on the FIRST option and ArrowUp on the LAST (mirrors the
      // click-open highlight), instead of skipping one.
      const base = effectiveOpen
        ? activeSafe
        : selected >= 0
          ? selected
          : step > 0
            ? -1
            : options.length;
      const next = Math.min(last, Math.max(0, base + step));
      const opt = options[next];
      if (opt) setActiveKey(opt[0]);
      setOpen(true);
    } else if (effectiveOpen && event.key === 'Home') {
      event.preventDefault();
      const opt = options[0];
      if (opt) setActiveKey(opt[0]);
    } else if (effectiveOpen && event.key === 'End') {
      event.preventDefault();
      const opt = options[last];
      if (opt) setActiveKey(opt[0]);
    } else if (effectiveOpen && (event.key === 'Enter' || event.key === ' ')) {
      event.preventDefault();
      choose(activeSafe);
    } else if (effectiveOpen && event.key === 'Tab') {
      setOpen(false);
    }
  };

  return (
    <div className={`dropdown ${className}`}>
      <button
        ref={trigger}
        id={triggerId}
        type="button"
        className="button dropdown-trigger"
        role="combobox"
        aria-label={label}
        aria-haspopup="listbox"
        aria-activedescendant={effectiveOpen ? `${id}-opt-${activeSafe}` : undefined}
        aria-expanded={effectiveOpen}
        aria-controls={effectiveOpen ? id : undefined}
        disabled={disabled || options.length === 0}
        onClick={() => {
          const opt = options[Math.max(0, selected)];
          setActiveKey(opt ? opt[0] : null);
          setOpen(!open);
        }}
        onKeyDown={onKeyDown}
      >
        <span>{options[selected]?.[1] ?? placeholder}</span>
        <ChevronDown size={14} aria-hidden="true" />
      </button>
      {effectiveOpen &&
        createPortal(
          <ul ref={menu} id={id} role="listbox" aria-label={label} className="dropdown-menu" style={position}>
            {options.map(([key, text], index) => (
              <li
                key={String(key)}
                id={`${id}-opt-${index}`}
                ref={(el) => {
                  optionRefs.current[index] = el;
                }}
                role="option"
                aria-selected={key === value}
                className={index === activeSafe ? 'is-highlighted' : undefined}
                onMouseEnter={() => setActiveKey(key)}
                onMouseDown={(e) => e.preventDefault()}
                onClick={() => choose(index)}
              >
                <span>{text}</span>
                {key === value && <Check size={14} aria-hidden="true" />}
              </li>
            ))}
          </ul>,
          document.body,
        )}
    </div>
  );
}
