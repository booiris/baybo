import { useCallback } from 'react';
import { Navigate } from 'react-router-dom';

import { useAdminClient } from '../../api/auth';
import { useAdminQuery } from '../../api/useAdminQuery';
import { ProjectLoadState } from './ProjectLoadState';
import { fetchProjects } from './api';
import { resolveLanding } from './boardModel';
import { readLastProjectId } from './lastProject';
import { CreateProjectForm } from './CreateProjectForm';

export function ProjectsIndex() {
  const client = useAdminClient();
  const load = useCallback(async (signal: AbortSignal) => {
    const result = await fetchProjects(client, false, signal);
    if (result.kind !== 'ok') return result;
    return { kind: 'ok' as const, data: resolveLanding(result.value, readLastProjectId()) };
  }, [client]);
  const { data: state, error, refresh } = useAdminQuery(load);

  if (state === undefined) {
    return <ProjectLoadState title="Couldn't load projects" error={error} onRetry={refresh} />;
  }
  if (state.kind === 'go') {
    return <Navigate to={`/projects/${encodeURIComponent(state.id)}`} replace />;
  }

  return (
    <div className="flex flex-1 min-h-0 overflow-y-auto p-6">
      <div className="m-auto w-full max-w-lg shrink-0">
        <h1 className="font-medium text-lg mb-1">Open a project</h1>
        <p className="text-ink-soft text-[13px] mb-4">
          A project is a working directory and a board. Leave the directory empty and one is
          created for you.
        </p>
        <CreateProjectForm />
      </div>
    </div>
  );
}
