'use strict';
// 설정 화면. 줄 하나하나는 여기서 자료로 만들고, 모양은 index.html의 "설정"이 정한다 (시안 §4.10 · §4.13).

const PAGES = {
  general: ['일반', 'M4 7h9M17 7h3M15 5v4M4 17h3M11 17h9M9 15v4'],
  look: ['화면', 'M12 3.5a8.5 8.5 0 1 0 0 17a8.5 8.5 0 1 0 0-17zM12 3.5v17M12 8h7.4M12 12h8.5M12 16h7.4'],
  notify: ['알림과 트레이', 'M6 16.5V11a6 6 0 0 1 12 0v5.5l1.5 1.5h-15zM10 21h4'],
  nearby: ['주변 기기', 'M12 12v.01M8.6 15.4a4.8 4.8 0 0 1 0-6.8M15.4 8.6a4.8 4.8 0 0 1 0 6.8M5.6 18.4a9 9 0 0 1 0-12.8M18.4 5.6a9 9 0 0 1 0 12.8'],
  trusted: ['신뢰하는 기기', 'M12 3l7.5 3v5.5c0 4.6-3.2 7.9-7.5 9.5-4.3-1.6-7.5-4.9-7.5-9.5V6zM8.8 12l2.3 2.3 4.2-4.6'],
  labs: ['개발자 옵션', 'M8.5 7.5L4 12l4.5 4.5M15.5 7.5L20 12l-4.5 4.5'],
  about: ['정보', 'M12 3.5a8.5 8.5 0 1 0 0 17a8.5 8.5 0 1 0 0-17zM12 11v5M12 7.8v.01'],
};
const GROUPS = [['앱', ['general', 'look', 'notify']], ['기기', ['nearby', 'trusted']], ['고급', ['labs', 'about']]];
const DAYS = [[1, '1일'], [7, '7일'], [30, '30일'], [0, '무제한']];
const MODES = [[false, '받을 때 묻기'], [true, '바로 받기']];
const KINDS = [['incoming', '파일이 왔을 때'], ['request', '연결 요청'], ['trust', '신뢰 신청'], ['done', '전송이 끝났을 때'], ['failed', '전송이 실패했을 때']];
const NETS = [['normal', '보통'], ['relay-only', '중계 서버만'], ['local-only', '같은 네트워크만']];
const CODECS = [['auto', '자동'], ['lz4', 'lz4'], ['zstd1', 'zstd 1'], ['zstd3', 'zstd 3'], ['zstd9', 'zstd 9'], ['zstd19', 'zstd 19'], ['zstd-stream9', 'zstd 스트림 9'], ['zstd-stream19', 'zstd 스트림 19']];
const CCS = [['auto', '자동'], ['cubic', 'CUBIC'], ['bbr3', 'BBR3'], ['new-reno', 'NewReno']];
const WINDOWS = [['default', '기본'], ['large', '크게'], ['huge', '아주 크게']];
const LIMITS = [0, 200, 100, 50, 20, 10, 5].map((n) => [n, n ? `${n} Mbps` : '제한 없음']);
const FINISH = [['end', '끝에서 한꺼번에'], ['early', '받는 즉시']];
const MOTW = [['create', '임시 파일을 만들 때'], ['done', '다 받았을 때']];
/** 기기 색으로 고를 수 있는 것. 배경과의 대비는 화면이 맞춘다. */
const FACES = [['#7f9cd0', '파랑'], ['#58ada5', '청록'], ['#6fa877', '초록'], ['#c9a24e', '노랑'], ['#d0885a', '주황'], ['#cf6f78', '빨강'], ['#c07aa8', '분홍'], ['#9a83cf', '보라']];
const XFER_DEFAULT = { cc: 'auto', ccMoved: true, window: 'default', limitMbps: 0, quicLog: true, compress: true, codec: 'auto', finish: 'end', motw: 'create', net: 'normal', lanXz: false, noBcj: false, noFastSwitch: false };
const nameIn = (list, v) => (list.find((x) => x[0] === v) || list[0])[1];

