# Models

`aj-models` holds the model catalog, credentials and the provider adapters.
This page states the contracts users and callers depend on. The types are in
`src/aj-models/src` and are documented there.

## 1. Catalog

The catalog is data, not code. A model is identified by its provider ID and
model ID. The same model ID may appear under two providers, for example
`openai` and `openai-codex`, which use different credentials and base URLs.

The catalog is assembled when AJ starts, in this order:

1. **The catalog file.** `~/.aj/models.json` when it exists and parses.
   Otherwise the seed bundled with the binary
   (`src/aj-models/data/models.json`). A file that fails to parse logs a
   warning and the seed is used.
2. **Bundled model lists** for models that models.dev does not index:
   `data/codex.json` for the `openai-codex` provider and
   `data/anthropic.json` for restricted Anthropic models.
3. **Delegation defaults** from the pinned Codex catalog, section 1.4.
4. **Bundled overrides** (`data/overrides.json`), section 1.2.
5. **User-defined models** (`~/.aj/models-custom.json`), section 2.

A catalog whose `updated_at` is more than 90 days old logs a warning that
recommends `aj update-models`. AJ never refreshes the catalog by itself.

### 1.1 Catalog file

```json
{
  "updated_at": 1745280000000,
  "source": "models.dev",
  "models": [
    {
      "id": "claude-sonnet-4-6-20260101",
      "name": "Claude Sonnet 4.6",
      "api": "anthropic-messages",
      "provider": "anthropic",
      "base_url": "https://api.anthropic.com",
      "reasoning": true,
      "input": ["text", "image"],
      "cost": {
        "input": 3.0,
        "output": 15.0,
        "cache_read": 0.3,
        "cache_write": 3.75
      },
      "context_window": 200000,
      "max_tokens": 64000
    }
  ]
}
```

`updated_at` is in Unix milliseconds. Costs are in dollars per million
tokens. `cost.tiers` holds rates that apply above an input size. `api` names
the adapter: `anthropic-messages`, `openai-responses`,
`openai-codex-responses` or `openai-completions`. The full set of fields is
`ModelInfo` in `src/aj-models/src/registry.rs`.

`aj update-models` fetches `https://models.dev/api.json` and writes
`~/.aj/models.json`. A failed fetch exits nonzero and leaves the file as it
was.

### 1.2 Overrides

Overrides correct upstream data and supply fields that models.dev does not
carry. They are applied to the seed and to the user's catalog file alike, so
a refresh does not undo them.

```json
{
  "overrides": [
    {
      "target": {"provider": "anthropic", "id": "claude-opus-4-7-20260115"},
      "patch": {"cost": {"input": 5.0, "output": 25.0, "cache_read": 0.5, "cache_write": 6.25}},
      "reason": "cache_read corrected from upstream typo"
    }
  ]
}
```

Overrides apply in file order. A `patch` field replaces the model's field
whole: nested objects such as `cost` and `input` are not merged. An override
whose target is not in the catalog is skipped. Every entry carries a
`reason`.

### 1.3 Speed

A model lists the speed modes it supports, with their prices. An unset
preference uses the model's default mode, otherwise standard. A selection the
model does not support falls back to standard, and the stored preference is
not changed. The catalog does not establish that an account is eligible for
a mode. Each response records the speed the provider reported, and usage is
priced at that mode's rates.

### 1.4 Sub-agent context defaults

`inherit_parent_context` controls the default of the `agent` tool's
`fork_turns` parameter. True advertises and selects `"all"`. False or absent
selects `"none"`. Explicit tool arguments override either default. This is a
harness default, not a claim that a model cannot use the other mode.

For known OpenAI model identities, AJ derives this property from
`multi_agent_version` in the pinned `vendor/codex-code-mode/models.json`:
`v2` and `v3` default to inherited context. Legacy, disabled and unspecified
interfaces default fresh. This includes GPT-6 Sol/Astra, GPT-6.1 Sol and both
GPT-6.2 models, GPT-6.3 Astra, and older entries that advertise v2. Code Mode eligibility
and the `gpt` family alone do not imply inheritance.

The mapping applies to exact model IDs under `openai` and `openai-codex`, and
canonical `openai/<model-id>` entries under `openrouter`. Other models remain
fresh unless their metadata explicitly selects inheritance. No version-number
or model-name-prefix heuristic is used.

