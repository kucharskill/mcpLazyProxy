import {test} from 'node:test';
import assert from 'node:assert/strict';
import {spawn,spawnSync} from 'node:child_process';
import {createInterface} from 'node:readline';
import {createConnection} from 'node:net';
import {mkdir,readFile,mkdtemp,copyFile,rename,writeFile,access,readdir} from 'node:fs/promises';
import {resolve,join,basename,extname} from 'node:path';
import {tmpdir} from 'node:os';
import {setTimeout as delay} from 'node:timers/promises';

const binary=resolve(process.env.LAZY_BINARY||'target/debug/mcp-lazy-proxy.exe');
const fixture=resolve('tests/fixture.mjs');
await mkdir('.tmp/tests',{recursive:true});
const initParams={protocolVersion:'2025-11-25',capabilities:{roots:{listChanged:true}},clientInfo:{name:'tests',version:'1'}};
async function workspace(){return mkdtemp(resolve('.tmp/tests/run-'));}
async function records(dir){try{return (await readFile(join(dir,'events.jsonl'),'utf8')).trim().split('\n').filter(Boolean).map(JSON.parse);}catch{return [];}}
async function until(fn,message='condition',ms=5000){const end=Date.now()+ms;while(Date.now()<end){if(await fn())return;await delay(25);}throw Error('timeout: '+message);}
function alive(pid){try{process.kill(pid,0);return true;}catch{return false;}}
function connect(dir,{env={},extra=[],mode='server',executable=binary,cwd}={}){
  const child=spawn(executable,['--cache-dir',join(dir,'cache'),'--idle-ms','500','--discovery-idle-ms','120','--shutdown-ms','100',...extra,'--',process.execPath,fixture,join(dir,'events.jsonl'),mode],{env:{...process.env,MCP_LAZY_DIAGNOSTICS:'1',...env},windowsHide:true,cwd});
  let sequence=0,stderr='',messages=[],pending=new Map();
  child.stderr.on('data',data=>stderr+=data); child.on('error',()=>{});
  const send=m=>child.stdin.write(JSON.stringify({jsonrpc:'2.0',...m})+'\n');
  createInterface({input:child.stdout}).on('line',line=>{
    const m=JSON.parse(line); messages.push(m);
    if(m.method==='roots/list')send({id:m.id,result:{roots:[{uri:'file:///test'}]}});
    else if(pending.has(m.id)){pending.get(m.id)(m);pending.delete(m.id);}
  });
  function request(method,params={},id=++sequence,timeoutMs=5000){
    return new Promise((resolve,reject)=>{
      const timer=setTimeout(()=>{pending.delete(id);reject(Error(`timeout ${method}: ${stderr}`));},timeoutMs);
      pending.set(id,m=>{clearTimeout(timer);resolve(m);}); send({id,method,params});
    });
  }
  return {child,request,send,messages,get stderr(){return stderr;},
    async init(){const m=await request('initialize',initParams);assert.ok(m.result,JSON.stringify(m));send({method:'notifications/initialized'});return m.result;},
    async close(){child.stdin.end();await until(()=>child.exitCode!==null||child.signalCode!==null,'proxy exit');assert.equal(child.exitCode,0,stderr);},
  };
}
const call=(p,name,args={})=>p.request('tools/call',{name,arguments:args});
const grouped = ['--group', 'shared-fixture', '--idle-ms', '0'];
async function processStatus(p, args = {}) {
  const response = await call(p, 'mcp_process_status', args);
  assert.ok(response.result, JSON.stringify(response));
  const status = response.result.structuredContent;
  assert.deepEqual(JSON.parse(response.result.content[0].text), status);
  return status;
}

test('named group shares one backend and isolates IDs, progress and cancellation', async () => {
  const dir = await workspace();
  const members = Array.from({length: 3}, () => connect(dir, {extra: grouped}));
  try {
    await Promise.all(members.map(p => p.init()));
    const catalogs = await Promise.all(members.map(p => p.request('tools/list')));
    assert.ok(catalogs.every(m => m.result.tools[0].name === 'echo'));
    const statuses = await Promise.all(members.map(p => processStatus(p)));
    assert.equal(new Set(statuses.map(s => s.owner_pid)).size, 1);
    assert.ok(statuses.every(s => s.group_clients === 3));
    for (const [i, p] of members.entries()) {
      p.send({id: 'same-request', method: 'tools/call', params: {
        name: 'echo', arguments: {tag: String(i), delay: 500}, _meta: {progressToken: 'same-progress'},
      }});
    }
    await until(() => members.every(p => p.messages.some(m => m.method === 'notifications/progress')));
    members[1].send({method: 'notifications/cancelled', params: {requestId: 'same-request'}});
    const replies = members.map(p => () => p.messages.find(m => m.id === 'same-request'));
    await until(() => replies[0]() && replies[2]());
    assert.equal(replies[1](), undefined);
    const data = [0, 2].map(i => JSON.parse(replies[i]().result.content[0].text));
    assert.equal(data[0].pid, data[1].pid);
    assert.deepEqual(data.map(x => x.args.tag), ['0', '2']);
    for (const [i, p] of members.entries()) {
      const progress = p.messages.filter(m => m.method === 'notifications/progress');
      assert.deepEqual(progress.map(m => [m.params.progressToken, m.params.message]), [['same-progress', String(i)]]);
    }
    assert.equal((await records(dir)).filter(e => e.event === 'tools/call').length, 3);
  } finally { await Promise.all(members.map(p => p.close())); }
});

test('live followers re-elect after a hard owner exit without replaying in-flight work', async () => {
  const dir = await workspace();
  const a = connect(dir, {extra: grouped});
  const b = connect(dir, {extra: grouped});
  const c = connect(dir, {extra: grouped});
  const members = [a, b, c];
  try {
    await Promise.all(members.map(p => p.init()));
    const {owner_pid: ownerPid} = await processStatus(a);
    const owner = members.find(p => p.child.pid === ownerPid);
    const survivors = members.filter(p => p !== owner);
    const old = JSON.parse((await call(survivors[0], 'echo')).result.content[0].text).pid;
    const running = survivors[0].request('tools/call', {name:'echo', arguments:{delay:4000}}, 'in-flight');
    await until(async () => (await records(dir)).filter(e => e.event === 'tools/call' && e.pid === old).length === 2);
    owner.child.kill();
    assert.match((await running).error.message, /owner disconnected.*no automatic retry/);
    const results = await Promise.all(survivors.map(p => call(p, 'echo')));
    const pids = results.map(m => JSON.parse(m.result.content[0].text).pid);
    assert.equal(pids[0], pids[1]);
    assert.notEqual(pids[0], old);
    await until(() => !alive(old), 'old backend exit');
    const calls = (await records(dir)).filter(e => e.event === 'tools/call');
    assert.equal(calls.length, 4);
    assert.equal(calls.filter(e => e.pid === pids[0]).length, 2);
  } finally {
    await Promise.all(members.filter(p => p.child.exitCode === null && p.child.signalCode === null && !p.child.killed).map(p => p.close()));
  }
});

