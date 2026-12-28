'use strict';
// P2PS 데스크톱 화면 로직. 연결·전송은 Rust(p2ps-core)가 하고, 여기서는 이벤트를 받아 화면만 바꾼다.

const T = window.__TAURI__;
const invoke = (cmd, args) => T.core.invoke(cmd, args || {});
const $ = (id) => document.getElementById(id);

const KIND_LABEL = { lan: 'LAN 직통 연결', direct: '기기 간 직통', relay: '중계 서버 경유', other: '기타 경로' };
const KIND_TO = { lan: '로', direct: '으로', relay: '로', other: '로' };
const KIND_DESC = {
  lan: '같은 네트워크 안에서 서버를 거치지 않고 바로 주고받는 중이에요.',
  direct: '다른 네트워크끼리 서버를 거치지 않고 바로 주고받는 중이에요.',
  relay: '직통 길이 아직 안 열려서 중계 서버를 거치는 중이에요. 직통이 열리면 저절로 바뀌어요.',
  other: '알 수 없는 경로로 주고받는 중이에요.',
};

const S = {
  info: null,
  screen: null,
  sid: null,
  lastSid: 0,
  role: null,
  files: [],
  ticket: null,
  outDir: '',
  approved: false,
  peer: '',
  path: null,
  pathLog: [],
  speeds: [],
  offerFiles: [],
  toastTimer: null,
  recordsOk: [],
  recordsFail: [],
  recTab: 'ok',
  nickname: '',
  handle: '',
  deviceFull: '',
  resendOf: null,
  openRecord: null,
  nearby: [],
  trusted: [],
  discover: { mode: 'off', remaining: null },
  discoverAt: 0,
  stab: 'nearby',
  pushing: null,
  pushIn: null,
  taSel: null,
  taPending: false,
  trustIn: null,
  prefs: null,
  bench: [],
  benchRunning: false,
};

const KIND_APP = { desktop: '데스크톱 앱', cli: 'CLI', unknown: '알 수 없음' };

// ───────────── 글자 만들기 ─────────────

// 속도 숫자 (v0.6.3): 코어 progress::human_mbps · human_mbytes_per_s와 같은 규칙. 느린 중계에서 0으로 보이지 않게.
function fmtMbps(m) {
  const v = Number.isFinite(m) ? Math.max(0, m) : 0;
  return `${v === 0 ? '0' : v < 0.995 ? v.toFixed(2) : v < 9.95 ? v.toFixed(1) : v.toFixed(0)} Mbps`;
}
function fmtMBps(m) {
  const v = Number.isFinite(m) ? Math.max(0, m) : 0;
  return `${v > 0 && v < 0.995 ? v.toFixed(2) : v.toFixed(1)} MB/s`;
}
function hb(n) {
  const U = ['B', 'KB', 'MB', 'GB', 'TB'];
  let v = n, i = 0;
  while (v >= 1000 && i < U.length - 1) { v /= 1000; i++; }
  if (i === 0) return `${n} B`;
  const d = v < 10 ? 2 : v < 100 ? 1 : 0;
  return `${v.toFixed(d)} ${U[i]}`;
}

function hd(sec) {
  const s = Math.max(0, Math.round(sec));
  if (s < 60) return `${s}초`;
  if (s < 3600) return `${Math.floor(s / 60)}분 ${s % 60}초`;
  return `${Math.floor(s / 3600)}시간 ${Math.floor((s % 3600) / 60)}분`;
}

function el(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k === 'class') e.className = v;
    else if (k === 'text') e.textContent = v;
    else if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else e.setAttribute(k, v === true ? '' : v);
  }
  for (const c of kids) if (c !== null && c !== undefined) e.append(c);
  return e;
}

function splitName(name) {
  const base = name.split(/[\\/]/).pop();
  const i = base.lastIndexOf('.');
  return i > 0 ? [base.slice(0, i), base.slice(i)] : [base, ''];
}

function nameNode(name) {
  const [b, ext] = splitName(name);
  return el('span', { class: 'file-name', title: name }, b, ext ? el('span', { class: 'ext', text: ext }) : null);
}

function fileIcon() {
  const svg = document.createElementNS('http://www.w3.org/2000/svg', 'svg');
  svg.setAttribute('viewBox', '0 0 30 34');
  svg.setAttribute('class', 'file-ic');
  svg.setAttribute('aria-hidden', 'true');
  const p = document.createElementNS('http://www.w3.org/2000/svg', 'path');
  p.setAttribute('d', 'M4 2h15l7 7v22a1 1 0 0 1-1 1H4a1 1 0 0 1-1-1V3a1 1 0 0 1 1-1z');
  svg.append(p);
  return svg;
}

/** 긴 경로는 끝의 두 칸만: C:\Users\me\Downloads\P2PS → …\Downloads\P2PS */
function shortPath(p) {
  if (!p || p.length <= 42) return p || '';
  const sep = p.includes('\\') ? '\\' : '/';
  const parts = p.split(/[\\/]/).filter(Boolean);
  return `…${sep}${parts.slice(-2).join(sep)}`;
}

function errText(e) {
  return typeof e === 'string' ? e : (e && e.message) || String(e);
}

function toast(msg, ms) {
  const t = $('toast');
  t.textContent = msg;
  t.hidden = false;
  clearTimeout(S.toastTimer);
  S.toastTimer = setTimeout(() => { t.hidden = true; }, ms || 4200);
}

async function copyText(text) {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch (_) {
    const ta = el('textarea', { style: 'position:fixed;opacity:0' });
    ta.value = text;
    document.body.append(ta);
    ta.select();
    let ok = false;
    try { ok = document.execCommand('copy'); } catch (_) { ok = false; }
    ta.remove();
    return ok;
  }
}

// ───────────── 화면 전환 ─────────────

function show(name) {
  for (const s of document.querySelectorAll('.screen')) s.hidden = s.id !== `screen-${name}`;
  S.screen = name;
  $('main').scrollTop = 0;
  if (name === 'home' && S.prefs) renderWidgets();
}

// ───────────── 이벤트 (Rust → 화면) ─────────────
// 세션 번호(id)가 지금 세션과 같을 때만 반영한다. 명령 응답보다 이벤트가 먼저 올 수 있어서
// 아직 시작 처리 전인 새 세션의 이벤트는 잠깐 모아 뒀다가 시작할 때 다시 돌린다.

const early = [];

function on(name, fn) {
  T.event.listen(name, (e) => {
    const p = e.payload;
    if (p && typeof p.id === 'number') {
      if (p.id === S.sid) fn(p);
      else if (p.id > S.lastSid && p.id !== S.sid) {
        early.push([fn, p]);
        if (early.length > 200) early.shift();
      }
    } else {
      fn(p);
    }
  });
}

function adopt(id) {
  S.sid = id;
  const pending = early.splice(0);
  for (const [fn, p] of pending) {
    if (p.id === id) fn(p);
    else if (p.id > id) early.push([fn, p]);
  }
}

function endSession() {
  if (S.sid !== null) S.lastSid = Math.max(S.lastSid, S.sid);
  S.sid = null;
  S.pushing = null;
  $('modal-approve').hidden = true;
  refreshRecords();
  $('settings-btn').disabled = false;
  renderWidgets();
}

// ───────────── 상태 표시 ─────────────

/// 이번 실행에 적용된 연결 방식 (v0.6.3-1). 설정에서 바꿔도 다시 시작하기 전에는 그대로다.
function netMode() {
  return (S.info && S.info.netMode) || 'normal';
}

function renderNet(n) {
  const chip = $('net-chip');
  let state = n.state;
  let text = '시작 전';
  chip.title = '';
  if (n.state === 'starting') text = '연결 준비 중…';
  else if (n.state === 'ready') {
    const where = [n.relayRegion, n.relayMs != null ? `${n.relayMs}ms` : null].filter(Boolean).join(', ');
    text = `준비됨 · 중계 서버 연결됨${where ? ` (${where})` : ''}`;
    if (netMode() === 'relay-only') text = `중계 서버만 (시험용)${where ? ` · ${where}` : ''}`;
    if (n.vpn) {
      state = 'vpn';
      text = '준비됨 · VPN 주소가 보여요';
      chip.title = 'VPN(또는 공유 주소)이 켜져 있으면 직통이 잘 안 열릴 수 있어요. 느리면 VPN을 끄고 다시 해 보세요.';
    }
  } else if (n.state === 'local') {
    text = '같은 네트워크만 (시험용)';
  } else if (n.state === 'no-relay') {
    text = netMode() === 'relay-only' ? '중계 서버에 못 붙었어요 · "중계 서버만"이라 보낼 수 없어요' : '중계 서버에 못 붙었어요 · 같은 네트워크끼리만 될 수 있어요';
    chip.title = '인터넷 연결이나 학교·회사 방화벽을 확인해 주세요.';
  } else if (n.state === 'error') {
    text = '네트워크를 열지 못했어요';
    chip.title = n.message || '';
  }
  chip.dataset.state = state;
  $('net-text').textContent = text;
  $('w-pc-net').textContent = text;
}

function setRecords(lists) {
  S.recordsOk = lists.recordsOk || [];
  S.recordsFail = lists.recordsFail || [];
  renderRecords();
}

function refreshRecords() {
  invoke('get_records').then(setRecords).catch(() => {});
}

function peerAppKind(app) {
  if (!app) return null;
  if (app.startsWith('p2ps-desktop')) return 'desktop';
  if (app.startsWith('p2ps-cli')) return 'cli';
  return 'unknown';
}

function handleOf(peer) {
  if (!peer) return null;
  return `${peer.name || 'P2PS'}@${peer.id.slice(0, 6)}`;
}

const nowSec = () => Math.floor(Date.now() / 1000);

/** 새로 신뢰할 때 기본 기간 글자: "7일" / "무제한" */
function trustDaysLabel() {
  const d = S.prefs ? S.prefs.trustDays : 7;
  return d === 0 ? '무제한' : `${d}일`;
}

function trustValid(id) {
  return S.trusted.find((t) => t.id === id && t.expires > nowSec()) || null;
}

function daysLeft(t) {
  if (t.days === 0) return '무제한';
  const left = t.expires - nowSec();
  if (left <= 0) return '기간이 끝났어요';
  if (left < 3600) return `${Math.max(1, Math.ceil(left / 60))}분 남음`;
  if (left < 86400) return `${Math.ceil(left / 3600)}시간 남음`;
  return `${Math.ceil(left / 86400)}일 남음`;
}

/** 별명@앞6글자를 화면용으로: 별명은 굵게, @뒤는 회색. */
function handleNode(name, id, cls) {
  return el('span', { class: cls || 'dev-name', title: `${name || 'P2PS'}@${id}` }, name || 'P2PS', el('span', { class: 'at', text: `@${id.slice(0, 6)}` }));
}

function renderRecords() {
  const box = $('recent-list');
  box.replaceChildren();
  const fail = S.recTab === 'fail';
  $('rec-count-ok').textContent = S.recordsOk.length ? String(S.recordsOk.length) : '';
  $('rec-count-fail').textContent = S.recordsFail.length ? String(S.recordsFail.length) : '';
  $('rec-tab-ok').setAttribute('aria-selected', String(!fail));
  $('rec-tab-fail').setAttribute('aria-selected', String(fail));
  const list = fail ? S.recordsFail : S.recordsOk;
  if (!list.length) {
    box.append(el('div', { class: 'empty', text: fail ? '실패한 전송이 없어요.' : '아직 주고받은 파일이 없어요.' }));
    return;
  }
  for (const r of list) {
    const tag = el('span', { class: `tag ${r.role}`, text: r.role === 'send' ? '보냄' : '받음' });
    const right = el('div', { class: 'recent-right' });
    if (fail) {
      right.append(el('span', { class: 'recent-reason', title: r.reason || '', text: r.reason || '실패' }));
      if (r.role === 'send' && !r.legacy) {
        right.append(el('button', {
          type: 'button', class: 'btn ghost sm', text: '다시 보내기',
          onclick: (e) => { e.stopPropagation(); resend(r.id); },
        }));
      }
    } else if (r.path) {
      right.append(el('span', { class: 'path-text', 'data-kind': r.path, text: KIND_LABEL[r.path] || r.path }));
    }
    right.append(el('button', {
      type: 'button', class: 'recent-x', title: '이 기록 지우기', 'aria-label': `${r.title} 기록 지우기`, text: '×',
      onclick: async (e) => { e.stopPropagation(); setRecords(await invoke('remove_record', { id: r.id })); },
    }));
    const row = el('div', {
      class: 'recent-row', role: 'button', tabindex: '0', title: '자세히 보기',
      onclick: () => openRecord(r),
      onkeydown: (e) => { if (e.key === 'Enter' || e.key === ' ') { e.preventDefault(); openRecord(r); } },
    },
    el('div', { class: 'recent-left' }, tag, el('span', { class: 'recent-name', title: r.title, text: r.title }), el('span', { class: 'muted small', text: hb(r.bytes) })),
    right);
    box.append(row);
  }
}

// ───────────── 기록 상세 ─────────────

function kvRow(grid, label, value) {
  if (value === null || value === undefined || value === '') return;
  grid.append(el('span', { class: 'muted', text: label }));
  grid.append(typeof value === 'string' ? el('span', { text: value }) : value);
}

