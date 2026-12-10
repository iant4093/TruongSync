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

  const trackSource = map.getSource('gpx-track') as maplibregl.GeoJSONSource | undefined;
  if (trackSource) {
    trackSource.setData(trackData);
  } else {
    map.addSource('gpx-track', { type: 'geojson', data: trackData });
    map.addLayer({
      id: 'gpx-track-line',
      type: 'line',
      source: 'gpx-track',
      paint: {
        'line-color': '#8fd19e',
        'line-width': 3,
        'line-opacity': 0.92,
      },
    });
  }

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
    map.addLayer({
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
    map.addLayer({
      id: 'gpx-photo-cluster-count',
      type: 'symbol',
      source: 'gpx-photos',
      filter: ['has', 'point_count'] as never,
      layout: { 'text-field': ['get', 'point_count_abbreviated'] as never, 'text-size': 11 },
      paint: { 'text-color': '#171717' },
    });
    map.addLayer({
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
    map.on('click', 'gpx-photo-clusters', (e) => {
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
              const coords = features[0].geometry.type === 'Point' ? features[0].geometry.coordinates : null;
              if (coords) map.easeTo({ center: coords as [number, number], zoom });
            })
            .catch(() => undefined);
        }
      } catch {
        // ignore cluster clicks during style swaps
      }
    });
  }

  const bounds = new maplibregl.LngLatBounds();
  let hasCoords = false;
  // Antimeridian unwrap: shift each longitude by ±360 into the window
  // around the first coordinate so a track crossing ±180 (lon 175 → -178)
  // spans ~7° instead of ~353° and actually fits.
  const firstCoord =
    plan.preview_lines.find((l) => l.length > 0)?.[0] ??
    (photoFeatures[0]?.geometry.coordinates as [number, number] | undefined);
  const refLon = firstCoord ? firstCoord[0] : 0;
  const unwrapLon = (lon: number): number => {
    let u = lon;
    while (u - refLon > 180) u -= 360;
    while (u - refLon < -180) u += 360;
    return u;
  };
  for (const line of plan.preview_lines) {
    for (const pt of line) {
      bounds.extend([unwrapLon(pt[0]), pt[1]]);
      hasCoords = true;
    }
  }
  for (const f of photoFeatures) {
    const c = f.geometry.coordinates as [number, number];
    bounds.extend([unwrapLon(c[0]), c[1]]);
    hasCoords = true;
  }
  if (hasCoords) {
    const span = bounds.getEast() - bounds.getWest();
    if (span <= 180) {
      map.fitBounds(bounds, { padding: 48, maxZoom: 14, duration: 0 });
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
        attributionControl: false,
      });
    } catch {
      setWebglError(true);
      return;
    }
    mapRef.current = map;

    const syncLayers = () => {
      if (styleTimer !== undefined) window.clearTimeout(styleTimer);
      loadedRef.current = true;
      try {
        applyPlanToMap(map, planRef.current);
        needsFitRef.current = el.offsetWidth === 0 || el.offsetHeight === 0;
      } catch {
        // Style might still be swapping
      }
    };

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
                needsFitRef.current = false;
                try {
                  applyPlanToMap(map, planRef.current);
                } catch {
                  // ignore
                }
              }
            }
          })
        : null;
    resizeObserver?.observe(el);
    map.on('error', (ev) => {
      // Only fall back to blank dark style when the base style itself fails to load (offline/unreachable)
      const isStyleFailure =
        !loadedRef.current &&
        (ev.error?.message?.toLowerCase().includes('fetch') ||
          ev.error?.message?.toLowerCase().includes('network') ||
          ev.error?.message?.toLowerCase().includes('style') ||
          !map.isStyleLoaded());
      if (!fellBackRef.current && isStyleFailure) {
        fellBackRef.current = true;
        setOfflineMode(true);
        map.setStyle(OFFLINE_DARK_STYLE);
      }
    });

    return () => {
      if (styleTimer !== undefined) window.clearTimeout(styleTimer);
      resizeObserver?.disconnect();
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
