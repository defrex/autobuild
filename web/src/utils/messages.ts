import type { Message } from "../api/types";

/**
 * Merges incoming messages into an existing list by message `id`, updating any
 * existing entry with the same `id` and returning a new array sorted ascending
 * by `id`.
 */
export function mergeMessagesById(
  existing: readonly Message[],
  incoming: readonly Message[],
): Message[] {
  if (incoming.length === 0) {
    return existing.length === 0 ? [] : [...existing];
  }
  const byId = new Map<number, Message>();
  for (const msg of existing) {
    byId.set(msg.id, msg);
  }
  for (const msg of incoming) {
    byId.set(msg.id, msg);
  }
  return Array.from(byId.values()).sort((a, b) => a.id - b.id);
}

export function highestMessageId(messages: readonly Message[]): number {
  let maxId = 0;
  for (const msg of messages) {
    if (msg.id > maxId) {
      maxId = msg.id;
    }
  }
  return maxId;
}
