// The device owns the profile, authorization, queue and actions. This sheet
// holds only the selected target, unsaved edits and transient review state.
import { cleanup, computed, effect, List, Scroll, signal, Text, untracked, View } from "nsh";
import { backendConnection, fleetActive, invokeCommand } from "../bridge";
import type { WorkspaceRecord } from "../api";
import { deviceTree } from "../deviceTree";
import { activeSessionDevice, activeSessionId, activeWorkspaceKey, loadTurns, composerText, focusPane, navigateScene, selectOpenedWorkspace, runStep, selectSession, workspaces } from "../state";
import {
  managedPage, managedTarget, managedBusy, managedError, managedDraft, managedAction, managedFollowing,
  type ManagedRow, managedRows, managedCurrentRow, refreshManaged, selectManaged,
} from "../managedSessions";
import { formatCount, formatTimestamp } from "../format";
import { localizeHostError, tr, type MessageKey } from "../i18n";
import { layout, palette, radii, space, textStyle } from "../theme";
import { ModalDialog, SelectDropdown } from "../ui/overlays";
import { Button, ConfigRow, InlineBanner, InputBox, SegmentedTabs, ToggleSwitch } from "../ui/primitives";

type Rule = {
  id: string; connection: string; path: string[]; readonly target: string; actors: string[];
  enabled: boolean; reply: boolean; require_addressed: boolean;
};
type Verified = {
  account: { login: string };
  repositories: Record<string, { full_name: string; push: boolean }>;
};
type GithubAccounts = {
  accounts: { login: string }[];
  selected: string;
  status: "ready" | "missing" | "signed_out" | "invalid" | "choose";
};
type Github = {
  identity?: boolean;
  login: string; mode: "poll" | "webhook" | "both";
  seconds: number; verified?: Verified;
};
type DirectoryItem = { id: string; name: string; tenant_key: string };
type Directory = { bot: { name: string; open_id: string }; items: DirectoryItem[]; more: boolean };
type Peer = { chat: string; actor: string };
type PairStatus = { peer?: Peer; tenant?: string; pending?: boolean };
type Pairing = PairStatus & { rule: string; id: string; code: string; bot: Directory["bot"]; confirmed?: boolean };
type Feishu = { direct?: Record<string, Peer>; mode: "socket" | "webhook"; app_id: string; verified?: { bot: Directory["bot"]; tenant: string }; labels?: Record<string, string> };
type Settings = {
  feishu?: Feishu;
  github: Github;
  version: number; enabled: boolean; paused: boolean; model: string; worker_model: string; workers: number;
  work_root: string; dispatch_bindings: string[];
  port: number; bindings: Rule[];
};
type Task = {
  ticket: {
    assignment: { ticket: number }; objective: string; revision: number; phase: string; pending: number;
    report?: { summary: string; evidence: string[] };
  };
  can_resume?: boolean;
  attempts: { can_cleanup?: boolean; available?: boolean; assignment: { generation: number }; resources?: { session: string; workspace?: string; baseline?: string } }[];
  can_stop: boolean; can_answer: boolean; can_retry: boolean; can_diff: boolean; can_send: boolean;
};
type Message = { seq: number; role: string; text: string; origin?: string; ticket?: number };
type Review = { ticket: number; revision: number; digest: string; base: string; patch: string; repository?: string; branch: string; worker_delivery?: boolean; can_publish: boolean };
type Overview = {
  dispatch_new_bindings?: boolean;
  templates: Rule[]; instance: string; instances: string[]; settings: Settings; error?: string; cursor: string; capabilities: { version: number; managed_sessions?: boolean; task_directories?: boolean; owner_dispatch?: boolean; feishu_socket?: boolean; feishu_pairing?: boolean; github_accounts?: boolean };
  live?: {
    feishu?: { state: "starting" | "ready" | "error"; error?: string };
    github?: { state: "starting" | "ready" | "error" | "webhook" | "identity"; last_success?: number; next?: number; error?: string };
    workspace: string; session: string; revision: number; pending: number; tickets: Task[]; messages: Message[];
    permissions: { permission: string; ticket: number; action: string; resources: unknown; details: unknown }[];
    failed: [number, string][]; channels: { recent_reports: unknown[]; unknown_sends: string[]; uncertain_sessions: string[] };
    deliveries: { ticket: number; revision: number; sha: string; url?: string; branch: string; archived: boolean }[];
  };
};
type Intent = { action: string; [key: string]: unknown };
type Tab = "main" | "tasks" | "config";
const selected = signal<{ target: string; name: string; instance: string } | null>(null);
const overview = signal<Overview | null>(null);
const draft = signal<Settings | null>(null);
const review = signal<Review | null>(null);
const tab = signal<Tab>("main");
const focusedTicket = signal<number | null>(null);
const busy = signal(false);
const error = signal("");
const instance = signal("");
const message = signal("");
const live = () => overview()?.live;
const githubAccounts = signal<GithubAccounts | null>(null);
const hookSecret = signal("");
const checked = signal<Verified | null>(null);
function clearCredentials() {
  clearFeishu();
  checked.set(null);
  githubAccounts.set(null);
  hookSecret.set("");
}
const githubInbox = () => !!draft()?.bindings.some(b => b.connection === "github");
const usesGithub = () => githubInbox() || !!draft()?.github.identity;
const githubReady = () => !usesGithub() || githubAccounts()?.status === "ready";
function githubWebhook() {
  return githubInbox() && draft()?.github.mode !== "poll" && hookSecret()
    ? { github_webhook_secret: hookSecret() } : {};
}
let sequence = 0;

