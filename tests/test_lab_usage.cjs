// Offline checks for the lab's usage panel. No browser, model or server required.
const {test} = require('node:test');
const assert = require('node:assert/strict');
const {readFileSync} = require('node:fs');
const {join} = require('node:path');
const {runInNewContext} = require('node:vm');

const html = readFileSync(join(__dirname, '../apps/lab/room.html'), 'utf8');
const panel = html.slice(html.indexOf('const countTokens='), html.indexOf("$('usage').ontoggle="));

function draw(calls, callLimit = 20) {
  const output = {};
  function update(id, value) {
    assert.ok(html.includes('id="' + id + '"'), 'missing panel element ' + id);
    output[id] = value;
  }
  runInNewContext(panel + '\ndrawCalls();', {
    state: {jobs: [{calls}]}, callLimit, txt: update, show: update, render: update,
    stamp: () => '', esc: String, title: () => '', name: () => '',
  });
  return output;
}

test('DSH input excludes cache reads while Codex input includes them', () => {
  const result = draw([
    {usage_kind: 'assistant', input_tokens: 20, cache_read_tokens: 80},
    {usage_kind: 'codex', input_tokens: 100, cache_read_tokens: 40},
  ]);
  assert.equal(result.chit, '60.00%');
  assert.equal(result.tcache, '120');
  assert.equal(result.cacheCoverage, '缓存已报 2 / 2 次');
});

test('Codex visual questions include cached input and count as independent observations', () => {
  const result = draw([
    {usage_kind: 'codex_vision', input_tokens: 100, cache_read_tokens: 75, output_tokens: 2},
    {usage_kind: 'vision', input_tokens: 75, cache_read_tokens: 25, output_tokens: 3},
  ]);
  assert.equal(result.chit, '50.00%');
  assert.equal(result.tcache, '100');
  assert.match(result.visionUsage, /2 次.*缓存 100.*输出 5/);
  assert.match(result.calls, /Codex 独立读图/);
  assert.match(draw([{usage_kind:'codex_vision',input_tokens:2,cache_read_tokens:5}]).chit,/—/);
});

test('missing cache is a lower bound, zero is reported, fallback and legacy are excluded', () => {
  const result = draw([
    {usage_kind: 'assistant', input_tokens: 1, cache_read_tokens: 2},
    {usage_kind: 'assistant', input_tokens: 2, cache_read_tokens: null},
    {usage_kind: 'codex', input_tokens: 1, cache_read_tokens: 0},
    {usage_kind: 'unreported', context_used: 987, input_tokens: 0, output_tokens: 0},
    {input_tokens: 500, cache_read_tokens: 250},
  ]);
  assert.equal(result.chit, '≥ 33.33%');
  assert.equal(result.tcache, '2*');
  assert.equal(result.cacheCoverage, '缓存已报 2 / 3 次 · 用量未报 1 次 · 来源不明或记录不全 1 次');
  assert.match(result.calls, /用量未上报<\/small><div>上下文占用 987<\/div>/);
  assert.doesNotMatch(result.calls, /输入 0 · 缓存 未上报 · 输出 0/);
});

test('summary and independent vision usage are included across pages and shared step numbers', () => {
  const result = draw([
    {usage_kind: 'assistant', step: 1, input_tokens: 5, cache_read_tokens: 95},
    {usage_kind: 'summary', step: 1, input_tokens: 100, cache_read_tokens: 0, output_tokens: 12},
    {usage_kind: 'vision', step: 1, input_tokens: 75, cache_read_tokens: 25, output_tokens: 30},
  ], 1);
  assert.equal(result.chit, '40.00%');
  assert.equal(result.moreCalls, true);
  assert.equal(result.summaryUsage, '1 次 · 输入 100 · 缓存 0 · 输出 12');
  assert.equal(result.visionUsage, '1 次 · 输入 75 · 缓存 25 · 输出 30');
});

