import React, { useEffect, useMemo, useRef, useState } from 'react';
import { FolderOpen, MapPin, Play, Sparkles } from 'lucide-react';
import { api, pickDirectory, pickFiles } from '../../lib/tauri';
import { confirmAction, notifyError, notifyInfo, notifySuccess } from '../../store/feedback';
import { useSyncStore } from '../../store/useSyncStore';
import type { GeotagExecutionResult, GeotagPlan, WatchedGpxMatch } from '../../types/api';
import { Badge, EmptyState, SectionTitle, SegmentedControl, ToggleRow, ViewHeader } from '../ui';

const GpxMapPreview = React.lazy(() =>
  import('../GpxMapPreview').then((m) => ({ default: m.GpxMapPreview })),
);

class MapErrorBoundary extends React.Component<
  { resetKey: GeotagPlan; children: React.ReactNode },
  { hasError: boolean }
> {
  state = { hasError: false };

  static getDerivedStateFromError() {
    return { hasError: true };
  }

  componentDidUpdate(prevProps: { resetKey: GeotagPlan }) {
    if (prevProps.resetKey !== this.props.resetKey && this.state.hasError) {
      this.setState({ hasError: false });
    }
  }

  render() {
    if (this.state.hasError) {
      return (
        <div className="card">
          <div className="card-body muted">
            Map preview could not be loaded — matched photo coordinates are listed below and ready
            to write.
          </div>
        </div>
      );
    }
    return this.props.children;
  }
}

function matchStatusLabel(status: string): string {
  switch (status) {
    case 'matched':
      return 'Matched';
    case 'already_tagged':
      return 'Already tagged';
    case 'out_of_range':
      return 'Outside track';
    case 'no_timestamp':
      return 'No photo time';
    case 'skipped_video':
      return 'Video skipped';
    default:
      return status.replace(/_/g, ' ');
  }
}

