import { RiLoader4Line } from 'react-icons/ri';
import { AdminLoadError } from '../../components/AdminLoadError';

export function ProjectLoadState({
  error,
  onRetry,
  title,
}: {
  error: string | null;
  onRetry: () => void;
  title: string;
}) {
  if (error !== null) return <AdminLoadError title={title} message={error} onRetry={onRetry} />;
  return (
    <div role="status" aria-label="Loading" className="flex flex-1 items-center justify-center">
      <RiLoader4Line className="text-3xl text-ink-soft animate-spin" />
    </div>
  );
}