function openRecord(r) {
  S.openRecord = r;
  const send = r.role === 'send';
  const tag = $('rec-tag');
  tag.className = `tag ${r.role}`;
  tag.textContent = send ? '보냄' : '받음';
  $('rec-title').textContent = r.title;
  $('rec-title').title = r.title;
  const st = $('rec-status');
  st.dataset.ok = r.ok ? '1' : '0';
  st.textContent = r.ok
    ? (send ? '✓ 받는 쪽에서 모든 파일의 해시가 맞았어요' : '✓ 모든 파일의 해시가 맞았어요')
    : `실패 · ${r.reason || '알 수 없는 이유'}`;

  const g = $('rec-kv');
  g.replaceChildren();
  if (r.peer) {
    const kind = peerAppKind(r.peer.app);
    const who = el('span', { class: 'id-line' },
      el('span', { class: 'mono strong', text: handleOf(r.peer) }),
      kind ? el('span', { class: 'muted small', text: KIND_APP[kind] }) : null);
    kvRow(g, send ? '받은 PC' : '보낸 PC', who);
    kvRow(g, '전체 기기 ID', el('span', { class: 'id-line' },
      el('span', { class: 'mono small break', text: r.peer.id }),
      el('button', { type: 'button', class: 'btn ghost sm', text: '복사', onclick: async () => { if (await copyText(r.peer.id)) toast('기기 ID를 복사했어요.'); } })));
  }
  kvRow(g, '시작', r.started || null);
  kvRow(g, '끝', r.finished || r.at);
  if (r.secs != null) kvRow(g, '걸린 시간', r.secs < 10 ? `${r.secs.toFixed(1)}초` : hd(r.secs));
  if (r.split) kvRow(g, '나눠 보면', splitText(r.split, send));
  const squeezed = r.compress && r.compress.negotiated && r.compress.wireBytes && r.compress.origBytes / r.compress.wireBytes > 1.05;
  if (r.mbps != null) kvRow(g, '평균 속도', `${fmtMBps(r.mbps / 8)} · ${squeezed ? '체감 ' : ''}${fmtMbps(r.mbps)}${send ? ' (받는 쪽 확인까지)' : ''}`);
  else if (r.ok && !r.legacy) kvRow(g, '평균 속도', '작은 파일이라 생략');
  kvRow(g, r.ok ? '양' : '주고받은 양', r.ok ? hb(r.bytes) : `${hb(r.doneBytes || 0)} / ${hb(r.bytes)}`);
  if (r.paths && r.paths.length) {
    const seq = [];
    for (const p of r.paths) if (!seq.length || seq[seq.length - 1] !== p.kind) seq.push(p.kind);
    const box = el('span', {});
    seq.forEach((k, i) => { if (i) box.append(' → '); box.append(el('span', { class: 'path-text', 'data-kind': k, text: KIND_LABEL[k] || k })); });
    const firstRelay = r.paths[0].kind === 'relay';
    const direct = r.paths.find((p) => p.kind === 'lan' || p.kind === 'direct');
    if (firstRelay && direct) box.append(el('span', { class: 'muted small', text: `  (${direct.secs.toFixed(2)}초부터 직통)` }));
    kvRow(g, '경로', box);
  } else if (r.path) {
    kvRow(g, '경로', el('span', { class: 'path-text', 'data-kind': r.path, text: KIND_LABEL[r.path] || r.path }));
  }
  if (r.folder) kvRow(g, '저장 폴더', el('span', { class: 'small break', text: r.folder }));
  if (r.method) kvRow(g, '전송 방식', r.method);
  if (r.compress) kvRow(g, '압축', compressText(r.compress, r.mbps));
  if (r.quic) {
    const q = r.quic;
    kvRow(g, 'QUIC', `RTT 평균 ${q.rttMs.toFixed(1)}ms (최소 ${q.rttMinMs.toFixed(1)} · 최대 ${q.rttMaxMs.toFixed(1)}) · 혼잡 창 최대 ${hb(q.cwndMax)} · 잃은 패킷 ${q.lostPackets.toLocaleString()} / ${q.sentPackets.toLocaleString()} (${q.lossPct.toFixed(2)}%)`);
  }

  const files = r.files || [];
  $('rec-files-head').textContent = files.length ? `파일 ${r.fileCount || files.length}개` : '';
  const ul = $('rec-files');
  ul.replaceChildren();
  for (const f of files) {
    const mark = r.ok || f.ok
      ? el('span', { class: f.ok ? 'file-ok' : 'file-bad', text: f.ok ? '✓' : '✗' })
      : el('span', { class: 'file-bad', text: '멈춤' });
    ul.append(el('li', {},
      el('div', { class: 'file-main' }, nameNode(f.name), el('span', { class: 'file-sub', title: f.savedAs || f.src || '', text: f.savedAs || f.src || '' })),
      el('span', { class: 'file-size', text: hb(f.size) }),
      mark,
      !send && f.ok && f.savedAs ? el('button', { type: 'button', class: 'btn ghost sm', text: '보기', onclick: () => invoke('open_path', { path: f.savedAs, select: true }).catch((e) => toast(errText(e))) }) : null));
  }
  if ((r.fileCount || 0) > files.length) ul.append(el('li', { class: 'muted small', text: `… 외 ${r.fileCount - files.length}개` }));

  const det = $('rec-detail');
  const notes = [];
  if (r.detail && r.reason && !r.detail.trim().endsWith(r.reason.replace(/…$/, ''))) notes.push(r.detail);
  else if (r.detail && !r.reason) notes.push(r.detail);
  if (r.legacy) notes.push('v0.2.1 이전에 남은 기록이라 상대 기기·파일 목록 같은 자세한 정보가 없어요.');
  if (!r.ok && !send) notes.push('받은 쪽에서는 다시 받을 수 없어요. 보내는 PC에서 다시 보내 달라고 해 주세요.');
  det.textContent = notes.join('\n\n');
  det.hidden = !notes.length;
  det.classList.toggle('error-msg', !r.legacy || !r.ok);

  $('rec-log').hidden = !r.log;
  $('rec-folder').hidden = !r.folder;
  $('rec-resend').hidden = r.ok || !send || r.legacy;
  renderRecTrust();
  $('modal-record').hidden = false;
  $('rec-close').focus();
}

function renderRecTrust() {
  const r = S.openRecord;
  const box = $('rec-trust');
  const kind = r && r.peer ? peerAppKind(r.peer.app) : null;
  if (!r || !r.peer || r.legacy || kind === 'cli' || r.peer.id === S.deviceFull) { box.hidden = true; return; }
  const t = trustValid(r.peer.id);
  box.hidden = false;
  $('rec-trust-text').textContent = t
    ? `신뢰하는 기기예요 · ${daysLeft(t)}`
    : `서로 신뢰하면 다음부터 티켓 없이 바로 보낼 수 있어요 (${trustDaysLabel()}).`;
  $('rec-trust-btn').hidden = !!t;
}

function closeRecord() {
  $('modal-record').hidden = true;
  S.openRecord = null;
}

async function resend(id) {
  if (S.sid !== null) { toast('이미 다른 전송이 진행 중이에요.'); return; }
  try {
    const plan = await invoke('resend_plan', { id });
    if (!plan.paths.length) {
      toast(plan.missing.length ? `원래 파일을 찾을 수 없어요:\n${plan.missing.join('\n')}` : '다시 보낼 파일이 없어요.', 7000);
      return;
    }
    closeRecord();
    await startSend(plan.paths, id);
    if (plan.missing.length) toast(`없어진 파일 ${plan.missing.length}개는 빼고 보내요.`, 6000);
  } catch (e) {
    toast(errText(e), 7000);
  }
}

async function pickOutDir() {
  try {
    const p = await invoke('pick_folder', { start: S.outDir });
    if (p) { S.outDir = p; renderOutDir(); }
  } catch (e) {
    toast(errText(e), 6000);
  }
}

/** 저장 폴더가 앱 폴더라 Rust가 다른 곳으로 바꿨다 (v0.7.0). */
function outDirMoved(to) {
  S.outDir = to;
  renderOutDir();
  toast(`앱이 있는 폴더에는 저장할 수 없어서 저장 위치를 바꿨어요: ${shortPath(to)}`, 8000);
}
on('out-dir:moved', (p) => outDirMoved(p.to));

function renderOutDir() {
  const so = $('set-out-dir');
  so.textContent = shortPath(S.outDir);
  so.title = S.outDir;
  const o = $('out-dir');
  o.textContent = shortPath(S.outDir);
  o.title = S.outDir;
}

// ───────────── 경로 ─────────────

function resetPaths() {
  S.path = null;
  S.pathLog = [];
  renderPaths();
}

function pathSummary() {
  if (!S.pathLog.length) return '확인 중';
  const last = S.pathLog[S.pathLog.length - 1];
  const firstRelay = S.pathLog[0].kind === 'relay';
  const direct = S.pathLog.find((p) => p.kind === 'lan' || p.kind === 'direct');
  let s = KIND_LABEL[last.kind];
  if (firstRelay && direct && last.kind !== 'relay') s += ` (${direct.secs.toFixed(2)}초에 중계 → 직통)`;
  return s;
}

function renderPaths() {
  const kind = S.path || 'none';
  $('path-now').dataset.kind = kind;
  $('path-now-label').textContent = S.path ? KIND_LABEL[S.path] : '확인 중';
  $('path-now-desc').textContent = S.path ? KIND_DESC[S.path] : '연결 경로를 확인하는 중이에요.';
  for (const d of document.querySelectorAll('.path-legend div')) {
    d.classList.toggle('now', d.dataset.kind === S.path);
  }
  const log = $('path-log');
  log.replaceChildren();
  S.pathLog.forEach((p, i) => {
    const label = i === 0 ? KIND_LABEL[p.kind] : `${KIND_LABEL[p.kind]}${KIND_TO[p.kind]} 바뀜`;
    log.append(el('div', { class: 'path-log-row' },
      el('span', { class: 't', text: `${p.secs.toFixed(2)}초` }),
      el('span', { class: 'path-text', 'data-kind': p.kind, text: label })));
  });
  if (!S.pathLog.length) log.append(el('span', { class: 'muted small', text: '아직 없음' }));
  $('recv-path').textContent = pathSummary();
  $('approve-path').textContent = S.pathLog.length ? `지금 경로: ${pathSummary()}` : '';
}

// ───────────── 보내기 ─────────────

async function startSend(paths, resendOf) {
  if (S.sid !== null) { toast('이미 다른 전송이 진행 중이에요.'); return; }
  try {
    const r = await invoke('send_start', { paths, resendOf: resendOf || null });
    $('settings-btn').disabled = true;
    S.role = 'send';
    S.files = r.files;
    S.ticket = null;
    S.approved = false;
    S.pushing = null;
    resetPaths();
    resetSendUi();
    renderSendFiles();
    const nb = S.nearby.length, tr = S.trusted.filter((t) => t.expires > nowSec()).length;
    showSendTab(nb ? 'nearby' : tr ? 'trusted' : 'ticket');
    renderTargets();
    show('send');
    adopt(r.id);
  } catch (e) {
    toast(errText(e), 6000);
  }
}

function resetSendUi() {
  const box = $('ticket-box');
  box.className = 'ticket-box';
  box.replaceChildren(el('span', { class: 'spinner' }), ' 주소를 준비하는 중…');
  $('copy-ticket').disabled = true;
  $('copy-cli').disabled = true;
  $('send-status-line').textContent = '주소를 준비하는 중…';
  $('send-wait').hidden = true;
  $('send-wait-text').textContent = '받는 PC를 고르거나, 티켓으로 연결을 기다리는 중…';
  $('send-vpn').hidden = true;
  $('send-add').hidden = false;
  $('push-panel').hidden = true;
  $('send-tabs').hidden = false;
}

// ───────────── 받는 PC 고르기 (주변 기기·신뢰하는 기기·티켓) ─────────────

function showSendTab(name) {
  S.stab = name;
  for (const t of document.querySelectorAll('#send-tabs .tab')) t.setAttribute('aria-selected', String(t.dataset.stab === name));
  for (const p of document.querySelectorAll('.stab-panel')) p.hidden = S.pushing !== null || p.dataset.spanel !== name;
}

function devRow(main, sub, right, dotOn) {
  return el('li', { class: 'dev-row' },
    dotOn === undefined ? null : el('span', { class: `dev-dot${dotOn ? ' on' : ''}`, title: dotOn ? '주변에 있어요' : '주변에서 안 보여요' }),
    el('div', { class: 'dev-main' }, main, sub),
    ...right);
}

function renderTargets() {
  const busy = S.pushing !== null || S.approved;
  const near = $('send-nearby');
  near.replaceChildren();
  for (const d of S.nearby) {
    near.append(devRow(handleNode(d.name, d.id),
      el('span', { class: 'dev-sub', text: '주변 기기' }),
      [d.trusted ? el('span', { class: 'trust-badge', text: '신뢰함' }) : null,
        el('button', { type: 'button', class: 'btn primary sm', text: '보내기', disabled: busy, onclick: () => pushTo(d.id) })]));
  }
  if (!S.nearby.length) {
    near.append(el('li', { class: 'dev-empty', text: '아직 보이는 기기가 없어요. 받는 PC의 P2PS에서 설정 → 주변 기기 → "주변 기기로 탐색"을 켜 달라고 하세요. 같은 공유기(와이파이)에 있어야 해요.' }));
  }
  const tl = $('send-trusted');
  tl.replaceChildren();
  const valid = S.trusted.filter((t) => t.expires > nowSec());
  for (const t of valid) {
    const here = S.nearby.some((d) => d.id === t.id);
    tl.append(devRow(handleNode(t.name, t.id),
      el('span', { class: 'dev-sub', text: `${daysLeft(t)} · ${here ? '주변에 있어요' : '주변에서 안 보여도 켜져 있으면 보낼 수 있어요'}` }),
      [el('button', { type: 'button', class: 'btn primary sm', text: '보내기', disabled: busy, onclick: () => pushTo(t.id) })], here));
  }
  if (!valid.length) {
    tl.append(el('li', { class: 'dev-empty', text: '신뢰하는 기기가 없어요. 설정 → 신뢰하는 기기에서 추가하거나, 최근 전송 기록을 열어 신청할 수 있어요.' }));
  }
  $('stab-count-nearby').textContent = S.nearby.length ? String(S.nearby.length) : '';
  $('stab-count-trusted').textContent = valid.length ? String(valid.length) : '';
}

