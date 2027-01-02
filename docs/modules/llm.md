# llm - LLM Client Layer

## Overview

The `llm` crate is Baybo's infrastructure layer for LLM calls, wrapping the **rig** framework into a unified `LlmClient` interface.

Core responsibilities:

- Provide a unified invocation interface — upper layers call `LlmClient::chat()` or `chat_stream()` without caring about the backend provider
- Hide provider differences behind registry-style extension via `LlmProviderRegistry`
- Leverage rig's native function calling for structured tool-use responses

**Design constraint**: this crate is pure infrastructure with no business logic. It does not depend on `tools` or `skills`. It does depend on `baybo-security` — the `openai-subscription` provider reads its OAuth bundle from the `SecretVault`.

## Design Decisions

### rig-based completion with enum dispatch

`LlmClient` wraps `AnyCompletionModel`, an enum with one variant per provider — `OpenAI`, `Anthropic`, `Gemini`, `DeepSeek`, `Minimax`, a set of rig-backed hosts added via the `rig_provider_factory!` macro (xAI, Mistral, Cohere, Perplexity, Moonshot, Z.ai, XiaomiMiMo, Groq, Together, Ollama, llamafile, Hyperbolic, HuggingFace), `OpenAIResponses` (native Responses), `Opencode` (plan/model routing and per-call session headers), and `OpenAiSubscription` (the Sign in with ChatGPT token-sharing path, documented in [`llm-openai-subscription.md`](llm-openai-subscription.md)). The MiniMax provider uses rig's dedicated MiniMax client on its Anthropic-compatible surface (default base URL `https://api.minimaxi.com/anthropic`), sharing the Anthropic variant's cache-bucket folding and stream path; DeepSeek uses rig's dedicated `deepseek` provider (default `https://api.deepseek.com`) rather than the generic OpenAI-compatible path, because thinking mode requires `reasoning_content` round-tripped on assistant tool-call turns. This uses compile-time enum dispatch instead of trait objects — rig's `CompletionModel` trait is not object-safe (`Clone` + `impl Future`), and the deprecated `CompletionModelDyn` has been removed. Adding a new provider means adding an enum variant and a match arm.

`OpenAiSubscription` bypasses the rig adapter: it speaks the public Responses API directly over HTTP with dynamic OAuth registration; it plugs into the same enum dispatch as the rig providers — `LlmClient` builds the rig `CompletionRequest` normally, and `OpenAiSubscriptionCompletionModel` converts it into a Responses API request with custom auth and 401-refresh handling.

Subprocess-driven agents (the `claude` and `codex` binaries) are **not** LLM providers and live outside this crate. See [`external-agents.md`](../external-agents.md). In particular the `codex` external agent is a different thing from the `openai-subscription` provider: one shells out to a host CLI, the other speaks the Responses API in-process with its own Baybo application connection. Application authorization does not add a separate plan allowance.

### Streaming

`LlmClient::chat_stream()` returns `LlmStream`, a type-erased `futures::Stream<Item = Result<StreamEvent>>`. `StreamEvent` has five variants: `Text`, `ToolCall`, `Reasoning` (incremental delta), `ThinkingBlock(baybo_model::ContentBlock)` (complete structured reasoning block, preserved for providers that require thinking to be echoed back), and `Usage`. The stream maps rig's `StreamedAssistantContent` to these unified events, hiding provider-specific response types.

### Provider registry pattern

`LlmProviderRegistry` holds factory functions keyed by provider name. Built-in providers (OpenAI-subscription, OpenAI, Anthropic, Gemini, MiniMax, DeepSeek, OpenCode Zen, OpenCode Go, xAI, Mistral, Cohere, Perplexity, Moonshot, Z.ai, XiaomiMiMo, Groq, Together, Ollama, llamafile, Hyperbolic, HuggingFace) are registered by the crate itself. Registration order is picker order — `provider_names()` returns it verbatim and the setup wizard renders that — so `openai-subscription` is registered first: it is the only provider that needs no API key, and the wizard's menu shows ~12 provider rows at a time. New providers are added by implementing `LlmProviderFactory` and registering it.

Each factory declares `effort_wire(model)` and may override
`model_defaults(model)`. Metadata queries resolve through the registry without
credentials or network I/O; the dashboard and CLI use these same methods.
Effort declaration is required, including an explicit `Unwired` for providers
without support. Client construction captures the registered factory's dialect
before validating configured effort, so calls do not repeat metadata lookup.

