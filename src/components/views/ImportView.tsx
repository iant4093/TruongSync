import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  CheckCircle2,
  FolderOpen,
  HardDriveDownload,
  MapPin,
  Plus,
  RefreshCw,
  ShieldAlert,
  Split,
  Usb,
  X,
} from 'lucide-react';
import {
  api,
  formatBytes,
  formatDurationMs,
  isTauri,
  pickDirectory,
  pickFiles,
} from '../../lib/tauri';
import { notifyError, notifyInfo, notifySuccess } from '../../store/feedback';
import { useSyncStore } from '../../store/useSyncStore';
import type {
  CardScanResult,
  ExternalProfile,
  ImportPlanItem,
  ImportPreset,
  PipelineSummary,
  PreflightReport,
  ShootAssignment,
  WatchedGpxMatch,
} from '../../types/api';
import { Dropdown } from '../Dropdown';
import { QuickSetupCard } from '../QuickSetupCard';
import {
  Badge,
  EjectIcon,
  EmptyState,
  SectionTitle,
  SegmentedControl,
  ToggleRow,
  ViewHeader,
} from '../ui';

function todayIso(): string {
  const d = new Date();
  const mm = String(d.getMonth() + 1).padStart(2, '0');
  const dd = String(d.getDate()).padStart(2, '0');
  return `${d.getFullYear()}-${mm}-${dd}`;
}

const MONTHS_SHORT = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const MONTHS_FULL = [
  'January',
  'February',
  'March',
  'April',
  'May',
  'June',
  'July',
  'August',
  'September',
  'October',
  'November',
  'December',
];

const DEFAULT_CATEGORY_OPTIONS = ['Events', 'Landscapes', 'Personal', 'Portraits', 'Travel', 'Wildlife'];

function previewDateFormat(iso: string, fmt: string): string {
  const [y, m, d] = iso.split('-');
  if (!y || !m || !d) return iso;
  const mNum = Math.max(1, Math.min(12, Number(m) || 1));
  const dNum = Math.max(1, Math.min(31, Number(d) || 1));
  let out = '';
  for (let i = 0; i < fmt.length; ) {
    const rest = fmt.slice(i);
    if (rest.startsWith("'")) {
      const end = rest.indexOf("'", 1);
      if (end > 0) {
        out += rest.slice(1, end);
        i += end + 1;
        continue;
      }
    }
    if (rest.startsWith('yyyy') || rest.startsWith('YYYY')) {
      out += y.padStart(4, '0');
      i += 4;
    } else if (rest.startsWith('MMMM')) {
      out += MONTHS_FULL[mNum - 1];
      i += 4;
    } else if (rest.startsWith('MMM')) {
      out += MONTHS_SHORT[mNum - 1];
      i += 3;
    } else if (rest.startsWith('yy') || rest.startsWith('YY')) {
      out += y.slice(-2);
      i += 2;
    } else if (rest.startsWith('MM')) {
      out += String(mNum).padStart(2, '0');
      i += 2;
    } else if (rest.startsWith('dd') || rest.startsWith('DD')) {
      out += String(dNum).padStart(2, '0');
      i += 2;
    } else if (rest.startsWith('M')) {
      out += String(mNum);
      i += 1;
    } else if (rest.startsWith('d') || rest.startsWith('D')) {
      out += String(dNum);
      i += 1;
    } else {
      out += rest[0];
      i += 1;
    }
  }
  return out;
}

