import type { components } from '../../api/schema';

export type SessionModelPin = Required<components['schemas']['SetSessionModelRequest']>;

export function sessionModelPin(
  data: Pick<components['schemas']['SetSessionModelResponse'], 'last_llm' | 'last_model' | 'last_effort' | 'fast_mode'>,
): SessionModelPin {
  return {
    llm: data.last_llm ?? null,
    model: data.last_model ?? null,
    reasoning_effort: data.last_effort ?? null,
    fast_mode: data.fast_mode ?? false,
  };
}
