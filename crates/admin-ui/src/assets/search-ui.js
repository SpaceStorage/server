/* Search-console renderers — 023 T207/T210–T213.
   Everything here reads a route the OpenSearch handler already serves, through
   the same-origin `/v1/ui/os` bridge. No value is invented: a panel either shows
   server data, the server's own `error.type`/`reason`, or an explicit refusal.
   Rendering goes through SSKeyed (keyed.js) so a refresh patches in place. */
(function () {
  'use strict';

  var K = window.SSKeyed;
  if (!K) return;

  var BASE = K.baseUrl();
  var POLL_MS = 10000;
  var h = K.h;
  var s = K.s;
  var patch = K.patch;

  /* ------------------------------------------------------------- transport */

  function qs(name) {
    try {
      return new URL(window.location.href).searchParams.get(name) || '';
    } catch (e) {
      return '';
    }
  }

  function setQs(name, value) {
    try {
      var url = new URL(window.location.href);
      if (value) url.searchParams.set(name, value);
      else url.searchParams.delete(name);
      window.history.replaceState(null, '', url.toString());
    } catch (e) {
      /* history is optional; the filter still applies in memory */
    }
  }

  function encPath(value) {
    return encodeURIComponent(String(value));
  }

  function request(method, path, body) {
    var opts = {
      method: method,
      credentials: 'same-origin',
      cache: 'no-store',
      headers: { Accept: 'application/json' },
    };
    if (body != null) {
      opts.headers['Content-Type'] = 'application/json';
      opts.body = typeof body === 'string' ? body : JSON.stringify(body);
    }
    return fetch(BASE + path, opts).then(function (response) {
      return response
        .json()
        .catch(function () {
          return null;
        })
        .then(function (parsed) {
          return {
            status: response.status,
            ok: response.ok,
            body: parsed,
            etag: response.headers.get('ETag'),
          };
        });
    });
  }

  function get(path) {
    return request('GET', path);
  }

  /* The OpenSearch error envelope is the only refusal text we are allowed to
     print: `type` names the failure, `reason` explains it (`FR-OS-1616`). */
  function refusal(result) {
    var body = result && result.body;
    var err = body && body.error;
    if (err && typeof err === 'object') {
      var type = err.type || 'error';
      var reason = err.reason || err.root_cause && err.root_cause[0] && err.root_cause[0].reason;
      return reason ? type + ': ' + reason : String(type);
    }
    if (typeof err === 'string') return err;
    if (body && body.message) return String(body.message);
    return 'HTTP ' + ((result && result.status) || 0) + ' with no error body';
  }

  function errorNode(id) {
    return document.getElementById(id);
  }

  function showError(id, text) {
    var node = errorNode(id);
    if (!node) return;
    node.textContent = text;
    node.hidden = false;
  }

  function clearError(id) {
    var node = errorNode(id);
    if (!node) return;
    node.textContent = '';
    node.hidden = true;
  }

  function fresh(slotId, failed) {
    var node = document.getElementById(slotId);
    if (!node) return;
    var stamp = new Date().toISOString().replace('T', ' ').slice(0, 19) + ' UTC';
    if (failed) {
      node.textContent = node.getAttribute('data-last') ? node.getAttribute('data-last') + ' — stale' : 'not loaded — stale';
      node.setAttribute('data-stale', '1');
      return;
    }
    node.textContent = 'updated ' + stamp;
    node.setAttribute('data-last', 'updated ' + stamp);
    node.removeAttribute('data-stale');
  }

  function mount(id, vnode) {
    var root = document.getElementById(id);
    if (root) patch(root, vnode);
  }

  /* The engine compares a date field against a number, not a date string.
     A time range is therefore resolved to epoch milliseconds here, and the
     emitted `_search` body on screen shows the numbers that were sent. */
  var TIME_UNIT_MS = { s: 1000, m: 60000, h: 3600000, d: 86400000, w: 604800000 };

  function epochMs(value) {
    var raw = String(value == null ? '' : value).trim();
    if (!raw) return null;
    if (/^-?\d+$/.test(raw)) return Number(raw);
    var relative = /^now(([+-])(\d+)([smhdw]))?$/.exec(raw);
    if (relative) {
      var now = Date.now();
      if (!relative[2]) return now;
      var step = TIME_UNIT_MS[relative[4]] * Number(relative[3]);
      return relative[2] === '-' ? now - step : now + step;
    }
    var parsed = Date.parse(raw);
    return isNaN(parsed) ? null : parsed;
  }

  /* A `range` bound: the epoch value when the text is a time, else the literal
     so the server still decides and can refuse by name. */
  function timeBound(value) {
    var ms = epochMs(value);
    return ms == null ? value : ms;
  }

  function text(value) {
    return value == null ? '—' : String(value);
  }

  function num(value) {
    if (value == null || value === '') return '—';
    var parsed = Number(value);
    if (!isFinite(parsed)) return text(value);
    return parsed.toLocaleString('en-US');
  }

  function bytes(value) {
    var parsed = Number(value);
    if (!isFinite(parsed) || parsed < 0) return text(value);
    var units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    var index = 0;
    while (parsed >= 1024 && index < units.length - 1) {
      parsed /= 1024;
      index += 1;
    }
    return (index === 0 ? parsed : parsed.toFixed(1)) + ' ' + units[index];
  }

  function pill(state) {
    var value = text(state);
    var tone = /^(green|ok|STARTED|open)$/.test(value)
      ? 'ss-pill--ok'
      : /^(yellow|warn|RELOCATING|INITIALIZING|pending)$/.test(value)
        ? 'ss-pill--warn'
        : /^(red|err|UNASSIGNED|closed)$/.test(value)
          ? 'ss-pill--bad'
          : 'ss-pill--muted';
    return h('span', { class: 'ss-pill ' + tone }, value);
  }

  function table(headers, rows, emptyMessage) {
    if (!rows.length) {
      return h('p', { class: 'ss-empty' }, emptyMessage);
    }
    return h('table', { class: 'ss-table' }, [
      h('thead', {}, [h('tr', {}, headers.map(function (label) {
        return h('th', { scope: 'col' }, label);
      }))]),
      h('tbody', {}, rows),
    ]);
  }

  function cell(value, className) {
    return h('td', { class: className || null }, [value]);
  }

  function kv(rows) {
    return h('dl', { class: 'ss-kv' }, rows.map(function (row) {
      return h('div', { key: row[0], class: 'ss-kv-row' }, [
        h('dt', {}, row[0]),
        h('dd', {}, [row[1]]),
      ]);
    }));
  }

  function link(href, label) {
    return h('a', { href: href }, label);
  }

  /* ------------------------------------------------------------- polling */

  function poller(path, onData) {
    return new K.Poller({
      url: BASE + path,
      intervalMs: POLL_MS,
      onData: function (body) {
        onData(body);
      },
      onNotModified: function () {
        fresh(this.slot, false);
      },
      onError: function (status, body) {
        onData(null, { status: status, body: body });
      },
      onAuthError: function () {
        if (window.SSKeyed && window.SSKeyed.toast) {
          K.toast('err', 'Session expired — sign in again to keep reading cluster state.');
        }
      },
    });
  }

  function startPoller(p, slot) {
    p.slot = slot;
    p.start();
    return p;
  }

  function wirePause(pollers, buttonId) {
    var button = document.getElementById(buttonId);
    if (!button) return;
    button.addEventListener('click', function () {
      var paused = button.getAttribute('aria-pressed') !== 'true';
      button.setAttribute('aria-pressed', paused ? 'true' : 'false');
      button.textContent = paused ? 'Resume refresh' : 'Pause refresh';
      pollers.forEach(function (p) {
        p.setPaused(paused);
      });
    });
  }

  function wireRefresh(buttonId, loader) {
    var button = document.getElementById(buttonId);
    if (!button) return;
    button.addEventListener('click', function () {
      loader();
    });
  }

  /* ------------------------------------------------------------- overview */

  function renderHealth(body, failure, errorId, slot) {
    if (!body) {
      fresh(slot, true);
      showError(errorId, refusal(failure));
      return;
    }
    clearError(errorId);
    mount('os-overview-health-body', kv([
      ['Status', pill(body.status)],
      ['Nodes', num(body.number_of_nodes) + ' (' + num(body.number_of_data_nodes) + ' data)'],
      ['Active shards', num(body.active_shards)],
      ['Active primaries', num(body.active_primary_shards)],
      ['Relocating', num(body.relocating_shards)],
      ['Initializing', num(body.initializing_shards)],
      ['Unassigned', num(body.unassigned_shards)],
      ['Pending tasks', num(body.number_of_pending_tasks)],
      ['In-flight fetches', num(body.number_of_in_flight_fetch)],
      ['Active shards %', num(body.active_shards_percent_as_number)],
    ]));
    fresh(slot, false);
  }

  function renderStats(body, failure, errorId, slot) {
    if (!body) {
      fresh(slot, true);
      showError(errorId, refusal(failure));
      return;
    }
    var indices = body.indices || {};
    var nodes = body.nodes || {};
    var pool = nodes.process && nodes.process.thread_pool && nodes.process.thread_pool.search;
    mount('os-overview-counts-body', kv([
      ['Cluster', text(body.cluster_name)],
      ['Nodes', num(nodes.count && nodes.count.total)],
      ['Indices', num(indices.count)],
      ['Documents', num(indices.docs && indices.docs.count)],
      ['Deleted documents', num(indices.docs && indices.docs.deleted)],
      ['Shards', num(indices.shards && indices.shards.total)],
      ['Primaries', num(indices.shards && indices.shards.primaries)],
      ['Replicas', num(indices.shards && indices.shards.replication)],
    ]));
    mount('os-overview-capacity-body', kv([
      ['Store', bytes(indices.store && indices.store.size_in_bytes)],
      ['Segments', num(indices.segments && indices.segments.count)],
      ['Processors', num(nodes.os && nodes.os.available_processors)],
      ['PID', num(nodes.process && nodes.process.pid)],
      ['Uptime', num(nodes.process && nodes.process.uptime_in_millis) + ' ms'],
      ['Search pool threads', num(pool && pool.threads)],
      ['Search pool queue', num(pool && pool.queue)],
      ['Search pool rejected', num(pool && pool.rejected)],
    ]));
    fresh(slot, false);
  }

  function renderTopology(body, failure, errorId, slot) {
    if (!body) {
      fresh(slot, true);
      showError(errorId, refusal(failure));
      return;
    }
    var nodes = body.nodes || {};
    var routing = body.routing_nodes || {};
    var unassigned = (routing.unassigned || []).length;
    var rows = Object.keys(nodes).map(function (id) {
      var node = nodes[id] || {};
      var attributes = node.attributes || {};
      return h('tr', { key: id }, [
        cell(link('/ui/nodes/' + encPath(id), text(node.name || id))),
        cell(text((node.roles || []).join(', '))),
        cell(text(attributes.entrypoints)),
        cell(text(attributes.namespace)),
        cell(id === body.master_node ? 'master' : '—'),
      ]);
    });
    mount('os-overview-topology-body', h('div', {}, [
      kv([
        ['Cluster', text(body.cluster_name)],
        ['Cluster UUID', text(body.cluster_uuid)],
        ['Master node', text(body.master_node)],
        ['Metadata generation', num(body.version)],
        ['Unassigned shard copies', num(unassigned)],
      ]),
      table(['Node', 'Roles', 'Entry point', 'Namespace', 'Master'], rows, 'The cluster reports no nodes.'),
    ]));
    fresh(slot, false);
  }

  function overview() {
    var health = startPoller(
      poller('/_cluster/health', function (body, failure) {
        renderHealth(body, failure, 'os-overview-error', 'os-overview-health-fresh');
      }),
      'os-overview-health-fresh'
    );
    var stats = startPoller(
      poller('/_cluster/stats', function (body, failure) {
        renderStats(body, failure, 'os-overview-error', 'os-overview-counts-fresh');
      }),
      'os-overview-counts-fresh'
    );
    var state = startPoller(
      poller('/_cluster/state?metric=metadata,routing_table,routing_nodes,nodes', function (body, failure) {
        renderTopology(body, failure, 'os-overview-error', 'os-overview-topology-fresh');
      }),
      'os-overview-topology-fresh'
    );
    wirePause([health, stats, state], 'poll-pause');
    wirePause([health, stats, state], 'os-pause');
    wireRefresh('os-overview-refresh', function () {
      [health, stats, state].forEach(function (p) {
        p.tick();
      });
    });
  }

  /* ---------------------------------------------------------------- nodes */

  var nodePoller = null;

  function nodeRows(nodes, stats, shards, filter) {
    var needle = (filter || '').toLowerCase();
    var byNode = {};
    ((shards && shards.rows) || []).forEach(function (shard) {
      if (!shard.node) return;
      byNode[shard.node] = byNode[shard.node] || { shards: 0, docs: 0, store: 0 };
      byNode[shard.node].shards += 1;
      byNode[shard.node].docs += Number(shard.docs) || 0;
      byNode[shard.node].store += Number(shard.store) || 0;
    });
    return Object.keys(nodes || {}).map(function (id) {
      var info = nodes[id] || {};
      var stat = (stats && stats[id]) || {};
      var os = stat.os || {};
      var pool = stat.thread_pool && stat.thread_pool.search;
      var hosted = byNode[id] || { shards: 0, docs: 0, store: 0 };
      var haystack = [id, info.name, (info.roles || []).join(' '), JSON.stringify(info.attributes || {})]
        .join(' ')
        .toLowerCase();
      if (needle && haystack.indexOf(needle) < 0) return null;
      return h('tr', { key: id }, [
        cell(link('/ui/nodes/' + encPath(id), text(info.name || id))),
        cell(text((info.roles || []).join(', '))),
        cell(text((info.attributes || {}).namespace)),
        cell(num(os.available_processors)),
        cell(num(hosted.shards)),
        cell(num(hosted.docs)),
        cell(bytes(hosted.store)),
        cell(num(pool && pool.threads)),
        cell(num(pool && pool.queue)),
      ]);
    }).filter(Boolean);
  }

  function loadNodes() {
    var filter = qs('q');
    Promise.all([
      get('/_nodes'),
      get('/_nodes/stats'),
      get('/_cat/shards?format=json'),
    ]).then(function (results) {
      var failed = results.filter(function (r) {
        return !r.ok;
      });
      if (failed.length) {
        showError('os-nodes-error', refusal(failed[0]));
        fresh('os-nodes-fresh', true);
        return;
      }
      clearError('os-nodes-error');
      var nodes = results[0].body.nodes || {};
      var stats = results[1].body.nodes || {};
      var shards = { rows: results[2].body || [] };
      mount('os-nodes-body', table(
        ['Node', 'Roles', 'Namespace', 'Processors', 'Shards', 'Documents', 'Store', 'Search threads', 'Queue'],
        nodeRows(nodes, stats, shards, filter),
        filter ? 'No node matches “' + filter + '”.' : 'The cluster reports no nodes.'
      ));
      fresh('os-nodes-fresh', false);
    }).catch(function (error) {
      showError('os-nodes-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-nodes-fresh', true);
    });
  }

  function nodesPage() {
    var input = document.getElementById('os-nodes-q');
    if (input) {
      input.value = qs('q');
      input.addEventListener('input', function () {
        setQs('q', input.value);
        loadNodes();
      });
    }
    nodePoller = startPoller(
      poller('/_nodes', function () {
        loadNodes();
      }),
      'os-nodes-fresh'
    );
    wirePause([nodePoller], 'os-pause');
    wirePause([nodePoller], 'poll-pause');
    wireRefresh('os-nodes-refresh', loadNodes);
    loadNodes();
  }

  /* ----------------------------------------------------------- node detail */

  function renderNodeFacts(info, stat) {
    var attributes = (info && info.attributes) || {};
    var os = (stat && stat.os) || {};
    mount('os-node-facts-body', kv([
      ['Node', text(info && info.name)],
      ['Node id', text(info && (info.id || info.name))],
      ['Roles', text(((info && info.roles) || []).join(', '))],
      ['Version', text(info && info.version && info.version.number)],
      ['Transport', text(info && info.transport_address)],
      ['Host / IP', text(info && info.host) + ' / ' + text(info && info.ip)],
      ['OS', text(os.name) + ' ' + text(os.arch)],
      ['Processors', num(os.available_processors)],
      ['Namespace', text(attributes.namespace)],
      ['Entry point', text(attributes.entrypoints)],
    ]));
  }

  function renderNodeMetrics(stat) {
    var os = (stat && stat.os) || {};
    var process = (stat && stat.process) || {};
    var pool = (stat && stat.thread_pool && stat.thread_pool.search) || {};
    var indices = (stat && stat.indices) || {};
    mount('os-node-metrics-body', kv([
      ['Available processors', num(os.available_processors)],
      ['Allocated processors', num(os.allocated_processors)],
      ['PID', num(process.pid)],
      ['Uptime', num(process.uptime_in_millis) + ' ms'],
      ['Documents', num(indices.docs && indices.docs.count)],
      ['Store', bytes(indices.store && indices.store.size_in_bytes)],
      ['Segments', num(indices.segments && indices.segments.count)],
      ['Search threads', num(pool.threads)],
      ['Search queue', num(pool.queue)],
      ['Search rejected', num(pool.rejected)],
    ]));
  }

  function renderNodeThreads(body) {
    var tasks = (body && body.nodes) || {};
    var rows = [];
    Object.keys(tasks).forEach(function (node) {
      (tasks[node].tasks || []).forEach(function (task, index) {
        rows.push(h('tr', { key: node + ':' + (task.id || index) }, [
          cell(text(task.action)),
          cell(text(task.type)),
          cell(text(task.start_time_in_millis)),
          cell(text(task.running_time_in_nanos)),
          cell(text(task.description)),
        ]));
      });
    });
    mount('os-node-threads-body', h('div', {}, [
      table(['Action', 'Type', 'Started', 'Running (ns)', 'Description'], rows, 'No task is running on this node.'),
      h('p', { class: 'hint' }, [
        'Task list from ',
        h('code', {}, '_tasks'),
        '.',
      ]),
    ]));
  }

  function renderHotThreads(result) {
    var node = document.getElementById('os-node-hot-threads');
    if (!node) return;
    node.hidden = false;
    node.textContent = '';
    if (!result) {
      node.textContent = '_nodes/hot_threads was not requested.';
      return;
    }
    if (!result.ok) {
      node.textContent = '_nodes/hot_threads refused by the server — ' + refusal(result);
      return;
    }
    node.textContent = typeof result.body === 'string'
      ? result.body
      : JSON.stringify(result.body, null, 2);
  }

  function loadNodeDetail() {
    var root = document.getElementById('os-node-detail');
    if (!root) return;
    var id = root.getAttribute('data-node-id');
    Promise.all([
      get('/_nodes/' + encPath(id)),
      get('/_nodes/' + encPath(id) + '/stats'),
      get('/_cat/shards?format=json'),
      get('/_tasks'),
    ]).then(function (results) {
      var failed = results.slice(0, 2).filter(function (r) {
        return !r.ok;
      });
      if (failed.length) {
        showError('os-node-error', refusal(failed[0]));
        fresh('os-node-facts-fresh', true);
        return;
      }
      clearError('os-node-error');
      var info = (results[0].body.nodes || {})[id] || (results[0].body.nodes || {})[Object.keys(results[0].body.nodes || {})[0]];
      var stat = (results[1].body.nodes || {})[id] || (results[1].body.nodes || {})[Object.keys(results[1].body.nodes || {})[0]];
      renderNodeFacts(info, stat);
      renderNodeMetrics(stat);
      var shards = (results[2].body || []).filter(function (row) {
        return row.node === id || row.node === (info && info.name);
      });
      mount('os-node-shards-body', table(
        ['Index', 'Shard', 'Type', 'State', 'Documents', 'Store'],
        shards.map(function (row) {
          return h('tr', { key: row.index + ':' + row.shard + ':' + row.prirep }, [
            cell(link('/ui/indices/' + encPath(row.index), text(row.index))),
            cell(num(row.shard)),
            cell(row.prirep === 'p' ? 'primary' : 'replica'),
            cell(pill(row.state)),
            cell(num(row.docs)),
            cell(bytes(row.store)),
          ]);
        }),
        'This node holds no shard.'
      ));
      renderNodeThreads(results[3].ok ? results[3].body : null);
      fresh('os-node-facts-fresh', false);
      fresh('os-node-shards-fresh', false);
      fresh('os-node-metrics-fresh', false);
      fresh('os-node-threads-fresh', false);
    }).catch(function (error) {
      showError('os-node-error', 'network error: ' + ((error && error.message) || error));
    });
    get('/_nodes/hot_threads').then(function (result) {
      renderHotThreads(result);
    }).catch(function (error) {
      renderHotThreads({ ok: false, status: 0, body: { error: { type: 'network_error', reason: String(error && error.message || error) } } });
    });
  }

  function nodeDetail() {
    var detail = null;
    detail = startPoller(
      poller('/_nodes', function () {
        loadNodeDetail();
      }),
      'os-node-facts-fresh'
    );
    wirePause([detail], 'os-pause');
    wirePause([detail], 'poll-pause');
    wireRefresh('os-node-refresh', loadNodeDetail);
    loadNodeDetail();
  }

  /* -------------------------------------------------------------- indices */

  function indexRows(rows, filter) {
    var needle = (filter || '').toLowerCase();
    return (rows || []).filter(function (row) {
      return !needle || String(row.index || '').toLowerCase().indexOf(needle) >= 0;
    }).map(function (row) {
      return h('tr', { key: String(row.index) }, [
        cell(link('/ui/indices/' + encPath(row.index), text(row.index))),
        cell(pill(row.health)),
        cell(text(row.status)),
        cell(num(row['docs.count'])),
        cell(num(row['docs.deleted'])),
        cell(bytes(row['store.size'])),
        cell(num(row.pri)),
        cell(num(row.rep)),
        cell(num(row['segments.count'])),
        cell(row.hidden ? 'yes' : 'no'),
      ]);
    });
  }

  function loadIndices() {
    var filter = qs('q');
    get('/_cat/indices?format=json').then(function (result) {
      if (!result.ok) {
        showError('os-indices-error', refusal(result));
        fresh('os-indices-fresh', true);
        return;
      }
      clearError('os-indices-error');
      var rows = indexRows(result.body || [], filter);
      mount('os-indices-body', table(
        ['Index', 'Health', 'Status', 'Documents', 'Deleted', 'Store', 'Primaries', 'Replicas', 'Segments', 'Hidden'],
        rows,
        filter ? 'No index matches “' + filter + '”.' : 'This cluster has no index yet.'
      ));
      fresh('os-indices-fresh', false);
    }).catch(function (error) {
      showError('os-indices-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-indices-fresh', true);
    });
  }

  function toggle(id, open) {
    var node = document.getElementById(id);
    if (!node) return;
    if (open) node.removeAttribute('hidden');
    else node.setAttribute('hidden', '');
  }

  function wireCloseButtons() {
    var closers = document.querySelectorAll('[data-ss-close]');
    for (var i = 0; i < closers.length; i += 1) {
      closers[i].addEventListener('click', function (event) {
        var target = event.currentTarget.getAttribute('data-ss-close');
        toggle(target, false);
      });
    }
  }

  function createIndex() {
    var nameNode = document.getElementById('os-create-name');
    var bodyNode = document.getElementById('os-create-body');
    var name = nameNode ? nameNode.value.trim() : '';
    if (!name) {
      showError('os-create-error', 'Index name is required.');
      return;
    }
    var body;
    try {
      body = bodyNode && bodyNode.value ? JSON.parse(bodyNode.value) : {};
    } catch (error) {
      showError('os-create-error', 'The request body is not valid JSON: ' + error.message);
      return;
    }
    request('PUT', '/' + encPath(name), body).then(function (result) {
      if (!result.ok) {
        showError('os-create-error', refusal(result));
        return;
      }
      clearError('os-create-error');
      toggle('os-create-drawer', false);
      K.toast('ok', 'Index ' + name + ' created.');
      if (window.location.pathname === '/ui/indices') loadIndices();
      else window.location.href = '/ui/indices/' + encPath(name);
    }).catch(function (error) {
      showError('os-create-error', 'network error: ' + ((error && error.message) || error));
    });
  }

  function indicesPage() {
    var input = document.getElementById('os-indices-q');
    if (input) {
      input.value = qs('q');
      input.addEventListener('input', function () {
        setQs('q', input.value);
        loadIndices();
      });
    }
    var density = document.getElementById('os-density');
    if (density) {
      density.checked = qs('density') === '1';
      density.addEventListener('change', function () {
        setQs('density', density.checked ? '1' : '');
        document.body.classList.toggle('ss-density', density.checked);
      });
      document.body.classList.toggle('ss-density', density.checked);
    }
    var createOpen = document.getElementById('os-indices-create-open');
    if (createOpen) {
      createOpen.addEventListener('click', function () {
        toggle('os-create-drawer', true);
      });
    }
    var createSubmit = document.getElementById('os-create-submit');
    if (createSubmit) createSubmit.addEventListener('click', createIndex);
    wireCloseButtons();
    var p = startPoller(
      poller('/_cat/indices?format=json', function () {
        loadIndices();
      }),
      'os-indices-fresh'
    );
    wirePause([p], 'os-pause');
    wirePause([p], 'poll-pause');
    wireRefresh('os-indices-refresh', loadIndices);
    loadIndices();
  }

  /* --------------------------------------------------------- index detail */

  function indexAction(path, method, body, errorId) {
    return request(method || 'POST', path, body).then(function (result) {
      if (!result.ok) {
        showError(errorId, refusal(result));
        return result;
      }
      clearError(errorId);
      return result;
    });
  }

  function loadIndexDetail(name) {
    var base = '/' + encPath(name);
    Promise.all([
      get(base),
      get(base + '/_stats'),
      get(base + '/_segments'),
      get('/_cat/indices?format=json'),
      get('/_cat/shards?format=json'),
    ]).then(function (results) {
      var failed = results.slice(0, 3).filter(function (r) {
        return !r.ok;
      });
      if (failed.length) {
        showError('os-index-error', refusal(failed[0]));
        fresh('os-index-fresh', true);
        return;
      }
      clearError('os-index-error');
      var meta = results[0].body || {};
      var stats = results[1].body || {};
      var segments = results[2].body || {};
      var row = (results[3].body || []).filter(function (entry) {
        return entry.index === name;
      })[0] || {};
      var shards = (results[4].body || []).filter(function (entry) {
        return entry.index === name;
      });
      mount('os-index-health-body', kv([
        ['Health', pill(row.health)],
        ['Status', text(row.status)],
        ['UUID', text(row.uuid)],
        ['Documents', num(row['docs.count'])],
        ['Deleted', num(row['docs.deleted'])],
        ['Store', bytes(row['store.size'])],
        ['Primaries', num(row.pri)],
        ['Replicas', num(row.rep)],
        ['Segments', num(row['segments.count'])],
      ]));
      mount('os-index-settings-body', h('pre', { class: 'ss-json' }, [JSON.stringify(meta.settings || {}, null, 2)]));
      mount('os-index-mappings-body', h('pre', { class: 'ss-json' }, [JSON.stringify(meta.mappings || {}, null, 2)]));
      mount('os-index-aliases-body', kv(
        Object.keys(meta.aliases || {}).sort().map(function (alias) {
          return [alias, JSON.stringify(meta.aliases[alias])];
        }).concat([['Alias count', num(Object.keys(meta.aliases || {}).length)]])
      ));
      mount('os-index-stats-body', h('pre', { class: 'ss-json' }, [JSON.stringify(stats, null, 2)]));
      mount('os-index-segments-body', h('div', {}, [
        h('pre', { class: 'ss-json' }, [JSON.stringify(segments, null, 2)]),
        table(
          ['Shard', 'Type', 'State', 'Documents', 'Store', 'Node'],
          shards.map(function (entry) {
            return h('tr', { key: entry.shard + ':' + entry.prirep }, [
              cell(num(entry.shard)),
              cell(entry.prirep === 'p' ? 'primary' : 'replica'),
              cell(pill(entry.state)),
              cell(num(entry.docs)),
              cell(bytes(entry.store)),
              cell(text(entry.node)),
            ]);
          }),
          'The index reports no shard.'
        ),
      ]));
      fresh('os-index-fresh', false);
      fresh('os-index-health-fresh', false);
      fresh('os-index-settings-fresh', false);
      fresh('os-index-mappings-fresh', false);
      fresh('os-index-aliases-fresh', false);
      fresh('os-index-stats-fresh', false);
      fresh('os-index-segments-fresh', false);
    }).catch(function (error) {
      showError('os-index-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-index-fresh', true);
    });
  }

  function indexDetail() {
    var root = document.getElementById('os-index-detail');
    if (!root) return;
    var name = root.getAttribute('data-index-name');
    var reload = function () {
      loadIndexDetail(name);
    };
    var buttons = [
      ['os-index-close', '/_close'],
      ['os-index-open', '/_open'],
      ['os-index-refresh-index', '/_refresh'],
      ['os-index-flush', '/_flush'],
    ];
    buttons.forEach(function (pair) {
      var button = document.getElementById(pair[0]);
      if (!button) return;
      button.addEventListener('click', function () {
        indexAction('/' + encPath(name) + pair[1], 'POST', null, 'os-index-error').then(function (result) {
          if (result.ok) {
            K.toast('ok', pair[1].slice(1) + ' sent to ' + name + '.');
            reload();
          }
        });
      });
    });
    var confirmDelete = document.getElementById('os-index-delete-confirm');
    if (confirmDelete) {
      confirmDelete.addEventListener('click', function () {
        indexAction('/' + encPath(name), 'DELETE', null, 'os-index-error').then(function (result) {
          if (result.ok) {
            toggle('os-index-delete-dialog-backdrop', false);
            K.toast('ok', 'Index ' + name + ' deleted.');
            window.location.href = '/ui/indices';
          }
        });
      });
    }
    var deleteButton = document.getElementById('os-index-delete');
    if (deleteButton) {
      deleteButton.addEventListener('click', function () {
        toggle('os-index-delete-dialog-backdrop', true);
      });
    }
    var mergeButton = document.getElementById('os-index-forcemerge');
    if (mergeButton) {
      mergeButton.addEventListener('click', function () {
        toggle('os-index-forcemerge-dialog-backdrop', true);
      });
    }
    var mergeConfirm = document.getElementById('os-index-forcemerge-confirm');
    if (mergeConfirm) {
      mergeConfirm.addEventListener('click', function () {
        var segmentsNode = document.getElementById('os-index-forcemerge-segments');
        var query = '';
        if (segmentsNode && segmentsNode.value.trim()) {
          query = '?max_num_segments=' + encodeURIComponent(segmentsNode.value.trim());
        }
        indexAction('/' + encPath(name) + '/_forcemerge' + query, 'POST', null, 'os-index-error').then(function (result) {
          if (result.ok) {
            toggle('os-index-forcemerge-dialog-backdrop', false);
            K.toast('ok', 'Force-merge sent to ' + name + '.');
            reload();
          }
        });
      });
    }
    wireCloseButtons();
    var p = startPoller(
      poller('/' + encPath(name), function () {
        reload();
      }),
      'os-index-fresh'
    );
    wirePause([p], 'os-pause');
    wirePause([p], 'poll-pause');
    wireRefresh('os-index-refresh', reload);
    reload();
  }

  /* --------------------------------------------------------------- shards */

  function shardRows(rows, filter, state) {
    var needle = (filter || '').toLowerCase();
    return (rows || []).filter(function (row) {
      if (state && String(row.state) !== state) return false;
      if (!needle) return true;
      return (String(row.index || '') + ' ' + String(row.node || '')).toLowerCase().indexOf(needle) >= 0;
    }).map(function (row) {
      return h('tr', { key: String(row.index) + ':' + row.shard + ':' + row.prirep }, [
        cell(link('/ui/indices/' + encPath(row.index), text(row.index))),
        cell(num(row.shard)),
        cell(row.prirep === 'p' ? 'primary' : 'replica'),
        cell(pill(row.state)),
        cell(num(row.docs)),
        cell(bytes(row.store)),
        cell(row.node ? link('/ui/nodes/' + encPath(row.node), text(row.node)) : 'unassigned'),
        cell(text(row['unassigned.reason'])),
      ]);
    });
  }

  function unassignedRows(state, health) {
    var routing = (state && state.routing_nodes && state.routing_nodes.unassigned) || [];
    var fromHealth = [];
    var indices = (health && health.indices) || {};
    Object.keys(indices).forEach(function (name) {
      var shards = (indices[name] && indices[name].shards) || {};
      Object.keys(shards).forEach(function (shard) {
        var body = shards[shard] || {};
        if (body.state && body.state !== 'STARTED') {
          fromHealth.push({
            index: name,
            shard: shard,
            primary: true,
            unassigned_reason: body.state,
          });
        }
      });
    });
    var rows = routing.length ? routing : fromHealth;
    if (!rows.length) return h('p', { class: 'ss-empty' }, 'The cluster assigns every shard.');
    return table(
      ['Index', 'Shard', 'Copy', 'Reason'],
      rows.map(function (row, index) {
        return h('tr', { key: String(row.index) + ':' + row.shard + ':' + index }, [
          cell(link('/ui/indices/' + encPath(row.index), text(row.index))),
          cell(num(row.shard)),
          cell(row.primary ? 'primary' : 'replica ' + num(row.replica_ordinal)),
          cell(text(row.unassigned_reason)),
        ]);
      }),
      'The cluster assigns every shard.'
    );
  }

  function loadShards() {
    var filter = qs('q');
    var state = qs('state');
    Promise.all([
      get('/_cat/shards?format=json'),
      get('/_cluster/health?level=shards'),
      get('/_cluster/state?metric=routing_table,routing_nodes'),
    ]).then(function (results) {
      var failed = results.filter(function (r) {
        return !r.ok;
      });
      if (failed.length) {
        showError('os-shards-error', refusal(failed[0]));
        fresh('os-shards-fresh', true);
        return;
      }
      clearError('os-shards-error');
      mount('os-shards-body', table(
        ['Index', 'Shard', 'Type', 'State', 'Documents', 'Store', 'Node', 'Unassigned reason'],
        shardRows(results[0].body || [], filter, state),
        filter || state ? 'No shard matches the current filter.' : 'This cluster reports no shard.'
      ));
      mount('os-shards-unassigned-body', unassignedRows(results[2].body || {}, results[1].body || {}));
      fresh('os-shards-fresh', false);
      fresh('os-shards-unassigned-fresh', false);
    }).catch(function (error) {
      showError('os-shards-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-shards-fresh', true);
    });
  }

  function rerouteBody() {
    var editor = document.getElementById('os-reroute-body');
    if (!editor || !editor.value.trim()) return { commands: [] };
    return JSON.parse(editor.value);
  }

  function setRerouteReason(text, enabled) {
    var reason = document.getElementById('os-reroute-reason');
    if (reason) reason.textContent = text;
    var apply = document.getElementById('os-reroute-apply');
    if (apply) {
      apply.disabled = !enabled;
      apply.setAttribute('aria-disabled', enabled ? 'false' : 'true');
    }
  }

  function previewReroute() {
    clearError('os-reroute-error');
    mount('os-reroute-preview-body', h('p', { class: 'hint' }, 'Sending the dry run…'));
    var body;
    try {
      body = rerouteBody();
    } catch (error) {
      showError('os-reroute-error', 'The reroute commands are not valid JSON: ' + error.message);
      setRerouteReason('Apply stays disabled until the server accepts a dry run.', false);
      return;
    }
    request('POST', '/_cluster/reroute?dry_run=true', body).then(function (result) {
      if (!result.ok) {
        showError('os-reroute-error', refusal(result));
        setRerouteReason('The server refused this reroute; apply cannot run. ' + refusal(result), false);
        mount('os-reroute-preview-body', h('p', { class: 'ss-empty' }, 'No preview: the server refused the command.'));
        return;
      }
      clearError('os-reroute-error');
      setRerouteReason('The server accepted the dry run. Review the preview, then apply.', true);
      mount('os-reroute-preview-body', h('pre', { class: 'ss-json' }, [JSON.stringify(result.body, null, 2)]));
    }).catch(function (error) {
      showError('os-reroute-error', 'network error: ' + ((error && error.message) || error));
      setRerouteReason('Apply stays disabled until the server accepts a dry run.', false);
    });
  }

  function shardsPage() {
    var input = document.getElementById('os-shards-q');
    if (input) {
      input.value = qs('q');
      input.addEventListener('input', function () {
        setQs('q', input.value);
        loadShards();
      });
    }
    var state = document.getElementById('os-shards-state');
    if (state) {
      state.value = qs('state');
      state.addEventListener('change', function () {
        setQs('state', state.value);
        loadShards();
      });
    }
    var preview = document.getElementById('os-reroute-preview');
    if (preview) preview.addEventListener('click', previewReroute);
    var apply = document.getElementById('os-reroute-apply');
    if (apply) {
      apply.addEventListener('click', function () {
        toggle('os-reroute-dialog-backdrop', true);
      });
    }
    var confirm = document.getElementById('os-reroute-confirm');
    if (confirm) {
      confirm.addEventListener('click', function () {
        var body;
        try {
          body = rerouteBody();
        } catch (error) {
          showError('os-reroute-error', 'The reroute commands are not valid JSON: ' + error.message);
          return;
        }
        request('POST', '/_cluster/reroute', body).then(function (result) {
          if (!result.ok) {
            showError('os-reroute-error', refusal(result));
            setRerouteReason('The server refused the reroute; nothing was applied. ' + refusal(result), false);
            return;
          }
          toggle('os-reroute-dialog-backdrop', false);
          K.toast('ok', 'Reroute applied.');
          loadShards();
        });
      });
    }
    wireCloseButtons();
    var p = startPoller(
      poller('/_cat/shards?format=json', function () {
        loadShards();
      }),
      'os-shards-fresh'
    );
    wirePause([p], 'os-pause');
    wirePause([p], 'poll-pause');
    wireRefresh('os-shards-refresh', loadShards);
    loadShards();
  }

  /* --------------------------------------------------------- shared input */

  function valueOf(id) {
    var node = document.getElementById(id);
    return node ? String(node.value == null ? '' : node.value).trim() : '';
  }

  function checked(id) {
    var node = document.getElementById(id);
    return !!(node && node.checked);
  }

  function parseEditor(id, errorId, label) {
    var raw = valueOf(id);
    if (!raw) return {};
    try {
      return JSON.parse(raw);
    } catch (error) {
      showError(errorId, (label || 'The editor') + ' is not valid JSON: ' + error.message);
      return null;
    }
  }

  function showJson(slotId, body) {
    mount(slotId, h('pre', { class: 'ss-json' }, [JSON.stringify(body, null, 2)]));
  }

  function refusalBlock(result) {
    return h('p', { class: 'ss-empty' }, 'The server refused the request: ' + refusal(result));
  }

  /* A refused panel prints the server's own `type: reason` and nothing else. */
  function failPanel(slotId, errorId, result) {
    showError(errorId, refusal(result));
    mount(slotId, refusalBlock(result));
  }

  function fmtTime(millis) {
    var value = Number(millis);
    if (!isFinite(value) || value <= 0) return '—';
    try {
      return new Date(value).toISOString().replace('T', ' ').slice(0, 19) + ' UTC';
    } catch (e) {
      return text(millis);
    }
  }

  function fillOptions(selectId, entries, placeholder) {
    var select = document.getElementById(selectId);
    if (!select) return;
    var previous = select.value;
    while (select.firstChild) select.removeChild(select.firstChild);
    var first = document.createElement('option');
    first.value = '';
    first.textContent = placeholder;
    select.appendChild(first);
    entries.forEach(function (entry) {
      var option = document.createElement('option');
      option.value = entry.value;
      option.textContent = entry.label;
      select.appendChild(option);
    });
    var keep = previous && entries.some(function (entry) {
      return entry.value === previous;
    });
    select.value = keep ? previous : (entries.length ? entries[0].value : '');
  }

  /* Index, alias and data-stream names, read from the cluster itself. */
  function loadTargets(selectId, prefer) {
    return Promise.all([
      get('/_cat/indices?format=json').then(function (r) {
        return r.ok && Array.isArray(r.body)
          ? r.body.map(function (row) { return { name: row.index, kind: 'index' }; })
          : [];
      }),
      get('/_data_stream').then(function (r) {
        var rows = (r.ok && r.body && r.body.data_streams) || [];
        return rows.map(function (row) { return { name: row.name, kind: 'data stream' }; });
      }),
      get('/_cat/aliases?format=json').then(function (r) {
        return r.ok && Array.isArray(r.body)
          ? r.body.map(function (row) { return { name: row.alias, kind: 'alias' }; })
          : [];
      }),
    ]).then(function (lists) {
      var seen = {};
      var entries = [];
      lists.forEach(function (list) {
        list.forEach(function (item) {
          if (!item.name || seen[item.name]) return;
          seen[item.name] = true;
          entries.push({ value: item.name, label: item.name + ' — ' + item.kind });
        });
      });
      entries.sort(function (a, b) { return a.value < b.value ? -1 : a.value > b.value ? 1 : 0; });
      var previous = prefer || valueOf(selectId);
      fillOptions(selectId, entries, entries.length ? 'choose a target…' : 'no index, alias or data stream exists');
      var select = document.getElementById(selectId);
      if (select && previous) {
        select.value = previous;
      }
      return entries;
    });
  }

  function openDrawer(id) {
    toggle(id, true);
    var first = document.getElementById(id);
    if (first) {
      var input = first.querySelector('input, textarea, select');
      if (input) input.focus();
    }
  }

  function store(key, fallback) {
    try {
      var raw = window.localStorage.getItem(key);
      return raw ? JSON.parse(raw) : fallback;
    } catch (e) {
      return fallback;
    }
  }

  function persist(key, value) {
    try {
      window.localStorage.setItem(key, JSON.stringify(value));
    } catch (e) {
      /* storage can be unavailable; the page still works in memory */
    }
  }

  /* ---------------------------------------------------------------- charts */
  /* Charts are inline SVG built from the aggregation response. Every colour
     comes from a class in `search-ui.css`, never from a literal here. Each
     chart is `role="img"` with a label, and the caller renders a table twin. */

  var SVG_WIDTH = 720;

  function chartSvg(label, height, children) {
    return s('svg', {
      class: 'ss-chart',
      viewBox: '0 0 ' + SVG_WIDTH + ' ' + height,
      preserveAspectRatio: 'xMidYMid meet',
      role: 'img',
      'aria-label': label,
      focusable: 'false',
    }, children);
  }

  function chartLabel(x, y, anchor, value) {
    return s('text', { class: 'ss-chart-label', x: String(x), y: String(y), 'text-anchor': anchor }, [String(value)]);
  }

  function niceMax(values) {
    var max = 0;
    values.forEach(function (value) {
      var parsed = Number(value);
      if (isFinite(parsed) && parsed > max) max = parsed;
    });
    return max > 0 ? max : 1;
  }

  function barChart(points, label) {
    var height = Math.max(80, points.length * 28 + 24);
    var labelWidth = 180;
    var plotWidth = SVG_WIDTH - labelWidth - 70;
    var max = niceMax(points.map(function (p) { return p.value; }));
    var children = [];
    points.slice(0, 24).forEach(function (point, index) {
      var y = 8 + index * 28;
      var width = Math.max(1, (Number(point.value) / max) * plotWidth);
      children.push(chartLabel(4, y + 14, 'start', point.label.slice(0, 28)));
      children.push(s('rect', {
        class: 'ss-chart-bar',
        x: String(labelWidth),
        y: String(y + 3),
        width: String(width),
        height: '16',
        rx: '3',
      }, []));
      children.push(chartLabel(labelWidth + width + 6, y + 15, 'start', num(point.value)));
    });
    return chartSvg(label, height, children);
  }

  function lineChart(points, label, area) {
    var height = 220;
    var padLeft = 56;
    var padBottom = 34;
    var plotWidth = SVG_WIDTH - padLeft - 16;
    var plotHeight = height - padBottom - 16;
    var max = niceMax(points.map(function (p) { return p.value; }));
    var step = points.length > 1 ? plotWidth / (points.length - 1) : plotWidth;
    var coords = points.map(function (point, index) {
      return {
        x: padLeft + index * step,
        y: 16 + plotHeight - (Number(point.value) / max) * plotHeight,
        value: Number(point.value),
        label: point.label,
      };
    });
    var line = coords.map(function (c, i) {
      return (i === 0 ? 'M' : 'L') + c.x.toFixed(1) + ' ' + c.y.toFixed(1);
    }).join(' ');
    var children = [
      s('line', { class: 'ss-chart-axis', x1: String(padLeft), y1: String(16 + plotHeight), x2: String(SVG_WIDTH - 16), y2: String(16 + plotHeight) }, []),
      chartLabel(4, 20, 'start', num(max)),
      chartLabel(4, 16 + plotHeight, 'start', '0'),
    ];
    if (area && coords.length) {
      var closed = line + ' L' + coords[coords.length - 1].x.toFixed(1) + ' ' + (16 + plotHeight) + ' L' + coords[0].x.toFixed(1) + ' ' + (16 + plotHeight) + ' Z';
      children.push(s('path', { class: 'ss-chart-area', d: closed }, []));
    }
    children.push(s('path', { class: 'ss-chart-line', d: line }, []));
    coords.slice(0, 12).forEach(function (c, index) {
      if (index % Math.ceil(coords.length / 6) !== 0 && index !== coords.length - 1) return;
      children.push(s('circle', { class: 'ss-chart-point', cx: c.x.toFixed(1), cy: c.y.toFixed(1), r: '3' }, []));
      children.push(chartLabel(c.x.toFixed(1), String(height - 10), 'middle', c.label));
    });
    return chartSvg(label, height, children);
  }

  function pieChart(points, label) {
    var size = 240;
    var total = points.reduce(function (sum, p) { return sum + Math.max(0, Number(p.value) || 0); }, 0);
    var children = [];
    if (total <= 0) {
      children.push(chartLabel(size / 2, size / 2, 'middle', 'no value'));
      return chartSvg(label, size, children);
    }
    var angle = -Math.PI / 2;
    var cx = size / 2;
    var cy = size / 2;
    var r = size / 2 - 12;
    points.slice(0, 8).forEach(function (point, index) {
      var share = (Math.max(0, Number(point.value) || 0) / total) * Math.PI * 2;
      var end = angle + share;
      var x1 = cx + r * Math.cos(angle);
      var y1 = cy + r * Math.sin(angle);
      var x2 = cx + r * Math.cos(end);
      var y2 = cy + r * Math.sin(end);
      var large = share > Math.PI ? 1 : 0;
      var d = 'M' + cx + ' ' + cy + ' L' + x1.toFixed(1) + ' ' + y1.toFixed(1) +
        ' A' + r + ' ' + r + ' 0 ' + large + ' 1 ' + x2.toFixed(1) + ' ' + y2.toFixed(1) + ' Z';
      children.push(s('path', { class: 'ss-chart-slice ss-chart-slice--' + (index % 4), d: d }, []));
      angle = end;
    });
    return chartSvg(label, size, children);
  }

  function metricBlock(point, label) {
    return h('div', { class: 'ss-metric' }, [
      h('p', { class: 'ss-metric-value' }, num(point.value)),
      h('p', { class: 'ss-metric-label' }, label),
    ]);
  }

  function gaugeBlock(point, label, max) {
    var limit = Number(max) > 0 ? Number(max) : niceMax([point.value]);
    var ratio = Math.min(1, Math.max(0, Number(point.value) / limit));
    var size = 220;
    var r = 80;
    var cx = size / 2;
    var cy = size / 2 + 20;
    var start = Math.PI;
    var end = Math.PI + Math.PI * ratio;
    var x1 = cx + r * Math.cos(start);
    var y1 = cy + r * Math.sin(start);
    var x2 = cx + r * Math.cos(end);
    var y2 = cy + r * Math.sin(end);
    var d = 'M' + x1.toFixed(1) + ' ' + y1.toFixed(1) + ' A' + r + ' ' + r + ' 0 0 1 ' + x2.toFixed(1) + ' ' + y2.toFixed(1);
    return chartSvg(label, size, [
      s('path', { class: 'ss-chart-axis', d: 'M' + (cx - r) + ' ' + cy + ' A' + r + ' ' + r + ' 0 0 1 ' + (cx + r) + ' ' + cy }, []),
      s('path', { class: 'ss-chart-line', d: d }, []),
      chartLabel(cx, cy - 30, 'middle', num(point.value)),
      chartLabel(cx, cy + 40, 'middle', label),
    ]);
  }

  /* Table twin: the same numbers the chart drew, always in the same region. */
  function chartTable(points, valueHeader) {
    return table(
      ['Label', valueHeader || 'Value'],
      points.map(function (point, index) {
        return h('tr', { key: String(point.label) + ':' + index }, [
          cell(text(point.label)),
          cell(num(point.value)),
        ]);
      }),
      'The aggregation returned no bucket.'
    );
  }

  /* ---------------------------------------------------------- data streams */

  function streamRows(streams, filter) {
    var needle = (filter || '').toLowerCase();
    return (streams || []).filter(function (stream) {
      return !needle || String(stream.name || '').toLowerCase().indexOf(needle) >= 0;
    }).map(function (stream) {
      var indices = stream.indices || [];
      var write = indices.length ? indices[indices.length - 1].index_name : '';
      return h('tr', { key: String(stream.name) }, [
        cell(link('/ui/indices/' + encPath(write), text(stream.name))),
        cell(num(stream.generation)),
        cell(pill(String(stream.status || '').toLowerCase())),
        cell(indices.length
          ? h('details', {}, [
            h('summary', {}, String(indices.length) + ' backing index' + (indices.length === 1 ? '' : 'es')),
            h('ul', { class: 'ss-list' }, indices.map(function (entry, index) {
              return h('li', { key: String(entry.index_name) + ':' + index }, [
                link('/ui/indices/' + encPath(entry.index_name), String(entry.index_name)),
              ]);
            })),
          ])
          : '—'),
        cell(text(stream.timestamp_field && stream.timestamp_field.name)),
        cell(text(stream.template)),
        cell(text(write)),
      ]);
    });
  }

  function loadStreams() {
    return get('/_data_stream').then(function (result) {
      if (!result.ok) {
        failPanel('os-streams-body', 'os-streams-error', result);
        fresh('os-streams-fresh', true);
        return;
      }
      clearError('os-streams-error');
      var streams = (result.body && result.body.data_streams) || [];
      mount('os-streams-body', table(
        ['Data stream', 'Generation', 'Status', 'Backing indices', 'Timestamp field', 'Template', 'Write index'],
        streamRows(streams, valueOf('os-streams-q')),
        'The cluster has no data stream. Create one from a composable template that sets data_stream.'
      ));
      fresh('os-streams-fresh', false);
    }).catch(function (error) {
      showError('os-streams-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-streams-fresh', true);
    });
  }

  function loadTemplates() {
    return get('/_index_template').then(function (result) {
      if (!result.ok) {
        failPanel('os-templates-body', 'os-templates-error', result);
        fresh('os-templates-fresh', true);
        return;
      }
      clearError('os-templates-error');
      var rows = (result.body && result.body.index_templates) || [];
      mount('os-templates-body', table(
        ['Template', 'Index patterns', 'Priority', 'Components'],
        rows.map(function (entry) {
          var template = entry.index_template || {};
          return h('tr', { key: String(entry.name) }, [
            cell(h('button', {
              type: 'button',
              class: 'ss-link-btn',
              'data-ss-template': String(entry.name),
            }, text(entry.name))),
            cell((template.index_patterns || []).join(', ')),
            cell(num(template.priority)),
            cell((template.composed_of || []).join(', ')),
          ]);
        }),
        'No composable index template exists yet.'
      ));
      wireTemplateButtons();
      fresh('os-templates-fresh', false);
    }).catch(function (error) {
      showError('os-templates-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-templates-fresh', true);
    });
  }

  function wireTemplateButtons() {
    var buttons = document.querySelectorAll('[data-ss-template]');
    for (var i = 0; i < buttons.length; i += 1) {
      buttons[i].addEventListener('click', function (event) {
        var name = event.currentTarget.getAttribute('data-ss-template');
        get('/_index_template/' + encPath(name)).then(function (result) {
          if (!result.ok) {
            showError('os-template-error', refusal(result));
            openDrawer('os-template-drawer');
            return;
          }
          var entry = (result.body && result.body.index_templates && result.body.index_templates[0]) || {};
          var nameNode = document.getElementById('os-template-name');
          if (nameNode) nameNode.value = name;
          var bodyNode = document.getElementById('os-template-body');
          if (bodyNode) bodyNode.value = JSON.stringify(entry.index_template || {}, null, 2);
          openDrawer('os-template-drawer');
        });
      });
    }
  }

  function loadComponents() {
    return get('/_component_template').then(function (result) {
      if (!result.ok) {
        failPanel('os-components-body', 'os-components-error', result);
        fresh('os-components-fresh', true);
        return;
      }
      clearError('os-components-error');
      var rows = (result.body && result.body.component_templates) || [];
      mount('os-components-body', table(
        ['Component', 'Targets'],
        rows.map(function (entry) {
          var template = entry.component_template || {};
          return h('tr', { key: String(entry.name) }, [
            cell(h('button', {
              type: 'button',
              class: 'ss-link-btn',
              'data-ss-component': String(entry.name),
            }, text(entry.name))),
            cell((template.index_patterns || []).join(', ')),
          ]);
        }),
        'No component template exists yet.'
      ));
      var buttons = document.querySelectorAll('[data-ss-component]');
      for (var i = 0; i < buttons.length; i += 1) {
        buttons[i].addEventListener('click', function (event) {
          var name = event.currentTarget.getAttribute('data-ss-component');
          get('/_component_template/' + encPath(name)).then(function (result) {
            if (!result.ok) {
              showError('os-component-error', refusal(result));
              openDrawer('os-component-drawer');
              return;
            }
            var entry = (result.body && result.body.component_templates && result.body.component_templates[0]) || {};
            var nameNode = document.getElementById('os-component-name');
            if (nameNode) nameNode.value = name;
            var bodyNode = document.getElementById('os-component-body');
            if (bodyNode) bodyNode.value = JSON.stringify(entry.component_template || {}, null, 2);
            openDrawer('os-component-drawer');
          });
        });
      }
      fresh('os-components-fresh', false);
    }).catch(function (error) {
      showError('os-components-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-components-fresh', true);
    });
  }

  function loadAliases() {
    return get('/_cat/aliases?format=json').then(function (result) {
      if (!result.ok) {
        failPanel('os-aliases-body', 'os-aliases-error', result);
        fresh('os-aliases-fresh', true);
        return;
      }
      clearError('os-aliases-error');
      var rows = result.body || [];
      mount('os-aliases-body', table(
        ['Alias', 'Index', 'Write index', 'Routing'],
        rows.map(function (row, index) {
          return h('tr', { key: String(row.alias) + ':' + String(row.index) + ':' + index }, [
            cell(text(row.alias)),
            cell(link('/ui/indices/' + encPath(row.index), text(row.index))),
            cell(text(row.is_write_index)),
            cell(text(row['routing.index'] || row['routing.search'])),
          ]);
        }),
        'No alias exists in this cluster.'
      ));
      fresh('os-aliases-fresh', false);
    }).catch(function (error) {
      showError('os-aliases-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-aliases-fresh', true);
    });
  }

  function policyState(row) {
    var state = row && row.state;
    var action = row && row.action;
    var step = row && row.step;
    return [
      state && state.name ? state.name : '—',
      action && action.name ? action.name : '—',
      step && step.name ? step.name : '—',
    ];
  }

  function explainRows(body, kind) {
    var rows = [];
    if (!body) return rows;
    var indices = body.indices || {};
    Object.keys(indices).forEach(function (index) {
      var row = indices[index] || {};
      if (row.managed === false) {
        rows.push({ index: index, kind: kind, managed: false, row: row });
      } else {
        rows.push({ index: index, kind: kind, managed: true, row: row });
      }
    });
    if (Array.isArray(body)) {
      body.forEach(function (row) {
        if (row && row.index) rows.push({ index: row.index, kind: kind, managed: row.managed !== false, row: row });
      });
    } else if (body.index && body.managed === false) {
      rows.push({ index: body.index, kind: kind, managed: false, row: body });
    }
    return rows;
  }

  function loadLifecycle() {
    return Promise.all([
      get('/_plugins/_ism/policies'),
      get('/_ilm/policy'),
      get('/_plugins/_ism/explain'),
      get('/_ilm/explain'),
    ]).then(function (results) {
      var bad = results.filter(function (r) { return !r.ok; });
      if (bad.length) {
        showError('os-lifecycle-error', refusal(bad[0]));
        fresh('os-lifecycle-fresh', true);
        return;
      }
      clearError('os-lifecycle-error');
      var policies = [];
      var ism = (results[0].body && results[0].body.policies) || [];
      ism.forEach(function (entry) {
        policies.push({ id: entry._id, kind: 'ISM', body: entry.policy });
      });
      var ilm = results[1].body || {};
      Object.keys(ilm).forEach(function (name) {
        policies.push({ id: name, kind: 'ILM', body: ilm[name] });
      });
      mount('os-policy-list', table(
        ['Policy', 'Kind', 'States', 'Default state'],
        policies.map(function (policy) {
          var body = policy.body || {};
          var states = (body.states || []).map(function (state) { return state.name; }).join(', ');
          return h('tr', { key: policy.kind + ':' + policy.id }, [
            cell(text(policy.id)),
            cell(policy.kind),
            cell(states || '—'),
            cell(text(body.default_state)),
          ]);
        }),
        'No lifecycle policy exists yet.'
      ));
      var explain = explainRows(results[2].body, 'ISM').concat(explainRows(results[3].body, 'ILM'));
      mount('os-policy-explain', table(
        ['Index', 'Manager', 'Managed', 'Policy', 'State', 'Action', 'Step'],
        explain.map(function (entry) {
          var triple = policyState(entry.row);
          return h('tr', { key: entry.kind + ':' + entry.index }, [
            cell(link('/ui/indices/' + encPath(entry.index), text(entry.index))),
            cell(entry.kind),
            cell(entry.managed ? 'yes' : 'no'),
            cell(text(entry.row && entry.row.policy_id)),
            cell(triple[0]),
            cell(triple[1]),
            cell(triple[2]),
          ]);
        }),
        'No index is managed by a lifecycle policy.'
      ));
      fresh('os-lifecycle-fresh', false);
    }).catch(function (error) {
      showError('os-lifecycle-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-lifecycle-fresh', true);
    });
  }

  function dataStreamsPage() {
    var filter = document.getElementById('os-streams-q');
    if (filter) filter.addEventListener('input', function () { loadStreams(); });
    var density = document.getElementById('os-stream-density');
    if (density) {
      density.checked = qs('density') === '1';
      document.body.classList.toggle('ss-density', density.checked);
      density.addEventListener('change', function () {
        setQs('density', density.checked ? '1' : '');
        document.body.classList.toggle('ss-density', density.checked);
      });
    }
    wireRefresh('os-streams-refresh', loadStreams);
    wireRefresh('os-templates-refresh', loadTemplates);
    wireRefresh('os-components-refresh', loadComponents);
    wireRefresh('os-aliases-refresh', loadAliases);
    wireRefresh('os-lifecycle-refresh', loadLifecycle);

    var createStream = document.getElementById('os-stream-create-open');
    if (createStream) createStream.addEventListener('click', function () { openDrawer('os-stream-create-drawer'); });
    var deleteStream = document.getElementById('os-stream-delete-open');
    if (deleteStream) deleteStream.addEventListener('click', function () { toggle('os-stream-delete-dialog-backdrop', true); });
    var createStreamSubmit = document.getElementById('os-stream-create-submit');
    if (createStreamSubmit) {
      createStreamSubmit.addEventListener('click', function () {
        var name = valueOf('os-stream-create-name');
        if (!name) { showError('os-stream-create-error', 'A data stream name is required.'); return; }
        var template = valueOf('os-stream-create-template');
        var pattern = valueOf('os-stream-create-pattern');
        var prepare = Promise.resolve(null);
        if (template || pattern) {
          if (!template || !pattern) {
            showError('os-stream-create-error', 'A template name and an index pattern are both required to create the template first.');
            return;
          }
          prepare = request('PUT', '/_index_template/' + encPath(template), {
            index_patterns: [pattern],
            data_stream: {},
            template: {},
          }).then(function (result) {
            if (!result.ok) { showError('os-stream-create-error', refusal(result)); return null; }
            clearError('os-stream-create-error');
            return result;
          });
        }
        prepare.then(function (prepared) {
          if (prepared === null && (template || pattern)) return;
          request('PUT', '/_data_stream/' + encPath(name), {}).then(function (result) {
            if (!result.ok) { showError('os-stream-create-error', refusal(result)); return; }
            clearError('os-stream-create-error');
            toggle('os-stream-create-drawer', false);
            K.toast('ok', 'Data stream ' + name + ' created.');
            loadStreams();
            loadTemplates();
          }).catch(function (error) {
            showError('os-stream-create-error', 'network error: ' + ((error && error.message) || error));
          });
        }).catch(function (error) {
          showError('os-stream-create-error', 'network error: ' + ((error && error.message) || error));
        });
      });
    }
    var deleteStreamConfirm = document.getElementById('os-stream-delete-confirm');
    if (deleteStreamConfirm) {
      deleteStreamConfirm.addEventListener('click', function () {
        var name = valueOf('os-stream-delete-name');
        if (!name) { showError('os-streams-error', 'A data stream name is required.'); return; }
        request('DELETE', '/_data_stream/' + encPath(name)).then(function (result) {
          if (!result.ok) { showError('os-streams-error', refusal(result)); return; }
          clearError('os-streams-error');
          toggle('os-stream-delete-dialog-backdrop', false);
          K.toast('ok', 'Data stream ' + name + ' deleted.');
          loadStreams();
        }).catch(function (error) {
          showError('os-streams-error', 'network error: ' + ((error && error.message) || error));
        });
      });
    }

    var templateOpen = document.getElementById('os-template-create-open');
    if (templateOpen) {
      templateOpen.addEventListener('click', function () {
        var nameNode = document.getElementById('os-template-name');
        if (nameNode) nameNode.value = '';
        openDrawer('os-template-drawer');
      });
    }
    var templateSubmit = document.getElementById('os-template-submit');
    if (templateSubmit) {
      templateSubmit.addEventListener('click', function () {
        var name = valueOf('os-template-name');
        var body = parseEditor('os-template-body', 'os-template-error', 'The template body');
        if (!name) { showError('os-template-error', 'A template name is required.'); return; }
        if (!body) return;
        request('PUT', '/_index_template/' + encPath(name), body).then(function (result) {
          if (!result.ok) { showError('os-template-error', refusal(result)); return; }
          clearError('os-template-error');
          toggle('os-template-drawer', false);
          K.toast('ok', 'Template ' + name + ' saved.');
          loadTemplates();
        }).catch(function (error) {
          showError('os-template-error', 'network error: ' + ((error && error.message) || error));
        });
      });
    }
    var templateDelete = document.getElementById('os-template-delete');
    if (templateDelete) {
      templateDelete.addEventListener('click', function () {
        var name = valueOf('os-template-name');
        if (!name) { showError('os-template-error', 'A template name is required.'); return; }
        request('DELETE', '/_index_template/' + encPath(name)).then(function (result) {
          if (!result.ok) { showError('os-template-error', refusal(result)); return; }
          clearError('os-template-error');
          toggle('os-template-drawer', false);
          K.toast('ok', 'Template ' + name + ' deleted.');
          loadTemplates();
        });
      });
    }

    var componentOpen = document.getElementById('os-component-create-open');
    if (componentOpen) {
      componentOpen.addEventListener('click', function () {
        var nameNode = document.getElementById('os-component-name');
        if (nameNode) nameNode.value = '';
        openDrawer('os-component-drawer');
      });
    }
    var componentSubmit = document.getElementById('os-component-submit');
    if (componentSubmit) {
      componentSubmit.addEventListener('click', function () {
        var name = valueOf('os-component-name');
        var body = parseEditor('os-component-body', 'os-component-error', 'The component body');
        if (!name) { showError('os-component-error', 'A component name is required.'); return; }
        if (!body) return;
        request('PUT', '/_component_template/' + encPath(name), body).then(function (result) {
          if (!result.ok) { showError('os-component-error', refusal(result)); return; }
          clearError('os-component-error');
          toggle('os-component-drawer', false);
          K.toast('ok', 'Component ' + name + ' saved.');
          loadComponents();
        });
      });
    }
    var componentDelete = document.getElementById('os-component-delete');
    if (componentDelete) {
      componentDelete.addEventListener('click', function () {
        var name = valueOf('os-component-name');
        if (!name) { showError('os-component-error', 'A component name is required.'); return; }
        request('DELETE', '/_component_template/' + encPath(name)).then(function (result) {
          if (!result.ok) { showError('os-component-error', refusal(result)); return; }
          clearError('os-component-error');
          toggle('os-component-drawer', false);
          K.toast('ok', 'Component ' + name + ' deleted.');
          loadComponents();
        });
      });
    }

    var aliasOpen = document.getElementById('os-alias-create-open');
    if (aliasOpen) aliasOpen.addEventListener('click', function () { openDrawer('os-alias-drawer'); });
    var aliasSubmit = document.getElementById('os-alias-submit');
    if (aliasSubmit) {
      aliasSubmit.addEventListener('click', function () {
        var index = valueOf('os-alias-index');
        var name = valueOf('os-alias-name');
        if (!index || !name) { showError('os-alias-error', 'Both the index and the alias name are required.'); return; }
        var body = checked('os-alias-write-index') ? { is_write_index: true } : {};
        request('PUT', '/' + encPath(index) + '/_alias/' + encPath(name), body).then(function (result) {
          if (!result.ok) { showError('os-alias-error', refusal(result)); return; }
          clearError('os-alias-error');
          toggle('os-alias-drawer', false);
          K.toast('ok', 'Alias ' + name + ' created.');
          loadAliases();
        });
      });
    }
    var aliasDeleteConfirm = document.getElementById('os-alias-delete-confirm');
    if (aliasDeleteConfirm) {
      aliasDeleteConfirm.addEventListener('click', function () {
        var index = valueOf('os-alias-delete-index');
        var name = valueOf('os-alias-delete-name');
        if (!index || !name) { showError('os-alias-delete-error', 'Both the index and the alias name are required.'); return; }
        request('DELETE', '/' + encPath(index) + '/_alias/' + encPath(name)).then(function (result) {
          if (!result.ok) { showError('os-alias-delete-error', refusal(result)); return; }
          clearError('os-alias-delete-error');
          toggle('os-alias-delete-dialog-backdrop', false);
          K.toast('ok', 'Alias ' + name + ' deleted.');
          loadAliases();
        });
      });
    }

    var policyOpen = document.getElementById('os-policy-create-open');
    if (policyOpen) policyOpen.addEventListener('click', function () { openDrawer('os-policy-drawer'); });
    var policySubmit = document.getElementById('os-policy-submit');
    if (policySubmit) {
      policySubmit.addEventListener('click', function () {
        var id = valueOf('os-policy-id');
        var kind = valueOf('os-policy-kind') || 'ism';
        var body = parseEditor('os-policy-body', 'os-policy-error', 'The policy body');
        if (!id) { showError('os-policy-error', 'A policy id is required.'); return; }
        if (!body) return;
        var path = kind === 'ilm'
          ? '/_ilm/policy/' + encPath(id)
          : '/_plugins/_ism/policies/' + encPath(id);
        request('PUT', path, body).then(function (result) {
          if (!result.ok) { showError('os-policy-error', refusal(result)); return; }
          clearError('os-policy-error');
          toggle('os-policy-drawer', false);
          K.toast('ok', 'Policy ' + id + ' saved.');
          loadLifecycle();
        });
      });
    }
    var policyDelete = document.getElementById('os-policy-delete');
    if (policyDelete) {
      policyDelete.addEventListener('click', function () {
        var id = valueOf('os-policy-id');
        var kind = valueOf('os-policy-kind') || 'ism';
        if (!id) { showError('os-policy-error', 'A policy id is required.'); return; }
        var path = kind === 'ilm'
          ? '/_ilm/policy/' + encPath(id)
          : '/_plugins/_ism/policies/' + encPath(id);
        request('DELETE', path).then(function (result) {
          if (!result.ok) { showError('os-policy-error', refusal(result)); return; }
          clearError('os-policy-error');
          toggle('os-policy-drawer', false);
          K.toast('ok', 'Policy ' + id + ' deleted.');
          loadLifecycle();
        });
      });
    }
    var attach = document.getElementById('os-policy-attach');
    if (attach) {
      attach.addEventListener('click', function () {
        var index = valueOf('os-policy-attach-index');
        var policy = valueOf('os-policy-attach-id');
        if (!index || !policy) { showError('os-lifecycle-error', 'An index and a policy id are required.'); return; }
        request('POST', '/_plugins/_ism/add/' + encPath(index), { policy_id: policy }).then(function (result) {
          if (!result.ok) { showError('os-lifecycle-error', refusal(result)); return; }
          clearError('os-lifecycle-error');
          K.toast('ok', 'Policy attached to ' + index + '.');
          loadLifecycle();
        });
      });
    }
    var detach = document.getElementById('os-policy-detach');
    if (detach) {
      detach.addEventListener('click', function () {
        var index = valueOf('os-policy-attach-index');
        if (!index) { showError('os-lifecycle-error', 'An index is required.'); return; }
        request('POST', '/_plugins/_ism/remove/' + encPath(index), {}).then(function (result) {
          if (!result.ok) { showError('os-lifecycle-error', refusal(result)); return; }
          clearError('os-lifecycle-error');
          K.toast('ok', 'Policy removed from ' + index + '.');
          loadLifecycle();
        });
      });
    }

    var rollover = function (dryRun) {
      var target = valueOf('os-rollover-target');
      var next = valueOf('os-rollover-new-index');
      var body = parseEditor('os-rollover-conditions', 'os-rollover-error', 'The rollover conditions');
      if (!target) { showError('os-rollover-error', 'A data stream or alias is required.'); return; }
      if (!body) return;
      var path = '/' + encPath(target) + '/_rollover' + (next ? '/' + encPath(next) : '');
      if (dryRun) path += '?dry_run=true';
      request('POST', path, body).then(function (result) {
        if (!result.ok) { failPanel('os-rollover-body', 'os-rollover-error', result); return; }
        clearError('os-rollover-error');
        showJson('os-rollover-body', result.body);
        if (!dryRun) {
          K.toast('ok', 'Rolled over ' + target + '.');
          loadStreams();
        }
      }).catch(function (error) {
        showError('os-rollover-error', 'network error: ' + ((error && error.message) || error));
      });
    };
    var dryRun = document.getElementById('os-rollover-dry-run');
    if (dryRun) dryRun.addEventListener('click', function () { rollover(true); });
    var run = document.getElementById('os-rollover-run');
    if (run) run.addEventListener('click', function () { rollover(false); });

    wireCloseButtons();
    loadStreams();
    loadTemplates();
    loadComponents();
    loadAliases();
    loadLifecycle();
  }

  /* ----------------------------------------------------------------- ingest */

  function loadPipelines() {
    return get('/_ingest/pipeline').then(function (result) {
      if (!result.ok) {
        failPanel('os-pipeline-list', 'os-ingest-error', result);
        fresh('os-ingest-fresh', true);
        return;
      }
      clearError('os-ingest-error');
      var pipelines = result.body || {};
      var names = Object.keys(pipelines).sort();
      mount('os-pipeline-list', table(
        ['Pipeline', 'Description', 'Processors'],
        names.map(function (name) {
          var body = pipelines[name] || {};
          var processors = (body.processors || []).map(function (processor) {
            return Object.keys(processor)[0] || '?';
          });
          return h('tr', { key: name }, [
            cell(h('button', {
              type: 'button',
              class: 'ss-link-btn',
              'data-ss-pipeline': name,
            }, name)),
            cell(text(body.description)),
            cell(processors.join(', ')),
          ]);
        }),
        'No ingest pipeline exists yet.'
      ));
      var buttons = document.querySelectorAll('[data-ss-pipeline]');
      for (var i = 0; i < buttons.length; i += 1) {
        buttons[i].addEventListener('click', function (event) {
          var name = event.currentTarget.getAttribute('data-ss-pipeline');
          get('/_ingest/pipeline/' + encPath(name)).then(function (result) {
            if (!result.ok) {
              showError('os-pipeline-error', refusal(result));
              openDrawer('os-pipeline-drawer');
              return;
            }
            var idNode = document.getElementById('os-pipeline-id');
            if (idNode) idNode.value = name;
            var bodyNode = document.getElementById('os-pipeline-body');
            if (bodyNode) bodyNode.value = JSON.stringify(result.body || {}, null, 2);
            openDrawer('os-pipeline-drawer');
          });
        });
      }
      fresh('os-ingest-fresh', false);
    }).catch(function (error) {
      showError('os-ingest-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-ingest-fresh', true);
    });
  }

  function loadIngestNodes() {
    return get('/_nodes/ingest').then(function (result) {
      if (!result.ok) {
        failPanel('os-ingest-nodes-body', 'os-ingest-error', result);
        fresh('os-ingest-nodes-fresh', true);
        return;
      }
      clearError('os-ingest-error');
      var nodes = (result.body && result.body.nodes) || {};
      var ids = Object.keys(nodes);
      var rows = [];
      ids.forEach(function (id) {
        var node = nodes[id] || {};
        var ingest = node.ingest || {};
        var processors = (ingest.processors || []).map(function (entry) {
          return entry.type + (entry.unavailable ? ' (unavailable)' : '');
        });
        rows.push({ id: id, name: node.name, processors: processors });
      });
      mount('os-ingest-nodes-body', table(
        ['Node', 'Processors'],
        rows.map(function (row) {
          return h('tr', { key: row.id }, [
            cell(link('/ui/nodes/' + encPath(row.id), text(row.name || row.id))),
            cell(row.processors.join(', ')),
          ]);
        }),
        'No ingest-capable node answered.'
      ));
      fresh('os-ingest-nodes-fresh', false);
    }).catch(function (error) {
      showError('os-ingest-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-ingest-nodes-fresh', true);
    });
  }

  function simulatePipeline() {
    var id = valueOf('os-simulate-id');
    var docs = parseEditor('os-simulate-docs', 'os-simulate-error', 'The documents');
    if (!docs) return;
    var body;
    if (id) {
      body = docs;
    } else {
      var inline = parseEditor('os-simulate-inline', 'os-simulate-error', 'The inline pipeline');
      if (!inline) return;
      body = { pipeline: inline, docs: docs.docs || [] };
    }
    if (checked('os-simulate-verbose')) body.verbose = true;
    var path = id
      ? '/_ingest/pipeline/' + encPath(id) + '/_simulate'
      : '/_ingest/pipeline/_simulate';
    request('POST', path, body).then(function (result) {
      if (!result.ok) { failPanel('os-simulate-body', 'os-simulate-error', result); return; }
      clearError('os-simulate-error');
      showJson('os-simulate-body', result.body);
      fresh('os-simulate-fresh', false);
    }).catch(function (error) {
      showError('os-simulate-error', 'network error: ' + ((error && error.message) || error));
    });
  }

  function ingestPage() {
    wireRefresh('os-ingest-refresh', loadPipelines);
    wireRefresh('os-ingest-nodes-refresh', loadIngestNodes);
    var createOpen = document.getElementById('os-pipeline-create-open');
    if (createOpen) {
      createOpen.addEventListener('click', function () {
        var idNode = document.getElementById('os-pipeline-id');
        if (idNode) idNode.value = '';
        openDrawer('os-pipeline-drawer');
      });
    }
    var submit = document.getElementById('os-pipeline-submit');
    if (submit) {
      submit.addEventListener('click', function () {
        var id = valueOf('os-pipeline-id');
        var body = parseEditor('os-pipeline-body', 'os-pipeline-error', 'The pipeline body');
        if (!id) { showError('os-pipeline-error', 'A pipeline id is required.'); return; }
        if (!body) return;
        request('PUT', '/_ingest/pipeline/' + encPath(id), body).then(function (result) {
          if (!result.ok) { showError('os-pipeline-error', refusal(result)); return; }
          clearError('os-pipeline-error');
          toggle('os-pipeline-drawer', false);
          K.toast('ok', 'Pipeline ' + id + ' saved.');
          loadPipelines();
        });
      });
    }
    var remove = document.getElementById('os-pipeline-delete');
    if (remove) {
      remove.addEventListener('click', function () {
        var id = valueOf('os-pipeline-id');
        if (!id) { showError('os-pipeline-error', 'A pipeline id is required.'); return; }
        request('DELETE', '/_ingest/pipeline/' + encPath(id)).then(function (result) {
          if (!result.ok) { showError('os-pipeline-error', refusal(result)); return; }
          clearError('os-pipeline-error');
          toggle('os-pipeline-drawer', false);
          K.toast('ok', 'Pipeline ' + id + ' deleted.');
          loadPipelines();
        });
      });
    }
    var simulate = document.getElementById('os-simulate-run');
    if (simulate) simulate.addEventListener('click', simulatePipeline);
    wireCloseButtons();
    loadPipelines();
    loadIngestNodes();
  }

  /* ------------------------------------------------------------- workbench */

  var WB_HISTORY_KEY = 'ss.wb.history';
  var WB_SAVED_KEY = 'ss.wb.saved';

  function workbenchTarget() {
    var language = valueOf('os-wb-language') || 'dsl';
    var target = valueOf('os-wb-target');
    var path = language === 'dsl'
      ? '/' + encPath(target || '_all') + '/_search'
      : '/_plugins/_' + language;
    return { language: language, target: target, path: path };
  }

  function workbenchBody(errorId) {
    var parsed = parseEditor('os-wb-body', errorId, 'The query body');
    if (!parsed) return null;
    return parsed;
  }

  function renderEmitted() {
    var call = workbenchTarget();
    var body = valueOf('os-wb-body');
    mount('os-wb-emitted-body', h('pre', { class: 'ss-json' }, [
      'POST ' + call.path + '\n' + body,
    ]));
    if (call.language === 'dsl' && !call.target) {
      var status = document.getElementById('os-wb-body-status');
      if (status) status.textContent = 'choose a target before running DSL';
    }
  }

  function curlFor(call, parsed) {
    return 'curl -sS -X POST "' + window.location.origin + BASE + call.path +
      '" -H "Content-Type: application/json" -d \'' + JSON.stringify(parsed) + '\'';
  }

  function hitsTable(hits, fields) {
    if (!hits.length) return h('p', { class: 'ss-empty' }, 'The query returned no document.');
    return table(
      ['Index', 'Id', 'Score', 'Document'],
      hits.map(function (hit) {
        var source = hit._source == null ? {} : hit._source;
        var names = fields && fields.length ? fields : Object.keys(source);
        return h('tr', { key: String(hit._index) + ':' + String(hit._id) }, [
          cell(text(hit._index)),
          cell(text(hit._id)),
          cell(num(hit._score)),
          cell(h('details', {}, [
            h('summary', {}, names.length + ' field' + (names.length === 1 ? '' : 's')),
            h('pre', { class: 'ss-json' }, [JSON.stringify(source, null, 2)]),
          ])),
        ]);
      }),
      'The query returned no document.'
    );
  }

  function aggsBlock(aggregations, hits) {
    var children = [];
    var total = hits && hits.total;
    children.push(kv([
      ['Total', h('span', { class: 'mono' }, num(total && typeof total === 'object' ? total.value : total))],
    ]));
    if (aggregations && Object.keys(aggregations).length) {
      children.push(h('pre', { class: 'ss-json' }, [JSON.stringify(aggregations, null, 2)]));
    }
    return h('div', { class: 'ss-stack' }, children);
  }

  function runWorkbench(validateOnly) {
    clearError('os-wb-error');
    var call = workbenchTarget();
    if (call.language === 'dsl' && !call.target) {
      showError('os-wb-error', 'Choose an index, alias or data stream before running DSL.');
      return;
    }
    var body = workbenchBody('os-wb-error');
    if (!body) return;
    if (call.language === 'dsl' && checked('os-wb-profile')) {
      body.profile = true;
    }
    var path = call.path + (validateOnly && call.language !== 'dsl' ? '/_explain' : '');
    if (validateOnly && call.language === 'dsl' && body.size == null) {
      body.size = 0;
    }
    request('POST', path, body).then(function (result) {
      if (!result.ok) {
        failPanel('os-wb-summary', 'os-wb-error', result);
        mount('os-wb-explain', h('p', { class: 'ss-empty' }, 'No answer: ' + refusal(result)));
        return;
      }
      clearError('os-wb-error');
      var answer = result.body || {};
      if (validateOnly) {
        mount('os-wb-explain', h('pre', { class: 'ss-json' }, [JSON.stringify(answer, null, 2)]));
        if (call.language === 'dsl') {
          mount('os-wb-summary', aggsBlock(null, answer.hits || {}));
          mount('os-wb-hits', hitsTable(((answer.hits && answer.hits.hits) || []), null));
        } else {
          mount('os-wb-summary', h('p', { class: 'hint' }, 'The plan above is what the server will execute for this statement.'));
        }
        fresh('os-wb-fresh', false);
        return;
      }
      var hits = answer.hits || {};
      mount('os-wb-summary', aggsBlock(answer.aggregations, hits));
      mount('os-wb-hits', hitsTable(hits.hits || [], null));
      mount('os-wb-aggs', answer.aggregations
        ? h('details', {}, [
          h('summary', {}, 'Aggregations as returned'),
          h('pre', { class: 'ss-json' }, [JSON.stringify(answer.aggregations, null, 2)]),
        ])
        : h('p', { class: 'ss-empty' }, 'The query has no aggregation.'));
      if (answer.schema || answer.datarows) {
        mount('os-wb-aggs', h('pre', { class: 'ss-json' }, [JSON.stringify(answer, null, 2)]));
      }
      var curl = curlFor(call, body);
      var curlNode = document.getElementById('os-wb-curl-text');
      if (curlNode) curlNode.value = curl;
      var curlNote = document.getElementById('os-wb-curl-note');
      if (curlNote) curlNote.textContent = 'the same request the console sent';
      var next = document.getElementById('os-wb-next');
      if (next) {
        var total = typeof hits.total === 'object' ? hits.total.value : hits.total;
        var from = Number(body.from || 0);
        var size = Number(body.size || 10);
        next.hidden = !(total > from + size);
      }
      var entry = {
        at: new Date().toISOString(),
        language: call.language,
        path: call.path,
        body: JSON.stringify(body),
      };
      var history = store(WB_HISTORY_KEY, []);
      history.unshift(entry);
      persist(WB_HISTORY_KEY, history.slice(0, 10));
      renderHistory();
      clearError('os-wb-expl');
      fresh('os-wb-fresh', false);
    }).catch(function (error) {
      showError('os-wb-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-wb-fresh', true);
    });
  }

  function renderHistory() {
    var history = store(WB_HISTORY_KEY, []);
    mount('os-wb-history-body', history.length
      ? h('ol', { class: 'ss-list' }, history.map(function (entry, index) {
        return h('li', { key: entry.at + ':' + index }, [
          h('button', {
            type: 'button',
            class: 'ss-link-btn',
            'data-ss-history': String(index),
          }, entry.language + ' ' + entry.path),
          ' ',
          h('span', { class: 'muted' }, entry.at.replace('T', ' ').slice(0, 19)),
        ]);
      }))
      : h('p', { class: 'ss-empty' }, 'Nothing executed in this browser yet.'));
    var buttons = document.querySelectorAll('[data-ss-history]');
    for (var i = 0; i < buttons.length; i += 1) {
      buttons[i].addEventListener('click', function (event) {
        var entry = store(WB_HISTORY_KEY, [])[Number(event.currentTarget.getAttribute('data-ss-history'))];
        if (!entry) return;
        var language = document.getElementById('os-wb-language');
        if (language) language.value = entry.language;
        var bodyNode = document.getElementById('os-wb-body');
        if (bodyNode) bodyNode.value = entry.body;
        renderEmitted();
      });
    }
  }

  function renderSavedQueries() {
    var saved = store(WB_SAVED_KEY, []);
    mount('os-wb-saved-body', saved.length
      ? h('ul', { class: 'ss-list' }, saved.map(function (entry, index) {
        return h('li', { key: entry.name + ':' + index }, [
          h('button', {
            type: 'button',
            class: 'ss-link-btn',
            'data-ss-saved': String(index),
          }, entry.name),
          ' ',
          h('span', { class: 'muted' }, entry.language + ' ' + entry.path),
        ]);
      }))
      : h('p', { class: 'ss-empty' }, 'No saved query in this browser.'));
    var buttons = document.querySelectorAll('[data-ss-saved]');
    for (var i = 0; i < buttons.length; i += 1) {
      buttons[i].addEventListener('click', function (event) {
        var entry = store(WB_SAVED_KEY, [])[Number(event.currentTarget.getAttribute('data-ss-saved'))];
        if (!entry) return;
        var language = document.getElementById('os-wb-language');
        if (language) language.value = entry.language;
        var bodyNode = document.getElementById('os-wb-body');
        if (bodyNode) bodyNode.value = entry.body;
        renderEmitted();
      });
    }
  }

  function workbenchPage() {
    loadTargets('os-wb-target', qs('target'));
    var body = document.getElementById('os-wb-body');
    if (body) body.addEventListener('input', renderEmitted);
    var target = document.getElementById('os-wb-target');
    if (target) {
      target.addEventListener('change', function () {
        setQs('target', target.value);
        renderEmitted();
      });
    }
    var language = document.getElementById('os-wb-language');
    if (language) language.addEventListener('change', renderEmitted);
    var run = document.getElementById('os-wb-run');
    if (run) run.addEventListener('click', function () { runWorkbench(false); });
    var validate = document.getElementById('os-wb-validate');
    if (validate) validate.addEventListener('click', function () { runWorkbench(true); });
    var next = document.getElementById('os-wb-next');
    if (next) {
      next.addEventListener('click', function () {
        var bodyNode = document.getElementById('os-wb-body');
        if (!bodyNode) return;
        var parsed = workbenchBody('os-wb-error');
        if (!parsed) return;
        var size = Number(parsed.size || 10);
        parsed.from = Number(parsed.from || 0) + size;
        bodyNode.value = JSON.stringify(parsed, null, 2);
        runWorkbench(false);
      });
    }
    var curl = document.getElementById('os-wb-curl');
    if (curl) {
      curl.addEventListener('click', function () {
        var curlNode = document.getElementById('os-wb-curl-text');
        var text = curlNode ? curlNode.value : '';
        if (!text) {
          var call = workbenchTarget();
          var parsed = workbenchBody('os-wb-error');
          if (!parsed) return;
          text = curlFor(call, parsed);
          if (curlNode) curlNode.value = text;
        }
        if (navigator.clipboard && navigator.clipboard.writeText) {
          navigator.clipboard.writeText(text).then(function () {
            K.toast('ok', 'curl copied.');
          }).catch(function () {
            K.toast('bad', 'Clipboard refused; the curl text is in the field below the editor.');
          });
        } else if (curlNode) {
          curlNode.focus();
          curlNode.select();
          K.toast('ok', 'curl selected; copy it with the keyboard.');
        }
      });
    }
    var save = document.getElementById('os-wb-save');
    if (save) {
      save.addEventListener('click', function () {
        var name = window.prompt('Name this query');
        if (!name) return;
        var call = workbenchTarget();
        var saved = store(WB_SAVED_KEY, []);
        saved.unshift({
          name: name,
          language: call.language,
          path: call.path,
          body: valueOf('os-wb-body'),
        });
        persist(WB_SAVED_KEY, saved.slice(0, 20));
        renderSavedQueries();
        K.toast('ok', 'Query saved in this browser.');
      });
    }
    var clear = document.getElementById('os-wb-history-clear');
    if (clear) {
      clear.addEventListener('click', function () {
        persist(WB_HISTORY_KEY, []);
        renderHistory();
      });
    }
    renderEmitted();
    renderHistory();
    renderSavedQueries();
  }

  /* --------------------------------------------------------------- discover */

  var DISC_FIELDS = [];
  var DISC_FIELD_TYPES = {};
  var DISC_FILTERS = [];
  var DISC_SEQ = 0;
  var DISC_SAVED_KEY = 'ss.discover.saved';

  function discoverIndex() {
    return valueOf('os-disc-index');
  }

  function discoverFiltersBody() {
    var filters = [];
    DISC_FILTERS.forEach(function (row) {
      if (!row.field) return;
      if (row.op === 'exists') {
        filters.push({ exists: { field: row.field } });
        return;
      }
      if (row.op === 'range') {
        if (!row.value) return;
        var range = {};
        var types = DISC_FIELD_TYPES[row.field] || [];
        var isTime = types.some(function (type) {
          return type === 'date' || type === 'date_nanos';
        });
        range[row.field] = { gte: isTime ? timeBound(row.value) : row.value };
        filters.push({ range: range });
        return;
      }
      if (!row.value) return;
      var clause = {};
      var inner = {};
      inner[row.field] = row.value;
      clause[row.op] = inner;
      filters.push(clause);
    });
    var timeField = valueOf('os-disc-time-field');
    if (timeField) {
      var span = {};
      span[timeField] = {
        gte: timeBound(valueOf('os-disc-from') || 'now-7d'),
        lte: timeBound(valueOf('os-disc-to') || 'now'),
      };
      filters.push({ range: span });
    }
    return filters;
  }

  function discoverBody() {
    var body = {
      size: Math.max(1, Math.min(200, Number(valueOf('os-disc-size')) || 25)),
      query: { bool: { filter: discoverFiltersBody() } },
    };
    var timeField = valueOf('os-disc-time-field');
    if (timeField) {
      body.aggs = {
        ss_time: {
          date_histogram: {
            field: timeField,
            fixed_interval: valueOf('os-disc-interval') === 'auto' ? '1d' : valueOf('os-disc-interval'),
            min_doc_count: 0,
          },
        },
      };
    }
    return body;
  }

  function previewDiscover() {
    showJson('os-disc-dsl-body', discoverBody());
  }

  function renderFilterRows() {
    mount('os-disc-filters', DISC_FILTERS.length
      ? h('div', { class: 'ss-stack' }, DISC_FILTERS.map(function (row) {
        return h('div', { class: 'row', key: row.id }, [
          h('p', { class: 'ss-field' }, [
            h('label', { for: 'os-disc-filter-' + row.id + '-field' }, 'Field'),
            h('input', {
              class: 'ss-input',
              id: 'os-disc-filter-' + row.id + '-field',
              type: 'text',
              value: row.field,
              autocomplete: 'off',
              'data-ss-filter-field': row.id,
            }, []),
          ]),
          h('p', { class: 'ss-field' }, [
            h('label', { for: 'os-disc-filter-' + row.id + '-op' }, 'Operator'),
            h('select', {
              class: 'ss-select',
              id: 'os-disc-filter-' + row.id + '-op',
              'data-ss-filter-op': row.id,
            }, ['term', 'match', 'range', 'exists'].map(function (op) {
              return h('option', { value: op, selected: op === row.op }, op);
            })),
          ]),
          h('p', { class: 'ss-field' }, [
            h('label', { for: 'os-disc-filter-' + row.id + '-value' }, 'Value'),
            h('input', {
              class: 'ss-input',
              id: 'os-disc-filter-' + row.id + '-value',
              type: 'text',
              value: row.value,
              autocomplete: 'off',
              'data-ss-filter-value': row.id,
            }, []),
          ]),
          h('button', {
            type: 'button',
            class: 'secondary',
            'data-ss-filter-remove': row.id,
          }, 'Remove'),
        ]);
      }))
      : h('p', { class: 'ss-empty' }, 'No filter. Add one to narrow the query; every row becomes a real Query DSL clause.'));

    var fields = document.querySelectorAll('[data-ss-filter-field]');
    for (var i = 0; i < fields.length; i += 1) {
      fields[i].addEventListener('input', function (event) {
        var row = filterById(event.currentTarget.getAttribute('data-ss-filter-field'));
        if (row) row.field = event.currentTarget.value;
        previewDiscover();
      });
    }
    var ops = document.querySelectorAll('[data-ss-filter-op]');
    for (var o = 0; o < ops.length; o += 1) {
      ops[o].addEventListener('change', function (event) {
        var row = filterById(event.currentTarget.getAttribute('data-ss-filter-op'));
        if (row) row.op = event.currentTarget.value;
        previewDiscover();
      });
    }
    var values = document.querySelectorAll('[data-ss-filter-value]');
    for (var v = 0; v < values.length; v += 1) {
      values[v].addEventListener('input', function (event) {
        var row = filterById(event.currentTarget.getAttribute('data-ss-filter-value'));
        if (row) row.value = event.currentTarget.value;
        previewDiscover();
      });
    }
    var removers = document.querySelectorAll('[data-ss-filter-remove]');
    for (var r = 0; r < removers.length; r += 1) {
      removers[r].addEventListener('click', function (event) {
        var id = event.currentTarget.getAttribute('data-ss-filter-remove');
        DISC_FILTERS = DISC_FILTERS.filter(function (row) { return row.id !== id; });
        renderFilterRows();
        previewDiscover();
      });
    }
  }

  function filterById(id) {
    for (var i = 0; i < DISC_FILTERS.length; i += 1) {
      if (DISC_FILTERS[i].id === id) return DISC_FILTERS[i];
    }
    return null;
  }

  function fieldEntries(fields, onlyDates) {
    return Object.keys(fields || {}).filter(function (path) {
      if (!onlyDates) return true;
      var types = fields[path] || {};
      return Object.keys(types).some(function (type) {
        return type === 'date' || type === 'date_nanos';
      });
    }).sort().map(function (path) {
      var types = Object.keys(fields[path] || {}).join(', ');
      return { value: path, label: path + ' — ' + types };
    });
  }

  function loadDiscoverFields() {
    var index = discoverIndex();
    if (!index) {
      mount('os-disc-fields-body', h('p', { class: 'ss-empty' }, 'Choose an index, alias or data stream first.'));
      fresh('os-disc-fields-fresh', false);
      return;
    }
    return get('/' + encPath(index) + '/_field_caps').then(function (result) {
      if (!result.ok) {
        failPanel('os-disc-fields-body', 'os-disc-error', result);
        fresh('os-disc-fields-fresh', true);
        return;
      }
      clearError('os-disc-error');
      var fields = (result.body && result.body.fields) || {};
      DISC_FIELDS = fieldEntries(fields, false);
      DISC_FIELD_TYPES = {};
      Object.keys(fields).forEach(function (path) {
        DISC_FIELD_TYPES[path] = Object.keys(fields[path] || {});
      });
      mount('os-disc-fields-body', table(
        ['Field', 'Types', 'Searchable', 'Aggregatable'],
        DISC_FIELDS.map(function (entry) {
          var types = fields[entry.value] || {};
          var names = Object.keys(types);
          var searchable = names.some(function (n) { return types[n].searchable; });
          var aggregatable = names.some(function (n) { return types[n].aggregatable; });
          return h('tr', { key: entry.value }, [
            cell(entry.value),
            cell(names.join(', ')),
            cell(searchable ? 'yes' : 'no'),
            cell(aggregatable ? 'yes' : 'no'),
          ]);
        }),
        'The index reports no field.'
      ));
      var timeField = document.getElementById('os-disc-time-field');
      if (timeField) {
        var dates = fieldEntries(fields, true);
        fillOptions('os-disc-time-field', dates, 'no time filter');
        if (!timeField.value && dates.length) timeField.value = dates[0].value;
      }
      fresh('os-disc-fields-fresh', false);
      previewDiscover();
    }).catch(function (error) {
      showError('os-disc-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-disc-fields-fresh', true);
    });
  }

  function renderDiscoverSaved() {
    var saved = store(DISC_SAVED_KEY, []);
    mount('os-disc-saved-body', saved.length
      ? h('ul', { class: 'ss-list' }, saved.map(function (entry, index) {
        return h('li', { key: entry.name + ':' + index }, [
          h('button', {
            type: 'button',
            class: 'ss-link-btn',
            'data-ss-disc-saved': String(index),
          }, entry.name),
          ' ',
          h('span', { class: 'muted' }, entry.index),
        ]);
      }))
      : h('p', { class: 'ss-empty' }, 'No saved search in this browser.'));
    var buttons = document.querySelectorAll('[data-ss-disc-saved]');
    for (var i = 0; i < buttons.length; i += 1) {
      buttons[i].addEventListener('click', function (event) {
        var entry = store(DISC_SAVED_KEY, [])[Number(event.currentTarget.getAttribute('data-ss-disc-saved'))];
        if (!entry) return;
        var select = document.getElementById('os-disc-index');
        if (select) select.value = entry.index || '';
        DISC_FILTERS = (entry.filters || []).map(function (row) {
          DISC_SEQ += 1;
          return { id: 'f' + DISC_SEQ, field: row.field, op: row.op, value: row.value };
        });
        renderFilterRows();
        ['os-disc-from', 'os-disc-to', 'os-disc-size'].forEach(function (id) {
          var node = document.getElementById(id);
          if (node && entry[id.replace('os-disc-', '')] != null) node.value = entry[id.replace('os-disc-', '')];
        });
        var loading = loadDiscoverFields();
        if (loading && loading.then) loading.then(runDiscover);
        else runDiscover();
      });
    }
  }

  function runDiscover() {
    var index = discoverIndex();
    if (!index) {
      showError('os-disc-error', 'Choose an index, alias or data stream.');
      return;
    }
    clearError('os-disc-error');
    var body = discoverBody();
    previewDiscover();
    request('POST', '/' + encPath(index) + '/_search', body).then(function (result) {
      if (!result.ok) {
        failPanel('os-disc-results-body', 'os-disc-error', result);
        mount('os-disc-total', h('p', { class: 'ss-empty' }, 'No result: ' + refusal(result)));
        fresh('os-disc-fresh', true);
        return;
      }
      clearError('os-disc-error');
      var answer = result.body || {};
      var hits = answer.hits || {};
      var total = typeof hits.total === 'object' ? hits.total.value : hits.total;
      mount('os-disc-total', h('p', { class: 'ss-total' }, [
        h('strong', {}, num(total)),
        ' document' + (Number(total) === 1 ? '' : 's') + ' matched.',
      ]));
      mount('os-disc-results-body', hitsTable(hits.hits || [], null));
      var buckets = ((answer.aggregations || {}).ss_time || {}).buckets || [];
      mount('os-disc-histogram-body', buckets.length
        ? h('div', { class: 'ss-stack' }, [
          lineChart(buckets.map(function (bucket) {
            return { label: String(bucket.key_as_string || bucket.key).slice(0, 10), value: bucket.doc_count };
          }), 'Documents per interval for ' + index, true),
          h('details', {}, [
            h('summary', {}, 'Table twin'),
            chartTable(buckets.map(function (bucket) {
              return { label: String(bucket.key_as_string || bucket.key), value: bucket.doc_count };
            }), 'Documents'),
          ]),
        ])
        : h('p', { class: 'ss-empty' }, 'Choose a time field to draw the histogram.'));
      fresh('os-disc-fresh', false);
    }).catch(function (error) {
      showError('os-disc-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-disc-fresh', true);
    });
  }

  function discoverPage() {
    loadTargets('os-disc-index', qs('index'));
    var index = document.getElementById('os-disc-index');
    if (index) {
      index.addEventListener('change', function () {
        setQs('index', index.value);
        loadDiscoverFields();
        previewDiscover();
      });
    }
    ['os-disc-time-field', 'os-disc-interval', 'os-disc-from', 'os-disc-to', 'os-disc-size'].forEach(function (id) {
      var node = document.getElementById(id);
      if (!node) return;
      node.addEventListener(node.tagName === 'SELECT' ? 'change' : 'input', previewDiscover);
    });
    var add = document.getElementById('os-disc-add-filter');
    if (add) add.addEventListener('click', function () { addFilterRow(); });
    var clear = document.getElementById('os-disc-clear-filters');
    if (clear) {
      clear.addEventListener('click', function () {
        DISC_FILTERS = [];
        renderFilterRows();
        previewDiscover();
      });
    }
    var refresh = document.getElementById('os-disc-refresh');
    if (refresh) refresh.addEventListener('click', runDiscover);
    var save = document.getElementById('os-disc-save-search');
    if (save) {
      save.addEventListener('click', function () {
        var name = window.prompt('Name this search');
        if (!name) return;
        var saved = store(DISC_SAVED_KEY, []);
        saved.unshift({
          name: name,
          index: discoverIndex(),
          filters: DISC_FILTERS.map(function (row) {
            return { field: row.field, op: row.op, value: row.value };
          }),
          from: valueOf('os-disc-from'),
          to: valueOf('os-disc-to'),
          size: valueOf('os-disc-size'),
        });
        persist(DISC_SAVED_KEY, saved.slice(0, 20));
        renderDiscoverSaved();
        K.toast('ok', 'Search saved in this browser.');
      });
    }
    var fieldsFilter = document.getElementById('os-disc-fields-q');
    if (fieldsFilter) {
      fieldsFilter.addEventListener('input', function () {
        var needle = fieldsFilter.value.toLowerCase();
        var rows = DISC_FIELDS.filter(function (entry) {
          return !needle || entry.value.toLowerCase().indexOf(needle) >= 0;
        });
        var body = document.getElementById('os-disc-fields-body');
        if (body) patch(body, table(
          ['Field', 'Types'],
          rows.map(function (entry) {
            return h('tr', { key: entry.value }, [cell(entry.value), cell(entry.label.split(' — ')[1] || '')]);
          }),
          'No field matches the filter.'
        ));
      });
    }
    renderFilterRows();
    renderDiscoverSaved();
    previewDiscover();
    loadDiscoverFields();
  }

  /* ------------------------------------------------------------- visualize */

  var VIS_SAVED_KEY = 'ss.visualize.saved';

  function visualizeSpec() {
    return {
      index: valueOf('os-vis-index'),
      type: valueOf('os-vis-type') || 'bar',
      bucket: valueOf('os-vis-bucket') || 'terms',
      bucket_field: valueOf('os-vis-bucket-field'),
      bucket_arg: valueOf('os-vis-bucket-arg'),
      metric: valueOf('os-vis-metric') || 'count',
      metric_field: valueOf('os-vis-metric-field'),
      gauge_max: valueOf('os-vis-max') || '100',
    };
  }

  function visualizeBody(spec) {
    var body = { size: 0 };
    var metric = null;
    if (spec.metric !== 'count') {
      if (!spec.metric_field) return null;
      metric = {};
      metric[spec.metric] = { field: spec.metric_field };
    }
    var chartMetric = spec.type === 'metric' || spec.type === 'gauge';
    if (chartMetric || !spec.bucket_field) {
      if (metric) body.aggs = { ss_metric: metric };
      return body;
    }
    var bucket = {};
    if (spec.bucket === 'date_histogram') {
      bucket.date_histogram = {
        field: spec.bucket_field,
        fixed_interval: spec.bucket_arg || '1d',
      };
    } else if (spec.bucket === 'histogram') {
      bucket.histogram = {
        field: spec.bucket_field,
        interval: Number(spec.bucket_arg) || 10,
      };
    } else {
      bucket.terms = {
        field: spec.bucket_field,
        size: Math.max(1, Math.min(200, Number(spec.bucket_arg) || 10)),
      };
    }
    var agg = { ss_buckets: bucket };
    if (metric) agg.aggs = { ss_metric: metric };
    body.aggs = agg;
    return body;
  }

  function visualizePoints(answer, spec) {
    var aggs = answer.aggregations || {};
    var buckets = (aggs.ss_buckets || {}).buckets || [];
    return buckets.map(function (bucket) {
      var value = spec.metric === 'count'
        ? bucket.doc_count
        : (bucket.ss_metric || {}).value;
      return {
        label: String(bucket.key_as_string || bucket.key),
        value: value == null ? 0 : value,
      };
    });
  }

  function visualizeScalar(answer, spec) {
    if (spec.metric === 'count') {
      var total = answer.hits && answer.hits.total;
      return typeof total === 'object' ? total.value : total;
    }
    var aggs = answer.aggregations || {};
    return (aggs.ss_metric || {}).value;
  }

  function drawVisualization(answer, spec) {
    var chart;
    var tableTwin = null;
    if (spec.type === 'metric' || spec.type === 'gauge') {
      var point = { label: spec.metric + (spec.metric_field ? ' of ' + spec.metric_field : ''), value: visualizeScalar(answer, spec) };
      chart = spec.type === 'gauge'
        ? gaugeBlock(point, point.label, Number(spec.gauge_max) || 100)
        : metricBlock(point, point.label);
      mount('os-vis-metric-body', h('p', { class: 'hint' }, 'One scalar from the server: ' +
        (spec.metric === 'count' ? 'hits.total.value' : 'aggregations.ss_metric.value') + '.'));
      mount('os-vis-chart-body', chart);
      return;
    }
    var points = visualizePoints(answer, spec);
    var label = spec.type + ' of ' + spec.metric + (spec.metric_field ? '(' + spec.metric_field + ')' : '') +
      ' by ' + spec.bucket + '(' + spec.bucket_field + ')';
    if (spec.type === 'line') chart = lineChart(points, label, false);
    else if (spec.type === 'area') chart = lineChart(points, label, true);
    else if (spec.type === 'pie') chart = pieChart(points, label);
    else if (spec.type === 'table') chart = chartTable(points, spec.metric);
    else chart = barChart(points, label);
    if (spec.type === 'table') {
      mount('os-vis-chart-body', chart);
      mount('os-vis-metric-body', h('p', { class: 'hint' }, 'The table is the chart for this type.'));
      return;
    }
    tableTwin = h('details', {}, [
      h('summary', {}, 'Table twin — the same numbers'),
      chartTable(points, spec.metric),
    ]);
    mount('os-vis-chart-body', h('div', { class: 'ss-stack' }, [chart, tableTwin]));
    mount('os-vis-metric-body', h('p', { class: 'hint' }, 'Every bucket above came from one _search response.'));
  }

  function previewVisualization() {
    var spec = visualizeSpec();
    var body = visualizeBody(spec);
    mount('os-vis-request-body', h('pre', { class: 'ss-json' }, [
      body
        ? 'POST /' + (spec.index || '<index>') + '/_search\n' + JSON.stringify(body, null, 2)
        : 'Choose a metric field for ' + spec.metric + '.',
    ]));
    return body;
  }

  function runVisualization() {
    clearError('os-vis-error');
    var spec = visualizeSpec();
    if (!spec.index) {
      showError('os-vis-error', 'Choose an index, alias or data stream.');
      return;
    }
    var body = previewVisualization();
    if (!body) {
      showError('os-vis-error', 'The ' + spec.metric + ' aggregation needs a metric field.');
      return;
    }
    request('POST', '/' + encPath(spec.index) + '/_search', body).then(function (result) {
      if (!result.ok) {
        failPanel('os-vis-chart-body', 'os-vis-error', result);
        fresh('os-vis-fresh', true);
        return;
      }
      clearError('os-vis-error');
      drawVisualization(result.body || {}, spec);
      fresh('os-vis-fresh', false);
    }).catch(function (error) {
      showError('os-vis-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-vis-fresh', true);
    });
  }

  function loadSavedVisualizations() {
    var index = valueOf('os-vis-save-index') || 'ss-visualizations';
    return request('POST', '/' + encPath(index) + '/_search', {
      size: 50,
      query: { match_all: {} },
    }).then(function (result) {
      if (!result.ok) {
        failPanel('os-vis-saved-body', 'os-vis-error', result);
        fresh('os-vis-saved-fresh', true);
        return;
      }
      var hits = ((result.body || {}).hits || {}).hits || [];
      mount('os-vis-saved-body', table(
        ['Id', 'Saved visualization'],
        hits.map(function (hit) {
          var spec = hit._source || {};
          return h('tr', { key: String(hit._id) }, [
            cell(h('button', {
              type: 'button',
              class: 'ss-link-btn',
              'data-ss-vis': String(hit._id),
            }, text(hit._id))),
            cell(text(spec.type) + ' ' + text(spec.metric) + ' of ' + text(spec.index)),
          ]);
        }),
        'No visualization is stored in ' + index + '. Saving one writes a real document.'
      ));
      var buttons = document.querySelectorAll('[data-ss-vis]');
      for (var i = 0; i < buttons.length; i += 1) {
        buttons[i].addEventListener('click', function (event) {
          var id = event.currentTarget.getAttribute('data-ss-vis');
          get('/' + encPath(index) + '/_doc/' + encPath(id)).then(function (doc) {
            if (!doc.ok) { showError('os-vis-error', refusal(doc)); return; }
            var spec = (doc.body && doc.body._source) || {};
            var indexNode = document.getElementById('os-vis-index');
            if (indexNode && spec.index) indexNode.value = spec.index;
            [['os-vis-type', 'type'], ['os-vis-bucket', 'bucket'], ['os-vis-bucket-field', 'bucket_field'],
              ['os-vis-bucket-arg', 'bucket_arg'], ['os-vis-metric', 'metric'],
              ['os-vis-metric-field', 'metric_field'], ['os-vis-max', 'gauge_max']].forEach(function (pair) {
              var node = document.getElementById(pair[0]);
              if (node && spec[pair[1]] != null) node.value = spec[pair[1]];
            });
            previewVisualization();
            runVisualization();
          });
        });
      }
      fresh('os-vis-saved-fresh', false);
    }).catch(function (error) {
      showError('os-vis-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-vis-saved-fresh', true);
    });
  }

  function saveVisualization() {
    var spec = visualizeSpec();
    var id = valueOf('os-vis-save-id');
    var index = valueOf('os-vis-save-index') || 'ss-visualizations';
    if (!id) { showError('os-vis-error', 'A save id is required.'); return; }
    if (!spec.index) { showError('os-vis-error', 'Choose an index before saving.'); return; }
    request('PUT', '/' + encPath(index) + '/_doc/' + encPath(id), spec).then(function (result) {
      if (!result.ok) { showError('os-vis-error', refusal(result)); return; }
      clearError('os-vis-error');
      K.toast('ok', 'Visualization saved as ' + index + '/' + id + '.');
      loadSavedVisualizations();
    });
  }

  function visualizePage() {
    loadTargets('os-vis-index', qs('index'));
    ['os-vis-index', 'os-vis-type', 'os-vis-bucket', 'os-vis-bucket-field', 'os-vis-bucket-arg',
      'os-vis-metric', 'os-vis-metric-field', 'os-vis-max'].forEach(function (id) {
      var node = document.getElementById(id);
      if (!node) return;
      node.addEventListener(node.tagName === 'SELECT' ? 'change' : 'input', previewVisualization);
    });
    var run = document.getElementById('os-vis-run');
    if (run) run.addEventListener('click', runVisualization);
    var save = document.getElementById('os-vis-save');
    if (save) save.addEventListener('click', saveVisualization);
    var createIndex = document.getElementById('os-vis-create-index');
    if (createIndex) {
      createIndex.addEventListener('click', function () {
        var index = valueOf('os-vis-save-index') || 'ss-visualizations';
        clearError('os-vis-error');
        request('PUT', '/' + encPath(index), {}).then(function (result) {
          if (!result.ok) { showError('os-vis-error', refusal(result)); return; }
          K.toast('ok', 'Index ' + index + ' created with the server defaults.');
          loadSavedVisualizations();
        }).catch(function (error) {
          showError('os-vis-error', 'network error: ' + ((error && error.message) || error));
        });
      });
    }
    previewVisualization();
    loadSavedVisualizations();
  }

  /* ------------------------------------------------------------- dashboards */

  var DASH = { panels: [], edit: false, timer: null };

  function dashboardIndex() {
    return valueOf('os-dash-index') || 'ss-dashboards';
  }

  function dashboardDoc() {
    return {
      from: valueOf('os-dash-from'),
      to: valueOf('os-dash-to'),
      filter_field: valueOf('os-dash-filter-field'),
      filter_value: valueOf('os-dash-filter-value'),
      refresh: valueOf('os-dash-refresh') || '0',
      panels: DASH.panels.map(function (panel) {
        return { id: panel.id, index: panel.index };
      }),
    };
  }

  function panelBody(spec, dashboard) {
    var body = visualizeBody(spec);
    if (!body) return null;
    var filters = [];
    if (dashboard.filter_field && dashboard.filter_value) {
      var term = {};
      var inner = {};
      inner[dashboard.filter_field] = dashboard.filter_value;
      term.term = inner;
      filters.push(term);
    }
    if (spec.bucket === 'date_histogram' && spec.bucket_field && dashboard.from) {
      var range = {};
      var span = {};
      span[spec.bucket_field] = {
        gte: timeBound(dashboard.from),
        lte: timeBound(dashboard.to || 'now'),
      };
      range.range = span;
      filters.push(range);
    }
    if (filters.length) body.query = { bool: { filter: filters } };
    return body;
  }

  function panelErrorMessage(spec, result) {
    return h('p', { class: 'ss-empty' }, 'Panel ' + spec.id + ': ' + refusal(result));
  }

  function runPanel(panel, dashboard, slot) {
    return get('/' + encPath(panel.index || 'ss-visualizations') + '/_doc/' + encPath(panel.id))
      .then(function (doc) {
        if (!doc.ok) {
          mount(slot, panelErrorMessage(panel, doc));
          return null;
        }
        var spec = (doc.body && doc.body._source) || {};
        var body = panelBody(spec, dashboard);
        if (!body || !spec.index) {
          mount(slot, h('p', { class: 'ss-empty' }, 'Panel ' + panel.id + ' does not name a queryable index.'));
          return null;
        }
        return request('POST', '/' + encPath(spec.index) + '/_search', body).then(function (result) {
          if (!result.ok) {
            mount(slot, panelErrorMessage(panel, result));
            return null;
          }
          if (spec.type === 'metric' || spec.type === 'gauge') {
            var point = { label: spec.metric, value: visualizeScalar(result.body || {}, spec) };
            mount(slot, spec.type === 'gauge'
              ? gaugeBlock(point, point.label, Number(spec.gauge_max) || 100)
              : metricBlock(point, point.label));
            return null;
          }
          var points = visualizePoints(result.body || {}, spec);
          var chart;
          if (spec.type === 'line') chart = lineChart(points, 'panel ' + panel.id, false);
          else if (spec.type === 'area') chart = lineChart(points, 'panel ' + panel.id, true);
          else if (spec.type === 'pie') chart = pieChart(points, 'panel ' + panel.id);
          else if (spec.type === 'table') chart = chartTable(points, spec.metric);
          else chart = barChart(points, 'panel ' + panel.id);
          mount(slot, spec.type === 'table'
            ? chart
            : h('div', { class: 'ss-stack' }, [
              chart,
              h('details', {}, [h('summary', {}, 'Table twin'), chartTable(points, spec.metric)]),
            ]));
          return null;
        });
      })
      .catch(function (error) {
        mount(slot, h('p', { class: 'ss-empty' }, 'Panel ' + panel.id + ': network error: ' +
          ((error && error.message) || error)));
      });
  }

  function renderDashboardGrid() {
    var dashboard = dashboardDoc();
    if (!DASH.panels.length) {
      mount('os-dash-grid', h('p', { class: 'ss-empty' }, 'No panel. Add a saved visualization by document id.'));
      return;
    }
    mount('os-dash-grid', h('div', { class: 'ss-dash-grid' }, DASH.panels.map(function (panel) {
      return h('section', { class: 'ss-dash-panel', key: panel.id }, [
        h('div', { class: 'ss-dash-panel-head' }, [
          h('h3', {}, panel.id),
          DASH.edit
            ? h('button', {
              type: 'button',
              class: 'secondary',
              'data-ss-dash-remove': panel.id,
            }, 'Remove')
            : null,
        ]),
        h('div', { id: 'os-dash-panel-' + panel.id, class: 'ss-dash-panel-body' }, [
          h('p', { class: 'hint' }, 'Loading the saved visualization…'),
        ]),
      ]);
    })));
    var removes = document.querySelectorAll('[data-ss-dash-remove]');
    for (var i = 0; i < removes.length; i += 1) {
      removes[i].addEventListener('click', function (event) {
        var id = event.currentTarget.getAttribute('data-ss-dash-remove');
        DASH.panels = DASH.panels.filter(function (panel) { return panel.id !== id; });
        renderDashboardGrid();
      });
    }
    refreshDashboard();
  }

  function refreshDashboard() {
    var dashboard = dashboardDoc();
    DASH.panels.forEach(function (panel) {
      runPanel(panel, dashboard, 'os-dash-panel-' + panel.id);
    });
    fresh('os-dash-fresh', false);
  }

  function scheduleDashboard() {
    if (DASH.timer) {
      window.clearInterval(DASH.timer);
      DASH.timer = null;
    }
    var seconds = Number(valueOf('os-dash-refresh')) || 0;
    if (seconds > 0) {
      DASH.timer = window.setInterval(refreshDashboard, seconds * 1000);
    }
  }

  function loadDashboard(showErrorOnFail) {
    var id = valueOf('os-dash-id');
    var index = dashboardIndex();
    if (!id) { showError('os-dash-error', 'A dashboard id is required.'); return; }
    get('/' + encPath(index) + '/_doc/' + encPath(id)).then(function (result) {
      if (!result.ok) {
        if (showErrorOnFail) showError('os-dash-error', refusal(result));
        else mount('os-dash-grid', h('p', { class: 'ss-empty' }, 'No dashboard ' + id + ' in ' + index + '.'));
        return;
      }
      clearError('os-dash-error');
      var doc = (result.body && result.body._source) || {};
      ['from', 'to', 'filter_field', 'filter_value', 'refresh'].forEach(function (field) {
        var node = document.getElementById('os-dash-' + field.replace('_', '-'));
        if (node && doc[field] != null) node.value = doc[field];
      });
      DASH.panels = (doc.panels || []).map(function (panel) {
        return { id: panel.id, index: panel.index };
      });
      renderDashboardGrid();
      scheduleDashboard();
    });
  }

  function saveDashboard() {
    var id = valueOf('os-dash-id');
    var index = dashboardIndex();
    if (!id) { showError('os-dash-error', 'A dashboard id is required.'); return; }
    request('PUT', '/' + encPath(index) + '/_doc/' + encPath(id), dashboardDoc()).then(function (result) {
      if (!result.ok) { showError('os-dash-error', refusal(result)); return; }
      clearError('os-dash-error');
      K.toast('ok', 'Dashboard ' + id + ' saved in ' + index + '.');
      listDashboards();
    });
  }

  function listDashboards() {
    var index = dashboardIndex();
    return request('POST', '/' + encPath(index) + '/_search', {
      size: 50,
      query: { match_all: {} },
    }).then(function (result) {
      if (!result.ok) {
        failPanel('os-dash-saved-body', 'os-dash-error', result);
        fresh('os-dash-saved-fresh', true);
        return;
      }
      var hits = ((result.body || {}).hits || {}).hits || [];
      mount('os-dash-saved-body', table(
        ['Id', 'Panels', 'Stored document'],
        hits.map(function (hit) {
          var doc = hit._source || {};
          return h('tr', { key: String(hit._id) }, [
            cell(h('button', {
              type: 'button',
              class: 'ss-link-btn',
              'data-ss-dash': String(hit._id),
            }, text(hit._id))),
            cell(num((doc.panels || []).length)),
            cell(h('details', {}, [
              h('summary', {}, 'view'),
              h('pre', { class: 'ss-json' }, [JSON.stringify(doc, null, 2)]),
            ])),
          ]);
        }),
        'No dashboard is stored in ' + index + '.'
      ));
      var buttons = document.querySelectorAll('[data-ss-dash]');
      for (var i = 0; i < buttons.length; i += 1) {
        buttons[i].addEventListener('click', function (event) {
          var node = document.getElementById('os-dash-id');
          if (node) node.value = event.currentTarget.getAttribute('data-ss-dash');
          loadDashboard(true);
        });
      }
      fresh('os-dash-saved-fresh', false);
    }).catch(function (error) {
      showError('os-dash-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-dash-saved-fresh', true);
    });
  }

  function dashboardsPage() {
    var load = document.getElementById('os-dash-load');
    if (load) load.addEventListener('click', function () { loadDashboard(true); });
    var list = document.getElementById('os-dash-list');
    if (list) list.addEventListener('click', listDashboards);
    var createIndex = document.getElementById('os-dash-create-index');
    if (createIndex) {
      createIndex.addEventListener('click', function () {
        var index = dashboardIndex();
        clearError('os-dash-error');
        request('PUT', '/' + encPath(index), {}).then(function (result) {
          if (!result.ok) { showError('os-dash-error', refusal(result)); return; }
          K.toast('ok', 'Index ' + index + ' created with the server defaults.');
          listDashboards();
        }).catch(function (error) {
          showError('os-dash-error', 'network error: ' + ((error && error.message) || error));
        });
      });
    }
    var save = document.getElementById('os-dash-save');
    if (save) save.addEventListener('click', saveDashboard);
    var fresh2 = document.getElementById('os-dash-new');
    if (fresh2) {
      fresh2.addEventListener('click', function () {
        DASH.panels = [];
        clearError('os-dash-error');
        renderDashboardGrid();
      });
    }
    var mode = document.getElementById('os-dash-mode');
    if (mode) {
      mode.addEventListener('click', function () {
        DASH.edit = mode.getAttribute('aria-pressed') !== 'true';
        mode.setAttribute('aria-pressed', DASH.edit ? 'true' : 'false');
        mode.textContent = DASH.edit ? 'Leave edit mode' : 'Edit mode';
        renderDashboardGrid();
      });
    }
    var addPanel = document.getElementById('os-dash-add-panel');
    if (addPanel) {
      addPanel.addEventListener('click', function () {
        var id = valueOf('os-dash-panel-id');
        if (!id) { showError('os-dash-error', 'A saved visualization id is required.'); return; }
        if (DASH.panels.some(function (panel) { return panel.id === id; })) {
          showError('os-dash-error', 'That visualization is already a panel.');
          return;
        }
        clearError('os-dash-error');
        DASH.panels.push({ id: id, index: valueOf('os-dash-vis-index') || 'ss-visualizations' });
        renderDashboardGrid();
      });
    }
    var refreshNow = document.getElementById('os-dash-refresh-now');
    if (refreshNow) refreshNow.addEventListener('click', refreshDashboard);
    var interval = document.getElementById('os-dash-refresh');
    if (interval) interval.addEventListener('change', scheduleDashboard);
    ['os-dash-from', 'os-dash-to', 'os-dash-filter-field', 'os-dash-filter-value'].forEach(function (id) {
      var node = document.getElementById(id);
      if (node) node.addEventListener('change', refreshDashboard);
    });
    renderDashboardGrid();
    listDashboards();
  }

  /* ---------------------------------------------------------- cluster ops */

  var HEALTH_SAMPLES = [];

  function loadClusterSettings() {
    return get('/_cluster/settings?include_defaults=false').then(function (result) {
      if (!result.ok) {
        failPanel('os-settings-body', 'os-settings-error', result);
        fresh('os-settings-fresh', true);
        return;
      }
      clearError('os-settings-error');
      var body = result.body || {};
      var persistent = document.getElementById('os-settings-persistent');
      if (persistent) persistent.value = JSON.stringify(body.persistent || {}, null, 2);
      var transient = document.getElementById('os-settings-transient');
      if (transient) transient.value = JSON.stringify(body.transient || {}, null, 2);
      showJson('os-settings-body', body);
      fresh('os-settings-fresh', false);
    }).catch(function (error) {
      showError('os-settings-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-settings-fresh', true);
    });
  }

  function saveClusterSettings() {
    clearError('os-settings-error');
    var persistent = parseEditor('os-settings-persistent', 'os-settings-error', 'The persistent settings');
    if (!persistent) return;
    var transient = parseEditor('os-settings-transient', 'os-settings-error', 'The transient settings');
    if (!transient) return;
    request('PUT', '/_cluster/settings', { persistent: persistent, transient: transient }).then(function (result) {
      if (!result.ok) { failPanel('os-settings-body', 'os-settings-error', result); return; }
      clearError('os-settings-error');
      showJson('os-settings-body', result.body);
      K.toast('ok', 'Cluster settings acknowledged by the server.');
      loadClusterSettings();
    }).catch(function (error) {
      showError('os-settings-error', 'network error: ' + ((error && error.message) || error));
    });
  }

  function explainAllocation() {
    clearError('os-allocation-error');
    var index = valueOf('os-allocation-index');
    if (!index) { showError('os-allocation-error', 'An index is required.'); return; }
    var query = '?index=' + encPath(index) +
      '&shard=' + encPath(valueOf('os-allocation-shard') || '0') +
      '&primary=' + encPath(valueOf('os-allocation-primary') || 'true');
    get('/_cluster/allocation/explain' + query).then(function (result) {
      if (!result.ok) {
        failPanel('os-allocation-body', 'os-allocation-error', result);
        fresh('os-allocation-fresh', true);
        return;
      }
      clearError('os-allocation-error');
      showJson('os-allocation-body', result.body);
      fresh('os-allocation-fresh', false);
    }).catch(function (error) {
      showError('os-allocation-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-allocation-fresh', true);
    });
  }

  function renderHealthHistory() {
    if (!HEALTH_SAMPLES.length) {
      mount('os-health-history-chart', h('p', { class: 'ss-empty' }, 'No sample yet. Each point is one real _cluster/health response.'));
      return;
    }
    var points = HEALTH_SAMPLES.map(function (sample) {
      return { label: sample.label, value: sample.active_shards };
    });
    mount('os-health-history-chart', h('div', { class: 'ss-stack' }, [
      lineChart(points, 'Active shards sampled from _cluster/health while this page is open', true),
      h('details', {}, [
        h('summary', {}, 'Table twin'),
        table(
          ['Sample', 'Status', 'Active shards', 'Unassigned', 'Relocating'],
          HEALTH_SAMPLES.map(function (sample, index) {
            return h('tr', { key: sample.label + ':' + index }, [
              cell(sample.label),
              cell(pill(sample.status)),
              cell(num(sample.active_shards)),
              cell(num(sample.unassigned_shards)),
              cell(num(sample.relocating_shards)),
            ]);
          }),
          'No sample.'
        ),
      ]),
    ]));
  }

  function sampleHealth() {
    return get('/_cluster/health').then(function (result) {
      if (!result.ok) {
        showError('os-health-error', refusal(result));
        fresh('os-health-history-fresh', true);
        return;
      }
      clearError('os-health-error');
      var body = result.body || {};
      var stamp = new Date();
      HEALTH_SAMPLES.push({
        label: stamp.toISOString().slice(11, 19),
        status: String(body.status || 'unknown'),
        active_shards: Number(body.active_shards) || 0,
        unassigned_shards: Number(body.unassigned_shards) || 0,
        relocating_shards: Number(body.relocating_shards) || 0,
      });
      HEALTH_SAMPLES = HEALTH_SAMPLES.slice(-60);
      renderHealthHistory();
      fresh('os-health-history-fresh', false);
    });
  }

  function settingsPage() {
    wireRefresh('os-settings-refresh', loadClusterSettings);
    var save = document.getElementById('os-settings-save');
    if (save) save.addEventListener('click', saveClusterSettings);
    var explain = document.getElementById('os-allocation-run');
    if (explain) explain.addEventListener('click', explainAllocation);
    var sample = document.getElementById('os-health-sample');
    if (sample) sample.addEventListener('click', sampleHealth);
    var clear = document.getElementById('os-health-clear');
    if (clear) {
      clear.addEventListener('click', function () {
        HEALTH_SAMPLES = [];
        renderHealthHistory();
      });
    }
    renderHealthHistory();
    loadClusterSettings();
    sampleHealth();
    var timer = window.setInterval(sampleHealth, 30000);
    window.addEventListener('pagehide', function () { window.clearInterval(timer); });
  }

  /* -------------------------------------------------------------- snapshots */

  function snapshotRows(snapshots) {
    return (snapshots || []).map(function (snap, index) {
      var shards = snap.shards || {};
      return h('tr', { key: String(snap.snapshot) + ':' + index }, [
        cell(text(snap.snapshot)),
        cell(pill(String(snap.state || '').toLowerCase())),
        cell((snap.indices || []).join(', ')),
        cell(num(shards.successful) + ' / ' + num(shards.total) + ' ok, ' + num(shards.failed) + ' failed'),
        cell(fmtTime(snap.start_time_in_millis)),
        cell(num(snap.duration_in_millis) + ' ms'),
      ]);
    });
  }

  function loadSnapshots() {
    var repo = valueOf('os-snap-repo');
    if (!repo) {
      mount('os-snapshots-body', h('p', { class: 'ss-empty' }, 'Name a repository first; this build serves no repository list.'));
      fresh('os-snapshots-list-fresh', false);
      return;
    }
    return Promise.all([
      get('/_snapshot/' + encPath(repo)),
      get('/_snapshot/' + encPath(repo) + '/_all'),
    ]).then(function (results) {
      if (!results[0].ok) {
        failPanel('os-snap-repo-body', 'os-snap-repo-error', results[0]);
        fresh('os-snapshots-fresh', true);
        return;
      }
      clearError('os-snap-repo-error');
      var definition = (results[0].body && results[0].body.repo) || {};
      mount('os-snap-repo-body', kv([
        ['Repository', repo],
        ['Type', text(definition.type)],
        ['Settings', h('pre', { class: 'ss-json' }, [JSON.stringify(definition.settings || {}, null, 2)])],
      ]));
      fresh('os-snapshots-fresh', false);
      if (!results[1].ok) {
        failPanel('os-snapshots-body', 'os-snapshots-error', results[1]);
        fresh('os-snapshots-list-fresh', true);
        return;
      }
      clearError('os-snapshots-error');
      var snapshots = (results[1].body && results[1].body.snapshots) || [];
      mount('os-snapshots-body', table(
        ['Snapshot', 'State', 'Indices', 'Shards', 'Started', 'Duration'],
        snapshotRows(snapshots),
        'Repository ' + repo + ' holds no snapshot.'
      ));
      fresh('os-snapshots-list-fresh', false);
    }).catch(function (error) {
      showError('os-snap-repo-error', 'network error: ' + ((error && error.message) || error));
      fresh('os-snapshots-fresh', true);
    });
  }

  function snapshotsPage() {
    wireRefresh('os-snap-repo-load', loadSnapshots);
    wireRefresh('os-snap-refresh', loadSnapshots);
    var repoInput = document.getElementById('os-snap-repo');
    if (repoInput) repoInput.addEventListener('change', loadSnapshots);
    var registerOpen = document.getElementById('os-snap-repo-register-open');
    if (registerOpen) registerOpen.addEventListener('click', function () { openDrawer('os-snap-repo-drawer'); });
    var register = document.getElementById('os-snap-repo-submit');
    if (register) {
      register.addEventListener('click', function () {
        var name = valueOf('os-snap-repo-new');
        var body = parseEditor('os-snap-repo-body', 'os-snap-repo-drawer-error', 'The repository definition');
        if (!name) { showError('os-snap-repo-drawer-error', 'A repository name is required.'); return; }
        if (!body) return;
        request('PUT', '/_snapshot/' + encPath(name), body).then(function (result) {
          if (!result.ok) { showError('os-snap-repo-drawer-error', refusal(result)); return; }
          clearError('os-snap-repo-drawer-error');
          toggle('os-snap-repo-drawer', false);
          var input = document.getElementById('os-snap-repo');
          if (input) input.value = name;
          K.toast('ok', 'Repository ' + name + ' registered.');
          loadSnapshots();
        });
      });
    }
    var removeRepo = document.getElementById('os-snap-repo-delete');
    if (removeRepo) {
      removeRepo.addEventListener('click', function () {
        var repo = valueOf('os-snap-repo');
        if (!repo) { showError('os-snap-repo-error', 'Name a repository first.'); return; }
        request('DELETE', '/_snapshot/' + encPath(repo)).then(function (result) {
          if (!result.ok) { failPanel('os-snap-repo-body', 'os-snap-repo-error', result); return; }
          clearError('os-snap-repo-error');
          K.toast('ok', 'Repository ' + repo + ' deleted.');
          loadSnapshots();
        });
      });
    }
    var createOpen = document.getElementById('os-snap-create-open');
    if (createOpen) createOpen.addEventListener('click', function () { openDrawer('os-snap-create-drawer'); });
    var create = document.getElementById('os-snap-create-submit');
    if (create) {
      create.addEventListener('click', function () {
        var repo = valueOf('os-snap-repo');
        var name = valueOf('os-snap-new-name');
        var indices = valueOf('os-snap-new-indices');
        if (!repo) { showError('os-snap-create-error', 'Name the repository on the page first.'); return; }
        if (!name) { showError('os-snap-create-error', 'A snapshot name is required.'); return; }
        var body = { include_global_state: false, wait_for_completion: checked('os-snap-new-wait') };
        if (indices) body.indices = indices;
        request('PUT', '/_snapshot/' + encPath(repo) + '/' + encPath(name), body).then(function (result) {
          if (!result.ok) { showError('os-snap-create-error', refusal(result)); return; }
          clearError('os-snap-create-error');
          toggle('os-snap-create-drawer', false);
          K.toast('ok', 'Snapshot ' + name + ' created.');
          loadSnapshots();
        });
      });
    }
    var restoreOpen = document.getElementById('os-snap-restore-open');
    if (restoreOpen) restoreOpen.addEventListener('click', function () { openDrawer('os-snap-restore-drawer'); });
    var restore = document.getElementById('os-snap-restore-submit');
    if (restore) {
      restore.addEventListener('click', function () {
        var repo = valueOf('os-snap-repo');
        var name = valueOf('os-snap-restore-name');
        if (!repo) { showError('os-snap-restore-error', 'Name the repository on the page first.'); return; }
        if (!name) { showError('os-snap-restore-error', 'A snapshot name is required.'); return; }
        var body = { wait_for_completion: checked('os-snap-restore-wait') };
        var indices = valueOf('os-snap-restore-indices');
        if (indices) body.indices = indices;
        var pattern = valueOf('os-snap-rename-pattern');
        if (pattern) body.rename_pattern = pattern;
        var replacement = valueOf('os-snap-rename-replacement');
        if (replacement) body.rename_replacement = replacement;
        request('POST', '/_snapshot/' + encPath(repo) + '/' + encPath(name) + '/_restore', body).then(function (result) {
          if (!result.ok) { showError('os-snap-restore-error', refusal(result)); return; }
          clearError('os-snap-restore-error');
          toggle('os-snap-restore-drawer', false);
          K.toast('ok', 'Restore of ' + name + ' acknowledged.');
          loadSnapshots();
        });
      });
    }
    var deleteOpen = document.getElementById('os-snap-delete-open');
    if (deleteOpen) deleteOpen.addEventListener('click', function () { toggle('os-snap-delete-dialog-backdrop', true); });
    var removeSnapshot = document.getElementById('os-snap-delete-confirm');
    if (removeSnapshot) {
      removeSnapshot.addEventListener('click', function () {
        var repo = valueOf('os-snap-repo');
        var name = valueOf('os-snap-delete-name');
        if (!repo || !name) { showError('os-snap-delete-error', 'Both the repository and the snapshot name are required.'); return; }
        request('DELETE', '/_snapshot/' + encPath(repo) + '/' + encPath(name)).then(function (result) {
          if (!result.ok) { showError('os-snap-delete-error', refusal(result)); return; }
          clearError('os-snap-delete-error');
          toggle('os-snap-delete-dialog-backdrop', false);
          K.toast('ok', 'Snapshot ' + name + ' deleted.');
          loadSnapshots();
        });
      });
    }
    wireCloseButtons();
    loadSnapshots();
  }

  /* --------------------------------------------------------------- security */

  function renderMapPanel(slotId, freshId, errorId, result, columns) {
    if (!result.ok) {
      failPanel(slotId, errorId, result);
      fresh(freshId, true);
      return;
    }
    var body = result.body || {};
    var names = Object.keys(body).sort();
    mount(slotId, table(
      columns,
      names.map(function (name) {
        var entry = body[name] || {};
        return h('tr', { key: name }, [
          cell(name),
          cell(text(entry.reserved)),
          cell(h('details', {}, [
            h('summary', {}, 'document'),
            h('pre', { class: 'ss-json' }, [JSON.stringify(entry, null, 2)]),
          ])),
        ]);
      }),
      'The endpoint returned an empty collection.'
    ));
    fresh(freshId, false);
  }

  function securityPage() {
    wireRefresh('os-security-refresh', loadSecurity);
    loadSecurity();
  }

  function loadSecurity() {
    clearError('os-security-error');
    Promise.all([
      get('/_plugins/_security/api/account'),
      get('/_security/_authenticate'),
      get('/_plugins/_security/authinfo'),
    ]).then(function (results) {
      var rows = [];
      var failure = results.filter(function (r) { return !r.ok; })[0];
      var account = (results[0].body || {});
      var authenticate = (results[1].body || {});
      var authinfo = (results[2].body || {});
      rows.push(['Account user', text(account.user_name || authenticate.user_name)]);
      rows.push(['Authenticated as', text(authenticate.user_name)]);
      rows.push(['Roles', (authenticate.roles || ((authinfo.user || {}).roles) || []).join(', ') || '—']);
      rows.push(['Backend roles', (account.backend_roles || []).join(', ') || '—']);
      rows.push(['Account document', h('pre', { class: 'ss-json' }, [JSON.stringify(account, null, 2)])]);
      rows.push(['authinfo', h('pre', { class: 'ss-json' }, [JSON.stringify(authinfo, null, 2)])]);
      mount('os-security-account-body', kv(rows));
      if (failure) {
        showError('os-security-error', refusal(failure));
        fresh('os-security-account-fresh', true);
      } else {
        fresh('os-security-account-fresh', false);
      }
    });
    get('/_plugins/_security/api/roles').then(function (result) {
      results.roles = result;
      if (!result.ok) {
        failPanel('os-security-roles-body', 'os-security-error', result);
        fresh('os-security-roles-fresh', true);
        return;
      }
      var body = result.body || {};
      var names = Object.keys(body).sort();
      mount('os-security-roles-body', table(
        ['Role', 'Reserved', 'Cluster permissions', 'Index permissions'],
        names.map(function (name) {
          var role = body[name] || {};
          return h('tr', { key: name }, [
            cell(name),
            cell(text(role.reserved)),
            cell((role.cluster_permissions || []).join(', ') || '—'),
            cell(h('details', {}, [
              h('summary', {}, String((role.index_permissions || []).length) + ' rule(s)'),
              h('pre', { class: 'ss-json' }, [JSON.stringify(role.index_permissions || [], null, 2)]),
            ])),
          ]);
        }),
        'The role registry is empty.'
      ));
      fresh('os-security-roles-fresh', false);
    });
    get('/_plugins/_security/api/rolesmapping').then(function (result) {
      renderMapPanel('os-security-mappings-body', 'os-security-mappings-fresh', 'os-security-error', result,
        ['Role', 'Reserved', 'Mapping']);
    });
    get('/_plugins/_security/api/internalusers').then(function (result) {
      results.users = result;
      if (!result.ok) {
        failPanel('os-security-users-body', 'os-security-error', result);
        fresh('os-security-users-fresh', true);
        return;
      }
      var body = result.body || {};
      var names = Object.keys(body).sort();
      mount('os-security-users-body', table(
        ['User', 'Enabled', 'Roles', 'Generation'],
        names.map(function (name) {
          var user = body[name] || {};
          var attributes = user.attributes || {};
          return h('tr', { key: name }, [
            cell(name),
            cell(text(user.enabled)),
            cell((user.opendistro_security_roles || []).join(', ') || '—'),
            cell(num(attributes.credential_generation)),
          ]);
        }),
        'The internal-user registry is empty.'
      ));
      fresh('os-security-users-fresh', false);
    });
    get('/_plugins/_security/api/audit').then(function (result) {
      results.audit = result;
      if (!result.ok) {
        failPanel('os-security-audit-body', 'os-security-error', result);
        fresh('os-security-audit-fresh', true);
        return;
      }
      showJson('os-security-audit-body', result.body || {});
      fresh('os-security-audit-fresh', false);
    });
  }

  /* --------------------------------------------------------------- wiring */

  function boot() {
    var main = document.querySelector('main[data-os-section]');
    var section = main ? main.getAttribute('data-os-section') : '';
    if (section === 'overview' && document.getElementById('os-overview')) overview();
    else if (section === 'nodes' && document.getElementById('os-node-detail')) nodeDetail();
    else if (section === 'nodes' && document.getElementById('os-nodes-panel')) nodesPage();
    else if (section === 'indices' && document.getElementById('os-index-detail')) indexDetail();
    else if (section === 'indices' && document.getElementById('os-indices')) indicesPage();
    else if (section === 'shards' && document.getElementById('os-shards')) shardsPage();
    else if (section === 'data-streams' && document.getElementById('os-data-streams')) dataStreamsPage();
    else if (section === 'ingest' && document.getElementById('os-ingest')) ingestPage();
    else if (section === 'search' && document.getElementById('os-workbench')) workbenchPage();
    else if (section === 'discover' && document.getElementById('os-discover')) discoverPage();
    else if (section === 'visualize' && document.getElementById('os-visualize')) visualizePage();
    else if (section === 'dashboards' && document.getElementById('os-dashboards')) dashboardsPage();
    else if (section === 'settings' && document.getElementById('os-settings')) settingsPage();
    else if (section === 'snapshots' && document.getElementById('os-snapshots')) snapshotsPage();
    else if (section === 'security' && document.getElementById('os-security')) securityPage();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', boot);
  } else {
    boot();
  }
})();