test('named groups isolate configurations and private replicas keep private backends', async () => {
  const dir = await workspace();
  const a = connect(dir, {extra: grouped, env:{LAZY_TEST_CONFIG:'one'}});
  const b = connect(dir, {extra: grouped, env:{LAZY_TEST_CONFIG:'two'}});
  const privateArgs = ['--idle-ms', '0'];
  const c = connect(dir, {extra: privateArgs});
  const d = connect(dir, {extra: privateArgs});
  const members = [a, b, c, d];
  try {
    await Promise.all(members.map(p => p.init()));
    const replies = await Promise.all(members.map(p => call(p, 'echo')));
    assert.equal(new Set(replies.map(m => JSON.parse(m.result.content[0].text).pid)).size, 4);
  } finally { await Promise.all(members.map(p => p.close())); }
});

test('named groups negotiate one legacy handshake for different client capabilities', async () => {
  const dir = await workspace();
  const options = {extra:grouped, mode:'slow-initialize'};
  const owner = connect(dir, options);
  const follower = connect(dir, options);
  try {
    const minimal = {...initParams, protocolVersion:'2025-06-18', capabilities:{elicitation:{}}};
    const extended = {...minimal, capabilities:{
      elicitation:{}, experimental:{'openai/form':{}},
      extensions:{'codex/connection-lease':{}, 'io.modelcontextprotocol/ui':{}},
    }};
    const first = owner.request('initialize', extended);
    await until(async () => (await records(dir)).some(e => e.event === 'initialize'));
    const second = follower.request('initialize', minimal);
    const [a,b] = await Promise.all([first,second]);
    assert.ok(a.result, JSON.stringify(a));
    assert.ok(b.result, JSON.stringify(b));
    assert.deepEqual(a.result,b.result);
    const incompatible = await follower.request('initialize', {...minimal, protocolVersion:'2025-11-25'});
    assert.equal(incompatible.error?.code,-32600);
    assert.deepEqual((await records(dir)).filter(e => e.event==='initialize').map(e => e.capabilities),[{}]);
  } finally { await Promise.all([owner.close(),follower.close()]); }
});

test('a changing Codex PATH shim does not split a named group', {skip: process.platform !== 'win32'}, async () => {
  const dir = await workspace();
  const codex = join(dir,'codex');
  const pathKey = Object.keys(process.env).find(key => key.toUpperCase() === 'PATH');
  const members = ['shim-one','shim-two'].map(shim => connect(dir, {extra:grouped, env:{
    CODEX_HOME:codex,
    [pathKey]:join(codex,'tmp','arg0-windows',shim) + ';' + process.env[pathKey],
  }}));
  try {
    await Promise.all(members.map(p => p.init()));
    const replies = await Promise.all(members.map(p => call(p, 'echo')));
    assert.equal(new Set(replies.map(m => JSON.parse(m.result.content[0].text).pid)).size, 1);
  } finally { await Promise.all(members.map(p => p.close())); }
});

test('modern discovery is restored after the shared owner closes its stdio', async () => {
  const dir = await workspace();
  const members = Array.from({length: 2}, () => connect(dir, {extra:grouped, mode:'modern'}));
  const params = {_meta:{'io.modelcontextprotocol/protocolVersion':'2026-07-28'}};
  try {
    const discovered = await Promise.all(members.map(p => p.request('server/discover', params)));
    assert.ok(discovered.every(m => m.result.supportedVersions.includes('2026-07-28')));
    const {owner_pid: ownerPid} = await processStatus(members[0]);
    const owner = members.find(p => p.child.pid === ownerPid);
    const follower = members.find(p => p !== owner);
    await owner.close();
    // Let the follower consume the owner EOF before submitting new work.
    await until(async () => {
      const reply = await follower.request('ping');
      return !!reply.result;
    });
    const reply = await follower.request('tools/call', {...params, name:'echo'});
    assert.ok(reply.result, JSON.stringify(reply));
    assert.equal((await processStatus(follower)).owner_pid, follower.child.pid);
  } finally {
    await Promise.all(members.filter(p => p.child.exitCode === null && p.child.signalCode === null).map(p => p.close()));
  }
});

test('closing the shared owner delivers in-flight follower replies before exit', async () => {
  const dir = await workspace();
  const options = {extra: grouped};
  const owner = connect(dir, options);
  let follower;
  try {
    await owner.init();
    follower = connect(dir, options);
    await follower.init();
    const data = 'x'.repeat(256 * 1024);
    const running = call(follower, 'echo', {delay: 1000, data});
    await until(async () => (await records(dir)).some(e => e.event === 'tools/call'));
    const closed = owner.close();
    await until(async () => (await follower.request('ping')).error?.message
      === 'MCP group owner is shutting down', 'owner stops accepting new requests');
    const reply = await running;
    assert.ok(reply.result, JSON.stringify(reply.error));
    assert.equal(JSON.parse(reply.result.content[0].text).args.data, data);
    await closed;
    assert.equal((await records(dir)).filter(e => e.event === 'tools/call').length, 1);
    await until(async () => !!(await follower.request('ping')).result, 'follower sees owner exit');
    assert.equal((await processStatus(follower)).owner_pid, follower.child.pid);
  } finally {
    if (owner.child.exitCode === null) await owner.close();
    if (follower && follower.child.exitCode === null) await follower.close();
  }
});

test('a slow or disconnected follower does not block the shared backend', async () => {
  const dir = await workspace();
  const owner = connect(dir, {extra:grouped});
  let follower;
  try {
    await owner.init();
    follower = connect(dir, {extra:grouped});
    await follower.init();
    const first = JSON.parse((await call(owner, 'echo')).result.content[0].text);
    follower.child.stdout.pause();
    follower.send({id:'large', method:'tools/call', params:{name:'echo',arguments:{data:'x'.repeat(2*1024*1024)}}});
    await until(async () => (await records(dir)).filter(e => e.event === 'tools/call').length === 2);
    const reply = JSON.parse((await call(owner, 'echo')).result.content[0].text);
    assert.equal(reply.pid, first.pid);
    follower.child.stdout.resume();
    await until(() => follower.messages.some(m => m.id === 'large'));
    follower.send({id:'unfinished', method:'tools/call', params:{name:'echo',arguments:{delay:4000}}});
    await until(async () => (await records(dir)).filter(e => e.event === 'tools/call').length === 4);
    await follower.close();
    await until(async () => (await records(dir)).some(e => e.event === 'notifications/cancelled'));
    assert.equal((await processStatus(owner)).group_clients, 1);
    assert.equal(JSON.parse((await call(owner, 'echo')).result.content[0].text).pid, first.pid);
  } finally {
    follower?.child.stdout.resume();
    if (follower && follower.child.exitCode === null) await follower.close();
    await owner.close();
  }
});

test('unavailable cache storage still allows a private backend', async () => {
  const dir = await workspace();
  await writeFile(join(dir,'cache'),'not a directory');
  const p = connect(dir);
  try {
    await p.init();
    assert.ok((await call(p, 'echo')).result);
  } finally { await p.close(); }
});

