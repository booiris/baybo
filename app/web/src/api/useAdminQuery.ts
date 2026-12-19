import { useEffect, useMemo, useReducer, useState } from 'react';
import { useAuth } from './auth';
import type { components } from './schema';

export type QueryResult<T> = { kind: 'ok'; data: T } | { kind: 'unauthorized' } | { kind: 'failed'; message: string };

export function networkMessage(error: unknown): string {
  return error instanceof Error ? `Network error: ${error.message}` : 'Network error contacting gateway';
}

export function responseErrorMessage(error: components['schemas']['ErrorBody'] | undefined, status: number) {
  const message = error?.error;
  return message !== undefined && message.length > 0 ? message : `HTTP Error ${status}`;
}

export function queryResult<T>({
  data,
  error,
  response,
}: {
  data?: T;
  error?: components['schemas']['ErrorBody'];
  response: Response;
}): QueryResult<T> {
  if (response.status === 401) return { kind: 'unauthorized' };
  if (!response.ok || error !== undefined || data === undefined) {
    return { kind: 'failed', message: responseErrorMessage(error, response.status) };
  }
  return { kind: 'ok', data };
}

// The memoized loader identifies the filters. Hide the previous result during
// render, before the effect for a new selection can run.
export function useAdminQuery<T>(load: (signal: AbortSignal) => Promise<QueryResult<T>>) {
  const { logout } = useAuth();
  const [revision, refresh] = useReducer((n: number) => n + 1, 0);
  const request = useMemo(() => ({ load, revision }), [load, revision]);
  const [settled, setSettled] = useState<{ request: typeof request; result: QueryResult<T> }>();

  useEffect(() => {
    const controller = new AbortController();
    const { signal } = controller;
    void request.load(signal).then(
      (result) => {
        if (signal.aborted) return;
        if (result.kind === 'unauthorized') logout();
        else setSettled({ request, result });
      },
      (error: unknown) => {
        if (!signal.aborted) setSettled({ request, result: { kind: 'failed', message: networkMessage(error) } });
      },
    );
    return () => controller.abort();
  }, [request, logout]);

  const current = settled?.request === request ? settled.result : undefined;
  return {
    data: current?.kind === 'ok' ? current.data : undefined,
    error: current?.kind === 'failed' ? current.message : null,
    loading: current === undefined,
    refresh,
    request,
  };
}
