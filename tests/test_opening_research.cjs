// Run the lab's actual survey/meeting controls against a local DOM and API stub.
const {test} = require('node:test');
const assert = require('node:assert/strict');
const {readFileSync} = require('node:fs');
const {join} = require('node:path');
const {Script, runInNewContext} = require('node:vm');

const html = readFileSync(join(__dirname, '../apps/lab/room.html'), 'utf8');
const js = html.split('<script>')[1].split('</script>')[0];
new Script(js);

function section(first, last) {
  const start = js.indexOf(first), end = js.indexOf(last, start);
  assert.ok(start >= 0 && end > start, 'missing lab code for ' + first);
  return js.slice(start, end);
}

function lab(overrides = {}) {
  const calls = [], nodes = {};
  const state = {phase:'company', ready:true, director:'leader', rounds:[], research:[],
    people:{a:{name:'甲',head:true},b:{name:'乙',head:false},leader:{name:'负责人',head:true}},
    ...overrides};
  function get(id) {
    assert.ok(html.includes('id="'+id+'"'), 'missing element ' + id);
    return nodes[id] ??= {value:'', checked:false, hidden:false, disabled:false};
  }
  const staff = Object.keys(state.people).map(value => ({value,checked:false}));
  get('audience').querySelectorAll = query => query === 'input' ? staff : staff.filter(s => s.checked);
  get('initialTeam').querySelectorAll = () => [{value:'b'}];
  get('projectId').value = 'pilot';
  get('leadPicker').value = 'leader';
  get('text').value = '讨论画面';
  get('prepField').hidden = true;
  const source = [
    section('const $=id=>', 'async function api('),
    section('function beginAction(', 'async function refresh('),
    section('function render(id,html)', '\n'),
    section('function info(t)', '\n'),
    section('const selectedMaterials=', 'function drawProject('),
    section('function beforeOpening()', "$('send').onclick="),
    section("$('send').onclick=", '\n'),
    'state=snapshot; selectedMaterials.add("sample"); function draw(){drawResearch()} draw();',
    '({draw, selectedMaterials})',
  ].join('\n');
  const ui = runInNewContext(source, {
    snapshot:state, performance, document:{getElementById:get, querySelectorAll:()=>[]},
    async api(action, body) {
      calls.push([action, JSON.parse(JSON.stringify(body))]);
      return state;
    },
    error(e) { throw e; },
  });
  function select(...people) {
    for (const s of staff) s.checked = people.includes(s.value);
    get('audience').onchange();
  }
  function control(research, step, control) {
    const dataset = {research,step:String(step),control};
    return get('researchList').onclick({target:{closest:() => ({dataset})}});
  }
  return {...ui, state, get, select, control, calls};
}

test('polling waits after completion and yields to actions and hidden tabs', async () => {
  let tick, visibility, now=0;
  const requests=[], buttons=[{disabled:false},{disabled:true}];
  const document={
    hidden:false,
    querySelectorAll:selector=>selector.includes(':enabled')?buttons.filter(b=>!b.disabled):buttons,
    addEventListener(name,fn){if(name==='visibilitychange')visibility=fn;},
  };
  const ui=runInNewContext([
    section('let state=', 'async function api('),
    section('function beginAction(', 'function render(id,html)'),
    js.slice(js.indexOf("document.addEventListener('visibilitychange'")),
    '({act, current:()=>state})',
  ].join('\n'), {
    document, performance:{now:()=>now}, setInterval(fn){tick=fn;},
    api(action){return new Promise(resolve=>requests.push({action,resolve}));},
    error(e){throw e;}, draw(){}, show(){}, txt(){},
  });
  now=3000;
  requests[0].resolve({phase:'meeting'});
  await new Promise(setImmediate);
  now=4999;tick();
  assert.equal(requests.length,1);
  now=5000;tick();tick();
  const submit=ui.act('operations');
  await ui.act('operations');
  assert.deepEqual(requests.map(r=>r.action),['state','state','operations']);
  assert.equal(buttons[0].disabled,true);
  requests[2].resolve({phase:'running'});
  await submit;
  requests[1].resolve({phase:'meeting'});
  await new Promise(setImmediate);
  assert.equal(ui.current().phase,'running');
  assert.deepEqual(buttons.map(b=>b.disabled),[false,true]);
  document.hidden=true;visibility();now=9000;tick();
  assert.equal(requests.length,3);
  document.hidden=false;visibility();
  assert.equal(requests[3].action,'state');
});

