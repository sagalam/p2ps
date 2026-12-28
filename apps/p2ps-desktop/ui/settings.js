'use strict';
// 설정 화면 (v0.4.0~). 다음 묶음에서 새 모양으로 바뀐다. 전송 흐름은 app.js.

const KIND_APP = { desktop: '데스크톱 앱', cli: 'CLI', unknown: '알 수 없음' };
const KIND_LABEL = { lan: 'LAN 직통 연결', direct: '기기 간 직통', relay: '중계 서버 경유', other: '기타 경로' };

/** 별명@앞6글자를 화면용으로: 별명은 굵게, @뒤는 회색. */
function handleNode(name, id, cls) {
  return el('span', { class: cls || 'dev-name', title: `${name || 'P2PS'}@${id}` }, name || 'P2PS', el('span', { class: 'at', text: `@${id.slice(0, 6)}` }));
}

function devRow(main, sub, right, dotOn) {
  return el('li', { class: 'dev-row' },
    dotOn === undefined ? null : el('span', { class: `dev-dot${dotOn ? ' on' : ''}`, title: dotOn ? '주변에 있어요' : '주변에서 안 보여요' }),
    el('div', { class: 'dev-main' }, main, sub),
    ...right);
}

/** 톱니를 누름 / 닫음 (stage.js). */
function panelChanged(name) {
  const box = $('old-settings');
  if (name === 'set') { fillSettings(); box.hidden = false; }
  if (name === 'rec') refreshRecords();
}

/** 여닫는 움직임을 따라 옅어지게. */
function paintSettings(st) {
  const box = $('old-settings');
  if (Stage.sheetNow !== 'set') { if (!box.hidden) box.hidden = true; return; }
  box.style.opacity = st;
}

async function pickOutDir() {
  try {
    const p = await invoke('pick_folder', { start: S.outDir });
    if (p) { S.outDir = p; renderOutDir(); }
  } catch (e) {
    toast(errText(e), 6000);
  }
}

function renderOutDir() {
  $('set-out-dir').textContent = shortPath(S.outDir);
  $('set-out-dir').title = S.outDir;
}


/** 화면 미리 보기용 별명 정리 (진짜 정리는 Rust가 한다). */
function cleanName(v) {
  return v.normalize('NFC')
    .replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069\u00ad\u115f\u1160\u180e\u200b-\u200d\u2060-\u2064\u2800\u3164\ufeff\uffa0@＠]/g, '')
    .split(/\s+/).filter(Boolean).join(' ')
    .slice(0, 20).trimEnd();
}

function showTab(name) {
  for (const t of document.querySelectorAll('#old-settings .tab')) {
    const on = t.dataset.tab === name;
    t.setAttribute('aria-selected', String(on));
    if (on) $('settings-title').textContent = t.textContent.trim();
  }
  for (const p of document.querySelectorAll('.settings-panel')) p.hidden = p.dataset.panel !== name;
  const content = document.querySelector('.settings-content');
  content.scrollTop = 0;
  if (name === 'xfer') renderBenchTargets();
}

function fillSettings() {
  renderOutDir();
  $('set-nickname').value = S.nickname;
  $('set-handle-preview').textContent = S.handle;
  $('about-version').textContent = `v${S.info.version} · 테스트 빌드${S.info.tempKey ? ' · 임시 키(시험용)' : ''}`;
  $('about-handle').textContent = S.handle;
  $('about-id').textContent = S.deviceFull;
  $('about-key').textContent = S.info.keyFile;
  $('about-logs').textContent = S.info.logDir;
  renderDiscover();
  renderTrustList();
  renderPrefs();
  renderBench();
  renderBenchTargets();
}

async function saveName() {
  try {
    const r = await invoke('set_nickname', { name: $('set-nickname').value });
    S.nickname = r.nickname;
    S.handle = r.handle;
    $('set-nickname').value = r.nickname;
    $('set-handle-preview').textContent = r.handle;
    $('about-handle').textContent = r.handle;
    meChanged();
    toast(`별명을 저장했어요: ${r.handle}`);
  } catch (e) {
    toast(errText(e));
  }
}

function renderDiscover() {
  const m = S.discover.mode, mins = discoverMins();
  $('set-discover').value = m;
  $('set-discover-note').textContent = m === 'ten-minutes' ? `${mins}분 남음` : m === 'while-open' ? 'P2PS를 끄면 꺼져요' : '꺼 둬도 다른 PC는 찾을 수 있어요';
}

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
  renderDevices();
});

on('trust:revoked', (handle) => toast(`${handle}이(가) 신뢰하는 기기에서 이 PC를 뺐어요.`, 6000));

// ───────────── 설정 저장 (v0.4.0: 신뢰 기본 기간·트레이·알림·전송 방식·메인 화면) ─────────────

const CC_LABEL = { cubic: 'CUBIC', bbr3: 'BBR3', 'new-reno': 'NewReno' };
const NET_LABEL = { normal: '보통', 'relay-only': '중계 서버만', 'local-only': '같은 네트워크만' };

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

// ───────────── 버튼 ─────────────

function wireSettings() {
  $('settings-close').addEventListener('click', () => Stage.shut());
  $('settings-x').addEventListener('click', () => Stage.shut());
  wirePrefs();
  wireBench();
  for (const t of document.querySelectorAll('#old-settings .tab')) t.addEventListener('click', () => showTab(t.dataset.tab));
  $('set-discover').addEventListener('change', () => setDiscoverMode($('set-discover').value));
  // 신뢰하는 기기
  $('trust-add').addEventListener('click', () => openTrustAdd());
  $('ta-close').addEventListener('click', closeTrustAdd);
  $('ta-cancel').addEventListener('click', closeTrustAdd);
  $('ta-hide').addEventListener('click', closeTrustAdd);
  $('ta-input').addEventListener('input', () => { S.taSel = null; $('ta-error').hidden = true; renderSuggest(); });
  $('ta-input').addEventListener('keydown', (e) => { if (e.key === 'Enter') { e.preventDefault(); if (!$('ta-send').disabled) sendTrust(); } });
  $('ta-send').addEventListener('click', sendTrust);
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
}
