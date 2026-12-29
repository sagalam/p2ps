'use strict';
// 창(대화상자) 하나로 모두 처리한다 (시안 §4.12): 확인 창 · 신뢰 티켓 · 기기 추가 · 신뢰 신청 · 전송 중 닫기 · 튜토리얼.
// 처음 초점은 [취소], Esc = 취소, 초점은 창 안에서만 돌고, 바깥을 눌러도 닫히지 않는다.

const TOUR = [
  ['보내기', '파일을 창에 끌어다 놓고 받는 PC를 고르세요'],
  ['받기', '받은 티켓을 붙여 넣으면 돼요', "'주변에 이 PC 보이기'를 켜면 티켓도 필요 없어요"],
  ['확인 코드', '두 PC에 같은 코드가 보이는지 확인하세요', '코드가 다르면 받지 마세요'],
  ['신뢰하는 기기', '자주 쓰는 PC는 등록해 두세요', '다음부터 티켓 없이 바로 보내요'],
];

/** 튜토리얼 한 장의 움직임. `x`는 0→1로 한 번 간다. 움직임을 껐으면 늘 1(끝 모습). */
function scene(n, x) {
  const at = (a, b, ease = inOut) => ease(clamp((x - a) / (b - a))), pop = (a) => { const p = clamp((x - a) / 0.14); return r2(p >= 1 ? 1 : out(p) * (1 + 0.18 * Math.sin(p * Math.PI))); };
  const digits = (from) => '821289'.split('').map((d, i) => (x >= from + i * 0.07 ? d : '·')), code = (from) => { const d = digits(from); return `${d.slice(0, 3).join('')} ${d.slice(3).join('')}`; };
  const line = { 1: at(0.32, 0.72), 2: at(0.52, 0.86), 3: at(0, 0.2), 4: at(0.02, 0.4) }[n];
  return {
    dash: `${r2(line * 100)} 200`, o: line > 0.005 ? 1 : 0,
    // 보내기: 파일이 위에서 동그라미로 들어가고, 선이 이어지고, 받는 PC가 물든다
    fy: r2(-46 * (1 - at(0, 0.24, out))), fo: r2(at(0, 0.12)), ring: r2(at(0.18, 0.3, out)), full: r2(at(0.7, 0.84, out)), chk: pop(0.82),
    // 받기: 티켓이 칸에 들어가고, 버튼이 눌리고, 이어진다
    ty: r2(-34 * (1 - at(0.02, 0.26, out))), to: r2(at(0.02, 0.18)), press: r2(1 - 0.12 * Math.sin(clamp((x - 0.36) / 0.14) * Math.PI)), got: r2(at(0.84, 0.96, out)), ay: r2(-3 * (1 - at(0.84, 0.98, out))),
    // 확인 코드: 두 PC에 같은 숫자가 하나씩 나타나고, 같다는 표시가 뜬다
    code: code(0.18), eq: pop(0.72),
    // 신뢰하는 기기: 선이 이어지고, 방패가 나타나고, 체크가 그려진다
    sh: pop(0.42), tick: `${r2(at(0.6, 0.84) * 100)} 200`, tickO: x > 0.6 ? 1 : 0,
  };
}

