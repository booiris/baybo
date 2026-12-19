import { RiLoader4Line } from 'react-icons/ri';
import { useSearchParams } from 'react-router-dom';
import { useMockMode } from '../api/mock';
import { Button } from './Button';
import { SelectBox } from './SelectBox';

export function MockToggle({ onChange }: { onChange?: () => void }) {
  const isMock = useMockMode();
  const [params, setParams] = useSearchParams();

  function toggle() {
    const next = new URLSearchParams(params);
    if (isMock) next.delete('mock');
    else next.set('mock', 'true');
    setParams(next);
    onChange?.();
  }

  return (
    <Button variant={isMock ? 'primary' : 'default'} onClick={toggle} aria-pressed={isMock}>
      {isMock ? 'Mock: ON' : 'Mock: OFF'}
    </Button>
  );
}

const dateFormat = new Intl.DateTimeFormat('sv-SE');
const timeFormat = new Intl.DateTimeFormat(undefined, {
  hour: '2-digit',
  minute: '2-digit',
  second: '2-digit',
  hour12: false,
});

export function Timestamp({ iso, inline = false }: { iso: string; inline?: boolean }) {
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return <span>{iso}</span>;
  return (
    <time dateTime={iso} className="text-ink-soft tabular-nums whitespace-nowrap">
      {dateFormat.format(date)}
      {inline ? ' ' : <br />}
      {timeFormat.format(date)}
    </time>
  );
}

interface PaginationProps {
  label: string;
  empty?: string;
  live?: boolean;
  loading: boolean;
  offset: number;
  count: number;
  total: number;
  pageSize: number;
  pageSizes: readonly number[];
  onPageSize: (size: number) => void;
  onOffset: (offset: number) => void;
}

export function TablePagination({
  label, empty, live = false, loading, offset, count, total, pageSize, pageSizes, onPageSize, onOffset,
}: PaginationProps) {
  const end = offset + count;
  return (
    <footer className="flex flex-wrap items-center justify-between gap-3 px-4 py-3 border-t border-line text-[13px] text-ink-soft tabular-nums">
      <span role="status">
        {loading ? (
          <span className="flex items-center gap-2">
            <RiLoader4Line className="animate-spin" /> Loading {label}…
          </span>
        ) : total === 0 ? (
          empty ?? `No ${label}`
        ) : (
          <>
            {count === 0 ? 0 : offset + 1}–{end} of {total.toLocaleString()} {label}
            {live && <span className="ml-2 text-info">• live</span>}
          </>
        )}
      </span>
      <div className="flex items-center gap-2">
        <label className="flex items-center gap-2 mr-2">
          Per page
          <SelectBox
            value={pageSize}
            onChange={(event) => onPageSize(Number(event.target.value))}
            className="h-8"
          >
            {pageSizes.map((size) => <option key={size}>{size}</option>)}
          </SelectBox>
        </label>
        <Button
          onClick={() => onOffset(Math.max(0, offset - pageSize))}
          disabled={offset === 0 || loading}
          className="h-8"
        >
          Prev
        </Button>
        <Button
          onClick={() => onOffset(offset + pageSize)}
          disabled={end >= total || loading}
          className="h-8"
        >
          Next
        </Button>
      </div>
    </footer>
  );
}
