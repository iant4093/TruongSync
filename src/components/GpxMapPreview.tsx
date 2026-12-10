import React, { useEffect, useRef, useState } from 'react';
import * as maplibregl from 'maplibre-gl';
import maplibreWorkerUrl from 'maplibre-gl/dist/maplibre-gl-worker.mjs?url';
import 'maplibre-gl/dist/maplibre-gl.css';
import type { GeotagPlan } from '../types/api';

let workerConfigured = false;
function ensureMapLibreWorker() {
  if (workerConfigured) return;
  workerConfigured = true;
  if (typeof maplibreWorkerUrl === 'string' && maplibreWorkerUrl.length > 0) {
    maplibregl.setWorkerUrl(maplibreWorkerUrl);
  }
}

const DARK_STYLE_URL = 'https://tiles.openfreemap.org/styles/dark';

const OFFLINE_DARK_STYLE: maplibregl.StyleSpecification = {
  version: 8,
  sources: {},
  layers: [
    {
      id: 'offline-bg',
      type: 'background',
      paint: { 'background-color': '#171717' },
    },
  ],
};

/** Split a track at the antimeridian so segments never draw across the whole map. */
function splitAntimeridian(line: [number, number][]): [number, number][][] {
  const segments: [number, number][][] = [];
  let current: [number, number][] = [];
  for (const pt of line) {
    const prev = current[current.length - 1];
    if (prev && Math.abs(pt[0] - prev[0]) > 180) {
      if (current.length >= 2) segments.push(current);
      current = [pt];
    } else {
      current.push(pt);
    }
  }
  if (current.length >= 2) segments.push(current);
  return segments;
}

function buildGeoJson(plan: GeotagPlan) {
  const lineFeatures = plan.preview_lines.flatMap((line) =>
    splitAntimeridian(line).map((segment) => ({
      type: 'Feature' as const,
      properties: { kind: 'track' },
      geometry: { type: 'LineString' as const, coordinates: segment },
    })),
  );

  const photoFeatures = plan.items
    .filter((i) => i.status === 'matched' && i.lat != null && i.lon != null)
    .map((i) => ({
      type: 'Feature' as const,
      properties: { name: i.filename },
      geometry: { type: 'Point' as const, coordinates: [i.lon!, i.lat!] as [number, number] },
    }));

  return { lineFeatures, photoFeatures };
}

function applyPlanToMap(map: maplibregl.Map, plan: GeotagPlan) {
  const { lineFeatures, photoFeatures } = buildGeoJson(plan);
  const trackData = {
    type: 'FeatureCollection' as const,
    features: lineFeatures,
  };
  const photoData = {
    type: 'FeatureCollection' as const,
    features: photoFeatures,
  };

  // Per-layer add-missing: a source can outlive a partial layer failure
  // (style swap races), so layers are ensured independently of the
  // source-create branch instead of only being added with a fresh source.
  const ensureLayer = (id: string, def: Record<string, unknown>) => {
    if (!map.getLayer(id)) map.addLayer(def as never);
  };

  const trackSource = map.getSource('gpx-track') as maplibregl.GeoJSONSource | undefined;
  if (trackSource) {
    trackSource.setData(trackData);
  } else {
    map.addSource('gpx-track', { type: 'geojson', data: trackData });
  }
  ensureLayer('gpx-track-line', {
    id: 'gpx-track-line',
    type: 'line',
    source: 'gpx-track',
    paint: {
      'line-color': '#8fd19e',
      'line-width': 3,
      'line-opacity': 0.92,
    },
  });

  const photoSource = map.getSource('gpx-photos') as maplibregl.GeoJSONSource | undefined;
  if (photoSource) {
    photoSource.setData(photoData);
  } else {
    map.addSource('gpx-photos', {
      type: 'geojson',
      data: photoData,
      cluster: true,
      clusterRadius: 40,
      clusterMaxZoom: 14,
    } as never);
  }
  ensureLayer('gpx-photo-clusters', {
    id: 'gpx-photo-clusters',
    type: 'circle',
    source: 'gpx-photos',
    filter: ['has', 'point_count'] as never,
    paint: {
      'circle-radius': ['step', ['get', 'point_count'], 12, 10, 16, 20, 26] as never,
      'circle-color': '#ededed',
      'circle-stroke-width': 2,
      'circle-stroke-color': '#171717',
    },
  });
  ensureLayer('gpx-photo-cluster-count', {
    id: 'gpx-photo-cluster-count',
    type: 'symbol',
    source: 'gpx-photos',
    filter: ['has', 'point_count'] as never,
    layout: { 'text-field': ['get', 'point_count_abbreviated'] as never, 'text-size': 11 },
    paint: { 'text-color': '#171717' },
  });
  ensureLayer('gpx-photo-dots', {
    id: 'gpx-photo-dots',
    type: 'circle',
    source: 'gpx-photos',
    filter: ['!', ['has', 'point_count']] as never,
    paint: {
      'circle-radius': 5,
      'circle-color': '#ededed',
      'circle-stroke-width': 2,
      'circle-stroke-color': '#171717',
    },
  });

  const coords: [number, number][] = [];
  for (const line of plan.preview_lines) {
    for (const pt of line) coords.push(pt);
  }
  for (const f of photoFeatures) {
    coords.push(f.geometry.coordinates as [number, number]);
  }
  if (coords.length > 0) {
    // Largest-gap minimal arc: normalize longitudes to [0,360), find the
    // widest empty gap, and unwrap every point into the complementary arc
    // starting just after that gap. A track crossing ±180 (175 → -178)
    // spans ~7° this way; a track whose points start far from the arc
    // (the old first-coordinate unwrap) could span ~360° and never fit.
    const normLon = (lon: number): number => ((lon % 360) + 360) % 360;
    const sortedLons = Array.from(new Set(coords.map((c) => normLon(c[0])))).sort(
      (a, b) => a - b,
    );
    let largestGap = -1;
    let arcStart = sortedLons[0] ?? 0;
    for (let i = 0; i < sortedLons.length; i += 1) {
      const cur = sortedLons[i];
      const next =
        i + 1 < sortedLons.length ? sortedLons[i + 1] : (sortedLons[0] ?? 0) + 360;
      const gap = next - cur;
      if (gap > largestGap) {
        largestGap = gap;
        arcStart = normLon(next);
      }
    }
    const bounds = new maplibregl.LngLatBounds();
    for (const [lon, lat] of coords) {
      let u = normLon(lon);
      if (u < arcStart) u += 360;
      bounds.extend([u, lat]);
    }
    const span = bounds.getEast() - bounds.getWest();
    if (span <= 180) {
      map.fitBounds(bounds, { padding: 48, maxZoom: 14, duration: 0 });
    } else {
      // Points genuinely span most of the globe: fall back to a world view
      // instead of leaving the Oregon default center frozen on screen.
      map.fitBounds(new maplibregl.LngLatBounds([-180, -85], [180, 85]), {
        padding: 48,
        duration: 0,
      });
    }
  }
}

