import { useState, type FormEvent } from 'react';
import { RiArrowDownSLine, RiLoader4Line } from 'react-icons/ri';
import { Button } from './Button';
import { useAuth } from '../api/auth';
import { createAdminClient } from '../api/client';

export function LoginScreen() {
  const { login } = useAuth();
  const [token, setToken] = useState('');
  const [baseUrl, setBaseUrl] = useState(window.location.origin);
  const [showAdvanced, setShowAdvanced] = useState(false);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const onSubmit = async (e: FormEvent) => {
    e.preventDefault();
    if (!token.trim() || loading) return;

    setLoading(true);
    setError(null);

    try {
      const client = createAdminClient({ baseUrl, token: token.trim() });
      const { response, error: apiError } = await client.GET('/v1/status');

      if (response.status === 401) {
        setError('Invalid token');
      } else if (!response.ok) {
        setError(apiError?.error || `HTTP Error ${response.status}`);
      } else {
        login(token, baseUrl);
      }
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Network error contacting gateway');
    } finally {
      setLoading(false);
    }
  };

  const field = 'w-full rounded-xl border border-line bg-canvas px-3.5 py-3 text-sm focus:bg-surface focus:border-accent focus:outline-none';

  return (
    <div className="flex h-dvh overflow-auto bg-canvas p-5">
      <form onSubmit={onSubmit} className="m-auto w-full max-w-[420px] rounded-panel bg-surface p-6 sm:p-9 shadow-panel">
        <div className="flex flex-col items-center gap-2 mb-7">
          <img src="/pwa-192.png" alt="" className="size-14 rounded-2xl mb-1" />
          <h1 className="text-2xl font-medium tracking-tight">Baybo</h1>
          <p className="text-sm text-ink-soft">Connect to your gateway</p>
        </div>

        <label htmlFor="admin-token" className="block text-sm font-medium mb-2">
          Admin token
        </label>
        <input
          id="admin-token"
          type="password"
          autoFocus
          value={token}
          onChange={(e) => setToken(e.target.value)}
          placeholder="Paste your admin token"
          className={field}
        />
        <p className="mt-2 text-xs text-ink-soft">
          Get it with <code>baybo gateway token show</code>
        </p>

        <button
          type="button"
          onClick={() => setShowAdvanced((v) => !v)}
          aria-expanded={showAdvanced}
          className="mt-5 flex items-center gap-1 text-sm text-ink-soft hover:text-ink"
        >
          Advanced
          <RiArrowDownSLine className={showAdvanced ? 'rotate-180' : ''} />
        </button>

        {showAdvanced && (
          <div className="mt-3">
            <label htmlFor="gateway-url" className="block text-sm font-medium mb-2">
              Gateway base URL
            </label>
            <input
              id="gateway-url"
              type="url"
              value={baseUrl}
              onChange={(e) => setBaseUrl(e.target.value)}
              className={field}
            />
            <p className="mt-2 text-xs text-ink-soft">
              Change this only if your gateway runs on another origin.
            </p>
          </div>
        )}

        {error && (
          <div role="alert" className="mt-4 p-3 bg-err/10 text-err rounded-xl text-sm break-words">
            {error}
          </div>
        )}

        <Button type="submit" variant="primary" disabled={!token.trim() || loading} className="mt-6 w-full h-11">
          {loading ? <RiLoader4Line className="animate-spin text-xl" aria-label="Connecting" /> : 'Connect'}
        </Button>

        <p className="mt-5 text-xs leading-relaxed text-ink-soft">
          This browser stores your token in local storage. Rotate it with{' '}
          <code>baybo gateway token rotate</code>.
        </p>
      </form>
    </div>
  );
}