async function pushTo(target) {
  if (S.sid === null || S.pushing !== null || S.approved) return;
  try {
    await invoke('send_push', { id: S.sid, target });
  } catch (e) {
    toast(errText(e), 6000);
  }
}

on('send:pushing', (p) => {
  S.pushing = p;
  $('send-tabs').hidden = true;
  showSendTab(S.stab);
  $('push-panel').hidden = false;
  $('send-wait').hidden = true;
  $('push-title').textContent = '받는 PC에 연결하는 중…';
  $('push-handle').textContent = p.handle;
  $('push-code').textContent = p.code;
  $('push-help').textContent = p.trusted
    ? '신뢰하는 기기예요. 상대 설정에 따라 바로 받거나, 받을지 물어봐요.'
    : '상대 화면에도 같은 확인 코드가 떠요. 코드가 같은지 상대와 확인하세요.';
  $('send-status-line').textContent = `${p.handle}에 보내는 중…`;
  renderTargets();
  renderSendFiles();
});

on('send:pushed', () => {
  S.approved = true;
  S.peer = S.pushing ? S.pushing.handle : '';
  renderSendFiles();
  $('push-title').textContent = '연결됐어요. 받는 PC에서 받을지 고르는 중…';
  $('send-status-line').textContent = '연결됐어요.';
});

on('send:push-failed', (p) => {
  S.pushing = null;
  S.approved = false;
  $('push-panel').hidden = true;
  $('send-tabs').hidden = false;
  $('send-wait').hidden = S.ticket === null;
  showSendTab(S.stab);
  renderSendFiles();
  renderTargets();
  resetPaths();
  $('send-status-line').textContent = '받는 PC를 고르거나 티켓을 보내 주세요.';
  toast(`보내지 못했어요: ${p.reason}`, 8000);
});

function renderSendFiles() {
  const ul = $('send-files');
  ul.replaceChildren();
  const total = S.files.reduce((a, f) => a + f.size, 0);
  $('send-files-title').textContent = `보낼 파일 ${S.files.length}개`;
  $('send-total').textContent = `합계 ${hb(total)}`;
  for (const f of S.files) {
    ul.append(el('li', {},
      fileIcon(),
      el('div', { class: 'file-main' }, nameNode(f.name)),
      el('span', { class: 'file-size', text: hb(f.size) }),
      S.approved || S.pushing ? null : el('button', { type: 'button', class: 'file-x', 'aria-label': `${f.name} 빼기`, title: '빼기', text: '×', onclick: () => removeFile(f.path) })));
  }
  $('send-add').hidden = S.approved || S.pushing !== null;
}

async function setSendFiles(paths) {
  if (S.sid === null || S.approved) return;
  try {
    S.files = await invoke('send_set_files', { id: S.sid, paths });
    renderSendFiles();
  } catch (e) {
    toast(errText(e), 6000);
  }
}

async function removeFile(path) {
  const rest = S.files.filter((f) => f.path !== path).map((f) => f.path);
  if (!rest.length) {
    await invoke('cancel', { id: S.sid });
    return;
  }
  setSendFiles(rest);
}

async function addFiles(paths) {
  if (!paths || !paths.length) return;
  const all = S.files.map((f) => f.path);
  for (const p of paths) if (!all.includes(p)) all.push(p);
  setSendFiles(all);
}

on('send:ticket', (p) => {
  S.ticket = p.ticket;
  const box = $('ticket-box');
  box.className = 'ticket-box ready';
  box.textContent = p.ticket;
  $('copy-ticket').disabled = false;
  $('copy-cli').disabled = false;
  if (S.pushing === null) {
    $('send-status-line').textContent = '받는 PC를 고르거나 티켓을 보내 주세요.';
    $('send-wait').hidden = false;
  }
  $('send-vpn').hidden = !p.vpn;
});

on('send:request', (p) => {
  $('approve-device').textContent = p.knownName ? `${p.knownName}@${p.device} (지난 기록의 별명)` : `@${p.device} (처음 보는 기기)`;
  $('approve-code').textContent = p.code;
  renderPaths();
  $('modal-approve').hidden = false;
  $('approve-no').focus();
});

on('send:request-gone', (p) => {
  $('modal-approve').hidden = true;
  resetPaths();
  toast(`받는 PC와 연결이 끊겼어요: ${p.reason}.\n다른 연결을 기다려요.`, 6000);
});

on('send:rejected', () => {
  $('modal-approve').hidden = true;
  resetPaths();
  toast('거절했어요. 다른 연결을 기다려요.');
});

on('send:approved', () => {
  S.approved = true;
  S.peer = $('approve-device').textContent.replace(/ \(.*\)$/, '');
  renderSendFiles();
  renderTargets();
  $('send-status-line').textContent = '허용했어요.';
  $('send-wait-text').textContent = '받는 PC에서 받을지 고르는 중…';
});

// ───────────── 받기 ─────────────

function setStep(n) {
  for (const li of document.querySelectorAll('#recv-steps li')) {
    const k = Number(li.dataset.step);
    li.dataset.state = k < n ? 'done' : k === n ? 'now' : '';
  }
}

function resetRecvUi() {
  setStep(1);
  S.pushIn = null;
  $('recv-h1').textContent = '파일 받기';
  $('recv-steps').hidden = false;
  $('recv-trusted').hidden = true;
  $('offer-yes').hidden = false;
  $('offer-no').hidden = false;
  $('recv-status-line').textContent = '보내는 PC에 연결하는 중…';
  $('recv-code').textContent = '··· ···';
  $('recv-code-help').textContent = '연결되면 확인 코드가 나와요.';
  $('recv-device').textContent = '-';
  $('recv-path').textContent = '-';
  $('recv-vpn').hidden = true;
  $('recv-wait').hidden = false;
  $('recv-offer').hidden = true;
  $('recv-wait-title').textContent = '보내는 PC에 연결하는 중…';
  $('recv-wait-sub').textContent = '보통 몇 초면 돼요';
  $('offer-yes').disabled = false;
  $('offer-no').disabled = false;
}

async function startReceive(ev) {
  ev.preventDefault();
  if (S.sid !== null) { toast('이미 다른 전송이 진행 중이에요.'); return; }
  const err = $('recv-error');
  err.hidden = true;
  const btn = $('recv-go');
  btn.disabled = true;
  try {
    const id = await invoke('receive_start', { ticket: $('ticket-input').value, outDir: S.outDir });
    S.role = 'receive';
    S.peer = '';
    $('settings-btn').disabled = true;
    resetPaths();
    resetRecvUi();
    show('recv');
    adopt(id);
  } catch (e) {
    err.textContent = errText(e);
    err.hidden = false;
  } finally {
    btn.disabled = false;
  }
}

// 밀어 받기: 다른 기기가 이 PC로 바로 보냈다. 화면 쪽에서는 세션을 시작한 적이 없으니 여기서 맡는다.
T.event.listen('recv:incoming', (e) => {
  const p = e.payload;
  if (S.sid !== null || p.id <= S.lastSid) return;
  for (const m of ['modal-record', 'modal-trust-add']) $(m).hidden = true;
  S.openRecord = null;
  S.role = 'receive';
  $('settings-btn').disabled = true;
  resetPaths();
  resetRecvUi();
  S.pushIn = p;
  S.peer = p.knownName ? `${p.knownName}@${p.device}` : `@${p.device}`;
  $('recv-h1').textContent = '파일이 왔어요';
  $('recv-steps').hidden = true;
  $('recv-status-line').textContent = `${S.peer}이(가) 이 PC로 바로 보냈어요`;
  $('recv-code').textContent = p.code;
  $('recv-code-help').textContent = p.trusted
    ? (p.auto ? '신뢰하는 기기라 묻지 않고 바로 받아요.' : '신뢰하는 기기예요. 받을지 골라 주세요.')
    : '보내는 PC 화면의 코드와 같은지 확인하세요. 모르는 기기면 안 받기를 누르세요.';
  $('recv-device').textContent = S.peer;
  $('recv-trusted').hidden = !p.trusted;
  $('recv-wait-title').textContent = '보낼 파일 목록을 받는 중…';
  $('recv-wait-sub').textContent = '';
  show('recv');
  adopt(p.id);
});

on('recv:connecting', (p) => {
  setStep(1);
  $('recv-wait-title').textContent = '보내는 PC에 연결하는 중…';
  $('recv-wait-sub').textContent = p.secs
    ? `아직 연결하는 중… (${p.secs}초)\n보내는 PC의 P2PS가 "받는 PC를 기다리는 중"인지 확인해 주세요`
    : '보통 몇 초면 돼요';
});

on('recv:retry', () => {
  $('recv-wait-sub').textContent = '응답이 없어서 한 번 더 시도해요…';
});

on('recv:connected', (p) => {
  setStep(2);
  S.peer = p.knownName ? `${p.knownName}@${p.device}` : `@${p.device}`;
  $('recv-status-line').textContent = `연결됐어요 (${p.secs.toFixed(2)}초)`;
  $('recv-code').textContent = p.code;
  $('recv-code-help').textContent = '보내는 PC 화면의 코드와 같은지 확인하세요. 다르면 그만두세요.';
  $('recv-device').textContent = S.peer;
  $('recv-vpn').hidden = !p.vpn;
  $('recv-wait-title').textContent = '보내는 PC에서 허용을 기다리는 중…';
  $('recv-wait-sub').textContent = '보내는 PC 화면에 같은 확인 코드가 보이면 "허용"을 눌러 달라고 하세요';
});

on('recv:offer', (p) => {
  setStep(3);
  $('recv-status-line').textContent = S.pushIn
    ? (p.auto ? `${S.peer}이(가) 보낸 파일을 바로 받는 중…` : `${S.peer}이(가) 보낸 파일이에요. 받을지 골라 주세요.`)
    : '보내는 PC가 허용했어요. 받을지 골라 주세요.';
  S.offerFiles = p.files;
  if (p.peerHandle) {
    S.peer = p.peerHandle;
    $('recv-device').textContent = `${p.peerHandle} · ${KIND_APP[p.peerKind] || ''}`;
  }
  $('offer-title').textContent = `보내는 PC가 보낸 파일 ${p.files.length}개`;
  $('offer-total').textContent = `합계 ${hb(p.total)}`;
  const ul = $('offer-files');
  ul.replaceChildren();
  let renamed = false;
  for (const f of p.files) {
    const saved = f.target.split(/[\\/]/).pop();
    if (saved !== f.name.split('/').pop()) renamed = true;
    ul.append(el('li', {},
      fileIcon(),
      el('div', { class: 'file-main' }, nameNode(f.name), saved !== f.name.split('/').pop() ? el('span', { class: 'file-sub', text: `→ ${saved}` }) : null),
      el('span', { class: 'file-size', text: hb(f.size) })));
  }
  const folder = $('offer-folder');
  folder.textContent = shortPath(p.folder);
  folder.title = p.folder;

  const checks = $('offer-checks');
  checks.replaceChildren();
  let blocked = false;
  const add = (level, text) => checks.append(el('li', { 'data-level': level }, el('span', { class: 'ck', text: level === 'ok' ? '✓' : '!' }), el('span', { text })));
  if (p.free != null) {
    if (p.free >= p.total) add('ok', `저장 공간 충분해요 (남은 공간 ${hb(p.free)})`);
    else { add('bad', `저장 공간이 모자라요 (필요 ${hb(p.total)}, 남은 공간 ${hb(p.free)}). 안 받기를 누르고 다른 폴더를 골라 주세요.`); blocked = true; }
  }
  if (p.fatProblem) {
    add('bad', '이 드라이브는 FAT32라 4 GB가 넘는 파일을 저장할 수 없어요. 안 받기를 누르고 다른 드라이브(NTFS·exFAT)를 골라 주세요.');
    blocked = true;
  } else if (p.fs && /^fat(32)?$/i.test(p.fs)) {
    add('ok', '4 GB보다 큰 파일이 없어서 FAT32 드라이브에도 저장할 수 있어요');
  }
  if (renamed) add('warn', '같은 이름의 파일이 있거나 쓸 수 없는 글자가 있어서, 이름을 바꿔 저장하는 파일이 있어요 (→ 표시)');
  $('offer-yes').disabled = blocked;
  $('offer-yes').hidden = !!p.auto;
  $('offer-no').hidden = !!p.auto;
  $('recv-wait').hidden = true;
  $('recv-offer').hidden = false;
  if (!p.auto) (blocked ? $('offer-no') : $('offer-yes')).focus();
});

// ───────────── 전송 중 ─────────────

function enterTransfer() {
  const send = S.role === 'send';
  const scr = $('screen-transfer');
  scr.dataset.role = S.role;
  $('xfer-title').textContent = send ? '보내는 중' : '받는 중';
  $('xfer-sub').textContent = S.peer ? `${send ? '받는' : '보내는'} 기기 ${S.peer}` : '';
  S.speeds = [];
  $('xfer-spark-line').setAttribute('points', '');
  const files = send ? S.files : S.offerFiles;
  const ul = $('xfer-files');
  ul.replaceChildren();
  for (const f of files) {
    ul.append(el('li', {}, el('div', { class: 'file-main' }, nameNode(f.name)), el('span', { class: 'file-size', text: hb(f.size) })));
  }
  renderPaths();
  show('transfer');
}