### OpenCode Zen and Go

`opencode` is OpenCode Console's pay-as-you-go provider (formerly Zen);
`opencode-go` uses the Go subscription endpoint. Both are API-key providers
registered in the normal provider picker, so `baybo llm add` configures them
through the existing encrypted-vault flow. No OpenCode CLI is required.
The conventional environment variables are `OPENCODE_API_KEY` and
`OPENCODE_GO_API_KEY`, respectively; they remain separate so configuring Go
does not silently reuse a pay-as-you-go credential.

For environment-based configuration, add entries to `baybo.json`:

```json
{
  "llm": [
    {
      "name": "zen",
      "provider": "opencode",
      "model": "big-pickle",
      "api_key_env": "OPENCODE_API_KEY"
    },
    {
      "name": "go",
      "provider": "opencode-go",
      "model": "glm-5.3",
      "api_key_env": "OPENCODE_GO_API_KEY"
    }
  ],
  "default-llm": "go"
}
```

Use a bare model id (`glm-5.3`), without an `opencode-go/` prefix. The
wizard discovers models from the selected plan's `/v1/models` catalog;
structured-decision Jev models are excluded because they do not support chat.
Model availability depends on the account and can change.

Defaults are the API roots `https://opencode.ai/inference` and
`https://opencode.ai/inference/go`. A `base_url` override replaces that root,
before protocol-specific suffixes. Do not append `/v1`, `/chat/completions`,
or `/responses` to the configured root.

