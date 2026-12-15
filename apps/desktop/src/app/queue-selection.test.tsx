import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { MantineProvider } from '@mantine/core';
import { MemoryRouter } from 'react-router-dom';
import { beforeAll, expect, test } from 'vitest';
import { DesktopProvider } from './DesktopContext';
import { MOCK_SNAPSHOT_EVENT } from './desktop-client';
import { UploadQueuePage } from './pages/queue';

beforeAll(() => {
  window.matchMedia ??= (query: string) =>
    ({
      matches: false,
      media: query,
      onchange: null,
      addListener: () => {},
      removeListener: () => {},
      addEventListener: () => {},
      removeEventListener: () => {},
      dispatchEvent: () => false
    }) as MediaQueryList;
  globalThis.ResizeObserver ??= class {
    observe(): void {}
    unobserve(): void {}
    disconnect(): void {}
  };
});

const settle = async (action: () => void): Promise<void> => {
  await act(async () => {
    action();
    await new Promise((resolve) => setTimeout(resolve, 50));
  });
};

const selectionLabel = (): string => screen.getByText(/^\d+ selected$|^Select rows/).textContent ?? '';

// Every queue refresh (a background upload pass, a folder rescan) used to reset the checked rows.
test('checked queue rows survive a snapshot refresh and selecting a row', async () => {
  render(
    <MantineProvider>
      <MemoryRouter initialEntries={['/queue']}>
        <DesktopProvider>
          <UploadQueuePage />
        </DesktopProvider>
      </MemoryRouter>
    </MantineProvider>
  );
  await waitFor(() => screen.getByText(/^Needs Action \(5\)/));
  // The page opens on Working, then moves to Needs Action once the snapshot has loaded.
  await settle(() => {});

  const rowCheckboxes = (): HTMLInputElement[] => (screen.getAllByRole('checkbox') as HTMLInputElement[]).slice(1);
  for (const checkbox of rowCheckboxes()) {
    await settle(() => fireEvent.click(checkbox));
  }
  expect(selectionLabel()).toBe('5 selected');

  await settle(() => window.dispatchEvent(new Event(MOCK_SNAPSHOT_EVENT)));
  expect(selectionLabel()).toBe('5 selected');

  await settle(() => fireEvent.click(screen.getByText('1880115.csv')));
  expect(selectionLabel()).toBe('5 selected');
});
