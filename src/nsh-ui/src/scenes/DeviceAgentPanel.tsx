// The device owns the profile, authorization, queue and actions. This sheet
// holds only the selected target, unsaved edits and transient review state.
import { cleanup, computed, effect, List, Scroll, signal, Text, untracked, View } from "nsh";
import { backendConnection, fleetActive, invokeCommand } from "../bridge";
import type { WorkspaceRecord } from "../api";
import { deviceTree } from "../deviceTree";
import { activeWorkspaceKey, composerText, focusPane, navigateScene, openSessionList, selectOpenedWorkspace, runStep, selectSession, workspaces } from "../state";
import {
  managedPage, managedTarget, managedBusy, managedError, managedDraft, managedAction, managedFollowing,
  managedRows, refreshManaged,
} from "../managedSessions";
import { formatCount, formatTimestamp } from "../format";
import { localizeHostError, tr, type MessageKey } from "../i18n";
import { compactLayout, layout, palette, radii, space, textStyle } from "../theme";
import { ModalDialog } from "../ui/overlays";
import { Button, ConfigRow, InlineBanner, InputBox, SegmentedTabs, ToggleSwitch } from "../ui/primitives";

type Rule = {
  id: string; connection: string; path: string[]; target: string; actors: string[];
  enabled: boolean; reply: boolean; require_addressed: boolean;
};
type Verified = {
  account: { login: string };
  repositories: Record<string, { full_name: string; push: boolean }>;
};
type Github = {
  source: "agent" | "gh" | "token"; login: string; mode: "poll" | "webhook" | "both";
  seconds: number; verified?: Verified;
};
type Settings = {
  github: Github;
  version: number; enabled: boolean; paused: boolean; model: string; worker_model: string; workers: number;
  repository: string; project_actors: string; port: number; allow_write: boolean; bindings: Rule[];
};
type Task = {
  ticket: {
    assignment: { ticket: number }; objective: string; revision: number; phase: string; pending: number;
    report?: { summary: string; evidence: string[] };
  };
  attempts: { assignment: { generation: number }; resources?: { session: string; workspace?: string; baseline?: string } }[];
  can_stop: boolean; can_answer: boolean; can_retry: boolean; can_diff: boolean; can_send: boolean;
};
type Message = { seq: number; role: string; text: string; origin?: string; ticket?: number };
type Review = { ticket: number; revision: number; digest: string; base: string; patch: string; repository?: string; branch: string; can_publish: boolean };
type Overview = {
  templates: Rule[]; instance: string; instances: string[]; settings: Settings; error?: string; cursor: string; capabilities: { version: number; managed_sessions?: boolean };
  live?: {
    github?: { state: "starting" | "ready" | "error" | "webhook"; last_success?: number; next?: number; error?: string };
    workspace: string; session: string; revision: number; pending: number; tickets: Task[]; messages: Message[];
    permissions: { permission: string; ticket: number; action: string; resources: unknown; details: unknown }[];
    failed: [number, string][]; channels: { recent_reports: unknown[]; unknown_sends: string[]; uncertain_sessions: string[] };
    deliveries: { ticket: number; revision: number; sha: string; url?: string; branch: string }[];
  };
};
type Intent = { action: string; [key: string]: unknown };
type Tab = "main" | "tasks" | "config";
const selected = signal<{ target: string; name: string; instance: string } | null>(null);
const overview = signal<Overview | null>(null);
const draft = signal<Settings | null>(null);
const review = signal<Review | null>(null);
const tab = signal<Tab>("main");
const busy = signal(false);
const error = signal("");
const instance = signal("");
const message = signal("");
const live = () => overview()?.live;
const token = signal("");
const hookSecret = signal("");
const checked = signal<Verified | null>(null);
function clearCredentials() {
  checked.set(null);
  token.set("");
  hookSecret.set("");
}
function credentials() {
  return {
    token: draft()?.github.source === "token" ? token() : "",
    webhook_secret: draft()?.github.mode !== "poll" ? hookSecret() : "",
  };
}
let sequence = 0;