const Dialog = {
  now: null,        // {kind, …}
  under: [],        // 신청이 와서 잠시 덮인 창
  back: null,       // 닫은 뒤 초점이 돌아갈 곳

  /** 창을 연다. 열려 있던 창은 새 창으로 바뀐다. `over`면 덮었다가 닫으면 다시 보인다. */
  ask(kind, x, over) {
    const had = !!this.now;
    if (had && over) this.under.push(this.now);
    if (!had) this.back = document.activeElement;
    this.closing = false;
    this.now = { kind, value: '', ...x };
    Settings.open = null;
    if (had) Stage.put({ md: 1 }); else { Stage.put({ md: 0 }); Stage.to('md', 1, 160); }
    if (/^tour/.test(kind)) { const from = had && /^tour/.test(this.was || '') ? Number(this.was[4]) : 0; this.side = from ? Math.sign(Number(kind[4]) - from) : 0; Stage.put({ tr: 0, tp: from ? 0 : 1 }); Stage.to('tp', 1, 260); Stage.to('tr', 1, 2100, from ? 220 : 160, linear); }
    this.was = kind;
    this.focus();
    Stage.run();
  },
  focus() { requestAnimationFrame(() => requestAnimationFrame(() => { const box = View.refs.dialog, el = box && (box.querySelector('input') || box.querySelector('[data-first]') || box.querySelector('button')); if (el && this.now) el.focus({ preventScroll: true }); })); },
  close() {
    if (this.under.length) { this.now = this.under.pop(); this.focus(); Stage.run(); return; }
    if (!this.now || this.closing) return;
    this.closing = true;
    Stage.to('md', 0, 120);
    if (this.back && this.back.isConnected) this.back.focus({ preventScroll: true });
    this.back = null;
  },
  /** 파일이 바로 들어오면 하던 창을 치운다. 답을 기다리는 신뢰 신청은 남긴다. */
  clear() { this.under = []; if (this.now && this.now.kind !== 'asked') this.close(); },
  is(kind) { return !!this.now && !this.closing && this.now.kind === kind; },
  esc() { const v = this.make(Stage.theme(true)); if (v) (v.esc || (() => this.close()))(); },
  tab(e) {
    const all = [...View.refs.dialog.querySelectorAll('button:not([tabindex="-1"]), input')];
    if (!all.length) return;
    const i = all.indexOf(document.activeElement), next = e.shiftKey ? (i <= 0 ? all.length - 1 : i - 1) : i < 0 || i === all.length - 1 ? 0 : i + 1;
    e.preventDefault();
    all[next].focus();
  },

  // ───────────── 신뢰 티켓 · 신청 ─────────────

  /** [신뢰 티켓 만들기]. 아직 살아 있는 티켓이 있으면 그것을 다시 보인다. */
  async ticket(fresh) {
    try {
      const t = (!fresh && (await invoke('trust_ticket_mine'))) || (await invoke('trust_ticket_new'));
      this.ask('mk', { ticket: t.ticket, end: Date.now() + t.remaining * 1000 });
      clearInterval(this.clock);
      this.clock = setInterval(() => { if (this.is('mk')) Stage.run(); else clearInterval(this.clock); }, 1000);
    } catch (e) { toast(errText(e), 6000); }
  },
  add() { this.ask('add', { list: [], pick: null, note: '' }); this.find(''); },
  /** 입력칸 하나로 신뢰 티켓 · 이름 · 이름@코드 · 기기 ID를 다 받는다. */
  async find(text) {
    const m = this.now, q = text.trim();
    Object.assign(m, { value: text, list: [], pick: null, note: '', ticket: null });
    if (!q) m.note = '처음 보는 기기는 신뢰 티켓이 필요해요';
    else if (q.includes('p2pstrust') || q.includes('endpoint')) {
      try {
        const p = await invoke('trust_ticket_read', { text: q });
        if (this.now !== m || m.value !== text) return;
        if (p.expired) m.note = '지난 신뢰 티켓이에요. 새로 받아 주세요.';
        else Object.assign(m, { list: [{ id: p.id, name: p.name, from: '신뢰 티켓의 기기' }], pick: p.id, ticket: q });
      } catch (e) { if (this.now === m && m.value === text) m.note = errText(e); }
    } else {
      m.list = matchCandidates(q).slice(0, 3);
      if (m.list.length === 1) m.pick = m.list[0].id;
      else if (!m.list.length) m.note = '찾는 기기가 없어요. 상대에게 신뢰 티켓을 받으세요.';
    }
    Stage.run();
  },
  /** 신청을 보내고 기다린다. 창을 닫아도 신청은 그대로이고 결과는 알림으로. */
  async request(peer, ticket) {
    if (S.trustWait) { toast('먼저 보낸 신청의 답을 기다리고 있어요'); return; }
    S.trustWait = true;
    const m = { peer: nameOf(peer.name), code: '··· ···', fail: '' };
    this.ask('sent', m);
    const open = this.now;
    try {
      const r = await invoke('trust_request', { peer: peer.id, name: peer.name || null, ticket: ticket || null });
      if (r.accepted) { if (this.now === open) this.close(); toast('등록했어요'); } else this.failed(open, r.message);
    } catch (e) { this.failed(open, errText(e)); } finally { S.trustWait = false; Stage.run(); }
  },
  failed(open, text) { if (this.now === open && !this.closing) { open.fail = text; Stage.run(); } else toast(text, 6000); },

  // ───────────── 그리기 ─────────────

  make(t) {
    const m = this.now;
    if (!m) return null;
    const line = (text, strong) => ({ text, fg: strong ? t.text : t.muted });
    const b = (label, go, look, x) => ({ label, go: () => { if (!(x && x.off)) go(); }, cls: `b h38 ${look || 'line'}`, off: false, first: null, id: null, ...x });
    const no = (label, go) => b(label || '취소', go || (() => this.close()), 'line', { first: true });
    const yes = (f) => () => { this.close(); f(); };
    const kv = (k, v) => ({ k, v });
    const who = m.who || '이 기기가';
    switch (m.kind) {
      case 'clearOk': case 'clearBad': {
        const ok = m.kind === 'clearOk';
        return { title: `${ok ? '성공' : '실패'} 기록을 모두 지울까요?`, lines: [line('받은 파일은 지우지 않아요')], buttons: [no(), b('지우기', yes(async () => setRecords(await invoke('clear_records', { which: ok ? 'ok' : 'fail' }))), 'red')] };
      }
      case 'clearAll': return { title: '최근 전송 기록을 모두 지울까요?', lines: [line([S.recordsOk.length && `성공 ${S.recordsOk.length}개`, S.recordsFail.length && `실패 ${S.recordsFail.length}개`].filter(Boolean).join(' · '), true), line('받은 파일은 지우지 않아요')], buttons: [no(), b('모두 지우기', yes(async () => setRecords(await invoke('clear_records', { which: 'all' }))), 'red', { id: 'clear-all' })] };
      case 'reset': return {
        title: '설정을 처음으로 되돌릴까요?', table: [kv('되돌림', '저장 위치, 테마와 색, 화면 움직임, 알림, 단축키, 시작할 때 켜기, 기본 기간, 개발자 옵션'), kv('그대로 둠', '이 PC 이름과 모습, 기록, 신뢰하는 기기, 받은 파일')],
        buttons: [no(), b('초기화', yes(async () => {
          try {
            const r = await invoke('reset_settings');
            Object.assign(S, { prefs: r.prefs, outDir: r.outDir });
            Stage.look = { ...r.prefs.look };
            S.hotkeyOk = await invoke('hotkey_pause', { pause: false });
            toast(r.restartNeeded ? '초기화했어요. 연결 방식은 다시 시작하면 돌아와요.' : '초기화했어요');
          } catch (e) { toast(errText(e), 6000); }
          Stage.run();
        }), 'red')],
      };
      case 'resetAll': return {
        title: 'P2PS를 처음 상태로 되돌릴까요?', table: [kv('지움', '모든 설정, 이 PC 이름과 모습, 기록, 신뢰하는 기기, 로그'), kv('그대로 둠', m.key ? '받은 파일' : '받은 파일, 기기 키')],
        check: { text: '기기 키도 새로 만들기', on: !!m.key, bd: m.key ? t.btn : t.edge, bg: m.key ? t.btn : 'transparent', go: () => (m.key ? this.ask('resetAll') : this.ask('newKey')) },
        buttons: [no(), b('완전 초기화', () => { if (m.busy) return; m.busy = true; invoke('reset_all', { newKey: !!m.key }).catch((e) => { this.close(); toast(errText(e), 7000); }); }, 'red')],
      };
      case 'newKey': return { title: '기기 키를 새로 만들까요?', lines: [line('이 PC가 다른 기기가 돼요.', true), line('다른 PC의 신뢰하는 기기에서 이 PC를 다시 등록해야 해요.')], esc: () => this.ask('resetAll'), buttons: [no('취소', () => this.ask('resetAll')), b('새로 만들기', () => this.ask('resetAll', { key: true }), 'red')] };
      case 'auto': return { title: '묻지 않고 바로 받을까요?', lines: [line(`${who} 언제든 묻지 않고 파일을 보낼 수 있어요. 내 PC에만 쓰세요.`, true)], buttons: [no(), b('바로 받기', yes(m.yes), 'red')] };
      case 'forever': return { title: '기간 없이 신뢰할까요?', lines: [line(`해제할 때까지 ${who} 티켓 없이 보낼 수 있어요.`, true)], buttons: [no(), b('무제한으로', yes(m.yes), 'red')] };
      case 'both': return { hard: true, title: '기간 없이 바로 받을까요?', lines: [line(`해제할 때까지 ${who} 언제든 묻지 않고 파일을 보낼 수 있어요.`, true), line('내 PC에만 쓰세요.', true)], buttons: [no(), b('바로 받기', yes(m.yes), 'red')] };
      case 'quit': return { title: '전송 중이에요. 그만둘까요?', lines: [line(S.role === 'send' ? '상대 PC에 받다 만 파일은 지워져요' : '받다 만 파일은 지워져요')], esc: () => { this.close(); invoke('keep_open'); }, buttons: [no('계속하기', () => { this.close(); invoke('keep_open'); }), b('그만두기', yes(() => invoke('quit_app')), 'red')] };
      case 'mk': {
        const left = Math.max(0, Math.round((m.end - Date.now()) / 1000));
        return {
          title: '신뢰 티켓', lines: [line("등록할 PC의 '기기 추가'에 붙여 넣으세요")], tail: '공개된 곳에 올리지 마세요', ticket: left ? `${m.ticket.slice(0, 16)}…${m.ticket.slice(-4)}` : '지난 티켓이에요',
          copyText: !left ? '새로 만들기' : m.copied ? '복사했어요' : '복사', copy: async () => { if (!left) { this.ticket(true); return; } if (await copyText(m.ticket)) { m.copied = true; Stage.run(); setTimeout(() => { m.copied = false; Stage.run(); }, 1800); } },
          left: left ? `${Math.floor(left / 60)}:${String(left % 60).padStart(2, '0')} 남음 · 한 번만 쓸 수 있어요` : '10분이 지났어요', buttons: [no('닫기')],
        };
      }
      case 'add': {
        const pick = m.list.find((c) => c.id === m.pick), go = () => { if (pick) this.request(pick, m.ticket); };
        return {
          title: '기기 추가', input: { value: m.value, type: (e) => this.find(e.target.value), key: (e) => { if (e.key === 'Enter' && !e.isComposing) go(); } }, note: m.note,
          cands: m.list.map((c) => { const on = c.id === m.pick; return { id: c.id, name: nameOf(c.name), code: c.id.slice(0, 6), from: c.from, icon: iconOf(faceOf(c.id).kind), on, ring: on ? t.blue : t.inline, go: () => { m.pick = c.id; Stage.run(); } }; }),
          buttons: [no(), b('신청', go, 'send', { off: !pick, id: 'ta-send' })],
        };
      }
      case 'sent': return { title: `${m.peer}에 신청했어요`, code: m.fail ? '' : m.code, warn: '상대에게도 같은 코드가 보여야 해요', lines: [line(m.fail || '상대가 수락하면 등록돼요. 이 창은 닫아도 돼요.', !!m.fail)], buttons: [no('닫기')] };
      case 'asked': {
        const d = S.prefs.trustDays, answer = (ok) => () => { invoke('trust_answer', { rid: m.rid, yes: ok }); this.close(); if (ok) toast('등록했어요'); };
        return { title: `${m.peer} 신뢰 신청`, badge: m.via ? '내가 만든 신뢰 티켓으로 온 신청이에요' : '', code: m.code, warn: '상대와 코드가 같으면 수락, 다르면 거절하세요', lines: [line(`${d === 0 ? '기간 없이' : `${d}일 동안`} 서로 티켓 없이 보내요`)], esc: answer(false), buttons: [b('거절', answer(false), 'line', { first: true, id: 'ti-no' }), b('수락', answer(true), 'send', { id: 'ti-yes' })] };
      }
      default: {
        const n = Number(m.kind[4]), done = () => { this.close(); if (!S.tourSeen) { S.tourSeen = true; invoke('tutorial_done'); } }, step = (k) => () => this.ask(`tour${k}`);
        return { tour: { n, t1: n === 1, t2: n === 2, t3: n === 3, t4: n === 4, label: `4장 가운데 ${n}번째`, dots: [1, 2, 3, 4].map((k) => ({ bg: k === n ? t.blue : t.line, w: k === n ? 18 : 7 })), skip: n < 4 ? done : null, x: r2(28 * this.side * (1 - out(clamp(Stage.k.tp)))), so: r2(Stage.k.tp), ...scene(n, Stage.k.tr) }, title: TOUR[n - 1][0], lines: TOUR[n - 1].slice(1).map((q, i) => line(q, !i)), esc: done, buttons: [...(n > 1 ? [b('이전', step(n - 1))] : []), n < 4 ? b('다음', step(n + 1), 'send', { first: true, id: 'tour-next' }) : b('시작', done, 'send', { first: true, id: 'tour-end' })] };
      }
    }
  },
  values(t) {
    const md = Stage.k.md;
    if (this.closing && md <= 0) { this.now = null; this.closing = false; }
    const v = this.make(t);
    if (!v || md <= 0.005) return { dlg: null };
    const lines = [...(v.lines || []), ...(v.tail ? [{ text: v.tail, fg: t.muted }] : [])];
    return { dlg: { table: [], cands: [], badge: '', code: '', note: '', input: null, ticket: '', check: null, tour: null, ...v, lines: lines.map((x, i) => ({ ...x, i })), plain: !v.tour, align: v.tour ? 'center' : 'left', w: Math.min(v.tour ? 480 : 440, Stage.L.w - (Mini.on ? 24 : 48)), bd: v.hard ? t.red : t.line, o: r2(md), y: r2(6 * (1 - md)), scrim: Stage.dark ? 'rgba(6, 7, 10, 0.62)' : 'rgba(24, 28, 38, 0.34)', pc: DESKTOP, lap: LAPTOP } };
  },
};