`providers/opencode.rs` owns the plan and model routing rules from the
[Console model table](https://opencode.ai/v2/docs/console/models/) and the
[Go endpoint table](https://opencode.ai/v2/docs/console/go/#endpoints).
GPT, Grok, and Muse Spark use Responses; Claude and selected Qwen/MiniMax
models use Messages; Gemini uses its native API; the remaining chat models
use rig's OpenAI Chat Completions adapter, preserving
`reasoning_content` across tool turns. Some models use different protocols
on Zen and Go. Both completion and streaming calls share the existing
protocol adapters, including cache-token accounting and reasoning effort.
Client construction and dashboard metadata share the model-specific vision
and effort defaults, so Go's GLM models do not inherit GPT-only effort levels.
One `OpencodeProviderFactory` with `Zen` and `Go` variants implements both
registrations; plan-specific routing stays inside that module.
The native Responses adapter preserves both tool item and call ids in an
opaque transcript tool handle, so the next request can reconstruct both.

OpenCode's Gemini surface emits `usageMetadata` objects without
`totalTokenCount` (often `{}`) on content chunks, a field rig 0.37 requires in
both the streaming and unary response types; rig then discards those SSE
events, text and function calls included, and rejects such a unary body. The
Gemini route therefore builds rig's Gemini client over
`opencode::gemini_usage::GeminiUsageClient`, an `HttpClientExt` around the
shared `reqwest::Client` that fills a missing total in (sum of the prompt,
candidates, thoughts and tool-use prompt counts) on every SSE `data:` payload
and unary JSON body before rig parses it, leaving everything else as sent.
Because that changes rig's client type parameter, the per-call model is the
`AnyCompletionModel::OpencodeGemini` variant; it shares the native `Gemini`
variant's completion and stream handling, and the native `gemini` provider
still uses plain `reqwest`.

Every request identifies itself as `baybo/<version>` and sends
`x-opencode-session`. Billed calls use their session cache key; calls without
one use a stable client-local id. Headers are constructed per call while the
underlying HTTP connection pool is shared, so concurrent conversations
cannot replace each other's session header. These implement Go's
[client requirements](https://opencode.ai/v2/docs/console/go/#where-can-i-use-it).

The catalog supplies model ids but no context or pricing metadata. Context
uses the shared provider fallback unless overridden in `model_list`.
Vision defaults conservatively to known native model families; other models
can opt in with `supports_vision`. Neither provider borrows OpenRouter's
prices: Go uses zero per-call pricing, and Zen also defaults to zero until
the operator sets per-model `pricing`. Set those overrides when monetary
budget enforcement is needed for Zen. Real token counts are recorded on
both providers.

### Gemini tool-call ids

Gemini's function calls carry no id, and rig 0.37 fills a call's id with the
function name in both its streaming and unary paths, then sends a tool
result's id back as `functionResponse.name`. Left alone, two calls to one tool
share an id in the transcript, and a conversation moved to or from another
provider breaks on ids that mean something else there. Both Gemini variants
(`Gemini` and `OpencodeGemini`) therefore adjust ids at the dispatch in
`AnyCompletionModel`, through `providers/gemini.rs`:

- **Inbound**: every tool call, streamed or unary, gets a fresh id of nine
  ASCII alphanumerics; the thought signature stays on the call (stamped, see
  below). Nine alphanumerics is Mistral's required shape, the strictest of the
  providers a conversation can move to, and also fits Anthropic's
  `^[a-zA-Z0-9_-]{1,64}$` and OpenAI's 40-character limit.
- **Outbound**: before rig builds the Gemini body, each tool result's id is
  replaced by the (sanitised) function name of the nearest preceding call with
  that id, so `functionResponse.name` names the function whatever provider
  minted the id. A result with no such call is left as is. rig sends only a
  call's name and arguments, so call ids never reach Gemini.

No other provider's request or response is touched. Transcripts written
before this fix can still hold repeated ids; context hydration disambiguates
them (see [`context.md`](context.md)).

### Gemini thought signatures

Gemini signs a turn's function calls (and thinking) with an opaque
`thoughtSignature` that must be replayed with the history, and it validates
the signatures it is sent. Measured against OpenCode's Gemini surface:

| Signature on a replayed function call | older turn | current turn |
|---|---|---|
| issued by this model | accepted | accepted |
| issued by another model | `Invalid thought signature` | `Invalid thought signature` |
| none | accepted | `Function call is missing a thought_signature` |
| `skip_thought_signature_validator` | accepted | accepted |

So a signature is only ever replayed to the model that issued it, and the
same two dispatch arms enforce that through `providers/gemini.rs`:

- **Inbound**: every signature on a tool call or reasoning block is stamped
  with the producing model, `baybo:gemini-sig:v1:<model>|<signature>`, before
  it reaches the transcript. Only the Gemini path writes or reads this format;
  other providers' converters ignore tool-call signatures.
- **Outbound**: a stamped signature whose model matches the request's model is
  unwrapped to the raw value. Any other tool-call signature, from another model
  or stored before stamping existed, becomes the placeholder
  `skip_thought_signature_validator`, and a model turn left with no signed call
  (one written by another provider, say) gets the placeholder on its first
  call. Thinking with a foreign signature is not sent; if it is the turn's only
  part it is sent unsigned.

This is what lets a conversation switch Gemini models, or fall back from a
pinned model that no longer exists, without every later request failing.
Stored rows are not rewritten; the decision is made per request.

### Cross-provider thinking replay

Transcripts store every provider's reasoning verbatim as
`ContentBlock::Thinking` (`Text`, `Summary`, `Redacted`) so traces stay
complete and a conversation can switch back to its original provider.
Replaying a foreign provider's thinking unmodified is both invalid and
expensive — rig 0.37's `Reasoning::display_text()` includes
`ReasoningContent::Redacted`, so plain-text `reasoning_content` / `thought`
adapters (DeepSeek, OpenAI Chat Completions, Gemini, Moonshot, Ollama,
Cohere) would otherwise send OpenAI's encrypted `reasoning` JSON blobs
verbatim as billable prompt text, while OpenAI Responses / xAI reject
`id: None` reasoning items and Anthropic rejects unsigned or foreign blocks.

`LlmClient::build_completion_request` therefore filters each stored
`ContentBlock::Thinking` against `AnyCompletionModel::reasoning_wire()`
(`ReasoningWire`) per request without mutating stored rows:

| Wire dialect | Providers | Replayed |
|---|---|---|
| `PlainText` | DeepSeek, OpenAI Chat Completions, Z.ai, XiaomiMiMo, Moonshot, Ollama, Cohere, Groq, Together, Hyperbolic, llamafile, OpenCode Chat, Mistral, Perplexity, HuggingFace | unsigned non-empty `Text` only (`Summary`, `Redacted`, and signed `Text` dropped) |
| `OpenAiSubscriptionResponses` | `OpenAiSubscription` | `Redacted` items whose JSON carries `"type": "reasoning"` |
| `EncryptedResponses` | `OpenAIResponses`, OpenCode Responses, `Xai` | blocks with `id: Some(_)` and no subscription JSON wrapper (`Redacted` mapped to `Encrypted`) |
| `AnthropicStrict` | `Anthropic`, OpenCode Messages (`claude-*`) | `id: None` non-Gemini signed `Text` and non-subscription `Redacted` |
| `AnthropicCompat` | `Minimax`, non-Claude OpenCode Messages | same as `AnthropicStrict`, plus unsigned non-empty `Text` |
| `Gemini` | `Gemini`, `OpencodeGemini`, OpenCode Gemini | `Text` only (`Summary` and `Redacted` dropped; per-model signature ownership enforced in `providers/gemini.rs`) |

### Tool results on the wire

baybo stores every tool result as its own `Role::Tool` row. The shared
request builder (`LlmClient::build_completion_request`, used by every
provider) sends a run of consecutive tool rows as **one** rig
`Message::User` holding all their `ToolResult` parts in stored order; the
rows themselves are not changed. Gemini requires it: a model content with N
`functionCall` parts must be followed by one content with exactly N
`functionResponse` parts, and rig 0.37 maps each message to one `Content`
with no merging, so one message per result was a `400 INVALID_ARGUMENT` on
every turn after a parallel call.

Only rows that hold nothing but tool results merge, and only with results
directly before them on the wire. A user message (an interjection) or an
assistant message between two results starts a new message, and so does a
legacy plain-text tool row — OpenAI's converter drops text that shares a
message with tool results. A system message goes to the preamble, not the
history, so it does not separate the results around it.

Every other converter already accepts several results in one message
(rig 0.37 unless noted):

| Path | Merged message becomes |
|------|------------------------|
| OpenAI Chat Completions (`OpenAI`, Z.ai, XiaomiMiMo, Moonshot, Groq, Together, Hyperbolic, llamafile, OpenCode chat models) | one `tool` message per result |
| DeepSeek, Mistral, Cohere, Ollama, HuggingFace | one tool message per result |
| OpenAI Responses (`OpenAIResponses`, OpenCode Responses models) | one `function_call_output` per result |
| `OpenAiSubscription` (baybo's own converter) | one `function_call_output` per result |
| Anthropic, MiniMax, OpenCode Messages models | one user message with N `tool_result` blocks |
| Gemini, OpenCode Gemini | one user content with N `functionResponse` parts |
| xAI | one `function_call_output` per result — but rig requires a `call_id` on every tool call and result, which the builder never sets, so xAI rejects any tool history in either shape |
| Perplexity | rejects tool results in any shape |

### Multimodal support

When a `BlobFetcher` is attached (`LlmClient::with_blob_fetcher`) and the model reports the required capability, `ContentBlock::Image` / `Audio` / `File` user blocks are materialised into real rig `Image` / `Audio` / `Document` content (base64-encoded blob bytes). Provider gates then match the actual wire adapter: Anthropic accepts base64 PDF documents but rejects audio and video; OpenAI Chat Completions accepts audio only on audio/realtime model families and does not receive PDFs; OpenAI subscription Responses accepts images and PDF `input_file`; Gemini accepts the existing native image, audio, and PDF paths. Images are also gated on **format** (`is_portable_image_type`): png, jpeg and webp are delivered and everything else `parse_image_media_type` admits — heic, heif, gif, svg — is stubbed **before the fetch**, on every provider. Those three are what every provider taking an inline image accepts; the rest each fail somewhere (rig's Anthropic converter errors on a HEIC, Gemini's on a GIF, OpenAI answers a 400 and documents only a *non-animated* GIF). A per-provider matrix would buy a HEIC on Gemini and a GIF on Anthropic for the cost of tracking every vendor's list, where one wrong entry costs a whole session. The gate exists because a refused image is never just the image: the converter's error (or the API's 400) fails the WHOLE request, and `build_completion_request` resends the whole history every turn, so one iPhone HEIC on an Anthropic session used to fail every turn after it — compaction included, since it replays the same prefix through the same client. A side pass that picks images itself rather than replaying the transcript (the conversation title) asks `LlmClient::delivers_image_block` — the same gates, answered from the block's metadata without a fetch — so, short of the blob fetch itself failing, it never hands the model a stub where a picture was meant. Video remains a `File` block and is stubbed because neither the OpenAI nor Anthropic chat path accepts native video input. That materialisation exists only in the ephemeral provider request: `session_messages` and trace input markers retain the original `BlobRef` metadata and never receive the base64 payload. Otherwise — no fetcher, missing capability, unsupported MIME type, or blob fetch failure — the block degrades to a descriptive text placeholder via the `multimodal` module (`[image: …]`-style stubs). `extract_text` joins text blocks for system/assistant message conversion.

Every stub slot (`filename`, `mime_type`, `blob_id`) goes through the same 120-character sanitizer the inlined-document wrapper uses, because the stub **is** the wrapper's fallback: a laxer stub would admit exactly the bytes the wrapper refuses.

### Delivery caps, and what the budget is charged

A media block costs the context window, so this crate owns both the gate and the price and `baybo-context` reads the price off it — one number, two enforcement points that cannot drift.

`content_block_tokens(block, audio)` is the single entry point; it dispatches to the arm below and applies the stub floor. `audio` is the bound model's `AudioDelivery` — `LlmClient::audio_delivery()`, the same gate the audio arm of delivery applies (`supports_vision` **and** `accepts_audio_content`). On `Stub` an audio block is charged its stub whatever it carries.

| kind | delivered while | charged |
| --- | --- | --- |
| native PDF | `1 ≤ pages ≤ MAX_PDF_PAGES` (12) **and** `bytes ≤ 8 MiB` | `pdf_document_tokens(page_count)` = `pages × 7,800` |
| audio | the model takes audio (`AudioDelivery::Native`) **and** `seconds ≤ MAX_AUDIO_SECONDS` (1,800) **and** `bytes ≤ 16 MiB` | `audio_tokens(duration_ms)` = `ceil(s) × 32`, clamped to the cap (a stored duration can come off the wire, so over-cap is no guaranteed stub); the stub on `AudioDelivery::Stub` |
| image | dimensions readable **and** priced `≤ IMAGE_TOKEN_CEILING` (9,288) **by the provider on the other end** **and** `bytes ≤ 5 MiB` | `image_tokens(width, height)` = the dearest of the three providers' tilings |
| inlined text document | always (no capability needed) | `inlined_document_tokens(filename, mime_type, size_bytes)` = template (85) + the two sanitized slots + escaped body, bounded by `MAX_INLINED_DOCUMENT_BYTES` (17,529) |
| anything undeliverable | — | the stub the block itself renders, bounded by `MAX_CONTENT_STUB_TOKENS` (1,505) |

**Every price is the block's own, never a flat worst case where the block carries the inputs.** The wrapper and the stub are charged from `filename` / `mime_type` / `blob_id` run through the same `sanitize_slot` delivery substitutes — an exact charge with no I/O. `MAX_INLINED_DOCUMENT_BYTES` and `MAX_CONTENT_STUB_TOKENS` survive as bounds only. Charged flat they were ~1,064 phantom tokens on every attachment: `MAX_MESSAGE_BATCH_ATTACHMENTS` is 64, so 64 × 1,695 = 108,480 on ONE message crossed a 128k window's 96,000 trigger, and 64 undeliverable `.zip`/`.mp4` blocks delivering ~70 bytes each were charged 96,320 against a real ~4,500. One such pass was measured taking a 25-message transcript to a single summary with every `File` block gone.

The PDF and audio caps are sized so one attachment cannot force a compaction on its own on the tightest window that accepts it (OpenAI's 128k → a 96,000-token trigger): 12 × 7,800 = 93,600 and 1,800 × 32 = 57,600, while 13 pages would be 101,400.

The page range starts at **one** because zero is a failed parse wearing a valid-looking price: a `/Pages` cycle loads fine and reports no pages, which prices as the stub floor and used to pass the `≤ 12` gate and get delivered.

Pages, seconds, pixels and bytes are **probed or stat'd, not declared** — `media_probe::{pdf_page_count, audio_duration_ms, image_dimensions}` plus `BlobStore::stat`, wired at every ingest point (`AttachFile`, the gateway's inbound conversion); pages, seconds and dimensions are re-derived here before delivery. An ingest probe reads at most the **delivery cap of the arm it is probing**, not the widest of them: above that cap the block is always stubbed, so a fact recovered from it would be a price charged for something that costs the stub.

Every probe — ingest **and** delivery — runs under `spawn_blocking`: each parser is CPU-bound over the whole payload (measured in release, 16 ms for a 501 KiB PDF and ~140 ms for one at the 8 MiB delivery cap) and `build_completion_request` re-walks the whole history every turn, so a delivery probe is paid per blob per turn. A panic inside the blocking task surfaces as a `JoinError` instead of unwinding through the reactor, and degrades to the same text stub an unreadable payload gets. A count recorded at ingest may only **refuse**, never admit — a `page_count` already over the cap stubs before the fetch, since that document can never be delivered and the walk would otherwise be re-paid every turn; a low claim buys nothing, because the gate still re-derives the count from the bytes.

`pdf_page_count` takes the **larger** of the page-tree walk and the declared `/Pages /Count`, because the caller reads it as an upper bound and a walk is a lower one. `Document::get_pages` silently drops pages four ways (an unresolvable kid or unreadable `/Type`, a traversal that stops after `objects.len()` steps, a subtree past depth 256, a kid that is neither `/Page` nor `/Pages`); any reduction landing inside `1..=12` passed the gate and was both priced low and delivered, so a 40-page document walked as 5 was charged 39,000 while the provider billed 312,000 — every turn, since the request is rebuilt from the whole history. `Document::load_metadata_mem` reads the declared count off the catalog without walking anything.

A byte cap cannot stand in for pages: measured across `cupsfilter`, classic-xref and PDF 1.5 object-stream producers, real documents run **10 to 4,007 bytes per page**, so a 64 KiB cap admits 16 pages or 6,658 depending on nothing an ingester can see. The byte caps above bound the parse and the base64'd request body, nothing more. A payload neither the block nor the probe can measure is not sent — an unpriceable attachment is what "audio costs 100 tokens, no cap" was.

An inlined text document is the one arm whose price *is* its byte count, since those bytes are delivered as prompt text — so `ContentBlock::File` carries a server-derived `size_bytes` and the arm charges `min(escaped size, 16 KiB)` plus the wrapper rather than the flat cap. Charging the cap regardless billed a 400-byte `.md` 17,529 tokens; six of them read as 105,178 and tripped compaction on a 128k window by themselves. A row with no size (persisted before the field, or a blob that would not stat) keeps the cap as its fallback.

`image_tokens(width, height)` is the dearest of the three tilings, because the block is priced once and any of them may be the model on the other end: **Gemini** tiles the raw pixel grid at 768 px with no downscaling, 258 per tile (3024×4032 phone photo → 24 tiles = 6,192); **OpenAI** scales the SHORT side to 768 and bills 85 + 170 per 512-px tile, which is `2 × ceil(long′/512)` tiles — "at most eight" holds only below an 8:3 aspect ratio, and a 1170×23400 iOS scrolling screenshot becomes 768×15360 = 60 tiles = 10,285; **Anthropic** downscales to a 1,568-px long edge and reads 28-px patches, bounded at 56 × 56 = 3,136 but the dearest of the three for a mid-size image (1000×1000 → 1,296 against Gemini's 1,032).

`IMAGE_TOKEN_CEILING` (36 tiles of a 4,096-px square = 9,288) is now **enforced**, not assumed. Delivery re-probes the fetched bytes and stubs any image it cannot measure or that prices above the ceiling, which is what makes the ceiling the honest fallback for a block carrying no dimensions. That gate reads the price **the model in hand would really charge** (`AnyCompletionModel::delivers_image`, whitelist per provider — anything unverified pays the maximum), the way the audio and PDF gates already read the model: the estimate above has to be the cross-provider maximum because it is computed with no model in sight, but gating delivery on that maximum drops an image on the dearest provider's price while the provider actually billed charges a fraction of it. A 24 MP iPhone photo (5712×4284 — the default camera output of an iPhone 15/16 Pro) is 12,384 Gemini tokens, 765 OpenAI ones and 2,352 Anthropic ones, and the gateway never downscales, so a cross-provider gate dropped the app's own primary photo on every provider with no signal to the user. (The iOS composer now re-encodes a HEIC to a ≤ 4,096 px JPEG — `app/ios/docs/attachments.md` — but a JPEG camera roll, a Files pick, the web client and every other channel still arrive at full size, which is why the gate stays per-provider.) `MAX_IMAGE_DOCUMENT_BYTES` cannot do that job: it bounds COMPRESSED bytes while every provider bills pixels, and under 5 MiB it admitted a routine 6000×4000 design export (48 tiles = 12,384), a 48 MP iPhone HEIF (88 tiles = 22,704) and a 12000×9000 flat render (192 tiles = 49,536). An edge cap alone would not have bounded it either — OpenAI's cost is driven by aspect, so a 1×4096 sliver is 12,288 tiles. The only quantity that bounds the price is the price.

Because that gate is per-provider, the ESTIMATE caps at the ceiling rather than falling to the stub above it. Charging the stub would say "delivery refuses this, so it costs nothing" — true only of the provider whose price is the maximum. The same 24 MP photo Gemini refuses is delivered by Anthropic at 2,352, and an image only ever ships where its own biller prices it at or under the ceiling, so the ceiling is a true upper bound on a delivered image and the cap never under-counts one.

### Observability constraints

`LlmResponse` carries provider reasoning/thinking, tool calls, and full output content. The trace layer records all of these: `output_content`, `thinking`, `tool_calls`, and token usage.

`BoundBilledLlm` hands `ChatRequest::reasoning_effort` directly to the cost recorder on both completion and streaming paths. This dimension records the request value as issued; it does not infer provider defaults or rewrite it from model-specific clamping.

`openai-subscription` prices every call at **$0 with real token counts**, and that is intentional rather than a gap in the snapshot: it has no entry in `openrouter_prefix.rs`, so `openrouter::pricing_for` returns `None` and `pricing_for_model` falls through to `flat_default_pricing`, whose default is zero. Any downstream gate that measures money — not tokens — is therefore inert for this provider; the same is true of any other provider missing from that table that does not override the default.

### Error handling

Rate-limit retries are not handled in `llm`. They are managed by `AgentLoop` through `ErrorHandler`. Timeout is configurable at the HTTP client level; upper-layer Turn monitoring can mark long-running calls as `Stuck`.

`llm` only classifies: `LlmError::is_retriable` is true for `Transient` and `RateLimited` alone. `status_to_error` maps a status to a variant — 408 and 5xx → `Transient`, 429 → `RateLimited`, 401/403 → `Auth`, any other 4xx → `BadRequest`. `rig_completion_to_error` routes rig's statused HTTP errors through it. rig's `ProviderError` carries no status: Gemini (and other rig converters) put a non-2xx body there on a unary call, and rig's stream adapters wrap the `Invalid status code …` error there when a stream fails to open — bare from the Gemini adapter, behind an `SSE Error: ` prefix from the Anthropic one (Anthropic, MiniMax, OpenCode Messages models). `provider_error_status` reads the status back from either shape — rig's status display (with or without that prefix), or a JSON body whose `error.code` is an HTTP status (Google's `{"error":{"code":400,"status":"INVALID_ARGUMENT"}}`, bare or in a one-element array) — and routes it through `status_to_error`, so a Gemini 400 surfaces at once instead of being retried ten times. A `ProviderError` with no readable status stays `Transient`, so an unrecognised 5xx still retries.

### Attempt budgets

`guard::with_call_guard` adds an execution-local `AttemptGuard` to the normal
billing guard. A client bound inside this scope retains the check when a
tool moves it into another task. Each chat and stream opening first awaits
policy readiness, then checks cost and rechecks live authority when reserving
a call. If policy became unavailable during the cost check, admission waits
and repeats both checks. Waiting or a rejection spends no attempt allowance.
[Workers](agent.md#native-worker)
propagate the same allowance into native child actors. A rejected call never
reaches a provider.

## Constraints

- Depends on `model` and `baybo-security` (the latter for the `openai-subscription` OAuth token vault), plus external crates `rig-core`, `reqwest`, `futures`, `serde`, `tokio`, `chrono`, `url`, and similar HTTP/serialization utilities
- Does not depend on `cost` — the dependency is one-directional (`cost` → `llm`): `cost` injects opaque `CostHooks` (admission guard + usage recorder) that `llm`'s `BoundBilledLlm` runs around every call, so a successful return guarantees the spend was recorded
- Does not depend on `baybo-storage` / `baybo-session`
- API keys should use environment-variable placeholders and must not be stored directly in config files

## Collaboration

| Module | Role |
|--------|------|
| `agent` | `AgentLoop` calls `chat()` / `chat_stream()` through the `BillableLlm` / `BoundBilledLlm` billing wrapper and handles retries via `ErrorHandler` |
| `cost` | Consumes `TokenUsage` and `ModelPricing` to calculate per-call cost |
| `context` | Provides compressed message history for `ChatRequest` |
