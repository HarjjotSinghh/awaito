/* Awaito desktop. The screens, copy and layout come from the approved handoff v2 mock; the data comes
   from Tauri commands that wrap awaito_cli::api. Every click paints its next state in the same frame,
   then fills in real data when the command returns. */
(() => {
'use strict';
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const esc = s => String(s == null ? '' : s).replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const ic = (id, cls = '') => `<svg class="ic ${cls}" aria-hidden="true"><use href="#i-${id}"/></svg>`;
/* Agent logos are real brand marks (filled, b-* symbols); every other icon is a stroked line icon. */
const BRANDS = new Set(['claude', 'codex', 'cursor', 'gemini', 'copilot', 'opencode', 'amp', 'cline', 'windsurf', 'kiro', 'roo', 'goose', 'kilo']);
const brand = (a, cls = '') => BRANDS.has(a) ? `<svg class="ic brand ${cls}" aria-hidden="true"><use href="#b-${a}"/></svg>` : ic('term', cls);
/* GitHub avatar for a user or org login. The first letter shows until the image loads and stays if it fails
   (offline, or a name GitHub does not know). One size per login, so every place shares one cached image.
   People are round, owners (users or orgs) are rounded squares. */
const GH_LOGIN = /^[A-Za-z0-9][A-Za-z0-9-]{0,38}$/;
const AV_OK = new Set(), AV_BAD = new Set();
function av(login, size = 'sm', shape = '') {
  const l = String(login || '').trim().replace(/^@/, ''), cls = `av ${size}${shape ? ' ' + shape : ''}`;
  if (!GH_LOGIN.test(l)) return `<span class="${cls} none" aria-hidden="true">${ic('owner', 'sm')}</span>`;
  const k = l.toLowerCase(), ini = `<i>${esc(l[0].toUpperCase())}</i>`;
  if (AV_BAD.has(k)) return `<span class="${cls}" aria-hidden="true">${ini}</span>`;
  const src = `https://github.com/${l}.png?size=64`;
  return `<span class="${cls}${AV_OK.has(k) ? ' ok' : ''}" aria-hidden="true">${ini}<img alt="" decoding="async" draggable="false" src="${esc(src)}" data-k="${esc(k)}"></span>`;
}
document.addEventListener('load', e => { const t = e.target; if (t.tagName === 'IMG' && t.dataset.k) { AV_OK.add(t.dataset.k); t.parentNode.classList.add('ok'); } }, true);
document.addEventListener('error', e => { const t = e.target; if (t.tagName === 'IMG' && t.dataset.k) { AV_BAD.add(t.dataset.k); t.remove(); } }, true);
const mark = a => BRANDS.has(a) ? brand(a, 'sm') : ic(a, 'sm');
const RET = '<kbd aria-label="Enter"><svg class="kk"><use href="#k-ret"/></svg></kbd>';
/* Which computer the copy names: the sessions are read from this machine, whatever the OS. */
const OS = /Windows/i.test(navigator.userAgent) ? 'win' : /Mac/i.test(navigator.userAgent) ? 'mac' : 'other';
const HOST = { win: 'this PC', mac: 'this Mac', other: 'this computer' }[OS];
const HOST_NB = HOST.replace(' ', '&nbsp;');
document.documentElement.dataset.os = OS;
function winCall(fn) {
  const w = window.__TAURI__ && window.__TAURI__.window;
  if (w) w.getCurrentWindow()[fn]().catch(() => {});
}
function paintWinCtl(max) {
  const c = $('#wctl'); if (!c) return;
  c.hidden = false;
  const btn = (act, glyph, label, cls = '') => `<button class="wc ${cls}" data-act="${act}" aria-label="${label}" tabindex="-1"><svg aria-hidden="true"><use href="#w-${glyph}"/></svg></button>`;
  c.innerHTML = btn('win-min', 'min', 'Minimize') + btn('win-max', max ? 'restore' : 'max', max ? 'Restore' : 'Maximize') + btn('win-close', 'close', 'Close', 'x');
}
function initWinCtl() {
  if (OS !== 'win') return;
  const w = window.__TAURI__ && window.__TAURI__.window; if (!w) return;
  const win = w.getCurrentWindow();
  const sync = () => win.isMaximized().then(paintWinCtl).catch(() => paintWinCtl(false));
  paintWinCtl(false); sync();
  win.onResized(sync).catch(() => {});
}
const CMD = OS === 'mac' ? '<kbd aria-label="Command"><svg class="kk"><use href="#k-cmd"/></svg></kbd>' : '<kbd aria-label="Control">Ctrl</kbd>';
const reduce = matchMedia('(prefers-reduced-motion: reduce)');
/* no lone last word: join the last two words with a no-break space */
const nb = t => String(t).replace(/ (\S+)$/, ' $1');

/* ---------- Bridge ---------- */
function invoke(cmd, args) {
  const t = window.__TAURI__ && window.__TAURI__.core;
  if (!t) return Promise.reject({ code: 'no_bridge', message: 'Open this page inside the Awaito app' });
  return t.invoke(cmd, args || {});
}
const errText = e => (e && (e.message || e.code)) || String(e || 'Something went wrong');

/* ---------- Time ---------- */
const DAYS = ['Sun', 'Mon', 'Tue', 'Wed', 'Thu', 'Fri', 'Sat'];
const MONTHS = ['Jan', 'Feb', 'Mar', 'Apr', 'May', 'Jun', 'Jul', 'Aug', 'Sep', 'Oct', 'Nov', 'Dec'];
const pad = n => String(n).padStart(2, '0');
const toDate = iso => { if (!iso) return null; const d = new Date(iso); return isNaN(d) ? null : d; };
const hm = d => `${pad(d.getHours())}:${pad(d.getMinutes())}`;
const dayLabel = d => `${DAYS[d.getDay()]} ${d.getDate()} ${MONTHS[d.getMonth()]}`;
const sameDay = (a, b) => a.getFullYear() === b.getFullYear() && a.getMonth() === b.getMonth() && a.getDate() === b.getDate();
function when(iso) {
  const d = toDate(iso); if (!d) return '';
  return sameDay(d, new Date()) ? hm(d) : dayLabel(d);
}
const durTxt = m => m == null ? '' : m < 60 ? `${m} min` : `${Math.floor(m / 60)} h ${m % 60} min`;
function nextWorkdays(n) {
  const out = [], d = new Date();
  while (out.length < n) { d.setDate(d.getDate() + 1); if (d.getDay() !== 0 && d.getDay() !== 6) out.push(dayLabel(d)); }
  return out;
}
const short = sha => String(sha || '').slice(0, 7);

/* GitHub's diffstat: five blocks split by the add to remove ratio; small diffs leave blocks empty */
function blocks(a, d) {
  const t = a + d; let ga, gd;
  if (t < 5) { ga = a; gd = d; } else { ga = Math.round(a / t * 5); gd = 5 - ga; }
  return `<span class="blk" aria-hidden="true">${'<i class="a"></i>'.repeat(ga)}${'<i class="d"></i>'.repeat(gd)}${'<i></i>'.repeat(5 - ga - gd)}</span>`;
}
const diffStat = (a, d, c) => `<span class="dstat${c ? ' c' : ''}" aria-label="${a} lines added, ${d} removed"><span class="a">+${a}</span><span class="d">−${d}</span></span>`;
const plural = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/* ---------- State ---------- */
const S = {
  screen: 'sessions',
  /* the owner whose login picker is open, or null */
  lmenu: null,
  /* repos with sessions, newest first */
  repos: [], scanned: false, scanning: true, scanErr: '',
  view: 'all', ownerLogins: {}, access: null, setupSt: {}, menu: false, adding: false,
  /* setup of one repo */
  setupRoot: null, status: null, setup: 'checking', step: 0, setupErr: '', codexLine: '',
  /* setup of all repos of one owner */
  bulk: null,
  sess: 'loading', diffs: {}, filter: 'all', q: '', sel: 0, selPath: null, note: null,
  cur: null, curLogin: null, phase: 'loading', viewMode: 'preview', card: null, rv: null, warnings: [], waitOpts: [], dateOpts: [], pick: null, calOn: false, calMonth: null, calFocus: 0, waitExtra: [],
  postErr: '', postCode: '', conflict: null, submitted: null, checking: false, posted: null, updated: false, refreshed: false, cardErr: '',
  st: null,
  /* agent folders: rows from the app, the agent being added, the last error, and a change not yet scanned */
  folders: [], fAdding: '', fErr: '', fDirty: false,
};
let seq = 0; /* latest-wins token for screen loads */

/* ---------- Repos, views and logins ---------- */
const lc = s => String(s || '').toLowerCase();
const allRepos = () => S.repos;
const repoBy = root => allRepos().find(r => r.root === root) || null;
const viewKind = () => S.view.startsWith('repo:') ? 'repo' : 'all';
const ownerRepos = owner => S.repos.filter(r => r.owner && lc(r.owner) === lc(owner));
/* one entry per GitHub owner, in the order its newest repo is listed */
const owners = () => [...new Map(S.repos.filter(r => r.owner).map(r => [lc(r.owner), r.owner])).values()];
/* the repos sessions are listed from; a chosen repo that is gone falls back to all */
function viewRepos() {
  if (viewKind() === 'all') return S.repos;
  const r = repoBy(S.view.slice(5)); return r ? [r] : [];
}
function fixView() { if (viewKind() === 'repo' && !repoBy(S.view.slice(5))) S.view = 'all'; }
function viewLabel() { const r = viewKind() === 'repo' && repoBy(S.view.slice(5)); return r ? r.name : 'All repos'; }
const activeLogin = () => { const a = S.access && S.access.logins.find(l => l.active); return a ? a.login : null; };
/* the login that reads and posts for a repo: the user's pick for its owner when that login can see this
   repo, else the active login when it can, else the first login that can */
function loginFor(repo) {
  if (!repo || !repo.owner) return null;
  const k = lc(repo.owner), pick = S.ownerLogins[k] || (S.access && S.access.defaults[k]) || null;
  const a = accessOf(repo);
  if (!a || !a.logins.length) return pick;
  const sees = l => !!l && a.logins.some(x => lc(x) === lc(l));
  if (sees(pick)) return pick;
  const act = activeLogin();
  return sees(act) ? act : a.logins[0];
}
const shownLogin = repo => loginFor(repo) || activeLogin();
// Reading the PR list may fall back to another login. Approval never does.
const cardLogin = repo => S.ownerLogins[lc(repo.owner)] || shownLogin(repo);
function loginWarning() {
  if (!S.curLogin) return 'Check your GitHub login before approving this card.';
  const a = accessOf(S.cur.repo);
  if (a && (a.logins.length || noAccess(S.cur.repo)) && !a.logins.some(l => lc(l) === lc(S.curLogin))) {
    return `@${S.curLogin} can't see ${S.cur.repo.owner_repo}. Choose another GitHub login.`;
  }
  return '';
}
function loginAction() {
  if (!S.curLogin) return 'check-login';
  if (!loginWarning()) return '';
  return ownerLogins(S.cur.repo.owner).length ? 'login' : 'check-login';
}
function accessOf(repo) {
  if (!S.access || !repo || !repo.owner_repo) return null;
  return S.access.repos.find(a => lc(a.owner_repo) === lc(repo.owner_repo)) || null;
}
/* no login sees it, as far as gh answered: a failed or pending check is not "no access" */
const noAccess = repo => {
  const a = accessOf(repo);
  return !!(a && !a.logins.length && !(a.unknown || []).length && !a.pending && !S.access.error && S.access.logins.length);
};
/* gh itself is the problem: no answer about a repo or its PRs means anything until that is fixed */
function ghTrouble() {
  const a = S.access; if (!a) return null;
  if (a.error && a.error.code === 'no_gh') return { row: 'gh not found', title: 'Install the GitHub CLI', text: 'Awaito reads pull requests and posts through gh. Get it from cli.github.com, then choose Look again.' };
  if (!a.error && !a.busy && !a.logins.length) return { row: 'gh signed out', title: 'gh is signed out of GitHub', text: 'Run gh auth login in a terminal, then choose Look again.' };
  return null;
}
/* a failed read of the PR list: unknown, never "no PR yet" */
const prsFailed = repo => { const d = RD[repo.root]; return (d && d.prsErr) || ''; };
/* the PRs of a repo are read only once its login is known, so a late answer never reads them twice */
function accessLanded(repo) {
  if (!repo.owner_repo || S.accessFailed) return true;
  if (!S.access) return false;
  const a = accessOf(repo);
  return a ? !a.pending : !S.access.busy;
}
/* logins that can see any repo of an owner, in gh's order */
function ownerLogins(owner) {
  if (!S.access) return [];
  const can = new Set();
  S.access.repos.forEach(a => { if (lc(a.owner_repo.split('/')[0]) === lc(owner)) a.logins.forEach(l => can.add(lc(l))); });
  return S.access.logins.map(l => l.login).filter(l => can.has(lc(l)));
}
const isReady = root => { const s = S.setupSt[root]; return !!(s && s.ready); };
function stateText(root) {
  const s = S.setupSt[root]; if (!s) return '';
  if (s.ready) return 'Ready';
  if (s.hook !== 'ready' && s.workflow !== 'ready') return 'Not set up';
  if (s.hook !== 'ready') return 'Hook missing';
  return s.workflow === 'differs' ? 'Workflow differs' : 'Workflow missing';
}
const relPath = (root, p) => String(p).startsWith(root + '/') ? String(p).slice(root.length + 1) : String(p);

/* ---------- Repo data: sessions and open PRs per repo, at most 4 reads at once ---------- */
const RD = {};
let active = 0; const waitq = [];
const slot = () => active < 4 ? (active++, Promise.resolve()) : new Promise(r => waitq.push(r));
const free = () => { const n = waitq.shift(); if (n) n(); else active--; };
/* sessions load at once; open PRs wait for access (ensurePrs), so they are read as the right login */
/* cached reads go stale after STALE_MS: the next view or window focus reads them again, keeping the old rows on screen meanwhile */
const STALE_MS = 30000;
const stale = at => Date.now() - at > STALE_MS;
function ensureRepo(repo, limit) {
  const old = RD[repo.root];
  if (old && old.limit >= limit && old.state === 'ok' && stale(old.at) && !old.again) {
    old.again = true;
    old.p = (async () => {
      await slot();
      try { old.sessions = await invoke('sessions', { root: repo.root, limit: old.limit }); old.at = Date.now(); } catch (e) { /* keep the rows we have */ } finally { old.again = false; free(); }
    })();
    return old.p;
  }
  if (old && old.limit >= limit && old.state !== 'error') return old.p;
  const nd = RD[repo.root] = {
    state: 'loading', sessions: [], err: '', limit, p: null, at: 0, again: false,
    prs: old ? old.prs : [], prsErr: old ? old.prsErr : '', prsDone: old ? old.prsDone : false, prsLogin: old ? old.prsLogin : undefined, pp: old ? old.pp : null, prsAt: old ? old.prsAt : 0, prsBusy: old ? old.prsBusy : false,
  };
  nd.p = (async () => {
    await slot();
    try { nd.sessions = await invoke('sessions', { root: repo.root, limit }); nd.state = 'ok'; nd.at = Date.now(); } catch (e) { nd.state = 'error'; nd.err = errText(e); } finally { free(); }
  })();
  return nd.p;
}
function ensurePrs(repo) {
  const d = RD[repo.root]; if (!d) return null;
  if (!repo.owner_repo) { d.prsDone = true; return Promise.resolve(); }
  if (!accessLanded(repo)) return null;
  const login = loginFor(repo);
  if (d.pp && d.prsLogin === login && (d.prsBusy || !stale(d.prsAt))) return d.pp;
  if (d.prsLogin !== login) d.prsAt = 0;
  d.prsLogin = login; d.prsBusy = true;
  const p = d.pp = (async () => {
    await slot();
    try {
      const prs = await invoke('open_prs', { root: repo.root, login });
      const t = RD[repo.root]; if (t && t.pp === p) { t.prs = prs; t.prsErr = ''; }
    } catch (e) { const t = RD[repo.root]; if (t && t.pp === p && !t.prsAt) { t.prs = []; t.prsErr = errText(e); } } finally { free(); const t = RD[repo.root]; if (t && t.pp === p) { t.prsDone = true; t.prsBusy = false; t.prsAt = Date.now(); } }
  })();
  return p;
}
const dropRepoData = () => { Object.keys(RD).forEach(k => delete RD[k]); S.diffs = {}; };

/* ---------- Derived: sessions matched to pull requests ---------- */
function repoRows(repo) {
  const d = RD[repo.root]; if (!d || d.state !== 'ok') return [];
  if (!d.prsDone) return d.sessions.filter(s => !s.error).map(s => ({ s, pr: null, card: null, older: false, checks: '', note: '', repo, key: '', wait: true }));
  const byRef = new Map(d.prs.map(p => [p.head_ref, p]));
  const seen = new Set(), blind = noAccess(repo);
  return d.sessions.filter(s => !s.error).map(s => {
    const pr = s.branch ? byRef.get(s.branch) || null : null;
    const older = !!(s.branch && seen.has(s.branch));
    if (s.branch) seen.add(s.branch);
    const card = pr && pr.card;
    let checks;
    if (card && !older) { const c = card.counts, tot = c.ran + c.not_run + c.unverified; checks = tot ? `${c.ran} of ${tot} checks ran` : 'No checks listed'; }
    else checks = s.checks_ran ? plural(s.checks_ran, 'check ran', 'checks ran') : 'No checks ran';
    /* what picking this row means for the card, in words only */
    const note = older ? 'Older session' : !card ? '' : card.stale ? 'Card out of date' : 'Card posted';
    return { s, pr, card, older, blind, checks, note, repo, key: diffKey(s, pr) };
  });
}
const byEnd = (a, b) => String(b.s.ended_at || '').localeCompare(String(a.s.ended_at || ''));
const agentOk = r => S.filter === 'all' || r.s.agent === S.filter;
/* every word typed must appear in the session's title, repo, branch, agent or PR number */
function matches(r) {
  const words = lc(S.q).split(/\s+/).filter(Boolean); if (!words.length) return true;
  const hay = lc([r.s.summary, r.repo.owner_repo || r.repo.name, r.s.branch, r.s.agent_name, r.pr ? `#${r.pr.number} ${r.pr.title || ''}` : ''].join(' '));
  return words.every(w => hay.includes(w));
}
/* the list as drawn: one list, newest session first */
const orderedRows = () => viewRepos().flatMap(repoRows).filter(r => agentOk(r) && matches(r)).sort(byEnd);
const rowsAll = () => viewRepos().flatMap(repoRows);
function diffReq(s, pr) {
  if (pr) return { base: pr.base_ref || null, heads: [pr.head_sha, pr.head_ref].filter(Boolean) };
  if (s.branch) return { base: null, heads: [s.branch] };
  return null;
}
function diffKey(s, pr) { const q = diffReq(s, pr); return q ? `${q.base || ''}..${q.heads.join(',')}` : ''; }
const dk = r => `${r.repo.root}|${r.key}`;

/* ---------- Progress, dock, small parts ---------- */
function prog(cur, opts = {}) {
  const names = ['Set up', 'Pick', 'Check', 'Post'];
  return `<div class="prog" aria-label="Progress">${names.map((n, i) => {
    let cls = i < cur ? 'done' : i === cur ? 'cur' : '';
    if (opts.allDone) cls = 'cur';
    if (opts.warnLast && i === 3) cls = 'warn';
    return `<div class="s ${cls}"><i></i><span>${n}</span></div>`;
  }).join('')}</div>`;
}
const dock = (dot, n, label, act) => `<div class="rd"><span class="dot ${dot}"></span><b>${n}</b><span class="l">${label}</span></div>${act}`;
const fine = (icon, t, warn) => `<p class="fine${warn ? ' warn' : ''}">${ic(icon, 'sm')}<span>${t}</span></p>`;
/* skeleton widths are classes: the app's CSP allows no inline styles */
const skel = w => `<span class="skel w${w.replace('%', '')}"></span>`;
const backBtn = (act, label) => `<button class="back" data-act="${act}" aria-label="${label}">${ic('back', 'sm')}</button>`;

/* ---------- Header: which repo to list sessions from ---------- */
function paintWhere() {
  $('#where').innerHTML = `<button class="wsw" data-act="menu" aria-haspopup="menu" aria-expanded="${S.menu}" aria-label="Choose a repo">${ic(viewKind() === 'all' ? 'stack' : 'folder', 'sm')}<span class="repo-n">${esc(viewLabel())}</span>${ic('chev', 'sm')}</button>`;
}
function loginChip(owner) {
  const opts = ownerLogins(owner), cur = shownLogin({ owner });
  /* no signed-in login sees this owner: the rows say so, a chip would only mislead */
  if (!cur || (S.access && !opts.length && !S.ownerLogins[lc(owner)])) return '';
  if (!opts.length || (opts.length === 1 && lc(opts[0]) === lc(cur))) return `<span class="lg">${av(cur, 'xs')}@${esc(cur)}</span>`;
  const open = S.lmenu && lc(S.lmenu) === lc(owner);
  return `<button class="cyc sm" data-act="login" data-owner="${esc(owner)}" aria-haspopup="menu" aria-expanded="${!!open}" aria-label="GitHub login for ${esc(owner)}: @${esc(cur)}">${av(cur, 'xs')}@${esc(cur)}${ic('chev', 'sm')}</button>`;
}
function menuRepo(r) {
  const cur = S.view === `repo:${r.root}`;
  const t2 = [r.owner || 'Not on GitHub', noAccess(r) ? 'no login sees it' : r.sessions ? plural(r.sessions, 'session', 'sessions') : 'no sessions yet', isReady(r.root) ? '' : lc(stateText(r.root))].filter(Boolean).join(', ');
  return `<div class="mrow" aria-current="${cur}"><button class="mi" role="menuitem" data-act="view" data-to="repo:${esc(r.root)}">${ic('folder', 'sm')}<span><span class="t1">${esc(r.name)}</span><span class="t2">${esc(t2)}</span></span></button></div>`;
}
/* one row per GitHub owner: set up its repos, choose the login its cards post as */
function menuOwner(owner) {
  const n = ownerRepos(owner).filter(r => S.setupSt[r.root] && !isReady(r.root)).length;
  return `<div class="mrow own">${av(owner, 'sm', 'sq')}<span class="t1">${esc(owner)}</span>${n ? `<button class="ghost" data-act="bulk" data-owner="${esc(owner)}">Set up ${plural(n, 'repo', 'repos')}</button>` : ''}${loginChip(owner)}</div>`;
}
function menuHtml() {
  let h = `<div class="mgrp"><div class="mrow" aria-current="${S.view === 'all'}"><button class="mi" role="menuitem" data-act="view" data-to="all">${ic('stack', 'sm')}<span><span class="t1">All repos</span><span class="t2">${plural(S.repos.length, 'repo', 'repos')} with sessions in 30&nbsp;days</span></span></button></div></div>`;
  if (S.repos.length) h += `<div class="mgrp">${S.repos.map(menuRepo).join('')}</div>`;
  const own = owners().map(menuOwner).join('');
  if (own) h += `<div class="mgrp"><p class="mlab">Post cards as</p>${own}</div>`;
  h += `<div class="mgrp"><div class="mrow"><button class="mi" role="menuitem" data-act="add" ${S.adding ? 'disabled' : ''}>${ic('plus', 'sm')}<span class="t1">${S.adding ? 'Choosing a folder' : 'Add repo'}</span></button></div><div class="mrow"><button class="mi" role="menuitem" data-act="folders">${ic('folder', 'sm')}<span class="t1">Agent folders</span></button></div></div>`;
  return h;
}
function paintMenu() {
  const m = $('#menu');
  m.hidden = !S.menu;
  if (S.menu) m.innerHTML = menuHtml();
  paintWhere();
}
function toggleMenu(on) { S.menu = on === undefined ? !S.menu : on; paintMenu(); }
function setView(to) {
  S.view = to; fixView(); S.q = ''; pickFirst(); S.menu = false; paintMenu();
  invoke('set_view', { view: S.view }).catch(() => {});
  goSessions();
}
function takeRepos(repos) {
  S.repos = repos || [];
  fixView(); paintMenu();
}
/* The login picker: a small menu under the chip that lists every login that sees this owner. */
function toggleLoginMenu(owner, btn) {
  const m = $('#lmenu');
  if (!owner || (S.lmenu && lc(S.lmenu) === lc(owner))) { S.lmenu = null; m.hidden = true; return syncLoginChips(); }
  const opts = ownerLogins(owner); if (!opts.length) return;
  const cur = lc(shownLogin({ owner }));
  S.lmenu = owner;
  m.innerHTML = `<p class="mlab">Post as</p>` + opts.map(l => `<div class="mrow" aria-current="${lc(l) === cur}"><button class="mi" role="menuitemradio" aria-checked="${lc(l) === cur}" data-act="pick-login" data-owner="${esc(owner)}" data-login="${esc(l)}"><span class="ck">${lc(l) === cur ? ic('check', 'sm') : ''}</span>${av(l)}<span class="t1">@${esc(l)}</span></button></div>`).join('');
  m.hidden = false;
  const r = btn.getBoundingClientRect(), w = $('#win').getBoundingClientRect();
  const top = r.bottom + 6 + m.offsetHeight <= w.bottom ? r.bottom + 6 : r.top - m.offsetHeight - 6;
  m.style.top = `${Math.max(6, Math.round(top - w.top))}px`;
  m.style.right = `${Math.round(w.right - r.right)}px`;
  syncLoginChips();
  const first = m.querySelector('[aria-checked="true"]') || m.querySelector('button'); if (first) first.focus();
}
function syncLoginChips() { $$('[data-act="login"]').forEach(b => b.setAttribute('aria-expanded', String(!!S.lmenu && lc(S.lmenu) === lc(b.dataset.owner)))); }
function withoutComment(row) {
  return { ...row, card: null, pr: { ...row.pr, card: null } };
}
function setLogin(owner, next) {
  toggleLoginMenu(null);
  if (!next) return;
  const busy = S.screen === 'card' && S.phase === 'posting' ? S.cur
    : S.screen === 'stale' && S.st.state === 'refreshing' ? S.st.row : null;
  if (busy && lc(busy.repo.owner) === lc(owner)) {
    return toast('Wait to change the login', 'Try again when the current request finishes.');
  }
  S.ownerLogins[lc(owner)] = next;
  paintMenu();
  if (S.screen === 'sessions') { render(false); loadView(); }
  const c = S.cur;
  if (S.screen === 'card' && c && lc(c.repo.owner) === lc(owner) && lc(next) !== lc(S.curLogin)) {
    // Keep the exact draft. The previous login's comment and replacement consent
    // do not belong to the new account. A write already in flight keeps its login.
    const row = withoutComment(c);
    if (S.phase === 'edit') {
      ++seq;
      S.cur = row; S.curLogin = next;
      resetPost();
      render(false);
    } else if (S.phase === 'loading' || S.phase === 'error') openCard(row, S.refreshed);
  }
  invoke('set_owner_login', { owner, login: next }).catch(() => {});
}
async function addRepo() {
  if (S.adding) return;
  S.adding = true; paintMenu();
  try {
    const a = await invoke('add_repo');
    S.adding = false; S.menu = false;
    if (a) {
      takeRepos(a.repos); S.view = `repo:${a.root}`; paintMenu();
      loadAccess(false);
      await loadSetupStates();
      if (!isReady(a.root)) return goSetup(a.root);
      return goSessions();
    }
  } catch (e) { S.adding = false; S.scanErr = errText(e); }
  paintMenu(); if (S.screen === 'sessions') render(false);
}
async function loadSetupStates() {
  const roots = allRepos().map(r => r.root); if (!roots.length) return;
  try { (await invoke('setup_states', { roots })).forEach(s => { S.setupSt[s.root] = s; }); } catch (e) { /* states stay unknown */ }
}
/* access answers come from a cache at once and refresh in the background: ask again while it runs.
   A failed call leaves access unknown, and PRs are then read as gh's active login. */
let accessTimer = 0, accessAt = 0;
async function loadAccess(force) {
  accessAt = Date.now(); clearTimeout(accessTimer);
  try {
    const a = await invoke('repo_access', { force: !!force });
    const editing = S.screen === 'card' && S.cur && S.phase === 'edit';
    const previous = editing && loginWarning();
    const action = editing && loginAction();
    S.access = a; S.accessFailed = !!(a.error && !a.logins.length);
    if (S.screen === 'card' && S.cur && (S.phase === 'edit' || S.phase === 'loading')) {
      if (!S.curLogin && cardLogin(S.cur.repo)) {
        S.curLogin = cardLogin(S.cur.repo);
        // The PR read without an account cannot authorize a replacement.
        S.cur = { ...S.cur, card: null };
      }
      if (editing && (previous !== loginWarning() || action !== loginAction())) render(false);
    }
    if (a.busy) accessTimer = setTimeout(() => loadAccess(false), 400);
  } catch (e) { S.accessFailed = true; }
  if (S.menu) paintMenu();
  /* PRs start for each repo whose access landed; a login that changed reads them again */
  if (S.screen === 'sessions') { schedulePaint(); viewRepos().forEach(r => startPrs(r, seq)); }
}
window.addEventListener('focus', () => {
  if (Date.now() - accessAt > 60000) loadAccess(false);
  if (S.screen === 'sessions') loadView(); /* reads again only what went stale */
});

/* ---------- Setup of one repo ---------- */
function toolRows() {
  const st = S.status, looking = S.setup === 'checking' || !st;
  const ag = id => st && st.agents.find(a => a.agent === id);
  const rows = [
    ['claude', 'Claude Code', ag('claude')],
    ['codex', 'Codex', ag('codex')],
  ].map(([i, t, a]) => [i, t, a && a.installed ? `Its sessions are on ${HOST}` : `Not found on ${HOST}`, a && a.installed ? 'ok' : '', a && a.installed ? 'Found' : 'Not found']);
  const gh = !st ? ['', 'Not found'] : st.gh_login ? ['ok', 'Signed in'] : st.gh_available ? ['warn', 'Signed out'] : ['', 'Not found'];
  rows.push(['term', 'GitHub CLI', st && st.gh_login ? `Signed in as @${st.gh_login}` : st && st.gh_available ? 'Run gh auth login first' : `Not found on ${HOST}`, gh[0], gh[1]]);
  const html = rows.map(([i, t, s, k, ok]) => `<div class="row"><span class="disc">${mark(i)}</span><span><span class="t1">${t}</span><span class="t2">${looking ? `Looking on ${HOST_NB}` : esc(s)}</span></span>
    <span class="stat">${looking ? '<span class="dot pulse"></span>Looking' : `<span class="dot ${k}"></span>${ok}`}</span></div>`).join('');
  return { html, found: looking ? 0 : rows.filter(r => r[3] === 'ok').length };
}
const hookIn = st => !!(st && (st.hook_installed_project || st.hook_installed_global));
const flowIn = st => !!(st && st.workflow_installed && st.workflow_up_to_date);
function scrSetup() {
  const st = S.status, s = S.setup, repo = repoBy(S.setupRoot);
  const name = repo ? repo.name : String(S.setupRoot || '').split('/').pop();
  const tools = toolRows();
  const inst = (i, isIn) => isIn || s === 'done' || (s === 'installing' && S.step > i) ? '<span class="dot ok"></span>Added'
    : s === 'installing' && S.step === i ? '<span class="dot pulse"></span>Adding' : '<span class="dot"></span>To add';
  const add = `
    <div class="row"><span class="disc">${ic('hook', 'sm')}</span><span><span class="t1">Claude Code hook</span><span class="t2">Tells Awaito a session ended</span></span><span class="stat">${inst(0, hookIn(st))}</span></div>
    <div class="row"><span class="disc">${ic('flow', 'sm')}</span><span><span class="t1">GitHub Action</span><span class="t2">Flags the card on new commits</span></span><span class="stat">${inst(1, flowIn(st))}</span></div>
    <div class="row"><span class="disc">${ic('paste', 'sm')}</span><span><span class="t1">Codex line</span><span class="t2">Paste once into Codex config</span></span><span class="stat"><button class="btn sm" data-act="copy" data-copy="notify" ${st ? '' : 'disabled'}>${ic('copy', 'sm')}<span>Copy</span></button></span></div>`;
  const title = s === 'done' ? `${esc(name)} is ready` : `Set up Awaito for ${esc(name)}`;
  const sub = s === 'done' ? 'Next, pick an agent session and turn it into a card for its pull&nbsp;request.'
    : `Awaito reads your agent sessions on ${HOST} and drafts one card for each pull&nbsp;request.`;
  const body = `
    <div class="headrow">${backBtn('to-sessions', 'Back to sessions')}<div class="head"><h1>${title}</h1><p class="sub">${sub}</p></div></div>
    <div class="g2"><div><p class="sec-l">Found on ${HOST}</p><div class="list">${tools.html}</div></div>
      <div><p class="sec-l">Added to this repo</p><div class="list">${add}</div></div></div>`
    + (S.setupErr ? fine('alert', esc(nb(S.setupErr)), true)
      : s === 'done' ? fine('check', 'Commit the new files when you are&nbsp;ready.') : fine('shield', 'Nothing else in this repo&nbsp;changes.'));
  let act;
  if (s === 'done') act = `<button class="btn fill" data-act="to-repo">Pick a session ${RET}</button>`;
  else act = `<button class="btn fill" data-act="install" ${s !== 'ready' ? 'disabled' : ''}>${s === 'installing' ? 'Setting up' : 'Set up this repo'} ${RET}</button>`;
  const added = (hookIn(st) ? 1 : 0) + (flowIn(st) ? 1 : 0);
  const d = !st || s === 'checking' ? dock('pulse', '0', 'of 3 tools found', act)
    : s === 'ready' ? dock(tools.found === 3 ? 'ok' : 'warn', String(tools.found), 'of 3 tools found', act)
    : s === 'installing' ? dock('pulse', String(Math.max(S.step, added)), 'of 2 files added', act)
    : dock('ok', '2', 'of 2 files added', act);
  return { w: PW, html: prog(0) + `<div class="pbody">${body}</div>`, dock: d };
}
async function goSetup(root) {
  const my = ++seq;
  S.screen = 'setup'; S.setupRoot = root; S.status = null; S.setup = 'checking'; S.setupErr = ''; S.step = 0;
  render();
  try {
    const st = await invoke('repo_status', { root });
    if (my !== seq) return;
    S.status = st; S.setup = hookIn(st) && flowIn(st) ? 'done' : 'ready';
  } catch (e) { if (my !== seq) return; S.setup = 'ready'; S.setupErr = errText(e); }
  render(false);
}
async function install() {
  const st = S.status, root = S.setupRoot; if (!st || S.setup !== 'ready') return;
  const my = ++seq;
  S.setup = 'installing'; S.setupErr = ''; S.step = hookIn(st) ? 1 : 0; render(false);
  try {
    if (!hookIn(st)) { const r = await invoke('setup_step', { root, step: 'hook' }); S.codexLine = r.codex_notify_line || S.codexLine; }
    if (my !== seq) return;
    S.step = 1; render(false);
    if (!flowIn(st)) await invoke('setup_step', { root, step: 'workflow' });
    if (my !== seq) return;
    S.step = 2;
    const fresh = await invoke('repo_status', { root });
    if (my !== seq) return;
    S.status = fresh; S.setup = 'done';
  } catch (e) {
    if (my !== seq) return;
    S.setup = 'ready'; S.setupErr = errText(e);
    invoke('repo_status', { root }).then(f => { if (my === seq && S.screen === 'setup') { S.status = f; render(false); } }).catch(() => {});
  }
  loadSetupStates();
  if (S.screen === 'setup') render(false);
}

/* ---------- Setup of every repo of one owner: the files first, then one click ---------- */
function scrBulk() {
  const b = S.bulk, items = b.plan || [];
  const files = items.reduce((n, x) => n + x.files.length, 0);
  const res = b.results || [];
  const okRoot = root => { const r = res.find(x => x.repo_root === root); return r && !r.hook_error && !r.workflow_error; };
  const block = x => {
    const repo = repoBy(x.root), name = repo ? repo.name : x.root.split('/').pop();
    const rows = x.files.map(f => `<div class="row frow"><code>${esc(relPath(x.root, f.path))}</code><span class="stat">${b.state === 'done' ? (okRoot(x.root) ? '<span class="dot ok"></span>Written' : '<span class="dot bad"></span>Not written') : b.state === 'running' ? '<span class="dot pulse"></span>Writing' : f.action === 'update' ? 'Update' : 'Create'}</span></div>`).join('')
      + (x.workflow_kept ? '<div class="row frow"><span class="t2">Its own workflow file stays as it&nbsp;is</span></div>' : '')
      + (!x.files.length && !x.workflow_kept ? '<div class="row frow"><span class="t2">Nothing to write</span></div>' : '');
    return `<div><p class="sec-l">${ic('folder', 'sm')}${esc(name)}</p><div class="list cmp">${rows}</div></div>`;
  };
  const loading = b.state === 'loading';
  const list = loading ? `<div class="g2">${[0, 1].map(() => `<div><p class="sec-l">${skel('46%')}</p><div class="list cmp"><div class="row frow">${skel('70%')}</div><div class="row frow">${skel('60%')}</div></div></div>`).join('')}</div>`
    : items.length ? `<div class="g2">${items.map(block).join('')}</div>` : `<div class="empty"><span class="disc">${ic('check', 'sm')}</span><b>Every repo here is set up</b><p>Nothing to write in ${esc(b.owner)}.</p></div>`;
  const ready = ownerRepos(b.owner).filter(r => isReady(r.root) && !items.some(x => x.root === r.root)).length;
  const foot = b.err ? fine('alert', esc(nb(b.err)), true)
    : b.state === 'done' ? fine('check', 'Commit the new files in each repo when you are&nbsp;ready.')
    : fine('shield', `Awaito writes only these files. It never commits or&nbsp;pushes.${ready ? ` ${plural(ready, 'repo is', 'repos are')} already&nbsp;set&nbsp;up.` : ''}`);
  const body = `<div class="headrow">${backBtn('to-sessions', 'Back to sessions')}<div class="head"><h1>Set up all repos in ${esc(b.owner)}</h1><p class="sub">Check the files, then set them all up in one&nbsp;go.</p></div></div>${list}${foot}`;
  let d;
  if (loading) d = dock('pulse', '0', 'files to write', `<button class="btn fill" disabled>Set up repos ${RET}</button>`);
  else if (b.state === 'done') { const n = items.filter(x => okRoot(x.root)).length; d = dock(n === items.length ? 'ok' : 'warn', String(n), `of ${plural(items.length, 'repo', 'repos')} set up`, `<button class="btn fill" data-act="to-sessions">Back to sessions ${RET}</button>`); }
  else d = dock(b.state === 'running' ? 'pulse' : '', String(files), `${files === 1 ? 'file' : 'files'} in ${plural(items.length, 'repo', 'repos')}`, `<button class="btn fill" data-act="bulk-run" ${b.state !== 'ready' || !items.length ? 'disabled' : ''}>${b.state === 'running' ? 'Setting up' : `Set up ${plural(items.length, 'repo', 'repos')}`} ${RET}</button>`);
  return { w: PW, html: prog(0) + `<div class="pbody">${body}</div>`, dock: d };
}
async function goBulk(owner) {
  const my = ++seq;
  const roots = ownerRepos(owner).filter(r => !isReady(r.root)).map(r => r.root);
  S.screen = 'bulk'; S.menu = false; paintMenu(); S.bulk = { owner, roots, plan: null, state: 'loading', results: null, err: '' };
  render();
  try {
    const plan = roots.length ? await invoke('setup_plan', { roots }) : [];
    if (my !== seq) return;
    S.bulk.plan = plan.filter(x => x.files.length || x.workflow_kept); S.bulk.state = 'ready';
  } catch (e) { if (my !== seq) return; S.bulk.plan = []; S.bulk.state = 'ready'; S.bulk.err = errText(e); }
  render(false);
}
async function runBulk() {
  const b = S.bulk; if (!b || b.state !== 'ready' || !b.plan.length) return;
  const my = ++seq;
  b.state = 'running'; b.err = ''; render(false);
  try {
    const files = b.plan.flatMap(x => x.files.map(f => f.path));
    b.results = await invoke('setup_repos', { roots: b.plan.map(x => x.root), files });
    const bad = b.results.find(r => r.hook_error || r.workflow_error);
    if (bad) b.err = bad.hook_error || bad.workflow_error;
  } catch (e) {
    if (e && e.code === 'plan_changed') {
      // Something changed after the preview: show the new plan for approval, write nothing.
      if (my !== seq) return;
      const err = errText(e);
      await goBulk(b.owner);
      if (S.bulk) S.bulk.err = err;
      render(false);
      return;
    }
    b.results = []; b.err = errText(e);
  }
  await loadSetupStates();
  if (my !== seq) return;
  b.state = 'done'; render(false);
}

/* ---------- Session picker ---------- */
function sessRow(r, i, multi) {
  const s = r.s, ds = S.diffs[dk(r)];
  const meta = [durTxt(s.minutes), s.ended_at ? `ended ${when(s.ended_at)}` : ''].filter(Boolean).join(', ');
  const rn = multi ? `<span class="rn">${esc(r.repo.name)}</span> · ` : '';
  const t2 = `<span class="t2">${rn}${esc(s.agent_name)}${s.branch ? ` on <span class="br">${esc(s.branch)}</span>` : ''}${meta ? `, ${esc(meta)}` : ''}</span>`;
  const diff = r.wait ? skel('70%') : ds === undefined ? (r.key ? skel('70%') : '<span class="t2">No branch</span>')
    : ds ? `<span class="t2">${diffStat(ds.added, ds.removed)} in ${plural(ds.files, 'file', 'files')}</span>` : '<span class="t2">No changes found</span>';
  const local = !r.repo.owner, gh = ghTrouble();
  const prl = local ? `${ic('branch', 'sm')}Not on GitHub` : r.wait ? skel('46%') : gh ? `${ic('alert', 'sm')}${gh.row}` : r.blind ? `${ic('branch', 'sm')}No access` : r.pr ? `${ic(r.pr.is_draft ? 'prdraft' : 'pr', 'sm')}PR #${r.pr.number}<span class="st-l">${r.pr.is_draft ? 'Draft' : 'Open'}</span>` : prsFailed(r.repo) ? `${ic('alert', 'sm')}PRs not read` : `${ic('branch', 'sm')}No PR yet`;
  const rt = r.wait ? skel('70px') : `<span class="t2">${r.checks}</span>${r.note ? `<span class="t2">${r.note}</span>` : ''}`;
  return `
    <div class="row srow" role="option" id="sr${i}" data-i="${i}" aria-selected="${i === S.sel}">
      <span class="disc ag">${brand(s.agent || 'claude', 'ag')}</span>
      <span class="cl"><span class="t1">${esc(s.summary || 'Untitled session')}</span>${t2}</span>
      <span class="cl"><span class="l1 prl">${prl}</span>${diff}</span>
      <span class="rt">${rt}</span>
    </div>`;
}
/* The selection follows its session when rows land above it; a list the user has not moved in stays on the first row. */
const pickFirst = () => { S.sel = 0; S.selPath = null; };
const pickRowAt = (rows, i) => { S.sel = i; S.selPath = rows[i] ? rows[i].s.path : null; };
function sessRows() {
  const rows = orderedRows(), multi = viewKind() !== 'repo';
  if (S.selPath) { const at = rows.findIndex(r => r.s.path === S.selPath); if (at >= 0) S.sel = at; else pickFirst(); }
  if (S.sel >= rows.length) pickFirst();
  if (!rows.length) {
    const agent = { claude: 'Claude Code', codex: 'Codex' }[S.filter];
    const what = S.q.trim() ? `No session matches “${esc(S.q.trim())}”${agent ? ` in ${agent}` : ''}` : `No ${agent || 'agent'} sessions here`;
    return `<div class="empty"><span class="disc">${ic('search', 'sm')}</span><b>${what}</b><p>${multi ? 'Awaito lists the 10 newest sessions of each repo. Choose one repo to list&nbsp;30.' : 'Awaito lists the 30 newest sessions of this&nbsp;repo.'}</p><button class="btn" data-act="clear-find">Show all sessions</button></div>`;
  }
  return `<div class="list" role="listbox" aria-label="Sessions, newest first" id="slist">${rows.map((r, i) => sessRow(r, i, multi)).join('')}</div>`;
}
function skelRows() {
  const one = `<div class="row srow sk" aria-hidden="true"><span class="disc ag"></span>
    <span class="cl">${skel('78%')}${skel('52%')}</span><span class="cl">${skel('46%')}${skel('64%')}</span><span class="rt">${skel('70px')}</span></div>`;
  return `<div class="list">${one.repeat(3)}</div>`;
}
/* the button names what picking the selected session does */
function openBtn() {
  const r = orderedRows()[S.sel];
  const label = !r || !r.pr ? 'Build card' : r.card && r.card.stale && !r.older ? `Refresh card on PR #${r.pr.number}` : r.card ? `Update card on PR #${r.pr.number}` : `Build card for PR #${r.pr.number}`;
  return `<button class="btn fill" data-act="open-sel" id="openBtn" ${r ? '' : 'disabled'}>${label} ${RET}</button>`;
}
function headSub() {
  const repos = viewRepos();
  const from = viewKind() === 'repo' ? esc(repos[0].owner_repo || repos[0].name) : plural(repos.length, 'repo', 'repos');
  return `Recent sessions from ${from}, newest first. The one you pick becomes a card on its pull&nbsp;request.`;
}
function findBox() {
  return `<div class="find">${ic('search', 'sm')}<input id="find" data-f="q" type="text" value="${esc(S.q)}" placeholder="Search by title, repo, branch or PR" spellcheck="false" autocomplete="off" role="combobox" aria-expanded="true" aria-controls="slist" aria-activedescendant="sr${S.sel}" aria-label="Search sessions"></div>`;
}
/* typing repaints the rows and the dock only, so the field keeps its focus and caret */
function setFind(q) {
  if (!S.q && S.filter === 'all') S.fMinH = panel.offsetHeight;
  S.q = q; pickFirst(); paintRows();
}
function clearFind() { S.q = ''; S.filter = 'all'; pickFirst(); render(false); const f = $('#find'); if (f) f.focus(); }
function headActs() {
  const repo = viewKind() === 'repo' ? viewRepos()[0] : null;
  const fl = { all: 'All agents', claude: 'Claude Code', codex: 'Codex' }[S.filter];
  const filter = rowsAll().length ? `<button class="cyc fpick" data-act="filter" aria-haspopup="menu" aria-expanded="${S.pick === 'filter'}" aria-label="Agent filter: ${esc(fl)}">${S.filter === 'all' ? ic('stack', 'sm') : mark(S.filter)}<span class="cv">${esc(fl)}</span>${ic('chev', 'sm')}</button>` : '';
  let setup = '';
  if (repo && S.setupSt[repo.root] && !isReady(repo.root)) setup = `<button class="btn" data-act="setup" data-root="${esc(repo.root)}">Set up this repo</button>`;
  const login = repo && repo.owner ? loginChip(repo.owner) : '';
  return { top: login || setup ? `<div class="hacts">${login}${setup}</div>` : '', bar: rowsAll().length ? `<div class="fbar">${findBox()}${filter}</div>` : '' };
}
function scrSessions() {
  const repos = viewRepos();
  const loading = repos.filter(r => !RD[r.root] || RD[r.root].state === 'loading').length;
  let body, d;
  if (!repos.length && (S.scanning && !S.scanned)) {
    body = `<div id="rows">${skelRows()}</div>`;
    d = dock('pulse', '0', 'repos found', `<button class="btn fill" disabled>Build card ${RET}</button>`);
  } else if (!repos.length) {
    body = `<div class="empty"><span class="disc">${ic('folder', 'sm')}</span><b>No repos with agent sessions yet</b><p>Awaito looked for Claude Code and Codex sessions from the last 30 days in these&nbsp;folders.</p>${searched()}</div>`;
    d = dock('', '0', 'repos found', `<button class="btn fill" data-act="add" ${S.adding ? 'disabled' : ''}>Add repo ${RET}</button>`);
  } else if (S.sess === 'loading' || (loading === repos.length)) {
    body = `<div id="rows">${skelRows()}</div>`;
    d = dock('pulse', '0', 'sessions read', `<button class="btn fill" disabled>Build card ${RET}</button>`);
  } else if (!rowsAll().length && !loading) {
    const err = repos.map(r => RD[r.root]).find(x => x && x.state === 'error');
    body = err ? `<div class="empty"><span class="disc">${ic('alert', 'sm')}</span><b>Could not read the sessions</b><p>${esc(nb(err.err))}</p></div>`
      : `<div class="empty"><span class="disc">${ic('pr', 'sm')}</span><b>No agent sessions here yet</b><p>Run Claude Code or Codex in ${repos.length === 1 ? 'this repo' : 'these repos'}. Awaito looked in these&nbsp;folders.</p>${searched()}</div>`;
    d = dock(err ? 'warn' : '', '0', 'sessions found', `<button class="btn fill" data-act="rescan">Look again ${RET}</button>`);
  } else {
    body = `<div id="rows">${sessRows()}</div>`;
    d = sessDock();
  }
  const prsErr = repos.map(r => RD[r.root] && RD[r.root].prsErr ? [r, RD[r.root].prsErr] : null).find(Boolean);
  const blind = repos.find(noAccess), local = viewKind() === 'repo' && !repos[0].owner ? repos[0] : null, gh = ghTrouble();
  const foot = S.scanErr ? fine('alert', esc(nb(S.scanErr)), true)
    : gh && !local && repos.length ? fine('alert', `${esc(`${gh.title}. ${gh.text}`)} <button class="lnk" data-act="rescan">Look&nbsp;again</button>`, true)
    : loading && loading < repos.length ? fine('cycle', `Reading ${plural(loading, 'more repo', 'more repos')}`)
    : blind ? fine('alert', esc(nb(`No signed-in GitHub account can see ${blind.owner_repo}. Run gh auth login with an account that can.`)), true)
    : local ? fine('alert', esc(nb(`${local.name} has no GitHub remote. Cards post to GitHub PRs only, so its sessions can't get one.`)), true)
    : prsErr ? fine('alert', esc(nb(`Pull requests are hidden for ${prsErr[0].name}: ${prsErr[1]}`)), true)
    : fine('lock', `Read from ${HOST}. Nothing leaves it until you&nbsp;post.`);
  const acts = headActs();
  return { w: PW, html: prog(1) + `<div class="pbody"><div class="headrow"><div class="head"><h1>Pick a session to share</h1><p class="sub">${repos.length ? headSub() : 'The one you pick becomes a card on its pull&nbsp;request.'}</p></div>${acts.top}</div>${acts.bar}${body}${foot}</div>`, dock: d };
}
const sessDock = () => { const n = orderedRows().length; return dock('', String(n), n === 1 ? 'session' : 'sessions', openBtn()); };
function paintRows() {
  const rows = $('#rows'); if (!rows) return;
  rows.innerHTML = sessRows(); dockEl.innerHTML = sessDock(); syncActive();
}
const syncActive = () => { const f = $('#find'); if (f) f.setAttribute('aria-activedescendant', `sr${S.sel}`); };
/* paints from data landing are coalesced: at most one per frame, rows only when that is enough */
let paintQ = 0, paintAll = false;
function schedulePaint(rowsOnly) {
  if (!rowsOnly) paintAll = true;
  if (paintQ) return;
  paintQ = requestAnimationFrame(() => {
    const all = paintAll; paintQ = 0; paintAll = false;
    if (S.screen !== 'sessions') return;
    const rows = $('#rows');
    if (!all && rows) return paintRows();
    S.sess = 'list'; render(false);
  });
}
function loadView() {
  const my = ++seq, repos = viewRepos(), limit = viewKind() === 'repo' ? 30 : 10;
  repos.forEach(r => {
    ensureRepo(r, limit).then(() => { if (my === seq && S.screen === 'sessions') schedulePaint(); });
    startPrs(r, my);
  });
}
/* PRs for one repo once access has landed for it; then its diff sizes */
function startPrs(repo, my) {
  const p = ensurePrs(repo); if (!p) return;
  Promise.all([p, RD[repo.root] && RD[repo.root].p]).then(() => {
    if (my !== seq || S.screen !== 'sessions') return;
    schedulePaint();
    loadDiffs(repo, my);
  });
}
const diffBusy = new Set();
async function loadDiffs(repo, my) {
  const keys = [], reqs = [];
  for (const r of repoRows(repo)) {
    const k = dk(r);
    if (!r.key || S.diffs[k] !== undefined || diffBusy.has(k) || keys.includes(k)) continue;
    keys.push(k); reqs.push(diffReq(r.s, r.pr));
  }
  if (!keys.length) return;
  keys.forEach(k => diffBusy.add(k));
  await slot();
  try { const out = await invoke('diff_stats', { root: repo.root, reqs }); keys.forEach((k, i) => { S.diffs[k] = out[i] || null; }); } catch (e) { keys.forEach(k => { S.diffs[k] = null; }); } finally { free(); keys.forEach(k => diffBusy.delete(k)); }
  if (my === seq && S.screen === 'sessions') schedulePaint(true);
}
function goSessions() {
  S.screen = 'sessions'; S.refreshed = false;
  const repos = viewRepos(), limit = viewKind() === 'repo' ? 30 : 10;
  S.sess = repos.some(r => RD[r.root] && RD[r.root].state !== 'loading' && RD[r.root].limit >= limit) ? 'list' : 'loading';
  render();
  loadView();
}
function paintSel() {
  $$('#slist .srow').forEach(r => { const on = +r.dataset.i === S.sel; r.setAttribute('aria-selected', String(on)); if (on && viaKey) r.scrollIntoView({ block: 'nearest' }); });
  const b = $('#openBtn'); if (b) b.outerHTML = openBtn();
  syncActive();
}
/* Open a GitHub link in the default browser; the button press is the feedback, a failure says why */
function openUrl(url) {
  if (!url) return;
  invoke('open_url', { url }).catch(e => toast('Could not open the link', errText(e)));
}

/* ---------- Toast: one at a time, auto-hides, click or swipe down to dismiss ---------- */
/* toastT = time left to live, goneT = fade-out finishing; kept apart so one never cancels or fires over the other */
let toastT = 0, goneT = 0, toastHover = false;
function hideToast() {
  const el = $('#toast'); clearTimeout(toastT);
  if (!el || el.hidden || !el.classList.contains('on')) return;
  el.classList.remove('on'); el.style.transform = '';
  clearTimeout(goneT); goneT = setTimeout(() => { el.hidden = true; }, 160);
}
/* opts.url adds an "Open" button that opens the link in the default browser; opts.ok swaps the warning icon for a check */
function toast(title, body = '', ms = 4500, opts = {}) {
  const el = $('#toast'); if (!el) return;
  clearTimeout(toastT); clearTimeout(goneT);
  const go = opts.url ? `<button class="btn sm go" data-act="open-url" data-url="${esc(opts.url)}" aria-label="${esc(opts.aria || 'Open on GitHub')}"><span>${esc(opts.label || 'Open')}</span>${ic('ext', 'sm')}</button>` : '';
  el.classList.toggle('ok', !!opts.ok);
  el.innerHTML = `${ic(opts.ok ? 'check' : 'alert', 'sm')}<span class="tx"><b>${esc(title)}</b>${body ? `<span>${esc(body)}</span>` : ''}</span>${go}`;
  el.style.transform = '';
  el.hidden = false;
  el.classList.remove('on'); void el.offsetWidth; el.classList.add('on');
  el.dataset.ms = ms;
  if (!toastHover) toastT = setTimeout(hideToast, ms); /* hovered: wait for pointerleave */
}
(() => {
  const el = $('#toast'); if (!el) return;
  let y0 = null;
  el.addEventListener('pointerenter', () => { toastHover = true; clearTimeout(toastT); });
  el.addEventListener('pointerleave', () => { toastHover = false; if (el.classList.contains('on') && y0 === null) { clearTimeout(toastT); toastT = setTimeout(hideToast, 2000); } });
  el.addEventListener('pointerdown', e => { if (e.target.closest('button')) return; y0 = e.clientY; el.setPointerCapture(e.pointerId); el.style.transition = 'none'; });
  el.addEventListener('pointermove', e => { if (y0 !== null) el.style.transform = `translate(-50%, ${Math.max(0, e.clientY - y0)}px)`; });
  el.addEventListener('pointerup', e => {
    if (y0 === null) return; /* the press began on the Open button */
    const dy = e.clientY - y0; y0 = null; el.style.transition = '';
    if (dy > 24 || Math.abs(dy) < 4) hideToast(); else el.style.transform = '';
  });
  el.addEventListener('pointercancel', () => { y0 = null; el.style.transition = ''; el.style.transform = ''; });
})();
function openRow(i) {
  const r = orderedRows()[i]; if (!r) return;
  let t = null;
  if (!r.repo.owner) t = ['Cards post to GitHub PRs only', `${r.repo.name} has no GitHub remote, so there is nowhere to post.`];
  else if (ghTrouble()) t = [ghTrouble().title, ghTrouble().text];
  else if (r.wait) t = ['Still reading pull requests', `Awaito is checking ${r.repo.name} on GitHub. Try again in a moment.`];
  else if (noAccess(r.repo)) t = ['No access to this repo', `None of your GitHub logins can see ${r.repo.owner_repo}.`];
  else if (!r.pr && prsFailed(r.repo)) t = [`Could not read the pull requests of ${r.repo.name}`, prsFailed(r.repo)];
  else if (!r.pr) t = ['Push the branch and open a PR first', /^(main|master|trunk|develop)$/.test(r.s.branch || '') ? `This session ran on ${r.s.branch}. Cards need a branch with an open PR.` : r.s.branch ? `${r.s.branch} has no open pull request yet.` : 'This session has no branch with an open pull request.'];
  if (t) return toast(t[0], t[1]);
  if (r.card && r.card.stale && !r.older) return goStale(r);
  openCard(r);
}

/* ---------- Card studio ---------- */
function evItems(c) {
  const at = iso => when(iso);
  return [
    ...c.ran.map(r => {
      const ok = r.status === 'passed' || r.status === 'ci-pass';
      const bad = r.status === 'failed' || r.status === 'ci-fail';
      const m = r.exit_code != null ? `exit ${r.exit_code}${r.timestamp ? ` at ${at(r.timestamp)}` : ''}` : r.ci_status || (r.timestamp ? `ran at ${at(r.timestamp)}` : 'ran');
      return { k: ok ? 'ok' : bad ? 'bad' : 'warn', s: bad ? 'Failed' : 'Ran', n: r.label || r.command, m, cmd: r.command };
    }),
    ...c.not_run.map(r => ({ k: '', s: 'Not run', n: r.label || r.command, m: r.source ? `listed in ${r.source}` : r.reason || 'expected', cmd: r.command })),
    ...c.unverified.map(r => ({ k: 'warn', s: 'Unverified', n: r.label || r.command, m: r.reason || 'result not seen', cmd: r.command })),
  ];
}
function proofCol() {
  const c = S.card, ev = evItems(c);
  const rows = ev.length ? ev.map((e, i) => `<div class="erow"><span class="n">${i + 1}</span><span class="t1">${esc(e.n)}</span><span class="stat"><span class="dot ${e.k}"></span>${e.s}</span><code class="cmd">${esc(e.cmd)}</code><span class="why">${esc(e.m)}</span></div>`).join('')
    : '<div class="erow"><span class="n">0</span><span class="t1">No checks seen in this session</span></div>';
  const says = c.agent_says.length ? c.agent_says[c.agent_says.length - 1] : '';
  return `<p class="sec-l">What the agent did</p><div class="list ev">${rows}</div>`
    + (says ? `<div class="pinned"><span class="n">${ev.length + 1}</span><span class="lab2">The agent says, not counted as proof</span><q>${esc(says)}</q></div>` : '');
}
/* the chip shows who, the card keeps the full line ("@maya for review, since 14:06") */
const shortWait = v => String(v || 'Unassigned').replace(/,\s*since\b.*$/, '').replace(/ for review$/, '');
/* "@maya for review" -> maya; anything that is not one GitHub handle -> null */
const waitLogin = v => { const m = /^@([A-Za-z0-9][A-Za-z0-9-]{0,38})$/.exec(shortWait(v)); return m ? m[1] : null; };
const waitName = v => waitLogin(v) || shortWait(v);
const waitIcon = (v, size = 'sm') => /^unassigned$/i.test(shortWait(v)) ? `<span class="av ${size} none" aria-hidden="true">${ic('nobody', 'sm')}</span>` : av(waitLogin(v) || '', size);
const joinList = a => (a || []).join(' · ');
const splitList = t => t.split('·').map(x => x.trim()).filter(Boolean);
function editForm() {
  const c = S.card;
  return `<div class="form">
    <label class="f"><span>What changed</span><input data-f="what_changed" value="${esc(joinList(c.what_changed))}" spellcheck="false"></label>
    <label class="f"><span>Still open</span><input data-f="still_open" value="${esc(joinList(c.still_open))}" spellcheck="false"></label>
    <div class="two">
      <button class="cyc" data-act="wait" aria-haspopup="menu" aria-expanded="${S.pick === 'wait'}" aria-label="Change who it waits on"><span class="k">Waiting on</span>${waitIcon(c.waiting_on || 'Unassigned', 'xs')}<span class="cv">${esc(waitName(c.waiting_on))}</span>${ic('chev', 'sm')}</button>
      <button class="cyc" data-act="date" aria-haspopup="dialog" aria-expanded="${S.pick === 'date'}" aria-label="Change expected date"><span class="k">Result by</span><span class="cv">${esc(c.expected_result_date || 'Not set')}</span>${ic('chev', 'sm')}</button>
    </div>
  </div>`;
}
function pvInner() {
  if (S.previewError) return '<p class="sub warn" role="alert">Preview unavailable. <button class="lnk" data-act="retry-preview">Try again</button></p>';
  if (!S.rv) return '';
  return S.viewMode === 'markdown' ? `<pre>${esc(S.rv.markdown)}</pre>` : `<div class="ghm">${S.rv.html}</div>`;
}
function ghHead() {
  const gh = S.curLogin || '', login = gh || 'you';
  const gone = S.postCode === 'card_deleted' || S.postCode === 'post_absent';
  const edited = !gone && (S.conflict || (S.cur && S.cur.card));
  const ed = edited ? `<i class="sep"></i><span class="ghc-ed">edited${ic('chev')}</span>${edited.url ? `<button class="lnk ghc-open" data-act="open-url" data-url="${esc(edited.url)}" aria-label="Open the posted comment on GitHub"><span>Open</span>${ic('ext', 'sm')}</button>` : ''}` : '';
  return `<div class="ghc-h">${av(gh, 'gh')} <b>${esc(login)}</b> <span>${edited ? 'updates the comment' : 'commented now'}</span> ${ed}<span class="ghc-k">${ic('kebab')}</span></div>`;
}
function previewBox() {
  const n = S.cur.pr.number;
  const tabs = [['preview', 'Preview'], ['markdown', 'Markdown']]
    .map(([k, l]) => `<button role="tab" data-view="${k}" aria-selected="${S.viewMode === k}">${l}</button>`).join('');
  const copy = `<button class="btn sm" data-act="copy" data-copy="md" aria-label="Copy Markdown">${ic('copy', 'sm')}<span>Copy</span></button>`;
  return `<div class="pv" id="pv"><div class="pv-h"><span class="ttl">${ic('eye', 'sm')}As it posts to PR #${n}</span>${copy}<div class="seg" role="tablist" aria-label="Preview view">${tabs}</div></div>
    <div class="ghc">${ghHead()}<div class="pv-b ${S.viewMode === 'markdown' ? 'mdv' : ''}" id="pvb">${pvInner()}</div><span class="pv-more" aria-hidden="true">Scroll for the&nbsp;rest</span></div></div>`;
}
function cardSub() {
  const r = S.cur, s = r.s;
  const base = S.refreshed ? `Refreshed from the same ${esc(s.agent_name)} session. Approve again to&nbsp;post.`
    : `${esc(s.agent_name)} on ${esc(s.branch || 'this branch')}, for ${esc(r.repo.name)} PR&nbsp;#${r.pr.number}.`;
  /* a warning takes the subtitle's line, so the preview keeps its room */
  const warn = S.checking ? '' : loginWarning() || S.postErr || S.warnings[0] || '';
  if (S.checking) return '<p class="sub" role="status">Checking GitHub for the&nbsp;card.</p>';
  return warn ? `<p class="sub warn"${S.postErr ? ' role="alert"' : ''}>${esc(nb(warn))}</p>` : `<p class="sub">${base}</p>`;
}
/* what can be done next, by the code of the failed post. A code not listed here can be approved again:
   the app checks GitHub before it writes. */
const NEXT = {
  post_unknown: ['check-post', 'Check again'],
  post_absent: ['repost', 'Post a new comment', 'check-post', 'Check again'],
  card_deleted: ['repost', 'Post a new comment', 'to-sessions', 'Back to sessions'],
  card_edited: ['replace-post', 'Replace it', 'open-url', 'Open on GitHub'],
  card_exists: ['replace-post', 'Replace it', 'open-url', 'Open on GitHub'],
  wrong_login: ['to-sessions', 'Back to sessions'],
  no_permission: ['to-sessions', 'Back to sessions'],
  pr_closed: ['to-sessions', 'Back to sessions'],
  pr_merged: ['to-sessions', 'Back to sessions'],
};
function postBtns(n) {
  if (S.checking) return '<button class="btn fill" disabled>Checking GitHub</button>';
  const action = loginAction();
  if (action === 'check-login') return '<button class="btn fill" data-act="check-login">Check login</button>';
  if (action === 'login') return `<button class="btn fill" data-act="login" data-owner="${esc(S.cur.repo.owner)}" aria-haspopup="menu">Choose login</button>`;
  const x = NEXT[S.postCode];
  if (!x) return `<button class="btn acc" data-act="post">${S.cur.card ? `Approve and update PR #${n}` : `Approve and post to PR #${n}`} ${CMD}${RET}</button>`;
  const pr = S.cur.pr, url = (S.conflict && S.conflict.url) || (S.cur.card && S.cur.card.url) || pr.url || '';
  const second = !x[2] || (x[2] === 'open-url' && !url) ? '' : `<button class="btn" data-act="${x[2]}" data-safe${x[2] === 'open-url' ? ` data-url="${esc(url)}"` : ''}>${x[3]}</button>`;
  const primary = `<button class="btn fill" data-act="${x[0]}">${x[1]}</button>`;
  // Keep the safe action under the pointer when a check or approval finishes.
  return primary + second;
}
/* after a failure the keyboard lands on the next step. Where that step writes over or adds a comment, it
   lands on the safe button beside it, so a repeated Enter never confirms it. */
function focusNext() {
  const b = dockEl.querySelector('[data-safe]') || dockEl.querySelector('button:not([disabled]):not([data-act="repost"]):not([data-act="replace-post"])');
  if (b) b.focus();
}
function scrCard() {
  if (S.phase === 'posting' || S.phase === 'posted') return scrPost();
  const r = S.cur, n = r.pr.number;
  const head = `<div class="headrow"><button class="back" data-act="to-sessions" aria-label="Back to sessions">${ic('back', 'sm')}</button>
      <div class="head"><h1>Check this and post it</h1>${S.phase === 'loading' ? `<p class="sub">${esc(r.s.agent_name)} on ${esc(r.s.branch || 'this branch')}, for ${esc(r.repo.name)} PR&nbsp;#${n}.</p>` : S.phase === 'error' ? `<p class="sub warn">${esc(nb(S.cardErr))}</p>` : cardSub()}</div></div>`;
  if (S.phase === 'loading' || S.phase === 'error') {
    const sk = S.phase === 'loading';
    const left = `<p class="sec-l">What the agent did</p><div class="list ev">${[0, 1, 2].map(i => `<div class="erow"><span class="n">${i + 1}</span>${sk ? skel('60%') : ''}</div>`).join('')}</div>`;
    const right = `<div class="form"><label class="f"><span>What changed</span>${sk ? skel('80%') : ''}</label><label class="f"><span>Still open</span>${sk ? skel('50%') : ''}</label></div>`;
    const act = sk ? `<button class="btn acc" disabled>Drafting the card ${CMD}${RET}</button>` : `<button class="btn fill" data-act="to-sessions">Back to sessions ${RET}</button>`;
    return { w: PW, html: prog(2) + `<div class="pbody" id="cardBody">${head}<div class="split"><div id="lcol">${left}</div><div class="rcol" id="rcol">${right}</div></div></div>`, dock: dock(sk ? 'pulse' : 'warn', '0', sk ? 'checks read so far' : 'cards drafted', act) };
  }
  const c = S.card, total = c.ran.length + c.not_run.length + c.unverified.length;
  const ok = c.ran.filter(x => x.status === 'passed' || x.status === 'ci-pass').length;
  const body = `${head}<div class="split"><div id="lcol">${proofCol()}</div><div class="rcol" id="rcol">${editForm()}${previewBox()}</div></div>`;
  const act = postBtns(n);
  return { w: PW, html: prog(2) + `<div class="pbody" id="cardBody">${body}</div>`, dock: dock(total && ok === total ? 'ok' : '', String(c.ran.length), `of ${total} checks ran`, act) };
}
function cycleOpts(card, pr) {
  const people = [card.waiting_on];
  ((pr && pr.requested_reviewers) || []).forEach(p => people.push(`@${p} for review`));
  if (pr && pr.author) people.push(`@${pr.author}`);
  people.push('Unassigned');
  const dates = [card.expected_result_date || 'Not set', 'Not set', ...nextWorkdays(3)];
  const uniq = a => [...new Set(a.filter(Boolean))];
  const byWho = a => a.filter((v, i) => a.findIndex(x => shortWait(x) === shortWait(v)) === i);
  return { wait: byWho(uniq(people)), date: uniq(dates) };
}
/* ---------- Waiting on / Result by pickers: one popover, sized to the room left above the dock ---------- */
const DOCK_H = 64;
const startOfDay = d => new Date(d.getFullYear(), d.getMonth(), d.getDate());
const addDays = (d, n) => new Date(d.getFullYear(), d.getMonth(), d.getDate() + n);
const addMonths = (d, n) => new Date(d.getFullYear(), d.getMonth() + n, 1);
const MONTHS_LONG = ['January', 'February', 'March', 'April', 'May', 'June', 'July', 'August', 'September', 'October', 'November', 'December'];
/* labels are "Mon 14 Dec"; read one back as the next such date from today */
function parseDayLabel(v) {
  const m = /^[A-Z][a-z]{2} (\d{1,2}) ([A-Z][a-z]{2})$/.exec(String(v || '')); if (!m) return null;
  const mo = MONTHS.indexOf(m[2]); if (mo < 0) return null;
  const t = startOfDay(new Date());
  let d = new Date(t.getFullYear(), mo, +m[1]);
  if (d < addDays(t, -31)) d = new Date(t.getFullYear() + 1, mo, +m[1]);
  return d;
}
function waitGroups() {
  const c = S.card, pr = c.pr || {}, seen = new Set(), add = (arr, v, hint) => { const k = shortWait(v).toLowerCase(); if (!seen.has(k)) { seen.add(k); arr.push([v, hint]); } };
  const sug = [], you = [];
  (pr.requested_reviewers || []).forEach(p => add(sug, `@${p} for review`, 'Requested reviewer'));
  if (pr.author) add(sug, `@${pr.author}`, 'Opened this PR');
  (S.waitExtra || []).forEach(v => add(sug, v, 'Added by you'));
  const owner = S.cur && S.cur.repo && S.cur.repo.owner;
  (owner ? ownerLogins(owner) : []).forEach(l => add(you, `@${l}`, 'Your login'));
  if (c.waiting_on && !/^unassigned$/i.test(c.waiting_on) && !seen.has(shortWait(c.waiting_on).toLowerCase())) sug.unshift([c.waiting_on, 'Current']);
  return [['Suggestions', sug], ['Your logins', you], ['', [['Unassigned', 'Nobody yet']]]].filter(g => g[1].length);
}
function dateOpts() {
  const t = startOfDay(new Date()), out = [['Not set', '']], seen = new Set(['Not set']);
  const push = (v, hint) => { if (!seen.has(v)) { seen.add(v); out.push([v, hint]); } else if (hint) { const o = out.find(x => x[0] === v); if (o && !o[1]) o[1] = hint; } };
  push(dayLabel(t), 'Today');
  push(dayLabel(addDays(t, 1)), 'Tomorrow');
  nextWorkdays(3).forEach(v => push(v, ''));
  const mon = addDays(t, ((8 - t.getDay()) % 7) || 7);
  push(dayLabel(mon), 'Next week');
  push(dayLabel(addDays(t, 14)), 'In 2 weeks');
  return out;
}
/* people rows put the hint under the name, like GitHub's reviewer picker; date rows keep it on the right */
function pickRow(v, cur, hint = '', icon = '', label = v, stack = false) {
  const on = v === cur;
  const txt = stack ? `<span class="tt"><span class="t1">${esc(label)}</span>${hint ? `<span class="t2">${esc(hint)}</span>` : ''}</span>` : `<span class="t1">${esc(label)}</span>${hint ? `<span class="hint">${esc(hint)}</span>` : ''}`;
  return `<div class="mrow" aria-current="${on}"><button class="mi${stack ? ' pp' : ''}" role="menuitemradio" aria-checked="${on}" data-act="pick-val" data-v="${esc(v)}" data-q="${esc(String(label).toLowerCase())}"><span class="ck">${on ? ic('check', 'sm') : ''}</span>${icon}${txt}</button></div>`;
}
/* the typed name as a row of its own when nobody listed matches it exactly; its avatar waits for a pause in typing */
let newAvT = 0;
function filterWait() {
  const i = $('#waitIn'), m = $('#pmenu'); if (!i || !m) return;
  const raw = i.value.trim(), q = raw.replace(/^@/, '').toLowerCase();
  let exact = false;
  m.querySelectorAll('.mgrp[data-g]').forEach(g => {
    let any = false;
    g.querySelectorAll('.mi[data-q]').forEach(b => { const hit = !q || b.dataset.q.includes(q); if (b.dataset.q === q) exact = true; b.parentNode.hidden = !hit; any = any || hit; });
    g.hidden = !any;
  });
  const nw = m.querySelector('[data-g-new]'), handle = GH_LOGIN.test(q);
  clearTimeout(newAvT);
  if (nw) {
    nw.hidden = !raw || exact;
    if (!nw.hidden) {
      const label = handle ? '@' + raw.replace(/^@/, '') : raw;
      nw.querySelector('.mi').innerHTML = `<span class="ck"></span>${handle ? `<span class="av sm" aria-hidden="true"><i>${esc(q[0].toUpperCase())}</i></span>` : `<span class="av sm none" aria-hidden="true">${ic('owner', 'sm')}</span>`}<span class="tt"><span class="t1">${esc(label)}</span><span class="t2">${handle ? 'Add this GitHub user' : 'Add as written'}</span></span>`;
      if (handle) newAvT = setTimeout(() => { const s = nw.querySelector('.av'); if (s && $('#waitIn') && $('#waitIn').value.trim().replace(/^@/, '').toLowerCase() === q) s.outerHTML = av(q); }, 300);
    }
  }
  const empty = m.querySelector('.pempty'); if (empty) empty.hidden = $$('#pmenu .pscroll .mi').some(b => b.offsetParent !== null);
  const sc = m.querySelector('.pscroll'); if (sc) edgeFade(sc);
}
function paintPick() {
  const m = $('#pmenu'), c = S.card; if (!m || !S.pick || (S.pick !== 'filter' && !c)) return;
  S.calOn = false;
  if (S.pick === 'filter') {
    const all = rowsAll(), n = a => all.filter(r => a === 'all' || r.s.agent === a).length;
    m.setAttribute('role', 'menu'); m.setAttribute('aria-label', 'Agent filter');
    m.innerHTML = `<div class="pscroll"><div class="mgrp">${[['all', 'All agents', ic('stack', 'sm')], ['claude', 'Claude Code', mark('claude')], ['codex', 'Codex', mark('codex')]]
      .map(([v, l, i]) => pickRow(v, S.filter, String(n(v)), i, l)).join('')}</div></div>`;
  } else if (S.pick === 'wait') {
    const cur = c.waiting_on || 'Unassigned';
    m.setAttribute('role', 'menu'); m.setAttribute('aria-label', 'Waiting on');
    m.innerHTML = `<div class="psearch">${ic('search', 'sm')}<input id="waitIn" placeholder="Type or choose a user" spellcheck="false" autocomplete="off" aria-label="Find or add who it waits on"></div>
      <div class="pscroll">${waitGroups().map(([lab, vs]) => `<div class="mgrp" data-g>${lab ? `<p class="mlab">${lab}</p>` : ''}${vs.map(([v, h]) => pickRow(v, cur, h, waitIcon(v), waitName(v), true)).join('')}</div>`).join('')}
      <div class="mgrp" data-g-new hidden><div class="mrow"><button class="mi pp" data-act="wait-add"></button></div></div><p class="pempty" hidden>Type a GitHub username to add someone</p></div>`;
  } else {
    const cur = c.expected_result_date || 'Not set';
    m.setAttribute('role', 'dialog'); m.setAttribute('aria-label', 'Result by');
    const custom = cur !== 'Not set' && !dateOpts().some(o => o[0] === cur);
    const dIc = v => v === 'Not set' ? ic('nobody', 'sm') : ic('clock', 'sm');
    m.innerHTML = `<div class="pscroll"><div class="mgrp">${dateOpts().map(([v, h]) => pickRow(v, cur, h, dIc(v))).join('')}${custom ? pickRow(cur, cur, 'Picked', ic('calendar', 'sm')) : ''}</div>
      <div class="mgrp"><div class="mrow"><button class="mi" data-act="cal-open"><span class="ck"></span>${ic('calendar', 'sm')}<span class="t1">Pick a date</span>${ic('chev', 'sm go')}</button></div></div></div>`;
  }
  placePick();
  const f = m.querySelector('[aria-checked="true"]') || m.querySelector('button');
  const fi = $('#waitIn') || f; if (fi) fi.focus({ preventScroll: true });
  if ($('#waitIn')) m.querySelector('.pscroll').scrollTop = 0; /* search first, list from the top */
  else if (f) f.scrollIntoView({ block: 'nearest' });
  const sc = m.querySelector('.pscroll'); if (sc) { edgeFade(sc); sc.addEventListener('scroll', () => edgeFade(sc), { passive: true }); }
}
/* fade the edge a list can still scroll toward, so a cut-off row reads as more, not as a bug */
function edgeFade(el) { el.classList.toggle('ft', el.scrollTop > 2); el.classList.toggle('fb', el.scrollTop + el.clientHeight < el.scrollHeight - 2); }
function showCal() {
  const cur = parseDayLabel(S.card.expected_result_date);
  S.calMonth = addMonths(cur || new Date(), 0);
  S.calFocus = (cur || startOfDay(new Date())).getTime();
  paintCal();
}
function paintCal() {
  const m = $('#pmenu'); if (!m) return;
  S.calOn = true;
  const mo = S.calMonth, t = startOfDay(new Date()), sel = parseDayLabel(S.card.expected_result_date);
  const first = new Date(mo.getFullYear(), mo.getMonth(), 1), lead = (first.getDay() + 6) % 7; /* weeks start on Monday */
  const start = addDays(first, -lead), cells = [];
  for (let i = 0; i < 42; i++) {
    const d = addDays(start, i), out = d.getMonth() !== mo.getMonth(), past = d < t;
    const on = sel && sameDay(d, sel), today = sameDay(d, t), foc = d.getTime() === S.calFocus;
    cells.push(`<button class="cday${out ? ' out' : ''}${today ? ' today' : ''}" role="gridcell" data-act="cal-day" data-t="${d.getTime()}" aria-selected="${!!on}" ${past ? 'disabled' : ''} tabindex="${foc ? 0 : -1}" aria-label="${DAYS[d.getDay()]} ${d.getDate()} ${MONTHS_LONG[d.getMonth()]}${today ? ', today' : ''}">${d.getDate()}</button>`);
  }
  const canBack = addMonths(mo, -1) >= addMonths(t, -1) && !(mo.getFullYear() === t.getFullYear() && mo.getMonth() === t.getMonth());
  m.innerHTML = `<div class="cal">
    <div class="chead"><button class="ghost cnav" data-act="cal-back" aria-label="Back to the list">${ic('back', 'sm')}</button><span class="cmon" aria-live="polite">${MONTHS_LONG[mo.getMonth()]} ${mo.getFullYear()}</span>
      <button class="ghost cnav" data-act="cal-nav" data-d="-1" aria-label="Previous month" ${canBack ? '' : 'disabled'}>${ic('back', 'sm')}</button><button class="ghost cnav" data-act="cal-nav" data-d="1" aria-label="Next month">${ic('back', 'sm flip')}</button></div>
    <div class="cgrid" role="grid">${['Mo', 'Tu', 'We', 'Th', 'Fr', 'Sa', 'Su'].map(w => `<span class="cwd" aria-hidden="true">${w}</span>`).join('')}${cells.join('')}</div>
  </div>`;
  placePick();
  const f = m.querySelector('.cday[tabindex="0"]:not([disabled])') || m.querySelector('.cday[aria-selected="true"]') || m.querySelector('.cday.today') || m.querySelector('.cday:not([disabled])');
  if (f) f.focus({ preventScroll: true });
}
/* open below the chip when it fits, else above; never past the dock or the title bar, the list scrolls instead */
function placePick() {
  const m = $('#pmenu'), btn = $(`[data-act="${S.pick}"]`); if (!m || !btn) return closePick();
  const r = btn.getBoundingClientRect(), w = $('#win').getBoundingClientRect(), top0 = $('.tbar').getBoundingClientRect().bottom + 8;
  const below = w.bottom - DOCK_H - 8 - (r.bottom + 6), above = r.top - 6 - top0;
  m.hidden = false; m.style.maxHeight = 'none'; m.style.top = '0px'; m.style.bottom = 'auto';
  const mw = Math.round(S.calOn ? Math.max(264, r.width) : r.width);
  m.style.width = `${mw}px`;
  m.style.left = `${Math.round(Math.min(r.left, w.right - 12 - mw) - w.left)}px`; m.style.right = 'auto';
  /* a narrow chip: hints that would be cut drop under their date instead */
  m.classList.remove('narrow');
  if ([...m.querySelectorAll('.mi .hint')].some(x => x.scrollWidth > x.clientWidth + 1)) m.classList.add('narrow');
  const need = m.scrollHeight, down = need <= below || below >= above, room = Math.max(160, Math.floor(down ? below : above));
  const h = Math.min(need, room);
  m.style.maxHeight = `${room}px`;
  m.style.top = `${Math.round((down ? r.bottom + 6 : r.top - 6 - h) - w.top)}px`;
  m.dataset.side = down ? 'down' : 'up';
}
function togglePick(kind, btn) {
  if (S.pick === kind) return closePick();
  toggleLoginMenu(null);
  S.pick = kind; syncPickChips(); paintPick();
}
function closePick(refocus) {
  const m = $('#pmenu'); const k = S.pick; S.pick = null; S.calOn = false;
  if (m) { m.hidden = true; m.innerHTML = ''; }
  syncPickChips();
  if (refocus && k) { const b = $(`[data-act="${k}"]`); if (b) b.focus(); }
}
function syncPickChips() { $$('[data-act="wait"],[data-act="date"],[data-act="filter"]').forEach(b => b.setAttribute('aria-expanded', String(S.pick === b.dataset.act))); }
function setPick(v) {
  const k = S.pick, c = S.card; if (!k) return;
  if (k === 'filter') { closePick(true); if (S.filter !== v) { if (S.filter === 'all') S.fMinH = panel.offsetHeight; if (v === 'all') S.fMinH = 0; S.filter = v; pickFirst(); render(false); const b = $('[data-act="filter"]'); if (b) b.focus(); } return; }
  if (!c) return;
  const field = k === 'wait' ? 'waiting_on' : 'expected_result_date';
  closePick(true);
  if (c[field] === v) return;
  c[field] = v;
  render(false);
  rerender();
  const b = $(`[data-act="${k}"]`); if (b) b.focus();
}
function addWaitCustom() {
  const i = $('#waitIn'); if (!i) return;
  let v = i.value.trim(); if (!v) return i.focus();
  if (/^[A-Za-z0-9][A-Za-z0-9-]{0,38}$/.test(v)) v = '@' + v;
  S.waitExtra = [...new Set([...(S.waitExtra || []), v])];
  setPick(v);
}
function resetPost() {
  S.postErr = ''; S.postCode = ''; S.conflict = null; S.submitted = null; S.checking = false;
}
function takeDraft(d) {
  S.card = d.draft.card; S.rv = d.view; S.warnings = d.draft.warnings || [];
  const o = cycleOpts(S.card, S.card.pr); S.waitOpts = o.wait; S.dateOpts = o.date;
  S.phase = 'edit'; S.previewError = false; resetPost();
}
/* Bind the draft to the displayed login until the person explicitly switches it. */
async function openCard(r, refreshed) {
  const my = ++seq;
  S.screen = 'card'; S.cur = r; S.curLogin = cardLogin(r.repo); S.phase = 'loading'; S.viewMode = 'preview'; S.refreshed = !!refreshed; S.card = null; S.rv = null; resetPost();
  render();
  try {
    const d = await invoke('draft', { root: r.repo.root, login: S.curLogin, agent: r.s.agent, sessionPath: r.s.path, pr: r.pr.number });
    if (my !== seq) return;
    takeDraft(d);
  } catch (e) {
    if (my !== seq) return;
    S.phase = 'error'; S.cardErr = errText(e);
  }
  render(false);
}
let renderSeq = 0;
function syncPreviewActions() {
  if (S.screen !== 'card' || S.phase !== 'edit') return;
  for (const b of $$('[data-act="post"], [data-act="repost"], [data-act="replace-post"], [data-copy="md"]')) {
    b.disabled = !S.rv;
  }
}
async function rerender() {
  const my = ++renderSeq, card = S.card;
  S.rv = null; S.previewError = false;
  syncPreviewActions();
  const view = await invoke('render', { card }).catch(() => null);
  if (my !== renderSeq || S.card !== card || S.screen !== 'card' || S.phase !== 'edit') return;
  S.rv = view; S.previewError = !view;
  const b = $('#pvb'); if (b) { b.innerHTML = pvInner(); snapPv(); }
  syncPreviewActions();
}

/* ---------- Posting ---------- */
/* intent: approve, replace or repost. The last two come only from their own buttons, never from a shortcut. */
const postArgs = r => ({ root: r.repo.root, login: S.curLogin, prNumber: r.pr.number, ownerRepo: r.pr.owner_repo || r.repo.owner_repo || null, card: S.card });
async function post(intent = 'approve') {
  if (S.screen !== 'card' || S.phase !== 'edit' || S.checking || !S.rv || loginWarning()) return;
  if (intent === 'approve' ? NEXT[S.postCode] : !NEXT[S.postCode] || !NEXT[S.postCode].includes(intent === 'repost' ? 'repost' : 'replace-post')) return;
  // The row holds the revision shown when this draft opened. Another
  // session can finish a check and replace the shared PR cache meanwhile.
  const r = S.cur, my = ++seq, old = r.card;
  const submitted = S.submitted = structuredClone(S.card);
  S.updated = !!old && intent !== 'repost'; S.phase = 'posting'; S.postErr = ''; S.postCode = '';
  render();
  try {
    const seen = { comment_id: old?.comment_id ?? null, body: old?.body || '' };
    const p = await invoke('post', { ...postArgs(r), seen, intent, conflict: intent === 'replace' ? S.conflict : null });
    landed(r, p, my, submitted);
  } catch (e) {
    if (my !== seq) return;
    S.phase = 'edit'; S.postErr = errText(e); S.postCode = (e && e.code) || ''; S.conflict = (e && e.conflict) || null;
    render(); focusNext();
  }
}
/* look for a card whose post got no clear answer; never posts */
async function checkPost() {
  if (S.screen !== 'card' || S.phase !== 'edit' || S.checking || !S.submitted) return;
  const r = S.cur, my = ++seq;
  S.checking = true; render(false);
  try {
    const submitted = S.submitted;
    const p = await invoke('check_post', { ...postArgs(r), card: submitted });
    if (my === seq) S.checking = false;
    landed(r, p, my, submitted);
  } catch (e) {
    if (my !== seq) return;
    const code = (e && e.code) || '';
    S.checking = false; S.postErr = errText(e); S.conflict = (e && e.conflict) || null;
    /* a check that could not run leaves the result unknown */
    S.postCode = NEXT[code] || code === 'not_updated' ? code : 'post_unknown';
    if (S.postCode !== code) S.postErr = `The card may have been posted. ${S.postErr}`;
    render(false); focusNext();
  }
}
/* the card is on the PR: keep it on the row even when the user has left this screen */
function landed(r, p, my, c) {
  r.pr.card = { comment_id: p.result.id, url: p.result.url, sha: p.sha, posted_at: new Date().toISOString(), stale: false,
    counts: c ? { ran: c.ran.length, not_run: c.not_run.length, unverified: c.unverified.length } : (r.pr.card && r.pr.card.counts) || { ran: 0, not_run: 0, unverified: 0 }, body: p.body || '' };
  r.card = r.pr.card;
  if (my !== seq) return;
  S.conflict = null; S.submitted = null;
  if (JSON.stringify(c) !== JSON.stringify(S.card)) {
    S.postCode = ''; S.postErr = 'Your earlier card is on GitHub. Approve again to send your latest edits.';
    render(false);
    return;
  }
  S.updated = p.result.action === 'updated';
  S.posted = p; S.phase = 'posted'; S.refreshed = false; S.postErr = ''; S.postCode = '';
  if (p.result.url) toast(S.updated ? `Comment updated on PR #${r.pr.number}` : `Comment posted on PR #${r.pr.number}`,
    `${r.repo.name} #issuecomment-${p.result.id}`, 8000, { ok: true, url: p.result.url, aria: 'Open the comment on GitHub' });
  render();
}
function scrPost() {
  const r = S.cur, n = r.pr.number, posting = S.phase === 'posting';
  const steps = [['Remove secrets', 'Tokens and keys'], ['Write the comment', 'One comment body'], [S.updated ? 'Update the comment' : 'Post the comment', `PR #${n} on GitHub`]];
  const done = posting ? 2 : 3;
  const rows = steps.map(([t, d], i) => `<div class="row"><span class="dot ${done > i ? 'ok' : done === i ? 'pulse' : ''}"></span><span class="t1">${t}</span><span class="t2">${d}</span></div>`).join('');
  let body;
  if (posting) {
    const left = `<div class="post"><span class="ring busy"><span class="dot pulse"></span></span><div class="head flush"><h1>${S.updated ? 'Updating' : 'Posting to'} PR #${n}</h1><p class="sub">This takes a few&nbsp;seconds.</p></div>${fine('lock', `Only the card text leaves ${HOST_NB}.`)}</div>`;
    body = `<div class="g2">${left}<div><p class="sec-l">Steps</p><div class="list steps">${rows}</div></div></div>`;
  } else {
    const p = S.posted, ev = evItems(S.card), now = hm(new Date());
    const next = ['New commits mark the card stale on GitHub.', 'Pick the session here again to refresh it.', 'A refresh edits this comment, never a new one.'];
    const left = `<div class="post"><span class="ring">${ic('check')}</span><div class="head flush"><h1>Your card is on PR #${n}</h1><p class="sub">Reviewers on the PR can read it&nbsp;now.</p></div>
      <div><p class="sec-l">What happens next</p><div class="list nx">${next.map((t, i) => `<div class="row"><span class="n">${i + 1}</span><span class="t1">${t}</span></div>`).join('')}</div></div></div>`;
    const rc = `<div class="list rcpt">
      <div class="kv"><span class="k">Comment</span><span class="v"><button class="lnk mono" data-act="open-url" data-url="${esc(p.result.url)}" title="${esc(p.result.url)}">#issuecomment-${esc(p.result.id)}</button></span><span class="bt2"><button class="btn sm" data-act="copy" data-copy="url" aria-label="Copy the comment link">${ic('copy', 'sm')}<span>Copy</span></button><button class="btn sm" data-act="open-url" data-url="${esc(p.result.url)}" aria-label="Open the comment on GitHub"><span>Open</span>${ic('ext', 'sm')}</button></span></div>
      <div class="kv"><span class="k">Commit</span><span class="v">${ic('commit', 'sm')}<code>${esc(short(p.sha))}</code><span class="dim">${esc(p.subject || '')}</span></span></div>
      <div class="kv"><span class="k">Posted</span><span class="v">${S.updated ? 'Updated today' : 'Today'} at ${now}${(p.login || S.curLogin) ? ` as @${esc(p.login || S.curLogin)}` : ''}</span></div>
      <div class="kv"><span class="k">Secrets</span><span class="v">${p.secrets_removed ? 'Removed before posting' : 'None found in the text'}</span></div>
      <div class="kv top"><span class="k">Checks</span><span class="v ck">${ev.length ? ev.map(e => `<span class="ckl"><span class="dot ${e.k}"></span><span>${esc(e.n)}</span><span class="dim">${e.s}</span></span>`).join('') : '<span class="dim">None seen</span>'}</span></div>
    </div>`;
    body = `<div class="g2">${left}<div><p class="sec-l">Receipt</p>${rc}</div></div>`;
  }
  const d = posting ? dock('pulse', '2', 'of 3 steps done', `<button class="btn fill" disabled>Posting ${RET}</button>`)
    : dock('ok', '1', `comment on PR #${n}`, `${S.posted && S.posted.result.url ? `<button class="btn" data-act="open-url" data-url="${esc(S.posted.result.url)}"><span>Open on GitHub</span>${ic('ext', 'sm')}</button>` : ''}<button class="btn fill" data-act="to-sessions">Back to sessions ${RET}</button>`);
  return { w: PW, html: prog(3, { allDone: !posting }) + `<div class="pbody">${body}</div>`, dock: d };
}

/* ---------- Stale refresh ---------- */
/* ---------- Agent folders ---------- */
const AGENTS = { claude: 'Claude Code', codex: 'Codex' };
const FSRC = { default: 'Default folder', shell: 'From your shell profile', added: 'Added by you' };
/* the folders searched, for the empty states, with a way to change them */
function searched() {
  const on = S.folders.filter(f => f.on);
  const shown = on.slice(0, 4).map(f => `<li>${mark(f.agent)}<code>${esc(f.path)}</code></li>`).join('');
  const more = on.length > 4 ? `<li class="more">and ${plural(on.length - 4, 'more folder', 'more folders')}</li>` : '';
  return `${shown || more ? `<ul class="flist">${shown}${more}</ul>` : ''}<button class="btn" data-act="folders">${ic('folder', 'sm')}<span>Change folders</span></button>`;
}
function folderRow(f, i) {
  const note = !f.exists ? ' · Not found' : f.source === 'shell' && !f.on ? ' · Off' : '';
  const act = f.source === 'shell' ? `<button class="btn" data-act="shell-folder" data-i="${i}">${f.on ? 'Turn off' : 'Turn on'}</button>`
    : f.source === 'added' ? `<button class="btn" data-act="rm-folder" data-i="${i}">Remove</button>`
    : '<span class="stat">Always on</span>';
  return `<div class="row frow2${f.on ? '' : ' off'}"><span class="disc">${mark(f.agent)}</span><span><code class="t1 fp">${esc(f.path)}</code><span class="t2">${FSRC[f.source] || ''}${note}</span></span>${act}</div>`;
}
function scrFolders() {
  const col = agent => {
    const rows = S.folders.map((f, i) => f.agent === agent ? folderRow(f, i) : '').join('');
    const busy = S.fAdding === agent;
    const add = `<button class="row frow2 addrow" data-act="add-folder" data-agent="${agent}" ${S.fAdding ? 'disabled' : ''}><span class="disc">${ic('plus', 'sm')}</span><span class="t1">${busy ? 'Choosing a folder' : 'Add a folder'}</span></button>`;
    return `<div><p class="sec-l">${AGENTS[agent]}</p><div class="list">${rows}${add}</div></div>`;
  };
  const body = `<div class="headrow">${backBtn('to-sessions', 'Back to sessions')}<div class="head"><h1>Agent folders</h1><p class="sub">Awaito reads Claude Code and Codex sessions from these folders on this&nbsp;computer.</p></div></div>
    <div class="g2">${col('claude')}${col('codex')}</div>`
    + (S.fErr ? fine('alert', esc(nb(S.fErr)), true) : fine('shield', 'Awaito only reads these folders and never changes&nbsp;them.'));
  const n = S.folders.filter(f => f.on).length;
  const act = `<button class="btn fill" data-act="to-sessions">Done ${RET}</button>`;
  return { w: PW, html: `<div class="pbody">${body}</div>`, dock: dock(n ? 'ok' : 'warn', String(n), n === 1 ? 'folder searched' : 'folders searched', act) };
}
function goFolders() {
  S.screen = 'folders'; S.fErr = ''; S.menu = false; paintMenu();
  render();
  invoke('agent_folders').then(rows => { S.folders = rows || []; if (S.screen === 'folders') render(false); }).catch(() => {});
}
/* the list changed: look for repos again with the new folders */
async function rescanFolders() {
  S.fDirty = false;
  const before = allRepos().map(r => r.root).join('\n');
  try {
    takeRepos(await invoke('discover')); S.scanErr = '';
  } catch (e) { S.scanErr = `Could not look for repos: ${errText(e)}`; }
  /* an open card keeps the rows it was opened from; they go stale and are read again later */
  if (S.screen !== 'card' && S.screen !== 'stale') dropRepoData();
  if (S.screen === 'sessions') goSessions();
  /* repos the new folders revealed get the same setup and access reads as repos found at launch */
  if (allRepos().map(r => r.root).join('\n') !== before) {
    loadAccess(false);
    await loadSetupStates();
    if (S.screen === 'sessions') render(false);
  }
}
function leaveFolders() {
  goSessions();
  if (S.fDirty) rescanFolders();
}
/* a change that lands after the user left the folders screen rescans at once, since leaving saw nothing to do */
function takeFolders(rows) {
  S.folders = rows || []; S.fDirty = true;
  if (S.screen !== 'folders') rescanFolders();
}
async function addFolder(agent) {
  if (S.fAdding) return;
  S.fAdding = agent; S.fErr = ''; render(false);
  try {
    const rows = await invoke('add_agent_folder', { agent });
    if (rows) takeFolders(rows);
  } catch (e) { S.fErr = errText(e); }
  S.fAdding = '';
  if (S.screen === 'folders') render(false);
}
function folderChange(i, cmd, args, local) {
  const f = S.folders[i]; if (!f) return;
  const before = S.folders.slice();
  /* paint the change now; the app's answer replaces it, an error puts it back */
  S.folders = local(S.folders.slice(), f); S.fErr = ''; render(false);
  invoke(cmd, args(f)).then(takeFolders).catch(e => { S.folders = before; S.fErr = errText(e); })
    .then(() => { if (S.screen === 'folders') render(false); });
}
const toggleShell = i => folderChange(i, 'set_shell_folder', f => ({ path: f.path, on: !f.on }), (rows, f) => rows.map(x => x === f ? { ...x, on: !x.on } : x));
const removeFolder = i => folderChange(i, 'remove_agent_folder', f => ({ path: f.path }), (rows, f) => rows.filter(x => x !== f));

function scrStale() {
  const st = S.st, r = st.row, pr = r.pr, card = r.card, cmp = st.cmp;
  const busy = st.state === 'refreshing', loading = st.state === 'loading';
  const c = card.counts, total = c.ran + c.not_run + c.unverified;
  const posted = when(card.posted_at);
  const sub = posted ? `New commits landed after you posted at ${posted}. Refresh it so the card matches the&nbsp;branch.` : 'New commits landed after you posted. Refresh it so the card matches the&nbsp;branch.';
  const files = cmp ? cmp.files : [], commits = cmp ? cmp.commits : [];
  const ta = files.reduce((n, f) => n + f.added, 0), td = files.reduce((n, f) => n + f.removed, 0);
  const skRows = `<div class="row crow">${skel('70%')}</div>`.repeat(2);
  const errRow = t => `<div class="row crow"><span class="t1 dim">${t}</span></div>`;
  const commitRows = loading ? skRows : st.err ? errRow(esc(nb(st.err))) : commits.length
    ? commits.map(x => `<div class="row crow">${ic('commit', 'sm')}<span class="t1">${esc(x.subject)}</span><span class="t2">${esc(when(x.at))}</span><code class="sha">${esc(x.short || short(x.sha))}</code></div>`).join('') : errRow('No new commits on this&nbsp;branch');
  const fileRows = loading ? skRows : st.err ? errRow('Could not compare the&nbsp;commits') : files.length
    ? files.map(f => `<div class="row frow"><code>${esc(f.path)}</code>${diffStat(f.added, f.removed, true)}${blocks(f.added, f.removed)}</div>`).join('') : errRow('No file changes since the&nbsp;card');
  const body = `<div class="head"><h1>Refresh the card on PR #${pr.number}</h1><p class="sub">${sub}</p></div>
    <div class="stack">
      <div><p class="sec-l">What it means for the proof</p><div class="cov">
        <div><small>Your card covers</small><strong>${esc(short(card.sha))}</strong><span><span class="dot ok"></span>${total ? `${c.ran} of ${total} checks ran` : 'No checks listed'}</span></div>
        <div><small>The branch is now at</small><strong>${esc(short(pr.head_sha))}</strong>${busy ? '<span class="skel w60 mt4"></span>' : '<span><span class="dot warn"></span>No checks seen yet</span>'}</div></div></div>
      <div class="g2">
        <div><p class="sec-l">New commits</p><div class="list cmp">${commitRows}</div></div>
        <div><p class="sec-l">Files they changed<span class="sp"></span>${cmp && files.length ? diffStat(ta, td, true) : ''}</p><div class="list cmp">${fileRows}</div></div>
      </div>
    </div>${fine('lock', 'Nothing posts until you approve&nbsp;again.')}`;
  const act = `<button class="btn acc" data-act="refresh" ${busy ? 'disabled' : ''}>${busy ? 'Refreshing' : 'Refresh the card'} ${RET}</button>`;
  const nC = loading ? '0' : String(commits.length);
  return { w: PW, html: prog(3, { warnLast: true }) + `<div class="pbody">${body}</div>`, dock: dock(busy || loading ? 'pulse' : 'warn', nC, commits.length === 1 ? 'new commit since you posted' : 'new commits since you posted', act) };
}
async function goStale(r) {
  const my = ++seq;
  S.screen = 'stale'; S.st = { row: r, login: shownLogin(r.repo), cmp: null, state: 'loading', err: '' };
  render();
  try {
    const cmp = await invoke('compare', { root: r.repo.root, login: loginFor(r.repo), base: r.card.sha, head: r.pr.head_sha, ownerRepo: r.pr.owner_repo || r.repo.owner_repo || null });
    if (my !== seq) return;
    S.st.cmp = cmp;
  } catch (e) { if (my !== seq) return; S.st.err = errText(e); }
  S.st.state = 'stale'; render(false);
}
async function refreshCard() {
  if (S.screen !== 'stale' || S.st.state === 'refreshing') return;
  const r = S.st.row, my = ++seq;
  S.st.state = 'refreshing'; render(false);
  /* the newest session on the branch: rows come newest first. Only its session is taken; the PR and the card
     stay this row's, since the newer row's PR read can have failed (pr: null) */
  const newest = repoRows(r.repo).find(x => x.s.branch === r.s.branch && !x.older) || r;
  const login = cardLogin(r.repo);
  try {
    const d = await invoke('draft', { root: r.repo.root, login, agent: newest.s.agent, sessionPath: newest.s.path, pr: r.pr.number });
    if (my !== seq) return;
    // Only the login that reviewed the stale comment can approve its revision.
    const row = login && lc(login) === lc(S.st.login) ? r : withoutComment(r);
    S.screen = 'card'; S.cur = { ...row, s: newest.s }; S.curLogin = login; S.viewMode = 'preview'; S.refreshed = true;
    takeDraft(d);
  } catch (e) {
    if (my !== seq) return;
    S.st.state = 'stale'; S.st.err = `Could not redraft: ${errText(e)}`;
  }
  render();
}

/* ---------- Render + panel resize (signature) ---------- */
const PW = 1120; /* every step shares this width at 1280; 1024 clamps to the window */
const panel = $('#panel'), pin = $('#pin'), wbody = $('#wbody'), dockEl = $('#dock');
let lastScreen = null;
const SLACK = 25;
function maxH() { const cs = getComputedStyle(wbody); return wbody.clientHeight - parseFloat(cs.paddingTop) - parseFloat(cs.paddingBottom); }
function maxW() { const cs = getComputedStyle(wbody); return wbody.clientWidth - parseFloat(cs.paddingLeft) - parseFloat(cs.paddingRight); }
/* Card: the live preview takes the room left after the slack, then its visible height snaps down to
   the end of a whole line so no line is ever cut */
let pvCap = 0;
function fitCard() {
  const pvb = $('#pvb'); if (!pvb) { pvCap = 0; return; }
  const l = $('#lcol'), r = $('#rcol'), pn = $('#lcol .pinned');
  if (pn) pn.style.minHeight = '';
  pvb.style.setProperty('--pv-h', '0px');
  const rest = r.offsetHeight;
  const other = pin.offsetHeight - Math.max(l.offsetHeight, rest);
  pvCap = Math.max(120, maxH() - 2 - SLACK - other - rest);
  pvb.style.setProperty('--pv-h', pvCap + 'px');
}
function snapPv() {
  const pvb = $('#pvb'); if (!pvb || !pvCap) return;
  pvb.style.setProperty('--pv-h', pvCap + 'px');
  const top = pvb.getBoundingClientRect().top - pvb.scrollTop, boxes = [];
  const add = rs => { for (const q of rs) if (q.height > 0) boxes.push([q.top - top, q.bottom - top]); };
  const tw = document.createTreeWalker(pvb, NodeFilter.SHOW_TEXT); let n;
  while ((n = tw.nextNode())) { if (!n.data.trim()) continue; const rg = document.createRange(); rg.selectNodeContents(n); add(rg.getClientRects()); }
  pvb.querySelectorAll('code').forEach(c => add(c.getClientRects()));
  boxes.sort((a, b) => a[0] - b[0]);
  const lines = [];
  for (const [t, b] of boxes) { const L = lines[lines.length - 1]; if (L && t < L[1] - 1) L[1] = Math.max(L[1], b); else lines.push([t, b]); }
  let i = -1; while (i + 1 < lines.length && lines[i + 1][1] <= pvCap) i++;
  if (i < 0 || i === lines.length - 1) { pvEnd(pvb); alignCols(); return; }
  const h = Math.floor(Math.min(pvCap, lines[i][1] + Math.min(8, Math.max(0, lines[i + 1][0] - lines[i][1] - 1))));
  pvb.style.setProperty('--pv-h', h + 'px');
  pvEnd(pvb);
  alignCols();
}
/* the two Card columns end on one line when the evidence column stops within 40px of the preview */
function alignCols() {
  const g = $('#pv .ghc'), pn = $('#lcol .pinned'); if (!g || !pn) return;
  pn.style.minHeight = '';
  const d = g.getBoundingClientRect().bottom - pn.getBoundingClientRect().bottom;
  if (d > .5 && d <= 40) pn.style.minHeight = (pn.getBoundingClientRect().height + d) + 'px';
}
function pvEnd(t) {
  t.classList.toggle('end', t.scrollTop + t.clientHeight >= t.scrollHeight - 2);
  t.classList.toggle('moved', t.scrollTop > 4);
  const pill = t.parentElement && t.parentElement.querySelector('.pv-more'); if (!pill) return;
  const lis = [...t.querySelectorAll('li')];
  if (!lis.length) { pill.innerHTML = 'Scroll for the&nbsp;rest'; return; }
  const edge = t.getBoundingClientRect().bottom - 1;
  const n = lis.filter(li => li.getBoundingClientRect().bottom > edge).length;
  pill.innerHTML = n ? `${n} more ${n === 1 ? 'item' : 'items'}&nbsp;below` : 'Scroll for the&nbsp;rest';
}
document.addEventListener('scroll', e => { if (e.target.id === 'pvb') pvEnd(e.target); }, true);
/* keyboard actions repaint in place: no fade, no resize motion */
let viaKey = false;
function render(fade) {
  if (S.pick && S.screen !== (S.pick === 'filter' ? 'sessions' : 'card')) closePick();
  const key = S.screen + (S.screen === 'card' ? S.phase : '');
  const out = { setup: scrSetup, bulk: scrBulk, sessions: scrSessions, card: scrCard, stale: scrStale, folders: scrFolders }[S.screen]();
  const fromW = panel.offsetWidth, fromH = panel.offsetHeight;
  const w = Math.min(out.w, maxW() - 2);
  const focusF = document.activeElement && document.activeElement.dataset && document.activeElement.dataset.f;
  const caret = focusF ? [document.activeElement.selectionStart, document.activeElement.selectionEnd] : null;
  pin.innerHTML = out.html;
  dockEl.innerHTML = out.dock;
  syncPreviewActions();
  if (focusF) { const el = $(`input[data-f="${focusF}"]`); if (el) { el.focus(); try { el.setSelectionRange(caret[0], caret[1]); } catch (e) { /* ignore */ } } }
  pin.style.width = w + 'px';
  pin.style.height = 'auto';
  fitCard();
  let h = Math.min(pin.offsetHeight + 2, maxH());
  /* a filtered list keeps the panel's unfiltered height, so the search and filter stay in place */
  if (S.screen === 'sessions' && (S.filter !== 'all' || S.q) && S.fMinH) h = Math.max(h, Math.min(S.fMinH, maxH()));
  snapPv();
  pin.style.height = '100%';
  if (fade !== false && !viaKey && key !== lastScreen) { pin.classList.remove('enter'); void pin.offsetWidth; pin.classList.add('enter'); }
  lastScreen = key;
  panel.style.transition = 'none'; panel.style.width = fromW + 'px'; panel.style.height = fromH + 'px'; void panel.offsetWidth;
  if (!viaKey && !reduce.matches) panel.style.transition = '';
  panel.style.width = (w + 2) + 'px'; panel.style.height = h + 'px';
  if (S.pick === 'filter') placePick();
}
function refit() { render(false); }

/* ---------- Clipboard ---------- */
async function copyText(t) {
  try { if (navigator.clipboard && window.isSecureContext) { await navigator.clipboard.writeText(t); return true; } } catch (e) { /* fall back */ }
  try { const ta = document.createElement('textarea'); ta.value = t; ta.style.cssText = 'position:fixed;opacity:0'; document.body.appendChild(ta); ta.select(); document.execCommand('copy'); ta.remove(); return true; } catch (e) { return false; }
}
function notifyLine() {
  if (S.codexLine) return S.codexLine;
  const argv = (S.status && S.status.codex_notify) || [];
  return `notify = [${argv.map(a => JSON.stringify(a)).join(', ')}]`;
}
function copyFrom(btn) {
  const k = btn.dataset.copy;
  const t = k === 'notify' ? notifyLine() : k === 'url' ? (S.posted && S.posted.result.url) || '' : (S.rv && S.rv.markdown) || '';
  const span = btn.querySelector('span'), use = btn.querySelector('use');
  span.textContent = 'Copied'; use.setAttribute('href', '#i-check');
  copyText(t);
  clearTimeout(btn._t); btn._t = setTimeout(() => { span.textContent = 'Copy'; use.setAttribute('href', '#i-copy'); }, 1500);
}

/* ---------- Events ---------- */
function cycle(field, opts) {
  const c = S.card, cur = c[field] || opts[0];
  c[field] = opts[(opts.indexOf(cur) + 1) % opts.length];
  render(false);
  rerender();
}
document.addEventListener('click', e => {
  const t = e.target;
  const b = t.closest('button');
  /* a click anywhere outside the switcher closes it */
  if (S.lmenu && !t.closest('#lmenu') && !(b && b.dataset.act === 'login')) toggleLoginMenu(null);
  if (S.pick && !t.closest('#pmenu') && !(b && (b.dataset.act === 'wait' || b.dataset.act === 'date' || b.dataset.act === 'filter'))) closePick();
  if (S.menu && !t.closest('#menu') && !t.closest('#lmenu') && !(b && b.dataset.act === 'menu')) toggleMenu(false);
  const row = t.closest('.srow:not(.sk)');
  if (row) { pickRowAt(orderedRows(), +row.dataset.i); paintSel(); return openRow(S.sel); }
  if (!b || b.disabled) return;
  if (b.dataset.view) { S.viewMode = b.dataset.view; return render(false); }
  const a = b.dataset.act;
  if (a === 'menu') return toggleMenu();
  if (a === 'view') return setView(b.dataset.to);
  if (a === 'clear-find') return clearFind();
  if (a === 'check-login') {
    b.disabled = true;
    return loadAccess(true).then(() => {
      if (b.isConnected && !S.curLogin && !S.access?.busy) toast('No GitHub login found', 'Run gh auth login in a terminal, then check again.');
    }).finally(() => { b.disabled = false; });
  }
  if (a === 'login') return toggleLoginMenu(b.dataset.owner, b);
  if (a === 'pick-login') return setLogin(b.dataset.owner, b.dataset.login);
  if (a === 'win-min') return winCall('minimize');
  if (a === 'win-max') return winCall('toggleMaximize');
  if (a === 'win-close') return winCall('close');
  if (a === 'add') return addRepo();
  if (a === 'setup') return goSetup(b.dataset.root);
  if (a === 'bulk') return goBulk(b.dataset.owner);
  if (a === 'bulk-run') return runBulk();
  if (a === 'install') return install();
  if (a === 'to-sessions') return S.screen === 'folders' ? leaveFolders() : goSessions();
  if (a === 'folders') return goFolders();
  if (a === 'add-folder') return addFolder(b.dataset.agent);
  if (a === 'shell-folder') return toggleShell(+b.dataset.i);
  if (a === 'rm-folder') return removeFolder(+b.dataset.i);
  if (a === 'to-repo') return toRepo();
  if (a === 'copy') return copyFrom(b);
  if (a === 'open-url') return openUrl(b.dataset.url);
  if (a === 'filter') return togglePick('filter', b);
  if (a === 'open-sel') return openRow(S.sel);
  if (a === 'rescan') { dropRepoData(); loadAccess(true); return goSessions(); }
  if (a === 'wait' || a === 'date') return togglePick(a, b);
  if (a === 'pick-val') return setPick(b.dataset.v);
  if (a === 'cal-open') return showCal();
  if (a === 'cal-back') return paintPick();
  if (a === 'cal-nav') { S.calMonth = addMonths(S.calMonth, +b.dataset.d); return paintCal(); }
  if (a === 'cal-day') return setPick(dayLabel(new Date(+b.dataset.t)));
  if (a === 'wait-add') return addWaitCustom();
  if (e.detail > 1 && (a === 'post' || a === 'repost' || a === 'replace-post')) return;
  if (a === 'retry-preview') return rerender();
  if (a === 'post') return post();
  if (a === 'repost') return post('repost');
  if (a === 'replace-post') return post('replace');
  if (a === 'check-post') return checkPost();
  if (a === 'refresh') return refreshCard();
});
/* after setup of one repo, its sessions */
function toRepo() {
  S.view = `repo:${S.setupRoot}`; fixView(); paintMenu();
  invoke('set_view', { view: S.view }).catch(() => {});
  goSessions();
}
document.addEventListener('input', e => {
  const t = e.target;
  if (t.id === 'find') return setFind(t.value);
  if (t.dataset.f && S.card) { S.card[t.dataset.f] = splitList(t.value); rerender(); }
  if (t.id === 'waitIn') filterWait();
});
document.addEventListener('keydown', e => {
  // A held key can outlive a screen, a failed write or a recovery check.
  if (e.repeat && (e.key === 'Enter' || (e.key === ' ' && e.target.matches('button')))) {
    e.preventDefault(); return;
  }
  if (e.isComposing) return;
  viaKey = true; setTimeout(() => { viaKey = false; }, 0);
  if (S.lmenu) {
    if (e.key === 'Escape') { e.preventDefault(); const o = S.lmenu; toggleLoginMenu(null); const c = $(`[data-act="login"][data-owner="${CSS.escape(o)}"]`); if (c) c.focus(); return; }
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault(); const bs = $$('#lmenu button'), i = bs.indexOf(document.activeElement);
      const n = e.key === 'ArrowDown' ? (i + 1) % bs.length : (i - 1 + bs.length) % bs.length; if (bs[n]) bs[n].focus();
    }
    return;
  }
  if (S.pick) {
    const m = $('#pmenu');
    if (e.key === 'Escape') { e.preventDefault(); if (S.calOn) return paintPick(); return closePick(true); }
    if (e.key === 'Enter' && e.target.id === 'waitIn') {
      e.preventDefault(); if (!e.target.value.trim()) return;
      const first = $$('#pmenu .pscroll .mi').find(b => b.offsetParent !== null); if (first) first.click(); return;
    }
    if (S.calOn && e.target.classList.contains('cday') && /^Arrow|^Page|^Home$|^End$/.test(e.key)) {
      e.preventDefault();
      const d0 = new Date(+e.target.dataset.t), step = { ArrowLeft: -1, ArrowRight: 1, ArrowUp: -7, ArrowDown: 7 }[e.key];
      let d = step ? addDays(d0, step) : e.key === 'PageUp' ? new Date(d0.getFullYear(), d0.getMonth() - 1, d0.getDate()) : e.key === 'PageDown' ? new Date(d0.getFullYear(), d0.getMonth() + 1, d0.getDate())
        : e.key === 'Home' ? addDays(d0, -((d0.getDay() + 6) % 7)) : addDays(d0, 6 - ((d0.getDay() + 6) % 7));
      const t = startOfDay(new Date()); if (d < t) d = t;
      S.calFocus = d.getTime();
      if (d.getMonth() !== S.calMonth.getMonth() || d.getFullYear() !== S.calMonth.getFullYear()) { S.calMonth = addMonths(d, 0); return paintCal(); }
      const nb = m.querySelector(`.cday[data-t="${d.getTime()}"]`); if (nb) { m.querySelectorAll('.cday').forEach(x => x.tabIndex = -1); nb.tabIndex = 0; nb.focus(); }
      return;
    }
    if (!S.calOn && (e.key === 'ArrowDown' || e.key === 'ArrowUp')) {
      e.preventDefault(); const bs = $$('#pmenu .mi').filter(b => b.offsetParent !== null), i = bs.indexOf(document.activeElement), box = $('#waitIn');
      if (!bs.length) return;
      if (box && ((e.key === 'ArrowUp' && i === 0) || (e.key === 'ArrowDown' && i === bs.length - 1))) return box.focus();
      const n = e.target === box ? (e.key === 'ArrowDown' ? 0 : bs.length - 1) : e.key === 'ArrowDown' ? (i + 1) % bs.length : (i - 1 + bs.length) % bs.length;
      if (bs[n]) { bs[n].focus(); bs[n].scrollIntoView({ block: 'nearest' }); }
      return;
    }
    if (e.key === 'Tab' && m && !m.contains(document.activeElement)) return closePick();
    return;
  }
  if (e.key === 'Escape' && !$('#toast').hidden) { e.preventDefault(); return hideToast(); }
  if (S.menu) { if (e.key === 'Escape') { e.preventDefault(); toggleMenu(false); } return; }
  const inField = e.target.matches('input, textarea');
  const onBtn = e.target.matches('button');
  if (S.screen === 'sessions' && S.sess === 'list' && rowsAll().length) {
    const n = $$('#slist .srow').length;
    if (e.key === 'ArrowDown' && n) { e.preventDefault(); pickRowAt(orderedRows(), (S.sel + 1) % n); return paintSel(); }
    if (e.key === 'ArrowUp' && n) { e.preventDefault(); pickRowAt(orderedRows(), (S.sel - 1 + n) % n); return paintSel(); }
    if (e.key === 'Enter') {
      if (e.metaKey || e.ctrlKey || e.altKey || e.shiftKey) { e.preventDefault(); return; }
      if (!onBtn && n) { e.preventDefault(); return openRow(S.sel); }
    }
    if (e.key === 'Escape' && S.q) { e.preventDefault(); return clearFind(); }
    if (e.key === '/' && !inField && !e.metaKey && !e.ctrlKey) { e.preventDefault(); const f = $('#find'); if (f) f.focus(); }
    return;
  }
  if (S.screen === 'card' && (S.phase === 'edit' || S.phase === 'loading' || S.phase === 'error')) {
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) { e.preventDefault(); return post(); }
    if (e.key === 'Escape') { e.preventDefault(); return goSessions(); }
    if (e.key === 'Enter' && S.phase === 'error' && !onBtn) return goSessions();
    return;
  }
  if (e.key === 'Escape' && S.screen === 'folders') return leaveFolders();
  if (e.key === 'Escape' && (S.screen === 'stale' || S.screen === 'setup' || S.screen === 'bulk')) return goSessions();
  if (e.key !== 'Enter' || inField || onBtn) return;
  if (S.screen === 'folders') return leaveFolders();
  if (S.screen === 'card' && S.phase === 'posted') return goSessions();
  if (S.screen === 'sessions' && !viewRepos().length && S.scanned) return addRepo();
  if (S.screen === 'setup') { if (S.setup === 'ready') install(); else if (S.setup === 'done') toRepo(); return; }
  if (S.screen === 'bulk') { if (S.bulk.state === 'ready') runBulk(); else if (S.bulk.state === 'done') goSessions(); return; }
  if (S.screen === 'stale' && S.st.state === 'stale') return refreshCard();
});

