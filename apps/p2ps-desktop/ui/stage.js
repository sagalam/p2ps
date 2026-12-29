'use strict';
// 보내기·받기 무대 (v0.7.0). 시안(P2PS-ui-mockup-v1 §4.6~§4.13)의 자리 계산과 움직임을 그대로 옮겼다.
// 여기서는 그리기만 한다. 파일·연결·전송은 app.js가 맡고, 누른 일은 Stage.on.…으로 넘긴다.
//
// 화면 이름(view)
//   보내기: send 첫 화면 · drag 끌어 오는 중 · pick PC 고르기 · code 확인 코드(주변 PC로) · ask 확인 코드(티켓으로 옴)
//           moving 보내는 중 · done 완료 · fail 실패 · declined 안 받음
//   받기:   recv 첫 화면 · ticket 티켓 칸 · await 보내는 PC의 허용 기다림 · offer 받을지 고르기
//           rmoving 받는 중 · rdone 완료 · rfail 실패 · rpart 일부 손상 · denied 거절당함

const THEMES = {
  light: { bg: '#FAFAFB', soft: '#F0F1F4', line: '#DDE0E6', inline: '#8C95A3', edge: '#747D8B', text: '#1D2027', muted: '#5B6270', blue: '#4A6FB5', teal: '#1F7F78', hot: '#E1E9F6', rhot: '#DDEFEC', btn: '#3B5583', btnfg: '#FFFFFF', rbtn: '#2C6662', rbtnfg: '#FFFFFF', logo: '#1B2A4A', node: '#12A69E', red: '#B5403A', amber: '#8F5F08' },
  dark: { bg: '#15171C', soft: '#1E2127', line: '#30343D', inline: '#6A7282', edge: '#5E6674', text: '#D9DCE2', muted: '#959CA9', blue: '#7F9CD0', teal: '#58ADA5', hot: '#212C42', rhot: '#1A3130', btn: '#33466A', btnfg: '#E3E9F5', rbtn: '#28524F', rbtnfg: '#DDEEEC', logo: '#D9DCE2', node: '#58ADA5', red: '#E08A80', amber: '#D9AC5C' },
};
/** PC 그림 (v0.7.1 기기 프로필). 글자는 Rust의 profile::Icon과 같다. */
const ICONS = {
  laptop: 'M5 5.5h14v9.5H5zM2.5 18.5h19',
  desktop: 'M3 5h18v11H3zM12 16v4M8 20h8',
  tower: 'M2.5 6.5h11.5v8.5H2.5zM8.3 15v3.5M5.3 18.5h6M17 4.5h4.5v14H17zM19.2 7.5v.01M18.8 15.5h.9',
  tablet: 'M6 3h12v18H6zM11 18.2h2',
  server: 'M4 4.5h16v6.5H4zM4 13h16v6.5H4zM7.5 7.8v.01M7.5 16.3v.01M12 7.8h4.5M12 16.3h4.5',
};
const DESKTOP = ICONS.desktop, LAPTOP = ICONS.laptop;
const iconOf = (kind) => ICONS[kind] || DESKTOP;
/** 색 짝 [보내는 쪽, 받는 쪽] (prefs.look.colors). */
const PAIRS = { default: null, 'violet-pink': ['#8B78C6', '#C07A9C'], 'green-yellow': ['#6FA877', '#BFA35A'], 'orange-sky': ['#C98B5E', '#6FA3C4'] };

const lerp = (a, b, k) => a + (b - a) * k;
const clamp = (x, a = 0, b = 1) => Math.min(b, Math.max(a, x));
const r2 = (x) => Math.round(x * 100) / 100;
const inOut = (k) => (k < 0.5 ? 4 * k * k * k : 1 - Math.pow(-2 * k + 2, 3) / 2);
const out = (k) => 1 - Math.pow(1 - k, 3);
const linear = (x) => x;
const fall = (x) => x * x;
const damp = (x) => 2.1 * Math.exp(-4.2 * x) * Math.sin(x * Math.PI * 2.2);

/** 압축해서 회선보다 빠르게 가고 있는지 (체감, 회선 바이트/초). */
const squeezed = (speed, wire) => wire > 0 && speed > wire * 1.05;

// ───────────── 색 ─────────────

const hex = (s) => [1, 3, 5].map((i) => parseInt(s.slice(i, i + 2), 16));
const mix = (a, b, k) => { const x = hex(a), y = hex(b); return `rgb(${x.map((v, i) => Math.round(lerp(v, y[i], k))).join(', ')})`; };
const hexmix = (a, b, k) => { const x = hex(a), y = hex(b); return `#${x.map((v, i) => Math.round(lerp(v, y[i], k)).toString(16).padStart(2, '0')).join('')}`; };
const lum = (c) => hex(c).map((v) => v / 255).map((x) => (x <= 0.03928 ? x / 12.92 : Math.pow((x + 0.055) / 1.055, 2.4))).reduce((q, x, i) => q + x * [0.2126, 0.7152, 0.0722][i], 0);
const contrast = (a, b) => { const x = lum(a), y = lum(b); return (Math.max(x, y) + 0.05) / (Math.min(x, y) + 0.05); };
/** `c`를 배경과의 대비가 `min` 이상이 될 때까지 밝히거나 어둡게 한다. */
const fit = (c, bg, min) => { const to = lum(bg) < 0.2 ? '#ffffff' : '#000000'; let x = c; for (let i = 1; i <= 20 && contrast(x, bg) < min; i++) x = hexmix(c, to, i / 20); return x; };
/** 두 색이 눈에 띄게 다른지. */
const apart = (a, b) => { const x = hex(a), y = hex(b); return Math.hypot(...x.map((v, i) => v - y[i])) > 30; };
/** 배경 위의 선·글자로 쓸 수 있게 맞춘 색. */
const onBg = (c, bg) => fit(c, bg, lum(bg) < 0.2 ? 6 : 4.6);
/** 색 짝을 테마에 입힌다: 글자·선은 배경과 6:1(어두운) · 4.6:1(밝은), 버튼은 흰 글자가 읽히게. */
function dress(t, pair) {
  if (!pair) return t;
  const dark = lum(t.bg) < 0.2, [a, b] = pair.map((c) => fit(c, t.bg, dark ? 6 : 4.6));
  const button = (c) => (dark ? fit(hexmix(t.bg, c, 0.36), '#ffffff', 7.5) : fit(c, '#ffffff', 6));
  // 채움은 배경에 옅게 섞은 색
  return { ...t, blue: a, teal: b, hot: hexmix(t.bg, a, dark ? 0.17 : 0.14), rhot: hexmix(t.bg, b, dark ? 0.17 : 0.14), btn: button(a), rbtn: button(b) };
}

// ───────────── 자리 ─────────────

const TOP = 253, ROW = 62;   // 고를 PC 목록: 첫 줄의 y, 한 줄 높이. 늘 홀수 줄이 보인다
const SPREAD = 112;          // PC가 적을 때 줄 사이가 벌어지는 한계
const SMID = 121;            // 고른 PC의 y

/** 창 크기에 맞춘 자리 (§4.11 가). 무대는 760~1000 × 580~700 안에서 늘고 줄고, 창이 더 크면 가운데에 그대로. */
function place(w, h) {
  const cw = clamp(w, 760, 1000), ch = clamp(h, 580, 700), c = (cw - 760) / 240, cx = cw / 2, mid = ch / 2, z = (a, b) => Math.round(lerp(a, b, c));
  const vis = ch >= 676 ? 5 : 3, a = z(125, 165), b = cw - a, r = cw - z(40, 70), lx = z(330, 490), bottom = TOP + vis * ROW, ox = Math.round((w - cw) / 2), oy = Math.round((h - ch) / 2);
  return {
    w, h, cw, ch, ox, oy, c, cx, mid, vis, a, b, r, mr: cw - r, lx, lw: r - lx, bottom, moreY: bottom - 27, ticket: bottom + 25, bar: r + 14, sb: z(92, 118),
    home: mid - 38, homeT: mid + 36, hx: cx - 200, big: mid - 62, small: mid + 16, name: mid + 54, dotY: mid - 44, al: a - 95, bl: b - 95, mw: z(400, 480), dotIn: mid - 26,
    recW: z(600, 640), recE: Math.round((h - 52) / 2 - 90), mx: cx - z(400, 480) / 2, chkX: b + 18, chkY: mid + 18, hint: mid + 36, under: mid + 118, vx: cx - 230, visY: mid + 190, box: z(300, 330),
    navX: ox + z(20, 96), paneX: ox + z(196, 284), paneW: z(540, 580), dropY: Math.round(h / 2) - 28,
  };
}

const SENDING = ['moving', 'done', 'code', 'ask', 'fail', 'declined'];
const GOT = ['rmoving', 'rdone', 'rfail', 'rpart', 'denied'];
const RECV = ['recv', 'ticket', 'await', 'offer', ...GOT];
/** 이 화면에서는 시계·톱니를 열 수 없다. */
const STUCK = ['moving', 'await', 'offer', 'rmoving', 'code', 'ask'];

const NONE = { title: '', why: '', todo: '', at: 0.5, line: 'dash' };

