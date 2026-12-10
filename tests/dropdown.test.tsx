import { describe, expect, it, vi } from 'vitest';
import { fireEvent, render, screen } from '@testing-library/react';
import { Dropdown } from '../src/components/Dropdown';

describe('Dropdown active-option tracking', () => {
  it('Home/End move the highlight and Enter chooses the highlighted key', () => {
    const onChange = vi.fn();
    render(
      <Dropdown
        label="Choice"
        value="a"
        options={[
          ['a', 'Alpha'],
          ['b', 'Beta'],
          ['c', 'Gamma'],
        ]}
        onChange={onChange}
      />,
    );
    const trigger = screen.getByRole('combobox');
    fireEvent.click(trigger);
    fireEvent.keyDown(trigger, { key: 'End' });
    expect(trigger.getAttribute('aria-activedescendant')).toContain('-opt-2');
    fireEvent.keyDown(trigger, { key: 'Home' });
    expect(trigger.getAttribute('aria-activedescendant')).toContain('-opt-0');
    fireEvent.keyDown(trigger, { key: 'End' });
    fireEvent.keyDown(trigger, { key: 'Enter' });
    expect(onChange).toHaveBeenCalledWith('c');
  });

  it('highlight follows the option KEY across a same-length reorder', () => {
    const onChange = vi.fn();
    const { rerender } = render(
      <Dropdown
        label="Choice"
        value="a"
        options={[
          ['a', 'Alpha'],
          ['b', 'Beta'],
          ['c', 'Gamma'],
        ]}
        onChange={onChange}
      />,
    );
    const trigger = screen.getByRole('combobox');
    fireEvent.click(trigger);
    fireEvent.keyDown(trigger, { key: 'End' }); // highlight Gamma (key c)
    // Reorder: Gamma moves to index 0. Highlight must follow the key.
    rerender(
      <Dropdown
        label="Choice"
        value="a"
        options={[
          ['c', 'Gamma'],
          ['a', 'Alpha'],
          ['b', 'Beta'],
        ]}
        onChange={onChange}
      />,
    );
    expect(trigger.getAttribute('aria-activedescendant')).toContain('-opt-0');
    fireEvent.keyDown(trigger, { key: 'Enter' });
    expect(onChange).toHaveBeenCalledWith('c');
  });

  it('shrinking options clamps the highlight to a live option', () => {
    const onChange = vi.fn();
    const { rerender } = render(
      <Dropdown
        label="Choice"
        value="a"
        options={[
          ['a', 'Alpha'],
          ['b', 'Beta'],
          ['c', 'Gamma'],
        ]}
        onChange={onChange}
      />,
    );
    const trigger = screen.getByRole('combobox');
    fireEvent.click(trigger);
    fireEvent.keyDown(trigger, { key: 'End' }); // highlight Gamma
    rerender(
      <Dropdown
        label="Choice"
        value="a"
        options={[
          ['a', 'Alpha'],
          ['b', 'Beta'],
        ]}
        onChange={onChange}
      />,
    );
    const desc = trigger.getAttribute('aria-activedescendant') ?? '';
    expect(['-opt-0', '-opt-1'].some((s) => desc.endsWith(s))).toBe(true);
    fireEvent.keyDown(trigger, { key: 'Enter' });
    // Falls back to the selected option (Alpha == value): menu closes, no change event.
    expect(onChange).not.toHaveBeenCalled();
    expect(screen.queryByRole('listbox')).toBeNull();
  });
});
