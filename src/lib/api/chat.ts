// Typed wrappers: plain chat + data analysis (llm::commands).

import { invoke, Channel } from "@tauri-apps/api/core";


export interface ContentPart {
  type: "text" | "image_url";
  text?: string;
  image_url?: { url: string };
}

export interface ChatMessage {
  role: "system" | "user" | "assistant" | "tool";
  /** Plain text, or multimodal parts array (text + image_url). */
  content: string | ContentPart[] | null;
}

export const chat = (messages: ChatMessage[], pageContext?: string) =>
  invoke<string>("chat", { messages, pageContext });

/** Streamed chat event, mirrored from Rust `StreamEvent`. */
export type StreamEvent =
  | { kind: "delta"; text: string }
  | { kind: "thinking"; text: string }
  | { kind: "done"; full: string; tool_calls?: unknown[]; truncated?: boolean }
  | { kind: "error"; message: string };

/** Streaming chat. Calls back for each chunk as tokens arrive.
 *  Resolves to the task id (the caller-provided `taskId` when given) so the
 *  caller can cancel this turn via `cancelAgentTask` if the user hits stop. */
export async function chatStream(
  messages: ChatMessage[],
  pageContext: string | undefined,
  onEvent: (e: StreamEvent) => void,
  taskId?: string
): Promise<string> {
  const channel = new Channel<StreamEvent>();
  channel.onmessage = onEvent;
  return invoke<string>("chat_stream", { messages, pageContext, onEvent: channel, taskId });
}


// --- Scene capabilities (Stage A) -------------------------------------------

/** Analyze extracted data with a natural-language instruction. */
export const analyze = (
  data: unknown,
  instructions: string,
  format?: "json" | "text"
) => invoke<string>("analyze", { data, instructions, format });
