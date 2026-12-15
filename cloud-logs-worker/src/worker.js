const MAX_BODY_BYTES = 256 * 1024;
const MAX_EVENTS_PER_INGEST = 100;
const MAX_RETAINED_ROWS = 5000;
const RETAIN_MS = 7 * 24 * 60 * 60 * 1000;
const VALID_LEVELS = new Set(["INFO", "WARN", "ERROR", "CRITICAL"]);

const CORS_HEADERS = {
  "Access-Control-Allow-Origin": "*",
  "Access-Control-Allow-Methods": "GET, POST, OPTIONS",
  "Access-Control-Allow-Headers": "Content-Type"
};

function jsonResponse(payload, status = 200) {
  return new Response(JSON.stringify(payload), {
    status,
    headers: {
      "Content-Type": "application/json; charset=utf-8",
      "Cache-Control": "no-store",
      ...CORS_HEADERS
    }
  });
}

function clipText(val, maxLen, fallback = "") {
  if (typeof val !== "string") {
    return fallback;
  }
  const trimmed = val.trim();
  if (!trimmed) {
    return fallback;
  }
  return trimmed.length > maxLen ? trimmed.slice(0, maxLen) : trimmed;
}

function normalizeLevel(val) {
  const upper = clipText(val, 16, "INFO").toUpperCase();
  return VALID_LEVELS.has(upper) ? upper : "INFO";
}

function safeDetailsJson(val) {
  if (val === undefined || val === null) {
    return "{}";
  }
  if (typeof val === "string") {
    const trimmed = val.trim();
    if (!trimmed) return "{}";
    return trimmed.length > 8192 ? JSON.stringify({ raw: trimmed.slice(0, 8192) }) : trimmed;
  }
  try {
    const s = JSON.stringify(val);
    if (!s) return "{}";
    return s.length > 8192 ? JSON.stringify({ truncated: true, preview: s.slice(0, 8000) }) : s;
  } catch {
    return "{}";
  }
}

async function readBoundedJson(request, maxBytes) {
  const clHeader = request.headers.get("content-length");
  if (clHeader !== null) {
    const cl = Number(clHeader);
    if (!Number.isFinite(cl) || cl > maxBytes) {
      throw Object.assign(new Error("Payload exceeds 256 KiB limit"), { status: 413 });
    }
  }
  if (!request.body) {
    throw Object.assign(new Error("Empty request body"), { status: 400 });
  }
  const reader = request.body.getReader();
  const chunks = [];
  let total = 0;
  while (true) {
    const { done, value } = await reader.read();
    if (done) break;
    if (value) {
      total += value.byteLength;
      if (total > maxBytes) {
        await reader.cancel();
        throw Object.assign(new Error("Payload exceeds 256 KiB limit"), { status: 413 });
      }
      chunks.push(value);
    }
  }
  const combined = new Uint8Array(total);
  let offset = 0;
  for (const chunk of chunks) {
    combined.set(chunk, offset);
    offset += chunk.byteLength;
  }
  const text = new TextDecoder().decode(combined);
  try {
    return JSON.parse(text);
  } catch {
    throw Object.assign(new Error("Invalid JSON payload"), { status: 400 });
  }
}

async function handleHealth(env) {
  const countsRow = await env.DB.prepare(
    `SELECT
       COUNT(*) AS total,
       SUM(CASE WHEN level IN ('ERROR', 'CRITICAL') THEN 1 ELSE 0 END) AS errors,
       SUM(CASE WHEN level = 'WARN' THEN 1 ELSE 0 END) AS warnings
     FROM diag_logs`
  ).first();
  const hostsRow = await env.DB.prepare(
    `SELECT COUNT(*) AS hosts FROM host_heartbeats`
  ).first();

  return jsonResponse({
    ok: true,
    service: "lanstream-logs",
    db_ok: true,
    counts: {
      total: Number(countsRow?.total ?? 0),
      errors: Number(countsRow?.errors ?? 0),
      warnings: Number(countsRow?.warnings ?? 0),
      hosts: Number(hostsRow?.hosts ?? 0)
    },
    now_ms: Date.now()
  });
}