test('a private proxy rejects local IPC joins and still handles malformed stdio', {skip: process.platform !== 'win32'}, async () => {
  const dir = await workspace();
  const p = connect(dir, {env:{TEMP:dir,TMP:dir}});
  try {
    await p.init();
    const [lease] = await readdir(join(dir,'mcp-lazy-proxy-groups-v1'));
    const peer = createConnection('\\\\.\\pipe\\mcp-lazy-' + basename(lease,'.lock'));
    try {
      peer.setTimeout(3000, () => peer.destroy(new Error('IPC join timed out')));
      peer.on('connect', () => peer.write('""\n'));
      const answer = await createInterface({input:peer})[Symbol.asyncIterator]().next();
      assert.equal(JSON.parse(answer.value), false);
    } finally { peer.destroy(); }
    p.child.stdin.write('{incomplete-json}\n');
    const reply = await call(p, 'echo');
    assert.ok(reply.result);
    assert.ok(p.messages.some(m => m.id === null && m.error?.code === -32700));
  } finally { await p.close(); }
});

test('process status is advertised on the first catalog page and local when asleep', async () => {
  const dir = await workspace(), keeper = connect(dir);
  await keeper.request('ping');
  try { for (const warm of [false, true]) {
    const p = connect(dir);
    try {
      await p.init();
      const first = (await p.request('tools/list')).result;
      assert.deepEqual(first.tools.map(t => t.name), ['echo', 'mcp_process_status']);
      assert.equal(first.extra, 'original');
      assert.equal(first.nextCursor, 'next');
      assert.equal(first.tools[1].inputSchema.properties.keep_alive_sec.minimum, 0);
      assert.equal(first.tools[1].inputSchema.properties.sleep_in_sec.minimum, 0);
      const next = (await p.request('tools/list', {cursor: first.nextCursor})).result;
      assert.deepEqual(next.tools.map(t => t.name), ['echo']);
      const before = await records(dir);
      const status = await processStatus(p);
      assert.equal(status.state, 'sleeping');
      assert.equal(status.scope, 'process');
      assert.equal(status.owner_pid, p.child.pid);
      assert.equal(status.worker_count, 1);
      assert.equal(status.backend_pid, null);
      assert.equal(status.last_use, null);
      assert.equal(status.sleep_in_sec, null);
      assert.equal(status.idle_timeout_sec, 0.5);
      assert.match(basename(status.logFilePath), new RegExp('^' + p.child.pid + '_'));
      await access(status.logFilePath);
      const extension = await processStatus(p, {sleep_in_sec: 10});
      assert.equal(extension.state, 'sleeping');
      assert.equal(extension.logFilePath, undefined);
      assert.equal((await call(p, 'mcp_process_status', {keep_alive_sec: -1})).error.code, -32602);
      assert.equal((await call(p, 'mcp_process_status', {sleep_in_sec: 5, keep_alive_sec: 10})).error.code, -32602);
      assert.deepEqual(await records(dir), before);
      if (warm) assert.match(p.stderr, /cache hit tools\/list/);
    } finally { await p.close(); }
  } } finally { await keeper.close(); }
});

test('process status supplies a catalog for a server without the tools capability', async () => {
  const dir = await workspace();
  const p = connect(dir, {mode: 'no-tools'});
  try {
    assert.deepEqual((await p.init()).capabilities.tools, {});
    assert.deepEqual((await p.request('tools/list')).result.tools.map(t => t.name), ['mcp_process_status']);
    assert.ok(!(await records(dir)).some(r => r.event === 'tools/list'));
  } finally { await p.close(); }
});

test('process status extends an idle deadline and reads it without renewing it', async () => {
  const dir = await workspace();
  const p = connect(dir);
  try {
    await p.init();
    const backendPid = text(await call(p, 'echo')).pid;
    const extended = await processStatus(p, {keep_alive_sec: 2});
    assert.equal(extended.state, 'running');
    assert.equal(extended.sleep_in_sec, 2);
    await delay(750);
    assert.ok(alive(backendPid), 'past the configured 500 ms idle timeout');
    assert.equal((await processStatus(p, {keep_alive_sec: 1})).sleep_in_sec, 2);
    await until(async () => (await processStatus(p)).state === 'sleeping', 'extended deadline expires', 2300);
    assert.ok(!alive(backendPid));
  } finally { await p.close(); }
});

test('explicit sleep preserves outstanding requests and allows the next tool call to restart', async () => {
  const dir = await workspace();
  const p = connect(dir, {extra: ['--idle-ms', '0']});
  try {
    await p.init();
    const slow = call(p, 'echo', {delay: 550});
    const pending = await processStatus(p, {keep_alive_sec: 0});
    assert.equal(pending.state, 'sleep_pending');
    assert.equal(pending.busy, true);
    const backendPid = text(await slow).pid;
    await until(() => !alive(backendPid), 'backend stops after the pending response');
    const next = text(await call(p, 'echo'));
    assert.notEqual(next.pid, backendPid);
    assert.equal((await processStatus(p, {keep_alive_sec: 0})).state, 'sleeping');
    assert.ok(!alive(next.pid));
  } finally { await p.close(); }
});

test('process status sets an exact sleep countdown that live calls do not renew', async () => {
  const dir = await workspace();
  const p = connect(dir, {extra:['--idle-ms', '10800000']});
  try {
    await p.init();
    const backendPid = text(await call(p,'echo')).pid;
    assert.ok((await processStatus(p)).sleep_in_sec > 10000);
    assert.equal((await processStatus(p,{sleep_in_sec: 5})).sleep_in_sec, 5);
    assert.equal((await processStatus(p,{sleep_in_sec: 1})).sleep_in_sec, 1);
    assert.equal(text(await call(p,'echo')).pid, backendPid);
    await until(async () => (await processStatus(p)).state === 'sleeping', 'short sleep deadline', 2200);
    assert.ok(!alive(backendPid));
    const last = (await processStatus(p)).last_use;
    assert.equal(last.method, 'tools/call');
    assert.equal(last.tool, 'echo');
    assert.ok(last.unix_ms <= Date.now() && last.seconds_ago >= 0);
    await p.request('ping');
    await p.request('tools/list');
    assert.equal((await processStatus(p)).last_use.unix_ms, last.unix_ms);
  } finally { await p.close(); }
});

test('shared sleep countdown waits for work from another client even without automatic idle', async () => {
  const dir = await workspace();
  const a = connect(dir, {extra:grouped}), b = connect(dir, {extra:grouped});
  try {
    await Promise.all([a.init(),b.init()]);
    const backendPid = text(await call(a,'echo')).pid;
    const slow = call(a,'echo',{delay:1800});
    await until(async () => (await records(dir)).filter(e => e.event === 'tools/call').length === 2);
    const update = await processStatus(b,{sleep_in_sec:1});
    assert.equal(update.scope, 'group');
    assert.equal(update.group, 'shared-fixture');
    assert.equal(update.group_clients, 2);
    assert.equal(update.worker_count, 2);
    assert.equal(update.backend_pid, backendPid);
    assert.equal(update.automatic_idle, false);
    assert.equal(update.sleep_in_sec, 1);
    await until(async () => (await processStatus(a)).state === 'sleep_pending', 'group deadline reached');
    assert.ok(alive(backendPid));
    assert.equal(text(await slow).pid, backendPid);
    await until(async () => (await processStatus(b)).state === 'sleeping', 'group backend stops after reply');
    const [aStatus,bStatus] = await Promise.all([processStatus(a),processStatus(b)]);
    assert.equal(aStatus.owner_pid, bStatus.owner_pid);
    assert.equal(aStatus.last_use.tool, 'echo');
    assert.equal(aStatus.last_use.unix_ms, bStatus.last_use.unix_ms);
    assert.ok(!alive(backendPid));
  } finally { await Promise.all([a.close(),b.close()]); }
});