/* ---------- Window: theme follows the OS, width picks the layout ---------- */
const dark = matchMedia('(prefers-color-scheme: dark)');
function setTheme() { document.documentElement.dataset.theme = dark.matches ? 'dark' : 'light'; }
function setWidth() { document.documentElement.dataset.w = window.innerWidth >= 1200 ? '1280' : '1024'; }
dark.addEventListener('change', () => { setTheme(); refit(); });
window.addEventListener('resize', () => { setWidth(); refit(); });
setTheme(); setWidth(); initWinCtl();
/* the login picker is placed under its chip, so any scroll or resize closes it */
document.addEventListener('scroll', e => { if (S.lmenu && !(e.target.closest && e.target.closest('#lmenu'))) toggleLoginMenu(null); }, true);
window.addEventListener('resize', () => { if (S.lmenu) toggleLoginMenu(null); if (S.pick) closePick(); });
document.addEventListener('scroll', e => { if (S.pick && !(e.target.closest && e.target.closest('#pmenu'))) closePick(); }, true);

/* boot: paint the repos from the last scan at once, then scan again (cached by file time), then read
   setup states and which GitHub login sees each repo in the background */
render();
invoke('boot').then(b => {
  S.view = b.view || 'all'; S.ownerLogins = b.owner_logins || {}; S.scanned = !!b.scanned;
  takeRepos(b.repos);
  if (S.scanned) goSessions(); else render(false);
  loadAccess(false);
}).catch(e => { S.scanErr = errText(e); render(false); }).then(async () => {
  try {
    const before = allRepos().map(r => r.root).join('\n');
    takeRepos(await invoke('discover')); S.scanned = true;
    const changed = allRepos().map(r => r.root).join('\n') !== before;
    if (changed) loadAccess(false);
    if (S.screen === 'sessions') { if (changed) goSessions(); else render(false); }
  } catch (e) { S.scanned = true; S.scanErr = `Could not look for repos: ${errText(e)}`; if (S.screen === 'sessions') render(false); }
  S.scanning = false;
  await loadSetupStates();
  if (S.screen === 'sessions') render(false);
  /* the login shell may name other agent folders than the ones saved last time (an app opened from the
     Finder does not get CLAUDE_CONFIG_DIR or CODEX_HOME); when it does, look again */
  try {
    const r = await invoke('refresh_shell_folders');
    S.folders = r.rows || S.folders;
    if (r.changed) await rescanFolders();
    else if (S.screen === 'sessions' || S.screen === 'folders') render(false);
  } catch (e) { /* the saved folders stay */ }
});
invoke('agent_folders').then(rows => { S.folders = rows || []; if (S.screen === 'sessions') render(false); }).catch(() => {});
document.fonts && document.fonts.ready.then(() => refit());
})();
