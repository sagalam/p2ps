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
};

// ───────────── 글자 만들기 ─────────────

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
  $('modal-approve').hidden = true;
  invoke('app_info').then((i) => { S.info = i; renderRecent(i.recent); }).catch(() => {});
}

// ───────────── 상태 표시 ─────────────

function renderNet(n) {
  const chip = $('net-chip');
  let state = n.state;
  let text = '시작 전';
  chip.title = '';
  if (n.state === 'starting') text = '연결 준비 중…';
  else if (n.state === 'ready') {
    const where = [n.relayRegion, n.relayMs != null ? `${n.relayMs}ms` : null].filter(Boolean).join(', ');
    text = `준비됨 · 중계 서버 연결됨${where ? ` (${where})` : ''}`;
    if (n.vpn) {
      state = 'vpn';
      text = '준비됨 · VPN 주소가 보여요';
      chip.title = 'VPN(또는 공유 주소)이 켜져 있으면 직통이 잘 안 열릴 수 있어요. 느리면 VPN을 끄고 다시 해 보세요.';
    }
  } else if (n.state === 'local') {
    text = '같은 네트워크만 (시험용 --local-only)';
  } else if (n.state === 'no-relay') {
    text = '중계 서버에 못 붙었어요 · 같은 네트워크끼리만 될 수 있어요';
    chip.title = '인터넷 연결이나 학교·회사 방화벽을 확인해 주세요.';
  } else if (n.state === 'error') {
    text = '네트워크를 열지 못했어요';
    chip.title = n.message || '';
  }
  chip.dataset.state = state;
  $('net-text').textContent = text;
}

function renderRecent(list) {
  const box = $('recent-list');
  box.replaceChildren();
  $('recent-count').textContent = list && list.length ? `${list.length}개` : '';
  if (!list || !list.length) {
    box.append(el('div', { class: 'empty', text: '아직 주고받은 파일이 없어요.' }));
    return;
  }
  for (const r of list) {
    const tag = !r.ok
      ? el('span', { class: 'tag fail', text: '실패' })
      : el('span', { class: `tag ${r.role}`, text: r.role === 'send' ? '보냄' : '받음' });
    box.append(el('div', { class: 'recent-row' },
      el('div', { class: 'recent-left' }, tag, el('span', { class: 'recent-name', title: r.title, text: r.title }), el('span', { class: 'muted small', text: hb(r.bytes) })),
      el('div', { class: 'recent-right' },
        r.path ? el('span', { class: 'path-text', 'data-kind': r.path, text: KIND_LABEL[r.path] || r.path }) : null,
        r.mbps != null ? el('span', { text: `${Math.round(r.mbps)} Mbps` }) : null,
        el('span', { text: r.at }),
        el('button', {
          type: 'button', class: 'recent-x', title: '이 기록 지우기', 'aria-label': `${r.title} 기록 지우기`, text: '×',
          onclick: async () => renderRecent(await invoke('remove_recent', { id: r.id })),
        }))));
  }
}

function renderOutDir() {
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

async function startSend(paths) {
  if (S.sid !== null) { toast('이미 다른 전송이 진행 중이에요.'); return; }
  try {
    const r = await invoke('send_start', { paths });
    S.role = 'send';
    S.files = r.files;
    S.ticket = null;
    S.approved = false;
    resetPaths();
    resetSendUi();
    renderSendFiles();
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
  $('send-wait-text').textContent = '받는 PC의 연결을 기다리는 중…';
  $('send-vpn').hidden = true;
  $('send-add').hidden = false;
}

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
      S.approved ? null : el('button', { type: 'button', class: 'file-x', 'aria-label': `${f.name} 빼기`, title: '빼기', text: '×', onclick: () => removeFile(f.path) })));
  }
  $('send-add').hidden = S.approved;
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
  $('send-status-line').textContent = '티켓이 준비됐어요. 받는 PC에 보내 주세요.';
  $('send-wait').hidden = false;
  $('send-vpn').hidden = !p.vpn;
});

on('send:request', (p) => {
  $('approve-device').textContent = p.device;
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
  S.peer = $('approve-device').textContent;
  renderSendFiles();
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
  S.peer = p.device;
  $('recv-status-line').textContent = `연결됐어요 (${p.secs.toFixed(2)}초)`;
  $('recv-code').textContent = p.code;
  $('recv-code-help').textContent = '보내는 PC 화면의 코드와 같은지 확인하세요. 다르면 그만두세요.';
  $('recv-device').textContent = p.device;
  $('recv-vpn').hidden = !p.vpn;
  $('recv-wait-title').textContent = '보내는 PC에서 허용을 기다리는 중…';
  $('recv-wait-sub').textContent = '보내는 PC 화면에 같은 확인 코드가 보이면 "허용"을 눌러 달라고 하세요';
});