test('version is readable through a captured native process',()=>{
  const result=spawnSync(binary,['--version'],{encoding:'utf8',windowsHide:true});
  assert.equal(result.status,0,result.stderr);assert.equal(result.stderr,'');
  if(process.env.MCP_LAZY_RELEASE_VERSION)assert.equal(result.stdout.trim(),'mcp-lazy-proxy '+process.env.MCP_LAZY_RELEASE_VERSION);
  else assert.match(result.stdout.trim(),/^mcp-lazy-proxy \d+\.\d+\.\d+(?:-build\.\d+)?$/);
});
test('running image can be renamed and replaced; startup cleans only unused marked backups',{skip:process.platform!=='win32'},async()=>{
  const dir=await workspace(),installed=join(dir,'mcp-lazy-proxy.exe');
  const retired=join(dir,'mcp-lazy-proxy.old-0123456789abcdef0123456789abcdef.exe');
  const unrelated=join(dir,'mcp-lazy-proxy.old-user-file.exe');
  await copyFile(binary,installed);await writeFile(unrelated,'keep');
  const p=connect(dir,{executable:installed});let next;
  try{
    await p.request('ping');await rename(installed,retired);await copyFile(binary,installed);
    next=connect(dir,{executable:installed});await next.request('ping');await access(retired);assert.equal(next.stderr,'','locked-backup cleanup must be silent');
    await p.request('ping'); // Renaming/replacing the image has not interrupted the old session.
    await p.close();await next.close();next=null;
    next=connect(dir,{executable:installed});await next.request('ping');
    await assert.rejects(access(retired));await access(unrelated);
  }finally{
    if(p.child.exitCode===null&&p.child.signalCode===null)await p.close();
    if(next)await next.close();
  }
});
function text(m){assert.ok(m.result,JSON.stringify(m));return JSON.parse(m.result.content[0].text);}

