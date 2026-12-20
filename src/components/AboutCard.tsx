// Settings › About: name, version, system and the data folder, with "Open data folder" and
// "Copy details" (for a bug report, with the latest errors from logs/errors.log). Put
// <AboutCard /> last in Settings. Needs the commands in `about.rs` and `error_log.rs`. Apps keep it at src/components/AboutCard.tsx and import from '../lib/clipboard' and
// './motion'.
import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Check, Copy, FolderOpen } from 'lucide-react';
import { copyText } from '../lib/clipboard';
import { useDoneFlash } from '../lib/motion';

interface AboutInfo {
  name: string;
  version: string;
  system: string;
  data_folder: string;
}

export const AboutCard: React.FC<{
  onError?: (err: unknown, title: string) => void;
}> = ({ onError }) => {
  const [info, setInfo] = useState<AboutInfo | null>(null);
  const [errors, setErrors] = useState<string[]>([]);
  const [copied, flashCopied] = useDoneFlash();
  const loadErrors = () =>
    void invoke<string[]>('recent_errors', { limit: 20 })
      .then(setErrors)
      .catch(() => {});
  useEffect(() => {
    if (!('__TAURI_INTERNALS__' in window)) return;
    void invoke<AboutInfo>('about_info')
      .then(setInfo)
      .catch(() => {});
    loadErrors();
  }, []);
  if (!info) return null;
  // The errors are read before the click: the Mac web view refuses a copy that waits on anything
  // after the click, so the button reads them again when the pointer or focus reaches it.
  const copyDetails = async () => {
    const details = [
      `${info.name} v${info.version}`,
      info.system,
      `Data folder: ${info.data_folder}`,
      errors.length ? `\nLatest errors:\n${errors.join('\n')}` : 'No errors logged.',
    ].join('\n');
    if (await copyText(details)) flashCopied();
  };
  return (
    <div className="card about-card">
      <div className="card-body" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
        <div
          style={{
            display: 'flex',
            alignItems: 'center',
            justifyContent: 'space-between',
            flexWrap: 'wrap',
            gap: 12,
          }}
        >
          <div style={{ minWidth: 0 }}>
            <div style={{ fontWeight: 500, fontSize: 13 }}>About {info.name}</div>
            <div className="selectable" style={{ fontSize: 12, color: 'var(--text-secondary)' }}>
              v{info.version} · {info.system}
            </div>
          </div>
          <div
            style={{
              display: 'flex',
              alignItems: 'center',
              flexWrap: 'wrap',
              gap: 8,
            }}
          >
            <button
              type="button"
              className="button"
              onClick={() =>
                void invoke('open_data_folder').catch((err) =>
                  onError?.(err, 'Could not open the data folder'),
                )
              }
            >
              <FolderOpen size={14} /> Open data folder
            </button>
            <button
              type="button"
              className="button"
              onPointerEnter={loadErrors}
              onFocus={loadErrors}
              onClick={() => void copyDetails()}
            >
              {copied ? <Check size={14} className="is-done" /> : <Copy size={14} />}{' '}
              {copied ? 'Copied' : 'Copy details'}
            </button>
          </div>
        </div>
        <div
          className="selectable"
          style={{
            fontFamily: 'var(--font-mono, ui-monospace, Menlo, Consolas, monospace)',
            fontSize: 11,
            color: 'var(--text-muted)',
            wordBreak: 'break-all',
          }}
        >
          {info.data_folder}
        </div>
      </div>
    </div>
  );
};
