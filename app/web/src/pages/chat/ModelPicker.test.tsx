import { fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { describe, expect, it, vi } from 'vitest';

import { ModelPicker } from './ModelPicker';
import { sessionModelPin } from './modelPin';

const primary = {
  name: 'primary',
  available_efforts: ['low', 'medium', 'high'],
  provider: 'openai',
  model: 'standard',
  model_list: [{ model: 'mini' }, { model: 'standard' }, { model: 'mini' }],
};
const backup = { name: 'backup', provider: 'openai', model: 'mini' };

function setup(current = sessionModelPin({}), items: Parameters<typeof ModelPicker>[0]['catalog']['items'] = [primary, backup]) {
  const onSelect = vi.fn();
  const user = userEvent.setup();
  render(
    <ModelPicker
      catalog={{ default_name: items[0].name, items }}
      current={current}
      busy={false}
      onSelect={onSelect}
    />,
  );
  return { user, onSelect };
}

const button = (name: RegExp) => screen.getByRole('button', { name });
const trigger = () => button(/^model /i);

describe('chat model picker', () => {
  it('offers the default first, once, even with only one provider', async () => {
    const { user, onSelect } = setup(sessionModelPin({ last_effort: 'high' }), [primary]);
    expect(trigger()).toHaveTextContent('Default · standard');
    await user.click(trigger());
    await user.click(button(/^primary$/));
    expect(onSelect).not.toHaveBeenCalled();
    expect(screen.getAllByRole('button', { name: /^(standard|mini)$/ })).toEqual([
      button(/^standard$/),
      button(/^mini$/),
    ]);
    expect(button(/^standard$/)).toHaveAttribute('aria-current', 'true');
    await user.click(button(/^mini$/));
    expect(onSelect).toHaveBeenCalledWith({ llm: 'primary', model: 'mini', reasoning_effort: 'high' });
  });

  it('matches both entry and model, and only skips the exact pin', async () => {
    const { user, onSelect } = setup(sessionModelPin({ last_llm: 'primary', last_model: 'mini' }));
    expect(trigger()).toHaveTextContent('mini · primary');
    await user.click(trigger());
    await user.click(button(/^primary$/));
    expect(button(/^mini$/)).toHaveAttribute('aria-current', 'true');
    await user.click(button(/^mini$/));
    expect(onSelect).not.toHaveBeenCalled();
    await user.click(trigger());
    await user.click(button(/^backup$/));
    expect(button(/^mini$/)).toHaveAttribute('aria-current', 'false');
    expect(screen.queryByText('standard')).toBeNull();
    await user.click(button(/^mini$/));
    expect(onSelect).toHaveBeenCalledWith({ llm: 'backup', model: 'mini', reasoning_effort: null });
  });

  it('distinguishes following either default from pinning the concrete default ID', async () => {
    const { user, onSelect } = setup(sessionModelPin({
      last_llm: 'primary', last_model: 'mini', last_effort: 'low',
    }));
    await user.click(trigger());
    await user.click(button(/^primary$/));
    await user.click(button(/^standard$/));
    await user.click(trigger());
    await user.click(button(/^primary$/));
    await user.click(button(/Follow entry default/));
    await user.click(trigger());
    await user.click(button(/^Default · primary/));
    expect(onSelect.mock.calls).toEqual([
      [{ llm: 'primary', model: 'standard', reasoning_effort: 'low' }],
      [{ llm: 'primary', model: null, reasoning_effort: 'low' }],
      [{ llm: null, model: null, reasoning_effort: 'low' }],
    ]);
  });

  it('leaves the pin alone on Back and Escape and restores focus', async () => {
    const { user, onSelect } = setup(sessionModelPin({ last_llm: 'primary' }));
    await user.click(trigger());
    await user.click(button(/^primary$/));
    expect(button(/^standard$/)).toHaveAttribute('aria-current', 'true');
    await user.click(button(/Back to providers/));
    await user.click(button(/^backup$/));
    await user.keyboard('{Escape}');
    expect(trigger()).toHaveFocus();
    expect(trigger()).toHaveAttribute('aria-expanded', 'false');
    expect(onSelect).not.toHaveBeenCalled();
  });

  it('hides a lone model when there is no pin to clear', () => {
    setup(sessionModelPin({}), [backup]);
    expect(screen.queryByRole('button')).toBeNull();
  });

  it('uses provider order for a single model and accepts a drag or an explicit level', async () => {
    const { user, onSelect } = setup(sessionModelPin({}), [{
      ...backup, available_efforts: ['off', 'high', 'max'], reasoning_effort: 'high',
    }]);
    await user.click(trigger());
    const slider = screen.getByRole('slider', { name: 'Reasoning effort' });
    expect(slider).toHaveAttribute('aria-valuetext', 'high');
    expect(screen.queryByText('medium')).toBeNull();
    slider.setPointerCapture = vi.fn();
    fireEvent.pointerDown(slider, { button: 0, pointerId: 1 });
    fireEvent.change(slider, { target: { value: '1.25' } });
    expect(slider).toHaveValue('1.25');
    expect(slider).toHaveAttribute('aria-valuetext', 'high');
    fireEvent.change(slider, { target: { value: '1.75' } });
    expect(slider).toHaveValue('1.75');
    expect(slider).toHaveAttribute('aria-valuetext', 'max');
    expect(onSelect).not.toHaveBeenCalled();
    fireEvent.pointerUp(slider, { pointerId: 1 });
    expect(onSelect).toHaveBeenCalledExactlyOnceWith({ llm: null, model: null, reasoning_effort: 'max' });
    fireEvent.keyDown(slider, { key: 'ArrowLeft' });
    expect(onSelect).toHaveBeenLastCalledWith({ llm: null, model: null, reasoning_effort: 'off' });
  });

  it('resets only effort and drops an incompatible level on provider change', async () => {
    const { user, onSelect } = setup(
      sessionModelPin({ last_llm: 'primary', last_model: 'mini', last_effort: 'high' }),
      [primary, { ...backup, available_efforts: [] }],
    );
    await user.click(trigger());
    await user.click(button(/^Default$/));
    expect(onSelect).toHaveBeenCalledWith({ llm: 'primary', model: 'mini', reasoning_effort: null });
    await user.click(button(/^backup$/));
    expect(screen.queryByRole('slider')).toBeNull();
    await user.click(button(/^mini$/));
    expect(onSelect).toHaveBeenLastCalledWith({ llm: 'backup', model: 'mini', reasoning_effort: null });
  });

  it('can clear a stale model even after the catalog shrinks to one choice', async () => {
    const { user, onSelect } = setup(
      sessionModelPin({ last_llm: 'backup', last_model: 'retired' }),
      [backup],
    );
    expect(trigger()).toHaveTextContent('retired · backup');
    await user.click(trigger());
    await user.click(button(/^Default · backup$/));
    expect(onSelect).toHaveBeenCalledWith({ llm: null, model: null, reasoning_effort: null });
  });
});