async function handleIngest(request, env) {
  const body = await readBoundedJson(request, MAX_BODY_BYTES);
  const now = Date.now();
  const host = clipText(body?.host, 64, "unknown-host");
  const role = clipText(body?.role, 32, "unknown");
  const appVersion = clipText(body?.app_version, 32, "unknown");
  const statusJson = safeDetailsJson(body?.status ?? {});

  const stmts = [
    env.DB.prepare(
      `INSERT INTO host_heartbeats (host, role, app_version, last_seen_ms, status_json)
       VALUES (?, ?, ?, ?, ?)
       ON CONFLICT(host) DO UPDATE SET
         role = excluded.role,
         app_version = excluded.app_version,
         last_seen_ms = excluded.last_seen_ms,
         status_json = excluded.status_json`
    ).bind(host, role, appVersion, now, statusJson)
  ];

  const seenKeys = new Set();
  const rawEvents = Array.isArray(body?.events) ? body.events.slice(0, MAX_EVENTS_PER_INGEST) : [];
  for (const ev of rawEvents) {
    if (!ev || typeof ev !== "object") continue;
    const rawTs = Number(ev.ts_ms);
    const tsMs = Number.isFinite(rawTs) && rawTs > 1_600_000_000_000 ? Math.trunc(rawTs) : now;
    const evHost = clipText(ev.host, 64, host);
    const evRole = clipText(ev.role, 32, role);
    const evVer = clipText(ev.app_version, 32, appVersion);
    const level = normalizeLevel(ev.level);
    const source = clipText(ev.source, 48, "lanstream_app");
    const hostProcess = clipText(ev.host_process, 64, "LANStream.exe");
    const eventName = clipText(ev.event, 64, "Event");
    const message = clipText(ev.message, 512, "");
    const detailsJson = safeDetailsJson(ev.details ?? ev.details_json ?? {});

    const dedupeKey = `${evHost}\0${tsMs}\0${source}\0${hostProcess}\0${eventName}\0${message}`;
    if (seenKeys.has(dedupeKey)) continue;
    seenKeys.add(dedupeKey);

    stmts.push(
      env.DB.prepare(
        `INSERT OR IGNORE INTO diag_logs (
           ts_ms, received_at, host, role, app_version,
           level, source, host_process, event, message, details_json
         ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`
      ).bind(
        tsMs,
        now,
        evHost,
        evRole,
        evVer,
        level,
        source,
        hostProcess,
        eventName,
        message,
        detailsJson
      )
    );
  }

  const inserted = stmts.length - 1;
  const cutoffMs = now - RETAIN_MS;
  stmts.push(
    env.DB.prepare(`DELETE FROM diag_logs WHERE ts_ms < ? AND received_at < ?`).bind(cutoffMs, cutoffMs)
  );
  stmts.push(
    env.DB.prepare(
      `DELETE FROM diag_logs
       WHERE id NOT IN (SELECT id FROM diag_logs ORDER BY id DESC LIMIT ?)`
    ).bind(MAX_RETAINED_ROWS)
  );

  await env.DB.batch(stmts);
  console.log(
    JSON.stringify({
      op: "ingest",
      host,
      role,
      app_version: appVersion,
      inserted
    })
  );

  return jsonResponse({ ok: true, host, inserted, received_at: now });
}

async function handleGetLogs(url, env) {
  const host = clipText(url.searchParams.get("host"), 64, "");
  const version = clipText(url.searchParams.get("version"), 32, "");
  const level = clipText(url.searchParams.get("level"), 16, "").toUpperCase();
  const source = clipText(url.searchParams.get("source"), 48, "");
  const q = clipText(url.searchParams.get("q"), 128, "");
  const rawLimit = Number(url.searchParams.get("limit") ?? 150);
  const limit = Number.isFinite(rawLimit) ? Math.min(Math.max(Math.trunc(rawLimit), 1), 500) : 150;

  const whereParts = [];
  const binds = [];

  if (host && host !== "ALL") {
    whereParts.push("host = ?");
    binds.push(host);
  }
  if (version && version !== "ALL") {
    whereParts.push("app_version = ?");
    binds.push(version);
  }
  if (level && level !== "ALL") {
    if (level === "ERROR") {
      whereParts.push("level IN ('ERROR', 'CRITICAL')");
    } else {
      whereParts.push("level = ?");
      binds.push(level);
    }
  }
  if (source && source !== "ALL") {
    whereParts.push("source = ?");
    binds.push(source);
  }
  if (q) {
    whereParts.push("(event LIKE ? OR message LIKE ? OR host_process LIKE ? OR details_json LIKE ?)");
    const pattern = `%${q}%`;
    binds.push(pattern, pattern, pattern, pattern);
  }

  const whereSql = whereParts.length ? `WHERE ${whereParts.join(" AND ")}` : "";
  const logsSql = `
    SELECT id, ts_ms, received_at, host, role, app_version,
           level, source, host_process, event, message, details_json
    FROM diag_logs
    ${whereSql}
    ORDER BY ts_ms DESC, id DESC
    LIMIT ?
  `;
  const logsStmt = env.DB.prepare(logsSql).bind(...binds, limit);
  const filteredSummaryStmt = env.DB.prepare(
    `SELECT
       COUNT(*) AS total,
       SUM(CASE WHEN level IN ('ERROR', 'CRITICAL') THEN 1 ELSE 0 END) AS errors,
       SUM(CASE WHEN level = 'WARN' THEN 1 ELSE 0 END) AS warnings
     FROM diag_logs
     ${whereSql}`
  ).bind(...binds);

  const [logsRes, hostsRes, summaryRes, sourcesRes, versionsRes, activeRes] = await env.DB.batch([
    logsStmt,
    env.DB.prepare(
      `SELECT host, role, app_version, last_seen_ms, status_json
       FROM host_heartbeats
       ORDER BY last_seen_ms DESC`
    ),
    filteredSummaryStmt,
    env.DB.prepare(`SELECT DISTINCT source FROM diag_logs ORDER BY source ASC`),
    env.DB.prepare(`SELECT DISTINCT app_version FROM diag_logs ORDER BY app_version DESC`),
    env.DB.prepare(
      `SELECT
         COALESCE((SELECT MAX(app_version) FROM host_heartbeats), '') AS latest_version,
         SUM(CASE WHEN app_version = (SELECT MAX(app_version) FROM host_heartbeats) AND level IN ('ERROR', 'CRITICAL') THEN 1 ELSE 0 END) AS active_errors,
         SUM(CASE WHEN app_version = (SELECT MAX(app_version) FROM host_heartbeats) AND level = 'WARN' THEN 1 ELSE 0 END) AS active_warnings
       FROM diag_logs`
    )
  ]);

  const activeRow = activeRes?.results?.[0] ?? {};
  return jsonResponse({
    ok: true,
    now_ms: Date.now(),
    hosts: hostsRes?.results ?? [],
    logs: logsRes?.results ?? [],
    sources: (sourcesRes?.results ?? []).map((r) => r.source),
    versions: (versionsRes?.results ?? []).map((r) => r.app_version),
    summary: {
      total: Number(summaryRes?.results?.[0]?.total ?? 0),
      errors: Number(summaryRes?.results?.[0]?.errors ?? 0),
      warnings: Number(summaryRes?.results?.[0]?.warnings ?? 0),
      latest_version: String(activeRow.latest_version ?? ""),
      active_errors: Number(activeRow.active_errors ?? 0),
      active_warnings: Number(activeRow.active_warnings ?? 0)
    }
  });
}

