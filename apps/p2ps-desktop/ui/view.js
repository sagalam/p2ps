'use strict';
// 화면 틀 (v0.7.0). <template>의 HTML에 값을 끼워 넣고, 바뀐 값만 다시 쓴다. 바깥 라이브러리도 eval도 쓰지 않는다(CSP).
//
//   {{a.b}}             글자
//   :attr="a.b"         속성. "…{{a.b}}…"처럼 섞어 써도 된다. false · null이면 속성을 뺀다(aria-*는 "false")
//   :style="left: {{x}}px; opacity: {{o}}"   바뀐 항목만
//   @click="fn"         이벤트. fn(event)
//   v-if="a"            참일 때만 화면에 둔다 (한 번 만든 것은 다시 쓴다)
//   v-for="d in list" v-key="id"   차례대로 하나씩. 같은 key의 요소는 순서가 바뀌어도 그대로 쓴다
//   ref="name"          View.refs.name

const View = (() => {
  const refs = {};

  const read = (scope, path) => {
    let v = scope;
    for (const k of path) { if (v === null || v === undefined) return undefined; v = v[k]; }
    return v;
  };
  const getter = (src) => {
    const path = src.trim().split('.');
    return (s) => read(s, path);
  };
  /** "a{{x}}b" → 글자를 만드는 함수. {{ }}가 없으면 null. */
  const text = (src) => {
    if (!src.includes('{{')) return null;
    const parts = src.split(/\{\{(.*?)\}\}/).map((p, i) => (i % 2 ? getter(p) : p));
    return (s) => parts.map((p) => { const v = typeof p === 'string' ? p : p(s); return v === null || v === undefined ? '' : v; }).join('');
  };

  function bindStyle(el, src, ups) {
    for (const decl of src.split(';')) {
      const at = decl.indexOf(':');
      if (at < 0) continue;
      const name = decl.slice(0, at).trim(), make = text(decl.slice(at + 1));
      if (!make) { el.style.setProperty(name, decl.slice(at + 1).trim()); continue; }
      let last;
      ups.push((s) => { const v = make(s).trim(); if (v !== last) { last = v; el.style.setProperty(name, v); } });
    }
  }

  function bindAttr(el, name, src, ups) {
    const make = text(src) || getter(src);
    let last;
    if (name === 'value') {
      // 한글을 조합하는 중에는 건드리지 않는다.
      ups.push((s) => { const v = String(make(s) ?? ''); if (el.value !== v && !el.composing) el.value = v; });
      return;
    }
    const aria = name.startsWith('aria-') || name.startsWith('data-');
    ups.push((s) => {
      let v = make(s);
      if (v === true) v = aria ? 'true' : '';
      else if (v === false) v = aria ? 'false' : null;
      else if (v === undefined) v = null;
      if (v === last) return;
      last = v;
      if (v === null) el.removeAttribute(name);
      else el.setAttribute(name, v);
    });
  }

  function bindIf(el, src, ups) {
    const test = getter(src), mark = document.createComment('');
    el.replaceWith(mark);
    let made = null;
    ups.push((s) => {
      if (test(s)) {
        if (!made) made = { el, update: bind(el) };
        made.update(s);
        if (!el.isConnected || el.previousSibling !== mark) mark.after(el);
      } else if (made && el.parentNode) el.remove();
    });
  }

  function bindFor(el, src, key, ups) {
    const [, name, list] = src.match(/^\s*(\w+) in (\S+)\s*$/), all = getter(list), id = key ? getter(key) : null;
    const end = document.createComment('');
    el.replaceWith(end);
    let rows = new Map();
    ups.push((s) => {
      const next = new Map();
      let i = 0, at = null;
      for (const item of all(s) || []) {
        const k = id ? id(item) : i;
        i += 1;
        let row = rows.get(k);
        if (!row) { const c = el.cloneNode(true); row = { el: c, update: bind(c) }; }
        const scope = Object.create(s);
        scope[name] = item;
        row.update(scope);
        // 자리가 맞으면 옮기지 않는다 (초점과 누르는 중인 상태가 풀리지 않게).
        const want = at ? at.nextSibling : null;
        if (row.el.parentNode !== end.parentNode || (at && want !== row.el)) {
          if (at) at.after(row.el);
          else { const first = rows.values().next().value; (first && first.el.parentNode ? first.el : end).before(row.el); }
        }
        at = row.el;
        next.set(k, row);
      }
      for (const [k, row] of rows) if (!next.has(k)) row.el.remove();
      rows = next;
    });
  }

  function walk(node, ups) {
    if (node.nodeType === Node.TEXT_NODE) {
      const make = text(node.data);
      if (make) { let last; ups.push((s) => { const v = make(s); if (v !== last) { last = v; node.data = v; } }); }
      return;
    }
    if (node.nodeType !== Node.ELEMENT_NODE) return;
    const loop = node.getAttribute('v-for');
    if (loop !== null) {
      const key = node.getAttribute('v-key');
      node.removeAttribute('v-for');
      node.removeAttribute('v-key');
      bindFor(node, loop, key, ups);
      return;
    }
    const cond = node.getAttribute('v-if');
    if (cond !== null) { node.removeAttribute('v-if'); bindIf(node, cond, ups); return; }
    for (const { name, value } of [...node.attributes]) {
      if (name === 'ref') { refs[value] = node; node.removeAttribute(name); }
      else if (name === ':style') { node.removeAttribute(name); bindStyle(node, value, ups); }
      else if (name[0] === ':') { node.removeAttribute(name); bindAttr(node, name.slice(1), value, ups); }
      else if (name[0] === '@') {
        const fn = getter(value);
        let scope = null;
        node.removeAttribute(name);
        ups.push((s) => { scope = s; });
        node.addEventListener(name.slice(1), (e) => { const f = fn(scope); if (f) f(e); }, { passive: false });
      }
    }
    if (node.tagName === 'INPUT') {
      node.addEventListener('compositionstart', () => { node.composing = true; });
      node.addEventListener('compositionend', () => { node.composing = false; });
    }
    for (const c of [...node.childNodes]) walk(c, ups);
  }

  /** 요소 하나를 값에 묶는다. 돌려주는 함수에 값을 넣어 부를 때마다 바뀐 곳만 고친다. */
  function bind(el) {
    const ups = [];
    walk(el, ups);
    return (scope) => { for (const u of ups) u(scope); };
  }

  /** `<template id>`를 `into`의 맨 앞에 붙이고 묶는다. */
  function mount(id, into) {
    const nodes = [...document.importNode(document.getElementById(id).content, true).childNodes].filter((n) => n.nodeType === Node.ELEMENT_NODE);
    into.prepend(...nodes);
    const all = nodes.map(bind);
    return (scope) => { for (const u of all) u(scope); };
  }

  return { refs, mount };
})();
