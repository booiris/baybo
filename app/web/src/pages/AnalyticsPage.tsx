import { formatTokens } from '../formatTokens';
import { useCallback, useMemo, useState } from 'react';
import {
  RiBarChartBoxLine,
  RiUploadLine,
  RiDownloadLine,
  RiHistoryLine,
  RiCpuLine,
  RiBrainLine,
  RiPriceTag3Line,
  RiDatabase2Line,
  RiLoader4Line,
  RiRefreshLine,
  RiTeamLine,
  RiMoneyDollarCircleLine,
} from 'react-icons/ri';
import type { IconType } from 'react-icons';
import {
  LineChart,
  Line,
  BarChart,
  Bar,
  XAxis,
  YAxis,
  CartesianGrid,
  Tooltip,
  ResponsiveContainer,
  Legend,
} from 'recharts';
import { MockToggle } from '../components/AdminTable';
import { AdminLoadError } from '../components/AdminLoadError';
import { Button } from '../components/Button';
import { SelectBox } from '../components/SelectBox';
import { useAdminClient } from '../api/auth';
import { queryResult, useAdminQuery, type QueryResult } from '../api/useAdminQuery';
import type { components } from '../api/schema';
import { useMockMode } from '../api/mock';

type AnalyticsResponse = components['schemas']['AnalyticsResponse'];

const RANGE_OPTIONS = [
  { value: 7, label: 'Last 7 days' },
  { value: 30, label: 'Last 30 days' },
  { value: 90, label: 'Last 90 days' },
] as const;

function MetricCard({
  title,
  value,
  icon: Icon,
  subtitle,
  colorClass = 'bg-surface',
}: {
  title: string;
  value: string | number;
  icon: IconType;
  subtitle?: string;
  colorClass?: string;
}) {
  return (
    <div className={`${colorClass} border border-line rounded-2xl p-5 flex flex-col justify-between`}>
      <div className="flex items-center justify-between mb-4">
        <span className="font-medium text-[13px] text-ink-soft">{title}</span>
        <div className="w-8 h-8 rounded-lg flex items-center justify-center bg-bubble text-accent">
          <Icon className="text-xl" />
        </div>
      </div>
      <div>
        <div className="text-2xl font-medium tabular-nums">{value}</div>
        {subtitle !== undefined && subtitle !== '' && <div className="text-xs text-ink-soft mt-1">{subtitle}</div>}
      </div>
    </div>
  );
}

function SectionTitle({ icon: Icon, title }: { icon: IconType; title: string }) {
  return (
    <h3 className="font-medium text-[1rem] mb-4 flex items-center gap-2">
      <Icon /> {title}
    </h3>
  );
}

const chartAxis = {
  axisLine: { stroke: 'var(--color-line)' },
  tickLine: false,
  tick: { fill: 'var(--color-ink-soft)', fontSize: 11 },
};

const chartTooltip = {
  backgroundColor: 'var(--color-surface)',
  border: 'none',
  borderRadius: 12,
  boxShadow: 'var(--shadow-panel)',
};

// `input_tokens` is ALREADY the whole prompt — the LLM layer normalises every
// provider so the prompt-cache buckets are a breakdown of it, not extra volume
// beside it (Anthropic reports them disjoint and `fold_anthropic_cache_into_total`
// folds them in; OpenAI/Gemini report them as a subset natively). The cache
// fields only say which billing tier each slice landed in.
function uncachedInput(row: {
  input_tokens: number;
  cached_input_tokens: number;
}): number {
  return Math.max(0, row.input_tokens - row.cached_input_tokens);
}

// Wire format is integer micro-USD (USD × 10^6). Divide here at the
// rendering boundary so the rest of the stack stays in exact integer
// math — no float drift across totals or chart aggregates.
function formatMicroUsd(microUsd: number): string {
  const usd = microUsd / 1_000_000;
  if (usd >= 1_000) return `$${usd.toFixed(0).toLocaleString()}`;
  if (usd >= 10) return `$${usd.toFixed(2)}`;
  return `$${usd.toFixed(4)}`;
}

