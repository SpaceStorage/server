/* SpaceStorage — ClickHouse console. Thin view over /v1/ch/*, which runs every
   panel through the same SQL handler a ClickHouse client uses. Tabs: Catalog ·
   SQL editor · History · Browse · Parts · Views · Operations. */
(function () {
  'use strict';

  var root = document.getElementById('ch-ui');
  if (!root) return;

  var statusByPanel = {};

  function esc(value) {
    return String(value == null ? '' : value)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;');
  }

  function el(id) {
    return document.getElementById(id);
  }

  function status(id, text, kind) {
    var node = el(id);
    if (!node) return;
    node.textContent = text || '';
    node.className = 'ch-status' + (kind ? ' ' + kind : '');
    statusByPanel[id] = text || '';
  }

  function csrfHeaders() {
    if (window.SS_SHELL && window.SS_SHELL.cookieMutationHeaders) {
      return window.SS_SHELL.cookieMutationHeaders();
    }
    return { 'Content-Type': 'application/json' };
  }

  function errorText(body, statusCode) {
    if (body && (body.message || body.error || body.code)) {
      var name = body.error || body.name || body.code;
      return name + (body.message ? ': ' + body.message : '');
    }
    return 'HTTP ' + statusCode;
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
      var error = new Error(errorText(body, response.status));
      error.status = response.status;
      error.body = body;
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
      var error = new Error(errorText(body, response.status));
      error.status = response.status;
      error.body = body;
      throw error;
    }
    return body;
  }

  function withDatabase(path, database) {
    if (!database) return path;
    return path + (path.indexOf('?') === -1 ? '?' : '&') +
      'database=' + encodeURIComponent(database);
  }

  function cell(value) {
    if (value == null) return '<span class="ch-null">NULL</span>';
    if (typeof value === 'object') return esc(JSON.stringify(value));
    return esc(value);
  }

  function grid(columns, rows) {
    var names = (columns || []).map(function (c) {
      return c && typeof c === 'object' ? c.name : String(c);
    });
    if (!names.length && rows && rows.length && rows[0] && typeof rows[0] === 'object' && !Array.isArray(rows[0])) {
      names = Object.keys(rows[0]);
    }
    if (!names.length) return '<p class="ch-empty">No columns.</p>';
    var html = ['<div class="ch-scroll"><table class="ch-table"><thead><tr>'];
    names.forEach(function (name) {
      var typed = (columns || []).filter(function (c) { return c && c.name === name; })[0];
      html.push('<th>' + esc(name) +
        (typed && typed.type ? '<span class="ch-type">' + esc(typed.type) + '</span>' : '') +
        '</th>');
    });
    html.push('</tr></thead><tbody>');
    (rows || []).forEach(function (row) {
      html.push('<tr>');
      names.forEach(function (name) {
        var value = row && typeof row === 'object' ? row[name] : null;
        html.push('<td>' + cell(value) + '</td>');
      });
      html.push('</tr>');
    });
    html.push('</tbody></table></div>');
    if (!rows || !rows.length) {
      html.push('<p class="ch-empty">The engine returned no rows.</p>');
    }
    return html.join('');
  }

  // -- tabs -----------------------------------------------------------------

  function activate(tab) {
    root.setAttribute('data-ch-tab', tab);
    Array.prototype.forEach.call(root.querySelectorAll('.ch-tab'), function (button) {
      var on = button.getAttribute('data-ch-tab') === tab;
      button.classList.toggle('active', on);
      button.setAttribute('aria-selected', on ? 'true' : 'false');
    });
    Array.prototype.forEach.call(root.querySelectorAll('.ch-panel'), function (panel) {
      panel.hidden = panel.getAttribute('data-ch-panel') !== tab;
    });
    load(tab);
  }

  var loaded = {};
  function load(tab) {
    if (loaded[tab]) return;
    loaded[tab] = true;
    try {
      if (tab === 'catalog') loadCatalog();
      else if (tab === 'history') loadHistory();
      else if (tab === 'parts') loadParts();
      else if (tab === 'views') loadViews();
      else if (tab === 'operations') loadCluster();
    } catch (_) { /* the panel reports its own errors */ }
  }

  Array.prototype.forEach.call(root.querySelectorAll('.ch-tab'), function (button) {
    button.addEventListener('click', function () {
      activate(button.getAttribute('data-ch-tab'));
    });
  });

  // -- catalog --------------------------------------------------------------

  async function loadCatalog() {
    var database = (el('ch-catalog-db').value || '').trim();
    var databasesEl = el('ch-catalog-databases');
    status('ch-catalog-status', 'Reading system.databases…');
    try {
      var rows = await getJson(withDatabase('/v1/ch/catalog/databases', database));
      var html = ['<h3>Databases</h3>'];
      if (!rows.length) {
        html.push('<p class="ch-empty">No databases hold objects in this namespace. Type a database name above to inspect it.</p>');
      } else {
        html.push(grid(
          [{ name: 'name' }, { name: 'engine' }, { name: 'tables', type: 'UInt64' }, { name: 'bytes', type: 'UInt64' }],
          rows.map(function (r) {
            return { name: r.name, engine: r.engine, tables: r.tables, bytes: r.bytes };
          })
        ));
      }
      databasesEl.innerHTML = html.join('');
      Array.prototype.forEach.call(databasesEl.querySelectorAll('tbody tr'), function (tr, index) {
        tr.className = 'ch-clickable';
        tr.addEventListener('click', function () {
          var row = rows[index];
          if (row && row.name) {
            el('ch-catalog-db').value = row.name;
            loadTables(row.name);
          }
        });
      });
      status('ch-catalog-status', rows.length + ' database row(s) from system.databases.');
    } catch (error) {
      databasesEl.innerHTML = '';
      status('ch-catalog-status', error.message, 'err');
    }
  }

  async function loadTables(database) {
    var tablesEl = el('ch-catalog-tables');
    var detailEl = el('ch-catalog-detail');
    detailEl.innerHTML = '';
    status('ch-catalog-status', 'Reading system.tables for ' + database + '…');
    try {
      var rows = await getJson('/v1/ch/catalog/tables?database=' + encodeURIComponent(database));
      if (!rows.length) {
        tablesEl.innerHTML = '<h3>Tables</h3><p class="ch-empty">No tables exist in ' + esc(database) + '.</p>';
        status('ch-catalog-status', 'Database ' + database + ' is empty.');
        return;
      }
      tablesEl.innerHTML = '<h3>Tables in ' + esc(database) + '</h3>' + grid(
        [{ name: 'name' }, { name: 'engine' }, { name: 'total_rows', type: 'UInt64' }, { name: 'parts', type: 'UInt64' }],
        rows.map(function (r) {
          return { name: r.name, engine: r.engine, total_rows: r.total_rows, parts: r.parts };
        })
      );
      Array.prototype.forEach.call(tablesEl.querySelectorAll('tbody tr'), function (tr, index) {
        tr.className = 'ch-clickable';
        tr.addEventListener('click', function () {
          var row = rows[index];
          if (row && row.name) loadTable(database, row.name);
        });
      });
      status('ch-catalog-status', rows.length + ' table row(s) from system.tables.');
    } catch (error) {
      tablesEl.innerHTML = '';
      status('ch-catalog-status', error.message, 'err');
    }
  }

  async function loadTable(database, table) {
    var detailEl = el('ch-catalog-detail');
    status('ch-catalog-status', 'Reading columns of ' + database + '.' + table + '…');
    try {
      var value = await getJson('/v1/ch/catalog/table?database=' + encodeURIComponent(database) +
        '&table=' + encodeURIComponent(table));
      var html = ['<h3>' + esc(database) + '.' + esc(table) + '</h3>'];
      if (value.descriptor && value.descriptor.create_table_query) {
        html.push('<pre class="ch-code">' + esc(value.descriptor.create_table_query) + '</pre>');
      }
      html.push(grid(
        [{ name: 'name' }, { name: 'type' }, { name: 'position', type: 'UInt64' }, { name: 'default_kind' }],
        (value.columns || []).map(function (c) {
          return { name: c.name, type: c.type, position: c.position, default_kind: c.default_kind };
        })
      ));
      detailEl.innerHTML = html.join('');
      status('ch-catalog-status', (value.columns || []).length + ' column(s) from system.columns.');
    } catch (error) {
      detailEl.innerHTML = '';
      status('ch-catalog-status', error.message, 'err');
    }
  }

  el('ch-catalog-load').addEventListener('click', function () {
    var database = (el('ch-catalog-db').value || '').trim();
    loadCatalog();
    if (database) loadTables(database);
  });

  // -- editor ---------------------------------------------------------------

  var KEYWORDS = ('SELECT FROM WHERE GROUP BY ORDER LIMIT OFFSET INSERT INTO VALUES ' +
    'CREATE TABLE DATABASE DROP ALTER UPDATE DELETE JOIN LEFT RIGHT INNER OUTER ON AS ' +
    'AND OR NOT NULL IS IN LIKE BETWEEN HAVING DISTINCT EXPLAIN DESCRIBE SHOW ' +
    'PARTITION DETACH ATTACH DROP SETTINGS UNION ALL ASC DESC').split(/\s+/);

  function highlight(sql) {
    var pattern = /(\/\*[\s\S]*?\*\/|--[^\n]*|'(?:[^'\\]|\\.)*'|`[^`]*`|\b\d+(?:\.\d+)?\b|[A-Za-z_][A-Za-z0-9_]*|\s+|.)/g;
    var parts = String(sql || '').match(pattern) || [];
    return parts.map(function (token) {
      if (/^\s+$/.test(token)) return esc(token);
      if (token.indexOf('--') === 0 || token.indexOf('/*') === 0) return '<span class="ch-c-comment">' + esc(token) + '</span>';
      if (/^'/.test(token)) return '<span class="ch-c-string">' + esc(token) + '</span>';
      if (/^`/.test(token)) return '<span class="ch-c-ident">' + esc(token) + '</span>';
      if (/^\d/.test(token)) return '<span class="ch-c-number">' + esc(token) + '</span>';
      if (KEYWORDS.indexOf(token.toUpperCase()) !== -1) return '<span class="ch-c-keyword">' + esc(token) + '</span>';
      return esc(token);
    }).join('');
  }

  var editor = el('ch-editor-sql');
  var highlightEl = el('ch-editor-highlight');
  function repaint() {
    highlightEl.innerHTML = highlight(editor.value);
  }
  editor.addEventListener('input', repaint);
  repaint();

  function editorDatabase() {
    return (el('ch-editor-db').value || '').trim();
  }

  function renderEditorReply(reply) {
    if (!reply) return '<p class="ch-empty">The engine returned no reply.</p>';
    if (reply.kind === 'ok') {
      return '<p class="ch-ok">Statement completed in ' + esc(reply.elapsed_ms) + ' ms (no rows).</p>';
    }
    if (reply.kind === 'batch') {
      return (reply.statements || []).map(function (part, index) {
        return '<div class="ch-batch"><h4>Statement ' + (index + 1) + '</h4>' +
          renderEditorReply(part) + '</div>';
      }).join('');
    }
    if (reply.kind === 'rows') {
      return '<p class="ch-muted">' + esc(reply.rows_count) + ' row(s) in ' +
        esc(reply.elapsed_ms) + ' ms.</p>' + grid(reply.columns, reply.rows);
    }
    return '<pre class="ch-code">' + esc(JSON.stringify(reply)) + '</pre>';
  }

  async function runEditor() {
    var sql = (editor.value || '').trim();
    if (!sql) {
      status('ch-editor-status', 'Enter a statement first.', 'err');
      return;
    }
    status('ch-editor-status', 'Running through the ClickHouse handler…');
    try {
      var reply = await postJson(withDatabase('/v1/ch/query', editorDatabase()), { sql: sql });
      el('ch-editor-result').innerHTML = renderEditorReply(reply);
      status('ch-editor-status', 'Statement executed on the real engine.');
    } catch (error) {
      el('ch-editor-result').innerHTML = '';
      status('ch-editor-status', error.message, 'err');
    }
  }

  el('ch-editor-run').addEventListener('click', runEditor);
  editor.addEventListener('keydown', function (event) {
    if ((event.metaKey || event.ctrlKey) && event.key === 'Enter') {
      event.preventDefault();
      runEditor();
    }
  });

  el('ch-editor-plan').addEventListener('click', async function () {
    var sql = (editor.value || '').trim();
    if (!sql) {
      status('ch-editor-status', 'Enter a statement to explain.', 'err');
      return;
    }
    status('ch-editor-status', 'Running EXPLAIN through the handler…');
    try {
      var rows = await postJson(withDatabase('/v1/ch/explain', editorDatabase()), { sql: sql });
      el('ch-editor-result').innerHTML = grid(rows.columns, rows.rows);
      status('ch-editor-status', 'Plan rendered by the engine.');
    } catch (error) {
      el('ch-editor-result').innerHTML = '';
      status('ch-editor-status', error.message, 'err');
    }
  });

  el('ch-editor-complete').addEventListener('click', async function () {
    var sql = editor.value || '';
    var prefixMatch = sql.slice(0, editor.selectionStart || sql.length).match(/[A-Za-z0-9_]*$/);
    var prefix = prefixMatch ? prefixMatch[0] : '';
    if (!prefix) {
      status('ch-editor-status', 'Completion needs a non-empty prefix at the cursor.', 'err');
      return;
    }
    status('ch-editor-status', 'Reading real schema for completion…');
    var list = el('ch-editor-completions');
    try {
      var path = '/v1/ch/completion?prefix=' + encodeURIComponent(prefix);
      if (editorDatabase()) path += '&database=' + encodeURIComponent(editorDatabase());
      var candidates = await getJson(path);
      if (!candidates.length) {
        list.hidden = true;
        status('ch-editor-status', 'No schema object matches "' + prefix + '".', 'err');
        return;
      }
      list.hidden = false;
      list.innerHTML = candidates.map(function (candidate) {
        return '<button type="button" class="ch-completion" data-text="' +
          esc(candidate.text) + '">' + esc(candidate.text) +
          '<span class="ch-type">' + esc(candidate.kind) +
          (candidate.detail ? ' · ' + esc(candidate.detail) : '') + '</span></button>';
      }).join('');
      Array.prototype.forEach.call(list.querySelectorAll('.ch-completion'), function (button) {
        button.addEventListener('click', function () {
          var text = button.getAttribute('data-text');
          var start = editor.selectionStart;
          var before = sql.slice(0, start - prefix.length) + text;
          editor.value = before + sql.slice(start);
          editor.selectionStart = editor.selectionEnd = before.length;
          repaint();
          list.hidden = true;
          editor.focus();
        });
      });
      status('ch-editor-status', candidates.length + ' real candidate(s) for "' + prefix + '".');
    } catch (error) {
      list.hidden = true;
      status('ch-editor-status', error.message, 'err');
    }
  });

  // -- history --------------------------------------------------------------

  async function loadHistory() {
    var database = (el('ch-history-db').value || '').trim();
    var limit = (el('ch-history-limit').value || '').trim();
    var path = '/v1/ch/history';
    var params = [];
    if (database) params.push('database=' + encodeURIComponent(database));
    if (limit) params.push('limit=' + encodeURIComponent(limit));
    if (params.length) path += '?' + params.join('&');
    status('ch-history-status', 'Reading system.query_log for this login…');
    try {
      var rows = await getJson(path);
      var listEl = el('ch-history-list');
      el('ch-history-detail').innerHTML = '';
      if (!rows.length) {
        listEl.innerHTML = '<p class="ch-empty">No statements recorded for this login yet.</p>';
        status('ch-history-status', 'History is empty.');
        return;
      }
      listEl.innerHTML = grid(
        [{ name: 'event_time' }, { name: 'query_id' }, { name: 'type' }, { name: 'query_duration_ms', type: 'UInt64' }, { name: 'read_rows', type: 'UInt64' }, { name: 'exception_code', type: 'Int32' }],
        rows.map(function (r) {
          return {
            event_time: r.event_time,
            query_id: r.query_id,
            type: r.type,
            query_duration_ms: r.query_duration_ms,
            read_rows: r.read_rows,
            exception_code: r.exception_code,
          };
        })
      );
      Array.prototype.forEach.call(listEl.querySelectorAll('tbody tr'), function (tr, index) {
        tr.className = 'ch-clickable';
        tr.addEventListener('click', function () {
          var row = rows[index];
          if (row && row.query_id) loadHistoryEntry(row.query_id, database);
        });
      });
      status('ch-history-status', rows.length + ' recorded statement(s) from system.query_log.');
    } catch (error) {
      el('ch-history-list').innerHTML = '';
      status('ch-history-status', error.message, 'err');
    }
  }

  async function loadHistoryEntry(queryId, database) {
    var detailEl = el('ch-history-detail');
    status('ch-history-status', 'Reading entry ' + queryId + '…');
    try {
      var value = await getJson(withDatabase('/v1/ch/history/' + encodeURIComponent(queryId), database));
      detailEl.innerHTML = '<h3>Entry ' + esc(queryId) + '</h3><pre class="ch-code">' +
        esc(JSON.stringify(value.entry, null, 2)) + '</pre>';
      status('ch-history-status', 'Entry and profile read from system.query_log.');
    } catch (error) {
      detailEl.innerHTML = '';
      status('ch-history-status', error.message, 'err');
    }
  }

  el('ch-history-load').addEventListener('click', loadHistory);

  // -- browse ---------------------------------------------------------------

  var browseColumns = [];
  var browseOffset = 0;

  function browseNames() {
    return {
      database: (el('ch-browse-db').value || '').trim(),
      table: (el('ch-browse-table').value || '').trim(),
    };
  }

  function selectedBrowseColumns() {
    var checks = el('ch-browse-columns').querySelectorAll('input[type=checkbox]');
    var chosen = [];
    Array.prototype.forEach.call(checks, function (box) {
      if (box.checked) chosen.push(box.value);
    });
    return chosen;
  }

  function filterRowHtml(index) {
    var options = browseColumns.map(function (c) {
      return '<option value="' + esc(c.name) + '">' + esc(c.name) + '</option>';
    }).join('');
    return '<div class="ch-filter" data-filter="' + index + '">' +
      '<select class="ch-filter-column">' + options + '</select>' +
      '<select class="ch-filter-op">' +
      ['eq', 'ne', 'gt', 'gte', 'lt', 'lte', 'like'].map(function (op) {
        return '<option value="' + op + '">' + op + '</option>';
      }).join('') +
      '</select>' +
      '<input class="ch-filter-value" type="text" placeholder="value" autocomplete="off">' +
      '<button type="button" class="ch-filter-remove secondary">Remove</button>' +
      '</div>';
  }

  function addFilter() {
    var host = el('ch-browse-filters');
    var index = host.querySelectorAll('.ch-filter').length;
    host.insertAdjacentHTML('beforeend', filterRowHtml(index));
    var row = host.lastElementChild;
    row.querySelector('.ch-filter-remove').addEventListener('click', function () {
      row.remove();
    });
  }

  function collectFilters() {
    var filters = [];
    Array.prototype.forEach.call(el('ch-browse-filters').querySelectorAll('.ch-filter'), function (row) {
      var column = row.querySelector('.ch-filter-column').value;
      var op = row.querySelector('.ch-filter-op').value;
      var raw = row.querySelector('.ch-filter-value').value;
      if (!column) return;
      filters.push({ column: column, op: op, value: raw });
    });
    return filters;
  }

  function sortState() {
    var column = el('ch-browse-sort').value;
    if (!column) return null;
    return { column: column, direction: el('ch-browse-direction').value || 'asc' };
  }

  function pageSize() {
    var value = parseInt(el('ch-browse-page-size').value, 10);
    return isNaN(value) || value < 1 ? null : value;
  }

  async function loadBrowseColumns() {
    var names = browseNames();
    if (!names.database || !names.table) {
      status('ch-browse-status', 'Database and table are required.', 'err');
      return;
    }
    status('ch-browse-status', 'Reading columns of ' + names.database + '.' + names.table + '…');
    try {
      var value = await getJson('/v1/ch/catalog/table?database=' + encodeURIComponent(names.database) +
        '&table=' + encodeURIComponent(names.table));
      browseColumns = value.columns || [];
      browseOffset = 0;
      el('ch-browse-columns').innerHTML = '<h3>Columns</h3>' +
        browseColumns.map(function (c) {
          return '<label class="ch-col"><input type="checkbox" value="' + esc(c.name) + '" checked> ' +
            esc(c.name) + ' <span class="ch-type">' + esc(c.type) + '</span></label>';
        }).join('');
      el('ch-browse-sort').innerHTML = browseColumns.map(function (c) {
        return '<option value="' + esc(c.name) + '">' + esc(c.name) + '</option>';
      }).join('');
      el('ch-browse-filters').innerHTML = '';
      status('ch-browse-status', browseColumns.length + ' column(s); choose a page and read.');
    } catch (error) {
      el('ch-browse-columns').innerHTML = '';
      status('ch-browse-status', error.message, 'err');
    }
  }

  async function readPage(offset) {
    var names = browseNames();
    if (!names.database || !names.table) {
      status('ch-browse-status', 'Database and table are required.', 'err');
      return;
    }
    var request = {
      database: names.database,
      table: names.table,
      columns: selectedBrowseColumns(),
      filters: collectFilters(),
      sort: sortState(),
      page_size: pageSize(),
      page_offset: offset,
    };
    status('ch-browse-status', 'Reading one bounded page…');
    try {
      var page = await postJson('/v1/ch/browse', request);
      browseOffset = page.page_offset || 0;
      el('ch-browse-result').innerHTML =
        '<p class="ch-muted">Offset ' + esc(page.page_offset) + ' · page size ' +
        esc(page.page_size) + ' · ' + esc(page.rows_count) + ' row(s).</p>' +
        '<pre class="ch-code">' + esc(page.sql) + '</pre>' +
        grid(page.columns, page.rows);
      status('ch-browse-status', 'Page read through the SQL handler.');
    } catch (error) {
      el('ch-browse-result').innerHTML = '';
      status('ch-browse-status', error.message, 'err');
    }
  }

  el('ch-browse-load').addEventListener('click', loadBrowseColumns);
  el('ch-browse-add-filter').addEventListener('click', addFilter);
  el('ch-browse-page').addEventListener('click', function () {
    readPage(0);
  });
  el('ch-browse-prev').addEventListener('click', function () {
    var size = pageSize() || 100;
    readPage(Math.max(0, browseOffset - size));
  });
  el('ch-browse-next').addEventListener('click', function () {
    var size = pageSize() || 100;
    readPage(browseOffset + size);
  });

  el('ch-browse-insert-run').addEventListener('click', async function () {
    var names = browseNames();
    var raw = (el('ch-browse-insert').value || '').trim();
    if (!names.database || !names.table) {
      status('ch-browse-insert-status', 'Database and table are required.', 'err');
      return;
    }
    if (!raw) {
      status('ch-browse-insert-status', 'Enter one JSON object per line.', 'err');
      return;
    }
    var objRows = [];
    var lines = raw.split(/\n/);
    for (var i = 0; i < lines.length; i += 1) {
      var line = lines[i].trim();
      if (!line) continue;
      try {
        objRows.push(JSON.parse(line));
      } catch (error) {
        status('ch-browse-insert-status', 'Line ' + (i + 1) + ' is not valid JSON: ' + error.message, 'err');
        return;
      }
    }
    var columns = [];
    objRows.forEach(function (row) {
      Object.keys(row).forEach(function (key) {
        if (columns.indexOf(key) === -1) columns.push(key);
      });
    });
    if (!columns.length) {
      status('ch-browse-insert-status', 'No columns were found in the rows.', 'err');
      return;
    }
    var values = objRows.map(function (row) {
      return columns.map(function (column) {
        return row[column] === undefined ? null : row[column];
      });
    });
    status('ch-browse-insert-status', 'Sending one bounded INSERT…');
    try {
      var outcome = await postJson('/v1/ch/insert', {
        database: names.database,
        table: names.table,
        columns: columns,
        values: values,
      });
      status('ch-browse-insert-status', outcome.inserted_rows + ' row(s) inserted in ' +
        outcome.elapsed_ms + ' ms.');
      readPage(browseOffset);
    } catch (error) {
      status('ch-browse-insert-status', error.message, 'err');
    }
  });

  el('ch-browse-export').addEventListener('click', async function () {
    var names = browseNames();
    if (!names.database || !names.table) {
      status('ch-browse-export-status', 'Database and table are required.', 'err');
      return;
    }
    var limitRaw = (el('ch-browse-export-limit').value || '').trim();
    var limit = limitRaw ? parseInt(limitRaw, 10) : null;
    status('ch-browse-export-status', 'Rendering the export…');
    try {
      var response = await fetch('/v1/ch/export', {
        method: 'POST',
        credentials: 'same-origin',
        headers: csrfHeaders(),
        body: JSON.stringify({
          database: names.database,
          table: names.table,
          columns: selectedBrowseColumns(),
          filters: collectFilters(),
          sort: sortState(),
          format: el('ch-browse-export-format').value,
          limit: limit,
        }),
      });
      if (!response.ok) {
        var body = await response.json().catch(function () { return null; });
        throw new Error(errorText(body, response.status));
      }
      var blob = await response.blob();
      var disposition = response.headers.get('Content-Disposition') || '';
      var match = disposition.match(/filename="([^"]+)"/);
      var filename = match ? match[1] : 'export';
      var url = URL.createObjectURL(blob);
      var link = document.createElement('a');
      link.href = url;
      link.download = filename;
      document.body.appendChild(link);
      link.click();
      link.remove();
      URL.revokeObjectURL(url);
      status('ch-browse-export-status', 'Export downloaded (' + Math.round(blob.size / 1024) + ' KiB).');
    } catch (error) {
      status('ch-browse-export-status', error.message, 'err');
    }
  });

  // -- parts ----------------------------------------------------------------

  async function loadParts() {
    var database = (el('ch-parts-db').value || '').trim();
    var table = (el('ch-parts-table').value || '').trim();
    if (!database || !table) {
      status('ch-parts-status', 'Database and table are required.', 'err');
      return;
    }
    status('ch-parts-status', 'Reading system.parts and system.data_skipping_indices…');
    try {
      var value = await getJson('/v1/ch/parts?database=' + encodeURIComponent(database) +
        '&table=' + encodeURIComponent(table));
      var partitions = value.partitions || [];
      el('ch-parts-partitions').innerHTML = '<h3>Partitions</h3>' + grid(
        [{ name: 'partition_id' }, { name: 'rows', type: 'UInt64' }, { name: 'bytes_on_disk', type: 'UInt64' }, { name: 'parts', type: 'UInt64' }, { name: 'active_parts', type: 'UInt64' }],
        partitions
      ) + partitions.map(function (p) {
        return '<div class="ch-partition-actions" data-partition="' + esc(p.partition_id) + '">' +
          '<span class="ch-muted">Partition ' + esc(p.partition_id) + '</span>' +
          ['detach', 'attach', 'drop'].map(function (action) {
            return '<button type="button" class="secondary ch-part-action" data-action="' +
              action + '" data-partition="' + esc(p.partition_id) + '">' + action + '</button>';
          }).join('') + '</div>';
      }).join('');
      Array.prototype.forEach.call(el('ch-parts-partitions').querySelectorAll('.ch-part-action'), function (button) {
        button.addEventListener('click', function () {
          var action = button.getAttribute('data-action');
          var partition = button.getAttribute('data-partition');
          if (!window.confirm(action + ' partition ' + partition + ' of ' + database + '.' + table + '?')) return;
          runPartAction(database, table, action, partition);
        });
      });

      el('ch-parts-parts').innerHTML = '<h3>Parts</h3>' + grid(
        [{ name: 'part_name' }, { name: 'partition_id' }, { name: 'level', type: 'UInt64' }, { name: 'rows', type: 'UInt64' }, { name: 'bytes_on_disk', type: 'UInt64' }, { name: 'active', type: 'UInt32' }],
        (value.parts || []).map(function (p) {
          return p;
        })
      );

      var indexes = value.indexes || [];
      var indexHtml = '<h3>Skipping indexes</h3>';
      if (!indexes.length) {
        indexHtml += '<p class="ch-empty">No data-skipping indexes on this table.</p>';
      } else {
        indexHtml += grid(
          [{ name: 'name' }, { name: 'type' }, { name: 'column' }, { name: 'granularity', type: 'UInt64' }],
          indexes
        );
      }
      if (value.index_note) {
        indexHtml += '<p class="ch-hint">' + esc(value.index_note) + '</p>';
      }
      el('ch-parts-indexes').innerHTML = indexHtml;
      status('ch-parts-status', partitions.length + ' partition(s), ' + (value.parts || []).length + ' part(s).');
    } catch (error) {
      el('ch-parts-partitions').innerHTML = '';
      el('ch-parts-parts').innerHTML = '';
      el('ch-parts-indexes').innerHTML = '';
      status('ch-parts-status', error.message, 'err');
    }
  }

  async function runPartAction(database, table, action, partition) {
    status('ch-parts-status', 'Running ' + action.toUpperCase() + ' PARTITION through the SQL gate…');
    try {
      var outcome = await postJson('/v1/ch/parts/action', {
        database: database,
        table: table,
        action: action,
        partition_id: partition,
      });
      status('ch-parts-status', outcome.action + ' on partition ' + outcome.partition_id +
        ' completed in ' + outcome.elapsed_ms + ' ms.');
      loadParts();
    } catch (error) {
      status('ch-parts-status', error.message, 'err');
    }
  }

  el('ch-parts-load').addEventListener('click', loadParts);

  // -- views and dictionaries -----------------------------------------------

  function viewsDatabase() {
    return (el('ch-views-db').value || '').trim();
  }

  async function loadViews() {
    var database = viewsDatabase();
    status('ch-views-status', 'Reading system.tables, system.dictionaries and system.view_refreshes…');
    try {
      var views = await getJson(withDatabase('/v1/ch/views', database));
      var dicts = await getJson(withDatabase('/v1/ch/dictionaries', database));

      var viewRows = views.views || [];
      var viewsEl = el('ch-views-views');
      viewsEl.innerHTML = '<h3>Views</h3>' + grid(
        [{ name: 'database' }, { name: 'name' }, { name: 'engine' }, { name: 'create_table_query' }],
        viewRows
      ) + viewRows.map(function (v) {
        return '<div class="ch-row"><span class="ch-muted">' + esc(v.database) + '.' + esc(v.name) + '</span>' +
          '<button type="button" class="secondary ch-view-action" data-kind="view" data-database="' +
          esc(v.database) + '" data-name="' + esc(v.name) + '" data-action="drop">drop</button></div>';
      }).join('');
      if (views.create_note) {
        viewsEl.insertAdjacentHTML('beforeend', '<p class="ch-hint">' + esc(views.create_note) + '</p>');
      }

      el('ch-views-refreshes').innerHTML = '<h3>Refreshable materialized views</h3>' + grid(
        [{ name: 'database' }, { name: 'view' }, { name: 'status' }, { name: 'refresh_seconds', type: 'UInt64' }, { name: 'last_success_time' }, { name: 'last_exception' }],
        views.refreshes || []
      );

      var dictRows = dicts.dictionaries || [];
      var dictsEl = el('ch-views-dictionaries');
      dictsEl.innerHTML = '<h3>Dictionaries</h3>' + grid(
        [{ name: 'database' }, { name: 'name' }, { name: 'status' }, { name: 'layout' }, { name: 'key_names' }, { name: 'element_count', type: 'UInt64' }, { name: 'last_exception' }],
        dictRows
      ) + dictRows.map(function (d) {
        return '<div class="ch-row"><span class="ch-muted">' + esc(d.database) + '.' + esc(d.name) + '</span>' +
          (dicts.actions || []).map(function (action) {
            return '<button type="button" class="secondary ch-view-action" data-kind="dictionary" data-database="' +
              esc(d.database) + '" data-name="' + esc(d.name) + '" data-action="' + esc(action) + '">' +
              esc(action) + '</button>';
          }).join('') + '</div>';
      }).join('');
      if (dicts.create_note) {
        dictsEl.insertAdjacentHTML('beforeend', '<p class="ch-hint">' + esc(dicts.create_note) + '</p>');
      }

      Array.prototype.forEach.call(root.querySelectorAll('.ch-view-action'), function (button) {
        button.addEventListener('click', function () {
          var kind = button.getAttribute('data-kind');
          var action = button.getAttribute('data-action');
          var databaseName = button.getAttribute('data-database');
          var name = button.getAttribute('data-name');
          if (!window.confirm(action + ' ' + kind + ' ' + databaseName + '.' + name + '?')) return;
          runObjectAction(kind, action, databaseName, name);
        });
      });
      status('ch-views-status', viewRows.length + ' view(s), ' +
        (views.refreshes || []).length + ' refresh row(s), ' + dictRows.length + ' dictionary(ies).');
    } catch (error) {
      el('ch-views-views').innerHTML = '';
      el('ch-views-refreshes').innerHTML = '';
      el('ch-views-dictionaries').innerHTML = '';
      status('ch-views-status', error.message, 'err');
    }
  }

  async function runObjectAction(kind, action, databaseName, name) {
    status('ch-views-status', 'Running ' + action + ' ' + kind + ' through the SQL gate…');
    try {
      var outcome = await postJson(withDatabase('/v1/ch/objects/action', viewsDatabase()), {
        database: databaseName,
        name: name,
        kind: kind,
        action: action,
      });
      status('ch-views-status', outcome.action + ' ' + outcome.kind + ' ' + outcome.database +
        '.' + outcome.name + ' completed in ' + outcome.elapsed_ms + ' ms.');
      loadViews();
    } catch (error) {
      status('ch-views-status', error.message, 'err');
    }
  }

  el('ch-views-load').addEventListener('click', loadViews);

  // -- operations -----------------------------------------------------------

  function opsDatabase() {
    return (el('ch-ops-db').value || '').trim();
  }

  function opsLimitPath(path) {
    var value = (el('ch-ops-limit').value || '').trim();
    var params = [];
    if (opsDatabase()) params.push('database=' + encodeURIComponent(opsDatabase()));
    if (value) params.push('limit=' + encodeURIComponent(value));
    return params.length ? path + '?' + params.join('&') : path;
  }

  async function loadCluster() {
    status('ch-ops-status', 'Reading system.clusters, system.replicas and the replication queues…');
    try {
      var value = await getJson(opsLimitPath('/v1/ch/operations/cluster'));
      el('ch-ops-health').innerHTML = '<h3>Health</h3><p class="ch-' +
        (value.health === 'ok' || value.health === 'no_replicas' ? 'ok' : 'err') + '">' +
        esc(value.health) + '</p>' + grid(
          [{ name: 'database' }, { name: 'table' }, { name: 'replica_name' }, { name: 'state' }, { name: 'queue_size', type: 'UInt64' }, { name: 'absolute_delay', type: 'Float64' }],
          value.replica_health || []
        );
      el('ch-ops-clusters').innerHTML = '<h3>Clusters</h3>' + grid(null, value.clusters || []);
      el('ch-ops-replicas').innerHTML = '<h3>Replicas</h3>' + grid(null, value.replicas || []);
      el('ch-ops-queues').innerHTML = '<h3>Replication queue</h3>' + grid(null, value.replication_queue || []) +
        '<h3>Distributed DDL queue</h3>' + grid(null, value.distributed_ddl_queue || []);
      status('ch-ops-status', (value.clusters || []).length + ' cluster row(s), ' +
        (value.replicas || []).length + ' replica row(s), health ' + value.health + '.');
    } catch (error) {
      el('ch-ops-health').innerHTML = '';
      el('ch-ops-clusters').innerHTML = '';
      el('ch-ops-replicas').innerHTML = '';
      el('ch-ops-queues').innerHTML = '';
      status('ch-ops-status', error.message, 'err');
    }
  }

  async function loadActivity() {
    status('ch-ops-status', 'Reading system.merges, system.mutations, system.processes and system.metrics…');
    try {
      var value = await getJson(opsLimitPath('/v1/ch/operations/activity'));
      el('ch-ops-merges').innerHTML = '<h3>Merges</h3>' + grid(null, value.merges || []);
      el('ch-ops-mutations').innerHTML = '<h3>Mutations</h3>' + grid(null, value.mutations || []);
      var processes = value.processes || [];
      el('ch-ops-processes').innerHTML = '<h3>Running statements</h3>' + grid(
        [{ name: 'query_id' }, { name: 'user' }, { name: 'tenant' }, { name: 'elapsed', type: 'Float64' }, { name: 'memory_usage', type: 'UInt64' }, { name: 'query' }],
        processes
      ) + processes.map(function (p) {
        if ((value.cancellable || []).indexOf(p.query_id) === -1) return '';
        return '<div class="ch-row"><span class="ch-muted">' + esc(p.query_id) + '</span>' +
          '<button type="button" class="secondary ch-ops-cancel" data-query="' + esc(p.query_id) +
          '">cancel</button></div>';
      }).join('');
      Array.prototype.forEach.call(el('ch-ops-processes').querySelectorAll('.ch-ops-cancel'), function (button) {
        button.addEventListener('click', function () {
          var queryId = button.getAttribute('data-query');
          if (!window.confirm('Cancel statement ' + queryId + '?')) return;
          cancelQuery(queryId);
        });
      });
      el('ch-ops-metrics').innerHTML = '<h3>Resources</h3><p class="ch-muted">' +
        esc((value.totals || {}).processes) + ' running · ' +
        esc((value.totals || {}).read_rows) + ' read rows · ' +
        esc((value.totals || {}).read_bytes) + ' read bytes · ' +
        esc((value.totals || {}).memory_usage) + ' bytes in use (' +
        esc((value.totals || {}).scope) + ')</p>' + grid(null, value.metrics || []);
      status('ch-ops-status', (value.merges || []).length + ' merge(s), ' +
        (value.mutations || []).length + ' mutation(s), ' + processes.length + ' running statement(s).');
    } catch (error) {
      el('ch-ops-merges').innerHTML = '';
      el('ch-ops-mutations').innerHTML = '';
      el('ch-ops-processes').innerHTML = '';
      el('ch-ops-metrics').innerHTML = '';
      status('ch-ops-status', error.message, 'err');
    }
  }

  async function cancelQuery(queryId) {
    status('ch-ops-status', 'Cancelling ' + queryId + '…');
    try {
      var outcome = await postJson(withDatabase('/v1/ch/operations/cancel', opsDatabase()), {
        query_id: queryId,
      });
      status('ch-ops-status', 'Cancel set on ' + outcome.query_id + ' (' + outcome.user + ').');
      loadActivity();
    } catch (error) {
      status('ch-ops-status', error.message, 'err');
    }
  }

  async function loadPermissions() {
    status('ch-ops-status', 'Reading the caller\'s 014 rights and tenancy role…');
    try {
      var value = await getJson(withDatabase('/v1/ch/permissions', opsDatabase()));
      var session = value.session || {};
      var role = value.tenancy_role;
      el('ch-ops-permissions').innerHTML = '<h3>Permissions</h3>' +
        '<p class="ch-muted">login ' + esc(value.login) + ' · source ' + esc(value.grant_source) + '</p>' +
        grid(
          [{ name: 'right' }, { name: 'value' }],
          Object.keys(session).map(function (key) {
            return { right: key, value: JSON.stringify(session[key]) };
          })
        ) +
        '<h3>Tenancy role</h3>' +
        (role ? grid(null, [role]) : '<p class="ch-empty">No tenancy role is recorded for this login.</p>') +
        '<h3>Settings</h3>' + grid(
          [{ name: 'name' }, { name: 'value' }, { name: 'description' }],
          value.settings || []
        ) +
        '<p class="ch-hint">' + esc(value.grant_note) + '</p>';
      status('ch-ops-status', 'Rights read from the session; ' +
        (value.settings || []).length + ' declared setting(s).');
    } catch (error) {
      el('ch-ops-permissions').innerHTML = '';
      status('ch-ops-status', error.message, 'err');
    }
  }

  async function loadSystemTable() {
    var table = (el('ch-ops-system-table').value || '').trim();
    if (!table) {
      status('ch-ops-system-status', 'Enter a system table name first.', 'err');
      return;
    }
    status('ch-ops-system-status', 'Reading system.' + table + '…');
    var params = [];
    if (opsDatabase()) params.push('database=' + encodeURIComponent(opsDatabase()));
    var limit = (el('ch-ops-limit').value || '').trim();
    if (limit) params.push('limit=' + encodeURIComponent(limit));
    params.push('table=' + encodeURIComponent(table));
    try {
      var value = await getJson('/v1/ch/system?' + params.join('&'));
      el('ch-ops-system').innerHTML = grid(value.columns, value.rows || []) +
        (value.truncated ? '<p class="ch-hint">' + esc(value.truncation_note) + '</p>' : '');
      status('ch-ops-system-status', value.row_count + ' row(s) from system.' + value.table +
        (value.truncated ? ' (page limit reached)' : '') + '.');
    } catch (error) {
      el('ch-ops-system').innerHTML = '';
      status('ch-ops-system-status', error.message, 'err');
    }
  }

  el('ch-ops-cluster').addEventListener('click', loadCluster);
  el('ch-ops-activity').addEventListener('click', loadActivity);
  el('ch-ops-permissions').addEventListener('click', loadPermissions);
  el('ch-ops-system-load').addEventListener('click', loadSystemTable);

  // Start on the catalog tab, which the shell already rendered as active.
  loadCatalog();
})();
