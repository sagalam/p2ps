'use strict';
// 작은 창 (v0.7.1, 시안 B 세로형 280×420): 보내기·받기만. 위 = 보내는 쪽, 아래 = 받는 쪽.
// 하던 일은 모두 Stage가 그대로 들고 있고 여기서는 다른 모양으로 그리기만 한다. 그래서 전송하는 중에 바꿔도 이어진다.
// 창 크기 · 맨 위에 고정 · 자리는 Rust(mini.rs)가 맡는다.

/** 동그라미 자리 [왼쪽, 위, 지름]. */
const SPOT = { sendHome: [94, 130, 92], recvHome: [94, 116, 92], pick: [18, 54, 48], top: [24, 50, 56], bottom: [24, 232, 56], from: [24, 60, 56], to: [24, 270, 56] };
const PIN = { on: 'M8 3.5h8M9.2 3.5l.6 6.2L6.5 13v2h11v-2l-3.3-3.3.6-6.2M12 15v6', off: 'M4 4l16 16M9.4 6l.4 3.7L6.5 13v2h8.5M9 3.5h7M14.8 3.5l-.6 6.2 2.3 2.3M12 15v6' };

const Mini = {
  on: false,
  pin: true,
  busy: false,

  /** 켤 때 지난번 모습. */
  begin(m) { if (!m) return; Object.assign(this, { on: m.on, pin: m.pin }); this.fit(); },
  fit() {
    document.documentElement.toggleAttribute('data-mini', this.on);
    Stage.L = place(window.innerWidth, window.innerHeight);
    Stage.at = Stage.goal = Stage.snap(Stage.at);
    Stage.settle();
    Stage.run();
  },
  /** 작은 창 ↔ 큰 창. 창 크기가 바뀌는 동안은 화면을 비워 두 모습이 섞여 보이지 않게 한다. */
  async set(on) {
    if (this.busy || on === this.on || Stage.first) return;
    this.busy = true;
    const root = document.documentElement, wait = (ms) => new Promise((r) => setTimeout(r, ms));
    Settings.open = null;
    Stage.shut();
    root.toggleAttribute('data-swap', true);
    try {
      if (!Stage.still()) await wait(90);
      Object.assign(this, await invoke('set_mini', { on }));
      await wait(30);
    } catch (e) { toast(errText(e), 6000); }
    this.fit();
    root.toggleAttribute('data-swap', false);
    this.busy = false;
  },
  async flipPin() {
    try {
      this.pin = (await invoke('set_pin', { pin: !this.pin })).pin;
      toast(this.pin ? '맨 위에 고정했어요' : '고정을 풀었어요', 1600);
    } catch (e) { toast(errText(e), 6000); }
    Stage.run();
  },

  // 제목 표시줄이 없으니 어디를 잡고 끌어도 창이 움직인다 (티켓 칸과 목록의 스크롤 막대는 빼고).
  down(e) { this.grab = e.button === 0 && !e.target.closest('input') && !e.target.classList.contains('mlist') ? { x: e.clientX, y: e.clientY } : null; },
  move(e) {
    const g = this.grab;
    if (!g || !e.buttons) { this.grab = null; return; }
    if (Math.hypot(e.clientX - g.x, e.clientY - g.y) < 5) return;
    this.grab = null;
    invoke('mini_drag');
  },

  /** 누르면 고르고 다시 누르면 내린다. 두 번 빠르게 누르면 바로 보낸다. */
  pick(d, e) {
    if (Stage.view !== 'pick') return;
    if (e.detail !== 2) { Stage.toggle(d); return; }
    if (Stage.sel !== d) Stage.toggle(d);
    Stage.on.send();
  },

  values(t) {
    if (!this.on) return { wide: true, mini: null };
    const v = Stage.view, k = Stage.k, on = Stage.on, recv = Stage.recvSide(), me = Stage.me, sel = Stage.sel, B = Stage.bad;
    const taking = v === 'offer' && !!Stage.receiving, home = v === 'send' || v === 'drag', ticket = v === 'ticket';
    const code = ['code', 'ask', 'await', 'offer'].includes(v) && !taking, bad = ['fail', 'declined', 'rfail', 'rpart', 'denied'].includes(v), move = !bad && (taking || ['moving', 'done', 'rmoving', 'rdone'].includes(v)), done = v === 'done' || v === 'rdone';
    const spot = (s) => ({ x: s[0], y: s[1], s: s[2] }), far = move || bad;
    const a = far ? SPOT.from : SPOT.top, b = far ? SPOT.to : SPOT.bottom;
    const btn = (id, label, go, look) => ({ id, label, go, cls: `b h40 ${look || 'line'}` });
    const mine = { name: me.name, sub: '이 PC', on: true };
    const peer = recv ? { name: Stage.peerName || '보내는 PC', sub: !Stage.peerName ? '' : far ? '보내는 PC' : Stage.peerSub, icon: Stage.peerIcon, on: ticket ? !!Stage.ticket.trim() : true }
      : { name: sel ? sel.name : '', sub: code ? Stage.peerSub : '받는 PC', icon: sel ? sel.icon : DESKTOP, on: true };

    // 이어지는 선. 확인 코드 칸은 큰 창처럼 준비된 쪽부터 절반씩 찬다: 티켓으로 보낼 때는 받는 쪽(아래)부터.
    const cut = (d, x) => ({ d, dash: `${r2(x * 100)} 200`, o: x < 0.005 ? 0 : 1 }), up = v === 'ask', y0 = 118, y1 = ticket ? 166 : 214;
    const side = (x, q) => (up ? `M52 ${y1}H${x + q}Q${x} ${y1} ${x} ${y1 - 10}V${y0 + 10}Q${x} ${y0} ${x + q} ${y0}H52` : `M52 ${y0}H${x + q}Q${x} ${y0} ${x} ${y0 + 10}V${y1 - 10}Q${x} ${y1} ${x + q} ${y1}H52`);
    const [s1, box, s2] = recv ? [k.r, k.b, k.a] : [k.cl, k.cb, k.cr];
    const lines = {
      base: ticket ? `${peer.on ? 'M52 106V118' : ''}M52 166V232` : 'M52 106V118M52 214V232', box: side(24, 10) + side(256, -10),
      s1: cut(up ? 'M52 118V106' : 'M52 106V118', s1), l: cut(side(24, 10), box), r: cut(side(256, -10), box), s2: cut(up ? 'M52 232V214' : `M52 ${y1}V232`, s2),
    };
    const at = 116 + 154 * clamp(B.at, 0.1, B.line === 'full' ? 1 : 0.9);
    const bar = {
      d: 'M52 116V270', dash: `${r2(done || bad ? 100 : Stage.pct)} 200`, o: (bad && B.line === 'full') || (move && (done || (Stage.started && Stage.pct > 0))) ? 1 : 0, go: Stage.started ? 'stroke-dasharray 0.5s linear' : 'none',
      cut: bad && B.line === 'cut', cutD: `M52 116V${r2(at)}`, c: bad && B.line === 'dash' ? t.inline : bad && B.line === 'none' ? 'transparent' : t.line, dots: bad && B.line === 'dash' ? '5 6' : 'none', w: bad && B.line === 'dash' ? 2 : 4,
      cross: bad && (B.line === 'cut' || B.line === 'dash'), y: r2(at - 14),
    };

    const offer = Stage.offer, name = peer.name;
    const say = !code ? null : {
      code: { warn: '받는 PC에도 같은 코드가 보여야 해요', title: Stage.phase ? '받는 PC의 답을 기다리는 중' : '연결하는 중', sub: '' },
      ask: { warn: '받는 PC와 코드가 다르면 거절하세요', title: `${name} 연결 요청`, sub: '' },
      await: { warn: '보내는 PC와 코드가 다르면 그만두세요', title: '보내는 PC의 허용을 기다리는 중', sub: '' },
      offer: { warn: offer.warn, title: offer.text || offer.wait, sub: offer.block || offer.place || (offer.renamed ? '일부 파일은 이름을 바꿔 저장해요' : '') },
    }[v];
    let buttons = [];
    if (v === 'code') buttons = [btn('push-stop', '그만두기', on.stopPush)];
    else if (v === 'ask') buttons = [btn('ask-no', '거절', on.deny), btn('ask-yes', '허용', on.permit, 'send')];
    else if (v === 'await') buttons = [btn('await-stop', '그만두기', on.stop)];
    else if (code && !offer.auto && !offer.wait) buttons = [btn('offer-no', '안 받기', on.refuse), offer.block ? btn('offer-move', '저장 위치 바꾸기', on.movePlace) : btn('offer-yes', '받기', on.allow, 'recv')];
    else if (v === 'done') buttons = [btn('send-end', '처음으로', () => on.leave('send'), 'send')];
    else if (v === 'rdone') buttons = [btn('recv-folder', '폴더 열기', on.folder), btn('recv-end', '처음으로', () => on.leave('recv'), 'recv')];
    else if (move) buttons = [btn(recv ? 'recv-end' : 'send-end', '그만두기', on.stop)];
    else if (bad) buttons = [...(B.folder ? [btn('bad-folder', '폴더 열기', on.folder)] : []), btn('bad-home', '처음으로', on.home, recv ? 'recv' : ''), ...(recv ? [] : [btn('bad-again', '다시 보내기', on.again, 'send')])];
    else if (ticket && Stage.linking && Stage.slow) buttons = [btn('link-stop', '그만두기', on.stop)];

    const devs = Stage.devs.filter((d) => !d.temp), info = Stage.bar, hint = !ticket ? '' : Stage.ticketErr || (Stage.linking ? Stage.slow : Stage.auto ? '복사해 둔 티켓을 넣었어요' : '');
    return { wide: false, mini: {
      grab: (e) => this.down(e), drag: (e) => this.move(e),
      stuck: Stage.stuck(), dim: Stage.stuck() ? 0.45 : 1, tabX: recv ? 59 : 0, tabW: recv ? 46 : 59, tabC: recv ? t.teal : t.blue, sendFg: recv ? t.muted : t.text, recvFg: recv ? t.text : t.muted,
      pin: this.pin, pinIcon: this.pin ? PIN.on : PIN.off, pinText: this.pin ? '맨 위 고정 풀기' : '맨 위에 고정', pinFg: this.pin ? t.blue : t.muted, flip: () => this.flipPin(), grow: () => this.set(false), close: () => invoke('close_window'),
      bar: info && ((home && !info.recv) || v === 'recv') ? { text: info.text, btn: info.btn, go: info.go, fg: t[info.tone], close: info.close } : null,
      vSend: !recv, vRecv: recv, s: spot(home ? SPOT.sendHome : v === 'pick' ? SPOT.pick : a), r: spot(v === 'recv' ? SPOT.recvHome : b),
      home, drag2: v === 'drag', title: v === 'drag' ? '여기에 놓으세요' : '파일 고르기', sub: v === 'drag' ? Stage.drop : '이 창에 끌어다 놓아도 돼요', recvHome: v === 'recv', ticket,
      pick: v === 'pick', none: !devs.length, tk: Stage.waiting ? `${Stage.refused ? '거절했어요 · ' : ''}받는 PC를 기다리는 중` : devs.length ? '혹은 티켓으로 보내기' : '티켓으로 보내기', tkFg: Stage.waiting ? t.text : t.muted, tkBd: Stage.waiting ? t.blue : t.edge,
      devs: devs.map((d) => { const is = d === sel, c = is ? t.teal : Stage.look.colors === 'device' && d.color ? onBg(d.color, t.bg) : t.inline; return { id: d.id, name: d.name, code: d.code, sub: d.gone ? '지금은 안 보여요' : d.sub, icon: d.icon, on: is, ring: c, fg: is ? t.teal : t.text, bg: is ? t.rhot : 'transparent', label: `${d.name} @${d.code}, ${d.sub}`, go: (e) => this.pick(d, e) }; }),
      nodes: code || far || ticket, top: recv ? peer : mine, bottom: recv ? mine : peer, ay: a[1], by: b[1], peerY: (recv ? a : b)[1], peerC: recv ? t.blue : t.teal, peerBg: recv ? t.hot : done ? t.rhot : t.bg, peerO: peer.on ? 1 : 0, topO: recv && !peer.on ? 0 : 1, check: done && Stage.look.check, part: v === 'rpart', checkY: b[1] + 38,
      code: !!say, codeId: recv ? 'recv-code' : 'send-code', say, lines, link: code || ticket, far, bar2: bar, half: ticket ? k.b > 0 : true,
      text: move ? { big: v === 'done' ? '다 보냈어요' : v === 'rdone' ? '다 받았어요' : Stage.big, small: Stage.small, note: Stage.note, size: done ? 20 : 30, id: recv ? 'recv-big' : 'send-big', sid: recv ? 'recv-small' : 'send-small' } : bad ? { big: B.title, small: B.why, note: B.todo, size: 17, id: 'bad-title', sid: 'bad-why' } : null,
      buttons, hint, hintFg: Stage.ticketErr ? t.red : t.muted, subFg: offer.block ? t.red : t.muted,
    } };
  },
};
