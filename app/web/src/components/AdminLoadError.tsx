import { RiErrorWarningLine, RiRefreshLine } from 'react-icons/ri';
import { Button } from './Button';

export function AdminLoadError({ title, message, onRetry }: { title: string; message: string; onRetry: () => void }) {
  return (
    <div className="flex flex-1 flex-col items-center justify-center gap-4 overflow-y-auto p-6 text-center">
      <div role="alert" className="max-w-md text-sm">
        <RiErrorWarningLine aria-hidden className="mx-auto mb-3 size-7 text-err" />
        <p className="font-medium">{title}</p>
        <p className="mt-1 text-ink-soft wrap-anywhere">{message}</p>
      </div>
      <Button type="button" className="h-9" onClick={onRetry}>
        <RiRefreshLine aria-hidden /> Retry
      </Button>
    </div>
  );
}
