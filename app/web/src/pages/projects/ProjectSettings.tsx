import { useState } from 'react';

import { Button } from '../../components/Button';
import { ModalDialog } from '../../components/ModalDialog';
import { useAdminClient, useAuth } from '../../api/auth';
import { setProjectArchived, updateProject } from './api';
import type { Project } from './boardModel';
import {
  BUDGET_REFUSAL,
  TOKEN_BUDGET_REFUSAL,
  budgetHint,
  formatBudget,
  formatTokenBudget,
  parseBudget,
  parseTokenBudget,
  tokenBudgetHint,
} from './budgetModel';
import {
  agentsMayMergeHint,
  formatParallelIssueRuns,
  parallelIssueRunsHint,
  parseParallelIssueRuns,
} from './driverModel';
import { fieldLabel, textInput } from './CreateProjectForm';
import { MarkdownEditor } from './MarkdownEditor';
import { activityFor, useBoardActivity } from './useBoardActivity';

export function ProjectSettings({
  project,
  onClose,
  onSaved,
}: {
  project: Project;
  onClose: () => void;
  onSaved: (project: Project) => void;
}) {
  const client = useAdminClient();
  const { logout } = useAuth();
  const [name, setName] = useState(project.name);
  const [description, setDescription] = useState(project.description);
  const [budget, setBudget] = useState(formatBudget(project.daily_budget_micros));
  const [tokenBudget, setTokenBudget] = useState(formatTokenBudget(project.daily_budget_tokens));
  const [parallelIssueRuns, setParallelIssueRuns] = useState(formatParallelIssueRuns(project.max_parallel_issue_runs));
  const [agentsMayMerge, setAgentsMayMerge] = useState(project.agents_may_merge);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // Archiving is asked about before it happens; un-archiving is not. Only one
  // of the two takes a board away from everyone looking at it, and a question
  // in front of the restorative direction is a question nobody reads.
  const [confirmingArchive, setConfirmingArchive] = useState(false);
  const archived = project.archived_at_ms != null;
  // What the board has already spent against the ceilings being typed. The
  // two fields are the only place a ceiling is chosen, and choosing one
  // blind is how a board ends up stopped by a number nobody meant — see
  // `STAYS_STOPPED`. Fetched on open, like the switcher's own meter, and
  // absent is absent: a board with no spend today is left out of the
  // response and must read as zero rather than as unknown.
  const spent = activityFor(useBoardActivity(true, 0), project.id);

  async function save() {
    const micros = parseBudget(budget);
    if (micros === undefined) {
      setError(BUDGET_REFUSAL);
      return;
    }
    const tokens = parseTokenBudget(tokenBudget);
    if (tokens === undefined) {
      setError(TOKEN_BUDGET_REFUSAL);
      return;
    }
    const slots = parseParallelIssueRuns(parallelIssueRuns);
    if (slots === undefined) {
      setError('Parallel issue runs must be a whole number. Use 0 to stop the board starting work.');
      return;
    }
    setBusy(true);
    setError(null);
    const outcome = await updateProject(client, project.id, {
      name,
      description,
      daily_budget_micros: micros,
      daily_budget_tokens: tokens,
      max_parallel_issue_runs: slots,
      agents_may_merge: agentsMayMerge,
    });
    setBusy(false);
    if (outcome.kind === 'unauthorized') {
      logout();
      return;
    }
    if (outcome.kind === 'failed') {
      setError(outcome.message);
      return;
    }
    onSaved(outcome.value);
    onClose();
  }

  async function toggleArchive() {
    setBusy(true);
    setError(null);
    const outcome = await setProjectArchived(client, project.id, !archived);
    setBusy(false);
    if (outcome.kind === 'unauthorized') {
      logout();
      return;
    }
    if (outcome.kind === 'failed') {
      setError(outcome.message);
      return;
    }
    onSaved(outcome.value);
    onClose();
  }

  return (
    <>
      <ModalDialog label="Project settings" busy={busy} onDismiss={onClose} dismissOnBackdrop={false}>
        <header className="shrink-0 px-6 py-4 border-b border-line">
          <h2 className="font-medium">Project settings</h2>
          <p className="mt-1 text-xs text-ink-soft truncate" title={project.workdir}>
            Working directory <code>{project.workdir}</code>
          </p>
        </header>
        <fieldset disabled={busy} className="grid grid-cols-2 gap-5 overflow-y-auto min-h-0 px-6 py-5">
          <div className="col-span-2">
            <label className={fieldLabel} htmlFor="settings-name">
              Name
            </label>
            <input
              id="settings-name"
              className={textInput}
              value={name}
              disabled={archived}
              onChange={(event) => {
                setName(event.target.value);
              }}
            />
          </div>

          <div className="col-span-2">
            {/* A `<span>`, not a `<label>`: what it names is a ProseMirror
                surface rather than a form control, and the editor carries the
                same words as its own `aria-label`. */}
            <span className={fieldLabel}>Description</span>
            <div
              className={`w-full min-h-[3.5rem] px-3 py-2 border border-line rounded-xl focus-within:ring-2 focus-within:ring-accent/20 md-editor ${
                archived ? 'bg-canvas opacity-60' : 'bg-surface'
              }`}
            >
              <MarkdownEditor
                initialValue={project.description}
                ariaLabel="Description"
                placeholder="What this project is about"
                editable={!archived}
                onChange={setDescription}
              />
            </div>
          </div>

          <div>
            <label className={fieldLabel} htmlFor="settings-budget">
              Daily budget (USD)
            </label>
            <input
              id="settings-budget"
              className={textInput}
              value={budget}
              inputMode="decimal"
              disabled={archived}
              placeholder="e.g. 5.00 — empty for no ceiling"
              onChange={(event) => {
                setBudget(event.target.value);
              }}
            />
            <p className="mt-1 text-xs text-ink-soft leading-snug">
              {budgetHint(parseBudget(budget) ?? null, spent?.burn_micros ?? 0)}
            </p>
          </div>

          <div>
            <label className={fieldLabel} htmlFor="settings-token-budget">
              Daily token budget (tokens)
            </label>
            <input
              id="settings-token-budget"
              className={textInput}
              value={tokenBudget}
              inputMode="numeric"
              disabled={archived}
              placeholder="e.g. 2000000 — empty for no ceiling"
              onChange={(event) => {
                setTokenBudget(event.target.value);
              }}
            />
            <p className="mt-1 text-xs text-ink-soft leading-snug">
              {tokenBudgetHint(parseTokenBudget(tokenBudget) ?? null, spent?.burn_tokens ?? 0)}
            </p>
          </div>

          <div>
            <label className={fieldLabel} htmlFor="settings-parallel-issue-runs">
              Parallel issue runs
            </label>
            <input
              id="settings-parallel-issue-runs"
              className={textInput}
              value={parallelIssueRuns}
              inputMode="numeric"
              disabled={archived}
              onChange={(event) => {
                setParallelIssueRuns(event.target.value);
              }}
            />
            <p className="mt-1 text-xs text-ink-soft leading-snug">
              {parallelIssueRunsHint(parseParallelIssueRuns(parallelIssueRuns))}
            </p>
          </div>

          <div>
            <label className="flex items-center gap-1.5 text-[13px] cursor-pointer">
              <input
                type="checkbox"
                checked={agentsMayMerge}
                disabled={archived}
                onChange={(event) => {
                  setAgentsMayMerge(event.target.checked);
                }}
              />
              Agents may merge
            </label>
            <p className="mt-1 text-xs text-ink-soft leading-snug">
              {agentsMayMergeHint(agentsMayMerge)}
            </p>
          </div>
        </fieldset>
        {error !== null ? (
          <p role="alert" className="mx-6 mb-3 text-err text-sm break-words">{error}</p>
        ) : null}
        <footer className="flex items-center gap-2 shrink-0 px-6 py-3 border-t border-line bg-canvas">
          <Button
            type="button"
            disabled={busy}
            className="h-9 text-[13px]"
            onClick={() => {
              if (archived) void toggleArchive();
              else setConfirmingArchive(true);
            }}
          >
            {archived ? 'Unarchive' : 'Archive'}
          </Button>
          {archived ? <span className="text-xs text-ink-soft">Archived projects are read-only.</span> : null}
          <Button type="button" onClick={onClose} disabled={busy} className="ml-auto h-9 text-[13px]">
            Close
          </Button>
          {archived ? null : (
            <Button
              type="button"
              variant="primary"
              className="h-9 text-[13px]"
              disabled={busy || name.trim() === ''}
              onClick={() => void save()}
            >
              {busy ? 'Saving…' : 'Save'}
            </Button>
          )}
        </footer>
      </ModalDialog>

      {confirmingArchive ? (
        <ArchiveConfirm
          name={project.name}
          busy={busy}
          onCancel={() => {
            setConfirmingArchive(false);
          }}
          onConfirm={() => {
            setConfirmingArchive(false);
            void toggleArchive();
          }}
        />
      ) : null}
    </>
  );
}

/// What archiving costs, asked at the moment it is being decided. It sits over
/// the settings panel rather than replacing its buttons so the numbers being
/// archived stay on screen behind the question.
function ArchiveConfirm({
  name,
  busy,
  onCancel,
  onConfirm,
}: {
  name: string;
  busy: boolean;
  onCancel: () => void;
  onConfirm: () => void;
}) {
  return (
    <ModalDialog label="Archive project" compact busy={busy} onDismiss={onCancel}>
      <div className="overflow-y-auto px-6 py-5">
        <h3 className="font-medium wrap-anywhere">Archive {name}?</h3>
        <p className="mt-2 text-sm leading-relaxed text-ink-soft">
          The board leaves the switcher. Running cards finish and new work stops.
          You can unarchive the board with its cards and history intact.
        </p>
      </div>
      <footer className="flex justify-end gap-2 px-6 py-3 border-t border-line bg-canvas">
        <Button type="button" onClick={onCancel} disabled={busy} className="h-9 text-[13px]">
          Never mind
        </Button>
        <Button type="button" variant="primary" disabled={busy} onClick={onConfirm} className="h-9 text-[13px]">
          Archive it
        </Button>
      </footer>
    </ModalDialog>
  );
}
