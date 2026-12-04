export interface AgentConfig {
  base_url: string;
  model: string;
  api_key?: string;
  temperature?: number;
  max_tokens?: number;
  timeout_ms?: number;
  max_turns?: number;
  system_prompt?: string;
  /** Send stream_options.include_usage (default true). */
  send_stream_options?: boolean;
  workspace_root?: string;
  tools?: {
    builtin?: boolean;
    shell_timeout_ms?: number;
    max_result_chars?: number;
    allowed_paths?: string[];
  };
  mcp?: {
    discover?: boolean;
    servers?: Array<
      | {
          transport: 'stdio';
          name: string;
          command: string;
          args?: string[];
          env?: Record<string, string>;
          timeout_ms?: number;
        }
      | {
          transport: 'http';
          name: string;
          url: string;
          headers?: Record<string, string>;
          timeout_ms?: number;
        }
    >;
  };
}

export type ToolSchema = Record<string, unknown>;

export interface AgentEvent {
  type:
    | 'reasoning_delta'
    | 'text_delta'
    | 'tool_call_start'
    | 'tool_result'
    | 'turn_end'
    | 'error'
    | 'done';
  data: Record<string, any>;
  runId?: string;
  seq?: number;
  tsMs?: number;
}

export interface RunResult {
  text: string;
  reasoning: string;
  usage: {
    input_tokens?: number;
    output_tokens?: number;
    total_tokens?: number;
    cached_input_tokens?: number;
    reasoning_tokens?: number;
  };
  turns: number;
  toolCalls: number;
  cancelled: boolean;
  durationMs: number;
  raw: Record<string, any>;
}

export declare class EmbedError extends Error {
  code: string;
  reason: string;
  retryable: boolean;
}

export declare class Agent {
  constructor(config: AgentConfig | string, options?: Partial<AgentConfig>);
  onEvent: ((event: AgentEvent) => void) | null;

  registerTool(
    name: string,
    description: string,
    parameters: ToolSchema,
    handler: (args: Record<string, any>) => unknown,
  ): this;

  setApproval(
    handler:
      | null
      | ((request: { tool: string; risk: 'write' | 'shell'; arguments: Record<string, any> }) =>
          | boolean
          | [boolean]
          | [boolean, string]),
  ): this;

  run(prompt: string, onEvent?: (event: AgentEvent) => void): Promise<RunResult>;
  cancel(): void;
  reset(): void;
  toolNames(): string[];
  history(): Array<Record<string, any>>;
}

export declare function version(): string;

declare const _default: { Agent: typeof Agent; EmbedError: typeof EmbedError; version: typeof version };
export default _default;