Enrichment runs during refresh and catalog loading, before bundled overrides.
Existing caches missing the field acquire the known defaults without a manual
refresh. Custom models are merged last and can explicitly set
`"inherit_parent_context": true` or false. An omitted custom field means fresh,
even if the custom model uses a known OpenAI name.

The tool's parameter description and schema default reflect the selected model.
Switching models updates both the advertisement and execution. A spawned
child stores the resolved choice, so later model changes do not reinterpret its
history. Oracle remains fresh regardless of the model property.

### 1.5 Prompt-cache routing

`StreamOptions.session_id` identifies the agent for correlation. Its optional
`prompt_cache_key` is an independent routing hint, falling back to `session_id`
when absent. OpenAI Responses uses the effective key in the request body. The
Codex adapter also uses it in the backend's `session_id` affinity header, while
keeping `x-client-request-id` agent-specific. Other providers retain their
existing cache behavior. A key never substitutes for matching prompt content.

Every user thread, including the first, uses its UUID as the correlation key
when its first action commits. Resuming the same thread reconstructs the same
key. A fork gets its own. A child appends `:sub:<agent-id>`. Identities longer
than 64 bytes use their SHA-256 hex digest to fit the Responses limit.

Compatible inherited children can share the parent's routing while retaining
separate identities, task ownership and accounting. Fresh children and Oracle
use their own routing. No provider-side conversation identifier is reused to
resume another agent's work.

### 1.6 Responses transport

Agents prefer WebSockets on the native OpenAI and Codex Responses endpoints.
Other HTTP endpoints continue to use SSE. A custom Responses endpoint can opt
in with a `wss://` base URL (`ws://` for local tests). Set
`AJ_OPENAI_TRANSPORT=http` to force SSE. One-shot calls, including compaction
summaries, always use HTTP.

A connection belongs to one agent, never to the prompt-cache key. AJ sends
the full input on a new connection. It sends a previous response ID and only
the new input when the request extends the last successful response with
unchanged settings. There is no persisted connection state.

A failed upgrade selects SSE for that agent session. A missing previous
response can be retried once with full input before streaming begins.
Interrupting a stream discards the connection. The transport does not
replay partial output. Normal inference retry rules apply.

## 2. User-defined models

AJ reads `~/.aj/models-custom.json` when it starts. The file is written by
the user and never changed by `aj update-models`. Each definition replaces
the catalog model with the same provider ID and model ID, or adds one. A
change takes effect on restart.

```sh
aj --model-api local --model-name qwen3.8-27b
```

```json
{
  "models": [
    {
      "id": "qwen3.8-27b",
      "name": "Qwen 3.8 27B",
      "provider": "local",
      "provider_name": "llama.cpp",
      "api": "openai-responses",
      "base_url": "https://llm.example.net/v1",
      "custom_auth": {
        "api_key_env": null
      },
      "supports_tools": true,
      "input": ["text", "image"],
      "output": ["text"],
      "reasoning": true,
      "reasoning_options": [
        {"type": "toggle"},
        {"type": "effort", "values": ["low", "medium", "xhigh"]}
      ],
      "context_window": 49152,
      "max_tokens": 16384
    }
  ]
}
```

- `provider` is a name the user chooses. `api` selects the adapter:
  `openai-responses`, `openai-completions` (Chat Completions) or
  `anthropic-messages`.
- `base_url` must be an absolute HTTP or HTTPS URL without credentials,
  query or fragment.
- Entries use the catalog's model fields. An omitted `cost` is zero. The
  file holds only `models`.
- With `supports_tools: false` AJ sends no tool definitions.
- `context_window` should match what the server allocates.
- Reasoning options say what AJ may send. For the OpenAI APIs a `toggle`
  allows the effort `none`.

**Authentication.** A user-defined model uses no authentication unless
`custom_auth.api_key_env` names an environment variable. AJ reads that
variable on each request and reports an error when it is missing or empty.
A user-defined model never uses a catalog provider's credentials, also when
it reuses that provider's ID. Stored accounts and `--api-key` are not used
for it.

**Errors.** A missing file is normal. Invalid JSON, an unknown field, an
unsupported API or an invalid value fails startup with a message that names
the file and the field. AJ does not drop a user-defined model and use a
catalog model in its place.

