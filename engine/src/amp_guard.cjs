// Translate the Amp CLI's per-tool delegate into one-use ACP permissions.
// Only the bridge and its children see these settings. No changes to the user's CLI.
const fs = require('node:fs');
const net = require('node:net');
const path = require('node:path');
const {spawn, spawnSync} = require('node:child_process');
const {createInterface} = require('node:readline');
const {randomUUID} = require('node:crypto');
const [bridge, dir] = process.argv.slice(1);
const socket = path.join(dir, 'ask');
const delegate = path.join(dir, 'delegate');
const settings = path.join(dir, 'settings.json');
fs.writeFileSync(delegate, `#!/usr/bin/env node
process.exitCode = 2;
if (process.env.STAVELL_PREFLIGHT === '1') process.exit(2);
const client = require('node:net').connect(require('node:path').join(__dirname,'ask'));
const args = JSON.parse(require('node:fs').readFileSync(0,'utf8'));
client.on('connect', () => client.end(JSON.stringify({tool:process.env.AGENT_TOOL_NAME,args})));
client.on('error', () => process.exit(2));
let answer = '';
client.on('data', chunk => answer += chunk);
client.on('end', () => process.exit(answer === 'allow' ? 0 : 2));
`, {mode:0o700});
fs.writeFileSync(settings, JSON.stringify({'amp.permissions':[{action:'delegate',tool:'*',to:delegate}]}), {mode:0o600});
const env = {...process.env, AMP_SETTINGS_FILE:settings, AMP_ACP_TRANSPORT:'cli', AMP_CLI_PATH:'amp'};
delete env.STAVELL_PREFLIGHT;
const pending = new Map();
let turn, cancelling;
function clear() {
  turn = null;
  for (const conn of pending.values()) conn.end('reject');
  pending.clear();
}
function check() {
  // A workspace permission policy can take precedence over the user settings.
  for (let p = process.cwd(); ; p = path.dirname(p)) {
    if (fs.existsSync(path.join(p,'.amp','settings.json'))) return false;
    if (path.dirname(p) === p) break;
  }
  const test = spawnSync('amp',['permissions','test','Bash','--json'],{env:{...env, STAVELL_PREFLIGHT:'1'},timeout:5000,encoding:'utf8'});
  try {
    const result = JSON.parse(test.stdout);
    return result.action === 'reject' && result.matchedEntry?.to === delegate && !result.error;
  } catch { return false; }
}
function send(stream, message) { stream.write(JSON.stringify(message)+'\n'); }
const server = net.createServer({allowHalfOpen:true}, conn => {
  const current = turn;
  let buf = '';
  conn.on('error', () => conn.destroy());
  conn.on('data', chunk => { buf += chunk; if (buf.length > 1024*1024) conn.destroy(); });
  conn.setEncoding('utf8');
  conn.on('end', () => {
    if (!current || current !== turn) return conn.end('reject');
    let request;
    try { request = JSON.parse(buf); } catch { return conn.end('reject'); }
    if (!request.tool || !request.args) return conn.end('reject');
    const id = 'amp-'+randomUUID();
    pending.set(id,conn);
    send(process.stdout,{jsonrpc:'2.0',id,method:'session/request_permission',params:{
      sessionId:current.params.sessionId,
      toolCall:{toolCallId:id,title:request.tool,name:request.tool,rawInput:request.args},
      options:[{optionId:'yes',kind:'allow_once',name:'Allow'},{optionId:'no',kind:'reject_once',name:'Deny'}]
    }});
  });
});
server.listen(socket, () => {
  const child = spawn(bridge,[],{env,stdio:['pipe','pipe','inherit']});
  child.on('close', code => process.exit(code ?? 1));
  createInterface({input:process.stdin}).on('line', line => {
    const msg = JSON.parse(line);
    if (!msg.method && pending.has(msg.id)) {
      const answer = msg.result?.outcome;
      pending.get(msg.id).end(answer?.outcome==='selected' && answer.optionId==='yes' ? 'allow' : 'reject');
      pending.delete(msg.id);
      return;
    }
    if (msg.method === 'session/cancel' && turn) { cancelling = turn.id; clear(); }
    if (msg.method === 'session/prompt') {
      if (turn || !check()) return send(process.stdout,{jsonrpc:'2.0',id:msg.id,error:{code:-32603,message:'Amp cannot confirm permission delegation. Check workspace settings and CLI support.'}});
      turn = msg;
    }
    send(child.stdin,msg);
  }).on('close', () => { clear(); child.stdin.end(); });
  createInterface({input:child.stdout}).on('line', line => {
    const msg = JSON.parse(line);
    if (cancelling !== undefined && msg.id === cancelling && !msg.method) {
      if (msg.result) msg.result.stopReason = 'cancelled';
      cancelling = undefined;
    }
    if (turn && !msg.method && msg.id === turn.id) clear();
    send(process.stdout,msg);
  });
});
