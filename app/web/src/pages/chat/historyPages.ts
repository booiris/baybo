import type { AdminClient } from '../../api/client';
import type { components } from '../../api/schema';
import { responseErrorMessage } from '../../api/useAdminQuery';

type Detail = components['schemas']['ChatSessionDetail'];

export interface HistoryPage {
  before: number;
  oldestOrdinal: number;
  hasMore: boolean;
  items: Detail['transcript'];
}

// The gateway ceiling. A history scan or a jump can cross many pages.
export const HISTORY_PAGE_LIMIT = 200;

// One reader per open session. The index can read ahead without mounting
// Markdown or fetching blobs. Scrolling and jumps consume the same pages.
export function historyReader(client: AdminClient, sessionId: string) {
  const pages = new Map<number, Promise<HistoryPage>>();
  const controllers = new Set<AbortController>();

  async function fetchPage(before: number, limit?: number): Promise<HistoryPage> {
    const controller = new AbortController();
    controllers.add(controller);
    try {
      const { data, error, response } = await client.GET('/v1/chat/sessions/{session_id}', {
        params: {
          path: { session_id: sessionId },
          query: { before_ordinal: before, limit },
        },
        signal: controller.signal,
      });
      if (!data) throw new Error(responseErrorMessage(error, response.status));
      const oldestOrdinal = data.oldest_ordinal ?? before;
      if (oldestOrdinal > before || (data.has_more && oldestOrdinal === before)) {
        throw new Error('The server returned the same history page.');
      }
      return { before, oldestOrdinal, hasMore: data.has_more, items: data.transcript };
    } finally {
      controllers.delete(controller);
    }
  }

  return {
    read(before: number, limit?: number) {
      const cached = pages.get(before);
      if (cached) return cached;
      const request = fetchPage(before, limit).catch((error: unknown) => {
        pages.delete(before);
        throw error;
      });
      pages.set(before, request);
      return request;
    },
    close() {
      for (const controller of controllers) controller.abort();
      pages.clear();
    },
  };
}