async function handleClearLogs(url, env) {
  const host = clipText(url.searchParams.get("host"), 64, "");
  const keepVersion = clipText(url.searchParams.get("keep_version"), 32, "");
  if (keepVersion) {
    if (host && host !== "ALL") {
      await env.DB.prepare(`DELETE FROM diag_logs WHERE app_version != ? AND host = ?`)
        .bind(keepVersion, host)
        .run();
    } else {
      await env.DB.prepare(`DELETE FROM diag_logs WHERE app_version != ?`)
        .bind(keepVersion)
        .run();
    }
    console.log(JSON.stringify({ op: "clear_old_versions", host: host || "ALL", keepVersion }));
    return jsonResponse({ ok: true, cleared: host || "ALL", keep_version: keepVersion });
  }
  if (host && host !== "ALL") {
    await env.DB.prepare(`DELETE FROM diag_logs WHERE host = ?`).bind(host).run();
  } else {
    await env.DB.prepare(`DELETE FROM diag_logs`).run();
  }
  console.log(JSON.stringify({ op: "clear_logs", host: host || "ALL" }));
  return jsonResponse({ ok: true, cleared: host || "ALL" });
}

const CONSOLE_HTML = `<!doctype html>
<html lang="vi">
<head>
  <meta charset="utf-8">
  <meta name="viewport" content="width=device-width, initial-scale=1">
  <title>LANStream Diagnostics Console</title>
  <style>
    :root {
      --bg: #18191B;
      --surface: #1F2023;
      --surface-hover: #25272B;
      --well: #141517;
      --statusbar: #121315;
      --border: #2B2D31;
      --border-strong: #383B40;
      --text: #F2F4F8;
      --text-sec: #9DA3AE;
      --text-muted: #6E7480;
      --accent: #2B6CB0;
      --accent-hover: #357ABD;
      --accent-hi: #589DF6;
      --ok: #48BB78;
      --warn: #ECC94B;
      --err: #F56565;
    }
    * { box-sizing: border-box; }
    html, body {
      margin: 0;
      padding: 0;
      height: 100%;
      background: var(--bg);
      color: var(--text);
      font-family: 'Inter', 'Segoe UI', system-ui, -apple-system, sans-serif;
      font-size: 13px;
      line-height: 1.4;
    }
    .mono {
      font-family: 'JetBrains Mono', 'Cascadia Code', 'Consolas', monospace;
      font-variant-numeric: tabular-nums;
    }
    .app {
      display: flex;
      flex-direction: column;
      height: 100vh;
      overflow: hidden;
    }
    .topbar {
      height: 40px;
      min-height: 40px;
      background: var(--surface);
      border-bottom: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: space-between;
      padding: 0 12px;
      gap: 12px;
    }
    .topbar-left {
      display: flex;
      align-items: center;
      gap: 12px;
      min-width: 0;
    }
    .title {
      font-size: 13px;
      font-weight: 600;
      color: var(--text);
      letter-spacing: 0.01em;
      white-space: nowrap;
    }
    .counters {
      display: flex;
      align-items: center;
      gap: 8px;
      color: var(--text-sec);
      font-size: 12px;
    }
    .counter-chip {
      padding: 2px 6px;
      background: var(--well);
      border: 1px solid var(--border);
      border-radius: 2px;
    }
    .counter-chip.ok { color: var(--ok); border-color: #234932; }
    .counter-chip.err { color: var(--err); border-color: #4A2528; }
    .counter-chip.warn { color: var(--warn); border-color: #4A3E1D; }
    .topbar-actions {
      display: flex;
      align-items: center;
      gap: 6px;
    }
    button, select, input {
      font-family: inherit;
      font-size: 12px;
      color: var(--text);
      background: var(--well);
      border: 1px solid var(--border);
      border-radius: 2px;
      padding: 4px 8px;
      height: 26px;
      outline: none;
    }
    button {
      cursor: pointer;
      background: var(--surface);
      color: var(--text);
    }
    button:hover {
      background: var(--surface-hover);
      border-color: var(--border-strong);
    }
    button.primary {
      background: var(--accent);
      border-color: var(--accent);
      color: #FFFFFF;
    }
    button.primary:hover {
      background: var(--accent-hover);
    }
    button.active {
      border-color: var(--accent-hi);
      color: var(--accent-hi);
      background: #1B2635;
    }
    button.danger {
      color: var(--err);
      border-color: #4A2528;
    }
    button.danger:hover {
      background: #2C1B1D;
    }
    input:focus, select:focus {
      border-color: var(--accent-hi);
    }
    .hosts-bar {
      background: var(--bg);
      border-bottom: 1px solid var(--border);
      padding: 8px 12px;
      display: grid;
      grid-template-columns: repeat(auto-fill, minmax(280px, 1fr));
      gap: 8px;
      max-height: 150px;
      overflow-y: auto;
    }
    .host-card {
      background: var(--surface);
      border: 1px solid var(--border);
      border-radius: 3px;
      padding: 8px 10px;
      cursor: pointer;
      text-align: left;
      height: auto;
      display: flex;
      flex-direction: column;
      gap: 4px;
    }
    .host-card:hover {
      background: var(--surface-hover);
    }
    .host-card.selected {
      border-color: var(--accent-hi);
      background: #1B2430;
    }
    .host-row-top {
      display: flex;
      align-items: center;
      justify-content: space-between;
      gap: 8px;
    }
    .host-name {
      font-weight: 600;
      color: var(--text);
      display: flex;
      align-items: center;
      gap: 6px;
    }
    .sq-dot {
      display: inline-block;
      width: 7px;
      height: 7px;
      border-radius: 1px;
      background: var(--text-muted);
      flex-shrink: 0;
    }
    .sq-dot.online { background: var(--ok); }
    .sq-dot.stale { background: var(--warn); }
    .sq-dot.issue { background: var(--err); }
    .host-meta {
      font-size: 11px;
      color: var(--text-sec);
      display: flex;
      flex-wrap: wrap;
      gap: 10px;
    }
    .host-issue {
      font-size: 11px;
      color: var(--err);
      background: #28191B;
      border: 1px solid #4A2528;
      padding: 2px 6px;
      border-radius: 2px;
      white-space: nowrap;
      overflow: hidden;
      text-overflow: ellipsis;
    }
    .filter-bar {
      background: var(--surface);
      border-bottom: 1px solid var(--border);
      padding: 6px 12px;
      display: flex;
      align-items: center;
      flex-wrap: wrap;
      gap: 8px;
    }
    .seg-group {
      display: inline-flex;
      border: 1px solid var(--border);
      border-radius: 2px;
      overflow: hidden;
    }
    .seg-group button {
      border: 0;
      border-right: 1px solid var(--border);
      border-radius: 0;
      padding: 0 10px;
    }
    .seg-group button:last-child {
      border-right: 0;
    }
    .search-input {
      flex: 1;
      min-width: 220px;
    }
    .workspace {
      flex: 1;
      display: grid;
      grid-template-columns: 1fr 380px;
      min-height: 0;
    }
    @media (max-width: 1040px) {
      .workspace {
        grid-template-columns: 1fr;
        grid-template-rows: 1fr 220px;
      }
    }
    .table-wrap {
      overflow: auto;
      background: var(--well);
      border-right: 1px solid var(--border);
    }
    table {
      width: 100%;
      border-collapse: collapse;
      table-layout: fixed;
    }
    thead th {
      position: sticky;
      top: 0;
      z-index: 2;
      background: var(--surface);
      border-bottom: 1px solid var(--border);
      color: var(--text-sec);
      font-weight: 600;
      font-size: 11px;
      text-transform: uppercase;
      letter-spacing: 0.03em;
      text-align: left;
      padding: 6px 8px;
    }
    tbody tr {
      border-bottom: 1px solid #222428;
      cursor: pointer;
    }
    tbody tr:hover {
      background: #1C1E22;
    }
    tbody tr.selected {
      background: #1D2836;
    }
    tbody tr.selected td:first-child {
      box-shadow: inset 2px 0 0 var(--accent-hi);
    }
    tbody td {
      padding: 5px 8px;
      font-size: 12px;
      vertical-align: top;
      overflow: hidden;
      text-overflow: ellipsis;
      white-space: nowrap;
    }
    .lvl-tag {
      display: inline-block;
      padding: 1px 5px;
      font-size: 11px;
      font-weight: 600;
      border-radius: 2px;
      border: 1px solid var(--border);
      background: var(--surface);
      color: var(--text-sec);
    }
    .lvl-ERROR, .lvl-CRITICAL {
      color: var(--err);
      border-color: #54282C;
      background: #2A191B;
    }
    .lvl-WARN {
      color: var(--warn);
      border-color: #4E401C;
      background: #272215;
    }
    .lvl-INFO {
      color: var(--accent-hi);
      border-color: #263E5C;
      background: #18222E;
    }
    .inspector {
      background: var(--surface);
      display: flex;
      flex-direction: column;
      min-height: 0;
    }
    .inspector-hdr {
      padding: 8px 10px;
      border-bottom: 1px solid var(--border);
      display: flex;
      align-items: center;
      justify-content: space-between;
      font-weight: 600;
      font-size: 12px;
      color: var(--text-sec);
    }
    .inspector-body {
      flex: 1;
      overflow: auto;
      padding: 10px;
      background: var(--well);
    }
    .kv-grid {
      display: grid;
      grid-template-columns: 105px 1fr;
      gap: 4px 8px;
      margin-bottom: 10px;
      padding-bottom: 10px;
      border-bottom: 1px solid var(--border);
      font-size: 12px;
    }
    .kv-k { color: var(--text-muted); }
    .kv-v { color: var(--text); word-break: break-word; }
    pre {
      margin: 0;
      padding: 8px;
      background: var(--bg);
      border: 1px solid var(--border);
      border-radius: 2px;
      font-size: 11px;
      line-height: 1.45;
      color: #D7DCE5;
      white-space: pre-wrap;
      word-break: break-word;
    }
    .statusbar {
      height: 24px;
      min-height: 24px;
      background: var(--statusbar);
      border-top: 1px solid var(--border);
      padding: 0 12px;
      display: flex;
      align-items: center;
      justify-content: space-between;
      font-size: 11px;
      color: var(--text-muted);
    }
    .empty-cell {
      padding: 28px 12px;
      text-align: center;
      color: var(--text-muted);
    }
  </style>
</head>
<body>
  <div class="app">
    <header class="topbar">
      <div class="topbar-left">
        <span class="title">LANStream Diagnostics</span>
        <div class="counters mono">
          <span class="counter-chip ok" id="sum-active">Active Errors: 0</span>
          <span class="counter-chip" id="sum-total">Total: 0</span>
          <span class="counter-chip err" id="sum-err">Errors: 0</span>
          <span class="counter-chip warn" id="sum-warn">Warn: 0</span>
        </div>
      </div>
      <div class="topbar-actions">
        <button id="btn-auto" class="active" type="button">Auto-refresh: ON (4s)</button>
        <button id="btn-refresh" class="primary" type="button">Refresh</button>
        <button id="btn-clear-old" type="button">Clear Old Versions</button>
        <button id="btn-clear" class="danger" type="button">Clear Logs</button>
      </div>
    </header>

    <section class="hosts-bar" id="hosts-bar">
      <div class="host-card" style="cursor:default;color:var(--text-muted)">Waiting for LANStream host heartbeats...</div>
    </section>

    <section class="filter-bar">
      <div class="seg-group" id="level-tabs">
        <button type="button" data-level="ALL" class="active">All</button>
        <button type="button" data-level="ERROR">Error</button>
        <button type="button" data-level="WARN">Warn</button>
        <button type="button" data-level="INFO">Info</button>
      </div>
      <select id="sel-host">
        <option value="ALL">Host: All</option>
      </select>
      <select id="sel-version">
        <option value="ALL">Version: All</option>
      </select>
      <select id="sel-source">
        <option value="ALL">Source: All</option>
      </select>
      <input id="inp-search" class="search-input" type="search" placeholder="Filter event, process, HRESULT, error message...">
    </section>

    <main class="workspace">
      <div class="table-wrap">
        <table>
          <thead>
            <tr>
              <th style="width:92px">Time</th>
              <th style="width:74px">Level</th>
              <th style="width:120px">Host</th>
              <th style="width:185px">Source / Process</th>
              <th style="width:155px">Event</th>
              <th>Message</th>
            </tr>
          </thead>
          <tbody id="logs-tbody">
            <tr><td colspan="6" class="empty-cell">Loading diagnostic records...</td></tr>
          </tbody>
        </table>
      </div>
      <aside class="inspector">
        <div class="inspector-hdr">
          <span>Event Detail</span>
          <button id="btn-copy-json" type="button">Copy JSON</button>
        </div>
        <div class="inspector-body" id="inspector-body">
          <div class="empty-cell">Select a log row to inspect full metadata and details_json.</div>
        </div>
      </aside>
    </main>

    <footer class="statusbar mono">
      <span id="status-left">Endpoint: /api/logs</span>
      <span id="status-right">Idle</span>
    </footer>
  </div>

  <script>
    const state = {
      host: "ALL",
      version: "ALL",
      level: "ALL",
      source: "ALL",
      q: "",
      latestVersion: "",
      autoRefresh: true,
      selectedId: null,
      logs: [],
      hosts: [],
      nowMs: Date.now()
    };

    function esc(str) {
      return String(str ?? "")
        .replace(/&/g, "&amp;")
        .replace(/</g, "&lt;")
        .replace(/>/g, "&gt;")
        .replace(/"/g, "&quot;");
    }

    function fmtTime(ts) {
      if (!ts) return "-";
      const d = new Date(Number(ts));
      const p = (n, w = 2) => String(n).padStart(w, "0");
      return p(d.getHours()) + ":" + p(d.getMinutes()) + ":" + p(d.getSeconds()) + "." + p(d.getMilliseconds(), 3);
    }

    function fmtAgo(ts, now) {
      const diff = Math.max(0, Math.round((now - Number(ts)) / 1000));
      if (diff < 60) return diff + "s ago";
      if (diff < 3600) return Math.floor(diff / 60) + "m ago";
      return Math.floor(diff / 3600) + "h ago";
    }

    function parseJsonSafe(s) {
      try {
        return JSON.parse(s || "{}");
      } catch {
        return { raw: s };
      }
    }

    function renderHosts() {
      const bar = document.getElementById("hosts-bar");
      const selHost = document.getElementById("sel-host");
      const prevHost = state.host;

      const opts = ['<option value="ALL">Host: All</option>'];
      for (const h of state.hosts) {
        opts.push('<option value="' + esc(h.host) + '">Host: ' + esc(h.host) + "</option>");
      }
      selHost.innerHTML = opts.join("");
      selHost.value = state.hosts.some((h) => h.host === prevHost) ? prevHost : "ALL";
      state.host = selHost.value;

      if (!state.hosts.length) {
        bar.innerHTML = '<div class="host-card" style="cursor:default;color:var(--text-muted)">No host heartbeats recorded yet.</div>';
        return;
      }

      bar.innerHTML = state.hosts
        .map((h) => {
          const st = parseJsonSafe(h.status_json);
          const ageSec = (state.nowMs - Number(h.last_seen_ms)) / 1000;
          const dotClass = st.host_issue ? "issue" : ageSec < 180 ? "online" : "stale";
          const selClass = state.host === h.host ? " selected" : "";
          const vcamText = st.vcam_registered ? "VCam OK" : "VCam Unregistered";
          const shmText = st.shm_fps ? ("SHM " + st.shm_fps + " fps") : (st.shm_active ? "SHM Active" : "SHM Idle");
          const issueHtml = st.host_issue
            ? '<div class="host-issue" title="' + esc(st.host_issue) + '">Issue: ' + esc(st.host_issue) + "</div>"
            : "";

          return (
            '<button type="button" class="host-card' + selClass + '" data-host="' + esc(h.host) + '">' +
              '<div class="host-row-top">' +
                '<span class="host-name mono"><span class="sq-dot ' + dotClass + '"></span>' + esc(h.host) + "</span>" +
                '<span class="mono" style="color:var(--accent-hi);font-size:11px">v' + esc(h.app_version) + " | " + esc(h.role) + "</span>" +
              "</div>" +
              '<div class="host-meta mono">' +
                "<span>Seen: " + esc(fmtAgo(h.last_seen_ms, state.nowMs)) + "</span>" +
                "<span>" + esc(vcamText) + "</span>" +
                "<span>" + esc(shmText) + "</span>" +
              "</div>" +
              issueHtml +
            "</button>"
          );
        })
        .join("");

      bar.querySelectorAll("[data-host]").forEach((el) => {
        el.addEventListener("click", () => {
          const clicked = el.getAttribute("data-host");
          state.host = state.host === clicked ? "ALL" : clicked;
          document.getElementById("sel-host").value = state.host;
          fetchLogs();
        });
      });
    }

    function renderInspector() {
      const box = document.getElementById("inspector-body");
      const row = state.logs.find((l) => l.id === state.selectedId) || state.logs[0];
      if (!row) {
        box.innerHTML = '<div class="empty-cell">No log entry selected.</div>';
        return;
      }
      state.selectedId = row.id;
      const details = parseJsonSafe(row.details_json);
      box.innerHTML =
        '<div class="kv-grid mono">' +
          '<div class="kv-k">ID</div><div class="kv-v">#' + esc(row.id) + "</div>" +
          '<div class="kv-k">Timestamp</div><div class="kv-v">' + esc(new Date(Number(row.ts_ms)).toISOString()) + "</div>" +
          '<div class="kv-k">Host / Role</div><div class="kv-v">' + esc(row.host) + " (" + esc(row.role) + ", v" + esc(row.app_version) + ")</div>" +
          '<div class="kv-k">Source</div><div class="kv-v">' + esc(row.source) + " | " + esc(row.host_process) + "</div>" +
          '<div class="kv-k">Level / Event</div><div class="kv-v">' + esc(row.level) + " | " + esc(row.event) + "</div>" +
          '<div class="kv-k">Message</div><div class="kv-v">' + esc(row.message) + "</div>" +
        "</div>" +
        '<pre class="mono">' + esc(JSON.stringify(details, null, 2)) + "</pre>";
    }

    function renderLogs() {
      const tbody = document.getElementById("logs-tbody");
      if (!state.logs.length) {
        tbody.innerHTML = '<tr><td colspan="6" class="empty-cell">No matching logs found.</td></tr>';
        renderInspector();
        return;
      }
      tbody.innerHTML = state.logs
        .map((r) => {
          const sel = r.id === state.selectedId ? " selected" : "";
          const lvl = esc(r.level);
          return (
            '<tr class="' + sel + '" data-id="' + r.id + '">' +
              '<td class="mono" style="color:var(--text-sec)">' + esc(fmtTime(r.ts_ms)) + "</td>" +
              '<td><span class="lvl-tag lvl-' + lvl + ' mono">' + lvl + "</span></td>" +
              '<td class="mono">' + esc(r.host) + "</td>" +
              '<td class="mono" style="color:var(--text-sec)">' + esc(r.source) + " / " + esc(r.host_process) + "</td>" +
              '<td class="mono" style="color:var(--accent-hi)">' + esc(r.event) + "</td>" +
              '<td title="' + esc(r.message) + '">' + esc(r.message) + "</td>" +
            "</tr>"
          );
        })
        .join("");

      tbody.querySelectorAll("tr[data-id]").forEach((tr) => {
        tr.addEventListener("click", () => {
          state.selectedId = Number(tr.getAttribute("data-id"));
          renderLogs();
          renderInspector();
        });
      });
      renderInspector();
    }

    async function fetchLogs() {
      const statusRight = document.getElementById("status-right");
      statusRight.textContent = "Fetching...";
      try {
        const params = new URLSearchParams({
          host: state.host,
          version: state.version,
          level: state.level,
          source: state.source,
          q: state.q,
          limit: "200"
        });
        const res = await fetch("/api/logs?" + params.toString(), { cache: "no-store" });
        const data = await res.json();
        if (!data.ok) throw new Error(data.error || "API error");

        state.nowMs = Number(data.now_ms || Date.now());
        state.hosts = Array.isArray(data.hosts) ? data.hosts : [];
        state.logs = Array.isArray(data.logs) ? data.logs : [];
        state.latestVersion = String(data.summary?.latest_version || "");

        const activeErrs = Number(data.summary?.active_errors ?? 0);
        const activeChip = document.getElementById("sum-active");
        const verTag = state.latestVersion ? "v" + state.latestVersion : "Active";
        activeChip.textContent = verTag + " Errors: " + activeErrs;
        activeChip.className = "counter-chip " + (activeErrs > 0 ? "err" : "ok");

        document.getElementById("sum-total").textContent = "Total: " + (data.summary?.total ?? 0);
        document.getElementById("sum-err").textContent = "Errors: " + (data.summary?.errors ?? 0);
        document.getElementById("sum-warn").textContent = "Warn: " + (data.summary?.warnings ?? 0);

        const selVersion = document.getElementById("sel-version");
        const verList = Array.isArray(data.versions) ? data.versions : [];
        selVersion.innerHTML =
          '<option value="ALL">Version: All</option>' +
          verList.map((v) => '<option value="' + esc(v) + '">v' + esc(v) + "</option>").join("");
        selVersion.value = verList.includes(state.version) ? state.version : "ALL";
        state.version = selVersion.value;

        const selSource = document.getElementById("sel-source");
        const srcList = Array.isArray(data.sources) ? data.sources : [];
        selSource.innerHTML =
          '<option value="ALL">Source: All</option>' +
          srcList.map((s) => '<option value="' + esc(s) + '">Source: ' + esc(s) + "</option>").join("");
        selSource.value = srcList.includes(state.source) ? state.source : "ALL";
        state.source = selSource.value;

        renderHosts();
        renderLogs();
        statusRight.textContent = "Updated " + fmtTime(state.nowMs) + " (" + state.logs.length + " rows)";
      } catch (err) {
        statusRight.textContent = "Error: " + (err?.message || "request failed");
      }
    }

    document.getElementById("level-tabs").querySelectorAll("button").forEach((btn) => {
      btn.addEventListener("click", () => {
        document.getElementById("level-tabs").querySelectorAll("button").forEach((b) => b.classList.remove("active"));
        btn.classList.add("active");
        state.level = btn.getAttribute("data-level") || "ALL";
        fetchLogs();
      });
    });
    document.getElementById("sel-host").addEventListener("change", (e) => {
      state.host = e.target.value;
      fetchLogs();
    });
    document.getElementById("sel-version").addEventListener("change", (e) => {
      state.version = e.target.value;
      fetchLogs();
    });
    document.getElementById("sel-source").addEventListener("change", (e) => {
      state.source = e.target.value;
      fetchLogs();
    });
    let searchTimer = null;
    document.getElementById("inp-search").addEventListener("input", (e) => {
      state.q = e.target.value.trim();
      clearTimeout(searchTimer);
      searchTimer = setTimeout(fetchLogs, 200);
    });
    document.getElementById("btn-refresh").addEventListener("click", fetchLogs);
    document.getElementById("btn-auto").addEventListener("click", (e) => {
      state.autoRefresh = !state.autoRefresh;
      e.target.classList.toggle("active", state.autoRefresh);
      e.target.textContent = state.autoRefresh ? "Auto-refresh: ON (4s)" : "Auto-refresh: OFF";
    });
    document.getElementById("btn-clear-old").addEventListener("click", async () => {
      if (!state.latestVersion) return;
      const target = state.host === "ALL" ? "all hosts" : state.host;
      if (!confirm("Clear logs older than v" + state.latestVersion + " for " + target + "?")) return;
      await fetch(
        "/api/clear?keep_version=" + encodeURIComponent(state.latestVersion) + "&host=" + encodeURIComponent(state.host),
        { method: "POST" }
      );
      state.selectedId = null;
      fetchLogs();
    });
    document.getElementById("btn-clear").addEventListener("click", async () => {
      const target = state.host === "ALL" ? "all hosts" : state.host;
      if (!confirm("Clear logs for " + target + "?")) return;
      await fetch("/api/clear?host=" + encodeURIComponent(state.host), { method: "POST" });
      state.selectedId = null;
      fetchLogs();
    });
    document.getElementById("btn-copy-json").addEventListener("click", async () => {
      const row = state.logs.find((l) => l.id === state.selectedId);
      if (!row || !navigator.clipboard) return;
      await navigator.clipboard.writeText(JSON.stringify(row, null, 2));
      document.getElementById("status-right").textContent = "Copied row #" + row.id;
    });

    fetchLogs();
    setInterval(() => {
      if (state.autoRefresh) fetchLogs();
    }, 4000);
  </script>
</body>
</html>`;

