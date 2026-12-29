(async function () {
  'use strict';

  // ============================================================
  // DATA LOADING
  // ============================================================
  //
  // The session is embedded in a <script> island as gzip-compressed,
  // base64-encoded JSON:
  //   { session_id, selected_thread, threads, entries: [LogEntry, ...] }
  // The Rust exporter redacts environment values, omits provider replay
  // signatures and compacts repeated tool output.
  //
  // The load is async (inflate is stream-based) and fails on a browser
  // without DecompressionStream, so we bail with a visible message
  // rather than leave a blank page.
  let data;
  try {
    data = await loadSessionData();
  } catch (e) {
    showLoadError();
    console.error('aj export: could not load the session data', e);
    return;
  }
  const entries = data.entries || [];

  // Inflate and parse the data island. The exporter gzips the JSON and
  // base64-encodes it; the base64 alphabet has no `<`, so the payload is
  // inert in its script element. We reverse both steps here.
  async function loadSessionData() {
    const raw = document.getElementById('session-data').textContent.trim();
    let bytes;
    if (Uint8Array.fromBase64) {
      bytes = Uint8Array.fromBase64(raw);
    } else {
      const binary = atob(raw);
      bytes = new Uint8Array(binary.length);
      for (let i = 0; i < binary.length; i++) bytes[i] = binary.charCodeAt(i);
    }
    const stream = new Blob([bytes]).stream().pipeThrough(new DecompressionStream('gzip'));
    return JSON.parse(await new Response(stream).text());
  }

  function showLoadError() {
    const msg = document.getElementById('messages');
    if (msg) {
      msg.innerHTML = '<div class="error-text">This session export could not be loaded. ' +
        'Open it in a browser released in 2023 or later.</div>';
    }
  }

  const byId = new Map(entries.map((e) => [e.id, e]));
  // A fork can have the same head as its parent. Index only the entries
  // written after its fork point, never the inherited prefix.
  const threads = data.threads;
  const byThread = new Map(threads.map((t) => [t.id, t]));
  const owner = new Map();
  for (const t of threads) {
    let entry = byId.get(t.head_id);
    while (entry && entry.id !== t.fork_entry_id && !owner.has(entry.id)) {
      owner.set(entry.id, t);
      entry = byId.get(entry.parent_id);
    }
  }
  const execution = new Map(owner);
  const position = new Map(entries.map((e, i) => [e.id, i]));
  // A deleted parent can leave a retained prefix shared by survivors.
  // Route its search results to a survivor with the longest prefix, so
  // even reports arriving between sibling fork points are reachable.
  const retained = threads.filter((t) => t.fork_entry_id && !byThread.has(t.parent_id));
  retained.sort((a, b) => position.get(b.fork_entry_id) - position.get(a.fork_entry_id));
  for (const t of retained) {
    let entry = byId.get(t.fork_entry_id);
    while (entry && !owner.has(entry.id)) {
      owner.set(entry.id, t);
      entry = byId.get(entry.parent_id);
    }
  }
  for (const e of entries) {
    if (e.thread === 'subagent') owner.set(e.id, owner.get(mainThreadHost(e.id)) || threads[0]);
  }

  // Parent links select a path of user entries, not a time range for a
  // child transcript. Every inherited segment ends at its own fork point.
  // Entry order is meaningful within each user thread and its children.
  function visibleIn(thread, path) {
    const limits = new Map();
    let source = thread;
    let limit = Infinity;
    for (let i = path.length - 1; i >= 0; i--) {
      const id = path[i].id;
      if (execution.get(id) !== source) {
        source = execution.get(id);
        limit = position.get(id);
      }
      limits.set(id, limit);
    }
    return (e) => e.thread === 'subagent'
      ? position.get(e.id) <= limits.get(mainThreadHost(e.id))
      : limits.has(e.id);
  }

  // Agent numbers are unique only within a projected conversation.
  // A `sub_agent_spawn` entry roots each run. Its persisted
  // parent is the main-thread head when the spawn event is handled, which
  // can be a sibling tool result appended after an assistant's delegation
  // call, including a ToolActivity call. Walk back to that call so the run
  // still nests beneath its owner.
  const spawnsByParent = new Map();
  const spawnByAgentId = new Map();
  const subThread = new Map();

  function spawnHostId(spawn) {
    let cur = spawn.parent_id != null ? byId.get(spawn.parent_id) : null;
    const seen = new Set();
    while (cur && cur.thread !== 'subagent' && !seen.has(cur.id)) {
      seen.add(cur.id);
      const wrapper = cur.type === 'message' ? cur.message : null;
      const m = wrapper && wrapper.role === 'tool_activity' ? wrapper.message : wrapper;
      if (m && m.role === 'assistant' && (m.content || []).some((b) => b.type === 'tool_call' && (b.name === 'agent' || b.name === 'oracle'))) {
        return cur.id;
      }
      cur = cur.parent_id != null ? byId.get(cur.parent_id) : null;
    }
    return spawn.parent_id;
  }

  // Tool-result lookup so an assistant's tool call can render its result
  // inline; tool-call lookup so an outline node can name a tool result.
  function callKey(entry, id) {
    return JSON.stringify([owner.get(entry.id)?.id, entry.agent_id, id]);
  }
  const resultByCall = new Map();
  const toolCallById = new Map();
  for (const e of entries) {
    const m = e.type === 'message' ? e.message : null;
    if (!m) continue;
    if (m.role === 'assistant') {
      for (const b of m.content || []) {
        if (b.type === 'tool_call') toolCallById.set(callKey(e, b.id), { name: b.name, arguments: b.arguments, entry_id: e.id });
      }
    }
  }

  // Audit calls are scoped to their execution cell, not model responses.
  const activityCalls = new Map();
  const activityResults = new Map();
  function activityKey(entry, id) {
    return callKey(entry, [entry.message.cell_id, id]);
  }
  for (const entry of entries) {
    const wrapper = entry.type === 'message' && entry.message;
    if (!wrapper || wrapper.role !== 'tool_activity' || !wrapper.message) continue;
    const m = wrapper.message;
    if (m.role === 'assistant') {
      for (const call of m.content || []) {
        if (call.type === 'tool_call') activityCalls.set(activityKey(entry, call.id), { call, entry });
      }
    }
  }

  // A continuation can supply a different result for a shared call.
  // If the result has no local call, check its own ancestry only.
  function callForResult(entry) {
    const id = entry.message.tool_call_id;
    const local = toolCallById.get(callKey(entry, id));
    if (local || entry.thread === 'subagent') return local;
    let parent = byId.get(entry.parent_id);
    const seen = new Set();
    while (parent && !seen.has(parent.id)) {
      seen.add(parent.id);
      const inherited = toolCallById.get(callKey(parent, id));
      if (inherited?.entry_id === parent.id) return inherited;
      parent = byId.get(parent.parent_id);
    }
  }

  function indexConversation() {
    spawnsByParent.clear();
    spawnByAgentId.clear();
    subThread.clear();
    resultByCall.clear();
    activityResults.clear();
    for (const entry of conversation) {
      if (entry.type === 'sub_agent_spawn') {
        const hostId = spawnHostId(entry);
        if (!spawnsByParent.has(hostId)) spawnsByParent.set(hostId, []);
        spawnsByParent.get(hostId).push(entry);
        spawnByAgentId.set(entry.agent_id, entry);
      }
      if (entry.thread === 'subagent' && entry.agent_id != null) {
        if (!subThread.has(entry.agent_id)) subThread.set(entry.agent_id, []);
        subThread.get(entry.agent_id).push(entry);
      }
      const m = entry.type === 'message' && entry.message;
      if (m?.role === 'tool_result') {
        const call = callForResult(entry);
        if (call) resultByCall.set(call, m);
      }
      if (m?.role === 'tool_activity' && m.message?.role === 'tool_result') {
        activityResults.set(activityKey(entry, m.message.tool_call_id), m.message);
      }
    }
  }

  function renderToolActivity(entry) {
    const m = entry.message.message;
    if (!m) return '';
    let html = '<div id="entry-' + escapeHtml(entry.id) + '">';
    html += '<div class="summary">Tool activity</div>';
    if (m.role === 'assistant') {
      for (const call of m.content || []) {
        if (call.type === 'tool_call') {
          html += renderToolExecution({ ...call, id: 'activity-' + entry.id + '-' + call.id },
            activityResults.get(activityKey(entry, call.id)));
        }
      }
    } else if (m.role === 'tool_result') {
      if (activityCalls.has(activityKey(entry, m.tool_call_id))) return '';
      html += renderToolExecution({ id: 'activity-' + entry.id, name: m.tool_name }, m);
    }
    return html + renderSpawnedRuns(entry) + '</div>';
  }

  function hasInlineRun(call, result) {
    const agentId = result && result.details && result.details.agent_id;
    const spawn = agentId != null ? spawnByAgentId.get(agentId) : null;
    const childEntries = agentId != null ? subThread.get(agentId) : null;
    return !!(spawn && call && spawnHostId(spawn) === call.entry_id && childEntries &&
      childEntries.some((e) => e.type === 'message' && e.message && e.message.role === 'assistant'));
  }

  // ============================================================
  // HELPERS
  // ============================================================

  function escapeHtml(text) {
    return String(text)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');
  }

  function replaceTabs(text) {
    return text.replace(/\t/g, '    ');
  }

  function normalize(s) {
    return s.replace(/[\n\t]/g, ' ').trim();
  }

  function truncate(s, maxLen) {
    maxLen = maxLen || 100;
    return s.length <= maxLen ? s : s.slice(0, maxLen) + '\u2026';
  }

  function shortenPath(p) {
    if (typeof p !== 'string') return '';
    const m = p.match(/^\/(?:Users|home)\/[^/]+(\/.*)?$/);
    return m ? '~' + (m[1] || '') : p;
  }

  function formatTokens(count) {
    if (count < 1000) return String(count);
    if (count < 10000) return (count / 1000).toFixed(1) + 'k';
    if (count < 1000000) return Math.round(count / 1000) + 'k';
    return (count / 1000000).toFixed(1) + 'M';
  }

  // Two decimals, except that a spend too small to show is not printed
  // as free.
  function formatCost(cost) {
    return cost > 0 && cost < 0.005 ? '< $0.01' : '$' + cost.toFixed(2);
  }

  function formatDate(ts) {
    if (!ts) return 'unknown';
    const d = new Date(ts);
    return isNaN(d.getTime()) ? 'unknown' : d.toLocaleString();
  }

  // Restrict markdown link/image URLs to a scheme allow-list so a
  // transcript cannot smuggle a javascript: URL into the shared page.
  function sanitizeUrl(value) {
    const href = String(value || '').trim().replace(/[\u0000-\u001f\u007f]/g, '');
    if (!href) return href;
    const scheme = href.match(/^([A-Za-z][A-Za-z0-9+.-]*):/);
    if (scheme && !/^(https?|mailto|tel|ftp)$/i.test(scheme[1])) return null;
    return href;
  }

  function textOf(content) {
    if (typeof content === 'string') return content;
    if (Array.isArray(content)) {
      return content.filter((c) => c.type === 'text' && c.text).map((c) => c.text).join('');
    }
    return '';
  }

  // ============================================================
  // MARKDOWN
  // ============================================================
  //
  // Configure marked to render authored prose only. Raw HTML in the
  // source is shown as literal text (the html/tag tokenizers return
  // undefined), matching the TUI and keeping a shared transcript from
  // injecting markup. Code blocks and inline code are escaped and shown
  // in a monospace block. We do not syntax-highlight.
  marked.use({
    breaks: true,
    gfm: true,
    tokenizer: {
      html() { return undefined; },
      tag() { return undefined; },
    },
    renderer: {
      link(token) {
        const href = sanitizeUrl(token.href);
        if (href === null) return this.parser.parseInline(token.tokens);
        const title = token.title ? ' title="' + escapeHtml(token.title) + '"' : '';
        return '<a href="' + escapeHtml(href) + '"' + title + '>' + this.parser.parseInline(token.tokens) + '</a>';
      },
      image(token) {
        const href = sanitizeUrl(token.href);
        if (href === null) return escapeHtml(token.text || '');
        const title = token.title ? ' title="' + escapeHtml(token.title) + '"' : '';
        return '<img src="' + escapeHtml(href) + '" alt="' + escapeHtml(token.text || '') + '"' + title + '>';
      },
      code(token) {
        return '<pre><code>' + escapeHtml(token.text) + '</code></pre>';
      },
      codespan(token) {
        return '<code>' + escapeHtml(token.text) + '</code>';
      },
    },
  });

  function md(text) {
    return marked.parse(text == null ? '' : String(text));
  }

  // ============================================================
  // TOOL OUTPUT (expandable preview)
  // ============================================================
  //
  // Long output collapses to a preview, with the full text behind an
  // inline toggle (the global "O" shortcut expands all of them at once).
  // `head` keeps the first lines, `tail` keeps the last lines, matching
  // the TUI's per-variant truncation.
  const TEXT_LINES = 10;
  const BASH_LINES = 5;
  const TOGGLE = "if(window.getSelection().toString())return;this.classList.toggle('expanded')";

  function outputBlock(text, mode, limit, cls) {
    text = replaceTabs(text);
    let lines = text.split('\n');
    if (lines.length && lines[lines.length - 1] === '') lines.pop();
    const clsAttr = cls ? ' ' + cls : '';
    const pre = (s) => '<pre>' + escapeHtml(s) + '</pre>';

    if (lines.length <= limit) {
      return '<div class="tool-output' + clsAttr + '">' + pre(lines.join('\n')) + '</div>';
    }

    const full = '<div class="output-full">' + pre(lines.join('\n')) + '</div>';
    let preview;
    if (mode === 'head') {
      const hidden = lines.length - limit;
      preview = '<div class="output-preview">' + pre(lines.slice(0, limit).join('\n')) +
        '<div class="expand-hint">\u2026 (' + hidden + ' more lines)</div></div>';
    } else {
      const split = lines.length - limit;
      preview = '<div class="output-preview"><div class="expand-hint">\u2026 (' + split +
        ' earlier lines)</div>' + pre(lines.slice(split).join('\n')) + '</div>';
    }
    return '<div class="tool-output expandable' + clsAttr + '" onclick="' + TOGGLE + '">' + preview + full + '</div>';
  }

  // ============================================================
  // DIFF (line-level, LCS with a 3-line context window)
  // ============================================================

  function lcsDiff(a, b) {
    const n = a.length, m = b.length;
    // Guard against pathological inputs: the DP table is O(n*m).
    if (n * m > 4000000) {
      return a.map((l) => ({ tag: 'del', line: l })).concat(b.map((l) => ({ tag: 'add', line: l })));
    }
    const dp = [];
    for (let i = 0; i <= n; i++) dp.push(new Int32Array(m + 1));
    for (let i = n - 1; i >= 0; i--) {
      for (let j = m - 1; j >= 0; j--) {
        dp[i][j] = a[i] === b[j] ? dp[i + 1][j + 1] + 1 : Math.max(dp[i + 1][j], dp[i][j + 1]);
      }
    }
    const out = [];
    let i = 0, j = 0;
    while (i < n && j < m) {
      if (a[i] === b[j]) { out.push({ tag: 'eq', line: a[i] }); i++; j++; }
      else if (dp[i + 1][j] >= dp[i][j + 1]) { out.push({ tag: 'del', line: a[i] }); i++; }
      else { out.push({ tag: 'add', line: b[j] }); j++; }
    }
    while (i < n) out.push({ tag: 'del', line: a[i++] });
    while (j < m) out.push({ tag: 'add', line: b[j++] });
    return out;
  }

  function renderStoredDiff(lines) {
    let html = '<div class="tool-diff">';
    for (const line of lines) {
      if (line.startsWith('--- a/') || line.startsWith('+++ b/')) continue;
      const cls = line.startsWith('- ') ? 'diff-removed' :
        line.startsWith('+ ') ? 'diff-added' : 'diff-context';
      html += '<div class="' + cls + '">' + escapeHtml(replaceTabs(line)) + '</div>';
    }
    return html + '</div>';
  }

  function renderDiff(before, after) {
    const ops = lcsDiff(before.split('\n'), after.split('\n'));
    const CONTEXT = 3;
    const keep = ops.map((_, idx) => {
      const lo = Math.max(0, idx - CONTEXT), hi = Math.min(ops.length - 1, idx + CONTEXT);
      for (let k = lo; k <= hi; k++) if (ops[k].tag !== 'eq') return true;
      return false;
    });
    let html = '<div class="tool-diff">';
    let lastKept = -2;
    for (let idx = 0; idx < ops.length; idx++) {
      if (!keep[idx]) continue;
      if (idx > lastKept + 1) html += '<div class="diff-context">\u2026</div>';
      lastKept = idx;
      const op = ops[idx];
      const cls = op.tag === 'del' ? 'diff-removed' : op.tag === 'add' ? 'diff-added' : 'diff-context';
      const sign = op.tag === 'del' ? '-' : op.tag === 'add' ? '+' : ' ';
      html += '<div class="' + cls + '">' + sign + ' ' + escapeHtml(replaceTabs(op.line)) + '</div>';
    }
    return html + '</div>';
  }

  // ============================================================
  // MESSAGE RENDERING
  // ============================================================

  function renderToolResultFallback(result) {
    const text = result ? textOf(result.content) : '';
    return text ? outputBlock(text, 'head', TEXT_LINES) : '';
  }

  // Mirror the compact content_text reference in aj-session/tool_details.
  // Leave unknown shapes alone, including extensions on inline details.
  function toolDetails(result) {
    const d = result?.details;
    if (!d || (!d.body_ref && !d.stdout_ref && !d.stderr_ref)) return d;
    if (!Array.isArray(result.content) || !result.content.every((c) => c.type === 'text' && typeof c.text === 'string')) return d;
    const blocks = result.content.map((c) => c.text);
    if (d.kind === 'bash') {
      // Stream offsets are UTF-8 bytes, not JS string indices.
      const bytes = new TextEncoder().encode(blocks.join(''));
      const decoder = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });
      const expanded = { ...d };
      for (const field of ['stdout', 'stderr']) {
        const key = field + '_ref';
        if (!(key in d)) continue;
        const ref = d[key];
        if (field in d || ref?.source !== 'content_text' || Object.keys(ref).length !== 3 ||
            !Number.isSafeInteger(ref.start) || ref.start < 0 ||
            !Number.isSafeInteger(ref.len) || ref.len < 0 || ref.start + ref.len > bytes.length) return d;
        try {
          expanded[field] = decoder.decode(bytes.subarray(ref.start, ref.start + ref.len));
        } catch { return d; }
        delete expanded[key];
      }
      return expanded;
    }
    const ref = d.body_ref;
    if (d?.kind !== 'text' || Object.keys(d).length !== 3 || typeof d.summary !== 'string' ||
        ref?.source !== 'content_text' || typeof ref.append_newline !== 'boolean' ||
        Object.keys(ref).length !== (ref.join === undefined ? 2 : 3) ||
        (ref.join !== undefined && typeof ref.join !== 'string')) return d;
    const body = blocks.join(ref.join || '') + (ref.append_newline ? '\n' : '');
    return { kind: 'text', summary: d.summary, body };
  }

  function renderToolDetails(name, result) {
    const details = toolDetails(result);
    if (!details || !details.kind) {
      return renderToolResultFallback(result);
    }
    switch (details.kind) {
      case 'text': {
        let html = '';
        if (details.summary) html += '<div class="summary">' + escapeHtml(details.summary) + '</div>';
        if (typeof details.body === 'string') {
          if (details.body) html += outputBlock(details.body, 'head', TEXT_LINES);
        } else {
          html += renderToolResultFallback(result);
        }
        return html;
      }
      case 'diff': {
        const canonical = details.format === 'display-v1' &&
          typeof details.path === 'string' && Array.isArray(details.lines) &&
          details.lines.every((line) => typeof line === 'string' &&
            !line.includes('\r') && !line.includes('\n') &&
            (line === '--- a/' + details.path ||
              line === '+++ b/' + details.path ||
              line === '\u2026' || line.startsWith('+ ') ||
              line.startsWith('- ') || line.startsWith('  ')));
        if (canonical) {
          return '<div class="summary">' + escapeHtml(details.path) + '</div>' +
            renderStoredDiff(details.lines);
        }
        // Valid legacy details are normalized by the exporter. Keep this path
        // for malformed or unrecognized records that still have usable snapshots.
        if (typeof details.before === 'string' && typeof details.after === 'string') {
          const path = typeof details.path === 'string' ? details.path : name;
          return '<div class="summary">' + escapeHtml(path) + '</div>' +
            renderDiff(details.before, details.after);
        }
        return renderToolResultFallback(result);
      }
      case 'bash': {
        let html = '<div class="tool-command">$ ' + escapeHtml(details.command || '') + '</div>';
        if (details.stdout) html += outputBlock(details.stdout, 'tail', BASH_LINES);
        if (details.stderr) html += outputBlock(details.stderr, 'tail', BASH_LINES, 'stderr');
        if (details.truncated) html += '<div class="summary">[output truncated]</div>';
        if (details.exit_code != null && details.exit_code !== 0) {
          html += '<div class="summary">exit code ' + escapeHtml(String(details.exit_code)) + '</div>';
        }
        return html;
      }
      case 'sub_agent_report':
        // Reached only for a failed run kept by renderToolCall; the
        // success path is shown by the inline sub-agent box.
        return '<div class="summary">' + escapeHtml(details.task || '') + '</div>' + md(details.report || '');
      case 'image': {
        let html = details.summary ? '<div class="summary">' + escapeHtml(details.summary) + '</div>' : '';
        const img = (result.content || []).find((c) => c.type === 'image');
        if (img) html += imageTag(img, 'tool-image');
        return html;
      }
      case 'json': {
        const copy = Object.assign({}, details);
        delete copy.kind;
        return '<pre>' + escapeHtml(JSON.stringify(copy, null, 2)) + '</pre>';
      }
      default:
        return '';
    }
  }

  function imageTag(img, cls) {
    return '<img class="' + cls + '" alt="image" src="data:' + escapeHtml(img.mime_type || 'image/png') +
      ';base64,' + escapeHtml(img.data || '') + '">';
  }

  function renderToolExecution(call, result) {
    const isError = (result && result.is_error) || false;
    const cls = result ? (isError ? 'error' : 'success') : 'pending';
    let html = '<div class="tool-execution ' + cls + '" id="tool-call-' + escapeHtml(call.id) + '">';
    html += '<div class="tool-header"><span class="tool-name">' + escapeHtml(call.name) + '</span></div>';
    html += renderToolDetails(call.name, result);
    return html + '</div>';
  }

  function renderToolCall(entry, call) {
    const indexed = toolCallById.get(callKey(entry, call.id));
    const result = resultByCall.get(indexed);
    if (call.name === 'agent') {
      // A persisted spawn renders the successful report in its inline box.
      // Legacy or incomplete logs have only the tool result, so keep that
      // result visible unless a matching run has renderable child content.
      return result && (result.is_error || !hasInlineRun(indexed, result)) ? renderToolExecution(call, result) : '';
    }
    return renderToolExecution(call, result);
  }

  // A small button that copies a deep link to its message. The handler
  // is delegated from #messages (see init).
  function copyLinkButton(id) {
    return '<button class="copy-link-btn" data-entry-id="' + escapeHtml(id) +
      '" title="Copy link to this message" aria-label="Copy link to this message">' +
      '<svg width="13" height="13" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">' +
      '<path d="M10 13a5 5 0 0 0 7.54.54l3-3a5 5 0 0 0-7.07-7.07l-1.72 1.71"/>' +
      '<path d="M14 11a5 5 0 0 0-7.54-.54l-3 3a5 5 0 0 0 7.07 7.07l1.71-1.71"/></svg></button>';
  }

  function renderAssistant(entry, fragment = false, anchor = true) {
    const msg = entry.message;

    // Build the message body (text, thinking, error) first. Tool calls
    // are not part of the body: they render as sibling blocks after the
    // bubble, matching the TUI where each tool execution is its own block
    // beneath the assistant message rather than nested inside it.
    let body = '';
    for (const block of msg.content || []) {
      if (block.type === 'text' && block.text && block.text.trim()) {
        body += '<div class="markdown-content">' + md(block.text) + '</div>';
      } else if (block.type === 'thinking' && block.thinking && block.thinking.trim()) {
        body += '<div class="thinking-block">' +
          '<div class="thinking-text" onclick="' + TOGGLE + '">' + escapeHtml(block.thinking) + '</div>' +
          '<div class="thinking-collapsed">Thinking \u2026</div></div>';
      }
    }
    // A failed turn records its cause on the message, not in a block.
    if ((msg.stop_reason === 'Error' || msg.stop_reason === 'Aborted') && msg.error) {
      body += '<div class="error-text">' + escapeHtml(msg.error.category) + ': ' + escapeHtml(msg.error.message) + '</div>';
    }

    // Skip the bubble entirely for a tool-only turn so we don't leave an
    // empty "Assistant" box hanging above its tool executions.
    let html = '';
    if (body) {
      html += '<div class="msg assistant" ' + (anchor ? 'id="entry-' + escapeHtml(entry.id) + '"' : '') + '>' + copyLinkButton(entry.id) +
        '<div class="role">Assistant <span class="model">' + escapeHtml(msg.model || '') + '</span></div>' +
        body + '</div>';
    } else if (anchor) {
      // Tool-only assistant messages have no bubble, but their sidebar row still
      // needs a stable target immediately before the rendered tool blocks.
      html += '<span class="entry-anchor" id="entry-' + escapeHtml(entry.id) + '"></span>';
    }

    if (fragment) return html;
    for (const block of msg.content || []) {
      if (block.type === 'tool_call') html += renderToolCall(entry, block);
    }

    return html + renderSpawnedRuns(entry);
  }

  function renderSpawnedRuns(entry) {
    let html = '';
    for (const spawn of spawnsByParent.get(entry.id) || []) {
      html += renderSubAgent(spawn);
    }
    return html;
  }

  // Keep only a summary in the DOM until a disclosure is opened. Both
  // maps belong to one rendering of the current thread.
  const deferred = new Map();
  const groupForEntry = new Map();
  let nextGroup = 0;

  function disclosure(id, cls, summary, render) {
    if (!toolsExpanded) deferred.set(id, render);
    return '<details class="' + cls + '" id="' + escapeHtml(id) + '"' +
      (toolsExpanded ? ' open' : '') + '><summary>' + summary + '</summary>' +
      (toolsExpanded ? render() : '') + '</details>';
  }

  function populate(box) {
    const render = deferred.get(box.id);
    if (!render) return;
    deferred.delete(box.id);
    box.insertAdjacentHTML('beforeend', render());
    applyDisplayState(box);
  }

  document.getElementById('messages').addEventListener('toggle', (event) => {
    if (event.target.open) populate(event.target);
  }, true);

  function renderSubAgent(spawn) {
    const summary = '<span class="sub-head">Sub-agent #' + escapeHtml(String(spawn.agent_id)) + '</span> ' +
      '<span class="sub-task">' + escapeHtml(normalize(spawn.task || '')) + '</span>';
    return disclosure('subagent-' + spawn.agent_id, 'subagent', summary,
      () => renderTranscript(subThread.get(spawn.agent_id) || []));
  }

  function renderUser(entry) {
    const content = entry.message.content;
    let html = '<div class="msg user" id="entry-' + escapeHtml(entry.id) + '">' + copyLinkButton(entry.id) + '<div class="role">User</div>';
    if (Array.isArray(content)) {
      for (const c of content) {
        if (c.type === 'image') html += imageTag(c, 'message-image');
      }
    }
    const text = textOf(content);
    if (text.trim()) html += '<div class="markdown-content">' + md(text) + '</div>';
    return html + '</div>';
  }

  // One line naming a background task and how it ended, shared by the
  // transcript and the sidebar. Plain text: callers escape it.
  function taskNotificationLine(m) {
    const outcome = m.outcome || {};
    const status = outcome.status || 'succeeded';
    let verb = status === 'succeeded' ? 'succeeded' : (status === 'killed' ? 'was killed' : 'failed');
    if (status === 'failed' && outcome.code != null) verb += ' (exit ' + outcome.code + ')';
    return 'task ' + normalize(String(m.label || '')) + ' ' + verb;
  }

  function renderTaskNotification(entry) {
    const m = entry.message;
    const succeeded = ((m.outcome || {}).status || 'succeeded') === 'succeeded';
    const cls = succeeded ? 'task-notification' : 'task-notification err';
    let html = '<div class="' + cls + '" id="entry-' + escapeHtml(entry.id) + '">' +
      copyLinkButton(entry.id) +
      '<div class="task-notification-head">' + escapeHtml(taskNotificationLine(m)) + '</div>';
    if (m.body && m.body.trim()) {
      html += '<pre class="task-notification-body">' + escapeHtml(m.body) + '</pre>';
    }
    return html + '</div>';
  }

  // Environment values are redacted before this renderer receives them and
  // remain unread here. Keys are arbitrary persisted text. Quote delimiters
  // and render every non-ASCII or control code point as inert ASCII text.
  function quoteDisplayText(value) {
    let out = '"';
    for (const ch of String(value)) {
      if (ch === '"') out += '\\"';
      else if (ch === '\'') out += "\\'";
      else if (ch === '\\') out += '\\\\';
      else if (ch === '\0') out += '\\0';
      else if (ch === '\n') out += '\\n';
      else if (ch === '\r') out += '\\r';
      else if (ch === '\t') out += '\\t';
      else {
        const cp = ch.codePointAt(0);
        out += cp < 0x20 || cp > 0x7E
          ? '\\u{' + cp.toString(16) + '}'
          : ch;
      }
    }
    return out + '"';
  }

  function formatEnvKeys(entry) {
    const keys = Object.keys((entry && entry.env) || {}).sort();
    return keys.length ? keys.map(quoteDisplayText).join(', ') : 'none';
  }

  function formatAccountChange(entry) {
    const label = entry.account == null ? 'Provider default'
      : entry.account === '' ? 'unnamed account' : entry.account;
    return 'Account for ' + entry.provider + ': ' + label;
  }

  function renderEntry(entry) {
    if (entry.type === 'message') {
      const msg = entry.message;
      if (!msg) return '';
      if (msg.role === 'tool_activity') return renderToolActivity(entry);
      if (msg.role === 'user') return renderUser(entry);
      if (msg.role === 'assistant') return renderAssistant(entry);
      if (msg.role === 'task_notification') return renderTaskNotification(entry);
      // Tool results are shown inline under their call.
      return '';
    }
    if (entry.type === 'compaction') {
      return '<div class="compaction" id="entry-' + escapeHtml(entry.id) + '"><div class="compaction-head">Context compacted</div>' +
        md(entry.summary || '') + '</div>';
    }
    if (entry.type === 'model_change') {
      return '<div class="model-change" id="entry-' + escapeHtml(entry.id) + '">switched model to <span class="model-name">' +
        escapeHtml(entry.provider + '/' + entry.model_id) + '</span></div>';
    }
    if (entry.type === 'thinking_change') {
      return '<div class="notice" id="entry-' + escapeHtml(entry.id) + '">thinking: ' + escapeHtml(entry.level) + '</div>';
    }
    if (entry.type === 'speed_change') {
      return '<div class="notice" id="entry-' + escapeHtml(entry.id) + '">speed: ' + escapeHtml(entry.speed) + '</div>';
    }
    if (entry.type === 'verbosity_change') {
      return '<div class="notice" id="entry-' + escapeHtml(entry.id) + '">verbosity: ' + escapeHtml(entry.verbosity) + '</div>';
    }
    if (entry.type === 'account_change') {
      return '<div class="notice" id="entry-' + escapeHtml(entry.id) + '">' + escapeHtml(formatAccountChange(entry)) + '</div>';
    }
    if (entry.type === 'env_change') {
      return '<div class="notice" id="entry-' + escapeHtml(entry.id) + '">environment set: ' +
        escapeHtml(formatEnvKeys(entry)) + '</div>';
    }
    return '';
  }

  // Per-entry isolation: a single malformed record renders a placeholder
  // instead of aborting the whole transcript.
  function renderEntrySafe(entry) {
    try {
      return renderEntry(entry);
    } catch (e) {
      return '<div class="error-text">[failed to render entry ' + escapeHtml((entry && entry.id) || '?') + ']</div>';
    }
  }

  // ============================================================
  // HEADER / STATS
  // ============================================================

  // Fold one `usage` object into the running totals. Both spenders come
  // through here: an assistant message, and a compaction checkpoint whose
  // summarizer exchange is never a message entry and so has nowhere else
  // to be counted.
  function foldUsage(s, usage) {
    s.tokens.input += usage.input || 0;
    s.tokens.output += usage.output || 0;
    s.tokens.cacheRead += usage.cache_read || 0;
    s.tokens.cacheWrite += usage.cache_write || 0;
    if (usage.cost) s.cost += usage.cost.total || 0;
  }

  function computeStats(rows) {
    const s = {
      user: 0, assistant: 0, toolCalls: 0, compactions: 0,
      tokens: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 }, cost: 0,
      models: new Set(),
    };
    for (const e of rows) {
      if (e.type === 'compaction') {
        s.compactions++;
        if (e.usage) foldUsage(s, e.usage);
      }
      if (e.type !== 'message' || !e.message) continue;
      const m = e.message;
      // A task notification carries `role:"task_notification"`, so it is
      // naturally excluded from the user counter and every other stat.
      if (m.role === 'tool_activity') {
        const inner = m.message || {};
        if (inner.role === 'assistant') s.toolCalls += (inner.content || []).filter((c) => c.type === 'tool_call').length;
      } else if (m.role === 'user') s.user++;
      else if (m.role === 'assistant') {
        s.assistant++;
        if (m.model) s.models.add(m.provider ? m.provider + '/' + m.model : m.model);
        if (m.usage) foldUsage(s, m.usage);
        s.toolCalls += (m.content || []).filter((c) => c.type === 'tool_call').length;
      }
    }
    return s;
  }

  const totals = computeStats(entries);
  function stats(s) {
    const flow = [];
    if (s.tokens.input) flow.push('\u2191' + formatTokens(s.tokens.input));
    if (s.tokens.output) flow.push('\u2193' + formatTokens(s.tokens.output));
    const tokenParts = flow.length ? [flow.join(' ')] : [];
    if (s.tokens.cacheRead) tokenParts.push('cache read ' + formatTokens(s.tokens.cacheRead));
    if (s.tokens.cacheWrite) tokenParts.push('cache write ' + formatTokens(s.tokens.cacheWrite));

    const msgParts = [];
    if (s.user) msgParts.push(s.user + ' user');
    if (s.assistant) msgParts.push(s.assistant + ' assistant');
    if (s.compactions) msgParts.push(s.compactions + ' compactions');

    return '<div class="header-info">' +
      infoItem('Models', Array.from(s.models).join(', ') || 'unknown') +
      infoItem('Messages', msgParts.join(', ') || '0') +
      infoItem('Tool calls', String(s.toolCalls)) +
      infoItem('Tokens', tokenParts.join(', ') || '0') +
      infoItem('Cost', formatCost(s.cost)) +
      '</div>';
  }

  function renderHeader() {
    const firstTs = entries[0]?.timestamp;
    let html = '<div class="header"><h1>' + escapeHtml(label(currentThread)) + '</h1>' +
      '<div class="session-title">' + escapeHtml(document.title || 'aj session') + '</div>' +
      '<div class="help-actions">' +
      '<button type="button" class="header-toggle-btn" data-action="toggle-focus" aria-pressed="' + focused +
      '" title="Fold tool activity between messages">Focus</button>' +
      '<button type="button" class="header-toggle-btn" data-action="toggle-thinking" aria-pressed="' + thinkingExpanded +
      '" title="Show thinking">Thinking (T)</button>' +
      '<button type="button" class="header-toggle-btn" data-action="toggle-tools" aria-pressed="' + toolsExpanded +
      '" title="Expand tool activity and output">Tools (Alt+O)</button>' +
      '<button type="button" class="download-json-btn" data-action="download-json" title="Download transcript as JSONL (without replay signatures)">\u2193 JSONL</button>' +
      '</div>' +
      '<details class="stats"><summary>Usage &amp; session details</summary><div class="header-info">' +
      infoItem('Session', data.session_id || 'unknown') +
      infoItem('Date', formatDate(firstTs)) +
      '</div><h3>This conversation</h3>' + stats(computeStats(conversation)) +
      '<h3>Whole session</h3>' + stats(totals) + '</details>' +
      '</div>';

    const sysEntry = entries.find((e) => e.type === 'system_prompt');
    if (sysEntry) {
      html += '<details class="system-prompt" id="entry-' + escapeHtml(sysEntry.id) + '"><summary class="system-prompt-header">System prompt</summary>' +
        '<pre>' + escapeHtml(sysEntry.text) + '</pre></details>';
    }
    return html;
  }

  function infoItem(label, value) {
    return '<span class="info-label">' + escapeHtml(label) + ':</span><span class="info-value">' + escapeHtml(value) + '</span>';
  }

  // Like the live focused transcript, prose ends an activity group, even
  // inside a mixed thinking/text message. Results belong to their call and
  // never count as another invocation.
  function renderTranscript(transcript) {
    if (!focused) return transcript.map(renderEntrySafe).join('');
    let html = '';
    let group = null;
    function activity(entry, render, names = [], failures = 0, outcomes = []) {
      if (!group) group = { id: 'group-' + nextGroup++, parts: [], counts: new Map(), failures: 0, outcomes: [] };
      groupForEntry.set(entry.id, group.id);
      group.parts.push(render);
      for (const name of names) group.counts.set(name, (group.counts.get(name) || 0) + 1);
      group.failures += failures;
      group.outcomes.push(...outcomes);
    }
    function finish() {
      if (!group) return;
      const fields = [...group.counts].map(([name, count]) => name + ' ×' + count);
      if (!fields.length) fields.push('Activity');
      if (group.failures) fields.push(group.failures + ' failed');
      for (const outcome of ['failed', 'stopped']) {
        const count = group.outcomes.filter((o) => o === outcome).length;
        if (count) fields.push(count + ' task' + (count === 1 ? '' : 's') + ' ' + outcome);
      }
      const cls = 'activity-group' + (group.failures || group.outcomes.length ? ' err' : '');
      const parts = group.parts;
      html += disclosure(group.id, cls, escapeHtml(fields.join(' · ')),
        () => parts.map((render) => render()).join(''));
      group = null;
    }
    for (const entry of transcript) {
      try {
        const m = entry.type === 'message' && entry.message;
        if (m && m.role === 'assistant') {
          // A leading thinking block can be folded away. Anchor links
          // and outline tracking on the visible reply when there is one.
          const hasProse = textOf(m.content).trim().length > 0;
          let anchor = true;
          for (const block of m.content || []) {
            if (block.type !== 'thinking' && block.type !== 'text') continue;
            if (block.type === 'text' && !block.text?.trim()) continue;
            const attach = anchor && (block.type === 'text' || !hasProse);
            const render = () => renderAssistant({ ...entry, message: { ...m, content: [block], error: null } }, true, attach);
            if (attach) anchor = false;
            if (block.type === 'thinking') activity(entry, render, ['thinking']);
            else if (block.text) { finish(); html += render(); }
          }
          if (m.error) {
            finish();
            html += renderAssistant({ ...entry, message: { ...m, content: [] } }, true, anchor);
            anchor = false;
          }
          const calls = (m.content || []).filter((b) => b.type === 'tool_call');
          if (calls.length || spawnsByParent.has(entry.id)) {
            activity(entry, () => (anchor ? '<span id="entry-' + escapeHtml(entry.id) + '"></span>' : '') +
              calls.map((c) => renderToolCall(entry, c)).join('') + renderSpawnedRuns(entry), calls.map((c) => c.name),
              calls.filter((c) => resultByCall.get(toolCallById.get(callKey(entry, c.id)))?.is_error).length);
          }
        } else if (m && m.role === 'tool_activity') {
          const inner = m.message;
          if (!inner || (inner.role === 'tool_result' && activityCalls.has(activityKey(entry, inner.tool_call_id)))) continue;
          const calls = (inner.content || []).filter((b) => b.type === 'tool_call');
          activity(entry, () => renderEntrySafe(entry), calls.map((c) => c.name),
            calls.filter((c) => activityResults.get(activityKey(entry, c.id))?.is_error).length);
        } else if (m && m.role === 'task_notification') {
          const o = m.outcome || {};
          activity(entry, () => renderEntrySafe(entry), ['task results'], 0,
            o.status === 'killed' ? ['stopped'] : o.status === 'failed' && o.code == null ? ['failed'] : []);
        } else {
          const body = renderEntrySafe(entry);
          if (body) { finish(); html += body; }
        }
      } catch (e) {
        finish();
        html += '<div class="error-text">[failed to render entry ' + escapeHtml(entry.id) + ']</div>';
      }
    }
    finish();
    return html;
  }

  // ============================================================
  // THREAD NAVIGATION
  function pathTo(targetId) {
    const path = [];
    const seen = new Set();
    let cur = byId.get(targetId);
    // `seen` guards against a malformed log whose parent_id forms a
    // cycle, which would otherwise hang the viewer.
    while (cur && !seen.has(cur.id)) {
      seen.add(cur.id);
      path.push(cur);
      if (!cur.parent_id || cur.parent_id === cur.id) break;
      cur = byId.get(cur.parent_id);
    }
    return path.reverse();
  }

  // The main thread entry a sub-agent run belongs to: walk up out of the
  // sub-agent thread to the assistant that spawned it. For a main thread
  // entry this returns the entry itself. `seen` guards a malformed cycle.
  function mainThreadHost(entryId) {
    let cur = byId.get(entryId);
    const seen = new Set();
    while (cur && cur.thread === 'subagent' && !seen.has(cur.id)) {
      seen.add(cur.id);
      cur = cur.parent_id != null ? byId.get(cur.parent_id) : null;
    }
    return cur ? cur.id : entryId;
  }

  // Build a short outline label for a tool call. The result is plain text
  // and MUST be escaped before it reaches innerHTML (the sole caller in
  // `outlineNodeHtml` does this).
  function formatToolCall(name, args) {
    args = args || {};
    const path = (p) => shortenPath(String(p || ''));
    switch (name) {
      case 'read_file': case 'read': return '[read: ' + path(args.path || args.file_path) + ']';
      case 'write_file': case 'write': return '[write: ' + path(args.path || args.file_path) + ']';
      case 'edit_file': case 'edit': return '[edit: ' + path(args.path || args.file_path) + ']';
      case 'bash': return '[bash: ' + truncate(normalize(String(args.command || '')), 50) + ']';
      case 'agent': return '[agent: ' + truncate(normalize(String(args.task || '')), 50) + ']';
      default: return '[' + name + ': ' + truncate(JSON.stringify(args), 40) + ']';
    }
  }

  function role(cls, label) { return '<span class="' + cls + '">' + label + '</span>'; }
  function outlineMuted(s) { return '<span class="outline-muted">' + s + '</span>'; }

  function outlineNodeHtml(entry) {
    switch (entry.type) {
      case 'message': {
        const m = entry.message;
        if (!m) return outlineMuted('[message]');
        if (m.role === 'tool_activity') {
          const inner = m.message || {};
          const found = inner.role === 'tool_result' ? activityCalls.get(activityKey(entry, inner.tool_call_id)) : null;
          const call = found ? found.call : (inner.content || []).find((b) => b.type === 'tool_call');
          const label = call ? formatToolCall(call.name, call.arguments) : '[' + (inner.tool_name || 'tool') + ']';
          return '<span class="outline-role-tool">' + escapeHtml('activity: ' + label) + '</span>';
        }
        if (m.role === 'user') {
          return role('outline-role-user', 'user:') + ' ' + escapeHtml(truncate(normalize(textOf(m.content))));
        }
        if (m.role === 'assistant') {
          const t = normalize(textOf(m.content));
          if (t) return role('outline-role-assistant', 'assistant:') + ' ' + escapeHtml(truncate(t));
          if (m.stop_reason === 'Aborted') return role('outline-role-assistant', 'assistant:') + ' ' + outlineMuted('(aborted)');
          if (m.error) return role('outline-role-assistant', 'assistant:') + ' <span class="outline-error">' + escapeHtml(truncate(m.error.message || '')) + '</span>';
          return role('outline-role-assistant', 'assistant:') + ' ' + outlineMuted('(tool calls)');
        }
        if (m.role === 'tool_result') {
          const call = m.tool_call_id ? callForResult(entry) : null;
          const label = call ? formatToolCall(call.name, call.arguments) : '[' + (m.tool_name || 'tool') + ']';
          return '<span class="outline-role-tool">' + escapeHtml(label) + '</span>';
        }
        if (m.role === 'task_notification') {
          return '<span class="outline-role-tool">' + escapeHtml(truncate(taskNotificationLine(m))) + '</span>';
        }
        return outlineMuted('[' + escapeHtml(m.role) + ']');
      }
      case 'sub_agent_spawn':
        return '<span class="outline-sub-label">\u21b3 sub-agent #' + escapeHtml(String(entry.agent_id)) + '</span> ' +
          escapeHtml(truncate(normalize(entry.task || '')));
      case 'compaction': return '<span class="outline-compaction">[compaction]</span>';
      case 'system_prompt': return outlineMuted('[system prompt]');
      case 'model_change': return outlineMuted('[model: ' + escapeHtml(entry.model_id) + ']');
      case 'thinking_change': return outlineMuted('[thinking: ' + escapeHtml(entry.level) + ']');
      case 'speed_change': return outlineMuted('[speed: ' + escapeHtml(entry.speed) + ']');
      case 'verbosity_change': return outlineMuted('[verbosity: ' + escapeHtml(entry.verbosity) + ']');
      case 'account_change': return outlineMuted('[' + escapeHtml(formatAccountChange(entry)) + ']');
      case 'env_change': return outlineMuted('[environment: ' + escapeHtml(formatEnvKeys(entry)) + ']');
      default: return outlineMuted('[' + escapeHtml(entry.type) + ']');
    }
  }

  function searchableText(entry) {
    const parts = [entry.type];
    if (entry.type === 'message' && entry.message) {
      const m = entry.message;
      parts.push(m.role, textOf(m.content));
      if (m.role === 'tool_activity') {
        const inner = m.message || {};
        parts.push(m.cell_id, inner.tool_name || '', textOf(inner.content));
        const found = activityCalls.get(activityKey(entry, inner.tool_call_id));
        const calls = found ? [found.call] : (inner.content || []).filter((b) => b.type === 'tool_call');
        for (const call of calls) parts.push(call.name, JSON.stringify(call.arguments || {}));
      }
      if (m.role === 'tool_result') {
        parts.push(m.tool_name || '');
        const call = m.tool_call_id ? callForResult(entry) : null;
        if (call) parts.push(call.name, JSON.stringify(call.arguments || {}));
      }
    } else if (entry.type === 'sub_agent_spawn') {
      parts.push('sub-agent', entry.task || '');
    } else if (entry.type === 'compaction') {
      parts.push(entry.summary || '');
    } else if (entry.type === 'model_change') {
      parts.push(entry.model_id || '');
    } else if (entry.type === 'account_change') {
      parts.push(formatAccountChange(entry));
    } else if (entry.type === 'env_change') {
      parts.push(...Object.keys(entry.env || {}));
    }
    return parts.join(' ').toLowerCase();
  }

  // ============================================================
  // FILTERING
  // ============================================================

  let searchQuery = '';
  const DEFAULT_FILTERS = { user: true, assistant: true, tools: false, subagents: false, state: false };
  const entryFilters = Object.assign({}, DEFAULT_FILTERS);
  const STATE_TYPES = new Set([
    'system_prompt', 'model_change', 'thinking_change', 'speed_change',
    'verbosity_change', 'account_change', 'env_change', 'compaction',
  ]);

  function entryCategory(entry) {
    if (entry.thread === 'subagent') return 'subagents';
    if (STATE_TYPES.has(entry.type)) return 'state';
    if (entry.type !== 'message') return null;
    if (!entry.message) return null;
    if (entry.message.role === 'user') return 'user';
    if (entry.message.role === 'assistant') return 'assistant';
    if (entry.message.role === 'tool_activity' || entry.message.role === 'tool_result' || entry.message.role === 'task_notification') return 'tools';
    return null;
  }

  function structurallyVisible(entry) {
    if (!entryCategory(entry)) return false;
    if (entry.type === 'message' && entry.message && entry.message.role === 'assistant') {
      const content = entry.message.content || [];
      const hasText = textOf(content).trim().length > 0;
      const hasToolCalls = content.some((block) => block.type === 'tool_call');
      const stopReason = entry.message.stop_reason;
      const errored = stopReason === 'Error' || stopReason === 'Aborted';
      if (hasToolCalls && !hasText && !errored) return false;
    }
    return true;
  }

  const sessionLabel = (data.session_id || 'Session').replace(/^\d{4}-\d\d-\d\d-(\d\d-\d\d-\d\d)-\d{3}$/, '$1');
  function label(t) {
    return (t === threads[0] ? sessionLabel : '#' + t.id) + (t.tag ? ' ' + t.tag : '');
  }

  const threadButtons = new Map();
  const archive = document.getElementById('archive');
  function setupThreads() {
    let archived = 0;
    for (const t of threads) {
      const row = document.createElement('button');
      row.dataset.thread = t.id;
      row.className = 'thread-row';
      row.title = label(t);
      row.textContent = (t === threads[0] ? '' : '  ↳ ') + label(t);
      row.addEventListener('click', () => {
        searchInput.value = searchQuery = '';
        navigateTo(t);
      });
      threadButtons.set(t, row);
      const hidden = t.archived && t !== threads[0];
      if (hidden) archived++;
      if (t.archived) row.classList.add('archived');
      document.getElementById(hidden ? 'archived-list' : 'thread-list').appendChild(row);
    }
    archive.hidden = !archived;
    if (archived) archive.querySelector('summary').textContent = 'Archived (' + archived + ')';
  }

  let currentThread;
  let conversation;
  let activeRow;
  const outline = document.getElementById('outline-container');
  function renderOutline() {
    const tokens = searchQuery.toLowerCase().split(/\s+/).filter(Boolean);
    const searching = tokens.length > 0;
    document.getElementById('outline-heading').textContent = searching ? 'Session results' : 'In this thread';
    const groups = new Map();
    let total = 0;
    let shown = 0;
    for (const entry of searching ? entries : conversation) {
      if (!structurallyVisible(entry)) continue;
      total++;
      if (!entryFilters[entryCategory(entry)]) continue;
      if (searching) {
        const text = searchableText(entry);
        if (!tokens.every((token) => text.includes(token))) continue;
      }
      const t = searching ? owner.get(entry.id) || threads[0] : currentThread;
      if (!groups.has(t)) groups.set(t, []);
      groups.get(t).push(entry);
      shown++;
    }

    outline.innerHTML = '';
    activeRow = null;
    for (const t of threads) {
      const matches = groups.get(t);
      if (!matches) continue;
      if (searching) {
        const heading = document.createElement('div');
        heading.className = 'result-heading';
        heading.textContent = label(t) + ' (' + matches.length + ')';
        outline.appendChild(heading);
      }
      for (const entry of matches) {
        const row = document.createElement('button');
        row.className = 'outline-node';
        row.dataset.id = entry.id;
        row.innerHTML = outlineNodeHtml(entry);
        row.addEventListener('click', () => navigateTo(t, entry.id));
        outline.appendChild(row);
      }
    }
    document.getElementById('outline-status').textContent = shown + ' / ' + total + ' entries';
    measureOutline();
  }

  // The outline is in log order, but inline tools and sub-agents need
  // not be. Measure visible anchors when layout changes, not per scroll.
  let anchors = [];
  function measureOutline() {
    anchors = [];
    if (searchQuery.trim()) return;
    for (const row of outline.children) {
      const el = document.getElementById(scrollTargetId(row.dataset.id));
      if (el?.getClientRects().length) {
        anchors.push({ row, y: el.getBoundingClientRect().top + window.scrollY });
      }
    }
    anchors.sort((a, b) => a.y - b.y);
    trackPosition();
  }

  function trackPosition() {
    const y = window.scrollY + window.innerHeight * 0.3;
    let lo = 0, hi = anchors.length;
    while (lo < hi) {
      const mid = Math.floor((lo + hi) / 2);
      if (anchors[mid].y <= y) lo = mid + 1;
      else hi = mid;
    }
    const next = anchors[Math.max(0, lo - 1)]?.row;
    if (next === activeRow) return;
    if (activeRow) activeRow.classList.remove('active');
    activeRow = next;
    if (next) {
      next.classList.add('active');
      const y = next.offsetTop - outline.scrollTop;
      if (y < 0 || y + next.offsetHeight > outline.clientHeight) {
        outline.scrollTop = next.offsetTop - outline.clientHeight / 2;
      }
    }
  }

  // Tool results render inside their assistant tool-call block, so route
  // a scroll there. A successful `agent` result has no tool block (the
  // sub-agent box shows it instead), so route those to the box. Anything
  // else scrolls to its own element.
  function scrollTargetId(entryId) {
    const entry = byId.get(entryId);
    if (entry && entry.type === 'message' && entry.message && entry.message.role === 'tool_result') {
      const det = entry.message.details;
      if (det && det.kind === 'sub_agent_report' && hasInlineRun(callForResult(entry), entry.message)) {
        return 'subagent-' + det.agent_id;
      }
      if (entry.message.tool_call_id) return 'tool-call-' + entry.message.tool_call_id;
    }
    if (entry && entry.type === 'message' && entry.message && entry.message.role === 'tool_activity') {
      const inner = entry.message.message || {};
      const found = inner.role === 'tool_result' && activityCalls.get(activityKey(entry, inner.tool_call_id));
      if (found) return 'entry-' + found.entry.id;
    }
    // The spawn node has no element of its own; scroll to its run's box.
    if (entry && entry.type === 'sub_agent_spawn' && entry.agent_id != null) {
      return 'subagent-' + entry.agent_id;
    }
    return 'entry-' + entryId;
  }

  // A deep link may point inside two unopened disclosures. Materialize
  // the delegation first, then the group that contains the actual call.
  function revealTarget(entry) {
    if (!entry) return;
    if (entry.thread === 'subagent') {
      const spawn = spawnByAgentId.get(entry.agent_id);
      if (spawn) openBox(groupForEntry.get(spawnHostId(spawn)));
      openBox('subagent-' + entry.agent_id);
    }
    const m = entry.message;
    let host = entry.id;
    if (m?.role === 'tool_result') host = callForResult(entry)?.entry_id;
    if (m?.role === 'tool_activity' && m.message?.role === 'tool_result') {
      host = activityCalls.get(activityKey(entry, m.message.tool_call_id))?.entry.id || host;
    }
    openBox(groupForEntry.get(host));
  }

  function openBox(id) {
    const box = id && document.getElementById(id);
    if (box) {
      box.open = true;
      populate(box);
    }
  }

  function renderConversation(thread) {
    deferred.clear();
    groupForEntry.clear();
    const path = pathTo(thread.head_id);
    conversation = entries.filter(visibleIn(thread, path));
    indexConversation();
    document.getElementById('header-container').innerHTML = renderHeader();
    attachHeaderHandlers();

    const messages = document.getElementById('messages');
    const parent = byThread.get(thread.parent_id);
    const boundary = path.findIndex((e) => e.id === thread.fork_entry_id) + 1;
    if (parent) {
      messages.innerHTML = renderTranscript(path.slice(0, boundary)) +
        '<button class="fork-point">Forked here from ' + escapeHtml(label(parent)) + '</button>' +
        renderTranscript(path.slice(boundary));
      messages.querySelector('.fork-point').addEventListener('click', () => navigateTo(parent, thread.fork_entry_id));
    } else {
      messages.innerHTML = renderTranscript(path);
    }
    applyDisplayState();
  }

  const positions = new Map();
  function navigateTo(thread, target, push = true) {
    const changed = thread !== currentThread;
    if (currentThread) positions.set(currentThread, window.scrollY);
    currentThread = thread;
    if (push) {
      // A file: document can change its fragment without reloading.
      window.history.pushState(null, '', linkFragment(target));
    }
    for (const [t, row] of threadButtons) row.setAttribute('aria-current', String(t === thread));
    if (thread.archived) archive.open = true;
    threadButtons.get(thread).scrollIntoView({ block: 'nearest' });

    if (changed) renderConversation(thread);
    closeSidebar();
    if (target) {
      if (!document.getElementById(scrollTargetId(target))) revealTarget(byId.get(target));
      const el = document.getElementById(scrollTargetId(target)) || document.getElementById('entry-' + target);
      if (el) {
        for (let parent = el; parent; parent = parent.parentElement) {
          if (parent.tagName === 'DETAILS') parent.open = true;
        }
        el.scrollIntoView({ block: 'start' });
        el.classList.add('highlight');
        setTimeout(() => el.classList.remove('highlight'), 2000);
      }
    } else {
      window.scrollTo(0, positions.get(thread) || 0);
    }
    renderOutline();
  }

  function linkFragment(target) {
    return '#thread=' + encodeURIComponent(currentThread.id) +
      (target ? '&targetId=' + encodeURIComponent(target) : '');
  }

  function openLocation() {
    const params = new URLSearchParams(window.location.hash.slice(1) || window.location.search);
    const target = params.get('targetId');
    const leaf = params.get('leafId');
    let t = byThread.get(params.get('thread')) || owner.get(leaf) ||
      byThread.get(data.selected_thread) || threads[0];
    if (target && owner.has(target) && !visibleIn(t, pathTo(t.head_id))(byId.get(target))) {
      t = owner.get(target);
    }
    navigateTo(t, byId.has(target) ? target : null, false);
  }

  // ============================================================
  // INITIALIZATION
  // ============================================================

  let focused = true;
  let thinkingExpanded = true;
  let toolsExpanded = false;

  // The header is rebuilt on every navigation, so these are the current
  // buttons, set by attachHeaderHandlers.
  let thinkingButton = null;
  let toolsButton = null;

  function toggleThinking() {
    thinkingExpanded = !thinkingExpanded;
    if (thinkingButton) thinkingButton.setAttribute('aria-pressed', String(thinkingExpanded));
    applyDisplayState();
  }

  function applyDisplayState(root = document) {
    root.querySelectorAll('.thinking-text').forEach((el) => { el.style.display = thinkingExpanded ? '' : 'none'; });
    root.querySelectorAll('.thinking-collapsed').forEach((el) => { el.style.display = thinkingExpanded ? 'none' : 'block'; });
    root.querySelectorAll('.tool-output.expandable').forEach((el) => { el.classList.toggle('expanded', toolsExpanded); });
  }

  function toggleTools() {
    toolsExpanded = !toolsExpanded;
    if (toolsButton) toolsButton.setAttribute('aria-pressed', String(toolsExpanded));
    document.querySelectorAll('.activity-group, .subagent').forEach((el) => {
      el.open = toolsExpanded;
      if (toolsExpanded) populate(el);
    });
    applyDisplayState();
  }

  function attachHeaderHandlers() {
    const f = document.querySelector('[data-action="toggle-focus"]');
    if (f) f.addEventListener('click', () => {
      focused = !focused;
      renderConversation(currentThread);
      measureOutline();
    });
    thinkingButton = document.querySelector('[data-action="toggle-thinking"]');
    toolsButton = document.querySelector('[data-action="toggle-tools"]');
    const d = document.querySelector('[data-action="download-json"]');
    if (thinkingButton) thinkingButton.addEventListener('click', toggleThinking);
    if (toolsButton) toolsButton.addEventListener('click', toggleTools);
    if (d) d.addEventListener('click', downloadSessionJson);
  }

  // ----- share / download -----

  // A deep link to one message: the current thread plus the target
  // entry, as fragment params this page reads on load.
  //
  // NOTE: for a `file://` export the base is the absolute local path, so
  // the link only resolves on the same machine. It comes into its own
  // for a hosted copy, where the same params address the same message.
  function buildShareUrl(entryId) {
    try {
      const base = ((window.location && window.location.href) || '').split(/[?#]/)[0];
      return base + linkFragment(entryId);
    } catch (e) {
      return '';
    }
  }

  async function copyToClipboard(text, button) {
    let ok = false;
    try {
      if (navigator.clipboard && navigator.clipboard.writeText) {
        await navigator.clipboard.writeText(text);
        ok = true;
      }
    } catch (e) { /* fall through to the execCommand path */ }
    if (!ok) {
      try {
        const ta = document.createElement('textarea');
        ta.value = text;
        ta.style.position = 'fixed';
        ta.style.opacity = '0';
        document.body.appendChild(ta);
        ta.select();
        ok = document.execCommand('copy');
        document.body.removeChild(ta);
      } catch (e) { /* clipboard unavailable */ }
    }
    if (ok && button) {
      const original = button.innerHTML;
      button.innerHTML = '\u2713';
      button.classList.add('copied');
      setTimeout(() => { button.innerHTML = original; button.classList.remove('copied'); }, 1500);
    }
  }

  // Download the redacted entries, not the thread directory.
  function downloadSessionJson() {
    const jsonl = entries.map((e) => {
      const m = e.message?.role === 'tool_activity' ? e.message.message : e.message;
      if (m?.role !== 'tool_result') return JSON.stringify(e);
      const details = toolDetails(m);
      if (details === m.details) return JSON.stringify(e);
      const result = { ...m, details };
      return JSON.stringify({ ...e, message: m === e.message ? result : { ...e.message, message: result } });
    }).join('\n');
    const blob = new Blob([jsonl], { type: 'application/x-ndjson' });
    const url = URL.createObjectURL(blob);
    const a = document.createElement('a');
    a.href = url;
    a.download = (data.session_id || 'session') + '.jsonl';
    document.body.appendChild(a);
    a.click();
    document.body.removeChild(a);
    URL.revokeObjectURL(url);
  }

  const sidebar = document.getElementById('sidebar');
  const overlay = document.getElementById('sidebar-overlay');
  const hamburger = document.getElementById('hamburger');
  function openSidebar() { sidebar.classList.add('open'); overlay.classList.add('open'); }
  function closeSidebar() { sidebar.classList.remove('open'); overlay.classList.remove('open'); }
  hamburger.addEventListener('click', openSidebar);
  overlay.addEventListener('click', closeSidebar);
  document.getElementById('sidebar-close').addEventListener('click', closeSidebar);

  const searchInput = document.getElementById('outline-search');
  searchInput.addEventListener('input', (e) => { searchQuery = e.target.value; renderOutline(); });

  // Copy-link buttons are delegated from #messages, which survives the
  // innerHTML rewrites that each navigation does.
  document.getElementById('messages').addEventListener('click', (e) => {
    const btn = e.target.closest && e.target.closest('.copy-link-btn');
    if (!btn) return;
    e.stopPropagation();
    copyToClipboard(buildShareUrl(btn.dataset.entryId), btn);
  });

  // Drag the divider to resize the sidebar, with the width persisted per
  // browser. No-ops where the resizer is absent (e.g. a non-DOM test
  // harness).
  function setupSidebarResize() {
    const resizer = document.getElementById('sidebar-resizer');
    if (!resizer) return;
    const KEY = 'aj-export:sidebar-width';
    const root = document.documentElement;
    const isMobile = () => window.matchMedia && window.matchMedia('(max-width: 900px)').matches;
    const clamp = (w) => Math.max(220, Math.min(640, w));
    const apply = (w) => root.style.setProperty('--sidebar-width', Math.round(clamp(w)) + 'px');
    const save = (w) => { try { localStorage.setItem(KEY, String(Math.round(clamp(w)))); } catch (e) {} };
    try { const saved = Number(localStorage.getItem(KEY)); if (saved) apply(saved); } catch (e) {}

    resizer.addEventListener('pointerdown', (e) => {
      if (isMobile()) return;
      e.preventDefault();
      const startX = e.clientX;
      const startW = sidebar.getBoundingClientRect().width;
      document.body.classList.add('sidebar-resizing');
      const onMove = (ev) => apply(startW + (ev.clientX - startX));
      const onUp = () => {
        document.body.classList.remove('sidebar-resizing');
        window.removeEventListener('pointermove', onMove);
        window.removeEventListener('pointerup', onUp);
        window.removeEventListener('pointercancel', onUp);
        save(sidebar.getBoundingClientRect().width);
      };
      window.addEventListener('pointermove', onMove);
      window.addEventListener('pointerup', onUp);
      window.addEventListener('pointercancel', onUp);
    });
    resizer.addEventListener('dblclick', () => { if (!isMobile()) { apply(340); save(340); } });
  }

  // Click any image to view it full-size. Click the backdrop or press
  // Escape to close.
  function setupImageModal() {
    const modal = document.getElementById('image-modal');
    const modalImg = document.getElementById('modal-image');
    if (!modal || !modalImg) return;
    const close = () => modal.classList.remove('open');
    document.getElementById('content').addEventListener('click', (e) => {
      const img = e.target.closest && e.target.closest('.message-image, .tool-image');
      if (!img) return;
      modalImg.src = img.src;
      modal.classList.add('open');
    });
    modal.addEventListener('click', close);
    document.addEventListener('keydown', (e) => { if (e.key === 'Escape') close(); });
  }

  const defaultFilterButton = document.getElementById('filter-default');
  const entryFilterButtons = Array.from(document.querySelectorAll('[data-entry-filter]'));

  function filtersAreDefault() {
    return Object.keys(DEFAULT_FILTERS).every((key) => entryFilters[key] === DEFAULT_FILTERS[key]);
  }

  function updateFilterButtons() {
    defaultFilterButton.disabled = filtersAreDefault();
    for (const button of entryFilterButtons) {
      const active = entryFilters[button.dataset.entryFilter];
      button.classList.toggle('active', active);
      button.setAttribute('aria-pressed', String(active));
    }
  }

  function applyFilterChange() {
    updateFilterButtons();
    renderOutline();
  }

  defaultFilterButton.addEventListener('click', () => {
    Object.assign(entryFilters, DEFAULT_FILTERS);
    applyFilterChange();
  });
  for (const button of entryFilterButtons) {
    button.addEventListener('click', () => {
      const category = button.dataset.entryFilter;
      entryFilters[category] = !entryFilters[category];
      applyFilterChange();
    });
  }
  updateFilterButtons();

  function isEditable(el) {
    if (!el) return false;
    const tag = el.tagName;
    return el.isContentEditable || tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
  }

  document.addEventListener('keydown', (e) => {
    if (e.key === 'Escape') { closeSidebar(); searchInput.value = ''; searchQuery = ''; renderOutline(); }
    if (e.ctrlKey || e.metaKey || e.repeat) return;
    if (isEditable(document.activeElement)) return;
    const key = e.altKey && e.code === 'KeyO' ? 'o' : e.key.toLowerCase();
    if (key === 't' && !e.altKey) { e.preventDefault(); toggleThinking(); }
    else if (key === 'o') { e.preventDefault(); toggleTools(); }
  });

  setupSidebarResize();
  setupImageModal();

  setupThreads();
  window.history.scrollRestoration = 'manual';
  window.addEventListener('popstate', openLocation);
  window.addEventListener('scroll', trackPosition, { passive: true });
  new ResizeObserver(measureOutline).observe(document.getElementById('content'));
  if (threads.length) openLocation();
})().catch((e) => console.error('aj export: renderer error', e));