/** 업로드·다운로드 아이콘의 화살표. sw 0 = 위(보내기), 1 = 아래(받기). */
function arrow(sw, dy) {
  const a = Math.PI * sw, c = Math.cos(a), n = Math.sin(a);
  const P = (x, y) => `${r2(12 + (x - 12) * c - (y - 9.75) * n)} ${r2(9.75 + dy + (x - 12) * n + (y - 9.75) * c)}`;
  return `M${P(12, 15.5)}L${P(12, 4)}M${P(7, 9)}L${P(12, 4)}L${P(17, 9)}`;
}
/** 화살표가 날아가고(앞 55%) 받침이 다른 그림이 된다(뒤 78%). */
function morph(u) {
  const fly = clamp(u / 0.55), k = inOut(clamp((u - 0.22) / 0.78));
  const P = (x0, y0, x1, y1) => `${r2(lerp(x0, x1, k))} ${r2(lerp(y0, y1, k))}`;
  return { fly, k, P, fade: r2(1 - clamp((fly - 0.55) / 0.45)) };
}
/** 업로드 → (파일 고르기 창이 열려 있는 동안) 폴더 → 파일. `d`는 폴더가 된 정도, `u`는 파일이 된 정도. */
function upGlyph(u, sw, d) {
  const { k, fly } = morph(u), f = morph(d), up = Math.max(fly, f.fly);
  // 받침 · 폴더 · 파일의 같은 차례 꼭짓점
  const P = [[4, 15, 9, 6, 14, 3], [4, 15, 4, 6, 6, 3], [4, 20, 4, 19, 6, 21], [20, 20, 20, 19, 18, 21], [20, 15, 20, 8.5, 18, 7], [20, 15, 11, 8.5, 14, 3]].map((p) => `${r2(lerp(lerp(p[0], p[2], f.k), p[4], k))} ${r2(lerp(lerp(p[1], p[3], f.k), p[5], k))}`);
  return { upBox: `M${P.join('L')}`, upLid: `M${P[5]}L${P[0]}`, upLidO: r2(clamp((f.k - 0.6) * 2.5)), upFold: r2(clamp((k - 0.8) * 5)), upArrow: arrow(sw, -17 * up * up), upFly: r2(1 - clamp((up - 0.55) / 0.45)) };
}
function downGlyph(u, sw, kind) {
  const { fly, k, P, fade } = morph(u), dnArrow = arrow(sw, 17 * fly * fly);
  // 노트북·모니터는 받침에서 바로 자라고, 다른 그림은 모니터를 거쳐 겹쳐 바뀐다
  const other = kind !== 'laptop' && kind !== 'desktop', swap = other ? clamp((k - 0.6) / 0.4) : 0, late = { dnO: r2(1 - swap), dnIcon: iconOf(kind), dnIconO: r2(swap) };
  if (kind === 'laptop') return { ...late, dnBox: `M${P(4, 15, 12, 5.5)}L${P(4, 15, 5, 5.5)}L${P(4, 20, 5, 15)}L${P(20, 20, 19, 15)}L${P(20, 15, 19, 5.5)}L${P(20, 15, 12, 5.5)}`, dnBase: `M${P(4, 20, 2.5, 18.5)}L${P(20, 20, 21.5, 18.5)}`, dnArrow, dnFly: fade };
  // 모니터: 화면 + 받침대. 받침대는 받침의 가운데에서 자란다
  return { ...late, dnBox: `M${P(4, 15, 12, 5)}L${P(4, 15, 3, 5)}L${P(4, 20, 3, 16)}L${P(20, 20, 21, 16)}L${P(20, 15, 21, 5)}L${P(20, 15, 12, 5)}`, dnBase: `M${P(12, 20, 12, 16)}L${P(12, 20, 12, 20)}M${P(12, 20, 8, 20)}L${P(12, 20, 16, 20)}`, dnArrow, dnFly: fade };
}

const reduced = window.matchMedia('(prefers-reduced-motion: reduce)');

