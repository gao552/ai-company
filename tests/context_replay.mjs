// Scripted ACP peer used only by the offline context_replay example.
import {createInterface} from 'node:readline';
import {randomUUID} from 'node:crypto';
import {mkdirSync,appendFileSync} from 'node:fs';
import {join} from 'node:path';
import assert from 'node:assert/strict';

const send = value => console.log(JSON.stringify({jsonrpc:'2.0',...value}));
const path = '_inputs/reference_0/file_preview_1.jpg';
const question = {action:'tool',tool:'read_image',paths:[path,path],question:'color_marker'};
let step=0;
function decide(text,images) {
  if (text.includes('color_marker')) {
    assert.equal(images.length,1);
    assert.ok(!text.includes('private_marker')&&!text.includes('roster_marker')&&!text.includes(path));
    return 'observation_marker';
  }
  if (text.startsWith('resume_marker')) {
    assert.equal(images.length,0);
    assert.ok(!text.includes('roster_marker')&&text.includes('coordination'));
    step=10;
    return {action:'tool',tool:'coordination'};
  }
  const reply=()=>JSON.parse(text.slice(text.indexOf('\n')+1));
  switch (++step) {
    case 1:
      assert.ok(text.includes('private_marker')&&text.includes('roster_marker'));
      assert.equal(images.length,1);
      return question;
    case 2:
      assert.ok(text.includes('observation_marker')&&!reply().reused);
      assert.deepEqual(reply()['各请求项对应附图编号'],[1,1]);
      assert.equal(images.length,0);
      return question;
    case 3:
      assert.equal(reply().reused,true);
      return {...question,refresh:true};
    case 4:
      assert.equal(images.length,0);
      assert.ok(reply().error.includes('read_image')&&!text.includes('private_error'));
      return question;
    case 5:
      assert.equal(reply().reused,false);
      return {action:'tool',tool:'read_image',paths:[path,path]};
    case 6:
      assert.equal(images.length,1);
      assert.ok(images[0].data.startsWith('/9j/'));
      assert.deepEqual(reply()['各请求项对应附图编号'],[1,1]);
      return {action:'tool',tool:'shell',command:"printf 'A%.0s' {1..5000}; printf MIDDLE; printf 'Z%.0s' {1..5000}"};
    case 7:
      assert.equal(images.length,0);
      assert.ok(!text.includes('MIDDLE')&&reply().preview.total_chars===10006);
      return {action:'tool',tool:'result',result_id:reply().preview.result_id,offset:5000,limit:6};
    case 8:
      assert.equal(reply().output,'MIDDLE');
      assert.ok(text.includes('历史已压缩'));
      return {action:'tool',tool:'read_context',section:'task'};
    case 9:
      assert.ok(reply().output.includes('roster_marker')&&!reply().output.includes('private_marker'));
      return {action:'done',progress:'first_ok'};
    case 11:
      assert.deepEqual(reply().coordination.colleagues,['roster_marker']);
      return {action:'tool',tool:'read_context',section:'progress'};
    case 12:
      assert.equal(reply().output,'resume_marker');
      return {action:'done',progress:'resume_ok'};
    default: throw Error('Unexpected transition');
  }
}

export async function runCli() {
  let observations=0;
  for await (const line of createInterface({input:process.stdin})) {
    const {id,method,params:p}=JSON.parse(line);
    let result={};
    if (method==='session/new') result={sessionId:randomUUID()};
    if (method==='session/resume') result={sessionId:p.sessionId};
    if (method==='session/prompt') {
      const text=p.prompt[0].text;
      if(text.includes('color_marker')&&++observations===2) {
        send({id,error:{code:-32603,message:'private_error'}});
        continue;
      }
      let msg;
      try { msg=decide(text,p.prompt.slice(1)); }
      catch (e) { msg={action:'done',progress:'failed '+step+' '+e.message}; }
      const dir=join(process.env.DSH_HOME,'sessions',p.sessionId);
      mkdirSync(dir,{recursive:true});
      const save=type=>appendFileSync(join(dir,'session.jsonl'),JSON.stringify({type,
        data:{usage:{inputTokens:101,outputTokens:17,cacheReadTokens:50}}})+'\n');
      if (step===7) save('compaction/summary');
      save('assistant/message');
      send({method:'session/update',params:{sessionId:randomUUID(),update:{
        sessionUpdate:'agent_message_chunk',content:{type:'text',text:'wrong_session'}}}});
      send({method:'session/update',params:{sessionId:p.sessionId,update:{
        sessionUpdate:'agent_message_chunk',content:{type:'text',text:typeof msg==='string'?msg:JSON.stringify(msg)}}}});
      result={stopReason:'end_turn'};
    }
    send({id,result});
  }
}
