import type { components } from './schema';

type Entry = components['schemas']['LlmModelEntry'];

// Older catalogs omit model_list. Current ones can include the default
// anywhere in the list, but pickers always show it first and only once.
export function entryModelIds(entry: Pick<Entry, 'model' | 'model_list'>): string[] {
  return [...new Set([entry.model, ...(entry.model_list ?? []).map((item) => item.model)])];
}