const Stage = {
  on: {},                 // app.js가 채운다 (누른 일)
  view: 'send',
  L: place(window.innerWidth, window.innerHeight),
  look: { colors: 'default', check: true, motion: 'line', animate: true },
  dark: false,
  me: { name: 'P2PS', kind: 'desktop', color: '' },
  jobs: {},
  devs: [], sel: null, q: '',
  at: 0, goal: 0,         // 목록이 밀린 정도(px)와 가려는 곳
  pct: 0, started: false, // 진행률, 진행 막대로 바뀌었는지
  speeds: [], drawn: 0, wire: { over: false, pin: false, x: null }, // 속도 표본 [진행률, 체감 바이트/초, 회선 바이트/초], 그래프에 그려진 진행률, 선 위의 마우스
  stats: [], busyEnd: false, // 그래프 아래의 숫자 네 칸 [굵은 글, 작은 글], 다 보내고 확인만 남음
  big: '', small: '', note: '',
  code: '··· ···',
  file: { name: '', sub: '' },
  drop: '',
  bad: NONE,
  // 보내기
  ticketText: '', copied: false, waiting: false, refused: false, help: false, phase: 0, askIn: false, was: 'send', tail: false, leave: false,
  // 받기
  ticket: '', auto: false, linking: false, slow: '', ticketErr: '', opening: true, away: false, tailR: false, wasR: 'recv', peerName: '', peerSub: '', peerIcon: DESKTOP, peerCode: '', peerColor: '',
  offer: { text: '', warn: '보내는 PC와 코드가 다르면 받지 마세요', block: '', place: '', renamed: false, auto: false, wait: '' },
  vis: { on: false, note: '' },
  // 위에 덮는 것
  panel: false, sheet: 'set', bar: null, first: false,
  // 움직이는 값(0~1). 뜻은 시안과 같다.
  //   보내기: hot 창 강조 · f 아이콘 채움 · u 업로드→파일 · p 가운데→왼쪽 · s 고른 PC 있음 · m 보내는 중으로 · cc 카드 · cl/cr 양쪽 선 · cb 테두리 · sh/kick 발사
  //   받기:   ru 다운로드→이 PC · q 가운데→오른쪽 · i 보내는 PC가 나타남 · r 칸 앞까지 · b 칸 테두리 · o 코드 카드 · a 받는 PC까지 · g 받는 중으로 · kb/kr 발사
  //   설정과 창: gr 탭 줄의 밑줄 · pv 미리보기 · kl 로고 · md 창 · tr 튜토리얼 한 장의 움직임 · tp 장이 넘어감
  //   보내는 중: gv 선이 속도 그래프가 됨 · tw 티켓 점선이 채워짐
  //   아이콘: fd 파일 고르기 창이 열려 폴더가 됨 · gt 톱니 · ct 시계 바늘
  //   같이:   sw 보내기↔받기 · j 자리 옮김 · st 설정·최근 전송 · pg 안의 화면 바뀜 · fo 첫 실행 안내
  k: { sw: 0, j: 0, fo: 1, st: 0, pg: 1, hot: 0, f: 0, u: 0, p: 0, s: 0, m: 0, cc: 0, cl: 0, cb: 0, cr: 0, sh: 1, kick: 0, ru: 0, q: 0, i: 0, r: 0, b: 0, o: 0, a: 0, g: 0, kb: 0, kr: 0, gr: 0, pv: 1, kl: 0, md: 0, tr: 1, tp: 1, fd: 0, gt: 0, ct: 0, gv: 0, tw: 0 },
  from: { x: 0, y: 0, z: 104 },

  // ───────────── 움직임 ─────────────

  still() { return !this.look.animate || reduced.matches || document.hidden; },
  shoot() { return this.look.motion === 'shot'; },
  to(name, end, ms, wait = 0, ease = out) {
    if (this.still()) { this.k[name] = end; delete this.jobs[name]; } else this.jobs[name] = { a: this.k[name], b: end, t: performance.now() + wait, ms, ease };
    this.run();
  },
  /** 맞은 자리에서 살짝 밀렸다 돌아옴 (발사). */
  bump(name, wait, ms = 560) { if (this.still()) return; this.jobs[name] = { damp: true, a: 0, b: 0, t: performance.now() + wait, ms }; this.run(); },
  put(values) { for (const [name, v] of Object.entries(values)) { this.k[name] = v; delete this.jobs[name]; } },
  /** 탭을 바꿀 때 하던 움직임을 멈춘다. 설정을 여닫는 움직임은 지우지 않는다 (지우면 반쯤 덮인 채 남는다, §4.11). */
  calm() { for (const name of Object.keys(this.jobs)) if (!['st', 'pg', 'fo', 'gr', 'pv', 'kl', 'md', 'tr', 'tp', 'gt', 'ct', 'gv', 'tw'].includes(name)) delete this.jobs[name]; },
  run() { if (this.raf) return; this.last = performance.now(); this.raf = requestAnimationFrame((t) => this.tick(t)); },
  tick(now) {
    this.raf = 0;
    const dt = clamp(now - this.last, 1, 50);
    this.last = now;
    let busy = false;
    this.glow();
    for (const [name, j] of Object.entries(this.jobs)) {
      const x = clamp((now - j.t) / j.ms);
      if (now >= j.t) this.k[name] = j.damp ? damp(x) : lerp(j.a, j.b, j.ease(x));
      if (x >= 1) { this.k[name] = j.b; delete this.jobs[name]; } else busy = true;
    }
    const quick = this.still() ? 1 : 1 - Math.exp(-dt / 85);
    const max = this.max();
    this.goal = clamp(this.goal, 0, max);
    if (!(this.drag && this.drag.on)) {
      const d = this.goal - this.at;
      if (Math.abs(d) < 0.3) { if (d) this.shift(this.goal); } else { this.shift(this.at + d * quick); busy = true; }
    }
    const shown = this.shown();
    for (const d of this.devs) {
      const y = this.target(d, shown), t = d === this.sel ? 1 : 0;
      if (y === null || d.y === null) d.y = y;
      else { const next = d.y + (y - d.y) * quick; if (Math.abs(y - next) < 0.3) d.y = y; else { d.y = next; busy = true; } }
      const nt = d.t + (t - d.t) * quick;
      if (Math.abs(t - nt) < 0.01) d.t = t; else { d.t = nt; busy = true; }
    }
    if (this.k.gv > 0) { const d = this.pct - this.drawn; if (Math.abs(d) < 0.05 || this.still()) this.drawn = this.pct; else { this.drawn += d * (1 - Math.exp(-dt / 170)); busy = true; } } else this.drawn = this.pct;
    if (this.k.fd && this.k.u >= 1 && !this.jobs.u) this.put({ fd: 0 });
    if (this.k.p === 0 && this.leave) { this.leave = false; this.clearPick(); }
    if (this.dropSel && this.k.m === 0) { this.dropSel = false; this.unpick(); this.to('s', 0, 220); }
    if (this.k.q === 0 && this.away && !this.jobs.q) this.blankRecv();
    if (this.k.st === 0 && !this.panel) this.sheetNow = null;
    if (this.ending && this.ready()) { const fn = this.ending; this.ending = null; fn(); busy = true; }
    this.paint();
    if (busy || Object.keys(this.jobs).length) this.run();
  },
  /** 저절로 켜지고 꺼지는 두 움직임: 티켓을 기다리는 점선(PC를 고르면 꺼짐), 선 위에 마우스를 올린 동안의 그래프. */
  glow() {
    const go = (name, on, up, down, ease) => { if (this[`_${name}`] === on) return; this[`_${name}`] = on; this.to(name, on, on ? up : down, 0, ease); };
    if (!this.graphable()) this.wire = { over: false, pin: false, x: null };
    go('tw', this.waitShown() ? 1 : 0, 850, 260, linear);
    go('gv', this.wire.over || this.wire.pin ? 1 : 0, 320, 260, inOut);
  },
  /** 티켓을 받은 PC를 기다리는 중이라고 보일지. 목록에서 PC를 고르면 그쪽으로 보낼 것이라 끈다 (티켓은 그대로 쓸 수 있다). */
  waitShown() { return this.waiting && !this.sel; },
  /** 선을 그래프로 바꿀 수 있는 화면: 주고받는 중과 완료. */
  graphable() {
    if (!this.started || Mini.on) return false;
    return this.recvSide() ? ['rmoving', 'rdone'].includes(this.view) && this.k.g >= 1 : ['moving', 'done'].includes(this.view) && this.k.m >= 1 && this.k.cc <= 0.01;
  },
  /** 전송이 그림보다 먼저 끝나면, 선이 다 이어진 다음에 완료를 보인다. */
  ready() { return this.recvSide() ? this.k.g >= 1 : this.k.m >= 1 && this.k.cc <= 0.01 && !this.jobs.cc; },
  after(ms, fn) { clearTimeout(this.next); if (this.still()) { this.next = 0; fn(); } else this.next = setTimeout(fn, ms); },
  show(view) { this.view = view; if (this.on.view) this.on.view(view); this.run(); },
  recvSide() { return RECV.includes(this.view); },
  stuck() { return STUCK.includes(this.view) || this.linking; },

  // ───────────── 고를 PC 목록 ─────────────

  /** 주변·신뢰하는 기기를 넣는다. 고르는 중에 새로 보인 기기는 맨 뒤에 붙인다 (누르려던 줄이 밀리지 않게). */
  setDevices(list) {
    const old = new Map(this.devs.map((d) => [d.id, d])), next = [];
    const add = (x) => {
      const d = old.get(x.id) || { id: x.id, y: null, t: 0 };
      old.delete(x.id);
      const [icon, fresh] = [iconOf(x.kind), d.y === null && d.t === 0];
      Object.assign(d, { name: x.name, code: x.code, sub: x.sub, icon, color: x.color || '', gone: false });
      next.push(d);
      return fresh;
    };
    const byId = new Map(list.map((x) => [x.id, x]));
    if (this.view === 'pick') for (const d of this.devs) { const x = byId.get(d.id); if (x) { add(x); byId.delete(d.id); } }
    for (const x of list) if (byId.has(x.id)) add(x);
    for (const d of old.values()) if (d === this.sel || d.temp) { d.gone = !d.temp; next.push(d); }
    this.devs = next;
    this.run();
  },
  none() { return !this.devs.some((d) => !d.temp); },
  shown() {
    const q = this.q.trim().toLowerCase();
    return this.devs.filter((d) => d !== this.sel && !d.gone && !d.temp && (!q || `${d.name} @${d.code}`.toLowerCase().includes(q)));
  },
  max() { return Math.max(0, (this.shown().length - this.L.vis) * ROW); },
  target(d, shown) {
    if (d === this.sel) return SMID;
    const row = shown.indexOf(d), n = shown.length, room = this.L.vis * ROW;
    if (row < 0) return null;
    // 다 보이는 만큼만 있으면 목록 자리에 고르게 퍼진다. 찾는 중에는 찾기 칸 바로 아래부터 촘촘히.
    if (n < this.L.vis && !this.q.trim()) { const gap = Math.min(room / n, SPREAD); return TOP + room / 2 + (row - (n - 1) / 2) * gap; }
    return TOP + ROW / 2 + row * ROW - this.at;
  },
  /** 멈출 때는 늘 한 대씩 맞춤. */
  snap(x) { return clamp(Math.round(x / ROW) * ROW, 0, this.max()); },
  shift(to) { const d = to - this.at; this.at = to; for (const x of this.devs) if (x !== this.sel && x.y !== null) x.y -= d; },
  settle() { const shown = this.shown(); for (const d of this.devs) { d.y = this.target(d, shown); d.t = d === this.sel ? 1 : 0; } },
  clearPick() { this.q = ''; this.unpick(); this.put({ s: 0, m: 0, cc: 0, cl: 0, cb: 0, cr: 0 }); this.waiting = this.refused = this.help = false; this.at = this.goal = 0; this.settle(); },
  unpick() { this.sel = null; this.devs = this.devs.filter((d) => !d.temp && !d.gone); },
  reveal(d) { if (d === this.sel) return; const row = this.shown().indexOf(d); if (row < 0) return; this.goal = this.snap(clamp(this.goal, (row + 1 - this.L.vis) * ROW, row * ROW)); this.run(); },
  /** 누르면 고르고, 고른 것을 누르면 내린다. 0.42초 안에 같은 자리를 두 번 누르면 바로 보낸다:
   *  첫 번째에 그 PC가 위로 올라가 두 번째는 다음 줄에 떨어지므로, 눌린 줄이 아니라 방금 고른 PC로 보낸다. */
  pick(d, e) {
    if (this.moved || this.view !== 'pick') return;
    const now = performance.now(), was = this.tap;
    this.tap = { t: now, x: e.clientX, y: e.clientY };
    if (this.sel && e.detail !== 0 && was && now - was.t < 420 && Math.hypot(was.x - e.clientX, was.y - e.clientY) < 8) { this.tap = null; this.on.send(); return; }
    this.toggle(d);
  },
  toggle(d) {
    const had = !!this.sel;
    this.sel = d === this.sel ? null : d;
    if (d.gone) this.devs = this.devs.filter((x) => x !== d || x === this.sel);
    if (this.sel && this.shoot()) { this.k.sh = 0; this.to('sh', 1, 150, 300, fall); this.bump('kick', 440); } else this.put({ sh: 1 });
    if (had !== !!this.sel) this.to('s', this.sel ? 1 : 0, 220, this.sel ? 120 : 0);
    this.run();
  },

  // ───────────── 보내기 흐름 ─────────────

  /** 파일을 골랐거나 놓았다 → PC 고르기. */
  toPick(file) {
    clearTimeout(this.next);
    this.file = file;
    this.ending = null;
    if (this.view === 'pick') { this.run(); return; }
    const home = this.view === 'send' || this.view === 'drag', filled = this.k.f > 0.9;
    this.calm();
    if (!home) { this.blankRecv(); this.put({ q: 0, sw: 0, p: 0, m: 0, f: 1, u: 1, hot: 0, j: 0 }); }
    this.leave = this.tail = false;
    this.view = 'pick';
    this.clearPick();
    if (home) { this.to('f', 1, 240); this.to('u', 1, 420, filled ? 0 : 140, linear); }
    this.to('hot', 0, 320);
    this.to('p', 1, home ? 680 : 520, home ? (filled ? 280 : 420) : 0, inOut);
    this.show('pick');
  },
  /** 파일 고르기 창이 열림 / 닫힘: 업로드(또는 파일) 아이콘이 폴더가 된다. 파일을 골랐으면 toPick이 폴더를 파일로 바꾼다. */
  browse(on) {
    if (on) {
      if (this.view === 'send') this.to('fd', 1, 380, 0, linear);
      if (this.view === 'pick' && !this.jobs.u) { this.k.fd = 1; this.to('u', 0, 300, 0, linear); }
    } else if (this.view === 'pick') { if (!this.jobs.u && this.k.u < 1) this.to('u', 1, 360, 0, linear); } else this.to('fd', 0, 320, 0, linear);
  },
  /** 첫 화면에서 파일을 끌어 옴 / 그냥 나감. */
  hover(on) {
    if (on && this.view === 'send' && !this.panel) { this.to('hot', 1, 180); this.to('f', 1, 260); this.show('drag'); }
    if (!on && this.view === 'drag') { this.to('hot', 0, 200); this.to('f', 0, 300); this.show('send'); }
  },
  /** 고른 PC로 보내기 시작. 신뢰하는 PC면 확인 코드 없이 바로. */
  send(trusted) {
    clearTimeout(this.next);
    this.calmPick();
    const late = this.k.m < 1 ? 460 : 0;
    Object.assign(this, { dropSel: false, pct: 0, started: false, askIn: false, phase: 0, ending: null, big: '0%', small: '연결하는 중', note: '' });
    this.peerSub = trusted ? '' : this.sel.known ? '' : '처음 보는 PC';
    this.put({ cc: 0, cl: 0, cb: 0, cr: 0, sh: 1, kick: 0 });
    this.put({ s: 1 });
    this.to('m', 1, 620, 0, inOut);
    if (trusted) { this.show('moving'); return; }
    this.code = '··· ···';
    this.to('cc', 1, 380, late, inOut);
    this.to('cl', 1, 420, late + 160, inOut);
    this.show('code');
  },
  calmPick() { for (const n of ['p', 'u', 'f', 'hot']) delete this.jobs[n]; this.put({ p: 1, u: 1, f: 1, hot: 0 }); this.leave = false; },
  /** 상대가 받기를 누름(또는 여기서 허용함): 테두리가 돌아 반대쪽까지 이어지고, 카드가 선으로 접힌다. */
  accept() {
    if (this.view !== 'ask' && this.view !== 'code') return;
    const ask = this.view === 'ask';
    this.to('cb', 1, 460, 0, inOut);
    this.to(ask ? 'cl' : 'cr', 1, 260, 420);
    this.to('cc', 0, 320, 860, inOut);
    this.askIn = ask;
    this.show('moving');
  },
  /** 티켓으로 연결이 옴. 아는 기기면 그 이름과 그림으로. */
  ask(peer, code) {
    this.panel = false;
    this.icons();
    this.to('st', 0, 220, 0, inOut);
    this.calmPick();
    this.unpick();
    const d = { id: 'ask', temp: true, name: peer.name, code: peer.code, sub: '', icon: iconOf(peer.kind), color: peer.color, y: SMID, t: 1 };
    this.devs.push(d);
    this.sel = d;
    Object.assign(this, { askIn: true, dropSel: false, pct: 0, started: false, code, peerSub: peer.known ? '' : '처음 보는 PC', ending: null, big: '0%', small: '받는 PC의 답을 기다리는 중', note: '' });
    this.put({ s: 1, cc: 0, cl: 0, cb: 0, cr: 0, sh: 1 });
    this.to('m', 1, 620, 0, inOut);
    this.to('cc', 1, 380, 460, inOut);
    this.to('cr', 1, 420, 620, inOut);
    this.to('cb', 0.5, 460, 1040, inOut); // 받는 쪽만 준비됨: 허용하면 나머지 절반이 찬다
    this.show('ask');
  },
  /** PC 고르기로 되돌아감. keep이면 고른 PC를 그대로 둔다. */
  back(keep) {
    clearTimeout(this.next);
    this.ending = null;
    this.dropSel = !keep;
    this.to('cc', 0, 180);
    this.to('m', 0, 480, 80, inOut);
    this.show('pick');
  },
  /** 보내기 첫 화면으로. */
  toSend() {
    clearTimeout(this.next);
    this.ending = null;
    if (this.recvSide()) {
      const c = this.spot();
      this.calm(); this.blankRecv(); this.put({ q: 0, ru: 0 }); this.unpick(); this.settle(); this.turn(0, c);
    }
    if (this.k.p > 0) { this.was = this.view; this.to('cc', 0, 160); }
    this.leave = this.k.p > 0;
    this.tail = this.pct >= 100;
    this.to('hot', 0, 200);
    this.to('p', 0, 520, 0, inOut);
    this.to('f', 0, 300, this.k.p > 0 ? 260 : 0);
    this.to('u', 0, 460, this.k.p > 0 ? 440 : 0, linear);
    this.show('send');
  },
  /** 보내기 끝: 완료 · 안 받음 · 실패. */
  sent(view, bad, texts) {
    if (this.view === 'code' || this.view === 'ask') { if (view === 'done') this.accept(); else { this.to('cc', 0, 180); this.put({ cb: 0 }); } }
    this.ending = () => { this.bad = bad || NONE; Object.assign(this, texts); if (view === 'done') { this.pct = 100; this.started = true; } this.show(view); };
    this.run();
  },

  // ───────────── 받기 흐름 ─────────────

  /** 동그라미가 지금 있는 자리. 탭을 바꾸면 여기서부터 가운데로 온다. */
  spot() {
    const { p, q } = this.k, L = this.L;
    return this.recvSide() ? { x: lerp(L.cx, L.b, q), y: lerp(L.home, L.mid, q), z: lerp(104, 88, q) } : { x: lerp(L.cx, L.a, p), y: lerp(L.home, L.mid, p), z: lerp(104, 88, p) };
  },
  turn(side, c) {
    this.from = c;
    this.k.j = Math.abs(c.x - this.L.cx) > 2 && !this.still() ? 1 : 0;
    if (this.k.j) this.to('j', 0, 440, 0, inOut);
    this.to('sw', side, 460, 0, inOut);
  },
  blankRecv() {
    this.put({ i: 0, r: 0, b: 0, o: 0, a: 0, g: 0, kb: 0, kr: 0 });
    Object.assign(this, { ticket: '', auto: false, linking: false, receiving: false, slow: '', ticketErr: '', started: false, away: false, pct: this.recvSide() ? 0 : this.pct });
  },
  /** 받기 첫 화면. 받기 쪽에서 돌아오면 이 PC가 가운데로 와서 다시 다운로드 아이콘이 된다. */
  toRecv() {
    clearTimeout(this.next);
    this.ending = null;
    const here = this.recvSide(), back = here && this.k.q > 0 && !this.still(), c = this.spot(), sw = this.jobs.sw;
    this.opening = this.leave = false;
    this.tailR = this.view === 'rdone';
    this.wasR = this.view;
    this.linking = false;
    this.calm();
    if (back) { this.away = true; this.to('q', 0, 560, 0, inOut); this.to('ru', 0, 460, 360, linear); } else {
      if (!here) { this.leave = false; this.put({ hot: 0, f: 0, u: 0, p: 0 }); this.clearPick(); }
      this.view = 'recv';
      this.blankRecv();
      this.put({ q: 0, ru: 0 });
      if (!here) this.turn(1, c); else if (sw) this.jobs.sw = sw;
    }
    this.show('recv');
  },
  /** 다운로드 아이콘을 누름: 화살표가 내려가고, 남은 받침이 이 PC가 되어 오른쪽으로 간다. 도착할 때쯤 복사해 둔 티켓이 들어간다. */
  openRecv(ticket) {
    if (this.view !== 'recv') return;
    this.blankRecv();
    this.opening = true;
    this.to('ru', 1, 420, 0, linear);
    this.to('q', 1, 680, 280, inOut);
    this.show('ticket');
    this.after(820, async () => {
      const t = await ticket;
      if (this.view !== 'ticket' || this.linking) return;
      if (t && !this.ticket) { this.setTicket(t); this.auto = true; }
      const el = Mini.on ? View.refs.ticketMini : View.refs.ticket;
      if (el) el.focus({ preventScroll: true });
      this.run();
    });
  },
  /** 티켓이 들어오면 보내는 PC가 나타나고, 지우면 사라진다. */
  setTicket(x) {
    const had = !!this.ticket.trim(), has = !!x.trim();
    this.ticket = x;
    this.auto = false;
    this.ticketErr = '';
    if (had !== has) {
      if (!has) { this.to('r', 0, 180); this.to('i', 0, 320, 120, inOut); } else {
        Object.assign(this, { peerIcon: DESKTOP, peerCode: '', peerColor: '' });
        this.to('i', 1, 460, 0, inOut);
        if (this.shoot()) { this.to('r', 1, 150, 520, fall); this.bump('kb', 660); } else this.to('r', 1, 640, 320, inOut);
      }
    }
    this.run();
  },
  /** 연결하는 중: 테두리가 절반까지만 찬다 (절반 = 받는 쪽만 준비됨). */
  link() {
    clearTimeout(this.next);
    this.put({ i: 1, r: 1, q: 1, ru: 1 });
    Object.assign(this, { linking: true, auto: false, ticketErr: '', slow: '', peerName: '', peerSub: '' });
    this.linkAt = performance.now() + (this.still() ? 0 : 760);
    this.to('b', 0.5, 700, 0, inOut);
    this.run();
  },
  linkFailed(text) { this.linking = false; this.slow = ''; this.ticketErr = text; this.to('b', 0, 240); this.run(); },
  setPeer(p) { this.peerName = p.name; this.peerSub = p.known ? '보내는 PC' : '처음 보는 PC'; this.peerIcon = iconOf(p.kind); this.peerCode = p.code; this.peerColor = p.color; this.run(); },
  /** 연결한 뒤에 상대가 그림·색을 알려 옴 (또는 바꿈). */
  relook(code, kind, color) {
    for (const d of this.devs) if (d.code === code) Object.assign(d, { icon: iconOf(kind), color });
    if (this.peerCode === code) Object.assign(this, { peerIcon: iconOf(kind), peerColor: color });
    this.run();
  },
  /** 연결됨 → 보내는 PC의 허용을 기다림. */
  await(peer, code) {
    this.setPeer(peer);
    this.code = code;
    this.after(Math.max(0, this.linkAt - performance.now()), () => { this.linking = false; this.to('o', 1, 420, 0, inOut); this.show('await'); });
  },
  /** 다른 PC가 바로 보내 옴: 티켓 단계를 건너뛰고 확인 코드 카드부터. */
  incoming(peer, code) {
    this.panel = false;
    this.icons();
    this.to('st', 0, 220, 0, inOut);
    this.toRecv();
    this.calm();
    this.blankRecv();
    this.opening = true;
    this.setPeer(peer);
    this.code = code;
    this.put({ o: 1, sw: 1, j: 0, kr: 0 });
    this.to('ru', 1, 420, 0, linear);
    this.to('q', 1, 560, 120, inOut);
    this.to('i', 1, 460, 240, inOut);
    this.to('r', 1, 460, 460, inOut);
    this.to('b', 1, 460, 760, inOut);
    this.show('offer');
  },
  /** 받을 파일을 보임. 티켓으로 연결했으면 테두리가 끝까지 찬 다음에. */
  offered(offer) {
    this.offer = offer;
    if (this.view === 'offer') { this.run(); return; }
    const wait = this.view === 'await' ? 0 : Math.max(0, this.linkAt - performance.now()) + 300;
    clearTimeout(this.next);
    this.linking = false;
    if (this.view !== 'await') { this.to('o', 1, 420, wait, inOut); this.view = 'await'; }
    this.to('b', 1, 460, wait, inOut);
    this.after(wait + 460, () => this.show('offer'));
  },
  /** 받기를 누름(또는 바로 받기): 선이 이 PC까지 이어지고, 카드가 사라지며 진행 막대가 된다. */
  receive() {
    if (this.receiving || GOT.includes(this.view)) return; // 진행률이 올 때마다 불린다
    this.receiving = true;
    clearTimeout(this.next);
    Object.assign(this, { pct: 0, started: false, linking: false, big: '0%', small: '받을 준비를 하는 중', note: '', ending: null });
    this.view = 'offer';
    for (const n of ['i', 'q', 'o', 'b', 'r']) if (this.k[n] < 1 && !this.jobs[n]) this.to(n, 1, 260);
    const wait = Math.max(0, ...['q', 'i', 'o', 'b', 'r'].map((n) => this.jobs[n]).filter(Boolean).map((j) => j.t + j.ms - performance.now()));
    if (this.shoot()) { this.to('a', 1, 150, wait + 60, fall); this.bump('kr', wait + 200); } else this.to('a', 1, 460, wait, inOut);
    this.after(wait + (this.shoot() ? 720 : 560), () => { this.to('g', 1, 480, 0, inOut); this.show('rmoving'); });
  },
  /** 받기 끝: 완료 · 일부 손상 · 실패 · 거절당함. */
  got(view, bad, texts) {
    const end = () => { this.bad = bad || NONE; Object.assign(this, texts); if (view === 'rdone' || view === 'rpart') { this.pct = 100; this.started = true; } this.show(view); };
    if (view === 'rdone' || view === 'rpart') { if (!GOT.includes(this.view)) this.receive(); this.ending = end; this.run(); return; }
    clearTimeout(this.next);
    this.linking = this.receiving = false;
    if (this.k.g < 1) {
      for (const n of ['ru', 'q', 'i', 'o']) this.to(n, 1, 260);
      this.to('a', view === 'denied' ? 0 : 1, 200);
      this.to('g', 1, 420, 160, inOut);
    }
    this.view = 'rmoving';
    this.big = this.small = '';
    this.ending = end;
    this.run();
  },
  /** 진행률. 파일 확인이 끝나기 전에는 100%를 보이지 않는다. */
  progress(p) {
    if (!this.started) { this.speeds = []; this.stats = []; }
    this.started = true;
    this.pct = p.pct;
    if (p.speed > 0 && !p.finishing) { const last = this.speeds[this.speeds.length - 1], w = p.wire > 0 ? p.wire : p.speed; if (last && last[0] >= p.pct) { last[1] = p.speed; last[2] = w; } else this.speeds.push([p.pct, p.speed, w]); }
    if (p.stats) this.stats = p.stats;
    this.busyEnd = p.finishing;
    this.big = `${Math.floor(Math.min(p.finishing ? 100 : 99, p.pct))}%`;
    this.small = p.text;
    this.note = p.note;
    this.run();
  },

  // ───────────── 설정 · 최근 전송 ─────────────

  sheetTo(name) {
    if (this.stuck()) return;
    const other = this.panel && this.sheet !== name;
    this.panel = !(this.panel && this.sheet === name);
    if (other) this.put({ st: 0 }); // 설정 ↔ 최근 전송: 앞의 것은 바로 치우고 새로 연다
    if (this.panel) { this.sheet = this.sheetNow = name; this.k.pg = 1; }
    this.to('st', this.panel ? 1 : 0, 260, 0, inOut);
    this.icons();
    if (this.on.panel) this.on.panel(this.panel ? name : null);
  },
  /** 톱니와 시계 바늘: 연 쪽만 돌고, 닫으면 거꾸로 돌아온다. */
  icons() { const now = this.panel ? this.sheet : ''; for (const [n, s] of [['gt', 'set'], ['ct', 'rec']]) { const end = now === s ? 1 : 0; if (this.k[n] !== end || this.jobs[n]) this.to(n, end, n === 'ct' ? 620 : 460, 0, inOut); } },
  shut() { if (!this.panel) return; this.panel = false; this.icons(); this.to('st', 0, 220, 0, inOut); if (this.on.panel) this.on.panel(null); },
  page() { this.k.pg = 0; this.to('pg', 1, 180); },
  /** 보내기·받기 탭. 설정이 열려 있으면 닫고, 보던 쪽이면 하던 일을 그대로 둔다. 이미 끝난 화면이면 첫 화면으로. */
  tab(recv) {
    const same = this.recvSide() === recv, ended = ['done', 'fail', 'declined', 'rdone', 'rfail', 'rpart', 'denied'].includes(this.view);
    if (this.panel) { this.shut(); if (same && !ended) return; }
    if (same && (this.view === 'send' || this.view === 'recv')) return;
    this.on.leave(recv ? 'recv' : 'send');
  },

  // ───────────── 손 ─────────────

  wheel(e) {
    if (this.view !== 'pick') return;
    e.preventDefault();
    // 휠 한 칸 = 한 대. 터치패드처럼 잘게 오는 값은 36px 모일 때마다 한 대.
    const now = performance.now(), px = e.deltaY * (e.deltaMode === 1 ? 24 : 1);
    if (now - (this.wheelAt ?? 0) > 220 || px * (this.acc ?? 0) < 0) this.acc = 0;
    this.wheelAt = now;
    let n = Math.abs(px) >= 50 ? Math.sign(px) * Math.max(1, Math.round(Math.abs(px) / 120)) : 0;
    if (!n) { this.acc += px; n = Math.trunc(this.acc / 36); this.acc -= n * 36; }
    if (n) { this.goal = this.snap(this.goal + n * ROW); this.run(); }
  },
  down(e) {
    this.moved = false;
    if (this.view !== 'pick' || e.button !== 0 || e.target.closest('input, label')) return;
    this.pressing = true;
    this.drag = { y: e.clientY, from: this.at, last: e.clientY, t: performance.now(), v: 0, on: false };
  },
  move(e) {
    const d = this.drag;
    if (!d) return;
    const dy = e.clientY - d.y;
    if (!d.on && Math.abs(dy) < 5) return;
    d.on = this.moved = true;
    const now = performance.now();
    d.v = lerp(d.v, (d.last - e.clientY) / Math.max(1, now - d.t), 0.5);
    d.last = e.clientY;
    d.t = now;
    this.goal = clamp(d.from - dy, 0, this.max());
    this.shift(this.goal);
    this.run();
  },
  up() {
    const d = this.drag;
    this.pressing = false;
    this.drag = null;
    if (d && d.on) { this.goal = this.snap(this.at + d.v * 160); this.run(); setTimeout(() => { this.moved = false; }, 0); }
  },

  /** 위 탭이나 첫 화면의 빈 곳을 잡고 옆으로 끌면 보내기 ↔ 받기. 탭이 둘뿐이라 어느 쪽으로 끌어도 넘어간다.
   *  끄는 동안 화살표와 글자가 손을 따라오고, 60px을 넘기거나 빠르게 밀면 넘어간다. */
  swipeDown(e) {
    this.swipe = null;
    if (Mini.on || e.button !== 0 || this.first || Dialog.now || this.stuck() || !e.target.closest) return;
    const tabs = !!e.target.closest('.tabs'), home = !this.panel && (this.view === 'send' || this.view === 'recv');
    if (!tabs && (!home || e.target.closest('input, .vis, .bar, .tools, .logo, .toast'))) return;
    this.swipe = { x: e.clientX, y: e.clientY, t: performance.now(), on: false, home, id: e.pointerId };
  },
  swipeMove(e) {
    const g = this.swipe;
    if (!g) return;
    const dx = e.clientX - g.x, dy = e.clientY - g.y;
    if (!g.on) {
      if (Math.abs(dy) > 12 && Math.abs(dy) > Math.abs(dx)) { this.swipe = null; return; }
      if (Math.abs(dx) < 8) return;
      g.on = true;
    }
    g.dx = dx;
    // 그사이 파일이 와서 화면이 바뀌었으면 그만둔다
    if (g.home && !(this.view === 'send' || this.view === 'recv')) { this.swipe = null; return; }
    if (g.home && !this.jobs.j) { const x = clamp(Math.abs(dx) / 190); this.put({ sw: this.recvSide() ? 1 - x : x }); this.run(); }
  },
  swipeUp() {
    const g = this.swipe;
    this.swipe = null;
    if (!g || !g.on) return;
    this.swiped = true;
    setTimeout(() => { this.swiped = false; }, 0);
    const far = Math.abs(g.dx), fast = far / Math.max(1, performance.now() - g.t);
    if (far >= 60 || (far >= 24 && fast > 0.5)) this.tab(!this.recvSide());
    else if (g.home) this.to('sw', this.recvSide() ? 1 : 0, 220, 0, inOut);
  },

  // ───────────── 그리기 ─────────────

  /** 무대의 색. `home`이면 설정 · 최근 전송 · 대화 상자의 색: 보내기 · 받기 어느 쪽에서 열어도, 상대가 누구든 같다. */
  theme(home) {
    const base = this.dark ? THEMES.dark : THEMES.light, me = this.look.colors === 'device' ? this.me.color : '', sw = home ? 0 : this.k.sw;
    // 이 PC의 색을 정했으면 탭의 밑줄과 스위치는 늘 그 색이다. 두 색을 섞으면 탭을 바꾸는 동안 다른 색이 스친다.
    const own = (t) => { const m = me ? dress(base, [me, me]) : null; return { ...t, tab: m ? m.blue : mix(t.blue, t.teal, sw), minebtn: m ? m.btn : home ? t.btn : t.rbtn }; };
    if (this.look.colors !== 'device') return own(dress(base, PAIRS[this.look.colors]));
    // 기기 색: 왼쪽(보내는 쪽)과 오른쪽(받는 쪽)이 각자 고른 색. 색을 모르는 쪽은 그 자리의 기본 색.
    const sel = this.sel;
    let peer = home ? '' : (this.recvSide() ? this.peerColor : sel && sel.color) || '';
    if (me && peer && !apart(me, peer)) peer = ''; // 두 PC가 비슷한 색이면 상대는 기본 색으로 (선이 한 가지 색이 되지 않게)
    if (!me && !peer) return own(base);
    const free = (mine, other) => (me && !apart(me, mine) ? other : mine);
    return own(dress(base, [hexmix(me || base.blue, peer || free(base.blue, base.teal), sw), hexmix(peer || free(base.teal, base.blue), me || base.teal, sw)]));
  },
  start() {
    this.update = View.mount('t-app', document.body);
    window.addEventListener('resize', () => { this.L = place(window.innerWidth, window.innerHeight); this.at = this.goal = this.snap(this.at); this.settle(); this.run(); });
    document.addEventListener('visibilitychange', () => this.run());
    window.addEventListener('pointerdown', (e) => this.swipeDown(e), true);
    window.addEventListener('pointermove', (e) => this.swipeMove(e));
    window.addEventListener('pointerup', () => this.swipeUp());
    window.addEventListener('pointercancel', () => { const g = this.swipe; this.swipe = null; if (g && g.on && g.home) this.to('sw', this.recvSide() ? 1 : 0, 220, 0, inOut); });
    // 끌고 나서 손을 뗀 자리의 버튼이 눌리지 않게
    window.addEventListener('click', (e) => { if (this.swiped) { e.stopPropagation(); e.preventDefault(); } }, true);
    reduced.addEventListener('change', () => this.run());
    this.paint();
  },
  paint() {
    const t = this.theme(), h = this.theme(true), key = JSON.stringify([t, h]);
    document.documentElement.toggleAttribute('data-still', this.still());
    if (key !== this.themeKey) { this.themeKey = key; for (const [n, v] of Object.entries(t)) document.documentElement.style.setProperty(`--${n}`, v); for (const n of ['blue', 'teal', 'hot', 'rhot', 'btn', 'btnfg', 'rbtn', 'rbtnfg']) document.documentElement.style.setProperty(`--h-${n}`, h[n]); document.documentElement.style.colorScheme = this.dark ? 'dark' : 'light'; }
    this.update({ ...this.values(t), ...this.on.extra(t, h) });
  },

  devices(t, curve, cx) {
    const { L, sel, k } = this, { p, m } = k, away = 1 - clamp(m * 3), gone = this.leave ? clamp((p - 0.75) / 0.25) : 1, shoot = this.shoot();
    const grow = clamp((p - 0.42) / 0.58), half = (L.bottom - TOP) / 2, max = this.max(), sbad = this.sendBad();
    // 위아래에 더 있을 때만 끝의 한 대를 희미하게
    const upF = clamp(this.at / ROW), dnF = clamp((max - this.at) / ROW), hi = L.bottom;
    const ink = (x, F) => `rgba(0, 0, 0, ${r2(lerp(1, x, F))}) `;
    const gf = this.graph();
    return this.devs.map((d) => {
      const on = d === sel, lost = d.y === null, y0 = lost ? 0 : d.y, q = d.t;
      const near = on ? clamp(1 - Math.abs(y0 - SMID) / 30) : 1;
      const inList = clamp((Math.min(y0 - TOP, L.bottom - y0) + 6) / 37) * (1 - 0.6 * Math.max(upF * clamp(1.5 - (y0 - TOP) / ROW), dnF * clamp(1.5 - (L.bottom - y0) / ROW)));
      const y = on ? lerp(y0, L.mid, m) : y0, h = on ? 60 : lerp(ROW, 60, q), top0 = y - h / 2;
      const edge = on ? 1 : Math.max(inList, y0 < TOP ? q : 0);
      const outside = y + h / 2 < TOP + 2 || top0 > L.bottom - 2, body = on ? 1 : m > 0.02 || q > 0.05 ? edge : outside ? 0 : 1;
      const masked = !on && m === 0 && q <= 0.05 && ((upF > 0.02 && top0 < TOP + ROW + 4) || (dnF > 0.02 && top0 + h > hi - ROW - 4));
      const mask = masked ? `linear-gradient(to bottom, ${ink(0, upF)}${r2(TOP - top0 - 1)}px, ${ink(0.08, upF)}${r2(TOP - top0)}px, ${ink(0.32, upF)}${r2(TOP - top0 + ROW * 0.42)}px, ${ink(0.8, upF)}${r2(TOP - top0 + ROW)}px, #000 ${r2(TOP - top0 + ROW + 4)}px, #000 ${r2(hi - top0 - ROW - 4)}px, ${ink(0.8, dnF)}${r2(hi - top0 - ROW)}px, ${ink(0.32, dnF)}${r2(hi - top0 - ROW * 0.42)}px, ${ink(0.08, dnF)}${r2(hi - top0)}px, ${ink(0, dnF)}${r2(hi - top0 + 1)}px)` : 'none';
      const late = clamp((grow - 0.25 - clamp((y0 - TOP) / ROW, 0, 4) * 0.08) / 0.4), show = lost ? 0 : body * (on ? 1 : late * away) * gone;
      const nx = on ? lerp(L.lx, L.b - 44, m) : L.lx, size = on ? lerp(52, 88, m) : 52, push = on ? k.kick * lerp(9, 14, m) : 0;
      const far = clamp(Math.abs(y0 - TOP - half) / half), dim = lerp(0.75, 0.25, far) * (sel ? 0.65 : 1) * away;
      const len = on && m > 0 ? (this.started ? this.pct : 100) : shoot && on ? k.sh * 100 : clamp((grow - 0.05) / 0.75) * 100;
      const lineO = lerp(dim, on && m > 0 && !this.started ? 1 - m : 1, q) * edge * gone, flash = shoot && on ? 3 * (1 - clamp((k.sh - 0.6) / 0.4)) + 2 * Math.max(0, k.kick) : 0;
      const done = on && this.pct >= 100 && m > 0.5;
      // 기기 색을 쓰면 고르기 전에도 그 PC의 색이 보인다
      const own = this.look.colors === 'device' && d.color ? onBg(d.color, t.bg) : '';
      return {
        id: d.id, name: d.name, code: d.code, sub: d.gone ? '지금은 안 보여요' : d.sub, icon: d.icon, on, label: `${d.name} @${d.code}, ${d.sub}`,
        d: curve(nx, y), dKick: on && gf.open ? gf.d : curve(nx + push, y), dash: `${on && gf.open ? 100 : r2(len)} 200`, go: on && this.started && !gf.open ? 'stroke-dasharray 0.5s linear' : 'none',
        o0: on && !sbad ? r2(m * gone) : 0, o1: lost || shoot || len < 0.5 ? 0 : r2(lineO * (1 - q)), o2: lost || len < 0.5 || (sbad && on) ? 0 : r2(lineO * q), w2: r2(lerp(2, lerp(3, 4, m), q) + flash),
        x: r2(nx), y: r2(top0), h: r2(h), w: on ? (m > 0 ? 88 : near < 0.9 ? L.lw + 2 : L.lw - L.sb - 16) : L.lw + 2, mask, z: on ? 5 : q > 0.02 ? 3 : 2, bg: on && m === 0 && near < 0.9 && y > 150 && y < TOP + 24 ? t.bg : 'transparent',
        o: r2(show), v: show < 0.04 ? 'hidden' : 'visible', textO: on ? r2(away) : 1, kick: r2(push), size: r2(size), icon2: r2(size * (on ? lerp(0.46, 0.43, m) : 0.46)),
        ring: own ? mix(own, t.teal, q) : mix(t.inline, t.teal, q), fg: own ? mix(own, t.teal, q) : mix(t.text, t.teal, q), fill: mix(t.bg, t.rhot, q * (on && m > 0 && !done ? 1 - m : 1)),
        check: done && this.look.check && !sbad, x0: on && m < 0.4 && near >= 0.9, xO: r2(q * away),
        pick: (e) => this.pick(d, e), focus: () => { if (!this.pressing) this.reveal(d); },
      };
    });
  },
  sendBad() { const v = this.leave ? this.was : this.view; return v === 'fail' || v === 'declined'; },

  /** 속도 그래프. 가로 = 진행률, 세로 = 속도(0부터). `gv`가 0이면 원래의 일직선과 똑같다.
   *  (v0.7.3) 열리면 두 기기에서 `GAP`만큼 떨어진 자리에서, 0이 아니라 처음 잰 속도에서 시작한다. */
  graph() {
    const { L, k } = this, gv = k.gv, GAP = 26, H = 84, x0 = L.a + 44 + GAP * gv, x1 = L.b - 44 - GAP * gv, y0 = L.mid, all = this.speeds, now = this.drawn, X = (p) => lerp(x0, x1, p / 100);
    const none = { on: this.graphable(), open: gv > 0, wx: L.a + 44, wy: r2(y0 - 16 - (H + 12) * gv), ww: L.b - L.a - 88, wh: r2(32 + (H + 58) * gv), up: r2(-(H + 8) * gv), down: r2((this.busyEnd ? 48 : 26) * gv), small: r2(this.busyEnd ? 1 : 1 - clamp(gv * 2)), pin: this.wire.pin, dot: false, tip: false, wired: false, stats: false };
    if (gv <= 0 || !all.length) return { ...none, open: false, up: 0, down: 0, small: 1 };
    // 표본이 많으면 진행률로 60칸에 나눠 칸마다 평균
    const pts = [];
    for (const [p, v, w] of all) { const c = Math.floor(p * 0.6), q = pts[pts.length - 1]; if (q && q.c === c) { q.n += 1; q.p += (p - q.p) / q.n; q.v += (v - q.v) / q.n; q.w += (w - q.w) / q.n; } else pts.push({ c, p, v, w, n: 1 }); }
    const max = Math.max(...pts.map((q) => q.v)), Y = (v) => y0 - H * (v / max) * gv;
    const at = (p, n = 'v') => { const i = pts.findIndex((q) => q.p >= p); if (i < 0) return pts[pts.length - 1][n]; if (!i) return pts[0][n]; const [a, b] = [pts[i - 1], pts[i]]; return lerp(a[n], b[n], (p - a.p) / (b.p - a.p || 1)); };
    // 점 사이의 가운데를 지나는 부드러운 선. 처음 잰 속도에서 시작해 지금까지
    const curve = (n) => {
      const xy = [[X(0), Y(at(0, n))], ...pts.filter((q) => q.p > 0.8 && q.p < now - 0.8).map((q) => [X(q.p), Y(q[n])]), [X(now), Y(at(now, n))]], end = xy[xy.length - 1];
      let d = `M${r2(xy[0][0])} ${r2(xy[0][1])}`;
      for (let i = 1; i < xy.length - 1; i++) d += `Q${r2(xy[i][0])} ${r2(xy[i][1])} ${r2((xy[i][0] + xy[i + 1][0]) / 2)} ${r2((xy[i][1] + xy[i + 1][1]) / 2)}`;
      return { d: `${d}L${r2(end[0])} ${r2(end[1])}`, end };
    };
    const { d, end } = curve('v'), wired = pts.some((q) => squeezed(q.v, q.w)), top = r2(y0 - H * gv);
    const px = this.wire.over && this.wire.x !== null ? clamp((this.wire.x - x0) / (x1 - x0)) * 100 : null, tip = px !== null && px <= now && gv > 0.9, v = tip ? at(px) : 0, w = tip ? at(px, 'w') : 0, tx = X(px || 0);
    return { ...none, d, area: `${d}L${r2(end[0])} ${y0}L${r2(x0)} ${y0}Z`, ao: r2(0.2 * gv), top: `M${r2(x0)} ${top}H${r2(x1)}`, go: r2(gv), max: `최고 ${fmtMBps(max / 1e6)} · ${fmtMbps(max * 8 / 1e6)}`, maxX: r2(L.cw - x1), maxY: r2(top - 21), maxO: r2(tip && tx > x1 - 280 ? 0 : clamp(gv * 2 - 1)),
      wired, wd: wired ? curve('w').d : '', wo: r2(0.75 * gv), stats: this.stats.length > 0, so: r2(clamp(gv * 2 - 1)), rows: this.stats.map(([big, small, key], i) => ({ i, big, small, key: !!key && wired })),
      dot: this.pct < 100, dx: r2(end[0]), dy: r2(end[1]), tip, tx: r2(tx), ty: r2(Y(v)), ly: r2(top - 23), lx: r2(clamp(tx, x0 + 60, x1 - 60)), hair: `M${r2(tx)} ${top}V${y0}`, text: `${fmtMBps(v / 1e6)} · ${squeezed(v, w) ? `회선 ${fmtMbps(w * 8 / 1e6)}` : fmtMbps(v * 8 / 1e6)}` };
  },
  wireMove(e) { clearTimeout(this.wireT); const r = e.currentTarget.getBoundingClientRect(); Object.assign(this.wire, { over: e.pointerType !== 'touch', x: this.L.a + 44 + e.clientX - r.left }); this.run(); },
  /** 선에서 바로 아래 버튼으로 내려가는 동안에는 접지 않는다 (접히면 버튼이 위로 올라가 버려 못 누른다). */
  wireOut() { this.wire.x = null; clearTimeout(this.wireT); this.wireT = setTimeout(() => { this.wire.over = false; this.run(); }, 140); this.run(); },
  wireHold() { if (this.wire.over) clearTimeout(this.wireT); },

  values(t) {
    const { L, k } = this, MID = L.mid, v = this.view, sv = this.leave ? this.was : v, recvSide = this.recvSide();
    const { hot, f, u, p, s, m, cc, cl, cb, cr, sw, j: jump, pg, fo } = k, side1 = this.sheetNow === 'rec', st = side1 ? 0 : k.st, from = this.from, animate = !this.still();
    // 보내기
    const size = lerp(lerp(104, 88, p), from.z, jump), cx = lerp(lerp(L.cx, L.a, p), from.x, jump), cy = lerp(lerp(L.home, MID, p), from.y, jump), sx = cx + size / 2;
    const gone = this.leave ? clamp((p - 0.75) / 0.25) : 1, mi = m * gone, away = 1 - clamp(m * 3), ui = clamp((p - 0.6) / 0.4) * away * gone, grow = clamp((p - 0.42) / 0.58);
    const curve = (x, y) => { const h = lerp(sx, x, 0.5); return `M${r2(sx)} ${r2(cy)}C${r2(h)} ${r2(cy)} ${r2(h)} ${r2(y)} ${r2(x)} ${r2(y)}`; };
    const none = this.none(), shoot = this.shoot(), carding = sv === 'code' || sv === 'ask', sbad = this.sendBad(), sel = this.sel, count = this.shown().length;
    const more = (dir) => { const up = Math.round(this.at / ROW), c = dir < 0 ? up : Math.max(0, count - L.vis - up); return { on: c > 0 && ui > 0.4 && !none, o: r2(ui), text: `${c}대 더`, label: `고를 PC ${dir < 0 ? '위로' : '아래로'} ${c}대 더 보기`, go: () => { if (this.moved) return; this.goal = this.snap(this.goal + dir * 4 * ROW); this.run(); } }; };
    const finished = v === 'done' || (this.leave && this.tail && this.was === 'done'), total = count * ROW, room = L.vis * ROW;
    // 받기
    const { ru, q, i: ico, r, b, o, a, g, kb, kr } = k;
    const stay = this.away ? clamp((q - 0.7) / 0.3) : 1, inBox = clamp((q - 0.65) / 0.35) * stay, rv = this.away ? this.wasR : v, rbad = ['rfail', 'rpart', 'denied'].includes(rv), gotten = rv === 'rdone' || rv === 'rpart';
    const nsz = lerp(lerp(104, 88, q), from.z, jump), ncx = lerp(lerp(L.cx, L.b, q) + kr * 14, from.x, jump), ncy = lerp(lerp(L.home, MID, q), from.y, jump);
    const lx = lerp(L.a + 26, L.a - 44, ico), rx = L.b - 44 + kr * 14, ls = lx + 88, bw = lerp(L.box + 10 * L.c, L.box, o), bx = L.cx - bw / 2 + kb * 7, by = lerp(MID - 24, MID - 95, o), bh = lerp(48, 190, o), ex = bx + bw, ey = by + bh, C = 10;
    const seg = (d, x) => ({ d, dash: `${r2(x * 100)} 200`, o: x < 0.005 ? 0 : r2((1 - g) * stay) });
    const half = (y, c) => `M${r2(bx)} ${MID}V${r2(y + c)}Q${r2(bx)} ${r2(y)} ${r2(bx + C)} ${r2(y)}H${r2(ex - C)}Q${r2(ex)} ${r2(y)} ${r2(ex)} ${r2(y + c)}V${MID}`;
    const up = half(by, C), down = half(ey, -C), codeO = clamp(o * 2 - 1) * (1 - clamp(g * 2)), ticketO = 1 - clamp(o * 2.5), show1 = clamp(ico * 1.6 - 0.6) * stay, offer = this.offer;
    const recv = {
      io: r2(show1), bo: g > 0.6 ? (rbad && rv !== 'rpart' ? 0 : r2(stay)) : shoot ? 0 : r2(show1), bo2: g > 0.6 || shoot ? 0 : r2(inBox), lx: r2(lx), bw: g > 0.6 ? 4 : 2,
      base: g > 0.6 ? `M${L.a + 44} ${MID}H${r2(rx)}` : `M${r2(ls)} ${MID}H${r2(bx)}`, base2: `M${r2(ex)} ${MID}H${r2(rx)}`, box: up + down, boxO: r2((1 - clamp(g * 2)) * inBox),
      left: seg(`M${r2(ls)} ${MID}H${r2(bx)}`, r), top: seg(up, b), bottom: seg(down, b), right: seg(`M${r2(ex)} ${MID}H${r2(rx)}`, a),
      go: { d: `M${L.a + 44} ${MID}H${L.b - 44}`, dash: `${r2(this.pct)} 200`, move: this.started ? 'stroke-dasharray 0.5s linear' : 'none', o: rv === 'rfail' || rv === 'denied' ? 0 : g >= 1 && this.started && this.pct > 0 ? r2(stay) : 0 },
      nx: r2(ncx - nsz / 2), ny: r2(ncy - nsz / 2), ns: r2(nsz), nring: mix(t.inline, t.teal, clamp(ru * 2.5)), nfg: mix(t.text, t.teal, clamp(ru * 2.5)), nname: r2(clamp((q - 0.6) / 0.4)), nlx: r2(ncx - 95), nly: r2(ncy + nsz / 2 + 10),
      homeO: r2(clamp(sw * 2.1 - 1.1) * (1 - clamp(ru * 5)) * (1 - clamp(q * 5))), x: r2(bx), y: r2(by), w: r2(bw), h: r2(bh), bg: mix(t.soft, t.bg, o), ticketO: r2(ticketO), visO: r2(ticketO * (g > 0.05 ? 0 : 1) * clamp(sw * 2 - 1)), codeO: r2(codeO * stay), goO: r2(clamp((g - 0.5) * 2) * stay),
      fill: r2(clamp((ico - 0.45) / 0.55)), first: r2((1 - clamp(o * 2)) * show1), known: r2(clamp(o * 2 - 1) * show1), check: v === 'rdone' && this.look.check, part: v === 'rpart',
      rfill: gotten ? r2(this.away ? q : 1) : r2(Math.max(clamp(ru * 1.4) * (1 - clamp(q * 1.25)) * (this.opening ? 1 : 0), clamp(a * 3 - 2) * (1 - g))),
      vBox: g < 0.5 && q > 0.45, vTicket: o < 0.4, vCode: o > 0.5 && g < 0.5, vMid: g > 0.5 && !rbad, vHome: q < 0.25, vVis: (o < 0.4 && g < 0.5) || this.away, vAwait: rv === 'await', vOffer: rv === 'offer',
      label: v === 'recv' ? '티켓 붙여 넣기' : v === 'ticket' ? '받기 처음으로' : `${this.me.name}, 이 PC`, dim: this.ticket.trim() || b > 0 ? 1 : 0.55, btn: this.linking ? '연결 중' : '받기',
      hint: this.ticketErr || (this.linking ? this.slow : this.auto ? '복사해 둔 티켓을 넣었어요' : ''), hintO: r2((this.auto && !this.ticketErr ? clamp(ico * 2 - 1) : 1) * ticketO * (1 - clamp(g * 4)) * stay), hintFg: this.ticketErr ? t.red : t.muted,
      vStop: this.linking && !!this.slow, warn: rv === 'await' ? '보내는 PC와 코드가 다르면 그만두세요' : offer.warn,
      done: gotten,
    };
    // 보내는 쪽 확인 코드 카드: 선이 벌어져 카드가 되고, 끝나면 다시 선으로 접힌다
    const bh2 = 190 * cc, sx0 = L.cx - L.box / 2, ex0 = L.cx + L.box / 2, y0 = MID - bh2 / 2, y1 = MID + bh2 / 2, C2 = Math.min(10, bh2 / 2), ask = sv === 'ask' || this.askIn;
    const side = (y, c2) => { const [p0, p1, dir] = ask ? [ex0, sx0, -1] : [sx0, ex0, 1]; return `M${r2(p0)} ${MID}V${r2(y + c2)}Q${r2(p0)} ${r2(y)} ${r2(p0 + dir * 10)} ${r2(y)}H${r2(p1 - dir * 10)}Q${r2(p1)} ${r2(y)} ${r2(p1)} ${r2(y + c2)}V${MID}`; };
    const cut = (d, x) => ({ d, dash: `${r2(x * 100)} 200`, o: x < 0.005 ? 0 : r2(clamp(cc * 4) * gone) });
    const card = {
      on: cc > 0.01, x: r2(sx0), y: r2(y0), h: r2(bh2), bo: r2(clamp(cc * 4) * gone), o: r2(clamp(cc * 2 - 1) * gone), mt: ask ? -46 : -37, box: side(y0, C2) + side(y1, -C2), top: cut(side(y0, C2), cb), bottom: cut(side(y1, -C2), cb),
      left: cut(ask ? `M${r2(sx0)} ${MID}H${L.a + 44}` : `M${L.a + 44} ${MID}H${r2(sx0)}`, cl), right: cut(ask ? `M${L.b - 44} ${MID}H${r2(ex0)}` : `M${r2(ex0)} ${MID}H${L.b - 44}`, cr),
      line1: ask ? '받는 PC와 코드가 같으면 허용,' : '받는 PC에도 같은 코드가 보여야 해요', line2: ask ? '다르면 거절하세요' : '', pushing: sv === 'code', asking: sv === 'ask', text: this.phase ? '받는 PC의 답을 기다리는 중' : '연결하는 중',
    };
    const midO = clamp((m - 0.55) / 0.45) * gone * (1 - clamp(cc * 3)), B = this.bad, bx0 = lerp(L.a + 44, L.b - 44, clamp(B.at, 0.07, B.line === 'full' ? 1 : 0.93)), full = `M${L.a + 44} ${MID}H${L.b - 44}`;
    const badV = recvSide ? (rbad ? rv : '') : sbad ? sv : '';
    const bad = {
      on: !!badV && (recvSide ? g > 0.5 : m > 0.4), o: r2(recvSide ? recv.goO : midO), title: B.title, why: B.why, todo: B.todo, x: r2(bx0 - 17), y: MID - 17, mark: B.line === 'cut' || B.line === 'dash', base: full,
      under: B.line === 'full' ? 'transparent' : t.bg, baseC: B.line === 'full' ? 'transparent' : B.line === 'cut' ? t.line : t.inline, baseW: B.line === 'cut' ? 4 : 2, baseD: B.line === 'cut' ? 'none' : '5 6', line: `M${L.a + 44} ${MID}H${r2(bx0)}`, lineO: B.line === 'cut' ? 1 : 0,
      log: !!B.log, folder: !!B.folder, again: !recvSide,
    };
    const busy = SENDING.includes(v) || v === 'offer' || v === 'await' || GOT.includes(v), on = this.on, bar = this.bar, barO = clamp(1 - st * 2) * (busy ? 0 : 1);
    const rows = this.on.rec ? this.on.rec() : null, gf = this.graph();
    if (gf.open) Object.assign(recv.go, { d: gf.d, dash: '100 200', move: 'none' });
    return {
      gf, wireMove: (e) => this.wireMove(e), wireOut: () => this.wireOut(), wireHold: () => this.wireHold(), wireTap: () => { this.wire.pin = !this.wire.pin; this.run(); }, bigY: r2(L.big + gf.up), smallY: r2(L.small + gf.down),
      L, t, on, wait: animate ? 'block' : 'none', me: this.me,
      // 위 줄
      tabs: !busy || st > 0.02, noTabs: busy && st <= 0.02, sendOn: !recvSide, recvOn: recvSide, tabX: r2(lerp(0, 104, sw)), tabC: t.tab, tabO: r2(1 - st), sendFg: mix(t.text, t.muted, sw * (1 - st)), recvFg: mix(t.text, t.muted, (1 - sw) * (1 - st)),
      goSend: () => this.tab(false), goRecv: () => this.tab(true), goHome: () => on.home(), stuck: this.stuck(), topDim: this.stuck() ? 0.4 : 1,
      recOn: this.panel && this.sheet === 'rec', setOn: this.panel && this.sheet === 'set', recFg: mix(t.muted, t.text, side1 ? k.st : 0), setFg: mix(t.muted, t.text, st), gearTurn: r2(k.gt * 90), clockTurn: r2(k.ct * 360), openRec: () => this.sheetTo('rec'), openSet: () => this.sheetTo('set'), goMini: () => Mini.set(true), barBig: !Mini.on && !!bar && barO > 0.02 && (!bar.recv || (recvSide && sw > 0.5)), peerIcon: recvSide ? this.peerIcon : sel ? sel.icon : DESKTOP,
      bar: bar && barO > 0.02 && (!bar.recv || (recvSide && sw > 0.5)) ? { ...bar, o: r2(barO * (bar.recv ? clamp(sw * 2 - 1) : 1)), fg: t[bar.tone], icon: bar.done ? 'M8.8 12l2.3 2.3 4.2-4.6' : 'M12 8v4.5M12 15.5v.01' } : null,
      // 보내기
      vStage: !recvSide && p > 0, vSendSide: !recvSide, cursor: v === 'pick' ? (this.drag && this.drag.on ? 'grabbing' : 'grab') : 'default', wheel: (e) => this.wheel(e), down: (e) => this.down(e), move: (e) => this.move(e), up: () => this.up(),
      gx1: r2(sx), gx2: r2(lerp(L.lx, L.b - 44, m)), slot: { d: curve(L.lx, SMID), o: shoot || none ? 0 : r2(0.55 * grow * grow * (1 - s) * away * gone) }, ticketLine: { d: curve(L.lx, L.ticket + 49), o: shoot ? 0 : r2(0.4 * ui), on: k.tw > 0 && !shoot, o2: r2(ui * clamp(k.tw * 8)), dash: `${r2(k.tw * 100)} 200` }, noLine: { d: curve(L.lx, MID), o: none ? r2(0.55 * grow * away * gone) : 0 },
      devices: this.devices(t, curve, cx), vPick: p > 0.4 && m < 0.5, vList: !none, vNone: none, ui: r2(ui), emptyO: r2(ui * (1 - s)), chosenO: r2(ui * s), vChosen: s > 0.02 && !!sel,
      q: this.q, search: (e) => { this.q = e.target.value; this.at = this.goal = 0; this.run(); }, searchKey: (e) => { if (e.key === 'Enter' && !e.isComposing) { const x = this.shown()[0]; if (x) this.toggle(x); } if (e.key === 'Escape' && this.q) { e.stopPropagation(); this.q = ''; this.run(); } },
      vNoHit: count === 0 && !none, noHit: this.q.trim() ? '찾는 PC가 없어요' : '모두 골랐어요', listUp: more(-1), listDown: more(1), thumb: { y: r2(TOP + (total ? this.at / total : 0) * room), h: r2(Math.min(1, total ? room / total : 1) * room), o: total > room && !none ? r2(ui * 0.7) : 0 },
      help: this.help, helpIcon: this.help ? 'M6 15l6-6 6 6' : 'M6 9l6 6 6-6', toggleHelp: () => { this.help = !this.help; this.run(); },
      tk: { waiting: this.waitShown(), text: this.waitShown() ? `${this.refused ? '거절했어요 · ' : ''}받는 PC를 기다리는 중` : none ? '티켓으로 보내기' : '혹은 티켓으로 보내기', fg: this.waitShown() ? t.text : t.muted, bd: mix(t.edge, t.blue, shoot ? (this.waitShown() ? 1 : 0) : clamp(k.tw * 5 - 4)), ticket: this.ticketText || '티켓 만드는 중', off: !this.ticketText, copy: this.copied ? '복사했어요' : '티켓 복사' },
      fx: r2(cx - size / 2), fy: r2(cy - size / 2), fs: r2(size), fl: r2(cx - 95), flt: r2(cy + size / 2 + 10), fring: mix(t.inline, t.blue, f), ffg: mix(t.text, t.blue, f), fill: r2(f), ficon: r2(1 - clamp(mi * 2)), picon: r2(clamp(mi * 2 - 1)), meIcon: iconOf(this.me.kind), file: this.file,
      fileLabel: v === 'send' || v === 'drag' ? '파일 고르기' : v === 'pick' ? '다른 파일 고르기' : `${this.me.name}, 이 PC`, fileO: r2(clamp((p - 0.55) / 0.45) * (1 - clamp(m * 2.5)) * gone), moveO: r2(clamp((m - 0.55) / 0.45) * gone), ...upGlyph(u, sw, k.fd),
      vTxtS: sw < 0.5 && p < 0.3, vTxtR: sw > 0.5, txtSy: r2(-18 * clamp(sw * 2.1)), txtRy: r2(-18 * (1 - clamp(sw * 2.1 - 1.1))), sendO: r2((1 - clamp(sw * 2.1)) * (1 - clamp(u * 5)) * (1 - clamp(hot * 2)) * clamp(1 - p * 5)), dragO: r2((1 - clamp(u * 5)) * clamp(hot * 2 - 1) * clamp(1 - p * 5)), dragBg: mix(t.bg, t.hot, 0.45), hot: r2(hot), vHot: hot > 0.01 && !recvSide, drop: this.drop, vDrop: !!this.drop && v !== 'drag',
      vMove: m > 0.4 && !recvSide, vMid: !carding && !sbad, midO: r2(midO), peer: sel ? sel.name : '', peerSub: carding ? this.peerSub : '', card, code: this.code, bad,
      big: finished ? '다 보냈어요' : this.big, small: this.small, note: this.note, endText: finished ? '처음으로' : '그만두기', endCls: finished ? 'b send' : 'b line', end: () => (this.view === 'done' ? on.leave('send') : on.stop()),
      // 받기
      recvSide, r: recv, ...downGlyph(ru, sw, this.me.kind), ticket: this.ticket, typeTicket: (e) => this.setTicket(e.target.value), ticketKey: (e) => { if (e.key === 'Enter' && !e.isComposing) on.receive(); }, tapRecv: () => { if (this.view === 'recv') on.openRecv(); else if (this.view === 'ticket') on.leave('recv'); },
      from: { name: this.peerName || '보내는 PC', sub: !this.peerName ? '' : GOT.includes(rv) ? '보내는 PC' : this.peerSub, icon: this.peerIcon }, offer: { ...offer, blocked: !!offer.block, allowO: offer.block ? 0.4 : 1, ask: !offer.auto && !offer.wait, line: offer.block || offer.place || (offer.renamed ? '일부 파일은 이름을 바꿔 저장해요' : ''), fg: offer.block ? t.red : t.muted, icon: offer.block ? 'M12 4a8 8 0 1 0 0 16a8 8 0 1 0 0-16zM12 8v5M12 16v.01' : 'M4 6h5l2 2.5h9V19H4z' },
      gotBig: recv.done ? '다 받았어요' : this.big, gotEnd: recv.done ? '처음으로' : '그만두기', gotCls: recv.done ? 'b recv' : 'b line', gotGo: () => (this.view === 'rdone' ? on.leave('recv') : on.stop()), vis: this.vis, visBg: this.vis.on ? t.minebtn : t.inline,
      // 덮는 것
      vRec: side1 && k.st > 0.004, recO: r2(k.st), recX: r2(396 * (1 - k.st)), recShut: () => this.shut(), scrim: this.dark ? 'rgba(6, 7, 10, 0.5)' : 'rgba(24, 28, 38, 0.22)', pgO: r2(pg), pgY: r2(8 * (1 - pg)), rc: rows, vFirst: fo > 0.01, firstO: r2(fo),
    };
  },
};