export default {
  async fetch(request, env) {
    if (request.method === "OPTIONS") {
      return new Response(null, { status: 204, headers: CORS_HEADERS });
    }
    const url = new URL(request.url);
    try {
      if (url.pathname === "/api/health" && request.method === "GET") {
        return await handleHealth(env);
      }
      if (url.pathname === "/api/ingest" && request.method === "POST") {
        return await handleIngest(request, env);
      }
      if (url.pathname === "/api/logs" && request.method === "GET") {
        return await handleGetLogs(url, env);
      }
      if (url.pathname === "/api/clear" && (request.method === "POST" || request.method === "DELETE")) {
        return await handleClearLogs(url, env);
      }
      if ((url.pathname === "/" || url.pathname === "/index.html") && request.method === "GET") {
        return new Response(CONSOLE_HTML, {
          status: 200,
          headers: {
            "Content-Type": "text/html; charset=utf-8",
            "Cache-Control": "no-store"
          }
        });
      }
      return jsonResponse({ ok: false, error: "Not found" }, 404);
    } catch (err) {
      const status = Number(err?.status) || 500;
      const msg = err?.message || "Internal worker error";
      console.error(JSON.stringify({ op: "worker_error", path: url.pathname, status, error: msg }));
      return jsonResponse({ ok: false, error: msg }, status);
    }
  }
};
