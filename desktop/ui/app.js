/* Awaito desktop. The screens, copy and layout come from the approved handoff v2 mock; the data comes
   from Tauri commands that wrap awaito_cli::api. Every click paints its next state in the same frame,
   then fills in real data when the command returns. */
(() => {
'use strict';
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const esc = s => String(s == null ? '' : s).replace(/[&<>"']/g, c => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' }[c]));
const ic = (id, cls = '') => `<svg class="ic ${cls}" aria-hidden="true"><use href="#i-${id}"/></svg>`;
const mark = a => ic(a, 'sm');
const RET = '<kbd aria-label="Enter"><svg class="kk"><use href="#k-ret"/></svg></kbd>';
const CMD = '<kbd aria-label="Command"><svg class="kk"><use href="#k-cmd"/></svg></kbd>';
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
  screen: 'setup',
  status: null, picking: false, repoErr: '',
  setup: 'checking', step: 0, setupErr: '', codexLine: '',
  sess: 'loading', sessions: [], prs: [], prsErr: '', diffs: {}, filter: 'all', sel: 0, note: null, loadedFor: null,
  cur: null, phase: 'loading', viewMode: 'preview', card: null, view: null, warnings: [], waitOpts: [], dateOpts: [],
  postErr: '', posted: null, updated: false, refreshed: false, cardErr: '',
  st: null,
};
let seq = 0; /* latest-wins token for screen loads */

/* ---------- Derived: sessions matched to pull requests ---------- */
function rowsAll() {
  const byRef = new Map(S.prs.map(p => [p.head_ref, p]));
  const seen = new Set();
  return S.sessions.filter(s => !s.error).map(s => {
    const pr = s.branch ? byRef.get(s.branch) || null : null;
    const older = !!(s.branch && seen.has(s.branch));
    if (s.branch) seen.add(s.branch);
    const card = pr && pr.card;
    let status;
    if (older) status = { k: '', t: 'Older session' };
    else if (!pr) status = { k: '', t: 'No card yet' };
    else if (card && card.stale) status = { k: 'acc', t: 'Needs refresh' };
    else if (card) status = { k: 'ok', t: 'Posted' };
    else status = { k: 'acc', t: 'Card ready' };
    const need = !older && !!pr && (!card || card.stale);
    let checks;
    if (card && !older) { const c = card.counts, tot = c.ran + c.not_run + c.unverified; checks = tot ? `${c.ran} of ${tot} checks ran` : 'No checks listed'; }
    else checks = s.checks_ran ? plural(s.checks_ran, 'check ran', 'checks ran') : 'No checks ran';
    return { s, pr, card, older, status, need, checks, key: diffKey(s, pr) };
  });
}
function rowsData() { return rowsAll().filter(r => S.filter === 'all' || r.s.agent === S.filter); }
function orderedRows() { const r = rowsData(); return [...r.filter(x => x.need), ...r.filter(x => !x.need)]; }
function diffReq(s, pr) {
  if (pr) return { base: pr.base_ref || null, heads: [pr.head_sha, pr.head_ref].filter(Boolean) };
  if (s.branch) return { base: null, heads: [s.branch] };
  return null;
}
function diffKey(s, pr) { const q = diffReq(s, pr); return q ? `${q.base || ''}..${q.heads.join(',')}` : ''; }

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
const repoName = st => st ? (st.owner_repo || String(st.repo_root || st.cwd).split('/').filter(Boolean).pop()) : '';

/* ---------- Setup ---------- */
function toolRows() {
  const st = S.status, looking = S.setup === 'checking' || !st;
  const ag = id => st && st.agents.find(a => a.agent === id);
  const rows = [
    ['claude', 'Claude Code', ag('claude')],
    ['codex', 'Codex', ag('codex')],
  ].map(([i, t, a]) => [i, t, a && a.installed ? 'Its sessions are on this Mac' : 'Not found on this Mac', a && a.installed ? 'ok' : '', a && a.installed ? 'Found' : 'Not found']);
  const gh = !st ? ['', 'Not found'] : st.gh_login ? ['ok', 'Signed in'] : st.gh_available ? ['warn', 'Signed out'] : ['', 'Not found'];
  rows.push(['term', 'GitHub CLI', st && st.gh_login ? `Signed in as @${st.gh_login}` : st && st.gh_available ? 'Run gh auth login first' : 'Not found on this Mac', gh[0], gh[1]]);
  const html = rows.map(([i, t, s, k, ok]) => `<div class="row"><span class="disc">${mark(i)}</span><span><span class="t1">${t}</span><span class="t2">${looking ? 'Looking on this&nbsp;Mac' : esc(s)}</span></span>
    <span class="stat">${looking ? '<span class="dot pulse"></span>Looking' : `<span class="dot ${k}"></span>${ok}`}</span></div>`).join('');
  return { html, found: looking ? 0 : rows.filter(r => r[3] === 'ok').length };
}
const hookIn = st => !!(st && (st.hook_installed_project || st.hook_installed_global));
const flowIn = st => !!(st && st.workflow_installed && st.workflow_up_to_date);
function scrSetup() {
  const st = S.status, s = S.setup;
  const tools = toolRows();
  const inst = (i, isIn) => isIn || s === 'done' || (s === 'installing' && S.step > i) ? '<span class="dot ok"></span>Added'
    : s === 'installing' && S.step === i ? '<span class="dot pulse"></span>Adding' : '<span class="dot"></span>To add';
  const add = `
    <div class="row"><span class="disc">${ic('hook', 'sm')}</span><span><span class="t1">Claude Code hook</span><span class="t2">Tells Awaito a session ended</span></span><span class="stat">${inst(0, hookIn(st))}</span></div>
    <div class="row"><span class="disc">${ic('flow', 'sm')}</span><span><span class="t1">GitHub Action</span><span class="t2">Flags the card on new commits</span></span><span class="stat">${inst(1, flowIn(st))}</span></div>
    <div class="row"><span class="disc">${ic('paste', 'sm')}</span><span><span class="t1">Codex line</span><span class="t2">Paste once into Codex config</span></span><span class="stat"><button class="btn sm" data-act="copy" data-copy="notify" ${st ? '' : 'disabled'}>${ic('copy', 'sm')}<span>Copy</span></button></span></div>`;
  const title = s === 'done' ? 'This repo is ready' : 'Set up Awaito for this repo';
  const sub = s === 'done' ? 'Next, pick an agent session and turn it into a card for its pull&nbsp;request.'
    : 'Awaito reads your agent sessions on this Mac and drafts one card for each pull&nbsp;request.';
  const repoT1 = S.picking ? 'Choosing a folder' : st ? esc(repoName(st)) : 'No repo picked yet';
  const repoT2 = S.picking ? 'Pick the repo in the folder&nbsp;dialog' : st ? 'The repo open in this&nbsp;window' : 'Pick the folder of a git&nbsp;repo';
  const body = `
    <div class="head"><h1>${title}</h1><p class="sub">${sub}</p></div>
    <div class="stack">
      <button class="repo" data-act="repo" aria-label="Change repo" ${S.picking ? 'disabled' : ''}><span class="disc">${ic('folder', 'sm')}</span><span><span class="t1">${repoT1}</span><span class="t2">${repoT2}</span></span><span class="end">${st ? 'Change' : 'Pick'}${ic('cycle', 'sm')}</span></button>
      <div class="g2"><div><p class="sec-l">Found on this Mac</p><div class="list">${tools.html}</div></div>
      <div><p class="sec-l">Added to this repo</p><div class="list">${add}</div></div></div>
    </div>`
    + (S.repoErr ? fine('alert', esc(nb(S.repoErr)), true)
      : S.setupErr ? fine('alert', esc(nb(S.setupErr)), true)
      : s === 'done' ? fine('check', 'Commit the new files when you are&nbsp;ready.') : fine('shield', 'Nothing else in this repo&nbsp;changes.'));
  let act;
  if (!st) act = `<button class="btn fill" data-act="repo" ${S.picking ? 'disabled' : ''}>Pick a repo ${RET}</button>`;
  else if (s === 'done') act = `<button class="btn fill" data-act="to-sessions">Pick a session ${RET}</button>`;
  else act = `<button class="btn fill" data-act="install" ${s !== 'ready' ? 'disabled' : ''}>${s === 'installing' ? 'Setting up' : 'Set up this repo'} ${RET}</button>`;
  const added = (hookIn(st) ? 1 : 0) + (flowIn(st) ? 1 : 0);
  const d = !st || s === 'checking' ? dock(S.picking || s === 'checking' && st ? 'pulse' : '', '0', 'of 3 tools found', act)
    : s === 'ready' ? dock(tools.found === 3 ? 'ok' : 'warn', String(tools.found), 'of 3 tools found', act)
    : s === 'installing' ? dock('pulse', String(Math.max(S.step, added)), 'of 2 files added', act)
    : dock('ok', '2', 'of 2 files added', act);
  return { w: PW, html: prog(0) + `<div class="pbody">${body}</div>`, dock: d };
}
function applyStatus(st) {
  S.status = st; S.repoErr = ''; S.setupErr = '';
  S.setup = st ? (hookIn(st) && flowIn(st) ? 'done' : 'ready') : 'ready';
  S.sessions = []; S.prs = []; S.diffs = {}; S.loadedFor = null; S.sess = 'loading';
  const where = $('#where');
  where.innerHTML = st ? `${ic('folder', 'sm')}<span class="repo-n">${esc(repoName(st))}</span>` : '';
}
async function pickRepo() {
  if (S.picking) return;
  S.picking = true; S.repoErr = ''; render(false);
  try {
    const st = await invoke('pick_repo');
    S.picking = false;
    if (st) { applyStatus(st); if (S.setup === 'done') return goSessions(); }
  } catch (e) { S.picking = false; S.repoErr = errText(e); }
  if (S.screen === 'setup') render(false); else goSetup();
}
async function install() {
  const st = S.status; if (!st || S.setup !== 'ready') return;
  const my = ++seq;
  S.setup = 'installing'; S.setupErr = ''; S.step = hookIn(st) ? 1 : 0; render(false);
  try {
    if (!hookIn(st)) { const r = await invoke('setup_step', { step: 'hook' }); S.codexLine = r.codex_notify_line || S.codexLine; }
    if (my !== seq) return;
    S.step = 1; render(false);
    if (!flowIn(st)) await invoke('setup_step', { step: 'workflow' });
    if (my !== seq) return;
    S.step = 2;
    const fresh = await invoke('repo_status');
    if (my !== seq) return;
    S.status = fresh; S.setup = 'done';
  } catch (e) {
    if (my !== seq) return;
    S.setup = 'ready'; S.setupErr = errText(e);
    invoke('repo_status').then(f => { if (my === seq && S.screen === 'setup') { S.status = f; render(false); } }).catch(() => {});
  }
  if (S.screen === 'setup') render(false);
}
function goSetup() { ++seq; S.screen = 'setup'; render(); }

/* ---------- Sessions ---------- */
function sessRows() {
  const rows = orderedRows();
  if (S.sel >= rows.length) S.sel = Math.max(0, rows.length - 1);
  const row = (r, i) => {
    const s = r.s, ds = S.diffs[r.key];
    const meta = [durTxt(s.minutes), s.ended_at ? `ended ${when(s.ended_at)}` : ''].filter(Boolean).join(', ');
    const t2 = S.note === s.path ? '<span class="t2 note">Push the branch and open a PR first</span>'
      : `<span class="t2">${esc(s.agent_name)}${s.branch ? ` on <span class="br">${esc(s.branch)}</span>` : ''}${meta ? `, ${esc(meta)}` : ''}</span>`;
    const diff = ds === undefined ? (r.key ? skel('70%') : '<span class="t2">No branch</span>')
      : ds ? `<span class="t2">${diffStat(ds.added, ds.removed)} in ${plural(ds.files, 'file', 'files')}</span>` : '<span class="t2">No changes found</span>';
    const prl = r.pr ? `${ic(r.pr.is_draft ? 'prdraft' : 'pr', 'sm')}PR #${r.pr.number}<span class="st-l">${r.pr.is_draft ? 'Draft' : 'Open'}</span>` : `${ic('branch', 'sm')}No PR yet`;
    return `
    <div class="row srow" role="option" data-i="${i}" aria-selected="${i === S.sel}">
      <span class="disc ag">${ic(s.agent === 'codex' ? 'codex' : 'claude', 'ag')}</span>
      <span class="cl"><span class="t1">${esc(s.summary || 'Untitled session')}</span>${t2}</span>
      <span class="cl"><span class="l1 prl">${prl}</span>${diff}</span>
      <span class="rt"><span class="stat"><span class="dot ${r.status.k}"></span>${r.status.t}</span>
        <span class="t2">${r.checks}</span></span>
    </div>`;
  };
  const need = rows.filter(r => r.need), rest = rows.filter(r => !r.need);
  let html = '<div role="listbox" aria-label="Sessions" id="slist">';
  if (need.length) html += `<div class="sgroup" role="group" aria-label="Needs you"><p class="sec-l">Needs you</p><div class="list">${need.map((r, i) => row(r, i)).join('')}</div></div>`;
  if (rest.length) html += `<div class="sgroup" role="group" aria-label="Other sessions"><p class="sec-l dim">${need.length ? 'Other sessions' : 'Sessions'}</p><div class="list">${rest.map((r, i) => row(r, i + need.length)).join('')}</div></div>`;
  return html + '</div>';
}
function skelRows() {
  const one = `<div class="row srow sk" aria-hidden="true"><span class="disc ag"></span>
    <span class="cl">${skel('78%')}${skel('52%')}</span><span class="cl">${skel('46%')}${skel('64%')}</span><span class="rt">${skel('70px')}${skel('92px')}</span></div>`;
  return `<div class="sgroup"><p class="sec-l">Sessions</p><div class="list">${one.repeat(3)}</div></div>`;
}
const needCount = () => rowsAll().filter(r => r.need).length;
function openBtn() {
  const r = orderedRows()[S.sel];
  const label = !r ? 'Open' : !r.pr ? 'Open session' : `Open PR #${r.pr.number}`;
  return `<button class="btn ${r && r.need ? 'acc' : 'fill'}" data-act="open-sel" id="openBtn" ${r ? '' : 'disabled'}>${label} ${RET}</button>`;
}
function scrSessions() {
  const fl = { all: 'All agents', claude: 'Claude Code', codex: 'Codex' }[S.filter];
  let body, d;
  if (S.sess === 'loading') {
    body = `<div id="rows">${skelRows()}</div>`;
    d = dock('pulse', '0', 'need you', `<button class="btn fill" disabled>Open ${RET}</button>`);
  } else if (S.sess === 'error') {
    body = `<div class="empty"><span class="disc">${ic('alert', 'sm')}</span><b>Could not read the sessions</b><p>${esc(nb(S.sessErr))}</p></div>`;
    d = dock('warn', '0', 'sessions found', `<button class="btn fill" data-act="rescan">Look again ${RET}</button>`);
  } else if (!rowsAll().length) {
    body = `<div class="empty"><span class="disc">${ic('pr', 'sm')}</span><b>No agent sessions for this repo yet</b><p>Run Claude Code or Codex in this repo. Then Awaito can draft a&nbsp;card.</p></div>`;
    d = dock('', '0', 'sessions found', `<button class="btn fill" data-act="rescan">Look again ${RET}</button>`);
  } else {
    body = `<div id="rows">${sessRows()}</div>`;
    const n = needCount();
    d = dock(n ? 'acc' : 'ok', String(n), n === 1 ? 'needs you' : 'need you', openBtn());
  }
  const filter = S.sess === 'list' && rowsAll().length ? `<button class="cyc" data-act="filter" aria-label="Change agent filter">${esc(fl)}${ic('cycle', 'sm')}</button>` : '';
  const foot = S.prsErr ? fine('alert', esc(nb(`Pull requests are hidden: ${S.prsErr}`)), true) : fine('lock', 'Read from this Mac. Nothing leaves it until you&nbsp;post.');
  return { w: PW, html: prog(1) + `<div class="pbody"><div class="headrow"><div class="head"><h1>Pick a session to share</h1><p class="sub">Each one becomes a card on its pull&nbsp;request.</p></div>${filter}</div>${body}${foot}</div>`, dock: d };
}
async function loadSessions() {
  const my = ++seq, repo = S.status && S.status.repo_root;
  try {
    const [sessions, prs] = await Promise.all([
      invoke('sessions'),
      invoke('open_prs').then(p => { S.prsErr = ''; return p; }, e => { S.prsErr = errText(e); return []; }),
    ]);
    if (my !== seq || S.screen !== 'sessions') return;
    S.sessions = sessions; S.prs = prs; S.loadedFor = repo; S.sess = 'list';
    render(false);
    loadDiffs(my);
  } catch (e) {
    if (my !== seq) return;
    S.sess = 'error'; S.sessErr = errText(e); render(false);
  }
}
async function loadDiffs(my) {
  const want = [], keys = [];
  for (const r of rowsAll()) {
    if (!r.key || keys.includes(r.key) || S.diffs[r.key] !== undefined) continue;
    keys.push(r.key); want.push(diffReq(r.s, r.pr));
  }
  if (!want.length) return;
  try {
    const out = await invoke('diff_stats', { reqs: want });
    keys.forEach((k, i) => { S.diffs[k] = out[i] || null; });
  } catch (e) { keys.forEach(k => { S.diffs[k] = null; }); }
  if (my === seq && S.screen === 'sessions') { const rows = $('#rows'); if (rows) { rows.innerHTML = sessRows(); } }
}
function goSessions() {
  S.screen = 'sessions'; S.note = null; S.refreshed = false;
  if (S.loadedFor !== (S.status && S.status.repo_root)) S.sess = 'loading';
  render();
  loadSessions();
}
function paintSel() { $$('#slist .srow').forEach(r => r.setAttribute('aria-selected', String(+r.dataset.i === S.sel))); const b = $('#openBtn'); if (b) b.outerHTML = openBtn(); }
function openRow(i) {
  const r = orderedRows()[i]; if (!r) return;
  if (!r.pr) { S.note = r.s.path; const rows = $('#rows'); if (rows) rows.innerHTML = sessRows(); return; }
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
const joinList = a => (a || []).join(' · ');
const splitList = t => t.split('·').map(x => x.trim()).filter(Boolean);
function editForm() {
  const c = S.card;
  return `<div class="form">
    <label class="f"><span>What changed</span><input data-f="what_changed" value="${esc(joinList(c.what_changed))}" spellcheck="false"></label>
    <label class="f"><span>Still open</span><input data-f="still_open" value="${esc(joinList(c.still_open))}" spellcheck="false"></label>
    <div class="two">
      <button class="cyc" data-act="wait" aria-label="Change who it waits on"><span class="k">Waiting on</span><span class="cv">${esc(shortWait(c.waiting_on))}</span>${ic('cycle', 'sm')}</button>
      <button class="cyc" data-act="date" aria-label="Change expected date"><span class="k">Result by</span><span class="cv">${esc(c.expected_result_date || 'Not set')}</span>${ic('cycle', 'sm')}</button>
    </div>
  </div>`;
}
function pvInner() {
  if (!S.view) return '';
  return S.viewMode === 'markdown' ? `<pre>${esc(S.view.markdown)}</pre>` : `<div class="ghm">${S.view.html}</div>`;
}
function ghHead() {
  const login = (S.status && S.status.gh_login) || 'you';
  const edited = S.cur && S.cur.card;
  const ed = edited ? `<i class="sep"></i><span class="ghc-ed">edited${ic('chev')}</span>` : '';
  return `<div class="ghc-h"><span class="ghc-av" aria-hidden="true">${esc(login.charAt(0).toUpperCase())}</span> <b>${esc(login)}</b> <span>${edited ? 'updates the comment' : 'commented now'}</span> ${ed}<span class="ghc-k">${ic('kebab')}</span></div>`;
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
    : `${esc(s.agent_name)} on ${esc(s.branch || 'this branch')}, for PR&nbsp;#${r.pr.number}.`;
  /* a warning takes the subtitle's line, so the preview keeps its room */
  const warn = S.postErr ? `Not posted: ${S.postErr}` : S.warnings[0] || '';
  return warn ? `<p class="sub warn">${esc(nb(warn))}</p>` : `<p class="sub">${base}</p>`;
}
function scrCard() {
  if (S.phase === 'posting' || S.phase === 'posted') return scrPost();
  const r = S.cur, n = r.pr.number;
  const head = `<div class="headrow"><button class="back" data-act="to-sessions" aria-label="Back to sessions">${ic('back', 'sm')}</button>
      <div class="head"><h1>Check this and post it</h1>${S.phase === 'loading' ? `<p class="sub">${esc(r.s.agent_name)} on ${esc(r.s.branch || 'this branch')}, for PR&nbsp;#${n}.</p>` : S.phase === 'error' ? `<p class="sub warn">${esc(nb(S.cardErr))}</p>` : cardSub()}</div></div>`;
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
  const act = `<button class="btn acc" data-act="post">${r.card ? `Approve and update PR #${n}` : `Approve and post to PR #${n}`} ${CMD}${RET}</button>`;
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
function takeDraft(d) {
  S.card = d.draft.card; S.view = d.view; S.warnings = d.draft.warnings || [];
  const o = cycleOpts(S.card, S.card.pr); S.waitOpts = o.wait; S.dateOpts = o.date;
  S.phase = 'edit'; S.postErr = '';
}
async function openCard(r, refreshed) {
  const my = ++seq;
  S.screen = 'card'; S.cur = r; S.phase = 'loading'; S.viewMode = 'preview'; S.refreshed = !!refreshed; S.card = null; S.view = null; S.postErr = '';
  render();
  try {
    const d = await invoke('draft', { agent: r.s.agent, sessionPath: r.s.path, pr: r.pr.number });
    if (my !== seq) return;
    takeDraft(d);
  } catch (e) {
    if (my !== seq) return;
    S.phase = 'error'; S.cardErr = errText(e);
  }
  render(false);
}
let renderSeq = 0;
async function rerender() {
  const my = ++renderSeq;
  try {
    const v = await invoke('render', { card: S.card });
    if (my !== renderSeq || S.screen !== 'card' || S.phase !== 'edit') return;
    S.view = v;
    const b = $('#pvb'); if (b) { b.innerHTML = pvInner(); snapPv(); }
  } catch (e) { /* keep the last good preview */ }
}

/* ---------- Posting ---------- */
async function post() {
  if (S.screen !== 'card' || S.phase !== 'edit') return;
  const r = S.cur, my = ++seq;
  S.updated = !!r.card; S.phase = 'posting'; S.postErr = '';
  render();
  try {
    const p = await invoke('post', { prNumber: r.pr.number, ownerRepo: r.pr.owner_repo || (S.status && S.status.owner_repo) || null, card: S.card });
    if (my !== seq) return;
    S.posted = p; S.phase = 'posted'; S.refreshed = false;
    const c = S.card;
    r.pr.card = { comment_id: p.result.id, url: p.result.url, sha: c.commit_sha, posted_at: new Date().toISOString(), stale: false,
      counts: { ran: c.ran.length, not_run: c.not_run.length, unverified: c.unverified.length }, body: '' };
    r.card = r.pr.card;
  } catch (e) {
    if (my !== seq) return;
    S.phase = 'edit'; S.postErr = errText(e);
  }
  render();
}
function scrPost() {
  const r = S.cur, n = r.pr.number, posting = S.phase === 'posting';
  const steps = [['Remove secrets', 'Tokens and keys'], ['Write the comment', 'One comment body'], [S.updated ? 'Update the comment' : 'Post the comment', `PR #${n} on GitHub`]];
  const done = posting ? 2 : 3;
  const rows = steps.map(([t, d], i) => `<div class="row"><span class="dot ${done > i ? 'ok' : done === i ? 'pulse' : ''}"></span><span class="t1">${t}</span><span class="t2">${d}</span></div>`).join('');
  let body;
  if (posting) {
    const left = `<div class="post"><span class="ring busy"><span class="dot pulse"></span></span><div class="head flush"><h1>${S.updated ? 'Updating' : 'Posting to'} PR #${n}</h1><p class="sub">This takes a few&nbsp;seconds.</p></div>${fine('lock', 'Only the card text leaves this&nbsp;Mac.')}</div>`;
    body = `<div class="g2">${left}<div><p class="sec-l">Steps</p><div class="list steps">${rows}</div></div></div>`;
  } else {
    const p = S.posted, ev = evItems(S.card), now = hm(new Date());
    const next = ['New commits mark the card stale on GitHub.', 'Awaito puts it back under Needs you.', 'A refresh edits this comment, never a new one.'];
    const left = `<div class="post"><span class="ring">${ic('check')}</span><div class="head flush"><h1>Your card is on PR #${n}</h1><p class="sub">Reviewers on the PR can read it&nbsp;now.</p></div>
      <div><p class="sec-l">What happens next</p><div class="list nx">${next.map((t, i) => `<div class="row"><span class="n">${i + 1}</span><span class="t1">${t}</span></div>`).join('')}</div></div></div>`;
    const rc = `<div class="list rcpt">
      <div class="kv"><span class="k">Comment</span><span class="v"><span class="mono">#issuecomment-${esc(p.result.id)}</span></span><button class="btn sm" data-act="copy" data-copy="url" aria-label="Copy the comment link">${ic('copy', 'sm')}<span>Copy</span></button></div>
      <div class="kv"><span class="k">Commit</span><span class="v">${ic('commit', 'sm')}<code>${esc(short(p.sha))}</code><span class="dim">${esc(p.subject || '')}</span></span></div>
      <div class="kv"><span class="k">Posted</span><span class="v">${S.updated ? 'Updated today' : 'Today'} at ${now}${p.login ? ` as @${esc(p.login)}` : ''}</span></div>
      <div class="kv"><span class="k">Secrets</span><span class="v">${p.secrets_removed ? 'Removed before posting' : 'None found in the text'}</span></div>
      <div class="kv top"><span class="k">Checks</span><span class="v ck">${ev.length ? ev.map(e => `<span class="ckl"><span class="dot ${e.k}"></span><span>${esc(e.n)}</span><span class="dim">${e.s}</span></span>`).join('') : '<span class="dim">None seen</span>'}</span></div>
    </div>`;
    body = `<div class="g2">${left}<div><p class="sec-l">Receipt</p>${rc}</div></div>`;
  }
  const d = posting ? dock('pulse', '2', 'of 3 steps done', `<button class="btn fill" disabled>Posting ${RET}</button>`)
    : dock('ok', '1', `comment on PR #${n}`, `<button class="btn fill" data-act="to-sessions">Back to sessions ${RET}</button>`);
  return { w: PW, html: prog(3, { allDone: !posting }) + `<div class="pbody">${body}</div>`, dock: d };
}

/* ---------- Stale refresh ---------- */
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
  S.screen = 'stale'; S.st = { row: r, cmp: null, state: 'loading', err: '' };
  render();
  try {
    const cmp = await invoke('compare', { base: r.card.sha, head: r.pr.head_sha, ownerRepo: r.pr.owner_repo || null });
    if (my !== seq) return;
    S.st.cmp = cmp;
  } catch (e) { if (my !== seq) return; S.st.err = errText(e); }
  S.st.state = 'stale'; render(false);
}
async function refreshCard() {
  if (S.screen !== 'stale' || S.st.state === 'refreshing') return;
  const r = S.st.row, my = ++seq;
  S.st.state = 'refreshing'; render(false);
  /* the newest session on the branch: rows come newest first */
  const newest = rowsAll().find(x => x.s.branch === r.s.branch && !x.older) || r;
  try {
    const d = await invoke('draft', { agent: newest.s.agent, sessionPath: newest.s.path, pr: r.pr.number });
    if (my !== seq) return;
    S.screen = 'card'; S.cur = newest; S.viewMode = 'preview'; S.refreshed = true;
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
  const key = S.screen + (S.screen === 'card' ? S.phase : '');
  const out = { setup: scrSetup, sessions: scrSessions, card: scrCard, stale: scrStale }[S.screen]();
  const fromW = panel.offsetWidth, fromH = panel.offsetHeight;
  const w = Math.min(out.w, maxW() - 2);
  const focusF = document.activeElement && document.activeElement.dataset && document.activeElement.dataset.f;
  const caret = focusF ? [document.activeElement.selectionStart, document.activeElement.selectionEnd] : null;
  pin.innerHTML = out.html;
  dockEl.innerHTML = out.dock;
  if (focusF) { const el = $(`input[data-f="${focusF}"]`); if (el) { el.focus(); try { el.setSelectionRange(caret[0], caret[1]); } catch (e) { /* ignore */ } } }
  pin.style.width = w + 'px';
  pin.style.height = 'auto';
  fitCard();
  const h = Math.min(pin.offsetHeight + 2, maxH());
  snapPv();
  pin.style.height = '100%';
  if (fade !== false && !viaKey && key !== lastScreen) { pin.classList.remove('enter'); void pin.offsetWidth; pin.classList.add('enter'); }
  lastScreen = key;
  panel.style.transition = 'none'; panel.style.width = fromW + 'px'; panel.style.height = fromH + 'px'; void panel.offsetWidth;
  if (!viaKey && !reduce.matches) panel.style.transition = '';
  panel.style.width = (w + 2) + 'px'; panel.style.height = h + 'px';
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
  const t = k === 'notify' ? notifyLine() : k === 'url' ? (S.posted && S.posted.result.url) || '' : (S.view && S.view.markdown) || '';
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
  const row = t.closest('.srow:not(.sk)');
  if (row) { S.sel = +row.dataset.i; paintSel(); return openRow(S.sel); }
  if (!b || b.disabled) return;
  if (b.dataset.view) { S.viewMode = b.dataset.view; return render(false); }
  const a = b.dataset.act;
  if (a === 'install') return install();
  if (a === 'to-sessions') return goSessions();
  if (a === 'repo') return pickRepo();
  if (a === 'copy') return copyFrom(b);
  if (a === 'filter') { const o = ['all', 'claude', 'codex']; S.filter = o[(o.indexOf(S.filter) + 1) % 3]; S.sel = 0; S.note = null; return render(false); }
  if (a === 'open-sel') return openRow(S.sel);
  if (a === 'rescan') { S.sess = 'loading'; S.loadedFor = null; S.diffs = {}; return goSessions(); }
  if (a === 'wait') return cycle('waiting_on', S.waitOpts);
  if (a === 'date') return cycle('expected_result_date', S.dateOpts);
  if (a === 'post') return post();
  if (a === 'refresh') return refreshCard();
});
document.addEventListener('input', e => {
  const t = e.target;
  if (t.dataset.f && S.card) { S.card[t.dataset.f] = splitList(t.value); rerender(); }
});
document.addEventListener('keydown', e => {
  viaKey = true; setTimeout(() => { viaKey = false; }, 0);
  const inField = e.target.matches('input, textarea');
  const onBtn = e.target.matches('button');
  if (S.screen === 'sessions' && S.sess === 'list' && rowsAll().length) {
    const n = $$('#slist .srow').length;
    if (e.key === 'ArrowDown' && n) { e.preventDefault(); S.sel = (S.sel + 1) % n; return paintSel(); }
    if (e.key === 'ArrowUp' && n) { e.preventDefault(); S.sel = (S.sel - 1 + n) % n; return paintSel(); }
    if (e.key === 'Enter' && !onBtn && n) { e.preventDefault(); return openRow(S.sel); }
    return;
  }
  if (S.screen === 'card' && (S.phase === 'edit' || S.phase === 'loading' || S.phase === 'error')) {
    if (e.key === 'Enter' && (e.metaKey || e.ctrlKey)) { e.preventDefault(); return post(); }
    if (e.key === 'Escape') { e.preventDefault(); return goSessions(); }
    if (e.key === 'Enter' && S.phase === 'error' && !onBtn) return goSessions();
    return;
  }
  if (e.key !== 'Enter' || inField || onBtn) { if (e.key === 'Escape' && S.screen === 'stale') goSessions(); return; }
  if (S.screen === 'card' && S.phase === 'posted') return goSessions();
  if (S.screen === 'sessions' && S.sess !== 'loading') return goSessions();
  if (S.screen === 'setup') { if (!S.status) pickRepo(); else if (S.setup === 'ready') install(); else if (S.setup === 'done') goSessions(); return; }
  if (S.screen === 'stale' && S.st.state === 'stale') return refreshCard();
});

/* ---------- Window: theme follows the OS, width picks the layout ---------- */
const dark = matchMedia('(prefers-color-scheme: dark)');
function setTheme() { document.documentElement.dataset.theme = dark.matches ? 'dark' : 'light'; }
function setWidth() { document.documentElement.dataset.w = window.innerWidth >= 1200 ? '1280' : '1024'; }
dark.addEventListener('change', () => { setTheme(); refit(); });
window.addEventListener('resize', () => { setWidth(); refit(); });
setTheme(); setWidth();

/* boot: the remembered repo, else the folder the app started in. Set up repos open on Sessions */
S.screen = 'setup'; S.setup = 'checking';
render();
invoke('boot').then(st => {
  applyStatus(st || null);
  if (st && S.setup === 'done') return goSessions();
  render(false);
}).catch(e => { applyStatus(null); S.repoErr = errText(e); render(false); });
document.fonts && document.fonts.ready.then(() => refit());
})();