test('ping never starts backend',async()=>{
  const dir=await workspace(),p=connect(dir);try{assert.deepEqual((await p.request('ping')).result,{});assert.equal((await records(dir)).length,0);}finally{await p.close();}
});
test('backend pings are answered locally without preventing idle shutdown',async()=>{
  const dir=await workspace(),p=connect(dir,{mode:'pinging'});
  try{await p.init();const pid=text(await call(p,'echo',{delay:120})).pid;await until(()=>!alive(pid));assert.ok(!p.messages.some(m=>m.method==='ping'));assert.ok((await records(dir)).some(m=>m.event==='response'&&m.id==='health'));}
  finally{await p.close();}
});
test('stateful backend can disable idle shutdown explicitly',async()=>{
  const dir=await workspace(),p=connect(dir,{extra:['--idle-ms','0']});
  try{await p.init();const first=text(await call(p,'echo'));await delay(700);assert.ok(alive(first.pid));assert.equal(text(await call(p,'echo')).pid,first.pid);}
  finally{await p.close();}
});
test('discovery-only backends stop immediately regardless of cache TTL and idle=0',async()=>{
  for(const ttl of ['0','600000']){
    const dir=await workspace(),p=connect(dir,{extra:['--idle-ms','0','--discovery-idle-ms','60000','--cache-ttl-ms',ttl]});
    const stopped=async()=>{
      const pids=(await records(dir)).filter(x=>x.event==='start').map(x=>x.pid);
      assert.ok(pids.length);await until(()=>pids.every(pid=>!alive(pid)),'discovery backend stops immediately',1500);
    };
    try{
      await p.init();await stopped();await p.request('tools/list');await stopped();
      const starts=(await records(dir)).filter(x=>x.event==='start').length;
      await p.request('tools/list');await stopped();
      assert.equal((await records(dir)).filter(x=>x.event==='start').length,starts+(ttl==='0'?1:0));
      const operational=text(await call(p,'echo'));
      await p.request('tools/list');await p.request('ping');await delay(250);
      assert.ok(alive(operational.pid),'discovery must not terminate an operational backend');
      assert.equal(text(await call(p,'echo')).pid,operational.pid);
    }finally{await p.close();}
  }
});
test('overlapping discovery and a real operation keep the backend alive',async()=>{
  const dir=await workspace(),p=connect(dir,{extra:['--idle-ms','0']});
  try{
    await p.init();
    const listing=p.request('tools/list',{});
    const operation=call(p,'echo',{delay:200});
    assert.ok((await listing).result.tools.length);
    const result=text(await operation);await delay(250);assert.ok(alive(result.pid));
    assert.equal(text(await call(p,'echo')).pid,result.pid);
  }finally{await p.close();}
});
test('discovery and pings cannot renew the idle deadline after a real response',async()=>{
  const dir=await workspace(),p=connect(dir,{extra:['--idle-ms','600','--discovery-idle-ms','5000']});
  try{
    await p.init();const result=text(await call(p,'echo'));await delay(350);
    await p.request('tools/list');await p.request('ping');
    assert.ok(alive(result.pid),'discovery must not immediately terminate an operational backend');
    await until(()=>!alive(result.pid),'original real-operation idle deadline',600);
  }finally{await p.close();}
});
test('background server callbacks protect pending work but do not renew client-operation idle',async()=>{
  const dir=await workspace(),p=connect(dir,{extra:['--idle-ms','800']});
  try{
    await p.init();const result=text(await call(p,'background_roots'));await delay(500);
    assert.ok((await records(dir)).some(m=>m.event==='response'&&m.id==='background-roots'));
    await until(()=>!alive(result.pid),'idle counted from the last real client response',650);
  }finally{await p.close();}
});
test('response timeout bounds a stuck request independently of idle and other replies',async()=>{
  const dir=await workspace(),p=connect(dir,{extra:['--idle-ms','80','--response-timeout-ms','600']});
  try{
    await p.init();const started=Date.now();
    const stuck=p.request('tools/call',{name:'echo',arguments:{delay:3000}},'stuck');
    const fast=text(await call(p,'echo'));await delay(250);
    assert.ok(alive(fast.pid),'active request protects against idle');
    text(await call(p,'echo')); // Completing another operation must not renew the stuck request's limit.
    const response=await stuck;
    assert.equal(response.id,'stuck');assert.equal(response.error.code,-32000);assert.match(response.error.message,/response timeout/);
    assert.ok(Date.now()-started>=550);assert.ok(Date.now()-started<2000);
    await until(()=>!alive(fast.pid),'timed-out backend exits');
    assert.notEqual(text(await call(p,'echo')).pid,fast.pid);
  }finally{await p.close();}
});
test('response timeout still works when automatic idle shutdown is disabled',async()=>{
  const dir=await workspace(),p=connect(dir,{extra:['--idle-ms','0','--response-timeout-ms','400']});
  try{
    await p.init();const response=await call(p,'echo',{delay:2000});
    assert.match(response.error.message,/response timeout/);text(await call(p,'echo'));
  }finally{await p.close();}
});
test('warm cache across replicas preserves all result fields and ignores agreed env noise',async()=>{
  const dir=await workspace();let p=connect(dir),init,list;
  const keeper=p;
  init=await p.init();list=(await p.request('tools/list')).result;
  p=connect(dir,{env:{PATH:process.env.PATH+';unused',INIT_CWD:'different',npm_config_test:'different',CODEX_TOOL_CALL_ID:'different'}});
  try{assert.deepEqual(await p.init(),init);assert.deepEqual((await p.request('tools/list',{},'new-id')).result,list);assert.equal((await records(dir)).filter(x=>x.event==='start').length,2);assert.match(p.stderr,/cache hit/);}
  finally{await p.close();await keeper.close();}
});
test('idle tree cleanup, handshake replay, concurrent replies, ping and discovery cannot shorten tool grace',async()=>{
  const dir=await workspace(),p=connect(dir);
  try{
    await p.init();await p.request('tools/list');
    await until(()=>p.stderr.includes('backend stopped'),'discovery idle');
    const first=text(await call(p,'tree'));
    await until(async()=> (await records(dir)).some(x=>x.mode==='grandchild'),'grandchild start');
    const slow=call(p,'echo',{delay:700});await delay(200);await p.request('tools/list');await p.request('ping');
    const fast=await call(p,'echo',{delay:10});assert.equal(text(fast).pid,first.pid);
    assert.equal(text(await slow).pid,first.pid);await delay(230);assert.ok(alive(first.pid));
    await until(()=>!alive(first.pid),'tool idle');
    const pids=(await records(dir)).filter(x=>x.event==='start').map(x=>x.pid);
    await until(()=>pids.every(pid=>!alive(pid)),'all idle descendants exit');
    const next=text(await call(p,'echo'));assert.notEqual(next.pid,first.pid);
    assert.equal((await records(dir)).filter(x=>x.event==='initialize').length,4);
  }finally{await p.close();}
});
test('server requests and cancellation IDs survive proxy routing',async()=>{
  const dir=await workspace(),p=connect(dir);
  try{
    await p.init();assert.deepEqual(text(await call(p,'roots')).roots,[{uri:'file:///test'}]);
    p.send({id:'cancel-me',method:'tools/call',params:{name:'echo',arguments:{delay:2000}}});
    await delay(80);p.send({method:'notifications/cancelled',params:{requestId:'cancel-me',reason:'test'}});
    await until(async()=> (await records(dir)).some(e=>e.event==='notifications/cancelled'));
    await delay(100);assert.ok(!p.messages.some(m=>m.id==='cancel-me'));
    assert.ok((await call(p,'echo')).result);
  }finally{await p.close();}
});
test('cache partitions pages and invalidates dynamic tools list',async()=>{
  const dir=await workspace();let p=connect(dir);
  try{await p.init();await p.request('tools/list');assert.equal((await p.request('tools/list',{cursor:'next'})).result.page,'next');text(await call(p,'changed'));}finally{await p.close();}
  p=connect(dir);try{await p.init();await p.request('tools/list');assert.equal((await records(dir)).filter(x=>x.event==='tools/list').length,3);}finally{await p.close();}
});
test('expired cache starts backend; changed backend env gets separate cache',async()=>{
  const dir=await workspace();let p=connect(dir,{extra:['--cache-ttl-ms','100']});try{await p.init();}finally{await p.close();}
  await delay(150);p=connect(dir,{extra:['--cache-ttl-ms','100']});try{await p.init();}finally{await p.close();}
  p=connect(dir,{env:{LAZY_TEST_CONFIG:'different'}});try{await p.init();}finally{await p.close();}
  assert.equal((await records(dir)).filter(x=>x.event==='start').length,3);
});
test('backend crash fails outstanding operation without retry, next operation can reconnect',async()=>{
  const dir=await workspace(),p=connect(dir);try{
    await p.init();const m=await call(p,'crash');assert.equal(m.error.code,-32000);
    assert.equal((await records(dir)).filter(x=>x.event==='tools/call').length,1);
    text(await call(p,'echo'));
  }finally{await p.close();}
});
test('hard killing proxy leaves no descendant processes on Windows',{skip:process.platform!=='win32'},async()=>{
  const dir=await workspace(),p=connect(dir);let pids=[];
  try{
    await p.init();text(await call(p,'tree'));await until(async()=> (await records(dir)).some(x=>x.mode==='grandchild'));
    pids=(await records(dir)).filter(x=>x.event==='start').map(x=>x.pid);p.child.kill('SIGKILL');
    await until(()=>pids.every(pid=>!alive(pid)),'job cleanup');
  }finally{if(p.child.exitCode===null&&p.child.signalCode===null)p.child.kill('SIGKILL');for(const pid of pids)if(alive(pid))process.kill(pid,'SIGKILL');}
});
test('modern discovery and tools cache preserve original discovery',{timeout:10000},async()=>{
  const dir=await workspace();let p=connect(dir,{mode:'modern'}),discovery;
  const params={_meta:{'io.modelcontextprotocol/protocolVersion':'2026-07-28'}};
  const keeper=p;
  discovery=(await p.request('server/discover',params)).result;await p.request('tools/list',params);
  p=connect(dir,{mode:'modern'});try{assert.deepEqual((await p.request('server/discover',params)).result,discovery);await p.request('tools/list',params);assert.equal((await records(dir)).filter(x=>x.event==='start').length,2);text(await call(p,'echo'));}finally{await p.close();await keeper.close();}
});
test('parent death shuts down proxy even when another process keeps stdin open',{skip:process.platform!=='win32'},async()=>{
  const dir=await workspace();let info,pids=[];
  const parent=spawn(process.execPath,[resolve('tests/parent.mjs'),binary,fixture,dir],{windowsHide:true});parent.stderr.resume();
  try{
    createInterface({input:parent.stdout}).on('line',line=>{info=JSON.parse(line);});
    await until(()=>info,'parent startup');await until(async()=> (await records(dir)).some(x=>x.mode==='grandchild'));
    pids=(await records(dir)).filter(x=>x.event==='start').map(x=>x.pid);
    assert.ok(alive(info.holder),'holder starts alive');
    parent.kill('SIGKILL');
    await until(()=>!alive(info.proxy)&&pids.every(pid=>!alive(pid)),'parent death cleanup');
    assert.ok(alive(info.holder),'holder kept stdin open');
  }finally{
    parent.kill('SIGKILL');for(const pid of [...pids,info?.proxy,info?.holder].filter(Boolean))if(alive(pid))process.kill(pid,'SIGKILL');
  }
});


