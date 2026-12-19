// Settings › About: name, version, system and the data folder, with "Open data folder" and
// "Copy details" (for a bug report). Put <AboutCard /> last in Settings. Needs the commands in
// `about.rs`. Apps keep it at src/components/AboutCard.tsx and import from '../lib/clipboard' and
// '../lib/motion'.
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

export const AboutCard: React.FC<{ onError?: (err: unknown, title: string) => void }> = ({
  onError,
}) => {
  const [info, setInfo] = useState<AboutInfo | null>(null);
  const [copied, flashCopied] = useDoneFlash();
  useEffect(() => {
    if (!('__TAURI_INTERNALS__' in window)) return;
    void invoke<AboutInfo>('about_info')
      .then(setInfo)
      .catch(() => {});
  }, []);
  if (!info) return null;
  const details = `${info.name} v${info.version}\n${info.system}\nData folder: ${info.data_folder}`;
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
          <div style={{ display: 'flex', alignItems: 'center', flexWrap: 'wrap', gap: 8 }}>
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
              onClick={() =>
                void copyText(details).then((ok) => {
                  if (ok) flashCopied();
                })
              }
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
