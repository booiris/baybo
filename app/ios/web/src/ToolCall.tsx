import { createContext, memo, useContext, useEffect, useRef, useState, type ReactNode } from "react";
import { useTranslation } from "react-i18next";
import { fetchToolCall } from "./bridge";
import { MarkdownCodeBlock } from "./MarkdownCodeBlock";
import type { ToolCallDetail, WorkStep } from "./types";

export const ToolSession = createContext<string | undefined>(undefined);

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function JsonBlock({ value, caption }: { value: unknown; caption: string }) {
  return <MarkdownCodeBlock code={JSON.stringify(value, null, 2)} language="json" caption={caption} />;
}

const ToolInput = memo(function ToolInput({ tool, input }: { tool?: string; input: unknown }) {
  const { t } = useTranslation();
  const caption = t("chat.toolInput");
  if (isRecord(input)) {
    const primary = tool === "Bash" ? "command" : tool === "Write" ? "content" : tool === "spawn_subagent" ? "prompt" : null;
    const text = primary && input[primary];
    if (primary && typeof text === "string") {
      const options = { ...input };
      delete options[primary];
      return (
        <>
          <MarkdownCodeBlock code={text} language={tool === "Bash" ? "bash" : "text"} caption={tool === "Bash" ? "$" : caption} />
          {Object.keys(options).length > 0 && (
            <details>
              <summary>{t("chat.toolOptions")}</summary>
              <JsonBlock value={options} caption="json" />
            </details>
          )}
        </>
      );
    }
    if (tool === "Edit") {
      const { old_string, new_string, ...options } = input;
      if (typeof old_string === "string" && typeof new_string === "string") {
        return (
          <>
            {Object.keys(options).length > 0 && <JsonBlock value={options} caption={t("chat.toolOptions")} />}
            <MarkdownCodeBlock language="diff" code={old_string.replace(/^/gm, "- ") + "\n" + new_string.replace(/^/gm, "+ ")} />
          </>
        );
      }
    }
  }
  return <JsonBlock value={input} caption={caption} />;
});

function bashResult(output: string) {
  try {
    const parsed: unknown = JSON.parse(output);
    if (!isRecord(parsed)) return;
    const { exit_code, stdout, stderr, ...extra } = parsed;
    if (typeof exit_code === "number" && typeof stdout === "string" && typeof stderr === "string") {
      return { exit_code, stdout, stderr, extra };
    }
  } catch {
    // Truncated output and failures before execution can be plain text.
  }
}

const ToolOutput = memo(function ToolOutput({ tool, result }: ToolCallDetail) {
  const { t } = useTranslation();
  if (!result) return null;
  const { output, elapsed_ms } = result;
  const bash = tool === "Bash" ? bashResult(output) : undefined;
  const text = bash?.stdout ?? output;
  return (
    <>
      {text && <MarkdownCodeBlock code={text} language="text" caption={bash ? "stdout" : t("chat.toolOutput")} />}
      {bash && bash.stderr !== "" && <MarkdownCodeBlock code={bash.stderr} language="text" caption="stderr" />}
      {!text && !Boolean(bash?.stderr) && <span>{t("chat.emptyOutput")}</span>}
      {bash && Object.keys(bash.extra).length > 0 && <JsonBlock value={bash.extra} caption={t("chat.toolOutput")} />}
      {(bash || elapsed_ms != null) && (
        <div className="tool-metrics">
          {bash && <span className={bash.exit_code === 0 ? undefined : "failed"}>{t("chat.exitCode", { code: bash.exit_code })}</span>}
          {elapsed_ms != null && <span>{elapsed_ms.toLocaleString()} ms</span>}
        </div>
      )}
    </>
  );
});

type Props = {
  step: Extract<WorkStep, { kind: "tool" }>;
  className: string;
  children: ReactNode;
  onToggle?: (open: boolean) => void;
};

export function ToolCall(props: Props) {
  const session = useContext(ToolSession);
  const { step: { callId, messageOrdinal, input }, className, children } = props;
  const remote = callId && messageOrdinal !== undefined ? session : undefined;
  if (remote === undefined && input === undefined) {
    return <div className={className}><span className="step-glyph">●</span>{children}</div>;
  }
  return <ExpandableCall key={JSON.stringify([session, messageOrdinal, callId])} {...props} session={remote} />;
}

function LoadingDetail() {
  const { t } = useTranslation();
  const [visible, setVisible] = useState(false);
  useEffect(() => {
    // Give local reads time to finish without flashing or announcing a status.
    const timer = window.setTimeout(() => setVisible(true), 150);
    return () => window.clearTimeout(timer);
  }, []);
  return visible ? <span role="status">{t("chat.loadingTool")}</span> : null;
}

function ExpandableCall({ step, session, className, children, onToggle }: Props & { session?: string }) {
  const { t } = useTranslation();
  const { input, callId, messageOrdinal, resultOrdinal } = step;
  const [open, setOpen] = useState(false);
  const [showOutput, setShowOutput] = useState(input === undefined);
  const [response, setResponse] = useState<{ data: ToolCallDetail; version: number | null }>();
  const [failedAt, setFailedAt] = useState<number | null>();
  const requested = useRef<number | null | undefined>(undefined);
  const version = resultOrdinal ?? null;
  const detail = response?.data;
  const failed = failedAt === version;
  const shownInput = input === undefined ? detail?.input : input;
  const needsLookup = shownInput === undefined || (showOutput && resultOrdinal !== undefined);

  useEffect(() => {
    if (!open || session === undefined || messageOrdinal === undefined || !needsLookup || requested.current === version) return;
    // Completion can overtake the input-only request.
    requested.current = version;
    void fetchToolCall(session, callId, messageOrdinal, resultOrdinal).then(
      (data) => {
        if (requested.current !== version) return;
        setResponse({ data, version });
        setFailedAt(undefined);
      },
      () => { if (requested.current === version) setFailedAt(version); },
    );
  }, [open, session, callId, messageOrdinal, resultOrdinal, version, needsLookup, failed]);

  return (
    <div className="tool-call">
      <button type="button" className={className} aria-expanded={open} onClick={() => {
        onToggle?.(!open);
        setOpen(!open);
      }}>
        <span aria-hidden className={`step-glyph work-chevron${open ? " open" : ""}`}>›</span>
        {children}
      </button>
      {open && (
        <div className="tool-detail md">
          {shownInput !== undefined && <ToolInput tool={step.tool ?? detail?.tool} input={shownInput} />}
          {session !== undefined && resultOrdinal !== undefined && shownInput !== undefined && (
            <button type="button" aria-expanded={showOutput} onClick={() => {
              onToggle?.(!showOutput);
              setShowOutput(!showOutput);
            }}>
              <span aria-hidden className={`work-chevron${showOutput ? " open" : ""}`}>›</span>
              {t(showOutput ? "chat.hideOutput" : "chat.showOutput")}
            </button>
          )}
          {needsLookup && (failed ? (
            <button type="button" className="failed" onClick={() => {
              requested.current = undefined;
              setFailedAt(undefined);
            }}>{t("chat.retryTool")}</button>
          ) : response?.version === version && detail?.result ? (
            <ToolOutput {...detail} />
          ) : <LoadingDetail key={version} />)}
        </div>
      )}
    </div>
  );
}
