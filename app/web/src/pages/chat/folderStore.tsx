import {
  createContext,
  useCallback,
  useContext,
  useEffect,
  useMemo,
  useRef,
  useState,
  type ReactNode,
} from 'react';
import type { Folder } from './types';

// Chat-list folders. The folder *list* is server state — seeded from
// `GET /v1/chat/folders` and replaced wholesale on every
// `Frame::FoldersChanged` snapshot (folders are few, so no patch-merge).
// Only the per-folder expansion state is client-local, persisted
// under a single `baybo.folders.expanded` localStorage key and synced
// across tabs via the storage event.

const EXPANDED_KEY = 'baybo.folders.expanded';

function readExpanded(): Set<string> {
  try {
    const raw = window.localStorage.getItem(EXPANDED_KEY);
    if (raw === null) return new Set();
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return new Set();
    return new Set(parsed.filter((x): x is string => typeof x === 'string'));
  } catch {
    return new Set();
  }
}

function writeExpanded(set: Set<string>): void {
  try {
    if (set.size === 0) {
      window.localStorage.removeItem(EXPANDED_KEY);
      return;
    }
    window.localStorage.setItem(EXPANDED_KEY, JSON.stringify([...set]));
  } catch {
    /* storage disabled; in-memory tracking still works this session */
  }
}

// Imperative handle. Stable across renders so the WS onFrame closure can
// capture it once; `replaceFolders` is the convergence seam.
interface FolderApi {
  /** Replace the server folder list wholesale (bootstrap + WS snapshot). */
  replaceFolders: (folders: Folder[]) => void;
  /** Flip a folder's expansion state. */
  toggleExpansion: (id: string) => void;
  ensureExpanded: (id: string) => void;
}

interface FolderState {
  folders: Folder[];
  expanded: Set<string>;
}

const FolderApiContext = createContext<FolderApi | null>(null);
const FolderStateContext = createContext<FolderState>({ folders: [], expanded: new Set() });

export function FolderProvider({ children }: { children: ReactNode }) {
  const [folders, setFolders] = useState<Folder[]>([]);
  const [expanded, setExpandedState] = useState<Set<string>>(() => readExpanded());
  const expandedRef = useRef<Set<string>>(expanded);
  expandedRef.current = expanded;

  const replaceFolders = useCallback((next: Folder[]) => {
    setFolders(next);
  }, []);

  // applyExpanded updates the ref synchronously before setState so two
  // mutations in one tick compose instead of clobbering through a stale ref.
  const applyExpanded = useCallback((fn: (cur: Set<string>) => Set<string>): void => {
    const next = fn(expandedRef.current);
    if (next === expandedRef.current) return;
    expandedRef.current = next;
    writeExpanded(next);
    setExpandedState(next);
  }, []);

  const toggleExpansion = useCallback(
    (id: string) =>
      applyExpanded((cur) => {
        const next = new Set(cur);
        if (next.has(id)) next.delete(id);
        else next.add(id);
        return next;
      }),
    [applyExpanded],
  );

  const ensureExpanded = useCallback(
    (id: string) => applyExpanded(cur => cur.has(id) ? cur : new Set(cur).add(id)),
    [applyExpanded],
  );

  // Ingest collapse-state writes from OTHER tabs (the storage event never
  // fires in the writer tab).
  useEffect(() => {
    const onStorage = (e: StorageEvent) => {
      if (e.key !== EXPANDED_KEY) return;
      const next = readExpanded();
      expandedRef.current = next;
      setExpandedState(next);
    };
    window.addEventListener('storage', onStorage);
    return () => window.removeEventListener('storage', onStorage);
  }, []);

  const api = useMemo<FolderApi>(
    () => ({ replaceFolders, toggleExpansion, ensureExpanded }),
    [replaceFolders, toggleExpansion, ensureExpanded],
  );
  const state = useMemo<FolderState>(() => ({ folders, expanded }), [folders, expanded]);

  return (
    <FolderApiContext.Provider value={api}>
      <FolderStateContext.Provider value={state}>{children}</FolderStateContext.Provider>
    </FolderApiContext.Provider>
  );
}

// Imperative handle for the WS onFrame closure + bootstrap. Does NOT
// re-render on folder change.
export function useFolderStore(): FolderApi {
  const ctx = useContext(FolderApiContext);
  if (!ctx) throw new Error('useFolderStore must be used inside <FolderProvider>');
  return ctx;
}

// Reactive folder list + expanded set for the sidebar.
export function useFolders(): FolderState {
  return useContext(FolderStateContext);
}