test('diagnostic control targets one process and defers exit during a request',async()=>{
  const dir=await workspace(),root=join(dir,'cache','diagnostics');
  const p=connect(dir,{extra:['--idle-ms','0']}),other=connect(await workspace());
  try{
    await p.init();await other.request('ping');
    const entries=await readdir(root);assert.equal(entries.length,1);
    const inbox=join(root,entries[0]);
    const status=()=>readFile(join(inbox,'status.json'),'utf8').then(JSON.parse);
    assert.equal((await status()).pid,p.child.pid);
    const oldPid=text(await call(p,'echo')).pid;
    await writeFile(join(inbox,'command'),'stop-backend');
    await until(async()=> (await status()).state==='accepted');
    await until(()=>!alive(oldPid),'controlled backend exit');
    assert.notEqual(text(await call(p,'echo')).pid,oldPid);
    const response=call(p,'echo',{delay:1800});await delay(100);
    await writeFile(join(inbox,'command'),'exit');
    await until(async()=> (await status()).state==='pending');
    assert.equal(p.child.exitCode,null);assert.ok((await response).result);
    await until(()=>p.child.exitCode!==null,'diagnostic exit');assert.equal(p.child.exitCode,0);
    assert.deepEqual((await other.request('ping')).result,{});
    await until(async()=> (await readdir(root)).length===0,'diagnostic files cleaned');
  }finally{if(p.child.exitCode===null)await p.close();await other.close();}
});

test('diagnostic fail closes transport with a nonzero exit code',async()=>{
  const dir=await workspace(),root=join(dir,'cache','diagnostics'),p=connect(dir);
  try{
    await p.request('ping');const [entry]=await readdir(root);
    await writeFile(join(root,entry,'command'),'fail');
    await until(()=>p.child.exitCode!==null,'diagnostic failure');assert.equal(p.child.exitCode,1);
  }finally{if(p.child.exitCode===null)await p.close();}
});


test('diagnostic bridge injects JSON, captures both peers and resumes held client traffic',async()=>{
  const dir=await workspace(),p=connect(dir,{extra:['--idle-ms','0']});
  try{
    await p.request('ping');const root=join(dir,'cache','diagnostics');const [entry]=await readdir(root);const inbox=join(root,entry);
    const command=async request=>{await writeFile(join(inbox,'command'),JSON.stringify(request));await until(async()=>{try{await access(join(inbox,'command'));return false}catch{return true}},'command consumed');};
    const events=async()=>{try{return (await readFile(join(inbox,'events.jsonl'),'utf8')).trim().split('\n').filter(Boolean).map(JSON.parse)}catch{return []}};
    await command({op:'observe'});
    await command({op:'sendToClient',message:{jsonrpc:'2.0',id:'test-id',method:'roots/list'}});
    await until(async()=> (await events()).some(e=>e.direction==='client-in'&&e.message.result?.roots),'client response captured');
    assert.equal((await records(dir)).length,0,'diagnostic client reply must not start a backend');
    await command({op:'hold',direction:'client-in'});
    let answered=false;const ping=p.request('ping').then(m=>{answered=true;return m});await delay(150);assert.equal(answered,false);
    await command({op:'resume'});assert.deepEqual((await ping).result,{});
    await p.init();await call(p,'echo');
    await command({op:'hold',direction:'backend-in'});
    let backendAnswered=false;const echo=call(p,'echo').then(m=>{backendAnswered=true;return m});
    await delay(150);assert.equal(backendAnswered,false);
    await command({op:'resume'});assert.ok((await echo).result);
    await command({op:'sendToBackend',message:{jsonrpc:'2.0',id:123,method:'ping'}});
    await until(async()=> (await events()).some(e=>e.direction==='backend-in'&&String(e.message.id).startsWith('lazy-diagnostic-')),'backend reply captured');
    assert.ok(!p.messages.some(m=>String(m.id).startsWith('lazy-diagnostic-')&&!m.method),'diagnostic backend replies stay out of client transport');
    await command({op:'sendToClient',message:{jsonrpc:'2.0',method:'notifications/message',params:{level:'info',data:'diagnostic-test'}}});
    await until(()=>p.messages.some(m=>m.params?.data==='diagnostic-test'));
  }finally{await p.close();}
});


test('disabled diagnostics leaves no control directory and normal MCP still works',async()=>{
  const dir=await workspace(),p=connect(dir,{env:{MCP_LAZY_DIAGNOSTICS:'0'}});
  try{assert.deepEqual((await p.request('ping')).result,{});await assert.rejects(access(join(dir,'cache','diagnostics')));}
  finally{await p.close();}
});


test('adjacent debug toggles diagnostics without changing client arguments',async()=>{
  const dir=await workspace(),installed=join(dir,'renamed-test-proxy.exe');await copyFile(binary,installed);
  for(const enabled of [false,true]){
    await writeFile(installed.replace(/\.exe$/,'.json'),JSON.stringify({debug:enabled}));
    const p=connect(dir,{executable:installed,env:{MCP_LAZY_DIAGNOSTICS:undefined}});
    try{
      assert.deepEqual((await p.request('ping')).result,{});
      if(enabled)assert.equal((await readdir(join(dir,'cache','diagnostics'))).length,1);
      else await assert.rejects(access(join(dir,'cache','diagnostics')));
    }finally{await p.close();}
  }
});


test('append-only process log contains startup env, wire directions, idle shutdown and exit',async()=>{
  const dir=await workspace(),marker='startup-env-probe',p=connect(dir,{mode:'logging',env:{LAZY_LOG_TEST:marker,MCP_LAZY_DIAGNOSTICS:'0'}});
  const proxyPid=p.child.pid,logRoot=join(tmpdir(),basename(binary,extname(binary)));
  const entries=async()=>{const [name]=(await readdir(logRoot)).filter(n=>n.startsWith(proxyPid+'_')).sort().reverse();if(!name)return [];return (await readFile(join(logRoot,name),'utf8')).trim().split('\n').map(JSON.parse)};
  try{await p.init();await call(p,'echo');await until(async()=> (await entries()).some(e=>e.kind==='backend_stopped'&&e.data.reason==='idle_timeout'),'idle shutdown logged');}
  finally{await p.close();}
  const [name]=(await readdir(logRoot)).filter(n=>n.startsWith(proxyPid+'_')).sort().reverse();assert.match(name,new RegExp('^'+proxyPid+'_\\d{14}\\.jsonl$'));
  const log=await entries();assert.equal(log[0].kind,'proxy_started');assert.equal(log[0].data.environment.LAZY_LOG_TEST,marker);assert.ok(log[0].data.arguments.includes(fixture));assert.equal(log.at(-1).kind,'proxy_exited');
  const directions=new Set(log.filter(e=>e.kind==='stdio').map(e=>e.data.direction));
  for(const direction of ['client-to-proxy','proxy-to-client','backend-to-proxy','proxy-to-backend'])assert.ok(directions.has(direction),direction);
  assert.ok(log.some(e=>e.kind==='idle_deadline_changed'));
  assert.ok(log.some(e=>e.kind==='backend_stderr'&&e.data.line.startsWith('fixture diagnostic')));
  assert.ok(log.some(e=>e.kind==='backend_stderr'&&e.data.line.includes('\ufffd')));
});


test('unwritable log directory leaves MCP available',async()=>{
  const dir=await workspace();await writeFile(join(dir,basename(binary,extname(binary))),'blocked');
  const p=connect(dir,{env:{TEMP:dir,TMP:dir}});
  try{assert.deepEqual((await p.request('ping')).result,{});}finally{await p.close();}
});

