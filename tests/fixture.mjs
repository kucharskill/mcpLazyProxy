import { appendFileSync } from 'node:fs';
import { spawn } from 'node:child_process';
import { createInterface } from 'node:readline';
const [log, mode] = process.argv.slice(2);
const record = (event, data={}) => appendFileSync(log, JSON.stringify({event,pid:process.pid,...data})+'\n');
record('start', {mode});
if(mode==='grandchild') { setInterval(()=>{},1000); }
else if(mode==='child') {
  spawn(process.execPath,[import.meta.filename,log,'grandchild'],{stdio:'ignore',windowsHide:true,detached:true});
  setInterval(()=>{},1000);
} else {
  const out = m => process.stdout.write(JSON.stringify({jsonrpc:'2.0',...m})+'\n');
  let initialized=false, modernSelected=false, calls=new Map(), rootsCall;
  const rl=createInterface({input:process.stdin});
  rl.on('line',line=>{
    const m=JSON.parse(line);
    record(m.method||'response', m.method==='initialize'
      ? {id:m.id, capabilities:m.params.capabilities}
      : {id:m.id});
    if(mode==='logging'&&m.method==='initialize')process.stderr.write(Buffer.from([255,10]));
    if(mode==='logging')process.stderr.write('fixture diagnostic '+(m.method||'response')+'\n');
    if(m.method==='initialize') {
      if(mode==='slow-discovery' && modernSelected) {out({id:m.id,error:{code:-32600,message:'connection is serving modern protocol; initialize not accepted'}});return;}
      const reply={id:m.id,result:{protocolVersion:m.params.protocolVersion, capabilities:mode==='no-tools'?{}:{tools:{listChanged:true}},serverInfo:{name:'fixture',version:'1'},_meta:{ttlMs:0,opaque:[1,2]}}};
      if(mode==='slow-initialize')setTimeout(()=>out(reply),300);else out(reply);
    } else if(m.method==='server/discover') {
      if(mode==='stuck-discovery')return;
      if(mode==='delayed-discovery'){setTimeout(()=>out({id:m.id,result:{supportedVersions:['2026-07-28'],capabilities:{tools:{}}}}),Number(process.env.FIXTURE_DISCOVERY_DELAY||1000));return;}
      if(mode==='slow-discovery'){modernSelected=true;setTimeout(()=>out({id:m.id,result:{supportedVersions:['2026-07-28'],capabilities:{tools:{}}}}),400);return;}
      out({id:m.id,result:{supportedVersions:['2026-07-28'],capabilities:{tools:{listChanged:true}},extra:{preserve:true}}});
    } else if(m.method==='notifications/initialized') {
      initialized=true;
      if(mode==='pinging')setInterval(()=>out({id:'health',method:'ping'}),30);
    }
    else if(m.method==='tools/list') {
      out({id:m.id,result:{tools:[{name:'echo',inputSchema:{type:'object',properties:{session_id:{type:'string'}}}}],_meta:{ttlMs:0},extra:'original',...(m.params?.cursor?{page:m.params.cursor}:{nextCursor:'next'})}});
    } else if(m.method==='resources/list'||m.method==='resources/templates/list') {
      if(mode==='no-resources'){out({id:m.id,error:{code:-32601,message:'unknown resources method'}});return;}
      const field=m.method==='resources/list'?'resources':'resourceTemplates';
      const item=field==='resources'?{uri:'file:///fixture',name:mode==='cwd-resources'?process.cwd():'resource'}:{uriTemplate:'file:///fixture/{name}',name:'template'};
      const result={[field]:[item],_meta:{ttlMs:0,opaque:['original']},extra:{preserve:true},...(m.params?.cursor?{page:m.params.cursor}:{nextCursor:'next'})};
      if(mode==='delayed-resources')setTimeout(()=>out({id:m.id,result}),400);else out({id:m.id,result});
    } else if(m.method==='resources/read') {
      out({id:m.id,result:{contents:[{uri:m.params.uri,text:String(process.pid)}]}});
    } else if(m.method==='notifications/cancelled') {
      if(mode==='late-cancel')return;
      const timer=calls.get(m.params.requestId); clearTimeout(timer); calls.delete(m.params.requestId);
      if(mode!=='silent-cancel')out({id:m.params.requestId,error:{code:-32800,message:'cancelled'}});
    } else if(m.method==='tools/call') {
      const {name,arguments:a={}}=m.params;
      if(mode!=='modern' && !initialized) { out({id:m.id,error:{code:-32000,message:'missing initialized'}}); return; }
      if(name==='crash') { process.exit(9); }
      if(name==='tree') spawn(process.execPath,[import.meta.filename,log,'child'],{stdio:'ignore',windowsHide:true,detached:true});
      if(name==='roots') { rootsCall=m.id; out({id:7,method:'roots/list',params:{}}); return; }
      if(name==='background_roots')setTimeout(()=>out({id:'background-roots',method:'roots/list',params:{}}),400);
      if(name==='changed') out({method:'notifications/tools/list_changed'});
      if(name==='resources_changed') out({method:'notifications/resources/list_changed'});
      if (m.params._meta?.progressToken !== undefined) {
        out({method:'notifications/progress',params:{progressToken:m.params._meta.progressToken,progress:1,message:a.tag}});
      }
      const timer=setTimeout(()=>{ calls.delete(m.id); out({id:m.id,result:{content:[{type:'text',text:JSON.stringify({name,pid:process.pid,args:a})}],_meta:{opaque:'keep'}}}); }, a.delay||0);
      calls.set(m.id,timer);
    } else if(m.id==='background-roots' && !m.method) {
      // The background callback is complete; it has no outstanding tool request.
    } else if(m.id===7 && !m.method) {
      out({id:rootsCall,result:{content:[{type:'text',text:JSON.stringify(m.result)}]}});
    } else if(m.id!==undefined) out({id:m.id,error:{code:-32601,message:'unknown'}});
  });
  rl.on('close',()=>process.exit(0));
}
