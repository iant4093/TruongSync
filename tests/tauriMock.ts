// Front-end tests without the app's backend: answers `invoke` calls from a small table and
// records them. Uses @tauri-apps/api/mocks, so components see a real Tauri window, and
// `listen` / `emit` work inside the page (events never reach a backend).
// Apps keep it at tests/tauriMock.ts.
//
//   import { mockCommands, resetTauriMock } from './tauriMock';
//   afterEach(resetTauriMock);
//   const calls = mockCommands({ settings_all: () => ({}), list_apps: () => [] });
//   // … render, click …
//   expect(calls).toContainEqual(['settings_set', { key: 'lastPage', value: 'updates' }]);
import { cleanup } from '@testing-library/react';
import { clearMocks, mockIPC, mockWindows } from '@tauri-apps/api/mocks';

type Handler = (args: Record<string, unknown>) => unknown;

/** Commands every app shares, answered the way a fresh install would. */
const SHARED: Record<string, Handler> = {
  settings_all: () => ({}),
  settings_set: () => null,
  get_theme: () => null,
  set_theme: () => null,
  log_error: () => null,
  recent_errors: () => [],
  request_quit: () => null,
  about_info: () => ({
    name: 'TruongTest',
    version: '1.0.0',
    system: 'Mac (aarch64)',
    data_folder: '/tmp/TruongTest',
  }),
  take_version_change: () => null,
  check_update_feed: () => ({ available: false, version: null, notes: null }),
  get_auto_update: () => ({ enabled: false, state: 'off', version: null, detail: null }),
  'plugin:app|version': () => '1.0.0',
  'plugin:app|name': () => 'TruongTest',
};

/**
 * Answers `invoke(cmd, args)` from `handlers` (plus the shared commands above) and returns the
 * list of calls made, as `[cmd, args]`. A command with no handler fails the call with a clear
 * error, so a test notices the component asked for something it didn't expect.
 */
export function mockCommands(handlers: Record<string, Handler>): Array<[string, unknown]> {
  const calls: Array<[string, unknown]> = [];
  mockWindows('main');
  mockIPC(
    (cmd, args) => {
      const payload = (args ?? {}) as Record<string, unknown>;
      calls.push([cmd, payload]);
      const handler = handlers[cmd] ?? SHARED[cmd];
      if (!handler) throw new Error(`No mock for command "${cmd}"`);
      return handler(payload);
    },
    { shouldMockEvents: true },
  );
  return calls;
}

/**
 * Unmounts what the test rendered, lets its last `listen` / `unlisten` calls finish, then
 * removes the mock. Use as `afterEach(resetTauriMock)`.
 */
export async function resetTauriMock() {
  cleanup();
  await new Promise((resolve) => setTimeout(resolve, 0));
  clearMocks();
}
