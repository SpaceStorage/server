/* SpaceStorage — Cassandra console. Native CQL engine over /v1/cassandra/*.
   Tabs: Overview · Nodes · Schema · Data · Workbench · Ops · Diagnostics. */
(function () {
  'use strict';
  var mount = document.getElementById('cassandra-mount');
  if (!mount) return;

  var statusEl = document.getElementById('cassandra-status');
  var state = {
    tab: 'overview',
    status: null,
    schema: null,
    diagnostics: null,
    hints: null,
    selectedKeyspace: null,
    selectedTable: null,
    tableDetail: null,
    data: null,
    workbench: null,
    history: [],
    signedIn: false,
  };

  function esc(value) {
    return String(value == null ? '' : value)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;');
  }

  function notice(text, kind) {
    if (!statusEl) return;
    statusEl.textContent = text || '';
    statusEl.className = 'banner' + (kind ? ' ' + kind : '');
  }

  function csrfHeaders() {
    if (window.SS_SHELL && window.SS_SHELL.cookieMutationHeaders) {
      return window.SS_SHELL.cookieMutationHeaders();
    }
    return { 'Content-Type': 'application/json' };
  }

  async function getJson(path) {
    var response = await fetch(path, {
      credentials: 'same-origin',
      headers: { Accept: 'application/json' },
    });
    var body = await response.json().catch(function () {
      return null;
    });
    if (!response.ok) {
      var error = new Error(
        (body && (body.message || body.code)) || 'HTTP ' + response.status
      );
      error.status = response.status;
      throw error;
    }
    return body;
  }

  async function postJson(path, payload) {
    var response = await fetch(path, {
      method: 'POST',
      credentials: 'same-origin',
      headers: csrfHeaders(),
      body: JSON.stringify(payload || {}),
    });
    var body = await response.json().catch(function () {
      return null;
    });
    if (!response.ok) {
      var error = new Error(
        (body && (body.message || body.code)) || 'HTTP ' + response.status
      );
      error.status = response.status;
      error.body = body;
      throw error;
    }
    return body;
  }

  function bytes(value) {
    var n = Number(value) || 0;
    if (n < 1024) return n + ' B';
    if (n < 1024 * 1024) return (n / 1024).toFixed(1) + ' KiB';
    if (n < 1024 * 1024 * 1024) return (n / (1024 * 1024)).toFixed(1) + ' MiB';
    return (n / (1024 * 1024 * 1024)).toFixed(2) + ' GiB';
  }

  function duration(ms) {
    var secs = Math.floor((Number(ms) || 0) / 1000);
    var d = Math.floor(secs / 86400);
    var h = Math.floor((secs % 86400) / 3600);
    var m = Math.floor((secs % 3600) / 60);
    var s = secs % 60;
    if (d) return d + 'd ' + h + 'h';
    if (h) return h + 'h ' + m + 'm';
    if (m) return m + 'm ' + s + 's';
    return s + 's';
  }

  function keyspaces() {
    return (state.schema && state.schema.keyspaces) || [];
  }

  function keyspace(name) {
    return keyspaces().filter(function (k) {
      return k.name === name;
    })[0];
  }

  function table(ks, name) {
    var found = keyspace(ks);
    if (!found) return null;
    return (
      (found.tables || []).filter(function (t) {
        return t.name === name;
      })[0] || null
    );
  }

  function optionsFor(select, items, valueKey, labelKey, selected) {
    var out = select ? '<option value="">—</option>' : '';
    items.forEach(function (item) {
      var value = item[valueKey];
      out +=
        '<option value="' +
        esc(value) +
        '"' +
        (String(value) === String(selected) ? ' selected' : '') +
        '>' +
        esc(item[labelKey]) +
        '</option>';
    });
    return out;
  }

  function tableOfRows(columns, rows) {
    if (!rows || !rows.length) {
      return '<p class="muted">No rows on this page.</p>';
    }
    var head = '<tr>' + columns.map(function (c) {
      return (
        '<th title="' +
        esc(c.type) +
        '">' +
        esc(c.name) +
        '</th>'
      );
    }).join('') + '</tr>';
    var body = rows.map(function (row) {
      return '<tr>' + columns.map(function (c) {
        var value = row[c.name];
        var text;
        if (value === null || value === undefined) text = '<span class="muted">null</span>';
        else if (typeof value === 'object') text = esc(JSON.stringify(value));
        else text = esc(value);
        return '<td>' + text + '</td>';
      }).join('') + '</tr>';
    }).join('');
    return '<div class="cql-table-wrap"><table class="cql-table"><thead>' + head +
      '</thead><tbody>' + body + '</tbody></table></div>';
  }

  function tabs() {
    var list = [
      ['overview', 'Overview'],
      ['nodes', 'Nodes'],
      ['schema', 'Schema'],
      ['data', 'Data'],
      ['workbench', 'Workbench'],
      ['ops', 'Ops'],
      ['diagnostics', 'Diagnostics'],
    ];
    return (
      '<div class="cql-tabs" role="tablist">' +
      list
        .map(function (entry) {
          return (
            '<button type="button" role="tab" data-action="tab" data-tab="' +
            entry[0] +
            '" aria-selected="' +
            (state.tab === entry[0]) +
            '" class="' +
            (state.tab === entry[0] ? 'active' : '') +
            '">' +
            entry[1] +
            '</button>'
          );
        })
        .join('') +
      '</div>'
    );
  }

  // -- Overview ------------------------------------------------------------
  function renderOverview() {
    var s = state.status || {};
    var nodes = s.nodes || [];
    var tables = s.tables || [];
    var cards = [
      ['Cluster', s.cluster_name || '—'],
      ['Node', s.address || '—'],
      ['Datacenter / rack', (s.datacenter || '—') + ' / ' + (s.rack || '—')],
      ['Uptime', duration(s.uptime_ms)],
      ['Schema version', s.schema_version || '—'],
      ['Partitioner', s.partitioner || '—'],
      ['Nodes up', nodes.filter(function (n) { return n.up; }).length + ' / ' + nodes.length],
      ['Keyspaces', String((s.keyspaces || []).length)],
      ['Tables', String(tables.length)],
      [
        'Partitions',
        String(tables.reduce(function (sum, t) { return sum + (t.partitions || 0); }, 0)),
      ],
      ['Disk', bytes(tables.reduce(function (sum, t) { return sum + (t.disk_bytes || 0); }, 0))],
      ['Pending hints', String(s.pending_hints || 0)],
      ['Read repairs', String(s.read_repairs || 0)],
      ['Prepared statements', String(s.prepared_statements || 0)],
    ];
    var cardsHtml = cards
      .map(function (card) {
        return (
          '<div class="cql-card"><span class="cql-card-label">' +
          esc(card[0]) +
          '</span><span class="cql-card-value">' +
          esc(card[1]) +
          '</span></div>'
        );
      })
      .join('');
    var keyspaceRows = (s.keyspaces || [])
      .map(function (k) {
        return (
          '<tr><td>' + esc(k.keyspace) + '</td><td>' + esc(k.replication) +
          '</td><td>' + esc(k.durable_writes) + '</td><td>' + esc(k.tables) +
          '</td><td>' + esc(k.views) + '</td><td>' + esc(k.user_types) + '</td></tr>'
        );
      })
      .join('');
    var tableRows = tables
      .map(function (t) {
        return (
          '<tr><td>' + esc(t.keyspace) + '</td><td>' + esc(t.table) +
          '</td><td>' + esc(t.partitions) + '</td><td>' + esc(t.sstables) +
          '</td><td>' + bytes(t.memtable_bytes) + '</td><td>' + bytes(t.disk_bytes) +
          '</td></tr>'
        );
      })
      .join('');
    return (
      '<div class="cql-cards">' + cardsHtml + '</div>' +
      '<section class="panel"><h2>Keyspaces</h2>' +
      '<table class="cql-table"><thead><tr><th>Keyspace</th><th>Replication</th>' +
      '<th>Durable</th><th>Tables</th><th>Views</th><th>UDTs</th></tr></thead><tbody>' +
      (keyspaceRows || '<tr><td colspan="6" class="muted">No user keyspaces yet.</td></tr>') +
      '</tbody></table></section>' +
      '<section class="panel"><h2>Tables</h2>' +
      '<table class="cql-table"><thead><tr><th>Keyspace</th><th>Table</th>' +
      '<th>Partitions</th><th>SSTables</th><th>Memtable</th><th>Disk</th></tr></thead><tbody>' +
      (tableRows || '<tr><td colspan="6" class="muted">No tables yet.</td></tr>') +
      '</tbody></table></section>'
    );
  }

  // -- Nodes ---------------------------------------------------------------
  function renderNodes() {
    var s = state.status || {};
    var nodes = (s.nodes || [])
      .map(function (n) {
        return (
          '<tr><td><code>' + esc(n.host_id) + '</code></td><td>' + esc(n.address) +
          '</td><td>' + esc(n.datacenter) + '</td><td>' + esc(n.rack) +
          '</td><td>' + (n.up ? 'up' : '<span class="muted">down</span>') +
          '</td><td>' + (n.local ? 'local' : '') +
          '</td><td>' + esc((n.tokens || []).join(', ')) + '</td></tr>'
        );
      })
      .join('');
    var ring = ((state.diagnostics && state.diagnostics.ring) || [])
      .map(function (r) {
        return (
          '<tr><td><code>' + esc(r.token) + '</code></td><td>' + esc(r.host_id) +
          '</td><td>' + esc(r.address) + '</td><td>' + esc(r.datacenter) +
          '</td><td>' + esc(r.rack) + '</td><td>' + (r.up ? 'up' : 'down') + '</td></tr>'
        );
      })
      .join('');
    var backlog = state.hints && state.hints.backlog ? state.hints.backlog : {};
    var backlogRows = Object.keys(backlog)
      .map(function (target) {
        return '<tr><td>' + esc(target) + '</td><td>' + esc(backlog[target]) + '</td></tr>';
      })
      .join('');
    return (
      '<section class="panel"><h2>Known nodes</h2>' +
      '<table class="cql-table"><thead><tr><th>Host ID</th><th>Address</th>' +
      '<th>DC</th><th>Rack</th><th>State</th><th></th><th>Tokens</th></tr></thead><tbody>' +
      (nodes || '<tr><td colspan="7" class="muted">No nodes.</td></tr>') +
      '</tbody></table></section>' +
      '<section class="panel"><h2>Token ring</h2>' +
      '<table class="cql-table"><thead><tr><th>Token</th><th>Host ID</th>' +
      '<th>Address</th><th>DC</th><th>Rack</th><th>State</th></tr></thead><tbody>' +
      (ring || '<tr><td colspan="6" class="muted">Ring is empty.</td></tr>') +
      '</tbody></table></section>' +
      '<section class="panel"><h2>Hinted handoff backlog</h2>' +
      '<table class="cql-table"><thead><tr><th>Replica</th><th>Hints</th></tr></thead><tbody>' +
      (backlogRows || '<tr><td colspan="2" class="muted">No pending hints.</td></tr>') +
      '</tbody></table>' +
      '<div class="row"><button type="button" data-action="replay-hints">Replay all hints</button></div>' +
      '<p class="muted">Pending: ' + esc((state.hints && state.hints.pending) || 0) + '</p></section>'
    );
  }

  // -- Schema --------------------------------------------------------------
  function renderSchema() {
    var ks = keyspaces();
    if (!state.selectedKeyspace && ks.length) state.selectedKeyspace = ks[0].name;
    var selected = keyspace(state.selectedKeyspace) || ks[0];
    if (!state.selectedTable && selected && selected.tables.length) {
      state.selectedTable = selected.tables[0].name;
    }
    var found = selected && state.selectedTable
      ? table(selected.name, state.selectedTable)
      : null;
    if (!found && selected && selected.tables.length) {
      state.selectedTable = selected.tables[0].name;
      found = selected.tables[0];
    }
    var keyspaceSelect =
      '<label class="field"><span>Keyspace</span><select data-action="pick-keyspace">' +
      optionsFor(false, ks, 'name', 'name', selected && selected.name) +
      '</select></label>';
    var tableSelect =
      '<label class="field"><span>Table</span><select data-action="pick-table">' +
      (selected
        ? optionsFor(
            false,
            selected.tables.map(function (t) { return { name: t.name }; }),
            'name',
            'name',
            found && found.name
          )
        : '') +
      '</select></label>';
    var list = selected
      ? selected.tables
          .map(function (t) {
            return (
              '<li><a href="#" data-action="pick-table" data-table="' + esc(t.name) +
              '" class="' + (found && found.name === t.name ? 'active' : '') + '">' +
              esc(t.name) + '</a> <span class="muted">' +
              (t.partition_key || []).join(', ') + '</span></li>'
            );
          })
          .join('')
      : '';
    var types = (selected && selected.types ? selected.types : [])
      .map(function (t) {
        return (
          '<li><code>' + esc(t.name) + '</code> { ' +
          (t.fields || []).map(function (f) { return esc(f.name) + ' ' + esc(f.type); }).join(', ') +
          ' }' + (t.frozen ? ' frozen' : '') + '</li>'
        );
      })
      .join('');
    var detail = '';
    if (found) {
      var columns = (found.columns || [])
        .map(function (c) {
          return (
            '<tr><td>' + esc(c.name) + '</td><td><code>' + esc(c.type) +
            '</code></td><td>' + esc(c.kind) + '</td><td>' + esc(c.position) + '</td></tr>'
          );
        })
        .join('');
      var options = Object.keys(found.options || {})
        .map(function (key) {
          return '<tr><td>' + esc(key) + '</td><td>' + esc(found.options[key]) + '</td></tr>';
        })
        .join('');
      var views = (found.views || [])
        .map(function (v) {
          return (
            '<li><strong>' + esc(v.name) + '</strong> → base ' + esc(v.base_table) +
            ' · pk (' + esc((v.partition_key || []).join(', ')) + ')' +
            ' · where ' + esc(v.where) + '</li>'
          );
        })
        .join('');
      var indexes = (found.indexes || [])
        .map(function (i) {
          return '<li>' + esc(i.name) + ' on <code>' + esc(i.column) + '</code> (' +
            esc(i.kind) + ')</li>';
        })
        .join('');
      detail =
        '<section class="panel"><h2>' + esc(selected.name) + '.' + esc(found.name) + '</h2>' +
        '<p class="muted">Replication: ' + esc(selected.replication) +
        ' · durable_writes: ' + esc(selected.durable_writes) + '</p>' +
        '<h3>Columns</h3><table class="cql-table"><thead><tr><th>Name</th><th>Type</th>' +
        '<th>Kind</th><th>Position</th></tr></thead><tbody>' + columns + '</tbody></table>' +
        '<h3>Table options</h3><table class="cql-table"><tbody>' +
        (options || '<tr><td class="muted">defaults</td></tr>') + '</tbody></table>' +
        (views ? '<h3>Materialized views</h3><ul>' + views + '</ul>' : '') +
        (indexes ? '<h3>Secondary indexes</h3><ul>' + indexes + '</ul>' : '') +
        '<h3>DDL</h3><pre class="cql-ddl">' + esc(found.cql || '') + '</pre></section>';
    }
    return (
      '<section class="panel"><h2>Schema browser</h2><div class="row">' +
      keyspaceSelect + tableSelect + '</div>' +
      (list ? '<h3>Tables in ' + esc(selected.name) + '</h3><ul class="cql-list">' + list + '</ul>' : '<p class="muted">No tables.</p>') +
      (types ? '<h3>User types</h3><ul>' + types + '</ul>' : '') +
      '</section>' + detail
    );
  }

  // -- Data ----------------------------------------------------------------
  function renderData() {
    var ks = keyspaces();
    if (!state.selectedKeyspace && ks.length) state.selectedKeyspace = ks[0].name;
    var selected = keyspace(state.selectedKeyspace) || ks[0];
    if (!state.selectedTable && selected && selected.tables.length) {
      state.selectedTable = selected.tables[0].name;
    }
    var data = state.data;
    var pager = '';
    if (data) {
      pager =
        '<div class="row"><span class="muted">' + esc(data.row_count) + ' row(s)' +
        (data.paging_state ? ' · more pages' : ' · end of results') + '</span>' +
        (data.paging_state
          ? '<button type="button" data-action="data-next">Next page</button>'
          : '') +
        '<button type="button" class="secondary" data-action="data-reload">Reload</button></div>';
    }
    return (
      '<section class="panel"><h2>Data explorer</h2><div class="row">' +
      '<label class="field"><span>Keyspace</span><select data-action="pick-keyspace">' +
      (ks.length ? optionsFor(false, ks, 'name', 'name', selected && selected.name) : '') +
      '</select></label>' +
      '<label class="field"><span>Table</span><select data-action="pick-table">' +
      (selected
        ? optionsFor(false, selected.tables.map(function (t) { return { name: t.name }; }), 'name', 'name', state.selectedTable)
        : '') +
      '</select></label>' +
      '<label class="field"><span>Page size</span><input id="cql-page-size" type="number" min="1" max="5000" value="50"></label>' +
      '<button type="button" data-action="data-load">Load first page</button>' +
      '</div>' +
      '<p class="muted">Reads with SELECT at ONE consistency; paging state is opaque and rendered from the engine.</p>' +
      (pager ? pager : '') +
      (data ? tableOfRows(data.columns || [], data.rows || []) : '') +
      '</section>'
    );
  }

  // -- Workbench -----------------------------------------------------------
  function renderWorkbench() {
    var result = state.workbench;
    var resultHtml = '';
    if (result) {
      if (result.kind === 'rows') {
        resultHtml =
          '<p class="muted">' + esc(result.row_count) + ' row(s) · consistency ' +
          esc(result.consistency) + (result.paging_state ? ' · more pages' : '') + '</p>' +
          tableOfRows(result.columns || [], result.rows || []);
      } else if (result.kind === 'schema_change') {
        resultHtml =
          '<p>Schema change accepted: ' +
          (result.changes || []).map(function (c) {
            return esc(c.change + ' ' + c.target + ' ' + c.keyspace + '.' + c.object);
          }).join(', ') +
          '</p>';
      } else if (result.kind === 'set_keyspace') {
        resultHtml = '<p>Session keyspace is now <code>' + esc(result.keyspace) + '</code>.</p>';
      } else {
        resultHtml = '<p>Statement applied (no rows).</p>';
      }
    }
    var history = state.history.slice(-10).reverse().map(function (entry) {
      return '<li><code>' + esc(entry) + '</code></li>';
    }).join('');
    return (
      '<section class="panel"><h2>CQL workbench</h2>' +
      '<label class="field"><span>Keyspace (session)</span><input id="cql-keyspace" type="text" value="' +
      esc(state.selectedKeyspace || '') + '" autocomplete="off"></label>' +
      '<label class="field"><span>CQL</span><textarea id="cql-query" rows="5">SELECT * FROM system.local;</textarea></label>' +
      '<div class="row">' +
      '<label class="field"><span>Bind values (comma-separated CQL literals)</span>' +
      '<input id="cql-values" type="text" placeholder="\'alice\', 42" autocomplete="off"></label>' +
      '<label class="field"><span>Consistency</span><select id="cql-consistency">' +
      ['ONE', 'LOCAL_ONE', 'TWO', 'THREE', 'QUORUM', 'LOCAL_QUORUM', 'EACH_QUORUM', 'ALL', 'ANY', 'SERIAL', 'LOCAL_SERIAL']
        .map(function (c) { return '<option value="' + c + '"' + (c === 'ONE' ? ' selected' : '') + '>' + c + '</option>'; })
        .join('') +
      '</select></label>' +
      '<label class="field"><span>Page size</span><input id="cql-page" type="number" min="1" max="5000" value="100"></label>' +
      '<button type="button" data-action="run">Run</button>' +
      '</div>' +
      '<div id="cql-output">' + resultHtml + '</div>' +
      (history ? '<h3>Recent statements</h3><ul class="cql-list">' + history + '</ul>' : '') +
      '</section>'
    );
  }

  // -- Ops -----------------------------------------------------------------
  function renderOps() {
    var ks = keyspaces();
    var selected = keyspace(state.selectedKeyspace) || ks[0];
    var statistics = state.tableDetail && state.tableDetail.stats;
    return (
      '<section class="panel"><h2>Table operations</h2><div class="row">' +
      '<label class="field"><span>Keyspace</span><select data-action="pick-keyspace">' +
      (ks.length ? optionsFor(false, ks, 'name', 'name', selected && selected.name) : '') +
      '</select></label>' +
      '<label class="field"><span>Table</span><select data-action="pick-table">' +
      (selected
        ? optionsFor(false, selected.tables.map(function (t) { return { name: t.name }; }), 'name', 'name', state.selectedTable)
        : '') +
      '</select></label>' +
      '</div>' +
      '<div class="row">' +
      '<button type="button" data-action="flush">Flush memtable</button>' +
      '<button type="button" class="secondary" data-action="compact">Compact SSTables</button>' +
      '<button type="button" class="danger" data-action="truncate">Truncate table</button>' +
      '</div>' +
      (statistics
        ? '<p class="muted">Partitions ' + esc(statistics.partitions) +
          ' · SSTables ' + esc(statistics.sstables) +
          ' · memtable ' + bytes(statistics.memtable_bytes) +
          ' · disk ' + bytes(statistics.disk_bytes) +
          ' · flushes ' + esc(statistics.flushes) +
          ' · compactions ' + esc(statistics.compactions) + '</p>'
        : '') +
      '</section>' +
      '<section class="panel"><h2>Hinted handoff</h2>' +
      '<p class="muted">Pending ' + esc((state.hints && state.hints.pending) || 0) +
      ' hint(s) for ' + esc(Object.keys((state.hints && state.hints.backlog) || {}).length) +
      ' replica(s).</p>' +
      '<div class="row"><button type="button" data-action="replay-hints">Replay all hints</button></div>' +
      '</section>' +
      '<section class="panel"><h2>Read repair</h2>' +
      '<p class="muted">Read repair is best-effort: a partition read that disagrees on digest ' +
      'pushes the coordinator copy to stale replicas in the background. Repairs so far: ' +
      esc((state.diagnostics && state.diagnostics.read_repairs) || 0) + '.</p></section>'
    );
  }

  // -- Diagnostics ---------------------------------------------------------
  function renderDiagnostics() {
    var d = state.diagnostics;
    if (!d) return '<p class="muted">No diagnostics loaded.</p>';
    var rows = Object.keys(d)
      .filter(function (key) { return key !== 'ring' && key !== 'hint_backlog'; })
      .map(function (key) {
        var value = d[key];
        if (value && typeof value === 'object') value = JSON.stringify(value);
        return '<tr><td>' + esc(key) + '</td><td><code>' + esc(value) + '</code></td></tr>';
      })
      .join('');
    return (
      '<section class="panel"><h2>Engine state</h2>' +
      '<table class="cql-table"><tbody>' + rows + '</tbody></table></section>' +
      '<section class="panel"><h2>Raw status</h2><pre class="cql-ddl">' +
      esc(JSON.stringify(state.status, null, 2)) + '</pre></section>'
    );
  }

  function render() {
    var body = '';
    if (!state.signedIn) {
      body = '<p class="muted">Waiting for a console session…</p>';
    } else if (state.tab === 'overview') body = renderOverview();
    else if (state.tab === 'nodes') body = renderNodes();
    else if (state.tab === 'schema') body = renderSchema();
    else if (state.tab === 'data') body = renderData();
    else if (state.tab === 'workbench') body = renderWorkbench();
    else if (state.tab === 'ops') body = renderOps();
    else body = renderDiagnostics();
    mount.innerHTML = tabs() + '<div class="cql-body">' + body + '</div>';
  }

  // -- Data loading --------------------------------------------------------
  async function loadStatus() {
    state.status = await getJson('/v1/cassandra/status');
  }

  async function loadDiagnostics() {
    state.diagnostics = await getJson('/v1/cassandra/diagnostics');
    state.hints = {
      pending: state.diagnostics.pending_hints || 0,
      backlog: state.diagnostics.hint_backlog || {},
    };
  }

  async function loadSchema() {
    state.schema = await getJson('/v1/cassandra/schema');
    if (!state.selectedKeyspace && keyspaces().length) {
      state.selectedKeyspace = keyspaces()[0].name;
    }
  }

  async function loadTableDetail() {
    if (!state.selectedKeyspace || !state.selectedTable) {
      state.tableDetail = null;
      return;
    }
    try {
      state.tableDetail = await getJson(
        '/v1/cassandra/keyspaces/' +
          encodeURIComponent(state.selectedKeyspace) +
          '/tables/' +
          encodeURIComponent(state.selectedTable)
      );
    } catch (error) {
      // Table detail is auxiliary; a missing table must not blank the tab.
      state.tableDetail = null;
    }
  }

  async function runQuery(query, values, options) {
    return postJson('/v1/cassandra/query', {
      keyspace: state.selectedKeyspace || null,
      query: query,
      values: values || [],
      page_size: (options && options.pageSize) || null,
      limit: (options && options.limit) || null,
      consistency: (options && options.consistency) || null,
      paging_state: (options && options.pagingState) || null,
    });
  }

  async function loadDataPage(pagingState) {
    if (!state.selectedKeyspace || !state.selectedTable) {
      notice('choose a keyspace and table first');
      return;
    }
    var pageSize = Number((document.getElementById('cql-page-size') || {}).value) || 50;
    var query =
      'SELECT * FROM ' + state.selectedKeyspace + '.' + state.selectedTable;
    try {
      notice('reading…');
      state.data = await runQuery(query, [], {
        pageSize: pageSize,
        pagingState: pagingState || null,
      });
      notice('');
      render();
    } catch (error) {
      notice(String(error.message || error), 'err');
    }
  }

  function splitValues(text) {
    var out = [];
    var raw = (text || '').trim();
    if (!raw) return out;
    var current = '';
    var quote = null;
    for (var i = 0; i < raw.length; i += 1) {
      var ch = raw[i];
      if (quote) {
        current += ch;
        if (ch === quote && raw[i - 1] !== '\\') quote = null;
      } else if (ch === "'" || ch === '"') {
        quote = ch;
        current += ch;
      } else if (ch === ',') {
        out.push(current.trim());
        current = '';
      } else {
        current += ch;
      }
    }
    out.push(current.trim());
    return out.map(function (item) {
      if (item.toLowerCase() === 'null') return null;
      return item;
    });
  }

  async function handle(action, target) {
    if (action === 'tab') {
      state.tab = target.getAttribute('data-tab');
      if (state.tab === 'nodes' && !state.diagnostics) await loadDiagnostics();
      if (state.tab === 'schema' && !state.schema) await loadSchema();
      if (state.tab === 'ops') await loadTableDetail();
      if (state.tab === 'diagnostics') await loadDiagnostics();
      render();
      return;
    }
    if (action === 'pick-keyspace') {
      state.selectedKeyspace =
        target.tagName === 'SELECT' ? target.value : target.getAttribute('data-keyspace');
      state.selectedTable = null;
      state.data = null;
      state.tableDetail = null;
      if (state.tab === 'data') await loadDataPage(null);
      else render();
      return;
    }
    if (action === 'pick-table') {
      state.selectedTable =
        target.tagName === 'SELECT' ? target.value : target.getAttribute('data-table');
      state.data = null;
      if (state.tab === 'data') await loadDataPage(null);
      else render();
      return;
    }
    if (action === 'data-load' || action === 'data-reload') {
      await loadDataPage(null);
      return;
    }
    if (action === 'data-next') {
      await loadDataPage((state.data && state.data.paging_state) || null);
      return;
    }
    if (action === 'run') {
      var query = document.getElementById('cql-query').value;
      var values = splitValues(document.getElementById('cql-values').value);
      var consistency = document.getElementById('cql-consistency').value;
      var pageSize = Number(document.getElementById('cql-page').value) || null;
      var sessionKeyspace = document.getElementById('cql-keyspace').value.trim();
      state.selectedKeyspace = sessionKeyspace || null;
      notice('executing…');
      state.workbench = await runQuery(query, values, {
        consistency: consistency,
        pageSize: pageSize,
      });
      state.history.push(query.trim());
      notice('');
      render();
      if (state.workbench.kind === 'schema_change') {
        await loadSchema();
        await loadStatus();
        render();
      }
      return;
    }
    if (action === 'flush' || action === 'compact' || action === 'truncate') {
      if (!state.selectedKeyspace || !state.selectedTable) {
        notice('choose a keyspace and table first');
        return;
      }
      if (
        action === 'truncate' &&
        !window.confirm(
          'Truncate ' + state.selectedKeyspace + '.' + state.selectedTable + '? This removes all rows.'
        )
      ) {
        return;
      }
      notice(action + '…');
      var response = await postJson('/v1/cassandra/' + action, {
        keyspace: state.selectedKeyspace,
        table: state.selectedTable,
      });
      notice(action + ' accepted: ' + JSON.stringify(response));
      await loadTableDetail();
      await loadStatus();
      render();
      return;
    }
    if (action === 'replay-hints') {
      var replay = await postJson('/v1/cassandra/hints/replay', {});
      notice('replayed ' + replay.replayed + ' hint(s)');
      await loadDiagnostics();
      render();
      return;
    }
  }

  mount.addEventListener('click', async function (event) {
    var target = event.target.closest('[data-action]');
    if (!target) return;
    event.preventDefault();
    try {
      await handle(target.getAttribute('data-action'), target);
    } catch (error) {
      notice(String(error.message || error), 'err');
    }
  });

  mount.addEventListener('change', async function (event) {
    var target = event.target.closest('[data-action]');
    if (!target) return;
    var action = target.getAttribute('data-action');
    if (action !== 'pick-keyspace' && action !== 'pick-table') return;
    try {
      await handle(action, target);
    } catch (error) {
      notice(String(error.message || error), 'err');
    }
  });

  async function boot() {
    try {
      await loadStatus();
      state.signedIn = true;
      await loadSchema();
      notice('');
      render();
    } catch (error) {
      if (error.status === 401) {
        notice('Sign in to open the Cassandra console.');
        setTimeout(boot, 1200);
        return;
      }
      if (error.status === 403) {
        state.signedIn = false;
        notice(
          'The Cassandra console reads cluster state and requires a cluster-scoped session.',
          'err'
        );
        render();
        return;
      }
      if (error.status === 503 || error.status === 404) {
        notice('The Cassandra engine is not open on this node.', 'err');
        render();
        return;
      }
      notice(String(error.message || error), 'err');
    }
  }

  boot();
})();
