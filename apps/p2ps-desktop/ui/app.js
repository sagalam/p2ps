'use strict';
// P2PS 데스크톱 화면의 흐름. 연결·전송은 Rust(p2ps-core)가 하고, 여기서는 이벤트를 받아 무대(stage.js)에 넘긴다.

const T = window.__TAURI__;
const invoke = (cmd, args) => T.core.invoke(cmd, args || {});
const $ = (id) => document.getElementById(id);

const S = {
  info: null,
  // 세션: 보내기나 받기 하나. sid가 null이면 아무것도 안 하는 중.
  sid: null,
  lastSid: 0,
  role: null,
  files: [],
  ticket: null,
  outDir: '',
  /** 받는 PC를 고른 뒤 다시 보낼 때 쓰는 것: {paths, target} */
  last: null,
  /** 세션을 그만두는 이유. 'stop' = [그만두기], 'quiet' = 다른 화면으로 가면서 */
  quitting: null,
  folder: null,
  log: null,
  pushIn: null,
  slowPath: false,
  toastTimer: null,
  recordsOk: [],
  recordsFail: [],
  record: null,
  nickname: '',
  handle: '',
  deviceFull: '',
  nearby: [],
  trusted: [],
  discover: { mode: 'off', remaining: null },
  discoverAt: 0,
  net: { state: 'off' },
  fw: null,
  hiddenBars: new Set(),
  /** 내가 보낸 신뢰 신청의 답을 기다리는 중 */
  trustWait: false,
  /** 방화벽 상태 (ok · blocked · managed · unknown). 화면의 안내는 fw. */
  fwState: null,
  tourSeen: true,
  prefs: null,
  /** 만난 기기의 그림 · 색: 기기 ID → {icon, color} */
  looks: {},
  hotkeyOk: false,
  startupBlocked: false,
  bench: [],
  benchRunning: false,
  /** 지금 화면 이름 (자동 시험이 읽는다). */
  get screen() { return Stage.first ? 'firstrun' : Stage.view; },
};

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
  // 끝의 0은 뺀다 (8.00 MB → 8 MB)
  return `${Number(v.toFixed(d))} ${U[i]}`;
}

function hd(sec) {
  const s = Math.max(0, Math.round(sec));
  if (s < 60) return `${s}초`;
  if (s < 3600) return `${Math.floor(s / 60)}분${s % 60 ? ` ${s % 60}초` : ''}`;
  return `${Math.floor(s / 3600)}시간${Math.floor((s % 3600) / 60) ? ` ${Math.floor((s % 3600) / 60)}분` : ''}`;
}
const took = (sec) => (sec < 1 ? '1초 안에' : hd(sec));

