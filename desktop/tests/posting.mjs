// Run with node --test desktop/tests/posting.mjs. Exercise the real event handlers
// without a window, network, session files or a GitHub login.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { runInNewContext } from 'node:vm';

const script = readFileSync(new URL('../ui/app.js', import.meta.url), 'utf8');
function studio() {
  const handlers = {}, writes = [];
  const stub = { hidden: true, addEventListener() {}, querySelector: () => null };
  const doc = {
    documentElement: { dataset: {} },
    querySelector: selector => selector === '#pvb' ? null : stub,
    querySelectorAll: selector => selector === '#slist .srow' ? [stub] : [],
    addEventListener(name, fn) { handlers[name] = fn; },
  };
  const context = {
    window: { addEventListener() {} }, navigator: { userAgent: 'Mac' }, document: doc, matchMedia: () => ({}),
    setTimeout, clearTimeout, structuredClone, writes,
  };
  // The app lives in a closure. Substitute just the window bootstrap and bridge.
  const boot = script.indexOf('/* ---------- Window:');
  assert.ok(boot > 0);
  runInNewContext(script.slice(0, boot) + `
    paintMenu = toggleLoginMenu = () => {};
    render = () => {
      if (S.screen === 'card' && S.phase === 'edit') globalThis.buttons = postBtns(S.cur.pr.number);
    };
    toast = title => { globalThis.notice = title; };
    openRow = () => { S.screen = 'card'; };
    invoke = async (cmd, args) => {
      if (cmd === 'post') { writes.push(args); throw { code:'offline', message:'fake refusal' }; }
      if (cmd === 'repo_access') return globalThis.access;
      if (cmd === 'check_post') return globalThis.check;
      if (cmd === 'render') return await globalThis.preview;
      if (cmd === 'draft') return globalThis.draft;
    };
    const repo = { root:'sample', owner:'team', owner_repo:'team/sample' };
    const row = { repo, pr: { number:42 }, s:{ agent:'codex' } };
    S.repos = [repo];
    RD[repo.root] = { state:'ok', sessions:[row.s] };
    Object.assign(S, { screen:'card', sess:'list', cur:row, curLogin:'first', ownerLogins:{team:'first'} });
    globalThis.app = { S, takeDraft, rerender, post, setLogin, checkPost, openCard, goStale, refreshCard, postBtns, loadAccess, ghHead, cardSub };
  })();`, context);
  const draft = text => ({ draft: { card: { what_changed: [text], still_open: ['follow up'] } }, view: { markdown: text } });
  context.draft = draft('generated');
  context.app.takeDraft(draft('my explanation'));
  const enter = props => handlers.keydown({ key: 'Enter', target:{matches:()=>false}, preventDefault(){}, ...props });
  return { ...context.app, context, draft, writes, enter };
}

test('a held shortcut never moves from the picker into approval', () => {
  const { S, enter, writes } = studio();
  S.screen = 'sessions';
  enter({ ctrlKey:true });
  assert.equal(S.screen, 'sessions');
  enter({});
  assert.equal(S.screen, 'card');
  enter({ metaKey:true, repeat:true });
  assert.equal(writes.length, 0);
});

test('a delayed preview from another card cannot replace this one', async () => {
  const { S, context, rerender, takeDraft, draft } = studio();
  const pending = Promise.withResolvers();
  context.preview = pending.promise;
  const rendering = rerender();
  takeDraft(draft('next card'));
  pending.resolve({ markdown:'old card' });
  await rendering;
  assert.equal(S.rv.markdown, 'next card');
});

test('edits require a current preview and a new approval', async () => {
  const { S, context, rerender, post, writes } = studio();
  const pending = Promise.withResolvers();
  context.preview = pending.promise;
  S.card.what_changed = ['unreviewed'];
  const rendering = rerender();
  await post();
  pending.resolve({ markdown: 'unreviewed' });
  await rendering;
  assert.equal(writes.length, 0);
  await post();
  assert.equal(writes.length, 1);
  assert.equal(writes[0].seen.comment_id, null);
});

test('changing login after a refusal keeps the draft without posting', async () => {
  const { S, setLogin, writes } = studio();
  S.postCode = 'no_permission';
  setLogin('team', 'second');
  await new Promise(resolve => setImmediate(resolve));
  assert.equal(S.curLogin, 'second');
  assert.equal(S.card.what_changed[0], 'my explanation');
  assert.equal(S.postCode, '');
  assert.equal(writes.length, 0);
});

test('a failed render blocks approval until a successful retry', async () => {
  const { S, context, rerender, post, writes } = studio();
  context.preview = Promise.reject(new Error('render failed'));
  await rerender();
  await post();
  assert.equal(S.previewError, true);
  assert.equal(writes.length, 0);
  context.preview = { markdown: 'my explanation' };
  await rerender();
  assert.equal(S.previewError, false);
  assert.equal(writes.length, 0);
  await post();
  assert.equal(writes.length, 1);
  assert.equal(writes[0].login, 'first');
});

