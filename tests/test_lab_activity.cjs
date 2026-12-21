// Public step metadata is sufficient to draw the employee list and timeline.
const {test} = require('node:test');
const assert = require('node:assert/strict');
const {readFileSync} = require('node:fs');
const {join} = require('node:path');
const {runInNewContext} = require('node:vm');

const html = readFileSync(join(__dirname, '../apps/lab/room.html'), 'utf8');
const helpers = html.slice(html.indexOf('const waitingNames='),html.indexOf('function people()'));
const start = '2026-12-21T01:00:00Z', finish = '2026-12-21T01:01:01Z';
const job = {id:'j',employment_id:'e',task_id:'t',current:true,purpose:'execute',steps:2,state:'ready',updated_at:start};
const attempt = {job_id:'j',employment_id:'e',task_id:'t',task_version:2,step:3,scope:'execute',started_at:start,tools:[]};
const tool = {tool:'shell',started_at:'2026-12-21T01:00:59Z'};
function view(state) {
  return runInNewContext(helpers+'\n({person:employeeActivity("e"),events:activityEvents(state.attempts||[],()=>"说明")})', {
    state:{jobs:[job],...state},title:String,name:String,esc:String,countTokens:String,
    Date: {now:()=>Date.parse(finish),parse:Date.parse}
  });
}

test('ready work needs a matching open attempt to show execution time', () => {
  assert.equal(view({}).person.label,'待调度');
  assert.equal(view({attempts:[{...attempt,step:2}]}).person.label,'待调度');
  assert.equal(view({attempts:[{...attempt,finished_at:finish}]}).person.label,'待调度');
  const {person:live,events} = view({attempts:[{...attempt,tools:[tool]}]});
  assert.equal(live.label,'工具执行中');
  assert.match(events[0][1],/工具执行中/);
  assert.match(live.detail,/第 3 步.*1 分 1 秒.*shell 2 秒/);
  assert.equal(view({attempts:[{...attempt,scope:'study'}]}).person.label,'学习中');
});

test('employee assistance, project pause and colleague waits stay visible', () => {
  assert.equal(view({jobs:[{...job,state:'waiting',owner_request:'帮忙'}]}).person.label,'待你协助');
  assert.equal(view({operations:{paused:true,jobs:[job]}}).person.label,'项目已暂停');
  const waits=[{employee:'e',awaiting:'other',kind:'review',task:'t'}];
  assert.equal(view({jobs:[],people:{other:{name:'同事甲'}},operations:{waits}}).person.label,'等待同事甲 · 验收');
});

test('tool records retain exit zero, failure and missing results, including after a retry', () => {
  const failed = {...attempt,outcome:'interrupted',finished_at:finish,
    tools:[{...tool,outcome:'unknown',finished_at:finish}]};
  const retry = {...attempt,outcome:'done',finished_at:finish,input_tokens:6,output_tokens:1,
    tools:[{...tool,outcome:'exit_error',exit_code:2,finished_at:finish},{...tool,outcome:'ok',exit_code:0,finished_at:finish}]};
  const {events}=view({attempts:[failed,retry]});
  assert.equal(events.length,5);
  assert.match(events[0][1],/中断/);
  assert.match(events[1][1],/结果未上报/);
  assert.doesNotMatch(events[1][2],/秒|退出码/);
  assert.match(events[2][2],/说明 v2.*输入 6.*输出 1/);
  assert.match(events[3][1],/非零退出/);
  assert.match(events[3][2],/2 秒.*退出码 2/);
  assert.match(events[4][2],/退出码 0/);
});
