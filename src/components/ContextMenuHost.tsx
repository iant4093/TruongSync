import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import {
  Activity,
  ClipboardPaste,
  Cloud,
  Copy,
  Eye,
  HardDrive,
  HardDriveDownload,
  MapPin,
  RefreshCw,
  Scissors,
  Settings,
} from 'lucide-react';
import { isTopEscapeLayer, popEscapeLayer, pushEscapeLayer } from '../lib/escapeStack';
import { api } from '../lib/tauri';
import { notifyError, notifySuccess } from '../store/feedback';
import { useSyncStore } from '../store/useSyncStore';
import { EjectIcon } from './ui';

interface ContextMenuItem {
  id: string;
  label: string;
  icon?: React.ReactNode;
  danger?: boolean;
  disabled?: boolean;
  dividerBefore?: boolean;
  onSelect: () => void | Promise<unknown>;
}

interface MenuState {
  x: number;
  y: number;
  items: ContextMenuItem[];
}

function isEditableElement(el: Element | null): el is HTMLInputElement | HTMLTextAreaElement {
  if (!el) return false;
  if (el instanceof HTMLTextAreaElement) return true;
  if (el instanceof HTMLInputElement) {
    // email/number excluded: selectionStart is null there (Copy/Cut would
    // permanently disable) and programmatic value sets sanitize invalid
    // floats to '' (paste would wipe the field). Native Ctrl+V/A work.
    const t = el.type.toLowerCase();
    return ['text', 'search', 'url', 'tel', 'password'].includes(t);
  }
  return false;
}

async function writeClipboard(text: string): Promise<void> {
  if (!text) return;
  try {
    await navigator.clipboard.writeText(text);
    return;
  } catch {
    const prevFocused =
      document.activeElement instanceof HTMLElement ? document.activeElement : null;
    const ta = document.createElement('textarea');
    ta.value = text;
    ta.style.position = 'fixed';
    ta.style.top = '0';
    ta.style.left = '0';
    ta.style.opacity = '0';
    try {
      document.body.appendChild(ta);
      ta.select();
      const ok = document.execCommand('copy');
      if (!ok) throw new Error('Clipboard copy failed');
    } finally {
      // Always remove the helper and restore focus (appending/selecting a
      // textarea otherwise steals focus even when execCommand throws).
      ta.remove();
      if (prevFocused && prevFocused.isConnected) prevFocused.focus();
    }
  }
}

interface SelectionSnapshot {
  start: number;
  end: number;
  text: string;
}

function snapshotSelection(
  el: HTMLInputElement | HTMLTextAreaElement,
): SelectionSnapshot {
  const start = el.selectionStart ?? 0;
  const end = el.selectionEnd ?? start;
  return { start, end, text: el.value.slice(start, end) };
}

// True only when the live selection/value still match the snapshot exactly:
// Cut/Paste await the clipboard in between, and the user may have changed
// the selection meanwhile — applying then would delete/insert at the WRONG
// range (caret theft / wrong-text deletion).
function selectionUnchanged(
  el: HTMLInputElement | HTMLTextAreaElement,
  snap: SelectionSnapshot,
): boolean {
  if (!el.isConnected || el.disabled || el.readOnly) return false;
  if ((el.selectionStart ?? -1) !== snap.start || (el.selectionEnd ?? -1) !== snap.end) {
    return false;
  }
  return el.value.slice(snap.start, snap.end) === snap.text;
}

function replaceRange(
  el: HTMLInputElement | HTMLTextAreaElement,
  start: number,
  end: number,
  text: string,
) {
  if (!el.isConnected || el.disabled || el.readOnly) return;
  el.focus();
  const next = el.value.slice(0, start) + text + el.value.slice(end);
  const proto =
    el instanceof HTMLTextAreaElement
      ? HTMLTextAreaElement.prototype
      : HTMLInputElement.prototype;
  const setter = Object.getOwnPropertyDescriptor(proto, 'value')?.set;
  if (setter) {
    setter.call(el, next);
  } else {
    el.value = next;
  }
  el.dispatchEvent(new Event('input', { bubbles: true }));
  const caret = start + text.length;
  try {
    el.setSelectionRange(caret, caret);
  } catch {
    // ignore for input types that disallow selectionRange
  }
}

