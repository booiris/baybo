import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';
import { installMemoryLocalStorage } from '../../test/memoryStorage';
import { TraceWorkspace } from './TraceWorkspace';

function mount(turns = true) {
  return render(
    <TraceWorkspace header="Trace" overview="Overview" turns={turns ? 'Turns' : null} details="Inspector">
      <input aria-label="Search" />
    </TraceWorkspace>,
  );
}

const toggle = (name: string) => fireEvent.click(screen.getByRole('button', { name }));
const divider = (name: string) => screen.getByRole('separator', { name: name + ' width' });

beforeEach(() => {
  installMemoryLocalStorage();
  vi.spyOn(Element.prototype, 'clientWidth', 'get').mockReturnValue(1200);
  vi.stubGlobal('ResizeObserver', class {
    observe() {}
    disconnect() {}
  });
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe('TraceWorkspace', () => {
  it('keeps the tree mounted and restores panel visibility and width across visits', () => {
    const first = mount();
    const search = screen.getByLabelText('Search');
    toggle('Show Turns');
    fireEvent.keyDown(divider('Turns'), { key: 'ArrowRight' });
    const width = divider('Turns').getAttribute('aria-valuenow');
    toggle('Hide Details');
    expect(screen.getByLabelText('Search')).toBe(search);
    first.unmount();
    mount();
    expect(divider('Turns')).toHaveAttribute('aria-valuenow', width);
    expect(screen.queryByText('Inspector')).not.toBeVisible();
    toggle('Reset layout');
    expect(screen.getByText('Inspector')).toBeVisible();
    expect(screen.queryByRole('separator', { name: 'Turns width' })).toBeNull();
  });

  it('bounds keyboard resizing on either edge and omits the turns panel on a single turn', () => {
    mount(false);
    expect(screen.queryByRole('button', { name: 'Show Turns' })).toBeNull();
    const handle = divider('Details');
    for (const [key, limit] of [['End', 'aria-valuemax'], ['Home', 'aria-valuemin']]) {
      fireEvent.keyDown(handle, { key });
      expect(handle.getAttribute('aria-valuenow')).toBe(handle.getAttribute(limit));
    }
    const width = Number(handle.getAttribute('aria-valuenow'));
    fireEvent.keyDown(handle, { key: 'ArrowLeft' });
    expect(Number(handle.getAttribute('aria-valuenow'))).toBeGreaterThan(width);
  });

  it('remains usable when local storage is blocked', () => {
    vi.spyOn(window.localStorage, 'getItem').mockImplementation(() => { throw new Error('blocked'); });
    vi.spyOn(window.localStorage, 'setItem').mockImplementation(() => { throw new Error('blocked'); });
    mount();
    toggle('Show Turns');
    expect(divider('Turns')).toBeVisible();
  });
});