test('first instance refreshes metadata after the final owner exits or crashes', async () => {
  const dir=await workspace();
  for (const crash of [false,true]) {
    const first=connect(dir);
    await first.init();
    await first.request('tools/list');
    assert.match(first.stderr,/cache miss initialize/);
    assert.match(first.stderr,/cache miss tools\/list/);
    const second=connect(dir);
    try {
      await second.init();await second.request('tools/list');
      assert.match(second.stderr,/cache hit initialize/);
      assert.match(second.stderr,/cache hit tools\/list/);
      await first.close();
      const third=connect(dir);
      try {await third.init();assert.match(third.stderr,/cache hit initialize/);}finally{await third.close();}
    } finally {
      if(crash){second.child.kill('SIGKILL');await until(()=>second.child.exitCode!==null||second.child.signalCode!==null);}
      else await second.close();
    }
  }
  const fresh=connect(dir);
  try {await fresh.init();assert.match(fresh.stderr,/cache miss initialize/);}finally{await fresh.close();}
});

test('legacy fallback after slow discovery uses a fresh backend',async()=>{
  const dir=await workspace(),p=connect(dir,{mode:'slow-discovery'});
  try {
    const discovery=p.request('server/discover',{});
    await until(async()=> (await records(dir)).some(e=>e.event==='server/discover'));
    await p.init();
    assert.match((await discovery).error.message,/superseded/);
    assert.ok((await p.request('tools/list')).result.tools.length);
    const events=await records(dir);
    const discoveryPid=events.find(e=>e.event==='server/discover').pid;
    const initPid=events.find(e=>e.event==='initialize').pid;
    assert.notEqual(discoveryPid,initPid);
    assert.ok(!events.some(e=>e.event==='initialize' && e.pid===discoveryPid));
  } finally {await p.close();}
});

test('stuck discovery stops after the startup timeout instead of the one-hour response timeout',{timeout:135000},async()=>{
  const dir=await workspace(),p=connect(dir,{mode:'stuck-discovery'});
  try {
    const started=Date.now();
    const reply=await p.request('server/discover',{},'stuck',130000);
    assert.match(reply.error.message,/initialization timed out/);
    assert.ok(Date.now()-started>=119000);
    await until(async()=> (await records(dir)).every(e=>e.event!=='start'||!alive(e.pid)),'discovery backend exits');
  } finally {await p.close();}
});


test('cold replicas share discovery while ping stays responsive',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'delayed-discovery'});let b;
  try {
    const first=a.request('server/discover');
    await until(async()=> (await records(dir)).some(e=>e.event==='server/discover'));
    b=connect(dir,{mode:'delayed-discovery'});
    const second=b.request('server/discover');
    await delay(150);
    assert.deepEqual((await b.request('ping')).result,{});
    assert.deepEqual((await second).result,(await first).result);
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,1);
  }finally{await a.close();if(b)await b.close();}
});

test('a crashed cache owner releases discovery to a waiting replica',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'delayed-discovery'});let b;
  try {
    a.send({id:'owner',method:'server/discover',params:{}});
    await until(async()=> (await records(dir)).some(e=>e.event==='server/discover'));
    b=connect(dir,{mode:'delayed-discovery'});
    const reply=b.request('server/discover');await delay(150);
    a.child.kill('SIGKILL');
    assert.ok((await reply).result);
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,2);
  }finally{if(a.child.signalCode===null)await a.close();if(b)await b.close();}
});

test('cache wait can be cancelled without starting another backend',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'delayed-discovery'});let b;
  try {
    const first=a.request('server/discover');
    await until(async()=> (await records(dir)).some(e=>e.event==='server/discover'));
    b=connect(dir,{mode:'delayed-discovery'});
    b.send({id:'cancel-wait',method:'server/discover',params:{}});await delay(150);
    b.send({method:'notifications/cancelled',params:{requestId:'cancel-wait'}});
    await first;await delay(100);assert.ok(!b.messages.some(m=>m.id==='cancel-wait'));
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,1);
  }finally{await a.close();if(b)await b.close();}
});

test('different metadata keys do not wait for each other',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'delayed-discovery'}),b=connect(dir,{mode:'delayed-discovery'});
  try {
    await Promise.all([a.request('server/discover',{variant:1}),b.request('server/discover',{variant:2})]);
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,2);
  }finally{await a.close();await b.close();}
});

test('cache waiting falls back after thirty seconds without stealing the owner lock',{timeout:65000},async()=>{
  const dir=await workspace(),options={mode:'delayed-discovery',env:{FIXTURE_DISCOVERY_DELAY:'31000'}},a=connect(dir,options);let b;
  try {
    const first=a.request('server/discover',{},'owner',40000);
    await until(async()=> (await records(dir)).some(e=>e.event==='server/discover'));
    b=connect(dir,options);const started=Date.now();
    const second=b.request('server/discover',{},'waiter',63000);
    await until(async()=> (await records(dir)).filter(e=>e.event==='start').length===2,'bounded cache wait',32000);
    assert.ok(Date.now()-started>=29500);
    assert.deepEqual((await b.request('ping')).result,{});
    assert.ok((await first).result);assert.ok((await second).result);
  }finally{await a.close();if(b)await b.close();}
});


test('legacy fallback cancels queued discovery without replaying it later',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'delayed-discovery'});let b;
  try {
    const first=a.request('server/discover');
    await until(async()=> (await records(dir)).some(e=>e.event==='server/discover'));
    b=connect(dir,{mode:'delayed-discovery'});
    const discovery=b.request('server/discover');await delay(150);
    assert.ok((await b.init()).capabilities);
    assert.match((await discovery).error.message,/superseded/);
    await first;await delay(150);
    assert.equal((await records(dir)).filter(e=>e.event==='server/discover').length,1);
  }finally{await a.close();if(b)await b.close();}
});

test('stdin EOF stops a cache waiter promptly without spawning its backend',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'delayed-discovery'});let b;
  try {
    const first=a.request('server/discover');
    await until(async()=> (await records(dir)).some(e=>e.event==='server/discover'));
    b=connect(dir,{mode:'delayed-discovery'});
    b.send({id:'waiting',method:'server/discover',params:{}});await delay(150);
    await b.close();b=null;
    await first;
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,1);
  }finally{await a.close();if(b)await b.close();}
});


test('resource catalogs preserve full results and pages in shared cache',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'modern'});let b;
  try {
    await a.request('server/discover');
    const expected=[];
    for(const method of ['resources/list','resources/templates/list'])for(const params of [{},{cursor:'page-2'}]){
      const response=await a.request(method,params);assert.ok(response.result);
      assert.deepEqual(response.result._meta,{ttlMs:0,opaque:['original']});
      expected.push({method,params,result:response.result});
    }
    await until(async()=> (await records(dir)).every(e=>e.event!=='start'||!alive(e.pid)));
    const starts=(await records(dir)).filter(e=>e.event==='start').length;
    b=connect(dir,{mode:'modern'});await b.request('server/discover');
    for(const x of expected)assert.deepEqual((await b.request(x.method,x.params)).result,x.result);
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,starts);
  }finally{await a.close();if(b)await b.close();}
});