function close() {
  sequence++;
  clearCredentials();
  selected.set(null);
  overview.set(null);
  review.set(null);
  draft.set(null);
  message.set("");
  busy.set(false);
  error.set("");
}
function call<T>(request: Intent) {
  const { target, instance } = selected()!;
  return invokeCommand<T>("device_agent_control", { ...request, instance }, { target: target || undefined, requireFleet: !!target });
}
function accept(view: Overview, reset: boolean) {
  if (view?.capabilities?.version !== 1) throw new Error(tr("deviceAgent.unsupported"));
  overview.set(view);
  if (reset) { clearCredentials(); draft.set(view.settings); }
  if (!view.live) tab.set("config");
  if (reset && view.capabilities.managed_sessions && selected()) {
    void refreshManaged(selected()!.target).catch(e => { if (overview() === view) error.set(localizeHostError(String(e))); });
  }
}
async function observe(epoch: number) {
  try {
    while (epoch === sequence && live()) {
      const view = await call<Overview | null>({ action: "watch", cursor: overview()!.cursor });
      if (epoch !== sequence) return;
      if (view) accept(view, tab() !== "config");
    }
  } catch (e) {
    if (epoch === sequence) error.set(localizeHostError(String(e)));
  }
}
async function perform(request: Intent, done?: () => void, detected?: (name: string) => void) {
  if (busy() || !selected()) return;
  const epoch = ++sequence;
  busy.set(true);
  error.set("");
  try {
    if (request.action === "check_github") {
      const result = await call<Verified>(request);
      if (epoch === sequence && draft() === request.settings) checked.set(result);
    } else if (request.action === "detect_github") {
      const result = await call<{ name: string }>(request);
      if (epoch === sequence) detected?.(result.name);
    } else if (request.action === "diff") {
      const result = await call<Review>(request);
      if (epoch === sequence) review.set(result);
    } else {
      const result = await call<Overview>(request);
      if (epoch !== sequence) return;
      accept(result, true);
      done?.();
    }
  } catch (e) {
    if (epoch === sequence) error.set(localizeHostError(String(e)));
  } finally {
    if (epoch === sequence) {
      busy.set(false);
      void observe(epoch);
    }
  }
}
export function openDeviceAgent(target: string, name: string, id = "default") {
  close();
  selected.set({ target, name, instance: id });
  instance.set(id);
  tab.set("main");
  void perform({ action: "view" });
}
function openInstance(id: string) {
  const device = selected()!;
  openDeviceAgent(device.target, device.name, id);
}
function send(text: string, clear: () => void, ticket?: number) {
  const id = globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  void perform({ action: "send", text, id, ticket }, clear);
}
const row = { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.sm } as const;
const card = () => ({ gap: space.sm, borderRadius: radii.md, padding: space.md, borderWidth: 1, borderColor: palette().border, minWidth: 0 });
const secondary = () => textStyle("caption", { color: palette().textSecondary });

function ChannelRule(props: { rule: Rule }) {
  // Keep partial input such as a trailing comma in the current editor.
  function change(patch: Partial<Rule>) {
    checked.set(null);
    const form = draft()!;
    draft.set({ ...form, bindings: form.bindings.map(b => b.id === props.rule.id ? { ...b, ...patch } : b) });
  }
  function remove() {
    checked.set(null);
    const form = draft()!;
    draft.set({ ...form, bindings: form.bindings.filter(b => b.id !== props.rule.id) });
  }
  return <View style={card()}>
    <Text style={textStyle("label", { color: palette().text })}>{props.rule.connection}</Text>
    <If when={props.rule.connection === "github"} else={
      <InputBox label={tr("deviceAgent.pathChat")} value={props.rule.path.join("/")}
        onChange={value => change({ path: value.split("/") })} accessibilityLabel="agent-rule-path" />
    }>
      <InputBox label={tr("deviceAgent.pathGit")} value={props.rule.path[0] ?? ""} placeholder="owner/repo"
        onChange={value => change({ path: [value, ...props.rule.path.slice(1)] })} accessibilityLabel="agent-rule-path" />
      <If when={draft()?.repository}>
        <Button label={tr("deviceAgent.detect")} size="sm" disabled={busy()} accessibilityLabel="agent-detect"
          onPress={() => void perform({ action: "detect_github", repository: draft()!.repository }, undefined,
            name => change({ path: [name, ...props.rule.path.slice(1)] }))} />
      </If>
      <InputBox label={tr("deviceAgent.gitScope")} value={props.rule.path.slice(1).join("/")} accessibilityLabel="agent-rule-scope"
        onChange={value => change({ path: [props.rule.path[0] ?? "", ...(value ? value.split("/") : [])] })} />
    </If>
    <InputBox label={tr(props.rule.connection === "github" ? "deviceAgent.logins" : "deviceAgent.members")} value={props.rule.actors.join(",")}
      onChange={value => change({ actors: value.split(",").map(id => id.trim()) })} accessibilityLabel="agent-rule-members" />
    <InputBox label={tr("deviceAgent.target")} value={props.rule.target} onChange={target => change({ target })} />
    <ConfigRow label={tr("deviceAgent.enabled")} divider={false}>
      <ToggleSwitch value={props.rule.enabled} onChange={enabled => change({ enabled })} />
    </ConfigRow>
    <ConfigRow label={tr("deviceAgent.mention")} divider={false}>
      <ToggleSwitch value={props.rule.require_addressed} onChange={require_addressed => change({ require_addressed })} />
    </ConfigRow>
    <ConfigRow label={tr("deviceAgent.reply")} divider={false}>
      <ToggleSwitch value={props.rule.reply} onChange={reply => change({ reply })} />
    </ConfigRow>
    <Button label={tr("deviceAgent.remove")} variant="ghost" onPress={remove} />
  </View>;
}