function drawSpark() {
  const v = S.speeds;
  const line = $('xfer-spark-line');
  if (v.length < 2) { line.setAttribute('points', ''); return; }
  const n = Math.min(v.length, 120);
  const per = v.length / n;
  const pts = [];
  let max = 0;
  const vals = [];
  for (let i = 0; i < n; i++) {
    const a = Math.floor(i * per), b = Math.max(a + 1, Math.floor((i + 1) * per));
    const slice = v.slice(a, b);
    const avg = slice.reduce((x, y) => x + y, 0) / slice.length;
    vals.push(avg);
    max = Math.max(max, avg);
  }
  max = max * 1.08 || 1;
  vals.forEach((y, i) => pts.push(`${((i / (n - 1)) * 300).toFixed(1)},${(54 - (y / max) * 50).toFixed(1)}`));
  line.setAttribute('points', pts.join(' '));
  const lo = Math.min(...vals) * 8 / 1e6, hi = Math.max(...vals) * 8 / 1e6;
  $('xfer-spark').setAttribute('aria-label', `시작부터 지금까지의 속도 그래프, ${fmtMbps(lo)}에서 ${fmtMbps(hi)} 사이`);
}

on('progress', (p) => {
  if (S.screen !== 'transfer') {
    if (p.phase !== 'transferring' && p.phase !== 'finishing') return;
    $('modal-approve').hidden = true;
    enterTransfer();
  }
  const pct = p.total ? (p.done * 100) / p.total : 0;
  $('xfer-pct').replaceChildren(pct.toFixed(1), el('small', { text: '%' }));
  $('xfer-bytes').textContent = `${hb(p.done)} / ${hb(p.total)}`;
  $('xfer-fill').style.width = `${pct.toFixed(2)}%`;
  $('xfer-bar').setAttribute('aria-valuenow', String(Math.round(pct)));
  if (p.speed != null) {
    $('xfer-speed').textContent = fmtMBps(p.speed / 1e6);
    // 압축으로 회선보다 빨라 보이면 체감·회선을 둘 다 (체감 = 원본 기준, 회선 = 실제로 오간 데이터)
    const squeezed = p.wireSpeed != null && p.wireSpeed > 0 && p.speed > p.wireSpeed * 1.05;
    $('xfer-mbps').textContent = `${squeezed ? '체감 ' : ''}${fmtMbps((p.speed * 8) / 1e6)}`;
    $('xfer-wire').hidden = !squeezed;
    if (squeezed) $('xfer-wire').textContent = `회선 ${fmtMbps((p.wireSpeed * 8) / 1e6)} · 압축 ${(p.speed / p.wireSpeed).toFixed(1)}배`;
    S.speeds.push(p.speed);
    drawSpark();
  } else if (p.phase === 'transferring') {
    $('xfer-speed').textContent = p.total < 1e6 ? '-' : '재는 중…';
    $('xfer-mbps').textContent = '';
    $('xfer-wire').hidden = true;
  }
  // v0.6.3: 남은 시간은 남은 회선 바이트 ÷ 회선 속도. 처음 몇 초는 '계산 중'.
  $('xfer-eta').textContent = p.phase === 'transferring' && p.eta != null ? `약 ${hd(p.eta)}`
    : p.phase === 'transferring' && (p.etaCalc || p.wireSent != null) ? '계산 중'
    : p.phase === 'finishing' ? '곧 끝나요' : '-';
  $('xfer-elapsed').textContent = p.elapsed != null ? hd(p.elapsed) : '-';
  let phase = '';
  // v0.6.0: 진행률은 받는 PC가 받아 쓴 양. 보낸 양이 많이 앞서면(중계 등) 한 줄로 알려 준다.
  if (p.phase === 'transferring' && p.sent != null) phase = `보냄 ${hb(p.sent)} · 받는 PC 확인 ${hb(p.done)}`;
  // v0.6.2: 받는 PC 첫 확인 전(중계에서 몇 초)에는 0%로 멈춰 보이지 않게 보낸 양을 보여 준다.
  if (p.phase === 'transferring' && p.wireSent != null) phase = `보내는 중 · 회선 ${hb(p.wireSent)}`;
  if (p.phase === 'finishing') {
    phase = S.role === 'send'
      ? '다 보냈어요. 받는 PC가 파일 전체 해시를 확인하는 중…'
      : '다 받았어요. 파일 전체 해시를 확인하고 저장하는 중…';
  }
  $('xfer-phase').textContent = phase;
  if (p.path && p.path !== S.path) { S.path = p.path; renderPaths(); }
});

on('path', (p) => {
  S.path = p.kind;
  S.pathLog.push({ secs: p.secs, kind: p.kind });
  renderPaths();
});

on('notice', (p) => toast(p.message, 7000));

// ───────────── 끝 ─────────────

function pathsNode(paths, directFrom) {
  const box = el('span', {});
  paths.forEach((k, i) => {
    if (i) box.append(' → ');
    box.append(el('span', { class: 'path-text', 'data-kind': k, text: KIND_LABEL[k] || k }));
  });
  if (!paths.length) box.append('-');
  $('done-path-sub').textContent = directFrom != null ? `${directFrom.toFixed(2)}초부터 직통` : '';
  return box;
}

on('done', (p) => {
  const send = p.role === 'send';
  endSession();
  if (p.declined) {
    $('done-detail').hidden = true;
    $('done-peer').hidden = true;
    if (send) {
      $('done-icon').dataset.ok = '2';
      $('done-title').textContent = '받는 쪽에서 받지 않기로 했어요';
      $('done-sub').textContent = '보낸 파일은 없어요. 다시 보내려면 처음으로 돌아가 파일을 골라 주세요.';
      $('done-stats').hidden = true;
      $('done-files').replaceChildren();
      $('done-motw').hidden = true;
      $('done-open').hidden = true;
      show('done');
    } else {
      show('home');
      toast('받지 않았어요.');
    }
    return;
  }
  $('done-stats').hidden = false;
  const peerLine = $('done-peer');
  peerLine.hidden = !p.peerHandle;
  peerLine.textContent = p.peerHandle ? `${send ? '받은 PC' : '보낸 PC'}: ${p.peerHandle}` : '';
  const det = $('done-detail');
  det.hidden = p.recordId == null;
  det.onclick = () => {
    const r = [...S.recordsOk, ...S.recordsFail].find((x) => x.id === p.recordId);
    if (r) openRecord(r);
    else invoke('get_records').then((l) => { setRecords(l); const x = [...S.recordsOk, ...S.recordsFail].find((y) => y.id === p.recordId); if (x) openRecord(x); });
  };
  $('done-title').textContent = p.allOk ? (send ? '다 보냈어요' : '다 받았어요') : '일부 파일이 실패했어요';
  $('done-sub').textContent = p.allOk
    ? (send ? '받는 PC에서 모든 파일이 해시까지 일치한다고 확인했어요.' : '모든 파일이 해시까지 일치해요.')
    : '해시가 맞지 않은 파일은 저장하지 않았어요. 다시 보내 주세요.';
  $('done-bytes-label').textContent = send ? '보낸 양' : '받은 양';
  $('done-bytes').textContent = hb(p.bytes);
  $('done-time').textContent = p.secs < 10 ? `${p.secs.toFixed(1)}초` : hd(p.secs);
  $('done-split').hidden = !p.split;
  $('done-split').textContent = splitText(p.split, send);
  const ratio = p.compressRatio != null && p.compressRatio > 1.05 ? p.compressRatio : null;
  if (p.mbPerS != null) {
    $('done-speed').textContent = fmtMBps(p.mbPerS);
    $('done-mbps').textContent = `${ratio ? '체감 ' : ''}${fmtMbps(p.mbPerS * 8)}${send ? ' · 받는 쪽 확인까지' : ''}`;
  } else {
    $('done-speed').textContent = '-';
    $('done-mbps').textContent = '작은 파일이라 생략';
  }
  $('done-wire').hidden = !ratio;
  if (ratio) $('done-wire').textContent = p.mbPerS != null ? `회선 ${fmtMbps((p.mbPerS * 8) / ratio)} · 압축 ${ratio.toFixed(1)}배` : `압축 ${ratio.toFixed(1)}배`;
  $('done-path').replaceChildren(pathsNode(p.paths, p.directFrom));
  const ul = $('done-files');
  ul.replaceChildren();
  for (const f of p.files) {
    ul.append(el('li', {},
      fileIcon(),
      el('div', { class: 'file-main' }, nameNode(f.name),
        el('span', { class: 'file-sub', title: f.savedAs || '', text: f.savedAs || `해시 ${f.hash}…` })),
      el('span', { class: f.ok ? 'file-ok' : 'file-bad', text: f.ok ? '✓ 해시 일치' : '✗ 실패' }),
      !send && f.ok && f.savedAs ? el('button', { type: 'button', class: 'btn ghost sm', text: '보기', onclick: () => invoke('open_path', { path: f.savedAs, select: true }).catch((e) => toast(errText(e))) }) : null));
  }
  $('done-motw').hidden = send;
  $('done-scan').hidden = send || !p.scanAfter;
  $('done-open').hidden = send || !p.folder;
  $('done-open').onclick = () => invoke('open_path', { path: p.folder, select: false }).catch((e) => toast(errText(e)));
  show('done');
});

on('failed', (p) => {
  endSession();
  $('error-title').textContent = p.role === 'send' ? '보내기가 멈췄어요' : '받기가 멈췄어요';
  $('error-msg').textContent = p.message;
  const lb = $('error-log');
  lb.hidden = !p.log;
  lb.onclick = () => invoke('open_path', { path: p.log, select: true }).catch((e) => toast(errText(e)));
  show('error');
});

on('canceled', () => {
  endSession();
  show('home');
  toast('그만뒀어요.');
});

on('net-status', renderNet);

on('confirm-close', () => {
  $('modal-close').hidden = false;
  $('close-no').focus();
});

// 파일 끌어다 놓기 (창 전체)
// v0.5.5: 보내기·받기 완료 화면(과 오류 화면)에서도 바로 끌어다 놓아 보낼 수 있다.
const DROP_START = ['home', 'done', 'error'];
on('drag', (p) => {
  const canTake = (DROP_START.includes(S.screen) && S.sid === null) || (S.screen === 'send' && !S.approved);
  if (p.kind === 'enter') {
    $('drop-overlay').hidden = !canTake;
    $('dropzone').classList.toggle('over', canTake && S.screen === 'home');
  } else if (p.kind === 'leave') {
    $('drop-overlay').hidden = true;
    $('dropzone').classList.remove('over');
  } else if (p.kind === 'drop') {
    $('drop-overlay').hidden = true;
    $('dropzone').classList.remove('over');
    if (!p.paths.length) return;
    if (DROP_START.includes(S.screen) && S.sid === null) startSend(p.paths);
    else if (S.screen === 'send' && !S.approved) addFiles(p.paths);
    else toast('지금은 파일을 더할 수 없어요.');
  }
});

// ───────────── 버튼 ─────────────

/** 왼쪽 위 로고·이름 → 처음 화면 (v0.5.5).
 *  - 주고받는 중(전송 화면)에는 그만두지 않고 알려만 준다.
 *  - 보내기·받기 준비 화면(아직 데이터가 안 오갈 때)은 그 세션을 그만두고 처음 화면으로 (그만두기 버튼과 같음).
 *  - 설정·완료·오류 화면은 바로 처음 화면으로. 설정은 바꿀 때마다 이미 저장돼 있다. */
function logoHome() {
  if (S.screen === 'firstrun') return;
  if (!$('modal-record').hidden) closeRecord();
  if (!$('modal-trust-add').hidden) closeTrustAdd();
  if (S.sid !== null) {
    if (S.screen === 'transfer') { toast('주고받는 중이에요. 그만두려면 [그만두기]를 눌러 주세요.'); return; }
    invoke('cancel', { id: S.sid }); // 'canceled' 이벤트가 처음 화면으로 보낸다
    return;
  }
  if (S.screen === 'home') { $('main').scrollTop = 0; return; }
  show('home');
}