export const ContextMenuHost: React.FC = () => {
  const [menu, setMenu] = useState<MenuState | null>(null);
  // Offscreen sentinel while measuring: a stale pos from the previous menu
  // would clamp the new menu's intrinsic width against a viewport edge.
  const [pos, setPos] = useState<{ left: number; top: number }>({
    left: -9999,
    top: -9999,
  });
  const menuRef = useRef<HTMLDivElement>(null);
  // Focus management: remember what had focus before the menu opened so
  // close can restore it (keyboard users must land back where they were).
  const prevFocusRef = useRef<HTMLElement | null>(null);
  const menuWasOpenRef = useRef(false);

  const close = useCallback(() => {
    setMenu(null);
    setPos({ left: -9999, top: -9999 });
  }, []);

  // Every open path resets to the offscreen sentinel first (keyboard/
  // synthetic contextmenu replacements have no preceding mousedown close):
  // the layout effect then measures intrinsic size before clamping.
  const openMenu = useCallback((x: number, y: number, items: ContextMenuItem[]) => {
    setPos({ left: -9999, top: -9999 });
    setMenu({ x, y, items });
  }, []);

  const editableRef = useRef<HTMLInputElement | HTMLTextAreaElement | null>(null);

  useEffect(() => {
    const onContextMenu = (event: MouseEvent) => {
      const target = event.target instanceof Element ? event.target : null;
      // Right-clicking the open menu itself must not replace it with the
      // general-nav menu.
      if (target && menuRef.current?.contains(target)) {
        event.preventDefault();
        return;
      }
      event.preventDefault();
      const store = useSyncStore.getState();
      const items: ContextMenuItem[] = [];

      // 1) Editable text input / textarea
      const editable = isEditableElement(target) ? target : null;
      if (editable) {
        const selStart = editable.selectionStart ?? 0;
        const selEnd = editable.selectionEnd ?? 0;
        const selected = editable.value.slice(selStart, selEnd);
        const canEdit = !editable.disabled && !editable.readOnly;

        // Re-read the LIVE selection at click time: the selection may have
        // changed while the menu was open, and Cut must copy exactly the
        // text it deletes.
        const liveSelected = () =>
          editable.value.slice(editable.selectionStart ?? 0, editable.selectionEnd ?? 0);
        if (canEdit) {
          items.push({
            id: 'cut',
            label: 'Cut',
            icon: <Scissors size={13} />,
            disabled: !selected,
            onSelect: async () => {
              const snap = snapshotSelection(editable);
              if (!snap.text) return;
              await writeClipboard(snap.text);
              // Re-verify after the await: apply only if the selection and
              // value are still exactly what was copied.
              if (!selectionUnchanged(editable, snap)) return;
              replaceRange(editable, snap.start, snap.end, '');
            },
          });
        }
        items.push({
          id: 'copy',
          label: 'Copy',
          icon: <Copy size={13} />,
          disabled: !selected,
          onSelect: async () => {
            const text = liveSelected();
            if (text) await writeClipboard(text);
          },
        });
        if (canEdit) {
          items.push({
            id: 'paste',
            label: 'Paste',
            icon: <ClipboardPaste size={13} />,
            onSelect: async () => {
              // Snapshot BEFORE the await and re-verify after: the selection
              // may have moved while the clipboard read was in flight.
              const snap = snapshotSelection(editable);
              try {
                const clip = await navigator.clipboard.readText();
                if (!clip) return;
                if (!selectionUnchanged(editable, snap)) return;
                replaceRange(editable, snap.start, snap.end, clip);
              } catch {
                notifyError('Clipboard paste unavailable — use Ctrl+V / Cmd+V.');
              }
            },
          });
        }
        items.push({
          id: 'select-all',
          label: 'Select All',
          dividerBefore: true,
          disabled: editable.value.length === 0,
          onSelect: () => {
            editable.focus();
            editable.select();
          },
        });
        editableRef.current = editable;
        openMenu(event.clientX, event.clientY, items);
        return;
      }

      // 2) Highlighted text selection anywhere else
      const selectionText = window.getSelection?.()?.toString().trim() ?? '';
      if (selectionText) {
        items.push({
          id: 'copy-selection',
          label: 'Copy',
          icon: <Copy size={13} />,
          onSelect: async () => {
            // Live UNTRIMMED read at click time (the open-time snapshot may
            // be stale/trimmed); trim only gates whether the item shows.
            const live = window.getSelection?.()?.toString() ?? '';
            if (live) await writeClipboard(live);
          },
        });
      }

      // 3) Volume / SD Card / Connected Drive card
      const volEl = target?.closest<HTMLElement>('[data-context-volume-path]');
      const volPath = volEl?.dataset.contextVolumePath;
      const volLabel = volEl?.dataset.contextVolumeLabel || volPath || 'Drive';
      if (volPath) {
        const scanActiveNow = () => {
          const st = useSyncStore.getState();
          return st.cardScanning || Object.keys(st.activeJobs).length > 0;
        };
        const anyJobRunning = scanActiveNow();
        items.push({
          id: 'scan-volume',
          label: `Scan "${volLabel}"`,
          icon: <HardDriveDownload size={13} />,
          dividerBefore: items.length > 0,
          disabled: anyJobRunning,
          onSelect: () => {
            if (scanActiveNow()) {
              notifyError(
                new Error('A scan or job is already running; wait for it to finish.'),
                'Cannot scan now',
              );
              return;
            }
            store.setActiveNav('import');
            store.enqueuePendingAutoImportPath(volPath);
          },
        });
        items.push({
          id: 'eject-volume',
          label: `Safely Eject "${volLabel}"`,
          icon: <EjectIcon size={13} />,
          disabled: anyJobRunning,
          onSelect: async () => {
            if (scanActiveNow()) {
              notifyError(
                new Error('A scan or job is running; wait for it to finish before ejecting.'),
                'Cannot eject now',
              );
              return;
            }
            try {
              await api.ejectVolume(volPath);
              notifySuccess(`Safely ejected "${volLabel}".`);
              await store.refreshVolumes();
            } catch (err) {
              notifyError(err, `Failed to eject "${volLabel}"`);
            }
          },
        });
        items.push({
          id: 'copy-volume-path',
          label: 'Copy Drive Path',
          icon: <Copy size={13} />,
          dividerBefore: true,
          onSelect: async () => {
            await writeClipboard(volPath);
          },
        });
        items.push({
          id: 'refresh-volumes',
          label: 'Refresh Drives',
          icon: <RefreshCw size={13} />,
          onSelect: () => store.refreshVolumes(),
        });
        editableRef.current = null;
        openMenu(event.clientX, event.clientY, items);
        return;
      }

      // 4) Activity job row
      const jobEl = target?.closest<HTMLElement>('[data-context-job-id]');
      const jobId = jobEl?.dataset.contextJobId;
      const jobTitle = jobEl?.dataset.contextJobTitle;
      if (jobId) {
        items.push({
          id: 'open-job-details',
          label: 'View Run Details',
          icon: <Eye size={13} />,
          dividerBefore: items.length > 0,
          onSelect: () => store.setInspectorJobId(jobId),
        });
        if (jobTitle) {
          items.push({
            id: 'copy-job-title',
            label: 'Copy Run Title',
            icon: <Copy size={13} />,
            onSelect: async () => {
              await writeClipboard(jobTitle);
            },
          });
        }
        items.push({
          id: 'refresh-activity',
          label: 'Refresh Activity',
          icon: <RefreshCw size={13} />,
          dividerBefore: true,
          onSelect: () => store.refreshJobs(),
        });
        editableRef.current = null;
        openMenu(event.clientX, event.clientY, items);
        return;
      }

      // 5) General app surface — contextual refresh + quick tab navigation
      const nav = store.activeNav;
      if (nav === 'activity') {
        items.push({
          id: 'refresh-jobs',
          label: 'Refresh Activity',
          icon: <RefreshCw size={13} />,
          dividerBefore: items.length > 0,
          onSelect: () => store.refreshJobs(),
        });
      } else if (nav === 'cloud') {
        items.push({
          id: 'refresh-cloud',
          label: 'Refresh Cloud Sync',
          icon: <RefreshCw size={13} />,
          dividerBefore: items.length > 0,
          onSelect: async () => {
            await Promise.all([store.refreshProfiles(), store.refreshTools()]);
          },
        });
      } else if (nav === 'settings') {
        items.push({
          id: 'check-updates',
          label: 'Check for Updates',
          icon: <RefreshCw size={13} />,
          dividerBefore: items.length > 0,
          onSelect: () => store.checkForUpdates(),
        });
      } else if (nav === 'geotag') {
        items.push({
          id: 'refresh-activity',
          label: 'Refresh Activity',
          icon: <RefreshCw size={13} />,
          dividerBefore: items.length > 0,
          onSelect: () => store.refreshJobs(),
        });
      } else {
        items.push({
          id: 'refresh-drives',
          label: 'Refresh Drives',
          icon: <RefreshCw size={13} />,
          dividerBefore: items.length > 0,
          onSelect: () => store.refreshVolumes(),
        });
      }

      const navEntries: Array<{
        tab: typeof nav;
        label: string;
        icon: React.ReactNode;
      }> = [
        { tab: 'import', label: 'Go to SD Card Import', icon: <HardDriveDownload size={13} /> },
        { tab: 'geotag', label: 'Go to Geotag', icon: <MapPin size={13} /> },
        { tab: 'cloud', label: 'Go to Cloud Sync', icon: <Cloud size={13} /> },
        { tab: 'backup', label: 'Go to Drive Backup', icon: <HardDrive size={13} /> },
        { tab: 'activity', label: 'Go to Activity', icon: <Activity size={13} /> },
        { tab: 'settings', label: 'Go to Settings', icon: <Settings size={13} /> },
      ];
      let addedNav = false;
      for (const entry of navEntries) {
        if (entry.tab === nav) continue;
        items.push({
          id: `nav-${entry.tab}`,
          label: entry.label,
          icon: entry.icon,
          dividerBefore: !addedNav,
          onSelect: () => store.setActiveNav(entry.tab),
        });
        addedNav = true;
      }

      editableRef.current = null;
      openMenu(event.clientX, event.clientY, items);
    };

    document.addEventListener('contextmenu', onContextMenu);
    return () => document.removeEventListener('contextmenu', onContextMenu);
  }, []);

  useLayoutEffect(() => {
    if (!menu) return;
    const el = menuRef.current;
    const pad = 8;
    const rect = el?.getBoundingClientRect();
    const w = rect?.width ?? 210;
    const h = rect?.height ?? 200;
    const left = Math.max(pad, Math.min(menu.x, window.innerWidth - w - pad));
    const top = Math.max(pad, Math.min(menu.y, window.innerHeight - h - pad));
    setPos({ left, top });
  }, [menu]);

  // Move focus INTO the menu on open (first enabled item) and restore the
  // pre-menu focus on close. Without this, Enter/Space/Arrows acted on
  // whatever sat behind the menu (role=menu contract broken).
  useEffect(() => {
    if (menu) {
      if (!menuWasOpenRef.current) {
        menuWasOpenRef.current = true;
        prevFocusRef.current =
          document.activeElement instanceof HTMLElement ? document.activeElement : null;
        menuRef.current
          ?.querySelector<HTMLButtonElement>('[role="menuitem"]:not([disabled])')
          ?.focus();
      }
    } else if (menuWasOpenRef.current) {
      menuWasOpenRef.current = false;
      const prev = prevFocusRef.current;
      prevFocusRef.current = null;
      if (prev && prev.isConnected) prev.focus();
    }
  }, [menu]);

  useEffect(() => {
    if (!menu) return;
    const layer = pushEscapeLayer();
    const onKey = (event: KeyboardEvent) => {
      if (
        event.key === 'ArrowDown' ||
        event.key === 'ArrowUp' ||
        event.key === 'Home' ||
        event.key === 'End'
      ) {
        const list = Array.from(
          menuRef.current?.querySelectorAll<HTMLButtonElement>(
            '[role="menuitem"]:not([disabled])',
          ) ?? [],
        );
        if (list.length === 0) return;
        event.preventDefault();
        event.stopPropagation();
        const idx = list.indexOf(document.activeElement as HTMLButtonElement);
        let next = 0;
        if (event.key === 'ArrowDown') next = idx < 0 ? 0 : (idx + 1) % list.length;
        else if (event.key === 'ArrowUp')
          next = idx < 0 ? list.length - 1 : (idx - 1 + list.length) % list.length;
        else if (event.key === 'Home') next = 0;
        else next = list.length - 1;
        list[next]?.focus();
        return;
      }
      if (event.key === 'Escape' && isTopEscapeLayer(layer)) {
        event.preventDefault();
        event.stopPropagation();
        close();
      }
    };
    const onPointerDown = (event: MouseEvent) => {
      if (menuRef.current && event.target instanceof Node && menuRef.current.contains(event.target)) {
        return;
      }
      close();
    };
    const onDismiss = () => close();
    // Scrolling the menu ITSELF (overflow content) must not dismiss it;
    // only background scrolls reposition-dismiss.
    const onScroll = (event: Event) => {
      if (
        event.target instanceof Node &&
        menuRef.current?.contains(event.target)
      ) {
        return;
      }
      close();
    };
    // Live selection tracking for editable Cut/Copy disabled state: the
    // menu can be opened with a collapsed caret and a selection made while
    // it stays open (keyboard extension) — refresh disabled flags then.
    const onSelectionChange = () => {
      const el = editableRef.current;
      if (!el) return;
      const hasSel = (el.selectionEnd ?? 0) > (el.selectionStart ?? 0);
      setMenu((cur) => {
        if (!cur) return cur;
        let changed = false;
        const items = cur.items.map((it) => {
          if ((it.id === 'cut' || it.id === 'copy') && it.disabled === hasSel) {
            changed = true;
            return { ...it, disabled: !hasSel };
          }
          return it;
        });
        return changed ? { ...cur, items } : cur;
      });
    };

    document.addEventListener('keydown', onKey, true);
    document.addEventListener('mousedown', onPointerDown, true);
    document.addEventListener('selectionchange', onSelectionChange);
    window.addEventListener('blur', onDismiss);
    window.addEventListener('resize', onDismiss);
    window.addEventListener('scroll', onScroll, true);
    return () => {
      document.removeEventListener('keydown', onKey, true);
      document.removeEventListener('mousedown', onPointerDown, true);
      document.removeEventListener('selectionchange', onSelectionChange);
      window.removeEventListener('blur', onDismiss);
      window.removeEventListener('resize', onDismiss);
      window.removeEventListener('scroll', onScroll, true);
      popEscapeLayer(layer);
    };
  }, [menu, close]);

  if (!menu || menu.items.length === 0) return null;

  return (
    <div
      ref={menuRef}
      className="context-menu"
      role="menu"
      aria-label="Context menu"
      style={{ left: pos.left, top: pos.top, maxHeight: 'calc(100vh - 16px)', overflowY: 'auto' }}
      onContextMenu={(e) => {
        e.preventDefault();
        e.stopPropagation();
      }}
    >
      {menu.items.map((item) => (
        <React.Fragment key={item.id}>
          {item.dividerBefore && <div className="context-menu-divider" role="separator" />}
          <button
            type="button"
            role="menuitem"
            className={`context-menu-item ${item.danger ? 'is-danger' : ''}`}
            disabled={item.disabled}
            onClick={() => {
              close();
              // .then() wrapper: Promise.resolve(fn()) evaluates fn() FIRST,
              // so a synchronous throw escaped the .catch entirely.
              void Promise.resolve()
                .then(() => item.onSelect())
                .catch((err) => notifyError(err, `${item.label} failed`));
            }}
          >
            <span className="context-menu-icon">{item.icon}</span>
            <span>{item.label}</span>
          </button>
        </React.Fragment>
      ))}
    </div>
  );
};
