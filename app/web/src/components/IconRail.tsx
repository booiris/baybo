import { useSyncExternalStore } from 'react';
import { NavLink } from 'react-router-dom';
import {
  RiAlarmLine,
  RiBarChartBoxLine,
  RiChat3Line,
  RiCpuLine,
  RiFileList3Line,
  RiGitMergeLine,
  RiInstallLine,
  RiKanbanView2,
  RiLogoutBoxRLine,
} from 'react-icons/ri';
import type { IconType } from 'react-icons';
import { useAuth } from '../api/auth';
import { attentionSummary, needsAttention, useAttention } from '../pages/projects/useAttention';
import { installPrompt } from '../pwa/registerSW';

const railBtn =
  'flex shrink-0 size-9 items-center justify-center rounded-xl transition-colors';
const railIdle = 'text-ink-soft hover:bg-hover hover:text-ink';
const railActive = 'bg-selected text-accent';

const DESTINATIONS: { to: string; label: string; Icon: IconType }[] = [
  { to: '/projects', label: 'Projects', Icon: RiKanbanView2 },
  { to: '/logs', label: 'Log', Icon: RiFileList3Line },
  { to: '/traces', label: 'Trace', Icon: RiGitMergeLine },
  { to: '/cron', label: 'Cron', Icon: RiAlarmLine },
  { to: '/analytics', label: 'Analytics', Icon: RiBarChartBoxLine },
  { to: '/llm', label: 'LLM', Icon: RiCpuLine },
];

export function IconRail({ version }: { version?: string }) {
  const { logout } = useAuth();
  const waiting = useAttention();
  // Chromium hands the install prompt to whoever wants it; the rail is where a
  // user already looks for app-level actions. Absent everywhere else (Safari
  // installs via Share → Add to Home Screen), and gone once installed.
  const { canInstall } = useSyncExternalStore(
    installPrompt.subscribe,
    installPrompt.getSnapshot,
  );
  return (
    <aside className="w-12 shrink-0 bg-canvas flex flex-col items-center gap-3 py-3 overflow-y-auto">
      <NavLink
        to="/chat"
        title={version ? `Chat · Baybo v${version}` : 'Chat'}
        className={({ isActive }) => `${railBtn} ${isActive ? railActive : railIdle}`}
      >
        <RiChat3Line className="text-xl" />
      </NavLink>

      <div className="w-6 border-t border-line" />

      <nav className="flex flex-col items-center gap-1.5">
        {DESTINATIONS.map(({ to, label, Icon }) => {
          // A dot, not a count. The entry opens exactly one board, so any
          // number here is one the click cannot discharge — it said "3"
          // and stayed at "3" through everything the operator did on the
          // board it actually opened. The countable form of this signal
          // lives on the cards, where each number is one card away from
          // being cleared.
          const lit = to === '/projects' && needsAttention(waiting);
          return (
            <NavLink
              key={to}
              to={to}
              title={lit ? `${label} — ${attentionSummary(waiting)}` : label}
              className={({ isActive }) =>
                `relative ${railBtn} ${isActive ? railActive : railIdle}`
              }
            >
              <Icon className="text-xl" />
              {lit ? (
                <span
                  role="status"
                  aria-label={attentionSummary(waiting)}
                  className="absolute -top-0.5 -right-0.5 w-2.5 h-2.5 rounded-full ring-2 ring-canvas bg-err"
                />
              ) : null}
            </NavLink>
          );
        })}
      </nav>

      <div className="mt-auto flex flex-col items-center gap-1.5">
        {canInstall && (
          <button
            type="button"
            onClick={() => void installPrompt.prompt()}
            title="Install app"
            className={`${railBtn} ${railIdle}`}
          >
            <RiInstallLine className="text-xl" />
          </button>
        )}
        <button type="button" onClick={logout} title="Logout" className={`${railBtn} ${railIdle}`}>
          <RiLogoutBoxRLine className="text-xl" />
        </button>
      </div>
    </aside>
  );
}
