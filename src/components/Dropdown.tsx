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
  const menu = useRef<HTMLUListElement>(null);
  const optionRefs = useRef<Array<HTMLLIElement | null>>([]);
  const [open, setOpen] = useState(false);
  const [active, setActive] = useState(0);
  const [position, setPosition] = useState<CSSProperties>({});
  const selected = options.findIndex(([key]) => key === value);
  // Clamp the highlight into range whenever options shrink (or reorder):
  // aria-activedescendant and Enter must never target a stale index.
  const activeSafe = Math.min(active, Math.max(0, options.length - 1));
  useEffect(() => {
    setActive((cur) => Math.min(cur, Math.max(0, options.length - 1)));
  }, [options.length]);

  // Close any open portaled menu when switching tabs so hidden views never keep portals visible
  // or swallow Escape key events.
  useEffect(() => {
    setOpen(false);
  }, [activeNav]);

  useEffect(() => {
    if (disabled || options.length === 0) setOpen(false);
  }, [disabled, options.length]);

  useEffect(() => {
    if (!open) return;
    optionRefs.current[activeSafe]?.scrollIntoView({ block: 'nearest' });
  }, [open, activeSafe]);

  const choose = (index: number) => {
    if (disabled) return;
    const option = options[index];
    if (option && option[0] !== value) onChange(option[0]);
    setOpen(false);
    trigger.current?.focus();
  };

  useLayoutEffect(() => {
    if (!open) return;
    const place = () => {
      const rect = trigger.current?.getBoundingClientRect();
      if (!rect) return;
      const inset = 8;
      const gap = 5;
      const below = window.innerHeight - rect.bottom - inset - gap;
      const above = rect.top - inset - gap;
      const upwards = below < Math.min(options.length * 34 + 12, 240) && above > below;
      const width = Math.min(window.innerWidth - 2 * inset, Math.max(150, rect.width));
      setPosition({
        left: Math.max(inset, Math.min(rect.left, window.innerWidth - width - inset)),
        width,
        maxHeight: Math.max(0, Math.min(256, upwards ? above : below)),
        ...(upwards
          ? { bottom: window.innerHeight - rect.top + gap }
          : { top: rect.bottom + gap }),
      });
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
    return () => {
      window.removeEventListener('resize', place);
      window.removeEventListener('scroll', place, true);
      ro?.disconnect();
    };
  }, [open, options.length]);

  useEffect(() => {
    if (!open) return;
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
  }, [open]);

  const onKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
    const last = options.length - 1;
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const step = event.key === 'ArrowDown' ? 1 : -1;
      setActive(open ? Math.min(last, Math.max(0, active + step)) : Math.max(0, selected));
      setOpen(true);
    } else if (open && event.key === 'Home') {
      event.preventDefault();
      setActive(0);
    } else if (open && event.key === 'End') {
      event.preventDefault();
      setActive(last);
    } else if (open && (event.key === 'Enter' || event.key === ' ')) {
      event.preventDefault();
      choose(activeSafe);
    } else if (open && event.key === 'Tab') {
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
        aria-activedescendant={open ? `${id}-opt-${activeSafe}` : undefined}
        aria-expanded={open}
        aria-controls={open ? id : undefined}
        disabled={disabled || options.length === 0}
        onClick={() => {
          setActive(Math.max(0, selected));
          setOpen(!open);
        }}
        onKeyDown={onKeyDown}
      >
        <span>{options[selected]?.[1] ?? placeholder}</span>
        <ChevronDown size={14} aria-hidden="true" />
      </button>
      {open &&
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
                onMouseEnter={() => setActive(index)}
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