test('resource list changes invalidate both catalogs across replicas',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'modern'});let b;
  try {
    await a.request('server/discover');
    for(const method of ['resources/list','resources/templates/list'])assert.ok((await a.request(method)).result);
    b=connect(dir,{mode:'modern'});await b.request('server/discover');
    await call(a,'resources_changed');
    const starts=(await records(dir)).filter(e=>e.event==='start').length;
    for(const method of ['resources/list','resources/templates/list'])assert.ok((await b.request(method)).result);
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,starts+2);
    assert.ok(b.messages.every(m=>!m.result?.tools),'resource catalogs do not gain proxy tools');
  }finally{await a.close();if(b)await b.close();}
});

test('cold replicas coalesce each resource catalog request',async()=>{
  for(const method of ['resources/list','resources/templates/list']){
    const dir=await workspace(),a=connect(dir,{mode:'delayed-resources'});let b;
    try {
      const first=a.request(method);
      await until(async()=> (await records(dir)).some(e=>e.event===method));
      b=connect(dir,{mode:'delayed-resources'});
      assert.deepEqual((await b.request(method)).result,(await first).result);
      assert.equal((await records(dir)).filter(e=>e.event==='start').length,1);
    }finally{await a.close();if(b)await b.close();}
  }
});

test('resource reads stay live and resource errors are not cached',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'modern'});let b;
  try {
    await a.request('server/discover');await a.request('resources/list');
    b=connect(dir,{mode:'modern'});await b.request('server/discover');
    const first=await a.request('resources/read',{uri:'file:///fixture'});
    const second=await b.request('resources/read',{uri:'file:///fixture'});
    assert.notEqual(first.result.contents[0].text,second.result.contents[0].text);
  }finally{await a.close();if(b)await b.close();}
  const errors=await workspace(),p=connect(errors,{mode:'no-resources'});
  try {
    for(let i=0;i<2;i++){
      assert.equal((await p.request('resources/list')).error.code,-32601);
      await until(async()=> (await records(errors)).every(e=>e.event!=='start'||!alive(e.pid)));
    }
    assert.equal((await records(errors)).filter(e=>e.event==='start').length,2);
  }finally{await p.close();}
});


test('project-dependent resource catalogs stay partitioned by working directory',async()=>{
  const dir=await workspace(),left=join(dir,'left'),right=join(dir,'right');
  await mkdir(left);await mkdir(right);
  const a=connect(dir,{mode:'cwd-resources',cwd:left}),b=connect(dir,{mode:'cwd-resources',cwd:right});let same;
  try {
    const first=(await a.request('resources/list')).result;
    same=connect(dir,{mode:'cwd-resources',cwd:left});
    assert.deepEqual((await same.request('resources/list')).result,first);
    const other=(await b.request('resources/list')).result;
    assert.notEqual(first.resources[0].name,other.resources[0].name);
    assert.equal(first.resources[0].name,left);assert.equal(other.resources[0].name,right);
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,2);
  }finally{await a.close();await b.close();if(same)await same.close();}
});


test('client root changes invalidate cached resource catalogs without waking a backend',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'modern'});let b;
  try {
    await a.request('server/discover');
    for(const method of ['resources/list','resources/templates/list'])assert.ok((await a.request(method)).result);
    b=connect(dir,{mode:'modern'});await b.request('server/discover');
    const starts=(await records(dir)).filter(e=>e.event==='start').length;
    b.send({method:'notifications/roots/list_changed'});await b.request('ping');
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,starts);
    for(const method of ['resources/list','resources/templates/list'])assert.ok((await b.request(method)).result);
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,starts+2);
  }finally{await a.close();if(b)await b.close();}
});


test('silent cancellation cannot timeout and kill a different active operation',async()=>{
  const dir=await workspace(),p=connect(dir,{mode:'silent-cancel',extra:['--response-timeout-ms','700','--idle-ms','0']});
  try {
    await p.init();
    const before=text(await call(p,'echo')).pid;
    p.send({id:'abandoned',method:'tools/call',params:{name:'echo',arguments:{delay:2000}}});
    await until(async()=> (await records(dir)).filter(e=>e.event==='tools/call').length>=2);
    p.send({method:'notifications/cancelled',params:{requestId:'abandoned'}});
    await delay(350);
    const active=call(p,'echo',{delay:500});
    const response=await active;
    assert.ok(response.result,JSON.stringify(response));assert.equal(text(response).pid,before);
    assert.ok(!p.messages.some(m=>m.id==='abandoned'));
    assert.equal(text(await call(p,'echo')).pid,before);
  }finally{await p.close();}
});

test('cancelled cold metadata releases the shared fill lock for another replica',async()=>{
  const dir=await workspace(),a=connect(dir,{mode:'delayed-discovery'});let b;
  try {
    a.send({id:'abandoned',method:'server/discover',params:{}});
    await until(async()=> (await records(dir)).some(e=>e.event==='server/discover'));
    b=connect(dir,{mode:'delayed-discovery'});const reply=b.request('server/discover');await delay(100);
    a.send({method:'notifications/cancelled',params:{requestId:'abandoned'}});
    assert.ok((await reply).result);
    assert.ok(!a.messages.some(m=>m.id==='abandoned'));
    assert.equal((await records(dir)).filter(e=>e.event==='start').length,2);
  }finally{await a.close();if(b)await b.close();}
});

test('late replies and repeated cancellation cannot affect a reused client request ID',async()=>{
  const dir=await workspace(),p=connect(dir,{mode:'late-cancel',extra:['--idle-ms','0']});
  try {
    await p.init();p.send({id:'reuse',method:'tools/call',params:{name:'echo',arguments:{delay:250}}});
    await until(async()=> (await records(dir)).some(e=>e.event==='tools/call'));
    p.send({method:'notifications/cancelled',params:{requestId:'reuse'}});
    p.send({method:'notifications/cancelled',params:{requestId:'reuse'}});
    const fresh=await p.request('tools/call',{name:'echo',arguments:{delay:450}},'reuse');
    assert.ok(fresh.result);assert.equal(text(fresh).args.delay,450);
    assert.equal(p.messages.filter(m=>m.id==='reuse').length,1);
  }finally{await p.close();}
});


test('cancelling a request queued behind replay leaves the handshake and other requests intact',async()=>{
  const dir=await workspace(),p=connect(dir,{mode:'slow-initialize'});
  try {
    await p.init();await until(async()=> (await records(dir)).every(e=>e.event!=='start'||!alive(e.pid)));
    p.send({id:'queued-cancel',method:'tools/call',params:{name:'echo'}});
    await until(async()=> (await records(dir)).filter(e=>e.event==='initialize').length===2);
    p.send({method:'notifications/cancelled',params:{requestId:'queued-cancel'}});
    assert.ok((await call(p,'echo')).result);
    assert.ok(!p.messages.some(m=>m.id==='queued-cancel'));
    assert.equal((await records(dir)).filter(e=>e.event==='tools/call').length,1);
  }finally{await p.close();}
});