const Settings = {
  page: 'general',
  open: null,        // 열린 고르기 메뉴
  up: false,         // 자리가 없어서 위로 열림
  name: null,        // 이 PC 이름을 고치는 중인 글
  copied: false,
  noted: 'incoming', // 알림 시험에서 고른 종류
  taps: [],
  keying: '',        // 새 단축키를 누르는 중이면 지금까지 누른 글자
  egg: '',
  bench: { on: false, target: '', size: 314572800, secs: 20, live: '', stop: false },

  turn(page) {
    this.open = null;
    if (page === this.page) { Stage.run(); return; }
    this.page = page;
    if (View.refs.setPane) View.refs.setPane.scrollTop = 0;
    Stage.k.pg = 0;
    Stage.to('pg', 1, 180);
    Stage.to('gr', GROUPS.findIndex((g) => g[1].includes(page)), 260, 0, inOut);
    if (page === 'look') this.play(150);
    if (page === 'nearby') checkFirewall();
  },
  /** 위 미리보기가 한 번 움직인다. */
  play(wait) { Stage.put({ pv: 0 }); Stage.to('pv', 1, 1700, wait, linear); },
  /** 톱니를 눌러 열 때 / 닫을 때. */
  shown(on) {
    this.open = null;
    if (on) { Stage.put({ gr: GROUPS.findIndex((g) => g[1].includes(this.page)) }); if (this.page === 'look') this.play(200); checkFirewall(); } else this.saveName();
  },

  // ───────────── 줄 만들기 ─────────────

  row(name, sub, x) { return { key: name, name, sub: sub || '', pad: 0, dim: 1, menus: [], buttons: [], bold: true, ...x }; },
  sw(on, go) { return { sw: { on, go } }; },
  menu(id, now, list, go, off) {
    return {
      id, label: nameIn(list, now), open: this.open === id, off: !!off, top: this.up ? 'auto' : '38px', bottom: this.up ? '38px' : 'auto',
      toggle: (e) => {
        if (off) return;
        const q = e.currentTarget.getBoundingClientRect(), z = View.refs.setPane.getBoundingClientRect();
        this.up = z.bottom - q.bottom < list.length * 34 + 24;
        this.open = this.open === id ? null : id;
        Stage.run();
      },
      items: list.map(([v, label]) => ({ key: String(v), label, on: v === now, go: () => { this.open = null; if (v !== now) go(v); Stage.run(); } })),
    };
  },
  choose(id, now, list, go, off) { return { menus: [this.menu(id, now, list, go, off)] }; },
  btn(label, go, id) { return { key: label, label, go, id: id || null }; },

  rows() {
    const p = S.prefs, { row, btn } = this, x = p.xfer;
    const xfer = (patch) => savePrefs({ xfer: { ...S.prefs.xfer, ...patch } });
    const note = (patch) => savePrefs({ notify: { ...S.prefs.notify, ...patch } });
    switch (this.page) {
      case 'general': return [
        row('저장 위치', shortPath(S.outDir), { title: S.outDir, buttons: [btn('바꾸기', pickOutDir)] }),
        row('최근 전송 기록', '성공 · 실패 각각 최근 20개', { buttons: [btn('성공 지우기', () => Dialog.ask('clearOk')), btn('실패 지우기', () => Dialog.ask('clearBad'))] }),
        this.hotkeyRow(),
        row('로그', 'IP 주소가 들어 있어요. 공개하지 마세요.', { buttons: [btn('로그 폴더 열기', () => invoke('open_logs').catch((e) => toast(errText(e))))] }),
        ...(S.fwState && S.fwState !== 'unknown' ? [row('방화벽 허용 지우기', 'P2PS를 지우기 전에 눌러 주세요', { buttons: [btn('지우기', removeFirewall)] })] : []),
        row('초기화', '받은 파일은 지우지 않아요', { buttons: [btn('설정 초기화', () => Dialog.ask('reset'), 'reset-settings'), btn('완전 초기화', () => Dialog.ask('resetAll'), 'reset-all')] }),
      ];
      case 'look': return [row('화면 움직임', p.look.animate ? '' : '바뀐 모습만 바로 보여요', { ...this.sw(p.look.animate, () => this.look({ animate: !p.look.animate })), tall: true })];
      case 'notify': {
        const kid = (key, name) => row(name, '', { pad: 20, dim: p.notify.enabled ? 1 : 0.45, bold: false, ...this.sw(p.notify[key], async () => {
          if (!p.notify.enabled) return;
          await note({ [key]: !p.notify[key] });
          if (S.prefs.notify[key] && key !== 'whenFocused') sampleNotify(key);
        }) });
        return [
          row('창을 닫아도 계속 실행', '끝내려면 트레이 아이콘을 오른쪽 클릭하세요', this.sw(p.tray, async () => { await savePrefs({ tray: !p.tray }); if (!S.prefs.tray) toast(p.startup ? '창을 닫으면 P2PS가 꺼져요. 시작할 때 켜기도 껐어요.' : '창을 닫으면 P2PS가 꺼져요'); })),
          row('Windows를 시작할 때 트레이로 켜기', p.startup && S.startupBlocked ? 'Windows의 시작 앱 설정에서 꺼져 있어요' : p.startup ? '' : '켜면 창을 닫아도 계속 실행돼요', { bad: p.startup && S.startupBlocked, buttons: p.startup && S.startupBlocked ? [btn('다시 켜기', () => this.startup(true))] : [], ...this.sw(p.startup, () => this.startup(!p.startup)) }),
          row('알림', '', this.sw(p.notify.enabled, async () => { await note({ enabled: !p.notify.enabled }); if (S.prefs.notify.enabled) sampleNotify('done'); })),
          ...KINDS.map(([k, n]) => kid(k, n)), kid('whenFocused', 'P2PS를 보고 있을 때도 알림'),
        ];
      }
      case 'nearby': {
        const m = S.discover.mode, name = this.name === null ? S.nickname : this.name, fw = this.firewallRow();
        return [
          row('이 PC 이름', `상대 화면에 ${nameOf(cleanName(name))}@${S.deviceFull.slice(0, 6)}로 보여요`, { input: { value: name, type: (e) => { this.name = e.target.value; clearTimeout(this.nameAt); this.nameAt = setTimeout(() => this.saveName(true), 900); Stage.run(); }, done: () => this.saveName(), key: (e) => { if (e.key === 'Enter' && !e.isComposing) e.target.blur(); } } }),
          row('주변에 이 PC 보이기', m === 'ten-minutes' ? `${discoverMins()}분 남음` : m === 'while-open' ? 'P2PS를 끄면 꺼져요' : '켜면 같은 공유기의 PC가 티켓 없이 보낼 수 있어요', this.choose('vis', m, [['off', '끄기'], ['ten-minutes', '10분 동안'], ['while-open', '앱을 켜 둔 동안']], setDiscoverMode)),
          ...(fw ? [fw] : []),
        ];
      }
      case 'trusted': {
        const list = [...S.trusted].sort((a, b) => (b.expires > nowSec()) - (a.expires > nowSec()) || b.expires - a.expires);
        return [
          row('기기 추가', '티켓 없이 서로 보내요. 주고받을 때마다 기간이 다시 시작돼요.', { buttons: [btn('신뢰 티켓 만들기', () => Dialog.ticket(), 'trust-make'), btn('기기 추가', () => Dialog.add(), 'trust-add')] }),
          row('기본 기간', '', this.choose('days', p.trustDays, DAYS, (v) => this.care(p.trustDays, p.trustAuto, v, p.trustAuto, true, () => savePrefs({ trustDays: v })))),
          row('기본 받는 방식', '', this.choose('mode', p.trustAuto, MODES, (v) => this.care(p.trustDays, p.trustAuto, p.trustDays, v, true, () => savePrefs({ trustAuto: v })))),
          ...list.map((t) => this.deviceRow(t)),
          ...(list.length ? [] : [row('등록한 기기가 없어요', '', { bold: false })]),
        ];
      }
      case 'labs': {
        const pending = !(S.info && S.info.netForced) && x.net !== netMode();
        const flag = (key, name, sub) => row(name, sub, this.sw(!!x[key], () => xfer({ [key]: !x[key] })));
        return [
          row('시험용 설정이에요. 평소에는 그대로 두세요.', '', { bold: false, buttons: [btn('기본값으로', async () => { await savePrefs({ xfer: { ...XFER_DEFAULT } }); toast('기본값으로 돌렸어요'); })] }),
          row('연결 방식', pending ? `지금은 ${nameIn(NETS, netMode())}. 다시 시작하면 바뀌어요` : '', { ...this.choose('net', x.net, NETS, (v) => xfer({ net: v }), S.info.netForced), buttons: pending ? [btn('다시 시작', () => invoke('restart_app').catch((e) => toast(errText(e), 6000)))] : [] }),
          row('압축', '끄면 보내지도 받지도 않아요', this.sw(x.compress, async () => { await xfer({ compress: !x.compress }); if (!S.prefs.xfer.compress) toast('압축을 껐어요'); })),
          row('압축 방식', '', { ...this.choose('codec', x.codec, CODECS, (v) => xfer({ codec: v }), !x.compress), dim: x.compress ? 1 : 0.45 }),
          row('혼잡 제어', '보낼 때', this.choose('cc', x.cc, CCS, (v) => xfer({ cc: v }))),
          row('QUIC 창 크기', '', this.choose('win', x.window, WINDOWS, (v) => xfer({ window: v }))),
          row('보내는 속도 상한', '전송 중에 바꿔도 바로 적용돼요', this.choose('cap', x.limitMbps, LIMITS.some((l) => l[0] === x.limitMbps) ? LIMITS : [[x.limitMbps, `${x.limitMbps} Mbps`], ...LIMITS], (v) => xfer({ limitMbps: v }))),
          row('받은 파일 마무리', '받을 때', this.choose('finish', x.finish, FINISH, (v) => xfer({ finish: v }))),
          row('출처 표시 시점', '', this.choose('motw', x.motw, MOTW, (v) => xfer({ motw: v }))),
          flag('quicLog', 'QUIC 통계 기록'), flag('lanXz', 'LAN에서도 xz 쓰기'), flag('noBcj', '실행 파일 필터 끄기'), flag('noFastSwitch', '압축 레벨 천천히 바꾸기'),
          row('알림 시험', '', { ...this.choose('noted', this.noted, KINDS, (v) => { this.noted = v; }), buttons: [btn('알림 띄워 보기', () => sampleNotify(this.noted))] }),
          row('속도 시험', '파일 없이 네트워크만 재요', { buttons: [btn(this.bench.on ? '접기' : '시험하기', () => { this.bench.on = !this.bench.on; Stage.run(); }, 'bench-open')] }),
        ];
      }
      case 'about': return [
        row('이 PC', `${nameOf(S.nickname)}@${S.deviceFull.slice(0, 6)}`, { buttons: [btn(this.copied ? '복사했어요' : '기기 ID 복사', async () => { if (!(await copyText(S.deviceFull))) return; this.copied = true; Stage.run(); setTimeout(() => { this.copied = false; Stage.run(); }, 1800); })] }),
        row('기기 키 파일', S.info.keyFile),
        row('사용법', '', { buttons: [btn('다시 보기', () => Dialog.ask('tour1'), 'tour-again')] }),
        row('라이선스', 'MIT OR Apache-2.0'),
      ];
      default: return [];
    }
  },

  // ───────────── 시작할 때 켜기 · 단축키 (v0.7.1) ─────────────

  async startup(on) {
    try { S.prefs = await invoke('set_startup', { on }); if (on) S.startupBlocked = false; } catch (e) { toast(errText(e), 6000); }
    Stage.run();
  },
  hotkeyRow() {
    const h = S.prefs.hotkey, bad = h.on && !S.hotkeyOk && !this.keying;
    return this.row('단축키로 창 열기', bad ? '다른 프로그램이 쓰고 있어요. 다른 키로 바꿔 주세요.' : this.keying ? 'Ctrl이나 Alt를 넣어 세 개를 같이 누르세요. 그만두려면 Esc' : '다시 누르면 숨겨요. 다른 앱의 같은 단축키는 안 먹어요.', {
      bad, dim: 1, buttons: h.on ? [this.btn(this.keying || h.keys.replace(/\+/g, ' + '), () => this.keyStart(), 'hotkey')] : [], ...this.sw(h.on, () => this.setKey(!h.on, h.keys)),
    });
  },
  async setKey(on, keys) {
    try { S.prefs = await invoke('set_hotkey', { on, keys }); S.hotkeyOk = on; } catch (e) { toast(errText(e), 6000); S.hotkeyOk = await invoke('hotkey_pause', { pause: false }); }
    Stage.run();
  },
  /** 새 단축키를 누르기를 기다린다. 그동안 지금 단축키는 멈춘다. */
  keyStart() {
    if (this.keying) { this.keyEnd(); return; }
    this.keying = '키를 누르세요';
    invoke('hotkey_pause', { pause: true });
    Stage.run();
  },
  async keyEnd() {
    if (!this.keying) return;
    this.keying = '';
    Stage.run();
    S.hotkeyOk = await invoke('hotkey_pause', { pause: false });
    Stage.run();
  },
  keyDown(e) {
    e.preventDefault();
    e.stopPropagation();
    if (e.repeat) return;
    if (e.key === 'Escape') { this.keyEnd(); return; }
    const mods = [e.ctrlKey && 'Ctrl', e.altKey && 'Alt', e.shiftKey && 'Shift'].filter(Boolean);
    // 한글 입력 중에도 같은 자리의 키로 읽는다
    const m = /^(?:Key([A-Z])|Digit(\d)|(F(?:[1-9]|1[0-2])))$/.exec(e.code), key = m && (m[1] || m[2] || m[3]);
    if (!key) { this.keying = mods.length ? `${mods.join(' + ')} + …` : '키를 누르세요'; Stage.run(); return; }
    this.keying = '';
    this.setKey(true, [...mods, key].join('+'));
  },

  // ───────────── 기기 프로필 (v0.7.1) ─────────────

  async face(patch) {
    const had = S.prefs.look.colors, me = { ...S.prefs.me, ...patch };
    // 색을 골랐는데 화면이 기본 색이면 보이지 않으므로 같이 바꾼다
    const turn = patch.color && had === 'default';
    if (turn) Stage.look = { ...Stage.look, colors: 'device' };
    S.prefs = { ...S.prefs, me };
    meChanged();
    await savePrefs({ me, ...(turn ? { look: { ...S.prefs.look, colors: 'device' } } : {}) });
    meChanged();
    if (turn) toast("화면 색도 '기기 색'으로 바꿨어요");
  },
  profile(t) {
    const me = S.prefs.me, base = Stage.dark ? THEMES.dark : THEMES.light, c = me.color ? onBg(me.color, t.bg) : base.blue, known = FACES.some(([v]) => v === me.color);
    return {
      name: Stage.me.name, code: S.deviceFull.slice(0, 6), icon: iconOf(Stage.me.kind), c, f: hexmix(t.bg, c, Stage.dark ? 0.17 : 0.14),
      icons: [['auto', '자동'], ['laptop', '노트북'], ['desktop', '모니터'], ['tower', '데스크톱'], ['tablet', '태블릿'], ['server', '서버']].map(([k, name]) => { const on = me.icon === k; return { k, name: k === 'auto' ? `자동 (${Stage.me.auto === 'laptop' ? '노트북' : '모니터'})` : name, on, icon: k === 'auto' ? '' : iconOf(k), text: k === 'auto' ? '자동' : '', bd: on ? c : t.edge, bg: on ? hexmix(t.bg, c, 0.15) : 'transparent', fg: on ? t.text : t.muted, go: () => this.face({ icon: k }) }; }),
      colors: [['', '기본'], ...FACES].map(([v, name]) => { const on = me.color === v; return { c: v || 'none', name, on, show: v ? onBg(v, t.bg) : `linear-gradient(135deg, ${base.blue} 50%, ${base.teal} 50%)`, bd: on ? t.text : 'transparent', go: () => this.face({ color: v }) }; }),
      any: me.color && !known ? t.text : 'transparent', anyShow: me.color && !known ? onBg(me.color, t.bg) : 'conic-gradient(#e06c75, #d9ac5c, #7fb069, #58ada5, #7f9cd0, #a98bd6, #e06c75)', value: me.color || '#7f9cd0', type: (e) => this.face({ color: e.target.value.toLowerCase() }),
    };
  },

  firewallRow() {
    const { row, btn } = this, text = { blocked: '막고 있어 느릴 수 있어요', cancel: '막고 있어 느릴 수 있어요', asking: "Windows 확인 창에서 '예'를 눌러 주세요", managed: '회사나 학교에서 관리하는 PC라 바꿀 수 없어요' }[S.fw];
    if (!text && S.fwState !== 'ok') return null; // 상태를 모르면 줄을 숨긴다
    return row('Windows 방화벽', text || '허용했어요 · 같은 공유기의 PC만', { buttons: S.fw === 'blocked' || S.fw === 'cancel' ? [btn('고치기', fixFirewall)] : [] });
  },

  deviceRow(t) {
    const { btn } = this, id = t.id, valid = t.expires > nowSec(), dev = { icon: iconOf(faceOf(id).kind), code: id.slice(0, 6) };
    const set = async (cmd, args) => { try { S.trusted = await invoke(cmd, args); Stage.run(); } catch (e) { toast(errText(e)); } };
    if (!valid) return this.row(nameOf(t.name), '기간 끝남', { key: id, dev, buttons: [btn('다시 신청', () => Dialog.request({ id, name: t.name })), btn('지우기', () => invoke('trust_remove', { peer: id }))] });
    return this.row(nameOf(t.name), daysLeft(t), {
      key: id, dev,
      menus: [
        this.menu(`d${id}`, t.days, DAYS, (v) => this.care(t.days, t.autoAccept, v, t.autoAccept, false, () => set('trust_set_days', { peer: id, days: v }))),
        this.menu(`m${id}`, t.autoAccept, MODES, (v) => this.care(t.days, t.autoAccept, t.days, v, false, () => set('trust_set_auto', { peer: id, auto: v }))),
      ],
      buttons: [btn('해제', async () => { await invoke('trust_remove', { peer: id }); toast('해제했어요'); })],
    });
  },
  /** 바로 받기 · 무제한은 고르는 순간 한 번 물어본다. 취소하면 값이 그대로다. */
  care(d0, a0, d1, a1, base, go) {
    const long = d1 === 0 && d0 !== 0, auto = a1 && !a0;
    if (!long && !auto) { go(); return; }
    Dialog.ask(d1 === 0 && a1 ? 'both' : long ? 'forever' : 'auto', { yes: go, who: base ? '새로 등록하는 기기가' : '이 기기가' });
  },

  look(patch) {
    savePrefs({ look: { ...S.prefs.look, ...patch } });
    Stage.look = { ...Stage.look, ...patch };
    this.play(150);
  },
  /** 정보의 로고를 2초 안에 다섯 번: 선 발사 ↔ 선 잇기. 화면 읽기 도구에는 알리지 않는다. */
  tapLogo() {
    const now = performance.now();
    this.taps = [...this.taps.filter((t) => now - t < 2000), now];
    if (this.taps.length >= 3) Stage.bump('kl', 0, 420);
    if (this.taps.length < 5) return;
    this.taps = [];
    const on = Stage.look.motion !== 'shot', motion = on ? 'shot' : 'line';
    Stage.look = { ...Stage.look, motion };
    savePrefs({ look: { ...S.prefs.look, motion } });
    this.egg = on ? '이제 선을 발사해요' : '선 잇기로 돌아왔어요';
    clearTimeout(this.eggAt);
    this.eggAt = setTimeout(() => { this.egg = ''; Stage.run(); }, 2600);
  },

  /** 이름은 멈추면 저장한다. `typing`이면 칸의 글은 건드리지 않는다. */
  async saveName(typing) {
    clearTimeout(this.nameAt);
    const name = this.name;
    if (name === null) return;
    if (!typing) this.name = null;
    if (cleanName(name) === S.nickname) return;
    try {
      const r = await invoke('set_nickname', { name });
      S.nickname = r.nickname;
      S.handle = r.handle;
      meChanged();
    } catch (e) { toast(errText(e)); }
  },

  // ───────────── 속도 시험 ─────────────

  benchValues() {
    const b = this.bench;
    if (!b.on || this.page !== 'labs') return null;
    const map = new Map(S.nearby.map((d) => [d.id, d.name]));
    for (const t of S.trusted) if (t.expires > nowSec() && !map.has(t.id)) map.set(t.id, t.name);
    const list = [...map].map(([id, name]) => [id, `${nameOf(name)}@${id.slice(0, 6)}`]);
    if (!map.has(b.target)) b.target = list.length ? list[0][0] : '';
    const best = Math.max(0, ...S.bench.map((r) => r.mbps)), off = !list.length || S.benchRunning, short = (s) => s.replace('창 ', '');
    return {
      menus: [this.menu('bt', b.target, list.length ? list : [['', '고를 수 있는 PC가 없어요']], (v) => { b.target = v; }, off), this.menu('bs', b.size, [[104857600, '100 MB'], [314572800, '300 MB'], [1073741824, '1 GB']], (v) => { b.size = v; }, S.benchRunning), this.menu('bl', b.secs, [[10, '최대 10초'], [20, '최대 20초'], [60, '최대 60초']], (v) => { b.secs = v; }, S.benchRunning)],
      off, running: S.benchRunning, live: b.live, one: () => { if (!off) this.runBench([null]); }, all: () => { if (!off) this.runBench(CCS.slice(1).map((c) => c[0])); }, stop: () => { b.stop = true; invoke('bench_cancel'); },
      rows: S.bench.map((r, i) => ({ i, best: r.mbps === best && best > 0, mbps: fmtMbps(r.mbps), cc: r.cc, sub: `RTT ${r.rttMs.toFixed(1)} ms(최소 ${r.rttMinMs.toFixed(1)}) · 손실 ${r.lossPct.toFixed(2)}% · ${PATHS[r.path] || r.path} · 창 ${short(r.window)}/${short(r.peerWindow)}${r.limitMbps ? ` · 상한 ${r.limitMbps} Mbps` : ''} · ${hb(r.bytes)}`, who: `${r.peer} · ${(r.at || '').slice(5, 16)}` })),
      clear: S.bench.length ? async () => { await invoke('bench_clear'); S.bench = []; Stage.run(); } : null,
    };
  },
  async runBench(ccs) {
    const b = this.bench;
    if (!b.target || S.benchRunning) return;
    S.benchRunning = true;
    b.stop = false;
    try {
      for (const cc of ccs) {
        if (b.stop) break;
        this.benchLabel = nameIn(CCS, cc || S.prefs.xfer.cc);
        b.live = `${this.benchLabel}로 연결하는 중`;
        Stage.run();
        try {
          S.bench = [await invoke('bench_run', { target: b.target, bytes: b.size, secs: b.secs, cc }), ...S.bench].slice(0, 30);
        } catch (e) { toast(`속도 시험: ${errText(e)}`, 8000); break; }
      }
    } finally { S.benchRunning = false; b.live = ''; Stage.run(); }
  },

  // ───────────── 그리기 ─────────────

  values(t) {
    const { st, gr, pg, pv, kl } = Stage.k, L = Stage.L, look = Stage.look, page = this.page, g = GROUPS.findIndex((x) => x[1].includes(page));
    if (st <= 0.01 || Stage.sheetNow !== 'set') return { set: null };
    const base = Stage.dark ? THEMES.dark : THEMES.light, shoot = look.motion === 'shot';
    const len = shoot ? fall(clamp((pv - 0.3) / 0.09)) : inOut(clamp((pv - 0.1) / 0.55)), hit = shoot && pv > 0.39 && pv < 0.75 ? damp((pv - 0.39) / 0.36) * 12 : 0, end = clamp((pv - 0.72) / 0.12), x = 476 + hit;
    
    return {
      set: {
        o: r2(st), subY: r2(-45 * (1 - st)), subX: r2(lerp(0, 104, gr)), pgO: r2(pg), pgY: r2(8 * (1 - pg)), title: PAGES[page][0], isLook: page === 'look', isAbout: page === 'about', close: (e) => { if (this.open && !e.target.closest('.menu')) { this.open = null; Stage.run(); } },
        groups: GROUPS.map(([name, pages], i) => ({ name, on: i === g, fg: i === g ? t.text : t.muted, go: () => { if (i !== g) this.turn(pages[0]); } })),
        navs: GROUPS[g][1].map((id) => ({ id, name: PAGES[id][0], icon: PAGES[id][1], on: id === page, fg: id === page ? t.text : t.muted, w: id === page ? 600 : 400, bar: id === page ? t.blue : 'transparent', go: () => this.turn(id) })),
        rows: this.rows().map((q, i) => ({ ...q, minH: q.tall ? 74 : 60, w: q.bold ? 600 : 400, line: i || page === 'look' || page === 'about' || page === 'nearby' ? t.line : 'transparent', sw: q.sw ? { ...q.sw, bg: q.sw.on ? t.btn : t.inline } : null })),
        bench: this.benchValues(), logoX: r2(kl * 7), tap: () => this.tapLogo(), ver: this.egg || `${S.info.version} · 테스트 빌드${S.info.tempKey ? ' · 임시 키' : ''}`,
        themes: [['system', 'Windows와 같게'], ['light', '밝게'], ['dark', '어둡게']].map(([v, name]) => { const on = S.prefs.theme === v; return { name, on, bg: on ? t.hot : 'transparent', bd: on ? t.blue : t.edge, fg: on ? t.text : t.muted, go: () => savePrefs({ theme: v }) }; }),
        colors: [['default', '기본'], ['violet-pink', '보라 · 분홍'], ['green-yellow', '초록 · 노랑'], ['orange-sky', '주황 · 하늘'], ['device', '기기 색']].map(([v, name]) => { const c = dress(base, v === 'device' ? [Stage.me.color || base.blue, Stage.me.color && !apart(Stage.me.color, base.teal) ? base.blue : base.teal] : PAIRS[v]), on = look.colors === v; return { name, on, a: c.blue, b: c.teal, label: v === 'device' ? '기기 색' : '', bd: on ? t.text : 'transparent', go: () => this.look({ colors: v }) }; }),
        device: look.colors === 'device', goProf: () => this.turn('nearby'), prof: page === 'nearby' ? this.profile(t) : null, check: { on: look.check, bg: look.check ? t.btn : t.inline, go: () => this.look({ check: !look.check }) },
        pv: { d: `M104 44H${r2(x)}`, w: r2(4 + (shoot && pv < 0.42 ? 2 : 0)), dash: `${r2(len * 100)} 200`, o: len > 0.01 ? 1 : 0, base: shoot ? 0 : 1, x: r2(x), fill: r2(end), chk: look.check && end > 0.5, left: (L.paneW - 580) / 2, icon: LAPTOP },
      },
    };
  },
};