function GithubForm() {
  const gh = () => draft()!.github;
  const verified = () => checked() ?? (draft() === overview()?.settings ? gh().verified : undefined);
  function edit(patch: Partial<Github>) {
    checked.set(null);
    draft.set({ ...draft()!, github: { ...gh(), ...patch, verified: undefined } });
  }
  return <View style={card()}>
    <Text style={textStyle("label", { color: palette().text })}>{tr("deviceAgent.gitAccount")}</Text>
    <SegmentedTabs size="sm" value={gh().source} options={[
      { value: "agent", label: "gh-agent" }, { value: "gh", label: "gh" }, { value: "token", label: "Token" },
    ]} onChange={value => { token.set(""); edit({ source: value as Github["source"], login: "" }); }} />
    <Text style={secondary()}>{tr(gh().source === "agent" ? "deviceAgent.agentHelp" : gh().source === "gh" ? "deviceAgent.ghHelp" : "deviceAgent.tokenHelp")}</Text>
    <InputBox label={tr("deviceAgent.login")} value={gh().login} onChange={login => edit({ login })} accessibilityLabel="agent-login" />
    <If when={gh().source === "token"}>
      <InputBox masked={true} label="GitHub Token" value={token()} onChange={v => { token.set(v); edit({}); }} />
    </If>
    <SegmentedTabs size="sm" value={gh().mode} options={[
      { value: "poll", label: tr("deviceAgent.poll") }, { value: "webhook", label: "Webhook" }, { value: "both", label: tr("deviceAgent.both") },
    ]} onChange={value => edit({ mode: value as Github["mode"] })} />
    <If when={gh().mode !== "webhook"}>
      <InputBox label={tr("deviceAgent.interval")} value={String(gh().seconds)} onChange={v => edit({ seconds: Number(v) })} />
    </If>
    <If when={gh().mode !== "poll"}>
      <InputBox masked={true} label={tr("deviceAgent.hookSecret")} value={hookSecret()} onChange={v => { hookSecret.set(v); edit({}); }} />
    </If>
    <Text style={secondary()}>{tr("deviceAgent.sharedBot")}</Text>
    <Button label={tr("deviceAgent.check")} disabled={busy()} accessibilityLabel="agent-check"
      onPress={() => void perform({ action: "check_github", settings: draft(), credentials: credentials() })} />
    <If when={verified()}>{v => <View style={{ gap: space.sm }}>
      <Text style={secondary()}>{tr("deviceAgent.verified")} @{v().account.login}</Text>
      <Each of={Object.values(v().repositories)}>
        {repo => <Text style={secondary()}>{repo().full_name} · {tr(repo().push ? "deviceAgent.push" : "deviceAgent.noPush")}</Text>}
      </Each>
    </View>}</If>
  </View>;
}