export const GeotagView: React.FC = () => {
  const settings = useSyncStore((s) => s.settings);
  const tools = useSyncStore((s) => s.tools);
  const toolsReady = useSyncStore((s) => s.toolsChecked || s.tools !== null);
  const refreshJobs = useSyncStore((s) => s.refreshJobs);

  const [targetFolder, setTargetFolder] = useState('');
  const [gpxFiles, setGpxFiles] = useState<string[]>([]);
  const [suggestions, setSuggestions] = useState<WatchedGpxMatch[]>([]);
  const [clockOffsetText, setClockOffsetText] = useState('0');
  const [maxGapText, setMaxGapText] = useState(
    String(Math.max(1, Math.round((settings?.default_max_gps_gap_secs ?? 900) / 60))),
  );
  const userEditedGapRef = useRef(false);
  const folderScanSeqRef = useRef(0);
  const previewSeqRef = useRef(0);
  const [overwriteExisting, setOverwriteExisting] = useState(false);
  const [recordBackfill, setRecordBackfill] = useState(true);

  const clockTrim = clockOffsetText.trim();
  const clockParsed = clockTrim === '' ? 0 : Number(clockTrim);
  const clockOffsetValid =
    (clockTrim === '' || /^[+-]?\d+$/.test(clockTrim)) &&
    Number.isInteger(clockParsed) &&
    clockParsed >= -86400 &&
    clockParsed <= 86400;
  const clockOffsetSecs = clockOffsetValid ? clockParsed : 0;
  const maxGapParsed = Number(maxGapText.trim());
  const maxGapValid = Number.isInteger(maxGapParsed) && maxGapParsed >= 1 && maxGapParsed <= 1440;
  const maxGapMins = maxGapValid ? maxGapParsed : 15;

  const [plan, setPlan] = useState<GeotagPlan | null>(null);
  const [previewSignature, setPreviewSignature] = useState<string | null>(null);
  const [filter, setFilter] = useState<'all' | 'matched' | 'out_of_range' | 'skipped_video'>('all');
  const [loading, setLoading] = useState(false);
  const [writing, setWriting] = useState(false);
  const [result, setResult] = useState<GeotagExecutionResult | null>(null);

  useEffect(() => {
    if (settings && !userEditedGapRef.current) {
      setMaxGapText(String(Math.max(1, Math.round(settings.default_max_gps_gap_secs / 60))));
    }
  }, [settings?.default_max_gps_gap_secs]);

  const currentSignature = useMemo(
    () =>
      JSON.stringify({
        targetFolder: targetFolder.trim(),
        gpxFiles,
        clockOffsetSecs,
        maxGapMins,
        overwriteExisting,
      }),
    [targetFolder, gpxFiles, clockOffsetSecs, maxGapMins, overwriteExisting],
  );
  const isPlanStale = Boolean(plan && previewSignature !== currentSignature);

  const pickTargetFolder = async () => {
    const dir = await pickDirectory('Select Shoot Folder to Geotag');
    if (!dir) return;
    const seq = ++folderScanSeqRef.current;
    previewSeqRef.current += 1;
    setLoading(false);
    setTargetFolder(dir);
    setPlan(null);
    setResult(null);
    setSuggestions([]);
    try {
      const scan = await api.scanCard(dir);
      if (folderScanSeqRef.current !== seq) return;
      if (scan.earliest_utc && scan.latest_utc) {
        const matches = await api.findMatchingGpx(scan.earliest_utc, scan.latest_utc);
        if (folderScanSeqRef.current === seq) {
          setSuggestions(matches);
        }
      }
    } catch {
      if (folderScanSeqRef.current === seq) setSuggestions([]);
    }
  };

  const handlePreview = async () => {
    if (!targetFolder.trim() || gpxFiles.length === 0) {
      notifyError('Choose both a target shoot folder and at least one .gpx track.');
      return;
    }
    if (!clockOffsetValid || !maxGapValid) {
      notifyError('Enter valid camera clock offset (-86400 to 86400s) and max gap (1–1440 min).');
      return;
    }
    const seq = ++previewSeqRef.current;
    const sig = currentSignature;
    setPlan(null);
    setPreviewSignature(null);
    setLoading(true);
    setResult(null);
    try {
      const next = await api.previewGeotag({
        targetPaths: [targetFolder.trim()],
        gpxFiles,
        clockOffsetSecs,
        maxGapSecs: Math.max(60, maxGapMins * 60),
        overwriteExisting,
      });
      if (previewSeqRef.current !== seq) return;
      setPlan(next);
      setPreviewSignature(sig);
    } catch (err) {
      if (previewSeqRef.current === seq) {
        notifyError(err, 'GPX preview failed');
      }
    } finally {
      if (previewSeqRef.current === seq) {
        setLoading(false);
      }
    }
  };

  const handleWrite = async () => {
    if (loading || writing || !plan || plan.matched_count === 0) return;
    if (isPlanStale) {
      notifyError(
        'Geotag settings changed since the last preview. Preview again before saving GPS.',
      );
      return;
    }
    const ok = await confirmAction(
      `Add GPS locations to ${plan.matched_count} photo(s)?`,
      `Save GPS to ${plan.matched_count} Photos`,
      `Updates RAW and JPEG photos only (${plan.skipped_video_count} videos and ${plan.out_of_range_count} unmatched photos will not be modified).`,
      'primary',
    );
    if (!ok) return;
    previewSeqRef.current += 1;
    setLoading(false);
    setWriting(true);
    try {
      const res = await api.runGeotag(plan.items, recordBackfill);
      setResult(res);
      // Invalidate the preview plan after writing so clicking Write GPS again cannot double-tag
      // or overwrite backfill pre_md5 hashes with already-tagged file hashes.
      if (res.tagged_count > 0 || res.failed_count > 0) {
        setPlan(null);
        setPreviewSignature(null);
      }
      if (res.cancelled) {
        notifyInfo(`Geotagging cancelled after tagging ${res.tagged_count} photo(s).`);
      } else if (res.failed_count > 0) {
        notifyError(
          `Geotagging finished with ${res.failed_count} failure(s) (${res.tagged_count} photo(s) tagged).`,
        );
      } else {
        notifySuccess(`Geotagged ${res.tagged_count} photo(s) cleanly.`);
      }
      await refreshJobs();
    } catch (err) {
      notifyError(err, 'Geotagging failed');
    } finally {
      setWriting(false);
    }
  };

  const visibleItems = useMemo(
    () =>
      (plan?.items ?? []).filter((item) => {
        if (filter === 'all') return true;
        return item.status === filter;
      }),
    [plan?.items, filter],
  );

  return (
    <div className="view-content">
      <ViewHeader title="GPS Tagging" />

      {toolsReady && !tools?.exiftool.available && (
        <div className="error-banner">
          ExifTool is missing. Install it or set its path in Settings.
        </div>
      )}

      <div className="card">
        <div className="card-body stack-md">
          <div className="grid-2">
            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>Shoot Folder</span>
              <div className="row">
                <input
                  className="text-input mono"
                  value={targetFolder}
                  placeholder="Choose any shoot folder…"
                  onChange={(e) => {
                    folderScanSeqRef.current += 1;
                    previewSeqRef.current += 1;
                    setLoading(false);
                    setTargetFolder(e.target.value);
                    setSuggestions([]);
                  }}
                />
                <button
                  type="button"
                  className="button"
                  disabled={writing}
                  onClick={() => void pickTargetFolder()}
                >
                  <FolderOpen size={14} /> Browse
                </button>
              </div>
            </div>

            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>GPS Tracks (.gpx)</span>
              <div className="row">
                <button
                  type="button"
                  className="button"
                  style={{ flex: 1 }}
                  disabled={writing}
                  onClick={async () => {
                    const files = await pickFiles('Select GPS Track File(s)', ['gpx'], true);
                    if (files.length > 0) {
                      setGpxFiles((prev) => Array.from(new Set([...prev, ...files])));
                    }
                  }}
                >
                  <MapPin size={14} />{' '}
                  {gpxFiles.length > 0
                    ? `${gpxFiles.length} track${gpxFiles.length === 1 ? '' : 's'}`
                    : 'Choose…'}
                </button>
                {gpxFiles.length > 0 && (
                  <button
                    type="button"
                    className="button button-quiet"
                    disabled={writing}
                    onClick={() => setGpxFiles([])}
                  >
                    Clear
                  </button>
                )}
              </div>
            </div>
          </div>

          {suggestions.length > 0 && (
            <div className="row-wrap">
              <span className="muted row">
                <Sparkles size={13} /> Matching tracks:
              </span>
              {suggestions.map((m) => {
                const selected = gpxFiles.includes(m.path);
                return (
                  <button
                    key={m.path}
                    type="button"
                    className={`chip-button ${selected ? 'is-selected' : ''}`}
                    onClick={() =>
                      setGpxFiles((prev) =>
                        selected ? prev.filter((x) => x !== m.path) : [...prev, m.path],
                      )
                    }
                  >
                    {m.filename} ({m.point_count} pts)
                  </button>
                );
              })}
            </div>
          )}

          {gpxFiles.length > 0 && (
            <div className="row-wrap">
              {gpxFiles.map((f) => (
                <Badge key={f}>
                  {f.split(/[\\/]/).pop()}
                  <button
                    type="button"
                    aria-label={`Remove ${f.split(/[\\/]/).pop()}`}
                    style={{
                      background: 'none',
                      border: 0,
                      color: 'inherit',
                      padding: 0,
                      marginLeft: 4,
                    }}
                    onClick={() => setGpxFiles((prev) => prev.filter((x) => x !== f))}
                  >
                    ×
                  </button>
                </Badge>
              ))}
            </div>
          )}

          <div className="grid-2">
            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>Camera Clock Offset (seconds)</span>
              <input
                type="text"
                inputMode="numeric"
                className="text-input"
                style={{ width: 120 }}
                value={clockOffsetText}
                onChange={(e) => setClockOffsetText(e.target.value)}
              />
              {!clockOffsetValid && (
                <span style={{ color: 'var(--danger-text)', fontSize: 11, marginTop: 3 }}>
                  Enter a whole number from -86400 to 86400.
                </span>
              )}
            </div>
            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>Max Gap From Track (minutes)</span>
              <input
                type="text"
                inputMode="numeric"
                className="text-input"
                style={{ width: 120 }}
                value={maxGapText}
                onChange={(e) => {
                  userEditedGapRef.current = true;
                  setMaxGapText(e.target.value);
                }}
              />
              {!maxGapValid && (
                <span style={{ color: 'var(--danger-text)', fontSize: 11, marginTop: 3 }}>
                  Enter a whole number from 1 to 1440.
                </span>
              )}
            </div>
          </div>

          <ToggleRow
            label="Update backed-up copies too"
            checked={recordBackfill}
            onChange={setRecordBackfill}
          />
          <ToggleRow
            label="Replace existing GPS"
            checked={overwriteExisting}
            onChange={setOverwriteExisting}
          />

          <div className="row-between">
            <span />
            <button
              type="button"
              className="button button-primary"
              disabled={
                loading ||
                writing ||
                !targetFolder.trim() ||
                gpxFiles.length === 0 ||
                !maxGapValid ||
                !clockOffsetValid
              }
              onClick={() => void handlePreview()}
            >
              <Play size={14} /> {loading ? 'Matching…' : 'Preview on Map'}
            </button>
          </div>
        </div>
      </div>

      {result && (
        <div
          className={
            result.failed_count > 0
              ? 'error-banner'
              : result.cancelled
                ? 'offline-notice'
                : 'ok-banner'
          }
          style={{ marginTop: 14 }}
        >
          <div>
            <strong>
              {result.cancelled ? 'GPS tagging cancelled' : 'GPS tagging complete'}:{' '}
              {result.tagged_count} photos tagged, {result.skipped_count} skipped,{' '}
              {result.failed_count} failed.
            </strong>
            {result.failures.length > 0 && <div>{result.failures[0][1]}</div>}
          </div>
        </div>
      )}

      {plan ? (
        <>
          <SectionTitle>Preview</SectionTitle>
          {isPlanStale && (
            <div className="offline-notice">
              <span>Settings changed. Preview again before saving.</span>
            </div>
          )}
          <MapErrorBoundary resetKey={plan}>
            <React.Suspense
              fallback={
                <div className="card">
                  <div className="card-body muted">Loading map…</div>
                </div>
              }
            >
              <GpxMapPreview plan={plan} />
            </React.Suspense>
          </MapErrorBoundary>

          <div className="row-between" style={{ marginTop: 16, marginBottom: 10 }}>
            <SegmentedControl
              value={filter}
              options={[
                ['all', `All (${plan.items.length})`],
                ['matched', `Matched (${plan.matched_count})`],
                ['out_of_range', `Out of Range (${plan.out_of_range_count})`],
                ['skipped_video', `Videos (${plan.skipped_video_count})`],
              ]}
              onChange={setFilter}
            />
            <button
              type="button"
              className="button button-primary"
              disabled={
                loading ||
                writing ||
                isPlanStale ||
                !maxGapValid ||
                !clockOffsetValid ||
                plan.matched_count === 0 ||
                !tools?.exiftool.available
              }
              onClick={() => void handleWrite()}
            >
              <MapPin size={14} />
              {writing ? 'Saving GPS…' : `Save GPS to ${plan.matched_count} Photos`}
            </button>
          </div>

          {visibleItems.length > 300 && (
            <div className="muted" style={{ marginBottom: 6 }}>
              Showing 300 of {visibleItems.length} files
            </div>
          )}

          <div className="data-table-wrap">
            <table className="data-table">
              <thead>
                <tr>
                  <th>File</th>
                  <th>Type</th>
                  <th>Status</th>
                  <th>Coordinates</th>
                  <th>Elevation</th>
                </tr>
              </thead>
              <tbody>
                {visibleItems.slice(0, 300).map((item) => (
                  <tr key={item.path}>
                    <td className="mono">{item.filename}</td>
                    <td>
                      <Badge>{item.media_kind.toUpperCase()}</Badge>
                    </td>
                    <td>
                      <Badge
                        tone={
                          item.status === 'matched'
                            ? 'muted'
                            : item.status === 'out_of_range'
                              ? 'warn'
                              : 'muted'
                        }
                      >
                        {matchStatusLabel(item.status)}
                      </Badge>
                    </td>
                    <td className="mono tabular">
                      {item.lat != null && item.lon != null
                        ? `${item.lat.toFixed(5)}, ${item.lon.toFixed(5)}`
                        : '—'}
                    </td>
                    <td className="mono tabular">
                      {item.ele != null ? `${item.ele.toFixed(0)} m` : '—'}
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </>
      ) : (
        <div style={{ marginTop: 16 }}>
          <EmptyState
            icon={<MapPin size={26} strokeWidth={1.4} />}
            title="Choose a folder and a .gpx track"
          />
        </div>
      )}
    </div>
  );
};