export const ImportView: React.FC = () => {
  const volumes = useSyncStore((s) => s.volumes);
  const presets = useSyncStore((s) => s.presets);
  const settings = useSyncStore((s) => s.settings);
  const cloudProfiles = useSyncStore((s) => s.cloudProfiles);
  const externalProfiles = useSyncStore((s) => s.externalProfiles);
  const importProgress = useSyncStore(
    (s) =>
      Object.values(s.activeJobs).find(
        (j) => j.job_kind === 'pipeline' || (!j.job_kind && j.stage === 'import'),
      ) ?? null,
  );
  const pendingAutoImportPaths = useSyncStore((s) => s.pendingAutoImportPaths);
  const pendingAutoImportPath = pendingAutoImportPaths[0] ?? null;
  const removePendingAutoImportPath = useSyncStore((s) => s.removePendingAutoImportPath);
  const volumesLoadedFlag = useSyncStore((s) => s.volumesLoadedFlag);
  const profilesLoadedFlag = useSyncStore((s) => s.profilesLoadedFlag);
  const refreshVolumes = useSyncStore((s) => s.refreshVolumes);
  const refreshProfiles = useSyncStore((s) => s.refreshProfiles);
  const refreshJobs = useSyncStore((s) => s.refreshJobs);
  const refreshSettings = useSyncStore((s) => s.refreshSettings);
  const setCardScanning = useSyncStore((s) => s.setCardScanning);

  const hydratedPresetIdRef = useRef<string | null>(null);
  const prevPresetRef = useRef<ImportPreset | null>(null);
  // Cloud/external auto-seeding is gated on profilesLoadedFlag through
  // these per-preset seeded refs, separately from main form hydration:
  // profile slices can fail at startup while settings/volumes load, and
  // seeding from empty arrays latched empty selections forever.
  const seededCloudPresetRef = useRef<string | null>(null);
  const seededExtPresetRef = useRef<string | null>(null);
  const scanSeqRef = useRef(0);
  const sourceRootRef = useRef('');
  // Last SUCCESSFULLY scanned source: preserved rows (names/exclusions) are
  // reused only for this path. Cancel/error clears the live sourceRoot but
  // must not clear this — otherwise the next scan of the same card resets
  // preserved rows and re-includes excluded dates.
  const lastGoodSourceRef = useRef('');
  // Identity (mount+uuid) of the currently scanned volume, for disappearance
  // invalidation when the card is removed/replaced at the same path.
  const scannedVolumeKeyRef = useRef<{ mount: string; uuid: string } | null>(null);
  const planPreviewSeqRef = useRef(0);
  // Set by post-run programmatic updates (rescan / volume disappearance after
  // eject): the invalidation effect consumes it to clear the preview WITHOUT
  // wiping the just-finished run's summary banner.
  const preserveSummaryRef = useRef(false);
  const lastSummaryRef = useRef<PipelineSummary | null>(null);

  const defaultPreset = presets[0];
  const [selectedPresetId, setSelectedPresetId] = useState(defaultPreset?.id ?? '');
  const [sourceRoot, setSourceRoot] = useState('');
  const [destRoot, setDestRoot] = useState('');
  const [folderTemplate, setFolderTemplate] = useState('{Year}/{Category}/{ShootName} {Date}/{Type}');
  const [dateFormat, setDateFormat] = useState('M-dd');
  const [rawFolder, setRawFolder] = useState('RAW');
  const [jpegFolder, setJpegFolder] = useState('JPEG');
  const [videoFolder, setVideoFolder] = useState('VID');
  const [transferMode, setTransferMode] = useState<'move' | 'copy'>('move');

  const [scan, setScan] = useState<CardScanResult | null>(null);
  const [scanning, setScanning] = useState(false);
  const [preflight, setPreflight] = useState<PreflightReport | null>(null);
  const [preflightPending, setPreflightPending] = useState(false);
  // Bumped after copy-mode imports (scan object unchanged) to force the
  // preflight effect to rerun; without it preflightPending stays true forever.
  const [preflightNonce, setPreflightNonce] = useState(0);
  const [planPreview, setPlanPreview] = useState<ImportPlanItem[] | null>(null);
  const [planPreviewPending, setPlanPreviewPending] = useState(false);
  const [createCategoryPending, setCreateCategoryPending] = useState(false);

  // Single-shoot & Multi-day split state
  const [splitByDate, setSplitByDate] = useState(false);
  const [shootName, setShootName] = useState('');
  const [category, setCategory] = useState('Personal');
  const [folderDate, setFolderDate] = useState(todayIso());
  const [categories, setCategories] = useState<string[]>([...DEFAULT_CATEGORY_OPTIONS]);
  const usesCategory = /\{\s*category\s*\}/i.test(folderTemplate);
  const [newCatOpen, setNewCatOpen] = useState(false);
  const [newCatInput, setNewCatInput] = useState('');
  const [dateAssignments, setDateAssignments] = useState<
    Record<string, { shoot_name: string; category: string; folder_date: string; included: boolean }>
  >({});
  const dateAssignmentsRef = useRef(dateAssignments);
  dateAssignmentsRef.current = dateAssignments;
  const categoryRef = useRef(category);
  categoryRef.current = category;

  // Pipeline steps
  const [convertCoolpixToDng, setConvertCoolpixToDng] = useState(true);
  const [geotagEnabled, setGeotagEnabled] = useState(false);
  const [gpxFiles, setGpxFiles] = useState<string[]>([]);
  const [gpxSuggestions, setGpxSuggestions] = useState<WatchedGpxMatch[]>([]);
  const [clockOffsetText, setClockOffsetText] = useState('0');
  const clockTrim = clockOffsetText.trim();
  const clockParsed = clockTrim === '' ? 0 : Number(clockTrim);
  const clockOffsetValid =
    (clockTrim === '' || /^[+-]?\d+$/.test(clockTrim)) &&
    Number.isInteger(clockParsed) &&
    clockParsed >= -86400 &&
    clockParsed <= 86400;
  const clockOffsetSecs = clockOffsetValid ? clockParsed : 0;
  const [ejectAfter, setEjectAfter] = useState(false);
  const [selectedCloudIds, setSelectedCloudIds] = useState<string[]>([]);
  const [selectedExternalIds, setSelectedExternalIds] = useState<string[]>([]);

  const [running, setRunning] = useState(false);
  const [cancellingImport, setCancellingImport] = useState(false);
  const [ejectingPath, setEjectingPath] = useState<string | null>(null);
  const [lastSummary, setLastSummary] = useState<PipelineSummary | null>(null);
  const [lastExpectedTotal, setLastExpectedTotal] = useState(0);
  useEffect(() => {
    lastSummaryRef.current = lastSummary;
  }, [lastSummary]);

  // An external profile only auto-selects when its drive is actually
  // connected right now (disconnected profiles just add a stage error).
  const externalConnected = (e: ExternalProfile): boolean => {
    const u = e.volume_uuid.trim();
    if (u) {
      return volumes.some((v) => v.volume_uuid.toLowerCase() === u.toLowerCase());
    }
    const label = e.volume_label.trim().toLowerCase();
    return label !== '' && volumes.some((v) => v.label.toLowerCase() === label);
  };

  // Hydrate form fields when preset selection changes OR apply per-field diffs when the
  // selected preset's saved defaults change (e.g. edited in SettingsView), without clobbering
  // unrelated in-form user overrides like Copy vs Move or Geotag toggles.
  useEffect(() => {
    const p = presets.find((x) => x.id === selectedPresetId) ?? presets[0];
    if (!p) return;
    if (!selectedPresetId) setSelectedPresetId(p.id);
    const presetSwitched = hydratedPresetIdRef.current !== p.id;
    const prev = prevPresetRef.current;

    if (presetSwitched) {
      // Don't latch hydration until settings (and with it the profile
      // slices loaded in the same batch) are present — otherwise selections
      // seed from empty arrays and never repopulate. Volumes arrive on a
      // separate (often slower) probe: defer external seeding until they
      // have loaded once, else auto-external selections latch empty forever.
      if (!settings) return;
      if (isTauri() && !volumesLoadedFlag) return;
      hydratedPresetIdRef.current = p.id;
      prevPresetRef.current = p;
      setDestRoot((cur) => cur || p.root_path || settings?.default_import_root || '');
      setFolderTemplate(p.folder_template);
      setDateFormat(p.date_format);
      setRawFolder(p.raw_folder);
      setJpegFolder(p.jpeg_folder);
      setVideoFolder(p.video_folder);
      setTransferMode(p.transfer_mode === 'copy' ? 'copy' : 'move');
      setGeotagEnabled(p.auto_geotag);
      setEjectAfter(p.eject_after);
      // Cloud/external auto-seeding deferred to the seeded-ref effect
      // below (gated on profilesLoadedFlag) — see seededCloudPresetRef.
      seededCloudPresetRef.current = null;
      seededExtPresetRef.current = null;
    } else if (prev && !running) {
      prevPresetRef.current = p;
      if (prev.root_path !== p.root_path) {
        setDestRoot((cur) => (!cur || cur === prev.root_path ? p.root_path : cur));
      }
      if (prev.folder_template !== p.folder_template) setFolderTemplate(p.folder_template);
      if (prev.date_format !== p.date_format) setDateFormat(p.date_format);
      if (prev.raw_folder !== p.raw_folder) setRawFolder(p.raw_folder);
      if (prev.jpeg_folder !== p.jpeg_folder) setJpegFolder(p.jpeg_folder);
      if (prev.video_folder !== p.video_folder) setVideoFolder(p.video_folder);
      if (prev.transfer_mode !== p.transfer_mode) {
        setTransferMode(p.transfer_mode === 'copy' ? 'copy' : 'move');
      }
      if (prev.auto_geotag !== p.auto_geotag) setGeotagEnabled(p.auto_geotag);
      if (prev.eject_after !== p.eject_after) setEjectAfter(p.eject_after);
      if (prev.auto_cloud_sync !== p.auto_cloud_sync && profilesLoadedFlag) {
        setSelectedCloudIds(
          p.auto_cloud_sync ? cloudProfiles.filter((c) => c.enabled).map((c) => c.id) : [],
        );
      }
      if (
        prev.auto_external_sync !== p.auto_external_sync &&
        profilesLoadedFlag &&
        (!isTauri() || volumesLoadedFlag)
      ) {
        setSelectedExternalIds(
          p.auto_external_sync
            ? externalProfiles.filter((e) => e.enabled && externalConnected(e)).map((e) => e.id)
            : [],
        );
      }
    }
  }, [
    presets,
    selectedPresetId,
    settings,
    running,
    cloudProfiles,
    externalProfiles,
    volumes,
    volumesLoadedFlag,
    profilesLoadedFlag,
  ]);

  // Cloud/external auto-seeding, gated on profilesLoadedFlag via separate
  // per-preset seeded refs: seeds exactly once per preset once the profile
  // slices have actually loaded (external also waits for volumes), without
  // re-seeding over later user toggles or background refreshes.
  useEffect(() => {
    const p = presets.find((x) => x.id === selectedPresetId) ?? presets[0];
    if (!p || !profilesLoadedFlag) return;
    if (seededCloudPresetRef.current !== p.id) {
      seededCloudPresetRef.current = p.id;
      setSelectedCloudIds(
        p.auto_cloud_sync ? cloudProfiles.filter((c) => c.enabled).map((c) => c.id) : [],
      );
    }
    if (seededExtPresetRef.current !== p.id) {
      if (isTauri() && !volumesLoadedFlag) return;
      seededExtPresetRef.current = p.id;
      setSelectedExternalIds(
        p.auto_external_sync
          ? externalProfiles.filter((e) => e.enabled && externalConnected(e)).map((e) => e.id)
          : [],
      );
    }
  }, [
    presets,
    selectedPresetId,
    profilesLoadedFlag,
    cloudProfiles,
    externalProfiles,
    volumes,
    volumesLoadedFlag,
  ]);

  // Prune deleted cloud/external profile IDs without overriding user selections or transferMode
  useEffect(() => {
    const validCloud = new Set(cloudProfiles.map((c) => c.id));
    setSelectedCloudIds((prev) => prev.filter((id) => validCloud.has(id)));
  }, [cloudProfiles]);

  useEffect(() => {
    const validExt = new Set(externalProfiles.map((e) => e.id));
    setSelectedExternalIds((prev) => prev.filter((id) => validExt.has(id)));
  }, [externalProfiles]);

  // Handle auto-open from SD card arrival (defer while an import pipeline is
  // actively running OR a manual scan is in flight / an eject is underway —
  // and only clear the pending path once a scan actually starts).
  useEffect(() => {
    if (!pendingAutoImportPath || running || scanning || ejectingPath) return;
    const path = pendingAutoImportPath;
    removePendingAutoImportPath(path);
    void handleScanSource(path);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [pendingAutoImportPath, running, scanning, ejectingPath]);

  // Scanned volume disappeared (removed, or replaced by a different card at
  // the same mount): invalidate scan/preflight/plan/GPX so a stale runnable
  // state can never import from the replacement card under old assignments.
  useEffect(() => {
    // Defer while an import is running: invalidating mid-run would unmount
    // progress/Cancel, wipe copy state, and reseed exclusions. The running
    // dep re-runs this effect when the run finishes, catching up then.
    if (running) return;
    const key = scannedVolumeKeyRef.current;
    if (!key) return;
    const stillThere = volumes.some(
      (v) => v.mount_path === key.mount && v.volume_uuid === key.uuid,
    );
    if (stillThere) return;
    // Post-eject disappearance is a programmatic consequence of a finished
    // run: preserve its summary banner (the import already completed).
    if (lastSummaryRef.current) {
      preserveSummaryRef.current = true;
    }
    scannedVolumeKeyRef.current = null;
    scanSeqRef.current += 1;
    planPreviewSeqRef.current += 1;
    sourceRootRef.current = '';
    lastGoodSourceRef.current = '';
    setSourceRoot('');
    setScan(null);
    setScanning(false);
    setCardScanning(false);
    setPreflight(null);
    setPlanPreview(null);
    setGpxFiles([]);
    setGpxSuggestions([]);
    setDateAssignments({});
  }, [volumes, setCardScanning, running]);

  // Load dynamic year categories whenever destRoot, folderDate, or default_categories changes
  useEffect(() => {
    if (!usesCategory) return;
    const applyCategories = (cats: string[]) => {
      // Preserve explicit selections: categories referenced by the global
      // field or any split row (incl. locally created ones not yet on disk)
      // are kept and merged into the option list — never silently reset to
      // cats[0] because one fetched year list lacks them.
      const referenced = new Set<string>([categoryRef.current]);
      for (const row of Object.values(dateAssignmentsRef.current)) {
        if (row.category) referenced.add(row.category);
      }
      let base = cats;
      if (base.length === 0) {
        // Empty fetch: REPLACE with referenced+defaults (settings defaults
        // or built-ins) instead of retaining the previous library's list,
        // which belonged to a different root/year.
        const defaults =
          settings?.default_categories && settings.default_categories.length > 0
            ? settings.default_categories
            : DEFAULT_CATEGORY_OPTIONS;
        base = [...defaults];
      }
      const merged = [...base];
      for (const r of referenced) {
        if (r && !merged.includes(r)) merged.push(r);
      }
      setCategories(merged);
    };

    if (!destRoot.trim()) {
      applyCategories([]);
      return;
    }
    let cancelled = false;
    // Union across ALL relevant years: the global folderDate year, every
    // scanned date-group year, and every split row's folder_date year
    // (a multi-year card's rows must all find their categories here).
    const yearOf = (iso: string) => Number(iso.slice(0, 4)) || new Date().getFullYear();
    const years = new Set<number>([yearOf(folderDate)]);
    for (const g of scan?.date_groups ?? []) years.add(yearOf(g.date));
    for (const row of Object.values(dateAssignmentsRef.current)) {
      if (row.folder_date) years.add(yearOf(row.folder_date));
    }
    const trimmedDestRoot = destRoot.trim();
    const timer = window.setTimeout(() => {
      void Promise.all(
        [...years].map((y) =>
          api.listYearCategories(trimmedDestRoot, y, false).catch(() => [] as string[]),
        ),
      ).then((lists) => {
        if (cancelled) return;
        const union = Array.from(new Set(lists.flat()));
        // Empty/error fetch (union empty): applyCategories([]) replaces
        // with referenced+defaults rather than keeping the stale list.
        applyCategories(union);
      });
    }, 250);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
    // scan/dateAssignments changes re-derive the year set; categories
    // state itself is (intentionally) not a dep.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [destRoot, folderDate, settings?.default_categories, usesCategory, scan, dateAssignments]);

  // Re-run preflight automatically when scan, destRoot, or transferMode changes (debounced)
  useEffect(() => {
    if (!scan) {
      setPreflight(null);
      setPreflightPending(false);
      return;
    }
    let cancelled = false;
    setPreflightPending(true);
    const timer = window.setTimeout(() => {
      void api
        .preflightImport(scan, destRoot, transferMode === 'move')
        .then((rep) => {
          if (!cancelled) {
            setPreflight(rep);
            setPreflightPending(false);
          }
        })
        .catch((err) => {
          if (!cancelled) {
            setPreflight(null);
            setPreflightPending(false);
            notifyError(err, 'Pre-flight check failed');
          }
        });
    }, 200);
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [scan, destRoot, transferMode, preflightNonce]);

  // Invalidate stale dry-run plan preview (and the previous run's summary
  // banner, which describes the OLD inputs) whenever destination/naming
  // inputs change. The post-run rescan (preserveSummary) does not touch
  // these deps, so a legitimately preserved summary survives it.
  useEffect(() => {
    planPreviewSeqRef.current += 1;
    setPlanPreview(null);
    if (preserveSummaryRef.current) {
      // Programmatic post-run update (rescan or eject disappearance): keep
      // the summary the toasts point to ("see details below").
      preserveSummaryRef.current = false;
      return;
    }
    setLastSummary(null);
  }, [
    destRoot,
    folderTemplate,
    dateFormat,
    rawFolder,
    jpegFolder,
    videoFolder,
    splitByDate,
    shootName,
    category,
    folderDate,
    dateAssignments,
    convertCoolpixToDng,
  ]);

  const handleScanSource = async (
    path: string,
    opts?: { preserveSummary?: boolean; force?: boolean; silentIfMissing?: boolean },
  ) => {
    if (running && !opts?.force) return;
    if (ejectingPath) return;
    const sameSource = path === lastGoodSourceRef.current;
    const seq = ++scanSeqRef.current;
    planPreviewSeqRef.current += 1;
    // A new scan owns the volume identity once it succeeds; clearing the
    // stale key prevents an unrelated card's disappearance mid-scan from
    // silently killing THIS scan (key is re-set on success below).
    scannedVolumeKeyRef.current = null;
    if (opts?.preserveSummary) {
      preserveSummaryRef.current = true;
    }
    if (path !== sourceRoot) {
      setGpxFiles([]);
      setGpxSuggestions([]);
    }
    sourceRootRef.current = path;
    setSourceRoot(path);
    setScan(null);
    setScanning(true);
    setCardScanning(true);
    setPlanPreview(null);
    if (!opts?.preserveSummary) {
      setLastSummary(null);
    }
    try {
      const res = await api.scanCard(path);
      if (scanSeqRef.current !== seq) return;
      setScan(res);
      lastGoodSourceRef.current = path;
      const scannedVol = useSyncStore
        .getState()
        .volumes.find((v) => v.mount_path === path);
      scannedVolumeKeyRef.current = scannedVol
        ? { mount: scannedVol.mount_path, uuid: scannedVol.volume_uuid }
        : null;
      if (res.date_groups.length === 0) {
        // Zero-group success must not leak the PREVIOUS card's rows into
        // this scan: clear rows + split mode (the merge below is skipped
        // entirely on empty results, which previously kept stale rows).
        setDateAssignments({});
        setSplitByDate(false);
      }
      if (res.date_groups.length > 0) {
        const firstDate = res.date_groups[0].date;
        if (!sameSource) {
          setFolderDate(firstDate);
          setSplitByDate(res.date_groups.length > 1);
        } else if (res.date_groups.length === 1) {
          // Collapsed to a single group on rescan: keep folderDate in sync
          // so single-mode naming never uses a stale first date.
          setFolderDate(firstDate);
        }
        // Merge by date: preserve existing per-date rows (names, categories,
        // exclusions) for the same source; seed only newly seen dates.
        setDateAssignments((prev) => {
          const next: typeof dateAssignments = {};
          for (const g of res.date_groups) {
            // Only reuse prior rows for the SAME source: a different card
            // scanned later must not inherit exclusions/names by date string.
            next[g.date] = (sameSource ? prev[g.date] : undefined) ?? {
              shoot_name: shootName || '',
              category,
              folder_date: g.date,
              included: true,
            };
          }
          // Identity-preserving: identical keys + identical row refs ⇒
          // return prev so dependent effects (summary invalidation) do not
          // fire on a no-op rescan merge.
          const prevKeys = Object.keys(prev);
          const nextKeys = Object.keys(next);
          if (
            prevKeys.length === nextKeys.length &&
            nextKeys.every((k) => prev[k] === next[k])
          ) {
            return prev;
          }
          return next;
        });
      }
      // Check watched GPX folder for overlapping tracks!
      if (res.earliest_utc && res.latest_utc) {
        const found = await api
          .findMatchingGpx(res.earliest_utc, res.latest_utc)
          .catch((err) => {
            if (scanSeqRef.current === seq) {
              notifyError(err, 'GPS track lookup failed');
            }
            return { matches: [], warnings: [] };
          });
        if (scanSeqRef.current === seq) {
          setGpxSuggestions(found.matches);
          if (found.warnings.length > 0) {
            notifyError(found.warnings.join('; '), 'GPS track lookup incomplete');
          }
        }
      } else {
        setGpxSuggestions([]);
      }
    } catch (err) {
      if (scanSeqRef.current === seq) {
        const msg = err instanceof Error ? err.message : String(err);
        const isCancelled = /\b(Import|Card scan) cancelled\b/i.test(msg);
        const isMissing = msg.toLowerCase().includes('does not exist');
        if (isCancelled || (opts?.silentIfMissing && isMissing)) {
          sourceRootRef.current = '';
          setSourceRoot('');
          setScan(null);
          setPreflight(null);
          setPlanPreview(null);
          setGpxFiles([]);
          setGpxSuggestions([]);
        } else {
          sourceRootRef.current = '';
          setSourceRoot('');
          notifyError(err, 'Card scan failed');
        }
      }
    } finally {
      if (scanSeqRef.current === seq) {
        setScanning(false);
        setCardScanning(false);
        // Deterministic preserveSummary expiry at scan settle: if the
        // rescan changed no invalidation-effect deps, the flag was never
        // consumed and would leak into the next genuine edit (keeping a
        // stale summary banner alive). Expire on a macrotask so a
        // legitimately-triggered effect (committed during this scan's
        // awaits) consumes it first.
        if (preserveSummaryRef.current) {
          window.setTimeout(() => {
            preserveSummaryRef.current = false;
          }, 0);
        }
      }
    }
  };

  const handleCancelScan = () => {
    scanSeqRef.current += 1;
    planPreviewSeqRef.current += 1;
    setScanning(false);
    setCardScanning(false);
    sourceRootRef.current = '';
    setSourceRoot('');
    setScan(null);
    setPreflight(null);
    setPlanPreview(null);
    setGpxFiles([]);
    setGpxSuggestions([]);
    void api.cancelActiveJob('card-scan').catch(() => {});
    notifyInfo('Card scan cancelled.');
  };

  const handleEjectVolume = async (mountPath: string, label: string) => {
    if (running || ejectingPath) return;
    setEjectingPath(mountPath);
    try {
      if (scanning && sourceRoot === mountPath) {
        scanSeqRef.current += 1;
        setScanning(false);
        setCardScanning(false);
        await api.cancelActiveJob('card-scan').catch(() => false);
      }
      await api.ejectVolume(mountPath);
      notifySuccess(`Safely ejected "${label}".`);
      if (sourceRootRef.current === mountPath) {
        scanSeqRef.current += 1;
        planPreviewSeqRef.current += 1;
        setScanning(false);
        sourceRootRef.current = '';
        setSourceRoot('');
        setScan(null);
        setPreflight(null);
        setPlanPreview(null);
        setGpxFiles([]);
        setGpxSuggestions([]);
      }
      await refreshVolumes();
    } catch (err) {
      notifyError(err, `Failed to eject "${label}"`);
    } finally {
      setEjectingPath(null);
    }
  };

  const buildAssignments = (): ShootAssignment[] => {
    // A sole preserved date row explicitly excluded must stay excluded even
    // after a multi→single collapse (no assignment at all).
    if (
      scan &&
      scan.date_groups.length === 1 &&
      dateAssignments[scan.date_groups[0].date]?.included === false
    ) {
      return [];
    }
    if (!splitByDate || !scan || scan.date_groups.length <= 1) {
      return [
        {
          dates: [],
          shoot_name: shootName.trim() || 'Untitled Shoot',
          category: category.trim() || 'Random',
          folder_date: folderDate,
        },
      ];
    }
    return Object.entries(dateAssignments)
      .filter(([, cfg]) => cfg.included)
      .map(([date, cfg]) => ({
        dates: [date],
        shoot_name: cfg.shoot_name.trim() || 'Untitled Shoot',
        category: cfg.category.trim() || 'Random',
        folder_date: cfg.folder_date || date,
      }));
  };

  const formatPreviewPath = (dateStr: string, catStr: string, shootStr: string) => {
    // Backend first-scan-date fallback, applied consistently to ALL date
    // tokens: an invalid/empty date uses the first scan date group (the
    // backend plan builder falls back the same way, not "today").
    const effectiveDate = /^\d{4}-\d{2}-\d{2}$/.test(dateStr.trim())
      ? dateStr.trim()
      : (scan?.date_groups[0]?.date ?? dateStr);
    const [yPart, mPart, dPart] = effectiveDate.split('-');
    const year = yPart || String(new Date().getFullYear());
    const mNum = Math.max(1, Math.min(12, Number(mPart) || new Date().getMonth() + 1));
    const dNum = Math.max(1, Math.min(31, Number(dPart) || new Date().getDate()));
    const dStr = previewDateFormat(effectiveDate, dateFormat);
    const rootClean = (destRoot.trim() || '/path/to/Photos').replace(/[\\/]+$/, '');
    // Representative file for this date: its kind selects the {Type}
    // folder and its camera model the {Camera} token (backend "Unknown
    // Camera" fallback, not a bare "Camera").
    const repFile =
      scan?.files.find((f) => f.captured_date === effectiveDate) ?? scan?.files[0];
    const sampleCamera =
      repFile?.camera_model?.trim() ||
      scan?.files.find((f) => f.camera_model?.trim())?.camera_model?.trim() ||
      'Unknown Camera';
    const repTypeFolder =
      repFile?.kind === 'raw'
        ? rawFolder
        : repFile?.kind === 'jpeg'
          ? jpegFolder
          : repFile?.kind === 'video'
            ? videoFolder
            : `{${rawFolder}, ${jpegFolder}, ${videoFolder}}`;
    const tokens: Record<string, string> = {
      year,
      month: String(mNum).padStart(2, '0'),
      monthname: MONTHS_FULL[mNum - 1],
      monthshort: MONTHS_SHORT[mNum - 1],
      day: String(dNum).padStart(2, '0'),
      // Mirror buildAssignments fallbacks (what the backend receives):
      // empty shoot → "Untitled Shoot", empty category → "Random".
      category: catStr.trim() || 'Random',
      shootname: shootStr.trim() || 'Untitled Shoot',
      date: dStr,
      type: repTypeFolder,
      camera: sampleCamera,
    };
    // Mirror the backend segment pipeline (split/trim/skip-empty + per-segment
    // sanitize_segment rules) so the preview states the ACTUAL destination:
    // illegal chars → '_', leading dots stripped, trailing dots/spaces
    // trimmed, reserved device names prefixed, empty → 'Untitled'.
    const sanitizePreviewSegment = (seg: string): string => {
      // Parity with backend sanitize_segment: NFC, illegal + Cc (incl.
      // DEL/C1) → '_', leading-dot/trailing-dot-space loops, Windows
      // reserved prefix, 255-BYTE cap by code point with re-trim +
      // reserved recheck, and macOS junk rename rechecked after the cap.
      const encoder = new TextEncoder();
      const byteLen = (s: string) => encoder.encode(s).length;
      const capBytes = (s: string, max: number): string => {
        let out = '';
        let bytes = 0;
        for (const ch of s) {
          const b = encoder.encode(ch).length;
          if (bytes + b > max) break;
          out += ch;
          bytes += b;
        }
        return out;
      };
      const RESERVED = [
        'CON', 'PRN', 'AUX', 'NUL', 'COM0', 'LPT0',
        'COM1', 'COM2', 'COM3', 'COM4', 'COM5', 'COM6', 'COM7', 'COM8', 'COM9',
        'LPT1', 'LPT2', 'LPT3', 'LPT4', 'LPT5', 'LPT6', 'LPT7', 'LPT8', 'LPT9',
        'COM\u00B9', 'COM\u00B2', 'COM\u00B3', 'LPT\u00B9', 'LPT\u00B2', 'LPT\u00B3',
      ];
      const isReserved = (s: string) =>
        RESERVED.includes(s.split('.')[0].trimEnd().toUpperCase());
      const dropTrailing = (s: string) => {
        let r = s;
        while (r.endsWith('.') || r.endsWith(' ')) r = r.slice(0, -1);
        return r;
      };
      const isMacJunk = (s: string) => {
        const lower = s.toLowerCase();
        return (
          lower === '__macosx' ||
          lower === '.ds_store' ||
          lower.startsWith('._') ||
          lower.startsWith('.truongsync_probe_') ||
          lower === '.trash' ||
          lower.startsWith('.trash-') ||
          lower === '.trashes' ||
          lower === '.appledouble' ||
          lower === 'recycler' ||
          lower === '.thumbnails' ||
          lower === 'ehthumbs.db' ||
          lower === 'ehthumbs_vista.db' ||
          lower === '.spotlight-v100' ||
          lower === '.documentrevisions-v100' ||
          lower === '.fseventsd' ||
          lower === '.temporaryitems' ||
          lower === '.volumeicon.icns' ||
          lower === '$recycle.bin' ||
          lower === 'system volume information' ||
          lower === 'thumbs.db' ||
          lower === 'desktop.ini'
        );
      };
      let s = seg
        .normalize('NFC')
        .trim()
        .replace(/[<>:"/\\|?*\u0000-\u001f\u007f-\u009f]/g, '_');
      s = dropTrailing(s);
      s = s.replace(/^[. ]+/, '').trim();
      while (s.startsWith('.')) s = s.replace(/^[. ]+/, '').trim();
      s = dropTrailing(s);
      if (!s || s === '..') return 'Untitled';
      if (isReserved(s)) {
        if (byteLen(s) >= 255) s = capBytes(s, byteLen(s) - 1);
        s = `_${s}`;
      }
      if (byteLen(s) > 255) {
        s = dropTrailing(capBytes(s, 255).trimEnd());
        if (!s) return 'Untitled';
        if (isReserved(s)) {
          if (byteLen(s) >= 255) s = capBytes(s, byteLen(s) - 1);
          s = `_${s}`;
        }
      }
      if (isMacJunk(s)) {
        s = `Shoot_${s.replace(/^[._]+/, '')}`;
        if (byteLen(s) > 255) s = dropTrailing(capBytes(s, 255).trimEnd());
        if (!s) return 'Untitled';
      }
      return s;
    };
    const filled = folderTemplate
      .replace(/\\/g, '/')
      .split('/')
      .map((seg) =>
        seg.replace(/\{\s*([A-Za-z]+)\s*\}/g, (match, key: string) => {
          const val = tokens[key.toLowerCase()];
          return val !== undefined ? val : match;
        }),
      )
      .map((seg) => seg.trim())
      .filter((seg) => seg.length > 0)
      .map(sanitizePreviewSegment)
      .join('/');
    return `${rootClean}/${filled}`;
  };

  const resolvedPathPreviews = useMemo(() => {
    if (splitByDate && scan && scan.date_groups.length > 1) {
      const included = scan.date_groups
        .map((g) => {
          const row = dateAssignments[g.date];
          if (!row?.included) return null;
          return formatPreviewPath(row.folder_date || g.date, row.category, row.shoot_name);
        })
        .filter((x): x is string => Boolean(x));
      return included.length > 0 ? included : ['Select at least one capture date above'];
    }
    if (
      scan &&
      scan.date_groups.length === 1 &&
      dateAssignments[scan.date_groups[0].date] &&
      !dateAssignments[scan.date_groups[0].date].included
    ) {
      return ['This date is excluded — nothing will be imported'];
    }
    return [formatPreviewPath(folderDate, category, shootName)];
  }, [
    destRoot,
    folderTemplate,
    folderDate,
    dateFormat,
    category,
    shootName,
    rawFolder,
    jpegFolder,
    videoFolder,
    splitByDate,
    scan,
    dateAssignments,
  ]);

  const handleCreateCategory = async () => {
    if (createCategoryPending) return;
    const trimmed = newCatInput.trim();
    if (!trimmed) return;
    setCreateCategoryPending(true);
    try {
      // Row-scoped in split mode: the created category applies to the
      // included split rows (and uses the first included row's year for
      // on-disk creation), not the unused global category field.
      const isSplit = splitByDate && scan != null && scan.date_groups.length > 1;
      const applyCreated = (created: string) => {
        setCategories((prev) => Array.from(new Set([...prev, created])).sort());
        if (isSplit) {
          setDateAssignments((prev) => {
            const next = { ...prev };
            for (const [date, row] of Object.entries(next)) {
              if (row.included) next[date] = { ...row, category: created };
            }
            return next;
          });
        } else {
          setCategory(created);
        }
      };
      if (destRoot.trim()) {
        const yearSource = isSplit
          ? Object.values(dateAssignments).find((r) => r.included)?.folder_date || folderDate
          : folderDate;
        const year = Number(yearSource.slice(0, 4)) || new Date().getFullYear();
        try {
          const created = await api.createCategoryFolder(destRoot.trim(), year, trimmed);
          applyCreated(created);
          notifySuccess(`Created category "${created}"`);
        } catch (err) {
          notifyError(err, 'Failed to create category');
          return;
        }
      } else {
        applyCreated(trimmed);
      }
      setNewCatInput('');
      setNewCatOpen(false);
    } finally {
      setCreateCategoryPending(false);
    }
  };

  const handlePreviewPlan = async () => {
    if (!scan || planPreviewPending) return;
    const seq = ++planPreviewSeqRef.current;
    setPlanPreviewPending(true);
    try {
      const items = await api.previewImportPlan({
        scan,
        destRoot,
        folderTemplate,
        dateFormat,
        rawFolder,
        jpegFolder,
        videoFolder,
        assignments: buildAssignments(),
        convertCoolpixRawToDng: convertCoolpixToDng,
      });
      if (planPreviewSeqRef.current === seq) {
        setPlanPreview(items);
      }
    } catch (err) {
      if (planPreviewSeqRef.current === seq) {
        notifyError(err, 'Preview failed');
      }
    } finally {
      setPlanPreviewPending(false);
    }
  };

  const handleRunPipeline = async () => {
    if (!scan) return;
    if (running || scanning || ejectingPath) return;
    if (hasBlockers) {
      notifyError('Resolve the pre-flight blockers above before importing.');
      return;
    }
    if (!sourceRoot.trim() || totalCount === 0) {
      notifyError('Nothing is selected to import.');
      return;
    }
    if (!destRoot.trim()) {
      notifyError('Choose a destination folder root first.');
      return;
    }
    if (
      !folderTemplate.trim() ||
      !dateFormat.trim() ||
      !rawFolder.trim() ||
      !jpegFolder.trim() ||
      !videoFolder.trim()
    ) {
      notifyError('Folder template, date format, and RAW/JPEG/Video subfolder names cannot be empty.');
      return;
    }
    if (
      !(splitByDate && scan.date_groups.length > 1) &&
      !/^\d{4}-\d{2}-\d{2}$/.test(folderDate.trim())
    ) {
      notifyError('Enter a valid shoot date (YYYY-MM-DD) before importing.');
      return;
    }
    const isMultiDay = splitByDate && scan.date_groups.length > 1;
    if (isMultiDay) {
      const includedEntries = Object.entries(dateAssignments).filter(([, cfg]) => cfg.included);
      if (includedEntries.length === 0) {
        notifyError('Select at least one capture date to import.');
        return;
      }
      const missingName = includedEntries.find(([, cfg]) => !cfg.shoot_name.trim());
      if (missingName) {
        notifyError(`Enter a shoot name for ${missingName[0]} before importing.`);
        return;
      }
    } else if (!shootName.trim()) {
      notifyError('Enter a shoot name before importing.');
      return;
    }
    if (geotagEnabled && gpxFiles.length === 0) {
      notifyError('Attach at least one .gpx file or turn off inline geotagging before importing.');
      return;
    }
    if (geotagEnabled && !clockOffsetValid) {
      notifyError('Camera clock offset must be a whole number between -86400 and 86400 seconds.');
      return;
    }
    setRunning(true);
    setLastSummary(null);
    const expectedTotal = selectedTotals.count;
    try {
      const summary = await api.runImportPipeline({
        source_root: sourceRoot,
        dest_root: destRoot,
        folder_template: folderTemplate,
        date_format: dateFormat,
        raw_folder: rawFolder,
        jpeg_folder: jpegFolder,
        video_folder: videoFolder,
        assignments: buildAssignments(),
        is_move: transferMode === 'move',
        eject_after: ejectAfter,
        geotag_enabled: geotagEnabled,
        gpx_files: gpxFiles,
        clock_offset_secs: clockOffsetSecs,
        max_gap_secs: settings?.default_max_gps_gap_secs ?? 900,
        overwrite_existing_gps: settings?.overwrite_existing_gps ?? false,
        cloud_profile_ids: selectedCloudIds,
        external_profile_ids: selectedExternalIds,
        convert_coolpix_raw_to_dng: convertCoolpixToDng,
      });
      setLastSummary(summary);
      setLastExpectedTotal(expectedTotal);
      const stageErrs = summary.stage_errors ?? 0;
      const accounted =
        summary.import.files_moved +
        summary.import.files_skipped +
        summary.import.files_failed;
      const planMismatch =
        expectedTotal > 0 && summary.import.files_total !== expectedTotal;
      if (summary.cancelled) {
        notifyInfo(
          `Import cancelled (${summary.import.files_moved} transferred, ${summary.import.files_skipped} skipped, ${summary.import.files_failed} failed before cancellation).`,
        );
      } else if (summary.import.files_failed === 0 && stageErrs === 0) {
        if (summary.import.files_moved === 0) {
          notifyInfo(
            `Nothing new imported (${summary.import.files_skipped} file(s) already at the destination, skipped).`,
          );
        } else if (summary.import.files_skipped > 0) {
          notifyInfo(
            `Imported ${summary.import.files_moved} files in ${formatDurationMs(summary.import.duration_ms)} (${summary.import.files_skipped} already-present file(s) skipped).`,
          );
        } else {
          notifySuccess(
            `Imported ${summary.import.files_moved} files in ${formatDurationMs(summary.import.duration_ms)}`,
          );
        }
      } else if (summary.import.files_failed > 0) {
        notifyError(
          `${summary.import.files_failed} file(s) failed (see details below). ${stageErrs > 0 ? `${stageErrs} post-import stage error(s) also occurred.` : ''}`,
        );
      } else {
        notifyError(
          `Imported ${summary.import.files_moved} files, but ${stageErrs} post-import stage error(s) occurred. Review notes below.`,
        );
      }
      if (planMismatch || (!summary.cancelled && accounted < summary.import.files_total)) {
        notifyInfo(
          `Note: the import covered ${summary.import.files_total} of ${expectedTotal} selected file(s) (${accounted} accounted for). Rescan to see what remains.`,
        );
      }
      if (ejectAfter && !summary.ejected && !summary.cancelled) {
        notifyInfo('The card was not ejected automatically (see notes below).');
      }
      await refreshVolumes();
      await refreshJobs();
      if (summary.ejected) {
        scanSeqRef.current += 1;
        sourceRootRef.current = '';
        setScan(null);
        setSourceRoot('');
        setPreflight(null);
        setPlanPreview(null);
        setGpxFiles([]);
        setGpxSuggestions([]);
      } else if (transferMode === 'copy') {
        // Invalidate stale preflight (free space changed) via nonce (scan
        // object is unchanged in copy mode, so deps alone would never
        // rerun the effect and pending would wedge forever). Also drop the
        // stale dry-run preview: those files are already copied.
        setPreflight(null);
        planPreviewSeqRef.current += 1;
        setPlanPreview(null);
        setPreflightNonce((n) => n + 1);
      } else if (transferMode === 'move') {
        await handleScanSource(sourceRoot, {
          preserveSummary: true,
          force: true,
          silentIfMissing: true,
        });
      }
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      // Match the KNOWN backend phrases only: a bare /cancel/ substring also
      // fires on user paths like "…\cancelled-shoot\…" in genuine failures.
      if (/\b(Import|Card scan) cancelled\b/i.test(msg)) {
        notifyInfo('Import cancelled.');
      } else {
        notifyError(err, 'Import failed');
      }
      // Backend Err is not always a pre-transfer no-op (its own preflight can
      // bail, execution can fail mid-create): refresh stale state instead of
      // leaving a green preflight/scan from before the failure.
      void refreshVolumes();
      void refreshJobs();
      planPreviewSeqRef.current += 1;
      setPlanPreview(null);
      setPreflight(null);
      setPreflightNonce((n) => n + 1);
      // Mirror the success path: in move mode a failed run may have
      // transferred some files before failing — rescan so the stale
      // pre-import scan (files already gone from the card) is replaced.
      if (transferMode === 'move') {
        await handleScanSource(sourceRoot, { force: true, silentIfMissing: true });
      }
    } finally {
      setRunning(false);
    }
  };

  const isMultiDaySplit = Boolean(splitByDate && scan && scan.date_groups.length > 1);
  const selectedTotals = useMemo(() => {
    if (!scan) return { count: 0, bytes: 0 };
    if (!isMultiDaySplit) {
      // Sole-date row explicitly excluded → totals zero (not importable).
      if (
        scan.date_groups.length === 1 &&
        dateAssignments[scan.date_groups[0].date]?.included === false
      ) {
        return { count: 0, bytes: 0 };
      }
      return {
        count: scan.raw_count + scan.jpeg_count + scan.video_count,
        bytes: scan.total_bytes,
      };
    }
    let count = 0;
    let bytes = 0;
    for (const g of scan.date_groups) {
      if (dateAssignments[g.date]?.included) {
        count += g.raw_count + g.jpeg_count + g.video_count;
        bytes += g.total_bytes;
      }
    }
    return { count, bytes };
  }, [scan, isMultiDaySplit, dateAssignments]);
  const totalCount = selectedTotals.count;
  const hasBlockers = preflightPending || !preflight || (preflight.blockers.length ?? 0) > 0;

  return (
    <div className="view-content">
      <ViewHeader
        title="SD Card Import"
        subtitle="Move or copy photos from your SD card into organized shoot folders, with optional GPS tagging and automatic backups."
        actions={
          <>
            <button type="button" className="button" disabled={running} onClick={() => void refreshVolumes()}>
              <RefreshCw size={14} /> Refresh Drives
            </button>
            <button
              type="button"
              className="button"
              disabled={running || Boolean(ejectingPath)}
              onClick={async () => {
                let picked: string | null;
                try {
                  picked = await pickDirectory('Choose SD Card or Source Folder');
                } catch (err) {
                  notifyError(err, 'Could not open folder picker');
                  return;
                }
                if (picked) void handleScanSource(picked);
              }}
            >
              <FolderOpen size={14} /> Browse Folder…
            </button>
          </>
        }
      />

      {/* First-Run Quick Setup (frozen while an import runs: picking a new
          root mid-run would re-target preflight/preview under a live job) */}
      <QuickSetupCard
        disabled={running}
        onRootPicked={(dir) => {
          if (!running) setDestRoot(dir);
        }}
      />

      {/* Detected Cards / Drives */}
      <SectionTitle>Memory Cards &amp; Connected Drives</SectionTitle>
      {volumes.length === 0 ? (
        <EmptyState
          icon={<Usb size={28} strokeWidth={1.4} />}
          title="No SD card or external drive detected"
          description="Plug in a camera SD card (TruongSync opens automatically) or click Browse Folder to import from any folder on your computer."
          actions={
            <button
              type="button"
              className="button button-primary"
              disabled={running || Boolean(ejectingPath)}
              onClick={async () => {
                let picked: string | null;
                try {
                  picked = await pickDirectory('Choose Source Media Folder');
                } catch (err) {
                  notifyError(err, 'Could not open folder picker');
                  return;
                }
                if (picked) void handleScanSource(picked);
              }}
            >
              <FolderOpen size={14} /> Browse Folder…
            </button>
          }
        />
      ) : (
        <div className="volume-grid">
          {volumes.map((v) => {
            const active = sourceRoot === v.mount_path;
            const isEjecting = ejectingPath === v.mount_path;
            // ANY volume ejecting disables every card (controls otherwise
            // silently no-op'd via handleScanSource's ejectingPath guard).
            const cardDisabled = running || Boolean(ejectingPath);
            // Context attrs gated on ANY eject in flight: other cards'
            // context menu would expose a scan bypassing the guard.
            return (
              <div
                key={v.mount_path}
                role="button"
                tabIndex={cardDisabled ? -1 : 0}
                aria-disabled={cardDisabled}
                {...(!ejectingPath
                  ? {
                      'data-context-volume-path': v.mount_path,
                      'data-context-volume-label': v.label,
                    }
                  : {})}
                className={`volume-card ${active ? 'is-selected' : ''} ${cardDisabled ? 'is-disabled' : ''}`}
                onClick={() => {
                  if (!cardDisabled) void handleScanSource(v.mount_path);
                }}
                onKeyDown={(e) => {
                  if (cardDisabled) return;
                  // Nested Eject button: Enter/Space on it must eject, not
                  // bubble into card activation (click stopPropagation does
                  // not cover keydown).
                  if ((e.target as HTMLElement).closest('button')) return;
                  // Held Enter/Space repeats must not restart scans: guard
                  // repeats (preventDefault on Space repeats).
                  if (e.repeat) {
                    if (e.key === ' ') e.preventDefault();
                    return;
                  }
                  if (e.key === 'Enter' || e.key === ' ') {
                    e.preventDefault();
                    void handleScanSource(v.mount_path);
                  }
                }}
              >
                <div className="row-between">
                  <strong style={{ fontSize: 13 }}>{v.label}</strong>
                  <div className="row" style={{ gap: 4 }}>
                    {v.has_dcim && <Badge tone="ok">Camera Card</Badge>}
                    {!v.writable && <Badge tone="danger">Read-only</Badge>}
                    <button
                      type="button"
                      className="volume-eject-btn"
                      title={`Safely eject ${v.label}`}
                      aria-label={`Eject ${v.label}`}
                      disabled={running || Boolean(ejectingPath)}
                      onClick={(e) => {
                        e.stopPropagation();
                        void handleEjectVolume(v.mount_path, v.label);
                      }}
                    >
                      <EjectIcon size={11} />
                      <span>{isEjecting ? 'Ejecting…' : 'Eject'}</span>
                    </button>
                  </div>
                </div>
                <div className="mono muted">{v.mount_path}</div>
                <div className="row-between muted tabular">
                  <span>{v.bus_protocol || 'Drive'}</span>
                  <span>{formatBytes(v.free_bytes)} free</span>
                </div>
              </div>
            );
          })}
        </div>
      )}

      {scanning && (
        <div className="card" style={{ marginTop: 14 }}>
          <div className="card-body row-between">
            <div className="row">
              <RefreshCw size={14} className="spin" />
              <span>Scanning card and reading photo dates…</span>
            </div>
            <button type="button" className="button" onClick={handleCancelScan}>
              <X size={14} /> Cancel Scan
            </button>
          </div>
        </div>
      )}

      {scan && !scanning && (
        <>
          {/* Summary + Pre-Flight Checks */}
          <SectionTitle>Card Summary &amp; Readiness</SectionTitle>
          <div className="stack-md">
            <div className="card">
              <div className="card-body row-between">
                <div className="row-wrap">
                  <Badge tone="info">{scan.raw_count} RAW</Badge>
                  {(scan.coolpix_raw_count ?? 0) > 0 && (
                    <Badge tone="ok">
                      {scan.coolpix_raw_count} Coolpix RAW{convertCoolpixToDng ? ' → DNG' : ''}
                    </Badge>
                  )}
                  <Badge tone="info">{scan.jpeg_count} JPEG</Badge>
                  <Badge tone="info">{scan.video_count} Videos</Badge>
                  <Badge>{formatBytes(scan.total_bytes)}</Badge>
                  {scan.date_groups.length > 1 && (
                    <Badge tone="warn">{scan.date_groups.length} shoot dates found</Badge>
                  )}
                  {scan.ignored_mac_metadata_count > 0 && (
                    <Badge>{scan.ignored_mac_metadata_count} hidden macOS files ignored</Badge>
                  )}
                </div>
                <span className="mono muted">{scan.source_root}</span>
              </div>
            </div>

            {preflight && (
              <div
                className={`preflight-strip ${
                  preflight.blockers.length > 0
                    ? 'has-blockers'
                    : preflight.warnings.length > 0
                      ? 'has-warnings'
                      : ''
                }`}
              >
                {preflight.blockers.length > 0 ? (
                  <ShieldAlert size={16} color="var(--danger-text)" />
                ) : preflight.warnings.length > 0 ? (
                  <AlertTriangle size={16} color="var(--warn-text)" />
                ) : (
                  <CheckCircle2 size={16} color="var(--ok)" />
                )}
                <Badge tone={preflight.space_ok ? 'ok' : 'danger'}>
                  Free Space: {preflight.dest_free_bytes != null ? `${formatBytes(preflight.dest_free_bytes)} available` : 'Choose destination'}
                </Badge>
                <Badge tone={preflight.source_readable ? 'ok' : 'danger'}>
                  Card: {preflight.source_readable ? 'Ready' : 'Unreadable'}
                </Badge>
                <Badge tone={preflight.source_writable || transferMode === 'copy' ? 'ok' : 'danger'}>
                  {preflight.source_writable ? 'Writable' : 'Locked (Read-Only)'}
                </Badge>
                <Badge tone={preflight.zero_byte_files.length === 0 ? 'ok' : 'warn'}>
                  {preflight.zero_byte_files.length === 0 ? 'Files look healthy' : `${preflight.zero_byte_files.length} empty file(s)`}
                </Badge>
                {preflight.blockers.map((b, i) => (
                  <div key={i} style={{ flexBasis: '100%', color: 'var(--danger-text)' }}>
                    {b}
                  </div>
                ))}
                {preflight.warnings.map((w, i) => (
                  <div key={i} style={{ flexBasis: '100%', color: 'var(--warn-text)' }}>
                    {w}
                  </div>
                ))}
              </div>
            )}
          </div>

          {/* Destination & Naming */}
          <SectionTitle>Where to Save</SectionTitle>
          <fieldset disabled={running} style={{ border: 0, padding: 0, margin: 0, minWidth: 0 }}>
          <div className="card">
            <div className="card-body stack-md">
              <div className="grid-2">
                <div className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Destination Photos Folder</span>
                  <div className="row">
                    <input
                      className="text-input mono"
                      value={destRoot}
                      placeholder="~/Pictures/Photos  or  D:\Photos"
                      onChange={(e) => setDestRoot(e.target.value)}
                    />
                    <button
                      type="button"
                      className="button"
                      onClick={async () => {
                        let d: string | null;
                        try {
                          d = await pickDirectory('Choose Destination Photos Folder');
                        } catch (err) {
                          notifyError(err, 'Could not open folder picker');
                          return;
                        }
                        if (d) {
                          setDestRoot(d);
                          // Re-read fresh settings after the async picker:
                          // spreading the render-time snapshot would silently
                          // revert concurrent Settings edits. Surface save
                          // failures instead of swallowing them.
                          const fresh = useSyncStore.getState().settings;
                          if (fresh && !fresh.default_import_root.trim()) {
                            try {
                              await api.saveSettings({ ...fresh, default_import_root: d });
                              await Promise.all([refreshSettings(), refreshProfiles()]);
                            } catch (err) {
                              notifyError(err, 'Could not save default library root');
                            }
                          }
                        }
                      }}
                    >
                      Browse
                    </button>
                  </div>
                </div>
                <div className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Folder Naming Pattern</span>
                  <input
                    className="text-input mono"
                    value={folderTemplate}
                    onChange={(e) => setFolderTemplate(e.target.value)}
                  />
                </div>
              </div>

              {scan.date_groups.length > 1 && (
                <ToggleRow
                  label="Split multi-day card into separate shoot folders"
                  description={`Detected ${scan.date_groups.length} capture dates on this card. Assign a separate shoot name and category per day.`}
                  checked={splitByDate}
                  onChange={setSplitByDate}
                />
              )}

              {!splitByDate || scan.date_groups.length <= 1 ? (
                <>
                {scan.date_groups.length === 1 &&
                  (() => {
                    const soleDate = scan.date_groups[0].date;
                    const soleRow = dateAssignments[soleDate];
                    if (!soleRow || soleRow.included) return null;
                    return (
                      <div className="panel" style={{ padding: 10, marginBottom: 10 }}>
                        <label className="row" style={{ cursor: 'pointer' }}>
                          <input
                            type="checkbox"
                            checked={false}
                            onChange={(e) => {
                              if (!e.target.checked) return;
                              setDateAssignments((prev) => ({
                                ...prev,
                                [soleDate]: { ...soleRow, included: true },
                              }));
                              setShootName(soleRow.shoot_name);
                              setCategory(soleRow.category);
                              setFolderDate(soleRow.folder_date || soleDate);
                            }}
                          />
                          <span>
                            <strong className="mono">{soleDate}</strong> is excluded — nothing
                            will be imported. Check to include it.
                          </span>
                        </label>
                      </div>
                    );
                  })()}
                <div className={usesCategory ? 'grid-3' : 'grid-2'}>
                  <div className="settings-field" style={{ marginBottom: 0 }}>
                    <span>Shoot Name</span>
                    <input
                      className="text-input"
                      placeholder="e.g., Weekend Shoot"
                      value={shootName}
                      onChange={(e) => setShootName(e.target.value)}
                    />
                  </div>
                  {usesCategory && (
                    <div className="settings-field" style={{ marginBottom: 0 }}>
                      <span>Category</span>
                      <div className="row">
                        <div style={{ flex: 1, minWidth: 0 }}>
                          <Dropdown
                            label="Category"
                            value={category}
                            options={categories.map((c) => [c, c] as const)}
                            onChange={setCategory}
                          />
                        </div>
                        <button
                          type="button"
                          className="icon-button"
                          title="Create new category"
                          onClick={() => setNewCatOpen((v) => !v)}
                        >
                          <Plus size={15} />
                        </button>
                      </div>
                    </div>
                  )}
                  <div className="settings-field" style={{ marginBottom: 0 }}>
                    <span>Shoot Date ({dateFormat})</span>
                    <input
                      type="date"
                      className="text-input"
                      value={folderDate}
                      onChange={(e) => setFolderDate(e.target.value)}
                    />
                  </div>
                </div>
                </>
              ) : (
                <div className="stack">
                  <div className="row-between muted">
                    <div className="row">
                      <Split size={14} />
                      <span>Assign each shoot date to its own destination folder:</span>
                    </div>
                    {usesCategory && (
                      <button
                        type="button"
                        className="button button-quiet"
                        onClick={() => setNewCatOpen((v) => !v)}
                      >
                        <Plus size={13} /> New Category
                      </button>
                    )}
                  </div>
                  {scan.date_groups.map((g) => {
                    const row = dateAssignments[g.date] ?? {
                      shoot_name: 'Shoot',
                      category,
                      folder_date: g.date,
                      included: true,
                    };
                    return (
                      <div key={g.date} className="panel" style={{ padding: 10 }}>
                        <div className="row-between" style={{ marginBottom: 8 }}>
                          <label className="row" style={{ cursor: 'pointer' }}>
                            <input
                              type="checkbox"
                              checked={row.included}
                              onChange={(e) =>
                                setDateAssignments((prev) => ({
                                  ...prev,
                                  [g.date]: { ...row, included: e.target.checked },
                                }))
                              }
                            />
                            <strong className="mono">{g.date}</strong>
                          </label>
                          <div className="row" style={{ gap: 6 }}>
                            <Badge>{g.raw_count} RAW</Badge>
                            <Badge>{g.jpeg_count} JPG</Badge>
                            <Badge>{g.video_count} VID</Badge>
                            <Badge>{formatBytes(g.total_bytes)}</Badge>
                          </div>
                        </div>
                        {row.included && (
                          <div className={usesCategory ? 'grid-2' : undefined}>
                            <input
                              className="text-input"
                              placeholder="Shoot name for this date"
                              value={row.shoot_name}
                              onChange={(e) =>
                                setDateAssignments((prev) => ({
                                  ...prev,
                                  [g.date]: { ...row, shoot_name: e.target.value },
                                }))
                              }
                            />
                            {usesCategory && (
                              <Dropdown
                                label={`Category for ${g.date}`}
                                value={row.category}
                                options={categories.map((c) => [c, c] as const)}
                                onChange={(val) =>
                                  setDateAssignments((prev) => ({
                                    ...prev,
                                    [g.date]: { ...row, category: val },
                                  }))
                                }
                              />
                            )}
                          </div>
                        )}
                      </div>
                    );
                  })}
                </div>
              )}

              {usesCategory && newCatOpen && (
                <div className="row">
                  <input
                    className="text-input"
                    placeholder="New category name (e.g., Concerts)"
                    value={newCatInput}
                    onChange={(e) => setNewCatInput(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') void handleCreateCategory();
                    }}
                  />
                  <button type="button" className="button button-primary" disabled={createCategoryPending} onClick={() => void handleCreateCategory()}>
                    {createCategoryPending ? 'Creating…' : 'Create'}
                  </button>
                  <button
                    type="button"
                    className="icon-button"
                    aria-label="Cancel new category"
                    onClick={() => setNewCatOpen(false)}
                  >
                    <X size={14} />
                  </button>
                </div>
              )}

              <div className="path-preview-box">
                {resolvedPathPreviews.map((line, idx) => (
                  <div key={idx}>{line}</div>
                ))}
              </div>
            </div>
          </div>

          {/* Pipeline Options */}
          <SectionTitle>Transfer &amp; After-Import Actions</SectionTitle>
          <div className="card">
            <div className="card-body stack-md">
              <div className="row-between">
                <div>
                  <div style={{ fontWeight: 500 }}>Move or Copy Files</div>
                  <div className="muted">
                    Move checks every copied file before removing it from your SD card.
                  </div>
                </div>
                <SegmentedControl
                  value={transferMode}
                  options={[
                    ['move', 'Move (Clear SD)'],
                    ['copy', 'Copy (Keep on SD)'],
                  ]}
                  onChange={setTransferMode}
                />
              </div>

              {(scan.coolpix_raw_count ?? 0) > 0 && (
                <ToggleRow
                  label="Convert Nikon Coolpix S9300 .RAW to Adobe .DNG"
                  description={`Detected ${scan.coolpix_raw_count} Coolpix S9300 sensor dump(s). Converts to 16-bit Adobe .DNG using companion JPEG EXIF, GPS, and white balance. The .RAW is replaced by .DNG; the companion JPEG is still imported separately.`}
                  checked={convertCoolpixToDng}
                  onChange={setConvertCoolpixToDng}
                />
              )}

              <ToggleRow
                label="Add GPS locations from a track file (.gpx) before backing up"
                description="Tags RAW and JPEG photos with GPS coordinates. Videos and photos outside the track time are skipped."
                checked={geotagEnabled}
                onChange={setGeotagEnabled}
              />

              {geotagEnabled && (
                <div className="panel" style={{ padding: 12 }}>
                  <div className="row-between" style={{ marginBottom: 8 }}>
                    <span className="row">
                      <MapPin size={14} />
                      <strong>GPS Tracks ({gpxFiles.length} attached)</strong>
                    </span>
                    <button
                      type="button"
                      className="button"
                      onClick={async () => {
                        let files: string[];
                        try {
                          files = await pickFiles('Select GPS Track File(s)', ['gpx'], true);
                        } catch (err) {
                          notifyError(err, 'Could not open file picker');
                          return;
                        }
                        if (files.length > 0) {
                          setGpxFiles((prev) => Array.from(new Set([...prev, ...files])));
                        }
                      }}
                    >
                      Attach .gpx…
                    </button>
                  </div>
                  {gpxSuggestions.length > 0 && (
                    <div className="row-wrap" style={{ marginBottom: 8 }}>
                      <span className="muted">Found matching tracks in your GPS folder:</span>
                      {gpxSuggestions.map((m) => {
                        const attached = gpxFiles.includes(m.path);
                        return (
                          <button
                            key={m.path}
                            type="button"
                            className={`chip-button ${attached ? 'is-selected' : ''}`}
                            onClick={() =>
                              setGpxFiles((prev) =>
                                attached ? prev.filter((p) => p !== m.path) : [...prev, m.path],
                              )
                            }
                          >
                            <MapPin size={12} /> {m.filename} ({m.point_count} pts)
                          </button>
                        );
                      })}
                    </div>
                  )}
                  {gpxFiles.length > 0 && (
                    <div className="row-wrap" style={{ marginBottom: 8 }}>
                      {gpxFiles.map((f) => (
                        <Badge key={f} tone="ok">
                          {f.split(/[\\/]/).pop()}
                          <button
                            type="button"
                            aria-label={`Remove ${f.split(/[\\/]/).pop()}`}
                            style={{ background: 'none', border: 0, color: 'inherit', padding: 0, marginLeft: 4 }}
                            onClick={() => setGpxFiles((prev) => prev.filter((x) => x !== f))}
                          >
                            ×
                          </button>
                        </Badge>
                      ))}
                    </div>
                  )}
                  <div className="row-wrap">
                    <span className="muted">Camera clock adjustment (seconds — leave 0 if accurate):</span>
                    <input
                      type="text"
                      inputMode="numeric"
                      className="text-input"
                      style={{ width: 110 }}
                      value={clockOffsetText}
                      onChange={(e) => setClockOffsetText(e.target.value)}
                    />
                    {!clockOffsetValid && (
                      <span style={{ color: 'var(--danger-text)', fontSize: 11 }}>
                        Enter a whole number (-86400 to 86400).
                      </span>
                    )}
                  </div>
                </div>
              )}

              {cloudProfiles.length > 0 && (
                <div>
                  <div style={{ fontWeight: 500, marginBottom: 6 }}>
                    Back up to Cloud after import
                  </div>
                  <div className="row-wrap">
                    {cloudProfiles.map((cp) => {
                      const on = selectedCloudIds.includes(cp.id);
                      return (
                        <button
                          key={cp.id}
                          type="button"
                          className={`chip-button ${on ? 'is-selected' : ''}`}
                          onClick={() =>
                            setSelectedCloudIds((prev) =>
                              on ? prev.filter((id) => id !== cp.id) : [...prev, cp.id],
                            )
                          }
                        >
                          {cp.name}
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}

              {externalProfiles.length > 0 && (
                <div>
                  <div style={{ fontWeight: 500, marginBottom: 6 }}>
                    Back up to External Drive (if plugged in)
                  </div>
                  <div className="row-wrap">
                    {externalProfiles.map((ep) => {
                      const on = selectedExternalIds.includes(ep.id);
                      return (
                        <button
                          key={ep.id}
                          type="button"
                          className={`chip-button ${on ? 'is-selected' : ''}`}
                          onClick={() =>
                            setSelectedExternalIds((prev) =>
                              on ? prev.filter((id) => id !== ep.id) : [...prev, ep.id],
                            )
                          }
                        >
                          {ep.name} ({ep.volume_label})
                        </button>
                      );
                    })}
                  </div>
                </div>
              )}

              <ToggleRow
                label="Eject SD card automatically when done"
                checked={ejectAfter}
                onChange={setEjectAfter}
              />
            </div>
          </div>
          </fieldset>

          {/* Live Progress Bar */}
          {running && importProgress && (() => {
            const isIndeterminate =
              importProgress.files_total === 0 && importProgress.bytes_total === 0;
            // Geotag stage presets bytes_done=bytes_total (pinned 100%):
            // prefer the files ratio there whenever files_total is known.
            const pct =
              importProgress.stage === 'geotag' && importProgress.files_total > 0
                ? Math.min(
                    100,
                    (importProgress.files_done / importProgress.files_total) * 100,
                  )
                : importProgress.bytes_total > 0
                  ? Math.min(100, (importProgress.bytes_done / importProgress.bytes_total) * 100)
                  : importProgress.files_total > 0
                    ? Math.min(100, (importProgress.files_done / importProgress.files_total) * 100)
                    : 0;
            const stageLabel =
              importProgress.stage === 'import'
                ? 'SD Import'
                : importProgress.stage === 'geotag'
                  ? 'GPS Tagging'
                  : importProgress.stage === 'cloud'
                    ? 'Cloud Backup'
                    : importProgress.stage === 'external'
                      ? 'Drive Backup'
                      : importProgress.stage.toUpperCase();
            const sdDone = importProgress.stage !== 'import';
            return (
              <div className="card" style={{ marginTop: 14 }}>
                <div className="card-body stack">
                  <div className="row-between">
                    <div className="row-wrap">
                      {sdDone && <Badge tone="ok">✓ SD Import Complete</Badge>}
                      <Badge tone="info">{stageLabel}</Badge>
                      <strong>{importProgress.message}</strong>
                    </div>
                    <span className="mono muted tabular">
                      {importProgress.speed_bps > 0 ? `${formatBytes(importProgress.speed_bps)}/s` : ''}
                    </span>
                  </div>
                  <div className={`upload-progress-bar ${isIndeterminate ? 'is-indeterminate' : ''}`}>
                    <div style={{ width: isIndeterminate ? undefined : `${pct}%` }} />
                  </div>
                  <div className="row-between">
                    <span className="muted tabular">
                      {isIndeterminate
                        ? 'Checking differences — this may take a moment…'
                        : `${importProgress.files_done} / ${importProgress.files_total} files${
                            importProgress.bytes_total > 0
                              ? ` · ${formatBytes(importProgress.bytes_done)} / ${formatBytes(importProgress.bytes_total)}`
                              : ''
                          }`}
                    </span>
                    <button
                      type="button"
                      className="button button-danger"
                      disabled={cancellingImport}
                      onClick={async () => {
                        setCancellingImport(true);
                        try {
                          const ok = await api.cancelActiveJob(importProgress.job_id);
                          if (!ok) {
                            notifyError(
                              new Error('No active job matched that cancellation request.'),
                              'Cancel failed',
                            );
                            void refreshJobs();
                          }
                        } catch (err) {
                          notifyError(err, 'Cancel failed');
                        } finally {
                          setCancellingImport(false);
                        }
                      }}
                    >
                      {cancellingImport ? 'Cancelling…' : 'Cancel'}
                    </button>
                  </div>
                </div>
              </div>
            );
          })()}

          {/* Action Bar */}
          <div className="row-between" style={{ marginTop: 18 }}>
            <button type="button" className="button" disabled={running || planPreviewPending || totalCount === 0} onClick={() => void handlePreviewPlan()}>
              {planPreviewPending ? 'Previewing…' : `Preview Destinations (${totalCount} files)`}
            </button>
            <button
              type="button"
              className="button button-primary"
              disabled={running || Boolean(ejectingPath) || totalCount === 0 || hasBlockers}
              onClick={() => void handleRunPipeline()}
            >
              <HardDriveDownload size={14} />
              {running
                ? importProgress?.stage === 'cloud'
                  ? 'Uploading to Cloud…'
                  : importProgress?.stage === 'external'
                    ? 'Backing Up to Drive…'
                    : importProgress?.stage === 'geotag'
                      ? 'Adding GPS Tags…'
                      : 'Importing from SD Card…'
                : `${transferMode === 'move' ? 'Import & Move' : 'Copy'} ${totalCount} Files (${formatBytes(selectedTotals.bytes)})`}
            </button>
          </div>

          {/* Dry-Run Preview Table */}
          {planPreview && (
            <div style={{ marginTop: 16 }}>
              <div className="row-between">
                <SectionTitle>Import Preview ({planPreview.length} files)</SectionTitle>
                {planPreview.length > 200 && (
                  <span className="muted">Showing 200 of {planPreview.length} files</span>
                )}
              </div>
              <div className="data-table-wrap">
                <table className="data-table">
                  <thead>
                    <tr>
                      <th>Type</th>
                      <th>Date</th>
                      <th>Destination Path</th>
                      <th>Size</th>
                    </tr>
                  </thead>
                  <tbody>
                    {planPreview.slice(0, 200).map((item) => (
                      <tr key={item.source_path}>
                        <td>
                          <Badge tone="info">{item.kind.toUpperCase()}</Badge>
                        </td>
                        <td className="mono">{item.captured_date}</td>
                        <td className="mono">{item.dest_path}</td>
                        <td className="mono tabular">{formatBytes(item.size_bytes)}</td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            </div>
          )}
        </>
      )}

      {/* Last Run Summary (rendered outside scan block so it stays visible even after auto-eject clears the card) */}
      {lastSummary && (
        <div
          className={
            lastSummary.cancelled
              ? 'offline-notice'
              : lastSummary.import.files_failed > 0 ||
                  (lastSummary.stage_errors ?? 0) > 0 ||
                  (lastExpectedTotal > 0 &&
                    lastSummary.import.files_total !== lastExpectedTotal)
                ? 'error-banner'
                : lastSummary.import.files_moved === 0
                  ? 'offline-notice'
                  : 'ok-banner'
          }
          style={{ marginTop: 14 }}
        >
          <div>
            <strong>
              {lastSummary.cancelled
                ? 'Import cancelled'
                : lastSummary.import.files_moved === 0
                  ? 'Nothing new imported'
                  : 'Import finished'}
              : {lastSummary.import.files_moved} transferred,{' '}
              {lastSummary.import.files_skipped} skipped,{' '}
              {lastSummary.import.files_failed} failed (
              {formatBytes(lastSummary.import.bytes_transferred)} in{' '}
              {formatDurationMs(lastSummary.import.duration_ms)})
            </strong>
            {lastExpectedTotal > 0 &&
              lastSummary.import.files_total !== lastExpectedTotal && (
                <div style={{ marginTop: 4 }}>
                  • Import covered {lastSummary.import.files_total} of{' '}
                  {lastExpectedTotal} selected file(s) (
                  {lastSummary.import.files_moved +
                    lastSummary.import.files_skipped +
                    lastSummary.import.files_failed}{' '}
                  accounted for). Rescan to see what remains.
                </div>
              )}
            {lastSummary.notes.map((n, i) => (
              <div key={i} style={{ marginTop: 4 }}>
                • {n}
              </div>
            ))}
            {lastSummary.import.failures.slice(0, 5).map(([src, msg], i) => (
              <div key={`f${i}`} style={{ marginTop: 4 }}>
                • Failed: {src.split(/[\\/]/).pop()} — {msg}
              </div>
            ))}
            {lastSummary.import.failures.length > 5 && (
              <div style={{ marginTop: 4 }}>
                • …and {lastSummary.import.failures.length - 5} more failure(s) in Activity history
              </div>
            )}
          </div>
        </div>
      )}
    </div>
  );
};