// ───────────── 신뢰하는 기기 ─────────────

/** 신청할 수 있는 기기: 주변 기기 + 최근에 주고받은 데스크톱 앱 + 신뢰 목록. */
function trustCandidates() {
  const map = new Map();
  for (const d of S.nearby) map.set(d.id, { id: d.id, name: d.name, from: '주변에 있음' });
  for (const r of allRecords()) if (!r.legacy && r.peer && peerAppKind(r.peer.app) !== 'cli' && !map.has(r.peer.id)) map.set(r.peer.id, { id: r.peer.id, name: r.peer.name || '', from: '최근 전송' });
  for (const t of S.trusted) if (!map.has(t.id)) map.set(t.id, { id: t.id, name: t.name, from: '신뢰하는 기기' });
  map.delete(S.deviceFull);
  return [...map.values()];
}

function matchCandidates(q) {
  const all = trustCandidates();
  if (/^[0-9a-f]{64}$/i.test(q)) { const id = q.toLowerCase(); return [all.find((c) => c.id === id) || { id, name: '', from: '기기 ID' }]; }
  let name = q, pre = '';
  const at = q.lastIndexOf('@');
  if (at >= 0) { name = q.slice(0, at).trim(); pre = q.slice(at + 1).trim().toLowerCase(); }
  const ln = name.toLowerCase();
  return all.filter((c) => {
    if (pre && !c.id.startsWith(pre)) return false;
    if (!ln) return !!pre;
    return nameOf(c.name).toLowerCase().includes(ln) || (!pre && ln.length >= 3 && /^[0-9a-f]+$/.test(ln) && c.id.startsWith(ln));
  });
}

on('trust:pending', (p) => { if (Dialog.now && Dialog.now.kind === 'sent') { Dialog.now.code = p.code; Stage.run(); } });
on('trust:incoming', (p) => Dialog.ask('asked', { rid: p.rid, peer: nameOf(p.handle.replace(/@[^@]*$/, '')), code: p.code, via: p.viaTicket }, !Dialog.is('mk') || !p.viaTicket));
on('trust:incoming-gone', (rid) => {
  Dialog.under = Dialog.under.filter((m) => m.rid !== rid);
  if (Dialog.is('asked') && Dialog.now.rid === rid) { Dialog.close(); toast('신뢰 신청이 끝났어요'); }
});
on('trust:changed', (list) => { S.trusted = list || []; renderDevices(); });
on('trust:revoked', (handle) => toast(`${nameOf(handle.replace(/@[^@]*$/, ''))}에서 이 PC를 해제했어요`, 6000));