function SettingsForm() {
  function edit(patch: Partial<Settings>) { checked.set(null); draft.set({ ...draft()!, ...patch }); }
  return <View style={{ gap: space.md }}>
    <View style={row}>
      <InputBox label={tr("deviceAgent.instance")} value={instance()} onChange={value => instance.set(value)}
        accessibilityLabel="agent-instance" style={{ flex: 1 }} />
      <Button label={tr("deviceAgent.open")} disabled={busy()} onPress={() => openInstance(instance())} />
    </View>
    <View style={row}>
      <Each of={overview()?.instances ?? []}>
        {id => <Button label={id()} size="sm" variant="ghost" disabled={busy()} onPress={() => openInstance(id())} />}
      </Each>
    </View>
    <Text style={secondary()}>{tr("deviceAgent.scope")}</Text>
    <If when={overview()?.capabilities.managed_sessions}><FollowOption /></If>
    <InputBox label={tr("deviceAgent.model")} value={draft()!.model} onChange={model => edit({ model })} accessibilityLabel="agent-model" />
    <InputBox label={tr("deviceAgent.worker")} value={draft()!.worker_model} onChange={worker_model => edit({ worker_model })} />
    <InputBox label={tr("deviceAgent.workers")} value={String(draft()!.workers)} onChange={value => edit({ workers: Number(value) })} />
    <InputBox label={tr("deviceAgent.repo")} value={draft()!.repository} onChange={repository => edit({ repository })} accessibilityLabel="agent-project" />
    <ConfigRow label={tr("deviceAgent.write")} divider={false}>
      <ToggleSwitch value={draft()!.allow_write} onChange={allow_write => edit({ allow_write })} accessibilityLabel="agent-write" />
    </ConfigRow>
    <InputBox label={tr("deviceAgent.actors")} value={draft()!.project_actors} placeholder="octocat, feishu:ou_example"
      onChange={project_actors => edit({ project_actors })} />
    <Text style={secondary()}>{tr("deviceAgent.rules")}</Text>

    <Text style={textStyle("label", { color: palette().text })}>{tr("deviceAgent.bindings")}</Text>
    <Each of={draft()?.bindings ?? []} key={rule => rule.id}>
      {rule => <ChannelRule rule={rule()} />}
    </Each>
    <View style={row}>
      <Each of={overview()?.templates ?? []}>
        {rule => <Button label={rule().connection === "github" ? "+ GitHub" : "+ Feishu"}
          accessibilityLabel={`agent-add-${rule().connection}`} onPress={() => {
            const id = globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(36).slice(2)}`;
            edit({ bindings: [...draft()!.bindings, { ...rule(), id }] });
          }} />}
      </Each>
    </View>
    <If when={draft()?.bindings.some(b => b.connection === "github")}><GithubForm /></If>
    <If when={draft()?.bindings.some(b => b.connection === "feishu" || draft()!.github.mode !== "poll")}>
      <InputBox label={tr("deviceAgent.port")} value={String(draft()!.port)} onChange={value => edit({ port: Number(value) })} />
    </If>
    <View style={row}>
      <Button label={tr("deviceAgent.enable")} variant="primary" disabled={busy() || instance() !== selected()?.instance}
        accessibilityLabel="agent-save" onPress={() => void perform({ action: "save", settings: draft(), credentials: credentials() }, () => { if (live()) { tab.set("main"); if (followChoice()) openManaged(live()!.session); } })} />
      <If when={overview()?.settings.enabled}>
        <Button label={tr("deviceAgent.disable")} disabled={busy()} onPress={() => void perform({ action: "disable", version: overview()!.settings.version })} />
      </If>
    </View>
  </View>;
}

async function revealSession(target: string, sessionId: string, fromPanel = false) {
  const connection = backendConnection();
  const panel = selected();
  const data = await refreshManaged(target);
  if (connection !== backendConnection() || (fromPanel && panel !== selected())) return;
  const session = data.rows.find(r => r.sessionId === sessionId);
  if (!session) throw new Error(tr("deviceAgent.unavailable"));
  const opened = fleetActive()
    ? deviceTree().find(d => d.deviceId === target)?.workspaces.some(w => w.workspaceId === session.workspaceId)
    : workspaces().some(w => w.id === session.workspaceId);
  if (!opened) {
    const record = await invokeCommand<WorkspaceRecord>("open_workspace", {
      path: session.workspace, createLocal: true,
    }, { target: target || undefined, requireFleet: !!target });
    if (connection !== backendConnection() || (fromPanel && panel !== selected())) return;
    if (record?.id !== session.workspaceId) throw new Error(tr("workspace.directoryUnavailable"));
    await selectOpenedWorkspace(record, target);
  }
  if (connection !== backendConnection() || (fromPanel && panel !== selected())) return;
  focusPane(0);
  selectSession(sessionId, target, session.workspaceId);
  if (managedTarget()?.row.sessionId !== sessionId || activeWorkspaceKey()?.workspaceId !== session.workspaceId) {
    throw new Error(tr("deviceAgent.unavailable"));
  }
  const follow = managedFollowing();
  if (follow?.target === target && follow.instance === session.instance) follow.seen.add(sessionId);
  if (fromPanel) close();
  navigateScene("sessions");
}

function openManaged(sessionId: string) {
  const panel = selected();
  if (!panel) return;
  void revealSession(panel.target, sessionId, true).catch(e => {
    if (panel === selected()) error.set(localizeHostError(String(e)));
  });
}

// Follow is a per-window navigation choice. Other clients of this device
// should never lose focus when a worker starts.
function watchDirectory(target: string) {
  let stopped = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  cleanup(() => { stopped = true; if (timer !== undefined) clearTimeout(timer); });
  const connection = backendConnection();
  const refresh = async () => {
    try {
      const next = await refreshManaged(target);
      if (stopped || connection !== backendConnection()) return;
      const following = managedFollowing();
      const follow = following?.target === target ? following : null;
      if (follow && !managedBusy() && !managedDraft() && !managedPage()?.permissions.length &&
          !(managedTarget() === null && composerText()) &&
          (!selected() || (followChoice() && tab() === "main" && !busy() && !review()))) {
        const created = next.rows.find(r => r.instance === follow.instance && r.current && r.online &&
          !follow.seen.has(r.sessionId));
        if (created) {
          follow.seen.add(created.sessionId);
          if (selected()) openManaged(created.sessionId);
          else await runStep(() => revealSession(target, created.sessionId));
        }
      }
      if (!stopped) timer = setTimeout(() => void refresh(), follow || next.rows.length ? 3000 : 30000);
    } catch {
      // Older peers do not advertise managed sessions. The panel exposes
      // the explicit error when a user requests the unsupported operation.
      if (!stopped) timer = setTimeout(() => void refresh(), 30000);
    }
  };
  void refresh();
}
function followChoice() {
  const value = managedFollowing();
  return !!value && value.target === selected()?.target && value.instance === selected()?.instance;
}
function FollowOption() {
  return <ConfigRow label={tr("deviceAgent.followNew")} divider={false}>
    <ToggleSwitch value={followChoice()} accessibilityLabel="agent-follow-new" onChange={enabled => {
      const panel = selected();
      if (!panel) return;
      const seen = new Set(managedRows(panel.target).map(r => r.sessionId));
      const existing = live();
      if (existing) {
        seen.add(existing.session);
        for (const t of existing.tickets) for (const a of t.attempts) {
          if (a.resources?.session) seen.add(a.resources.session);
        }
      }
      managedFollowing.set(enabled ? { target: panel.target, instance: panel.instance, seen } : null);
    }} />
  </ConfigRow>;
}

export function ManagedHeader() {
  const session = () => managedPage()?.row ?? managedTarget()?.row;
  const main = () => managedRows(managedTarget()?.target ?? "").find(r => r.instance === session()?.instance && !r.ticket);
  return <View style={{ ...row, paddingHorizontal: space.md, paddingVertical: space.sm }}>
    <If when={compactLayout()}>
      <Button size="sm" label={tr("common.back")} onPress={() => openSessionList()} />
    </If>
    <View style={{ flex: 1, minWidth: 0 }}>
      <Text style={textStyle("label", { color: palette().text })}>{session()?.title}</Text>
      <Text style={secondary()}>{session()?.workspace}</Text>
    </View>
    <Text style={secondary()}>{session()?.running ? tr("deviceAgent.Running") : session()?.phase ? tr(`deviceAgent.${session()?.phase}` as MessageKey) : ""}</Text>
    <If when={session()?.ticket ? main() : undefined}>
      {entry => <Button size="sm" label={tr("deviceAgent.main")} accessibilityLabel="managed-main"
        onPress={() => void runStep(() => revealSession(managedTarget()!.target, entry().sessionId))} />}
    </If>
    <Button size="sm" label={tr("deviceAgent.manage")} accessibilityLabel="managed-control" onPress={() => {
      const current = managedTarget();
      if (current) openDeviceAgent(current.target, deviceTree().find(d => d.deviceId === current.target)?.name ?? tr("device.thisDevice"), current.row.instance);
    }} />
  </View>;
}

export function ManagedComposer() {
  const session = () => managedPage()?.row;
  return <View style={{ padding: space.md, gap: space.sm, width: "100%", maxWidth: layout.conversationWidth, alignSelf: "center" }}>
    <If when={managedError()}>{msg => <InlineBanner tone="danger" message={msg()} />}</If>
    <Each of={managedPage()?.permissions ?? []} key={p => p.permission}>
      {p => <View style={card()}>
        <If when={p().action === "RunTests"}><InlineBanner tone="danger" message={tr("deviceAgent.runTestsWarning")} /></If>
        <Scroll style={{ maxHeight: 160, minHeight: 0 }} scrollbar={true}>
          <Text style={secondary()}>{p().action} · {JSON.stringify(p().resources)}</Text>
          <Text style={textStyle("mono", { color: palette().text })}>{JSON.stringify(p().details)}</Text>
        </Scroll>
        <View style={row}>
          <Button label={tr("deviceAgent.allow")} disabled={managedBusy()} accessibilityLabel="managed-approve"
            onPress={() => void managedAction({ id: p().permission, approve: true })} />
          <Button label={tr("deviceAgent.deny")} disabled={managedBusy()} onPress={() => void managedAction({ id: p().permission, approve: false })} />
        </View>
      </View>}
    </Each>
    <If when={session()?.canSend} else={<If when={session()}><Text style={secondary()}>{tr("deviceAgent.readOnly")}</Text></If>}>
      <View style={row}>
        <InputBox multiline minHeight={56} style={{ flex: 1 }} accessibilityLabel="managed-input"
          value={managedDraft()} onChange={v => managedDraft.set(v)}
          placeholder={tr(session()?.canAnswer ? "deviceAgent.answer" : session()?.ticket ? "deviceAgent.follow" : "deviceAgent.message")} />
        <Button variant="primary" label={tr("common.send")} disabled={managedBusy() || !managedDraft().trim()} accessibilityLabel="managed-send"
          onPress={() => void managedAction()} />
      </View>
    </If>
  </View>;
}

function Inbox() {
  return <If when={overview()?.capabilities.managed_sessions} else={<LegacyInbox />}>
    <View style={{ gap: space.md }}>
      <View style={card()}>
        <Text style={secondary()}>{live()?.workspace}</Text>
        <Button label={tr("deviceAgent.openMain")} variant="primary" accessibilityLabel="agent-open-main"
          onPress={() => openManaged(live()!.session)} />
        <FollowOption />
      </View>
      <List<Task> viewport="parent" each={live()?.tickets ?? []} estimatedItemSize={80}
        keyExtractor={task => String(task.ticket.assignment.ticket)} contentStyle={{ gap: space.sm }}>
        {item => <View style={card()}>
          <Text style={secondary()}>#{item().ticket.assignment.ticket} · {tr(`deviceAgent.${item().ticket.phase}` as MessageKey)}</Text>
          <Text style={textStyle("body", { color: palette().text })}>{item().ticket.objective}</Text>
          <If when={item().attempts.at(-1)?.resources?.session}>{session =>
            <Button label={tr("deviceAgent.openWorker")} accessibilityLabel={`agent-worker-${session()}`} onPress={() => openManaged(session())} />
          }</If>
        </View>}
      </List>
    </View>
  </If>;
}

// A connected device may run a build without managed transcript reads.
function LegacyInbox() {
  return <View style={{ gap: space.md }}>
    <Text style={secondary()}>{live()?.workspace} · {live()?.session}</Text>
    <InputBox multiline minHeight={68} value={message()} placeholder={tr("deviceAgent.message")}
      accessibilityLabel="agent-message" onChange={text => message.set(text)} />
    <View style={row}>
      <Button label={tr("common.send")} variant="primary" disabled={busy() || !message().trim()} accessibilityLabel="agent-send"
        onPress={() => send(message(), () => message.set(""))} />
      <Text style={secondary()}>{tr("deviceAgent.pending")} · {formatCount(live()?.pending ?? 0)}</Text>
    </View>
    <List<Message> viewport="parent" each={live()?.messages ?? []} estimatedItemSize={88} keyExtractor={m => String(m.seq)}
      contentStyle={{ gap: space.sm }} empty={<Text style={secondary()}>{tr("deviceAgent.empty")}</Text>}>
      {item => <View style={card()}>
        <Text style={secondary()}>{item().role} {item().origin ?? ""} {item().ticket ? `#${item().ticket}` : ""}</Text>
        <Text style={textStyle("body", { color: palette().text })}>{item().text}</Text>
      </View>}
    </List>
  </View>;
}

function TicketCard(props: { task: Task }) {
  const ticket = () => props.task.ticket;
  const id = () => ticket().assignment.ticket;
  const input = signal("");
  const detail = signal(false);
  return <View style={card()} accessibilityLabel={`agent-task-${id()}`}>
    <Text style={textStyle("label", { color: palette().text })}>#{id()} · {tr(`deviceAgent.${ticket().phase}` as MessageKey)} · {formatCount(ticket().pending)} {tr("deviceAgent.pending")}</Text>
    <Text style={textStyle("body", { color: palette().text })}>{ticket().objective}</Text>
    <If when={ticket().report}>{report => <Text style={secondary()}>{report().summary}</Text>}</If>
    <View style={row}>
      <If when={overview()?.capabilities.managed_sessions ? props.task.attempts.at(-1)?.resources?.session : undefined}>
        {id => <Button size="sm" label={tr("deviceAgent.openWorker")} accessibilityLabel={`agent-open-${id()}`} onPress={() => openManaged(id())} />}
      </If>
      <Button size="sm" variant="ghost" label={tr("deviceAgent.attempts")} onPress={() => detail.set(!detail())} />
      <If when={props.task.can_diff}>
        <Button size="sm" label={tr("deviceAgent.review")} disabled={busy()} onPress={() => void perform({ action: "diff", ticket: id() })} />
      </If>
      <If when={props.task.can_stop}>
        <Button size="sm" label={tr("common.stop")} disabled={busy()} accessibilityLabel={`agent-stop-${id()}`} onPress={() => void perform({ action: "stop", ticket: id() })} />
      </If>
      <If when={props.task.can_retry}>
        <Button size="sm" label={tr("common.retry")} disabled={busy()} onPress={() => void perform({ action: "retry", ticket: id(), revision: ticket().revision })} />
      </If>
    </View>
    <If when={detail()}>
      <Each of={props.task.attempts}>
        {a => <View style={{ gap: space.sm }}>
          <Text style={secondary()}>#{a().assignment.generation} · {a().resources?.session} · {a().resources?.workspace} · {a().resources?.baseline}</Text>
          <If when={overview()?.capabilities.managed_sessions ? a().resources?.session : undefined}>
            {id => <Button size="sm" label={tr("deviceAgent.openWorker")} onPress={() => openManaged(id())} />}
          </If>
        </View>}
      </Each>
      <Text style={secondary()}>{ticket().report?.evidence.join("\n")}</Text>
    </If>
    <If when={props.task.can_send}>
      <InputBox value={input()} onChange={value => input.set(value)} placeholder={tr(props.task.can_answer ? "deviceAgent.answer" : "deviceAgent.follow")} />
      <View style={row}>
        <Button size="sm" disabled={busy() || !input().trim()} label={tr(props.task.can_answer ? "deviceAgent.answer" : "deviceAgent.follow")}
          onPress={() => props.task.can_answer
            ? void perform({ action: "answer", ticket: id(), revision: ticket().revision, text: input() }, () => input.set(""))
            : send(input(), () => input.set(""), id())} />
      </View>
    </If>
  </View>;
}

function UncertainSend(props: { id: string }) {
  const receipt = signal("");
  return <View style={card()}>
    <Text style={secondary()}>{props.id}</Text>
    <InputBox label={tr("deviceAgent.receipt")} value={receipt()} onChange={text => receipt.set(text)} />
    <View style={row}>
      <Button disabled={busy() || !receipt().trim()} label={tr("deviceAgent.sent")}
        onPress={() => void perform({ action: "resolve", id: props.id, receipt: receipt() })} />
      <Button disabled={busy()} label={tr("deviceAgent.retrySend")}
        onPress={() => void perform({ action: "resolve", id: props.id, receipt: null })} />
    </View>
  </View>;
}
function Tasks() {
  const channels = signal(false);
  return <View style={{ gap: space.md }}>
    <Each of={live()?.channels.unknown_sends ?? []} key={id => id}>
      {id => <UncertainSend id={id()} />}
    </Each>
    <Each of={live()?.channels.uncertain_sessions ?? []}>
      {id => <InlineBanner tone="warning" message={id()} actionLabel={tr("deviceAgent.skip")}
        onAction={() => void perform({ action: "skip", id: id() })} />}
    </Each>
    <Each of={live()?.failed ?? []}>
      {item => <InlineBanner tone="warning" title={tr("deviceAgent.failed")} message={item()[1]} actionLabel={tr("common.retry")}
        onAction={() => void perform({ action: "requeue", effect: item()[0], revision: live()?.revision })} />}
    </Each>
    <Each of={live()?.deliveries ?? []}>
      {item => <View style={card()}>
        <Text style={secondary()}>#{item().ticket} · {item().url ?? item().branch} · {item().sha}</Text>
        <If when={!item().url}>
          <Button label={tr("deviceAgent.reconcile")} disabled={busy()} onPress={() => void perform({ action: "reconcile", ticket: item().ticket, revision: item().revision })} />
        </If>
      </View>}
    </Each>
    <List<Task> viewport="parent" each={live()?.tickets ?? []} estimatedItemSize={208} keyExtractor={t => String(t.ticket.assignment.ticket)}
      contentStyle={{ gap: space.sm }} empty={<Text style={secondary()}>{tr("deviceAgent.noTasks")}</Text>}>
      {item => <TicketCard task={item()} />}
    </List>
    <Button label={tr("deviceAgent.channel")} variant="ghost" onPress={() => channels.set(!channels())} />
    <If when={channels()}><Text style={secondary()}>{JSON.stringify(live()?.channels, null, 2)}</Text></If>
  </View>;
}
function ReviewPane() {
  return <View style={{ gap: space.md }}>
    <Text style={secondary()}>#{review()?.ticket} · {review()?.repository} · {review()?.branch} · {review()?.base}</Text>
    <Text style={textStyle("mono", { color: palette().text })}>{review()?.patch || tr("deviceAgent.noDiff")}</Text>
    <If when={review()?.can_publish} else={<Text style={secondary()}>{tr("deviceAgent.blocked")}</Text>}>
      <Button label={tr("deviceAgent.publish")} variant="primary" disabled={busy()} accessibilityLabel="agent-publish"
        onPress={() => void perform({ action: "publish", ticket: review()!.ticket, revision: review()!.revision, digest: review()!.digest }, () => review.set(null))} />
    </If>
    <Button label={tr("common.cancel")} disabled={busy()} onPress={() => review.set(null)} />
  </View>;
}
export function DeviceAgentSheet() {
  cleanup(close);
  const targets = computed(() => JSON.stringify(deviceTree().map(n => fleetActive() ? n.deviceId : "")));
  effect(() => {
    backendConnection();
    managedFollowing();
    const devices = JSON.parse(targets()) as string[];
    untracked(() => { for (const target of devices) watchDirectory(target); });
  });
  return <ModalDialog open={!!selected()} size="lg" title={`${tr("deviceAgent.title")} · ${selected()?.name ?? ""} / ${selected()?.instance ?? ""}`}
    accessibilityLabel="device-agent-sheet" onClose={close}>
    <View style={{ maxWidth: layout.pageWidth, minWidth: 0, gap: space.md }}>
      <View style={row}>
        <If when={live() && !review()}>
          <SegmentedTabs size="sm" value={tab()} options={["main", "tasks", "config"].map(value => ({
            value, label: tr(`deviceAgent.${value}` as MessageKey), accessibilityLabel: `agent-tab-${value}`,
          }))} onChange={value => tab.set(value as Tab)} />
          <Button size="sm" label={tr(overview()?.settings.paused ? "deviceAgent.resume" : "deviceAgent.pause")} disabled={busy()}
            onPress={() => void perform({ action: "pause", version: overview()!.settings.version, paused: !overview()!.settings.paused })} />
        </If>
        <Button size="sm" variant="ghost" label={tr("common.refresh")} disabled={busy()} onPress={() => { review.set(null); void perform({ action: "view" }); }} />
      </View>
      <If when={error() || overview()?.error}>{notice => <InlineBanner tone="danger" message={notice()} />}</If>
      <If when={live()?.github}>{gh => <View style={{ gap: space.sm }}>
        <Text style={secondary()}>GitHub · {tr(`deviceAgent.git_${gh().state}` as MessageKey)}
          {gh().last_success ? ` · ${tr("deviceAgent.last")} ${formatTimestamp(gh().last_success! * 1000)}` : ""}
          {gh().next ? ` · ${tr("deviceAgent.next")} ${formatTimestamp(gh().next! * 1000)}` : ""}</Text>
        <If when={gh().error}>{reason => <InlineBanner tone="warning" message={reason()} />}</If>
      </View>}</If>
      <If when={overview()?.settings.paused}><InlineBanner tone="warning" message={tr("deviceAgent.paused")} /></If>
      <Each of={live()?.permissions ?? []} key={p => p.permission}>
        {p => <View style={card()}>
          <Text style={secondary()}>#{p().ticket} · {p().action}</Text>
          <If when={p().action === "RunTests"}><InlineBanner tone="danger" message={tr("deviceAgent.runTestsWarning")} /></If>
          <Text style={textStyle("mono", { color: palette().text })}>{JSON.stringify([p().resources, p().details], null, 2)}</Text>
          <View style={row}>
            <Button label={tr("deviceAgent.allow")} disabled={busy()} onPress={() => void perform({ action: "permit", id: p().permission, approve: true })} />
            <Button label={tr("deviceAgent.deny")} disabled={busy()} onPress={() => void perform({ action: "permit", id: p().permission, approve: false })} />
          </View>
        </View>}
      </Each>
      <If when={review()} else={<>
        <If when={tab() === "config" && draft()}><SettingsForm /></If>
        <If when={tab() === "main" && live()}><Inbox /></If>
        <If when={tab() === "tasks" && live()}><Tasks /></If>
      </>}><ReviewPane /></If>
    </View>
  </ModalDialog>;
}
