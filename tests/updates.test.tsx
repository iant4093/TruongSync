import { afterEach, expect, it } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { UpdateSettingsCard } from '../src/components/UpdateSettingsCard';
import { mockCommands, resetTauriMock } from './tauriMock';

afterEach(resetTauriMock);

it('checks the update feed from Settings and offers the install', async () => {
  const calls = mockCommands({
    check_update_feed: () => ({ available: true, version: '1.0.200', notes: 'Fixes' }),
  });
  render(
    <UpdateSettingsCard
      appName="TruongSync"
      currentVersion="1.0.150"
      releasesUrl="https://github.com/iant4093/TruongSync/releases"
      autoUpdate
    />,
  );
  await act(async () => {
    fireEvent.click(screen.getByRole('button', { name: /Check for Updates/ }));
  });
  expect(calls.some(([cmd]) => cmd === 'check_update_feed')).toBe(true);
  expect(screen.getByText('v1.0.200')).toBeTruthy();
  expect(screen.getByRole('button', { name: /Download & Install Update/ })).toBeTruthy();
});