function wire() {
  $('firstrun-ok').addEventListener('click', () => { show('home'); startNetwork(true); });

  $('pick-files').addEventListener('click', async () => {
    const paths = await invoke('pick_files');
    if (paths.length) startSend(paths);
  });
  $('send-add').addEventListener('click', async () => addFiles(await invoke('pick_files')));
  $('copy-ticket').addEventListener('click', async () => {
    if (S.ticket && await copyText(S.ticket)) toast('티켓을 복사했어요. 받는 PC의 P2PS "파일 받기" 칸에 붙여 넣으세요.');
  });
  $('copy-cli').addEventListener('click', async () => {
    if (S.ticket && await copyText(`.\\p2ps.exe receive ${S.ticket}`)) toast('명령어를 복사했어요. 받는 PC의 p2ps.exe가 있는 폴더에서 PowerShell에 붙여 넣으세요.');
  });

  $('recv-form').addEventListener('submit', startReceive);
  $('ticket-input').addEventListener('keydown', (e) => {
    if (e.key === 'Enter' && !e.shiftKey) { e.preventDefault(); $('recv-form').requestSubmit(); }
  });
  $('ticket-input').addEventListener('input', () => { $('recv-error').hidden = true; });
  $('change-dir').addEventListener('click', pickOutDir);

  for (const id of ['send-cancel', 'recv-cancel', 'xfer-cancel']) {
    $(id).addEventListener('click', () => { if (S.sid !== null) invoke('cancel', { id: S.sid }); });
  }

  $('approve-yes').addEventListener('click', () => { $('modal-approve').hidden = true; invoke('approve_answer', { id: S.sid, yes: true }); });
  $('approve-no').addEventListener('click', () => { $('modal-approve').hidden = true; invoke('approve_answer', { id: S.sid, yes: false }); });

  $('offer-yes').addEventListener('click', () => {
    $('offer-yes').disabled = true;
    $('offer-no').disabled = true;
    $('recv-status-line').textContent = '받기 시작하는 중…';
    invoke('offer_answer', { id: S.sid, yes: true });
  });
  $('offer-no').addEventListener('click', () => {
    $('offer-yes').disabled = true;
    $('offer-no').disabled = true;
    invoke('offer_answer', { id: S.sid, yes: false });
  });

  $('done-home').addEventListener('click', () => show('home'));
  $('brand-home').addEventListener('click', logoHome);
  for (const b of document.querySelectorAll('[data-pv]')) b.addEventListener('click', () => { S.pvMode = b.dataset.pv; renderPreview(); });
  WING_MQ.addEventListener('change', () => { applyLayout(); renderPreview(); });
  if (window.ResizeObserver) {
    let lastW = 0;
    new ResizeObserver(() => { const w = $('pv-frame').clientWidth; if (w && w !== lastW) { lastW = w; renderPreview(); } }).observe($('pv-frame'));
  }
  $('error-home').addEventListener('click', () => show('home'));

  $('close-no').addEventListener('click', () => { $('modal-close').hidden = true; invoke('keep_open'); });
  $('close-yes').addEventListener('click', () => { $('modal-close').hidden = true; invoke('quit_app'); });

  // 최근 전송 성공·실패 탭
  for (const b of document.querySelectorAll('.seg-btn')) {
    b.addEventListener('click', () => { S.recTab = b.dataset.which; renderRecords(); });
  }

  // 기록 상세 창
  $('rec-close').addEventListener('click', closeRecord);
  $('modal-record').addEventListener('click', (e) => { if (e.target === $('modal-record')) closeRecord(); });
  document.addEventListener('keydown', (e) => {
    if (e.key !== 'Escape') return;
    if (!$('modal-record').hidden) closeRecord();
    else if (!$('modal-trust-add').hidden) closeTrustAdd();
    else if (S.screen === 'settings' && document.querySelectorAll('.modal-back:not([hidden])').length === 0) closeSettings();
  });
  $('rec-delete').addEventListener('click', async () => {
    if (!S.openRecord) return;
    setRecords(await invoke('remove_record', { id: S.openRecord.id }));
    closeRecord();
  });
  $('rec-log').addEventListener('click', () => { if (S.openRecord && S.openRecord.log) invoke('open_path', { path: S.openRecord.log, select: true }).catch((e) => toast(errText(e))); });
  $('rec-folder').addEventListener('click', () => { if (S.openRecord && S.openRecord.folder) invoke('open_path', { path: S.openRecord.folder, select: false }).catch((e) => toast(errText(e))); });
  $('rec-resend').addEventListener('click', () => { if (S.openRecord) resend(S.openRecord.id); });

  // 설정
  $('settings-btn').addEventListener('click', () => openSettings());
  $('settings-close').addEventListener('click', closeSettings);
  $('settings-x').addEventListener('click', closeSettings);
  $('dash-edit').addEventListener('click', () => { if (openSettings()) showTab('home'); });
  $('w-trusted-manage').addEventListener('click', () => { if (openSettings()) showTab('trusted'); });
  $('w-pc-discover').addEventListener('change', () => { $('set-discover').value = $('w-pc-discover').value; changeDiscover(); });
  wirePrefs();
  wireBench();
  for (const t of document.querySelectorAll('#screen-settings .tab')) {
    t.addEventListener('click', () => showTab(t.dataset.tab));
  }
  for (const t of document.querySelectorAll('#send-tabs .tab')) {
    t.addEventListener('click', () => showSendTab(t.dataset.stab));
  }
  $('set-discover').addEventListener('change', changeDiscover);
  $('dev-chip').addEventListener('click', () => { if (openSettings()) showTab('xfer'); });
  $('disc-chip').addEventListener('click', () => { if (openSettings()) showTab('nearby'); });

  // 신뢰하는 기기
  $('trust-add').addEventListener('click', () => openTrustAdd());
  $('ta-close').addEventListener('click', closeTrustAdd);
  $('ta-cancel').addEventListener('click', closeTrustAdd);
  $('ta-hide').addEventListener('click', closeTrustAdd);
  $('ta-input').addEventListener('input', () => { S.taSel = null; $('ta-error').hidden = true; renderSuggest(); });
  $('ta-input').addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); if (!$('ta-send').disabled) sendTrust(); } });
  $('ta-send').addEventListener('click', sendTrust);
  $('rec-trust-btn').addEventListener('click', () => {
    const r = S.openRecord;
    if (!r || !r.peer) return;
    closeRecord();
    openTrustAdd({ id: r.peer.id, name: r.peer.name || '' }, true);
  });
  $('ti-yes').addEventListener('click', () => answerTrust(true));
  $('ti-no').addEventListener('click', () => answerTrust(false));
  $('set-change-dir').addEventListener('click', pickOutDir);
  $('set-open-logs').addEventListener('click', () => invoke('open_logs').catch((er) => toast(errText(er))));
  $('set-clear-ok').addEventListener('click', async () => { setRecords(await invoke('clear_records', { which: 'ok' })); toast('성공 기록을 지웠어요.'); });
  $('set-clear-fail').addEventListener('click', async () => { setRecords(await invoke('clear_records', { which: 'fail' })); toast('실패 기록을 지웠어요.'); });
  $('set-nickname').addEventListener('input', () => {
    const v = cleanName($('set-nickname').value);
    $('set-handle-preview').textContent = `${v || 'P2PS'}@${S.deviceFull.slice(0, 6)}`;
  });
  $('set-nickname').addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); saveName(); } });
  $('set-save-name').addEventListener('click', saveName);
  $('about-copy-id').addEventListener('click', async () => { if (await copyText(S.deviceFull)) toast('기기 ID를 복사했어요.'); });

  // 파일을 창에 떨어뜨렸을 때 웹뷰가 그 파일을 열어 버리지 않게.
  window.addEventListener('dragover', (e) => e.preventDefault());
  window.addEventListener('drop', (e) => e.preventDefault());
}

// ───────────── 설정 ─────────────

/** 화면 미리 보기용 별명 정리 (진짜 정리는 Rust가 한다). */
function cleanName(v) {
  return v.normalize('NFC')
    .replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069\u00ad\u115f\u1160\u180e\u200b-\u200d\u2060-\u2064\u2800\u3164\ufeff\uffa0@＠]/g, '')
    .split(/\s+/).filter(Boolean).join(' ')
    .slice(0, 20).trimEnd();
}

function showTab(name) {
  for (const t of document.querySelectorAll('#screen-settings .tab')) {
    const on = t.dataset.tab === name;
    t.setAttribute('aria-selected', String(on));
    if (on) $('settings-title').textContent = t.textContent.trim();
  }
  for (const p of document.querySelectorAll('.settings-panel')) p.hidden = p.dataset.panel !== name;
  const content = document.querySelector('.settings-content');
  content.scrollTop = 0;
  // v0.5.5: 메인 화면 탭은 오른쪽에 미리보기를 두므로 더 넓게
  content.classList.toggle('wide', name === 'home');
  if (name === 'xfer') renderBenchTargets();
  if (name === 'home') requestAnimationFrame(renderPreview);
}

function openSettings() {
  if (S.sid !== null) { toast('주고받는 동안에는 설정을 열 수 없어요.'); return false; }
  S.prevScreen = S.screen === 'settings' ? 'home' : S.screen;
  $('set-out-dir').textContent = shortPath(S.outDir);
  $('set-out-dir').title = S.outDir;
  $('set-nickname').value = S.nickname;
  $('set-handle-preview').textContent = S.handle;
  $('about-version').textContent = `v${S.info.version}${S.info.tempKey ? ' · 임시 키(시험용)' : ''}`;
  $('about-handle').textContent = S.handle;
  $('about-id').textContent = S.deviceFull;
  $('about-key').textContent = S.info.keyFile;
  $('about-logs').textContent = S.info.logDir;
  renderDiscover();
  renderTrustList();
  renderPrefs();
  renderLayoutEditor();
  renderBench();
  show('settings');
  requestAnimationFrame(renderPreview);
  return true;
}

function closeSettings() {
  show(S.prevScreen && S.prevScreen !== 'settings' ? S.prevScreen : 'home');
}

async function saveName() {
  try {
    const r = await invoke('set_nickname', { name: $('set-nickname').value });
    S.nickname = r.nickname;
    S.handle = r.handle;
    $('set-nickname').value = r.nickname;
    $('set-handle-preview').textContent = r.handle;
    $('about-handle').textContent = r.handle;
    $('device-id').textContent = r.handle;
    $('w-pc-handle').textContent = r.handle;
    toast(`별명을 저장했어요: ${r.handle}`);
  } catch (e) {
    toast(errText(e));
  }
}

// ───────────── 주변 기기로 탐색 ─────────────

function setDiscover(info) {
  S.discover = info;
  S.discoverAt = Date.now();
  renderDiscover();
}

function discoverLeft() {
  if (S.discover.remaining == null) return null;
  return Math.max(0, S.discover.remaining - (Date.now() - S.discoverAt) / 1000);
}

function renderDiscover() {
  const m = S.discover.mode;
  $('set-discover').value = m;
  const left = discoverLeft();
  const mins = left == null ? null : Math.max(1, Math.ceil(left / 60));
  $('set-discover-note').textContent = m === 'ten-minutes'
    ? `지금 이 PC가 주변에 보여요 · ${mins}분 남았어요. 끝나면 꺼짐으로 돌아가요.`
    : m === 'while-open'
      ? '지금 이 PC가 주변에 보여요. 앱을 끄거나 다시 켜면 꺼짐으로 돌아가요.'
      : '꺼져 있으면 이 PC는 다른 PC 목록에 안 보이고, 신뢰하는 기기만 티켓 없이 보낼 수 있어요. 다른 PC를 찾는 건 꺼져 있어도 돼요.';
  $('w-pc-discover').value = m;
  $('w-pc-discover-left').textContent = m === 'ten-minutes' ? `${mins}분 남음` : '';
  const chip = $('disc-chip');
  chip.hidden = m === 'off';
  $('disc-text').textContent = m === 'ten-minutes' ? `주변에 보이는 중 · ${mins}분` : '주변에 보이는 중';
}

async function changeDiscover() {
  const mode = $('set-discover').value;
  if (S.prevScreen === 'firstrun') {
    toast('먼저 첫 화면에서 [확인했어요, 시작하기]를 눌러 주세요.');
    renderDiscover();
    return;
  }
  $('set-discover').disabled = true;
  try {
    setDiscover(await invoke('set_discover', { mode }));
  } catch (e) {
    toast(errText(e), 7000);
    renderDiscover();
  } finally {
    $('set-discover').disabled = false;
  }
}

on('discover-mode', setDiscover);
on('nearby', (list) => {
  S.nearby = (list || []).filter((d) => d.id !== S.deviceFull);
  renderTargets();
  renderWidgets();
  if (S.screen === 'settings') renderBenchTargets();
  if (!$('modal-trust-add').hidden) renderSuggest();
});
on('notice-global', (msg) => toast(msg, 7000));

// ───────────── 신뢰하는 기기 ─────────────

function renderTrustList() {
  const ul = $('trust-list');
  ul.replaceChildren();
  const list = [...S.trusted].sort((a, b) => (b.expires > nowSec()) - (a.expires > nowSec()) || b.expires - a.expires);
  for (const t of list) {
    const valid = t.expires > nowSec();
    const kind = peerAppKind(t.app);
    const sub = el('span', { class: `dev-sub${valid ? '' : ' expired'}`, text: valid ? `${t.days === 0 ? '기간 없음' : daysLeft(t)}${kind ? ` · ${KIND_APP[kind]}` : ''}` : '기간이 끝났어요 · 다시 신청하면 기본 기간으로 시작해요' });
    const right = [];
    if (valid) {
      const days = el('select', { 'aria-label': `${t.name || 'P2PS'} 신뢰 기간`, title: '신뢰 기간 (기간이 있으면 주고받을 때마다 다시 그만큼)' },
        ...[[1, '1일'], [7, '7일'], [30, '30일'], [0, '무제한']].map(([v, l]) => el('option', { value: String(v), text: l })));
      days.value = String(t.days ?? 7);
      days.addEventListener('change', async () => {
        try {
          S.trusted = await invoke('trust_set_days', { peer: t.id, days: Number(days.value) });
          toast(Number(days.value) === 0 ? `${t.name || 'P2PS'}@${t.id.slice(0, 6)}: 기간 없이 계속 신뢰해요. 해제하면 끝나요.` : `${t.name || 'P2PS'}@${t.id.slice(0, 6)}: 지금부터 ${days.value}일`);
          renderTrustList();
        } catch (e) { toast(errText(e)); }
      });
      right.push(days);
      const sel = el('select', { 'aria-label': `${t.name || 'P2PS'}에서 받는 방식` },
        el('option', { value: 'ask', text: '수락 후 받기' }),
        el('option', { value: 'auto', text: '바로 받기' }));
      sel.value = t.autoAccept ? 'auto' : 'ask';
      sel.addEventListener('change', async () => {
        S.trusted = await invoke('trust_set_auto', { peer: t.id, auto: sel.value === 'auto' });
        toast(sel.value === 'auto' ? `${t.name || 'P2PS'}@${t.id.slice(0, 6)}에서 오는 파일은 묻지 않고 바로 받아요.` : '받을 때마다 물어볼게요.');
      });
      right.push(sel);
    } else {
      right.push(el('button', { type: 'button', class: 'btn ghost sm', text: '다시 신청', onclick: () => openTrustAdd({ id: t.id, name: t.name }, true) }));
    }
    right.push(el('button', {
      type: 'button', class: 'btn ghost sm', text: valid ? '해제' : '지우기',
      onclick: async () => {
        await invoke('trust_remove', { peer: t.id });
        if (valid) toast('해제했어요. 상대 PC가 켜져 있으면 상대 목록에서도 빠져요.');
      },
    }));
    ul.append(devRow(handleNode(t.name, t.id), sub, right));
  }
  if (!list.length) {
    ul.append(el('li', { class: 'dev-empty', text: '아직 신뢰하는 기기가 없어요. [+ 기기 추가]를 누르거나, 최근 전송 기록을 열어 "대상 PC를 신뢰하는 기기로 설정"을 누르세요.' }));
  }
  if (S.prefs) $('pf-trust-days').value = String(S.prefs.trustDays);
}

