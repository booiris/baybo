import { lazy, Suspense, useEffect, useState, type ComponentType } from 'react';
import { Navigate, Route, Routes } from 'react-router-dom';
import { RiLoader4Line } from 'react-icons/ri';
import { IconRail } from './components/IconRail';
import { LoginScreen } from './components/LoginScreen';
import { useAuth } from './api/auth';

function PageUnavailable() {
  return (
    <div className="flex flex-1 flex-col items-center justify-center gap-3 text-sm">
      <p role="alert">This page couldn't load. Check your connection or reload to get the latest version.</p>
      <button type="button" className="text-accent hover:underline" onClick={() => window.location.reload()}>
        Reload page
      </button>
    </div>
  );
}

function routePage(load: () => Promise<ComponentType>) {
  return lazy(async () => ({ default: await load().catch(() => PageUnavailable) }));
}

const LogsPage = routePage(() => import('./pages/LogsPage').then(m => m.LogsPage));
const TraceHistory = routePage(() => import('./pages/TracesPage').then(m => m.TraceHistory));
const TracesPage = routePage(() => import('./pages/TracesPage').then(m => m.TracesPage));
const TraceSessionPage = routePage(() => import('./pages/TraceSessionPage').then(m => m.TraceSessionPage));
const CronPage = routePage(() => import('./pages/CronPage').then(m => m.CronPage));
const AnalyticsPage = routePage(() => import('./pages/AnalyticsPage').then(m => m.AnalyticsPage));
const LlmPage = routePage(() => import('./pages/LlmPage').then(m => m.LlmPage));
const ChatPage = routePage(() => import('./pages/ChatPage').then(m => m.ChatPage));
const ProjectsIndex = routePage(() => import('./pages/projects/ProjectsIndex').then(m => m.ProjectsIndex));
const ProjectBoardPage = routePage(() => import('./pages/projects/ProjectBoardPage').then(m => m.ProjectBoardPage));
const ColumnPage = routePage(() => import('./pages/projects/ColumnPage').then(m => m.ColumnPage));
const IssueDetailPage = routePage(() => import('./pages/projects/IssueDetailPage').then(m => m.IssueDetailPage));

export default function App() {
  const { token, client, logout } = useAuth();
  const [isValidating, setIsValidating] = useState(true);
  const [isValid, setIsValid] = useState(false);
  const [version, setVersion] = useState<string | undefined>();

  useEffect(() => {
    if (!token || !client) {
      setIsValid(false);
      setIsValidating(false);
      return;
    }

    setIsValidating(true);
    let canceled = false;

    async function validate() {
      try {
        const { data, response } = await client!.GET('/v1/status');
        if (canceled) return;
        if (response.status === 401) {
          logout();
          setIsValid(false);
        } else {
          setVersion(data?.version);
          setIsValid(true);
        }
      } catch {
        if (!canceled) setIsValid(true);
      } finally {
        if (!canceled) setIsValidating(false);
      }
    }

    void validate();
    return () => { canceled = true; };
  }, [token, client, logout]);

  if (!token) return <LoginScreen />;

  if (isValidating || !isValid) {
    return (
      <div className="flex items-center justify-center min-h-screen bg-canvas">
        <RiLoader4Line className="text-4xl text-ink-soft animate-spin" />
      </div>
    );
  }

  // One shell for every route: the global icon rail plus a content area.
  // Chat renders inside it as a [session sidebar | thread] row; the admin
  // pages render as their own flex-col columns.
  return (
    <div className="flex h-screen">
      <IconRail version={version} />
      <main className="flex-1 flex flex-col overflow-hidden bg-canvas min-w-0">
        <Suspense fallback={
          <div role="status" className="flex flex-1 items-center justify-center gap-2 text-sm text-ink-soft">
            <RiLoader4Line className="animate-spin text-lg" /> Loading page…
          </div>
        }>
          <Routes>
            <Route path="/" element={<Navigate to="/chat" replace />} />
            <Route path="/chat" element={<ChatPage />} />
            <Route path="/chat/:sessionId" element={<ChatPage />} />
            <Route path="/projects" element={<ProjectsIndex />} />
            <Route path="/projects/:pid" element={<ProjectBoardPage />} />
            <Route path="/projects/:pid/board/:status" element={<ColumnPage />} />
            <Route path="/projects/:pid/issues/:num" element={<IssueDetailPage />} />
            <Route path="/logs" element={<LogsPage />} />
            <Route path="/traces" element={<TraceHistory />}>
              <Route index element={<TracesPage />} />
              <Route path=":id" element={<TraceSessionPage />} />
            </Route>
            <Route path="/cron" element={<CronPage />} />
            <Route path="/analytics" element={<AnalyticsPage />} />
            <Route path="/llm" element={<LlmPage />} />
            <Route path="*" element={<Navigate to="/chat" replace />} />
          </Routes>
        </Suspense>
      </main>
    </div>
  );
}
