// What the sync bar says about changes that wait to be sent. Pure, so `node --test` can run it.
import type { OutboxStatus } from "./api";

export type OutboxSummary = {
  /** Changes waiting in accounts that can send (no sign-in problem). */
  waiting: number;
  /** A send is running for some account. */
  sending: boolean;
  /** Accounts that cannot send until the user signs in again, with their waiting changes. */
  signIn: { accountId: number; pending: number }[];
  /** Reasons of the changes that were given up on, from every account. */
  dropped: string[];
};

/** Error kinds that only a new sign-in fixes. */
const NEEDS_SIGN_IN = ["needs_login", "needs_scope"];

/** Sums up the outbox of the accounts on screen. */
export function summarizeOutbox(statuses: OutboxStatus[]): OutboxSummary {
  const summary: OutboxSummary = { waiting: 0, sending: false, signIn: [], dropped: [] };
  for (const s of statuses) {
    if (s.sending) summary.sending = true;
    summary.dropped.push(...s.dropped);
    if (s.error && NEEDS_SIGN_IN.includes(s.error.kind)) {
      if (s.pending > 0) summary.signIn.push({ accountId: s.account_id, pending: s.pending });
    } else {
      summary.waiting += s.pending;
    }
  }
  return summary;
}

const changes = (n: number) => (n === 1 ? "1 change" : `${n.toLocaleString()} changes`);

export function waitingText(n: number): string {
  return `${changes(n)} waiting to send.`;
}

export function signInText(n: number): string {
  return `Sign in again to send ${changes(n)}.`;
}

/** "1 change could not be saved" with the first reason, so the user knows why. */
export function droppedText(reasons: string[]): string {
  const first = reasons[0] ?? "";
  return `${changes(reasons.length)} could not be saved.${first ? " " + first : ""}`;
}