/** 신청할 수 있는 기기: 주변 기기 + 최근에 주고받은 데스크톱 앱. */
function trustCandidates() {
  const map = new Map();
  for (const d of S.nearby) map.set(d.id, { id: d.id, name: d.name, src: '주변 기기' });
  for (const r of [...S.recordsOk, ...S.recordsFail]) {
    if (r.legacy || !r.peer || peerAppKind(r.peer.app) === 'cli' || map.has(r.peer.id)) continue;
    map.set(r.peer.id, { id: r.peer.id, name: r.peer.name || '', src: '최근 전송' });
  }
  for (const t of S.trusted) if (!map.has(t.id)) map.set(t.id, { id: t.id, name: t.name, src: '신뢰 목록' });
  map.delete(S.deviceFull);
  return [...map.values()];
}

function matchCandidates(q) {
  const all = trustCandidates();
  q = q.trim();
  if (!q) return all.slice(0, 8);
  if (/^[0-9a-f]{64}$/i.test(q)) {
    const id = q.toLowerCase();
    const known = all.find((c) => c.id === id);
    return [known || { id, name: '', src: '기기 ID' }];
  }
  let name = q, pre = '';
  const at = q.lastIndexOf('@');
  if (at >= 0) { name = q.slice(0, at).trim(); pre = q.slice(at + 1).trim().toLowerCase(); }
  const ln = name.toLowerCase();
  return all.filter((c) => {
    const cn = (c.name || 'P2PS').toLowerCase();
    if (pre && !c.id.startsWith(pre)) return false;
    if (!ln) return !!pre;
    return cn.includes(ln) || (!pre && ln.length >= 3 && /^[0-9a-f]+$/.test(ln) && c.id.startsWith(ln));
  });
}

function renderSuggest() {
  const ul = $('ta-suggest');
  ul.replaceChildren();
  const list = S.taSel ? trustCandidates().filter((c) => c.id === S.taSel) : matchCandidates($('ta-input').value);
  for (const c of list) {
    const t = trustValid(c.id);
    const row = devRow(handleNode(c.name, c.id),
      el('span', { class: 'dev-sub', text: `${c.src}${t ? ` · 이미 신뢰함 (${daysLeft(t)})` : ''}` }), []);
    row.setAttribute('role', 'option');
    row.setAttribute('aria-selected', String(S.taSel === c.id || list.length === 1));
    row.addEventListener('click', () => {
      S.taSel = c.id;
      $('ta-input').value = `${c.name || 'P2PS'}@${c.id.slice(0, 6)}`;
      renderSuggest();
    });
    ul.append(row);
  }
  const q = $('ta-input').value.trim();
  const dupNames = !S.taSel && list.length > 1 && q && !q.includes('@') && new Set(list.map((c) => (c.name || '').toLowerCase())).size < list.length;
  $('ta-hint').textContent = q && !list.length
    ? '찾는 기기가 없어요. 상대 P2PS의 설정 → 정보에 있는 전체 기기 ID(64글자)를 붙여 넣어 주세요.'
    : dupNames
      ? '같은 별명이 여러 개예요. 목록에서 고르거나 @ 뒤 6글자까지 넣어 주세요.'
      : '주변 기기와 최근에 주고받은 기기에서 찾아요. 같은 별명이 여러 개면 @ 뒤 6글자로 골라 주세요.';
  $('ta-send').disabled = S.taPending || !(S.taSel || (q && list.length === 1));
}

function taTarget() {
  if (S.taSel) return trustCandidates().find((c) => c.id === S.taSel) || { id: S.taSel, name: '' };
  const list = matchCandidates($('ta-input').value);
  return list.length === 1 ? list[0] : null;
}

function openTrustAdd(prefill, sendNow) {
  if (S.taPending) { $('modal-trust-add').hidden = false; return; }
  $('ta-form').hidden = false;
  $('ta-wait').hidden = true;
  $('ta-error').hidden = true;
  S.taSel = prefill ? prefill.id : null;
  $('ta-input').value = prefill ? `${prefill.name || 'P2PS'}@${prefill.id.slice(0, 6)}` : '';
  renderSuggest();
  $('modal-trust-add').hidden = false;
  if (prefill && sendNow) sendTrust(prefill);
  else $('ta-input').focus();
}

function closeTrustAdd() {
  $('modal-trust-add').hidden = true;
}

async function sendTrust(target) {
  const t = target && target.id ? target : taTarget();
  if (!t || S.taPending) return;
  S.taPending = true;
  $('ta-error').hidden = true;
  $('ta-form').hidden = true;
  $('ta-wait').hidden = false;
  $('ta-handle').textContent = `${t.name || 'P2PS'}@${t.id.slice(0, 6)}`;
  $('ta-code').textContent = '··· ···';
  $('ta-wait-text').textContent = '상대 PC에 연결하는 중…';
  try {
    const r = await invoke('trust_request', { peer: t.id, name: t.name || null });
    S.taPending = false;
    if (r.accepted) {
      closeTrustAdd();
      toast(r.message, 6000);
    } else {
      $('ta-form').hidden = false;
      $('ta-wait').hidden = true;
      $('ta-error').textContent = r.message;
      $('ta-error').hidden = false;
      if ($('modal-trust-add').hidden) toast(`신뢰 신청: ${r.message}`, 6000);
    }
  } catch (e) {
    S.taPending = false;
    $('ta-form').hidden = false;
    $('ta-wait').hidden = true;
    $('ta-error').textContent = errText(e);
    $('ta-error').hidden = false;
    if ($('modal-trust-add').hidden) toast(`신뢰 신청: ${errText(e)}`, 7000);
  }
  renderSuggest();
}

on('trust:pending', (p) => {
  $('ta-handle').textContent = p.handle;
  $('ta-code').textContent = p.code;
  $('ta-wait-text').textContent = '상대가 수락하기를 기다리는 중…';
});

on('trust:incoming', (p) => {
  S.trustIn = p.rid;
  const kind = peerAppKind(p.app);
  $('ti-handle').textContent = kind && kind !== 'desktop' ? `${p.handle} · ${KIND_APP[kind]}` : p.handle;
  $('ti-code').textContent = p.code;
  $('ti-days').textContent = trustDaysLabel() === '무제한' ? '기간 없이 (설정의 기본 기간: 무제한)' : `${trustDaysLabel()} 동안`;
  $('modal-trust-in').hidden = false;
  $('ti-no').focus();
});

on('trust:incoming-gone', (rid) => {
  if (S.trustIn !== rid) return;
  S.trustIn = null;
  $('modal-trust-in').hidden = true;
  toast('신뢰 신청이 끝났어요 (시간이 지났거나 상대가 그만뒀어요).');
});

function answerTrust(yes) {
  if (S.trustIn === null) return;
  invoke('trust_answer', { rid: S.trustIn, yes });
  S.trustIn = null;
  $('modal-trust-in').hidden = true;
  if (yes) toast(`수락했어요. 서로 신뢰하는 기기가 됐어요 (${trustDaysLabel()}).`);
}

on('trust:changed', (list) => {
  S.trusted = list || [];
  renderTrustList();
  renderTargets();
  renderWidgets();
  if (S.openRecord) renderRecTrust();
});

on('trust:revoked', (handle) => toast(`${handle}이(가) 신뢰하는 기기에서 이 PC를 뺐어요.`, 6000));

// ───────────── 설정 저장 (v0.4.0: 신뢰 기본 기간·트레이·알림·전송 방식·메인 화면) ─────────────

const CC_LABEL = { cubic: 'CUBIC', bbr3: 'BBR3', 'new-reno': 'NewReno' };
const WIN_LABEL = { default: '창 기본', large: '창 크게', huge: '창 아주 크게' };

const CODEC_LABEL = { auto: '자동', lz4: 'lz4 고정', zstd1: 'zstd 1 고정', zstd3: 'zstd 3 고정', zstd9: 'zstd 9 고정', zstd19: 'zstd 19 고정', 'zstd-stream9': 'zstd 스트림 9 고정', 'zstd-stream19': 'zstd 스트림 19 고정' };

function compressLabel(x) {
  return x.compress === false ? '압축 끔' : `압축 ${CODEC_LABEL[x.codec] || '자동'}`;
}

const NET_LABEL = { normal: '보통', 'relay-only': '중계 서버만', 'local-only': '같은 네트워크만' };

const FINISH_LABEL = { end: '끝에서 한꺼번에', early: '받는 즉시' };
const MOTW_LABEL = { create: '만들 때', done: '다 받았을 때' };

function xferLabel(x) {
  return `${CC_LABEL[x.cc] || x.cc} · ${WIN_LABEL[x.window] || x.window} · ${x.limitMbps ? `상한 ${x.limitMbps} Mbps` : '상한 없음'} · ${compressLabel(x)} · 마무리 ${FINISH_LABEL[x.finish || 'end']} · 출처 표시 ${MOTW_LABEL[x.motw || 'create']}`;
}

/// 켜 둔 시험 설정 이름들 (v0.6.3-1). 압축 끄기·속도 상한·통계 기록은 평소에도 쓰는 설정이라 세지 않는다.
function devActive(x) {
  const v = [];
  if (netMode() !== 'normal') v.push(`연결 ${NET_LABEL[netMode()]}`);
  if (x.lanXz) v.push('LAN_XZ');
  if (x.noBcj) v.push('NO_BCJ');
  if (x.noFastSwitch) v.push('NO_FAST_SWITCH');
  if (x.compress !== false && x.codec && x.codec !== 'auto') v.push(`압축 ${CODEC_LABEL[x.codec] || x.codec}`);
  if (x.cc !== 'cubic') v.push(CC_LABEL[x.cc] || x.cc);
  if (x.window !== 'default') v.push(WIN_LABEL[x.window] || x.window);
  if ((x.finish || 'end') !== 'end') v.push(`마무리 ${FINISH_LABEL[x.finish]}`);
  if ((x.motw || 'create') !== 'create') v.push(`출처 표시 ${MOTW_LABEL[x.motw]}`);
  return v;
}

function renderDev(x) {
  $('pf-net').value = x.net || 'normal';
  $('pf-lan-xz').checked = !!x.lanXz;
  $('pf-no-bcj').checked = !!x.noBcj;
  $('pf-no-fast').checked = !!x.noFastSwitch;
  // --local-only 인자로 켠 시험용 실행은 설정과 상관없이 같은 네트워크만
  const forced = !!(S.info && S.info.netForced);
  const pending = !forced && (x.net || 'normal') !== netMode();
  $('pf-net').disabled = forced;
  $('pf-net-restart').hidden = !pending;
  $('pf-net-note').textContent = pending ? `지금은 "${NET_LABEL[netMode()]}"이에요. 다시 시작하면 "${NET_LABEL[x.net || 'normal']}"(으)로 바뀌어요.` : '';
  const on = devActive(x);
  $('dev-chip').hidden = !on.length;
  $('dev-chip').title = on.length ? `${on.join(' · ')}\n설정 → 개발자 옵션에서 끌 수 있어요` : '';
}

/// 걸린 시간을 둘로 나눈 글 (v0.5.3): 받는 쪽 "데이터 받기 · 저장", 보내는 쪽 "데이터 보내기 · 도착·받는 쪽 저장"(v0.5.4에서 이름 바꿈:
/// 보내는 쪽 "데이터 보내기"는 마지막 청크를 QUIC에 넘긴 때까지라, 나머지에 아직 날아가는 데이터의 도착 시간이 섞인다).
function splitText(split, send) {
  if (!split) return '';
  const f = (x) => `${x.toFixed(2)}초`;
  const parts = send ? [`데이터 보내기 ${f(split[0])}`, `도착·받는 쪽 저장 ${f(split[1])}`] : [`데이터 받기 ${f(split[0])}`, `저장 ${f(split[1])}`];
  // 줄은 " · "에서만 바뀌게 (v0.5.4: 좁은 칸에서 "도착·받는 쪽 저장"이 중간에 끊기지 않게)
  return parts.map((p) => p.replace(/ /g, '\u00a0')).join(' · ');
}

/// 기록의 압축 요약 한 줄 (보낸 쪽 mode가 "압축 …", 받은 쪽은 "상대가 압축함").
function compressText(c, mbps) {
  if (!c) return '';
  if (!c.negotiated) return `${c.mode} — 상대가 압축을 지원하지 않거나 꺼서 원본으로 보냈어요`;
  const ratio = c.wireBytes ? c.origBytes / c.wireBytes : 1;
  const chunks = Object.entries(c.chunks || {}).sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0])).map(([k, n]) => `${k} ${n}`).join(' · ');
  let t = `${c.mode.replace(/^압축 /, '')} · ${ratio.toFixed(2)}배 (원본 ${hb(c.origBytes)} → 회선 ${hb(c.wireBytes)})`;
  if (mbps) t += ` · 회선 ${fmtMbps(mbps / ratio)} · 체감 ${fmtMbps(mbps)}`;
  if (chunks) t += ` · 청크: ${chunks}`;
  if (c.linkMbps != null) t += ` · 마지막 회선 추정 ${fmtMbps(c.linkMbps)}`;
  if (c.probeMs != null) t += ` · 코덱 속도 재기 ${Math.round(c.probeMs)} ms`;
  return t;
}

async function savePrefs(patch) {
  const next = { ...S.prefs, ...patch };
  S.prefs = next;
  try {
    S.prefs = await invoke('set_prefs', { prefs: next });
  } catch (e) {
    toast(errText(e), 7000);
  }
  renderPrefs();
  return S.prefs;
}