test('research sends only new employees, includes the lead and preserves the meeting inputs', async () => {
  const {get, select, calls, state, selectedMaterials, draw} = lab();
  assert.match(html, /<input (?=[^>]*id="researchWeb")(?![^>]*\bchecked\b)[^>]+>/);
  assert.equal(get('researchSetup').hidden, false);
  assert.equal(get('research').disabled, true);
  select('a');
  await get('research').onclick();
  assert.deepEqual(calls[0], ['research', {project_id:'pilot', project_lead:'leader', team_members:['b'],
    materials:['sample'], recipients:['a','leader'], text:'讨论画面', web:false, preparation:'', allow_sharing:false}]);
  Object.assign(state,{phase:'meeting', research:[
    {id:'first',actor:'a',state:'ready',steps:2}, {id:'second',actor:'leader',state:'done',steps:1},
  ]});
  draw();
  assert.equal(get('research').disabled, true);
  await get('research').onclick();
  assert.equal(calls.length, 1);
  select('a','b','leader');
  get('researchWeb').checked = true;
  await get('research').onclick();
  assert.deepEqual(calls[1][1].recipients,['b']);
  assert.equal(calls[1][1].web,true);
  assert.equal(get('researchWeb').checked,false);
  assert.equal(get('text').value,'讨论画面');
  assert.deepEqual([...selectedMaterials],['sample']);
  await get('send').onclick();
  assert.equal(calls[2][0],'speak');
  assert.deepEqual(calls[2][1].recipients,['a','b','leader']);
  assert.deepEqual(calls[2][1].materials,['sample']);
  assert.ok(!('web' in calls[2][1]));
});

test('a delay can be granted or the host can start now, without exposing private notes', async () => {
  const {get,select,control,calls} = lab({phase:'meeting', research:[
    {id:'plan',actor:'a',state:'waiting',steps:4,delay:'再核对 <样品>',progress:'私人进度',response:'私人记录'},
  ]});
  const panel = get('researchList').innerHTML;
  assert.match(panel,/同意延期，继续调研/);
  assert.match(panel,/再核对 &lt;样品&gt;/);
  assert.doesNotMatch(panel,/私人|<样品>/);
  assert.match(get('researchTiming').textContent,/按期开会/);
  await control('plan',4,'resume');
  assert.deepEqual(calls[0],['research-control',{id:'plan',step:4,action:'resume'}]);
  select('a');
  await get('send').onclick();
  assert.equal(calls[1][0],'speak');
});

test('only active research can be controlled, including after the first meeting', async () => {
  const research = ['scheduled','ready','waiting','failed','done','cancelled','obsolete']
    .map((state,steps) => ({id:'id'+steps,actor:'a',state,steps}));
  const {state,get,draw,control,calls} = lab({phase:'meeting',rounds:[{}],research});
  assert.equal(get('researchSetup').hidden,true);
  assert.equal(get('researchCard').hidden,false);
  const panel = get('researchList').innerHTML;
  assert.equal(panel.match(/data-research=/g).length,3);
  assert.match(panel,/data-research="id1" data-step="1" data-control="pause">暂停/);
  assert.match(panel,/data-research="id2" data-step="2" data-control="resume">继续调研/);
  assert.match(panel,/data-research="id3" data-step="3" data-control="resume">重试/);
  await control('id1',2,'pause'); // stale
  await control('id1',1,'resume');
  await control('id4',4,'resume');
  await get('research').onclick();
  assert.equal(calls.length,0);
  state.phase = 'running';
  draw();
  assert.equal(get('researchSetup').hidden,true);
  assert.equal(get('researchCard').hidden,false);
  await control('id1',1,'pause');
  await control('id3',3,'resume');
  assert.deepEqual(calls,[
    ['research-control',{id:'id1',step:1,action:'pause'}],
    ['research-control',{id:'id3',step:3,action:'resume'}],
  ]);
});

test('consultations and direct meetings remain independent of research', async () => {
  const {get,calls,state,draw} = lab({ready:false});
  assert.equal(get('researchSetup').hidden,true);
  assert.equal(get('researchCard').hidden,true);
  state.ready = true;
  draw();
  get('heads').onclick();
  assert.equal(get('research').disabled,false);
  get('clearAudience').onclick();
  assert.equal(get('research').disabled,true);
  get('heads').onclick();
  get('allowSharing').checked = get('researchWeb').checked = true;
  await get('consult').onclick();
  assert.equal(calls[0][0],'consult');
  assert.equal(calls[0][1].allow_sharing,true);
  assert.ok(!('web' in calls[0][1]));
  get('prepField').hidden = false;
  get('prepTopic').value = 'none';
  await get('send').onclick();
  assert.equal(calls[1][1].preparation,'none');
  assert.equal(calls[1][1].allow_sharing,false);
});
