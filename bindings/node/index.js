// @irisp/embed — embeddable AI agent for Node.js.
//
//   import { Agent } from '@irisp/embed';
//   const agent = new Agent({ base_url, model, api_key });
//   agent.registerTool('echo', 'echo text', schema, ({ text }) => ({ text }));
//   agent.onEvent = (event) => console.log(event.type, event.data);
//   const result = await agent.run('你好');

import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const require = createRequire(import.meta.url);
const here = dirname(fileURLToPath(import.meta.url));

function loadNative() {
  const platformPackage = `@irisp/embed-${process.platform}-${process.arch}`;
  try {
    return require(platformPackage);
  } catch (error) {
    // A missing platform package is expected when working from a source
    // checkout; any other failure (e.g. a broken binary) must not be hidden.
    if (error?.code !== 'MODULE_NOT_FOUND') throw error;
  }

  const names = [
    `irisp_embed_node.${process.platform}-${process.arch}.node`,
    'irisp_embed_node.node',
  ];
  const roots = [here, join(here, '..', '..', 'target', 'release'), join(here, '..', '..', 'dist', 'lib')];
  const problems = [];
  for (const root of roots) {
    for (const name of names) {
      const candidate = join(root, name);
      if (!existsSync(candidate)) continue;
      try {
        return require(candidate);
      } catch (error) {
        problems.push(`${candidate}: ${error.message}`);
      }
    }
  }
  throw new Error(
    `irisp_embed native addon not found. Install ${platformPackage} or run "npm run build" in bindings/node. ${problems.join('; ')}`,
  );
}

const native = loadNative();

export class EmbedError extends Error {
  constructor(payload) {
    const parsed = typeof payload === 'string' ? safeParse(payload) : payload;
    super(`${parsed.code ?? 'internal'}: ${parsed.message ?? ''}`);
    this.name = 'EmbedError';
    this.code = parsed.code ?? 'internal';
    this.reason = parsed.message ?? '';
    this.retryable = Boolean(parsed.retryable);
  }
}

function safeParse(text) {
  try {
    const value = JSON.parse(text);
    if (value && typeof value === 'object' && 'code' in value) return value;
  } catch {
    /* not JSON */
  }
  return { code: 'internal', message: String(text) };
}

function toEmbedError(error) {
  if (error instanceof EmbedError) return error;
  return new EmbedError(error?.message ?? String(error));
}

function makeEvent(payload) {
  return {
    type: payload.type,
    data: payload.data ?? {},
    runId: payload.run_id,
    seq: payload.seq,
    tsMs: payload.ts_ms,
  };
}

function makeResult(payload) {
  return {
    text: payload.text ?? '',
    reasoning: payload.reasoning ?? '',
    usage: payload.usage ?? {},
    turns: payload.turns ?? 0,
    toolCalls: payload.tool_calls ?? 0,
    cancelled: Boolean(payload.cancelled),
    durationMs: payload.duration_ms ?? 0,
    raw: payload,
  };
}

export class Agent {
  constructor(config, options = {}) {
    const merged = {
      ...(typeof config === 'string' ? JSON.parse(config) : config),
      ...options,
    };
    if (!merged.base_url || !merged.model) {
      throw new TypeError('base_url and model are required');
    }
    try {
      this._native = new native.Agent(JSON.stringify(merged));
    } catch (error) {
      throw toEmbedError(error);
    }
    /** @type {((event: object) => void) | null} */
    this.onEvent = null;
  }

  registerTool(name, description, parameters, handler) {
    const spec = JSON.stringify({ name, description, parameters });
    try {
      this._native.registerTool(spec, (argsJson) => {
        const value = handler(JSON.parse(argsJson));
        return typeof value === 'string' ? value : JSON.stringify(value);
      });
    } catch (error) {
      throw toEmbedError(error);
    }
    return this;
  }

  /** handler(request) -> true | [true] | [false, reason] | false */
  setApproval(handler) {
    try {
      if (!handler) {
        this._native.setApproval(null);
        return this;
      }
      this._native.setApproval((requestJson) => {
        const decision = handler(JSON.parse(requestJson));
        let allowed;
        let reason = '';
        if (Array.isArray(decision)) {
          allowed = Boolean(decision[0]);
          reason = decision[1] ?? '';
        } else {
          allowed = Boolean(decision);
        }
        return allowed ? 'allow' : `deny:${reason || '宿主拒绝'}`;
      });
    } catch (error) {
      throw toEmbedError(error);
    }
    return this;
  }

  async run(prompt, onEvent) {
    const sink = onEvent ?? this.onEvent;
    const callback = sink
      ? (eventJson) => {
          // An empty payload is the flush sentinel sent after the run ends; it
          // guarantees every queued event was delivered before the promise
          // resolves.
          if (!eventJson) return '';
          sink(makeEvent(JSON.parse(eventJson)));
          return '';
        }
      : null;
    try {
      const raw = await this._native.run(prompt, callback);
      return makeResult(JSON.parse(raw));
    } catch (error) {
      throw toEmbedError(error);
    }
  }

  cancel() {
    try {
      this._native.cancel();
    } catch (error) {
      throw toEmbedError(error);
    }
  }

  reset() {
    try {
      this._native.reset();
    } catch (error) {
      throw toEmbedError(error);
    }
  }

  toolNames() {
    try {
      return this._native.toolNames();
    } catch (error) {
      throw toEmbedError(error);
    }
  }

  history() {
    try {
      return JSON.parse(this._native.historyJson());
    } catch (error) {
      throw toEmbedError(error);
    }
  }
}

export function version() {
  return native.version();
}

export default { Agent, EmbedError, version };