function renderPrefs() {
  const p = S.prefs;
  if (!p) return;
  $('pf-tray').checked = p.tray;
  $('pf-notify').checked = p.notify.enabled;
  for (const c of document.querySelectorAll('#notify-kinds input[data-nk]')) {
    c.checked = !!p.notify[c.dataset.nk];
    c.disabled = !p.notify.enabled;
  }
  $('notify-kinds').classList.toggle('off', !p.notify.enabled);
  $('pf-trust-days').value = String(p.trustDays);
  $('pf-cc').value = p.xfer.cc;
  $('pf-window').value = p.xfer.window;
  const lim = $('pf-limit');
  if (![...lim.options].some((o) => o.value === String(p.xfer.limitMbps))) lim.append(el('option', { value: String(p.xfer.limitMbps), text: `${p.xfer.limitMbps} Mbps` }));
  lim.value = String(p.xfer.limitMbps);
  $('pf-quic-log').checked = p.xfer.quicLog;
  $('pf-compress').checked = p.xfer.compress !== false;
  $('pf-codec').value = p.xfer.codec || 'auto';
  $('pf-finish').value = p.xfer.finish || 'end';
  $('pf-motw').value = p.xfer.motw || 'create';
  $('pf-codec').disabled = p.xfer.compress === false;
  $('pf-codec-row').classList.toggle('off', p.xfer.compress === false);
  renderDev(p.xfer);
  const sw = devActive(p.xfer).filter((t) => /^(연결|LAN_XZ|NO_)/.test(t));
  $('w-pc-xfer').textContent = [xferLabel(p.xfer), ...sw].join(' · ');
  const tr = S.trusted.filter((t) => t.expires > nowSec()).length;
  $('w-pc-trusted').textContent = tr ? `${tr}대` : '없음';
}

function wirePrefs() {
  $('pf-tray').addEventListener('change', async () => {
    await savePrefs({ tray: $('pf-tray').checked });
    toast(S.prefs.tray ? '이제 창을 닫으면 알림 영역(트레이)에 남아요.' : '이제 창을 닫으면 P2PS가 끝나요.');
  });
  // 켜는 순간 어떤 알림인지 한 번 보여 준다 (v0.7.0, 피드백 10번). 연달아 켜면 2초에 한 번만 뜬다.
  const sample = (kind) => invoke('notify_test', { kind }).catch((e) => toast(errText(e)));
  $('pf-notify').addEventListener('change', async () => {
    await savePrefs({ notify: { ...S.prefs.notify, enabled: $('pf-notify').checked } });
    if (S.prefs.notify.enabled) sample('done');
  });
  for (const c of document.querySelectorAll('#notify-kinds input[data-nk]')) {
    c.addEventListener('change', async () => {
      await savePrefs({ notify: { ...S.prefs.notify, [c.dataset.nk]: c.checked } });
      if (c.checked && c.dataset.nk !== 'whenFocused') sample(c.dataset.nk);
    });
  }
  $('pf-notify-test').addEventListener('click', () => sample($('pf-notify-kind').value));
  $('pf-trust-days').addEventListener('change', () => savePrefs({ trustDays: Number($('pf-trust-days').value) }));
  const xfer = (patch) => savePrefs({ xfer: { ...S.prefs.xfer, ...patch } });
  $('pf-cc').addEventListener('change', () => xfer({ cc: $('pf-cc').value }));
  $('pf-window').addEventListener('change', () => xfer({ window: $('pf-window').value }));
  $('pf-limit').addEventListener('change', () => xfer({ limitMbps: Number($('pf-limit').value) }));
  $('pf-quic-log').addEventListener('change', () => xfer({ quicLog: $('pf-quic-log').checked }));
  $('pf-compress').addEventListener('change', async () => {
    await xfer({ compress: $('pf-compress').checked });
    toast(S.prefs.xfer.compress ? '압축을 켰어요. 다음 전송부터 적용돼요.' : '압축을 껐어요. 이 PC는 압축해서 보내지도 받지도 않아요.');
  });
  $('pf-codec').addEventListener('change', () => xfer({ codec: $('pf-codec').value }));
  $('pf-finish').addEventListener('change', () => xfer({ finish: $('pf-finish').value }));
  $('pf-motw').addEventListener('change', () => xfer({ motw: $('pf-motw').value }));
  $('pf-net').addEventListener('change', () => xfer({ net: $('pf-net').value }));
  $('pf-lan-xz').addEventListener('change', () => xfer({ lanXz: $('pf-lan-xz').checked }));
  $('pf-no-bcj').addEventListener('change', () => xfer({ noBcj: $('pf-no-bcj').checked }));
  $('pf-no-fast').addEventListener('change', () => xfer({ noFastSwitch: $('pf-no-fast').checked }));
  $('pf-restart').addEventListener('click', async () => {
    $('pf-restart').disabled = true;
    try {
      await invoke('restart_app');
    } catch (e) {
      $('pf-restart').disabled = false;
      toast(errText(e), 6000);
    }
  });
  $('pf-xfer-reset').addEventListener('click', async () => {
    await xfer({ cc: 'cubic', window: 'default', limitMbps: 0, quicLog: true, compress: true, codec: 'auto', finish: 'end', motw: 'create', net: 'normal', lanXz: false, noBcj: false, noFastSwitch: false });
    toast(netMode() !== 'normal' && !S.info.netForced ? '기본값으로 돌렸어요. 연결 방식은 다시 시작하면 돌아와요.' : '개발자 옵션을 기본값으로 돌렸어요.');
  });
}

// ───────────── 메인 화면 칸 (프리셋 + 사용자 지정) ─────────────

const WIDGETS = { send: '파일 보내기', recv: '파일 받기', recent: '최근 전송', nearby: '주변 기기', trusted: '신뢰하는 기기', thispc: '이 PC' };
// 칸 자리 (v0.5.5): 가운데(반/전체) 또는 양옆 날개. 날개는 창이 넓을 때만 보이고, 좁으면 가운데 맨 아래로 들어간다.
// 프리셋 w: [칸, 자리] — 자리 0 = 가운데 반, 1 = 가운데 전체, 'L' = 왼쪽 날개, 'R' = 오른쪽 날개
const PRESETS = [
  { id: 'basic', name: '기본', desc: '보내기·받기 + 최근 전송', w: [['send', 0], ['recv', 0], ['recent', 1]] },
  { id: 'quick', name: '빠른 보내기', desc: '주변·신뢰하는 기기에서 바로', w: [['nearby', 0], ['trusted', 0], ['send', 0], ['recv', 0], ['recent', 1]] },
  { id: 'receiver', name: '받는 PC', desc: '받기 전용 PC: 받기·이 PC·기록', w: [['recv', 0], ['thispc', 0], ['recent', 1]] },
  { id: 'simple', name: '간단', desc: '보내기·받기만', w: [['send', 0], ['recv', 0]] },
  { id: 'all', name: '전부', desc: '모든 칸', w: [['send', 0], ['recv', 0], ['nearby', 0], ['trusted', 0], ['thispc', 0], ['recent', 1]] },
  { id: 'wide', name: '넓은 화면', desc: '양옆에 기기 목록·이 PC (최대화용)', w: [['send', 0], ['recv', 0], ['recent', 1], ['trusted', 'L'], ['nearby', 'L'], ['thispc', 'R']] },
  { id: 'wide-log', name: '넓은 화면 · 기록 옆', desc: '오른쪽에 최근 전송 (최대화용)', w: [['send', 0], ['recv', 0], ['trusted', 0], ['nearby', 0], ['thispc', 'L'], ['recent', 'R']] },
];
const PLACES = { main: 'main', left: 'left', right: 'right' };
// 날개를 보일 창 너비 (CSS와 같은 값). 가운데 1016px + 양옆 날개(최소 240px)·간격
const WING_MQ = window.matchMedia('(min-width: 1560px)');

function presetLayout(id) {
  const p = PRESETS.find((x) => x.id === id) || PRESETS[0];
  const widgets = p.w.map(([wid, at]) => ({ id: wid, on: true, wide: at === 1, place: at === 'L' ? 'left' : at === 'R' ? 'right' : 'main' }));
  for (const wid of Object.keys(WIDGETS)) if (!widgets.some((w) => w.id === wid)) widgets.push({ id: wid, on: false, wide: false, place: 'main' });
  return { preset: p.id, widgets };
}

function currentLayout() {
  const l = S.prefs && S.prefs.layout;
  if (!l || !Array.isArray(l.widgets)) return presetLayout('basic');
  const seen = new Set();
  const widgets = [];
  for (const w of l.widgets) {
    if (!WIDGETS[w.id] || seen.has(w.id)) continue;
    seen.add(w.id);
    widgets.push({ id: w.id, on: !!w.on, wide: !!w.wide, place: PLACES[w.place] || 'main' });
  }
  for (const wid of Object.keys(WIDGETS)) if (!seen.has(wid)) widgets.push({ id: wid, on: false, wide: false, place: 'main' });
  return { preset: l.preset || 'custom', widgets };
}

/** 칸 배치가 어느 프리셋과 똑같으면 그 이름, 아니면 custom. */
function matchPreset(widgets) {
  const key = (ws) => ws.filter((w) => w.on).map((w) => `${w.id}:${w.place === 'main' ? (w.wide ? 1 : 0) : w.place}`).join(',');
  const k = key(widgets);
  const hit = PRESETS.find((p) => key(presetLayout(p.id).widgets) === k);
  return hit ? hit.id : 'custom';
}

/** 레이아웃을 자리별로 나눈다. wings = 날개를 보일지(창이 넓고 날개 칸이 있을 때). 좁으면 날개 칸은 가운데 맨 아래(반 너비). */
function arrange(l, wide) {
  const on = l.widgets.filter((w) => w.on);
  const wingsOn = wide && on.some((w) => w.place !== 'main');
  const center = on.filter((w) => w.place === 'main' || !wingsOn).map((w) => ({ ...w, wide: w.place === 'main' ? w.wide : false }));
  // 날개 칸이 가운데로 들어오면 맨 아래로 (왼쪽 → 오른쪽 순)
  if (!wingsOn) center.sort((a, b) => (a.place === 'main' ? 0 : a.place === 'left' ? 1 : 2) - (b.place === 'main' ? 0 : b.place === 'left' ? 1 : 2));
  // 반 너비 칸이 줄에 혼자 남으면 그 줄을 다 쓴다.
  let col = 0;
  const lonely = new Set();
  center.forEach((w, i) => {
    if (w.wide) { col = 0; return; }
    if (col === 0) {
      const next = center[i + 1];
      if (!next || next.wide) lonely.add(w.id);
      col = 1;
    } else col = 0;
  });
  return {
    wingsOn,
    center: center.map((w) => ({ id: w.id, wide: w.wide || lonely.has(w.id) })),
    left: wingsOn ? on.filter((w) => w.place === 'left').map((w) => w.id) : [],
    right: wingsOn ? on.filter((w) => w.place === 'right').map((w) => w.id) : [],
  };
}

function applyLayout() {
  const l = currentLayout();
  const dash = $('dash');
  const a = arrange(l, WING_MQ.matches);
  $('screen-home').classList.toggle('has-wings', a.wingsOn);
  const node = (id) => document.querySelector(`[data-widget="${id}"]`);
  for (const w of l.widgets) { const n = node(w.id); if (n) n.hidden = !w.on; }
  for (const c of a.center) { const n = node(c.id); if (!n) continue; n.classList.toggle('wide', c.wide); dash.append(n); }
  for (const [side, ids] of [['wing-left', a.left], ['wing-right', a.right]]) {
    for (const id of ids) { const n = node(id); if (n) { n.classList.remove('wide'); $(side).append(n); } }
  }
  // 꺼진 칸은 가운데로 돌려놓는다 (날개에 남지 않게)
  for (const w of l.widgets) if (!w.on) { const n = node(w.id); if (n && n.parentElement !== dash) dash.append(n); }
  let empty = dash.querySelector('.dash-empty');
  if (!a.center.length && !a.left.length && !a.right.length) {
    if (!empty) {
      empty = el('div', { class: 'dash-empty' }, '보이는 칸이 없어요. ', el('button', { type: 'button', class: 'btn ghost sm', text: '메인 화면 꾸미기', onclick: () => { if (openSettings()) showTab('home'); } }));
      dash.append(empty);
    }
  } else if (empty) empty.remove();
  renderWidgets();
}

async function setLayout(widgets, preset) {
  const layout = { preset: preset || matchPreset(widgets), widgets };
  S.prefs = { ...S.prefs, layout };
  applyLayout();
  renderLayoutEditor();
  await savePrefs({ layout });
}

/** 프리셋 카드의 작은 그림. 날개가 있으면 양옆 세로줄. */
function miniOf(widgets) {
  const on = widgets.filter((w) => w.on);
  const glyph = (w) => el('i', { class: `${w.id}${w.place === 'main' && w.wide ? ' w' : ''}` });
  if (!on.some((w) => w.place !== 'main')) return el('div', { class: 'mini', 'aria-hidden': 'true' }, ...on.map(glyph));
  return el('div', { class: 'mini has-w', 'aria-hidden': 'true' },
    el('div', { class: 'mini-col' }, ...on.filter((w) => w.place === 'left').map(glyph)),
    el('div', { class: 'mini-mid' }, ...on.filter((w) => w.place === 'main').map(glyph)),
    el('div', { class: 'mini-col' }, ...on.filter((w) => w.place === 'right').map(glyph)));
}

