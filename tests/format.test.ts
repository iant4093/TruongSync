// Copy to tests/format.test.ts next to the app's src/lib/format.ts.
import { expect, it } from 'vitest';
import {
  formatBytes,
  formatClock,
  formatDuration,
  formatRelativeTime,
  plural,
} from '../src/lib/format';

it('formats sizes', () => {
  expect(formatBytes(512)).toBe('512 B');
  expect(formatBytes(4300)).toBe('4.2 KB');
  expect(formatBytes(38_600_000)).toBe('36.8 MB');
  expect(formatBytes(1.24 * 1024 ** 3)).toBe('1.24 GB');
  expect(formatBytes(null)).toBe('—');
});

it('formats lengths of time', () => {
  expect(formatDuration(450)).toBe('450 ms');
  expect(formatDuration(42_000)).toBe('42s');
  expect(formatDuration(185_000)).toBe('3m 05s');
  expect(formatDuration(3_840_000)).toBe('1h 04m');
  expect(formatClock(3_849_000)).toBe('1:04:09');
  expect(formatClock(42_000)).toBe('0:42');
});

it('formats how long ago', () => {
  const now = 1_800_000_000_000;
  expect(formatRelativeTime(now - 20_000, now)).toBe('Just now');
  expect(formatRelativeTime(now - 5 * 60_000, now)).toBe('5m ago');
  expect(formatRelativeTime(now + 10 * 60_000, now)).toBe('in 10m');
  expect(formatRelativeTime(null, now)).toBe('Never');
  expect(plural(1, 'photo')).toBe('1 photo');
  expect(plural(1200, 'photo')).toBe('1,200 photos');
});