// Build a synthetic mock AnalyticsResponse for DEV mock mode so the
// page is fully usable without a running backend.
function generateMockAnalytics(days: number): AnalyticsResponse {
  const until = new Date();
  const since = new Date(until.getTime() - days * 24 * 60 * 60 * 1000);
  const daily: AnalyticsResponse['daily'] = [];
  let totIn = 0;
  let totOut = 0;
  // Cost is in micro-USD on the wire — keep the mock generator in the
  // same unit so it reads back identically through formatMicroUsd.
  let totCostMicroUsd = 0;
  let totRecords = 0;
  let totCached = 0;
  let totCacheCreate = 0;
  for (let i = days - 1; i >= 0; i--) {
    const d = new Date(until);
    d.setDate(d.getDate() - i);
    const date = d.toISOString().split('T')[0];
    const input = Math.floor(Math.random() * 5000) + 1000;
    const output = Math.floor(Math.random() * 3000) + 800;
    // ~60% of input served from prompt cache, ~10% written into cache
    const cached = Math.floor(input * 0.6);
    const cacheCreate = Math.floor(input * 0.1);
    // Original mock rate: $0.0000035 per token ≈ 3.5 micro-USD/token.
    const costMicroUsd = Math.floor((input + output) * 3.5);
    const sessions = Math.floor(Math.random() * 50) + 5;
    daily.push({
      date,
      input_tokens: input,
      output_tokens: output,
      cached_input_tokens: cached,
      cache_creation_input_tokens: cacheCreate,
      cost_micro_usd: costMicroUsd,
      sessions_created: sessions,
    });
    totIn += input;
    totOut += output;
    totCached += cached;
    totCacheCreate += cacheCreate;
    totCostMicroUsd += costMicroUsd;
    totRecords += Math.floor(sessions * 1.5);
  }
  return {
    since: since.toISOString(),
    until: until.toISOString(),
    total_input_tokens: totIn,
    total_output_tokens: totOut,
    total_cached_input_tokens: totCached,
    total_cache_creation_input_tokens: totCacheCreate,
    total_cost_micro_usd: totCostMicroUsd,
    total_record_count: totRecords,
    daily,
    by_model: [
      {
        model: 'claude-sonnet-4-6',
        input_tokens: Math.floor(totIn * 0.7),
        output_tokens: Math.floor(totOut * 0.75),
        cached_input_tokens: Math.floor(totCached * 0.7),
        cache_creation_input_tokens: Math.floor(totCacheCreate * 0.7),
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.7),
        call_count: Math.floor(totRecords * 0.6),
      },
      {
        model: 'claude-haiku-4-5',
        input_tokens: Math.floor(totIn * 0.2),
        output_tokens: Math.floor(totOut * 0.18),
        cached_input_tokens: Math.floor(totCached * 0.2),
        cache_creation_input_tokens: Math.floor(totCacheCreate * 0.2),
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.15),
        call_count: Math.floor(totRecords * 0.3),
      },
      {
        model: 'gpt-4o',
        input_tokens: Math.floor(totIn * 0.1),
        output_tokens: Math.floor(totOut * 0.07),
        cached_input_tokens: Math.floor(totCached * 0.1),
        cache_creation_input_tokens: 0,
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.15),
        call_count: Math.floor(totRecords * 0.1),
      },
    ],
    by_reason: [
      {
        reason: 'chat',
        input_tokens: Math.floor(totIn * 0.8),
        output_tokens: Math.floor(totOut * 0.82),
        cached_input_tokens: Math.floor(totCached * 0.8),
        cache_creation_input_tokens: Math.floor(totCacheCreate * 0.8),
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.78),
        call_count: Math.floor(totRecords * 0.7),
      },
      {
        reason: 'compression',
        input_tokens: Math.floor(totIn * 0.15),
        output_tokens: Math.floor(totOut * 0.1),
        cached_input_tokens: Math.floor(totCached * 0.15),
        cache_creation_input_tokens: Math.floor(totCacheCreate * 0.15),
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.14),
        call_count: Math.floor(totRecords * 0.2),
      },
      {
        reason: 'tool',
        input_tokens: Math.floor(totIn * 0.05),
        output_tokens: Math.floor(totOut * 0.08),
        cached_input_tokens: Math.floor(totCached * 0.05),
        cache_creation_input_tokens: 0,
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.08),
        call_count: Math.floor(totRecords * 0.1),
      },
    ],
    by_reasoning_effort: [
      {
        reasoning_effort: 'high',
        input_tokens: Math.floor(totIn * 0.45),
        output_tokens: Math.floor(totOut * 0.5),
        cached_input_tokens: Math.floor(totCached * 0.45),
        cache_creation_input_tokens: Math.floor(totCacheCreate * 0.45),
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.45),
        call_count: Math.floor(totRecords * 0.4),
      },
      {
        reasoning_effort: 'medium',
        input_tokens: Math.floor(totIn * 0.4),
        output_tokens: Math.floor(totOut * 0.4),
        cached_input_tokens: Math.floor(totCached * 0.4),
        cache_creation_input_tokens: Math.floor(totCacheCreate * 0.4),
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.4),
        call_count: Math.floor(totRecords * 0.4),
      },
      {
        reasoning_effort: null,
        input_tokens: Math.floor(totIn * 0.15),
        output_tokens: Math.floor(totOut * 0.1),
        cached_input_tokens: Math.floor(totCached * 0.15),
        cache_creation_input_tokens: Math.floor(totCacheCreate * 0.15),
        cost_micro_usd: Math.floor(totCostMicroUsd * 0.15),
        call_count: Math.floor(totRecords * 0.2),
      },
    ],
  };
}