const baseName = (name) => name.split(/[\\/]/).pop();
const sumOf = (files) => files.reduce((a, f) => a + f.size, 0);
/** 첫 파일 이름과 나머지 수 · 크기. */
function fileLabel(files) {
  const size = hb(sumOf(files));
  return { name: baseName(files[0].name), sub: files.length > 1 ? `외 ${files.length - 1}개 · ${size}` : size };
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

/** 오류 글을 이유(첫 문장)와 할 일(나머지)로 나눈다. */
function whyAndTodo(text) {
  const s = (text || '').split('\n')[0].trim(), i = s.search(/[.!?] /);
  return i < 0 ? { why: s.replace(/\.$/, ''), todo: '' } : { why: s.slice(0, i), todo: s.slice(i + 2).replace(/\.$/, '') };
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

const openPath = (path, select) => invoke('open_path', { path, select }).catch((e) => toast(errText(e), 6000));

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
  S.quitting = null;
  S.log = S.folder = null;
  S.slowPath = false;
  const pending = early.splice(0);
  for (const [fn, p] of pending) {
    if (p.id === id) fn(p);
    else if (p.id > id) early.push([fn, p]);
  }
}

function endSession() {
  if (S.sid !== null) S.lastSid = Math.max(S.lastSid, S.sid);
  S.sid = null;
  refreshRecords();
}

/** 세션을 조용히 그만두고 끝날 때까지 기다린다. */
async function quitSession() {
  if (S.sid === null) return;
  const id = S.sid;
  S.quitting = S.quitting || 'quiet';
  invoke('cancel', { id });
  for (let i = 0; i < 100 && S.sid === id; i++) await new Promise((r) => setTimeout(r, 20));
}

const transferring = () => ['moving', 'rmoving'].includes(Stage.view) && S.sid !== null;

// ───────────── 기기 ─────────────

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

function peerAppKind(app) {
  if (!app) return null;
  if (app.startsWith('p2ps-desktop')) return 'desktop';
  if (app.startsWith('p2ps-cli')) return 'cli';
  return 'unknown';
}

const allRecords = () => [...S.recordsOk, ...S.recordsFail].sort((a, b) => b.id - a.id);
const nameOf = (name) => name || 'P2PS';

/** 그 기기가 알려 온 그림과 색 (v0.7.1). 모르면 모니터, 색 없음. */
function faceOf(id) {
  const key = S.looks[id] ? id : Object.keys(S.looks).find((k) => k.startsWith(id)), l = S.looks[key] || {};
  return { kind: l.icon || 'desktop', color: l.color || '' };
}

/** 상대의 이름 · 코드 · 그림. `id`는 전체 기기 ID나 앞 6글자. */
function peerOf(id, name) {
  const at = (x) => x.id.startsWith(id), near = S.nearby.find(at), trust = S.trusted.find(at), rec = allRecords().find((r) => r.peer && at(r.peer));
  return { name: nameOf(name || (near && near.name) || (trust && trust.name) || (rec && rec.peer.name)), code: id.slice(0, 6), ...faceOf(id), known: !!(trust || rec) };
}

/** 고를 PC 목록: 신뢰하는 기기 → 보낸 적 있는 주변 기기 → 나머지 주변 기기. */
function renderDevices() {
  const sent = new Map();
  for (const r of allRecords()) if (r.ok && r.role === 'send' && r.peer && !sent.has(r.peer.id)) sent.set(r.peer.id, r);
  const map = new Map();
  for (const t of S.trusted) if (t.expires > nowSec()) map.set(t.id, { id: t.id, name: nameOf(t.name), sub: '신뢰함', ...faceOf(t.id), rank: 0 });
  for (const d of S.nearby) {
    const r = sent.get(d.id), day = r ? dayOf(r.finished) : '';
    if (map.has(d.id)) map.get(d.id).name = nameOf(d.name);
    else map.set(d.id, { id: d.id, name: nameOf(d.name), sub: day ? `주변에 있음 · ${day}${/요일|월/.test(day) ? '에' : ''} 보냄` : '주변에 있음', ...faceOf(d.id), rank: r ? 1 : 2 });
  }
  const list = [...map.values()].sort((a, b) => a.rank - b.rank || (a.rank === 1 ? sent.get(b.id).id - sent.get(a.id).id : a.name.localeCompare(b.name, 'ko')));
  Stage.setDevices(list.map((d) => ({ ...d, code: d.id.slice(0, 6) })));
}

function meChanged() {
  const me = S.prefs.me, auto = S.info.laptop ? 'laptop' : 'desktop';
  Stage.me = { name: nameOf(S.nickname), kind: me.icon === 'auto' ? auto : me.icon, auto, color: me.color };
  renderVis();
  Stage.run();
}

// ───────────── 보내기 ─────────────

/** 파일을 정함 → PC 고르기. 하던 것이 있으면 그만두고 새로 시작한다. */
async function startSend(paths, resendOf) {
  await quitSession();
  let r;
  try {
    r = await invoke('send_start', { paths, resendOf: resendOf || null });
  } catch (e) {
    Stage.hover(false);
    toast(errText(e), 6000);
    return false;
  }
  Stage.shut();
  S.role = 'send';
  S.files = r.files;
  S.ticket = null;
  S.last = { paths: r.files.map((f) => f.path), target: null };
  Object.assign(Stage, { ticketText: '', copied: false });
  renderDevices();
  Stage.toPick(fileLabel(r.files));
  adopt(r.id);
  return true;
}

async function setFiles(paths) {
  if (S.sid === null || Stage.view !== 'pick') return;
  try {
    S.files = await invoke('send_set_files', { id: S.sid, paths });
    S.last.paths = S.files.map((f) => f.path);
    Stage.file = fileLabel(S.files);
    Stage.run();
  } catch (e) {
    toast(errText(e), 6000);
  }
}

/** 고른 PC로 보낸다. */
async function sendPicked() {
  const d = Stage.sel;
  if (!d || S.sid === null) return;
  const peer = peerOf(d.id, d.name);
  d.known = peer.known;
  S.last.target = d.id;
  Stage.send(!!trustValid(d.id));
  try {
    await invoke('send_push', { id: S.sid, target: d.id });
  } catch (e) {
    Stage.back(true);
    toast(errText(e), 6000);
  }
}

/** 목록에 없어도 그 기기로 보낸다 (자동 시험, 기록에서 다시 보내기). */
function pushTo(id) {
  let d = Stage.devs.find((x) => x.id === id);
  if (!d) { d = { id, temp: true, icon: DESKTOP, sub: '', y: null, t: 0, ...peerOf(id) }; Stage.devs.push(d); }
  if (Stage.sel !== d) Stage.toggle(d);
  return sendPicked();
}

on('send:ticket', (p) => {
  S.ticket = p.ticket;
  Stage.ticketText = `${p.ticket.slice(0, 16)}…${p.ticket.slice(-4)}`;
  Stage.run();
});

on('send:pushing', (p) => { Stage.code = p.code; Stage.run(); });

on('send:pushed', () => {
  Stage.phase = 1;
  Stage.small = '받는 PC의 답을 기다리는 중';
  Stage.run();
});

/** 실패 화면의 글과 선 모양. */
function badOf(p, extra) {
  const t = whyAndTodo(p.reason), send = p.role !== 'receive';
  if (send) for (const k of ['why', 'todo']) t[k] = t[k].replace(/상대 PC/g, '받는 PC');
  if (t.why === '연결이 끊겼어요') Object.assign(t, send ? { why: '받는 PC와 연결이 끊겼어요', todo: '두 PC의 인터넷을 확인하고 다시 보내 주세요' } : { why: '보내는 PC와 연결이 끊겼어요', todo: '' });
  const at = Stage.started ? Stage.pct / 100 : 0;
  return { title: '보내지 못했어요', why: t.why, todo: t.todo, at: at || 0.5, line: at ? 'cut' : 'dash', log: !!S.log, ...extra };
}

on('send:push-failed', (p) => {
  if (S.quitting) return;
  Stage.sent('fail', badOf(p));
});

on('send:request', (p) => {
  Stage.shut();
  Stage.ask(peerOf(p.device, p.knownName), p.code);
});

on('send:request-gone', (p) => {
  Stage.back(false);
  toast(p.reason, 6000);
});

on('send:rejected', () => {
  Stage.waiting = Stage.refused = true;
  Stage.back(false);
});

on('send:approved', () => {
  Stage.phase = 1;
  Stage.accept();
});

/** 실패 · 안 받음 화면의 [다시 보내기]: 같은 파일을 같은 PC로 처음부터. 그 PC를 바로 찾을 수 없으면 PC 고르기로. */
async function again() {
  const last = S.last, rec = S.recordsFail[0];
  if (!last) { leave('send'); return; }
  const reach = last.target && Stage.sel && Stage.sel.id === last.target && (trustValid(last.target) || S.nearby.some((d) => d.id === last.target));
  if (S.sid === null) {
    if (!reach) { await startSend(last.paths, rec && rec.role === 'send' ? rec.id : null); return; }
    const sel = Stage.sel;
    try {
      const r = await invoke('send_start', { paths: last.paths, resendOf: rec && rec.role === 'send' && rec.peer && rec.peer.id === last.target ? rec.id : null });
      S.role = 'send';
      S.files = r.files;
      Stage.sel = sel;
      adopt(r.id);
    } catch (e) { toast(errText(e), 6000); return; }
  } else if (!reach) { Stage.back(false); return; }
  sendPicked();
}

/** 기록에서 다시 보내기. */
async function resend(r) {
  try {
    const plan = await invoke('resend_plan', { id: r.id });
    if (!plan.paths.length) { toast(plan.missing.length ? '파일이 없어요. 옮기거나 지웠는지 확인해 주세요.' : '다시 보낼 파일이 없어요', 7000); return; }
    if (!(await startSend(plan.paths, r.id))) return;
    if (plan.missing.length) toast(`없어진 파일 ${plan.missing.length}개는 빼고 보내요`, 6000);
    const id = r.peer && r.peer.id;
    if (id && Stage.devs.some((d) => d.id === id)) pushTo(id);
  } catch (e) {
    toast(errText(e), 7000);
  }
}

// ───────────── 받기 ─────────────

async function startReceive() {
  const text = Stage.ticket;
  if (Stage.view !== 'ticket' || Stage.linking || !text.trim()) return;
  Stage.link();
  await quitSession();
  try {
    const id = await invoke('receive_start', { ticket: text, outDir: S.outDir });
    S.role = 'receive';
    S.pushIn = null;
    adopt(id);
  } catch (e) {
    Stage.linkFailed(errText(e));
  }
}

on('recv:connecting', (p) => { Stage.slow = p.secs ? '보내는 PC에 P2PS가 켜져 있는지 확인해 주세요' : ''; Stage.run(); });
on('recv:retry', () => { Stage.slow = '다시 연결하는 중'; Stage.run(); });
on('recv:connected', (p) => Stage.await(peerOf(p.device, p.knownName), p.code));

// 다른 기기가 이 PC로 바로 보냈다. 화면 쪽에서는 세션을 시작한 적이 없으니 여기서 맡는다.
T.event.listen('recv:incoming', (e) => {
  const p = e.payload;
  if (S.sid !== null || p.id <= S.lastSid) return;
  Dialog.clear();
  S.role = 'receive';
  S.pushIn = p;
  Stage.offer = { text: '', block: '', place: '', renamed: false, auto: p.auto, wait: '파일 목록 받는 중', warn: p.trusted ? (p.auto ? '신뢰하는 기기라 바로 받아요' : '신뢰하는 기기예요') : '보내는 PC와 코드가 다르면 받지 마세요' };
  Stage.shut();
  Stage.incoming(peerOf(p.device, p.knownName), p.code);
  adopt(p.id);
});

/** 저장할 수 없는 이유 (없으면 ''). */
function blockOf(p, total) {
  if (p.fatProblem) return '이 드라이브에는 4 GB 넘는 파일을 저장할 수 없어요';
  if (p.free !== null && p.free !== undefined && p.free < total) return `저장 공간이 모자라요 · 남은 공간 ${hb(p.free)}`;
  return '';
}

const renamedAny = (files, targets) => files.some((f, i) => baseName(targets[i]) !== baseName(f.name));

on('recv:offer', (p) => {
  const label = fileLabel(p.files);
  S.offer = p;
  if (p.peerHandle) Stage.setPeer(peerOf(p.peerHandle.split('@').pop(), p.peerHandle.replace(/@[^@]*$/, '')));
  Stage.offered({ ...Stage.offer, warn: S.pushIn ? Stage.offer.warn : '보내는 PC와 코드가 다르면 받지 마세요', text: `${label.name}${p.files.length > 1 ? ` ${label.sub}` : ` · ${label.sub}`}`, block: blockOf(p, p.total), place: '', renamed: renamedAny(p.files, p.files.map((f) => f.target)), auto: p.auto, wait: '' });
});

/** [저장 위치 바꾸기]. 고른 폴더는 설정의 저장 위치로도 계속 쓴다 (사용자 확정, 12/28). */
async function movePlace() {
  try {
    const dir = await invoke('pick_folder', { start: S.outDir });
    if (!dir || S.sid === null) return;
    await moveOffer(dir);
  } catch (e) {
    toast(errText(e), 6000);
  }
}

async function moveOffer(dir) {
  S.outDir = dir;
  const r = await invoke('offer_move', { id: S.sid, dir }), drive = /^([A-Za-z]):/.exec(dir);
  const where = drive && S.offer.folder[0].toUpperCase() !== drive[1].toUpperCase() ? `${drive[1].toUpperCase()} 드라이브` : baseName(dir) || dir;
  Stage.offer = { ...Stage.offer, block: blockOf(r, S.offer.total), place: `${where}에 저장해요${r.free != null ? ` · 남은 공간 ${hb(r.free)}` : ''}`, renamed: renamedAny(S.offer.files, r.targets) };
  Stage.run();
}

function answerOffer(yes) {
  if (Stage.view !== 'offer' || Stage.offer.auto || Stage.offer.wait || (yes && Stage.offer.block)) return;
  invoke('offer_answer', { id: S.sid, yes });
  if (yes) Stage.receive();
}

// ───────────── 진행 · 끝 ─────────────

/** 그래프 아래의 숫자 네 칸: 속도 · 회선 · 시간 · 양 (v0.7.3, v0.6.x 전송 화면에 있던 것). */
function speedCells(speed, wire) {
  const zip = squeezed(speed, wire);
  return [[fmtMBps(speed / 1e6), `${zip ? '체감 ' : ''}${fmtMbps(speed * 8 / 1e6)}`], [`회선 ${fmtMbps((wire || speed) * 8 / 1e6)}`, zip ? `압축 ${(speed / wire).toFixed(1)}배` : '압축 안 됨', true]];
}

on('progress', (p) => {
  if (p.phase !== 'transferring' && p.phase !== 'finishing') return;
  const send = p.role === 'send', finishing = p.phase === 'finishing';
  if (send) Stage.accept(); else Stage.receive();
  let text;
  if (finishing) text = send ? '받는 PC에서 파일 확인 중' : '파일 확인 중';
  // 받는 PC의 첫 확인 전(중계에서 몇 초)에는 0%로 멈춰 보이지 않게 보낸 양을 보여 준다 (v0.6.2)
  else if (p.wireSent != null) text = `${hb(p.wireSent)} 보냄`;
  else {
    const left = p.eta != null ? `${hd(p.eta)} 남음` : p.etaCalc ? '계산 중' : '', speed = p.speed != null ? fmtMBps(p.speed / 1e6) : '';
    text = [left, speed].filter(Boolean).join(' · ') || (send ? '보내는 중' : '받는 중');
  }
  const zip = squeezed(p.speed, p.wireSpeed);
  if (p.done === 0 || !Stage.started) S.zipped = false;
  if (p.speed > p.wireSpeed * 1.3) S.zipped = true;
  const stats = finishing || p.speed == null ? null : [...speedCells(p.speed, p.wireSpeed), [p.eta != null ? `${hd(p.eta)} 남음` : '계산 중', p.elapsed != null ? `${hd(p.elapsed)} 지남` : ''], [hb(p.done), `${hb(p.total)} 중`]];
  // 잘 줄어들다가 안 줄어드는 곳에 오면 속도가 뚝 떨어져 보인다 → 까닭을 한 줄로
  const why = finishing ? '' : p.path === 'relay' ? '느릴 수 있어요. 직통이 되면 저절로 바뀌어요.' : S.zipped && !zip && p.speed != null ? '압축이 안 되는 부분이라 회선 속도 그대로예요' : '';
  Stage.progress({ speed: p.speed, wire: p.wireSpeed, stats, pct: p.total ? (p.done * 100) / p.total : 0, finishing, text, note: why });
});

on('notice', (p) => toast(p.message, 7000));

on('done', (p) => {
  const send = p.role === 'send', bad = p.files.filter((f) => !f.ok).length;
  endSession();
  S.folder = p.folder;
  if (p.declined) {
    if (send) Stage.sent('declined', { title: '상대가 받지 않았어요', why: '보낸 파일은 없어요', todo: '', at: 0.5, line: 'none' });
    else Stage.toRecv();
    return;
  }
  const small = `파일 ${p.files.length}개, ${hb(p.bytes)} · ${took(p.secs)}`;
  if (bad) {
    const x = { at: 1, line: 'full', why: `손상된 파일 ${bad}개는 저장하지 않았어요` };
    if (send) Stage.sent('fail', { ...x, title: '일부 파일을 보내지 못했어요', todo: '다시 보내 주세요' });
    else Stage.got('rpart', { ...x, title: '일부 파일을 받지 못했어요', todo: '보내는 PC에서 다시 보내야 해요', folder: true });
    return;
  }
  const exe = !send && p.files.some((f) => /\.(exe|msi|bat|cmd|ps1|scr|com)$/i.test(f.name));
  const speed = p.mbPerS != null ? p.mbPerS * 1e6 : null;
  const stats = speed ? [...speedCells(speed, speed / (p.compressRatio || 1)), [took(p.secs), send ? '확인까지' : '저장까지'], [hb(p.bytes), `파일 ${p.files.length}개`]] : [];
  if (speed) stats[0][1] = `평균 ${fmtMbps(speed * 8 / 1e6)}`;
  const texts = { small, stats, busyEnd: false, note: exe ? '실행 파일은 열 때 Windows가 한 번 더 물어봐요' : '' };
  if (send) Stage.sent('done', null, texts); else Stage.got('rdone', null, texts);
});

on('failed', (p) => {
  endSession();
  S.log = p.log;
  if (S.quitting) { quietEnd(); return; }
  if (p.role === 'send') { Stage.sent('fail', badOf(p)); return; }
  if (p.why === 'rejected' && !Stage.started) {
    const t = whyAndTodo(p.reason), plain = /거절/.test(p.reason);
    Stage.got('denied', { title: '받지 못했어요', why: plain ? '보내는 PC에서 거절했어요' : t.why, todo: plain ? '확인 코드가 같은지 서로 확인해 주세요' : t.todo, at: 0.5, line: 'dash' });
    return;
  }
  const bad = badOf(p, { title: '받지 못했어요' });
  Stage.got('rfail', { ...bad, todo: bad.todo || (Stage.started ? '보내는 PC에서 다시 보내야 해요' : '') });
});

on('canceled', () => {
  const stopped = S.quitting === 'stop', send = S.role === 'send';
  endSession();
  if (!stopped) { quietEnd(); return; }
  S.quitting = null;
  if (send) Stage.toSend(); else Stage.toRecv();
  toast('그만뒀어요');
});

function quietEnd() { S.quitting = null; }

/** [그만두기] */
function stop() {
  if (S.sid === null) return;
  S.quitting = 'stop';
  invoke('cancel', { id: S.sid });
}

/** 확인 코드에서 [그만두기]: PC 고르기로 돌아간다. 세션은 끝나므로 같은 파일로 다시 연다. */
async function stopPush() {
  const paths = S.last.paths, waiting = Stage.waiting;
  Stage.back(true);
  await quitSession();
  if (Stage.view !== 'pick') return;
  try {
    const r = await invoke('send_start', { paths, resendOf: null });
    S.role = 'send';
    S.files = r.files;
    Stage.waiting = waiting;
    adopt(r.id);
  } catch (e) {
    toast(errText(e), 6000);
    Stage.toSend();
  }
}

/** 첫 화면으로 (탭 · 로고 · [처음으로]). 주고받는 중이면 그만두지 않고 알려만 준다. */
function leave(to) {
  if (transferring()) { toast('전송 중이에요'); return; }
  quitSession();
  if (to === 'recv') Stage.toRecv(); else Stage.toSend();
}

// ───────────── 최근 전송 ─────────────

function setRecords(lists) {
  S.recordsOk = lists.recordsOk || [];
  S.recordsFail = lists.recordsFail || [];
  if (S.record) S.record = allRecords().find((r) => r.id === S.record.id) || null;
  renderDevices();
}

function refreshRecords() {
  invoke('get_records').then(setRecords).catch(() => {});
}

const WEEK = ['일요일', '월요일', '화요일', '수요일', '목요일', '금요일', '토요일'];
/** "2026-12-28 14:20:05" → 오늘 / 어제 / 금요일(7일 안) / 12월 3일 */
function dayOf(text) {
  const m = /^(\d+)-(\d+)-(\d+)/.exec(text || '');
  if (!m) return '';
  const d = new Date(+m[1], m[2] - 1, +m[3]), t = new Date();
  const days = Math.round((new Date(t.getFullYear(), t.getMonth(), t.getDate()) - d) / 86400000);
  return days === 0 ? '오늘' : days === 1 ? '어제' : days > 1 && days < 7 ? WEEK[d.getDay()] : `${d.getMonth() + 1}월 ${d.getDate()}일`;
}
const whenOf = (r) => (r.finished ? `${dayOf(r.finished)} ${r.finished.slice(11, 16)}` : r.at);

const PATHS = { lan: '같은 공유기 · 직접 연결', direct: '다른 네트워크 · 직접 연결', relay: '중계 서버', other: '알 수 없음' };
function pathOf(r) {
  const kinds = (r.paths && r.paths.length ? r.paths.map((p) => p.kind) : r.path ? [r.path] : []).filter((k, i, a) => k !== a[i - 1]);
  if (!kinds.length) return '';
  const last = kinds[kinds.length - 1];
  return kinds[0] === 'relay' && last !== 'relay' ? '중계 서버 → 직접 연결' : PATHS[last];
}

function zipOf(c) {
  if (!c) return '';
  if (!c.negotiated) return '압축하지 않았어요';
  return c.wireBytes && c.origBytes / c.wireBytes > 1.01 ? `${hb(c.origBytes)}를 ${hb(c.wireBytes)}로 줄였어요` : '이미 압축된 파일이라 압축하지 않았어요';
}

const partly = (r) => !r.ok && (r.files || []).some((f) => f.ok);
const failOf = (r) => (r.role === 'send' ? '보내지 못했어요' : partly(r) ? '일부 파일을 받지 못했어요' : '받지 못했어요');

function recordPane() {
  if (Stage.sheetNow !== 'rec') return null;
  const look = (r) => ({ icon: r.role === 'send' ? 'M12 19V6M7 11l5-5 5 5' : 'M12 5v13M7 13l5 5 5-5', tone: !r.ok ? 'red' : r.role === 'send' ? 'blue' : 'teal', bad: !r.ok });
  const go = (r) => { S.record = r; Stage.page(); View.refs.recPane.scrollTop = 0; Stage.run(); };
  const r = S.record;
  if (!r) {
    const all = allRecords();
    return { list: all.length > 0, empty: !all.length, one: null, clear: () => Dialog.ask('clearAll'), rows: all.map((x) => ({ ...look(x), id: x.id, title: x.title, sub: [x.peer && nameOf(x.peer.name), x.ok ? hb(x.bytes) : failOf(x)].filter(Boolean).join(' · '), at: whenOf(x), open: () => go(x) })) };
  }
  const send = r.role === 'send', files = r.files || [], good = files.filter((f) => f.ok).length, n = r.fileCount || files.length, dir = r.folder;
  const kv = [];
  const add = (k, v, code) => { if (v) kv.push({ k, v, code: code || '' }); };
  if (r.peer) add(send ? (r.ok ? '받은 PC' : '받는 PC') : '보낸 PC', nameOf(r.peer.name), ` @${r.peer.id.slice(0, 6)}`);
  add('시간', [whenOf(r), r.secs != null ? took(r.secs) : '', r.mbps ? fmtMBps(r.mbps / 8) : ''].filter(Boolean).join(' · '));
  add('경로', pathOf(r));
  add('압축', zipOf(r.compress));
  if (files.length && !(send && /받지 않|안 받/.test(r.reason || ''))) add('파일 확인', r.ok ? '모두 맞았어요' : partly(r) ? `${n}개 가운데 ${good}개만 맞았어요` : '확인하지 못했어요');
  if (!send) add('저장 위치', shortPath(dir));
  const trust = r.peer && !r.legacy && peerAppKind(r.peer.app) !== 'cli' && r.peer.id !== S.deviceFull ? trustValid(r.peer.id) : null;
  const canTrust = r.peer && !r.legacy && !trust && peerAppKind(r.peer.app) !== 'cli' && r.peer.id !== S.deviceFull;
  return {
    list: false, empty: false, rows: [], back: () => go(null),
    one: {
      ...look(r), title: r.title, state: r.ok ? `${send ? '보냈어요' : '받았어요'} · ${hb(r.bytes)}` : [failOf(r), whyAndTodo(r.reason).why].filter(Boolean).join(' · '), kv,
      again: !r.ok && send && !r.legacy ? () => resend(r) : null, folder: !send && dir ? () => openPath(dir, false) : null, log: r.log ? () => openPath(r.log, true) : null,
      files: [...files.map((f) => ({ name: f.name, size: f.ok || r.ok ? hb(f.size) : partly(r) ? '손상됨' : '멈춤', bad: !(f.ok || r.ok), see: !send && f.ok && f.savedAs ? () => openPath(f.savedAs, true) : null })), ...(n > files.length ? [{ name: `외 ${n - files.length}개`, size: '', bad: false, see: null }] : [])],
      trust: trust ? '신뢰하는 기기예요' : canTrust ? '등록하면 티켓 없이 보내요' : '', trustGo: canTrust ? () => Dialog.request({ id: r.peer.id, name: r.peer.name || '' }) : null,
      del: async () => { setRecords(await invoke('remove_record', { id: r.id })); go(null); },
    },
  };
}

// ───────────── 주변에 이 PC 보이기 ─────────────

function setDiscover(info) {
  S.discover = info;
  S.discoverAt = Date.now();
  renderVis();
}

/** 남은 분 (10분 동안일 때). */
function discoverMins() {
  if (S.discover.remaining == null) return null;
  return Math.max(1, Math.ceil(Math.max(0, S.discover.remaining - (Date.now() - S.discoverAt) / 1000) / 60));
}

function renderVis() {
  const m = S.discover.mode;
  Stage.vis = { on: m !== 'off', note: m === 'ten-minutes' ? `${nameOf(S.nickname)}, ${discoverMins()}분 남음` : m === 'while-open' ? '앱을 켜 둔 동안 보여요' : '켜면 티켓 없이 받아요' };
  Stage.run();
}

async function setDiscoverMode(mode) {
  try {
    setDiscover(await invoke('set_discover', { mode }));
  } catch (e) {
    toast(errText(e), 7000);
    renderVis();
  }
}

on('peer-look', (p) => {
  S.looks[p.device] = p.look;
  Stage.relook(p.device.slice(0, 6), p.look.icon, p.look.color);
  renderDevices();
});
on('discover-mode', setDiscover);
on('nearby', (list) => {
  S.nearby = (list || []).filter((d) => d.id !== S.deviceFull);
  renderDevices();
});
on('notice-global', (msg) => toast(msg, 7000));

// ───────────── 머리 줄 아래 한 줄: 문제가 있을 때만 ─────────────

/// 이번 실행에 적용된 연결 방식 (v0.6.3-1). 설정에서 바꿔도 다시 시작하기 전에는 그대로다.
function netMode() {
  return (S.info && S.info.netMode) || 'normal';
}

const FIRE = {
  blocked: ['Windows 방화벽이 막고 있어 느릴 수 있어요', '고치기', 'amber'],
  asking: ["Windows 확인 창에서 '예'를 눌러 주세요", '', 'blue'],
  fixed: ['이제 같은 공유기에서 바로 주고받아요', '', 'teal'],
  cancel: ['허용하지 않았어요. 느릴 수 있지만 전송은 돼요', '다시 하기', 'muted'],
  managed: ['회사나 학교에서 관리하는 PC라 바꿀 수 없어요. 전송은 돼요', '', 'muted'],
};

function renderBar() {
  const list = [], n = S.net, mode = netMode();
  const add = (key, text, tone, x) => { if (!S.hiddenBars.has(key)) list.push({ text, tone, round: true, close: () => { S.hiddenBars.add(key); renderBar(); }, ...x }); };
  if (n.state === 'error') add('error', '네트워크를 열지 못했어요. P2PS를 다시 켜 주세요.', 'red');
  if (n.state === 'no-relay') add('no-relay', '중계 서버에 연결하지 못했어요. 같은 네트워크의 PC에만 보낼 수 있어요.', 'amber');
  if (mode !== 'normal' && S.info && !S.info.netForced) add('mode', `연결 방식이 ${{ 'relay-only': '중계 서버만', 'local-only': '같은 네트워크만' }[mode]}으로 바뀌어 있어요`, 'muted', { btn: '되돌리기', go: resetNetMode });
  const fw = FIRE[S.fw];
  if (fw && !S.hiddenBars.has(`fw-${S.fw}`)) add(`fw-${S.fw}`, fw[0], fw[2], { round: false, shield: true, recv: true, done: S.fw === 'fixed', btn: fw[1], go: fixFirewall, close: S.fw === 'asking' || S.fw === 'fixed' ? null : () => { S.hiddenBars.add(`fw-${S.fw}`); renderBar(); } });
  if (n.vpn) add('vpn', 'VPN이 켜져 있어요. 느리면 꺼 보세요.', 'amber');
  Stage.bar = list[0] || null;
  Stage.run();
}

async function resetNetMode() {
  await savePrefs({ xfer: { ...S.prefs.xfer, net: 'normal' } });
  invoke('restart_app').catch((e) => toast(errText(e), 6000));
}

function renderNet(n) {
  S.net = n;
  renderBar();
}
on('net-status', renderNet);

/** 방화벽이 막고 있는지 본다 (읽기만). 막혔거나 풀렸을 때만 화면이 바뀐다. */
async function checkFirewall() {
  if (S.fw === 'asking' || Date.now() - (S.fwAt || 0) < 30000) return;
  S.fwAt = Date.now();
  try { gotFirewall((await invoke('firewall_status')).state); } catch (_) { /* 모르면 아무 말도 안 한다 */ }
}
function gotFirewall(state) {
  S.fwState = state;
  S.fw = state === 'blocked' ? 'blocked' : state === 'managed' ? 'managed' : null;
  renderBar();
}

async function fixFirewall() {
  if (S.fw === 'asking') return;
  const before = S.fw;
  S.fw = 'asking';
  renderBar();
  try {
    const r = await invoke('firewall_fix'), ok = r.status.state === 'ok';
    S.fwState = r.status.state;
    S.fw = r.outcome === 'canceled' ? 'cancel' : r.outcome === 'managed' ? 'managed' : ok ? 'fixed' : 'blocked';
    if (r.outcome === 'failed') toast('방화벽 설정을 바꾸지 못했어요');
  } catch (e) {
    S.fw = before;
    toast(errText(e), 6000);
  }
  S.hiddenBars.delete(`fw-${S.fw}`);
  renderBar();
  if (S.fw === 'fixed') setTimeout(() => { if (S.fw === 'fixed') { S.fw = null; renderBar(); } }, 4200);
}

// ───────────── 저장 위치 ─────────────

/** 저장 폴더가 앱 폴더라 Rust가 다른 곳으로 바꿨다 (v0.7.0). */
function outDirMoved(to) {
  S.outDir = to;
  toast(`앱이 있는 폴더에는 저장할 수 없어서 저장 위치를 바꿨어요: ${shortPath(to)}`, 8000);
}
on('out-dir:moved', (p) => outDirMoved(p.to));

// ───────────── 창 ─────────────

on('confirm-close', () => { if (!Dialog.is('quit')) Dialog.ask('quit', {}, true); });

// 파일 끌어다 놓기 (창 전체). 첫 화면에서는 동그라미가 물들고, 다른 화면에서는 창 전체가 놓는 자리가 된다.
on('drag', (p) => {
  const pick = Stage.view === 'pick' && !Stage.panel, take = pick || S.sid === null || Stage.view === 'fail', text = `파일 ${p.paths.length}개`;
  if (p.kind === 'enter') {
    if (!take || Stage.first) return;
    Stage.drop = text;
    Stage.hover(true);
  } else {
    if (p.kind === 'leave') Stage.hover(false);
    Stage.drop = '';
    if (p.kind === 'drop' && p.paths.length && !Stage.first) {
      if (!take) toast('전송이 끝난 뒤에 해 주세요');
      else if (pick) setFiles([...new Set([...S.files.map((f) => f.path), ...p.paths])]);
      else startSend(p.paths);
    }
  }
  Stage.run();
});

async function pickFiles() {
  if (S.picking) return;
  S.picking = true;
  try {
    const v = Stage.view;
    Stage.browse(true);
    const paths = await invoke('pick_files');
    if (!paths.length || Stage.view !== v) return;
    if (v === 'pick') await setFiles(paths); else await startSend(paths);
  } finally { S.picking = false; Stage.browse(false); }
}

/** 무대에서 누른 일. */
Object.assign(Stage.on, {
  file: () => { if (Stage.view === 'send' || Stage.view === 'pick') pickFiles(); },
  send: () => { if (Stage.view === 'pick') sendPicked(); },
  copy: async () => {
    if (!S.ticket || !(await copyText(S.ticket))) return;
    Object.assign(Stage, { copied: true, waiting: true, refused: false });
    clearTimeout(S.copyAt);
    S.copyAt = setTimeout(() => { Stage.copied = false; Stage.run(); }, 1800);
    Stage.run();
  },
  permit: () => { if (Stage.view === 'ask') invoke('approve_answer', { id: S.sid, yes: true }); },
  deny: () => { if (Stage.view === 'ask') invoke('approve_answer', { id: S.sid, yes: false }); },
  stopPush, stop, again, leave,
  openRecv: () => Stage.openRecv(invoke('clipboard_ticket').catch(() => null)),
  receive: startReceive,
  allow: () => answerOffer(true),
  refuse: () => answerOffer(false),
  movePlace,
  folder: () => { if (S.folder) openPath(S.folder, false); },
  log: () => { if (S.log) openPath(S.log, true); },
  home: () => { Stage.shut(); leave(Stage.recvSide() ? 'recv' : 'send'); },
  vis: () => setDiscoverMode(S.discover.mode === 'off' ? 'ten-minutes' : 'off'),
  begin: () => { Stage.to('fo', 0, 260); Stage.first = false; startNetwork(true); startTour(520); },
  extra: (t, h) => ({ ...Settings.values(h), ...Dialog.values(h), ...Mini.values(t) }),
  rec: recordPane,
  panel: (name) => { if (name === 'rec') S.record = null; panelChanged(name); },
  view: (v) => {
    if (v === 'recv') checkFirewall();
    // 답을 고르는 화면이면 초점을 안전한 쪽 버튼에 둔다 (Tab으로 바로 고를 수 있게).
    const safe = { ask: 'ask-no', offer: 'offer-no' }[v];
    if (safe) setTimeout(() => { const b = $(safe); if (b && Stage.view === v && document.activeElement === document.body) b.focus({ preventScroll: true }); }, 700);
  },
});

// ───────────── 시작 ─────────────

async function startNetwork(ack) {
  try {
    renderNet(await invoke('start_network', { ack }));
  } catch (e) {
    renderNet({ state: 'error', message: errText(e) });
  }
}

const darkMedia = window.matchMedia('(prefers-color-scheme: dark)');

/** 처음 켰을 때(또는 v0.7.0으로 올린 뒤) 사용법을 한 번 보여 준다. */
function startTour(wait) {
  if (!S.tourSeen) setTimeout(() => { if (!Dialog.now && !Mini.on && S.sid === null) Dialog.ask('tour1'); }, wait);
}

function wire() {
  document.addEventListener('keydown', (e) => {
    if (Settings.keying) { Settings.keyDown(e); return; }
    if (Dialog.now) {
      if (e.key === 'Tab') Dialog.tab(e);
      if (e.key === 'Escape') { e.preventDefault(); Dialog.esc(); }
      return;
    }
    if (e.key !== 'Escape') return;
    if (Settings.open) { Settings.open = null; Stage.run(); } else if (Stage.panel && Stage.sheet === 'rec' && S.record) recordPane().back(); else Stage.shut();
  });
  // 파일을 창에 떨어뜨렸을 때 웹뷰가 그 파일을 열어 버리지 않게.
  window.addEventListener('dragover', (e) => e.preventDefault());
  window.addEventListener('drop', (e) => e.preventDefault());
  // 새 단축키를 누르다 말고 다른 곳을 누르거나 창을 떠나면 그만둔다.
  window.addEventListener('blur', () => Settings.keyEnd());
  document.addEventListener('pointerdown', (e) => { if (Settings.keying && !e.target.closest('#hotkey')) Settings.keyEnd(); });
  darkMedia.addEventListener('change', () => { Stage.dark = darkMedia.matches; Stage.run(); });
}

async function init() {
  const i = await invoke('app_info');
  Object.assign(S, { info: i, outDir: i.outDir, nickname: i.nickname, handle: i.handle, deviceFull: i.deviceFull, trusted: i.trusted || [], nearby: i.nearby || [], prefs: i.prefs, bench: i.bench || [], looks: i.looks || {}, hotkeyOk: i.hotkeyOk, startupBlocked: i.startupBlocked });
  S.tourSeen = i.tutorialSeen;
  Object.assign(Stage, { dark: darkMedia.matches, look: { ...Stage.look, ...i.prefs.look }, first: i.firstRun });
  Stage.k.fo = i.firstRun ? 1 : 0;
  Stage.start();
  Mini.begin(i.mini);
  wire();
  meChanged();
  setRecords(i);
  setDiscover(i.discover || { mode: 'off', remaining: null });
  setInterval(() => { if (S.discover.mode === 'ten-minutes') renderVis(); }, 15000);
  renderNet(i.net);
  if (i.outDirMoved) outDirMoved(i.outDir);
  if (i.keyNote) toast(i.keyNote, 8000);
  if (!i.firstRun) { startNetwork(false); startTour(700); }
}

document.addEventListener('DOMContentLoaded', () => init().catch((e) => {
  document.body.textContent = `화면을 시작하지 못했어요: ${errText(e)}`;
}));
