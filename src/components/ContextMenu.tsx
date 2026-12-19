// The app's own right-click menu, replacing the web view's (Reload, Back, Print, Inspect): Cut,
// Copy, Paste and Select all in text fields, Copy on selected text, then the app's own items.
// Mount <ContextMenuHost /> once per window. Without it, appShell.ts still blocks the web view's
// menu outside text fields. Apps keep it at src/components/ContextMenu.tsx.
//
//   <ContextMenuHost
//     appItems={(target) => [{ label: 'Settings', icon: <Settings size={14} />, run: openSettings }]}
//     onError={(err, title) => toast.error(err, title)}
//   />
import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { ClipboardPaste, Copy, Scissors, TextSelect } from 'lucide-react';
import { popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';

export interface ContextMenuItem {
  label: string;
  icon?: React.ReactNode;
  run: () => void | Promise<void>;
  disabled?: boolean;
}

type Editable = HTMLInputElement | HTMLTextAreaElement;

const TEXT_INPUT_TYPES = new Set([
  'text',
  'search',
  'url',
  'email',
  'tel',
  'password',
  'number',
  '',
]);

/** The text field the click landed in, if any. */
export function editableTarget(target: EventTarget | null): Editable | null {
  if (target instanceof HTMLTextAreaElement) return target;
  if (target instanceof HTMLInputElement && TEXT_INPUT_TYPES.has(target.type)) return target;
  return null;
}

function hasSelection(field: Editable): boolean {
  try {
    return (field.selectionStart ?? 0) !== (field.selectionEnd ?? 0);
  } catch {
    return false; // number inputs have no selection API
  }
}

/** Replaces the field's selection with `text` the way typing would (React sees the change). */
function insertText(field: Editable, text: string) {
  field.focus();
  if (!document.execCommand('insertText', false, text)) {
    const start = field.selectionStart ?? field.value.length;
    const end = field.selectionEnd ?? start;
    field.setRangeText(text, start, end, 'end');
    field.dispatchEvent(new Event('input', { bubbles: true }));
  }
}

/** The text-editing items for a right-click on `target`. */
export function editItems(
  target: EventTarget | null,
  onError?: (err: unknown, title: string) => void,
): ContextMenuItem[] {
  const field = editableTarget(target);
  if (field) {
    const readOnly = field.readOnly || field.disabled;
    const some = hasSelection(field);
    const secret = field.type === 'password';
    return [
      {
        label: 'Cut',
        icon: <Scissors size={14} />,
        disabled: readOnly || !some || secret,
        run: () => {
          field.focus();
          document.execCommand('cut');
        },
      },
      {
        label: 'Copy',
        icon: <Copy size={14} />,
        disabled: !some || secret,
        run: () => {
          field.focus();
          document.execCommand('copy');
        },
      },
      {
        label: 'Paste',
        icon: <ClipboardPaste size={14} />,
        disabled: readOnly,
        run: async () => {
          try {
            insertText(field, await navigator.clipboard.readText());
          } catch (err) {
            onError?.(err, 'Could not paste');
          }
        },
      },
      {
        label: 'Select all',
        icon: <TextSelect size={14} />,
        run: () => {
          field.focus();
          field.select();
        },
      },
    ];
  }
  const selected = window.getSelection()?.toString() ?? '';
  if (!selected.trim()) return [];
  return [
    {
      label: 'Copy',
      icon: <Copy size={14} />,
      run: () => {
        navigator.clipboard.writeText(selected).catch((err) => onError?.(err, 'Could not copy'));
      },
    },
  ];
}

export const ContextMenuHost: React.FC<{
  /** The app's own items for this click (after a line, below the editing items). */
  appItems?: (target: EventTarget | null) => ContextMenuItem[];
  onError?: (err: unknown, title: string) => void;
}> = ({ appItems, onError }) => {
  const [menu, setMenu] = useState<{
    x: number;
    y: number;
    items: ContextMenuItem[];
    split: number;
  } | null>(null);
  const [highlight, setHighlight] = useState(-1);
  const listRef = useRef<HTMLUListElement>(null);
  const close = useCallback(() => setMenu(null), []);

  useEffect(() => {
    const onContextMenu = (event: MouseEvent) => {
      // A part of the page with its own menu handled the click already.
      if (event.defaultPrevented) return;
      event.preventDefault();
      const edit = editItems(event.target, onError);
      const own = appItems?.(event.target) ?? [];
      const items = [...edit, ...own];
      if (items.length === 0) return;
      setHighlight(-1);
      setMenu({ x: event.clientX, y: event.clientY, items, split: edit.length });
    };
    document.addEventListener('contextmenu', onContextMenu);
    return () => document.removeEventListener('contextmenu', onContextMenu);
  }, [appItems, onError]);

  // Keep the menu inside the window.
  useLayoutEffect(() => {
    const list = listRef.current;
    if (!menu || !list) return;
    const rect = list.getBoundingClientRect();
    list.style.left = `${Math.max(4, Math.min(menu.x, window.innerWidth - rect.width - 4))}px`;
    list.style.top = `${Math.max(4, Math.min(menu.y, window.innerHeight - rect.height - 4))}px`;
    list.focus();
  }, [menu]);

  useEffect(() => {
    if (!menu) return;
    // While the menu is open it is the top Escape layer, so Escape closes only the menu.
    const layer = pushEscapeLayer();
    const onPointer = (event: PointerEvent) => {
      if (!listRef.current?.contains(event.target as Node)) close();
    };
    window.addEventListener('pointerdown', onPointer, true);
    window.addEventListener('blur', close);
    window.addEventListener('resize', close);
    document.addEventListener('scroll', close, true);
    return () => {
      window.removeEventListener('pointerdown', onPointer, true);
      window.removeEventListener('blur', close);
      window.removeEventListener('resize', close);
      document.removeEventListener('scroll', close, true);
      popEscapeLayer(layer);
    };
  }, [menu, close]);

  if (!menu) return null;
  const enabled = menu.items.map((item, i) => (item.disabled ? -1 : i)).filter((i) => i >= 0);
  const run = (item: ContextMenuItem) => {
    if (item.disabled) return;
    close();
    void Promise.resolve(item.run()).catch((err) =>
      onError?.(err, `Could not ${item.label.toLowerCase()}`),
    );
  };
  const onKeyDown = (event: React.KeyboardEvent) => {
    // Keys the menu uses stop here, so a viewer or dialog behind it doesn't react too.
    if (['Escape', 'ArrowDown', 'ArrowUp', 'Enter', ' '].includes(event.key))
      event.stopPropagation();
    if (event.key === 'Escape') {
      event.preventDefault();
      close();
      return;
    }
    if (event.key === 'ArrowDown' || event.key === 'ArrowUp') {
      event.preventDefault();
      const at = enabled.indexOf(highlight);
      const step = event.key === 'ArrowDown' ? 1 : -1;
      setHighlight(enabled[(at + step + enabled.length) % enabled.length] ?? -1);
    }
    if ((event.key === 'Enter' || event.key === ' ') && highlight >= 0) {
      event.preventDefault();
      run(menu.items[highlight]);
    }
  };
  return (
    <ul
      ref={listRef}
      role="menu"
      aria-label="Context menu"
      tabIndex={-1}
      className="dropdown-menu context-menu"
      style={{ left: menu.x, top: menu.y }}
      onKeyDown={onKeyDown}
    >
      {menu.items.map((item, i) => (
        <React.Fragment key={`${i}-${item.label}`}>
          {i === menu.split && i > 0 && <li role="separator" className="context-menu-separator" />}
          <li
            role="menuitem"
            aria-disabled={item.disabled || undefined}
            className={`${i === highlight ? 'is-highlighted' : ''}${item.disabled ? ' is-disabled' : ''}`}
            onMouseEnter={() => setHighlight(item.disabled ? -1 : i)}
            onClick={() => run(item)}
          >
            <span className="context-menu-label">
              {item.icon}
              {item.label}
            </span>
          </li>
        </React.Fragment>
      ))}
    </ul>
  );
};