function close() {
  sequence++;
  clearCredentials();
  selected.set(null);
  focusedTicket.set(null);
  overview.set(null);
  review.set(null);
  draft.set(null);
  message.set("");
  busy.set(false);
  error.set("");
}
function call<T>(request: Intent) {
  const { target, instance } = selected()!;
  return invokeCommand<T>("device_superagent_control", { ...request, instance }, { target: target || undefined, requireFleet: !!target });
}
function accept(view: Overview, reset: boolean) {
  if (view?.capabilities?.version !== 1) throw new Error(tr("deviceSuperAgent.unsupported"));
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
async function perform<T = Directory>(request: Intent, done?: () => void, found?: (result: T) => void) {
  if (busy() || !selected()) return;
  const epoch = ++sequence;
  busy.set(true);
  error.set("");
  try {
    if (found) {
      const result = await call<T>(request);
      if (epoch === sequence) found(result);
    } else if (request.action === "check_github") {
      const result = await call<Verified>(request);
      if (epoch === sequence && draft() === request.settings) checked.set(result);
    } else if (request.action === "diff") {
      const result = await call<Review>(request);
      if (epoch === sequence) review.set(result);
    } else {
      const result = await call<Overview>(request);
      if (epoch !== sequence) return;
      if (request.action === "save") pairing.set(null);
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
export function openDeviceSuperAgent(target: string, name: string, id = "default") {
  close();
  selected.set({ target, name, instance: id });
  instance.set(id);
  tab.set("main");
  void perform({ action: "view" });
}
function openInstance(id: string) {
  const device = selected()!;
  openDeviceSuperAgent(device.target, device.name, id);
}
function send(text: string, clear: () => void, ticket?: number) {
  const id = globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(36).slice(2)}`;
  void perform({ action: "send", text, id, ticket }, clear);
}
const row = { flexDirection: "row", flexWrap: "wrap", alignItems: "center", gap: space.sm } as const;
const card = () => ({ gap: space.sm, borderRadius: radii.md, padding: space.md, borderWidth: 1, borderColor: palette().border, minWidth: 0 });
const secondary = () => textStyle("caption", { color: palette().textSecondary });

const feishuSecret = signal("");
const directory = signal<(Directory & { rule: string; chat?: string }) | null>(null);
const feishuNames = signal<Record<string, string>>({});
const feishu = () => draft()?.feishu;
const socket = () => !!overview()?.capabilities.feishu_socket && feishu()?.mode === "socket";
const pairing = signal<Pairing | null>(null);
const needsPairing = () => Object.values(feishu()?.direct ?? {}).some(peer => !peer.actor);
function setChatKind(rule: string, direct: boolean, peer?: Peer) {
  const form = draft()!;
  const peers = { ...form.feishu!.direct };
  if (direct) peers[rule] = peer ?? { chat: "", actor: "" };
  else delete peers[rule];
  draft.set({ ...form, feishu: { ...form.feishu!, direct: peers },
    // Keep a new binding's draft choice through pairing. Replacing a saved
    // chat or peer still requires a fresh grant for the new recipient.
    dispatch_bindings: overview()?.settings.bindings.some(b => b.id === rule)
      ? form.dispatch_bindings.filter(id => id !== rule) : form.dispatch_bindings,
    bindings: form.bindings.map(b => b.id === rule ? { ...b, path: peer ? [peer.chat] : [],
      actors: peer ? [peer.actor] : [], require_addressed: false } : b) });
}
function cancelPairing() {
  const p = pairing();
  pairing.set(null);
  if (p?.confirmed && feishu()?.direct?.[p.rule]) setChatKind(p.rule, true);
  if (p && selected()) void call({ action: "feishu_pair_cancel", id: p.id }).catch(() => {});
}
function clearFeishu() {
  cancelPairing();
  feishuSecret.set("");
  directory.set(null);
  feishuNames.set({});
}
function lookup(rule: string, chat?: string, query = "") {
  const app_id = feishu()!.app_id;
  const secret = feishuSecret();
  directory.set(null);
  void perform({ action: "feishu_directory", app_id, secret, chat, query }, undefined, result => {
    if (socket() && feishu()?.app_id === app_id && feishuSecret() === secret &&
        draft()?.bindings.some(b => b.id === rule && (!chat || b.path[0] === chat))) {
      directory.set({ ...result, chat, rule });
    }
  });
}
function FeishuForm() {
  const bot = () => pairing()?.bot ?? directory()?.bot ?? feishu()?.verified?.bot;
  const group = () => draft()?.bindings.find(b => b.connection === "feishu" && !feishu()?.direct?.[b.id]);
  function edit(patch: Partial<Feishu>) {
    directory.set(null);
    const form = draft()!;
    draft.set({ ...form, feishu: { ...form.feishu!, ...patch, verified: undefined } });
  }
  return <View style={card()}>
    <Text style={textStyle("label", { color: palette().text })}>{tr("deviceSuperAgent.feishuApp")}</Text>
    <If when={!Object.keys(feishu()?.direct ?? {}).length}>
      <SegmentedTabs size="sm" value={feishu()!.mode} options={[
        { value: "socket", label: tr("deviceSuperAgent.socket") }, { value: "webhook", label: "Webhook" },
      ]} onChange={value => { clearFeishu(); edit({ mode: value as Feishu["mode"] }); }} />
    </If>
    <If when={socket()} else={<Text style={secondary()}>{tr("deviceSuperAgent.feishuHook")}</Text>}>
      <Text style={secondary()}>{tr("deviceSuperAgent.socketHelp")}</Text>
      <InputBox label="App ID" placeholder="cli_…" value={feishu()!.app_id} accessibilityLabel="fs-app"
        onChange={app_id => { clearFeishu(); edit({ app_id }); }} />
      <InputBox label="App Secret" masked={true} value={feishuSecret()} accessibilityLabel="fs-secret"
        placeholder={tr("deviceSuperAgent.keepSecret")} onChange={v => { cancelPairing(); feishuSecret.set(v); edit({}); }} />
      <View style={row}>
        <If when={group()}>
          <Button label={tr("deviceSuperAgent.checkGroups")} disabled={busy() || !feishu()?.app_id.trim()}
            accessibilityLabel="fs-check" onPress={() => lookup(group()!.id)} />
        </If>
        <If when={bot()}>{b => <Text style={secondary()}>{tr("deviceSuperAgent.verified")} {b().name} · {b().open_id}</Text>}</If>
      </View>
      <If when={feishu()?.verified}>{v => <Text style={secondary()}>{tr("deviceSuperAgent.tenant")} · {v().tenant}</Text>}</If>
    </If>
  </View>;
}

function FeishuPicker(props: { rule: Rule; change: (patch: Partial<Rule>) => void }) {
  const query = signal("");
  const chat = () => props.rule.path[0];
  const label = (id: string) => feishuNames()[id] ?? feishu()?.labels?.[id] ?? id;
  const result = () => directory()?.rule === props.rule.id ? directory() : null;
  const search = (group?: string) => { query.set(""); lookup(props.rule.id, group); };
  function choose(item: DirectoryItem) {
    feishuNames.set({ ...feishuNames(), [item.id]: item.name });
    if (!result()?.chat) {
      if (chat() !== item.id) props.change({ path: [item.id], actors: [] });
      search(item.id);
    } else {
      const ids = props.rule.actors;
      props.change({ actors: ids.includes(item.id) ? ids.filter(id => id !== item.id) : [...ids, item.id] });
    }
  }
  return <View style={{ gap: space.sm }}>
    <View style={row}>
      <Button label={tr(chat() ? "deviceSuperAgent.changeGroup" : "deviceSuperAgent.chooseGroup")} disabled={busy() || !feishu()?.app_id.trim()}
        accessibilityLabel="fs-groups" onPress={() => search()} />
      <If when={chat()}>{id => <Text style={secondary()}>{label(id())} · {id()}</Text>}</If>
    </View>
    <If when={chat()}>
      <View style={row}>
        <Button label={tr("deviceSuperAgent.chooseMembers")} disabled={busy()} accessibilityLabel="fs-members" onPress={() => search(chat())} />
        <Each of={props.rule.actors} key={id => id}>
          {id => <Button label={label(id()) + " ×"} tooltip={id()} accessibilityLabel={`fs-remove-${id()}`}
            onPress={() => props.change({ actors: props.rule.actors.filter(a => a !== id()) })} />}
        </Each>
      </View>
    </If>
    <If when={result()}>{r => <View style={{ gap: space.sm }}>
      <View style={row}>
        <InputBox label={tr(r().chat ? "deviceSuperAgent.findMember" : "deviceSuperAgent.findGroup")} value={query()}
          onChange={v => query.set(v)} style={{ flex: 1 }} accessibilityLabel="fs-query" />
        <Button label={tr("common.search")} disabled={busy()} accessibilityLabel="fs-search"
          onPress={() => lookup(props.rule.id, r().chat, query())} />
        <Button label={tr("common.close")} variant="ghost" onPress={() => directory.set(null)} />
      </View>
      <If when={!r().items.length}><Text style={secondary()}>{tr(r().chat ? "deviceSuperAgent.noMembers" : "deviceSuperAgent.noGroups")}</Text></If>
      <Each of={r().items} key={item => item.id}>
        {item => <Button label={item().name + " · " + item().id} accessibilityLabel={`fs-select-${item().id}`}
          variant={props.rule.actors.includes(item().id) || chat() === item().id ? "primary" : "secondary"}
          onPress={() => choose(item())} />}
      </Each>
      <If when={r().more}><Text style={secondary()}>{tr("deviceSuperAgent.narrowSearch")}</Text></If>
    </View>}</If>
  </View>;
}

function FeishuDirect(props: { rule: Rule }) {
  const current = () => pairing()?.rule === props.rule.id ? pairing() : null;
  const actor = () => feishu()?.direct?.[props.rule.id]?.actor;
  function start() {
    const rule = props.rule.id;
    const app_id = feishu()!.app_id;
    const secret = feishuSecret();
    void perform<Pairing>({ action: "feishu_pair_start", rule, app_id, secret }, undefined, result => {
      if (feishu()?.app_id === app_id && feishuSecret() === secret && feishu()?.direct?.[rule]) {
        setChatKind(rule, true);
        pairing.set({ ...result, rule });
      } else void call({ action: "feishu_pair_cancel", id: result.id }).catch(() => {});
    });
  }
  function check() {
    const p = current()!;
    void perform<PairStatus>({ action: "feishu_pair_status", id: p.id }, undefined, result => {
      if (current()?.id === p.id) pairing.set({ ...p, ...result });
    });
  }
  function confirm() {
    const p = current()!;
    setChatKind(p.rule, true, p.peer!);
    pairing.set({ ...p, confirmed: true });
  }
  return <View style={{ gap: space.sm }}>
    <Text style={{ ...secondary(), userSelect: "text" }}>{tr("deviceSuperAgent.directHelp")}</Text>
    <If when={actor()}>{id => <Text style={{ ...secondary(), userSelect: "text" }}>{tr("deviceSuperAgent.directPeer")} · {id()}</Text>}</If>
    <If when={current()}>{p => <If when={!p().confirmed} else={<Text style={secondary()}>{tr("deviceSuperAgent.pairSave")}</Text>}>
      <Text style={secondary()}>{tr("deviceSuperAgent.pairInstructions")} · {p().bot.name}</Text>
      <Text style={{ ...textStyle("label", { color: palette().text }), userSelect: "text" }}>{p().code}</Text>
      <If when={p().peer} else={<>
        <Button label={tr("deviceSuperAgent.pairCheck")} disabled={busy()} accessibilityLabel="fs-pair-check" onPress={check} />
        <If when={p().pending}><Text style={secondary()}>{tr("deviceSuperAgent.pairPending")}</Text></If>
      </>}>{peer => <>
        <Text style={{ ...secondary(), userSelect: "text" }}>{tr("deviceSuperAgent.directPeer")} · {peer().actor} · {p().tenant}</Text>
        <Button label={tr("deviceSuperAgent.pairConfirm")} disabled={busy()} accessibilityLabel="fs-pair-confirm" onPress={confirm} />
      </>}</If>
    </If>}</If>
    <If when={!actor() || current()}>
      <Button label={tr("deviceSuperAgent.pairStart")} accessibilityLabel="fs-pair-start"
        disabled={busy() || !feishu()?.app_id.trim() || (!!pairing() && !current())} onPress={start} />
    </If>
  </View>;
}

function ChannelRule(props: { rule: Rule }) {
  const advanced = signal(false);
  // Keep partial input such as a trailing comma in the current editor.
  function change(patch: Partial<Rule>) {
    checked.set(null);
    const form = draft()!;
    draft.set({ ...form, bindings: form.bindings.map(b => b.id === props.rule.id ? { ...b, ...patch } : b) });
  }
  const direct = () => socket() && !!feishu()?.direct?.[props.rule.id];
  function changeKind(value: boolean) {
    checked.set(null);
    directory.set(null);
    if (pairing()?.rule === props.rule.id) cancelPairing();
    setChatKind(props.rule.id, value);
  }
  function remove() {
    checked.set(null);
    if (direct()) changeKind(false);
    const form = draft()!;
    if (props.rule.connection === "feishu" && !form.bindings.some(b => b.connection === "feishu" && b.id !== props.rule.id)) clearFeishu();
    draft.set({ ...form, dispatch_bindings: form.dispatch_bindings.filter(id => id !== props.rule.id), bindings: form.bindings.filter(b => b.id !== props.rule.id) });
  }
  return <View style={card()}>
    <Text style={textStyle("label", { color: palette().text })}>{props.rule.connection}</Text>
    <If when={props.rule.connection === "feishu" && socket()} else={<>
      <If when={props.rule.connection === "github"} else={
        <InputBox label={tr("deviceSuperAgent.pathChat")} value={props.rule.path.join("/")}
          onChange={value => change({ path: value.split("/") })} accessibilityLabel="agent-rule-path" />
      }>
        <InputBox label={tr("deviceSuperAgent.pathGit")} value={props.rule.path[0] ?? ""} placeholder="owner/repo"
          onChange={value => change({ path: [value, ...props.rule.path.slice(1)] })} accessibilityLabel="agent-rule-path" />
        <InputBox label={tr("deviceSuperAgent.gitScope")} value={props.rule.path.slice(1).join("/")} accessibilityLabel="agent-rule-scope"
          onChange={value => change({ path: [props.rule.path[0] ?? "", ...(value ? value.split("/") : [])] })} />
      </If>
      <InputBox label={tr(props.rule.connection === "github" ? "deviceSuperAgent.logins" : "deviceSuperAgent.members")} value={props.rule.actors.join(",")}
        onChange={value => change({ actors: value.split(",").map(id => id.trim()) })} accessibilityLabel="agent-rule-members" />
    </>}>
      <If when={overview()?.capabilities.feishu_pairing}>
        <ConfigRow label={tr("deviceSuperAgent.direct")} divider={false}>
          <ToggleSwitch accessibilityLabel="fs-direct" value={direct()} disabled={busy() || (!direct() && (!!pairing() || needsPairing()))} onChange={changeKind} />
        </ConfigRow>
      </If>
      <If when={direct()} else={<FeishuPicker rule={props.rule} change={change} />}>
        <FeishuDirect rule={props.rule} />
      </If>
    </If>
    <ConfigRow label={tr("deviceSuperAgent.enabled")} divider={false}>
      <ToggleSwitch value={props.rule.enabled} onChange={enabled => change({ enabled })} />
    </ConfigRow>
    <If when={!direct() || !!props.rule.actors.length}>
      <ConfigRow label={tr("deviceSuperAgent.ruleDispatch")} wrap divider={false}>
        <ToggleSwitch accessibilityLabel="agent-rule-dispatch" value={draft()!.dispatch_bindings.includes(props.rule.id)}
          onChange={value => {
            const form = draft()!;
            const ids = form.dispatch_bindings.filter(id => id !== props.rule.id);
            draft.set({ ...form, dispatch_bindings: value ? [...ids, props.rule.id] : ids });
          }} />
      </ConfigRow>
    </If>
    <If when={!direct()}>
      <ConfigRow label={tr("deviceSuperAgent.mention")} wrap divider={false}
        description={tr(props.rule.connection === "github" ? "deviceSuperAgent.mentionGit" : "deviceSuperAgent.mentionChat")}>
        <ToggleSwitch accessibilityLabel="agent-rule-mention" value={props.rule.require_addressed} onChange={require_addressed => change({ require_addressed })} />
      </ConfigRow>
      <If when={props.rule.connection === "feishu" && !props.rule.require_addressed}>
        <Text style={{ ...secondary(), userSelect: "text" }}>{tr("deviceSuperAgent.feishuGroupPermission")}</Text>
      </If>
    </If>
    <View style={row}>
      <Button label={tr(advanced() ? "deviceSuperAgent.collapseAdvanced" : "deviceSuperAgent.advanced")} variant="ghost"
        accessibilityLabel="agent-rule-advanced" onPress={() => advanced.set(!advanced())} />
      <Button label={tr("deviceSuperAgent.remove")} variant="ghost" onPress={remove} />
    </View>
    <If when={advanced()}>
      <If when={props.rule.connection === "feishu" && socket() && !direct() && props.rule.path[0]}>
        <InputBox label={tr("deviceSuperAgent.rootMessage")} value={props.rule.path[1] ?? ""} placeholder="om_…"
          onChange={v => change({ path: v ? [props.rule.path[0]!, v] : [props.rule.path[0]!] })} />
      </If>
      <ConfigRow label={tr("deviceSuperAgent.reply")} description={tr("deviceSuperAgent.replyHint")} wrap divider={false}>
        <ToggleSwitch accessibilityLabel="agent-rule-reply" value={props.rule.reply} onChange={reply => change({ reply })} />
      </ConfigRow>
    </If>
    <If when={!advanced() && !props.rule.reply}><Text style={secondary()}>{tr("deviceSuperAgent.replyOff")}</Text></If>
    <If when={props.rule.connection === "feishu" && !socket() && props.rule.reply}><Text style={secondary()}>{tr("deviceSuperAgent.feishuReply")}</Text></If>
  </View>;
}

function GithubForm() {
  const gh = () => draft()!.github;
  const verified = () => checked() ?? (draft() === overview()?.settings ? gh().verified : undefined);
  function edit(patch: Partial<Github>) {
    checked.set(null);
    draft.set({ ...draft()!, github: { ...gh(), ...patch, verified: undefined } });
  }
  const loading = signal(false);
  const loadError = signal("");
  let disposed = false;
  cleanup(() => { disposed = true; githubAccounts.set(null); });
  async function refresh() {
    if (!overview()?.capabilities.github_accounts || loading()) return;
    const device = selected();
    loading.set(true);
    loadError.set("");
    githubAccounts.set(null);
    checked.set(null);
    try {
      const result = await call<GithubAccounts>({ action: "github_accounts", login: gh().login });
      if (disposed || selected() !== device) return;
      if (result.selected !== gh().login) edit({ login: result.selected });
      githubAccounts.set(result);
    } catch (e) {
      if (!disposed && selected() === device) {
        loadError.set(localizeHostError(String(e)));
      }
    } finally {
      if (!disposed) loading.set(false);
    }
  }
  // Refetch after a profile reset even when a failed start keeps the form mounted.
  const version = computed(() => draft()?.version);
  effect(() => {
    version();
    untracked(() => { void refresh(); });
  });
  return <View style={card()}>
    <Text style={textStyle("label", { color: palette().text })}>{tr("deviceSuperAgent.gitAccount")}</Text>
    <If when={overview()?.capabilities.github_accounts} else={<InlineBanner tone="warning" message={tr("deviceSuperAgent.updateHost")} />}>
      <View style={row}>
        <If when={githubAccounts()}>{list => <>
          <If when={list().status === "missing"}>
            <Text style={textStyle("label", { color: palette().text })}>@{list().selected}</Text>
          </If>
          <If when={list().accounts.length > 0}>
            <SelectDropdown size="sm" accessibilityLabel="agent-gh-account" value={gh().login}
              placeholder={tr("deviceSuperAgent.ghChoose")} disabled={busy()}
              options={list().accounts.map(a => ({ value: a.login, accessibilityLabel: "agent-gh-" + a.login,
                label: "@" + a.login }))}
              onChange={login => {
                edit({ login });
                githubAccounts.set({ ...list(), selected: login, status: "ready" });
              }} />
          </If>
        </>}</If>
        <Button label={tr(loading() ? "common.loading" : "common.refresh")} disabled={busy() || loading()}
          accessibilityLabel="agent-gh-refresh" onPress={() => void refresh()} />
      </View>
      <If when={loadError()}><InlineBanner tone="warning" message={loadError()} /></If>
      <If when={loadError() || githubAccounts()?.status === "invalid"}>
        <Text style={secondary()}>{tr("deviceSuperAgent.ghInvalid")}</Text>
      </If>
      <If when={githubAccounts()?.status === "signed_out" || githubAccounts()?.status === "missing"}>
        <Text style={secondary()}>{tr("deviceSuperAgent.ghSignIn")}</Text>
      </If>
      <If when={githubReady() && overview()?.settings.github.login && overview()?.settings.github.login !== gh().login}>
        <InlineBanner tone="warning" message={tr("deviceSuperAgent.ghSwitch")} />
      </If>
      <Text style={secondary()}>{tr("deviceSuperAgent.identityHelp")}</Text>
    </If>
    <If when={githubInbox()}>
      <SegmentedTabs size="sm" value={gh().mode} options={[
        { value: "poll", label: tr("deviceSuperAgent.poll") }, { value: "webhook", label: "Webhook" }, { value: "both", label: tr("deviceSuperAgent.both") },
      ]} onChange={value => edit({ mode: value as Github["mode"] })} />
      <If when={gh().mode !== "webhook"}>
        <InputBox label={tr("deviceSuperAgent.interval")} value={String(gh().seconds)} onChange={v => edit({ seconds: Number(v) })} />
      </If>
      <If when={gh().mode !== "poll"}>
        <InputBox masked={true} label={tr("deviceSuperAgent.hookSecret")} value={hookSecret()} onChange={v => { hookSecret.set(v); edit({}); }} />
      </If>
      <Text style={secondary()}>{tr("deviceSuperAgent.sharedBot")}</Text>
    </If>
    <Button label={tr("deviceSuperAgent.check")} disabled={busy() || !githubReady()} accessibilityLabel="agent-check"
      onPress={() => void perform({ action: "check_github", settings: draft(), ...githubWebhook() })} />
    <If when={githubReady() ? verified() : undefined}>{v => <View style={{ gap: space.sm }}>
      <Text style={secondary()}>{tr("deviceSuperAgent.verified")} @{v().account.login}</Text>
      <Each of={Object.values(v().repositories)}>
        {repo => <Text style={secondary()}>{repo().full_name} · {tr(repo().push ? "deviceSuperAgent.push" : "deviceSuperAgent.noPush")}</Text>}
      </Each>
    </View>}</If>
  </View>;
}

function SettingsForm() {
  function edit(patch: Partial<Settings>) { checked.set(null); draft.set({ ...draft()!, ...patch }); }
  return <View style={{ gap: space.md }}>
    <View style={row}>
      <InputBox label={tr("deviceSuperAgent.instance")} value={instance()} onChange={value => instance.set(value)}
        accessibilityLabel="agent-instance" style={{ flex: 1 }} />
      <Button label={tr("deviceSuperAgent.open")} disabled={busy()} onPress={() => openInstance(instance())} />
    </View>
    <View style={row}>
      <Each of={overview()?.instances ?? []}>
        {id => <Button label={id()} size="sm" variant="ghost" disabled={busy()} onPress={() => openInstance(id())} />}
      </Each>
    </View>
    <Text style={secondary()}>{tr("deviceSuperAgent.directoryScope")}</Text>
    <If when={overview()?.capabilities.managed_sessions}><FollowOption /></If>
    <InputBox label={tr("deviceSuperAgent.model")} value={draft()!.model} onChange={model => edit({ model })} accessibilityLabel="agent-model" />
    <InputBox label={tr("deviceSuperAgent.worker")} value={draft()!.worker_model} onChange={worker_model => edit({ worker_model })} />
    <InputBox label={tr("deviceSuperAgent.workers")} value={String(draft()!.workers)} onChange={value => edit({ workers: Number(value) })} />
    <InputBox label={tr("deviceSuperAgent.workRoot")} value={draft()!.work_root} onChange={work_root => edit({ work_root })} accessibilityLabel="agent-work-root" />
    <Text style={secondary()}>{tr("deviceSuperAgent.dispatchHint")}</Text>
    <If when={overview()?.capabilities.github_accounts && !draft()?.bindings.some(b => b.connection === "github" && b.enabled)}>
      <ConfigRow label={tr("deviceSuperAgent.identity")} wrap divider={false}
        description={tr("deviceSuperAgent.identityHint")}>
        <ToggleSwitch accessibilityLabel="agent-github-identity" value={!!draft()?.github.identity}
          onChange={identity => {
            if (!githubInbox()) {
              hookSecret.set("");
            }
            edit({ github: { ...draft()!.github, identity, verified: undefined } });
          }} />
      </ConfigRow>
    </If>
    <If when={usesGithub()}>
      <GithubForm />
    </If>
    <Text style={textStyle("label", { color: palette().text })}>{tr("deviceSuperAgent.bindings")}</Text>
    <Text style={secondary()}>{tr("deviceSuperAgent.dispatchAccess")}</Text>
    <If when={overview()?.capabilities.feishu_socket && feishu() && draft()?.bindings.some(b => b.connection === "feishu")}>
      <FeishuForm />
    </If>
    <Each of={draft()?.bindings ?? []} key={rule => rule.id}>
      {rule => <ChannelRule rule={rule()} />}
    </Each>
    <View style={row}>
      <Each of={overview()?.templates ?? []}>
        {rule => <Button label={rule().connection === "github" ? "+ GitHub" : "+ Feishu"}
          accessibilityLabel={`agent-add-${rule().connection}`} onPress={() => {
            const id = globalThis.crypto?.randomUUID?.() ?? `${Date.now()}-${Math.random().toString(36).slice(2)}`;
            const form = draft()!;
            edit({
              bindings: [...form.bindings, { ...rule(), id }],
              dispatch_bindings: overview()?.dispatch_new_bindings
                ? [...form.dispatch_bindings, id] : form.dispatch_bindings,
            });
          }} />}
      </Each>
    </View>
    <If when={draft()?.bindings.some(b => b.connection === "feishu" ? !socket() : draft()!.github.mode !== "poll")}>
      <InputBox label={tr("deviceSuperAgent.port")} value={String(draft()!.port)} onChange={value => edit({ port: Number(value) })} />
    </If>
    <View style={row}>
      <Button label={tr("deviceSuperAgent.enable")} variant="primary" disabled={busy() || instance() !== selected()?.instance || needsPairing() || !githubReady()}
        accessibilityLabel="agent-save" onPress={() => void perform({ action: "save", settings: draft(), ...githubWebhook(), ...(pairing()?.confirmed ? { feishu_pair: pairing()!.id } : {}), ...(socket() && feishuSecret() ? { feishu_secret: feishuSecret() } : {}) }, () => { if (live()) { tab.set("main"); if (followChoice()) openManaged(live()!.session); } })} />
      <If when={overview()?.settings.enabled}>
        <Button label={tr("deviceSuperAgent.disable")} disabled={busy()} onPress={() => void perform({ action: "disable", version: overview()!.settings.version })} />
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
  if (!session) throw new Error(tr("deviceSuperAgent.unavailable"));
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
    throw new Error(tr("deviceSuperAgent.unavailable"));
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
      // A workspace can restore its active session before the device catalog
      // arrives. Also reconnect when the instance moves between local hosts.
      const sessionId = activeSessionId();
      const current = managedTarget();
      if (sessionId && target === (fleetActive() ? activeSessionDevice() : "")) {
        const active = next.rows.find(row => row.sessionId === sessionId);
        if (active && (!current || current.target !== target || current.row.sessionId !== sessionId || current.row.proxy !== active.proxy || current.row.product !== active.product || current.row.directAgent !== active.directAgent)) {
          const draft = managedDraft();
          selectManaged({ target, row: active });
          if (current?.row.sessionId === sessionId) managedDraft.set(draft);
          if (active.product && !active.proxy && current) {
            void loadTurns(sessionId, { workspaceId: active.workspaceId, silent: true });
          }
        }
      }
      const following = managedFollowing();
      const follow = following?.target === target ? following : null;
      if (follow && !managedBusy() && !managedDraft() && !managedPage()?.permissions.length &&
          !composerText() &&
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
  return <ConfigRow label={tr("deviceSuperAgent.followNew")} divider={false}>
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

export function manageConversation(target: string, session: ManagedRow) {
  openDeviceSuperAgent(target, deviceTree().find(d => d.deviceId === target)?.name ?? tr("device.thisDevice"), session.instance);
  if (session.ticket) {
    focusedTicket.set(session.ticket);
    tab.set("tasks");
  }
}

export function showMainConversation(target: string, session: ManagedRow) {
  const main = managedRows(target).find(r => r.instance === session.instance && !r.ticket);
  if (main) void runStep(() => revealSession(target, main.sessionId));
  else manageConversation(target, session);
}

// Remote observers without a local session stream still need the owner's
// permission mailbox and control channel.
export function InstanceControls() {
  const session = managedCurrentRow;
  return <View style={{ padding: space.md, gap: space.sm, width: "100%", maxWidth: layout.conversationWidth, alignSelf: "center" }}>
    <If when={managedError()}>{msg => <InlineBanner tone="danger" message={msg()} />}</If>
    <Each of={managedPage()?.permissions ?? []} key={p => p.permission}>
      {p => <View style={card()}>
        <If when={p().action === "RunTests"}><InlineBanner tone="danger" message={tr("deviceSuperAgent.runTestsWarning")} /></If>
        <Scroll style={{ maxHeight: 160, minHeight: 0 }} scrollbar={true}>
          <Text style={secondary()}>{p().action} · {Array.isArray(p().resources) ? (p().resources as unknown[]).join("\n") : JSON.stringify(p().resources)}</Text>
          <Text style={textStyle("mono", { color: palette().text })}>{JSON.stringify(p().details)}</Text>
        </Scroll>
        <View style={row}>
          <Button label={tr("deviceSuperAgent.allow")} disabled={managedBusy()} accessibilityLabel="managed-approve"
            onPress={() => void managedAction({ id: p().permission, approve: true })} />
          <Button label={tr("deviceSuperAgent.deny")} disabled={managedBusy()} onPress={() => void managedAction({ id: p().permission, approve: false })} />
        </View>
      </View>}
    </Each>
    <If when={session() && !session()?.canSend}>
      <Text style={secondary()}>{tr("deviceSuperAgent.readOnly")}</Text>
    </If>
  </View>;
}

function Inbox() {
  return <If when={overview()?.capabilities.managed_sessions} else={<LegacyInbox />}>
    <View style={{ gap: space.md }}>
      <View style={card()}>
        <Text style={secondary()}>{live()?.workspace}</Text>
        <Button label={tr("deviceSuperAgent.openMain")} variant="primary" accessibilityLabel="agent-open-main"
          onPress={() => openManaged(live()!.session)} />
        <FollowOption />
      </View>
      <List<Task> viewport="parent" each={live()?.tickets ?? []} estimatedItemSize={80}
        keyExtractor={task => String(task.ticket.assignment.ticket)} contentStyle={{ gap: space.sm }}>
        {item => <View style={card()}>
          <Text style={secondary()}>#{item().ticket.assignment.ticket} · {tr(`deviceSuperAgent.${item().ticket.phase}` as MessageKey)}</Text>
          <Text style={textStyle("body", { color: palette().text })}>{item().ticket.objective}</Text>
          <If when={item().attempts.at(-1)?.resources?.session}>{session =>
            <Button label={tr("deviceSuperAgent.openWorker")} accessibilityLabel={`agent-worker-${session()}`} onPress={() => openManaged(session())} />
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
    <InputBox multiline minHeight={68} value={message()} placeholder={tr("deviceSuperAgent.message")}
      accessibilityLabel="agent-message" onChange={text => message.set(text)} />
    <View style={row}>
      <Button label={tr("common.send")} variant="primary" disabled={busy() || !message().trim()} accessibilityLabel="agent-send"
        onPress={() => send(message(), () => message.set(""))} />
      <Text style={secondary()}>{tr("deviceSuperAgent.pending")} · {formatCount(live()?.pending ?? 0)}</Text>
    </View>
    <List<Message> viewport="parent" each={live()?.messages ?? []} estimatedItemSize={88} keyExtractor={m => String(m.seq)}
      contentStyle={{ gap: space.sm }} empty={<Text style={secondary()}>{tr("deviceSuperAgent.empty")}</Text>}>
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
  const removing = signal<number | null>(null);
  return <View style={card()} accessibilityLabel={`agent-task-${id()}`}>
    <Text style={textStyle("label", { color: palette().text })}>#{id()} · {tr(`deviceSuperAgent.${ticket().phase}` as MessageKey)} · {formatCount(ticket().pending)} {tr("deviceSuperAgent.pending")}</Text>
    <Text style={textStyle("body", { color: palette().text })}>{ticket().objective}</Text>
    <If when={ticket().report}>{report => <Text style={secondary()}>{report().summary}</Text>}</If>
    <View style={row}>
      <If when={overview()?.capabilities.managed_sessions && props.task.attempts.at(-1)?.available !== false ? props.task.attempts.at(-1)?.resources?.session : undefined}>
        {id => <Button size="sm" label={tr("deviceSuperAgent.openWorker")} accessibilityLabel={`agent-open-${id()}`} onPress={() => openManaged(id())} />}
      </If>
      <Button size="sm" variant="ghost" label={tr("deviceSuperAgent.attempts")} onPress={() => detail.set(!detail())} />
      <If when={props.task.can_diff}>
        <Button size="sm" label={tr("deviceSuperAgent.review")} disabled={busy()} onPress={() => void perform({ action: "diff", ticket: id() })} />
      </If>
      <If when={props.task.can_stop}>
        <Button size="sm" label={tr("common.stop")} disabled={busy()} accessibilityLabel={`agent-stop-${id()}`} onPress={() => void perform({ action: "stop", ticket: id() })} />
      </If>
      <If when={props.task.can_resume}>
        <Button size="sm" label={tr("deviceSuperAgent.resumeTask")} disabled={busy()} onPress={() => void perform({ action: "resume", ticket: id(), revision: ticket().revision })} />
      </If>
      <If when={props.task.can_retry}>
        <Button size="sm" label={tr(overview()?.capabilities.task_directories ? "deviceSuperAgent.fresh" : "common.retry")} disabled={busy()} onPress={() => void perform({ action: "retry", ticket: id(), revision: ticket().revision })} />
      </If>
    </View>
    <If when={detail()}>
      <Each of={props.task.attempts}>
        {a => <View style={{ gap: space.sm }}>
          <Text style={secondary()}>#{a().assignment.generation} · {a().resources?.session} · {a().resources?.workspace} · {a().resources?.baseline}</Text>
          <If when={a().can_cleanup}>
            <If when={removing() === a().assignment.generation} else={
              <Button size="sm" label={tr("deviceSuperAgent.cleanup")} onPress={() => removing.set(a().assignment.generation)} />
            }>
              <Text style={secondary()}>{tr("deviceSuperAgent.cleanupHint")}</Text>
              <View style={row}>
                <Button size="sm" label={tr("common.cancel")} onPress={() => removing.set(null)} />
                <Button size="sm" label={tr("deviceSuperAgent.deleteDirectory")} disabled={busy()}
                  onPress={() => void perform({ action: "cleanup", ticket: id(), revision: ticket().revision, generation: a().assignment.generation, confirm: true }, () => removing.set(null))} />
              </View>
            </If>
          </If>
          <If when={overview()?.capabilities.managed_sessions && a().available !== false ? a().resources?.session : undefined}>
            {id => <Button size="sm" label={tr("deviceSuperAgent.openWorker")} onPress={() => openManaged(id())} />}
          </If>
        </View>}
      </Each>
      <Text style={secondary()}>{ticket().report?.evidence.join("\n")}</Text>
    </If>
    <If when={props.task.can_send}>
      <InputBox accessibilityLabel={`agent-ticket-input-${id()}`} value={input()} onChange={value => input.set(value)} placeholder={tr(props.task.can_answer ? "deviceSuperAgent.answer" : "deviceSuperAgent.follow")} />
      <View style={row}>
        <Button size="sm" accessibilityLabel={`agent-ticket-submit-${id()}`} disabled={busy() || !input().trim()} label={tr(props.task.can_answer ? "deviceSuperAgent.answer" : "deviceSuperAgent.follow")}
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
    <InputBox label={tr("deviceSuperAgent.receipt")} value={receipt()} onChange={text => receipt.set(text)} />
    <View style={row}>
      <Button disabled={busy() || !receipt().trim()} label={tr("deviceSuperAgent.sent")}
        onPress={() => void perform({ action: "resolve", id: props.id, receipt: receipt() })} />
      <Button disabled={busy()} label={tr("deviceSuperAgent.retrySend")}
        onPress={() => void perform({ action: "resolve", id: props.id, receipt: null })} />
    </View>
  </View>;
}
function TaskList() {
  const channels = signal(false);
  return <View style={{ gap: space.md }}>
    <Each of={live()?.channels.unknown_sends ?? []} key={id => id}>
      {id => <UncertainSend id={id()} />}
    </Each>
    <Each of={live()?.channels.uncertain_sessions ?? []}>
      {id => <InlineBanner tone="warning" message={id()} actionLabel={tr("deviceSuperAgent.skip")}
        onAction={() => void perform({ action: "skip", id: id() })} />}
    </Each>
    <Each of={live()?.failed ?? []}>
      {item => <InlineBanner tone="warning" title={tr("deviceSuperAgent.failed")} message={item()[1]} actionLabel={tr("common.retry")}
        onAction={() => void perform({ action: "requeue", effect: item()[0], revision: live()?.revision })} />}
    </Each>
    <Each of={live()?.deliveries ?? []}>
      {item => <View style={card()}>
        <Text style={secondary()}>#{item().ticket} · {item().url ?? item().branch} · {item().sha}</Text>
        <If when={!item().url && !item().archived}>
          <Button label={tr("deviceSuperAgent.reconcile")} disabled={busy()} onPress={() => void perform({ action: "reconcile", ticket: item().ticket, revision: item().revision })} />
        </If>
      </View>}
    </Each>
    <List<Task> viewport="parent" each={live()?.tickets ?? []} estimatedItemSize={208} keyExtractor={t => String(t.ticket.assignment.ticket)}
      contentStyle={{ gap: space.sm }} empty={<Text style={secondary()}>{tr("deviceSuperAgent.noTasks")}</Text>}>
      {item => <TicketCard task={item()} />}
    </List>
    <Button label={tr("deviceSuperAgent.channel")} variant="ghost" onPress={() => channels.set(!channels())} />
    <If when={channels()}><Text style={secondary()}>{JSON.stringify(live()?.channels, null, 2)}</Text></If>
  </View>;
}
function Tasks() {
  const focused = () => live()?.tickets.find(t => t.ticket.assignment.ticket === focusedTicket());
  return <View style={{ gap: space.md }}>
    <If when={focused()} else={<TaskList />}>
      {item => <View style={{ gap: space.md }}>
        <TicketCard task={item()} />
        <Button variant="ghost" label={tr("deviceSuperAgent.tasks")} onPress={() => focusedTicket.set(null)} />
      </View>}
    </If>
  </View>;
}
function ReviewPane() {
  return <View style={{ gap: space.md }}>
    <Text style={secondary()}>#{review()?.ticket} · {review()?.repository} · {review()?.branch} · {review()?.base}</Text>
    <Text style={textStyle("mono", { color: palette().text })}>{review()?.patch || tr("deviceSuperAgent.noDiff")}</Text>
    <If when={review()?.can_publish} else={<Text style={secondary()}>{tr(review()?.worker_delivery ? "deviceSuperAgent.workerDelivery" : "deviceSuperAgent.blocked")}</Text>}>
      <Button label={tr("deviceSuperAgent.publish")} variant="primary" disabled={busy()} accessibilityLabel="agent-publish"
        onPress={() => void perform({ action: "publish", ticket: review()!.ticket, revision: review()!.revision, digest: review()!.digest }, () => review.set(null))} />
    </If>
    <Button label={tr("common.cancel")} disabled={busy()} onPress={() => review.set(null)} />
  </View>;
}
export function DeviceSuperAgentSheet() {
  cleanup(close);
  const targets = computed(() => JSON.stringify(deviceTree().map(n => fleetActive() ? n.deviceId : "")));
  effect(() => {
    backendConnection();
    managedFollowing();
    const devices = JSON.parse(targets()) as string[];
    untracked(() => { for (const target of devices) watchDirectory(target); });
  });
  return <ModalDialog open={!!selected()} size="lg" title={`${tr("deviceSuperAgent.title")} · ${selected()?.name ?? ""} / ${selected()?.instance ?? ""}`}
    accessibilityLabel="device-superagent-sheet" onClose={close}>
    <View style={{ maxWidth: layout.pageWidth, minWidth: 0, gap: space.md }}>
      <View style={row}>
        <If when={live() && !review()}>
          <SegmentedTabs size="sm" value={tab()} options={["main", "tasks", "config"].map(value => ({
            value, label: tr(`deviceSuperAgent.${value}` as MessageKey), accessibilityLabel: `agent-tab-${value}`,
          }))} onChange={value => { focusedTicket.set(null); tab.set(value as Tab); }} />
          <Button size="sm" label={tr(overview()?.settings.paused ? "deviceSuperAgent.resume" : "deviceSuperAgent.pause")} disabled={busy()}
            onPress={() => void perform({ action: "pause", version: overview()!.settings.version, paused: !overview()!.settings.paused })} />
        </If>
        <Button size="sm" variant="ghost" label={tr("common.refresh")} disabled={busy()} onPress={() => { review.set(null); void perform({ action: "view" }); }} />
      </View>
      <If when={error() || overview()?.error}>{notice => <InlineBanner tone="danger" message={notice()} />}</If>
      <If when={live()?.feishu}>{fs => <View style={{ gap: space.sm }}>
        <Text style={secondary()}>Feishu · {tr(`deviceSuperAgent.ws_${fs().state}` as MessageKey)}</Text>
        <If when={fs().error}>{message => <InlineBanner tone="warning" message={message()} />}</If>
      </View>}</If>
      <If when={live()?.github}>{gh => <View style={{ gap: space.sm }}>
        <Text style={secondary()}>GitHub · {tr(`deviceSuperAgent.git_${gh().state}` as MessageKey)}
          {gh().last_success ? ` · ${tr("deviceSuperAgent.last")} ${formatTimestamp(gh().last_success! * 1000)}` : ""}
          {gh().next ? ` · ${tr("deviceSuperAgent.next")} ${formatTimestamp(gh().next! * 1000)}` : ""}</Text>
        <If when={gh().error}>{reason => <InlineBanner tone="warning" message={reason()} />}</If>
      </View>}</If>
      <If when={overview()?.settings.paused}><InlineBanner tone="warning" message={tr("deviceSuperAgent.paused")} /></If>
      <Each of={live()?.permissions ?? []} key={p => p.permission}>
        {p => <View style={card()}>
          <Text style={secondary()}>#{p().ticket} · {p().action}</Text>
          <If when={p().action === "RunTests"}><InlineBanner tone="danger" message={tr("deviceSuperAgent.runTestsWarning")} /></If>
          <Text style={textStyle("mono", { color: palette().text })}>{JSON.stringify([p().resources, p().details], null, 2)}</Text>
          <View style={row}>
            <Button label={tr("deviceSuperAgent.allow")} disabled={busy()} onPress={() => void perform({ action: "permit", id: p().permission, approve: true })} />
            <Button label={tr("deviceSuperAgent.deny")} disabled={busy()} onPress={() => void perform({ action: "permit", id: p().permission, approve: false })} />
          </View>
        </View>}
      </Each>
      <If when={review()} else={<>
        <If when={tab() === "config" && draft()}>
          <If when={overview()?.capabilities.owner_dispatch} else={<InlineBanner tone="warning" message={tr("deviceSuperAgent.updateHost")} />}>
            <SettingsForm />
          </If>
        </If>
        <If when={tab() === "main" && live()}><Inbox /></If>
        <If when={tab() === "tasks" && live()}><Tasks /></If>
      </>}><ReviewPane /></If>
    </View>
  </ModalDialog>;
}
