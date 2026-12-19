import { useDeferredValue, useEffect, useMemo, useRef, useState } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import { RiArrowDownSLine, RiArrowRightSLine, RiFileCopyLine, RiLink } from 'react-icons/ri';
import { CodeBlock, copyText } from '../MarkdownCodeBlock';
import { SearchBox } from '../SearchBox';
import { jsonRows, type FoldState } from './traceJsonRows';

const action = 'shrink-0 px-2 h-7 rounded-md text-xs text-ink-soft hover:text-ink hover:bg-hover';

function highlight(text: string, query: string) {
  const start = query ? text.toLowerCase().indexOf(query.toLowerCase()) : -1;
  if (start < 0) return text;
  return (
    <>
      {text.slice(0, start)}
      <mark className="bg-warn/25 text-ink">{text.slice(start, start + query.length)}</mark>
      {text.slice(start + query.length)}
    </>
  );
}

export function TraceJson({ value }: { value: unknown }) {
  const [raw, setRaw] = useState(false);
  const [search, setSearch] = useState('');
  const query = useDeferredValue(search.trim());
  const [fold, setFold] = useState<FoldState>({ depth: 3, exceptions: new Set() });
  const [expanded, setExpanded] = useState<string | null>(null);
  const [notice, setNotice] = useState('');
  const rows = useMemo(() => jsonRows(value, fold, query), [value, fold, query]);
  const scroller = useRef<HTMLDivElement>(null);
  const list = useVirtualizer({
    enabled: !raw,
    count: rows.length,
    getScrollElement: () => scroller.current,
    getItemKey: (i) => rows[i].path,
    estimateSize: () => 30,
    overscan: 10,
    initialRect: { width: 480, height: 600 },
  });
  useEffect(() => {
    if (scroller.current) scroller.current.scrollTop = 0;
  }, [query]);
  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(''), 1600);
    return () => window.clearTimeout(timer);
  }, [notice]);

  function copy(text: string, what: string) {
    void copyText(text).then((ok) => setNotice(ok ? what + ' copied' : 'Copy failed'));
  }

  function reset(depth: number) {
    setFold({ depth, exceptions: new Set() });
    setExpanded(null);
    setSearch('');
    if (scroller.current) scroller.current.scrollTop = 0;
  }

  function toggle(path: string, branch: boolean) {
    if (!branch || query) {
      setExpanded(expanded === path ? null : path);
      return;
    }
    const exceptions = new Set(fold.exceptions);
    if (exceptions.has(path)) exceptions.delete(path);
    else exceptions.add(path);
    setFold({ ...fold, exceptions });
  }

  if (raw) {
    return (
      <div className="flex flex-col gap-2">
        <button type="button" className={action + ' self-start'} onClick={() => setRaw(false)}>
          Back to fields
        </button>
        <CodeBlock language="json" code={JSON.stringify(value, null, 2)} />
      </div>
    );
  }

  return (
    <div className="h-full flex flex-col min-w-0 gap-2">
      <div className="flex items-center gap-1 flex-wrap">
        <SearchBox
          aria-label="Search JSON"
          placeholder="Find field or value…"
          className="h-8 rounded-md! min-w-36!"
          value={search}
          onChange={(e) => setSearch(e.target.value)}
        />
        {search && (
          <button type="button" className={action} onClick={() => setSearch('')}>
            Clear
          </button>
        )}
        <button type="button" className={action} onClick={() => reset(Infinity)}>
          Expand all
        </button>
        <button type="button" className={action} onClick={() => reset(1)}>
          Collapse all
        </button>
        <button type="button" className={action} onClick={() => setRaw(true)}>
          Raw
        </button>
        <button type="button" className={action} onClick={() => copy(JSON.stringify(value, null, 2), 'JSON')}>
          Copy JSON
        </button>
      </div>
      <div className="flex-1 min-h-0 relative rounded-lg bg-canvas">
        <div className="h-full overflow-auto py-0" ref={scroller}>
          {rows.length === 0 && <p className="p-4 text-sm text-ink-soft">No matching fields or values</p>}
          <div className="relative font-mono text-xs" style={{ height: list.getTotalSize() }}>
            {list.getVirtualItems().map((item) => {
              const row = rows[item.index];
              const { path, expandable, label } = row;
              const show = expanded === path;
              const branch = expandable && !query;
              const open = branch ? row.open : show;
              const color = expandable ? 'text-ink-soft' : typeof row.value === 'string' ? 'text-ok' : 'text-accent';
              return (
                <div
                  key={path}
                  ref={list.measureElement}
                  data-index={item.index}
                  className="absolute inset-x-0 top-0 hover:bg-hover group"
                  style={{
                    transform: 'translateY(' + item.start + 'px)',
                    paddingLeft: query ? 0 : Math.min(row.depth, 8) * 12,
                  }}
                >
                  <div className="flex items-center gap-1 pr-1 min-h-[30px]">
                    <button
                      type="button"
                      title={path}
                      aria-expanded={open}
                      onClick={() => toggle(path, expandable)}
                      className="pl-1 flex items-center gap-1 min-w-0 flex-1 text-left py-1"
                    >
                      <span className={branch ? 'text-ink-soft' : 'text-ink-soft/50'}>
                        {open ? <RiArrowDownSLine /> : <RiArrowRightSLine />}
                      </span>
                      <span className="truncate min-w-0">
                        <span className="text-ink">{highlight(query ? path : row.key, query)}</span>
                        <span className="text-ink-soft">: </span>
                        <span className={color}>{highlight(label, query)}</span>
                      </span>
                    </button>
                    <div className="flex opacity-0 group-hover:opacity-100 focus-within:opacity-100">
                      <button
                        type="button"
                        aria-label={'Copy path ' + path}
                        title="Copy path"
                        className={action}
                        onClick={() => copy(path, 'Path')}
                      >
                        <RiLink />
                      </button>
                      <button
                        type="button"
                        aria-label={'Copy value ' + path}
                        title="Copy value"
                        className={action}
                        onClick={() =>
                          copy(typeof row.value === 'string' ? row.value : JSON.stringify(row.value, null, 2), 'Value')
                        }
                      >
                        <RiFileCopyLine />
                      </button>
                    </div>
                  </div>
                  {show && !branch && (
                    <pre className="ml-5 mr-2 mb-2 p-2 bg-surface rounded-md max-h-64 overflow-auto whitespace-pre-wrap break-all">
                      {highlight(typeof row.value === 'string' ? row.value : JSON.stringify(row.value, null, 2), query)}
                    </pre>
                  )}
                </div>
              );
            })}
          </div>
        </div>
        <span
          role="status"
          className="absolute bottom-2 right-3 pointer-events-none bg-ink text-surface rounded-md text-xs px-2 py-1 empty:hidden"
        >
          {notice || (query ? (rows.length === 1 ? '1 match' : rows.length + ' matches') : '')}
        </span>
      </div>
    </div>
  );
}