on('recv:offer', (p) => {
  setStep(3);
  $('recv-status-line').textContent = '보내는 PC가 허용했어요. 받을지 골라 주세요.';
  S.offerFiles = p.files;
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
  $('recv-wait').hidden = true;
  $('recv-offer').hidden = false;
  (blocked ? $('offer-no') : $('offer-yes')).focus();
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
  $('xfer-spark').setAttribute('aria-label', `시작부터 지금까지의 속도 그래프, ${Math.round(lo)}에서 ${Math.round(hi)} Mbps 사이`);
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
    $('xfer-speed').textContent = `${(p.speed / 1e6).toFixed(1)} MB/s`;
    $('xfer-mbps').textContent = `${Math.round((p.speed * 8) / 1e6)} Mbps`;
    S.speeds.push(p.speed);
    drawSpark();
  } else if (p.phase === 'transferring') {
    $('xfer-speed').textContent = p.total < 1e6 ? '-' : '재는 중…';
    $('xfer-mbps').textContent = '';
  }
  $('xfer-eta').textContent = p.phase === 'transferring' && p.eta != null ? `약 ${hd(p.eta)}` : p.phase === 'finishing' ? '곧 끝나요' : '-';
  $('xfer-elapsed').textContent = p.elapsed != null ? hd(p.elapsed) : '-';
  let phase = '';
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
  $('done-icon').dataset.ok = p.allOk ? '1' : '0';
  $('done-title').textContent = p.allOk ? (send ? '다 보냈어요' : '다 받았어요') : '일부 파일이 실패했어요';
  $('done-sub').textContent = p.allOk
    ? (send ? '받는 PC에서 모든 파일이 해시까지 일치한다고 확인했어요.' : '모든 파일이 해시까지 일치해요.')
    : '해시가 맞지 않은 파일은 저장하지 않았어요. 다시 보내 주세요.';
  $('done-bytes-label').textContent = send ? '보낸 양' : '받은 양';
  $('done-bytes').textContent = hb(p.bytes);
  $('done-time').textContent = p.secs < 10 ? `${p.secs.toFixed(1)}초` : hd(p.secs);
  if (p.mbPerS != null) {
    $('done-speed').textContent = `${p.mbPerS.toFixed(1)} MB/s`;
    $('done-mbps').textContent = `${Math.round(p.mbPerS * 8)} Mbps${send ? ' · 받는 쪽 확인까지' : ''}`;
  } else {
    $('done-speed').textContent = '-';
    $('done-mbps').textContent = '작은 파일이라 생략';
  }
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
on('drag', (p) => {
  const canTake = S.screen === 'home' || (S.screen === 'send' && !S.approved);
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
    if (S.screen === 'home') startSend(p.paths);
    else if (S.screen === 'send' && !S.approved) addFiles(p.paths);
    else toast('지금은 파일을 더할 수 없어요.');
  }
});

// ───────────── 버튼 ─────────────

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
  $('change-dir').addEventListener('click', async () => {
    const p = await invoke('pick_folder', { start: S.outDir });
    if (p) { S.outDir = p; renderOutDir(); }
  });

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
  $('error-home').addEventListener('click', () => show('home'));

  $('close-no').addEventListener('click', () => { $('modal-close').hidden = true; invoke('keep_open'); });
  $('close-yes').addEventListener('click', () => { $('modal-close').hidden = true; invoke('quit_app'); });

  const menu = $('menu');
  const menuBtn = $('menu-btn');
  const closeMenu = () => { menu.hidden = true; menuBtn.setAttribute('aria-expanded', 'false'); };
  menuBtn.addEventListener('click', (e) => {
    e.stopPropagation();
    menu.hidden = !menu.hidden;
    menuBtn.setAttribute('aria-expanded', String(!menu.hidden));
  });
  document.addEventListener('click', (e) => { if (!menu.contains(e.target)) closeMenu(); });
  document.addEventListener('keydown', (e) => { if (e.key === 'Escape') closeMenu(); });
  menu.addEventListener('click', async (e) => {
    const act = e.target.dataset && e.target.dataset.act;
    if (!act) return;
    closeMenu();
    if (act === 'open-logs') invoke('open_logs').catch((er) => toast(errText(er)));
    if (act === 'clear-recent') { await invoke('clear_recent'); renderRecent([]); }
  });

  // 파일을 창에 떨어뜨렸을 때 웹뷰가 그 파일을 열어 버리지 않게.
  window.addEventListener('dragover', (e) => e.preventDefault());
  window.addEventListener('drop', (e) => e.preventDefault());
}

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
  $('device-id').textContent = i.device;
  $('footer-right').textContent = `v${i.version} · 부스 테스트 빌드 · 서명 없음${i.tempKey ? ' · 임시 키' : ''}`;
  $('menu-note').textContent = `P2PS v${i.version}${i.tempKey ? ' · 임시 키(시험용)' : ''}`;
  renderOutDir();
  renderRecent(i.recent);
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