test('no data, unknown sources and inconsistent input do not produce a fictitious rate', () => {
  for (const calls of [[], [{input_tokens: 10, cache_read_tokens: 7}],
                       [{usage_kind: 'assistant', input_tokens: 10}],
                       [{usage_kind: 'codex', input_tokens: 10, cache_read_tokens: 11}]]) {
    assert.equal(draw(calls).chit, '—');
  }
  assert.equal(draw([{usage_kind: 'assistant', input_tokens: 10, cache_read_tokens: 0}]).chit, '0.00%');
});

function drawTrainingUsage(records) {
  const output = {};
  runInNewContext(panel + '\ndrawUsage([], records);', {
    records, state: {jobs: []}, callLimit: 20, $: () => ({open: true}),
    txt(id, value) {
      assert.ok(html.includes('id="' + id + '"'), 'missing panel element ' + id);
      output[id] = value;
    },
    show() {}, render() {},
  });
  return output;
}

test('training cache uses inclusive inputs and excludes legacy turns and project counters', () => {
  const result = drawTrainingUsage([
    {turns: 2, input_tokens: 33, output_tokens: 2},
    {turns: 1, usage_summary_turns: 1, input_tokens: 20, output_tokens: 1,
      usage_summary: {events: 2, missing: 0, cache_reported: 2, input_total: 100, cache_read_tokens: 80}},
    {turns: 3, usage_summary_turns: 2, input_tokens: 300, output_tokens: 4,
      usage_summary: {events: 1, missing: 1, cache_reported: 1, input_total: 300, cache_read_tokens: 40}},
  ]);
  assert.equal(result.trainingTokens, '360');
  assert.equal(result.tokenTotal, '360');
  assert.equal(result.chit, '—');
  assert.equal(result.trainingCache,
    '培训已知输入 400（含缓存） · 缓存读取 120 · 命中率 30.00% · 汇总 3 / 6 轮 · 缓存已报 3 / 3 次 · 用量未报 1 次');
});

test('training cache distinguishes unknown, missing, partial and explicitly zero cache reports', () => {
  const line = u => drawTrainingUsage([{turns: 1, usage_summary_turns: 1, usage_summary: u}]).trainingCache;
  const zero = {events: 1, missing: 0, cache_reported: 1, input_total: 3, cache_read_tokens: 0};
  assert.equal(drawTrainingUsage([]).trainingCache, '');
  for (const invalid of [undefined, {}, {...zero, events: -1}, {...zero, cache_read_tokens: 4}]) {
    assert.equal(line(invalid), '培训 1 轮 · 缓存未统计');
  }
  assert.match(line(zero), /缓存读取 0 · 命中率 0\.00%/);
  assert.match(line({...zero, cache_reported: 0}), /缓存读取 — · 命中率 —/);
  assert.match(line({...zero, events: 2, cache_read_tokens: 2}), /缓存读取 2\* · 命中率 ≥ 66\.66%/);
  const missing = line({...zero, missing: 1, events: 0, input_total: 0, cache_reported: 0});
  assert.match(missing, /命中率 —.*用量未报 1 次/);
});

test('live retry events and settled job usage remain separate on reopen', () => {
  const jobs = [{state:'ready', input_tokens:10, output_tokens:4,
    calls:[{input_tokens:10, output_tokens:4},{input_tokens:17, output_tokens:5}]}];
  const records = [{turns:1, input_tokens:3, output_tokens:2}];
  const output = {};
  runInNewContext(panel + '\ndrawUsage(jobs, records);', {
    jobs, records, state:{jobs, operations:{tokens:14}}, $:()=>({open:false}),
    txt(id, value) { output[id] = value; }, show() {},
  });
  assert.equal(output.tokenTotal, '19');
  assert.equal(output.projectTokens, '14');
  assert.equal(output.requestTokens, '36');
  assert.equal(output.steps, '3');
});
