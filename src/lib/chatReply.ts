// How the AI sidebar's chat turn ended, and what to show in its bubble when
// it ended without a reply.

/** What the event stream of one chat turn said before it closed. */
export interface TurnEnd {
  /** Any event at all reached us. */
  sawEvent: boolean;
  /** The terminal `done` arrived: the provider finished its reply. */
  sawDone: boolean;
  /** Reasoning frames arrived (the model thought before answering). */
  sawThinking: boolean;
  /** `done` carried `truncated`: the provider stopped at its output limit. */
  truncated: boolean;
}

export interface SettledReply {
  content: string;
  /** The text is the app's own notice, not something the model said — kept
   *  out of the request history and the archived session. */
  hint: boolean;
}

/**
 * The text to leave in the bubble once a chat turn is over. `content` is
 * what the stream put there so far.
 *
 * A turn that ends without a reply is not one thing: the provider said
 * nothing, thought without answering, ran out of output before its first
 * character, or the connection dropped — and a backend that sends no event
 * at all has failed too. They all used to read "(空回复)", which told the
 * user none of it. Provider errors don't get here: those arrive as `error`
 * events and are shown by the caller.
 */
export function settleReply(content: string, end: TurnEnd): SettledReply {
  const hasReply = content.trim().length > 0;
  if (end.sawDone) {
    if (hasReply) {
      return end.truncated
        ? {
            content: `${content}\n\n⚠️ 回复因达到输出长度上限被截断，可能不完整。`,
            hint: false,
          }
        : { content, hint: false };
    }
    if (end.truncated) {
      return {
        content:
          "⚠️ 模型在输出任何正文前就达到了输出长度上限，回复为空（思考过程也占用输出额度）。" +
          "可在设置中调大该模型的「最大输出 tokens」。",
        hint: true,
      };
    }
    if (end.sawThinking) {
      return { content: "（模型只输出了思考过程，没有正文）", hint: true };
    }
    return {
      content: "模型返回了空内容（既没有正文，也没有报错）。可以点「重新生成」再试一次。",
      hint: true,
    };
  }
  // No `done`: the stream closed before the provider finished.
  if (!end.sawEvent) {
    return { content: "出错了：没有收到模型服务的任何输出。", hint: true };
  }
  return hasReply
    ? { content: `${content}\n\n⚠️ 连接中断，回复可能不完整。`, hint: false }
    : { content: "⚠️ 连接中断，模型没有输出正文。", hint: true };
}
