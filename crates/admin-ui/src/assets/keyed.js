/* Keyed render primitive + bounded poller — FR-OS-1621 / FR-OS-1622.
   No runtime dependency, no CDN. DOM is only ever patched in place: the module
   exposes no whole-view replacement, so focus, text selection and scroll
   survive a refresh by construction. */
(function () {
  'use strict';

  /* ---------------------------------------------------------------- vnodes */
  /* A vnode is a string (text) or { tag, ns, key, attrs, children }. `ns` is
     set only for SVG subtrees, where elements must be created with
     `createElementNS`; nothing is ever parsed from HTML. */

  var SVG_NS = 'http://www.w3.org/2000/svg';

  function h(tag, attrs, children) {
    return {
      tag: tag,
      ns: null,
      key: attrs && attrs.key != null ? String(attrs.key) : null,
      attrs: attrs || {},
      children: children || [],
    };
  }

  /* `s` builds an SVG element (`s('rect', …)`, `s('path', …)`). */
  function s(tag, attrs, children) {
    return {
      tag: tag,
      ns: SVG_NS,
      key: attrs && attrs.key != null ? String(attrs.key) : null,
      attrs: attrs || {},
      children: children || [],
    };
  }

  function frag(children) {
    return { tag: null, key: null, attrs: {}, children: children || [] };
  }

  function el(tag, className, text) {
    var node = document.createElement(tag);
    if (className) node.className = className;
    if (text != null) node.textContent = String(text);
    return node;
  }

  function flatten(list, out) {
    for (var i = 0; i < list.length; i += 1) {
      var item = list[i];
      if (item == null || item === false || item === true) continue;
      if (Array.isArray(item)) flatten(item, out);
      else out.push(item);
    }
    return out;
  }

  function sameKind(a, b) {
    if (a == null || b == null) return false;
    if (typeof a === 'string' || typeof b === 'string') {
      return typeof a === 'string' && typeof b === 'string';
    }
    return a.tag === b.tag && a.key === b.key && (a.ns || null) === (b.ns || null);
  }

  function create(vnode) {
    if (typeof vnode === 'string') return document.createTextNode(vnode);
    if (vnode.tag == null) {
      var f = document.createDocumentFragment();
      var kids = flatten(vnode.children, []);
      for (var i = 0; i < kids.length; i += 1) f.appendChild(create(kids[i]));
      return f;
    }
    var node = vnode.ns
      ? document.createElementNS(vnode.ns, vnode.tag)
      : document.createElement(vnode.tag);
    applyAttrs(node, {}, vnode.attrs);
    var children = flatten(vnode.children, []);
    for (var c = 0; c < children.length; c += 1) node.appendChild(create(children[c]));
    return node;
  }

  var BOOL_ATTRS = { hidden: 1, disabled: 1, checked: 1, selected: 1, required: 1, open: 1 };

  function applyAttrs(node, prev, next) {
    var name;
    for (name in prev) {
      if (name === 'key' || name === 'value' || name in next) continue;
      node.removeAttribute(name);
    }
    for (name in next) {
      if (name === 'key') continue;
      var value = next[name];
      if (name === 'value') {
        /* Never clobber what the user is typing: a focused field keeps its caret. */
        if (document.activeElement !== node && String(node.value) !== String(value)) {
          node.value = value == null ? '' : String(value);
        }
        continue;
      }
      if (name === 'checked' || name === 'selected' || name === 'disabled' || name === 'hidden' || name === 'open') {
        node[name === 'checked' ? 'checked' : name === 'selected' ? 'selected' : name] = !!value;
        if (BOOL_ATTRS[name] && value) node.setAttribute(name, '');
        else node.removeAttribute(name);
        continue;
      }
      if (value == null || value === false) {
        node.removeAttribute(name);
        continue;
      }
      if (name === 'on' && typeof value === 'object') {
        var events = node.__ssEvents || (node.__ssEvents = {});
        for (var type in value) {
          if (events[type] === value[type]) continue;
          if (events[type]) node.removeEventListener(type, events[type]);
          node.addEventListener(type, value[type]);
          events[type] = value[type];
        }
        continue;
      }
      if (node.getAttribute(name) !== String(value)) node.setAttribute(name, String(value));
    }
  }

  function keyedChildren(parent, prevChildren, nextChildren) {
    var prev = flatten(prevChildren, []);
    var next = flatten(nextChildren, []);
    var existing = Array.prototype.slice.call(parent.childNodes);
    var byKey = {};
    var i;
    for (i = 0; i < prev.length; i += 1) {
      var p = prev[i];
      if (typeof p === 'string') continue;
      if (p.key != null) byKey[p.key] = existing[i];
    }
    var cursor = null;
    for (i = next.length - 1; i >= 0; i -= 1) {
      var v = next[i];
      var node = null;
      if (typeof v !== 'string' && v.key != null) node = byKey[v.key] || null;
      if (node && sameKind(prevChildFor(existing, node), v)) {
        patchInto(node, v);
      } else {
        node = create(v);
      }
      if (cursor == null) parent.appendChild(node);
      else if (node.nextSibling !== cursor) parent.insertBefore(node, cursor);
      cursor = node;
    }
    while (parent.firstChild && parent.firstChild !== cursor) {
      parent.removeChild(parent.firstChild);
    }
  }

  /* Recover the previous vnode for an existing DOM node: the caller keeps
     `__ssVnode` on every patched node, which is what makes the diff cheap. */
  function prevChildFor(_existing, node) {
    return node.__ssVnode || null;
  }

  function patchInto(node, vnode) {
    if (typeof vnode === 'string') {
      if (node.__ssVnode !== vnode) node.textContent = vnode;
      node.__ssVnode = vnode;
      return;
    }
    applyAttrs(node, node.__ssAttrs || {}, vnode.attrs);
    keyedChildren(node, (node.__ssVnode && node.__ssVnode.children) || [], vnode.children || []);
    node.__ssAttrs = vnode.attrs;
    node.__ssVnode = vnode;
  }

  /* Patch `root` (an element) with a vnode. The root element identity is never
     replaced, so the scroll position of `root` and of any ancestor survives. */
  function patch(root, vnode) {
    if (!root) return;
    var saved = [];
    var scrollers = root.querySelectorAll('[data-ss-scroll]');
    for (var i = 0; i < scrollers.length; i += 1) {
      saved.push([scrollers[i], scrollers[i].scrollTop, scrollers[i].scrollLeft]);
    }
    var active = document.activeElement;
    var selStart = null;
    var selEnd = null;
    if (active && root.contains(active) && typeof active.selectionStart === 'number') {
      selStart = active.selectionStart;
      selEnd = active.selectionEnd;
    }
    if (root.__ssVnode && sameKind(root.__ssVnode, vnode)) {
      patchInto(root, vnode);
    } else {
      root.textContent = '';
      root.appendChild(create(vnode));
      root.__ssVnode = vnode;
    }
    for (var s = 0; s < saved.length; s += 1) {
      saved[s][0].scrollTop = saved[s][1];
      saved[s][0].scrollLeft = saved[s][2];
    }
    if (
      active &&
      document.activeElement !== active &&
      root.contains(active) &&
      active.focus
    ) {
      active.focus({ preventScroll: true });
    }
    if (selStart != null && document.activeElement === active && active.setSelectionRange) {
      try {
        active.setSelectionRange(selStart, selEnd);
      } catch (e) {
        /* not a text control any more */
      }
    }
  }

  /* ---------------------------------------------------------------- polling */
  var BASE_BACKOFF_MS = 2000;
  var MAX_BACKOFF_MS = 60000;

  var POLLERS = [];

  function Poller(opts) {
    this.url = opts.url;
    this.interval = opts.intervalMs || 10000;
    this.onData = opts.onData || function () {};
    this.onNotModified = opts.onNotModified || function () {};
    this.onError = opts.onError || function () {};
    this.onAuthError = opts.onAuthError || function () {};
    this.onStart = opts.onStart || function () {};
    this.etag = null;
    this.timer = null;
    this.inflight = false;
    this.stopped = false;
    this.paused = false;
    this.backoff = BASE_BACKOFF_MS;
    this.failures = 0;
    this.delayedUrl = null;
    POLLERS.push(this);
  }

  Poller.prototype.start = function (url) {
    if (url) this.url = url;
    this.stopped = false;
    this.onStart();
    this.tick();
  };

  Poller.prototype.stop = function () {
    this.stopped = true;
    if (this.timer) clearTimeout(this.timer);
    this.timer = null;
  };

  Poller.prototype.setPaused = function (v) {
    this.paused = !!v;
    if (!this.paused && !this.stopped) this.tick();
  };

  Poller.prototype.schedule = function (ms) {
    var self = this;
    if (this.timer) clearTimeout(this.timer);
    this.timer = setTimeout(function () {
      if (document.hidden) {
        /* Paused on a hidden tab: visibilitychange resumes it. */
        return;
      }
      self.tick();
    }, ms);
  };

  Poller.prototype.tick = function () {
    var self = this;
    if (this.stopped || this.paused || this.inflight) return;
    if (document.hidden) return;
    this.inflight = true;
    var headers = { Accept: 'application/json' };
    if (this.etag) headers['If-None-Match'] = this.etag;
    fetch(this.url, { credentials: 'same-origin', headers: headers, cache: 'no-store' })
      .then(function (response) {
        if (response.status === 304) {
          self.etag = response.headers.get('ETag') || self.etag;
          self.failures = 0;
          self.backoff = BASE_BACKOFF_MS;
          self.onNotModified();
          return null;
        }
        if (response.status === 401 || response.status === 403) {
          self.stopped = true;
          return response
            .json()
            .catch(function () {
              return {};
            })
            .then(function (body) {
              self.onAuthError(response.status, body);
              return null;
            });
        }
        if (!response.ok) {
          return response
            .json()
            .catch(function () {
              return {};
            })
            .then(function (body) {
              self.failures += 1;
              self.backoff = Math.min(self.backoff * 2, MAX_BACKOFF_MS);
              self.onError(response.status, body);
              return null;
            });
        }
        self.etag = response.headers.get('ETag') || null;
        self.failures = 0;
        self.backoff = BASE_BACKOFF_MS;
        return response.json().then(function (body) {
          self.onData(body, response.status);
          return null;
        });
      })
      .catch(function (error) {
        self.failures += 1;
        self.backoff = Math.min(self.backoff * 2, MAX_BACKOFF_MS);
        self.onError(0, { message: (error && error.message) || 'network error' });
      })
      .then(function () {
        self.inflight = false;
        if (self.stopped) return;
        self.schedule(self.failures > 0 ? self.backoff : self.interval);
      });
  };

  document.addEventListener('visibilitychange', function () {
    if (document.hidden) return;
    for (var i = 0; i < POLLERS.length; i += 1) {
      if (!POLLERS[i].stopped && !POLLERS[i].paused) POLLERS[i].tick();
    }
  });

  /* ------------------------------------------------------------------ toast */
  function toast(kind, message) {
    var region = document.getElementById('ss-toasts');
    if (!region) return;
    var node = el('p', 'ss-toast' + (kind ? ' ss-toast--' + kind : ''), message);
    region.appendChild(node);
    setTimeout(function () {
      if (node.parentNode) node.parentNode.removeChild(node);
    }, 6000);
  }

  window.SSKeyed = {
    h: h,
    s: s,
    svgNs: SVG_NS,
    frag: frag,
    el: el,
    patch: patch,
    Poller: Poller,
    toast: toast,
    baseUrl: function () {
      return (document.body && document.body.getAttribute('data-api-base')) || '/v1/ui/os';
    },
  };
})();