function renderLayoutEditor() {
  const l = currentLayout();
  const grid = $('preset-grid');
  grid.replaceChildren();
  const cards = [...PRESETS, { id: 'custom', name: '사용자 지정', desc: '아래에서 직접 고른 배치' }];
  for (const p of cards) {
    const ws = p.id === 'custom' ? l.widgets : presetLayout(p.id).widgets;
    const card = el('button', { type: 'button', class: 'preset', role: 'radio', 'aria-checked': String(l.preset === p.id), 'data-preset': p.id },
      miniOf(ws), el('span', { class: 'preset-name', text: p.name }), el('span', { class: 'preset-desc', text: p.desc }));
    if (p.id === 'custom') card.addEventListener('click', () => setLayout(l.widgets, 'custom'));
    else card.addEventListener('click', () => setLayout(presetLayout(p.id).widgets, p.id));
    grid.append(card);
  }
  const ul = $('widget-list');
  ul.replaceChildren();
  l.widgets.forEach((w, i) => {
    const on = el('input', { type: 'checkbox', 'aria-label': `${WIDGETS[w.id]} 보이기` });
    on.checked = w.on;
    on.addEventListener('change', () => { const ws = currentLayout().widgets; ws[i].on = on.checked; setLayout(ws); });
    const place = el('select', { class: 'place', 'aria-label': `${WIDGETS[w.id]} 자리` },
      el('option', { value: 'half', text: '가운데 · 반' }), el('option', { value: 'wide', text: '가운데 · 전체' }),
      el('option', { value: 'left', text: '왼쪽 날개' }), el('option', { value: 'right', text: '오른쪽 날개' }));
    place.value = w.place === 'main' ? (w.wide ? 'wide' : 'half') : w.place;
    place.disabled = !w.on;
    place.addEventListener('change', () => {
      const ws = currentLayout().widgets;
      const v = place.value;
      ws[i].place = v === 'left' || v === 'right' ? v : 'main';
      ws[i].wide = v === 'wide';
      setLayout(ws);
    });
    const move = (d) => () => { const ws = currentLayout().widgets; const j = i + d; [ws[i], ws[j]] = [ws[j], ws[i]]; setLayout(ws); };
    ul.append(el('li', { class: `widget-item${w.on ? '' : ' off'}` },
      el('label', { class: 'check', style: 'padding:0' }, on),
      el('span', { class: 'widget-name', text: WIDGETS[w.id] }),
      place,
      el('button', { type: 'button', class: 'mv', text: '↑', title: '위로', 'aria-label': `${WIDGETS[w.id]} 위로`, disabled: i === 0, onclick: move(-1) }),
      el('button', { type: 'button', class: 'mv', text: '↓', title: '아래로', 'aria-label': `${WIDGETS[w.id]} 아래로`, disabled: i === l.widgets.length - 1, onclick: move(1) })));
  });
  renderPreview();
}

// ───────────── 메인 화면 미리보기 (v0.5.5) ─────────────
// 실제 칸을 복제해(아이디는 지움, 누를 수 없게) 가상 창 너비에 놓고 줄여서 보여 준다.

const PV_WIDTH = { wide: 1840, narrow: 1100 };

function renderPreview() {
  const stage = $('pv-stage');
  const frame = $('pv-frame');
  if (!stage || !frame || S.screen !== 'settings') return;
  const mode = S.pvMode || (WING_MQ.matches ? 'wide' : 'narrow');
  for (const b of document.querySelectorAll('[data-pv]')) b.setAttribute('aria-selected', String(b.dataset.pv === mode));
  const vw = PV_WIDTH[mode];
  const a = arrange(currentLayout(), mode === 'wide');
  const clone = (id, wide) => {
    const src = document.querySelector(`#screen-home [data-widget="${id}"]`);
    if (!src) return null;
    const c = src.cloneNode(true);
    for (const n of [c, ...c.querySelectorAll('[id],[for]')]) { n.removeAttribute('id'); n.removeAttribute('for'); }
    c.hidden = false;
    c.classList.toggle('wide', !!wide);
    return c;
  };
  const dash = el('div', { class: 'dash' }, ...a.center.map((c) => clone(c.id, c.wide)).filter(Boolean));
  if (!a.center.length && !a.left.length && !a.right.length) dash.append(el('div', { class: 'dash-empty', text: '보이는 칸이 없어요.' }));
  const scr = el('div', { class: `screen home-shell${a.wingsOn ? ' has-wings' : ''}` },
    el('div', { class: 'home-grid' },
      el('aside', { class: 'wing wing-left' }, ...a.left.map((id) => clone(id)).filter(Boolean)),
      el('div', { class: 'home-center' }, el('div', { class: 'dash-head', style: 'height:26px' }), dash),
      el('aside', { class: 'wing wing-right' }, ...a.right.map((id) => clone(id)).filter(Boolean))));
  stage.style.width = `${vw}px`;
  stage.replaceChildren(scr);
  const scale = frame.clientWidth / vw;
  stage.style.transform = `scale(${scale})`;
  frame.style.height = `${Math.min(Math.max(stage.scrollHeight * scale, 120), 560)}px`;
  $('pv-note').textContent = mode === 'wide'
    ? (a.wingsOn ? '최대화한 넓은 창이에요. 날개 칸은 이렇게 양옆에 보여요.' : '최대화한 넓은 창이에요. 날개에 놓은 칸이 없어요.')
    : '보통 크기 창이에요. 날개에 놓은 칸은 가운데 맨 아래로 들어가요.';
}

/** 주변 기기·신뢰하는 기기·이 PC 칸. */
function renderWidgets() {
  const busy = S.sid !== null;
  const near = $('w-nearby-list');
  near.replaceChildren();
  for (const d of S.nearby) {
    near.append(devRow(handleNode(d.name, d.id), el('span', { class: 'dev-sub', text: d.trusted ? '주변 기기 · 신뢰하는 기기' : '주변 기기' }),
      [d.trusted ? el('span', { class: 'trust-badge', text: '신뢰함' }) : null,
        el('button', { type: 'button', class: 'btn primary sm', text: '보내기', disabled: busy, onclick: () => pushFromWidget(d.id) })]));
  }
  if (!S.nearby.length) near.append(el('li', { class: 'dev-empty', text: '아직 보이는 기기가 없어요. 받는 PC에서 설정 → 주변 기기 → "주변 기기로 탐색"을 켜 달라고 하세요. 같은 공유기(와이파이)에 있어야 해요.' }));
  const tl = $('w-trusted-list');
  tl.replaceChildren();
  const valid = S.trusted.filter((t) => t.expires > nowSec());
  for (const t of valid) {
    const here = S.nearby.some((d) => d.id === t.id);
    tl.append(devRow(handleNode(t.name, t.id), el('span', { class: 'dev-sub', text: `${daysLeft(t)}${here ? ' · 주변에 있어요' : ''}` }),
      [el('button', { type: 'button', class: 'btn primary sm', text: '보내기', disabled: busy, onclick: () => pushFromWidget(t.id) })], here));
  }
  if (!valid.length) tl.append(el('li', { class: 'dev-empty', text: '신뢰하는 기기가 없어요. [관리]에서 추가하거나, 최근 전송 기록을 열어 신청할 수 있어요.' }));
  renderPrefs();
}

/** 칸에서 [보내기]: 파일을 고르면 그 기기로 바로 보낸다. */
async function pushFromWidget(target) {
  if (S.sid !== null) { toast('주고받는 중이에요. 끝난 뒤에 다시 해 주세요.'); return; }
  const paths = await invoke('pick_files');
  if (!paths.length) return;
  await startSend(paths);
  if (S.sid !== null) pushTo(target);
}

// ───────────── 속도 시험 ─────────────

function benchTargets() {
  const map = new Map();
  for (const d of S.nearby) map.set(d.id, { id: d.id, label: `${d.name || 'P2PS'}@${d.id.slice(0, 6)} · 주변 기기` });
  for (const t of S.trusted.filter((x) => x.expires > nowSec())) {
    if (!map.has(t.id)) map.set(t.id, { id: t.id, label: `${t.name || 'P2PS'}@${t.id.slice(0, 6)} · 신뢰하는 기기` });
  }
  return [...map.values()];
}

function renderBenchTargets() {
  const sel = $('bench-target');
  const keep = sel.value;
  sel.replaceChildren();
  const list = benchTargets();
  for (const t of list) sel.append(el('option', { value: t.id, text: t.label }));
  if (!list.length) sel.append(el('option', { value: '', text: '고를 수 있는 기기가 없어요 (주변 기기·신뢰하는 기기)', disabled: true }));
  if (list.some((t) => t.id === keep)) sel.value = keep;
  const none = !list.length;
  $('bench-go').disabled = none || S.benchRunning;
  $('bench-compare').disabled = none || S.benchRunning;
}

function renderBench() {
  const tb = $('bench-rows');
  tb.replaceChildren();
  const best = S.bench.reduce((m, r) => Math.max(m, r.mbps), 0);
  for (const r of S.bench) {
    const at = (r.at || '').slice(5, 19);
    tb.append(el('tr', { class: r.mbps === best && best > 0 ? 'best' : '' },
      el('td', { text: at }),
      el('td', { text: r.cc }),
      el('td', { class: 'num', text: `${r.mbps.toFixed(0)} Mbps` }),
      el('td', { class: 'num', text: `${r.rttMs.toFixed(1)} · ${r.rttMinMs.toFixed(1)} ms` }),
      el('td', { class: 'num', text: `${r.lossPct.toFixed(2)}%`, title: `잃은 패킷 ${r.lostPackets} / 보낸 패킷 ${r.sentPackets}` }),
      el('td', {}, el('span', { class: 'path-text', 'data-kind': r.path, text: KIND_LABEL[r.path] || r.path })),
      el('td', { text: `${r.window.replace('창 ', '')} / ${r.peerWindow.replace('창 ', '')}` }),
      el('td', { text: r.limitMbps ? `${r.limitMbps} Mbps` : '없음' }),
      el('td', { class: 'num', text: `${hb(r.bytes)}${r.timeCapped ? ' ⏱' : ''}`, title: r.timeCapped ? '시간 제한으로 크기를 다 채우지 못하고 끝냈어요' : '' }),
      el('td', { class: 'mono', text: r.peer })));
  }
  if (!S.bench.length) tb.append(el('tr', {}, el('td', { class: 'empty', colspan: '10', text: '아직 결과가 없어요. 받는 PC를 고르고 [시험하기]를 눌러 보세요.' })));
}

let benchStop = false;
let benchLabel = '';

async function runBench(ccs) {
  const target = $('bench-target').value;
  if (!target || S.benchRunning) return;
  const bytes = Number($('bench-size').value);
  const secs = Number($('bench-secs').value);
  S.benchRunning = true;
  benchStop = false;
  $('bench-go').disabled = true;
  $('bench-compare').disabled = true;
  $('bench-stop').hidden = false;
  $('bench-live').hidden = false;
  try {
    for (const cc of ccs) {
      if (benchStop) break;
      benchLabel = CC_LABEL[cc || S.prefs.xfer.cc];
      $('bench-live-text').textContent = `${benchLabel}로 연결하는 중…`;
      try {
        const r = await invoke('bench_run', { target, bytes, secs, cc });
        S.bench.unshift(r);
        S.bench = S.bench.slice(0, 30);
        renderBench();
      } catch (e) {
        toast(`속도 시험: ${errText(e)}`, 8000);
        break;
      }
    }
  } finally {
    S.benchRunning = false;
    $('bench-stop').hidden = true;
    $('bench-live').hidden = true;
    renderBenchTargets();
  }
}

function wireBench() {
  $('bench-go').addEventListener('click', () => runBench([null]));
  $('bench-compare').addEventListener('click', () => runBench(['cubic', 'bbr3', 'new-reno']));
  $('bench-stop').addEventListener('click', () => { benchStop = true; invoke('bench_cancel'); });
  $('bench-clear').addEventListener('click', async () => { await invoke('bench_clear'); S.bench = []; renderBench(); });
}

on('bench:progress', (p) => {
  $('bench-live-text').textContent = `${benchLabel} · ${hb(p.sent)} 보냄 (${Math.round(p.secs)}초) · 지금 ${Math.round(p.mbps)} Mbps · ${KIND_LABEL[p.path] || ''} · RTT ${p.rttMs.toFixed(1)}ms`;
});
on('bench:incoming', (p) => toast(`${p.handle}이(가) 속도 시험 중이에요 (최대 ${hb(p.maxBytes)}). 받은 데이터는 저장하지 않고 버려요.`, 6000));
on('bench:incoming-done', () => toast('속도 시험이 끝났어요.'));

async function startNetwork(ack) {
  try {
    renderNet(await invoke('start_network', { ack }));
  } catch (e) {
    renderNet({ state: 'error', message: errText(e) });
  }
}

async function init() {
  wire();
  const i = await invoke('app_info');
  S.info = i;
  S.outDir = i.outDir;
  S.nickname = i.nickname;
  S.handle = i.handle;
  S.deviceFull = i.deviceFull;
  $('device-id').textContent = i.handle;
  $('w-pc-handle').textContent = i.handle;
  $('footer-right').textContent = `v${i.version} · 테스트 빌드 · 서명 없음${i.tempKey ? ' · 임시 키' : ''}`;
  renderOutDir();
  if (i.outDirMoved) outDirMoved(i.outDir);
  setRecords(i);
  S.trusted = i.trusted || [];
  S.nearby = i.nearby || [];
  S.prefs = i.prefs;
  S.bench = i.bench || [];
  renderPrefs();
  applyLayout();
  setDiscover(i.discover || { mode: 'off', remaining: null });
  setInterval(() => { if (S.discover.mode === 'ten-minutes') renderDiscover(); }, 15000);
  renderNet(i.net);
  if (i.keyNote) toast(i.keyNote, 8000);
  if (i.firstRun) {
    show('firstrun');
  } else {
    show('home');
    startNetwork(false);
  }
}

init().catch((e) => {
  document.body.textContent = `화면을 시작하지 못했어요: ${errText(e)}`;
});