test('a late recovery for the same PR cannot grant consent to a different draft', async () => {
  const { S, context, checkPost, openCard, post, postBtns, writes } = studio();
  const pending = Promise.withResolvers();
  context.check = pending.promise;
  S.submitted = { ...S.card, ran: [], not_run: [], unverified: [] };
  const checking = checkPost();
  const pr = S.cur.pr;
  await openCard({ ...S.cur, s: { agent: 'codex', path: 'other' }, card: null });
  pending.resolve({ result: { id: 901 }, body: 'first comment' });
  await checking;
  assert.equal(pr.card.comment_id, 901);
  assert.match(postBtns(42), /Approve and post to/);
  await post();
  assert.equal(writes.length, 1);
  assert.equal(writes[0].seen.comment_id, null);
  assert.equal(writes[0].seen.body, '');
});

test('an unresolved account cannot approve and later access pins the preview login', async () => {
  const { S, context, loadAccess, ghHead, postBtns, post, writes } = studio();
  S.curLogin = null;
  S.ownerLogins = {};
  assert.match(postBtns(42), /Check login/);
  await post();
  assert.equal(writes.length, 0);
  context.access = { defaults: {}, logins: [{ login: 'first', active: true }], repos: [] };
  await loadAccess(false);
  context.access.logins[0].login = 'second';
  assert.match(ghHead(), /<b>first<\/b>/);
  assert.equal(S.card.what_changed[0], 'my explanation');
  assert.equal(writes.length, 0);
  await post();
  assert.equal(writes[0].login, 'first');
});

test('an explicit owner login without repo access cannot fall back or replace a comment', async () => {
  const { S, setLogin, post, postBtns, cardSub, writes } = studio();
  S.access = {
    defaults: {}, logins: [{ login: 'first', active: true }, { login: 'second' }],
    repos: [{ owner_repo: 'team/sample', logins: ['first'] }, { owner_repo: 'team/other', logins: ['second'] }],
  };
  S.conflict = { id: 901 };
  S.postCode = 'card_edited';
  setLogin('team', 'second');
  assert.equal(S.curLogin, 'second');
  assert.equal(S.conflict, null);
  assert.match(cardSub(), /@second/);
  assert.match(postBtns(42), /Choose login/);
  await post();
  await post('replace');
  assert.equal(writes.length, 0);
  setLogin('team', 'first');
  assert.equal(S.card.what_changed[0], 'my explanation');
  await post();
  assert.equal(writes[0].login, 'first');
});

test('changing login during submission cannot leave the retry on a hidden account', async () => {
  const { S, context, post, setLogin, writes } = studio();
  const posting = post();
  assert.equal(S.phase, 'posting');
  setLogin('team', 'second');
  await posting;
  assert.equal(S.phase, 'edit');
  assert.equal(S.curLogin, 'first');
  assert.equal(S.ownerLogins.team, 'first');
  assert.match(context.notice, /login/);
  assert.equal(writes.length, 1);
  setLogin('team', 'second');
  assert.equal(S.curLogin, 'second');
  assert.equal(S.card.what_changed[0], 'my explanation');
  assert.equal(writes.length, 1);
});

for (const login of ['first', 'second']) {
  test(`stale refresh as ${login} sends only that login’s reviewed comment`, async () => {
    const { S, goStale, setLogin, refreshCard, postBtns, post, writes } = studio();
    const card = { stale: true, comment_id: 901, body: 'first draft' };
    const row = { ...S.cur, card, pr: { ...S.cur.pr, card } };
    await goStale(row);
    if (login === 'second') setLogin('team', login);
    await refreshCard();
    assert.equal(S.curLogin, login);
    assert.equal(writes.length, 0);
    const action = postBtns(42);
    await post();
    assert.equal(writes.length, 1);
    assert.equal(writes[0].login, login);
    // A nonempty seen snapshot makes the CLI report deletion if this login has no card.
    const own = login === 'first';
    assert.deepEqual({ ...writes[0].seen }, own
      ? { comment_id: 901, body: 'first draft' }
      : { comment_id: null, body: '' });
    assert.match(action, own ? /Approve and update/ : /Approve and post to/);
    assert.equal(S.cur.pr.card, own ? card : null);
    assert.equal(row.pr.card, card);
  });
}

test('access for another login repaints the action even when the warning stays the same', async () => {
  const { context, loadAccess, S, writes } = studio();
  const access = logins => ({
    defaults: {}, logins: [{ login: 'first', active: true }, { login: 'second' }],
    repos: [{ owner_repo: 'team/sample', logins }],
  });
  context.access = access([]);
  await loadAccess(true);
  assert.match(context.buttons, /Check login/);
  context.access = access(['second']);
  await loadAccess(true);
  assert.match(context.buttons, /Choose login/);
  context.access = access([]);
  await loadAccess(true);
  assert.match(context.buttons, /Check login/);
  assert.equal(S.curLogin, 'first');
  assert.equal(S.card.what_changed[0], 'my explanation');
  assert.equal(writes.length, 0);
});
