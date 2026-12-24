// Native sessions use the standard composer. Older peers, standalone sessions
// and a second host reading over IPC expose a separate control surface.
import { batch, cleanup, signal } from "nsh";
import { backendConnection, invokeCommand } from "./bridge";
import type { TranscriptTurnView } from "./api";
import { localizeHostError, tr } from "./i18n";

export type ManagedRow = {
  sessionId: string; instance: string; workspaceId: string; workspace: string;
  title: string; ticket?: number; generation?: number; current: boolean;
  directAgent?: string; product?: boolean; proxy?: boolean; running: boolean; online: boolean; phase?: string;
  canSend: boolean; canAnswer: boolean; revision: number;
};
type ManagedPage = {
  row: ManagedRow; turns: TranscriptTurnView[]; earlier: boolean; cursor: string;
  permissions: { permission: string; action: string; resources: unknown; details: unknown }[];
};
type TailUpdate = Omit<ManagedPage, "turns" | "earlier"> & { tail: TranscriptTurnView };
type Directory = { version: number; rows: ManagedRow[] };
type Target = { target: string; row: ManagedRow };
const directories = signal<Record<string, Directory>>({});
let owner: ReturnType<typeof backendConnection> | undefined;
const pending = new Map<string, Promise<Directory>>();
export const managedTarget = signal<Target | null>(null);
export const managedPage = signal<ManagedPage | null>(null);
export const managedError = signal("");
export const managedRefresh = signal(0);
export const managedLoadingEarlier = signal(false);
export const managedBusy = signal(false);
export const managedDraft = signal("");
export const managedFollowing = signal<{ target: string; instance: string; seen: Set<string> } | null>(null);
let epoch = 0;
let readError = "";

function request<T>(target: string, args: Record<string, unknown>) {
  return invokeCommand<T>("device_superagent_control", args, { target: target || undefined, requireFleet: !!target });
}
export function managedRows(target: string): ManagedRow[] {
  const data = directories();
  return backendConnection() === owner ? data[target]?.rows ?? [] : [];
}
export function managedRow(target: string, id: string) {
  return managedRows(target).find(r => r.sessionId === id);
}
export function directConversation(row?: ManagedRow) {
  return Boolean(row?.product && row.directAgent && !row.proxy);
}
export function refreshManaged(target: string): Promise<Directory> {
  const connection = backendConnection();
  if (owner !== connection) {
    owner = connection;
    pending.clear();
    directories.set({});
    managedFollowing.set(null);
    selectManaged(null);
  }
  const ongoing = pending.get(target);
  if (ongoing) return ongoing;
  const reading = request<Directory>(target, { action: "session_catalog" }).then(result => {
    if (connection !== backendConnection() || result?.version !== 1 || !Array.isArray(result.rows)) {
      throw new Error(tr("deviceSuperAgent.unsupported"));
    }
    directories.update(all => ({ ...all, [target]: result }));
    return result;
  }).finally(() => { if (pending.get(target) === reading) pending.delete(target); });
  pending.set(target, reading);
  return reading;
}

export function selectManaged(next: Target | null) {
  epoch++;
  batch(() => {
    readError = "";
    managedTarget.set(next);
    managedPage.set(null);
    managedError.set("");
    managedLoadingEarlier.set(false);
    managedBusy.set(false);
    managedDraft.set("");
  });
}
export function managedCurrentRow() {
  const selected = managedTarget();
  return selected && !usesManagedTranscript() ? managedRow(selected.target, selected.row.sessionId) : managedPage()?.row;
}
export function usesManagedTranscript() {
  const selected = managedTarget();
  return !!selected && (!selected.row.product || !!selected.row.proxy);
}
export function observeManaged(selected: Target) {
  const current = epoch;
  const connection = backendConnection();
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const valid = () => !stopped && epoch === current && connection === backendConnection();
  cleanup(() => { stopped = true; if (timer !== undefined) clearTimeout(timer); });
  const poll = async () => {
    if (!valid()) return;
    let delay = 1800;
    try {
      const next = await request<ManagedPage | TailUpdate | null>(selected.target, {
        action: "session_page", instance: selected.row.instance, session: selected.row.sessionId, cursor: managedPage()?.cursor,
      });
      if (!valid()) return;
      if (next) {
        if (next.row?.sessionId !== selected.row.sessionId) throw new Error(tr("deviceSuperAgent.unsupported"));
        const previous = managedPage();
        if ("tail" in next) {
          if (!previous || previous.turns.at(-1)?.turnId !== next.tail.turnId) throw new Error(tr("deviceSuperAgent.unavailable"));
          managedPage.set({ row: next.row, cursor: next.cursor, permissions: next.permissions,
            earlier: previous.earlier, turns: [...previous.turns.slice(0, -1), next.tail] });
        } else {
          // Keep earlier pages when a settled native turn replaces the live tail.
          const start = next.turns[0]?.turnIndex;
          if (previous && start !== undefined && next.earlier) {
            const prefix = previous.turns.filter(turn => turn.turnIndex < start);
            if (prefix.length) {
              next.turns = [...prefix, ...next.turns];
              next.earlier = previous.earlier;
            }
          }
          managedPage.set(next);
        }
      }
      if (readError && managedError() === readError) managedError.set("");
      readError = "";
      if (managedPage()?.row.running) delay = 350;
    } catch (e) {
      if (valid()) {
        readError = localizeHostError(String(e));
        managedError.set(readError);
      }
    }
    if (valid()) timer = setTimeout(() => void poll(), delay);
  };
  void poll();
}
export async function earlierManaged() {
  const current = epoch;
  const selected = managedTarget();
  const page = managedPage();
  if (!selected || !page?.earlier || managedLoadingEarlier()) return;
  managedLoadingEarlier.set(true);
  try {
    const older = await request<ManagedPage>(selected.target, {
      action: "session_page", instance: selected.row.instance, session: selected.row.sessionId, before: page.turns[0]?.turnIndex,
    });
    if (epoch !== current) return;
    managedPage.update(latest => latest && { ...latest, turns: [...older.turns, ...latest.turns], earlier: older.earlier });
  } catch (e) {
    if (current === epoch) managedError.set(localizeHostError(String(e)));
  } finally {
    if (current === epoch) managedLoadingEarlier.set(false);
  }
}
export async function managedAction(approval?: { id: string; approve: boolean }) {
  const selected = managedTarget();
  const row = managedCurrentRow();
  if (!selected || !row || managedBusy() || (!usesManagedTranscript() && approval)) return;
  const current = epoch;
  const text = managedDraft();
  managedBusy.set(true);
  managedError.set("");
  try {
    await request(selected.target, {
      instance: selected.row.instance,
      ...(approval ? { action: "permit", ...approval } : {
        action: row.directAgent ? "session_chat" : "session_input", session: selected.row.sessionId, text,
        id: globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(36).slice(2)}`,
        revision: !row.directAgent && row.canAnswer ? row.revision : undefined,
      }),
    });
    if (current !== epoch) return;
    if (!approval && text === managedDraft()) managedDraft.set("");
    if (!usesManagedTranscript()) await refreshManaged(selected.target);
    else managedRefresh.update(n => n + 1);
  } catch (e) {
    if (current === epoch) managedError.set(localizeHostError(String(e)));
  } finally {
    if (current === epoch) managedBusy.set(false);
  }
}
