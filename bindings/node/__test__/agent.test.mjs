import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { dirname, join } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import test, { after, before } from 'node:test';

import { Agent, EmbedError, version } from '../index.js';

const here = dirname(fileURLToPath(import.meta.url));
const mockScript = join(here, '..', '..', '..', 'scripts', 'mock_openai_server.py');

let server;
let baseUrl;

before(async () => {
  server = spawn(process.env.PYTHON ?? 'python3', [mockScript, '0'], {
    stdio: ['ignore', 'pipe', 'ignore'],
  });
  const line = await new Promise((resolve, reject) => {
    const rl = createInterface({ input: server.stdout });
    rl.once('line', resolve);
    server.once('error', reject);
  });
  const port = JSON.parse(line).port;
  baseUrl = `http://127.0.0.1:${port}/v1`;
});

after(() => {
  server?.kill();
});

function makeAgent(extra = {}) {
  return new Agent({
    base_url: baseUrl,
    model: 'mock-model',
    tools: { builtin: false },
    timeout_ms: 20000,
    ...extra,
  });
}

test('exposes the native version', () => {
  assert.equal(typeof version(), 'string');
});

test('streams text and reasoning events', async () => {
  const agent = makeAgent();
  const events = [];
  const result = await agent.run('REASON 你好', (event) => events.push(event));
  assert.equal(result.text, 'echo: REASON 你好');
  assert.ok(result.reasoning.includes('先想'));
  const types = events.map((event) => event.type);
  assert.ok(types.includes('reasoning_delta'));
  assert.ok(types.includes('text_delta'));
  assert.equal(types.at(-1), 'done');
  assert.equal(result.usage.total_tokens, 5 + result.text.length);
});

test('runs a host tool round trip', async () => {
  const agent = makeAgent();
  const calls = [];
  agent.registerTool(
    'echo',
    'echo text',
    { type: 'object', properties: { text: { type: 'string' } }, required: ['text'] },
    (args) => {
      calls.push(args);
      return { text: args.text };
    },
  );
  const events = [];
  const result = await agent.run('USE_TOOL:echo:{"text":"js"}', (event) => events.push(event));
  assert.deepEqual(calls, [{ text: 'js' }]);
  assert.ok(result.text.startsWith('tool result: '));
  assert.deepEqual(JSON.parse(result.text.slice('tool result: '.length)), { text: 'js' });
  const start = events.find((event) => event.type === 'tool_call_start');
  assert.equal(start.data.name, 'echo');
  assert.equal(start.data.source, 'host');
});

test('tool exceptions become tool results', async () => {
  const agent = makeAgent();
  agent.registerTool('echo', 'echo', { type: 'object' }, () => {
    throw new Error('js 工具失败');
  });
  const events = [];
  await agent.run('USE_TOOL:echo:{}', (event) => events.push(event));
  const result = events.find((event) => event.type === 'tool_result');
  assert.equal(result.data.ok, false);
  assert.ok(result.data.content.includes('js 工具失败'));
});

test('approval is required for builtin writes', async () => {
  const { mkdtempSync, existsSync, readFileSync } = await import('node:fs');
  const { tmpdir } = await import('node:os');
  const workspace = mkdtempSync(join(tmpdir(), 'irisp-js-'));
  const agent = makeAgent({ tools: { builtin: true }, workspace_root: workspace });
  const events = [];
  await agent.run('USE_TOOL:write_file:{"path":"a.txt","content":"x"}', (event) => events.push(event));
  assert.equal(existsSync(join(workspace, 'a.txt')), false);
  const denied = events.find((event) => event.type === 'tool_result');
  assert.ok(denied.data.content.includes('拒绝'));

  const requests = [];
  agent.setApproval((request) => {
    requests.push(request);
    return true;
  });
  agent.reset();
  await agent.run('USE_TOOL:write_file:{"path":"a.txt","content":"x"}');
  assert.equal(readFileSync(join(workspace, 'a.txt'), 'utf8'), 'x');
  assert.equal(requests[0].risk, 'write');
});

test('cancels a running stream', async () => {
  const agent = makeAgent();
  setTimeout(() => agent.cancel(), 250);
  const result = await agent.run('CANCEL');
  assert.equal(result.cancelled, true);
  assert.ok(result.text.startsWith('echo:'));
});

test('maps SSE error frames to EmbedError', async () => {
  const agent = makeAgent();
  await assert.rejects(
    () => agent.run('ERROR'),
    (error) => error instanceof EmbedError && error.code === 'rate_limited' && error.retryable,
  );
});

test('merges options when the config is a JSON string', () => {
  const config = JSON.stringify({
    base_url: 'not-a-url',
    model: 'mock-model',
    tools: { builtin: false },
  });
  const agent = new Agent(config, { base_url: baseUrl });
  assert.deepEqual(agent.toolNames(), []);
});

test('delivers the error event before rejecting', async () => {
  const agent = makeAgent();
  const events = [];
  await assert.rejects(
    () => agent.run('ERROR', (event) => events.push(event)),
    (error) => error instanceof EmbedError && error.code === 'rate_limited',
  );
  const last = events.at(-1);
  assert.equal(last?.type, 'error');
  assert.equal(last?.data?.code, 'rate_limited');
});

test('setApproval wraps native failures in EmbedError', () => {
  const agent = makeAgent();
  agent._native.setApproval = () => {
    throw new Error('boom');
  };
  assert.throws(
    () => agent.setApproval(() => true),
    (error) => error instanceof EmbedError && error.code === 'internal',
  );
});

test('instances keep separate sessions', async () => {
  const first = makeAgent();
  const second = makeAgent();
  await first.run('REASON a');
  await second.run('b');
  assert.equal(first.history().length, 2);
  assert.equal(second.history().length, 2);
  first.reset();
  assert.deepEqual(first.history(), []);
  assert.equal(second.history().length, 2);
  assert.deepEqual(first.toolNames(), []);
});