export const GpxMapPreview: React.FC<{ plan: GeotagPlan }> = ({ plan }) => {
  const containerRef = useRef<HTMLDivElement>(null);
  const mapRef = useRef<maplibregl.Map | null>(null);
  const planRef = useRef<GeotagPlan>(plan);
  const loadedRef = useRef(false);
  const fellBackRef = useRef(false);
  const needsFitRef = useRef(false);
  const [offlineMode, setOfflineMode] = useState(false);
  const [webglError, setWebglError] = useState(false);
  const [mapRetry, setMapRetry] = useState(0);

  planRef.current = plan;

  useEffect(() => {
    const el = containerRef.current;
    if (!el) return;

    loadedRef.current = false;
    fellBackRef.current = false;
    needsFitRef.current = false;
    setWebglError(false);
    setOfflineMode(false);
    let styleTimer: number | undefined;

    let map: maplibregl.Map;
    try {
      ensureMapLibreWorker();
      map = new maplibregl.Map({
        container: el,
        style: DARK_STYLE_URL,
        center: [-121.7, 45.37],
        zoom: 9,
        attributionControl: { compact: true },
      });
    } catch {
      setWebglError(true);
      return;
    }
    mapRef.current = map;

    const syncLayers = () => {
      // loadedRef latches ONLY after a successful apply: setting it before
      // permanently stranded missing layers when the first apply threw
      // (plan effect and style.load both considered the map ready).
      try {
        applyPlanToMap(map, planRef.current);
      } catch {
        // Style might still be swapping; leave loadedRef false for retry.
        return;
      }
      if (styleTimer !== undefined) window.clearTimeout(styleTimer);
      loadedRef.current = true;
      needsFitRef.current = el.offsetWidth === 0 || el.offsetHeight === 0;
    };

    // Cluster click handler registered ONCE per map here (not inside
    // applyPlanToMap, where every re-apply stacked another listener).
    const onClusterClick = (e: maplibregl.MapMouseEvent) => {
      try {
        const features = map.queryRenderedFeatures(e.point, {
          layers: ['gpx-photo-clusters'],
        });
        const clusterId = features[0]?.properties?.cluster_id as number | undefined;
        const src = map.getSource('gpx-photos') as maplibregl.GeoJSONSource | undefined;
        if (clusterId != null && src) {
          void src
            .getClusterExpansionZoom(clusterId)
            .then((zoom) => {
              const coords =
                features[0].geometry.type === 'Point'
                  ? features[0].geometry.coordinates
                  : null;
              if (coords) map.easeTo({ center: coords as [number, number], zoom });
            })
            .catch(() => undefined);
        }
      } catch {
        // ignore cluster clicks during style swaps
      }
    };
    try {
      map.on('click', 'gpx-photo-clusters', onClusterClick);
    } catch {
      // Layer may not exist yet on this MapLibre version; the delegated
      // listener is best-effort and applyPlanToMap adds the layer on load.
    }

    map.on('style.load', syncLayers);
    // If the remote style neither loads nor errors (hanging connection), fall
    // back to the blank offline style so the track is still visible.
    styleTimer = window.setTimeout(() => {
      if (!loadedRef.current && !fellBackRef.current) {
        fellBackRef.current = true;
        setOfflineMode(true);
        try {
          map.setStyle(OFFLINE_DARK_STYLE);
        } catch {
          // map already removed
        }
      }
    }, 8000);
    const resizeObserver =
      typeof ResizeObserver !== 'undefined'
        ? new ResizeObserver(() => {
            if (el.offsetWidth > 0 && el.offsetHeight > 0) {
              map.resize();
              if (needsFitRef.current && loadedRef.current) {
                // Clear needsFit only AFTER a successful re-apply: clearing
                // first lost the refit forever when the apply threw.
                try {
                  applyPlanToMap(map, planRef.current);
                  needsFitRef.current = false;
                } catch {
                  // ignore; next resize retries
                }
              }
            }
          })
        : null;
    resizeObserver?.observe(el);
    const onMapError = (ev: maplibregl.ErrorEvent) => {
      // Only fall back to blank dark style when the base style itself fails
      // to load (offline/unreachable). No !isStyleLoaded() clause: ANY
      // pre-load error (a glyph fetch blip on one layer) used to blank the
      // whole base map.
      const isStyleFailure =
        !loadedRef.current &&
        (ev.error?.message?.toLowerCase().includes('fetch') ||
          ev.error?.message?.toLowerCase().includes('network') ||
          ev.error?.message?.toLowerCase().includes('style'));
      if (!fellBackRef.current && isStyleFailure) {
        fellBackRef.current = true;
        setOfflineMode(true);
        try {
          map.setStyle(OFFLINE_DARK_STYLE);
        } catch {
          // map already removed / style swap raced
        }
      }
    };
    map.on('error', onMapError);

    return () => {
      if (styleTimer !== undefined) window.clearTimeout(styleTimer);
      resizeObserver?.disconnect();
      map.off('style.load', syncLayers);
      map.off('error', onMapError);
      try {
        map.off('click', 'gpx-photo-clusters', onClusterClick);
      } catch {
        // never registered (layer-less MapLibre versions)
      }
      map.remove();
      mapRef.current = null;
      loadedRef.current = false;
    };
  }, [mapRetry]);

  useEffect(() => {
    const map = mapRef.current;
    const el = containerRef.current;
    if (!map || !loadedRef.current) return;
    try {
      applyPlanToMap(map, plan);
      needsFitRef.current = Boolean(el && (el.offsetWidth === 0 || el.offsetHeight === 0));
    } catch {
      // Wait for style.load
    }
  }, [plan]);

  return (
    <div className="map-view-shell">
      <div className="map-status-pill">
        <span>{plan.track_point_count.toLocaleString()} GPX pts</span>
        <span>·</span>
        <span style={{ color: 'var(--ok)' }}>{plan.matched_count} matched</span>
        {plan.out_of_range_count > 0 && (
          <>
            <span>·</span>
            <span style={{ color: 'var(--warn-text)' }}>{plan.out_of_range_count} out of range</span>
          </>
        )}
        {plan.skipped_video_count > 0 && (
          <>
            <span>·</span>
            <span className="muted">{plan.skipped_video_count} videos skipped</span>
          </>
        )}
        {offlineMode && (
          <>
            <span>·</span>
            <span className="muted">Offline — showing GPX track without base map</span>
            <span>·</span>
            <button
              type="button"
              className="button"
              style={{ padding: '2px 8px', fontSize: 11 }}
              onClick={() => setMapRetry((n) => n + 1)}
            >
              Retry base map
            </button>
          </>
        )}
      </div>
      {webglError ? (
        <div
          className="map-canvas muted"
          style={{ display: 'grid', placeItems: 'center', fontSize: 12, padding: 16 }}
        >
          Map preview unavailable (WebGL disabled on this device) — matched coordinates are listed below.{' '}
          <button
            type="button"
            className="button"
            onClick={() => {
              // Clear the error FIRST so the container div remounts in the
              // same commit the retry effect runs (else its !el guard exits
              // before resetting and every Retry is a no-op).
              setWebglError(false);
              setMapRetry((n) => n + 1);
            }}
          >
            Retry
          </button>
        </div>
      ) : (
        <div ref={containerRef} className="map-canvas" />
      )}
    </div>
  );
};
