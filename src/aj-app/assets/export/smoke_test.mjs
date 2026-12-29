// Smoke test for the HTML export renderer (template.js).
//
// Runs the *real* vendored libraries and template.js against a fixture
// session in a minimal DOM shim, then asserts on the rendered HTML.
// A cargo test launches this script when Node is available. Rust tests cover
// the server-side assembly, while this covers the client-side rendering.
//
//   node src/aj-app/assets/export/smoke_test.mjs
//
// Add --browser to exercise native details, shortcuts, and navigation with Playwright.
// Exits non-zero if any assertion fails.

import { mkdtempSync, rmSync, writeFileSync, readFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { dirname, join } from 'node:path';
import vm from 'node:vm';
import zlib from 'node:zlib';

const here = dirname(fileURLToPath(import.meta.url));
const read = (p) => readFileSync(join(here, p), 'utf8');

// ---- Fixture: exercises every renderer path, including both diff formats. ----
// A compact text body split across two blocks with a trailing newline.
const projectedTextBody = Array.from({ length: 20 }, (_, i) => 'line ' + (i + 1)).join('\n');
const output = Array.from({ length: 12 }, (_, i) => 'out ' + (i + 1)).join('\n');
const entries = [
  { id: 'root', thread: 'meta', type: 'system_prompt', text: 'You are aj.', timestamp: '2024-01-01T00:00:00Z' },
  { id: 'u1', parent_id: 'root', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:01Z',
    message: { role: 'user', content: [{ type: 'text', text: 'Fix the **bug**. Here is code:\n```rust\nfn main(){}\n```' }], timestamp: 0 } },
  // The exporter preserves keys but replaces every value before the renderer
  // sees it. State entries remain hidden until the State toggle is enabled.
  { id: 'env1', parent_id: 'u1', thread: 'user', type: 'env_change', timestamp: '2024-01-01T00:00:01Z',
    env: { BEADS_ACTOR: '[redacted]', SECRET_TOKEN: '[redacted]', ['line\nbidi\u202e']: '[redacted]',
      ['quote"slash\\']: '[redacted]', ['unicode界']: '[redacted]' } },
  { id: 'a1', parent_id: 'env1', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:02Z',
    message: { role: 'assistant', model: 'claude-test', provider: 'anthropic',
      content: [
        { type: 'thinking', thinking: 'Let me look around.', redacted: false },
        { type: 'text', text: 'Reading the file.' },
        { type: 'tool_call', id: 'c1', name: 'read_file', arguments: { path: '/home/me/x.rs' } },
        { type: 'tool_call', id: 'c2', name: 'bash', arguments: { command: 'cargo test' } },
        { type: 'tool_call', id: 'c3', name: 'edit', arguments: { path: '/home/me/x.rs' } },
        { type: 'tool_call', id: 'c6', name: 'edit_file', arguments: { path: '/home/me/y.rs' } },
        { type: 'tool_call', id: 'c7', name: 'edit_file', arguments: { path: '/home/me/z.rs' } },
        { type: 'tool_call', id: 'c8', name: 'edit_file', arguments: { path: '/home/me/multiline.rs' } },
        { type: 'tool_call', id: 'c9', name: 'read_file', arguments: { path: '/home/me/future.rs' } },
        { type: 'tool_call', id: 'c4', name: 'agent', arguments: { task: 'investigate' } },
      ],
      usage: { input: 100, output: 50, cache_read: 0, cache_write: 0, total_tokens: 150, cost: { total: 0.01 } },
      stop_reason: 'ToolUse', timestamp: 0 } },
  { id: 'r1', parent_id: 'a1', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:03Z',
    message: { role: 'tool_result', tool_call_id: 'c1', tool_name: 'read_file',
      content: projectedTextBody.split('\n').map((text) => ({ type: 'text', text })),
      details: { kind: 'text', summary: 'read_file /home/me/x.rs', body_ref: { source: 'content_text', join: '\n', append_newline: true } },
      is_error: false, timestamp: 0 } },
  { id: 'r2', parent_id: 'r1', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:04Z',
    message: { role: 'tool_result', tool_call_id: 'c2', tool_name: 'bash',
      content: [{ type: 'text', text: '€' + output }],
      details: { kind: 'bash', command: 'cargo test', stdout_ref: {source: 'content_text', start: 3, len: output.length}, stderr: Array.from({ length: 7 }, (_, i) => 'warn ' + (i + 1)).join('\n'), exit_code: 1, truncated: false },
      is_error: true, timestamp: 0 } },
  { id: 'r3', parent_id: 'r2', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:05Z',
    message: { role: 'tool_result', tool_call_id: 'c3', tool_name: 'edit',
      content: [{ type: 'text', text: 'ok' }],
      details: { kind: 'diff', format: 'future-v2', path: '/home/me/x.rs',
        lines: ['+ unknown stored line'], before: 'fn main(){}\nold\n', after: 'fn main(){}\nnew\n' },
      is_error: false, timestamp: 0 } },
  { id: 'r3c', parent_id: 'r3', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:05Z',
    message: { role: 'tool_result', tool_call_id: 'c6', tool_name: 'edit_file',
      content: [{ type: 'text', text: 'ok' }],
      details: { kind: 'diff', format: 'display-v1', path: '/home/me/y.rs',
        lines: ['--- a//home/me/y.rs', '+++ b//home/me/y.rs', '  keep', '- stale compact', '+ fresh compact'] },
      is_error: false, timestamp: 0 } },
  { id: 'r3m', parent_id: 'r3c', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:05Z',
    message: { role: 'tool_result', tool_call_id: 'c7', tool_name: 'edit_file',
      content: [{ type: 'text', text: 'malformed compact fallback' }],
      details: { kind: 'diff', format: 'display-v1', path: '/home/me/z.rs',
        lines: ['--- a//home/me/z.rs', '+++ b//home/me/z.rs', 'bogus must not render'] },
      is_error: false, timestamp: 0 } },
  { id: 'r3n', parent_id: 'r3m', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:05Z',
    message: { role: 'tool_result', tool_call_id: 'c8', tool_name: 'edit_file',
      content: [{ type: 'text', text: 'multiline compact fallback' }],
      details: { kind: 'diff', format: 'display-v1', path: '/home/me/multiline.rs',
        lines: ['--- a//home/me/multiline.rs', '+++ b//home/me/multiline.rs', '+ first\n+ must not split'] },
      is_error: false, timestamp: 0 } },
  { id: 'r3f', parent_id: 'r3n', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:05Z',
    message: { role: 'tool_result', tool_call_id: 'c9', tool_name: 'read_file',
      content: [{ type: 'text', text: 'future marker model-facing content' }],
      details: { kind: 'text', summary: 'future marker summary',
        body_ref: { source: 'future_content', append_newline: false } },
      is_error: false, timestamp: 0 } },
  // The spawn event can be persisted after sibling tool results from the same
  // assistant message, so its parent is the current main-thread head rather than
  // necessarily the assistant entry that contains the `agent` call.
  { id: 'sp', parent_id: 'r3f', thread: 'subagent', agent_id: 1, type: 'sub_agent_spawn', task: 'investigate the bug',
    settings: { provider: 'anthropic', model_id: 'claude-test', thinking: 'off', speed: 'standard', verbosity: '' }, timestamp: '2024-01-01T00:00:06Z' },
  { id: 'sm', parent_id: 'sp', thread: 'subagent', agent_id: 1, type: 'message', timestamp: '2024-01-01T00:00:07Z',
    message: { role: 'assistant', model: 'claude-test', content: [{ type: 'text', text: 'sub-agent finding' }],
      usage: { input: 0, output: 0, cache_read: 0, cache_write: 0, total_tokens: 0, cost: { total: 0 } }, stop_reason: 'Stop', timestamp: 0 } },
  // the agent tool_result (successful report) on the main thread
  { id: 'r4', parent_id: 'r3f', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:08Z',
    message: { role: 'tool_result', tool_call_id: 'c4', tool_name: 'agent',
      content: [{ type: 'text', text: 'sub-agent finding' }],
      details: { kind: 'sub_agent_report', agent_id: 1, task: 'investigate the bug', report: 'sub-agent finding' },
      is_error: false, timestamp: 0 } },
  // A background-task notification on the main thread: the typed
  // `role:"task_notification"` shape the exporter emits.
  { id: 'n1', parent_id: 'r4', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:08Z',
    message: { role: 'task_notification', label: 'cargo build', kind: 'bash',
      outcome: { status: 'succeeded' }, body: 'exit code 0' } },
  { id: 'a2', parent_id: 'n1', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:09Z',
    message: { role: 'assistant', model: 'claude-test', content: [{ type: 'text', text: 'Done. <script>alert(1)</script>' },
      { type: 'tool_call', id: 'c5', name: 'agent', arguments: { task: 'double-check' } }],
      usage: { input: 1, output: 1, cache_read: 0, cache_write: 0, total_tokens: 2, cost: { total: 0 } }, stop_reason: 'ToolUse', timestamp: 0 } },
  { id: 'sp2', parent_id: 'a2', thread: 'subagent', agent_id: 2, type: 'sub_agent_spawn', task: 'double-check the work',
    settings: { provider: 'anthropic', model_id: 'claude-test', thinking: 'off', speed: 'standard', verbosity: '' }, timestamp: '2024-01-01T00:00:09Z' },
  { id: 'sm2', parent_id: 'sp2', thread: 'subagent', agent_id: 2, type: 'message', timestamp: '2024-01-01T00:00:09Z',
    message: { role: 'assistant', model: 'claude-test', content: [{ type: 'text', text: 'checked, looks good' }],
      usage: { input: 0, output: 0, cache_read: 0, cache_write: 0, total_tokens: 0, cost: { total: 0 } }, stop_reason: 'Stop', timestamp: 0 } },
  // Adversarial prose: every vector here must render inert.
  { id: 'a3', parent_id: 'a2', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:10Z',
    message: { role: 'assistant', model: 'claude-test', content: [{ type: 'text', text:
      '[js](javascript:alert(1)) [html](data:text/html,<script>x</script>) ' +
      '[breakout](https://e.com" onmouseover="alert(1)) raw <img src=x onerror=alert(1)> <svg onload=alert(2)>' }],
      usage: { input: 0, output: 0, cache_read: 0, cache_write: 0, total_tokens: 0, cost: { total: 0 } }, stop_reason: 'Stop', timestamp: 0 } },
  // A compaction checkpoint carrying the summarizer's own spend. Its
  // exchange is never a message entry, so this is the only place that
  // money exists: an export that folds message usage alone reports a
  // compacted session as cheaper than it was. Off the active path (the
  // leaf stays a3), because `computeStats` walks every entry rather than
  // the active branch, which is what makes it the right fixture for the
  // fold and not for the outline. Numbers chosen to stay under
  // `formatTokens`' 1000-token rounding so the assertion is exact.
  { id: 'k1', parent_id: 'a3', thread: 'user', type: 'compaction', timestamp: '2024-01-01T00:00:11Z',
    summary: 'earlier turns summarized', first_kept_entry_id: 'a2', tokens_before: 4321,
    usage: { input: 400, output: 99, cache_read: 0, cache_write: 0, total_tokens: 499, cost: { total: 0.25 } } },
  // The absent usage object is direct evidence that another counted
  // summarizer run has no recorded subtotal.
  { id: 'k2', parent_id: 'k1', thread: 'user', type: 'compaction', timestamp: '2024-01-01T00:00:12Z',
    summary: 'legacy unaccounted compaction', first_kept_entry_id: 'a2', tokens_before: 2000 },
  // A sibling thread sharing only the first prompt.
  { id: 'u1b', parent_id: 'u1', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:02Z',
    message: { role: 'user', content: [{ type: 'text', text: 'alternative branch\n\n' + 'x'.repeat(140) +
        '\n\n| ' + Array(18).fill('col').join(' | ') + ' |\n| ' + Array(18).fill('---').join(' | ') + ' |' }], timestamp: 0 } },
  { id: 'atool', parent_id: 'u1b', thread: 'user', type: 'message', timestamp: '2024-01-01T00:00:03Z',
    message: { role: 'assistant', model: 'claude-test', content: [
      { type: 'tool_call', id: 'c10', name: 'read_file', arguments: { path: '/home/me/pending.rs' } }],
      usage: { input: 0, output: 0, cache_read: 0, cache_write: 0, total_tokens: 0, cost: { total: 0 } },
      stop_reason: 'ToolUse', timestamp: 0 } },
];
const sessionData = { session_id: 'smoke-session', leaf_id: 'a3', entries, selected_thread: '1', threads: [
  { id: '1', tag: 'Fix <bug>', head_id: 'a3' },
  { id: '4', tag: 'Alternative', parent_id: '1', fork_entry_id: 'u1', head_id: 'atool' },
  { id: '7', archived: true, parent_id: '1', fork_entry_id: 'a3', head_id: 'k2' },
] };

// ---- Minimal DOM shim (enough for the renderer's init + outline build). ----
function makeEl(tag) {
  const el = {
    tagName: (tag || 'div').toUpperCase(),
    _text: '', _html: '', children: [], dataset: {}, style: {},
    classList: {
      _s: new Set(),
      add(c) { this._s.add(c); },
      remove(c) { this._s.delete(c); },
      toggle(c, f) { const on = f === undefined ? !this._s.has(c) : f; on ? this._s.add(c) : this._s.delete(c); return on; },
      contains(c) { return this._s.has(c); },
    },
    appendChild(c) { this.children.push(c); return c; },
    append(...cs) { for (const c of cs) this.children.push(c); },
    addEventListener(type, fn) { (this._on || (this._on = {}))[type] = ((this._on && this._on[type]) || []).concat(fn); },
    setAttribute(name, value) { (this.attributes || (this.attributes = {}))[name] = String(value); },
    getAttribute(name) { return this.attributes && this.attributes[name]; },
    scrollIntoView() {},
    querySelector() { return makeEl('button'); }, getClientRects() { return []; },
    querySelectorAll() { return []; },
  };
  Object.defineProperty(el, 'textContent', { get() { return this._text; }, set(v) { this._text = String(v); } });
  Object.defineProperty(el, 'innerHTML', { get() { return this._html; }, set(v) { this._html = String(v); this.children = []; } });
  Object.defineProperty(el, 'className', { get() { return [...this.classList._s].join(' '); }, set(v) { this.classList._s = new Set(String(v).split(/\s+/).filter(Boolean)); } });
  return el;
}

async function renderData(data) {
  const elements = {};
  for (const id of ['thread-list', 'archived-list', 'archive', 'outline-heading', 'session-data', 'header-container', 'messages', 'outline-container', 'outline-status',
    'sidebar', 'sidebar-overlay', 'hamburger', 'sidebar-close', 'outline-search', 'filter-default']) {
    elements[id] = makeEl('div');
  }
  // Feed the island exactly as the exporter does: gzip-compressed,
  // base64-encoded. This exercises the renderer's real inflate path.
  elements['session-data'].textContent = zlib.gzipSync(JSON.stringify({ threads: [{ id: '1', head_id: data.leaf_id }], ...data })).toString('base64');

  // Category toggles are queried by data attribute exactly as the page wires
  // them. User and Assistant start active and Reset starts disabled, matching
  // template.html.
  elements['filter-default'].disabled = true;
  const entryFilterButtons = ['user', 'assistant', 'tools', 'subagents', 'state'].map((category) => {
    const btn = makeEl('button');
    btn.dataset.entryFilter = category;
    if (category === 'user' || category === 'assistant') btn.classList.add('active');
    return btn;
  });

  // The shim does not parse assigned innerHTML. Resolve transcript ids from
  // the real rendered markup so navigation remains observable.
  const scrolledTargets = [];
  const scrollCalls = [];
  const headerButtons = Object.fromEntries(['toggle-focus', 'toggle-tools', 'toggle-thinking']
    .map((action) => [action, makeEl('button')]));
  const documentShim = {
    // The exporter fills <title> from the first prompt.
    title: 'Fix the <bug>',
    getElementById: (id) => {
      if (elements[id]) return elements[id];
      const renderedMarkup = elements['header-container'].innerHTML + elements['messages'].innerHTML;
      if (!renderedMarkup.includes('id="' + id + '"')) return null;
      const renderedElement = makeEl('div');
      renderedElement.scrollIntoView = (options) => {
        scrolledTargets.push(id);
        scrollCalls.push({ id, options });
      };
      return renderedElement;
    },
    createElement: (tag) => makeEl(tag),
    querySelector: (sel) => {
      const button = headerButtons[sel.match(/data-action="([^"]+)"/)?.[1]];
      if (button) button._on = {};
      return button || null;
    },
    querySelectorAll: (sel) => (sel === '[data-entry-filter]' ? entryFilterButtons : []),
    addEventListener: () => {},
  };

  const sandbox = { console, document: documentShim, URLSearchParams, location: {hash: '', search: ''},
    ResizeObserver: class { observe() {} }, history: {pushState() {}}, addEventListener() {}, scrollTo() {} };
  sandbox.window = sandbox;
  sandbox.self = sandbox;
  sandbox.globalThis = sandbox;
  sandbox.getSelection = () => ({ toString: () => '' });
  sandbox.setTimeout = (fn) => fn();
  // Web APIs the data loader needs to inflate the gzip+base64 island. A
  // fresh vm context has the ECMAScript intrinsics but none of these.
  sandbox.atob = atob;
  sandbox.TextEncoder = TextEncoder;
  sandbox.TextDecoder = TextDecoder;
  sandbox.Blob = Blob;
  sandbox.Response = Response;
  sandbox.DecompressionStream = DecompressionStream;
  vm.createContext(sandbox);

  vm.runInContext(read('vendor/marked.min.js'), sandbox, { filename: 'marked.min.js' });
  vm.runInContext(read('template.js'), sandbox, { filename: 'template.js' });

  const deadline = Date.now() + 3000;
  while (!elements['messages'].innerHTML && Date.now() < deadline) {
    await new Promise((r) => setTimeout(r, 10));
  }
  if (!elements['messages'].innerHTML) {
    throw new Error('renderer did not produce output (data load failed?)');
  }
  // Exercise native disclosure handlers for the markup assertions below.
  // The shim has no parser, so substitute each inserted body in place.
  function expand(html) {
    return html.replace(/(<details class="(?:activity-group[^"]*|subagent)" id="([^"]+)"><summary>.*?<\/summary>)<\/details>/gs,
      (_, heading, id) => {
        let body = '';
        const target = Object.assign(makeEl('details'), { id, open: true,
          insertAdjacentHTML(_, content) { body = content; } });
        for (const fn of elements.messages._on.toggle) fn({ target });
        return heading + expand(body) + '</details>';
      });
  }
  elements.messages.innerHTML = expand(elements.messages.innerHTML);
  return { elements, entryFilterButtons, scrolledTargets, scrollCalls, headerButtons };
}

const { elements, entryFilterButtons, scrollCalls } = await renderData(sessionData);

const rendered = elements['header-container'].innerHTML + '\n' + elements['messages'].innerHTML;

// The outline builds DOM nodes (not innerHTML), so flatten their text.
function nodeText(el) {
  let s = (el._text || '') + (el._html || '');
  for (const c of el.children || []) s += nodeText(c);
  return s;
}
const outlineText = elements['outline-container'].children.map(nodeText).join('\n');
const outlineStatus = elements['outline-status'].textContent;

// Fire a stored listener with a minimal event (for the navigation test).
function fire(el, type) {
  ((el._on && el._on[type]) || []).forEach((fn) => fn({ stopPropagation() {}, preventDefault() {}, target: el }));
}

// ---- Assertions. ----
let failures = 0;
function check(label, cond) {
  if (cond) {
    console.log('  ok   ' + label);
  } else {
    console.error('  FAIL ' + label);
    failures++;
  }
}
function has(label, needle) {
  check(label, rendered.includes(needle));
}
function hasnt(label, needle) {
  check(label + ' (absent)', !rendered.includes(needle));
}

// Extract the balanced <div>...</div> that opens at the element whose tag
// carries `marker` (e.g. an `id="..."` attribute), so we can assert on
// what is and isn't nested inside that element.
function divRegion(html, marker) {
  const at = html.indexOf(marker);
  if (at < 0) return '';
  const open = html.lastIndexOf('<div', at);
  const tag = /<\/?div\b/g;
  tag.lastIndex = open;
  let depth = 0, m;
  while ((m = tag.exec(html))) {
    depth += m[0] === '</div' ? -1 : 1;
    if (depth === 0) return html.slice(open, html.indexOf('>', m.index) + 1);
  }
  return html.slice(open);
}

console.log('header / stats');
has('heading is the escaped session title', 'class="session-title">Fix the &lt;bug&gt;</div>');
has('session id in the info grid', 'Session:</span><span class="info-value">smoke-session</span>');
// 101 from the assistant messages plus the compaction's 400: an export
// that folds message usage alone stops at 101 here and at $0.01 below.
has('token totals', '\u2191501');
has('cost', 'Cost:</span><span class="info-value">$0.26</span>');
has('toggle buttons name their shortcuts and state',
  'aria-pressed="true" title="Show thinking">Thinking (T)</button>');
has('tools toggle starts unpressed', 'aria-pressed="false" title="Expand tool activity and output">Tools (Alt+O)</button>');
hasnt('no hint repeating the buttons', 'toggle thinking');
{
  const usage = (cost) => ({ input: 10, output: 5, cache_read: 1500, cache_write: 2500, cost: { total: cost } });
  const session = (cost) => ({ session_id: 'stats', leaf_id: 'a', entries: [
    { id: 'u', thread: 'user', type: 'message', message: { role: 'user', content: 'hi' } },
    { id: 'a', parent_id: 'u', thread: 'user', type: 'message',
      message: { role: 'assistant', model: 'm', content: [{ type: 'text', text: 'hello' }], usage: usage(cost) } },
  ] });
  const header = async (cost) => (await renderData(session(cost))).elements['header-container'].innerHTML;
  const tiny = await header(0.0004);
  check('cache tokens are spelled out',
    tiny.includes('Tokens:</span><span class="info-value">\u219110 \u21935, cache read 1.5k, cache write 2.5k</span>'));
  check('a tiny cost is not printed as free', tiny.includes('Cost:</span><span class="info-value">&lt; $0.01</span>'));
  check('a zero cost prints as zero', (await header(0)).includes('Cost:</span><span class="info-value">$0.00</span>'));
}
has('compactions counted', '2 compactions');
has('system prompt', 'You are aj.');
has('download JSONL button', 'download-json-btn');
has('copy-link button', 'class="copy-link-btn"');

console.log('messages');
has('user markdown bold', '<strong>bug</strong>');
has('code fence rendered as block', '<pre><code>');
has('code fence content escaped', 'fn main(){}');
has('assistant model label', 'claude-test');
has('thinking block', 'thinking-block');
has('on-path environment target is visible before navigation', 'id="entry-env1"');
hasnt('environment entry never renders redacted values', '[redacted]');
hasnt('environment entry never renders a raw bidi override', '\u202e');
hasnt('environment entry never renders raw non-ASCII key text', '界');

console.log('tools');
has('read_file summary', 'read_file /home/me/x.rs');
has('read_file head truncation', 'more lines');
has('read_file keeps head', 'line 1');
has('byte range restores bash stdout', 'out 12');
has('bash command', '$ cargo test');
has('bash tail truncation', 'earlier lines');
has('bash error styling', 'tool-execution error');
has('bash exit code', 'exit code 1');
has('stderr class', 'tool-output expandable stderr');
has('legacy fallback diff added', '<div class="diff-added">+ new</div>');
has('legacy fallback diff removed', '<div class="diff-removed">- old</div>');
hasnt('unknown compact lines rejected', 'unknown stored line');
has('malformed compact uses model-facing fallback', 'malformed compact fallback');
hasnt('arbitrary compact line not rendered', 'bogus must not render');
has('multiline compact uses model-facing fallback', 'multiline compact fallback');
hasnt('multiline compact line not rendered', 'must not split');
has('future text marker keeps summary', 'future marker summary');
has('future text marker uses model-facing fallback', 'future marker model-facing content');
has('compact edit diff added', '<div class="diff-added">+ fresh compact</div>');
has('compact edit diff removed', '<div class="diff-removed">- stale compact</div>');
hasnt('stored diff old header suppressed', '--- a/');
hasnt('stored diff new header suppressed', '+++ b/');
check('compact diff path renders once', rendered.split('/home/me/y.rs').length - 1 === 1);
// Tool executions are siblings of the assistant bubble, not nested inside
// it (matching the TUI). In full mode a1 has one bubble, which must close
// before its tools. Focus mode splits thinking and prose into separate bubbles.
const fullView = await renderData(sessionData);
fire(fullView.headerButtons['toggle-focus'], 'click');
const a1box = divRegion(fullView.elements['messages'].innerHTML, 'id="entry-a1"');
check('assistant bubble present for a turn with text', a1box.includes('Reading the file'));
check('tool execution is a sibling, not nested in the assistant bubble', !!a1box && !a1box.includes('tool-execution'));

console.log('sub-agent');has('sub-agent box', 'class="subagent"');
has('sub-agent id and task', 'Sub-agent #1');
has('sub-agent task text', 'investigate the bug');
has('sub-agent nested message', 'sub-agent finding');
check('agent report not duplicated', rendered.split('sub-agent finding').length - 1 === 1);
const legacySubData = JSON.parse(JSON.stringify(sessionData));
legacySubData.entries = legacySubData.entries.filter((entry) => entry.id !== 'sp' && entry.id !== 'sm');
const legacySubView = await renderData(legacySubData);
check('legacy agent report remains visible without a spawn root', legacySubView.elements['messages'].innerHTML.includes('sub-agent finding'));
fire(legacySubView.entryFilterButtons.find((button) => button.dataset.entryFilter === 'tools'), 'click');
const legacyAgentRow = legacySubView.elements['outline-container'].children.find((n) => nodeText(n).includes('[agent:'));
check('legacy agent report remains in the outline', !!legacyAgentRow);
if (legacyAgentRow) fire(legacyAgentRow, 'click');
check('legacy agent result navigates to its tool block', legacySubView.scrolledTargets.includes('tool-call-c4'));
const incompleteSubData = JSON.parse(JSON.stringify(sessionData));
incompleteSubData.entries = incompleteSubData.entries.filter((entry) => entry.id !== 'sm');
const incompleteSubView = await renderData(incompleteSubData);
check('agent report remains visible when its child transcript is missing', incompleteSubView.elements['messages'].innerHTML.includes('sub-agent finding'));
fire(incompleteSubView.entryFilterButtons.find((button) => button.dataset.entryFilter === 'tools'), 'click');
check('incomplete agent report remains in the outline',
  incompleteSubView.elements['outline-container'].children.some((n) => nodeText(n).includes('[agent:')));
const emptySystemData = JSON.parse(JSON.stringify(sessionData));
emptySystemData.entries.find((entry) => entry.id === 'root').text = '';
const emptySystemView = await renderData(emptySystemData);
fire(emptySystemView.entryFilterButtons.find((button) => button.dataset.entryFilter === 'state'), 'click');
const emptySystemNode = emptySystemView.elements['outline-container'].children.find((node) => node.dataset.id === 'root');
if (emptySystemNode) fire(emptySystemNode, 'click');
check('empty system prompt remains a navigable State row',
  !!emptySystemNode && emptySystemView.elements['header-container'].innerHTML.includes('id="entry-root"') &&
    emptySystemView.scrolledTargets.includes('entry-root'));
const lengthToolData = JSON.parse(JSON.stringify(sessionData));
lengthToolData.entries.find((entry) => entry.id === 'atool').message.stop_reason = 'Length';
lengthToolData.selected_thread = '4';
const lengthToolView = await renderData(lengthToolData);
check('length-limited tool-only assistant stays out of the sidebar',
  !lengthToolView.elements['outline-container'].children.some((node) => node.dataset.id === 'atool'));
const erroredToolData = JSON.parse(JSON.stringify(sessionData));
const erroredToolMessage = erroredToolData.entries.find((entry) => entry.id === 'atool').message;
erroredToolMessage.stop_reason = 'Error';
erroredToolMessage.error = { category: 'provider', message: 'tool turn failed' };
erroredToolData.selected_thread = '4';
const erroredToolView = await renderData(erroredToolData);
check('errored tool-only assistant remains in the sidebar',
  erroredToolView.elements['outline-container'].children.some((node) => node.dataset.id === 'atool'));
const abortedToolData = JSON.parse(JSON.stringify(sessionData));
abortedToolData.entries.find((entry) => entry.id === 'atool').message.stop_reason = 'Aborted';
abortedToolData.selected_thread = '4';
const abortedToolView = await renderData(abortedToolData);
check('aborted tool-only assistant remains in the sidebar',
  abortedToolView.elements['outline-container'].children.some((node) => node.dataset.id === 'atool'));
const thinkingToolData = JSON.parse(JSON.stringify(sessionData));
thinkingToolData.entries.find((entry) => entry.id === 'atool').message.content.unshift({
  type: 'thinking', thinking: 'Need to inspect this file.', redacted: false,
});
thinkingToolData.selected_thread = '4';
const thinkingToolView = await renderData(thinkingToolData);
check('thinking plus tool calls stays out of the sidebar without assistant text',
  !thinkingToolView.elements['outline-container'].children.some((node) => node.dataset.id === 'atool'));

console.log('task notification');
has('task notification block', 'class="task-notification"');
has('task notification head', 'task cargo build succeeded');
has('task notification body', 'exit code 0');
hasnt('notice not rendered as a user bubble', 'class="msg user" id="entry-n1"');
has('user stat excludes the notice', '2 user');

console.log('security');
hasnt('raw script not live', '<script>alert(1)');
has('script escaped to text', '&lt;script&gt;');
hasnt('javascript: link blocked', 'href="javascript');
hasnt('data:text/html link blocked', 'href="data:text/html');
hasnt('attribute breakout blocked', 'e.com" onmouseover');
hasnt('raw img not live', '<img src=x onerror');
hasnt('raw svg not live', '<svg onload');

console.log('outline');
check('outline has nodes', elements['outline-container'].children.length > 0);
check('outline user node', outlineText.includes('user:'));
check('outline assistant node', outlineText.includes('assistant:'));
check('assistant with text and tool calls remains visible', outlineText.includes('Reading the file.'));
check('default outline hides tools', !outlineText.includes('[bash:') && !outlineText.includes('[read:'));
check('default outline hides sub-agents', !outlineText.includes('sub-agent #'));
check('outline status line', /\d+ \/ \d+ entries/.test(outlineStatus));
check('outline node text escaped', !outlineText.includes('<script>alert'));
check('outline excludes other threads', !outlineText.includes('alternative branch'));
check('directory shows numbered fork', elements['thread-list'].children[1].textContent.includes('↳ #4 Alternative'));
check('archive lists unnamed fork', elements['archived-list'].children[0].textContent.includes('#7'));
check('default outline hides state', !outlineText.includes('[environment:'));

console.log('account choices');
{
  const accountEntries = [
    entries[0], entries[1],
    { id: 'account1', parent_id: 'u1', thread: 'user', type: 'account_change',
      provider: 'openai<&>', account: '<b>Work 界</b>' },
    { id: 'account2', parent_id: 'account1', thread: 'user', type: 'account_change',
      provider: 'anthropic', account: '' },
    { id: 'account3', parent_id: 'account2', thread: 'user', type: 'account_change',
      provider: 'openai', account: null },
    { id: 'account4', parent_id: 'u1', thread: 'user', type: 'account_change',
      provider: 'openai', account: 'sibling pin' },
  ];
  const view = await renderData({ session_id: 'accounts', leaf_id: 'account3', entries: accountEntries, threads: [
    {id: '1', head_id: 'account3'}, {id: '2', head_id: 'account4', parent_id: '1', fork_entry_id: 'u1'},
  ] });
  const outline = () => view.elements['outline-container'].children;
  const transcript = view.elements['messages'].innerHTML;
  check('account transcript distinguishes named, unnamed, and default',
    transcript.includes('Account for openai&lt;&amp;&gt;: &lt;b&gt;Work 界&lt;/b&gt;') &&
      transcript.includes('Account for anthropic: unnamed account') &&
      transcript.includes('Account for openai: Provider default'));
  check('account labels are inert HTML', !transcript.includes('<b>Work') && !transcript.includes('openai<&>'));
  check('account transcript follows the active branch', !transcript.includes('sibling pin'));
  check('account rows are hidden by the default state filter', !outline().some((node) => node.dataset.id.startsWith('account')));
  const stateToggle = view.entryFilterButtons.find((button) => button.dataset.entryFilter === 'state');
  fire(stateToggle, 'click');
  check('state filter exposes account rows', outline().filter((node) => node.dataset.id.startsWith('account')).length === 3);
  check('account outline escapes labels', outline().map(nodeText).join('').includes('&lt;b&gt;Work 界&lt;/b&gt;'));
  for (const [query, ids] of [
    ['Work 界', ['account1']],
    ['anthropic', ['account2']],
    ['unnamed account', ['account2']],
    ['Provider default', ['account3']],
  ]) {
    view.elements['outline-search'].value = query;
    fire(view.elements['outline-search'], 'input');
    check('account search: ' + query, JSON.stringify(outline().map((node) => node.dataset.id).filter(Boolean)) === JSON.stringify(ids));
  }
  fire(stateToggle, 'click');
  check('account search respects the state filter', outline().length === 0);
  fire(stateToggle, 'click');
  const resetNode = outline().find((node) => node.dataset.id === 'account3');
  check('account row is navigable', !!resetNode);
  if (resetNode) {
    fire(resetNode, 'click');
    check('account navigation reaches its transcript target', view.scrollCalls.some((call) => call.id === 'entry-account3'));
  }
}

console.log('filters');
{
  const byCategory = (category) => entryFilterButtons.find((button) => button.dataset.entryFilter === category);
  const toggle = (category) => fire(byCategory(category), 'click');
  const currentOutline = () => elements['outline-container'].children.map(nodeText).join('\n');
  const status = () => elements['outline-status'].textContent.match(/(\d+) \/ (\d+)/);
  const initialStatus = status();

  const reset = elements['filter-default'];
  const resetNeverPressed = () => !reset.classList.contains('active') && reset.getAttribute('aria-pressed') === undefined;
  check('Reset is unavailable at the default', reset.disabled === true && resetNeverPressed());
  check('user and assistant toggles start active',
    byCategory('user').classList.contains('active') && byCategory('assistant').classList.contains('active'));
  check('tools, sub-agent, and state toggles start inactive',
    !byCategory('tools').classList.contains('active') &&
      !byCategory('subagents').classList.contains('active') &&
      !byCategory('state').classList.contains('active'));

  toggle('user');
  check('user toggle hides user messages', !currentOutline().includes('user:'));
  check('assistant toggle remains independent', currentOutline().includes('assistant:'));
  check('changing a toggle makes Reset available', reset.disabled === false && resetNeverPressed());
  toggle('assistant');
  check('assistant toggle hides assistant messages', !currentOutline().includes('assistant:'));
  toggle('tools');
  check('tools toggle shows tool results', currentOutline().includes('[read:') || currentOutline().includes('[bash:'));
  check('tools toggle shows task notices by label and outcome',
    currentOutline().includes('task cargo build succeeded') && !currentOutline().includes('task_notification'));
  check('tools include agent results when sub-agents are hidden', currentOutline().includes('[agent:'));
  toggle('subagents');
  check('sub-agent toggle shows complete runs',
    currentOutline().includes('sub-agent #1') && currentOutline().includes('sub-agent finding'));
  check('tools remain visible alongside sub-agents', currentOutline().includes('[agent:'));
  toggle('user');
  toggle('assistant');
  toggle('state');
  const allStatus = status();
  check('toggle changes keep a stable denominator',
    !!(initialStatus && allStatus) && initialStatus[2] === allStatus[2] && allStatus[1] === allStatus[2]);
  check('state toggle shows only this conversation’s state',
    currentOutline().includes('[environment:') && !currentOutline().includes('[compaction]'));
  check('environment state shows keys without values',
    currentOutline().includes('BEADS_ACTOR') && currentOutline().includes('SECRET_TOKEN') &&
      !currentOutline().includes('[redacted]'));
  const envNode = elements['outline-container'].children.find((node) => node.dataset.id === 'env1');
  check('state row is navigable', !!envNode);
  if (envNode) {
    fire(envNode, 'click');
    check('state navigation renders its transcript target', elements['messages'].innerHTML.includes('id="entry-env1"'));
    check('state navigation reaches its scroll target',
      scrollCalls.some((call) => call.id === 'entry-env1'));
  }
  const systemNode = elements['outline-container'].children.find((node) => node.dataset.id === 'root');
  check('system prompt state row is navigable', !!systemNode);
  if (systemNode) {
    fire(systemNode, 'click');
    check('system prompt exposes a scroll target',
      elements['header-container'].innerHTML.includes('id="entry-root"') &&
        scrollCalls.some((call) => call.id === 'entry-root'));
  }

  fire(elements['filter-default'], 'click');
  check('Reset restores user and assistant', currentOutline().includes('user:') && currentOutline().includes('assistant:'));
  check('Reset hides tools, sub-agents, and state',
    !currentOutline().includes('[read:') && !currentOutline().includes('sub-agent #') && !currentOutline().includes('[environment:'));
  check('Reset restores toggle and accessibility states',
    reset.disabled === true && resetNeverPressed() &&
      byCategory('user').getAttribute('aria-pressed') === 'true' &&
      byCategory('assistant').getAttribute('aria-pressed') === 'true' &&
      byCategory('tools').getAttribute('aria-pressed') === 'false' &&
      byCategory('subagents').getAttribute('aria-pressed') === 'false' &&
      byCategory('state').getAttribute('aria-pressed') === 'false');

  // Leave sub-agents visible for the layout and navigation checks below.
  toggle('subagents');
}

// Sub-agent runs can be independently hidden without changing the other
// category toggles.
console.log('sub-agents');
const subToggle = entryFilterButtons.find((button) => button.dataset.entryFilter === 'subagents');
const visibleSubs = elements['outline-container'].children.map(nodeText).join('\n');
check('sub-agent task in outline', visibleSubs.includes('investigate the bug'));
check('sub-agent message in outline', visibleSubs.includes('sub-agent finding'));
fire(subToggle, 'click');
const hiddenSubs = elements['outline-container'].children.map(nodeText).join('\n');
check('sub-agent hidden after toggle', !hiddenSubs.includes('sub-agent #1'));
check('main thread remains after hiding sub-agents', hiddenSubs.includes('user:'));
fire(subToggle, 'click');

// Clicking a sub-agent row opens its inline box and keeps the full
// main thread visible (it routes to the host assistant's branch).
const spawnNode = elements['outline-container'].children.find((n) => n.dataset.id === 'sp');
check('sub-agent spawn node present', !!spawnNode);
if (spawnNode) {
  fire(spawnNode, 'click');
  check('clicking sub-agent renders its inline box', elements['messages'].innerHTML.includes('id="subagent-1"'));
  check('clicking sub-agent keeps full main thread', elements['messages'].innerHTML.includes('Done.'));
  check('sidebar navigation aligns the target at the top',
    scrollCalls.some((call) => call.id === 'subagent-1' && call.options && call.options.block === 'start'));
}

console.log('navigation');
const branchNode = elements['thread-list'].children[1];
check('sibling branch node present', !!branchNode);
if (branchNode) {
  fire(branchNode, 'click');
  check('navigation switched branch', elements['messages'].innerHTML.includes('alternative branch'));
  const m = elements['outline-status'].textContent.match(/(\d+) \/ \d+/);
  check('outline rebuilt: node count matches status', !!m && Number(m[1]) === elements['outline-container'].children.length);
  check('shared history and escaped fork boundary', elements.messages.innerHTML.includes('Forked here from smoke-session Fix &lt;bug&gt;') &&
    elements.messages.innerHTML.includes('entry-u1') && !elements.messages.innerHTML.includes('Done.'));
  check('active row moved to selected thread', branchNode.getAttribute('aria-current') === 'true');
  const toolOnlyNode = elements['outline-container'].children.find((n) => n.dataset.id === 'atool');
  check('tool-only assistant stays out of the sidebar', !toolOnlyNode);
}

console.log('frozen sub-agent transcripts');
{
  const call = (id, parent_id) => ({ id, parent_id, thread: 'user', type: 'message',
    message: { role: 'assistant', content: [{ type: 'tool_call', id: 'delegate', name: 'agent', arguments: {} }] } });
  const spawn = (id, parent_id, agent_id) => ({ id, parent_id, agent_id, thread: 'subagent',
    type: 'sub_agent_spawn', task: id });
  const reply = (id, parent_id, agent_id) => ({ id, parent_id, agent_id, thread: 'subagent',
    type: 'message', message: { role: 'assistant', content: [{ type: 'text', text: id }] } });
  const entries = [
    call('original', null), spawn('first-run', 'original', 1), reply('early answer', 'first-run', 1),
    { id: 'cut', parent_id: 'original', thread: 'user', type: 'message', message: { role: 'user', content: 'fork here' } },
    reply('late answer', 'early answer', 1),
    spawn('late spawn', 'original', 2), reply('original second answer', 'late spawn', 2),
    call('alternative', 'cut'), spawn('fork spawn', 'alternative', 2), reply('fork second answer', 'fork spawn', 2),
  ];
  const threads = [
    { id: '1', head_id: 'cut' },
    { id: '2', head_id: 'alternative', parent_id: '1', fork_entry_id: 'cut' },
  ];
  for (const selected_thread of ['1', '2']) {
    const view = await renderData({ session_id: 'collisions', threads, entries, selected_thread });
    const html = view.elements.messages.innerHTML;
    const original = selected_thread === '1';
    check('thread ' + selected_thread + ' retains only its visible runs and reports',
      html.includes('early answer') && html.includes('late answer') === original &&
      html.includes('late spawn') === original && html.includes('original second answer') === original &&
      html.includes('fork spawn') !== original && html.includes('fork second answer') !== original);
    fire(view.entryFilterButtons.find((b) => b.dataset.entryFilter === 'subagents'), 'click');
    const ids = view.elements['outline-container'].children.map((row) => row.dataset.id);
    check('thread ' + selected_thread + ' outline follows the same cutoff',
      ids.includes('early answer') && ids.includes('late answer') === original &&
      ids.includes('fork second answer') !== original);
  }
}

console.log('tool activity');
{
  const entries = [];
  function add(id, message) {
    entries.push({ id, parent_id: entries.at(-1)?.id, thread: 'user', type: 'message', message });
  }
  const call = (name) => ({ role: 'assistant', model: 'audit-only-model', usage: { input: 999 },
    content: [{ type: 'tool_call', id: 'same', name, arguments: { path: '<nested>' } }] });
  const result = (text, is_error = false) => ({ role: 'tool_result', tool_call_id: 'same', tool_name: 'read_file',
    content: [{ type: 'text', text }], is_error });
  const activity = (cell_id, message) => ({ role: 'tool_activity', cell_id, message });
  add('u', { role: 'user', content: 'plain prompt' });
  add('a', { ...call('plain'), model: 'plain-model' });
  add('r', result('plain output'));
  add('c1', activity('<cell-one>', call('read_file')));
  add('c2', activity('cell-two', call('bash')));
  add('r2', activity('cell-two', result('second output', true)));
  add('r1', activity('<cell-one>', result('<script>nested output</script>')));
  add('orphan', activity('orphan-cell', result('orphan output')));
  add('pending', activity('pending-cell', call('pending-tool')));
  const view = await renderData({ session_id: 'activity', leaf_id: 'pending', entries });
  const html = view.elements.messages.innerHTML;
  check('activity results paired by cell, not plain call id',
    html.includes('tool-execution success" id="tool-call-activity-c1-same') &&
    html.includes('tool-execution error" id="tool-call-activity-c2-same') &&
    html.includes('tool-execution pending" id="tool-call-activity-pending-same'));
  check('nested output rendered once and safely escaped',
    html.split('&lt;script&gt;nested output&lt;/script&gt;').length === 2 && !html.includes('<script>'));
  check('activity is labelled without its cell id', html.includes('>Tool activity</div>') && !html.includes('cell-one'));
  check('plain and orphan results remain visible', html.includes('plain output') && html.includes('orphan output'));
  check('paired output belongs to its call',
    html.slice(html.indexOf('id="entry-c1"'), html.indexOf('id="entry-c2"')).includes('nested output') &&
    !html.slice(html.indexOf('id="entry-c1"'), html.indexOf('id="entry-c2"')).includes('second output'));
  const header = view.elements['header-container'].innerHTML;
  check('audit calls are tools, not inference or user input',
    header.includes('Messages:</span><span class="info-value">1 user, 1 assistant</span>') &&
    header.includes('plain-model') && !header.includes('audit-only-model') &&
    header.includes('Tool calls:</span><span class="info-value">4</span>') &&
    header.includes('Tokens:</span><span class="info-value">↑999</span>'));
  fire(view.entryFilterButtons.find((b) => b.dataset.entryFilter === 'tools'), 'click');
  const row = view.elements['outline-container'].children.find((n) => n.dataset.id === 'r1');
  check('activity is a tools sidebar row with escaped label and no cell id',
    !!row && nodeText(row).includes('activity: [read: &lt;nested&gt;]') && !nodeText(row).includes('cell-one'));
  if (row) fire(row, 'click');
  check('activity result navigation reaches its call', view.scrolledTargets.includes('entry-c1'));
}

console.log('delegated tool activity');
for (const name of ['agent', 'oracle']) {
  const activity = (message) => ({ role: 'tool_activity', cell_id: 'exec-cell', message });
  const entries = [
    { id: 'u', thread: 'user', type: 'message', message: { role: 'user', content: 'delegate this' } },
    { id: 'exec', parent_id: 'u', thread: 'user', type: 'message', message: {
      role: 'assistant', model: 'parent-model', content: [{ type: 'tool_call', id: 'exec-call', name: 'exec', arguments: {} }],
    } },
    { id: 'call', parent_id: 'exec', thread: 'user', type: 'message', message: activity({
      role: 'assistant', model: 'audit-only-model', usage: { input: 999 },
      content: [{ type: 'tool_call', id: 'delegate', name, arguments: { task: 'investigate' } }],
    }) },
    // A sibling result may become the persisted head before SubAgentStart arrives.
    { id: 'sibling', parent_id: 'call', thread: 'user', type: 'message', message: activity({
      role: 'tool_result', tool_call_id: 'sibling-call', tool_name: 'read_file', content: [],
    }) },
    { id: 'spawn', parent_id: 'sibling', thread: 'subagent', agent_id: 1,
      type: 'sub_agent_spawn', task: 'investigate' },
    { id: 'child', parent_id: 'spawn', thread: 'subagent', agent_id: 1, type: 'message', message: {
      role: 'assistant', model: 'child-model', content: [{ type: 'text', text: 'actual child transcript' }],
    } },
    { id: 'result', parent_id: 'sibling', thread: 'user', type: 'message', message: activity({
      role: 'tool_result', tool_call_id: 'delegate', tool_name: name, is_error: false,
      content: [{ type: 'text', text: 'child report' }],
      details: { kind: 'sub_agent_report', agent_id: 1, task: 'investigate', report: 'child report' },
    }) },
  ];
  const view = await renderData({ session_id: 'delegation', leaf_id: 'result', entries });
  const html = view.elements.messages.innerHTML;
  check(name + ' activity retains expandable child transcript',
    /<details class="subagent" id="subagent-1">[\s\S]*actual child transcript[\s\S]*<\/details>/.test(html));
  check(name + ' delayed spawn renders beneath audit call',
    html.slice(html.indexOf('id="entry-call"'), html.indexOf('id="entry-sibling"')).includes('id="subagent-1"'));
  const header = view.elements['header-container'].innerHTML;
  check(name + ' audit delegation is not model inference',
    header.includes('Messages:</span><span class="info-value">1 user, 2 assistant</span>') &&
    header.includes('Tool calls:</span><span class="info-value">2</span>') &&
    !header.includes('audit-only-model') && !header.includes('999'));
}

console.log('focused transcript');
{
  const view = await renderData(sessionData);
  const html = view.elements.messages.innerHTML;
  check('focus is the default transcript mode', /data-action="toggle-focus" aria-pressed="true"[^>]*>Focus</.test(view.elements['header-container'].innerHTML));
  check('thinking forms a group before prose', /<summary>thinking ×1<\/summary>[\s\S]*Let me look around.[\s\S]*<\/details>[\s\S]*Reading the file/.test(html));
  check('activity counts calls once and preserves failures and task results',
    html.includes('read_file ×2 · bash ×1 · edit ×1 · edit_file ×3 · agent ×1 · task results ×1 · 1 failed'));
  check('activity groups start collapsed', !/<details class="activity-group[^"]*"[^>]* open/.test(html));
  check('prose remains outside activity', /<\/details><div class="msg assistant"[^>]*id="entry-a2"/.test(html));
  check('delegated transcript remains available', html.includes('sub-agent finding'));
  check('mixed assistant has unique entry anchor', html.split('id="entry-a1"').length === 2);
}
{
  const view = await renderData(sessionData);
  fire(view.headerButtons['toggle-focus'], 'click');
  fire(view.headerButtons['toggle-tools'], 'click');
  check('the tools button reports its state', view.headerButtons['toggle-tools'].getAttribute('aria-pressed') === 'true');
  fire(view.headerButtons['toggle-focus'], 'click');
  check('global expansion carries into focus mode', /<details class="activity-group"[^>]* open/.test(view.elements.messages.innerHTML));
  check('a rebuilt header keeps the tools state',
    /data-action="toggle-tools" aria-pressed="true"/.test(view.elements['header-container'].innerHTML));
}

if (process.argv.includes('--browser')) {
  const { chromium } = await import('playwright');
  const browser = await chromium.launch({ headless: true, executablePath: process.env.CHROMIUM_PATH, args: ['--no-sandbox'] });
  const directory = mkdtempSync(join(tmpdir(), 'aj-export-'));
  try {
    const page = await browser.newPage({ viewport: { width: 1280, height: 900 } });
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.message));
    const replacements = {
      TITLE: 'Export test', CSS: read('template.css'), APP_JS: read('template.js'),
      MARKED_JS: read('vendor/marked.min.js'), LICENSES: '',
      SESSION_DATA: zlib.gzipSync(JSON.stringify(sessionData)).toString('base64'),
    };
    const file = join(directory, 'session.html');
    writeFileSync(file, read('template.html').replace(/{{(\w+)}}/g, (_, key) => replacements[key]));
    await page.goto(pathToFileURL(file).href);
    await page.locator('#entry-a3').waitFor();
    check('browser: focus is selected on load',
      await page.locator('[data-action="toggle-focus"]').getAttribute('aria-pressed') === 'true');
    const groups = page.locator('.activity-group');
    check('browser: hidden bodies are absent, not merely invisible',
      await page.locator('.tool-execution, .thinking-block, .subagent').count() === 0);
    check('browser: focused groups are collapsed', await groups.count() > 0 && await page.locator('.activity-group[open]').count() === 0);
    check('browser: prose visible, thinking hidden',
      await page.getByText('Reading the file.', { exact: true }).isVisible() &&
      !await page.getByText('Let me look around.', { exact: true }).isVisible());
    const download = page.waitForEvent('download');
    await page.locator('[data-action="download-json"]').click();
    const rows = readFileSync(await (await download).path(), 'utf8').trim().split('\n').map((line) => JSON.parse(line));
    const details = (id) => rows.find((e) => e.id === id).message.details;
    check('browser: JSONL expands tool output even before display',
      details('r1').body === projectedTextBody + '\n' && details('r2').stdout === output &&
      !details('r1').body_ref && !details('r2').stdout_ref);
    await page.goto(pathToFileURL(file).href + '#thread=1&targetId=sm');
    await page.reload();
    await page.locator('#entry-sm').waitFor();
    check('browser: direct child link hydrates only its run', await page.locator('#subagent-2').count() === 0);
    await page.goto(pathToFileURL(file).href);
    await page.reload();
    await page.locator('#entry-a3').waitFor();
    await groups.first().locator(':scope > summary').click();
    await page.getByText('Let me look around.', { exact: true }).waitFor({ timeout: 2500 });
    check('browser: individual summary opens thinking', await page.getByText('Let me look around.', { exact: true }).isVisible());
    await page.keyboard.press('Alt+o');
    check('browser: Alt+O marks the tools button pressed',
      await page.locator('[data-action="toggle-tools"]').getAttribute('aria-pressed') === 'true');
    check('browser: Alt+O opens all activity and output',
      await page.locator('.activity-group[open]').count() === await groups.count() &&
      await page.locator('.tool-output.expandable:not(.expanded)').count() === 0 &&
      await page.locator('.subagent:not([open])').count() === 0);
    await page.keyboard.press('Alt+o');
    check('browser: Alt+O closes all activity', await page.locator('.activity-group[open]').count() === 0);
    await page.locator('[data-entry-filter="tools"]').click();
    await page.locator('.outline-node[data-id="r1"]').click();
    await page.locator('#tool-call-c1').waitFor({ state: 'visible' });
    check('browser: tool navigation opens its activity ancestors', await page.locator('#tool-call-c1').isVisible());
    await page.locator('[data-entry-filter="subagents"]').click();
    await page.locator('.outline-node[data-id="sm"]').click();
    await page.locator('#entry-sm').waitFor({ state: 'visible' });
    check('browser: child navigation opens nested disclosures', await page.locator('#entry-sm').isVisible());
    await page.locator('#outline-search').fill('o');
    await page.keyboard.press('Alt+o');
    check('browser: shortcut leaves search editing alone', await page.locator('#entry-sm').isVisible());
    await page.locator('#outline-search').fill('');
    await page.locator('[data-action="toggle-focus"]').click();
    check('browser: full mode restored without duplicated anchors',
      await groups.count() === 0 && await page.locator('#entry-a1').count() === 1);
    await page.locator('[data-action="toggle-focus"]').click();
    await page.keyboard.press('Alt+o');
    await page.locator('.thread-row[data-thread="4"]').click();
    check('browser: mode and expansion survive branch navigation',
      await page.locator('[data-action="toggle-focus"]').getAttribute('aria-pressed') === 'true' &&
      await page.locator('.activity-group[open]').count() > 0);
    await page.keyboard.press('t');
    check('browser: T hides thinking and unpresses its button',
      await page.locator('[data-action="toggle-thinking"]').getAttribute('aria-pressed') === 'false' &&
      await page.locator('.thinking-text:visible').count() === 0);
    check('browser: Reset is enabled by a changed filter and restores the default',
      await page.locator('#filter-default').isEnabled());
    await page.locator('#filter-default').click();
    check('browser: Reset returns to the default filters',
      await page.locator('#filter-default').isDisabled() &&
      await page.locator('[data-entry-filter="tools"]').getAttribute('aria-pressed') === 'false');
    await page.locator('.outline-node[data-id="u1"]').click();
    check('browser: links keep shared prompts on their selected thread', page.url().endsWith('#thread=4&targetId=u1'));
    await page.reload();
    await page.locator('#entry-u1b').waitFor();
    await page.locator('.fork-point').click();
    check('browser: parent jump', page.url().endsWith('#thread=1&targetId=u1') && await page.locator('#entry-a3').count() === 1);
    await page.goBack();
    await page.locator('#entry-u1b').waitFor();
    await page.goForward();
    await page.locator('#entry-a3').waitFor();
    await page.setViewportSize({ width: 1100, height: 420 });
    await page.evaluate(() => window.scrollTo(0, 340));
    await page.locator('[data-thread="4"]').click();
    await page.locator('[data-thread="1"]').click();
    check('browser: returning restores thread position', await page.evaluate(() => window.scrollY === 340));
    await page.locator('#outline-search').fill('Fix the');
    check('browser: shared search result appears once', await page.locator('.outline-node').count() === 1 &&
      await page.locator('.result-heading').textContent() === 'smoke-session Fix <bug> (1)');
    await page.locator('#outline-search').fill('alternative');
    await page.locator('.outline-node').click();
    check('browser: search opens sibling', await page.locator('#entry-u1b').isVisible());
    await page.setViewportSize({ width: 390, height: 844 });
    check('browser: the heading clears the sidebar button on a narrow screen', await page.evaluate(() =>
      document.querySelector('.header h1').getBoundingClientRect().top + scrollY >=
        document.getElementById('hamburger').getBoundingClientRect().bottom));
    check('browser: wide table scrolls within the transcript', await page.locator('#entry-u1b table').evaluate(el => el.scrollWidth > el.clientWidth));
    check('browser: mobile transcript fits viewport', await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth));
    await page.locator('#hamburger').click();
    await page.locator('#archive summary').click();
    await page.locator('[data-thread="7"]').click();
    check('browser: archived thread opens and drawer closes', await page.locator('#entry-k2').isVisible() &&
      await page.locator('#sidebar.open').count() === 0);
    check('browser: no renderer errors', errors.length === 0);
  } finally {
    rmSync(directory, { recursive: true });
    await browser.close();
  }
}

console.log('');
if (failures) {
  console.error(failures + ' assertion(s) failed');
  process.exit(1);
}
console.log('all checks passed');
