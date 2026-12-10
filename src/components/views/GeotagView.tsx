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
            Map preview could not be loaded — matched photo coordinates are listed below and ready to write.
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
  const toolsError = useSyncStore((s) => s.toolsError);
  const toolsReady = useSyncStore((s) => s.toolsChecked || s.tools !== null);
  const refreshJobs = useSyncStore((s) => s.refreshJobs);
  const activeGeotagJobId = useSyncStore(
    (s) =>
      Object.values(s.activeJobs).find((j) => j.job_kind === 'geotag')?.job_id ?? null,
  );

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
  const maxGapTrim = maxGapText.trim();
  const maxGapParsed = Number(maxGapTrim);
  const maxGapValid =
    /^[+-]?\d+$/.test(maxGapTrim) &&
    Number.isInteger(maxGapParsed) &&
    maxGapParsed >= 1 &&
    maxGapParsed <= 1440;
  const maxGapMins = maxGapValid ? maxGapParsed : 15;

  const [plan, setPlan] = useState<GeotagPlan | null>(null);
  const [previewSignature, setPreviewSignature] = useState<string | null>(null);
  const [filter, setFilter] = useState<
    'all' | 'matched' | 'already_tagged' | 'out_of_range' | 'no_timestamp' | 'skipped_video'
  >('all');
  const [loading, setLoading] = useState(false);
  const [cancellingMatch, setCancellingMatch] = useState(false);
  const [cancellingWrite, setCancellingWrite] = useState(false);
  const [writing, setWriting] = useState(false);
  const [result, setResult] = useState<GeotagExecutionResult | null>(null);
  const [resultBackfill, setResultBackfill] = useState(true);
  const signatureRef = useRef('');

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
        // Invalid gap text must mark the plan stale, not silently mean 15.
        maxGapMins: maxGapValid ? maxGapMins : `invalid:${maxGapTrim}`,
        overwriteExisting,
      }),
    [targetFolder, gpxFiles, clockOffsetSecs, maxGapMins, maxGapValid, maxGapTrim, overwriteExisting],
  );
  useEffect(() => {
    signatureRef.current = currentSignature;
  }, [currentSignature]);
  const isPlanStale = Boolean(plan && previewSignature !== currentSignature);

  const fetchSuggestionsFor = async (dir: string) => {
    const seq = ++folderScanSeqRef.current;
    try {
      // Own backend command/namespace (geotag_suggest_cmd): the shared
      // scanCard job would CANCEL an in-progress Import scan.
      const win = await api.geotagSuggest(dir);
      if (folderScanSeqRef.current !== seq) return;
      if (win.earliestUtc && win.latestUtc) {
        const found = await api.findMatchingGpx(win.earliestUtc, win.latestUtc);
        if (folderScanSeqRef.current === seq) {
          setSuggestions(found.matches);
          if (found.warnings.length > 0) {
            notifyError(found.warnings.join('; '), 'GPS track lookup incomplete');
          }
        }
      } else {
        // No timestamped photos: stale chips must not linger.
        setSuggestions([]);
      }
    } catch (err) {
      if (folderScanSeqRef.current === seq) {
        setSuggestions([]);
        const msg = err instanceof Error ? err.message : String(err);
        if (!/\bcancelled\b|\bcanceled\b/i.test(msg)) {
          notifyError(err, 'GPS track lookup failed');
        }
      }
    }
  };

  const pickTargetFolder = async () => {
    let dir: string | null;
    try {
      dir = await pickDirectory('Select Shoot Folder to Geotag');
    } catch (err) {
      notifyError(err, 'Could not open folder picker');
      return;
    }
    if (!dir) return;
    previewSeqRef.current += 1;
    setLoading(false);
    setTargetFolder(dir);
    setPlan(null);
    setResult(null);
    setSuggestions([]);
    await fetchSuggestionsFor(dir);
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
      notifyError('Geotag settings changed since the last preview. Run Match & Preview again before writing.');
      return;
    }
    const sigAtStart = currentSignature;
    const itemsAtStart = plan.items;
    const backfillAtStart = recordBackfill;
    const ok = await confirmAction(
      `Add GPS locations to ${plan.matched_count} photo(s)?`,
      `Save GPS to ${plan.matched_count} Photos`,
      `Updates RAW and JPEG photos only (${plan.skipped_video_count} videos and ${plan.out_of_range_count} unmatched photos will not be modified).`,
    );
    if (!ok) return;
    if (signatureRef.current !== sigAtStart || !clockOffsetValid || !maxGapValid) {
      notifyError('Geotag settings changed since the last preview. Run Match & Preview again before writing.');
      return;
    }
    previewSeqRef.current += 1;
    setLoading(false);
    setWriting(true);
    setResult(null);
    try {
      const res = await api.runGeotag(itemsAtStart, backfillAtStart);
      setResult(res);
      setResultBackfill(backfillAtStart);
      // Invalidate the preview plan after writing so clicking Write GPS again cannot double-tag
      // or overwrite backfill pre_md5 hashes with already-tagged file hashes.
      if (res.tagged_count > 0) {
        setPlan(null);
        setPreviewSignature(null);
      }
      if (res.cancelled) {
        notifyInfo(
          `Geotagging cancelled after tagging ${res.tagged_count} photo(s) (${res.failed_count} failure(s)).`,
        );
      } else if (res.failed_count > 0) {
        notifyError(
          `Geotagging finished with ${res.failed_count} failure(s) (${res.tagged_count} photo(s) tagged).`,
        );
      } else if (res.tagged_count === 0) {
        notifyInfo(
          `No photos were tagged (${res.skipped_count} skipped). Run Match & Preview to check track coverage.`,
        );
      } else {
        notifySuccess(`Geotagged ${res.tagged_count} photo(s) cleanly.`);
      }
      await refreshJobs();
    } catch (err) {
      // A backend error may follow partial writes; force a re-preview before
      // any retry so already-tagged files are never re-tagged blindly.
      setPlan(null);
      setPreviewSignature(null);
      const msg = err instanceof Error ? err.message : String(err);
      if (/\bcancelled\b/i.test(msg)) {
        notifyInfo('Geotagging cancelled.');
      } else {
        notifyError(err, 'Geotagging failed');
      }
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
      <ViewHeader
        title="GPS Photo Tagging"
        subtitle="Add GPS locations from a .gpx track file directly into your RAW and JPEG photos. Videos and unmatched photos are never modified."
        actions={
          <Badge
            tone={!toolsReady ? 'muted' : toolsError ? 'warn' : tools?.exiftool.available ? 'ok' : 'danger'}
          >
            GPS Engine:{' '}
            {!toolsReady
              ? 'Checking…'
              : toolsError
                ? 'Check failed'
                : tools?.exiftool.available
                  ? `Ready (${tools.exiftool.bundled ? 'Built-in' : `v${tools.exiftool.version}`})`
                  : 'Not found'}
          </Badge>
        }
      />

      {toolsReady && (toolsError || !tools?.exiftool.available) && (
        <div className="error-banner">
          {toolsError
            ? <>ExifTool check failed: {toolsError}</>
            : <>ExifTool was not found. Install it (e.g. <code>brew install exiftool</code> on macOS) or set its path in Settings to save GPS locations into photos.</>}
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
                  disabled={writing}
                  onChange={(e) => {
                    folderScanSeqRef.current += 1;
                    previewSeqRef.current += 1;
                    setLoading(false);
                    setTargetFolder(e.target.value);
                    setSuggestions([]);
                    setResult(null);
                  }}
                  onBlur={() => {
                    const dir = targetFolder.trim();
                    if (dir) void fetchSuggestionsFor(dir);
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
              <span>GPS Track File(s) (.gpx)</span>
              <div className="row">
                <button
                  type="button"
                  className="button"
                  style={{ flex: 1 }}
                  disabled={writing}
                  onClick={async () => {
                    try {
                      const files = await pickFiles('Select GPS Track File(s)', ['gpx'], true);
                      if (files.length > 0) {
                        setGpxFiles((prev) => Array.from(new Set([...prev, ...files])));
                        setResult(null);
                      }
                    } catch (err) {
                      notifyError(err, 'Could not open file picker');
                    }
                  }}
                >
                  <MapPin size={14} /> {gpxFiles.length > 0 ? `${gpxFiles.length} track${gpxFiles.length === 1 ? '' : 's'} selected` : 'Select .gpx files…'}
                </button>
                {gpxFiles.length > 0 && (
                  <button
                    type="button"
                    className="button button-quiet"
                    disabled={writing}
                    onClick={() => {
                      setGpxFiles([]);
                      setResult(null);
                    }}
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
                <Sparkles size={13} /> Found matching tracks in your GPS folder:
              </span>
              {suggestions.map((m) => {
                const selected = gpxFiles.includes(m.path);
                return (
                  <button
                    key={m.path}
                    type="button"
                    className={`chip-button ${selected ? 'is-selected' : ''}`}
                    disabled={writing}
                    onClick={() => {
                      setResult(null);
                      setGpxFiles((prev) =>
                        selected ? prev.filter((x) => x !== m.path) : [...prev, m.path],
                      );
                    }}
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
                <Badge key={f} tone="ok">
                  {f.split(/[\\/]/).pop()}
                  <button
                    type="button"
                    aria-label={`Remove ${f.split(/[\\/]/).pop()}`}
                    disabled={writing}
                    style={{ background: 'none', border: 0, color: 'inherit', padding: 0, marginLeft: 4 }}
                    onClick={() => {
                      setResult(null);
                      setGpxFiles((prev) => prev.filter((x) => x !== f));
                    }}
                  >
                    ×
                  </button>
                </Badge>
              ))}
            </div>
          )}

          <div className="grid-2">
            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>Camera Clock Adjustment (seconds)</span>
              <input
                type="text"
                inputMode="numeric"
                className="text-input"
                style={{ width: 120 }}
                value={clockOffsetText}
                disabled={writing}
                onChange={(e) => {
                  setClockOffsetText(e.target.value);
                  setResult(null);
                }}
              />
              {!clockOffsetValid ? (
                <span style={{ color: 'var(--danger-text)', fontSize: 11, marginTop: 3 }}>
                  Enter a whole number between -86400 and 86400 seconds.
                </span>
              ) : (
                <span className="muted" style={{ fontSize: 11, marginTop: 3 }}>
                  Leave at 0 unless your camera clock was fast or slow.
                </span>
              )}
            </div>
            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>Max Time Gap From Track (minutes)</span>
              <input
                type="text"
                inputMode="numeric"
                className="text-input"
                style={{ width: 120 }}
                value={maxGapText}
                disabled={writing}
                onChange={(e) => {
                  userEditedGapRef.current = true;
                  setMaxGapText(e.target.value);
                  setResult(null);
                }}
              />
              {!maxGapValid ? (
                <span style={{ color: 'var(--danger-text)', fontSize: 11, marginTop: 3 }}>
                  Enter a whole number between 1 and 1440 minutes.
                </span>
              ) : (
                <span className="muted" style={{ fontSize: 11, marginTop: 3 }}>
                  Photos taken farther than this from a GPS point are skipped.
                </span>
              )}
            </div>
          </div>

          <ToggleRow
            label="Update existing Google Drive & external drive backups"
            description="Lets your next sync safely update already-backed-up copies of these photos with their new GPS locations."
            checked={recordBackfill}
            disabled={writing}
            onChange={(v) => {
              setRecordBackfill(v);
              setResult(null);
            }}
          />
          <ToggleRow
            label="Replace existing GPS locations"
            description="Off by default so photos that already have GPS coordinates are left untouched."
            checked={overwriteExisting}
            disabled={writing}
            onChange={(v) => {
              setOverwriteExisting(v);
              setResult(null);
            }}
          />

          <div className="row-between">
            <Badge>Photos only (RAW + JPEG) · Videos &amp; unmatched photos skipped</Badge>
            <div className="row">
              {loading && (
                <button
                  type="button"
                  className="button button-danger"
                  disabled={cancellingMatch}
                  onClick={async () => {
                    if (cancellingMatch) return;
                    setCancellingMatch(true);
                    // Await the cancel while loading stays true; only clear
                    // state if no newer preview superseded this one, and
                    // only claim success when the backend confirms (true).
                    const seqAtCancel = previewSeqRef.current;
                    try {
                      const ok = await api.cancelActiveJob('geotag-preview');
                      if (previewSeqRef.current !== seqAtCancel) return;
                      if (ok) {
                        previewSeqRef.current += 1;
                        setLoading(false);
                        notifyInfo('Preview cancelled.');
                      } else {
                        notifyError(
                          new Error('No active preview matched that cancellation request.'),
                          'Cancel failed',
                        );
                      }
                    } catch (err) {
                      if (previewSeqRef.current === seqAtCancel) {
                        notifyError(err, 'Cancel failed');
                      }
                    } finally {
                      setCancellingMatch(false);
                    }
                  }}
                >
                  {cancellingMatch ? 'Cancelling…' : 'Cancel Matching'}
                </button>
              )}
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
                <Play size={14} /> {loading ? 'Matching…' : 'Preview Matches on Map'}
              </button>
            </div>
          </div>
        </div>
      </div>

      {result && (
        <div
          className={
            result.failed_count > 0
              ? 'error-banner'
              : result.cancelled || result.tagged_count === 0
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
            {resultBackfill && result.tagged_count > 0 && (
              <div style={{ marginTop: 4 }}>
                Ready for backup — run Google Drive or External Drive sync whenever you want to update your backed-up copies with the new GPS locations.
              </div>
            )}
            {result.failures.length > 0 && (
              <div style={{ marginTop: 6 }}>
                {result.failures.slice(0, 5).map(([src, msg], i) => (
                  <div key={`gf${i}`} style={{ marginTop: 2 }}>
                    • Failed: {src.split(/[\\/]/).pop()} — {msg}
                  </div>
                ))}
                {result.failures.length > 5 && (
                  <div style={{ marginTop: 2 }}>
                    • …and {result.failures.length - 5} more failure(s)
                  </div>
                )}
                <div style={{ marginTop: 2 }}>See Activity history for the full failure list.</div>
              </div>
            )}
          </div>
        </div>
      )}

      {plan ? (
        <>
          <SectionTitle>Track &amp; Photo Preview</SectionTitle>
          {isPlanStale && (
            <div className="offline-notice">
              <span>
                Your folder, GPS tracks, or options changed since this preview. Click{' '}
                <strong>Preview Matches on Map</strong> to refresh before saving.
              </span>
            </div>
          )}
          {(plan.warnings?.length ?? 0) > 0 && (
            <div className="offline-notice">
              <span>
                <strong>Preview warnings:</strong>{' '}
                {(plan.warnings ?? []).join('; ')}
              </span>
            </div>
          )}
          <MapErrorBoundary resetKey={plan}>
            <React.Suspense
              fallback={
                <div className="card">
                  <div className="card-body muted">Loading interactive GPX map preview…</div>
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
                ['already_tagged', `Already Tagged (${plan.already_tagged_count})`],
                ['out_of_range', `Out of Range (${plan.out_of_range_count})`],
                ['no_timestamp', `No Photo Time (${plan.no_timestamp_count ?? 0})`],
                ['skipped_video', `Videos Skipped (${plan.skipped_video_count})`],
              ]}
              onChange={setFilter}
            />
            {writing && (
              <button
                type="button"
                className="button button-danger"
                disabled={cancellingWrite}
                onClick={async () => {
                  if (cancellingWrite) return;
                  setCancellingWrite(true);
                  try {
                    const ok = await api.cancelActiveJob(activeGeotagJobId ?? 'geotag');
                    if (!ok) {
                      notifyError(
                        new Error('No active geotag job matched that cancellation request.'),
                        'Cancel failed',
                      );
                    }
                  } catch (err) {
                    notifyError(err, 'Cancel failed');
                  } finally {
                    setCancellingWrite(false);
                  }
                }}
              >
                {cancellingWrite ? 'Cancelling…' : 'Cancel Writing'}
              </button>
            )}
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
                            ? 'ok'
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
      ) : result ? null : (
        <div style={{ marginTop: 16 }}>
          <EmptyState
            icon={<MapPin size={26} strokeWidth={1.4} />}
            title="Choose a shoot folder and a .gpx track to preview matches"
            description="Every matched photo is shown on the map first so you can review everything before any GPS data is saved."
          />
        </div>
      )}
    </div>
  );
};
