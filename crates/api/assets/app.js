/* ============================================================
   IM 控制台 · 前端逻辑（无框架、无构建）

   两条原则：
   1. 所有插入 DOM 的服务端数据都过 esc()。这页能封号、能下架内容，
      一个存储型 XSS 的后果比普通页面大得多。
   2. 后端不可达时明确进入「演示数据」并在页面上标出来，绝不把它
      伪装成真实数据。
   ============================================================ */
(() => {
  'use strict';

  const $ = (sel, root = document) => root.querySelector(sel);
  const FILE_MODE = location.protocol === 'file:';
  const TOKEN_KEY = 'im.console.token';

  const state = {
    token: sessionStorage.getItem(TOKEN_KEY) || '',
    me: sessionStorage.getItem('im.console.me') || '',
    view: 'overview',
    demo: FILE_MODE,
    loaded: false,
    users: { offset: 0, rows: [], total: 0, q: '', status: '' },
    channels: { offset: 0, rows: [], total: 0, q: '', archived: false },
    posts: { offset: 0, rows: [], total: 0, q: '', status: '' },
    audit: { offset: 0, rows: [] },
  };

  /* ---------------------------------------------------------- 工具 */

  const esc = (v) =>
    String(v == null ? '' : v)
      .replace(/&/g, '&amp;')
      .replace(/</g, '&lt;')
      .replace(/>/g, '&gt;')
      .replace(/"/g, '&quot;')
      .replace(/'/g, '&#39;');

  const nf = new Intl.NumberFormat('zh-CN');

  function num(n) {
    if (n == null) return '—';
    if (n >= 1000000) return (n / 10000).toFixed(0) + ' 万';
    return nf.format(n);
  }

  function rel(ts) {
    if (!ts) return '—';
    const diff = Date.now() - ts;
    if (diff < 60000) return '刚刚';
    if (diff < 3600000) return Math.floor(diff / 60000) + ' 分钟前';
    if (diff < 86400000) return Math.floor(diff / 3600000) + ' 小时前';
    if (diff < 86400000 * 30) return Math.floor(diff / 86400000) + ' 天前';
    return new Date(ts).toLocaleDateString('zh-CN');
  }

  function when(ts) {
    if (!ts) return '—';
    return new Date(ts).toLocaleString('zh-CN', {
      month: '2-digit', day: '2-digit', hour: '2-digit', minute: '2-digit',
    });
  }

  function duration(secs) {
    if (secs == null) return '—';
    const s = Math.max(0, Math.floor(secs));
    const d = Math.floor(s / 86400);
    const h = Math.floor((s % 86400) / 3600);
    const m = Math.floor((s % 3600) / 60);
    if (d) return d + ' 天 ' + h + ' 小时';
    if (h) return h + ' 小时 ' + m + ' 分';
    return m + ' 分钟';
  }

  function initial(name) {
    const s = String(name || '?').trim();
    return s ? s.slice(0, 1).toUpperCase() : '?';
  }

  let toastTimer = 0;
  function toast(msg, bad) {
    const el = $('#toast');
    el.textContent = msg;
    el.classList.toggle('is-bad', !!bad);
    el.classList.add('is-on');
    clearTimeout(toastTimer);
    toastTimer = setTimeout(() => el.classList.remove('is-on'), 3200);
  }

  function debounce(fn, ms) {
    let t = 0;
    return (...args) => {
      clearTimeout(t);
      t = setTimeout(() => fn(...args), ms);
    };
  }

  /* ---------------------------------------------------------- 接口 */

  class ApiError extends Error {
    constructor(status, detail, code) {
      super(detail || '请求失败');
      this.status = status;
      this.code = code;
    }
  }

  async function api(path, opts = {}) {
    if (state.demo) return demoApi(path, opts);

    const init = {
      method: opts.method || 'GET',
      headers: { accept: 'application/json' },
    };
    if (state.token) init.headers.authorization = 'Bearer ' + state.token;
    if (opts.body !== undefined) {
      init.headers['content-type'] = 'application/json';
      init.body = JSON.stringify(opts.body);
    }

    let resp;
    try {
      resp = await fetch('/v1' + path, init);
    } catch (e) {
      // 网络层失败（后端没起、代理断了）。切换到演示模式并明确告知，
      // 而不是留一个空白页面让人以为接口返空。
      enterDemo('后端不可达，已切换到演示数据');
      return demoApi(path, opts);
    }

    const text = await resp.text();
    let data = null;
    try { data = text ? JSON.parse(text) : null; } catch (_) { data = null; }

    if (!resp.ok) {
      const detail = (data && (data.detail || data.title)) || '请求失败（' + resp.status + '）';
      const err = new ApiError(resp.status, detail, data && data.code);
      if (resp.status === 401) {
        logout(true);
        showLogin('登录已过期，请重新登录');
      }
      throw err;
    }
    return data;
  }

  function enterDemo(reason) {
    if (state.demo) return;
    state.demo = true;
    $('#demoBar').hidden = false;
    $('#envDot').className = 'dot dot-warn';
    $('#envLabel').textContent = '演示数据';
    if (reason) toast(reason);
  }

  /* ---------------------------------------------------------- 演示数据 */

  const demoUsers = [
    { id: 'usr_01', handle: 'linzhi', email: 'linzhi@example.com', display_name: '林知', status: 'active', sessions: 3, created_at: '2026-11-02T09:12:00Z' },
    { id: 'usr_02', handle: 'kaiwen', email: 'kaiwen@example.com', display_name: '凯文', status: 'active', sessions: 1, created_at: '2026-11-18T14:40:00Z' },
    { id: 'usr_03', handle: 'suyi', email: 'suyi@example.com', display_name: '苏亦', status: 'suspended', sessions: 0, created_at: '2026-10-21T08:05:00Z' },
    { id: 'usr_04', handle: 'tangmu', email: 'tangmu@example.com', display_name: '唐慕', status: 'active', sessions: 2, created_at: '2026-12-01T11:22:00Z' },
    { id: 'usr_05', handle: 'heyan', email: 'heyan@example.com', display_name: '何言', status: 'banned', sessions: 0, created_at: '2026-09-14T19:31:00Z' },
    { id: 'usr_06', handle: 'qiuqiu', email: 'qiu@example.com', display_name: '秋秋', status: 'active', sessions: 4, created_at: '2026-12-04T07:48:00Z' },
  ];

  const demoChannels = [
    { id: 'chn_01', guild_id: 'gld_01', guild_name: '远山书院', kind: 'text', name: 'general', topic: '书院大厅', is_private: false, last_seq: 18422, members: 412, messages: 18390, archived: false, created_at: '2026-06-02T10:00:00Z' },
    { id: 'chn_02', guild_id: 'gld_01', guild_name: '远山书院', kind: 'announcement', name: '公告', topic: '只读', is_private: false, last_seq: 96, members: 412, messages: 96, archived: false, created_at: '2026-06-02T10:04:00Z' },
    { id: 'chn_03', guild_id: 'gld_02', guild_name: '潮汐公会', kind: 'text', name: 'raid-planning', topic: '团本排期', is_private: true, last_seq: 3204, members: 38, messages: 3200, archived: false, created_at: '2026-08-11T21:15:00Z' },
    { id: 'chn_04', guild_id: null, guild_name: null, kind: 'group', name: '项目 · 冷启动', topic: '', is_private: true, last_seq: 640, members: 6, messages: 640, archived: false, created_at: '2026-11-27T16:20:00Z' },
    { id: 'chn_05', guild_id: 'gld_02', guild_name: '潮汐公会', kind: 'text', name: '旧·招募', topic: '已合并', is_private: false, last_seq: 88, members: 12, messages: 88, archived: true, created_at: '2026-05-19T12:00:00Z' },
  ];

  const demoPosts = [
    { id: 'pst_01', community_name: '远山书院', author_handle: 'linzhi', title: '关于频道分片与 seq 补洞的一次复盘', status: 'published', like_count: 128, comment_count: 24, created_at: '2026-12-05T09:30:00Z' },
    { id: 'pst_02', community_name: '潮汐公会', author_handle: 'tangmu', title: '证书快照为什么要冻结', status: 'published', like_count: 86, comment_count: 12, created_at: '2026-12-05T18:10:00Z' },
    { id: 'pst_03', community_name: '远山书院', author_handle: 'heyan', title: '【推广】低价代练，私聊', status: 'hidden', like_count: 0, comment_count: 3, created_at: '2026-12-04T22:44:00Z' },
    { id: 'pst_04', community_name: '潮汐公会', author_handle: 'suyi', title: '本周团本排期（12/8 – 12/14）', status: 'pending', like_count: 4, comment_count: 0, created_at: '2026-12-06T08:02:00Z' },
  ];

  const demoAudit = [
    { id: 1042, actor_handle: 'admin', action: 'user.status', target_type: 'user', target_id: 'usr_05', detail: { from: 'active', to: 'banned', reason: '批量广告' }, ip: '10.2.4.18', created_at: '2026-12-06T09:41:00Z' },
    { id: 1041, actor_handle: 'admin', action: 'post.status', target_type: 'post', target_id: 'pst_03', detail: { to: 'hidden', reason: '站外引流' }, ip: '10.2.4.18', created_at: '2026-12-06T09:38:00Z' },
    { id: 1040, actor_handle: 'admin', action: 'channel.archive', target_type: 'channel', target_id: 'chn_05', detail: {}, ip: '10.2.4.21', created_at: '2026-12-05T17:12:00Z' },
    { id: 1039, actor_handle: 'ops', action: 'risk.reload', target_type: 'ruleset', target_id: '7', detail: { rules: 5 }, ip: '10.2.4.21', created_at: '2026-12-05T11:03:00Z' },
  ];

  const demoRules = [
    { key: 'spam.burst', scope: 'message.create', priority: 10, score: 45, reason: '短时间高频发言', hard_deny: false, stop: false, canary_pct: 100, requires: ['recent_msgs_10s'] },
    { key: 'link.blocklist', scope: 'message.create', priority: 20, score: 70, reason: '命中站外引流域名', hard_deny: false, stop: true, canary_pct: 100, requires: ['body_text'] },
    { key: 'account.age', scope: 'message.create', priority: 30, score: 25, reason: '新账号发言', hard_deny: false, stop: false, canary_pct: 100, requires: ['account_age_secs'] },
    { key: 'guild.raid', scope: 'guild.create', priority: 40, score: 90, reason: '批量建会', hard_deny: true, stop: true, canary_pct: 100, requires: ['guilds_24h'] },
    { key: 'upload.type', scope: 'upload.presign', priority: 50, score: 60, reason: '可疑上传类型', hard_deny: false, stop: false, canary_pct: 100, requires: ['content_type'] },
  ];

  function demoOverview() {
    const now = Date.now();
    const series = Array.from({ length: 24 }, (_, i) => {
      const base = 60 + Math.round(90 * Math.sin((i / 24) * Math.PI * 1.4));
      return {
        hour: now - (23 - i) * 3600000,
        messages: Math.max(8, base + ((i * 37) % 41)),
        signups: i % 5 === 0 ? 3 : 1,
      };
    });
    return {
      hours: 24,
      counts: {
        users: 128420, users_active: 126003, users_new: 214,
        channels: 3862, messages: 8421307, messages_new: 18422,
        posts: 12874, posts_new: 63, guilds: 412, certs_active: 1288,
        uploads_ready: 412, decisions_blocked: 27, outbox_pending: 3, outbox_oldest_secs: 0.42,
      },
      series,
      risk: { enabled: true, degraded: false, version: 7, rules: 5, warnings: [] },
      runtime: { uptime_secs: 31 * 3600 + 1420, cache_memory: false, redis_cluster: false, storage: true },
      decisions: [
        { id: 9041, action: 'message.create', subject_type: 'user', subject_id: 'usr_05', score: 92, decision: 'Deny', hits: [{ key: 'link.blocklist', score: 70 }], created_at: now - 12 * 60000 },
        { id: 9040, action: 'message.create', subject_type: 'user', subject_id: 'usr_03', score: 54, decision: 'Review', hits: [{ key: 'spam.burst', score: 45 }], created_at: now - 46 * 60000 },
        { id: 9039, action: 'guild.create', subject_type: 'user', subject_id: 'usr_01', score: 30, decision: 'Challenge', hits: [{ key: 'account.age', score: 25 }], created_at: now - 2 * 3600000 },
      ],
    };
  }

  const demoRiskDecisions = () => ({ decisions: demoOverview().decisions });

  function demoApi(path, opts = {}) {
    const method = opts.method || 'GET';
    if (method !== 'GET') {
      if (path === '/admin/risk/reload') return { ok: true, ruleset_version: 8, rules: 5, warnings: [] };
      return { ok: true };
    }
    if (path.startsWith('/admin/overview')) return demoOverview();
    if (path.startsWith('/admin/users')) {
      return { total: demoUsers.length, limit: 50, offset: 0, users: demoUsers };
    }
    if (path.startsWith('/admin/channels')) {
      return { total: demoChannels.length, limit: 50, offset: 0, channels: demoChannels };
    }
    if (path.startsWith('/admin/posts')) {
      return { total: demoPosts.length, limit: 50, offset: 0, posts: demoPosts };
    }
    if (path.startsWith('/admin/audit')) {
      return { limit: 50, offset: 0, entries: demoAudit };
    }
    if (path.startsWith('/admin/risk/rules')) {
      return { rules: demoRules, active_version: 7 };
    }
    if (path.startsWith('/admin/risk/decisions')) return demoRiskDecisions();
    return {};
  }

  /* ---------------------------------------------------------- 登录 */

  function showLogin(message) {
    $('#login').hidden = false;
    $('#loginError').hidden = !message;
    if (message) $('#loginError').textContent = message;
    setTimeout(() => $('#loginAccount').focus(), 60);
  }

  function hideLogin() {
    $('#login').hidden = true;
  }

  function logout(quiet) {
    state.token = '';
    state.me = '';
    sessionStorage.removeItem(TOKEN_KEY);
    sessionStorage.removeItem('im.console.me');
    $('#whoName').textContent = '未登录';
    $('#whoAvatar').textContent = '·';
    if (!quiet) toast('已退出登录');
  }

  async function doLogin(ev) {
    ev.preventDefault();
    const account = $('#loginAccount').value.trim();
    const password = $('#loginPassword').value;
    const btn = $('#loginBtn');
    const err = $('#loginError');
    err.hidden = true;
    btn.disabled = true;
    btn.textContent = '正在验证';
    try {
      const out = await fetch('/v1/auth/login', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ account, password }),
      });
      const data = await out.json().catch(() => null);
      if (!out.ok) {
        throw new Error((data && (data.detail || data.title)) || '登录失败');
      }
      state.token = data.access_token;
      sessionStorage.setItem(TOKEN_KEY, state.token);

      // 登录成功不等于有运营权限：再打一次只有管理员能过的接口。
      try {
        await api('/admin/overview');
      } catch (e) {
        logout(true);
        throw new Error(
          e.status === 403
            ? '这个账号没有运营权限：请把 handle 加进 IM_ADMIN_HANDLES 并重启 im-api'
            : e.message
        );
      }

      state.me = account;
      state.demo = false;
      sessionStorage.setItem('im.console.me', account);
      $('#whoName').textContent = account;
      $('#whoAvatar').textContent = initial(account);
      $('#demoBar').hidden = true;
      $('#envDot').className = 'dot dot-ok';
      $('#envLabel').textContent = '已连接';
      hideLogin();
      toast('已登录，欢迎回来');
      await setView('overview');
    } catch (e) {
      err.hidden = false;
      err.textContent = e.message || '登录失败';
    } finally {
      btn.disabled = false;
      btn.textContent = '登录';
    }
  }

  /* ---------------------------------------------------------- 视图框架 */

  const VIEWS = {
    overview: { title: '运营概览', sub: '过去 24 小时的平台活动', render: renderOverview },
    users: { title: '用户', sub: '检索账号、处置违规、强制下线', render: renderUsers },
    channels: { title: '频道', sub: '归档不活跃频道，保留消息可追溯', render: renderChannels },
    posts: { title: '内容', sub: '社区帖子的审核与处置', render: renderPosts },
    risk: { title: '风控', sub: '规则集快照与最近的拦截判决', render: renderRisk },
    audit: { title: '审计', sub: '管理动作留痕，只增不改', render: renderAudit },
  };

  async function setView(name) {
    if (!VIEWS[name]) return;
    state.view = name;
    document.querySelectorAll('.nav-item').forEach((el) => {
      el.classList.toggle('is-active', el.dataset.view === name);
    });
    $('#pageTitle').textContent = VIEWS[name].title;
    $('#pageSub').textContent = VIEWS[name].sub;
    const view = $('#view');
    view.innerHTML = '<div class="empty">正在读取…</div>';
    try {
      view.innerHTML = await VIEWS[name].render();
      view.classList.remove('view-enter');
      void view.offsetWidth;
      view.classList.add('view-enter');
      if (name === 'overview') bindChart();
      return true;
    } catch (e) {
      view.innerHTML =
        '<div class="panel"><div class="empty"><strong>这一页没读出来</strong>' +
        esc(e.message || '未知错误') +
        '<div style="margin-top:12px"><button class="btn btn-quiet" data-retry="1">重试</button></div></div></div>';
      return false;
    }
  }

  const errorPanel = (msg) =>
    '<div class="panel"><div class="empty"><strong>没有读到数据</strong>' + esc(msg) + '</div></div>';

  /* ---------------------------------------------------------- 概览 */

  async function renderOverview() {
    const d = await api('/admin/overview?hours=24');
    state.lastSeries = d.series || [];
    const c = d.counts || {};
    const risk = d.risk || {};
    const rt = d.runtime || {};

    const ledger = [
      { label: '用户', value: num(c.users), meta: '24h 新增 <b>+' + num(c.users_new) + '</b>' },
      { label: '24 小时消息', value: num(c.messages_new), meta: '累计 ' + num(c.messages) + ' 条' },
      { label: '活跃频道', value: num(c.channels), meta: num(c.guilds) + ' 个公会' },
      { label: '风控拦截', value: num(c.decisions_blocked), meta: '待研判与已拒绝' },
    ];

    const statusRows = [
      ['规则集', risk.degraded ? '降级运行' : 'v' + risk.version + ' · ' + risk.rules + ' 条规则', risk.degraded ? 'bad' : 'ok'],
      ['投递队列', c.outbox_pending ? c.outbox_pending + ' 条待投递' : '已清空', c.outbox_pending > 50 ? 'warn' : 'ok'],
      ['对象存储', rt.storage ? '已启用' : '未配置', rt.storage ? 'ok' : 'warn'],
      ['缓存后端', rt.cache_memory ? '进程内内存（单实例）' : rt.redis_cluster ? 'Redis Cluster' : 'Redis', rt.cache_memory ? 'warn' : 'ok'],
      ['运行时长', duration(rt.uptime_secs), 'ok'],
    ];

    return `
      <div class="stagger">
        <div class="panel">
          <div class="ledger">
            ${ledger.map((x) => `
              <div class="cell">
                <div class="label">${esc(x.label)}</div>
                <div class="value">${esc(x.value)}</div>
                <div class="meta">${x.meta}</div>
              </div>`).join('')}
          </div>
        </div>

        <div class="ov-grid">
          <section class="panel" style="--i:1">
            <div class="panel-head">
              <div>
                <h2>消息活跃度</h2>
                <p>按小时聚合，最近 24 小时</p>
              </div>
              <div class="chart-legend"><span><i style="background:#1d5bff"></i>消息</span><span><i style="background:#9fb7e8"></i>注册</span></div>
            </div>
            <div class="chart-wrap">
              <div class="chart" id="chart">${chartSvg(d.series || [])}</div>
              <div class="chart-tip" id="chartTip"></div>
            </div>
          </section>

          <div class="stack" style="--i:2">
            <section class="panel">
              <div class="panel-head"><div><h2>系统状态</h2></div></div>
              <div class="panel-body" style="padding-top:4px;padding-bottom:6px">
                <dl class="fact-list">
                  ${statusRows.map(([k, v, s]) => `
                    <div class="fact">
                      <dt>${esc(k)}</dt>
                      <dd><span class="status ${s}"><i></i>${esc(v)}</span></dd>
                    </div>`).join('')}
                </dl>
              </div>
            </section>

            <section class="panel">
              <div class="panel-head">
                <div><h2>最近拦截</h2><p>Deny / Review 判决</p></div>
                <button class="btn-link" data-view-link="risk">查看全部</button>
              </div>
              <div class="panel-body" style="padding-top:4px;padding-bottom:6px">
                ${(d.decisions || []).length ? `
                  <div class="feed">
                    ${d.decisions.slice(0, 5).map((x) => `
                      <div class="feed-item">
                        <span class="feed-dot" style="${x.decision === 'Deny' ? 'background:#c23b32' : 'background:#a96400'}"></span>
                        <div>
                          <div class="t">${esc(x.action)} · 得分 ${esc(x.score)}</div>
                          <div class="s">${esc(x.decision)} · ${esc(x.subject_type)} ${esc(String(x.subject_id || '').slice(0, 12))}</div>
                        </div>
                        <time>${esc(rel(x.created_at))}</time>
                      </div>`).join('')}
                  </div>` : `<div class="empty">最近没有拦截记录</div>`}
              </div>
            </section>
          </div>
        </div>
      </div>`;
  }

  function chartSvg(series) {
    if (!series.length) {
      return '<div class="empty" style="padding:60px 0">这段时间还没有消息</div>';
    }
    const W = 760, H = 214;
    const P = { l: 40, r: 14, t: 14, b: 26 };
    const max = Math.max(10, ...series.map((p) => p.messages));
    const x = (i) => P.l + ((W - P.l - P.r) * i) / Math.max(1, series.length - 1);
    const y = (v) => P.t + (H - P.t - P.b) * (1 - v / max);

    const line = series.map((p, i) => (i ? 'L' : 'M') + x(i).toFixed(1) + ',' + y(p.messages).toFixed(1)).join(' ');
    const area =
      'M' + x(0).toFixed(1) + ',' + (H - P.b) + ' ' +
      series.map((p, i) => 'L' + x(i).toFixed(1) + ',' + y(p.messages).toFixed(1)).join(' ') +
      ' L' + x(series.length - 1).toFixed(1) + ',' + (H - P.b) + ' Z';

    const grid = [0, 0.5, 1].map((f) => {
      const gy = y(max * f);
      return `<line x1="${P.l}" y1="${gy}" x2="${W - P.r}" y2="${gy}" stroke="#e8f0fa" stroke-dasharray="3 4"/>` +
        `<text x="${P.l - 8}" y="${gy + 3.5}" text-anchor="end" font-size="9.5" fill="#9aabbd" font-family="ui-monospace,monospace">${num(Math.round(max * f))}</text>`;
    }).join('');

    const ticks = series.map((p, i) => {
      if (i % 6 !== 0 && i !== series.length - 1) return '';
      const d = new Date(p.hour);
      const label = String(d.getHours()).padStart(2, '0') + ':00';
      return `<text x="${x(i).toFixed(1)}" y="${H - 8}" text-anchor="middle" font-size="9.5" fill="#9aabbd" font-family="ui-monospace,monospace">${label}</text>`;
    }).join('');

    return `<svg viewBox="0 0 ${W} ${H}" preserveAspectRatio="none" role="img" aria-label="最近 24 小时消息量折线图">
      <defs>
        <linearGradient id="areaFill" x1="0" y1="0" x2="0" y2="1">
          <stop offset="0%" stop-color="#1d5bff" stop-opacity="0.18"/>
          <stop offset="100%" stop-color="#1d5bff" stop-opacity="0"/>
        </linearGradient>
      </defs>
      ${grid}
      <path d="${area}" fill="url(#areaFill)"/>
      <path d="${line}" fill="none" stroke="#1d5bff" stroke-width="2" stroke-linejoin="round" stroke-linecap="round"/>
      <line id="cursor" x1="0" y1="${P.t}" x2="0" y2="${H - P.b}" stroke="#1d5bff" stroke-opacity="0.25" stroke-width="1" visibility="hidden"/>
      <circle id="cursorDot" r="3.5" fill="#1d5bff" stroke="#fff" stroke-width="2" visibility="hidden"/>
      ${ticks}
    </svg>`;
  }

  function bindChart() {
    const chart = $('#chart');
    if (!chart) return;
    const svg = chart.querySelector('svg');
    if (!svg) return;
    const tip = $('#chartTip');
    const cursor = $('#cursor');
    const dot = $('#cursorDot');

    svg.addEventListener('pointermove', (ev) => {
      const rect = svg.getBoundingClientRect();
      const ratio = (ev.clientX - rect.left) / rect.width;
      const px = ratio * 760;
      const i = Math.max(0, Math.min(23, Math.round((px - 40) / ((760 - 54) / 23))));
      const d = state.lastSeries && state.lastSeries[i];
      if (!d) return;

      const max = Math.max(10, ...state.lastSeries.map((p) => p.messages));
      const x = 40 + ((760 - 54) * i) / 23;
      const y = 14 + (214 - 14 - 26) * (1 - d.messages / max);
      cursor.setAttribute('x1', x);
      cursor.setAttribute('x2', x);
      cursor.setAttribute('visibility', 'visible');
      dot.setAttribute('cx', x);
      dot.setAttribute('cy', y);
      dot.setAttribute('visibility', 'visible');

      tip.textContent = when(d.hour) + ' · ' + d.messages + ' 条';
      tip.style.left = (x / 760) * rect.width + 'px';
      tip.style.top = (y / 214) * rect.height + 'px';
      tip.classList.add('is-on');
    });

    svg.addEventListener('pointerleave', () => {
      tip.classList.remove('is-on');
      cursor.setAttribute('visibility', 'hidden');
      dot.setAttribute('visibility', 'hidden');
    });
  }

  /* ---------------------------------------------------------- 用户 */

  function statusCell(status) {
    const map = {
      active: ['ok', '正常'],
      banned: ['bad', '已封禁'],
      suspended: ['warn', '已停用'],
    };
    const [cls, text] = map[status] || ['', status || '未知'];
    return `<span class="status ${cls}"><i></i>${esc(text)}</span>`;
  }

  async function renderUsers(reset) {
    if (reset) Object.assign(state.users, { offset: 0, rows: [], total: 0 });
    const s = state.users;
    const qs = new URLSearchParams({ limit: '50', offset: String(s.offset) });
    if (s.q) qs.set('q', s.q);
    if (s.status) qs.set('status', s.status);
    const d = await api('/admin/users?' + qs);
    s.rows = s.offset === 0 ? d.users : s.rows.concat(d.users);
    s.total = d.total;

    return `
      <div class="panel stagger">
        <div class="toolbar">
          <div class="search">
            <svg viewBox="0 0 16 16" aria-hidden="true"><circle cx="7" cy="7" r="4.4"/><path d="M10.4 10.4 14 14"/></svg>
            <input id="userSearch" type="search" placeholder="搜 handle、邮箱或昵称" value="${esc(s.q)}" aria-label="搜索用户">
          </div>
          <select class="select" id="userStatus" aria-label="按状态筛选">
            <option value="">全部状态</option>
            <option value="active" ${s.status === 'active' ? 'selected' : ''}>正常</option>
            <option value="suspended" ${s.status === 'suspended' ? 'selected' : ''}>已停用</option>
            <option value="banned" ${s.status === 'banned' ? 'selected' : ''}>已封禁</option>
          </select>
          <span class="grow"></span>
          <span class="small muted">共 ${num(s.total)} 个账号</span>
        </div>
        <div class="table-scroll">
          <table class="table">
            <thead><tr>
              <th scope="col">账号</th><th scope="col">邮箱</th><th scope="col">状态</th>
              <th scope="col">活跃会话</th><th scope="col">注册</th><th scope="col" class="actions">操作</th>
            </tr></thead>
            <tbody>
              ${s.rows.length ? s.rows.map((u) => `
                <tr class="is-clickable" data-user="${esc(u.id)}">
                  <td>
                    <div class="cell-main">
                      <span class="avatar">${esc(initial(u.display_name || u.handle))}</span>
                      <span>
                        <div class="name">${esc(u.display_name || u.handle)}</div>
                        <div class="sub mono">@${esc(u.handle)}</div>
                      </span>
                    </div>
                  </td>
                  <td class="small">${esc(u.email)}</td>
                  <td>${statusCell(u.status)}</td>
                  <td class="num small">${esc(u.sessions)}</td>
                  <td class="small muted">${esc(rel(new Date(u.created_at).getTime()))}</td>
                  <td class="actions">
                    ${u.status === 'active'
                      ? `<button class="btn btn-quiet btn-sm" data-ban="${esc(u.id)}">封禁</button>`
                      : `<button class="btn btn-quiet btn-sm" data-unban="${esc(u.id)}">恢复</button>`}
                    <button class="btn btn-quiet btn-sm" data-kick="${esc(u.id)}" ${u.sessions ? '' : 'disabled'}>下线</button>
                  </td>
                </tr>`).join('')
                : `<tr><td colspan="6"><div class="empty"><strong>没有匹配的账号</strong>换个关键词，或清空状态筛选再试。</div></td></tr>`}
            </tbody>
          </table>
        </div>
        <div class="pager">
          <span>已显示 ${s.rows.length} / ${num(s.total)}</span>
          ${s.rows.length < s.total ? '<button class="btn btn-quiet btn-sm" data-more="users">加载更多</button>' : '<span>已到末尾</span>'}
        </div>
      </div>`;
  }

  /* ---------------------------------------------------------- 频道 */

  async function renderChannels(reset) {
    if (reset) Object.assign(state.channels, { offset: 0, rows: [], total: 0 });
    const s = state.channels;
    const qs = new URLSearchParams({
      limit: '50', offset: String(s.offset), include_archived: String(s.archived),
    });
    if (s.q) qs.set('q', s.q);
    const d = await api('/admin/channels?' + qs);
    s.rows = s.offset === 0 ? d.channels : s.rows.concat(d.channels);
    s.total = d.total;

    return `
      <div class="panel stagger">
        <div class="toolbar">
          <div class="search">
            <svg viewBox="0 0 16 16" aria-hidden="true"><circle cx="7" cy="7" r="4.4"/><path d="M10.4 10.4 14 14"/></svg>
            <input id="channelSearch" type="search" placeholder="搜频道或公会名" value="${esc(s.q)}" aria-label="搜索频道">
          </div>
          <label class="small muted" style="display:flex;align-items:center;gap:6px;cursor:pointer">
            <input type="checkbox" id="channelArchived" ${s.archived ? 'checked' : ''}> 含已归档
          </label>
          <span class="grow"></span>
          <span class="small muted">共 ${num(s.total)} 个频道</span>
        </div>
        <div class="table-scroll">
          <table class="table">
            <thead><tr>
              <th scope="col">频道</th><th scope="col">所属</th><th scope="col">可见性</th>
              <th scope="col">成员</th><th scope="col">消息</th><th scope="col">最后序号</th>
              <th scope="col">状态</th><th scope="col" class="actions">操作</th>
            </tr></thead>
            <tbody>
              ${s.rows.length ? s.rows.map((c) => `
                <tr class="is-clickable" data-channel="${esc(c.id)}">
                  <td>
                    <div class="strong">#${esc(c.name)}</div>
                    <div class="sub muted">${esc(c.topic || c.kind)}</div>
                  </td>
                  <td class="small">${c.guild_name ? esc(c.guild_name) : '<span class="muted">私聊 / 群聊</span>'}</td>
                  <td>${c.is_private ? '<span class="tag tag-blue">私有</span>' : '<span class="tag">公开</span>'}</td>
                  <td class="num small">${esc(num(c.members))}</td>
                  <td class="num small">${esc(num(c.messages))}</td>
                  <td class="num small muted">${esc(num(c.last_seq))}</td>
                  <td>${c.archived ? '<span class="status warn"><i></i>已归档</span>' : '<span class="status ok"><i></i>在线</span>'}</td>
                  <td class="actions">
                    ${c.archived
                      ? `<button class="btn btn-quiet btn-sm" data-unarchive="${esc(c.id)}">恢复</button>`
                      : `<button class="btn btn-quiet btn-sm" data-archive="${esc(c.id)}">归档</button>`}
                  </td>
                </tr>`).join('')
                : `<tr><td colspan="8"><div class="empty"><strong>没有频道</strong>换关键词试试，或勾选「含已归档」。</div></td></tr>`}
            </tbody>
          </table>
        </div>
        <div class="pager">
          <span>已显示 ${s.rows.length} / ${num(s.total)}</span>
          ${s.rows.length < s.total ? '<button class="btn btn-quiet btn-sm" data-more="channels">加载更多</button>' : '<span>已到末尾</span>'}
        </div>
      </div>`;
  }

  /* ---------------------------------------------------------- 帖子 */

  const POST_STATUS = {
    published: ['ok', '已发布'],
    pending: ['warn', '待审核'],
    hidden: ['warn', '已隐藏'],
    removed: ['bad', '已下架'],
    draft: ['', '草稿'],
  };

  async function renderPosts(reset) {
    if (reset) Object.assign(state.posts, { offset: 0, rows: [], total: 0 });
    const s = state.posts;
    const qs = new URLSearchParams({ limit: '50', offset: String(s.offset) });
    if (s.q) qs.set('q', s.q);
    if (s.status) qs.set('status', s.status);
    const d = await api('/admin/posts?' + qs);
    s.rows = s.offset === 0 ? d.posts : s.rows.concat(d.posts);
    s.total = d.total;

    return `
      <div class="panel stagger">
        <div class="toolbar">
          <div class="search">
            <svg viewBox="0 0 16 16" aria-hidden="true"><circle cx="7" cy="7" r="4.4"/><path d="M10.4 10.4 14 14"/></svg>
            <input id="postSearch" type="search" placeholder="搜标题" value="${esc(s.q)}" aria-label="搜索帖子">
          </div>
          <select class="select" id="postStatus" aria-label="按状态筛选">
            <option value="">全部状态</option>
            ${Object.entries(POST_STATUS).map(([k, [, label]]) =>
              `<option value="${k}" ${s.status === k ? 'selected' : ''}>${label}</option>`).join('')}
          </select>
          <span class="grow"></span>
          <span class="small muted">共 ${num(s.total)} 篇</span>
        </div>
        <div class="table-scroll">
          <table class="table">
            <thead><tr>
              <th scope="col">标题</th><th scope="col">社区</th><th scope="col">作者</th>
              <th scope="col">互动</th><th scope="col">状态</th><th scope="col">发布</th>
              <th scope="col" class="actions">操作</th>
            </tr></thead>
            <tbody>
              ${s.rows.length ? s.rows.map((p) => {
                const [cls, label] = POST_STATUS[p.status] || ['', p.status];
                return `
                <tr class="is-clickable" data-post="${esc(p.id)}">
                  <td><div class="strong">${esc(p.title)}</div></td>
                  <td class="small">${esc(p.community_name || '—')}</td>
                  <td class="small">${p.author_handle ? '@' + esc(p.author_handle) : '<span class="muted">已注销</span>'}</td>
                  <td class="small muted num">${esc(p.like_count)} 赞 · ${esc(p.comment_count)} 评</td>
                  <td><span class="status ${cls}"><i></i>${esc(label)}</span></td>
                  <td class="small muted">${esc(rel(new Date(p.created_at).getTime()))}</td>
                  <td class="actions">
                    ${p.status !== 'hidden' && p.status !== 'removed'
                      ? `<button class="btn btn-quiet btn-sm" data-hide="${esc(p.id)}">隐藏</button>
                         <button class="btn btn-quiet btn-sm" data-remove="${esc(p.id)}">下架</button>`
                      : `<button class="btn btn-quiet btn-sm" data-restore="${esc(p.id)}">恢复</button>`}
                  </td>
                </tr>`;
              }).join('')
                : `<tr><td colspan="7"><div class="empty"><strong>没有帖子</strong>换个关键词或状态筛选。</div></td></tr>`}
            </tbody>
          </table>
        </div>
        <div class="pager">
          <span>已显示 ${s.rows.length} / ${num(s.total)}</span>
          ${s.rows.length < s.total ? '<button class="btn btn-quiet btn-sm" data-more="posts">加载更多</button>' : '<span>已到末尾</span>'}
        </div>
      </div>`;
  }

  /* ---------------------------------------------------------- 风控 */

  async function renderRisk() {
    const [rules, decisions] = await Promise.all([
      api('/admin/risk/rules'),
      api('/admin/risk/decisions?limit=50'),
    ]);

    return `
      <div class="stagger">
        <section class="panel">
          <div class="panel-head">
            <div>
              <h2>规则集</h2>
              <p>生效版本 v${esc(rules.active_version)} · 发布后需要重新加载才会生效</p>
            </div>
            <button class="btn btn-primary" id="reloadRisk">
              <svg viewBox="0 0 16 16" aria-hidden="true"><path d="M13 8a5 5 0 1 1-1.6-3.7"/><path d="M13 2.8V5h-2.2"/></svg>
              <span>重新加载</span>
            </button>
          </div>
          <div class="table-scroll">
            <table class="table">
              <thead><tr>
                <th scope="col">规则</th><th scope="col">作用域</th><th scope="col">优先级</th>
                <th scope="col">分值</th><th scope="col">硬拒绝</th><th scope="col">原因</th>
              </tr></thead>
              <tbody>
                ${(rules.rules || []).map((r) => `
                  <tr>
                    <td><span class="mono">${esc(r.key)}</span></td>
                    <td class="small muted">${esc(r.scope)}</td>
                    <td class="num small">${esc(r.priority)}</td>
                    <td class="num small">${esc(r.score)}</td>
                    <td>${r.hard_deny ? '<span class="tag tag-blue">是</span>' : '<span class="muted small">否</span>'}</td>
                    <td class="small">${esc(r.reason)}</td>
                  </tr>`).join('') || '<tr><td colspan="6"><div class="empty">规则集为空，所有动作按 Allow 放行</div></td></tr>'}
              </tbody>
            </table>
          </div>
        </section>

        <section class="panel">
          <div class="panel-head"><div><h2>判决记录</h2><p>只展示最近 50 条，包含放行以外的所有档位</p></div></div>
          <div class="table-scroll">
            <table class="table">
              <thead><tr>
                <th scope="col">时间</th><th scope="col">动作</th><th scope="col">主体</th>
                <th scope="col">得分</th><th scope="col">判决</th><th scope="col">命中</th>
              </tr></thead>
              <tbody>
                ${(decisions.decisions || []).map((x) => {
                  const bad = x.decision === 'Deny';
                  return `
                  <tr>
                    <td class="small muted">${esc(when(x.created_at))}</td>
                    <td class="small"><span class="mono">${esc(x.action)}</span></td>
                    <td class="small muted">${esc(x.subject_type)} ${esc(String(x.subject_id || '').slice(0, 8))}</td>
                    <td class="num small">${esc(x.score)}</td>
                    <td><span class="status ${bad ? 'bad' : 'warn'}"><i></i>${esc(x.decision)}</span></td>
                    <td class="small muted">${esc((x.hits || []).map((h) => h.key).join('、') || '—')}</td>
                  </tr>`;
                }).join('') || '<tr><td colspan="6"><div class="empty">还没有判决记录</div></td></tr>'}
              </tbody>
            </table>
          </div>
        </section>
      </div>`;
  }

  /* ---------------------------------------------------------- 审计 */

  async function renderAudit() {
    const d = await api('/admin/audit?limit=50&offset=0');
    const rows = d.entries || [];
    return `
      <div class="panel stagger">
        <div class="panel-head">
          <div><h2>管理动作</h2><p>封禁、归档、内容处置与规则发布都在这里；记录只增不改</p></div>
          <span class="chip chip-plain">最近 ${rows.length} 条</span>
        </div>
        <div class="table-scroll">
          <table class="table">
            <thead><tr>
              <th scope="col">时间</th><th scope="col">操作人</th><th scope="col">动作</th>
              <th scope="col">对象</th><th scope="col">来源</th><th scope="col">详情</th>
            </tr></thead>
            <tbody>
              ${rows.map((a) => `
                <tr>
                  <td class="small muted">${esc(when(a.created_at))}</td>
                  <td class="small strong">${esc(a.actor_handle || '已注销')}</td>
                  <td><span class="tag tag-blue mono">${esc(a.action)}</span></td>
                  <td class="small muted mono">${esc(a.target_type)} ${esc(String(a.target_id || '').slice(0, 10))}</td>
                  <td class="small muted mono">${esc(a.ip || '—')}</td>
                  <td class="small muted">${esc(JSON.stringify(a.detail || {}))}</td>
                </tr>`).join('') || '<tr><td colspan="6"><div class="empty"><strong>还没有管理动作</strong>第一次封禁或归档之后，这里会出现记录。</div></td></tr>'}
            </tbody>
          </table>
        </div>
      </div>`;
  }

  /* ---------------------------------------------------------- 抽屉 */

  function openDrawer({ kicker, title, body }) {
    $('#drawerKicker').textContent = kicker || '';
    $('#drawerTitle').textContent = title || '';
    $('#drawerBody').innerHTML = body || '';
    const el = $('#drawer');
    el.hidden = false;
    requestAnimationFrame(() => el.classList.add('is-open'));
    document.body.style.overflow = 'hidden';
    setTimeout(() => $('.drawer-panel .icon-btn')?.focus(), 40);
  }

  function closeDrawer() {
    const el = $('#drawer');
    el.classList.remove('is-open');
    document.body.style.overflow = '';
    setTimeout(() => { el.hidden = true; }, 220);
  }

  function openUser(id) {
    const u = state.users.rows.find((x) => x.id === id);
    if (!u) return;
    openDrawer({
      kicker: '账号',
      title: u.display_name || u.handle,
      body: `
        <dl class="kv">
          <dt>handle</dt><dd class="mono">@${esc(u.handle)}</dd>
          <dt>邮箱</dt><dd>${esc(u.email)}</dd>
          <dt>状态</dt><dd>${statusCell(u.status)}</dd>
          <dt>活跃会话</dt><dd class="mono">${esc(u.sessions)}</dd>
          <dt>注册于</dt><dd>${esc(when(new Date(u.created_at).getTime()))}</dd>
          <dt>用户 ID</dt><dd class="mono">${esc(u.id)}</dd>
        </dl>
        <div class="drawer-actions">
          ${u.status === 'active'
            ? `<button class="btn btn-danger" data-ban="${esc(u.id)}">封禁账号</button>`
            : `<button class="btn btn-primary" data-unban="${esc(u.id)}">恢复账号</button>`}
          <button class="btn btn-quiet" data-kick="${esc(u.id)}" ${u.sessions ? '' : 'disabled'}>强制下线</button>
        </div>
        <p class="drawer-note">封禁会同时吊销 refresh 会话，并通过控制面让网关立即断开该账号的所有连接。已签发的访问令牌最长 15 分钟内仍有效，这是刻意换取「鉴权不查库」的性能取舍。</p>`,
    });
  }

  function openChannel(id) {
    const c = state.channels.rows.find((x) => x.id === id);
    if (!c) return;
    openDrawer({
      kicker: '频道',
      title: '#' + c.name,
      body: `
        <dl class="kv">
          <dt>所属</dt><dd>${c.guild_name ? esc(c.guild_name) : '私聊 / 群聊'}</dd>
          <dt>类型</dt><dd>${esc(c.kind)}${c.is_private ? ' · 私有' : ' · 公开'}</dd>
          <dt>成员</dt><dd class="mono">${esc(num(c.members))}</dd>
          <dt>消息</dt><dd class="mono">${esc(num(c.messages))}</dd>
          <dt>最后序号</dt><dd class="mono">${esc(num(c.last_seq))}</dd>
          <dt>状态</dt><dd>${c.archived ? '已归档' : '在线'}</dd>
          <dt>频道 ID</dt><dd class="mono">${esc(c.id)}</dd>
        </dl>
        <div class="drawer-actions">
          ${c.archived
            ? `<button class="btn btn-primary" data-unarchive="${esc(c.id)}">恢复频道</button>`
            : `<button class="btn btn-danger" data-archive="${esc(c.id)}">归档频道</button>`}
        </div>
        <p class="drawer-note">归档是软删：频道与消息都保留，只是从所有列表里消失。消息的 seq 不会回退，恢复后客户端按 seq 补洞即可。</p>`,
    });
  }

  function openPost(id) {
    const p = state.posts.rows.find((x) => x.id === id);
    if (!p) return;
    const [, label] = POST_STATUS[p.status] || ['', p.status];
    openDrawer({
      kicker: '内容',
      title: p.title,
      body: `
        <dl class="kv">
          <dt>社区</dt><dd>${esc(p.community_name || '—')}</dd>
          <dt>作者</dt><dd>${p.author_handle ? '@' + esc(p.author_handle) : '已注销'}</dd>
          <dt>状态</dt><dd>${esc(label)}</dd>
          <dt>互动</dt><dd class="mono">${esc(p.like_count)} 赞 · ${esc(p.comment_count)} 评</dd>
          <dt>发布</dt><dd>${esc(when(new Date(p.created_at).getTime()))}</dd>
          <dt>帖子 ID</dt><dd class="mono">${esc(p.id)}</dd>
        </dl>
        <div class="drawer-actions">
          ${p.status !== 'hidden' ? `<button class="btn btn-quiet" data-hide="${esc(p.id)}">隐藏</button>` : ''}
          ${p.status !== 'removed' ? `<button class="btn btn-danger" data-remove="${esc(p.id)}">下架</button>` : ''}
          ${p.status === 'hidden' || p.status === 'removed'
            ? `<button class="btn btn-primary" data-restore="${esc(p.id)}">恢复发布</button>` : ''}
        </div>
        <p class="drawer-note">隐藏保留帖子但不在列表展示；下架是更强的处置，客户端会收到 404。所有处置都写入审计日志。</p>`,
    });
  }

  /* ---------------------------------------------------------- 确认框 */

  function confirmAction(title, text) {
    return new Promise((resolve) => {
      $('#confirmTitle').textContent = title;
      $('#confirmText').textContent = text;
      $('#confirm').hidden = false;
      const done = (ok) => {
        $('#confirm').hidden = true;
        $('#confirmOk').removeEventListener('click', onOk);
        $('#confirm').querySelectorAll('[data-cancel]').forEach((el) => el.removeEventListener('click', onCancel));
        resolve(ok);
      };
      const onOk = () => done(true);
      const onCancel = () => done(false);
      $('#confirmOk').addEventListener('click', onOk);
      $('#confirm').querySelectorAll('[data-cancel]').forEach((el) => el.addEventListener('click', onCancel));
      setTimeout(() => $('#confirmOk').focus(), 40);
    });
  }

  /* ---------------------------------------------------------- 动作 */

  async function runAction(fn, okText) {
    try {
      await fn();
      toast(okText);
      closeDrawer();
      await setView(state.view);
    } catch (e) {
      toast(e.message || '操作失败', true);
    }
  }

  async function banUser(id, banned) {
    const u = state.users.rows.find((x) => x.id === id) || {};
    const name = u.handle ? '@' + u.handle : '该账号';
    const ok = await confirmAction(
      banned ? '封禁 ' + name : '恢复 ' + name,
      banned
        ? '封禁后该账号无法登录，现有会话会被吊销，WS 连接立即断开。'
        : '恢复后该账号可以重新登录，但不会自动恢复之前被踢出的频道订阅。'
    );
    if (!ok) return;
    await runAction(
      () => api('/admin/users/' + encodeURIComponent(id) + '/status', {
        method: 'POST',
        body: { status: banned ? 'banned' : 'active', reason: '运营处置' },
      }),
      banned ? '已封禁' : '已恢复'
    );
  }

  async function kickUser(id) {
    const u = state.users.rows.find((x) => x.id === id) || {};
    const ok = await confirmAction(
      '强制下线 @' + (u.handle || id),
      '吊销全部 refresh 会话。已签发的访问令牌最长 15 分钟内仍有效。'
    );
    if (!ok) return;
    await runAction(
      () => api('/admin/users/' + encodeURIComponent(id) + '/sessions', { method: 'DELETE' }),
      '已吊销会话'
    );
  }

  async function archiveChannel(id, archived) {
    const c = state.channels.rows.find((x) => x.id === id) || {};
    const ok = await confirmAction(
      archived ? '归档 #' + c.name : '恢复 #' + c.name,
      archived
        ? '归档后频道从所有列表消失，消息保留。成员不会收到通知。'
        : '恢复后频道重新出现在列表里，历史消息按 seq 立即可读。'
    );
    if (!ok) return;
    await runAction(
      () => api('/admin/channels/' + encodeURIComponent(id) + '/archive', {
        method: 'POST',
        body: { archived },
      }),
      archived ? '已归档' : '已恢复'
    );
  }

  async function changePost(id, status, label) {
    const ok = await confirmAction('将帖子' + label, '处置会立即生效，并写入审计日志。');
    if (!ok) return;
    await runAction(
      () => api('/admin/posts/' + encodeURIComponent(id) + '/status', {
        method: 'POST',
        body: { status, reason: '运营处置' },
      }),
      '已' + label
    );
  }

  /* ---------------------------------------------------------- 事件 */

  function bindGlobal() {
    $('#nav').addEventListener('click', (ev) => {
      const btn = ev.target.closest('.nav-item');
      if (btn) setView(btn.dataset.view);
    });

    $('#refreshBtn').addEventListener('click', () => setView(state.view));

    document.addEventListener('click', async (ev) => {
      const t = ev.target;

      if (t.closest('[data-close]')) { closeDrawer(); return; }
      if (t.closest('[data-retry]')) { setView(state.view); return; }
      if (t.closest('[data-view-link]')) { setView(t.closest('[data-view-link]').dataset.viewLink); return; }

      const ban = t.closest('[data-ban]');
      if (ban) { ev.stopPropagation(); return banUser(ban.dataset.ban, true); }
      const unban = t.closest('[data-unban]');
      if (unban) { ev.stopPropagation(); return banUser(unban.dataset.unban, false); }
      const kick = t.closest('[data-kick]');
      if (kick) { ev.stopPropagation(); return kickUser(kick.dataset.kick); }
      const archive = t.closest('[data-archive]');
      if (archive) { ev.stopPropagation(); return archiveChannel(archive.dataset.archive, true); }
      const unarchive = t.closest('[data-unarchive]');
      if (unarchive) { ev.stopPropagation(); return archiveChannel(unarchive.dataset.unarchive, false); }
      const hide = t.closest('[data-hide]');
      if (hide) { ev.stopPropagation(); return changePost(hide.dataset.hide, 'hidden', '隐藏'); }
      const remove = t.closest('[data-remove]');
      if (remove) { ev.stopPropagation(); return changePost(remove.dataset.remove, 'removed', '下架'); }
      const restore = t.closest('[data-restore]');
      if (restore) { ev.stopPropagation(); return changePost(restore.dataset.restore, 'published', '恢复发布'); }

      const more = t.closest('[data-more]');
      if (more) {
        const kind = more.dataset.more;
        if (kind === 'users') { state.users.offset += 50; await setView('users'); }
        if (kind === 'channels') { state.channels.offset += 50; await setView('channels'); }
        if (kind === 'posts') { state.posts.offset += 50; await setView('posts'); }
        return;
      }

      const reload = t.closest('#reloadRisk');
      if (reload) {
        reload.disabled = true;
        try {
          const out = await api('/admin/risk/reload', { method: 'POST' });
          toast('规则集已加载：v' + out.ruleset_version + '（' + out.rules + ' 条）');
          await setView('risk');
        } catch (e) {
          toast(e.message || '重新加载失败', true);
        } finally {
          reload.disabled = false;
        }
        return;
      }

      const urow = t.closest('[data-user]');
      if (urow && !t.closest('button')) return openUser(urow.dataset.user);
      const crow = t.closest('[data-channel]');
      if (crow && !t.closest('button')) return openChannel(crow.dataset.channel);
      const prow = t.closest('[data-post]');
      if (prow && !t.closest('button')) return openPost(prow.dataset.post);
    });

    document.addEventListener('input', debounce((ev) => {
      const t = ev.target;
      if (t.id === 'userSearch') { state.users.q = t.value.trim(); state.users.offset = 0; setView('users'); }
      if (t.id === 'channelSearch') { state.channels.q = t.value.trim(); state.channels.offset = 0; setView('channels'); }
      if (t.id === 'postSearch') { state.posts.q = t.value.trim(); state.posts.offset = 0; setView('posts'); }
    }, 260));

    document.addEventListener('change', (ev) => {
      const t = ev.target;
      if (t.id === 'userStatus') { state.users.status = t.value; state.users.offset = 0; setView('users'); }
      if (t.id === 'postStatus') { state.posts.status = t.value; state.posts.offset = 0; setView('posts'); }
      if (t.id === 'channelArchived') { state.channels.archived = t.checked; state.channels.offset = 0; setView('channels'); }
    });

    document.addEventListener('keydown', (ev) => {
      if (ev.key === 'Escape') {
        if (!$('#drawer').hidden) closeDrawer();
        const c = $('#confirm');
        if (!c.hidden) c.querySelector('[data-cancel]')?.click();
      }
    });

    $('#loginForm').addEventListener('submit', doLogin);
    $('#demoBtn').addEventListener('click', () => {
      state.demo = true;
      hideLogin();
      if (!state.me) {
        state.me = '演示';
        $('#whoName').textContent = '演示';
        $('#whoAvatar').textContent = '演';
      }
      $('#demoBar').hidden = false;
      $('#envDot').className = 'dot dot-warn';
      $('#envLabel').textContent = '演示数据';
      setView('overview');
    });
  }

  /* ---------------------------------------------------------- 启动 */

  async function boot() {
    bindGlobal();

    const tick = () => {
      $('#footClock').textContent = new Date().toLocaleString('zh-CN', { hour12: false });
    };
    tick();
    setInterval(tick, 30000);

    // `?demo=1` 用于设计走查与截图：直接用演示数据渲染，不弹登录框。
    // 生产页面不会带这个参数，也就不会误入演示态。
    if (FILE_MODE || location.search.includes('demo=1')) {
      state.demo = true;
      $('#demoBar').hidden = false;
      $('#envDot').className = 'dot dot-warn';
      $('#envLabel').textContent = '演示数据';
      $('#whoName').textContent = '演示';
      $('#whoAvatar').textContent = '演';
      hideLogin();
      await setView('overview');
      return;
    }

    if (state.token) {
      $('#whoName').textContent = state.me || '管理员';
      $('#whoAvatar').textContent = initial(state.me);
      const ok = await setView('overview');
      if (ok) {
        $('#envDot').className = 'dot dot-ok';
        $('#envLabel').textContent = '已连接';
        return;
      }
      // 401 时 api() 已经清掉 token 并弹出登录框，不要再进入演示模式
      // 假装「一切正常」。
      if (!state.token) return;
      enterDemo('后端不可达，已切换到演示数据');
      await setView('overview');
      return;
    }

    showLogin();
  }

  boot();
})();