// ───────────── 화면이 부르는 일 ─────────────

function panelChanged(name) {
  Settings.shown(name === 'set');
  if (name === 'rec') refreshRecords();
}

async function savePrefs(patch) {
  S.prefs = { ...S.prefs, ...patch };
  Stage.run();
  try {
    S.prefs = await invoke('set_prefs', { prefs: S.prefs });
  } catch (e) {
    toast(errText(e), 7000);
  }
  Stage.run();
  return S.prefs;
}

/** 어떤 알림인지 한 번 보여 준다. 연달아 누르면 2초에 한 번만 뜬다. */
const sampleNotify = (kind) => invoke('notify_test', { kind }).catch((e) => toast(errText(e)));

async function pickOutDir() {
  try {
    const p = await invoke('pick_folder', { start: S.outDir });
    if (p) { S.outDir = p; Stage.run(); }
  } catch (e) {
    toast(errText(e), 6000);
  }
}

async function removeFirewall() {
  try {
    const r = await invoke('firewall_remove');
    gotFirewall(r.status.state);
    if (r.outcome === 'done') { S.hiddenBars.add('fw-blocked'); renderBar(); toast('방화벽 허용을 지웠어요'); } else if (r.outcome === 'managed') toast('회사나 학교에서 관리하는 PC라 바꿀 수 없어요'); else if (r.outcome === 'failed') toast('방화벽 설정을 바꾸지 못했어요');
  } catch (e) { toast(errText(e), 6000); }
}

/** 화면 미리 보기용 이름 정리 (진짜 정리는 Rust가 한다). */
function cleanName(v) {
  return v.normalize('NFC')
    .replace(/[\u0000-\u001f\u007f-\u009f\u200e\u200f\u202a-\u202e\u2066-\u2069\u00ad\u115f\u1160\u180e\u200b-\u200d\u2060-\u2064\u2800\u3164\ufeff\uffa0@＠]/g, '')
    .split(/\s+/).filter(Boolean).join(' ')
    .slice(0, 20).trimEnd();
}

on('bench:progress', (p) => {
  Settings.bench.live = `${Settings.benchLabel} · ${hb(p.sent)} 보냄 · ${fmtMbps(p.mbps)} · RTT ${p.rttMs.toFixed(1)} ms · ${Math.round(p.secs)}초`;
  Stage.run();
});
on('bench:incoming', (p) => toast(`${p.handle.split('@')[0]}에서 속도 시험 중이에요. 받은 데이터는 저장하지 않아요.`, 6000));
on('bench:incoming-done', () => toast('속도 시험이 끝났어요'));