export function AnalyticsPage() {
  const isMock = useMockMode();
  const client = useAdminClient();
  const [days, setDays] = useState<number>(30);
  const load = useCallback(async (signal: AbortSignal): Promise<QueryResult<AnalyticsResponse>> => {
    if (isMock) return { kind: 'ok', data: generateMockAnalytics(days) };
    const until = new Date();
    const since = new Date(until.getTime() - days * 24 * 60 * 60 * 1000);
    return queryResult(await client.GET('/v1/analytics', {
      params: { query: { since: since.toISOString(), until: until.toISOString() } },
      signal,
    }));
  }, [client, days, isMock]);
  const { data, loading, error, refresh } = useAdminQuery(load);

  const chartData = useMemo(
    () =>
      (data?.daily ?? []).map((d) => ({
        ...d,
        total_input_tokens: d.input_tokens,
        // "Uncached" = anything not served from prompt cache. Cache *creation*
        // is the first-time write — at this call it is not a cache hit, so it
        // bills at the non-cached tier and is grouped here.
        uncached_input_tokens: uncachedInput(d),
      })),
    [data],
  );
  const last7Days = useMemo(() => chartData.slice(-7).reverse(), [chartData]);
  const totalSessions = useMemo(
    () => chartData.reduce((acc, d) => acc + d.sessions_created, 0),
    [chartData],
  );

  return (
    <div className="p-5 h-full flex flex-col overflow-y-auto bg-canvas">
      <div className="admin-header">
        <h2>Analytics</h2>
        <div className="flex items-center gap-3">
          <SelectBox
            aria-label="Date range"
            value={days}
            onChange={(e) => setDays(Number(e.target.value))}
            className="h-9"
          >
            {RANGE_OPTIONS.map((opt) => (
              <option key={opt.value} value={opt.value}>
                {opt.label}
              </option>
            ))}
          </SelectBox>
          {import.meta.env.DEV && <MockToggle />}
          <Button
            onClick={refresh}
            disabled={loading || isMock}
            className="h-9"
          >
            <RiRefreshLine className="text-lg shrink-0" /> Refresh
          </Button>
        </div>
      </div>

      {error !== null ? (
        <AdminLoadError title="Couldn't load analytics" message={error} onRetry={refresh} />
      ) : loading ? (
        <div role="status" className="flex flex-1 items-center justify-center gap-2 text-ink-soft text-sm">
          <RiLoader4Line className="animate-spin text-lg" /> Loading analytics…
        </div>
      ) : !data || (data.total_record_count === 0 && totalSessions === 0) ? (
        <div className="p-8 flex flex-col items-center justify-center h-full">
          <RiBarChartBoxLine className="text-6xl text-ink-soft mb-4" />
          <p className="text-ink-soft font-medium">No activity in this date range</p>
        </div>
      ) : (
        <>
          <div className="grid grid-cols-1 md:grid-cols-2 lg:grid-cols-4 gap-4 mb-5">
            <MetricCard
              title="Total Input Tokens"
              value={formatTokens(data.total_input_tokens)}
              icon={RiUploadLine}
              subtitle="Prompts & context (incl. cache)"
            />
            <MetricCard
              title="Output Tokens"
              value={formatTokens(data.total_output_tokens)}
              icon={RiDownloadLine}
              subtitle="Completions"
            />
            <MetricCard
              title="Cached Input"
              value={formatTokens(data.total_cached_input_tokens)}
              icon={RiDatabase2Line}
              subtitle={
                data.total_cache_creation_input_tokens > 0
                  ? `+ ${formatTokens(data.total_cache_creation_input_tokens)} cache writes`
                  : 'Prompt-cache hits'
              }
            />
            <MetricCard
              title="Total Cost"
              value={formatMicroUsd(data.total_cost_micro_usd)}
              icon={RiMoneyDollarCircleLine}
              subtitle={`${data.total_record_count.toLocaleString()} LLM calls`}
            />
          </div>

          <div className="bg-surface border border-line rounded-2xl p-5 flex flex-col mb-5 min-h-[400px]">
            <SectionTitle icon={RiBarChartBoxLine} title="Token Consumption Trend" />
            <div className="flex-1 w-full h-full min-h-[300px]">
              <ResponsiveContainer width="100%" height="100%">
                <LineChart data={chartData} margin={{ top: 5, right: 30, left: 20, bottom: 5 }}>
                  <CartesianGrid strokeDasharray="3 3" stroke="var(--color-line)" vertical={false} />
                  <XAxis
                    dataKey="date"
                    {...chartAxis}
                    dy={10}
                  />
                  <YAxis
                    yAxisId="tokens"
                    {...chartAxis}
                    tickFormatter={(v: number) => formatTokens(v)}
                    dx={-10}
                  />
                  <Tooltip
                    contentStyle={chartTooltip}
                    formatter={(value: number) => value.toLocaleString()}
                  />
                  <Legend
                    wrapperStyle={{
                      paddingTop: '20px',
                      fontWeight: 500,
                      fontSize: '11px',
                    }}
                  />
                  <Line yAxisId="tokens" type="monotone" dataKey="total_input_tokens" name="Input (total)" stroke="var(--color-accent)" strokeWidth={3} dot={{ r: 3 }} activeDot={{ r: 5 }} />
                  <Line yAxisId="tokens" type="monotone" dataKey="cached_input_tokens" name="Input (cached)" stroke="var(--color-ok)" strokeWidth={2} strokeDasharray="4 3" dot={{ r: 2 }} activeDot={{ r: 4 }} />
                  <Line yAxisId="tokens" type="monotone" dataKey="uncached_input_tokens" name="Input (uncached)" stroke="var(--color-warn)" strokeWidth={2} strokeDasharray="4 3" dot={{ r: 2 }} activeDot={{ r: 4 }} />
                  <Line yAxisId="tokens" type="monotone" dataKey="output_tokens" name="Output" stroke="var(--color-err)" strokeWidth={3} dot={{ r: 3 }} activeDot={{ r: 5 }} />
                </LineChart>
              </ResponsiveContainer>
            </div>
          </div>

          <div className="bg-surface border border-line rounded-2xl p-5 flex flex-col mb-5 min-h-[280px]">
            <div className="flex items-baseline justify-between mb-4">
              <SectionTitle icon={RiTeamLine} title="Sessions Created" />
              <span className="text-xs text-ink-soft">
                {totalSessions.toLocaleString()} total over {chartData.length} days
              </span>
            </div>
            <div className="flex-1 w-full min-h-[220px]">
              <ResponsiveContainer width="100%" height="100%">
                <BarChart data={chartData} margin={{ top: 5, right: 30, left: 20, bottom: 45 }}>
                  <CartesianGrid strokeDasharray="3 3" stroke="var(--color-line)" vertical={false} />
                  <XAxis
                    dataKey="date"
                    {...chartAxis}
                    dy={10}
                  />
                  <YAxis
                    allowDecimals={false}
                    {...chartAxis}
                    dx={-10}
                  />
                  <Tooltip
                    contentStyle={chartTooltip}
                  />
                  <Bar dataKey="sessions_created" name="Sessions" fill="var(--color-ok)" />
                </BarChart>
              </ResponsiveContainer>
            </div>
          </div>

          <div className="mb-8">
            <SectionTitle icon={RiHistoryLine} title="Last 7 Days Detail" />
            <div className="bg-surface border border-line rounded-2xl overflow-x-auto">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>Date</th>
                    <th className="text-right">Input</th>
                    <th className="text-right">Output</th>
                    <th className="text-right">Cached</th>
                    <th className="text-right">Cost</th>
                    <th className="text-right">Sessions</th>
                  </tr>
                </thead>
                <tbody>
                  {last7Days.length === 0 && (
                    <tr>
                      <td colSpan={6} className="px-6 py-8 text-center text-ink-soft text-[13px]">
                        No activity recorded.
                      </td>
                    </tr>
                  )}
                  {last7Days.map((day) => (
                    <tr key={day.date}>
                      <td>{day.date}</td>
                      <td className="text-right">{day.input_tokens.toLocaleString()}</td>
                      <td className="text-right">{day.output_tokens.toLocaleString()}</td>
                      <td className="text-right">
                        {day.cached_input_tokens.toLocaleString()}
                        {day.cache_creation_input_tokens > 0 && (
                          <span className="text-ink-soft">
                            {' '}
                            (+{day.cache_creation_input_tokens.toLocaleString()})
                          </span>
                        )}
                      </td>
                      <td className="text-right">{formatMicroUsd(day.cost_micro_usd)}</td>
                      <td className="text-right">{day.sessions_created}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>

          <div className="mb-10">
            <SectionTitle icon={RiCpuLine} title="Per-Model Breakdown" />
            <div className="bg-surface border border-line rounded-2xl overflow-x-auto">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>Model</th>
                    <th className="text-right">Calls</th>
                    <th className="text-right">Input</th>
                    <th className="text-right">Output</th>
                    <th className="text-right">Cached</th>
                    <th className="text-right">Cost</th>
                  </tr>
                </thead>
                <tbody>
                  {data.by_model.length === 0 && (
                    <tr>
                      <td colSpan={6} className="px-6 py-8 text-center text-ink-soft text-[13px]">
                        No LLM calls recorded in this window.
                      </td>
                    </tr>
                  )}
                  {data.by_model.map((m) => (
                    <tr key={m.model}>
                      <td>
                        <span className="font-medium break-all">{m.model}</span>
                      </td>
                      <td className="text-right">{m.call_count.toLocaleString()}</td>
                      <td className="text-right">{formatTokens(m.input_tokens)}</td>
                      <td className="text-right">{formatTokens(m.output_tokens)}</td>
                      <td className="text-right">
                        {formatTokens(m.cached_input_tokens)}
                        {m.cache_creation_input_tokens > 0 && (
                          <span className="text-ink-soft">
                            {' '}
                            (+{formatTokens(m.cache_creation_input_tokens)})
                          </span>
                        )}
                      </td>
                      <td className="text-right">{formatMicroUsd(m.cost_micro_usd)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>

          <div className="mb-10">
            <SectionTitle icon={RiBrainLine} title="Per-Thinking-Effort Breakdown" />
            <div className="bg-surface border border-line rounded-2xl overflow-x-auto">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>Thinking Effort</th>
                    <th className="text-right">Calls</th>
                    <th className="text-right">Input</th>
                    <th className="text-right">Output</th>
                    <th className="text-right">Cached</th>
                    <th className="text-right">Cost</th>
                  </tr>
                </thead>
                <tbody>
                  {data.by_reasoning_effort.length === 0 && (
                    <tr>
                      <td colSpan={6} className="px-6 py-8 text-center text-ink-soft text-[13px]">
                        No LLM calls recorded in this window.
                      </td>
                    </tr>
                  )}
                  {data.by_reasoning_effort.map((r) => (
                    <tr key={r.reasoning_effort ?? 'not-specified'}>
                      <td>
                        <span className="font-medium">
                          {r.reasoning_effort ?? 'Not specified'}
                        </span>
                      </td>
                      <td className="text-right">{r.call_count.toLocaleString()}</td>
                      <td className="text-right">{formatTokens(r.input_tokens)}</td>
                      <td className="text-right">{formatTokens(r.output_tokens)}</td>
                      <td className="text-right">
                        {formatTokens(r.cached_input_tokens)}
                        {r.cache_creation_input_tokens > 0 && (
                          <span className="text-ink-soft">
                            {' '}
                            (+{formatTokens(r.cache_creation_input_tokens)})
                          </span>
                        )}
                      </td>
                      <td className="text-right">{formatMicroUsd(r.cost_micro_usd)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>

          <div className="mb-10">
            <SectionTitle icon={RiPriceTag3Line} title="Per-Reason Breakdown" />
            <div className="bg-surface border border-line rounded-2xl overflow-x-auto">
              <table className="data-table">
                <thead>
                  <tr>
                    <th>Reason</th>
                    <th className="text-right">Calls</th>
                    <th className="text-right">Input</th>
                    <th className="text-right">Output</th>
                    <th className="text-right">Cached</th>
                    <th className="text-right">Cost</th>
                  </tr>
                </thead>
                <tbody>
                  {data.by_reason.length === 0 && (
                    <tr>
                      <td colSpan={6} className="px-6 py-8 text-center text-ink-soft text-[13px]">
                        No LLM calls recorded in this window.
                      </td>
                    </tr>
                  )}
                  {data.by_reason.map((r) => (
                    <tr key={r.reason}>
                      <td>
                        <span className="font-medium">{r.reason}</span>
                      </td>
                      <td className="text-right">{r.call_count.toLocaleString()}</td>
                      <td className="text-right">{formatTokens(r.input_tokens)}</td>
                      <td className="text-right">{formatTokens(r.output_tokens)}</td>
                      <td className="text-right">
                        {formatTokens(r.cached_input_tokens)}
                        {r.cache_creation_input_tokens > 0 && (
                          <span className="text-ink-soft">
                            {' '}
                            (+{formatTokens(r.cache_creation_input_tokens)})
                          </span>
                        )}
                      </td>
                      <td className="text-right">{formatMicroUsd(r.cost_micro_usd)}</td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          </div>
        </>
      )}
    </div>
  );
}
