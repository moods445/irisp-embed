// CLI chat example.
//
//   IRISP_BASE_URL=http://127.0.0.1:8080/v1 IRISP_MODEL=gpt-4o-mini \
//   IRISP_API_KEY=sk-... node examples/chat.mjs

import { createInterface } from 'node:readline/promises';
import { stdin, stdout } from 'node:process';

import { Agent } from '../index.js';

const baseUrl = process.env.IRISP_BASE_URL;
const model = process.env.IRISP_MODEL;
if (!baseUrl || !model) {
  console.error('set IRISP_BASE_URL and IRISP_MODEL');
  process.exit(1);
}

const agent = new Agent({
  base_url: baseUrl,
  model,
  api_key: process.env.IRISP_API_KEY ?? '',
  workspace_root: process.cwd(),
});

agent.setApproval(async (request) => {
  const answer = await rl.question(`[approval] ${request.tool} (${request.risk}) 允许？[y/N] `);
  return [answer.trim().toLowerCase() === 'y', '用户在终端拒绝'];
});

agent.onEvent = (event) => {
  if (event.type === 'reasoning_delta') {
    process.stdout.write(`\x1b[2m${event.data.text}\x1b[0m`);
  } else if (event.type === 'text_delta') {
    process.stdout.write(event.data.text);
  } else if (event.type === 'tool_call_start') {
    process.stdout.write(`\n[tool] ${event.data.name} ${JSON.stringify(event.data.arguments)}\n`);
  }
};

const rl = createInterface({ input: stdin, output: stdout });
while (true) {
  const line = (await rl.question('\n> ')).trim();
  if (!line) break;
  try {
    const result = await agent.run(line);
    process.stdout.write(`\n\n[usage] ${JSON.stringify(result.usage)}\n`);
  } catch (error) {
    console.error(`error: ${error.message}`);
  }
}
rl.close();
