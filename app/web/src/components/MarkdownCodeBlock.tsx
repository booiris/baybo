import { createContext, useContext, useEffect, useMemo, useState } from 'react';
import { RiCheckLine, RiErrorWarningLine, RiFileCopyLine } from 'react-icons/ri';
import type { LanguageFn } from 'highlight.js';
import hljs from 'highlight.js/lib/core';
import bash from 'highlight.js/lib/languages/bash';
import c from 'highlight.js/lib/languages/c';
import cpp from 'highlight.js/lib/languages/cpp';
import csharp from 'highlight.js/lib/languages/csharp';
import css from 'highlight.js/lib/languages/css';
import diff from 'highlight.js/lib/languages/diff';
import go from 'highlight.js/lib/languages/go';
import java from 'highlight.js/lib/languages/java';
import javascript from 'highlight.js/lib/languages/javascript';
import json from 'highlight.js/lib/languages/json';
import kotlin from 'highlight.js/lib/languages/kotlin';
import markdown from 'highlight.js/lib/languages/markdown';
import objectivec from 'highlight.js/lib/languages/objectivec';
import php from 'highlight.js/lib/languages/php';
import python from 'highlight.js/lib/languages/python';
import ruby from 'highlight.js/lib/languages/ruby';
import rust from 'highlight.js/lib/languages/rust';
import sql from 'highlight.js/lib/languages/sql';
import swift from 'highlight.js/lib/languages/swift';
import typescript from 'highlight.js/lib/languages/typescript';
import xml from 'highlight.js/lib/languages/xml';
import yaml from 'highlight.js/lib/languages/yaml';

export const CODE_COPY_FEEDBACK_MS = 1200;

const LANGUAGES: Array<[string, LanguageFn]> = [
  ['bash', bash],
  ['c', c],
  ['cpp', cpp],
  ['csharp', csharp],
  ['css', css],
  ['diff', diff],
  ['go', go],
  ['java', java],
  ['javascript', javascript],
  ['json', json],
  ['kotlin', kotlin],
  ['markdown', markdown],
  ['objectivec', objectivec],
  ['php', php],
  ['python', python],
  ['ruby', ruby],
  ['rust', rust],
  ['sql', sql],
  ['swift', swift],
  ['typescript', typescript],
  ['xml', xml],
  ['yaml', yaml],
];

for (const [name, language] of LANGUAGES) {
  if (hljs.getLanguage(name) === undefined) hljs.registerLanguage(name, language);
}

const AUTO_LANGUAGES = LANGUAGES.map(([name]) => name);
const PLAIN_LANGUAGES = new Set(['text', 'plain', 'plaintext', 'txt', 'console', 'output']);

/** True while the surrounding `MarkdownBody`'s text is still streaming in.
 *  A growing block's `shown` changes every pacer tick, so the highlight memo
 *  can never hold — and an unclosed fence swallows the whole remaining stream,
 *  so "the growing block" is routinely the entire tail of the answer. On iOS
 *  the identical construction re-highlighted per tick until WebContent hit the
 *  2.2GB per-process jetsam limit (the white-flash loop); a desktop
 *  tab survives but stalls for seconds and churns GBs of GC garbage. While
 *  streaming, the block renders plain — React then patches one text node per
 *  tick instead of swapping the whole highlighted subtree — and the settle
 *  render colors it once. */
export const MarkdownStreamingContext = createContext(false);

/** Hard ceiling on what gets highlighted at all. `highlightAuto` allocates
 *  ~100MB of transient garbage per call at 64KB input (measured against this
 *  hljs build), and `highlightCode` also runs per keystroke for every block in
 *  the projects card editor (`markdownCodePlugin`). Past the cap the block is
 *  plain text — readable, just uncolored. */
const HIGHLIGHT_MAX_CHARS = 32 * 1024;

/** Unlabeled fences detect their language on a prefix, then highlight the full
 *  text with the single winning grammar — auto-detect over all 22 grammars
 *  holds every candidate's full result simultaneously and is ~20× slower. */
const DETECT_SLICE_CHARS = 4 * 1024;

export type HighlightedCode = {
  html: string;
  language: string | null;
};

export function highlightCode(code: string, requestedLanguage?: string | null): HighlightedCode | null {
  const requested = requestedLanguage?.trim().toLowerCase() ?? '';
  if (PLAIN_LANGUAGES.has(requested)) return null;
  if (code.length > HIGHLIGHT_MAX_CHARS) return null;
  try {
    if (requested !== '') {
      if (hljs.getLanguage(requested) === undefined) return null;
      const result = hljs.highlight(code, { language: requested, ignoreIllegals: true });
      return { html: result.value, language: result.language ?? null };
    }
    const detected = hljs.highlightAuto(code.slice(0, DETECT_SLICE_CHARS), AUTO_LANGUAGES).language;
    if (detected === undefined) return null;
    const result = hljs.highlight(code, { language: detected, ignoreIllegals: true });
    return { html: result.value, language: result.language ?? detected };
  } catch {
    return null;
  }
}

export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    const textarea = document.createElement('textarea');
    textarea.value = text;
    textarea.setAttribute('readonly', '');
    textarea.style.position = 'fixed';
    textarea.style.opacity = '0';
    (document.activeElement?.closest('dialog') ?? document.body).append(textarea);
    const previous = document.activeElement;
    try {
      textarea.select();
      return typeof document.execCommand === 'function' && document.execCommand('copy');
    } catch {
      return false;
    } finally {
      textarea.remove();
      if (previous instanceof HTMLElement) previous.focus({ preventScroll: true });
    }
  }
}

export function CopyTextButton({ text, label, className }: { text: string; label: string; className: string }) {
  const [feedback, setFeedback] = useState<{ text: string; ok: boolean }>();
  useEffect(() => {
    if (!feedback) return;
    const timer = window.setTimeout(() => setFeedback(undefined), CODE_COPY_FEEDBACK_MS);
    return () => window.clearTimeout(timer);
  }, [feedback]);
  const result = feedback?.text === text ? feedback.ok : undefined;
  const title = result === undefined ? label : result ? 'Copied' : 'Copy failed';
  const Icon = result === undefined ? RiFileCopyLine : result ? RiCheckLine : RiErrorWarningLine;
  return (
    <button
      type="button"
      className={className}
      onClick={() => void copyText(text).then((ok) => setFeedback({ text, ok }))}
      title={title}
      aria-label={title}
    >
      <Icon aria-hidden className={result === false ? 'text-err' : undefined} />
    </button>
  );
}

export function MarkdownCodeBlock({ code, language }: { code: string; language?: string | null }) {
  const shown = code.endsWith('\n') ? code.slice(0, -1) : code;
  return <CodeBlock code={shown} language={language} />;
}

export function CodeBlock({ code: shown, language, caption }: { caption?: string; code: string; language?: string | null }) {
  const streamingText = useContext(MarkdownStreamingContext);
  const highlighted = useMemo(
    () => (streamingText ? null : highlightCode(shown, language)),
    [shown, language, streamingText],
  );
  const label = caption ?? language?.trim() ?? '';
  return (
    <div className="md-code-block group/code">
      {label === '' ? null : <span className="md-code-language">{label}</span>}
      <CopyTextButton text={shown} label="Copy code" className="md-code-copy" />
      <pre>
        {highlighted === null ? (
          <code>{shown}</code>
        ) : (
          // highlight.js escapes source text before adding its own span markup.
          <code
            className={`hljs language-${highlighted.language ?? 'plain'}`}
            dangerouslySetInnerHTML={{ __html: highlighted.html }}
          />
        )}
      </pre>
    </div>
  );
}