## 3. Credentials

### 3.1 `auth.json`

Credentials are stored in `~/.aj/auth.json`, keyed by provider ID. Writes
and token refreshes hold a lock file, so several `aj` processes can share
the file.

A provider's value is a set of labelled accounts with a default:

```json
{
  "anthropic": {
    "type": "accounts",
    "default": "personal",
    "accounts": {
      "personal": {"type": "oauth", "refresh": "...", "access": "...", "expires": 1745280000000},
      "work": {"type": "api_key", "key": "sk-..."}
    }
  }
}
```

The empty label `""` is the unnamed account. A value that is a bare
credential (`{"type": "api_key", ...}` or `{"type": "oauth", ...}`) is read
as the unnamed account being the default. `expires` is in Unix
milliseconds. An OAuth credential may carry further provider fields.

The OAuth login of ChatGPT plans stores its credential under `openai-codex`.
`openai` holds API keys only.

### 3.2 Resolution order

For a provider, the first source that has a credential wins:

1. The `--api-key` flag of this run.
2. The stored credential in `auth.json`: the named account, or the
   provider's default. An expired OAuth token is refreshed.
3. Environment variables, section 3.3.

A stored credential wins over the environment, so an exported key cannot
shadow a login. When an account is named and `auth.json` does not hold it,
nothing is used: the environment is not consulted.

### 3.3 Environment variables

| Provider | Variables, first match wins |
|---|---|
| `anthropic` | `ANTHROPIC_OAUTH_TOKEN`, then `ANTHROPIC_API_KEY` |
| `openai` | `OPENAI_API_KEY` |
| `openai-codex` | `OPENAI_CODEX_OAUTH_TOKEN` |
| `openrouter` | `OPENROUTER_API_KEY` |

An OAuth token from the environment is used as it is and never refreshed.
`OPENAI_CODEX_OAUTH_TOKEN` is short-lived, so it suits tests more than
daily use.

## 4. Replaying messages on another model

A session can change model. Before a request, `transform_messages` rewrites
the history for the target model. Callers and stored sessions depend on
these rules.

For each assistant message:

1. **Same provider, API and model ID.** Unchanged, with all thinking blocks
   and signatures.
2. **Same provider and API, another model, on Anthropic.** Thinking blocks,
   redacted thinking and text signatures are kept. Anthropic signatures are
   not bound to the model.
3. **Any other change.**
   - Redacted thinking is dropped.
   - Thinking with text becomes a plain text block. Its signature is
     dropped.
   - Thinking without text is dropped.
   - Text keeps its text and loses its signature.
   - Tool call IDs are normalized, see below.

Then, for every history:

4. An assistant message that ended in an error or was aborted is dropped,
   with the tool results that answer its calls.
5. A tool call without a result gets one: the text `No result provided`,
   marked as an error.
6. A tool result that answers no tool call of the preceding assistant
   message is dropped.

**Tool call IDs.** Characters outside `[a-zA-Z0-9_-]` become `_`. The ID is
cut to 64 characters, and to 40 for `openai-completions`. An ID from the
Responses APIs has the form `{call_id}|{item_id}`:

- For `openai-completions` only the `call_id` part is kept.
- For the Responses APIs, a call from another provider or API gets the item
  part `fc_<hash>`. A call from another model of the same provider and API
  keeps only the `call_id` part.

Tool results are rewritten to the same IDs.

**Images.** When the target model does not accept images, each run of
consecutive image blocks becomes one text block:

- in a user message: `(image omitted: model does not support images)`
- in a tool result: `(tool image omitted: model does not support images)`

## 5. Errors

A failed or aborted response ends with `stop_reason` `Error` or `Aborted`
and an `error` of `{category, message, retry_after_ms, http_status}`. The
content may hold what was streamed before the failure.

Callers decide by `category`, never by the message text:

| Category | Retry |
|---|---|
| `rate_limit`, `overloaded`, `transient` | yes, with backoff. `retry_after_ms` is honoured when set |
| `auth`, `context_overflow`, `invalid_request`, `content_filter`, `aborted`, `unknown` | no |

A provider adapter does not retry. The agent does. A context overflow is
handled by [compaction](compaction-spec.md).
